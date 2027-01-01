//! Messages sent to an agent (`/api/messages`): delivering one, running the
//! delegate it starts, and reading its delivery status.

use std::sync::Arc;

use axum::{extract::State, http::StatusCode, response::IntoResponse};
use uuid::Uuid;

use crate::{
    error::{ApiError, Json, Path},
    state::AppState,
};

pub use swage_protocol::client::turn::{MessageResponse, SendMessageRequest};

/// `POST /api/messages` — send a typed message to an agent.
///
/// Creates a durable message (Delegate, Result, Cancel, Shutdown) or an
/// ephemeral Notify. Returns the message ID and initial status.
pub async fn send_agent_message(
    State(state): State<AppState>,
    Json(mut req): Json<SendMessageRequest>,
) -> Result<impl IntoResponse, ApiError> {
    use swage_core::MessageKind;
    use swage_storage::model::NewAgentMessage;

    let kind: MessageKind = req
        .kind
        .parse::<MessageKind>()
        .map_err(|e| ApiError::validation(e.to_string()))?;
    let sender_session = sender_turn_session(&state, req.sender_turn_id).await?;
    if let Some(turn_id) = req.sender_turn_id
        && sender_session.is_none()
    {
        return Err(ApiError::not_found("sender turn", turn_id));
    }
    let correlation = if matches!(kind, MessageKind::Result | MessageKind::Cancel)
        && let Some(id) = req.correlation_id
    {
        let delegate = state
            .storage
            .get_agent_message(id)
            .await
            .map_err(|error| ApiError::internal(error.to_string()))?
            .filter(|message| message.kind == MessageKind::Delegate)
            .ok_or_else(|| ApiError::not_found("delegate message", id))?;
        Some(delegate.topic_id)
    } else {
        None
    };
    let general = state
        .topic_store
        .general_scope()
        .await
        .map_err(|error| ApiError::internal(error.to_string()))?;
    let canonical = |id: Option<Uuid>| id.filter(|id| *id != general.id);
    let inherited_topic = correlation.map(canonical).or_else(|| {
        sender_session
            .as_ref()
            .map(|session| canonical(Some(session.topic_id)))
    });
    if let Some(inherited) = inherited_topic
        && req.topic_id.is_some()
        && canonical(req.topic_id) != inherited
    {
        return Err(ApiError::validation(
            "the message topic disagrees with its sending scope".into(),
        ));
    }
    let topic_id = inherited_topic.unwrap_or_else(|| canonical(req.topic_id));
    let execution_topic_id = req
        .topic_id
        .or_else(|| sender_session.as_ref().map(|session| session.topic_id));

    if kind == MessageKind::Delegate {
        let Some(topic_id) = execution_topic_id else {
            return Err(ApiError::validation(
                "delegate messages require topic_id so execution uses the correct topic configuration"
                    .to_string(),
            ));
        };
        // A delegate runs its recipient, so the recipient is admitted as any
        // named agent is, before the message is stored or any file is read.
        req.recipient_agent_id =
            crate::service::admitted_agent_selector(&state, topic_id, &req.recipient_agent_id)
                .await?;
    }

    // Durable messages are persisted first; delegate messages then start
    // background execution so the caller can poll the message status.
    let router = state.message_router();
    let sender_agent_id = req.sender_agent_id;
    let recipient_agent_id = req.recipient_agent_id;
    if [&sender_agent_id, &recipient_agent_id]
        .into_iter()
        .any(|agent| {
            !matches!(std::path::Path::new(agent).components().collect::<Vec<_>>().as_slice(),
            [std::path::Component::Normal(name)] if *name == agent.as_str())
        })
    {
        return Err(ApiError::validation(
            "message agents must each name one agent".into(),
        ));
    }
    let payload = req.payload;
    let sender_turn_id = req.sender_turn_id;

    let topic = if let Some(id) = topic_id {
        state
            .topic_store
            .get(id)
            .await
            .map_err(|error| ApiError::internal(error.to_string()))?
            .ok_or_else(|| ApiError::not_found("topic", id))?
    } else {
        general
    };
    let config = crate::turn::load_session_config(&state, &topic.location(), &sender_agent_id)
        .map_err(|error| ApiError::internal(error.to_string()))?;
    let msg = router
        .send_message(NewAgentMessage {
            topic_id,
            lifetime_secs: config.runtime.communication.message_ttl_secs,
            sender_agent_id,
            recipient_agent_id,
            kind,
            correlation_id: req.correlation_id,
            payload,
        })
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;

    if msg.kind == MessageKind::Delegate {
        let execution_topic_id =
            execution_topic_id.expect("delegate topic_id was validated before storage");
        let state_for_task = state.clone();
        let msg_for_task = msg.clone();
        tokio::spawn(async move {
            let message_id = msg_for_task.id;
            if let Err(error) = Box::pin(execute_external_delegate_message(
                state_for_task.clone(),
                msg_for_task,
                execution_topic_id,
                sender_turn_id,
            ))
            .await
            {
                tracing::warn!(error = ?error, "external delegate execution failed");
                let router = state_for_task.message_router();
                if let Err(fail_error) = router.fail_message(message_id, error.message()).await {
                    tracing::warn!(
                        message_id = %message_id,
                        error = ?fail_error,
                        "failed to mark external delegate message failed"
                    );
                }
            }
        });
    }

    Ok((
        StatusCode::CREATED,
        Json(MessageResponse {
            id: msg.id,
            status: msg.status.to_string(),
        }),
    ))
}

