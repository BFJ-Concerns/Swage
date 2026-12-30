//! `POST /api/plugins` installs and enables in one request — for the whole
//! install by default, for one topic, or not at all — and every plugin it
//! answers with carries what became of the placements its package declares.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use swage_storage::store::{AuditStore, PluginStore, SessionStore, Storage, TopicStore};
use swage_storage::{NewTopic, SqliteStorage};
use tower::ServiceExt;
use uuid::Uuid;

use crate::state::AppState;
use crate::tool::ToolDispatcher;

const MANIFEST: &str = r#"
name = "greeter"
version = "1.0.0"
description = "Greets the person."
script = "plugin.js"
[[provides.slots]]
name = "greeting"
[[graph.steps]]
id = "greeting"
slot = "context_program"
position = "after"
"#;

struct Fixture {
    root: tempfile::TempDir,
    state: AppState,
    storage: Arc<SqliteStorage>,
    topic: Uuid,
}

async fn fixture() -> Fixture {
    let root = tempfile::tempdir().unwrap();
    let storage = Arc::new(SqliteStorage::in_memory().unwrap());
    let topic = TopicStore::create(
        storage.as_ref(),
        NewTopic {
            name: "Garden".into(),
            slug: "garden".into(),
        },
    )
    .await
    .unwrap()
    .id;
    let state = AppState::new_with_config_root(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(crate::test_support::MockProvider::new(Vec::new())),
        swage_config::ResolvedConfig::default(),
        ToolDispatcher::allow_all(vec![]),
        None,
        root.path().to_owned(),
    );
    state.turn_graph.load().await.unwrap();
    Fixture {
        root,
        state,
        storage,
        topic,
    }
}

impl Fixture {
    fn package(&self) -> PathBuf {
        let dir = self.root.path().join("greeter");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("plugin.toml"), MANIFEST).unwrap();
        std::fs::write(
            dir.join("plugin.js"),
            r#"swage.provide.slot("greeting", (value) => value);"#,
        )
        .unwrap();
        dir
    }

    async fn request(&self, method: &str, uri: &str, body: Value) -> (StatusCode, Value) {
        let response = crate::server::build_router(self.state.clone())
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .header("content-type", "application/json")
                    .body(if body.is_null() {
                        Body::empty()
                    } else {
                        Body::from(body.to_string())
                    })
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn install(&self, enable: Option<Value>) -> (StatusCode, Value) {
        let mut body = json!({ "source_path": self.package().display().to_string() });
        if let Some(enable) = enable {
            body["enable"] = enable;
        }
        self.request("POST", "/api/plugins", body).await
    }

    /// The plugin events recorded, by kind, each kind once, with the
    /// session each is attributed to: the order they were recorded in is
    /// not what is checked.
    async fn plugin_events(&self) -> BTreeMap<String, (Option<Uuid>, Value)> {
        let events: Vec<_> = self
            .storage
            .list_audit_events()
            .await
            .unwrap()
            .into_iter()
            .filter(|event| event.entity_kind == "plugin")
            .map(|event| (event.event_kind, (event.session_id, event.metadata)))
            .collect();
        let count = events.len();
        let by_kind: BTreeMap<_, _> = events.into_iter().collect();
        assert_eq!(by_kind.len(), count, "each kind is recorded once");
        by_kind
    }

    async fn serves_greeting(&self, topic: Option<Uuid>) -> bool {
        self.state
            .turn_graph
            .served(topic)
            .await
            .graph
            .steps
            .iter()
            .any(|step| step.id == "greeting" && step.placed_by.is_some())
    }
}

fn placed() -> Value {
    json!([{
        "placement": {"kind": "step", "id": "greeting", "slot": "context_program", "position": "after"},
        "outcome": {"status": "placed"}
    }])
}

