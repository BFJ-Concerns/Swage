use std::sync::Arc;

use swage_core::StreamChunk;
use swage_storage::fixtures::new_session;
use swage_storage::model::NewThread;
use swage_storage::store::{SessionStore, ThreadStore, TopicStore};
use tokio::sync::Mutex;

use super::*;

use crate::subscription::SubscriptionState;
use crate::test_support::{MultiRoundMockProvider, make_state_with_session};
use crate::turn::process_turn;

// -----------------------------------------------------------------------
// ContextAssembled event and snapshot persistence tests
// -----------------------------------------------------------------------

/// An ordinary installed shipped package serves report consumers through the
/// same coordinator as production. Keep the root alive for the entire turn.
async fn make_state_with_shipped_context(
    chunks: Vec<StreamChunk>,
) -> (tempfile::TempDir, AppState, Uuid) {
    let root = tempfile::tempdir().unwrap();
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    let session = storage.create_session(new_session(topic.id)).await.unwrap();
    ThreadStore::create(
        &*storage,
        NewThread {
            session_id: session.id,
            agent_id: session.agent_id.clone(),
        },
    )
    .await
    .unwrap();
    let state = AppState::new_with_config_root(
        storage.clone() as Arc<dyn swage_storage::store::Storage>,
        storage as Arc<dyn TopicStore>,
        Arc::new(MultiRoundMockProvider::new(vec![chunks])),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
        root.path().to_owned(),
    );
    crate::shipped_plugins::regenerate(root.path())
        .await
        .unwrap();
    state
        .plugins
        .install_shipped(
            &crate::shipped_plugins::root(root.path()),
            &["context-program", "succession-summariser"],
            &[],
        )
        .await;
    state.turn_graph.load().await.unwrap();
    (root, state, session.id)
}

