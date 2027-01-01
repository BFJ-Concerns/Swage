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
    config_change::RouteCaller,
    error::{ApiError, Json, Path},
    state::AppState,
};

pub use swage_protocol::client::turn::{
    CancelTurnQuery, SubmitTurnRequest, SubmitTurnResponse, TurnIsolationView, TurnListQuery,
    TurnListResponse, TurnPollResponse, TurnStateView,
};

/// `POST /api/conversations/:id/cancel` — stop the conversation's running
/// turn and the helpers working beside it.
///
/// Reaches the turn whichever client holds the conversation's socket, or
/// none: the conversation socket admits one client, while anyone supervising
/// the gateway may need to stop the work. Returns 204 once cancellation is
/// signalled — the turn settles and records its ending on its own — or 409
/// when nothing is running there, or where an agent asks to stop the
/// conversation it is running in: its turn ends when it replies. With a
/// `turn_id` only that turn is stopped, and 409 says it is no longer running.
/// A Stop that reached the work and could not be saved returns 500.
pub async fn cancel_conversation_turn(
    State(state): State<AppState>,
    caller: RouteCaller,
    Path(id): Path<Uuid>,
    Query(query): Query<CancelTurnQuery>,
) -> Result<StatusCode, ApiError> {
    if caller.is_session(id) {
        return Err(ApiError::conflict(
            "This is the conversation you are running in. To stop, end your reply.".into(),
        ));
    }
    let reason = match caller.agent() {
        Some(agent) => format!("stopped by {}, from another conversation", agent.agent_id).into(),
        None => crate::turn::STOPPED_BY_PERSON.into(),
    };
    crate::stand_in::to_its_end(async move {
        let nothing_runs =
            || ApiError::conflict("Nothing is running in this conversation to stop.".into());
        let stopped = match query.turn_id {
            Some(turn) => {
                if !crate::turn::cancel_task(&state, id, turn, reason).await? {
                    return Err(nothing_runs());
                }
                crate::turn::Stopped::one_task(turn)
            }
            None => crate::turn::cancel_turn_for(&state, id, reason)
                .await?
                .ok_or_else(nothing_runs)?,
        };
        let (entity_kind, entity_id, what) = match stopped.turn {
            Some(turn) => ("turn", turn, "turn"),
            None if stopped.helpers.is_empty() => ("session", id, "queued messages"),
            None => ("session", id, "helpers"),
        };
        crate::stand_in::record(
            &state,
            &caller,
            crate::stand_in::Act {
                session_id: Some(id),
                outlasts_session: false,
                entity_kind,
                entity_id: entity_id.to_string(),
                action: "cancel_conversation_turn",
                summary: format!("{} stopped the conversation's {what}", caller.author()),
                detail: serde_json::json!({ "helpers": stopped.helpers }),
            },
        )
        .await?;
        stopped.saved()?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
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
    // Whether the cost has settled is read before the turn, and the turn's
    // state before its record, so what is read as settled or ended was read
    // after it was: never an earlier record paired with a later state.
    let charging = crate::completion_record::turn_cost::pending(turn_id);
    let turn = state
        .storage
        .get_turn(turn_id)
        .await
        .map_err(|e| ApiError::from(GatewayError::Storage(e)))?;
    let running = turn.as_ref().is_some_and(|turn| !turn.state.is_terminal());
    let cost_microcents = turn.as_ref().and_then(|turn| turn.cost_microcents);
    let known_cost_microcents = turn.as_ref().and_then(|turn| turn.known_cost_microcents);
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
            let changes = crate::turn::changes::turn_changes(
                &state,
                turn_id,
                &report.provider_attempts,
                running,
            )
            .await?;
            Ok(typed_response(
                state.storage.as_ref(),
                swage_protocol::client::context::TurnContextResponse {
                    changes,
                    turn_id,
                    report,
                    running,
                    execution_isolation,
                    cost_microcents,
                    known_cost_microcents,
                    // A total written with the reply is the whole cost,
                    // though its account closes a moment later.
                    cost_pending: running || (charging && cost_microcents.is_none()),
                },
                |response, secrets| {
                    swage_storage::mask_context_report(&mut response.report, secrets);
                    for change in &mut response.changes {
                        crate::turn::changes::mask(change, secrets);
                    }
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
///
/// A message an agent sends runs with the conversation's own agent and
/// grants, so the agent stands in for the person ([`crate::stand_in`]): it
/// is refused its own work, and what it sent is recorded as its own.
pub async fn submit_turn(
    State(state): State<AppState>,
    caller: RouteCaller,
    Json(req): Json<SubmitTurnRequest>,
) -> Result<impl IntoResponse, ApiError> {
    crate::stand_in::refuse_sending_to_own_work(&state, &caller, req.conversation_id).await?;
    let storage = state.storage.clone();
    let conversation_id = req.conversation_id;
    let submission_id = Uuid::new_v4();
    if caller.agent().is_some() {
        if storage
            .get_session(conversation_id)
            .await
            .map_err(|error| ApiError::internal(error.to_string()))?
            .is_none()
        {
            return Err(ApiError::not_found("conversation", conversation_id));
        }
        // Kept before the turn can begin, so nothing the turn starts finds
        // it missing.
        let behind = crate::work_behind::of_caller(&state, &caller).await?;
        crate::work_behind::keep(
            &state,
            Some(conversation_id),
            crate::work_behind::TURN,
            submission_id,
            &behind,
        )
        .await?;
    }
    let limits = caller.limits().await;
    let detail = serde_json::json!({
        "message": req.message,
        "thread_id": req.thread_id,
        "retry_of": req.retry_of,
        "attachments": req.attachments.len(),
    });
    let recorded = state.clone();
    let response = crate::stand_in::to_its_end(async move {
        let (response, thread_id) =
        // A message an agent sends stands in for one the person sends from
        // the composer, which activates the skills it names; a program on
        // the API sends text it means as data, and activates none.
        accept_submission(
            state,
            req,
            submission_id,
            caller.agent().is_some(),
            limits,
        )
            .await?;
        crate::stand_in::record(
            &recorded,
            &caller,
            crate::stand_in::Act {
                session_id: Some(conversation_id),
                outlasts_session: false,
                entity_kind: "turn",
                entity_id: response.turn_id.to_string(),
                action: "submit_turn",
                summary: format!("{} sent a message to the conversation", caller.author()),
                detail: serde_json::json!({ "thread_id": thread_id, "sent": detail }),
            },
        )
        .await?;
        Ok(response)
    })
    .await?;
    Ok((
        StatusCode::ACCEPTED,
        typed_response(storage.as_ref(), response, mask_turn_submission),
    ))
}

/// Take a message into its conversation, as the turn `id`, now or once the
/// work ahead of it has ended. That turn alone is held to `limits`, those of
/// the agent that sent the message.
pub(crate) async fn accept_submission(
    state: AppState,
    req: SubmitTurnRequest,
    id: Uuid,
    activate_named_skill: bool,
    limits: crate::turn::Limits,
) -> Result<(SubmitTurnResponse, Uuid), ApiError> {
    use swage_storage::model::{NewQueuedTurnInput, NewTurn, TurnAttribution};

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

    // The name the caller sent resolves to its catalogue key here, once:
    // the turn, at once or from the queue, runs on that key, so a name that
    // later comes to mean another model never moves the request to it.
    let model = req
        .model
        .as_deref()
        .map(|name| crate::turn::resolve_requested_turn_model(&config, name))
        .transpose()
        .map_err(ApiError::from)?;
    crate::turn::resolve_turn_model_and_attachments(
        &state,
        config,
        model.as_deref(),
        &session,
        &req.attachments,
    )
    .await
    .map_err(ApiError::from)?;
    // The turn that admits the submission activates the skills it names.
    let skill_names = if activate_named_skill {
        crate::websocket::message_skill_names(&state, req.conversation_id, &req.message)
            .await
            .map_err(|(_, message)| ApiError::internal(message))?
    } else {
        Vec::new()
    };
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
        // Check under the claim. Shutdown either sees the new owner
        // when it takes its snapshot or prevents this submission.
        _ if state
            .turn_shutdown_started
            .load(std::sync::atomic::Ordering::Acquire) =>
        {
            return Err(ApiError::conflict(
                "The gateway is shutting down. Send the request again after it starts.".into(),
            ));
        }
        Ok(claim) => (
            state
                .storage
                .create_reserved_turn(
                    id,
                    NewTurn {
                        thread_id: thread.id,
                        agent_id: session.agent_id.clone(),
                        state: swage_storage::TurnState::Pending,
                        user_input: Some(req.message.clone()),
                        parent_turn_id: None,
                    },
                    TurnAttribution {
                        limits_handed_on: limits.stored(),
                        ..Default::default()
                    },
                )
                .await
                .map(|turn| Some((turn, claim))),
            None,
        ),
        Err(holder) => (Ok(None), Some(holder)),
    };
    let (turn, claim) = match created {
        Ok(Some(created)) => created,
        Ok(None) | Err(swage_core::StorageError::ConstraintViolation(_)) => {
            let turn_options = (req.output_schema.is_some()
                || req.compaction_focus.is_some()
                || req.retry_of.is_some())
            .then_some(swage_storage::QueuedTurnOptions {
                retry_of: req.retry_of,
                output_schema: req.output_schema,
                compaction_focus: req.compaction_focus,
                ..Default::default()
            });
            let queued = crate::turn_queue::queue_arrival(
                &state,
                req.conversation_id,
                found_holding,
                async {
                    state
                        .storage
                        .enqueue_reserved_turn_input(
                            id,
                            NewQueuedTurnInput {
                                session_id: req.conversation_id,
                                thread_id: thread.id,
                                client_id: None,
                                origin: swage_storage::MessageOrigin::User,
                                skill_names,
                                content: req.message,
                                attachments: crate::turn::attachment_records(&req.attachments),
                                attended: false,
                                own_turn: true,
                                requested_model: model,
                                turn_options,
                                delivery_targets: Vec::new(),
                                schedule_run_id: None,
                                channel_message_ids: Vec::new(),
                                limits_handed_on: limits.stored(),
                            },
                        )
                        .await
                        .map(|queued| vec![queued])
                },
            )
            .await?
            .pop()
            .expect("announced one queued submission");
            return Ok((
                SubmitTurnResponse {
                    turn_id: id,
                    status: TurnStateView::Queued,
                    queued: Some(queued),
                },
                thread.id,
            ));
        }
        Err(other) => return Err(ApiError::internal(other.to_string())),
    };
    let owner = claim.start(turn.id, tokio_util::sync::CancellationToken::new());

    let turn_id = turn.id;
    let thread_id = thread.id;

    // Run in the background so the submitter can poll and live views can
    // follow the turn without owning it.
    let input = crate::turn::TurnInput::with_attachments(req.message, req.attachments)
        .with_skill_names(skill_names)
        .with_retry_of(req.retry_of);
    let output_schema = req.output_schema;
    let compaction_focus = req.compaction_focus;
    let session_id = req.conversation_id;
    let bg_state = state.clone();
    tokio::spawn(async move {
        let state = bg_state;
        let result = crate::turn::process_turn_with_existing_turn_and_focus_and_model(
            &state,
            session_id,
            Some(thread_id),
            input,
            None,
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
        SubmitTurnResponse {
            turn_id,
            status: TurnStateView::Pending,
            queued: None,
        },
        thread_id,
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
    let mut outcome = poll_submission(&state, turn_id).await?;
    if matches!(
        outcome.state,
        TurnStateView::Completed | TurnStateView::Incomplete
    ) {
        // A session relay is kept through the coordinator's audit and ending.
        // Read the row again once it is gone, since the audit can replace a
        // provisional success with failure between our reads.
        if state
            .turn_event_deliveries
            .lock()
            .await
            .contains_key(&turn_id)
        {
            outcome = TurnPollResponse {
                turn_id,
                state: TurnStateView::Processing,
                ..Default::default()
            };
        } else {
            outcome = poll_submission(&state, turn_id).await?;
        }
    }
    Ok(typed_response(
        state.storage.as_ref(),
        outcome,
        mask_turn_poll,
    ))
}

pub(crate) async fn poll_submission(
    state: &AppState,
    turn_id: Uuid,
) -> Result<TurnPollResponse, ApiError> {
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
    // A Stop can atomically put a provisional turn back in the queue.
    // If neither initial read found the request, check the queue again.
    let queued = if queued.is_none() && turn.is_none() {
        state
            .storage
            .queued_api_request(turn_id)
            .await
            .map_err(|error| ApiError::internal(error.to_string()))?
    } else {
        queued
    };
    let response = match turn {
        Some(turn) => {
            let settled = turn.state.is_terminal();
            let mut response = turn_poll_response(turn);
            if response.state == TurnStateView::Cancelled
                && let Some(reason) = crate::removal::stop_reason(state, turn_id).await?
            {
                response.failure_message = Some(reason);
            }
            if settled {
                response.serving_models = read_serving_models(state, turn_id).await;
            }
            response
        }
        None => match queued {
            Some(swage_storage::QueuedApiRequest::Waiting) => TurnPollResponse {
                turn_id,
                state: TurnStateView::Queued,
                ..Default::default()
            },
            Some(swage_storage::QueuedApiRequest::Discarded { reason }) => TurnPollResponse {
                turn_id,
                state: TurnStateView::Discarded,
                failure_message: Some(reason),
                ..Default::default()
            },
            None => TurnPollResponse {
                turn_id,
                state: TurnStateView::Cancelled,
                failure_message: Some(
                    crate::removal::stop_reason(state, turn_id)
                        .await?
                        .ok_or_else(|| ApiError::not_found("turn", turn_id))?,
                ),
                ..Default::default()
            },
        },
    };

    Ok(response)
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
        // An installed program's own word on its models is in the evidence
        // beside these, by the names the program has for them.
        .filter(|attempt| attempt.route_id != crate::installed_program::ATTEMPT_ROUTE)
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
        state: turn_state_view(turn.state),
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

fn turn_state_view(state: swage_storage::TurnState) -> TurnStateView {
    use swage_storage::TurnState;
    match state {
        TurnState::Pending => TurnStateView::Pending,
        TurnState::Processing => TurnStateView::Processing,
        TurnState::AwaitingApproval => TurnStateView::AwaitingApproval,
        TurnState::Delegating => TurnStateView::Delegating,
        TurnState::Completed => TurnStateView::Completed,
        TurnState::Refused => TurnStateView::Refused,
        TurnState::Incomplete => TurnStateView::Incomplete,
        TurnState::Failed => TurnStateView::Failed,
        TurnState::Cancelled => TurnStateView::Cancelled,
        TurnState::Interrupted => TurnStateView::Interrupted,
        TurnState::BranchPrefix => TurnStateView::BranchPrefix,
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
