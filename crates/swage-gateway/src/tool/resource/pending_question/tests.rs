//! A question another conversation is waiting on, as an agent reads it and
//! may refuse it.

use serde_json::json;
use swage_core::ApprovalTimeoutPolicy;
use swage_protocol::client::question::{AnswerScope, QuestionOwner, QuestionSubject};
use swage_storage::{NewApprovalRequest, NewTurn, TurnState};
use uuid::Uuid;

use super::super::tests::{context, resource_tool, sqlite_state_with_session};
use crate::state::AppState;

/// A question a turn in `session_id` is waiting on, with its waiter.
async fn waiting_question(
    state: &AppState,
    session_id: Uuid,
) -> (
    Uuid,
    tokio::sync::oneshot::Receiver<swage_agent::ApprovalDecision>,
) {
    let thread = state.storage.list_by_session(session_id).await.unwrap()[0].clone();
    let turn = state
        .storage
        .create_turn(NewTurn {
            thread_id: thread.id,
            agent_id: "gateway".into(),
            state: TurnState::AwaitingApproval,
            user_input: None,
            parent_turn_id: None,
        })
        .await
        .unwrap();
    let approval = state
        .storage
        .create_approval(NewApprovalRequest {
            owner: QuestionOwner::Turn(turn.id),
            agent_id: "gateway".into(),
            subject: QuestionSubject::ToolCall {
                tool: "shell".into(),
                action: None,
            },
            offered: vec![
                AnswerScope::Once,
                AnswerScope::Session,
                AnswerScope::Everywhere,
            ],
            tool_name: Some("shell".into()),
            tool_arguments: Some(json!({"command": "ls"})),
            hook_name: None,
            prompt: "Run ls?".into(),
            context: None,
            timeout_at: Some(chrono::Utc::now() + chrono::Duration::minutes(5)),
            timeout_policy: ApprovalTimeoutPolicy::Reject,
            place: None,
        })
        .await
        .unwrap();
    let (sender, receiver) = tokio::sync::oneshot::channel();
    state
        .approval_channels
        .lock()
        .unwrap()
        .insert(approval.id, sender.into());
    (approval.id, receiver)
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_may_refuse_a_question_and_never_allow_one() {
    let (state, session_id) = sqlite_state_with_session().await;
    let other = super::super::tests::persons_conversation(&state).await;
    let (question, waiter) = waiting_question(&state, other).await;
    let tool = resource_tool("pending_question");
    let context = context(&state, session_id);

    let listed = tool
        .execute(json!({"operation": "list_pending_questions"}), &context)
        .await
        .expect("the waiting questions");
    assert!(
        listed["approvals"]
            .as_array()
            .unwrap()
            .iter()
            .any(|approval| approval["id"] == json!(question)),
        "{listed}"
    );

    for scope in ["once", "everywhere"] {
        let error = tool
            .execute(
                json!({"operation": "answer_pending_question", "path": {"id": question},
                       "body": {"decision": "approved", "scope": scope}}),
                &context,
            )
            .await
            .expect_err("only the person allows anything");
        assert!(error.to_string().contains("Only the person"), "{error}");
    }
    let approval = state.storage.get_approval(question).await.unwrap().unwrap();
    assert_eq!(approval.state, swage_storage::ApprovalState::Pending);

    tool.execute(
        json!({"operation": "answer_pending_question", "path": {"id": question},
               "body": {"decision": "rejected", "reason": "The person asked."}}),
        &context,
    )
    .await
    .expect("the question is refused at the person's word");
    assert!(!waiter.await.expect("the waiting turn hears").is_approved());
    let events = state
        .storage
        .list_audit_events_by_session(other)
        .await
        .unwrap();
    let stood_in = events
        .iter()
        .find(|event| event.event_kind == crate::stand_in::EVENT_KIND)
        .expect("the answer is recorded as the agent's");
    assert_eq!(stood_in.entity_id, question.to_string());
    assert_eq!(stood_in.metadata["agent_session_id"], json!(session_id));
}

/// Whatever a conversation's preset, an agent holding every grant a person
/// can name leaves its switch to unrestricted to the person.
#[tokio::test(flavor = "multi_thread")]
async fn an_agent_cannot_allow_another_conversations_switch_to_unrestricted() {
    use swage_protocol::client::permission::{
        PermissionPreset, PermissionPresetResponse, SwitchPermissionPresetRequest,
    };

    let (state, session_id) = sqlite_state_with_session().await;
    let other = super::super::tests::persons_conversation(&state).await;
    let asked = crate::permission_preset::switch(
        &state,
        &crate::config_change::RouteCaller::PERSON,
        other,
        SwitchPermissionPresetRequest {
            preset: PermissionPreset::Unrestricted,
            ask_before_changes: None,
        },
    )
    .await
    .expect("the person asks for the switch");
    let PermissionPresetResponse::ConfirmationRequired { approval_id, .. } = asked else {
        panic!("the switch waits on a question: {asked:?}");
    };
    let tool = resource_tool("pending_question");
    let context = context(&state, session_id);

    for scope in ["once", "everywhere"] {
        let error = tool
            .execute(
                json!({"operation": "answer_pending_question", "path": {"id": approval_id},
                       "body": {"decision": "approved", "scope": scope}}),
                &context,
            )
            .await
            .expect_err("the switch is the person's to allow");
        assert!(error.to_string().contains("Only the person"), "{error}");
    }

    let question = state
        .storage
        .get_approval(approval_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(question.state, swage_storage::ApprovalState::Pending);
    let session = state.storage.get_session(other).await.unwrap().unwrap();
    assert_ne!(
        session.permission_preset,
        Some(PermissionPreset::Unrestricted)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn agent_approval_refusal_matches_how_the_person_answers_each_subject() {
    let (state, session_id) = sqlite_state_with_session().await;
    let other = super::super::tests::persons_conversation(&state).await;
    let tool = resource_tool("pending_question");
    let context = context(&state, session_id);

    for (subject, must_contain, must_not_contain) in [
        (
            QuestionSubject::SignIn {
                site: "https://example.org".into(),
                session_id: other,
            },
            "open the page",
            "buttons in Swage",
        ),
        (QuestionSubject::Unrestricted, "Permissions", "\"allow\""),
        (
            QuestionSubject::KeepChange {
                change: "the model".into(),
            },
            "keep it",
            "\"allow\"",
        ),
        (
            QuestionSubject::ToolCall {
                tool: "shell".into(),
                action: None,
            },
            "\"allow\"",
            "keep it",
        ),
    ] {
        let approval = state
            .storage
            .create_approval(NewApprovalRequest {
                owner: QuestionOwner::Session(other),
                agent_id: "gateway".into(),
                offered: vec![AnswerScope::Once],
                subject,
                tool_name: None,
                tool_arguments: None,
                hook_name: None,
                prompt: "Confirm?".into(),
                context: None,
                timeout_at: None,
                timeout_policy: ApprovalTimeoutPolicy::Reject,
                place: None,
            })
            .await
            .unwrap();
        let error = tool
            .execute(
                json!({"operation": "answer_pending_question", "path": {"id": approval.id},
                       "body": {"decision": "approved", "scope": "once"}}),
                &context,
            )
            .await
            .expect_err("only the person allows anything")
            .to_string();
        assert!(error.contains("Only the person"), "{error}");
        assert!(error.contains(must_contain), "{error}");
        assert!(!error.contains(must_not_contain), "{error}");
    }
}
