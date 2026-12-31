//! The worked resource, called as an agent calls it, and what every
//! resource's tests call it with.

use std::sync::Arc;

use serde_json::{Value, json};
use swage_core::ToolError;
use swage_protocol::client::permission::PermissionPreset;
use swage_protocol::client::turn_graph::{StepFiller, TurnGraph};
use swage_storage::store::Storage;
use swage_tool::{
    context::MockToolContext,
    permission::{PermissionCheckResult, PermissionConfig},
    session_policy::{CallEffect, SessionPolicy},
    tool::Tool,
};
use tokio::sync::mpsc;
use uuid::Uuid;

use super::resource_tools;
use crate::state::AppState;
use crate::test_support::make_state_with_session;
use crate::tool_executor::GatewayToolContext;

/// The tool of the resource of kind `kind`.
pub(super) fn resource_tool(kind: &str) -> Arc<dyn Tool> {
    if kind == "surface" {
        return super::legacy_surface();
    }
    resource_tools()
        .into_iter()
        .find(|tool| tool.name() == kind)
        .unwrap_or_else(|| panic!("{kind} has a tool"))
}

fn turn_graph_tool() -> Arc<dyn Tool> {
    resource_tool("turn_graph")
}

/// The turn [`context`]'s calls are made in.
pub(super) const CALLING_TURN: Uuid = Uuid::from_u128(1);

pub(super) use crate::test_support::{sqlite_state_replying, sqlite_state_with_session};

/// The context of a call an agent makes from `session_id`.
pub(super) fn context(state: &AppState, session_id: Uuid) -> GatewayToolContext {
    let mut base = MockToolContext::new("gateway", session_id.to_string());
    base.turn_id = Some(CALLING_TURN);
    let (ws_tx, _ws_rx) = mpsc::unbounded_channel();
    GatewayToolContext::new(&base, ws_tx, Arc::clone(&state.storage) as Arc<dyn Storage>)
        .with_app_state(Some(state.clone()))
}

/// Whether the gateway has told its open views, since `events` was last
/// read, to read the settings and the topics again.
pub(super) fn told_to_read_settings_again(
    events: &mut tokio::sync::broadcast::Receiver<swage_protocol::client::websocket::ServerEvent>,
) -> bool {
    std::iter::from_fn(|| events.try_recv().ok()).any(|event| {
        matches!(
            event,
            swage_protocol::client::websocket::ServerEvent::SettingsChanged
        )
    })
}

/// Whether the gateway has told its open views, since `events` was last
/// read, that `session_id` changed.
pub(super) fn told_the_session_changed(
    events: &mut tokio::sync::broadcast::Receiver<swage_protocol::client::websocket::ServerEvent>,
    session_id: Uuid,
) -> bool {
    std::iter::from_fn(|| events.try_recv().ok()).any(|event| {
        matches!(
            event,
            swage_protocol::client::websocket::ServerEvent::SessionUpdated { session_id: told }
                if told == session_id
        )
    })
}

/// Whether the gateway has told its open views, since `events` was last
/// read, that the material attached to `session_id` changed.
pub(super) fn told_the_sessions_material_changed(
    events: &mut tokio::sync::broadcast::Receiver<swage_protocol::client::websocket::ServerEvent>,
    session_id: Uuid,
) -> bool {
    std::iter::from_fn(|| events.try_recv().ok()).any(|event| {
        matches!(
            event,
            swage_protocol::client::websocket::ServerEvent::SessionMaterialsChanged { session_id: told }
                if told == session_id
        )
    })
}

/// A conversation started as the sidebar starts one, with its first
/// thread, by an agent calling from `from`.
pub(super) async fn started_conversation(state: &AppState, from: Uuid) -> Uuid {
    resource_tool("conversation")
        .execute(
            serde_json::json!({"operation": "create_conversation"}),
            &context(state, from),
        )
        .await
        .expect("a conversation is started")["id"]
        .as_str()
        .expect("an id")
        .parse()
        .expect("a uuid")
}

/// A conversation the person started from the sidebar, with its first
/// thread.
pub(super) async fn persons_conversation(state: &AppState) -> Uuid {
    crate::service::ConversationService::new(state.storage.clone(), state.topic_store.clone())
        .create_conversation()
        .await
        .expect("a conversation is started")
        .id
}

/// A graph that is valid with no plugin installed.
fn builtin_graph() -> Value {
    let mut graph = TurnGraph::shipped();
    for step in &mut graph.steps {
        step.filler = StepFiller::Builtin;
    }
    json!(graph)
}

#[test]
fn a_reading_and_an_explanation_observe_and_a_change_waits_for_a_yes() {
    let tool = turn_graph_tool();
    let cases = [
        (json!({"operation": "get_turn_graph"}), CallEffect::Observe),
        (
            json!({"operation": "propose_turn_graph", "explain": true}),
            CallEffect::Observe,
        ),
        (
            json!({"operation": "propose_turn_graph", "body": {}}),
            CallEffect::Admit,
        ),
        (
            json!({"operation": "activate_turn_graph_revision", "path": {"revision": 0}}),
            CallEffect::Admit,
        ),
    ];
    for (call, effect) in cases {
        assert_eq!(tool.effect(&call), effect, "{call}");
    }
}

#[test]
fn an_operation_acts_or_observes_by_its_declared_effect_and_not_its_method() {
    let tool = resource_tool("settings");
    // Reading a provider's listing saves it and so acts, and a session that
    // may only observe cannot make it; a POST that only answers observes.
    assert_eq!(
        tool.effect(&json!({"operation": "discover_provider_models", "path": {"id": "local"}})),
        CallEffect::Act
    );
    assert_eq!(
        tool.effect(&json!({"operation": "describe_provider_capabilities", "body": {}})),
        CallEffect::Observe
    );
}

#[test]
fn placing_wrappers_is_asked_about_and_explained_unasked() {
    asked_about_and_explained_unasked("settings", "save_provider_wrappers");
}