#[tokio::test(flavor = "multi_thread")]
async fn an_install_with_no_scope_is_enabled_for_the_whole_install_and_placed() {
    let fixture = fixture().await;
    let mut updates = fixture.state.broadcast.subscribe();
    let (status, summary) = fixture.install(None).await;
    assert!(matches!(
        updates.try_recv(),
        Ok(swage_protocol::client::websocket::ServerEvent::SettingsChanged)
    ));
    assert_eq!(status, StatusCode::OK, "{summary}");
    assert_eq!(summary["enabled_for_install"], true);
    assert_eq!(summary["placements"], placed());
    assert!(fixture.serves_greeting(None).await);
    assert!(fixture.serves_greeting(Some(fixture.topic)).await);

    let events = fixture.plugin_events().await;
    assert_eq!(
        events.keys().collect::<Vec<_>>(),
        ["plugin_enabled", "plugin_installed"]
    );
    assert!(events.values().all(|(session, _)| session.is_none()));
    let changes = json!([{
        "scope": "install", "topic_id": null, "label": "Enabled for the install",
        "prior_enabled": null, "enabled": true,
    }]);
    assert_eq!(events["plugin_enabled"].1["enablement_changes"], changes);
    assert_eq!(events["plugin_installed"].1["enablement_changes"], changes);

    let (status, listed) = fixture.request("GET", "/api/plugins", Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(listed["plugins"][0]["placements"], placed());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_install_for_one_topic_is_enabled_and_placed_there_alone() {
    let fixture = fixture().await;
    let (status, summary) = fixture
        .install(Some(json!({"scope": "topic", "topic_id": fixture.topic})))
        .await;
    assert_eq!(status, StatusCode::OK, "{summary}");
    assert_eq!(summary["enabled_for_install"], false);
    assert_eq!(summary["enabled_topics"], json!([fixture.topic]));
    assert_eq!(summary["placements"], placed());
    assert!(fixture.serves_greeting(Some(fixture.topic)).await);
    assert!(!fixture.serves_greeting(None).await);
    let events = fixture.plugin_events().await;
    assert_eq!(
        events["plugin_enabled"].1["enablement_changes"],
        json!([{
            "scope": "topic", "topic_id": fixture.topic, "label": "Enabled in this topic",
            "prior_enabled": null, "enabled": true,
        }])
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_install_that_leaves_enablement_unchanged_places_nothing() {
    let fixture = fixture().await;
    let (status, summary) = fixture.install(Some(json!({"scope": "unchanged"}))).await;
    assert_eq!(status, StatusCode::OK, "{summary}");
    assert_eq!(summary["enabled_for_install"], false);
    assert_eq!(summary["enabled_topics"], json!([]));
    assert_eq!(summary["placements"][0]["outcome"], Value::Null);
    assert!(!fixture.serves_greeting(None).await);
    assert_eq!(
        fixture.plugin_events().await.keys().collect::<Vec<_>>(),
        ["plugin_installed"]
    );

    // Enabling it afterwards composes its placement with no other step.
    let (status, enabled) = fixture
        .request(
            "PUT",
            "/api/plugins/greeter/enablement",
            json!({"topic_id": null, "enabled": true}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{enabled}");
    assert_eq!(enabled["placements"], placed());
    assert!(fixture.serves_greeting(None).await);
}

/// A new revision installed with enablement unchanged serves wherever the
/// plugin served before: the install's answer, a topic's own opt-in and a
/// topic's own opt-out all hold.
#[tokio::test(flavor = "multi_thread")]
async fn an_upgrade_that_leaves_enablement_unchanged_keeps_every_answer() {
    let fixture = fixture().await;
    let (status, first) = fixture.install(None).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    let (status, opted_out) = fixture
        .request(
            "PUT",
            "/api/plugins/greeter/enablement",
            json!({"topic_id": fixture.topic, "enabled": false}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{opted_out}");
    let opted_in = TopicStore::create(
        fixture.storage.as_ref(),
        NewTopic {
            name: "Kitchen".into(),
            slug: "kitchen".into(),
        },
    )
    .await
    .unwrap()
    .id;
    let (status, enabled_in) = fixture
        .request(
            "PUT",
            "/api/plugins/greeter/enablement",
            json!({"topic_id": opted_in, "enabled": true}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{enabled_in}");

    let (status, upgraded) = fixture.install(Some(json!({"scope": "unchanged"}))).await;
    assert_eq!(status, StatusCode::OK, "{upgraded}");
    assert_eq!(upgraded["revision"], 2);
    assert_eq!(upgraded["enabled_for_install"], true);
    assert_eq!(upgraded["disabled_topics"], json!([fixture.topic]));
    assert_eq!(upgraded["enabled_topics"], json!([opted_in]));
    assert_eq!(upgraded["placements"], placed());
    assert!(fixture.serves_greeting(None).await);
    assert!(!fixture.serves_greeting(Some(fixture.topic)).await);

    // The topic's own opt-in serves the upgraded placement without the
    // install's answer behind it.
    let (status, install_off) = fixture
        .request(
            "PUT",
            "/api/plugins/greeter/enablement",
            json!({"topic_id": null, "enabled": false}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{install_off}");
    assert!(fixture.serves_greeting(Some(opted_in)).await);
    assert!(!fixture.serves_greeting(None).await);
}

/// Each declaration answers with its own outcome, a refusal and its reason
/// included, on install and in the list.
#[tokio::test(flavor = "multi_thread")]
async fn each_declaration_answers_with_its_own_outcome() {
    let fixture = fixture().await;
    let dir = fixture.root.path().join("mixed");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("plugin.toml"),
        MANIFEST.replace(
            "position = \"after\"\n",
            "position = \"after\"\n[[provides.slots]]\nname = \"early\"\n[[graph.steps]]\nid = \"early\"\nslot = \"judge\"\nposition = \"before\"\n",
        ),
    )
    .unwrap();
    std::fs::write(
        dir.join("plugin.js"),
        r#"swage.provide.slot("greeting", (value) => value); swage.provide.slot("early", (value) => value);"#,
    )
    .unwrap();
    let (status, installed) = fixture
        .request(
            "POST",
            "/api/plugins",
            json!({ "source_path": dir.display().to_string() }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{installed}");
    let (status, listed) = fixture.request("GET", "/api/plugins", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    for placements in [
        &installed["placements"],
        &listed["plugins"][0]["placements"],
    ] {
        assert_eq!(placements[0]["placement"]["id"], "greeting");
        assert_eq!(placements[0]["outcome"], json!({"status": "placed"}));
        assert_eq!(placements[1]["placement"]["id"], "early");
        assert_eq!(placements[1]["outcome"]["status"], "refused");
        let reason = placements[1]["outcome"]["reason"].as_str().unwrap();
        assert!(reason.contains("judge"), "{reason}");
    }
}

/// Two packages declaring the same step each answer with their own
/// outcome: the earlier by name is placed, the later refused.
#[tokio::test(flavor = "multi_thread")]
async fn each_package_answers_with_its_own_outcome_for_a_shared_step() {
    let fixture = fixture().await;
    let (status, greeter) = fixture.install(None).await;
    assert_eq!(status, StatusCode::OK, "{greeter}");
    let dir = fixture.root.path().join("rival");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("plugin.toml"),
        MANIFEST.replace("name = \"greeter\"", "name = \"rival\""),
    )
    .unwrap();
    std::fs::write(
        dir.join("plugin.js"),
        r#"swage.provide.slot("greeting", (value) => value);"#,
    )
    .unwrap();
    let (status, rival) = fixture
        .request(
            "POST",
            "/api/plugins",
            json!({ "source_path": dir.display().to_string() }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{rival}");
    assert_eq!(
        rival["placements"][0]["outcome"]["status"], "refused",
        "{rival}"
    );

    let (status, listed) = fixture.request("GET", "/api/plugins", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    let outcome = |name: &str| {
        listed["plugins"]
            .as_array()
            .unwrap()
            .iter()
            .find(|plugin| plugin["name"] == name)
            .unwrap()["placements"][0]["outcome"]["status"]
            .clone()
    };
    assert_eq!(outcome("greeter"), "placed");
    assert_eq!(outcome("rival"), "refused");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_install_naming_an_unknown_topic_is_refused_before_installing() {
    let fixture = fixture().await;
    let missing = Uuid::new_v4();
    let (status, body) = fixture
        .install(Some(json!({"scope": "topic", "topic_id": missing})))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert!(
        fixture
            .state
            .plugins
            .list()
            .await
            .unwrap()
            .plugins
            .is_empty()
    );
    assert!(fixture.plugin_events().await.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn general_topic_enablement_overrides_the_install_only_for_that_topic() {
    let fixture = fixture().await;
    let general = fixture.storage.general_scope().await.unwrap();
    let uri = "/api/plugins/greeter/enablement";
    assert_eq!(
        fixture.install(Some(json!({"scope": "unchanged"}))).await.0,
        StatusCode::OK
    );
    assert!(!fixture.serves_greeting(Some(general.id)).await);

    let (status, updated) = fixture
        .request("PUT", uri, json!({"topic_id": general.id, "enabled": true}))
        .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert!(fixture.serves_greeting(Some(general.id)).await);
    assert!(!fixture.serves_greeting(Some(fixture.topic)).await);

    let (status, updated) = fixture.request("PUT", uri, json!({"enabled": true})).await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    let (status, updated) = fixture
        .request(
            "PUT",
            uri,
            json!({"topic_id": general.id, "enabled": false}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert!(!fixture.serves_greeting(Some(general.id)).await);
    assert!(fixture.serves_greeting(Some(fixture.topic)).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn deleting_a_topic_clears_its_plugin_decision_in_memory_and_after_reload() {
    let fixture = fixture().await;
    let (_, installed) = fixture.install(None).await;
    assert_eq!(installed["enabled_for_install"], true);
    let (status, disabled) = fixture
        .request(
            "PUT",
            "/api/plugins/greeter/enablement",
            json!({"topic_id": fixture.topic, "enabled": false}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{disabled}");
    assert_eq!(disabled["disabled_topics"], json!([fixture.topic]));

    let deletion = format!("/api/topics/{}", fixture.topic);
    fixture
        .storage
        .with_conn(|conn| {
            conn.execute_batch(
                "CREATE TEMP TRIGGER refuse_clear BEFORE INSERT ON audit_events
         WHEN NEW.event_kind = 'plugin_enablement_cleared'
         BEGIN SELECT RAISE(ABORT, 'audit unavailable'); END;",
            )
        })
        .await
        .unwrap();
    let (status, body) = fixture.request("DELETE", &deletion, Value::Null).await;
    assert!(!status.is_success(), "{body}");
    assert!(
        TopicStore::get(fixture.storage.as_ref(), fixture.topic)
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(
        fixture
            .storage
            .list_plugin_enablement()
            .await
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        fixture
            .state
            .plugins
            .summary("greeter")
            .unwrap()
            .disabled_topics,
        [fixture.topic]
    );
    fixture
        .storage
        .with_conn(|conn| conn.execute_batch("DROP TRIGGER refuse_clear"))
        .await
        .unwrap();

    let (status, body) = fixture.request("DELETE", &deletion, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let summary = fixture.state.plugins.summary("greeter").unwrap();
    assert!(summary.disabled_topics.is_empty());
    let rows = fixture.storage.list_plugin_enablement().await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].topic_id, None);
    let events = fixture.plugin_events().await;
    assert_eq!(
        events["plugin_enablement_cleared"].1["enablement_changes"],
        json!([{
            "scope": "topic", "topic_id": fixture.topic, "label": "Enabled in this topic",
            "prior_enabled": false, "enabled": null,
        }])
    );
    fixture.state.plugins.load().await.unwrap();
    let summary = fixture.state.plugins.summary("greeter").unwrap();
    assert!(summary.disabled_topics.is_empty());
    assert!(summary.enabled_for_install);
}

#[tokio::test(flavor = "multi_thread")]
async fn plugin_routes_report_missing_installations_in_words() {
    let fixture = fixture().await;
    for (method, path, request) in [
        ("DELETE", "/api/plugins/missing", Value::Null),
        ("GET", "/api/plugins/missing/settings/format", Value::Null),
        (
            "PUT",
            "/api/plugins/missing/settings/format",
            json!({"revision": 1, "values": {"loud": true}}),
        ),
        (
            "PUT",
            "/api/plugins/missing/enablement",
            json!({"enabled": true, "topic_id": Uuid::new_v4()}),
        ),
        (
            "PUT",
            "/api/plugins/missing/secret-bindings",
            json!({"action": "revoke", "revision": 1, "name": "key"}),
        ),
    ] {
        let (status, body) = fixture.request(method, path, request).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}: {body}");
        assert_eq!(body["message"], "Plugin 'missing' is not installed.");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn removing_a_plugin_clears_its_configuration_and_preserves_its_history() {
    let fixture = fixture().await;
    let source = fixture.package();
    std::fs::write(
        source.join("plugin.toml"),
        format!(
            "{MANIFEST}\n{}",
            r#"
[[secrets]]
name = "key"
description = "Greeting key"

[[provides.settings_sections]]
name = "format"
label = "Format"
[provides.settings_sections.fields.loud]
label = "Loud"
default = false
[provides.settings_sections.fields.phrase]
label = "Phrase"
default = ""
"#
        ),
    )
    .unwrap();
    let install = |enable| {
        fixture.request(
            "POST",
            "/api/plugins",
            json!({"source_path": source, "enable": {"scope": enable}}),
        )
    };
    let (status, installed) = install("install").await;
    assert_eq!(status, StatusCode::OK, "{installed}");
    assert!(fixture.serves_greeting(None).await);

    let (status, topic_override) = fixture
        .request(
            "PUT",
            "/api/plugins/greeter/enablement",
            json!({"topic_id": fixture.topic, "enabled": false}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{topic_override}");
    let general = fixture.storage.general_scope().await.unwrap();
    let (status, general_override) = fixture
        .request(
            "PUT",
            "/api/plugins/greeter/enablement",
            json!({"topic_id": general.id, "enabled": false}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{general_override}");
    let settings = "/api/plugins/greeter/settings/format";
    let (status, saved) = fixture
        .request(
            "PUT",
            settings,
            json!({"revision": 1, "values": {"loud": true, "phrase": "rotated secret material"}}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    let held_path = fixture.root.path().join("held-material");
    std::fs::write(&held_path, "test secret").unwrap();
    let (status, held) = fixture
        .request(
            "POST",
            "/api/secrets",
            json!({
                "name": "Held key", "material_kind": "plugin_secret", "owner_kind": "operator",
                "scope_kind": "plugin", "scope_id": "greeter",
                "backend_kind": "file", "external_reference": held_path,
            }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{held}");
    let (status, bound) = fixture
        .request(
            "PUT",
            "/api/plugins/greeter/secret-bindings",
            json!({
                "action": "grant", "revision": 1, "name": "key", "secret_id": held["id"],
            }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{bound}");
    assert_eq!(bound["secrets"][0]["secret_id"], held["id"]);

    let other = fixture.root.path().join("other");
    std::fs::create_dir(&other).unwrap();
    std::fs::write(
        other.join("plugin.toml"),
        r#"
name = "other"
version = "1"
description = "Other package"
script = "plugin.js"
[[provides.settings_sections]]
name = "other"
label = "Other"
[provides.settings_sections.fields.enabled]
label = "Enabled"
default = true
"#,
    )
    .unwrap();
    std::fs::write(other.join("plugin.js"), "").unwrap();
    let (status, other) = fixture
        .request("POST", "/api/plugins", json!({"source_path": other}))
        .await;
    assert_eq!(status, StatusCode::OK, "{other}");

    // This value became a secret only after being saved as a setting.
    std::fs::write(&held_path, "rotated secret material").unwrap();
    let path = "/api/plugins/greeter";
    let (status, body) = fixture.request("DELETE", path, Value::Null).await;
    assert_eq!((status, body), (StatusCode::NO_CONTENT, Value::Null));
    assert!(!fixture.serves_greeting(None).await);
    assert_eq!(
        fixture.request("GET", "/api/plugins", Value::Null).await.1["plugins"],
        json!([other])
    );
    let (status, missing) = fixture.request("DELETE", path, Value::Null).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{missing}");
    assert!(missing.to_string().contains("greeter"), "{missing}");

    fixture.state.plugins.load().await.unwrap();
    assert_eq!(
        fixture.request("GET", "/api/plugins", Value::Null).await.1["plugins"],
        json!([other])
    );
    let (status, audit) = fixture
        .request(
            "GET",
            "/api/operator/audit-events?entity_kind=plugin&entity_id=greeter",
            Value::Null,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{audit}");
    let events = audit["events"].as_array().unwrap();
    assert!(
        events
            .iter()
            .any(|event| event["event_kind"] == "secret_granted")
    );
    assert!(
        events
            .iter()
            .any(|event| event["event_kind"] == "plugin_installed")
    );
    let removal: Vec<_> = events
        .iter()
        .filter(|event| event["event_kind"] == "plugin_removed")
        .collect();
    assert_eq!(removal.len(), 1);
    let metadata = &removal[0]["metadata"];
    assert_eq!(metadata["revision"], 1);
    let prior = &metadata["prior_state"];
    let decisions = metadata["enablement_changes"].as_array().unwrap();
    assert_eq!(decisions.len(), 3);
    assert!(decisions.contains(&json!({
        "scope": "install", "topic_id": null, "label": "Enabled for the install",
        "prior_enabled": true, "enabled": null,
    })));
    assert!(decisions.contains(&json!({
        "scope": "topic", "topic_id": fixture.topic, "label": "Enabled in this topic",
        "prior_enabled": false, "enabled": null,
    })));
    let general_change = json!({
        "scope": "general", "topic_id": general.id, "label": "Enabled in the general scope",
        "prior_enabled": false, "enabled": null,
    });
    assert!(decisions.contains(&general_change));
    let general_disabled = fixture
        .storage
        .list_audit_events()
        .await
        .unwrap()
        .into_iter()
        .find(|event| {
            event.event_kind == "plugin_disabled"
                && event.metadata["enablement_changes"][0]["scope"] == "general"
        })
        .unwrap();
    assert!(general_disabled.summary.ends_with("for the general scope"));
    assert_eq!(
        general_disabled.metadata["enablement_changes"][0]["prior_enabled"],
        Value::Null
    );
    assert_eq!(
        general_disabled.metadata["enablement_changes"][0]["enabled"],
        false
    );
    assert_eq!(
        prior["settings"],
        json!([{
            "section": "format", "label": "Format", "revision": 1, "values": "saved",
            "fields": {
                "loud": {"label": "Loud", "value": true},
                "phrase": {"label": "Phrase", "value": swage_core::secret_masking::REDACTED_SECRET},
            },
        }])
    );
    assert_eq!(
        prior["secret_bindings"],
        json!([{"revision": 1, "name": "key", "secret_id": held["id"]}])
    );
    assert_eq!(
        metadata["new_state"],
        json!({"settings": [], "secret_bindings": []})
    );
    assert!(!metadata.to_string().contains("rotated secret material"));

    let (status, reinstalled) = install("unchanged").await;
    assert_eq!(status, StatusCode::OK, "{reinstalled}");
    assert_eq!(reinstalled["revision"], 2);
    assert_eq!(reinstalled["revisions"].as_array().unwrap().len(), 2);
    assert_eq!(reinstalled["revisions"][0]["active"], false);
    assert_eq!(reinstalled["enabled_for_install"], false);
    assert_eq!(reinstalled["enabled_topics"], json!([]));
    assert_eq!(reinstalled["disabled_topics"], json!([]));
    assert_eq!(reinstalled["secrets"][0]["secret_id"], Value::Null);
    let (status, defaults) = fixture.request("GET", settings, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{defaults}");
    assert_eq!(defaults["values"]["loud"], false);

    let held_uri = format!("/api/secrets/{}", held["id"].as_str().unwrap());
    assert_eq!(
        fixture.request("GET", &held_uri, Value::Null).await.0,
        StatusCode::OK
    );
    assert!(
        fixture
            .state
            .plugins
            .plugins_root()
            .join("greeter/1/plugin.js")
            .is_file()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn removing_a_shipped_plugin_is_refused() {
    let fixture = fixture().await;
    crate::shipped_plugins::regenerate(fixture.root.path())
        .await
        .unwrap();
    fixture
        .state
        .plugins
        .install_shipped(
            &crate::shipped_plugins::root(fixture.root.path()),
            &["context-program"],
            &[],
        )
        .await;
    let (status, refusal) = fixture
        .request("DELETE", "/api/plugins/context-program", Value::Null)
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refusal}");
    assert!(refusal.to_string().contains("shipped"), "{refusal}");
    assert!(fixture.state.plugins.summary("context-program").is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_removal_without_an_audit_record_rolls_back() {
    let fixture = fixture().await;
    assert_eq!(fixture.install(None).await.0, StatusCode::OK);
    fixture.storage.with_conn(|conn| conn.execute_batch(
        "CREATE TEMP TRIGGER refuse_removal BEFORE INSERT ON audit_events
         WHEN NEW.event_kind = 'plugin_removed' BEGIN SELECT RAISE(ABORT, 'audit unavailable'); END;",
    )).await.unwrap();

    let (status, body) = fixture
        .request("DELETE", "/api/plugins/greeter", Value::Null)
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(fixture.serves_greeting(None).await);
    fixture.state.plugins.load().await.unwrap();
    assert!(fixture.serves_greeting(None).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_install_whose_enablement_cannot_be_recorded_rolls_back() {
    let fixture = fixture().await;
    fixture.storage.with_conn(|conn| conn.execute_batch(
        "CREATE TEMP TRIGGER refuse_enablement BEFORE INSERT ON audit_events
         WHEN NEW.event_kind = 'plugin_enabled' BEGIN SELECT RAISE(ABORT, 'audit unavailable'); END;",
    )).await.unwrap();

    let (status, _) = fixture.install(None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, list) = fixture.request("GET", "/api/plugins", Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(list["plugins"], json!([]));
    assert!(fixture.plugin_events().await.is_empty());
    assert!(!fixture.root.path().join("plugins/greeter/1").exists());

    assert_eq!(
        fixture.install(Some(json!({"scope": "unchanged"}))).await.0,
        StatusCode::OK
    );
    let (status, _) = fixture
        .request(
            "PUT",
            "/api/plugins/greeter/enablement",
            json!({"enabled": false}),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = fixture.install(None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    fixture.state.plugins.load().await.unwrap();
    let summary = fixture.state.plugins.summary("greeter").unwrap();
    assert_eq!(summary.revision, 1);
    assert!(!summary.enabled_for_install);
    let events = fixture.plugin_events().await;
    assert_eq!(
        events["plugin_disabled"].1["enablement_changes"][0],
        json!({
            "scope": "install", "topic_id": null, "label": "Enabled for the install",
            "enabled": false, "prior_enabled": null,
        })
    );

    fixture
        .storage
        .with_conn(|conn| conn.execute_batch("DROP TRIGGER refuse_enablement;"))
        .await
        .unwrap();
    let (status, summary) = fixture.install(None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(summary["revision"], 2);
    assert_eq!(summary["enabled_for_install"], true);
    let events = fixture.storage.list_audit_events().await.unwrap();
    let enabled = events
        .iter()
        .find(|event| event.event_kind == "plugin_enabled")
        .unwrap();
    assert_eq!(
        enabled.metadata["enablement_changes"][0]["prior_enabled"],
        false
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_shipped_install_rolls_back_if_its_default_enablement_cannot_be_audited() {
    let fixture = fixture().await;
    crate::shipped_plugins::regenerate(fixture.root.path())
        .await
        .unwrap();
    fixture.storage.with_conn(|conn| conn.execute_batch(
        "CREATE TEMP TRIGGER refuse_enablement BEFORE INSERT ON audit_events
         WHEN NEW.event_kind = 'plugin_enabled' BEGIN SELECT RAISE(ABORT, 'audit unavailable'); END;",
    )).await.unwrap();
    let packages = crate::shipped_plugins::root(fixture.root.path());
    let names = ["context-program"];
    let installed = fixture
        .state
        .plugins
        .install_shipped(&packages, &names, &[])
        .await;
    assert!(installed.is_empty());
    assert!(
        fixture
            .storage
            .list_plugin_revisions()
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        fixture
            .storage
            .list_plugin_enablement()
            .await
            .unwrap()
            .is_empty()
    );
    assert!(fixture.plugin_events().await.is_empty());
    assert!(fixture.state.plugins.summary(names[0]).is_none());

    fixture
        .storage
        .with_conn(|conn| conn.execute_batch("DROP TRIGGER refuse_enablement;"))
        .await
        .unwrap();
    let installed = fixture
        .state
        .plugins
        .install_shipped(&packages, &names, &[])
        .await;
    assert_eq!(installed.len(), 1);
    assert!(installed[0].enabled_for_install);
    let events = fixture.plugin_events().await;
    assert_eq!(
        events["plugin_installed"].1["enablement_changes"],
        events["plugin_enabled"].1["enablement_changes"],
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn preview_reports_controls_without_installing_or_sending_code() {
    let fixture = fixture().await;
    let dir = fixture.package();
    let manifest = format!(
        r#"variant_of = ["web_actions.copy_message"]
{MANIFEST}
[provides.web_actions]
copy_message = "AGFzbQEAAAA="
"#
    );
    std::fs::write(dir.join("plugin.toml"), manifest).unwrap();
    let body = json!({"source_path": dir});
    let (status, preview) = fixture
        .request("POST", "/api/plugins/package/controls", body.clone())
        .await;
    assert_eq!(status, StatusCode::OK, "{preview}");
    assert_eq!(preview["name"], "greeter");
    assert_eq!(
        preview["web_actions"],
        json!([{
            "name": "copy_message",
            "label": "Copy message",
            "installation_choice": "Swage’s built-in control",
            "topic_choice": null
        }])
    );
    assert_eq!(preview["reply_controls"], json!([]));
    assert!(!preview.to_string().contains("AGFzbQEAAAA="));
    assert!(fixture.plugin_events().await.is_empty());
    assert!(
        fixture
            .state
            .plugins
            .list()
            .await
            .unwrap()
            .plugins
            .is_empty()
    );

    let topic = fixture
        .state
        .topic_store
        .get(fixture.topic)
        .await
        .unwrap()
        .unwrap();
    let dir = topic.location().data_dir(fixture.root.path());
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("config.toml"),
        r#"
[experimentation.locations."web_actions.copy_message"]
forced_variant = "greeter"
"#,
    )
    .unwrap();
    // The topic chosen on the page is answered for whatever the install
    // enables: for the whole installation the plugin serves there, and with
    // enablement left alone a plugin not yet on anywhere does not.
    let mut body = body;
    body["shown_topic_id"] = json!(fixture.topic);
    let (_, for_install) = fixture
        .request("POST", "/api/plugins/package/controls", body.clone())
        .await;
    assert_eq!(
        for_install["web_actions"][0]["topic_choice"],
        "plugin greeter"
    );
    body["enable"] = json!({"scope":"unchanged"});
    let (_, unchanged) = fixture
        .request("POST", "/api/plugins/package/controls", body.clone())
        .await;
    assert_eq!(
        unchanged["web_actions"][0]["topic_choice"],
        "plugin greeter, which is switched off in this topic. \
         Swage’s built-in control serves until that plugin can"
    );
    body.as_object_mut().unwrap().remove("shown_topic_id");
    body["enable"] = json!({"scope":"topic","topic_id":fixture.topic});
    let (status, scoped) = fixture
        .request("POST", "/api/plugins/package/controls", body.clone())
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(scoped["web_actions"][0]["topic_choice"], "plugin greeter");
    let (status, installed) = fixture.request("POST", "/api/plugins", body).await;
    assert_eq!(status, StatusCode::OK, "{installed}");
    assert_eq!(installed["provides"]["web_actions"], scoped["web_actions"]);
    let (status, enabled) = fixture
        .request(
            "PUT",
            "/api/plugins/greeter/enablement",
            json!({"topic_id":fixture.topic,"enabled":false}),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    // Switched off, the plugin no longer serves the control the topic names
    // it for: the page says whose the control is meanwhile, and why.
    let waiting = "plugin greeter, which is switched off in this topic. \
                   Swage’s built-in control serves until that plugin can";
    assert_eq!(
        enabled["provides"]["web_actions"][0]["topic_choice"],
        waiting
    );
    let url = format!("/api/plugins?topic_id={}", fixture.topic);
    let (_, listed) = fixture.request("GET", &url, Value::Null).await;
    assert_eq!(
        listed["plugins"][0]["provides"]["web_actions"],
        enabled["provides"]["web_actions"]
    );
    // The preview of a new revision answers for the topic as it would
    // stand after the install, which switches the plugin on there again.
    let (_, again) = fixture
        .request(
            "POST",
            "/api/plugins/package/controls",
            json!({"source_path": fixture.root.path().join("greeter"), "enable": {"scope":"topic","topic_id":fixture.topic}}),
        )
        .await;
    assert_eq!(again["web_actions"][0]["topic_choice"], "plugin greeter");
    std::fs::write(dir.join("config.toml"), "invalid = [").unwrap();
    let (_, listed) = fixture.request("GET", &url, Value::Null).await;
    let action = &listed["plugins"][0]["provides"]["web_actions"][0];
    assert_eq!(action["installation_choice"], "Swage’s built-in control");
    assert!(action["topic_choice"].is_null());
}

const OFFERS_COPY: &str = r#"variant_of = ["web_actions.copy_message"]
"#;
const OFFERS_BOTH: &str = r#"variant_of = ["web_actions.copy_message", "web_actions.download_transcript"]
"#;

fn offer_controls(dir: &std::path::Path, variant_of: &str, actions: &[&str]) {
    let mut manifest = format!("{variant_of}{MANIFEST}\n[provides.web_actions]\n");
    for action in actions {
        manifest.push_str(&format!("{action} = \"AGFzbQEAAAA=\"\n"));
    }
    std::fs::write(dir.join("plugin.toml"), manifest).unwrap();
}

impl Fixture {
    /// What the Plugins page shows of the package at `dir` before an
    /// install, with `topic` chosen on the page.
    async fn preview(&self, dir: &std::path::Path, topic: Option<Uuid>) -> Value {
        let (status, preview) = self
            .request(
                "POST",
                "/api/plugins/package/controls",
                json!({"source_path": dir, "shown_topic_id": topic}),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{preview}");
        preview
    }

    /// Install the package at `dir` as the page does once `shown` has been
    /// on screen.
    async fn install_shown(
        &self,
        dir: &std::path::Path,
        topic: Option<Uuid>,
        shown: &Value,
    ) -> (StatusCode, Value) {
        self.request(
            "POST",
            "/api/plugins",
            json!({"source_path": dir, "shown_topic_id": topic, "shown": shown}),
        )
        .await
    }

    /// Settings of the topic's own, as the person writes them.
    async fn topic_settings(&self, settings: &str) {
        let topic = self
            .state
            .topic_store
            .get(self.topic)
            .await
            .unwrap()
            .unwrap();
        let dir = topic.location().data_dir(self.root.path());
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("config.toml"), settings).unwrap();
    }

    async fn installed_names(&self) -> Vec<String> {
        let listed = self.state.plugins.list().await.unwrap();
        listed
            .plugins
            .into_iter()
            .map(|plugin| plugin.name)
            .collect()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_package_that_changed_since_its_controls_were_shown_is_not_installed_unseen() {
    let fixture = fixture().await;
    let dir = fixture.package();
    offer_controls(&dir, OFFERS_COPY, &["copy_message"]);
    let shown = fixture.preview(&dir, None).await;
    assert_eq!(shown["web_actions"].as_array().unwrap().len(), 1);

    // The package gains a control between the look and the install.
    offer_controls(&dir, OFFERS_BOTH, &["copy_message", "download_transcript"]);
    let (status, refused) = fixture.install_shown(&dir, None, &shown).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    let message = refused["message"].as_str().unwrap_or_default();
    assert!(message.contains("Download transcript"), "{refused}");
    assert!(!message.contains("Copy message"), "{refused}");
    assert!(fixture.installed_names().await.is_empty());
    assert!(fixture.plugin_events().await.is_empty());

    // Having seen both, the person installs what is there.
    let seen = fixture.preview(&dir, None).await;
    let (status, installed) = fixture.install_shown(&dir, None, &seen).await;
    assert_eq!(status, StatusCode::OK, "{installed}");

    // One that loses a control it was shown with is held back the same way.
    offer_controls(&dir, OFFERS_COPY, &["copy_message"]);
    let (status, refused) = fixture.install_shown(&dir, None, &seen).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    let listed = fixture.state.plugins.list().await.unwrap();
    assert_eq!(listed.plugins[0].revision, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_package_that_comes_to_serve_a_control_under_another_name_is_not_installed_unseen() {
    let fixture = fixture().await;
    fixture
        .topic_settings(
            r#"
[experimentation.locations."web_actions.copy_message"]
forced_variant = "pinned"
"#,
        )
        .await;
    let dir = fixture.package();
    offer_controls(&dir, OFFERS_COPY, &["copy_message"]);
    let topic = Some(fixture.topic);
    let shown = fixture.preview(&dir, topic).await;
    assert_eq!(
        shown["web_actions"][0]["topic_choice"],
        "plugin pinned, which is not installed. \
         Swage’s built-in control serves until that plugin can",
        "the person is shown a package that takes nothing over"
    );

    // The directory comes to hold the plugin the topic's settings name. It
    // offers the same control, and would now serve it.
    let manifest = std::fs::read_to_string(dir.join("plugin.toml")).unwrap();
    assert!(manifest.contains(r#"name = "greeter""#));
    std::fs::write(
        dir.join("plugin.toml"),
        manifest.replace(r#"name = "greeter""#, r#"name = "pinned""#),
    )
    .unwrap();
    let (status, refused) = fixture.install_shown(&dir, topic, &shown).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    let message = refused["message"].as_str().unwrap_or_default();
    assert!(message.contains("plugin pinned"), "{refused}");
    assert!(message.contains("plugin greeter"), "{refused}");
    assert!(fixture.installed_names().await.is_empty());

    // Shown what is there now, the person can agree to it.
    let seen = fixture.preview(&dir, topic).await;
    assert_eq!(seen["web_actions"][0]["topic_choice"], "plugin pinned");
    let (status, installed) = fixture.install_shown(&dir, topic, &seen).await;
    assert_eq!(status, StatusCode::OK, "{installed}");
    assert_eq!(fixture.installed_names().await, ["pinned"]);
}

/// A package named `name` that puts a **Clip** button under a reply:
/// shared with any other package that does, or its own.
fn clip_package(root: &std::path::Path, name: &str, shared: bool) -> PathBuf {
    let dir = root.join(name);
    std::fs::create_dir_all(&dir).unwrap();
    let variant_of = if shared {
        "variant_of = [\"reply_controls.clip\"]"
    } else {
        ""
    };
    std::fs::write(
        dir.join("plugin.toml"),
        format!(
            r#"
name = "{name}"
version = "1"
description = "Clips a reply."
script = "plugin.js"
{variant_of}
[[provides.reply_controls]]
name = "clip"
label = "Clip"
"#
        ),
    )
    .unwrap();
    std::fs::write(
        dir.join("plugin.js"),
        r#"swage.provide.replyControl("clip", () => ({ message: "Clipped" }));"#,
    )
    .unwrap();
    dir
}

impl Fixture {
    /// The buttons a conversation newly opened in the topic is given under
    /// a reply, by label.
    async fn buttons_in_a_new_conversation(&self) -> Vec<String> {
        let session = self
            .storage
            .create_session(swage_storage::fixtures::new_session(self.topic))
            .await
            .unwrap();
        let uri = format!("/api/conversations/{}/reply-controls", session.id);
        let (status, offers) = self.request("GET", &uri, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{offers}");
        offers["controls"]
            .as_array()
            .unwrap()
            .iter()
            .map(|offer| offer["control"]["label"].as_str().unwrap().to_owned())
            .collect()
    }

    /// What the list says of `plugin`'s **Clip** button, for the
    /// installation and for the topic.
    async fn clip_account(&self, plugin: &str) -> (Value, Value) {
        let url = format!("/api/plugins?topic_id={}", self.topic);
        let (_, listed) = self.request("GET", &url, Value::Null).await;
        let plugin = listed["plugins"]
            .as_array()
            .unwrap()
            .iter()
            .find(|listed| listed["name"] == plugin)
            .unwrap_or_else(|| panic!("{plugin} is listed"));
        let button = &plugin["provides"]["reply_controls"][0];
        assert_eq!(button["label"], "Clip");
        (
            button["installation_choice"].clone(),
            button["topic_choice"].clone(),
        )
    }

    async fn switch(&self, plugin: &str, topic: Option<Uuid>, enabled: bool) -> Value {
        let (status, summary) = self
            .request(
                "PUT",
                &format!("/api/plugins/{plugin}/enablement"),
                json!({"topic_id": topic, "enabled": enabled}),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{summary}");
        summary
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_button_two_packages_share_is_accounted_for_as_a_conversation_gets_it() {
    let fixture = fixture().await;
    let topic = Some(fixture.topic);
    let alpha = clip_package(fixture.root.path(), "alpha", true);
    let beta = clip_package(fixture.root.path(), "beta", true);

    // Alone, the package's button is its own to serve.
    let shown = fixture.preview(&alpha, topic).await;
    assert_eq!(
        shown["reply_controls"],
        json!([{
            "name": "clip",
            "label": "Clip",
            "text_label": null,
            "shared": true,
            "installation_choice": "plugin alpha",
            "topic_choice": "plugin alpha",
        }])
    );
    let (status, installed) = fixture.install_shown(&alpha, topic, &shown).await;
    assert_eq!(status, StatusCode::OK, "{installed}");

    // A second package with the same button competes for it, and the
    // person is shown that before it is installed.
    let draw = "a draw for each conversation between plugin alpha, plugin beta";
    let shown = fixture.preview(&beta, topic).await;
    assert_eq!(shown["reply_controls"][0]["installation_choice"], draw);
    assert_eq!(shown["reply_controls"][0]["topic_choice"], draw);
    let (status, installed) = fixture.install_shown(&beta, topic, &shown).await;
    assert_eq!(status, StatusCode::OK, "{installed}");
    for plugin in ["alpha", "beta"] {
        assert_eq!(
            fixture.clip_account(plugin).await,
            (json!(draw), json!(draw)),
            "each package's entry gives the one account of the shared button"
        );
    }
    assert_eq!(fixture.buttons_in_a_new_conversation().await, ["Clip"]);

    // A package shown keeping its button to itself, which then comes to
    // share it, would compete for the button the two already serve. The
    // person has not seen that, so it is not installed.
    let gamma = clip_package(fixture.root.path(), "gamma", false);
    let shown = fixture.preview(&gamma, topic).await;
    assert_eq!(shown["reply_controls"][0]["topic_choice"], "plugin gamma");
    clip_package(fixture.root.path(), "gamma", true);
    let (status, refused) = fixture.install_shown(&gamma, topic, &shown).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert!(refused["message"].as_str().unwrap().contains("Clip"));
    assert_eq!(fixture.installed_names().await, ["alpha", "beta"]);

    // The topic's settings name one of them.
    fixture
        .topic_settings(
            r#"
[experimentation.locations."reply_controls.clip"]
forced_variant = "beta"
"#,
        )
        .await;
    assert_eq!(
        fixture.clip_account("alpha").await,
        (json!(draw), json!("plugin beta"))
    );
    assert_eq!(fixture.buttons_in_a_new_conversation().await, ["Clip"]);

    // Switched off there, the plugin named serves nothing, and nothing
    // stands in for it: the account says so, and a conversation has no
    // button.
    let waiting = "plugin beta, which is switched off in this topic. \
                   No button is shown until that plugin can serve";
    let switched = fixture.switch("beta", topic, false).await;
    assert_eq!(
        switched["provides"]["reply_controls"][0]["topic_choice"],
        waiting
    );
    assert_eq!(fixture.clip_account("alpha").await.1, waiting);
    assert!(fixture.buttons_in_a_new_conversation().await.is_empty());

    // With no choice to be made in the topic, the first by name serves.
    fixture
        .topic_settings(
            r#"
[experimentation.locations."reply_controls.clip"]
enabled = false
"#,
        )
        .await;
    assert_eq!(fixture.clip_account("beta").await.1, "plugin alpha");
    fixture.switch("beta", topic, true).await;
    assert_eq!(
        fixture.clip_account("beta").await.1,
        "plugin alpha, as the first by name of those that offer this button in this topic: \
         plugin alpha, plugin beta"
    );
    assert_eq!(fixture.buttons_in_a_new_conversation().await, ["Clip"]);

    // Both off in the topic, there is no button, and the account says why.
    fixture.switch("alpha", topic, false).await;
    fixture.switch("beta", topic, false).await;
    assert_eq!(
        fixture.clip_account("alpha").await.1,
        "no button, as no plugin switched on in this topic offers this one"
    );
    assert!(fixture.buttons_in_a_new_conversation().await.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_button_of_a_packages_own_is_accounted_for_beside_one_of_the_same_name() {
    let fixture = fixture().await;
    let topic = Some(fixture.topic);
    for name in ["mine", "yours"] {
        let dir = clip_package(fixture.root.path(), name, false);
        let shown = fixture.preview(&dir, topic).await;
        assert_eq!(
            shown["reply_controls"][0]["topic_choice"],
            format!("plugin {name}")
        );
        let (status, installed) = fixture.install_shown(&dir, topic, &shown).await;
        assert_eq!(status, StatusCode::OK, "{installed}");
    }
    // Neither stands in for the other: a conversation has both.
    assert_eq!(
        fixture.buttons_in_a_new_conversation().await,
        ["Clip", "Clip"]
    );
    assert_eq!(fixture.clip_account("mine").await.1, "plugin mine");

    fixture.switch("mine", None, false).await;
    assert_eq!(
        fixture.clip_account("mine").await,
        (
            json!("no button, as plugin mine is switched off for this installation"),
            json!("no button, as plugin mine is switched off in this topic")
        )
    );
    assert_eq!(fixture.clip_account("yours").await.1, "plugin yours");
    assert_eq!(fixture.buttons_in_a_new_conversation().await, ["Clip"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_record_of_a_turn_names_what_served_a_step_whose_plugin_is_off() {
    let fixture = fixture().await;
    let (status, _) = fixture.install(None).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = fixture
        .request(
            "PUT",
            "/api/plugins/greeter/enablement",
            json!({"enabled": false}),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let session = fixture
        .storage
        .create_session(swage_storage::fixtures::new_session(fixture.topic))
        .await
        .unwrap();
    let turn = Uuid::new_v4();

    // The turn graph names the plugin for the step, as it did before the
    // plugin was switched off.
    let draw = crate::plugin::slot::slot_variant(
        &fixture.state,
        &swage_config::model::ExperimentationConfig::default(),
        "greeting",
        "greeter",
        session.id,
        Some(turn),
        Some(fixture.topic),
    )
    .await;
    let context =
        crate::plugin::slot::slot_context(Some(session.id), "assistant", fixture.root.path());
    let served = crate::plugin::slot::slot_for_draw(
        &fixture.state,
        &draw,
        &context,
        Some(fixture.topic),
        Some("Swage’s own"),
    )
    .await;
    assert!(served.is_err(), "a plugin that is off serves nothing");

    let record: Vec<_> = fixture
        .storage
        .list_audit_events_by_session(session.id)
        .await
        .unwrap()
        .into_iter()
        .filter(|event| event.entity_id == "slot.greeting")
        .collect();
    assert!(
        record
            .iter()
            .all(|event| !event.summary.contains("served by variant 'greeter'")),
        "nothing says the plugin served: {record:?}"
    );
    let told: Vec<_> = record
        .iter()
        .filter(|event| event.event_kind == "variant_not_served")
        .collect();
    assert_eq!(told.len(), 1, "{record:?}");
    assert_eq!(told[0].metadata["variant"], "greeter");
    assert_eq!(told[0].metadata["served_by"], "Swage’s own");
    assert_eq!(told[0].metadata["turn_id"], turn.to_string());
    assert!(
        told[0].summary.contains("Swage’s own"),
        "{}",
        told[0].summary
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn install_rechecks_the_name_when_the_copy_is_taken() {
    change_before_copy(true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn install_rechecks_the_settings_when_the_copy_is_taken() {
    change_before_copy(false).await;
}

async fn change_before_copy(rename: bool) {
    let f = fixture().await;
    let dir = f.package();
    offer_controls(&dir, OFFERS_COPY, &["copy_message"]);
    let mut body = json!({"source_path": dir});
    if !rename {
        body["shown_topic_id"] = json!(f.topic);
        body["shown"] = f.preview(&dir, Some(f.topic)).await;
    }
    let (reading, resume) = crate::settings::config_write_pause::before_write(dir.clone());
    let change = async {
        reading.await.unwrap();
        if rename {
            let path = dir.join("plugin.toml");
            let text = std::fs::read_to_string(&path).unwrap();
            std::fs::write(path, text.replace("greeter", "replacement")).unwrap();
        } else {
            f.topic_settings("[experimentation.locations.\"web_actions.copy_message\"]\nforced_variant = \"greeter\"\n").await;
        }
        resume.send(()).unwrap();
    };
    let ((status, answer), ()) = tokio::join!(f.request("POST", "/api/plugins", body), change);
    assert!(status.is_client_error(), "rename {rename}: {answer}");
    assert!(f.installed_names().await.is_empty());
    assert!(f.plugin_events().await.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn the_page_agrees_to_the_program_even_where_no_control_changes() {
    let f = fixture().await;
    let dir = f.package();
    let shown = f.preview(&dir, None).await;
    std::fs::write(dir.join("helper.js"), "function helper() {}").unwrap();
    let (status, reply) = f.install_shown(&dir, None, &shown).await;
    assert_eq!(status, StatusCode::CONFLICT, "{reply}");
    assert!(f.plugin_events().await.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn the_preview_distinguishes_a_shared_button() {
    let f = fixture().await;
    let dir = clip_package(f.root.path(), "greeter", false);
    let private = f.preview(&dir, None).await;
    clip_package(f.root.path(), "greeter", true);
    let shared = f.preview(&dir, None).await;
    assert_ne!(private["reply_controls"], shared["reply_controls"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_preview_accounts_for_dropped_controls() {
    let f = fixture().await;
    let dir = clip_package(f.root.path(), "greeter", true);
    let shared = f.preview(&dir, None).await;
    assert_eq!(f.install_shown(&dir, None, &shared).await.0, StatusCode::OK);
    let dir = f.package();
    offer_controls(&dir, OFFERS_COPY, &["copy_message"]);
    let replacing = f.preview(&dir, None).await;
    assert_eq!(replacing["removed_reply_controls"][0]["label"], "Clip");
    assert_eq!(
        f.install_shown(&dir, None, &replacing).await.0,
        StatusCode::OK
    );
    let shown = f.preview(&f.package(), None).await;
    assert_eq!(shown["removed_web_actions"][0]["label"], "Copy message");
    assert_eq!(
        shown["removed_web_actions"][0]["installation_choice"],
        "Swage’s built-in control"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_process_rebuild_needs_a_new_preview_and_the_record_identifies_its_copy() {
    use std::os::unix::fs::PermissionsExt;
    let f = fixture().await;
    let dir = f.package();
    std::fs::write(
        dir.join("plugin.toml"),
        r#"
name = "greeter"
version = "1"
description = "Greets the person."
[process]
command = "greet"
[[provides.tools]]
name = "greet"
description = "Greet someone."
parameters = { type = "object" }
"#,
    )
    .unwrap();
    let command = dir.join("greet");
    std::fs::write(&command, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&command, std::fs::Permissions::from_mode(0o755)).unwrap();
    let shown = f.preview(&dir, None).await;
    std::fs::write(&command, "#!/bin/sh\nexit 1\n").unwrap();
    let (status, response) = f.install_shown(&dir, None, &shown).await;
    assert_eq!(status, StatusCode::CONFLICT, "{response}");
    let fresh = f.preview(&dir, None).await;
    assert_ne!(fresh["package_digest"], shown["package_digest"]);
    let (status, response) = f.install_shown(&dir, None, &fresh).await;
    assert_eq!(status, StatusCode::OK, "{response}");
    let events = f.plugin_events().await;
    let installed = &events["plugin_installed"].1;
    assert_eq!(installed["package_digest"], fresh["package_digest"]);
    let root = std::path::Path::new(installed["install_dir"].as_str().unwrap());
    assert_eq!(
        std::fs::read(root.join("greet")).unwrap(),
        std::fs::read(command).unwrap()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_button_with_a_new_label_is_still_available_in_the_preview_topic() {
    let f = fixture().await;
    let dir = clip_package(f.root.path(), "greeter", true);
    let shown = f.preview(&dir, None).await;
    assert_eq!(f.install_shown(&dir, None, &shown).await.0, StatusCode::OK);
    let path = dir.join("plugin.toml");
    let text = std::fs::read_to_string(&path).unwrap();
    std::fs::write(path, text.replace("Clip", "Keep")).unwrap();
    let upgrade = f.preview(&dir, Some(f.topic)).await;
    assert_eq!(upgrade["removed_reply_controls"], json!([]));
    assert_eq!(upgrade["reply_controls"][0]["label"], "Keep");
    assert_eq!(
        upgrade["reply_controls"][0]["topic_choice"],
        "plugin greeter"
    );
    assert_eq!(upgrade["controls_topic_id"], json!(f.topic));
    assert_eq!(
        f.install_shown(&dir, None, &upgrade).await.0,
        StatusCode::CONFLICT
    );
}

fn placement(revision: u32) -> swage_config::ProviderCallPlacement {
    swage_config::ProviderCallPlacement {
        wrappers: vec![swage_config::PlacedWrapper {
            plugin: "greeter".into(),
            wrapper: "check".into(),
            revision,
        }],
    }
}

fn wrapper_package(f: &Fixture) -> PathBuf {
    let dir = f.package();
    std::fs::write(
        dir.join("plugin.toml"),
        r#"
name = "greeter"
version = "1"
description = "Checks requests."
script = "plugin.js"
[[provides.provider_wrappers]]
name = "check"
"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("plugin.js"),
        r#"swage.provide.providerWrapper("check", { request() { return { action: "continue" }; } });"#,
    )
    .unwrap();
    dir
}

#[tokio::test(flavor = "multi_thread")]
async fn an_upgrade_can_block_live_calls_and_restore_the_saved_placement() {
    use crate::plugin::provider_wrapper::InstallCallWrapper;

    let mut f = fixture().await;
    let dir = wrapper_package(&f);
    let shown = f.preview(&dir, None).await;
    assert_eq!(f.install_shown(&dir, None, &shown).await.0, StatusCode::OK);
    f.state
        .place_provider_wrappers(InstallCallWrapper::for_placement(placement(1)).unwrap());
    placement(2).save(f.root.path()).unwrap();
    let upgrade = f.preview(&dir, None).await;
    let effects = &upgrade["provider_call_effects"];
    let live = effects[0].as_str().unwrap();
    assert!(
        live.contains("immediately") && live.contains("stop all"),
        "{live}"
    );
    assert!(
        live.contains("check") && live.contains("revision 1"),
        "{live}"
    );
    let saved = effects[1].as_str().unwrap();
    assert!(
        saved.contains("restart") && saved.contains("available"),
        "{saved}"
    );

    // Even a package which no longer declares wrappers affects this placement.
    let withdrawn = f.preview(&f.package(), None).await;
    assert_eq!(withdrawn["provider_wrappers"], json!([]));
    assert_eq!(withdrawn["provider_call_effects"][0], live);
    let dir = wrapper_package(&f);
    placement(1).save(f.root.path()).unwrap();
    assert_eq!(
        f.install_shown(&dir, None, &upgrade).await.0,
        StatusCode::CONFLICT
    );
    assert_eq!(f.state.plugins.summary("greeter").unwrap().revision, 1);
    let fresh = f.preview(&dir, None).await;
    assert_eq!(f.install_shown(&dir, None, &fresh).await.0, StatusCode::OK);
    let listed = super::list(&f.state).await.unwrap();
    assert!(listed.provider_calls.wrappers[0].problem.is_some());
}

/// The caller can go away while the blocking thread still has the copied
/// package. It must see the stop even though nothing can await its result.
#[tokio::test(flavor = "multi_thread")]
async fn dropping_an_inspection_stops_the_file_work_it_started() {
    let f = fixture().await;
    let source = f.package();
    let (ready, reading) = tokio::sync::oneshot::channel();
    let (resume, wait) = std::sync::mpsc::channel();
    let (finished, outcome) = tokio::sync::oneshot::channel();
    let inspection = tokio::spawn(super::package_work(move |stopped| {
        let package = swage_plugin::read_package(&source).unwrap();
        ready.send(()).unwrap();
        wait.recv_timeout(crate::test_support::HANG_BOUND).unwrap();
        let compared = super::digest(&package, stopped);
        finished.send(compared).unwrap();
        Ok(())
    }));
    reading.await.unwrap();
    inspection.abort();
    assert!(inspection.await.unwrap_err().is_cancelled());
    resume.send(()).unwrap();
    let result = outcome.await.unwrap();
    assert!(result.is_err(), "the inspection ran to completion");
}

#[tokio::test(flavor = "multi_thread")]
async fn restoring_one_wrapper_does_not_clear_another_placements_block() {
    use crate::plugin::provider_wrapper::InstallCallWrapper;

    let mut f = fixture().await;
    let mut list = placement(1);
    list.wrappers.push(swage_config::PlacedWrapper {
        plugin: "missing".into(),
        wrapper: "other".into(),
        revision: 1,
    });
    list.save(f.root.path()).unwrap();
    f.state
        .place_provider_wrappers(InstallCallWrapper::for_placement(list).unwrap());
    let dir = wrapper_package(&f);
    let shown = f.preview(&dir, None).await;
    let live = shown["provider_call_effects"][0].as_str().unwrap();
    assert!(
        live.contains("still stop") && live.contains("missing"),
        "{live}"
    );
    assert!(
        live.contains("check") && live.contains("become available"),
        "{live}"
    );
    assert_eq!(f.install_shown(&dir, None, &shown).await.0, StatusCode::OK);
    let listed = super::list(&f.state).await.unwrap();
    assert!(listed.provider_calls.wrappers[0].problem.is_none());
    assert!(listed.provider_calls.wrappers[1].problem.is_some());
}
