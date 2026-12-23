//! The worked resource, called as an agent calls it, and what every
//! resource's tests call it with.

use std::sync::Arc;

use serde_json::{Value, json};
use swage_core::ToolError;
use swage_protocol::client::turn_graph::{StepFiller, TurnGraph};
use swage_storage::store::{SessionStore, Storage, TopicStore};
use swage_tool::{context::MockToolContext, session_policy::CallEffect, tool::Tool};
use tokio::sync::mpsc;
use uuid::Uuid;

use super::resource_tools;
use crate::state::AppState;
use crate::test_support::make_state_with_session;
use crate::tool_executor::GatewayToolContext;

/// The tool of the resource of kind `kind`.
pub(super) fn resource_tool(kind: &str) -> Arc<dyn Tool> {
    resource_tools()
        .into_iter()
        .find(|tool| tool.name() == kind)
        .unwrap_or_else(|| panic!("{kind} has a tool"))
}

fn turn_graph_tool() -> Arc<dyn Tool> {
    resource_tool("turn_graph")
}

/// The context of a call an agent makes from `session_id`.
pub(super) fn context(state: &AppState, session_id: Uuid) -> GatewayToolContext {
    let base = MockToolContext::new("gateway", session_id.to_string());
    let (ws_tx, _ws_rx) = mpsc::unbounded_channel();
    GatewayToolContext::new(&base, ws_tx, Arc::clone(&state.storage) as Arc<dyn Storage>)
        .with_app_state(Some(state.clone()))
}

/// A gateway on a SQLite store, for a resource whose routes reach what the
/// mock store leaves to SQLite, with a session in the general scope.
pub(super) async fn sqlite_state_with_session() -> (AppState, Uuid) {
    sqlite_state_replying(vec![]).await
}

/// [`sqlite_state_with_session`], on a provider that streams `reply` to
/// every turn.
pub(super) async fn sqlite_state_replying(reply: Vec<swage_core::StreamChunk>) -> (AppState, Uuid) {
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("the general scope");
    let session = storage
        .create_session(swage_storage::fixtures::new_session(topic.id))
        .await
        .expect("a session");
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        storage as Arc<dyn TopicStore>,
        Arc::new(crate::test_support::MockProvider::new(reply)),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    (state, session.id)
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
fn a_reading_and_an_explanation_observe_and_a_change_acts() {
    let tool = turn_graph_tool();
    let cases = [
        (json!({"operation": "get_turn_graph"}), CallEffect::Observe),
        (
            json!({"operation": "propose_turn_graph", "explain": true}),
            CallEffect::Observe,
        ),
        (
            json!({"operation": "propose_turn_graph", "body": {}}),
            CallEffect::Act,
        ),
        (
            json!({"operation": "activate_turn_graph_revision", "path": {"revision": 0}}),
            CallEffect::Act,
        ),
    ];
    for (call, effect) in cases {
        assert_eq!(tool.effect(&call), effect, "{call}");
    }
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
            json!({"operation": "propose_turn_graph", "body": {"graph": builtin_graph()}}),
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
            json!({"operation": "activate_turn_graph_revision", "path": {"revision": 4096}}),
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
