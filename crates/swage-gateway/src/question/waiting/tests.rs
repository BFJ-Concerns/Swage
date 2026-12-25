use serde_json::json;
use swage_protocol::client::question::LocationAccess;

use super::*;
use crate::question::fixture::{Fixture, started};

fn folder() -> QuestionSubject {
    QuestionSubject::Location {
        path: "/srv/notes".into(),
        access: LocationAccess::Write,
    }
}

async fn ask(gateway: &Fixture) -> QuestionError {
    ask_from(gateway, None).await
}

async fn ask_from(gateway: &Fixture, turn_id: Option<Uuid>) -> QuestionError {
    let question = ToolQuestion {
        subject: folder(),
        prompt: "Let the assistant read and change /srv/notes?".into(),
        tool_name: "file_write".into(),
        arguments: json!({"path": "/srv/notes/today.md"}),
        context: None,
        timeout_secs: None,
        timeout_policy: None,
    };
    leave(
        &gateway.state,
        gateway.session_id,
        &gateway.agent_id,
        turn_id,
        question,
    )
    .await
    .unwrap()
}

/// The settled questions of the conversation the page offers to allow.
async fn refused(gateway: &Fixture) -> Vec<Uuid> {
    let query = serde_json::from_value(json!({"refused_in": gateway.session_id})).unwrap();
    let crate::error::Json(listed) = crate::handlers::approvals::list_approvals(
        axum::extract::State(gateway.state.clone()),
        axum::extract::Query(query),
    )
    .await
    .unwrap();
    listed
        .approvals
        .into_iter()
        .map(|question| question.id)
        .collect()
}

async fn uses_a_yes(gateway: &Fixture) -> bool {
    use_answer(&gateway.state, gateway.session_id, &folder(), None)
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_question_nothing_waits_on_is_put_once_and_a_yes_to_it_is_used_once() {
    let gateway = started().await;
    assert!(matches!(ask(&gateway).await, QuestionError::Waiting));
    assert!(matches!(ask(&gateway).await, QuestionError::Waiting));
    assert_eq!(gateway.waiting().await.len(), 1);
    assert!(!uses_a_yes(&gateway).await);
    gateway.say("yes, just this once").await;
    assert!(uses_a_yes(&gateway).await);
    assert!(!uses_a_yes(&gateway).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_question_can_be_allowed_after_all() {
    let gateway = started().await;
    ask(&gateway).await;
    assert!(refused(&gateway).await.is_empty(), "it still waits");
    gateway.say("don't allow").await;
    assert!(!uses_a_yes(&gateway).await);
    let told = gateway.told().await;
    assert!(told.last().unwrap().contains("said no"), "{told:?}");

    let [refused] = gateway
        .state
        .storage
        .list_approvals()
        .await
        .unwrap()
        .try_into()
        .unwrap();
    assert_eq!(self::refused(&gateway).await, [refused.id]);
    let decision =
        serde_json::from_value(json!({"decision": "approved", "scope": "once"})).unwrap();
    crate::approval_scope::decide_approval(&gateway.state, &refused, decision)
        .await
        .unwrap();
    assert!(
        self::refused(&gateway).await.is_empty(),
        "it is allowed now"
    );
    assert!(uses_a_yes(&gateway).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_yes_for_everything_is_remembered_and_the_work_is_told() {
    let gateway = started().await;
    ask(&gateway).await;
    gateway.say("allow, everywhere").await;
    let place = QuestionPlace {
        session_id: Uuid::new_v4(),
        ..Default::default()
    };
    let remembered = gateway
        .state
        .storage
        .remembered_answers(place)
        .await
        .unwrap();
    assert_eq!(remembered.len(), 1);
    // Remembered, so there is nothing left to use once.
    assert!(!uses_a_yes(&gateway).await);
}

/// What each thread of the conversation has been told.
async fn told_in(gateway: &Fixture, thread_id: Uuid) -> usize {
    gateway
        .state
        .storage
        .list_messages_by_thread(thread_id)
        .await
        .unwrap()
        .iter()
        .filter(|message| message.origin == MessageOrigin::Platform)
        .count()
}

/// A question goes back to the branch its work is in, a helper's by way of
/// the turn that started the helper.
#[tokio::test(flavor = "multi_thread")]
async fn an_answer_goes_to_the_branch_the_work_is_in() {
    use swage_storage::fixtures::new_session;
    use swage_storage::model::{NewThread, NewTurn};
    use swage_storage::{SessionStore, ThreadStore, TurnState, TurnStore};

    let gateway = started().await;
    let storage = &gateway.storage;
    let main = crate::thread_selection::resolve_thread_for_session(
        gateway.state.storage.as_ref(),
        gateway.session_id,
        None,
    )
    .await
    .unwrap();
    crate::service::append_platform_message(
        &gateway.state,
        crate::service::PlatformMessage {
            session_id: gateway.session_id,
            thread_id: main.id,
            turn_id: None,
            agent_id: gateway.agent_id.clone(),
            origin: MessageOrigin::Platform,
            content: "Where the branch starts.".into(),
        },
    )
    .await
    .unwrap();
    let [cut] = gateway
        .state
        .storage
        .list_messages_by_thread(main.id)
        .await
        .unwrap()
        .try_into()
        .unwrap();
    let branch = storage
        .create_branch(main.id, cut.id, false)
        .await
        .unwrap()
        .child_thread_id;
    let turn_in = async |thread_id, parent_turn_id| {
        storage
            .create_turn(NewTurn {
                thread_id,
                agent_id: gateway.agent_id.clone(),
                state: TurnState::Completed,
                user_input: None,
                parent_turn_id,
            })
            .await
            .unwrap()
            .id
    };
    let in_branch = turn_in(branch, None).await;
    let general = gateway.state.topic_store.general_scope().await.unwrap();
    let helper = storage
        .create_session(new_session(general.id))
        .await
        .unwrap();
    let helpers_thread = ThreadStore::create(
        storage.as_ref(),
        NewThread {
            session_id: helper.id,
            agent_id: helper.agent_id,
        },
    )
    .await
    .unwrap();
    let of_the_helper = turn_in(helpers_thread.id, Some(in_branch)).await;

    let before = [
        told_in(&gateway, main.id).await,
        told_in(&gateway, branch).await,
    ];
    for (nth, asking) in [in_branch, of_the_helper].into_iter().enumerate() {
        ask_from(&gateway, Some(asking)).await;
        gateway.say("don't allow").await;
        assert_eq!(told_in(&gateway, main.id).await, before[0]);
        assert_eq!(told_in(&gateway, branch).await, before[1] + nth + 1);
    }

    // A branch that takes no further turns leaves the work to the main one.
    storage
        .update_state(branch, ThreadState::Abandoned)
        .await
        .unwrap();
    ask_from(&gateway, Some(in_branch)).await;
    gateway.say("don't allow").await;
    assert_eq!(told_in(&gateway, main.id).await, before[0] + 1);
}
