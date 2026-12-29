use serde_json::json;
use swage_protocol::client::question::LocationAccess;
use swage_storage::ThreadState;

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
        hook_name: None,
        under_way: None,
        gone: None,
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
    use_answer(
        &gateway.state,
        gateway.session_id,
        None,
        &folder(),
        None,
        &[],
    )
    .await
    .unwrap()
    .is_some()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_durable_question_remembers_only_the_chosen_access_for_the_chosen_scope() {
    let gateway = started().await;
    let state = &gateway.state;
    let place = crate::question::question_place(state, gateway.session_id)
        .await
        .unwrap();
    let read = QuestionSubject::Location {
        path: "/srv/notes".into(),
        access: LocationAccess::Read,
    };
    let write = folder();
    let question = state
        .storage
        .create_approval(NewApprovalRequest {
            owner: QuestionOwner::Session(gateway.session_id),
            agent_id: gateway.agent_id.clone(),
            offered: read.offered_scopes(&place),
            subject: read,
            alternatives: vec![write.clone()],
            prompt: "Let the assistant read /srv/notes, or read and change it?".into(),
            tool_name: None,
            tool_arguments: None,
            hook_name: None,
            context: None,
            timeout_at: None,
            timeout_policy: Default::default(),
            place: Some(place),
        })
        .await
        .unwrap();

    let answer = |index: u32| {
        let decision = serde_json::from_value(json!({
            "decision": "approved", "scope": "session", "alternative": index
        }))
        .unwrap();
        crate::approval_scope::decide_approval(state, &question, decision)
    };
    assert!(answer(1).await.is_err());
    assert_eq!(gateway.waiting().await.len(), 1);
    answer(0).await.unwrap();
    let kept = state.storage.every_remembered_answer().await.unwrap();
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].answer.subject, write);
    assert_eq!(
        kept[0].answer.remembered_for,
        swage_protocol::client::question::RememberedFor::Session {
            session_id: gateway.session_id
        }
    );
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

/// A question about a command, which is allowed for that command.
async fn asks_to_run(gateway: &Fixture, command: &str) -> QuestionError {
    let question = ToolQuestion {
        subject: shell(),
        prompt: format!("Let the assistant run `{command}`?"),
        tool_name: "shell".into(),
        arguments: json!({ "command": command }),
        context: None,
        timeout_secs: Some(3600),
        timeout_policy: None,
        hook_name: None,
        under_way: None,
        gone: None,
    };
    leave(
        &gateway.state,
        gateway.session_id,
        &gateway.agent_id,
        None,
        question,
    )
    .await
    .unwrap()
}

fn shell() -> QuestionSubject {
    QuestionSubject::ToolCall {
        tool: "shell".into(),
        action: None,
    }
}

