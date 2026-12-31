use std::time::Duration;

use swage_core::{FinishReason, StreamChunk, ToolReplayPart};
use swage_storage::store::{AuditStore, SessionStore, ThreadStore, TurnStore};

use super::test_support::{DelegationBoundsFixture, delegation_answer, delegation_bounds_state};
use super::*;

use crate::test_support::SwageHomeGuard;

async fn exercise_delegation_bound(
    limit: Option<u64>,
    cycle: bool,
    completion: DelegateCompletionMode,
) {
    let _home = SwageHomeGuard::isolate();
    let expected_limit = limit.unwrap_or(4);
    let mut config = swage_config::ResolvedConfig::default();
    config.sandbox.enabled = false;
    config.runtime.tools.permissions.allow = vec!["delegate".into()];
    config.runtime.tools.permissions.require_approval = vec![];
    if let Some(limit) = limit {
        config.runtime.sessions = serde_json::from_value(
            serde_json::json!({"archive_after_days": 7, "max_delegation_depth": limit}),
        )
        .unwrap();
    }
    let mut rounds = vec![];
    // Supply one more callable level than the bound permits. Without the
    // product's refusal the script completes normally with an extra child.
    for depth in 1..=expected_limit {
        let target = if cycle {
            if depth % 2 == 1 {
                "b".into()
            } else {
                "a".into()
            }
        } else {
            format!("child-{}", depth + 1)
        };
        rounds.push(vec![StreamChunk::ToolUse {
            call_id: format!("depth-{depth}"), name: "delegate".into(),
            arguments: serde_json::json!({"target_agent": target, "task": "continue the chain", "completion_mode": "wait"}),
        }, StreamChunk::Done { finish_reason: Some(FinishReason::ToolUse) }]);
    }
    for _ in 0..=expected_limit {
        rounds.push(delegation_answer());
    }
    let DelegationBoundsFixture {
        state,
        storage,
        topic,
        parent_turn,
        captured,
    } = delegation_bounds_state(rounds, config).await;
    let root_session = storage
        .list_by_topic(topic)
        .await
        .unwrap()
        .into_iter()
        .find(|session| session.agent_id == "root")
        .unwrap()
        .id;
    let result = GatewayDelegationHandler::unlimited_for_tests(state.clone())
        .handle_delegation(
            if cycle { "a" } else { "child-1" },
            "start chain",
            None,
            None,
            None,
            None,
            None,
            None,
            DispatchContextComposition::default(),
            "root-call",
            None,
            "root",
            parent_turn,
            topic,
            CancellationToken::new(),
            completion,
            false,
        )
        .await
        .unwrap();
    if let DelegationOutcome::Detached(child) = result {
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let turns = storage
                    .list_turns_by_thread(child.child_thread_id)
                    .await
                    .unwrap();
                if !turns.is_empty() && turns.iter().all(|turn| turn.state.is_terminal()) {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("detached chain settles");
    }
    let sessions = storage.list_by_topic(topic).await.unwrap();
    assert_eq!(
        sessions.len() as u64 - 1,
        expected_limit,
        "no child session exists past the configured depth"
    );
    let mut refusals = vec![];
    for session in sessions {
        refusals.extend(
            storage
                .list_audit_events_by_session(session.id)
                .await
                .unwrap()
                .into_iter()
                .filter(|event| event.event_kind == "delegation_refused"),
        );
    }
    assert_eq!(
        refusals.len(),
        1,
        "the refused dispatch leaves exactly one durable record"
    );
    let refusal = &refusals[0];
    assert_eq!(refusal.metadata["depth"], expected_limit + 1);
    assert_eq!(refusal.metadata["limit"], expected_limit);
    assert_ne!(
        refusal.session_id,
        Some(root_session),
        "refusal belongs to the actual delegating child"
    );
    let refusal_turn = Uuid::parse_str(refusal.metadata["turn_id"].as_str().unwrap()).unwrap();
    let turn = storage.get_turn(refusal_turn).await.unwrap().unwrap();
    assert_eq!(
        ThreadStore::get(&*storage, turn.thread_id)
            .await
            .unwrap()
            .unwrap()
            .session_id,
        refusal.session_id.unwrap()
    );
    let reason = format!(
        "delegation depth {} exceeds the limit {expected_limit}",
        expected_limit + 1
    );
    assert!(
        captured
            .lock()
            .unwrap()
            .iter()
            .any(|request| request.messages.iter().any(|message| message
                .tool_replay()
                .is_some_and(|parts| {
                    parts.iter().any(|part| matches!(part,
                ToolReplayPart::ToolResult { call_id, content, is_error: true, .. }
                    if call_id == &format!("depth-{expected_limit}") && content.contains(&reason)
            ))
                }))),
        "the delegating model consumes the depth refusal reason"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delegation_chain_refuses_the_fifth_child_by_default() {
    exercise_delegation_bound(None, false, DelegateCompletionMode::Wait).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delegation_chain_honours_a_configured_depth() {
    exercise_delegation_bound(Some(2), false, DelegateCompletionMode::Wait).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delegation_cycle_stops_at_the_same_depth_bound() {
    exercise_delegation_bound(None, true, DelegateCompletionMode::Wait).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn detached_delegation_cycle_honours_the_depth_bound() {
    exercise_delegation_bound(Some(2), true, DelegateCompletionMode::Detach).await;
}
