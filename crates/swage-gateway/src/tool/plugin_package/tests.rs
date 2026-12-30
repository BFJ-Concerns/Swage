//! The plugin tool as an agent calls it: listing, installing (enabled in
//! the same call, by default where the conversation is), enabling and
//! disabling, each change held for the person's approval with what it
//! would bring in, recorded against the calling session, and a package
//! installed this way placing its steps with no further step.

use std::path::PathBuf;
use std::sync::Arc;

use serde_json::{Value, json};
use swage_core::ToolError;
use swage_protocol::client::permission::PermissionPreset;
use swage_protocol::client::plugin::SetPluginSecretBinding;
use swage_protocol::client::question::{
    LocationAccess, QuestionSubject, RememberedAnswer, RememberedFor,
};
use swage_protocol::client::turn_graph::PlacementSource;
use swage_storage::store::{ApprovalStore, AuditStore, SessionStore, Storage, TopicStore};
use swage_storage::{NewTopic, SqliteStorage};
use swage_tool::context::MockToolContext;
use swage_tool::session_policy::{SessionPolicy, TurnAttendance, TurnCallPolicy};
use uuid::Uuid;

use super::{NAME, PluginPackageTool};
use crate::config_change::ConfigChangeCaller;
use crate::state::AppState;
use crate::tool::{Tool, ToolDispatcher};
use crate::tool_executor::GatewayToolContext;

const MANIFEST: &str = r#"
name = "greeter"
version = "1.0.0"
description = "Greets the person."
script = "plugin.js"
grants = ["tools"]
[[provides.tools]]
name = "greet"
description = "Greet someone."
parameters = { type = "object", properties = { name = { type = "string" } } }
[[provides.slots]]
name = "greeting"
[[graph.steps]]
id = "greeting"
slot = "context_program"
position = "after"
"#;

const SCRIPT: &str = r#"
swage.provide.tool("greet", (args) => ({ text: `Hello, ${args.name}` }));
swage.provide.slot("greeting", (value) => value);
"#;

struct Fixture {
    root: tempfile::TempDir,
    state: AppState,
    storage: Arc<SqliteStorage>,
    topic: Uuid,
    /// A session in `topic`.
    in_topic: Uuid,
    /// A session in the general scope, outside any topic.
    general: Uuid,
}

async fn fixture() -> Fixture {
    let root = tempfile::tempdir().unwrap();
    let storage = Arc::new(SqliteStorage::in_memory().unwrap());
    let general_topic = storage.general_scope().await.unwrap();
    let topic = TopicStore::create(
        storage.as_ref(),
        NewTopic {
            name: "Garden".into(),
            slug: "garden".into(),
        },
    )
    .await
    .unwrap();
    let in_topic = storage
        .create_session(swage_storage::fixtures::new_session(topic.id))
        .await
        .unwrap()
        .id;
    let general = storage
        .create_session(swage_storage::fixtures::new_session(general_topic.id))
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
        topic: topic.id,
        in_topic,
        general,
    }
}

impl Fixture {
    /// A calling context whose working place holds the packages.
    fn context(&self, session: Uuid) -> MockToolContext {
        MockToolContext {
            working_directory: self.root.path().to_owned(),
            ..MockToolContext::new("gateway", session.to_string())
        }
    }

