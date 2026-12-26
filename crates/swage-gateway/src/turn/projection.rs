//! The turn's projection loop: every `AgentEvent` the agent emits, mapped
//! to the client's `ServerEvent` and to the turn's durable record.
//!
//! The loop is the turn's audit seam. Each arm either forwards to the
//! session's socket (gated by the connection's subscription where the event
//! is observability rather than conversation), writes a record, or both;
//! the persistence sites carry their durability class from
//! record_durability.rs — reconstructive snapshots name their loss and
//! escalate only when the loss itself cannot be recorded, the constitutive
//! structured-output write escalates outright, and the derivable activity
//! stamp is accepted with a warning. The escalation is not acted on here:
//! it is returned to the coordinator, which fails the turn loudly once the
//! agent has settled.

use super::{
    AgentEvent, AppState, Arc, Mutex, ProviderSnapshotCapturePath, ServerEvent, SubscriptionState,
    Uuid, WorkflowProviderRoundOutcome, WorkflowTurnObserver, apply_provider_snapshot_event, mpsc,
    open_provider_round_record, record_durability, settle_provider_round_record,
};
use crate::lifecycle::ActivityTracker;
use swage_config::PricingConfig;
use swage_protocol::client::context::AssemblyReport;

/// What the coordinator resolved before the agent started, borrowed by the
/// loop for the turn's life.
pub(super) struct TurnProjection<'a> {
    pub(super) session_id: Uuid,
    pub(super) workflow_run_id: Option<Uuid>,
    /// The turn row the coordinator prepared; the parent of any delegation
    /// until `TurnStarted` names the agent's own id.
    pub(super) prepared_turn_id: Uuid,
    /// The context snapshot as assembled, extended by the provider-visible
    /// capture as rounds go out and come back.
    pub(super) report_json: &'a mut serde_json::Value,
    pub(super) assembly_report: &'a AssemblyReport,
    pub(super) ws_tx: &'a mpsc::UnboundedSender<ServerEvent>,
    pub(super) subscription: &'a Arc<Mutex<SubscriptionState>>,
    pub(super) activity_tracker: &'a ActivityTracker,
    pub(super) pricing_config: &'a PricingConfig,
    pub(super) model_name: &'a str,
    pub(super) initial_model: Option<&'a str>,
    /// How the turn's failure is worded for the person and its record.
    pub(super) failure_wording: &'a TurnFailureWording,
    pub(super) workflow_observer: Option<&'a WorkflowTurnObserver>,
}

/// How a turn's failure is worded where the person reads it and where the
/// turn's record keeps it: one wording, so the explanation the runtime
/// records before it marks the turn failed is the one the view shows.
#[derive(Clone)]
pub(crate) struct TurnFailureWording {
    /// The model serving the turn, named in a provider failure.
    model_name: String,
    /// The configured provider and endpoint serving the turn, named in a
    /// provider failure.
    provider_route: Option<String>,
}

impl TurnFailureWording {
    pub(crate) fn new(model_name: &str, provider_route: Option<&str>) -> Self {
        Self {
            model_name: model_name.to_owned(),
            provider_route: provider_route.map(str::to_owned),
        }
    }

    /// A runtime's error: a provider failure names the model and the route
    /// it went by.
    fn error(&self, message: String, provider_failure: bool) -> String {
        let model_name = &self.model_name;
        if !provider_failure || model_name.is_empty() {
            return message;
        }
        match &self.provider_route {
            Some(route) => format!("Model {model_name}: {route}: {message}"),
            None => format!("Model {model_name}: {message}"),
        }
    }
}

impl swage_agent::FailureExplanation for TurnFailureWording {
    fn explain(&self, failure: &AgentEvent) -> Option<String> {
        match failure {
            AgentEvent::Error {
                message,
                provider_failure,
            } => Some(self.error(message.clone(), *provider_failure)),
            AgentEvent::OutputSchemaFailed {
                attempts, errors, ..
            } => Some(swage_agent::failure_explanation::describe_schema_failure(
                *attempts, errors,
            )),
            _ => None,
        }
    }
}

