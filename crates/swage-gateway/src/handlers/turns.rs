//! Turns submitted over REST (`/api/turns`): submitting one, polling it,
//! reading its context report, listing a conversation's turns and stopping the
//! one running.

use axum::{
    extract::{Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use uuid::Uuid;

use swage_core::GatewayError;

use crate::{
    answer_masking::{mask_turn_list, mask_turn_poll, mask_turn_submission, typed_response},
    error::{ApiError, Json, Path},
    state::AppState,
};

pub use swage_protocol::client::turn::{
    SubmitTurnRequest, SubmitTurnResponse, TurnIsolationView, TurnListQuery, TurnListResponse,
    TurnPollResponse,
};

/// `POST /api/conversations/:id/cancel` — stop the conversation's running turn.
///
/// Reaches the turn whichever client holds the conversation's socket, or
/// none: the conversation socket admits one client, while anyone supervising
/// the gateway may need to stop the work. Returns 204 once cancellation is
/// signalled — the turn settles and records its ending on its own — or 409
/// when nothing is running there.
pub async fn cancel_conversation_turn(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, ApiError> {
    crate::turn::cancel_turn(&state, id).await.map_err(|_| {
        ApiError::conflict("Nothing is running in this conversation to stop.".into())
    })?;
    Ok(StatusCode::NO_CONTENT)
}

/// `GET /api/turns/:id/context` — fetch the context assembly report for a completed turn.
///
/// Returns 200 with `{ turn_id, report }` if a snapshot is found. The `report`
/// field has the same shape as the `ContextAssembled` WebSocket event's report
/// field (a serialised `AssemblyReport`).
///
/// Returns 404 when no snapshot exists for the given turn — either the turn ID
/// is unknown or the turn completed before context assembly was enabled.
pub async fn get_turn_context(
    State(state): State<AppState>,
    Path(turn_id): Path<Uuid>,
) -> Result<impl IntoResponse, ApiError> {
    // The turn's state is read before its record, so a record read as ended
    // was read after the turn ended: never an earlier record paired with a
    // later state.
    let running = state
        .storage
        .get_turn(turn_id)
        .await
        .map_err(|e| ApiError::from(GatewayError::Storage(e)))?
        .is_some_and(|turn| !turn.state.is_terminal());
    let snapshot = state
        .storage
        .get_snapshot(turn_id)
        .await
        .map_err(|e| ApiError::from(GatewayError::Storage(e)))?;

    match snapshot {
        None => Err(ApiError::not_found("context snapshot for turn", turn_id)),
        Some(report_json) => {
            let report: swage_protocol::client::context::AssemblyReport =
                serde_json::from_str(&report_json)
                    .map_err(|e| ApiError::from(GatewayError::ConfigError(e.to_string())))?;
            Ok(typed_response(
                state.storage.as_ref(),
                swage_protocol::client::context::TurnContextResponse {
                    turn_id,
                    report,
                    running,
                },
                |response, secrets| {
                    swage_storage::mask_context_report(&mut response.report, secrets)
                },
            ))
        }
    }
}

/// `POST /api/turns` — submit a turn for async processing.
///
/// Returns 202 Accepted with the turn_id. The client polls GET /api/turns/:id
/// for the result. The turn is dispatched to the agent runtime in the background —
/// no WebSocket connection required.
pub async fn submit_turn(
    State(state): State<AppState>,
    Json(req): Json<SubmitTurnRequest>,
) -> Result<impl IntoResponse, ApiError> {
    use swage_storage::model::NewTurn;

    let session = state
        .storage
        .get_session(req.conversation_id)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
        .ok_or_else(|| ApiError::not_found("conversation", req.conversation_id))?;

    let thread = crate::thread_selection::resolve_thread_for_session(
        state.storage.as_ref(),
        req.conversation_id,
        req.thread_id,
    )
    .await
    .map_err(ApiError::from)?;

    let topic = state
        .topic_store
        .get(session.topic_id)
        .await
        .map_err(|error| ApiError::internal(error.to_string()))?
        .ok_or_else(|| {
            ApiError::from(GatewayError::TopicNotFound {
                id: session.topic_id,
            })
        })?;
    let (config, _) =
        crate::turn::resolve_turn_admission_config(&state, &topic.location(), &session)
            .await
            .map_err(ApiError::from)?;

    crate::turn::resolve_turn_model_and_attachments(
        &state,
        config,
        req.model.as_deref(),
        session.selected_model_id.as_deref(),
        session.id,
        &req.attachments,
    )
    .await
    .map_err(ApiError::from)?;
    // A message that arrives while a turn is running is held for the next
    // turn, never refused. The persisted check comes first: REST
    // submit creates a durable pending placeholder before the background
    // worker registers `active_turns`, so every non-terminal persisted state
    // counts as in-flight here.
    let existing_turns = state
        .storage
        .list_turns_by_thread(thread.id)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    let running_turn = existing_turns
        .iter()
        .find(|turn| !turn.state.is_terminal())
        .map(|turn| turn.id);
    let guard_held = state
        .active_turns
        .lock()
        .await
        .contains_key(&req.conversation_id);
    let queue_standing = crate::turn_queue::has_queued_input(&state, req.conversation_id).await?;
    if running_turn.is_some() || guard_held || queue_standing {
        let queued = crate::turn_queue::queue_input_with_model(
            &state,
            req.conversation_id,
            thread.id,
            crate::turn::TurnInput::with_attachments(req.message, req.attachments),
            req.model,
        )
        .await?;
        return Ok((
            StatusCode::ACCEPTED,
            typed_response(
                state.storage.as_ref(),
                SubmitTurnResponse {
                    turn_id: running_turn,
                    status: "queued".into(),
                    queued: Some(queued),
                },
                mask_turn_submission,
            ),
        ));
    }

    // Create a placeholder turn in Pending state — visible to the poller
    // immediately. The agent will create its own internal turn record during
    // processing; the background turn loop reuses this pending turn so the REST
    // poller and turn list see one stable lifecycle record.
    let turn = state
        .storage
        .create_turn(NewTurn {
            thread_id: thread.id,
            agent_id: session.agent_id.clone(),
            state: swage_storage::TurnState::Pending,
            user_input: Some(req.message.clone()),
            parent_turn_id: None,
        })
        .await;
    let turn = match turn {
        Ok(turn) => turn,
        Err(swage_core::StorageError::ConstraintViolation(_)) => {
            let queued = crate::turn_queue::queue_input_with_model(
                &state,
                req.conversation_id,
                thread.id,
                crate::turn::TurnInput::with_attachments(req.message, req.attachments),
                req.model,
            )
            .await?;
            // The claim lost to a turn the table holds: name that turn.
            let running_turn = state
                .storage
                .list_turns_by_thread(thread.id)
                .await
                .map_err(|error| ApiError::internal(error.to_string()))?
                .into_iter()
                .find(|turn| !turn.state.is_terminal())
                .map(|turn| turn.id);
            return Ok((
                StatusCode::ACCEPTED,
                typed_response(
                    state.storage.as_ref(),
                    SubmitTurnResponse {
                        turn_id: running_turn,
                        status: "queued".into(),
                        queued: Some(queued),
                    },
                    mask_turn_submission,
                ),
            ));
        }
        Err(other) => return Err(ApiError::internal(other.to_string())),
    };

    let turn_id = turn.id;
    let thread_id = thread.id;

    // Spawn background turn processing — the REST client polls for result.
    let bg_state = state.clone();
    let input = crate::turn::TurnInput::with_attachments(req.message, req.attachments);
    let output_schema = req.output_schema;
    let compaction_focus = req.compaction_focus;
    let model = req.model;
    let session_id = req.conversation_id;
    tokio::spawn(async move {
        use crate::subscription::SubscriptionState;
        use std::sync::Arc;
        use tokio::sync::{Mutex, mpsc};

        // Create a dummy WebSocket sender — events are discarded but the
        // turn processing infrastructure requires it.
        let (ws_tx, mut ws_rx) = mpsc::unbounded_channel();
        let subscription = Arc::new(Mutex::new(SubscriptionState::new(false)));

        // Drain events in background so the channel never fills.
        tokio::spawn(async move { while ws_rx.recv().await.is_some() {} });

        let result = crate::turn::process_turn_with_existing_turn_and_focus_and_model(
            &bg_state,
            session_id,
            Some(thread_id),
            input,
            ws_tx,
            subscription,
            output_schema,
            None,
            None,
            None,
            Some(turn_id),
            crate::turn::TurnAttendance::Unattended,
            compaction_focus,
            model,
        )
        .await;

        match result {
            Ok(()) => {}
            Err(e) => {
                tracing::warn!(turn_id = %turn_id, error = %e, "async turn processing failed");
                let _ = bg_state
                    .storage
                    .update_turn_state(turn_id, swage_storage::TurnState::Failed)
                    .await;
            }
        }
    });

    Ok((
        StatusCode::ACCEPTED,
        typed_response(
            state.storage.as_ref(),
            SubmitTurnResponse {
                turn_id: Some(turn_id),
                status: "pending".into(),
                queued: None,
            },
            mask_turn_submission,
        ),
    ))
}

/// `GET /api/turns/:id` — poll a turn for status and result.
///
/// Returns the turn's current state. When completed, includes the assistant
/// response, structured output, and token counts.
pub async fn get_turn(
    State(state): State<AppState>,
    Path(turn_id): Path<Uuid>,
) -> Result<Response, ApiError> {
    let turn = state
        .storage
        .get_turn(turn_id)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
        .ok_or_else(|| ApiError::not_found("turn", turn_id))?;

    Ok(typed_response(
        state.storage.as_ref(),
        turn_poll_response(turn),
        mask_turn_poll,
    ))
}

fn turn_poll_response(turn: swage_storage::Turn) -> TurnPollResponse {
    TurnPollResponse {
        turn_id: turn.id,
        failure_message: turn.failure_message,
        state: turn.state.to_string(),
        assistant_response: turn.assistant_response,
        structured_output: turn.structured_output,
        input_tokens: turn.input_tokens,
        output_tokens: turn.output_tokens,
        delegated_input_tokens: turn.delegated_input_tokens,
        delegated_output_tokens: turn.delegated_output_tokens,
        parent_turn_id: turn.parent_turn_id,
        execution_isolation: turn.execution_isolation.map(isolation_view),
    }
}

/// The wire form of a turn's recorded execution boundary.
fn isolation_view(isolation: swage_storage::TurnIsolation) -> TurnIsolationView {
    match isolation {
        swage_storage::TurnIsolation::Isolated => TurnIsolationView::Isolated,
        swage_storage::TurnIsolation::SandboxDisabled => TurnIsolationView::SandboxDisabled,
        swage_storage::TurnIsolation::Degraded { reason } => TurnIsolationView::Degraded { reason },
    }
}

/// `GET /api/conversations/:id/turns` — list turns in a conversation.
///
/// Returns turns for the default thread, optionally filtered by state and agent_id.
pub async fn list_turns(
    State(state): State<AppState>,
    Path(session_id): Path<Uuid>,
    Query(query): Query<TurnListQuery>,
) -> Result<Response, ApiError> {
    // Verify session exists.
    state
        .storage
        .get_session(session_id)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
        .ok_or_else(|| ApiError::not_found("conversation", session_id))?;

    let thread = crate::thread_selection::resolve_thread_for_session(
        state.storage.as_ref(),
        session_id,
        query.thread_id,
    )
    .await
    .map_err(ApiError::from)?;

    // List all turns in the thread.
    let mut turns = state
        .storage
        .list_turns_by_thread(thread.id)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;

    // Apply optional filters.
    if let Some(ref state_filter) = query.state {
        turns.retain(|t| t.state.to_string() == *state_filter);
    }
    if let Some(ref agent_filter) = query.agent_id {
        turns.retain(|t| t.agent_id == *agent_filter);
    }

    let turns = turns.into_iter().map(turn_poll_response).collect();
    Ok(typed_response(
        state.storage.as_ref(),
        TurnListResponse { turns },
        mask_turn_list,
    ))
}

#[cfg(test)]
mod tests;
