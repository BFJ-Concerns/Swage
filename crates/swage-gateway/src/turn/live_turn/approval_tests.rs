use swage_protocol::client::question::AnswerScope;

use super::*;

use crate::test_support::MockStorage;

use crate::turn::test_support::tool_question;

#[test]
fn an_approval_that_is_asked_is_shown_on_its_conversation() {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let approval_id = Uuid::new_v4();
    let turn_id = Uuid::new_v4();

    let left = LiveTurn::new(tx, Arc::new(MockStorage::new()), "test-model").show(
        turn_id,
        AgentEvent::ApprovalRequired {
            approval_id,
            turn_id,
            agent_id: "agent-1".to_string(),
            subject: tool_question("shell"),
            alternatives: Vec::new(),
            offered: vec![AnswerScope::Once, AnswerScope::Session],
            tool_name: Some("shell".to_string()),
            tool_arguments: Some(serde_json::json!({"cmd": "ls"})),
            hook_name: None,
            prompt: "Allow shell?".to_string(),
            context: None,
            timeout_at: Some("2026-01-01T00:00:00Z".to_string()),
            timeout_policy: swage_core::ApprovalTimeoutPolicy::Reject,
        },
    );
    assert!(left.is_none(), "what is shown is not handed back");

    match rx
        .try_recv()
        .expect("the conversation must be sent the event")
    {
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
fn an_approval_that_is_answered_is_shown_on_its_conversation() {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let approval_id = Uuid::new_v4();
    let turn_id = Uuid::new_v4();

    let left = LiveTurn::new(tx, Arc::new(MockStorage::new()), "test-model").show(
        turn_id,
        AgentEvent::ApprovalConfirmed {
            approval_id,
            decision: swage_agent::approval::ApprovalDecisionValue::Approved,
            reason: Some("looks safe".to_string()),
        },
    );
    assert!(left.is_none(), "what is shown is not handed back");

    match rx
        .try_recv()
        .expect("the conversation must be sent the event")
    {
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
fn an_approval_that_ran_out_of_time_is_shown_on_its_conversation() {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let approval_id = Uuid::new_v4();
    let turn_id = Uuid::new_v4();

    let left = LiveTurn::new(tx, Arc::new(MockStorage::new()), "test-model").show(
        turn_id,
        AgentEvent::ApprovalExpired {
            approval_id,
            timeout_policy: swage_core::ApprovalTimeoutPolicy::Reject,
        },
    );
    assert!(left.is_none(), "what is shown is not handed back");

    match rx
        .try_recv()
        .expect("the conversation must be sent the event")
    {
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