/// ContextAssembled must be the first event before any Token events.
#[tokio::test(flavor = "multi_thread")]
async fn context_assembled_precedes_first_token() {
    let chunks = vec![
        StreamChunk::Delta {
            content: "Hello".to_string(),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ];
    let (_root, state, session_id) = make_state_with_shipped_context(chunks).await;
    let (tx, mut rx) = mpsc::unbounded_channel();

    process_turn(
        &state,
        session_id,
        None,
        "Hi".to_string(),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect("turn should complete");

    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(event);
    }

    // Find positions of ContextAssembled and first Token.
    let assembled_pos = events
        .iter()
        .position(|e| matches!(e, ServerEvent::ContextAssembled { .. }))
        .expect("expected a ContextAssembled event");
    let first_token_pos = events
        .iter()
        .position(|e| matches!(e, ServerEvent::Token { .. }))
        .expect("expected at least one Token event");

    assert!(
        assembled_pos < first_token_pos,
        "ContextAssembled (pos {assembled_pos}) must precede first Token (pos {first_token_pos})"
    );

    // Verify the event carries the correct turn_id.
    let threads = state.storage.list_by_session(session_id).await.unwrap();
    let turns = state
        .storage
        .list_turns_by_thread(threads[0].id)
        .await
        .unwrap();
    let turn_id = turns[0].id;

    match &events[assembled_pos] {
        ServerEvent::ContextAssembled {
            turn_id: event_turn_id,
            report,
        } => {
            assert_eq!(*event_turn_id, turn_id, "turn_id should match");
            let value = serde_json::to_value(report).unwrap();
            assert_eq!(
                value["turn_graph"]["context_program"]["served"],
                "plugin context-program"
            );
            assert!(value["turn_graph"]["context_program"]["fallback"].is_null());
            // Report should have an "elements" array from the assembly engine.
            assert!(
                !report.elements.is_empty(),
                "report should contain elements key"
            );
            let expected = state
                .config_root
                .join("scratch/general/sessions")
                .join(session_id.to_string());
            assert_eq!(
                report
                    .tool_scope
                    .as_ref()
                    .map(|scope| &scope.effective_root),
                Some(&expected),
                "live turn diagnostics must report the root passed to tools"
            );
        }
        other => panic!("expected ContextAssembled, got: {other:?}"),
    }
}

/// The assembly report should be persisted as a context snapshot.
#[tokio::test(flavor = "multi_thread")]
async fn assembly_report_persisted_as_context_snapshot() {
    let chunks = vec![
        StreamChunk::Delta {
            content: "Hi".to_string(),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ];
    let (_root, state, session_id) = make_state_with_shipped_context(chunks).await;
    let (tx, _rx) = mpsc::unbounded_channel();

    process_turn(
        &state,
        session_id,
        None,
        "Hello".to_string(),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect("turn should complete");

    let threads = state.storage.list_by_session(session_id).await.unwrap();
    let turns = state
        .storage
        .list_turns_by_thread(threads[0].id)
        .await
        .unwrap();
    let turn_id = turns[0].id;

    let snapshot = state
        .storage
        .get_snapshot(turn_id)
        .await
        .expect("get_snapshot should succeed");

    assert!(
        snapshot.is_some(),
        "context snapshot should be persisted for the turn"
    );

    // Verify it parses as valid JSON with the expected structure.
    let parsed: serde_json::Value =
        serde_json::from_str(&snapshot.unwrap()).expect("snapshot should be valid JSON");
    assert!(
        parsed.get("elements").is_some(),
        "snapshot should contain elements key"
    );
    assert_eq!(
        parsed["turn_graph"]["context_program"]["served"],
        "plugin context-program"
    );
    assert!(parsed["turn_graph"]["context_program"]["fallback"].is_null());
    let expected = state
        .config_root
        .join("scratch/general/sessions")
        .join(session_id.to_string());
    assert_eq!(
        parsed["tool_scope"]["effective_root"],
        serde_json::json!(expected),
        "turn diagnostics must record the root passed to tools"
    );
    let provider_request = &parsed["provider_visible"]["requests"][0];
    let sent: std::collections::BTreeSet<String> = provider_request["request"]["body"]["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|tool| {
            let named = tool.get("function").unwrap_or(tool);
            named["name"]
                .as_str()
                .expect("a sent tool has a name")
                .to_owned()
        })
        .collect();
    assert_eq!(
        parsed["effective_tool_permissions"],
        serde_json::to_value(crate::turn::effective_tool_permissions_record(
            &crate::turn::build_permission_config(
                &state.active_config(),
                &state.active_config(),
                &crate::question::SessionAnswers::default(),
                &swage_tool::registry::ToolRegistry::new(),
                &state.tool_names(),
            ),
            &[],
            &swage_tool::registry::OfferedTools {
                names: sent,
                ..Default::default()
            },
            &crate::turn::ToolRuleSources::new(&state.active_config(), &state.active_config()),
            state.active_tool_dispatcher().registry(),
        ))
        .unwrap(),
        "an ordinary turn's diagnostics record the tools its request carried and what they may do"
    );
    assert_eq!(provider_request["round"], serde_json::json!(1));
    assert_eq!(
        provider_request["request"]["stream"],
        serde_json::json!(true)
    );
    assert!(
        provider_request["request"]["body"]["messages"].is_array(),
        "provider-visible snapshot should include converted request messages"
    );
}

/// When subscription is off, ContextAssembled is not delivered but
/// snapshot persistence still happens.
#[tokio::test]
async fn context_assembled_not_sent_when_unsubscribed() {
    let chunks = vec![
        StreamChunk::Delta {
            content: "Hi".to_string(),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ];
    let (state, session_id) = make_state_with_session(chunks).await;
    let (tx, mut rx) = mpsc::unbounded_channel();

    // force_on = false, no channels subscribed.
    process_turn(
        &state,
        session_id,
        None,
        "Hello".to_string(),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(false))),
        None,
    )
    .await
    .expect("turn should complete");

    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(event);
    }

    // No ContextAssembled in the event stream.
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, ServerEvent::ContextAssembled { .. })),
        "ContextAssembled should not be sent when unsubscribed"
    );

    // But snapshot should still be persisted.
    let threads = state.storage.list_by_session(session_id).await.unwrap();
    let turns = state
        .storage
        .list_turns_by_thread(threads[0].id)
        .await
        .unwrap();
    let snapshot = state
        .storage
        .get_snapshot(turns[0].id)
        .await
        .expect("get_snapshot should succeed");
    assert!(
        snapshot.is_some(),
        "snapshot should still be persisted even without subscription"
    );
}
