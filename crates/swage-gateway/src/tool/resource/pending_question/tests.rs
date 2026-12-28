//! A question another conversation is waiting on, answered by an agent
//! standing in for the person.

use serde_json::json;
use swage_core::ApprovalTimeoutPolicy;
use swage_protocol::client::question::{AnswerScope, QuestionOwner, QuestionSubject};
use swage_storage::{NewApprovalRequest, NewTurn, TurnState};
use uuid::Uuid;

use super::super::tests::{context, put_to_the_person, resource_tool, sqlite_state_with_session};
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
async fn an_agent_answers_another_conversations_question_once_and_it_is_recorded() {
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

    tool.execute(
        json!({"operation": "answer_pending_question", "path": {"id": question},
               "body": {"decision": "approved", "scope": "once", "reason": "The person asked."}}),
        &context,
    )
    .await
    .expect("the question is answered once");
    assert!(waiter.await.expect("the waiting turn hears").is_approved());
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

/// An answer remembered everywhere answers every conversation's later
/// question of the same kind but the agent's own work's, which is still
/// asked.
#[tokio::test(flavor = "multi_thread")]
async fn an_agents_answer_remembered_everywhere_leaves_its_own_work_out() {
    let (state, session_id) = sqlite_state_with_session().await;
    let other = super::super::tests::persons_conversation(&state).await;
    let third = super::super::tests::persons_conversation(&state).await;
    let (question, waiter) = waiting_question(&state, other).await;
    let tool = resource_tool("pending_question");
    let context = context(&state, session_id);

    tool.execute(
        json!({"operation": "answer_pending_question", "path": {"id": question},
               "body": {"decision": "approved", "scope": "everywhere"}}),
        &context,
    )
    .await
    .expect("the question is answered for everywhere");
    assert!(waiter.await.expect("the waiting turn hears").is_approved());

    let shell = QuestionSubject::ToolCall {
        tool: "shell".into(),
        action: None,
    };
    let covers = async |session: Uuid| {
        crate::question::SessionAnswers::load(&state, Some(session), None)
            .await
            .cover(&shell)
    };
    assert!(covers(third).await, "another conversation takes the answer");
    assert!(
        !covers(session_id).await,
        "the agent's own question is still asked"
    );
    let opened = super::super::tests::started_conversation(&state, session_id).await;
    assert!(
        !covers(opened).await,
        "a question from a conversation the agent opened is still asked"
    );

    // The answer outlasts the conversation that asked, and so does the
    // account of who gave it.
    state.storage.delete_session(other).await.unwrap();
    let events = state.storage.list_audit_events().await.unwrap();
    let stood_in = events
        .iter()
        .find(|event| event.event_kind == crate::stand_in::EVENT_KIND)
        .expect("the answer is recorded as the agent's");
    assert_eq!(stood_in.entity_id, question.to_string());
    assert_eq!(
        stood_in.metadata["detail"]["asking_session_id"],
        json!(other)
    );
    let found = state
        .storage
        .list_audit_events_filtered(swage_storage::AuditEventFilter {
            involving_session: Some(other),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(
        found.iter().any(|event| event.id == stood_in.id),
        "the answer is found from the conversation that asked"
    );
    assert_eq!(stood_in.metadata["detail"]["scope"], "everywhere");
    assert_eq!(
        stood_in.metadata["detail"]["leaves_out"],
        json!([session_id])
    );
}

/// Its own conversation's, and one it opened: an agent that could answer
/// there would put its questions through a conversation it made.
#[tokio::test(flavor = "multi_thread")]
async fn an_agent_cannot_answer_a_question_its_own_work_raised() {
    let (state, _) = sqlite_state_with_session().await;
    // The agent calls from a conversation with a thread its question waits in.
    let session_id = super::super::tests::persons_conversation(&state).await;
    let opened = super::super::tests::started_conversation(&state, session_id).await;
    let tool = resource_tool("pending_question");
    let context = context(&state, session_id);

    for asking in [session_id, opened] {
        let (question, _waiter) = waiting_question(&state, asking).await;
        let call = json!({"operation": "answer_pending_question", "path": {"id": question},
                          "body": {"decision": "rejected"}});
        let refused = put_to_the_person(&state, session_id, "pending_question", call.clone())
            .await
            .expect_err("nobody is asked to allow it");
        assert!(refused.contains("belongs to your own work"), "{refused}");
        let error = tool
            .execute(call, &context)
            .await
            .expect_err("its own work's question is the person's");
        assert!(
            error.to_string().contains("belongs to your own work"),
            "{error}"
        );
        let approval = state.storage.get_approval(question).await.unwrap().unwrap();
        assert_eq!(approval.state, swage_storage::ApprovalState::Pending);
    }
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
        other,
        SwitchPermissionPresetRequest {
            preset: PermissionPreset::Unrestricted,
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
        assert!(
            error.to_string().contains("only the person can do"),
            "{error}"
        );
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
