//! A login asked for in a conversation, entered in a box of its own and heard
//! of by the agent, whose words never have its value.

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

use super::*;
use crate::test_support::make_state_with_session;

const VALUE: &str = "a-stored-password-51c2";

fn mail(session_id: Uuid) -> NewLoginRequest {
    NewLoginRequest {
        session_id,
        turn_id: None,
        agent_id: "post".into(),
        name: "mail".into(),
        purpose: "fetching your mail".into(),
        material_kind: "password".into(),
        username: Some("ada@example.org".into()),
        site: None,
    }
}

async fn call(state: &AppState, method: &str, uri: &str, body: Value) -> (StatusCode, Value) {
    let request = Request::builder().method(method).uri(uri);
    let request = if body.is_null() {
        request.body(Body::empty())
    } else {
        request
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
    };
    let response = crate::server::build_router(state.clone())
        .oneshot(request.unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// What the conversation is told, in order. Its session is held by a turn, so
/// what it is told waits.
async fn told(state: &AppState, session_id: Uuid) -> Vec<String> {
    state
        .storage
        .list_queued_turn_inputs(session_id)
        .await
        .unwrap()
        .into_iter()
        .map(|queued| {
            assert_eq!(queued.origin, MessageOrigin::Platform);
            queued.content
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_login_entered_for_a_request_is_kept_for_its_agent_and_the_conversation_is_told() {
    let _env = crate::secret::tests::with_secret_env().await;
    let (state, session_id) = make_state_with_session(Vec::new()).await;
    state
        .occupy_session(session_id, CancellationToken::new())
        .await;
    let request = ask(&state, mail(session_id)).await.unwrap();
    let again = ask(&state, mail(session_id)).await.unwrap();
    assert_eq!(again.id, request.id, "asked twice, it is one request");

    let uri = format!("/api/login-requests?session_id={session_id}");
    let (status, listed) = call(&state, "GET", &uri, Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(listed["requests"][0]["purpose"], "fetching your mail");

    // The person gives it another name and keeps it from other agents.
    let entered = json!({
        "name": "work mail",
        "value": VALUE,
        "material_kind": "password",
        "details": { "agents": ["diary"], "username": "ada@example.org" },
    });
    let uri = format!("/api/login-requests/{}/store", request.id);
    let (status, settled) = call(&state, "POST", &uri, entered.clone()).await;
    assert_eq!(status, StatusCode::OK, "{settled}");
    assert_eq!(settled["state"], "stored");
    assert!(!settled.to_string().contains(VALUE));

    let logins = state.secret_manager.usable_logins().await.unwrap();
    assert_eq!(logins.len(), 1);
    assert_eq!(logins[0].name, "work mail");
    assert_eq!(
        logins[0].details.agents.as_deref(),
        Some(&["diary".to_owned(), "post".to_owned()][..]),
        "the agent that asked may use it"
    );
    let heard = told(&state, session_id).await;
    assert_eq!(heard.len(), 1, "{heard:?}");
    assert!(heard[0].contains("login:work mail"), "{heard:?}");
    assert!(!heard[0].contains(VALUE));

    let (status, refused) = call(&state, "POST", &uri, entered).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
    assert_eq!(state.secret_manager.usable_logins().await.unwrap().len(), 1);
    let events = state.storage.list_audit_events().await.unwrap();
    assert!(!serde_json::to_string(&events).unwrap().contains(VALUE));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_can_be_declined_and_is_met_by_a_login_stored_in_settings() {
    let _env = crate::secret::tests::with_secret_env().await;
    let (state, session_id) = make_state_with_session(Vec::new()).await;
    state
        .occupy_session(session_id, CancellationToken::new())
        .await;
    let mut bank = mail(session_id);
    bank.name = "bank".into();
    let bank = ask(&state, bank).await.unwrap();
    ask(&state, mail(session_id)).await.unwrap();

    let uri = format!("/api/login-requests/{}/decline", bank.id);
    let (status, declined) = call(&state, "POST", &uri, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{declined}");
    assert_eq!(declined["state"], "declined");

    let created = json!({
        "name": "Mail",
        "material_kind": "password",
        "owner_kind": "operator",
        "backend_kind": "managed",
        "scope_kind": "global",
        "scope_id": null,
        "value": VALUE,
        "external_reference": null,
    });
    let (status, created) = call(&state, "POST", "/api/secrets", created).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert!(
        state
            .storage
            .waiting_login_requests(None)
            .await
            .unwrap()
            .is_empty()
    );
    let heard = told(&state, session_id).await;
    assert_eq!(heard.len(), 2, "{heard:?}");
    assert!(heard[0].contains("chose not to store"), "{heard:?}");
    assert!(heard[1].contains("login:Mail"), "{heard:?}");

    // What is stored is not asked for again.
    let refused = ask(&state, mail(session_id)).await.unwrap_err();
    let refused = refused.to_string();
    assert!(refused.contains("already stored"), "{refused}");
    assert!(refused.contains("Settings, under Logins"), "{refused}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_login_entered_for_one_conversation_answers_every_other_that_waits_for_it() {
    let _env = crate::secret::tests::with_secret_env().await;
    let (state, session_id) = make_state_with_session(Vec::new()).await;
    let topic_id = state
        .storage
        .get_session(session_id)
        .await
        .unwrap()
        .unwrap()
        .topic_id;
    let other = state
        .storage
        .create_session(swage_storage::fixtures::new_session(topic_id))
        .await
        .unwrap();
    for session_id in [session_id, other.id] {
        state
            .occupy_session(session_id, CancellationToken::new())
            .await;
    }
    let request = ask(&state, mail(session_id)).await.unwrap();
    ask(&state, mail(other.id)).await.unwrap();

    let entered = json!({ "name": "mail", "value": VALUE, "material_kind": "password" });
    let uri = format!("/api/login-requests/{}/store", request.id);
    let (status, settled) = call(&state, "POST", &uri, entered).await;
    assert_eq!(status, StatusCode::OK, "{settled}");
    let waiting = state.storage.waiting_login_requests(None).await.unwrap();
    assert!(waiting.is_empty(), "{waiting:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_credential_swage_presents_itself_is_not_asked_for() {
    let (state, session_id) = make_state_with_session(Vec::new()).await;
    for (kind, site) in [
        ("provider_key", None),
        ("password", Some("https://example.org/login")),
    ] {
        let mut wanted = mail(session_id);
        wanted.material_kind = kind.into();
        wanted.site = site.map(str::to_owned);
        assert!(ask(&state, wanted).await.is_err(), "{kind} {site:?}");
    }
    assert!(
        state
            .storage
            .waiting_login_requests(None)
            .await
            .unwrap()
            .is_empty()
    );
}
