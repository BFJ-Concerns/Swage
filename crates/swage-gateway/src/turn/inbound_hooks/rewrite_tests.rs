use axum::extract::State;
use axum::response::IntoResponse;
use serde_json::{Value, json};
use swage_protocol::client::turn_graph::HookMode;
use swage_storage::store::MessageStore;
use tokio::sync::{Mutex, mpsc};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::Arc;
use super::refusal_tests::state_with_inbound_plugin;
use crate::error::Path;
use crate::state::AppState;
use crate::subscription::SubscriptionState;
use crate::turn::{TurnInput, process_turn};

const TIDY: &str = r#"swage.provide.hook("message_inbound", (event) => ({ action: "rewrite", event: { content: event.content.trim() } }));"#;

/// The changes `GET /api/turns/{id}/context` answers with.
async fn changes(state: &AppState, turn_id: Uuid) -> Value {
    let Ok(response) =
        crate::handlers::turns::get_turn_context(State(state.clone()), Path(turn_id)).await
    else {
        panic!("the turn keeps a context record");
    };
    let body = axum::body::to_bytes(response.into_response().into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice::<Value>(&body).unwrap()["changes"].take()
}

fn tidied(before: &str, after: &str) -> Value {
    json!({
        "by": { "kind": "plugin", "name": "tidier" },
        "changed": "message", "before": before, "after": after,
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn a_turns_record_names_the_plugin_that_rewrote_its_message() {
    let root = tempfile::tempdir().unwrap();
    let (state, storage, session) =
        state_with_inbound_plugin(root.path(), "tidier", HookMode::Rewrite, TIDY).await;
    let thread =
        crate::thread_selection::resolve_thread_for_session(storage.as_ref(), session.id, None)
            .await
            .unwrap();
    let mut shown = Vec::new();
    for text in ["  hello  ", "already tidy"] {
        let (tx, _rx) = mpsc::unbounded_channel();
        process_turn(
            &state,
            session.id,
            None,
            TurnInput::from(text),
            tx,
            Arc::new(Mutex::new(SubscriptionState::new(true))),
            None,
        )
        .await
        .unwrap();
        let messages = storage.list_messages_by_thread(thread.id).await.unwrap();
        let turn_id = messages.last().unwrap().turn_id.unwrap();
        shown.push(changes(&state, turn_id).await);
    }
    assert_eq!(shown[0], json!([tidied("  hello  ", "hello")]));
    assert!(
        shown[1].as_array().is_none_or(Vec::is_empty),
        "a message handed back as it was is no change: {}",
        shown[1]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn each_queued_message_a_plugin_rewrote_is_a_change_of_the_turn_that_carries_it() {
    let root = tempfile::tempdir().unwrap();
    let (state, storage, session) =
        state_with_inbound_plugin(root.path(), "tidier", HookMode::Rewrite, TIDY).await;
    let thread =
        crate::thread_selection::resolve_thread_for_session(storage.as_ref(), session.id, None)
            .await
            .unwrap();
    state
        .occupy_session(session.id, CancellationToken::new())
        .await;
    for text in [" first", "second", "third "] {
        crate::turn_queue::queue_input(
            &state,
            session.id,
            thread.id,
            TurnInput::text(text).with_client_id(Some(Uuid::new_v4())),
            None,
        )
        .await
        .expect("queued");
    }
    state.vacate_session(session.id).await;
    let ran = crate::turn_queue::drain_queue(&state, session.id)
        .await
        .expect("the queue drains")
        .expect("a turn ran");

    assert_eq!(
        changes(&state, ran).await,
        json!([tidied(" first", "first"), tidied("third ", "third")])
    );
}