/// The delegate and the hooks told of its ending are one piece of work.
async fn execute_external_delegate_message(
    state: AppState,
    delegate_msg: swage_storage::model::AgentMessage,
    topic_id: Uuid,
    sender_turn_id: Option<Uuid>,
) -> Result<(), ApiError> {
    swage_provider::live_work::LiveWork::current()
        .unwrap_or_default()
        .within(Box::pin(run_external_delegate(
            state,
            delegate_msg,
            topic_id,
            sender_turn_id,
        )))
        .await
}

async fn run_external_delegate(
    state: AppState,
    delegate_msg: swage_storage::model::AgentMessage,
    topic_id: Uuid,
    sender_turn_id: Option<Uuid>,
) -> Result<(), ApiError> {
    use std::sync::Arc;

    use swage_agent::DelegationExecutor;

    let topic = state
        .topic_store
        .get(topic_id)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
        .ok_or_else(|| ApiError::not_found("topic", topic_id))?;

    let sender_session = sender_turn_session(&state, sender_turn_id).await?;
    // The model of the conversation that sent the message, which the
    // delegate runs on unless a model is named for it. A message with no
    // sender turn belongs to no conversation and runs on the Default.
    let conversation = match sender_session.as_ref() {
        Some(session) => crate::turn::conversation_model(&state, session)
            .await
            .map_err(|error| ApiError::internal(error.to_string()))?,
        None => None,
    };
    let agent_choice = crate::turn::agent_model_choice(
        &state,
        &topic.location(),
        &delegate_msg.recipient_agent_id,
        topic_id,
    )
    .await
    .map_err(|error| ApiError::internal(error.to_string()))?;
    let (mut target_resolved, browser, settled) = {
        let _settings = state.config_updates.lock().await;
        let mut target_resolved = crate::turn::load_agent_config(
            &state,
            &topic.location(),
            &delegate_msg.recipient_agent_id,
            topic_id,
            None,
        )
        .await
        .map_err(|error| ApiError::internal(error.to_string()))?;
        let settled = crate::turn::settle_child_model(
            &mut target_resolved,
            crate::turn::ChildModelRequest {
                task_names_model: false,
                light: agent_choice.light_work,
            },
            agent_choice.names_model,
            conversation,
        );
        if !target_resolved.models.default.is_empty() {
            crate::turn::ensure_model_offered(
                &target_resolved.models,
                &target_resolved.models.default,
                &format!(
                    "The model configured for delegated agent '{}'",
                    delegate_msg.recipient_agent_id
                ),
                "Update the delegated agent's model and resend the delegation.",
            )
            .map_err(ApiError::from)?;
        }
        let browser = state
            .browser_runtime
            .for_turn(String::new(), &target_resolved)
            .await
            .map_err(|error| ApiError::internal(error.to_string()))?;
        (target_resolved, browser, settled)
    };
    // The person sends this message, and it asks for the work of the turn it
    // names, so the limits that turn's work came with hold here too, and its
    // conversation holds the work as it does the turn.
    let sender_turn = match sender_turn_id {
        Some(turn_id) => state
            .storage
            .get_turn(turn_id)
            .await
            .map_err(|error| ApiError::internal(error.to_string()))?,
        None => None,
    };
    let work = crate::turn::HandedWork {
        limits: crate::turn::Limits::from_stored(
            sender_turn
                .as_ref()
                .and_then(|turn| turn.attribution.limits_handed_on.as_ref()),
        )
        .map_err(ApiError::from)?,
        behind: match &sender_session {
            Some(sender) => {
                let asker = sender_turn_id.map(crate::work_behind::Asker::Turn);
                // Naming an earlier turn keeps its bounds. The person
                // sending this message starts the new work themselves.
                let mut request = crate::work_behind::of_request(&state, sender.id, asker).await?;
                request.schedule_id = None;
                request
            }
            None => crate::work_behind::Behind::NOTHING,
        },
    };
    let session_preset = crate::permission_preset::for_session_opened_by(
        &state,
        target_resolved.permission_choice(),
        &work.behind,
        work.limits.choice(),
    )
    .await?;
    target_resolved.set_permission_choice(session_preset);
    let held_to = crate::permission_preset::limit_of(&state, &work.behind).await?;
    let handed_on = work.take_up(&state, None, &mut target_resolved).await?;
    let crate::turn::HandedWork {
        limits,
        behind: work,
    } = work;
    let bounds = match sender_turn_id {
        Some(turn_id) => crate::turn::dispatch_bounds_for_turn(&state, turn_id)
            .await
            .map_err(|error| ApiError::internal(error.to_string()))?,
        None => Default::default(),
    }
    .for_child(&delegate_msg.sender_agent_id);
    let effective_target_resolved = crate::turn::apply_dispatch_bounds(
        &state,
        &topic.location(),
        topic_id,
        target_resolved.clone(),
        &bounds.agent_ids,
        &format!("delegated agent {:?}", delegate_msg.recipient_agent_id),
    )
    .await
    .map_err(|error| ApiError::internal(error.to_string()))?;
    let effective_target_resolved = crate::turn::apply_dispatch_task_bounds(
        &state,
        effective_target_resolved,
        &bounds.task_definition_ids,
        &format!("delegated agent {:?}", delegate_msg.recipient_agent_id),
    )
    .await
    .map_err(|error| ApiError::internal(error.to_string()))?;
    let effective_target_resolved = crate::turn::apply_workflow_call_tools(
        effective_target_resolved,
        bounds.tools.as_deref(),
        &state.tool_names(),
    );
    let cause = crate::session_authority::AuthorityStop::default();
    let active_workspace_attachment_id = sender_session
        .as_ref()
        .and_then(|session| session.active_workspace_attachment_id);

    let mut session_metadata = serde_json::json!({});
    if let Some(sender) = &sender_session {
        crate::session_lineage::keep_what_opens(&state, sender.id, &work, &mut session_metadata)
            .await?;
    }
    session_metadata[crate::turn::TOOL_OUTPUT_DIRECTORY_METADATA_KEY] =
        serde_json::Value::String(crate::turn::delegated_tool_output_name(delegate_msg.id));
    let place = crate::question::place_without_session(
        work.schedule_id,
        &topic,
        &delegate_msg.recipient_agent_id,
        bounds.task_definition_id.clone(),
    );
    let (mut target_agent_config, tool_root) = crate::turn::build_agent_config_for_topic_workspace(
        &state,
        delegate_msg.recipient_agent_id.clone(),
        &target_resolved,
        Some(&session_metadata),
        &topic,
        delegate_msg.id,
        active_workspace_attachment_id,
        &crate::question::SessionAnswers::load_at(&state, &place).await,
        handed_on.as_ref(),
    )
    .await;
    target_agent_config.question_place = place.clone();
    target_agent_config.approval_prompts_enabled = false;
    let target_context_transfer_config = target_resolved
        .runtime
        .communication
        .context_transfer
        .clone();
    let composition = crate::turn::DispatchContextComposition::from_payload(&delegate_msg.payload)
        .map_err(|error| ApiError::validation(error.to_string()))?;
    // What the child does is shown in its own conversation, not in its
    // parent's.
    let (child_events, child_events_rx) = tokio::sync::mpsc::unbounded_channel();
    let dispatcher_build = crate::turn::build_gateway_dispatcher_for_unattended_execution(
        &state,
        crate::turn::GatewayDispatcherRequest {
            place: Some(&place),
            admission: None,
            tool_surface: None,
            browser: Some(Arc::new(browser.listing_the_sites_of(&target_resolved))),
            config: &effective_target_resolved,
            agent_config: &target_agent_config,
            session_metadata: None,
            topic_id: Some(topic_id),
            active_workspace_attachment_id: None,
            ws_tx: child_events.clone(),
            session_id: None,
            turn_id: sender_turn_id,
            call_hook: None,
            conversation_position: None,
            handed_on: handed_on.clone(),
        },
        "external delegated turn",
        // The child executes without a session; its build's audit belongs to
        // the sender's session and turn, or, sent without a sender turn, to
        // this message.
        external_delegate_audit_owner(
            sender_session.as_ref().map(|session| session.id),
            sender_turn_id,
            delegate_msg.id,
        ),
    )
    .await
    .map_err(|error| ApiError::internal(error.to_string()))?;

    let router = Arc::new(state.message_router());
    // Served by the provider the target agent's catalogue entry names, as a
    // delegation from a conversation is: two entries may share an upstream
    // model id on two providers.
    let provider = crate::model_calls::checking_for(
        work.requested().iter().copied(),
        crate::startup::conversation_completion_provider(&state, &target_resolved),
    )
    .await;
    let effort = match settled.effort {
        Some(requested) => Some(crate::turn::resolve_turn_effort(
            &target_resolved,
            &target_resolved.models.default,
            Some(provider.as_ref()),
            requested,
        )),
        None => crate::turn::default_delegated_effort(&target_resolved, provider.as_ref()),
    };
    // The delegate's session keeps the model it settled on, so its own
    // delegations run on that model, as a conversation's do.
    let selection = swage_storage::DelegatedSelection {
        effort: effort.clone(),
        ..crate::turn::delegated_selection(&state, &target_resolved, &settled, None)
    };
    let output_limit = crate::turn::settle_output_limit(
        &target_resolved,
        provider.as_ref(),
        &mut target_agent_config,
    );

    let stopped = tokio_util::sync::CancellationToken::new();
    // The sender gets one completion. Collect the delegate's own
    // helpers in this turn, before that completion is written.
    let helper_results = crate::turn::steering::HelperResults::for_turn(
        &state,
        &target_resolved,
        delegate_msg.recipient_agent_id.clone(),
        target_agent_config.delivered_material_frame.clone(),
        None,
    );
    let pending_helpers =
        crate::turn::steering::PendingTurnHelpers::new(Arc::clone(&helper_results));
    let executor = DelegationExecutor {
        admission: Some(crate::turn::admit_delegation(
            state.clone(),
            work.clone(),
            held_to,
            cause.clone(),
        )),
        execution_isolation: Some(crate::turn::turn_isolation(&dispatcher_build.isolation)),
        storage: state.storage.clone(),
        provider,
        hook_registry: state.hook_registry.clone(),
        leak_detector: None,
        approval_registrar: Some(crate::turn::build_approval_registrar(
            state.approval_channels.clone(),
        )),
        request_judge: Some(dispatcher_build.access.clone()),
        delegation_handler: Some(Arc::new(
            crate::turn::GatewayDelegationHandler::new(state.clone(), dispatcher_build.access)
                .with_stop(cause.clone()),
        )),
        router: router.clone(),
        active_delegations: swage_agent::active_delegations(),
        context_assembler: crate::turn::delegated_context_assembler(
            state.clone(),
            topic.clone(),
            target_resolved.clone(),
            delegate_msg.recipient_agent_id.clone(),
            tool_root,
            child_events.clone(),
            dispatcher_build
                .rule_sources
                .record(&dispatcher_build.dispatcher),
            composition,
            dispatcher_build.dispatcher.offered(),
            dispatcher_build.delegated_tools,
            output_limit,
            work,
            handed_on,
        ),
        snapshot_recorder: Some(crate::turn::delegation_snapshot_recorder_for_state(
            state.clone(),
            crate::turn::LiveTurn::new(child_events, state.storage.clone(), &selection.model_id),
        )),
        interruption: Some(Arc::clone(&state.turn_interruption)),
        stopped: Some(stopped.clone()),
        // The sender is told by the completion delivered below.
        result_written: None,
        concurrency_slot: None,
        request_inputs: vec![helper_results],
        pending_helpers: Some(pending_helpers),
        session_preset,
        limits_handed_on: limits.stored(),
    };

    let cancel = tokio_util::sync::CancellationToken::new();
    let withdrawal = cancel.child_token();
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let execution = swage_provider::withdrawal::within(
        withdrawal.clone(),
        executor.execute_delegation(
            &delegate_msg,
            sender_turn_id,
            None,
            topic_id,
            Arc::new(target_agent_config),
            target_context_transfer_config,
            None,
            session_metadata,
            swage_storage::SessionRuntime {
                dispatch_bounds: bounds,
                delegated_selection: Some(selection),
            },
            cancel.clone(),
            Some(started_tx),
            None,
            None,
            effort,
        ),
    );
    let result = crate::turn::track_delegated_session(
        &state,
        cancel,
        withdrawal,
        stopped,
        cause,
        child_events_rx,
        started_rx,
        None,
        None,
        Box::pin(execution),
    )
    .await;

    crate::turn::shutdown_sandbox_guard(
        &dispatcher_build.sandbox_guard,
        "failed to shut down external delegated sandbox",
    )
    .await;

    let result_msg = result.map_err(|error| ApiError::internal(error.to_string()))?;
    deliver_external_delegate_completion(
        state.storage.clone(),
        &router,
        delegate_msg.id,
        &result_msg,
    )
    .await?;

    Ok(())
}