    fn package(&self) -> PathBuf {
        let dir = self.root.path().join("packages").join("greeter");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("plugin.toml"), MANIFEST).unwrap();
        std::fs::write(dir.join("plugin.js"), SCRIPT).unwrap();
        dir
    }

    /// A dispatcher holding the tool in a sandboxed turn of a session that
    /// reviews calls, with a person there to answer.
    fn reviewed(&self) -> ToolDispatcher {
        ToolDispatcher::allow_all([Arc::new(PluginPackageTool) as Arc<dyn Tool>]).with_call_policy(
            TurnCallPolicy {
                session: SessionPolicy {
                    preset: PermissionPreset::Workspace,
                    ask_before_changes: false,
                    sandbox_enabled: true,
                    skip_questions: false,
                    allow_unanswered_unattended: false,
                },
                attendance: TurnAttendance::Attended,
                sandboxed: true,
            },
        )
    }

    async fn call(&self, session: Uuid, params: Value) -> Result<Value, ToolError> {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let base = self.context(session);
        let ctx = GatewayToolContext::new(&base, tx, self.storage.clone())
            .with_app_state(Some(self.state.clone()))
            .with_call_admission(Default::default());
        let dispatcher = self.reviewed();
        let params = PluginPackageTool.normalise_call(params);
        match dispatcher
            .dispatch(NAME, params.clone(), &ctx, "gateway")
            .await
        {
            Ok(output) => Ok(output.result),
            // The person approves: the call runs as it was asked.
            Err(ToolError::RequiresApproval { call }) => dispatcher
                .dispatch_approved(NAME, call.arguments, &ctx, "gateway")
                .await
                .map(|output| output.result),
            Err(error) => Err(error),
        }
    }

    /// The plugin events recorded against `session`, by kind, each kind
    /// once: the order they were recorded in is not what is checked.
    async fn plugin_events(&self, session: Uuid) -> std::collections::BTreeMap<String, Value> {
        let events: Vec<_> = self
            .storage
            .list_audit_events_by_session(session)
            .await
            .unwrap()
            .into_iter()
            .filter(|event| event.entity_kind == "plugin")
            .map(|event| (event.event_kind, event.metadata))
            .collect();
        let count = events.len();
        let by_kind: std::collections::BTreeMap<_, _> = events.into_iter().collect();
        assert_eq!(by_kind.len(), count, "each kind is recorded once");
        by_kind
    }

    async fn plugin_event_kinds(&self, session: Uuid) -> Vec<String> {
        self.plugin_events(session).await.into_keys().collect()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_change_waits_for_approval_and_nothing_happens_without_it() {
    let fixture = fixture().await;
    let source = fixture.package();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let base = fixture.context(fixture.in_topic);
    let ctx = GatewayToolContext::new(&base, tx, fixture.storage.clone())
        .with_app_state(Some(fixture.state.clone()))
        .with_call_admission(Default::default());
    let dispatcher = fixture.reviewed();

    let install = json!({"action": "install", "source_path": source.display().to_string()});
    let held = dispatcher
        .dispatch(NAME, install.clone(), &ctx, "gateway")
        .await;
    assert!(
        matches!(held, Err(ToolError::RequiresApproval { .. })),
        "an install asks the person first: {held:?}"
    );
    assert!(
        fixture
            .state
            .plugins
            .list()
            .await
            .unwrap()
            .plugins
            .is_empty(),
        "nothing is installed while the call waits"
    );
    assert!(fixture.plugin_events(fixture.in_topic).await.is_empty());

    // The question carries what the install would bring in.
    let prompt = dispatcher.approval_prompt(NAME, None, &install, &ctx).await;
    assert!(prompt.starts_with("Approval required to execute tool: plugin_package\n\n"));
    for expected in [
        "Install plugin greeter 1.0.0",
        "It is a new plugin.",
        "Grants: tools",
        "Tools: greet",
        "Places in the turn: step greeting after context_program",
        "Enables it for: the topic \"Garden\"",
    ] {
        assert!(
            prompt.contains(expected),
            "{expected:?} missing from {prompt}"
        );
    }

    // Each call has its own admission. Listing changes nothing and is not held.
    let ctx = ctx.with_call_admission(Default::default());
    let listed = dispatcher
        .dispatch(NAME, json!({"action": "list"}), &ctx, "gateway")
        .await
        .expect("a list runs without a question");
    assert_eq!(listed.result, json!({"plugins": []}));

    // Enabling an installed plugin is held as well.
    let ctx = ctx.with_call_admission(Default::default());
    fixture.call(fixture.in_topic, install).await.unwrap();
    let held = dispatcher
        .dispatch(
            NAME,
            json!({"action": "enable", "plugin": "greeter", "scope": "install"}),
            &ctx,
            "gateway",
        )
        .await;
    assert!(
        matches!(held, Err(ToolError::RequiresApproval { .. })),
        "an enable asks the person first: {held:?}"
    );
    let enable_prompt = dispatcher
        .approval_prompt(
            NAME,
            None,
            &json!({"action": "enable", "plugin": "greeter", "scope": "install"}),
            &ctx,
        )
        .await;
    assert!(
        enable_prompt.contains("Enable plugin greeter 1.0.0 (revision 1) for the whole install")
    );
    assert!(enable_prompt.contains("Places in the turn: step greeting after context_program"));
    assert!(
        !fixture.state.plugins.list().await.unwrap().plugins[0].enabled_for_install,
        "a held enable changes nothing"
    );
}

/// Preparing a question reads the installed set without composing the
/// turn graph, so asking records nothing, even while the composition is
/// stale. Neither does listing the plugins; what next serves the graph
/// composes it and records the change.
#[tokio::test(flavor = "multi_thread")]
async fn asking_and_listing_record_no_placement_change() {
    let fixture = fixture().await;
    let source = fixture.package();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let base = fixture.context(fixture.in_topic);
    let ctx = GatewayToolContext::new(&base, tx, fixture.storage.clone())
        .with_app_state(Some(fixture.state.clone()));
    // Installed and enabled behind the installation service, so the
    // composition the turn graph holds is stale.
    let installed = fixture
        .state
        .plugins
        .install(&source, &[], None)
        .await
        .unwrap();
    fixture
        .state
        .plugins
        .set_enablement(&installed.name, None, true, None)
        .await
        .unwrap();
    let placement_events = || async {
        fixture
            .storage
            .list_audit_events_filtered(swage_storage::model::AuditEventFilter {
                entity_kind: Some("turn_graph".to_owned()),
                event_kind: Some(crate::turn_graph::placement::PLACEMENTS_CHANGED.to_owned()),
                limit: 100,
                ..Default::default()
            })
            .await
            .unwrap()
            .len()
    };
    let before = placement_events().await;

    let dispatcher = fixture.reviewed();
    for call in [
        json!({"action": "install", "source_path": source.display().to_string()}),
        json!({"action": "enable", "plugin": "greeter", "scope": "install"}),
        json!({"action": "disable", "plugin": "greeter", "scope": "install"}),
    ] {
        dispatcher.approval_prompt(NAME, None, &call, &ctx).await;
    }
    assert_eq!(placement_events().await, before, "asking records nothing");

    crate::plugin::installation::list(&fixture.state)
        .await
        .unwrap();
    assert_eq!(placement_events().await, before, "listing records nothing");

    fixture.state.turn_graph.served(None).await;
    assert_eq!(
        placement_events().await,
        before + 1,
        "what next serves the graph records the change"
    );
}

/// A package outside the places the session may read is refused before
/// anything is read or installed, and the refusal tells the agent to open
/// the place with a read first, so the install's own question can show the
/// package. Once the person allows the conversation to read the place, the
/// question shows the package and the install reads it from there. A blank
/// path names no package: it is refused rather than taken as the working
/// directory.
#[tokio::test(flavor = "multi_thread")]
async fn a_package_outside_the_session_s_places_is_refused_until_the_place_is_opened() {
    let fixture = fixture().await;
    let source = fixture.package();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let elsewhere = tempfile::tempdir().unwrap();
    let base = MockToolContext {
        working_directory: elsewhere.path().to_owned(),
        ..MockToolContext::new("gateway", fixture.in_topic.to_string())
    };
    let ctx = GatewayToolContext::new(&base, tx, fixture.storage.clone())
        .with_app_state(Some(fixture.state.clone()));
    let install = json!({"action": "install", "source_path": source.display().to_string()});

    let prompt = fixture
        .reviewed()
        .approval_prompt(NAME, None, &install, &ctx)
        .await;
    assert!(
        prompt.contains("The install will be refused") && !prompt.contains("greeter 1.0.0"),
        "{prompt}"
    );
    let refused = fixture
        .reviewed()
        .dispatch_approved(NAME, install.clone(), &ctx, "gateway")
        .await;
    refused.expect_err("an unopened place is refused");

    let blank = fixture
        .reviewed()
        .dispatch_approved(
            NAME,
            json!({"action": "install", "source_path": "   "}),
            &ctx,
            "gateway",
        )
        .await;
    let refusal = blank.expect_err("a blank path is refused").to_string();
    assert!(
        refusal.contains("must name the package directory"),
        "{refusal}"
    );
    let blank_prompt = fixture
        .reviewed()
        .approval_prompt(
            NAME,
            None,
            &json!({"action": "install", "source_path": "   "}),
            &ctx,
        )
        .await;
    assert!(
        blank_prompt.contains("must name the package directory"),
        "{blank_prompt}"
    );
    assert!(
        fixture
            .state
            .plugins
            .list()
            .await
            .unwrap()
            .plugins
            .is_empty(),
        "nothing is installed from a place the session was not given"
    );

    // The person allows the conversation to read the place.
    fixture
        .storage
        .remember_answer(
            RememberedAnswer {
                subject: QuestionSubject::Location {
                    path: source.canonicalize().unwrap().display().to_string(),
                    access: LocationAccess::Read,
                },
                remembered_for: RememberedFor::Session {
                    session_id: fixture.in_topic,
                },
                leaves_out: Vec::new(),
            },
            None,
        )
        .await
        .unwrap();
    let prompt = fixture
        .reviewed()
        .approval_prompt(NAME, None, &install, &ctx)
        .await;
    assert!(prompt.contains("greeter 1.0.0"), "{prompt}");
    let installed = fixture
        .reviewed()
        .dispatch_approved(NAME, install, &ctx, "gateway")
        .await
        .expect("the opened place is read");
    assert_eq!(installed.result["plugin"]["name"], "greeter");
}

#[tokio::test(flavor = "multi_thread")]
async fn install_enables_where_the_conversation_is_and_places_its_steps_there() {
    let fixture = fixture().await;
    let source = fixture.package().display().to_string();

    let installed = fixture
        .call(
            fixture.in_topic,
            json!({"action": "install", "source_path": source}),
        )
        .await
        .unwrap();
    assert_eq!(
        installed["changed"],
        format!(
            "Installed plugin greeter revision 1 and enabled it for topic {}.",
            fixture.topic
        )
    );
    let plugin = &installed["plugin"];
    assert_eq!(plugin["enabled_for_install"], false);
    assert_eq!(plugin["enabled_topics"], json!([fixture.topic]));
    assert_eq!(plugin["tools"], json!(["greet"]));
    assert_eq!(
        plugin["placements"],
        json!([{
            "placement": {"kind": "step", "id": "greeting", "slot": "context_program", "position": "after"},
            "outcome": {"status": "placed"}
        }])
    );

    // Composed with no further step: the topic's turns run the step, and
    // the general scope's, where the plugin is not enabled, do not.
    let placed_by = |graph: &crate::turn_graph::ActiveGraph| {
        graph
            .graph
            .steps
            .iter()
            .find(|step| step.id == "greeting")
            .and_then(|step| step.placed_by.clone())
    };
    assert_eq!(
        placed_by(&*fixture.state.turn_graph.served(Some(fixture.topic)).await),
        Some(PlacementSource {
            plugin: "greeter".into(),
            revision: 1,
        })
    );
    assert_eq!(
        placed_by(&*fixture.state.turn_graph.served(None).await),
        None
    );

    let events = fixture.plugin_events(fixture.in_topic).await;
    assert_eq!(
        events.keys().collect::<Vec<_>>(),
        ["plugin_enabled", "plugin_installed"]
    );
    assert_eq!(events["plugin_installed"]["installed_from"], source);
    assert_eq!(
        events["plugin_enabled"]["enablement_changes"][0]["topic_id"],
        json!(fixture.topic)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn outside_a_topic_install_enables_for_the_whole_install() {
    let fixture = fixture().await;
    let source = fixture.package().display().to_string();
    let installed = fixture
        .call(
            fixture.general,
            json!({"action": "install", "source_path": source}),
        )
        .await
        .unwrap();
    assert_eq!(
        installed["changed"],
        "Installed plugin greeter revision 1 and enabled it for the install."
    );
    assert_eq!(installed["plugin"]["enabled_for_install"], true);
    let events = fixture.plugin_events(fixture.general).await;
    assert!(events.contains_key("plugin_installed"));
    assert_eq!(
        events["plugin_enabled"]["enablement_changes"][0]["topic_id"],
        Value::Null
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn scope_none_installs_without_enabling_and_lists_the_placement_inactive() {
    let fixture = fixture().await;
    let source = fixture.package().display().to_string();
    let installed = fixture
        .call(
            fixture.in_topic,
            json!({"action": "install", "source_path": source, "scope": "none"}),
        )
        .await
        .unwrap();
    assert_eq!(
        installed["changed"],
        "Installed plugin greeter revision 1; its enablement is unchanged."
    );
    let listed = fixture
        .call(fixture.in_topic, json!({"action": "list"}))
        .await
        .unwrap();
    let plugin = &listed["plugins"][0];
    assert_eq!(plugin["enabled_for_install"], false);
    assert_eq!(plugin["enabled_topics"], json!([]));
    assert_eq!(
        plugin["placements"][0]["outcome"],
        json!({"status": "inactive"})
    );
    assert_eq!(
        fixture.plugin_event_kinds(fixture.in_topic).await,
        ["plugin_installed"]
    );
    let events = fixture.plugin_events(fixture.in_topic).await;
    // A plugin serving nowhere leaves no placement event, so the install
    // records what it declares.
    assert_eq!(
        events["plugin_installed"]["graph"]["steps"][0]["id"],
        "greeting"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn enable_and_disable_change_the_named_scope_and_are_recorded() {
    let fixture = fixture().await;
    let source = fixture.package().display().to_string();
    fixture
        .call(
            fixture.in_topic,
            json!({"action": "install", "source_path": source, "scope": "none"}),
        )
        .await
        .unwrap();

    let enabled = fixture
        .call(
            fixture.in_topic,
            json!({"action": "enable", "plugin": "greeter", "scope": "install"}),
        )
        .await
        .unwrap();
    assert_eq!(
        enabled["changed"],
        "Enabled plugin greeter for the install."
    );
    assert_eq!(enabled["plugin"]["enabled_for_install"], true);
    assert_eq!(
        enabled["plugin"]["placements"][0]["outcome"],
        json!({"status": "placed"})
    );

    // Without a scope, disable applies to the conversation's topic, which
    // then answers for itself over the install.
    let disabled = fixture
        .call(
            fixture.in_topic,
            json!({"action": "disable", "plugin": "greeter"}),
        )
        .await
        .unwrap();
    assert_eq!(
        disabled["changed"],
        format!("Disabled plugin greeter for topic {}.", fixture.topic)
    );
    assert_eq!(disabled["plugin"]["enabled_for_install"], true);
    assert_eq!(
        disabled["plugin"]["disabled_topics"],
        json!([fixture.topic])
    );
    assert!(
        !fixture
            .state
            .turn_graph
            .served(Some(fixture.topic))
            .await
            .graph
            .steps
            .iter()
            .any(|step| step.id == "greeting"),
        "a topic that disables the plugin runs none of its steps"
    );

    let events = fixture.plugin_events(fixture.in_topic).await;
    assert_eq!(
        events.keys().collect::<Vec<_>>(),
        ["plugin_disabled", "plugin_enabled", "plugin_installed"]
    );
    assert_eq!(
        events["plugin_enabled"]["enablement_changes"][0],
        json!({
            "scope": "install", "topic_id": null, "label": "Enabled for the install",
            "prior_enabled": null, "enabled": true,
        })
    );
    assert_eq!(
        events["plugin_disabled"]["enablement_changes"][0],
        json!({
            "scope": "topic", "topic_id": fixture.topic, "label": "Enabled in this topic",
            "prior_enabled": null, "enabled": false,
        })
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn refusals_say_what_to_change_and_change_nothing() {
    let fixture = fixture().await;
    let source = fixture.package().display().to_string();
    // A refusal is told as one: the call did not run.
    let refused = |result: Result<Value, ToolError>| match result {
        Err(error @ (ToolError::BeforeExecution { .. } | ToolError::InvalidParameters { .. })) => {
            error.to_string()
        }
        other => panic!("expected a refusal, got {other:?}"),
    };

    // Only an install can leave enablement unchanged.
    refused(
        fixture
            .call(
                fixture.in_topic,
                json!({"action": "enable", "plugin": "greeter", "scope": "none"}),
            )
            .await,
    );

    let message = refused(
        fixture
            .call(
                fixture.in_topic,
                json!({"action": "enable", "plugin": "greeter", "scope": "install"}),
            )
            .await,
    );
    assert!(message.contains("no plugin named 'greeter'"), "{message}");

    let missing = Uuid::new_v4();
    let message = refused(
        fixture
            .call(
                fixture.in_topic,
                json!({"action": "install", "source_path": source, "topic_id": missing}),
            )
            .await,
    );
    assert!(message.contains(&missing.to_string()), "{message}");
    assert!(
        fixture
            .state
            .plugins
            .list()
            .await
            .unwrap()
            .plugins
            .is_empty(),
        "a refused install leaves nothing installed"
    );

    let message = refused(
        fixture
            .call(
                fixture.general,
                json!({"action": "install", "source_path": source, "scope": "topic"}),
            )
            .await,
    );
    assert!(message.contains("no topic"), "{message}");
    assert!(fixture.plugin_events(fixture.general).await.is_empty());
}

/// A managed secret stored as `owner_kind` owns it, in the global scope.
async fn stored_secret(state: &AppState, name: &str, owner_kind: &str) -> Uuid {
    state
        .secret_manager
        .create_secret(crate::secret::CreateSecretRequest {
            name: name.into(),
            material_kind: "api_key".into(),
            owner_kind: owner_kind.into(),
            backend_kind: crate::secret::MANAGED_BACKEND.into(),
            scope_kind: "global".into(),
            scope_id: None,
            metadata: None,
            value: Some(format!("{name}-value")),
            external_reference: None,
            details: Default::default(),
        })
        .await
        .unwrap()
        .id
}

/// A managed secret an agent in the fixture's topic stored.
async fn agents_secret(fixture: &Fixture, name: &str) -> Uuid {
    fixture
        .state
        .secret_manager
        .made_for(
            ConfigChangeCaller::from_tool("secret", &fixture.context(fixture.in_topic)).unwrap(),
        )
        .create_secret(crate::secret::CreateSecretRequest {
            name: name.into(),
            material_kind: "api_key".into(),
            owner_kind: crate::secret::AGENT_OWNER.into(),
            backend_kind: crate::secret::MANAGED_BACKEND.into(),
            scope_kind: "global".into(),
            scope_id: None,
            metadata: None,
            value: Some(format!("{name}-value")),
            external_reference: None,
            details: Default::default(),
        })
        .await
        .unwrap()
        .id
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_grants_a_plugin_only_a_secret_an_agent_stored() {
    let _key = crate::secret::tests::with_secret_env().await;
    let fixture = fixture().await;
    let dir = fixture.package();
    std::fs::write(
        dir.join("plugin.toml"),
        format!("{MANIFEST}\n[[secrets]]\nname = \"token\"\ndescription = \"The greeting service's token.\"\n"),
    )
    .unwrap();
    fixture
        .call(
            fixture.in_topic,
            json!({"action": "install", "source_path": dir.display().to_string(), "scope": "none"}),
        )
        .await
        .unwrap();
    let grant = |secret_id: Uuid| {
        json!({
            "action": "grant_secret", "plugin": "greeter", "revision": 1,
            "secret_name": "token", "secret_id": secret_id,
        })
    };

    // The person's own secret would reach code an agent may have installed.
    let persons = stored_secret(&fixture.state, "persons-token", "operator").await;
    let refused = fixture
        .call(fixture.in_topic, grant(persons))
        .await
        .expect_err("the person's secret is theirs to grant");
    assert!(
        refused.to_string().contains("person's to grant"),
        "{refused}"
    );

    let agents = agents_secret(&fixture, "agents-token").await;
    let granted = fixture
        .call(fixture.in_topic, grant(agents))
        .await
        .expect("a secret an agent stored can be granted");
    assert_eq!(
        granted["plugin"]["secrets"],
        json!([{
            "name": "token",
            "description": "The greeting service's token.",
            "granted_secret_id": agents,
        }])
    );

    let revoked = fixture
        .call(
            fixture.in_topic,
            json!({"action": "revoke_secret", "plugin": "greeter", "revision": 1, "secret_name": "token"}),
        )
        .await
        .unwrap();
    assert_eq!(
        revoked["plugin"]["secrets"][0]["granted_secret_id"],
        Value::Null
    );

    // Once the person gives the agent's secret a value of their own, the
    // plugin the agent chose is no longer granted it, and the agent cannot
    // grant it again.
    fixture
        .call(fixture.general, grant(agents))
        .await
        .expect("granted again");
    fixture
        .state
        .secret_manager
        .rotate_secret(
            agents,
            crate::secret::RotateSecretRequest {
                value: Some("the-persons-value".into()),
                external_reference: None,
                metadata: None,
            },
        )
        .await
        .unwrap();
    assert!(
        fixture
            .state
            .storage
            .list_plugin_secret_grants()
            .await
            .unwrap()
            .is_empty(),
        "the plugin does not read the person's value"
    );
    let taken_back = fixture
        .state
        .storage
        .list_audit_events()
        .await
        .unwrap()
        .into_iter()
        .find(|event| event.event_kind == "secret_revoked" && event.session_id.is_none())
        .expect("taking the grant back is on record");
    assert_eq!(taken_back.entity_id, "greeter");
    assert_eq!(taken_back.metadata["source"], "operator_http");
    assert_eq!(
        taken_back.metadata["previous_secret_id"],
        json!(agents.to_string())
    );
    let refused = fixture
        .call(fixture.in_topic, grant(agents))
        .await
        .expect_err("the person's value is theirs to grant");
    assert!(
        refused.to_string().contains("person's to grant"),
        "{refused}"
    );

    let events = fixture.plugin_events(fixture.in_topic).await;
    for kind in ["secret_granted", "secret_revoked"] {
        assert_eq!(events[kind]["source"], NAME, "{kind}: {events:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_grant_the_person_makes_of_an_agents_secret_outlasts_its_new_value() {
    let _key = crate::secret::tests::with_secret_env().await;
    let fixture = fixture().await;
    let dir = fixture.package();
    std::fs::write(
        dir.join("plugin.toml"),
        format!("{MANIFEST}\n[[secrets]]\nname = \"token\"\ndescription = \"A token.\"\n"),
    )
    .unwrap();
    fixture
        .call(
            fixture.in_topic,
            json!({"action": "install", "source_path": dir.display().to_string(), "scope": "none"}),
        )
        .await
        .unwrap();
    let agents = agents_secret(&fixture, "agents-token").await;
    fixture
        .call(
            fixture.in_topic,
            json!({
                "action": "grant_secret", "plugin": "greeter", "revision": 1,
                "secret_name": "token", "secret_id": agents,
            }),
        )
        .await
        .unwrap();
    // The person grants what the agent had granted, which makes it theirs.
    fixture
        .state
        .plugins
        .set_secret_binding(
            "greeter",
            SetPluginSecretBinding::Grant {
                revision: 1,
                name: "token".into(),
                secret_id: agents,
            },
            ConfigChangeCaller::OPERATOR_HTTP,
        )
        .await
        .unwrap();
    fixture
        .state
        .secret_manager
        .rotate_secret(
            agents,
            crate::secret::RotateSecretRequest {
                value: Some("the-persons-value".into()),
                external_reference: None,
                metadata: None,
            },
        )
        .await
        .unwrap();
    let grants = fixture
        .state
        .storage
        .list_plugin_secret_grants()
        .await
        .unwrap();
    assert_eq!(grants.len(), 1);
    assert_eq!(grants[0].secret_id, agents);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_removal_stopped_while_it_waits_for_an_install_removes_nothing() {
    let fixture = fixture().await;
    let source = fixture.package().display().to_string();
    fixture
        .call(
            fixture.in_topic,
            json!({"action": "install", "source_path": source}),
        )
        .await
        .unwrap();
    let installing = fixture.state.plugins.hold_installs().await;
    let stopped = tokio::time::timeout(
        std::time::Duration::from_millis(50),
        fixture.call(
            fixture.in_topic,
            json!({"action": "remove", "plugin": "greeter"}),
        ),
    )
    .await;
    assert!(stopped.is_err(), "the removal waits for the install");
    drop(installing);
    // A removal still waiting would take its turn before this one.
    drop(fixture.state.plugins.hold_installs().await);
    assert!(
        fixture
            .state
            .plugins
            .list()
            .await
            .unwrap()
            .plugins
            .iter()
            .any(|plugin| plugin.name == "greeter"),
        "the plugin the stopped call named is still installed"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_plugin_an_agent_removes_is_gone_and_recorded_against_its_session() {
    let fixture = fixture().await;
    let source = fixture.package().display().to_string();
    fixture
        .call(
            fixture.in_topic,
            json!({"action": "install", "source_path": source}),
        )
        .await
        .unwrap();

    let removed = fixture
        .call(
            fixture.in_topic,
            json!({"action": "remove", "plugin": "greeter"}),
        )
        .await
        .unwrap();
    assert_eq!(removed["changed"], "Removed plugin greeter.");

    let listed = fixture
        .call(fixture.in_topic, json!({"action": "list"}))
        .await
        .unwrap();
    assert!(
        !listed["plugins"]
            .as_array()
            .unwrap()
            .iter()
            .any(|plugin| plugin["name"] == "greeter"),
        "{listed}"
    );
    assert!(
        !fixture
            .state
            .turn_graph
            .served(Some(fixture.topic))
            .await
            .graph
            .steps
            .iter()
            .any(|step| step.id == "greeting"),
        "a removed plugin's steps no longer run"
    );
    let events = fixture.plugin_events(fixture.in_topic).await;
    assert_eq!(events["plugin_removed"]["source"], NAME);
}

#[tokio::test(flavor = "multi_thread")]
async fn browser_controls_are_disclosed_before_install_and_enable() {
    let fixture = fixture().await;
    let source = fixture.package();
    std::fs::write(
        source.join("plugin.toml"),
        r#"
name = "writer"
version = "1"
description = "Formats text."
script = "plugin.js"
variant_of = ["web_actions.copy_message", "web_actions.download_transcript", "web_actions.heading"]
[provides.web_actions]
copy_message = "AGFzbQEAAAA="
download_transcript = "AGFzbQEAAAA="
heading = "AGFzbQEAAAA="
"#,
    )
    .unwrap();
    std::fs::write(source.join("plugin.js"), "").unwrap();
    {
        let mut config = fixture.state.runtime_config.write().unwrap();
        let locations = &mut config.experimentation.locations;
        locations
            .entry("web_actions.copy_message".into())
            .or_default()
            .forced_variant = Some("writer".into());
        locations.entry("web_actions.heading".into()).or_default();
    }
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let base = fixture.context(fixture.in_topic);
    let ctx = GatewayToolContext::new(&base, tx, fixture.storage.clone())
        .with_app_state(Some(fixture.state.clone()));
    let dispatcher = fixture.reviewed();
    let install = json!({"action":"install","source_path":source,"scope":"none"});
    let before = dispatcher.approval_prompt(NAME, None, &install, &ctx).await;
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
    fixture.call(fixture.in_topic, install).await.unwrap();
    let enable = json!({"action":"enable","plugin":"writer"});
    let after = dispatcher.approval_prompt(NAME, None, &enable, &ctx).await;
    assert!(
        after.contains("Copy message — topic setting: plugin writer"),
        "{after}"
    );
    assert!(after.contains("Download transcript — topic setting: Swage’s built-in control"));
    assert!(after.contains("heading — topic setting: a draw"));
    assert!(!after.contains("AGFzbQEAAAA="));
    // An install that enables nothing leaves the plugin off, and the
    // question says what that means for the control the settings give it.
    assert!(
        before.contains(
            "Copy message — installation setting: plugin writer, which is switched off for \
             this installation. Swage’s built-in control serves until that plugin can"
        ),
        "{before}"
    );
    assert!(
        before.contains("Download transcript — installation setting: Swage’s built-in control")
    );
    assert!(
        before.contains("heading — installation setting: Swage’s built-in control"),
        "{before}"
    );
    assert!(!before.contains("AGFzbQEAAAA="));
    let listing = super::installation::list(&fixture.state).await.unwrap();
    let plugin = &listing.plugins[0];
    assert!(!plugin.enabled_for_install && plugin.enabled_topics.is_empty());
    assert_eq!(plugin.provides.web_actions.len(), 3);
    let listed_choice = plugin.provides.web_actions[0]
        .installation_choice
        .as_deref()
        .unwrap();
    assert!(
        listed_choice.starts_with("plugin writer, which is switched off for this installation"),
        "{listed_choice}"
    );
    assert!(
        !serde_json::to_string(plugin)
            .unwrap()
            .contains("AGFzbQEAAAA=")
    );

    // A pin is dormant while experimentation is off.
    fixture
        .state
        .runtime_config
        .write()
        .unwrap()
        .experimentation
        .enabled = false;
    let disabled = dispatcher.approval_prompt(NAME, None, &enable, &ctx).await;
    assert!(disabled.contains("Copy message — topic setting: Swage’s built-in control"));
    assert!(!disabled.contains("topic setting: plugin writer"));

    fixture
        .state
        .runtime_config
        .write()
        .unwrap()
        .experimentation
        .enabled = true;
    let location = fixture
        .state
        .topic_store
        .get(fixture.topic)
        .await
        .unwrap()
        .unwrap()
        .location();
    let dir = location.data_dir(fixture.root.path());
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("config.toml"),
        r#"
[experimentation.locations."web_actions.copy_message"]
forced_variant = "built_in"
[experimentation.locations."web_actions.download_transcript"]
forced_variant = "writer"
"#,
    )
    .unwrap();
    let agent = fixture
        .storage
        .get_session(fixture.in_topic)
        .await
        .unwrap()
        .unwrap()
        .agent_id;
    let agent_dir = location.agent_dir(fixture.root.path(), &agent);
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::write(
        agent_dir.join("config.toml"),
        r#"
[experimentation.locations."web_actions.download_transcript"]
forced_variant = "built_in"
"#,
    )
    .unwrap();
    let install = json!({"action":"install","source_path":source,"topic_id":fixture.topic});
    for request in [install, enable] {
        let question = dispatcher.approval_prompt(NAME, None, &request, &ctx).await;
        assert!(
            question.contains("Copy message — topic setting: Swage’s built-in control"),
            "{question}"
        );
        assert!(
            question.contains("Download transcript — topic setting: plugin writer"),
            "{question}"
        );
        assert!(
            question.contains(&format!("For agent {agent}: Swage’s built-in control")),
            "{question}"
        );
    }

    // The agent's own listing answers for the topic it is talking in, so it
    // can say what a change would do to each control.
    let listed = fixture
        .call(fixture.in_topic, json!({"action":"list"}))
        .await
        .unwrap();
    let controls = listed["plugins"][0]["browser_controls"].as_array().unwrap();
    let control = |name: &str| {
        controls
            .iter()
            .find(|control| control["name"] == name)
            .unwrap_or_else(|| panic!("{name} is listed: {listed}"))
    };
    assert_eq!(control("copy_message")["control"], "Copy message");
    assert_eq!(
        control("copy_message")["served_in_this_topic_by"],
        "Swage’s built-in control"
    );
    let waiting = control("download_transcript")["served_in_this_topic_by"]
        .as_str()
        .unwrap();
    assert!(
        waiting.starts_with("plugin writer, which is switched off in this topic"),
        "{waiting}"
    );
    assert!(!listed.to_string().contains("AGFzbQEAAAA="));

    // A removal's question says who serves each control once it is gone.
    let remove = json!({"action":"remove","plugin":"writer"});
    let question = dispatcher.approval_prompt(NAME, None, &remove, &ctx).await;
    assert!(
        question.contains(
            "Copy message — installation setting: plugin writer, which is not installed. \
             Swage’s built-in control serves until that plugin can"
        ),
        "{question}"
    );

    // A change to the whole installation is asked about with the topic the
    // conversation is in beside it, where the topic's own settings and the
    // agent's make the answer another.
    let install = json!({"action":"install","source_path":source,"scope":"install"});
    let disable = json!({"action":"disable","plugin":"writer","scope":"install"});
    for (request, in_topic) in [
        (
            remove,
            "plugin writer, which is not installed. \
             Swage’s built-in control serves until that plugin can",
        ),
        (install, "plugin writer"),
        (
            disable,
            "plugin writer, which is switched off in this topic. \
             Swage’s built-in control serves until that plugin can",
        ),
    ] {
        let question = dispatcher.approval_prompt(NAME, None, &request, &ctx).await;
        assert!(
            question.contains(&format!(
                "• Download transcript — installation setting: Swage’s built-in control\n  \
                 In this conversation’s topic: {in_topic}\n  \
                 For agent {agent}: Swage’s built-in control"
            )),
            "{request}: {question}"
        );
    }
}

/// A package named `name` that puts a **Clip** button under a reply, which
/// it shares with any other package that does.
fn clip_package(root: &std::path::Path, name: &str) -> PathBuf {
    let dir = root.join("packages").join(name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("plugin.toml"),
        format!(
            r#"
name = "{name}"
version = "1"
description = "Clips a reply."
script = "plugin.js"
variant_of = ["reply_controls.clip"]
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

#[tokio::test(flavor = "multi_thread")]
async fn buttons_under_a_reply_are_disclosed_in_the_listing_and_before_a_change() {
    let fixture = fixture().await;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let base = fixture.context(fixture.in_topic);
    let ctx = GatewayToolContext::new(&base, tx, fixture.storage.clone())
        .with_app_state(Some(fixture.state.clone()));
    let dispatcher = fixture.reviewed();
    let heading = "Buttons this plugin puts under a reply, and who serves each afterwards:";

    let install = |name: &str| {
        let source = clip_package(fixture.root.path(), name);
        json!({"action":"install","source_path":source,"scope":"install"})
    };
    let question = dispatcher
        .approval_prompt(NAME, None, &install("clipper"), &ctx)
        .await;
    assert!(
        question.contains(&format!(
            "{heading}\n• Clip — installation setting: plugin clipper\n  \
             In this conversation’s topic: plugin clipper"
        )),
        "{question}"
    );
    fixture
        .call(fixture.in_topic, install("clipper"))
        .await
        .unwrap();

    // A second package with the same button competes for it, and the
    // question says so before it is installed.
    let draw = "a draw for each conversation between plugin clipper, plugin rival";
    let question = dispatcher
        .approval_prompt(NAME, None, &install("rival"), &ctx)
        .await;
    assert!(
        question.contains(&format!("• Clip — installation setting: {draw}")),
        "{question}"
    );
    fixture
        .call(fixture.in_topic, install("rival"))
        .await
        .unwrap();

    // The listing gives the same account as the Plugins page does.
    let listed = fixture
        .call(fixture.in_topic, json!({"action":"list"}))
        .await
        .unwrap();
    let page = super::installation::list_for_topic(&fixture.state, Some(fixture.topic))
        .await
        .unwrap();
    for (plugin, on_page) in listed["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .zip(&page.plugins)
    {
        let button = &on_page.provides.reply_controls[0];
        assert_eq!(
            plugin["reply_controls"],
            json!([{
                "name": "clip",
                "button": "Clip",
                "served_for_install_by": button.installation_choice,
                "served_in_this_topic_by": button.topic_choice,
            }]),
            "{listed}"
        );
        assert_eq!(button.topic_choice.as_deref(), Some(draw));
    }

    // Removing one, or switching it off, leaves the button to the other.
    for request in [
        json!({"action":"remove","plugin":"clipper"}),
        json!({"action":"disable","plugin":"clipper","scope":"install"}),
    ] {
        let question = dispatcher.approval_prompt(NAME, None, &request, &ctx).await;
        assert!(
            question.contains(&format!(
                "{heading}\n• Clip — installation setting: plugin rival\n  \
                 In this conversation’s topic: plugin rival"
            )),
            "{request}: {question}"
        );
    }
    let in_topic = json!({"action":"disable","plugin":"clipper"});
    let question = dispatcher
        .approval_prompt(NAME, None, &in_topic, &ctx)
        .await;
    assert!(
        question.contains("• Clip — topic setting: plugin rival"),
        "{question}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_install_answer_does_not_cover_a_rebuilt_package() {
    let f = fixture().await;
    let source = f.package();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let base = f.context(f.in_topic);
    let ctx = GatewayToolContext::new(&base, tx, f.storage.clone())
        .with_app_state(Some(f.state.clone()))
        .with_call_admission(Default::default());
    let dispatcher = f.reviewed();
    let args = json!({"action":"install","source_path":source});
    let Err(ToolError::RequiresApproval { call }) = dispatcher
        .dispatch(NAME, args.clone(), &ctx, "gateway")
        .await
    else {
        panic!("expected a question")
    };
    let prompt = dispatcher.approval_prompt(NAME, None, &args, &ctx).await;
    assert!(prompt.contains("greeter"));
    std::fs::write(source.join("plugin.js"), SCRIPT.replace("Hello", "Welcome")).unwrap();
    let result = dispatcher
        .dispatch_approved(NAME, call.arguments, &ctx, "gateway")
        .await;
    assert!(result.is_err(), "installed a rebuilt package: {result:?}");
    assert!(f.plugin_events(f.in_topic).await.is_empty());
    assert!(f.state.plugins.list().await.unwrap().plugins.is_empty());
    let later = ctx.with_call_admission(Default::default());
    let next = dispatcher
        .review_subject(NAME, &args, &later)
        .await
        .unwrap();
    assert!(!call.subject.covers(&next));
    f.call(f.in_topic, args)
        .await
        .expect("a new approval covers the new build");
}

#[tokio::test(flavor = "multi_thread")]
async fn installing_a_provider_wrapper_reports_no_enablement() {
    use crate::plugin::provider_wrapper::InstallCallWrapper;
    use swage_config::{PlacedWrapper, ProviderCallPlacement};

    let mut f = fixture().await;
    let mut placement = ProviderCallPlacement {
        wrappers: vec![PlacedWrapper {
            plugin: "guarded".into(),
            wrapper: "guarded".into(),
            revision: 2,
        }],
    };
    placement.save(f.root.path()).unwrap();
    f.state
        .place_provider_wrappers(InstallCallWrapper::for_placement(placement.clone()).unwrap());
    let source = f.package();
    std::fs::write(
        source.join("plugin.toml"),
        r#"
name = "guarded"
version = "1"
description = "Stands around each request."
script = "plugin.js"
[[provides.provider_wrappers]]
name = "guarded"
"#,
    )
    .unwrap();
    std::fs::write(source.join("plugin.js"), r#"swage.provide.providerWrapper("guarded", { request() { return { action: "continue" }; } });"#).unwrap();
    let args = json!({"action":"install","source_path":source});
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let base = f.context(f.in_topic);
    let ctx = GatewayToolContext::new(&base, tx, f.storage.clone())
        .with_app_state(Some(f.state.clone()))
        .with_call_admission(Default::default());
    let dispatcher = f.reviewed();
    dispatcher.review_subject(NAME, &args, &ctx).await.unwrap();
    let prompt = dispatcher.approval_prompt(NAME, None, &args, &ctx).await;
    let result = f.call(f.in_topic, args.clone()).await.unwrap();
    assert_eq!(result["plugin"]["enabled_topics"], json!([]));
    assert!(
        prompt.contains("wrapper") && !prompt.contains("Enables it for: the topic"),
        "{prompt}, {result}"
    );
    assert!(!result["changed"].as_str().unwrap().contains("enabled it"));

    let fresh = ctx.with_call_admission(Default::default());
    let Err(ToolError::RequiresApproval { call }) = dispatcher
        .dispatch(NAME, args.clone(), &fresh, "gateway")
        .await
    else {
        panic!("expected a question")
    };
    let upgrade = dispatcher.approval_prompt(NAME, None, &args, &fresh).await;
    assert!(
        upgrade.contains("no longer block") && upgrade.contains("immediately"),
        "{upgrade}"
    );
    placement.wrappers[0].revision = 1;
    placement.save(f.root.path()).unwrap();
    dispatcher
        .dispatch_approved(NAME, call.arguments, &fresh, "gateway")
        .await
        .unwrap_err();
    assert_eq!(f.state.plugins.summary("guarded").unwrap().revision, 1);
    f.call(f.in_topic, args).await.unwrap();
    let listed = super::installation::list(&f.state).await.unwrap();
    assert!(listed.provider_calls.wrappers[0].problem.is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_upgrade_question_accounts_for_buttons_lost_and_checks_their_successor() {
    let f = fixture().await;
    let old = clip_package(f.root.path(), "greeter");
    f.call(f.in_topic, json!({"action":"install","source_path":old}))
        .await
        .unwrap();
    let source = f.package();
    let args = json!({"action":"install","source_path":source});
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let base = f.context(f.in_topic);
    let ctx = GatewayToolContext::new(&base, tx, f.storage.clone())
        .with_app_state(Some(f.state.clone()))
        .with_call_admission(Default::default());
    let dispatcher = f.reviewed();
    let Err(ToolError::RequiresApproval { call }) = dispatcher
        .dispatch(NAME, args.clone(), &ctx, "gateway")
        .await
    else {
        panic!("expected a question")
    };
    let prompt = dispatcher.approval_prompt(NAME, None, &args, &ctx).await;
    assert!(
        prompt.contains("Clip") && prompt.contains("no button"),
        "{prompt}"
    );
    // A different plugin now serves the button the upgrade would remove.
    let rival = clip_package(f.root.path(), "keeper");
    f.call(f.in_topic, json!({"action":"install","source_path":rival}))
        .await
        .unwrap();
    dispatcher
        .dispatch_approved(NAME, call.arguments, &ctx, "gateway")
        .await
        .unwrap_err();
    assert_eq!(f.state.plugins.summary("greeter").unwrap().revision, 1);
    let fresh = ctx.with_call_admission(Default::default());
    dispatcher
        .review_subject(NAME, &args, &fresh)
        .await
        .unwrap();
    let prompt = dispatcher.approval_prompt(NAME, None, &args, &fresh).await;
    assert!(
        prompt.contains("Clip") && prompt.contains("plugin keeper"),
        "{prompt}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn another_topics_controls_are_identified_in_the_question_and_result() {
    let f = fixture().await;
    let source = clip_package(f.root.path(), "clipper");
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let base = f.context(f.general);
    let ctx = GatewayToolContext::new(&base, tx, f.storage.clone())
        .with_app_state(Some(f.state.clone()))
        .with_call_admission(Default::default());
    let args = json!({"action":"install", "source_path":source, "topic_id":f.topic});
    let question = f.reviewed().approval_prompt(NAME, None, &args, &ctx).await;
    assert!(
        question.contains(&format!("Controls in topic {}", f.topic)),
        "{question}"
    );
    let installed = f.call(f.general, args).await.unwrap();
    let disabled = f
        .call(
            f.general,
            json!({"action":"disable","plugin":"clipper","topic_id":f.topic}),
        )
        .await
        .unwrap();
    for result in [installed, disabled] {
        let plugin = &result["plugin"];
        assert_eq!(plugin["controls_topic_id"], json!(f.topic));
        let button = &plugin["reply_controls"][0];
        assert!(button["served_in_target_topic_by"].is_string(), "{result}");
        assert!(button.get("served_in_this_topic_by").is_none());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn nested_install_uses_the_attachment_at_inspection_and_again_after_approval() {
    use swage_protocol::client::question::AnswerScope;
    use swage_python::NestedToolHost;
    use swage_storage::model::{NewThread, NewTurn, TurnState};
    use swage_storage::store::{ThreadStore, TurnStore, WorkspaceAttachmentStore};
    use swage_tool::context::serialise_tool_context;
    use swage_tool::question::{AskQuestion, QuestionError, ToolQuestion};

    struct Approve {
        storage: Arc<SqliteStorage>,
        withdraw: Option<Uuid>,
        questions: tokio::sync::mpsc::UnboundedSender<String>,
    }

    #[async_trait::async_trait]
    impl AskQuestion for Approve {
        async fn ask(&self, question: ToolQuestion) -> Result<AnswerScope, QuestionError> {
            self.questions.send(question.prompt).unwrap();
            if let Some(id) = self.withdraw {
                self.storage.set_workspace_trust(id, false).await.unwrap();
            }
            Ok(AnswerScope::Once)
        }
    }

    let f = fixture().await;
    let thread = ThreadStore::create(
        f.storage.as_ref(),
        NewThread {
            session_id: f.in_topic,
            agent_id: "gateway".into(),
        },
    )
    .await
    .unwrap();
    let turn = f
        .storage
        .create_turn(NewTurn {
            thread_id: thread.id,
            agent_id: "gateway".into(),
            state: TurnState::Processing,
            user_input: None,
            parent_turn_id: None,
        })
        .await
        .unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let packages = tempfile::tempdir().unwrap();
    let folder = packages.path().canonicalize().unwrap();
    let source = clip_package(&folder, "clipper");
    let mut base = f.context(f.in_topic);
    base.working_directory = scratch.path().to_owned();
    base.turn_id = Some(turn.id);
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let strategy = crate::tool_executor::GatewayExecutionStrategy::new(
        None,
        tx.clone(),
        None,
        f.state.secret_manager.clone(),
        f.storage.clone(),
        Some(f.state.clone()),
    );
    let dispatcher = Arc::new(f.reviewed().with_execution_strategy(Arc::new(strategy)));
    let (questions, mut prompts) = tokio::sync::mpsc::unbounded_channel();
    let runtime = |withdraw| {
        crate::tool::nested_tool_runtime::NestedToolRuntime::new(
            dispatcher.clone(),
            tx.clone(),
            f.storage.clone(),
            turn.id,
            "parent".into(),
            serialise_tool_context(&base),
        )
        .with_app_state(Some(f.state.clone()))
        .with_questions(Some(Arc::new(Approve {
            storage: f.storage.clone(),
            withdraw,
            questions: questions.clone(),
        })))
    };
    let nested = runtime(None);
    let args = json!({"action":"install","source_path":source});
    let attachment = f
        .storage
        .create_workspace_attachment(swage_storage::NewWorkspaceAttachment {
            topic_id: f.topic,
            label: "packages".into(),
            path: folder.display().to_string(),
            permissions: vec!["read".into()],
            is_trusted: true,
        })
        .await
        .unwrap();
    let result = nested.dispatch_tool(NAME, args.clone()).await.unwrap();
    assert_eq!(result["plugin"]["revision"], 1);
    assert!(prompts.try_recv().unwrap().contains("clipper"));

    // Stop the parent with its approved install holding the lock. The
    // very next call must be able to inspect the same package.
    let interrupted = runtime(None);
    let (locked, _resume) = crate::settings::config_write_pause::before_write(source.clone());
    let installing = interrupted.dispatch_tool(NAME, args.clone());
    tokio::pin!(installing);
    tokio::select! {
        answer = &mut installing => panic!("install did not reach the copy: {answer:?}"),
        reached = locked => reached.unwrap(),
    }
    interrupted
        .stop_dispatch(tokio::time::Instant::now() + swage_tool::call_stop::STOP_ANSWER_WAIT);
    installing.await.unwrap_err();
    assert!(prompts.try_recv().unwrap().contains("clipper"));
    drop(
        tokio::time::timeout(
            crate::test_support::HANG_BOUND,
            f.state.plugins.hold_installs(),
        )
        .await
        .unwrap(),
    );
    assert_eq!(f.state.plugins.summary("clipper").unwrap().revision, 1);

    runtime(Some(attachment.id))
        .dispatch_tool(NAME, args.clone())
        .await
        .unwrap_err();
    assert!(prompts.try_recv().unwrap().contains("clipper"));
    nested.dispatch_tool(NAME, args).await.unwrap_err();
    assert!(
        prompts.try_recv().is_err(),
        "a closed folder cannot prompt for install"
    );
    assert_eq!(f.state.plugins.summary("clipper").unwrap().revision, 1);
}
