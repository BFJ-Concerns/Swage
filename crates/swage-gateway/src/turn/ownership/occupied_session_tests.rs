use swage_core::GatewayError;
use swage_storage::model::NewTurn;
use tokio::sync::mpsc;

use super::*;

use crate::subscription::SubscriptionState;
use crate::test_support::make_state_with_session;
use crate::turn::process_turn;

#[tokio::test]
async fn concurrent_turn_rejected_with_turn_in_progress() {
    // Manually create a Processing turn to simulate an active turn.
    let (state, session_id) = make_state_with_session(vec![]).await;

    let threads = state.storage.list_by_session(session_id).await.unwrap();
    let thread_id = threads[0].id;

    // Create a turn and advance it to Processing.
    let turn = state
        .storage
        .create_turn(NewTurn {
            thread_id,
            agent_id: "gateway".to_string(),
            state: TurnState::Pending,
            user_input: None,
            parent_turn_id: None,
        })
        .await
        .unwrap();
    state
        .storage
        .update_turn_state(turn.id, TurnState::Processing)
        .await
        .unwrap();

    let (tx, _rx) = mpsc::unbounded_channel();
    let result = process_turn(
        &state,
        session_id,
        None,
        "Another message".to_string(),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await;

    assert!(
        matches!(result, Err(GatewayError::TurnInProgress { .. })),
        "expected TurnInProgress, got: {result:?}"
    );
}

#[tokio::test]
async fn pending_turn_rejected_with_turn_in_progress() {
    let (state, session_id) = make_state_with_session(vec![]).await;

    let threads = state.storage.list_by_session(session_id).await.unwrap();
    let thread_id = threads[0].id;

    state
        .storage
        .create_turn(NewTurn {
            thread_id,
            agent_id: "gateway".to_string(),
            state: TurnState::Pending,
            user_input: None,
            parent_turn_id: None,
        })
        .await
        .unwrap();

    let (tx, _rx) = mpsc::unbounded_channel();
    let result = process_turn(
        &state,
        session_id,
        None,
        "Another message".to_string(),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await;

    assert!(
        matches!(result, Err(GatewayError::TurnInProgress { .. })),
        "expected TurnInProgress for pending turn, got: {result:?}"
    );
}
