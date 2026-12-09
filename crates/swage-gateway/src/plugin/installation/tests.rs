//! `POST /api/plugins` installs and enables in one request — for the whole
//! install by default, for one topic, or not at all — and every plugin it
//! answers with carries what became of the placements its package declares.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use swage_storage::store::{AuditStore, Storage, TopicStore};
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
    let (status, summary) = fixture.install(None).await;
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
    assert_eq!(
        events["plugin_enabled"].1,
        json!({"topic_id": null, "enabled": true})
    );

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
        events["plugin_enabled"].1,
        json!({"topic_id": fixture.topic, "enabled": true})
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
