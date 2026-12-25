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