/// Price a completed turn from its recorded provider attempts, each at the
/// model that actually served that attempt, or from the turn's aggregate
/// counts when the adapter did not record individual requests.
pub(super) fn compute_turn_cost(
    report_json: &serde_json::Value,
    pricing_config: &PricingConfig,
    fallback_model: Option<&str>,
    input_tokens: Option<u32>,
    output_tokens: Option<u32>,
    cached_input: swage_protocol::client::runtime_settings::CachedInput,
) -> Option<i64> {
    use serde::Deserialize;
    use swage_protocol::client::context::ProviderAttemptOutcome;

    // Read just the billing fields. An attempt also contains a copy of
    // the entire request, which can be much larger than the reply.
    let mut total = None;
    if let Some(records) = report_json.get("provider_attempts") {
        for record in records.as_array()? {
            if ProviderAttemptOutcome::deserialize(record.get("outcome")?).ok()?
                == ProviderAttemptOutcome::NotSent
            {
                continue;
            }
            // A partial sum would present an unreported attempt as free.
            let usage = swage_core::TokenUsage::deserialize(record.get("usage")?).ok()?;
            let cost = pricing_config.compute_cost_with_cache(
                record.get("model_id")?.as_str()?,
                usage.input_tokens?,
                usage.output_tokens?,
                swage_protocol::client::runtime_settings::CachedInput {
                    read: usage.cache_read_input_tokens.unwrap_or(0),
                    written: usage.cache_write_input_tokens.unwrap_or(0),
                    written_for_longer: usage.cache_write_long_input_tokens.unwrap_or(0),
                },
            )?;
            total = Some(cost.checked_add(total.unwrap_or(0))?);
        }
    }
    if total.is_some() {
        return total;
    }
    input_tokens.zip(output_tokens).and_then(|(input, output)| {
        pricing_config.compute_cost_with_cache(fallback_model?, input, output, cached_input)
    })
}

/// What the loop learned that the coordinator acts on after the agent
/// settles.
pub(super) struct ProjectedTurn {
    /// The turn id `TurnStarted` carried; `None` when the agent never got
    /// that far.
    pub(super) turn_id: Option<Uuid>,
    /// Set when the durability contract's escalation fired: a constitutive
    /// record was lost, or a reconstructive loss could not even be recorded
    /// as a degradation (record_durability.rs). The coordinator fails the
    /// turn loudly rather than leave it looking auditable.
    pub(super) record_integrity_lost: Option<String>,
}

pub(super) fn append_compaction_record(
    report: &mut serde_json::Value,
    record: &swage_protocol::client::context::CompactionRecord,
) {
    if let Some(records) = report
        .get_mut("compaction_applied")
        .and_then(serde_json::Value::as_array_mut)
    {
        records.push(
            serde_json::to_value(record)
                .unwrap_or_else(|error| serde_json::json!({ "error": error.to_string() })),
        );
    }
}