async fn runs(gateway: &Fixture, command: &str) -> bool {
    let call = ("shell".to_owned(), json!({ "command": command }));
    use_answer(
        &gateway.state,
        gateway.session_id,
        None,
        &shell(),
        Some(call),
        &[],
    )
    .await
    .unwrap()
    .is_some()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_question_left_waiting_keeps_the_time_it_was_given() {
    let gateway = started().await;
    asks_to_run(&gateway, "date").await;
    let [question] = gateway.waiting().await.try_into().unwrap();
    let left = question.timeout_at.expect("it runs out") - chrono::Utc::now();
    assert!((3500..=3600).contains(&left.num_seconds()), "{left}");
}

/// The answer is kept before the work is handed back, so a gateway stopped
/// between the two hands it back as it starts, and once.
#[tokio::test(flavor = "multi_thread")]
async fn an_answer_stored_as_the_gateway_stopped_is_still_followed() {
    for (decided, words) in [
        (
            SessionQuestionDecision::Allow {
                alternative: None,
                scope: AnswerScope::Once,
                remember: vec![],
                reason: None,
            },
            "The user said yes",
        ),
        (
            SessionQuestionDecision::Reject { reason: None },
            "The user said no",
        ),
    ] {
        let gateway = started().await;
        asks_to_run(&gateway, "date").await;
        let [question] = gateway.waiting().await.try_into().unwrap();
        gateway
            .state
            .storage
            .decide_session_question(gateway.session_id, question.id, decided)
            .await
            .unwrap();
        assert_eq!(gateway.work_told(words).await, 0);
        gateway.started_again().await;
        let told = async || gateway.work_told(words).await == 1;
        assert!(gateway.comes_to(told).await, "nothing followed: {words}");
        gateway.started_again().await;
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert_eq!(gateway.work_told(words).await, 1);
    }
}

/// An answer on its way as the turn lets its question go is the
/// conversation's: the turn that let go does not run the call as well.
#[tokio::test(flavor = "multi_thread")]
async fn an_answer_as_a_turn_lets_go_is_followed_once() {
    let gateway = started().await;
    let (id, heard) = gateway.waits_in_a_turn(folder()).await;
    let read = gateway
        .state
        .storage
        .get_approval(id)
        .await
        .unwrap()
        .unwrap();
    let_go(&gateway.state, gateway.session_id).await.unwrap();
    let decision =
        serde_json::from_value(json!({"decision": "approved", "scope": "once"})).unwrap();
    crate::approval_scope::decide_approval(&gateway.state, &read, decision)
        .await
        .unwrap();
    assert!(heard.await.is_err(), "the turn had gone on");
    assert_eq!(gateway.work_told("The user said yes").await, 1);
    assert!(uses_a_yes(&gateway).await);
}

/// Two that come to one answer at once leave it to the first, and neither
/// waits on the other.
#[tokio::test(flavor = "multi_thread")]
async fn an_answer_being_followed_is_left_to_whoever_began() {
    let gateway = started().await;
    let id = Uuid::new_v4();
    let first = Following::start(&gateway.state, id);
    assert!(first.is_some());
    for _ in 0..2 {
        assert!(Following::start(&gateway.state, id).is_none());
    }
    drop(first);
    assert!(Following::start(&gateway.state, id).is_some());
}

/// Forgetting an answer leaves nothing of it: neither the question it was
/// given to, nor another given the same answer while it was open.
#[tokio::test(flavor = "multi_thread")]
async fn a_forgotten_answer_allows_nothing_more() {
    let gateway = started().await;
    for command in ["date", "uptime"] {
        asks_to_run(&gateway, command).await;
    }
    for question in gateway.waiting().await {
        let decision =
            serde_json::from_value(json!({"decision": "approved", "scope": "session"})).unwrap();
        crate::approval_scope::decide_approval(&gateway.state, &question, decision)
            .await
            .unwrap();
    }
    for stored in gateway
        .state
        .storage
        .every_remembered_answer()
        .await
        .unwrap()
    {
        crate::question::forget_remembered_answer(
            axum::extract::State(gateway.state.clone()),
            crate::config_change::RouteCaller::PERSON,
            axum::extract::Path(stored.id),
        )
        .await
        .unwrap();
    }
    for command in ["date", "uptime"] {
        assert!(!runs(&gateway, command).await, "{command} runs once more");
    }
}

/// Trying the call again while its question is open puts no second one.
#[tokio::test(flavor = "multi_thread")]
async fn a_call_tried_again_while_its_question_is_open_asks_nothing_more() {
    let gateway = started().await;
    let (id, _heard) = gateway.waits_in_a_turn(folder()).await;
    let_go(&gateway.state, gateway.session_id).await.unwrap();
    assert!(matches!(ask(&gateway).await, QuestionError::Waiting));
    let waiting: Vec<_> = gateway.waiting().await.iter().map(|one| one.id).collect();
    assert_eq!(waiting, [id]);
}

/// The person changes their mind between reading the old decision and
/// acknowledging it. Even if the second request ends just after its write,
/// the conversation must receive the approval exactly once.
#[tokio::test(flavor = "multi_thread")]
async fn allowing_after_all_while_the_old_answer_is_being_followed_resumes_once() {
    for expired in [false, true] {
        let gateway = started().await;
        let state = &gateway.state;
        let session = gateway.session_id;
        let storage = &state.storage;
        let busy = state
            .turn_ownership
            .session(session)
            .claim()
            .await
            .unwrap()
            .start(Uuid::new_v4(), tokio_util::sync::CancellationToken::new());
        ask(&gateway).await;
        let [asked] = gateway.waiting().await.try_into().unwrap();
        if expired {
            gateway
                .runs_out_at(asked.id, chrono::Utc::now() - chrono::Duration::seconds(1))
                .await;
            storage
                .refresh_session_question(session, asked.id)
                .await
                .unwrap();
        } else {
            storage
                .decide_session_question(
                    session,
                    asked.id,
                    SessionQuestionDecision::Reject { reason: None },
                )
                .await
                .unwrap();
        }
        let [earlier] = storage
            .questions_to_follow_up()
            .await
            .unwrap()
            .try_into()
            .unwrap();
        assert!(
            storage
                .allow_after_all(asked.id, session, AnswerScope::Once, None, vec![])
                .await
                .unwrap()
        );

        follow_from(state, earlier).await.unwrap();
        let waiting = async || storage.list_queued_turn_inputs(session).await.unwrap();
        assert_eq!(waiting().await.len(), 1, "expired={expired}");
        assert!(storage.questions_to_follow_up().await.unwrap().is_empty());
        follow_up(state, asked.id).await;
        assert_eq!(waiting().await.len(), 1);
        assert!(uses_a_yes(&gateway).await);
        busy.release(swage_storage::TurnState::Cancelled).await;
        assert!(!uses_a_yes(&gateway).await);
    }
}