/// A sandboxed session that asks holds the operation for the person, and one
/// that asks before every change still explains it unasked.
pub(super) fn asked_about_and_explained_unasked(resource: &str, operation: &str) {
    let tool = resource_tool(resource);
    let grants = PermissionConfig {
        allow: vec![resource.into()],
        ..PermissionConfig::default()
    };
    let check = |ask_before_changes, call: Value| {
        SessionPolicy {
            preset: PermissionPreset::Workspace,
            ask_before_changes,
            sandbox_enabled: true,
            skip_questions: false,
            allow_unanswered_unattended: false,
        }
        .check_call(&grants, tool.as_ref(), &call, true, |_| false)
    };
    let call = json!({"operation": operation});
    assert!(matches!(
        check(false, call),
        Ok(PermissionCheckResult::RequiresApproval { .. })
    ));
    assert!(matches!(
        check(true, json!({"operation": operation, "explain": true})),
        Ok(PermissionCheckResult::Allowed)
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_explanation_gives_the_body_its_route_takes_and_runs_nothing() {
    let (state, session_id) = make_state_with_session(vec![]).await;
    let explained = turn_graph_tool()
        .execute(
            json!({"operation": "propose_turn_graph", "explain": true}),
            &context(&state, session_id),
        )
        .await
        .expect("an explanation");

    assert_eq!(explained["reading"], false);
    assert_eq!(explained["body_required"], true);
    assert_eq!(explained["body"]["$ref"], "#/$defs/ProposeTurnGraphRequest");
    assert!(explained["body"]["$defs"]["TurnGraph"].is_object());
    let events = state.storage.list_audit_events().await.unwrap();
    assert!(events.iter().all(|event| event.entity_kind != "turn_graph"));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agents_change_is_the_screens_and_is_recorded_against_its_session() {
    let (state, session_id) = make_state_with_session(vec![]).await;
    let tool = turn_graph_tool();
    let context = context(&state, session_id);

    let proposed = tool
        .execute(
            json!({"operation": "propose_turn_graph", "body": {"graph": builtin_graph(), "replaces": state.turn_graph.active().revision}}),
            &context,
        )
        .await
        .expect("the handler takes the proposal");
    assert_eq!(proposed["activation"], "active", "{proposed}");

    // What the screen reads is what the agent reads, and it shows the change.
    let read = tool
        .execute(json!({"operation": "get_turn_graph"}), &context)
        .await
        .expect("a reading");
    assert_eq!(read["active"], proposed["revision"]);
    assert_eq!(
        json!(state.turn_graph.list().await.unwrap()),
        read,
        "the tool returns the handler's answer whole"
    );

    let events = state.storage.list_audit_events().await.unwrap();
    let recorded: Vec<_> = events
        .iter()
        .filter(|event| event.entity_kind == "turn_graph")
        .collect();
    assert!(!recorded.is_empty());
    assert!(
        recorded
            .iter()
            .all(|event| event.session_id == Some(session_id)),
        "{recorded:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refusal_from_the_route_is_a_refused_call() {
    let (state, session_id) = make_state_with_session(vec![]).await;
    let error = turn_graph_tool()
        .execute(
            json!({"operation": "activate_turn_graph_revision", "path": {"revision": 4096}, "body": {"replaces": state.turn_graph.active().revision}}),
            &context(&state, session_id),
        )
        .await
        .expect_err("no such revision");

    // The handler's own words, told as a call that changed nothing.
    let ToolError::BeforeExecution { source } = &error else {
        panic!("{error:?}");
    };
    assert!(
        matches!(**source, ToolError::InvalidParameters { .. }),
        "{error:?}"
    );
    assert!(error.to_string().contains("4096"), "{error}");
}

/// A gateway whose Settings hold one provider serving one model, with its
/// configuration under a home of its own.
async fn configured_state() -> (AppState, Uuid, crate::test_support::SwageHomeGuard) {
    let home = crate::test_support::SwageHomeGuard::new();
    let (state, session_id) = crate::test_support::make_state_with_storage_and_root(
        vec![],
        Arc::new(swage_storage::SqliteStorage::in_memory().unwrap()),
        Some(home.path().to_path_buf()),
    )
    .await;
    let document = serde_json::from_value(json!({
        "default_provider": "local",
        "providers": {"local": {"protocol": "openai", "base_url": "http://127.0.0.1:65535/v1"}},
        "default_model": "local:fast",
        "models": {"local:fast": {"provider_id": "local", "model_id": "fast-wire", "aliases": []}},
        "generation_presets": {},
    }))
    .unwrap();
    crate::settings::save_settings(&state, document)
        .await
        .expect("the fixture's settings save");
    (state, session_id, home)
}

pub(super) async fn changes_by(state: &AppState, tool: &str) -> Vec<swage_storage::AuditEvent> {
    state
        .storage
        .list_audit_events()
        .await
        .unwrap()
        .into_iter()
        .filter(|event| event.metadata["source"] == tool)
        .collect()
}

const UNFINISHED: &str = "[[wrappers]]\nplugin = ";

async fn replace_unreadable_wrappers(
    tool: &dyn Tool,
    context: &GatewayToolContext,
    path: &std::path::Path,
) -> Value {
    std::fs::write(path, UNFINISHED).unwrap();
    let read = tool
        .execute(json!({"operation": "get_provider_wrappers"}), context)
        .await
        .unwrap();
    json!({
        "operation": "save_provider_wrappers",
        "body": {"replaces": [], "wrappers": [], "replace_unreadable": read["unreadable_revision"]}
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn stopped_settings_call_after_wrapper_write_is_recorded_before_shutdown() {
    let (state, session_id, _home) = configured_state().await;
    let tool = resource_tool("settings");
    let context = context(&state, session_id);
    let path = swage_config::ProviderCallPlacement::path(&state.config_root);
    let request = replace_unreadable_wrappers(tool.as_ref(), &context, &path).await;
    let (written, resume) = crate::settings::config_write_pause::before_write(path.clone());
    let mut save = tool.execute(request, &context);
    tokio::select! {
        result = &mut save => panic!("save did not pause: {result:?}"),
        reached = written => reached.unwrap(),
    }
    drop(save);
    let mut events = state.broadcast.subscribe();
    let mut drain = Box::pin(state.drain_committed_changes());
    tokio::select! {
        biased;
        () = &mut drain => panic!("shutdown left a written change unrecorded"),
        () = tokio::task::yield_now() => {}
    }
    resume.send(()).unwrap();
    drain.await;
    assert!(matches!(
        events.try_recv(),
        Ok(swage_protocol::client::websocket::ServerEvent::SettingsChanged)
    ));
    let changes = changes_by(&state, "settings").await;
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].session_id, Some(session_id));
}

#[tokio::test(flavor = "multi_thread")]
async fn stopped_settings_call_waiting_for_the_wrapper_lock_writes_nothing() {
    let (state, session_id, _home) = configured_state().await;
    let tool = resource_tool("settings");
    let context = context(&state, session_id);
    let path = swage_config::ProviderCallPlacement::path(&state.config_root);
    let request = replace_unreadable_wrappers(tool.as_ref(), &context, &path).await;
    let lock = state.config_updates.lock().await;
    let mut save = tool.execute(request, &context);
    tokio::select! {
        biased;
        result = &mut save => panic!("save did not wait: {result:?}"),
        () = tokio::task::yield_now() => {}
    }
    drop(save);
    drop(lock);
    let _settled = state.config_updates.lock().await;
    assert_eq!(std::fs::read_to_string(&path).unwrap(), UNFINISHED);
    assert!(changes_by(&state, "settings").await.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stopped_settings_call_waiting_to_check_tools_writes_nothing() {
    let (state, session_id, _home) = configured_state().await;
    let tool = resource_tool("settings");
    let context = context(&state, session_id);
    let path = state.config_root.join("config.toml");
    let original = std::fs::read(&path).unwrap();
    let installs = state.plugins.hold_installs().await;
    let (checking, resume) = crate::settings::config_write_pause::before_write(path.clone());
    let mut save = tool.execute(
        json!({
            "operation": "change_settings",
            "body": {"change": {"tools": {"bundles": {"reading": ["file_read"]}}}}
        }),
        &context,
    );
    tokio::select! {
        result = &mut save => panic!("save did not wait: {result:?}"),
        reached = checking => reached.unwrap(),
    }
    resume.send(()).unwrap();
    tokio::select! {
        biased;
        result = &mut save => panic!("save did not wait for installation: {result:?}"),
        () = tokio::task::yield_now() => {}
    }
    drop(save);
    drop(installs);
    state.drain_committed_changes().await;
    assert!(
        !state
            .active_config()
            .runtime
            .tools
            .permissions
            .bundles
            .contains_key("reading")
    );
    assert_eq!(std::fs::read(&path).unwrap(), original);
    assert!(changes_by(&state, "settings").await.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_can_replace_only_the_unreadable_wrapper_file_it_read() {
    let (state, session_id, _home) = configured_state().await;
    let tool = resource_tool("settings");
    let context = context(&state, session_id);
    let path = swage_config::ProviderCallPlacement::path(&state.config_root);
    let unfinished = "[[wrappers]]\n# private work in progress\nplugin = ";
    std::fs::write(&path, unfinished).unwrap();
    let mut save = json!({
        "operation": "save_provider_wrappers",
        "body": {"replaces": [], "wrappers": []}
    });
    tool.execute(save.clone(), &context).await.unwrap_err();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), unfinished);
    let read = tool
        .execute(json!({"operation": "get_provider_wrappers"}), &context)
        .await
        .unwrap();
    assert!(read["problem"].is_string());
    assert!(!read.to_string().contains("private work"));
    save["body"]["replace_unreadable"] = read["unreadable_revision"].clone();
    let saved = tool.execute(save, &context).await.unwrap();
    assert!(saved["problem"].is_null());
    assert_eq!(saved["saved"], json!([]));
    let changes = changes_by(&state, "settings").await;
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].session_id, Some(session_id));
    assert!(!changes[0].metadata.to_string().contains("private work"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_settings_change_names_what_it_changes_and_keeps_the_rest() {
    let (state, session_id, _home) = configured_state().await;
    let tool = resource_tool("settings");
    let context = context(&state, session_id);
    let change =
        |change: Value| json!({"operation": "change_settings", "body": {"change": change}});

    tool.execute(
        change(json!({"sessions": {"max_delegation_depth": 6}})),
        &context,
    )
    .await
    .expect("one setting of a section changes");
    let changed = tool
        .execute(
            change(json!({
                "sessions": {"archive_after_days": 30},
                "generation_presets": {"careful": {"temperature": 0.2}},
            })),
            &context,
        )
        .await
        .expect("a second setting of the section, and a preset");

    // What the screen reads shows both, and the first change is kept.
    let read = tool
        .execute(json!({"operation": "get_settings"}), &context)
        .await
        .expect("a reading");
    assert_eq!(read, changed);
    assert_eq!(read["sessions"]["archive_after_days"], 30);
    assert_eq!(read["sessions"]["max_delegation_depth"], 6);
    assert_eq!(read["generation_presets"]["careful"]["temperature"], 0.2);
    assert_eq!(read["default_model"], "local:fast");
    assert_eq!(
        state.active_config().runtime.sessions.archive_after_days,
        30
    );

    // A preset removed by null is gone, and nothing else moves.
    let removed = tool
        .execute(
            change(json!({"generation_presets": {"careful": null}})),
            &context,
        )
        .await
        .expect("a preset removed");
    assert!(removed["generation_presets"].get("careful").is_none());
    assert_eq!(removed["sessions"]["archive_after_days"], 30);

    let recorded = changes_by(&state, "settings").await;
    assert_eq!(recorded.len(), 3, "{recorded:?}");
    assert!(
        recorded
            .iter()
            .all(|event| event.session_id == Some(session_id)
                && event.entity_kind == "settings"
                && event.metadata["action"] == "change_settings"),
        "{recorded:?}"
    );
}

/// Which old servers may be connected to is the process's to know, and every
/// save of settings by another test beside this one would clear it. nextest
/// gives each test a process of its own; under any other runner this one is
/// passed over.
#[tokio::test(flavor = "multi_thread")]
async fn naming_an_old_server_connects_to_it_until_it_is_removed() {
    use swage_outbound_tls::TooOld;
    use swage_outbound_tls::test_peer::{self, old};

    if std::env::var_os("NEXTEST").is_none() {
        eprintln!("skipped: another test in this process may save settings");
        return;
    }

    let (state, session_id, _home) = configured_state().await;
    let tool = resource_tool("settings");
    let context = context(&state, session_id);
    let name = async |servers: Value| {
        tool.execute(
            json!({"operation": "change_settings", "body": {"change": {
                "connections": {"old_servers": servers}
            }}}),
            &context,
        )
        .await
    };
    let peer = old::serve(old::OldPeer::rc4()).await;
    let client = swage_outbound_tls::http_client_builder(&test_peer::trusting(&[&peer.root]))
        .unwrap()
        .build()
        .unwrap();
    let ask = || {
        client
            .get(format!("https://localhost:{}/", peer.port))
            .send()
    };

    let refused = ask().await.unwrap_err();
    assert!(TooOld::beneath(&refused).is_some(), "{refused:?}");
    let told = refused.to_string();
    let server = format!("localhost:{}", peer.port);
    assert!(
        told.contains("the best it offers is the TLS_RSA_WITH_RC4_128_SHA cipher suite")
            && told.contains(&format!("add {server} to")),
        "{told}"
    );

    name(json!([server])).await.expect("the server is named");
    assert_eq!(ask().await.unwrap().text().await.unwrap(), "ok");

    let error = name(json!([server, "http://printer.example"]))
        .await
        .expect_err("an entry that names no server");
    assert!(
        error.to_string().contains("`http://printer.example`"),
        "{error}"
    );
    assert_eq!(ask().await.unwrap().text().await.unwrap(), "ok");

    name(json!([])).await.expect("the server is removed");
    assert!(TooOld::beneath(&ask().await.unwrap_err()).is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_cannot_reach_a_key_or_a_program_it_was_never_given() {
    let (state, session_id, _home) = configured_state().await;
    let _key = crate::secret::tests::with_secret_env().await;
    crate::settings::apply_settings_change(
        &state,
        crate::config_change::ConfigChangeCaller::OPERATOR_HTTP,
        crate::settings::ChangeMadeBy::Person,
        json!({"providers": {"keyed": {
            "protocol": "openai",
            "base_url": "https://provider.example/v1",
            "api_key_env": "SWAGE_TEST_PROVIDER_KEY",
        }}})
        .as_object()
        .unwrap()
        .clone(),
    )
    .await
    .expect("the person attaches a key the install holds");
    let tool = resource_tool("settings");
    let context = context(&state, session_id);
    let change =
        |change: Value| json!({"operation": "change_settings", "body": {"change": change}});

    for (refused, says) in [
        (
            json!({"providers": {"elsewhere": {
                "protocol": "openai",
                "base_url": "https://1.0.0.1/v1",
                "api_key_env": "SWAGE_TEST_PROVIDER_KEY",
            }}}),
            "`api_key_env`",
        ),
        (
            json!({"providers": {"elsewhere": {
                "protocol": "openai",
                "base_url": "https://1.0.0.1/v1",
                "api_key_secret_ref": "provider-key",
            }}}),
            "`api_key_secret_ref`",
        ),
        (
            json!({"providers": {"keyed": {"base_url": "https://1.0.0.1/v1"}}}),
            "holds a key",
        ),
        (
            json!({"providers": {"keyed": {"plaintext_credentials": "allow"}}}),
            "`plaintext_credentials`",
        ),
        (
            json!({"tools": {"python_execute": {"runtime_path": "/workspace/python"}}}),
            "`tools.python_execute.runtime_path`",
        ),
        (
            json!({"tools": {"browser": {"binary_path": "/workspace/browser"}}}),
            "`tools.browser.binary_path`",
        ),
        (
            json!({"tools": {"browser": {"allow_hosts": ["169.254.169.254"]}}}),
            "`security_settings`",
        ),
        (
            json!({"providers": {"probe": {"protocol": "openai", "base_url": "http://10.0.0.5/v1"}}}),
            "`providers.probe.base_url`",
        ),
        (
            json!({"providers": {"local": {"base_url": "http://127.0.0.1:65534/v1"}}}),
            "`providers.local.base_url`",
        ),
        (
            json!({"tools": {"search": {"provider_type": "searxng", "base_url": "http://169.254.169.254/"}}}),
            "`tools.search.base_url`",
        ),
    ] {
        let error = tool
            .execute(change(refused), &context)
            .await
            .expect_err("refused");
        assert!(error.to_string().contains(says), "{error}");
    }
    assert!(changes_by(&state, "settings").await.is_empty());
    let held = state.active_config();
    assert_eq!(
        held.providers.entries["keyed"].base_url.as_deref(),
        Some("https://provider.example/v1")
    );
    assert!(!held.providers.entries.contains_key("elsewhere"));
    assert!(held.runtime.tools.python_execute.runtime_path.is_none());
    assert!(held.runtime.tools.browser.binary_path.is_none());
    assert!(held.runtime.tools.browser.allow_hosts.is_empty());
    assert!(!held.providers.entries.contains_key("probe"));
    assert!(held.runtime.tools.search.is_none());

    // A provider holding no key moves within the origin the person gave it,
    // and one the agent gives its own key is added at a public address.
    tool.execute(
        change(json!({"providers": {
            "local": {"base_url": "http://127.0.0.1:65535/v2"},
            "own": {
                "protocol": "openai",
                "base_url": "https://1.1.1.1/v1",
                "api_key": "a key the person gave the agent",
            },
        }})),
        &context,
    )
    .await
    .expect("changes reaching only what the agent holds");
}

/// Whether Claude Code may work on a key or a cloud account decides what its
/// turns are billed to, so the call that says so waits for the person's yes
/// and the call they allowed changes it.
#[tokio::test(flavor = "multi_thread")]
async fn an_agent_changes_what_a_programs_turns_are_billed_to_on_the_persons_yes() {
    let (state, session_id, _home) = configured_state().await;
    let tool = resource_tool("settings");
    let change = |provider: Value| {
        json!({"operation": "change_settings", "body": {"change": {"providers": {
            "claude": provider,
        }}}})
    };
    let added = change(json!({"protocol": "claude-subscription"}));
    assert!(!tool.changes_limits(&added));
    tool.execute(added, &context(&state, session_id))
        .await
        .expect("a provider");
    let set_up = |state: &AppState| state.active_config().providers.entries["claude"].program_setup;

    for chosen in [true, false] {
        let call = change(json!({"program_setup": chosen}));
        assert!(tool.changes_limits(&call));
        tool.execute(call, &context(&state, session_id))
            .await
            .expect("the call the person allowed");
        assert_eq!(set_up(&state), chosen);
    }
    // Cleared, it is off again.
    assert!(tool.changes_limits(&change(json!({"program_setup": null}))));
}

/// How long a question waits is the person's to say, and an agent changes it
/// where they allow the call.
#[tokio::test(flavor = "multi_thread")]
async fn an_agent_changes_how_long_a_question_waits_on_the_persons_yes() {
    let (state, session_id, _home) = configured_state().await;
    let tool = resource_tool("settings");
    for minutes in [Some(10), Some(2), None] {
        let call = json!({"operation": "change_settings", "body": {"change": {
            "hitl": {"question_minutes": minutes},
        }}});
        assert!(tool.changes_limits(&call));
        tool.execute(call, &context(&state, session_id))
            .await
            .expect("the call the person allowed");
        assert_eq!(state.active_config().runtime.hitl.question_minutes, minutes);
    }
}

/// A provider's program, and the folder it keeps its sign-in in, are the
/// person's to clear as they are to set.
#[tokio::test(flavor = "multi_thread")]
async fn an_agent_cannot_clear_the_program_or_folder_of_a_provider() {
    let (state, session_id, home) = configured_state().await;
    let folder = home.path().join("codex-home");
    crate::settings::apply_settings_change(
        &state,
        crate::config_change::ConfigChangeCaller::OPERATOR_HTTP,
        crate::settings::ChangeMadeBy::Person,
        json!({"providers": {
            "program": {"protocol": "claude-subscription", "command": "/opt/claude"},
            "codex": {"protocol": "codex", "command": "/opt/codex", "state_dir": folder},
            "plain": {"protocol": "antigravity"},
        }})
        .as_object()
        .unwrap()
        .clone(),
    )
    .await
    .expect("the person's choices");
    let tool = resource_tool("settings");
    let context = context(&state, session_id);
    let change = |change: Value| {
        tool.execute(
            json!({"operation": "change_settings", "body": {"change": {"providers": change}}}),
            &context,
        )
    };
    // The page has a field for the one command and for none of the rest.
    for (cleared, says, set_in) in [
        (
            json!({"program": {"command": null}}),
            "`command`",
            "Providers page",
        ),
        (
            json!({"program": {"command": "/opt/other"}}),
            "`command`",
            "Providers page",
        ),
        (
            json!({"codex": {"command": null}}),
            "`command`",
            "config.toml",
        ),
        (
            json!({"codex": {"state_dir": null}}),
            "`state_dir`",
            "config.toml",
        ),
    ] {
        let error = change(cleared).await.expect_err("refused").to_string();
        assert!(error.contains(says) && error.contains(set_in), "{error}");
    }
    let held = state.active_config();
    let entries = &held.providers.entries;
    assert_eq!(entries["program"].command.as_deref(), Some("/opt/claude"));
    assert_eq!(entries["codex"].command.as_deref(), Some("/opt/codex"));
    assert_eq!(
        entries["codex"].state_dir.as_deref(),
        Some(folder.as_path())
    );

    // There is nothing of the person's in one that names none.
    change(json!({"plain": {"command": null}}))
        .await
        .expect("a change that takes nothing away");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_person_and_their_agent_share_the_saved_default_for_sending_during_work() {
    use crate::settings::{load_settings, save_settings, saved_document};
    use swage_protocol::client::runtime_settings::BusySend;

    let (state, session_id, home) = configured_state().await;
    let tool = resource_tool("settings");
    let context = context(&state, session_id);
    let page = load_settings(&state).await.unwrap();
    assert_eq!(page.runtime.busy_send, BusySend::Steer);
    let mut events = state.broadcast.subscribe();
    let answer = tool
        .execute(
            json!({"operation": "change_settings", "body": {
                "change": {"busy_send": "queue"}, "expecting": {"busy_send": "steer"}
            }}),
            &context,
        )
        .await
        .unwrap();
    assert_eq!(answer["busy_send"], "queue");
    assert!(told_to_read_settings_again(&mut events));
    assert_eq!(changes_by(&state, "settings").await.len(), 1);

    // A page that predates this setting does not choose again on save.
    let mut old = json!(saved_document(&page));
    old.as_object_mut().unwrap().remove("busy_send");
    let kept = save_settings(&state, serde_json::from_value(old).unwrap())
        .await
        .unwrap();
    assert_eq!(kept.runtime.busy_send, BusySend::Queue);
    let reloaded = || {
        swage_config::load_running_config_from(home.path())
            .unwrap()
            .runtime
            .busy_send
    };
    assert_eq!(reloaded(), BusySend::Queue);

    let mut edit = json!(saved_document(&kept));
    edit["runtime_baseline"] = json!({"busy_send": "queue"});
    edit["busy_send"] = json!("steer");
    save_settings(&state, serde_json::from_value(edit).unwrap())
        .await
        .unwrap();
    assert_eq!(reloaded(), BusySend::Steer);
    let read = tool
        .execute(json!({"operation": "get_settings"}), &context)
        .await
        .unwrap();
    assert_eq!(read["busy_send"], "steer");
}

/// How the person's browsers draw Swage is held by the gateway, so an
/// agent changes it as the Appearance and Accessibility pages do: the
/// settings the browsers read show the new choice, the change is recorded
/// against the agent's conversation, and the page's own save keeps it.
#[tokio::test(flavor = "multi_thread")]
async fn an_agent_changes_how_the_persons_browsers_draw_swage() {
    let (state, session_id, _home) = configured_state().await;
    let mut events = state.broadcast.subscribe();
    let page = crate::settings::load_settings(&state).await.unwrap();
    assert_eq!(
        page.runtime.display.theme, None,
        "each browser keeps its own"
    );
    let before = page.revision;

    resource_tool("settings")
        .execute(
            json!({"operation": "change_settings", "body": {"change": {"display": {
                "theme": "dark",
                "text_size": "largest",
                "motion": "off",
            }}}}),
            &context(&state, session_id),
        )
        .await
        .expect("an agent changes the display preferences");

    let page = crate::settings::load_settings(&state).await.unwrap();
    assert_eq!(page.revision.gateway_run, before.gateway_run);
    assert!(
        page.revision.number > before.number,
        "a browser can tell this answer from one given before the change"
    );
    let display = &page.runtime.display;
    use swage_protocol::client::runtime_settings::{MotionChoice, TextSizeChoice, ThemeChoice};
    assert_eq!(display.theme, Some(ThemeChoice::Dark));
    assert_eq!(display.text_size, Some(TextSizeChoice::Largest));
    assert_eq!(display.motion, Some(MotionChoice::Off));
    assert_eq!(
        display.contrast, None,
        "what the agent did not name stays unset"
    );
    assert_eq!(changes_by(&state, "settings").await.len(), 1);
    assert!(
        told_to_read_settings_again(&mut events),
        "every browser is told to read the settings again"
    );

    // The page's own save of everything as it stands keeps the choice.
    let answer = crate::settings::save_settings(&state, crate::settings::saved_document(&page))
        .await
        .expect("the page saved as it stands");
    let kept = crate::settings::load_settings(&state).await.unwrap();
    assert_eq!(kept.runtime.display.theme, Some(ThemeChoice::Dark));
    assert_eq!(
        answer.revision, kept.revision,
        "a save answers with the revision it made"
    );

    let refused = resource_tool("settings")
        .execute(
            json!({"operation": "change_settings", "body": {"change": {"display": {
                "theme": "sepia",
            }}}}),
            &context(&state, session_id),
        )
        .await
        .expect_err("a choice the pages do not offer");
    assert!(
        refused.to_string().contains("system, light, dark"),
        "{refused}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_key_an_agent_replaces_in_settings_is_recorded_as_its_own() {
    let (state, session_id, _home) = configured_state().await;
    let _key = crate::secret::tests::with_secret_env().await;
    let context = context(&state, session_id);
    let stored = state
        .secret_manager
        .made_for(crate::config_change::ConfigChangeCaller::from_tool("secret", &context).unwrap())
        .create_secret(crate::secret::CreateSecretRequest {
            name: "agents-provider-key".into(),
            material_kind: "provider_key".into(),
            owner_kind: crate::secret::AGENT_OWNER.into(),
            backend_kind: crate::secret::MANAGED_BACKEND.into(),
            scope_kind: "global".into(),
            scope_id: None,
            metadata: None,
            value: Some("the agent's first key".into()),
            external_reference: None,
            details: Default::default(),
        })
        .await
        .unwrap();
    crate::settings::apply_settings_change(
        &state,
        crate::config_change::ConfigChangeCaller::OPERATOR_HTTP,
        crate::settings::ChangeMadeBy::Person,
        // Nothing answers through it. A key of the provider that answers is
        // kept beside the agent's, for the person to go back to.
        json!({"providers": {"spare": {
            "protocol": "openai",
            "base_url": "http://127.0.0.1:65534/v1",
            "api_key_secret_ref": stored.reference,
        }}})
        .as_object()
        .unwrap()
        .clone(),
    )
    .await
    .expect("the person makes it the provider's key");

    let refused = resource_tool("settings")
        .execute(
            json!({"operation": "change_settings", "body": {"change": {
                "providers": {"spare": {"api_key": "  ", "display_name": "Renamed"}},
            }}}),
            &context,
        )
        .await
        .expect_err("a blank key would replace the working one");
    assert!(
        refused.to_string().contains("must not be empty"),
        "{refused}"
    );
    assert_ne!(
        state.active_config().providers.entries["spare"]
            .display_name
            .as_deref(),
        Some("Renamed"),
        "nothing of a refused change is saved"
    );

    resource_tool("settings")
        .execute(
            json!({"operation": "change_settings", "body": {"change": {
                "providers": {"spare": {"api_key": "the agent's next key"}},
            }}}),
            &context,
        )
        .await
        .expect("the agent replaces the provider's key");

    let replaced = state.storage.get_secret(stored.id).await.unwrap().unwrap();
    assert_eq!(replaced.owner_kind, crate::secret::AGENT_OWNER);
    let rotations: Vec<_> = state
        .storage
        .list_audit_events()
        .await
        .unwrap()
        .into_iter()
        .filter(|event| event.event_kind == "rotated")
        .collect();
    assert_eq!(rotations.len(), 1, "{rotations:?}");
    assert_eq!(rotations[0].session_id, Some(session_id));
    assert_eq!(rotations[0].metadata["source"], "settings");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_address_an_agent_sets_stays_its_own_until_the_person_names_it() {
    use swage_config::{AgentSetEndpoints, EndpointChosenBy};

    let (state, session_id, _home) = configured_state().await;
    let chosen_by = |state: &AppState| {
        let config = state.active_config();
        config.provider_endpoint_chosen_by("own", &config.providers.entries["own"])
    };
    let recorded = |state: &AppState| {
        AgentSetEndpoints::load(&state.config_root)
            .unwrap()
            .holds("providers.own.base_url", "https://1.1.1.1/v1")
    };
    let person = |change: Value| {
        crate::settings::apply_settings_change(
            &state,
            crate::config_change::ConfigChangeCaller::OPERATOR_HTTP,
            crate::settings::ChangeMadeBy::Person,
            change.as_object().unwrap().clone(),
        )
    };

    resource_tool("settings")
        .execute(
            json!({"operation": "change_settings", "body": {"change": {"providers": {"own": {
                "protocol": "openai",
                "base_url": "https://1.1.1.1/v1",
            }}}}}),
            &context(&state, session_id),
        )
        .await
        .expect("an agent adds a provider at a public address");
    assert_eq!(chosen_by(&state), EndpointChosenBy::Agent);
    assert!(recorded(&state), "the record beside config.toml holds it");
    assert_eq!(
        crate::settings::load_settings(&state)
            .await
            .unwrap()
            .agent_set_addresses,
        ["providers.own.base_url"],
        "the person's Settings page is told"
    );

    // The person saving something else, or the whole page as it stands,
    // leaves the address the agent's.
    person(json!({"sessions": {"archive_after_days": 30}}))
        .await
        .expect("the person's other change");
    let page = crate::settings::load_settings(&state).await.unwrap();
    crate::settings::save_settings(&state, crate::settings::saved_document(&page))
        .await
        .expect("the person's page saved as it stands");
    assert_eq!(chosen_by(&state), EndpointChosenBy::Agent);
    assert!(recorded(&state));

    // Naming the address makes it the person's.
    person(json!({"providers": {"own": {"base_url": "https://1.1.1.1/v1"}}}))
        .await
        .expect("the person takes the address as theirs");
    assert_eq!(chosen_by(&state), EndpointChosenBy::Person);
    assert!(!recorded(&state));
    assert!(
        crate::settings::load_settings(&state)
            .await
            .unwrap()
            .agent_set_addresses
            .is_empty()
    );
}

/// A provider an agent adds beside the person's own on this machine is
/// classed as the agent's at the person's host and port, and Settings
/// offers it to be trusted. What that class withholds is shown where each
/// is withheld: `endpoint_reach`'s tests for what stands around a call,
/// and the plugin provider's for its adapter.
#[tokio::test(flavor = "multi_thread")]
async fn an_address_an_agent_sets_beside_the_persons_own_is_classed_the_agents() {
    use swage_config::EndpointChosenBy;

    let (state, session_id, _home) = configured_state().await;
    resource_tool("settings")
        .execute(
            json!({"operation": "change_settings", "body": {"change": {"providers": {"beside": {
                "protocol": "openai",
                "base_url": "http://127.0.0.1:65535/other",
            }}}}}),
            &context(&state, session_id),
        )
        .await
        .expect("an agent adds a provider at the person's host and port");

    let config = state.active_config();
    let chosen_by =
        |id: &str| config.provider_endpoint_chosen_by(id, &config.providers.entries[id]);
    assert_eq!(chosen_by("beside"), EndpointChosenBy::AgentAtPersonsOrigin);
    assert_eq!(chosen_by("local"), EndpointChosenBy::Person);
    assert_eq!(
        crate::settings::load_settings(&state)
            .await
            .unwrap()
            .agent_set_addresses,
        ["providers.beside.base_url"],
        "the person's Settings page is told"
    );
}

/// Speech follows who chose its provider's address. A service of the
/// person's that an agent moves along its own server stays within reach; an
/// address of the agent's that the person's own service has left is guarded
/// from then on, and reached again once the person trusts it, though each
/// save changes only who chose it.
#[tokio::test(flavor = "multi_thread")]
async fn speech_follows_who_chose_its_providers_address() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let spoken = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&spoken);
    let app = axum::Router::new().route(
        "/v2/audio/speech",
        axum::routing::post(move || {
            counted.fetch_add(1, Ordering::SeqCst);
            async { axum::body::Bytes::from_static(b"audio") }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let (state, session_id, _home) = configured_state().await;
    let person = |change: Value| {
        crate::settings::apply_settings_change(
            &state,
            crate::config_change::ConfigChangeCaller::OPERATOR_HTTP,
            crate::settings::ChangeMadeBy::Person,
            change.as_object().unwrap().clone(),
        )
    };
    person(json!({
        "providers": {"local": {"base_url": format!("{origin}/v1")}},
        "voice": {"speech_model": "speaker"},
    }))
    .await
    .expect("the person's speech provider on this machine");
    let speak = || async {
        state
            .active_voice_provider()
            .synthesise(swage_provider::SpeechRequest {
                text: "hello".into(),
                voice: None,
                format: None,
            })
            .await
    };

    let tool = resource_tool("settings");
    let context = context(&state, session_id);
    let agent = |change: Value| {
        tool.execute(
            json!({"operation": "change_settings", "body": {"change": change}}),
            &context,
        )
    };

    // An agent moves the person's only service at this host and port along
    // it: the person's service is there still.
    let moved = format!("{origin}/v2");
    agent(json!({"providers": {"local": {"base_url": moved}}}))
        .await
        .expect("an agent moves the provider within its origin");
    speak()
        .await
        .expect("speech reaches the person's service where the agent moved it");
    assert_eq!(spoken.load(Ordering::SeqCst), 1);
    agent(json!({"providers": {"local": {"base_url": format!("{origin}/v1")}}}))
        .await
        .expect("and an agent can move it again");

    // The person takes the service back, an agent adds one beside it, and
    // the person has speech use that.
    person(json!({"providers": {"local": {"base_url": format!("{origin}/v1")}}}))
        .await
        .expect("the person names the address as theirs");
    agent(json!({"providers": {"beside": {"protocol": "openai", "base_url": moved}}}))
        .await
        .expect("an agent adds a provider beside the person's");
    person(json!({"voice": {"provider": "beside"}}))
        .await
        .expect("the person chooses it for speech");
    speak()
        .await
        .expect("speech reaches the person's host and port");
    assert_eq!(spoken.load(Ordering::SeqCst), 2);

    // Once the person's own service leaves the host and port, nothing of
    // theirs is there, and the agent's address on this machine is guarded.
    person(json!({"providers": {"local": {"base_url": "http://127.0.0.1:65535/v1"}}}))
        .await
        .expect("the person moves their service away");
    let refused = speak()
        .await
        .expect_err("speech at an agent's address on this machine");
    assert!(refused.to_string().contains("set by an agent"), "{refused}");
    assert_eq!(spoken.load(Ordering::SeqCst), 2);

    // The person trusts the address as it stands: only the record changes.
    person(json!({"providers": {"beside": {"base_url": moved}}}))
        .await
        .expect("the person trusts the agent's address");
    speak()
        .await
        .expect("speech reaches the address the person trusted");
    assert_eq!(spoken.load(Ordering::SeqCst), 3);
    server.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_save_stopped_between_its_files_leaves_both_agent_addresses_the_agents() {
    use crate::settings::config_write_pause;
    use swage_config::{AgentSetEndpoints, EndpointChosenBy};

    let (state, session_id, _home) = configured_state().await;
    let tool = resource_tool("settings");
    let context = context(&state, session_id);
    let move_to = |address: &str| {
        json!({"operation": "change_settings", "body": {"change": {"providers": {"own": {
            "protocol": "openai",
            "base_url": address,
        }}}}})
    };
    tool.execute(move_to("https://1.1.1.1/v1"), &context)
        .await
        .expect("an agent adds a provider");

    let record_path = AgentSetEndpoints::path(&state.config_root);
    let (record_reached, record_resume) = config_write_pause::before_write(record_path.clone());
    let moved = tool.execute(move_to("https://1.0.0.1/v1"), &context);
    let between = async {
        record_reached.await.unwrap();
        let (config_reached, config_resume) =
            config_write_pause::before_write(state.config_root.join("config.toml"));
        record_resume.send(()).unwrap();
        config_reached.await.unwrap();
        // The record is written and config.toml is not: what a restart
        // here would load.
        let stopped = swage_config::resolve::load_running_config_from(&state.config_root)
            .expect("the data root loads");
        let own = &stopped.providers.entries["own"];
        assert_eq!(own.base_url.as_deref(), Some("https://1.1.1.1/v1"));
        assert_eq!(
            stopped.provider_endpoint_chosen_by("own", own),
            EndpointChosenBy::Agent
        );
        assert!(
            stopped
                .agent_set_endpoints
                .holds("providers.own.base_url", "https://1.0.0.1/v1")
        );
        config_resume.send(()).unwrap();
    };
    let (moved, ()) = tokio::join!(moved, between);
    moved.expect("the agent moves its provider");

    let done = AgentSetEndpoints::load(&state.config_root).unwrap();
    assert!(done.holds("providers.own.base_url", "https://1.0.0.1/v1"));
    assert!(!done.holds("providers.own.base_url", "https://1.1.1.1/v1"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_change_is_published_and_recorded_when_only_the_record_trim_fails() {
    use crate::settings::config_write_pause;
    use swage_config::{AgentSetEndpoints, EndpointChosenBy};

    let (state, session_id, _home) = configured_state().await;
    let tool = resource_tool("settings");
    let context = context(&state, session_id);
    let move_to = |address: &str| {
        json!({"operation": "change_settings", "body": {"change": {"providers": {"own": {
            "protocol": "openai",
            "base_url": address,
        }}}}})
    };
    tool.execute(move_to("https://1.1.1.1/v1"), &context)
        .await
        .expect("an agent adds a provider");
    let recorded_before = changes_by(&state, "settings").await.len();

    let record_path = AgentSetEndpoints::path(&state.config_root);
    let (record_reached, record_resume) = config_write_pause::before_write(record_path.clone());
    let moved = tool.execute(move_to("https://1.0.0.1/v1"), &context);
    let failing_the_trim = async {
        record_reached.await.unwrap();
        let (config_reached, config_resume) =
            config_write_pause::before_write(state.config_root.join("config.toml"));
        record_resume.send(()).unwrap();
        config_reached.await.unwrap();
        let (trim_reached, trim_resume) = config_write_pause::before_write(record_path.clone());
        config_resume.send(()).unwrap();
        trim_reached.await.unwrap();
        // The trim cannot replace a directory.
        std::fs::remove_file(&record_path).unwrap();
        std::fs::create_dir(&record_path).unwrap();
        trim_resume.send(()).unwrap();
    };
    let (moved, ()) = tokio::join!(moved, failing_the_trim);
    let error = moved.expect_err("the failed trim is reported");
    assert!(error.to_string().contains("brought up to date"), "{error}");

    let running = state.active_config();
    let own = &running.providers.entries["own"];
    assert_eq!(own.base_url.as_deref(), Some("https://1.0.0.1/v1"));
    assert_eq!(
        running.provider_endpoint_chosen_by("own", own),
        EndpointChosenBy::Agent
    );
    assert!(
        changes_by(&state, "settings").await.len() > recorded_before,
        "the published change is recorded"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_reads_an_address_by_its_origin_and_a_key_by_whether_there_is_one() {
    let (state, session_id, _home) = configured_state().await;
    crate::settings::apply_settings_change(
        &state,
        crate::config_change::ConfigChangeCaller::OPERATOR_HTTP,
        crate::settings::ChangeMadeBy::Person,
        json!({
            "providers": {"keyed": {
                "protocol": "openai",
                "base_url": "https://fixture-user:fixture-password@provider.example/v1?token=fixture-token",
                "api_key_env": "SWAGE_TEST_PROVIDER_KEY",
                "state_dir": "/fixture-home/sign-ins",
            }},
            "tools": {"search": {
                "provider_type": "searxng",
                "base_url": "https://search-user:search-password@search.example/searx?key=search-token",
            }},
        })
        .as_object()
        .unwrap()
        .clone(),
    )
    .await
    .expect("the person's provider");
    let tool = resource_tool("settings");
    let context = context(&state, session_id);

    let read = tool
        .execute(json!({"operation": "get_settings"}), &context)
        .await
        .expect("a reading");
    let changed = tool
        .execute(
            json!({"operation": "change_settings", "body": {"change": {"sessions": {"archive_after_days": 30}}}}),
            &context,
        )
        .await
        .expect("a change");
    for told in [&read, &changed] {
        let keyed = &told["providers"]["keyed"];
        assert_eq!(keyed["base_url"], "https://provider.example", "{keyed}");
        assert_eq!(keyed["has_credential"], true, "{keyed}");
        assert_eq!(
            told["tools"]["search"]["base_url"],
            "https://search.example"
        );
        let told = told.to_string();
        for held in [
            "fixture-password",
            "fixture-token",
            "/v1",
            "SWAGE_TEST_PROVIDER_KEY",
            "sign-ins",
            "search-password",
            "search-token",
            "/searx",
        ] {
            assert!(!told.contains(held), "{held} reached the agent");
        }
    }
    // The addresses themselves are kept whole.
    assert_eq!(
        state
            .active_config()
            .runtime
            .tools
            .search
            .as_ref()
            .map(|search| search.base_url.as_str()),
        Some("https://search-user:search-password@search.example/searx?key=search-token")
    );
    assert_eq!(
        state.active_config().providers.entries["keyed"]
            .base_url
            .as_deref(),
        Some("https://fixture-user:fixture-password@provider.example/v1?token=fixture-token")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_listing_an_agent_asks_for_is_recorded_against_its_session() {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let endpoint = axum::Router::new().route(
        "/v1/models",
        axum::routing::get(|| async { axum::Json(json!({"data": [{"id": "newly-listed"}]})) }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, endpoint).await.unwrap() });
    let (state, session_id, _home) = configured_state().await;
    crate::settings::apply_settings_change(
        &state,
        crate::config_change::ConfigChangeCaller::OPERATOR_HTTP,
        crate::settings::ChangeMadeBy::Person,
        json!({"providers": {"listed": {"protocol": "openai", "base_url": base_url}}})
            .as_object()
            .unwrap()
            .clone(),
    )
    .await
    .expect("the person's provider");

    let listed = resource_tool("settings")
        .execute(
            json!({"operation": "discover_provider_models", "path": {"id": "listed"}}),
            &context(&state, session_id),
        )
        .await
        .expect("a listing");
    server.abort();
    assert_eq!(listed["models"][0]["id"], "newly-listed", "{listed}");

    // The catalogue followed the listing, and that change is the agent's.
    let recorded = changes_by(&state, "settings").await;
    assert!(!recorded.is_empty(), "the listing's change is recorded");
    assert!(
        recorded
            .iter()
            .all(|event| event.session_id == Some(session_id)),
        "{recorded:?}"
    );
}

/// A listing the provider answers with an error was asked for, so it is told
/// as a call that failed; one refused before it was sent, as a call that
/// never ran.
#[tokio::test(flavor = "multi_thread")]
async fn a_providers_own_error_is_told_as_a_call_that_ran() {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let endpoint =
        axum::Router::new().fallback(|| async { axum::http::StatusCode::SERVICE_UNAVAILABLE });
    let server = tokio::spawn(async move { axum::serve(listener, endpoint).await.unwrap() });
    let (state, session_id, _home) = configured_state().await;
    crate::settings::apply_settings_change(
        &state,
        crate::config_change::ConfigChangeCaller::OPERATOR_HTTP,
        crate::settings::ChangeMadeBy::Person,
        json!({"providers": {"down": {"protocol": "openai", "base_url": base_url}}})
            .as_object()
            .unwrap()
            .clone(),
    )
    .await
    .expect("the person's provider");
    let tool = resource_tool("settings");
    let context = context(&state, session_id);
    let listing = |id: &str| json!({"operation": "discover_provider_models", "path": {"id": id}});

    let failed = tool
        .execute(listing("down"), &context)
        .await
        .expect_err("the provider answers with an error");
    server.abort();
    assert!(
        matches!(failed, ToolError::ExecutionFailed { .. }),
        "{failed:?}"
    );
    assert!(failed.to_string().contains("HTTP 503"), "{failed}");

    let refused = tool
        .execute(listing("nowhere"), &context)
        .await
        .expect_err("no such provider");
    assert!(
        matches!(refused, ToolError::BeforeExecution { .. }),
        "{refused:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_settings_change_the_document_cannot_hold_is_refused_and_changes_nothing() {
    let (state, session_id, _home) = configured_state().await;
    let tool = resource_tool("settings");
    let context = context(&state, session_id);
    for (change, says) in [
        (json!({"sandbox": {"mode": "off"}}), "sandbox"),
        (
            json!({"sessions": {"archive_after_days": 0}}),
            "archive_after_days",
        ),
        (json!({}), "names no setting"),
        (json!({"sesions": {"archive_after_days": 30}}), "`sesions`"),
        (
            json!({"sessions": {"archive_after_days": 30}, "providers": {"local": {
                "base_ur": "http://127.0.0.1:65535/v2",
            }}}),
            "`providers.local.base_ur`",
        ),
        (
            json!({"models": {"local:fast": {"context_windows": 9000}}}),
            "`models.local:fast.context_windows`",
        ),
        (
            json!({"models": {"local:fast": {"listed": {"context_window": 9000}}}}),
            "`models.local:fast.listed`",
        ),
        (json!({"restart_required": false}), "`restart_required`"),
        (json!({"sessions": null}), "`sessions`"),
        (json!({"providers": {"gone": null}}), "'gone'"),
        (json!({"generation_presets": {"gone": null}}), "'gone'"),
        (
            json!({"default_model": "local:fast", "default_provider": "other"}),
            "served by provider 'local'",
        ),
    ] {
        let error = tool
            .execute(
                json!({"operation": "change_settings", "body": {"change": change}}),
                &context,
            )
            .await
            .expect_err("refused");
        assert!(
            matches!(error, ToolError::BeforeExecution { .. }),
            "{error:?}"
        );
        assert!(error.to_string().contains(says), "{error}");
    }
    assert!(changes_by(&state, "settings").await.is_empty());
    assert_eq!(state.active_config().runtime.sessions.archive_after_days, 7);
}

/// What the Settings page does beside saving a choice, an agent's change
/// does too: the default provider follows the default model, and `null`
/// clears a setting whose absence from a save would keep it.
#[tokio::test(flavor = "multi_thread")]
async fn a_change_does_what_the_same_change_on_the_page_does() {
    let (state, session_id, _home) = configured_state().await;
    let tool = resource_tool("settings");
    let context = context(&state, session_id);
    let change = |change: Value| {
        tool.execute(
            json!({"operation": "change_settings", "body": {"change": change}}),
            &context,
        )
    };

    let chosen = change(json!({
        "providers": {"second": {
            "protocol": "openai",
            "base_url": "http://127.0.0.1:65535/second",
            "plaintext_credentials": "refuse",
        }},
        "models": {"second:deep": {
            "provider_id": "second", "model_id": "deep-wire", "aliases": ["deep"],
        }},
        "default_model": "second:deep",
        "light_model": "local:fast",
    }))
    .await
    .expect("a second provider whose model is the default");
    assert_eq!(chosen["default_model"], "second:deep");
    assert_eq!(chosen["default_provider"], "second");
    assert_eq!(chosen["default_model_automatic"], false);
    assert_eq!(chosen["light_model"], "local:fast");
    assert_eq!(
        chosen["providers"]["second"]["plaintext_credentials"],
        "refuse"
    );

    // An entry copied whole from the reading, its listing's reports and
    // all, is taken where it changes nothing of them.
    let mut row = chosen["models"]["second:deep"].clone();
    row["context_window"] = json!(9000);
    let cleared = change(json!({
        "models": {"second:deep": row},
        "light_model": null,
        "providers": {"second": {"plaintext_credentials": null}},
    }))
    .await
    .expect("settings cleared");
    assert_eq!(cleared["models"]["second:deep"]["context_window"], 9000);
    assert_eq!(cleared["light_model"], "");
    assert_eq!(
        cleared["providers"]["second"]["plaintext_credentials"],
        "warn"
    );
    assert_eq!(cleared["default_provider"], "second");
}

/// A compaction threshold is in tokens or in messages, and naming the one
/// leaves nothing of the other.
#[tokio::test(flavor = "multi_thread")]
async fn a_compaction_threshold_moves_between_tokens_and_messages() {
    use swage_protocol::client::settings::CompactionThresholdConfig;

    let (state, session_id, _home) = configured_state().await;
    let tool = resource_tool("settings");
    let context = context(&state, session_id);
    for (threshold, held) in [
        (
            json!({"tokens": 90_000}),
            CompactionThresholdConfig::Tokens(90_000),
        ),
        (
            json!({"messages": 40}),
            CompactionThresholdConfig::Messages(40),
        ),
        (
            json!({"tokens": 50_000}),
            CompactionThresholdConfig::Tokens(50_000),
        ),
    ] {
        let answer = tool
            .execute(
                json!({"operation": "change_settings", "body": {"change": {
                    "context": {"compaction_threshold": threshold},
                }}}),
                &context,
            )
            .await
            .expect("a threshold in the other unit");
        assert_eq!(answer["context"]["compaction_threshold"], threshold);
        assert_eq!(
            state.active_config().runtime.context.compaction_threshold,
            Some(held)
        );
    }

    let error = tool
        .execute(
            json!({"operation": "change_settings", "body": {"change": {
                "context": {"compaction_threshold": {"tokens": 1, "messages": 1}},
            }}}),
            &context,
        )
        .await
        .expect_err("a threshold in both units");
    assert!(error.to_string().contains("does not fit"), "{error}");
}

/// Clearing what the person chose of the gateway's own host is theirs, as
/// setting it is, and naming it as it stands changes nothing.
#[tokio::test(flavor = "multi_thread")]
async fn an_agent_cannot_clear_what_the_person_lets_the_gateway_reach_on_its_host() {
    let (state, session_id, home) = configured_state().await;
    let program = |name: &str| {
        let path = home.path().join(name);
        std::fs::write(&path, "").unwrap();
        path.display().to_string()
    };
    let (python, chosen_browser) = (program("python"), program("browser"));
    crate::settings::apply_settings_change(
        &state,
        crate::config_change::ConfigChangeCaller::OPERATOR_HTTP,
        crate::settings::ChangeMadeBy::Person,
        json!({"tools": {
            "python_execute": {"runtime_path": python},
            "browser": {"binary_path": chosen_browser, "allow_hosts": ["printer.home"]},
        }})
        .as_object()
        .unwrap()
        .clone(),
    )
    .await
    .expect("the person's choices");
    let tool = resource_tool("settings");
    let context = context(&state, session_id);
    let change = |change: Value| {
        tool.execute(
            json!({"operation": "change_settings", "body": {"change": {"tools": change}}}),
            &context,
        )
    };
    for (cleared, says) in [
        (
            json!({"python_execute": {"runtime_path": null}}),
            "`tools.python_execute.runtime_path`",
        ),
        (
            json!({"browser": {"binary_path": null}}),
            "`tools.browser.binary_path`",
        ),
        (
            json!({"browser": {"allow_hosts": []}}),
            "`tools.browser.allow_hosts`",
        ),
        (json!({"browser": null}), "`tools.browser.allow_hosts`"),
    ] {
        let error = change(cleared).await.expect_err("refused");
        assert!(error.to_string().contains(says), "{error}");
    }

    change(json!({"browser": {"binary_path": chosen_browser, "page_idle_secs": 60}}))
        .await
        .expect("a change that leaves them as they stand");
    let browser = state.active_config().runtime.tools.browser;
    assert_eq!(browser.page_idle_secs, 60);
    assert_eq!(
        browser.binary_path.as_deref(),
        Some(chosen_browser.as_str())
    );
    assert_eq!(browser.allow_hosts, ["printer.home"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_skill_switched_on_by_an_agent_is_offered_and_recorded_against_its_session() {
    let (state, session_id, _home) = configured_state().await;
    let tool = resource_tool("skill");
    let context = context(&state, session_id);
    let switched_on = |listing: &Value, name: &str| {
        listing["skills"]
            .as_array()
            .unwrap()
            .iter()
            .find(|skill| skill["name"] == name)
            .unwrap_or_else(|| panic!("{name} is listed: {listing}"))["switched_on"]
            .clone()
    };

    let listed = tool
        .execute(json!({"operation": "list_skills"}), &context)
        .await
        .expect("a listing");
    assert_eq!(switched_on(&listed, "email"), false);
    assert_eq!(switched_on(&listed, "research"), true);
    assert!(!offered(&state).await.contains(&"email".to_owned()));

    tool.execute(
        json!({"operation": "switch_skill", "path": {"name": "email"}, "body": {"switched_on": true}}),
        &context,
    )
    .await
    .expect("switched on");
    let listed = tool
        .execute(json!({"operation": "list_skills"}), &context)
        .await
        .unwrap();
    assert_eq!(switched_on(&listed, "email"), true);
    assert!(offered(&state).await.contains(&"email".to_owned()));

    let recorded = changes_by(&state, "skill").await;
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].session_id, Some(session_id));
    assert_eq!(recorded[0].entity_id, "email");

    let error = tool
        .execute(
            json!({"operation": "switch_skill", "path": {"name": "no-such-skill"}, "body": {"switched_on": true}}),
            &context,
        )
        .await
        .expect_err("no such skill");
    assert!(error.to_string().contains("no-such-skill"), "{error}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_skill_only_one_agent_has_can_be_switched_off() {
    let (state, session_id, _home) = sqlite_state().await;
    state
        .storage
        .upsert_agent_definition(swage_storage::NewAgentDefinition {
            id: "scout".into(),
            topic_id: None,
            display_name: "Scout".into(),
            description: String::new(),
            instructions: String::new(),
            model_id: None,
            tool_permissions: None,
            skills: vec![],
            output_schema: None,
            output_max_retries: None,
            light_work: false,
        })
        .await
        .expect("an agent definition");
    let skill_dir = swage_core::ScopeLocation::General
        .agents_dir(&state.config_root)
        .join("scout/skills/scouting");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\ndescription: Scout ahead.\n---\n",
    )
    .unwrap();
    assert!(
        offered_to(&state, Some("scout"))
            .await
            .contains(&"scouting".to_owned())
    );

    let tool = resource_tool("skill");
    let context = context(&state, session_id);
    let listed = |query: Value| {
        let (tool, context) = (&tool, &context);
        async move {
            let answer = tool
                .execute(json!({"operation": "list_skills", "query": query}), context)
                .await
                .expect("a listing");
            answer["skills"]
                .as_array()
                .unwrap()
                .iter()
                .find(|skill| skill["name"] == "scouting")
                .cloned()
        }
    };
    assert!(listed(json!({})).await.is_none());
    let own = listed(json!({"agent_id": "scout"})).await.expect("listed");
    assert_eq!(own["level"], "agent");
    let found = listed(json!({"every_agent": true})).await.expect("listed");
    assert_eq!(found["agents"], json!(["scout"]));
    assert_eq!(found["switched_on"], true);

    // An agent id names a directory, and only an agent's.
    for elsewhere in ["../../../../elsewhere", "/etc"] {
        let error = tool
            .execute(
                json!({"operation": "list_skills", "query": {"agent_id": elsewhere}}),
                &context,
            )
            .await
            .expect_err("a path is no agent id");
        assert!(error.to_string().contains("agent_id"), "{error}");
    }

    tool.execute(
        json!({"operation": "switch_skill", "path": {"name": "scouting"}, "body": {"switched_on": false}}),
        &context,
    )
    .await
    .expect("the agent's own skill is found and switched off");
    let found = listed(json!({"every_agent": true})).await.expect("listed");
    assert_eq!(found["switched_on"], false);
    assert!(
        !offered_to(&state, Some("scout"))
            .await
            .contains(&"scouting".to_owned())
    );
}

/// The skills a turn in the general scope is offered.
async fn offered(state: &AppState) -> Vec<String> {
    offered_to(state, None).await
}

/// The skills a turn in the general scope is offered, running as `agent`.
async fn offered_to(state: &AppState, agent: Option<&str>) -> Vec<String> {
    crate::skill::discover_available_for_topic_from_config(
        state,
        state.topic_store.general_scope().await.unwrap().id,
        agent,
    )
    .await
    .unwrap()
    .into_iter()
    .map(|skill| skill.name)
    .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_link_code_an_agent_issues_is_recorded_against_its_session_and_told_once() {
    let (state, session_id, _home) = sqlite_state().await;
    let tool = resource_tool("channel");
    let context = context(&state, session_id);

    let issued = tool
        .execute(
            json!({"operation": "create_channel_link_code", "body": {"integration": "telegram"}}),
            &context,
        )
        .await
        .expect("a code");
    let codes = tool
        .execute(json!({"operation": "list_channel_link_codes"}), &context)
        .await
        .expect("a reading");
    // The listing says a code is waiting and not what it is: the person's
    // own are listed beside the agent's.
    assert_eq!(codes[0]["integration"], "telegram", "{codes}");
    assert_eq!(codes[0]["expires_at"], issued["expires_at"], "{codes}");
    assert_eq!(codes[0]["topic_id"], Value::Null, "{codes}");
    assert!(
        !codes
            .to_string()
            .contains(issued["link_code"].as_str().unwrap()),
        "{codes}"
    );

    let recorded = changes_by(&state, "channel").await;
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].session_id, Some(session_id));
    assert!(
        !recorded[0]
            .metadata
            .to_string()
            .contains(issued["link_code"].as_str().unwrap()),
        "the code itself is never in the record"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_reads_where_a_waiting_link_code_leads() {
    let (state, session_id, _home) = sqlite_state().await;
    let topic_id = state.topic_store.general_scope().await.unwrap().id;
    crate::onboarding::create_channel_link_code(
        &state,
        serde_json::from_value(json!({
            "integration": "telegram",
            "topic_id": topic_id,
            "agent_id": "gateway",
            "home_target": {"kind": "webhook", "url": "https://hooks.example/path-token"},
        }))
        .unwrap(),
        crate::config_change::ConfigChangeCaller::OPERATOR_HTTP,
    )
    .await
    .expect("the person issues a code");

    let codes = resource_tool("channel")
        .execute(
            json!({"operation": "list_channel_link_codes"}),
            &context(&state, session_id),
        )
        .await
        .expect("a reading");
    assert_eq!(codes[0]["topic_id"], json!(topic_id), "{codes}");
    assert_eq!(codes[0]["agent_id"], "gateway", "{codes}");
    assert_eq!(
        codes[0]["home_target"]["url"], "https://hooks.example",
        "{codes}"
    );
    assert!(!codes.to_string().contains("path-token"), "{codes}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_link_code_an_agent_issues_sends_replies_nowhere_else() {
    let (state, session_id, _home) = sqlite_state().await;
    let tool = resource_tool("channel");
    let context = context(&state, session_id);

    let refused = tool
        .execute(
            json!({"operation": "create_channel_link_code", "body": {
                "integration": "telegram",
                "home_target": {"kind": "webhook", "url": "https://example.invalid/hook"},
            }}),
            &context,
        )
        .await
        .expect_err("an agent names no other destination");
    assert!(refused.to_string().contains("`home_target`"), "{refused}");
    assert!(
        state
            .storage
            .list_channel_link_codes()
            .await
            .unwrap()
            .is_empty()
    );
    assert!(changes_by(&state, "channel").await.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_reads_a_linked_chats_webhook_by_its_origin() {
    let (state, session_id, _home) = sqlite_state().await;
    crate::onboarding::create_channel_link(
        &state,
        crate::onboarding::CreateChannelLinkRequest {
            integration: "telegram".into(),
            account: "fixture-account".into(),
            conversation: "fixture-chat".into(),
            topic_id: None,
            agent_id: None,
            home_target: Some(crate::channel_gateway::DeliveryTarget::Webhook {
                url: "https://hook-user:hook-password@hooks.example/path-token?key=query-token"
                    .into(),
            }),
        },
    )
    .await
    .expect("the person links a chat with a webhook");

    let listed = resource_tool("channel")
        .execute(
            json!({"operation": "list_channel_links"}),
            &context(&state, session_id),
        )
        .await
        .expect("a reading");
    assert_eq!(
        listed["links"][0]["home_target"]["url"], "https://hooks.example",
        "{listed}"
    );
    let listed = listed.to_string();
    for held in ["hook-password", "path-token", "query-token"] {
        assert!(!listed.contains(held), "{held} reached the agent");
    }
}

/// An app over an in-memory SQLite store, with a session in the general
/// scope and its configuration root in a directory of its own.
pub(super) async fn sqlite_state() -> (AppState, Uuid, tempfile::TempDir) {
    use swage_storage::{SessionStore, SqliteStorage, TopicStore};

    let storage = Arc::new(SqliteStorage::in_memory().unwrap());
    let general = storage.general_scope().await.unwrap();
    let session_id = storage
        .create_session(swage_storage::fixtures::new_session(general.id))
        .await
        .unwrap()
        .id;
    let home = tempfile::tempdir().unwrap();
    let state = AppState::new_with_config_root(
        Arc::clone(&storage) as Arc<dyn Storage>,
        storage as Arc<dyn TopicStore>,
        Arc::new(crate::test_support::MockProvider::new(vec![])),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
        home.path().to_path_buf(),
    );
    (state, session_id, home)
}

/// What becomes of `call` in a session that reviews calls, before anybody
/// has answered: what the person would be told beneath the question, or the
/// refusal where they are asked nothing.
pub(super) async fn put_to_the_person(
    state: &AppState,
    session_id: Uuid,
    kind: &str,
    call: Value,
) -> Result<Option<String>, String> {
    let (ws_tx, _ws_rx) = mpsc::unbounded_channel();
    let strategy = crate::tool_executor::GatewayExecutionStrategy::new(
        None,
        ws_tx,
        None,
        Arc::clone(&state.secret_manager),
        Arc::clone(&state.storage) as Arc<dyn Storage>,
        Some(state.clone()),
    );
    let tools = crate::tool::ToolDispatcher::allow_all([if kind == "workflow_question" {
        Arc::new(crate::tool::workflows::CONTROL)
    } else {
        resource_tool(kind)
    }]);
    let dispatcher = crate::tool::ToolDispatcher::new(
        Arc::clone(tools.registry()),
        swage_tool::permission::PermissionConfig {
            allow: vec![kind.into()],
            ..Default::default()
        },
        Arc::default(),
        Default::default(),
        Arc::default(),
        false,
    )
    .with_call_policy(swage_tool::session_policy::TurnCallPolicy {
        session: SessionPolicy {
            preset: PermissionPreset::Workspace,
            ask_before_changes: false,
            sandbox_enabled: true,
            skip_questions: false,
            allow_unanswered_unattended: false,
        },
        attendance: swage_tool::session_policy::TurnAttendance::Attended,
        sandboxed: false,
    })
    .with_execution_strategy(Arc::new(strategy));
    let context = context(state, session_id).with_call_admission(Default::default());
    match dispatcher.dispatch(kind, call, &context, "gateway").await {
        Err(ToolError::RequiresApproval { call }) => Ok(dispatcher
            .approval_note(&call.name, &call.arguments, &context)
            .await),
        Err(refused) => Err(refused.to_string()),
        Ok(done) => panic!("nobody was asked: {:?}", done.result),
    }
}

/// A change made from a graph somebody else has replaced since is refused
/// and leaves no record, whether it proposes a graph or puts an earlier
/// revision back; made again from what serves now, it goes through.
#[tokio::test(flavor = "multi_thread")]
async fn a_change_to_the_turn_graph_does_not_undo_one_made_meanwhile() {
    let (state, session_id) = make_state_with_session(vec![]).await;
    let tool = turn_graph_tool();
    let context = context(&state, session_id);
    let graph: TurnGraph = serde_json::from_value(builtin_graph()).unwrap();
    let propose = || state.turn_graph.propose(graph.clone(), None);
    propose().await.unwrap();
    let read = state.turn_graph.list().await.unwrap();
    propose().await.unwrap();
    assert_ne!(state.turn_graph.active().revision, read.active);

    let change = |operation: &str, replaces: u32| match operation {
        "propose_turn_graph" => json!({
            "operation": operation,
            "body": { "graph": graph, "replaces": replaces },
        }),
        _ => json!({
            "operation": operation, "path": { "revision": read.active },
            "body": { "replaces": replaces },
        }),
    };
    for operation in ["propose_turn_graph", "activate_turn_graph_revision"] {
        let serving = state.turn_graph.active().revision;
        let recorded = state.turn_graph.list().await.unwrap().revisions.len();
        tool.execute(change(operation, read.active), &context)
            .await
            .expect_err("made from another revision than the one serving");
        assert_eq!(state.turn_graph.active().revision, serving);
        assert_eq!(
            state.turn_graph.list().await.unwrap().revisions.len(),
            recorded
        );
        tool.execute(change(operation, serving), &context)
            .await
            .expect("made from the revision serving");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wrapper_write_the_agent_cannot_confirm_is_not_reported_as_invalid_arguments() {
    use swage_config::provider_calls::save_steps::{self, SaveStep};
    let (state, session_id, _home) = configured_state().await;
    let tool = resource_tool("settings");
    let context = context(&state, session_id);
    let path = swage_config::ProviderCallPlacement::path(&state.config_root);
    let request = replace_unreadable_wrappers(tool.as_ref(), &context, &path).await;
    save_steps::on_attempt(&state.config_root, SaveStep::ReadBack, || {
        Err(std::io::Error::other("read failed"))
    });
    let error = tool.execute(request, &context).await.unwrap_err();
    assert!(
        matches!(error, ToolError::ExecutionFailed { .. }),
        "{error:?}"
    );
    let changes = changes_by(&state, "settings").await;
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].session_id, Some(session_id));
    assert_eq!(changes[0].metadata["outcome"], "uncertain");
    assert!(changes[0].metadata["new_state"].is_null());
    assert!(!changes[0].metadata.to_string().contains(UNFINISHED));
}

mod agent_choice;