/// The session the sender turn belongs to; none when the request named no
/// sender turn or the turn's session is gone.
async fn sender_turn_session(
    state: &AppState,
    sender_turn_id: Option<Uuid>,
) -> Result<Option<swage_storage::model::Session>, ApiError> {
    let Some(turn_id) = sender_turn_id else {
        return Ok(None);
    };
    let Some(turn) = state
        .storage
        .get_turn(turn_id)
        .await
        .map_err(|error| ApiError::internal(error.to_string()))?
    else {
        return Ok(None);
    };
    let Some(thread) = swage_storage::store::ThreadStore::get(&*state.storage, turn.thread_id)
        .await
        .map_err(|error| ApiError::internal(error.to_string()))?
    else {
        return Ok(None);
    };
    state
        .storage
        .get_session(thread.session_id)
        .await
        .map_err(|error| ApiError::internal(error.to_string()))
}

fn external_delegate_audit_owner(
    sender_session_id: Option<Uuid>,
    sender_turn_id: Option<Uuid>,
    message_id: Uuid,
) -> crate::turn::BuildAuditOwner {
    match sender_turn_id {
        Some(turn_id) => crate::turn::BuildAuditOwner::turn(sender_session_id, turn_id),
        None => crate::turn::BuildAuditOwner {
            session_id: None,
            subject: crate::turn::BuildAuditSubject::AgentMessage(message_id),
        },
    }
}

async fn deliver_external_delegate_completion(
    storage: Arc<dyn swage_storage::store::Storage>,
    router: &swage_agent::MessageRouter,
    delegate_message_id: Uuid,
    result_msg: &swage_storage::model::AgentMessage,
) -> Result<(), ApiError> {
    // Deliver the result before completing the delegate. If result delivery
    // fails, the spawned caller still has a pending delegate it can fail with a
    // machine-readable status.
    router
        .deliver_message(result_msg)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;

    let current_delegate = storage
        .get_agent_message(delegate_message_id)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
        .ok_or_else(|| ApiError::not_found("message", delegate_message_id))?;

    if current_delegate.status == swage_core::MessageStatus::Pending {
        router
            .deliver_message(&current_delegate)
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?;
    }

    Ok(())
}

/// `GET /api/messages/:id` — query message delivery status.
pub async fn get_message_status(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Json<MessageResponse>, ApiError> {
    let msg = state
        .storage
        .get_agent_message(id)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
        .ok_or_else(|| ApiError::not_found("message", id))?;

    Ok(Json(MessageResponse {
        id: msg.id,
        status: msg.status.to_string(),
    }))
}

#[cfg(test)]
mod tests;