/// Join the runtime while projecting its events. Once it ends, close
/// admission to the channel and project everything it already sent, even
/// when another sender outlives the runtime.
pub(super) async fn project_agent_events<T>(
    state: &AppState,
    projection: TurnProjection<'_>,
    mut event_rx: mpsc::UnboundedReceiver<AgentEvent>,
    mut runtime: tokio::task::JoinHandle<T>,
) -> (ProjectedTurn, Result<T, tokio::task::JoinError>) {
    let TurnProjection {
        session_id,
        workflow_run_id,
        prepared_turn_id,
        report_json,
        assembly_report,
        ws_tx,
        subscription,
        activity_tracker,
        pricing_config,
        model_name,
        initial_model,
        failure_wording,
        workflow_observer,
    } = projection;
    let mut turn_id: Option<Uuid> = None;
    let mut record_integrity_lost: Option<String> = None;
    // Reasoning updates mutate `report_json` in memory and wait for the next
    // snapshot write or round/turn boundary so streaming reasoning chunks never
    // trigger a full context-snapshot write per delta.
    let mut pending_snapshot_flush: Option<(Uuid, &'static str)> = None;

    let notify_workflow = || {
        if let Some(run_id) = workflow_run_id {
            let _ = state
                .broadcast
                .send(ServerEvent::WorkflowRunUpdated { run_id });
        }
    };

    let mut joined = None;
    let mut arguments_by_call = std::collections::HashMap::new();
    let mut preview_bytes_left = crate::state::DEFAULT_MAX_REPLAY_TOOL_BYTES;
    loop {
        let event = tokio::select! {
            biased;
            result = &mut runtime, if joined.is_none() => {
                joined = Some(result);
                event_rx.close();
                continue;
            }
            event = event_rx.recv() => match event {
                Some(event) => event,
                None => break,
            }
        };
        // A discarded attempt must never leave a call showing as in progress.
        if !arguments_by_call.is_empty()
            && (matches!(
                &event,
                AgentEvent::ProviderRoundSettled { .. } | AgentEvent::ProviderRetryStarted { .. }
            ) || matches!(&event, AgentEvent::ProviderAttempt { record, .. } if record.ended_at_ms.is_some()))
        {
            let _ = ws_tx.send(ServerEvent::ToolPreparationEnded);
            arguments_by_call.clear();
            preview_bytes_left = crate::state::DEFAULT_MAX_REPLAY_TOOL_BYTES;
        }
        match event {
            AgentEvent::ToolPreparing {
                index,
                name,
                arguments,
            } => {
                activity_tracker.record_activity();
                if let Some(tool) = name {
                    let progress = ServerEvent::ToolPreparing { index, tool };
                    if subscription.lock().await.should_deliver(&progress) {
                        arguments_by_call
                            .insert(index, swage_core::secret_masking::StreamMasking::default());
                        let _ = ws_tx.send(progress);
                    }
                }
                // Interleaved calls each hold their own possible secret suffix.
                // Drop any tail at settlement. The complete, structured arguments
                // travel with the execution event only if the tool actually runs.
                if preview_bytes_left > 0
                    && !arguments.is_empty()
                    && let Some(mask) = arguments_by_call.get_mut(&index)
                {
                    let values = state.storage.registered_secret_values().current();
                    let content = mask.push(&arguments, &values);
                    let content = if content.len() > preview_bytes_left {
                        preview_bytes_left = 0;
                        "… [Preview truncated]".to_owned()
                    } else {
                        preview_bytes_left -= content.len();
                        content
                    };
                    if !content.is_empty() {
                        let _ = ws_tx.send(ServerEvent::ToolArguments {
                            index,
                            content,
                            replace: false,
                        });
                    }
                }
            }
            AgentEvent::TurnStarted {
                turn_id: started_id,
            } => {
                // A first turn's model becomes the conversation's in the
                // same write as the snapshot that records why it was chosen:
                // a write that fails leaves neither, and the next turn pins.
                let report = report_json.to_string();
                let stored = match initial_model.filter(|_| turn_id.is_none()) {
                    Some(model) => state
                        .storage
                        .store_snapshot_pinning_model(
                            started_id,
                            &report,
                            session_id,
                            model.to_owned(),
                        )
                        .await
                        .map(|pinned| {
                            if pinned {
                                crate::service::announce_session_updated(
                                    &state.broadcast,
                                    session_id,
                                );
                            }
                        }),
                    None => state.storage.store_snapshot(started_id, &report).await,
                };
                turn_id = Some(started_id);
                // Record the turn_id in the tracing span now that the agent
                // has created the Turn record.
                tracing::Span::current().record("turn_id", started_id.to_string());
                tracing::debug!("processing turn (agent-delegated)");

                if let Err(e) = stored {
                    // Reconstructive record (record_durability.rs): the loss
                    // itself is recorded; only a double failure escalates.
                    tracing::warn!(error = %e, "failed to persist context snapshot");
                    if let Err(audit_error) = record_durability::record_reconstruction_gap(
                        state.storage.as_ref(),
                        Some(session_id),
                        started_id,
                        "context_snapshot",
                        &e,
                    )
                    .await
                    {
                        record_integrity_lost.get_or_insert(format!(
                            "context snapshot lost and the loss could not be recorded: {audit_error}"
                        ));
                    }
                }

                if !assembly_report.loaded_skills.is_empty() {
                    let event = ServerEvent::SkillsLoaded {
                        turn_id: started_id,
                        names: assembly_report.loaded_skills.clone(),
                    };
                    if subscription.lock().await.should_deliver(&event) {
                        let _ = ws_tx.send(event);
                    }
                }
                // Deliver the ContextAssembled event (subscription-gated).
                let assembled_event = ServerEvent::ContextAssembled {
                    turn_id: started_id,
                    report: assembly_report.clone(),
                };
                if subscription.lock().await.should_deliver(&assembled_event) {
                    let _ = ws_tx.send(assembled_event);
                }
            }
            AgentEvent::CompactionApplied {
                turn_id: snapshot_turn_id,
                record,
            } => {
                append_compaction_record(report_json, &record);
                pending_snapshot_flush = None;
                if let Err(error) = state
                    .storage
                    .store_snapshot(snapshot_turn_id, &report_json.to_string())
                    .await
                {
                    // Reconstructive record (record_durability.rs).
                    tracing::warn!(%error, "failed to persist compaction record");
                    if let Err(audit_error) = record_durability::record_reconstruction_gap(
                        state.storage.as_ref(),
                        Some(session_id),
                        snapshot_turn_id,
                        "compaction_snapshot",
                        &error,
                    )
                    .await
                    {
                        record_integrity_lost.get_or_insert(format!(
                            "compaction snapshot lost and the loss could not be recorded: {audit_error}"
                        ));
                    }
                }
            }
            AgentEvent::Reasoning { content } => {
                activity_tracker.record_activity();
                let _ = ws_tx.send(ServerEvent::Reasoning { content });
            }
            AgentEvent::Token { content } => {
                activity_tracker.record_activity();
                let _ = ws_tx.send(ServerEvent::Token { content });
            }
            AgentEvent::ProviderRequestPrepared {
                turn_id: snapshot_turn_id,
                round,
                request,
            } => {
                open_provider_round_record(
                    state,
                    session_id,
                    snapshot_turn_id,
                    round,
                    &mut record_integrity_lost,
                )
                .await;
                notify_workflow();
                apply_provider_snapshot_event(
                    state,
                    report_json,
                    AgentEvent::ProviderRequestPrepared {
                        turn_id: snapshot_turn_id,
                        round,
                        request,
                    },
                    ProviderSnapshotCapturePath::Ordinary,
                )
                .await;
                pending_snapshot_flush = None;
                if let Err(e) = state
                    .storage
                    .store_snapshot(snapshot_turn_id, &report_json.to_string())
                    .await
                {
                    // Reconstructive record (record_durability.rs).
                    tracing::warn!(
                        error = %e,
                        "failed to persist provider-visible context snapshot"
                    );
                    if let Err(audit_error) = record_durability::record_reconstruction_gap(
                        state.storage.as_ref(),
                        Some(session_id),
                        snapshot_turn_id,
                        "provider_visible_snapshot",
                        &e,
                    )
                    .await
                    {
                        record_integrity_lost.get_or_insert(format!(
                            "provider-visible snapshot lost and the loss could not be recorded: {audit_error}"
                        ));
                    }
                }
            }
            AgentEvent::ProviderRoundSettled {
                turn_id: round_turn_id,
                round,
                outcome,
            } => {
                flush_pending_snapshot(
                    state,
                    session_id,
                    report_json,
                    &mut pending_snapshot_flush,
                    &mut record_integrity_lost,
                )
                .await;
                let outcome = match outcome {
                    swage_agent::ProviderRoundOutcome::Responded { tool_calls } => {
                        WorkflowProviderRoundOutcome::Responded { tool_calls }
                    }
                    swage_agent::ProviderRoundOutcome::Failed { message } => {
                        WorkflowProviderRoundOutcome::Failed { message }
                    }
                    swage_agent::ProviderRoundOutcome::Interrupted => {
                        WorkflowProviderRoundOutcome::Interrupted
                    }
                };
                settle_provider_round_record(
                    state,
                    session_id,
                    round_turn_id,
                    round,
                    outcome,
                    &mut record_integrity_lost,
                )
                .await;
                notify_workflow();
            }
            event @ AgentEvent::ProviderReasoningCaptured { .. } => {
                let AgentEvent::ProviderReasoningCaptured {
                    turn_id: snapshot_turn_id,
                    ..
                } = &event
                else {
                    unreachable!();
                };
                let snapshot_turn_id = *snapshot_turn_id;
                apply_provider_snapshot_event(
                    state,
                    report_json,
                    event,
                    ProviderSnapshotCapturePath::Ordinary,
                )
                .await;
                pending_snapshot_flush = Some((snapshot_turn_id, "provider_reasoning_snapshot"));
            }
            event @ (AgentEvent::ProviderResponseCaptured { .. }
            | AgentEvent::ProviderAttempt { .. }
            | AgentEvent::RuntimeModelServed { .. }) => {
                let (snapshot_turn_id, record_kind) = match &event {
                    AgentEvent::ProviderResponseCaptured { turn_id, .. } => {
                        (*turn_id, "provider_response_witness")
                    }
                    AgentEvent::ProviderAttempt { turn_id, .. } => {
                        (*turn_id, "provider_attempt_snapshot")
                    }
                    AgentEvent::RuntimeModelServed { turn_id, .. } => {
                        (*turn_id, "runtime_serving_model")
                    }
                    _ => unreachable!(),
                };
                apply_provider_snapshot_event(
                    state,
                    report_json,
                    event,
                    ProviderSnapshotCapturePath::Ordinary,
                )
                .await;
                pending_snapshot_flush = None;
                if let Err(error) = state
                    .storage
                    .store_snapshot(snapshot_turn_id, &report_json.to_string())
                    .await
                {
                    tracing::warn!(%error, "failed to persist provider context snapshot");
                    if let Err(audit_error) = record_durability::record_reconstruction_gap(
                        state.storage.as_ref(),
                        Some(session_id),
                        snapshot_turn_id,
                        record_kind,
                        &error,
                    )
                    .await
                    {
                        record_integrity_lost.get_or_insert(format!(
                            "provider snapshot lost and the loss could not be recorded: {audit_error}"
                        ));
                    }
                }
            }
            AgentEvent::ToolStart {
                call_id,
                tool_name,
                arguments,
                display_summary,
            } => {
                activity_tracker.record_activity();
                let tool_start = ServerEvent::ToolStart {
                    call_id,
                    tool: tool_name,
                    arguments,
                    parent_call_id: None,
                    summary: display_summary,
                };
                if subscription.lock().await.should_deliver(&tool_start) {
                    let _ = ws_tx.send(tool_start);
                }
            }
            AgentEvent::ToolEnd {
                admitted_as,
                execution,
                call_id,
                tool_name,
                result,
                status,
                duration_ms,
            } => {
                let tool_end = ServerEvent::ToolEnd {
                    admitted_as,
                    execution,
                    call_id,
                    tool: tool_name,
                    result,
                    status,
                    duration_ms: duration_ms.unwrap_or(0),
                    truncated: false,
                    total_bytes: None,
                    parent_call_id: None,
                };
                if subscription.lock().await.should_deliver(&tool_end) {
                    let _ = ws_tx.send(tool_end);
                }
            }
            AgentEvent::OutputSchemaRetry {
                turn_id,
                attempt,
                max_retries,
                errors,
            } => {
                let _ = ws_tx.send(ServerEvent::OutputSchemaRetry {
                    turn_id,
                    attempt,
                    max_retries,
                    errors,
                });
            }
            AgentEvent::ProviderRetryStarted {
                turn_id,
                attempt,
                max_retries,
                provider: _,
                wait_ms,
            } => {
                // The client displays this field as the requested model. A retry
                // decorator's identity can still name the provider's default.
                let retry_event = ServerEvent::ProviderRetryStarted {
                    turn_id,
                    attempt,
                    max_retries,
                    provider: model_name.to_owned(),
                    wait_ms,
                };
                if subscription.lock().await.should_deliver(&retry_event) {
                    let _ = ws_tx.send(retry_event);
                }
            }
            AgentEvent::ProviderRetrySettled {
                turn_id,
                attempt,
                max_retries,
                provider: _,
                success,
            } => {
                let retry_event = ServerEvent::ProviderRetrySettled {
                    turn_id,
                    attempt,
                    max_retries,
                    provider: model_name.to_owned(),
                    success,
                };
                if subscription.lock().await.should_deliver(&retry_event) {
                    let _ = ws_tx.send(retry_event);
                }
            }
            AgentEvent::OutputSchemaFailed {
                turn_id,
                attempts,
                errors,
            } => {
                flush_pending_snapshot(
                    state,
                    session_id,
                    report_json,
                    &mut pending_snapshot_flush,
                    &mut record_integrity_lost,
                )
                .await;
                let message =
                    swage_agent::failure_explanation::describe_schema_failure(attempts, &errors);
                if confirm_runtime_failure(state, session_id, turn_id, &message).await {
                    let _ = ws_tx.send(ServerEvent::OutputSchemaFailed {
                        failure_message: message,
                        turn_id,
                        attempts,
                        errors,
                    });
                }
            }
            AgentEvent::TurnCompleted {
                turn_id,
                incomplete_reason,
                incomplete_account,
                input_tokens,
                output_tokens,
                cached_input,
                structured_output,
                ..
            } => {
                flush_pending_snapshot(
                    state,
                    session_id,
                    report_json,
                    &mut pending_snapshot_flush,
                    &mut record_integrity_lost,
                )
                .await;
                // Price each recorded attempt at the model that served it
                // (covering failover, wrapper rewrites and response-named
                // models), falling back to the turn's aggregate counts when
                // there is no record of individual requests.
                let cost_microcents = compute_turn_cost(
                    report_json,
                    pricing_config,
                    Some(model_name),
                    input_tokens,
                    output_tokens,
                    cached_input,
                );
                if let Some(cost) = cost_microcents
                    && let Err(error) = state.storage.update_cost(turn_id, cost).await
                {
                    tracing::warn!(%session_id, %turn_id, %error, "failed to persist turn cost");
                }
                let input_unavailable_reason = input_tokens
                    .is_none()
                    .then_some("provider reported no input count");
                let output_unavailable_reason = output_tokens
                    .is_none()
                    .then_some("provider reported no output count");
                let cost_unavailable_reason = cost_microcents.is_none().then_some(
                    if input_tokens.is_none() || output_tokens.is_none() {
                        "provider reported no cost and token usage is incomplete"
                    } else {
                        "provider reported no cost and model pricing is unavailable"
                    },
                );

                tracing::info!(
                    input_tokens,
                    output_tokens,
                    input_unavailable_reason,
                    output_unavailable_reason,
                    cost_microcents = ?cost_microcents,
                    cost_unavailable_reason,
                    %session_id,
                    %turn_id,
                    "turn_complete",
                );

                // Update session activity timestamp. Derivable record
                // (record_durability.rs): activity is reconstructable from
                // turn and message timestamps, so losing this write is
                // accepted with a warning.
                // A stalled timestamp must not keep a completed turn in
                // the replay buffer or prevent the next message running.
                match tokio::time::timeout(
                    std::time::Duration::from_secs(1),
                    state.storage.update_activity(session_id),
                )
                .await
                {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => {
                        tracing::warn!(%session_id, %turn_id, %error, "failed to update session activity")
                    }
                    Err(_) => {
                        tracing::warn!(%session_id, %turn_id, "session activity write timed out")
                    }
                }

                // Populate usage fields only for context-subscribed connections.
                let (ws_input, ws_output, ws_cost) = if subscription
                    .lock()
                    .await
                    .is_subscribed(crate::subscription::ObservabilityChannel::Context)
                {
                    (input_tokens, output_tokens, cost_microcents)
                } else {
                    (None, None, None)
                };

                let _ = ws_tx.send(ServerEvent::TurnComplete {
                    incomplete_reason,
                    turn_id,
                    input_tokens: ws_input,
                    output_tokens: ws_output,
                    cost_microcents: ws_cost,
                    structured_output: structured_output.clone(),
                });
                // The account follows the reply on the turn's own channel, so
                // an open view places it below the reply, as a reload does.
                if let Some(account) = incomplete_account {
                    match crate::service::message_view(
                        *account,
                        Some(swage_protocol::client::conversation::TurnState::Incomplete),
                        Vec::new(),
                    ) {
                        Ok(message) => {
                            let _ = ws_tx.send(ServerEvent::MessageAppended {
                                session_id,
                                message,
                            });
                            crate::service::announce_session_updated(&state.broadcast, session_id);
                        }
                        Err(error) => {
                            record_integrity_lost.get_or_insert(error.to_string());
                        }
                    }
                }
            }
            AgentEvent::ProviderRefused { .. } => {
                flush_pending_snapshot(
                    state,
                    session_id,
                    report_json,
                    &mut pending_snapshot_flush,
                    &mut record_integrity_lost,
                )
                .await;
                let _ = ws_tx.send(ServerEvent::Error {
                    code: "provider_refused".to_owned(),
                    message:
                        "The model refused this request. You can amend your request or retry it."
                            .to_owned(),
                });
            }
            AgentEvent::Error {
                message,
                provider_failure,
            } => {
                flush_pending_snapshot(
                    state,
                    session_id,
                    report_json,
                    &mut pending_snapshot_flush,
                    &mut record_integrity_lost,
                )
                .await;
                let message = failure_wording.error(message, provider_failure);
                if provider_failure && let Some(observer) = workflow_observer {
                    observer
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .provider_failure = Some(message.clone());
                }
                if confirm_runtime_failure(
                    state,
                    session_id,
                    turn_id.unwrap_or(prepared_turn_id),
                    &message,
                )
                .await
                {
                    let _ = ws_tx.send(ServerEvent::Error {
                        code: "agent_error".to_string(),
                        message,
                    });
                }
            }
            AgentEvent::RecordIntegrityLost { reason, .. } => {
                // Constitutive record (record_durability.rs): the coordinator
                // performs the Failed transition after the agent settles.
                record_integrity_lost.get_or_insert(reason);
            }
            // Approval lifecycle events — route to the session-scoped ws_tx
            // so only the client connected to this agent sees the event.
            AgentEvent::DelegationStarted {
                target_agent_id,
                task: _,
            } => {
                // Tool-as-delegation started — emit as a delegation event.
                // We use turn_id for parent_turn_id; child_turn_id is unknown
                // at this point (the child turn hasn't been created yet).
                let _ = ws_tx.send(ServerEvent::DelegationStarted {
                    parent_turn_id: turn_id.unwrap_or(prepared_turn_id),
                    child_turn_id: None,
                    target_agent_id,
                });
            }
            AgentEvent::DelegationCompleted {
                incomplete_reason,
                target_agent_id,
                success,
            } => {
                let _ = ws_tx.send(ServerEvent::DelegationCompleted {
                    incomplete_reason,
                    parent_turn_id: turn_id.unwrap_or(prepared_turn_id),
                    child_turn_id: None,
                    target_agent_id,
                    success,
                });
            }
            event @ (AgentEvent::ApprovalRequired { .. }
            | AgentEvent::ApprovalConfirmed { .. }
            | AgentEvent::ApprovalExpired { .. }) => {
                route_approval_agent_event(event, ws_tx);
                // A request waiting on the person, or its answer, changes what
                // views of running work show for the session.
                crate::service::announce_session_updated(&state.broadcast, session_id);
            }
        }
    }
    flush_pending_snapshot(
        state,
        session_id,
        report_json,
        &mut pending_snapshot_flush,
        &mut record_integrity_lost,
    )
    .await;
    // The channel can close before the runtime returns or panics.
    let result = match joined {
        Some(result) => result,
        None => runtime.await,
    };
    (
        ProjectedTurn {
            turn_id,
            record_integrity_lost,
        },
        result,
    )
}

async fn flush_pending_snapshot(
    state: &AppState,
    session_id: Uuid,
    report_json: &serde_json::Value,
    pending: &mut Option<(Uuid, &'static str)>,
    record_integrity_lost: &mut Option<String>,
) {
    let Some((snapshot_turn_id, record_kind)) = pending.take() else {
        return;
    };
    if let Err(error) = state
        .storage
        .store_snapshot(snapshot_turn_id, &report_json.to_string())
        .await
    {
        tracing::warn!(%error, "failed to persist provider context snapshot");
        if let Err(audit_error) = record_durability::record_reconstruction_gap(
            state.storage.as_ref(),
            Some(session_id),
            snapshot_turn_id,
            record_kind,
            &error,
        )
        .await
        {
            record_integrity_lost.get_or_insert(format!(
                "provider snapshot lost and the loss could not be recorded: {audit_error}"
            ));
        }
    }
}

/// Forward an approval lifecycle `AgentEvent` to the WebSocket sender for
/// this session.
///
/// Approval events are session-scoped: they go only to the client connected
/// to the agent that raised the gate. Calling `state.broadcast.send` instead
/// would deliver to every connected client — this function deliberately uses
/// the per-turn `ws_tx` channel to preserve that isolation.
///
/// Returns `true` when the event was an approval variant and was forwarded;
/// `false` for all other event types.
pub(crate) fn route_approval_agent_event(
    event: AgentEvent,
    ws_tx: &tokio::sync::mpsc::UnboundedSender<ServerEvent>,
) -> bool {
    match event {
        AgentEvent::ApprovalRequired {
            approval_id,
            turn_id,
            agent_id,
            subject,
            offered,
            tool_name,
            tool_arguments,
            hook_name: _, // hook identity is internal — the approval UI doesn't need it
            prompt,
            context,
            timeout_at,
            timeout_policy,
        } => {
            let _ = ws_tx.send(ServerEvent::ApprovalRequired {
                approval_id,
                owner: swage_protocol::client::question::QuestionOwner::Turn(turn_id),
                agent_id,
                subject,
                offered,
                tool_name,
                tool_arguments,
                prompt,
                context,
                timeout_at,
                timeout_policy: timeout_policy.to_string(),
            });
            true
        }
        AgentEvent::ApprovalConfirmed {
            approval_id,
            decision,
            reason,
        } => {
            let _ = ws_tx.send(ServerEvent::ApprovalConfirmed {
                approval_id,
                decision: decision.to_string(),
                reason,
            });
            true
        }
        AgentEvent::ApprovalExpired {
            approval_id,
            timeout_policy,
        } => {
            let _ = ws_tx.send(ServerEvent::ApprovalExpired {
                approval_id,
                timeout_policy: timeout_policy.to_string(),
            });
            true
        }
        _ => false,
    }
}

/// A runtime can emit its last error after a failed terminal write. Keep
/// the explanation for hand-off and emit only once the record has ended.
async fn confirm_runtime_failure(
    state: &AppState,
    session_id: Uuid,
    turn_id: Uuid,
    message: &str,
) -> bool {
    use swage_storage::TurnState;
    if let Ok(Some(turn)) = state.storage.get_turn(turn_id).await
        && turn.state.is_terminal()
    {
        return matches!(
            turn.state,
            TurnState::Failed | TurnState::Refused | TurnState::Interrupted
        );
    }
    match super::turn_release::record_failed_state(state, session_id, turn_id, message).await {
        Ok(TurnState::Failed | TurnState::Refused | TurnState::Interrupted) => true,
        Ok(_) => false,
        Err(error) => {
            tracing::warn!(%turn_id, %error, "runtime failure awaits durable settlement");
            false
        }
    }
}

/// Keep the explanation a failed turn showed the person, so the
/// conversation shows it after a reload as it did live.
///
/// Reconstructive record (record_durability.rs): the turn's Failed state is
/// the constitutive fact; the explanation enriches it. Its loss is named in
/// the trail; `Some(reason)` means even that could not be recorded, and the
/// caller escalates.
pub(super) async fn record_failure_explanation(
    state: &AppState,
    session_id: Uuid,
    turn_id: Uuid,
    message: &str,
) -> Option<String> {
    let error = state
        .storage
        .record_turn_failure_message(turn_id, message)
        .await
        .err()?;
    tracing::warn!(%error, %turn_id, "failed to persist failure_message");
    record_durability::record_reconstruction_gap(
        state.storage.as_ref(),
        Some(session_id),
        turn_id,
        "failure_message",
        &error,
    )
    .await
    .err()
    .map(|gap_error| {
        format!("failure explanation could not be persisted or recorded as missing: {gap_error}")
    })
}

#[cfg(test)]
mod approval_routing_tests;
#[cfg(test)]
mod completion_event_tests;
#[cfg(test)]
mod context_report_tests;
#[cfg(test)]
mod operation_outcome_tests;
#[cfg(test)]
mod tool_round_tests;
