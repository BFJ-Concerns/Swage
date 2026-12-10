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
use swage_protocol::client::{
    context::{ProviderAttemptOutcome, ProviderAttemptRecord},
    turn::TurnServingModel,
};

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
    let turn = state
        .storage
        .get_turn(turn_id)
        .await
        .map_err(|e| ApiError::from(GatewayError::Storage(e)))?;
    let running = turn.as_ref().is_some_and(|turn| !turn.state.is_terminal());
    let execution_isolation = turn
        .and_then(|turn| turn.execution_isolation)
        .map(isolation_view);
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
                    execution_isolation,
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
/// Returns 202 Accepted with a turn ID, even when the request must wait in
/// the queue. GET /api/turns/:id answers with its status and result without
/// requiring a WebSocket connection.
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
        crate::turn::resolve_turn_admission_config(&state, &topic.location(), &session, None)
            .await
            .map_err(ApiError::from)?;

    crate::turn::resolve_turn_model_and_attachments(
        &state,
        config,
        req.model.as_deref(),
        &session,
        &req.attachments,
    )
    .await
    .map_err(ApiError::from)?;
    // A message that arrives while a turn is running is held for the next
    // turn, as is one behind a standing queue: the store records no turn of
    // its own while messages wait. A turn started here holds the session
    // from before its pending row exists.
    let (created, found_holding) = match state
        .turn_ownership
        .session(req.conversation_id)
        .claim_or_holder()
        .await
    {
        Ok(claim) => (
            state
                .storage
                .create_turn(NewTurn {
                    thread_id: thread.id,
                    agent_id: session.agent_id.clone(),
                    state: swage_storage::TurnState::Pending,
                    user_input: Some(req.message.clone()),
                    parent_turn_id: None,
                })
                .await
                .map(|turn| Some((turn, claim))),
            None,
        ),
        Err(holder) => (Ok(None), Some(holder)),
    };
    let (turn, claim) = match created {
        Ok(Some(created)) => created,
        Ok(None) | Err(swage_core::StorageError::ConstraintViolation(_)) => {
            let turn_options = (req.output_schema.is_some() || req.compaction_focus.is_some())
                .then_some(swage_storage::QueuedTurnOptions {
                    output_schema: req.output_schema,
                    compaction_focus: req.compaction_focus,
                });
            let queued = crate::turn_queue::queue_input_with_options(
                &state,
                req.conversation_id,
                thread.id,
                crate::turn::TurnInput::with_attachments(req.message, req.attachments),
                req.model,
                turn_options,
                crate::turn_queue::QueueAttendance::Api,
                found_holding,
            )
            .await?;
            return Ok((
                StatusCode::ACCEPTED,
                typed_response(
                    state.storage.as_ref(),
                    SubmitTurnResponse {
                        turn_id: queued.id,
                        status: "queued".into(),
                        queued: Some(queued),
                    },
                    mask_turn_submission,
                ),
            ));
        }
        Err(other) => return Err(ApiError::internal(other.to_string())),
    };
    let owner = claim.start(turn.id, tokio_util::sync::CancellationToken::new());

    let turn_id = turn.id;
    let thread_id = thread.id;

    // Run in the background so the submitter can poll and live views can
    // follow the turn without owning it.
    let input = crate::turn::TurnInput::with_attachments(req.message, req.attachments);
    let output_schema = req.output_schema;
    let compaction_focus = req.compaction_focus;
    let model = req.model;
    let session_id = req.conversation_id;
    let bg_state = state.clone();
    tokio::spawn(async move {
        let state = bg_state;
        use crate::subscription::SubscriptionState;
        use std::sync::Arc;
        use tokio::sync::Mutex;

        let events = crate::turn_queue::deliver_turn_to_session(&state, session_id, turn_id).await;
        let _ = events.send(crate::websocket::ServerEvent::TurnStarted {
            turn_id,
            thread_id,
            client_id: None,
        });
        let subscription = Arc::new(Mutex::new(SubscriptionState::for_session_relay()));
        let result = crate::turn::process_turn_with_existing_turn_and_focus_and_model(
            &state,
            session_id,
            Some(thread_id),
            input,
            events,
            subscription,
            output_schema,
            None,
            None,
            crate::turn::TurnAuthority::Owned(owner),
            crate::turn::TurnAttendance::Unattended,
            compaction_focus,
            model,
        )
        .await;

        // The coordinator has settled the turn's record and handed on its session.
        if let Err(e) = result {
            tracing::warn!(turn_id = %turn_id, error = %e, "async turn processing failed");
        }
    });

    Ok((
        StatusCode::ACCEPTED,
        typed_response(
            state.storage.as_ref(),
            SubmitTurnResponse {
                turn_id,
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
/// response, structured output, and token counts. An API request that is
/// still queued answers `queued`; one removed before it ran answers
/// `discarded`, with why.
pub async fn get_turn(
    State(state): State<AppState>,
    Path(turn_id): Path<Uuid>,
) -> Result<Response, ApiError> {
    // The drain replaces the queue row with a turn in one transaction.
    // Check the queue before reading the turn so polling also works across
    // that hand-off.
    let queued = state
        .storage
        .queued_api_request(turn_id)
        .await
        .map_err(|error| ApiError::internal(error.to_string()))?;
    let turn = state
        .storage
        .get_turn(turn_id)
        .await
        .map_err(|error| ApiError::internal(error.to_string()))?;
    let response = match turn {
        Some(turn) => {
            let settled = turn.state.is_terminal();
            let mut response = turn_poll_response(turn);
            if settled {
                response.serving_models = read_serving_models(&state, turn_id).await;
            }
            response
        }
        None => match queued {
            Some(swage_storage::QueuedApiRequest::Waiting) => TurnPollResponse {
                turn_id,
                state: "queued".into(),
                ..Default::default()
            },
            Some(swage_storage::QueuedApiRequest::Discarded { reason }) => TurnPollResponse {
                turn_id,
                state: "discarded".into(),
                failure_message: Some(reason),
                ..Default::default()
            },
            None => return Err(ApiError::not_found("turn", turn_id)),
        },
    };

    Ok(typed_response(
        state.storage.as_ref(),
        response,
        mask_turn_poll,
    ))
}

/// A missing diagnostic does not keep the client's turn result from it.
async fn read_serving_models(state: &AppState, turn_id: Uuid) -> Option<Vec<TurnServingModel>> {
    match state.storage.get_snapshot(turn_id).await {
        Ok(Some(snapshot)) => match serving_models(&snapshot) {
            Ok(models) => Some(models),
            Err(error) => {
                tracing::warn!(%turn_id, %error, "could not read serving models from turn snapshot");
                None
            }
        },
        Ok(None) => Some(Vec::new()),
        Err(error) => {
            tracing::warn!(%turn_id, %error, "could not read turn snapshot for serving models");
            None
        }
    }
}

/// Read only the serving evidence from the snapshot. Selection and request
/// metadata can describe a model that never supplied anything to this turn.
fn serving_models(snapshot: &str) -> Result<Vec<TurnServingModel>, serde_json::Error> {
    #[derive(serde::Deserialize)]
    struct ServingEvidence {
        #[serde(default)]
        provider_attempts: Vec<ProviderAttemptRecord>,
        provider_visible: Option<RuntimeEvidence>,
    }

    #[derive(serde::Deserialize)]
    struct RuntimeEvidence {
        #[serde(default)]
        runtime_serving_models: Vec<TurnServingModel>,
    }

    let evidence: ServingEvidence = serde_json::from_str(snapshot)?;
    let native_models = evidence
        .provider_attempts
        .into_iter()
        .filter_map(|attempt| {
            let served = attempt.outcome == ProviderAttemptOutcome::Succeeded
                || (attempt.contributed_output
                    && attempt.outcome != ProviderAttemptOutcome::NotSent);
            served.then_some(TurnServingModel {
                model_id: attempt.model_id,
                provider: attempt.provider,
                provider_id: attempt.provider_id,
            })
        });
    let runtime_models = evidence
        .provider_visible
        .into_iter()
        .flat_map(|runtime| runtime.runtime_serving_models);
    let mut seen = std::collections::HashSet::new();
    Ok(native_models
        .chain(runtime_models)
        .filter(|model| seen.insert(model.clone()))
        .collect())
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
        serving_models: None,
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
