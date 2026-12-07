use swage_protocol::client::question::AnswerScope;

use super::*;

use crate::turn::test_support::tool_question;

#[test]
fn approval_required_routes_to_ws_tx() {
    // When the agent emits ApprovalRequired, the session-scoped ws_tx
    // should receive the corresponding ServerEvent — not the broadcast channel.
    let (tx, mut rx) = mpsc::unbounded_channel();
    let approval_id = Uuid::new_v4();
    let turn_id = Uuid::new_v4();

    route_approval_agent_event(
        AgentEvent::ApprovalRequired {
            approval_id,
            turn_id,
            agent_id: "agent-1".to_string(),
            subject: tool_question("shell"),
            offered: vec![AnswerScope::Once, AnswerScope::Session],
            tool_name: Some("shell".to_string()),
            tool_arguments: Some(serde_json::json!({"cmd": "ls"})),
            hook_name: None,
            prompt: "Allow shell?".to_string(),
            context: None,
            timeout_at: Some("2026-01-01T00:00:00Z".to_string()),
            timeout_policy: swage_core::ApprovalTimeoutPolicy::Reject,
        },
        &tx,
    );

    match rx.try_recv().expect("ws_tx must receive the event") {
        ServerEvent::ApprovalRequired {
            approval_id: aid,
            owner: swage_protocol::client::question::QuestionOwner::Turn(tid),
            agent_id,
            subject,
            offered,
            tool_name,
            ..
        } => {
            assert_eq!(aid, approval_id);
            assert_eq!(tid, turn_id);
            assert_eq!(agent_id, "agent-1");
            assert_eq!(subject, tool_question("shell"));
            assert_eq!(offered, [AnswerScope::Once, AnswerScope::Session]);
            assert_eq!(tool_name, Some("shell".to_string()));
        }
        other => panic!("expected ApprovalRequired, got: {other:?}"),
    }
}

#[test]
fn approval_confirmed_routes_to_ws_tx() {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let approval_id = Uuid::new_v4();

    route_approval_agent_event(
        AgentEvent::ApprovalConfirmed {
            approval_id,
            decision: swage_agent::approval::ApprovalDecisionValue::Approved,
            reason: Some("looks safe".to_string()),
        },
        &tx,
    );

    match rx.try_recv().expect("ws_tx must receive the event") {
        ServerEvent::ApprovalConfirmed {
            approval_id: aid,
            decision,
            reason,
        } => {
            assert_eq!(aid, approval_id);
            assert_eq!(decision, "approved");
            assert_eq!(reason, Some("looks safe".to_string()));
        }
        other => panic!("expected ApprovalConfirmed, got: {other:?}"),
    }
}

#[test]
fn approval_expired_routes_to_ws_tx() {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let approval_id = Uuid::new_v4();

    route_approval_agent_event(
        AgentEvent::ApprovalExpired {
            approval_id,
            timeout_policy: swage_core::ApprovalTimeoutPolicy::Reject,
        },
        &tx,
    );

    match rx.try_recv().expect("ws_tx must receive the event") {
        ServerEvent::ApprovalExpired {
            approval_id: aid,
            timeout_policy,
        } => {
            assert_eq!(aid, approval_id);
            assert_eq!(timeout_policy, "reject");
        }
        other => panic!("expected ApprovalExpired, got: {other:?}"),
    }
}

#[test]
fn approval_events_routed_to_ws_tx_not_broadcast() {
    // Two separate mpsc channels simulating two different sessions.
    // Only the channel passed to route_approval_agent_event should receive
    // the event — the other remains empty, proving session-scoped routing.
    let (tx_a, mut rx_a) = mpsc::unbounded_channel::<ServerEvent>();
    let (_tx_b, mut rx_b) = mpsc::unbounded_channel::<ServerEvent>();

    route_approval_agent_event(
        AgentEvent::ApprovalRequired {
            approval_id: Uuid::new_v4(),
            turn_id: Uuid::new_v4(),
            agent_id: "agent-a".to_string(),
            subject: tool_question("shell"),
            offered: vec![AnswerScope::Once],
            tool_name: None,
            tool_arguments: None,
            hook_name: None,
            prompt: "Allow?".to_string(),
            context: None,
            timeout_at: Some("2026-01-01T00:00:00Z".to_string()),
            timeout_policy: swage_core::ApprovalTimeoutPolicy::Reject,
        },
        &tx_a, // only agent-a's channel
    );

    // agent-a's client should receive the event.
    assert!(
        rx_a.try_recv().is_ok(),
        "agent-a's ws_tx must receive the ApprovalRequired event"
    );
    // agent-b's client must NOT receive it — routing is session-scoped.
    assert!(
        rx_b.try_recv().is_err(),
        "agent-b's ws_tx must not receive agent-a's approval event"
    );
}
