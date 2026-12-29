//! What the routes answer without a browser: what is refused before one is
//! started, and what is said of a page that is not there. The browser journeys
//! drive the rest.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::{Router, response::Response};
use serde_json::{Value, json};
use swage_storage::store::{SessionStore, Storage, TopicStore};
use tower::ServiceExt;
use uuid::Uuid;

use crate::handlers::test_support::{body_json, make_router};
use crate::server::build_router;
use crate::state::AppState;
use crate::test_support::{MockProvider, MockStorage, sandboxed_turn_config};

async fn post(router: &Router, uri: &str, body: Value) -> Response {
    router
        .clone()
        .oneshot(
            Request::post(uri)
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap()
}

async fn get(router: &Router, uri: &str) -> Response {
    router
        .clone()
        .oneshot(Request::get(uri).body(Body::empty()).unwrap())
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_page_that_is_not_open_is_said_to_be_closed() {
    let (router, _) = make_router();

    let listed = get(&router, "/api/browser-pages").await;
    assert_eq!(listed.status(), StatusCode::OK);
    assert_eq!(body_json(listed).await, json!({ "pages": [] }));

    let page = format!("/api/browser-pages/{}", Uuid::new_v4());
    for response in [
        get(&router, &format!("{page}/view")).await,
        post(
            &router,
            &format!("{page}/input"),
            json!({ "inputs": [{ "kind": "back" }] }),
        )
        .await,
        post(
            &router,
            &format!("{page}/close"),
            json!({ "finished": true }),
        )
        .await,
    ] {
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(body_json(response).await["message"], "This page is closed.");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_conversation_with_no_page_open_asks_for_an_address() {
    let (router, storage) = make_router();
    let topic = storage.general_scope().await.unwrap();
    let session = storage
        .create_session(swage_storage::fixtures::new_session(topic.id))
        .await
        .unwrap();

    for body in [json!({ "session_id": session.id }), json!({})] {
        let nothing_open = post(&router, "/api/browser-pages", body.clone()).await;
        assert_eq!(
            nothing_open.status(),
            StatusCode::UNPROCESSABLE_ENTITY,
            "{body}"
        );
        assert_eq!(
            body_json(nothing_open).await["message"],
            "The agent has no page open here. Enter an address to open one."
        );
    }

    let unknown = post(
        &router,
        "/api/browser-pages",
        json!({ "session_id": Uuid::new_v4() }),
    )
    .await;
    assert_eq!(unknown.status(), StatusCode::NOT_FOUND);
}

#[tokio::test(flavor = "multi_thread")]
async fn only_a_websites_address_is_opened_and_never_swages_own() {
    let storage = Arc::new(MockStorage::new());
    let mut state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        storage as Arc<dyn TopicStore>,
        Arc::new(MockProvider::new(vec![])),
        sandboxed_turn_config(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    state.serve_on_port(4917);
    let router = build_router(state);

    for (address, refusal) in [
        (
            "http://127.0.0.1:4917/settings",
            "That is Swage's own address, which this browser never opens.",
        ),
        (
            "localhost:4917",
            "That is Swage's own address, which this browser never opens.",
        ),
        (
            "file:///etc/passwd",
            "Enter the address of a website, such as https://example.org.",
        ),
        (
            "  ",
            "Enter the address of a website, such as https://example.org.",
        ),
    ] {
        let refused = post(&router, "/api/browser-pages", json!({ "address": address })).await;
        assert_eq!(
            refused.status(),
            StatusCode::UNPROCESSABLE_ENTITY,
            "{address}"
        );
        assert_eq!(body_json(refused).await["message"], refusal, "{address}");
    }
}

/// What the person did with a page answers whoever had asked for it by then:
/// not a request for another page, nor one made once this page was back.
#[tokio::test]
async fn a_closed_page_answers_the_reply_button_that_had_asked_for_it() {
    use super::Ending;
    for ending in [Ending::LeftUnused, Ending::NotFinished, Ending::NotReturned] {
        answered_by_closing(ending).await;
    }
}

async fn answered_by_closing(ending: super::Ending) {
    use swage_protocol::client::question::{
        AnswerScope, QuestionOwner, QuestionSubject, ReplyActionRef,
    };
    use swage_storage::{ApprovalState, NewApprovalRequest};

    let storage = Arc::new(MockStorage::new());
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        storage as Arc<dyn TopicStore>,
        Arc::new(MockProvider::new(vec![])),
        sandboxed_turn_config(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let session_id = Uuid::new_v4();
    let page_id = Uuid::new_v4();
    let sign_in = || NewApprovalRequest {
        alternatives: Vec::new(),
        owner: QuestionOwner::ReplyAction(ReplyActionRef {
            message_id: Uuid::new_v4(),
            invocation_id: Uuid::new_v4(),
        }),
        subject: QuestionSubject::SignIn {
            site: "https://example.org".into(),
            session_id,
        },
        agent_id: "assistant".into(),
        offered: vec![AnswerScope::Once],
        tool_name: Some("browser_hand_over".into()),
        tool_arguments: None,
        hook_name: None,
        prompt: "Sign in".into(),
        context: Some(json!({"tool_question":{"browser_page_id":page_id}})),
        timeout_at: None,
        timeout_policy: swage_core::ApprovalTimeoutPolicy::Reject,
        place: None,
    };
    let ask = async || {
        let question = state.storage.create_approval(sign_in()).await.unwrap();
        let (send, answer) = tokio::sync::oneshot::channel();
        state
            .approval_channels
            .lock()
            .unwrap()
            .insert(question.id, send.into());
        (question, answer)
    };
    let (question, mut answer) = ask().await;
    let asked = super::pending_sign_ins(&state).await;
    super::answer_the_agent(
        &state,
        session_id,
        Uuid::new_v4(),
        super::Ending::HandedBack,
        &asked,
    )
    .await;
    assert!(matches!(
        answer.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    ));
    let (_, mut asked_again) = ask().await;
    super::answer_the_agent(&state, session_id, page_id, ending, &asked).await;
    assert!(matches!(
        asked_again.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    ));
    let stored = state
        .storage
        .get_approval(question.id)
        .await
        .unwrap()
        .unwrap()
        .state;
    if ending == super::Ending::LeftUnused {
        assert_eq!(stored, ApprovalState::Expired);
        assert!(matches!(
            answer.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Closed)
        ));
    } else {
        let finished = ending == super::Ending::NotReturned;
        assert_eq!(answer.try_recv().unwrap().is_approved(), finished);
        assert_eq!(
            stored,
            if finished {
                ApprovalState::Approved
            } else {
                ApprovalState::Rejected
            }
        );
    }
}
