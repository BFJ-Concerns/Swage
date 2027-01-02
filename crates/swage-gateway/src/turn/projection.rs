//! The turn's projection loop: every `AgentEvent` the agent emits, mapped
//! to the client's `ServerEvent` and to the turn's durable record.
//!
//! The loop is the turn's audit seam. What the turn is doing is shown to the
//! session's views as it happens (live_turn.rs); each arm here writes a
//! record, or tells the views what settled, or both;
//! the persistence sites carry their durability class from
//! record_durability.rs — reconstructive snapshots name their loss and
//! escalate only when the loss itself cannot be recorded, the constitutive
//! structured-output write escalates outright, and the derivable activity
//! stamp is accepted with a warning. The escalation is not acted on here:
//! it is returned to the coordinator, which fails the turn loudly once the
//! agent has settled.

use super::{
    AgentEvent, AppState, LiveTurn, ProviderSnapshotCapturePath, ServerEvent, TurnReport, Uuid,
    WorkflowProviderRoundOutcome, WorkflowTurnObserver, apply_provider_snapshot_event, mpsc,
    open_provider_round_record, record_durability, settle_provider_round_record,
};
use crate::lifecycle::ActivityTracker;
use swage_config::PricingConfig;
use swage_protocol::client::context::AssemblyReport;
use swage_protocol::client::conversation::ProviderFailure;
use swage_storage::ReportList;

/// What the coordinator resolved before the agent started, borrowed by the
/// loop for the turn's life.
pub(super) struct TurnProjection<'a> {
    pub(super) corrections: Option<std::sync::Arc<super::steering::Corrections>>,
    pub(super) session_id: Uuid,
    pub(super) workflow_run_id: Option<Uuid>,
    /// The turn row the coordinator prepared; the parent of any delegation
    /// until `TurnStarted` names the agent's own id.
    pub(super) prepared_turn_id: Uuid,
    /// The context snapshot as assembled, extended by the provider-visible
    /// capture as rounds go out and come back.
    pub(super) report: TurnReport,
    /// Held until the last of the report is stored, which a shutdown waits
    /// for. Taken before the runtime starts.
    pub(super) recording: tokio_util::task::task_tracker::TaskTrackerToken,
    pub(super) assembly_report: &'a AssemblyReport,
    pub(super) ws_tx: &'a mpsc::UnboundedSender<ServerEvent>,
    pub(super) activity_tracker: &'a ActivityTracker,
    pub(super) pricing_config: &'a PricingConfig,
    pub(super) model_name: &'a str,
    pub(super) initial_model: Option<&'a str>,
    /// How the turn's failure is worded for the person and its record.
    pub(super) failure_wording: &'a TurnFailureWording,
    pub(super) workflow_observer: Option<&'a WorkflowTurnObserver>,
}

/// How a provider failure's wording opens, before the model's name.
const PROVIDER_FAILURE_OPENING: &str = "Model ";

/// Whether a turn's recorded failure is one its model's provider gave, as
/// [`TurnFailureWording`] words it.
pub(crate) fn is_provider_failure(failure: &str) -> bool {
    failure.starts_with(PROVIDER_FAILURE_OPENING)
}

/// How a turn's failure is worded where the person reads it and where the
/// turn's record keeps it: one wording, so the explanation the runtime
/// records before it marks the turn failed is the one the view shows.
#[derive(Clone)]
pub(crate) struct TurnFailureWording {
    /// The model serving the turn, named in a provider failure.
    model_name: String,
    provider_id: Option<String>,
    /// The turn's own endpoints, including any scoped overrides.
    addresses: std::collections::HashMap<String, String>,
}

impl TurnFailureWording {
    pub(crate) fn new(model_name: &str, provider_id: Option<&str>) -> Self {
        Self {
            model_name: model_name.to_owned(),
            provider_id: provider_id.map(str::to_owned),
            addresses: Default::default(),
        }
    }

    pub(super) fn for_config(config: &swage_config::ResolvedConfig) -> Self {
        let mut wording = Self::new(config.default_model_id(), None);
        for (id, provider) in &config.providers.entries {
            if !provider.protocol.runs_installed_program() {
                let address = provider.request_base_url();
                wording.addresses.insert(
                    id.clone(),
                    swage_provider::call_wrapper::mask_address_credentials(address, address),
                );
            }
        }
        wording.provider_id = config
            .models
            .default_model()
            .map(|model| &model.provider_id)
            .filter(|id| wording.addresses.contains_key(*id))
            .cloned();
        wording
    }

    fn describe(&self, model: &str, provider_id: Option<&str>, cause: &str) -> String {
        let route = match provider_id {
            Some(id) => match self.addresses.get(id) {
                Some(address) => format!("provider '{id}' at {address}: "),
                None => format!("provider '{id}': "),
            },
            None => String::new(),
        };
        format!("{PROVIDER_FAILURE_OPENING}{model}: {route}{cause}")
    }

    pub(super) fn provider_error(&self, failure: &ProviderFailure) -> String {
        self.describe(
            &failure.model,
            failure.provider_id.as_deref(),
            &failure.cause,
        )
    }

    fn error(&self, message: String, provider_failure: bool) -> String {
        if !provider_failure || self.model_name.is_empty() {
            return message;
        }
        self.describe(&self.model_name, self.provider_id.as_deref(), &message)
    }
}

impl swage_agent::FailureExplanation for TurnFailureWording {
    fn explain(&self, failure: &AgentEvent) -> Option<String> {
        match failure {
            AgentEvent::ProviderFailure(failure) => Some(self.provider_error(failure)),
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

/// Price the reply at each attempt's serving model, then include the
/// other completions the turn asked for. An unknown charge anywhere
/// leaves the whole turn without a total.
pub(crate) async fn compute_turn_cost(
    turn_id: Uuid,
    report_json: &serde_json::Value,
    pricing_config: &PricingConfig,
    fallback_model: Option<&str>,
    input_tokens: Option<u32>,
    output_tokens: Option<u32>,
    cached_input: swage_protocol::client::runtime_settings::CachedInput,
) -> Option<i64> {
    let attempts = report_json
        .get("provider_attempts")
        .and_then(serde_json::Value::as_array)
        .filter(|attempts| !attempts.is_empty());
    let unrecorded = || {
        // Legacy aggregate counts cannot distinguish an omitted cache
        // count from zero. Only rely on the counts we can establish.
        let reported = |count| (count != 0).then_some(count);
        let usage = swage_core::TokenUsage::reported(input_tokens, output_tokens).with_cache(
            reported(cached_input.read),
            reported(cached_input.written),
            reported(cached_input.written_for_longer),
        );
        pricing_config.reported_cost(fallback_model?, &usage)
    };
    let (attempts, unrecorded) = match attempts {
        Some(attempts) => (attempts_cost(attempts, pricing_config), None),
        None => (None, unrecorded()),
    };
    crate::completion_record::turn_cost::completed(turn_id, pricing_config, attempts, unrecorded)
        .await
}

/// What the reply's recorded attempts cost together, where every one that
/// may have been sent finished and can be priced.
fn attempts_cost(attempts: &[serde_json::Value], prices: &PricingConfig) -> Option<i64> {
    use serde::Deserialize;
    use swage_protocol::client::context::ProviderAttemptOutcome;

    // Read just the billing fields. An attempt also contains a copy of
    // the entire request, which can be much larger than the reply.
    attempts.iter().try_fold(0_i64, |total, attempt| {
        match ProviderAttemptOutcome::deserialize(attempt.get("outcome")?).ok()? {
            ProviderAttemptOutcome::NotSent => return Some(total),
            ProviderAttemptOutcome::Succeeded => {}
            // One cut short can have cost more than it had reported.
            _ => return None,
        }
        // A partial sum would present an unreported attempt as free.
        let usage = swage_core::TokenUsage::deserialize(attempt.get("usage")?).ok()?;
        total.checked_add(prices.reported_cost(attempt.get("model_id")?.as_str()?, &usage)?)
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

pub(super) async fn append_compaction_record(
    state: &AppState,
    report: &mut TurnReport,
    record: swage_protocol::client::context::CompactionRecord,
) {
    let secrets = super::provider_record::known_secret_values(state)
        .await
        .ok();
    let mut records = vec![record];
    swage_storage::mask_succession(&mut records, secrets.as_deref());
    let Some(record) = records.pop() else { return };
    if record.requested_strategy == swage_context::succession::THRESHOLD_STRATEGY
        && let Some(name) = report
            .value()
            .pointer("/turn_graph/succession/summariser")
            .cloned()
    {
        let step = &mut report.base_mut()["turn_graph"]["succession"];
        if record.actual_strategy == swage_context::succession::THRESHOLD_STRATEGY {
            step["served"] = name;
        }
        if record.failure_reason.is_some() {
            step["summary_failed"] = true.into();
        }
    }
    report.push(
        ReportList::Compactions,
        serde_json::to_value(record)
            .unwrap_or_else(|error| serde_json::json!({ "error": error.to_string() })),
    );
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
    let mut announced = std::collections::HashSet::new();
    let TurnProjection {
        corrections,
        session_id,
        workflow_run_id,
        prepared_turn_id,
        mut report,
        recording: _recording,
        assembly_report,
        ws_tx,
        activity_tracker,
        pricing_config,
        model_name,
        initial_model,
        failure_wording,
        workflow_observer,
    } = projection;
    let mut turn_id: Option<Uuid> = None;
    let mut record_integrity_lost: Option<String> = None;
    // Reasoning updates change `report` in memory and wait for the next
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
    let mut waiting_on_call = false;
    let mut live = LiveTurn::new(ws_tx.clone(), state.storage.clone(), model_name);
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
        if matches!(
            &event,
            AgentEvent::ToolPreparing { .. }
                | AgentEvent::Reasoning { .. }
                | AgentEvent::Token { .. }
                | AgentEvent::ToolStart { .. }
                | AgentEvent::ToolProgress { .. }
        ) {
            activity_tracker.record_activity();
        }
        let asks_or_answers = matches!(
            &event,
            AgentEvent::ApprovalRequired { .. }
                | AgentEvent::ApprovalConfirmed { .. }
                | AgentEvent::ApprovalExpired { .. }
        );
        // The board shows the receiving turn's state. Tell the run before
        // LiveTurn consumes the wait events, even if no request follows.
        match &event {
            AgentEvent::ApprovalRequired { .. } | AgentEvent::DelegationStarted { .. } => {
                waiting_on_call = true;
                notify_workflow();
            }
            AgentEvent::ApprovalConfirmed { .. } | AgentEvent::DelegationCompleted { .. } => {
                waiting_on_call = false;
                notify_workflow();
            }
            // Expiry may be announced before the turn resumes. A question
            // left with the session or a detached helper may have no
            // separate resume event at all. Recheck when the call settles.
            AgentEvent::ApprovalExpired { .. } => notify_workflow(),
            AgentEvent::ToolEnd { .. } if waiting_on_call => {
                waiting_on_call = false;
                notify_workflow();
            }
            _ => {}
        }
        // Followers must see the original pieces through their own
        // record masker. The page may already have emitted half a JSON
        // document before it recognises a number that needs quoting.
        if let AgentEvent::Token { content } = &event {
            state.turn_followers.token(prepared_turn_id, content);
        }
        let asked = match &event {
            AgentEvent::ApprovalRequired { approval_id, .. } => Some(*approval_id),
            _ => None,
        };
        let unshown = live.show(turn_id.unwrap_or(prepared_turn_id), event);
        if let Some(question) = asked {
            crate::question::chats::tell_of(state, question);
        }
        if asks_or_answers {
            // A request waiting on the person, or its answer, changes what
            // views of running work show for the session.
            crate::service::announce_session_updated(&state.broadcast, session_id);
        }
        let Some(event) = unshown else {
            continue;
        };
        match event {
            AgentEvent::TurnStarted {
                turn_id: started_id,
            } => {
                // A first turn's model becomes the conversation's in the
                // same write as the snapshot that records why it was chosen:
                // a write that fails leaves neither, and the next turn pins.
                let text = report.value().to_string();
                let stored = match initial_model.filter(|_| turn_id.is_none()) {
                    Some(model) => state
                        .storage
                        .store_snapshot_pinning_model(
                            started_id,
                            &text,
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
                    None => state.storage.store_snapshot(started_id, &text).await,
                };
                if stored.is_ok() {
                    report.stored_whole();
                }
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
                    let _ = ws_tx.send(ServerEvent::SkillsLoaded {
                        turn_id: started_id,
                        names: assembly_report.loaded_skills.clone(),
                    });
                }
                let _ = ws_tx.send(ServerEvent::ContextAssembled {
                    turn_id: started_id,
                    report: assembly_report.clone(),
                });
            }
            AgentEvent::CompactionApplied {
                turn_id: snapshot_turn_id,
                record,
            } => {
                append_compaction_record(state, &mut report, record).await;
                pending_snapshot_flush = None;
                if let Err(error) = report.store(state.storage.as_ref(), snapshot_turn_id).await {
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
            AgentEvent::ProviderRequestPrepared {
                turn_id: snapshot_turn_id,
                round,
                at,
                request,
            } => {
                open_provider_round_record(
                    state,
                    session_id,
                    snapshot_turn_id,
                    round,
                    at,
                    &mut record_integrity_lost,
                )
                .await;
                notify_workflow();
                apply_provider_snapshot_event(
                    state,
                    &mut report,
                    AgentEvent::ProviderRequestPrepared {
                        turn_id: snapshot_turn_id,
                        round,
                        at,
                        request,
                    },
                    ProviderSnapshotCapturePath::Ordinary,
                )
                .await;
                pending_snapshot_flush = None;
                if let Err(e) = report.store(state.storage.as_ref(), snapshot_turn_id).await {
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
            AgentEvent::RequestInputsSettled => {
                super::steering::announce(
                    corrections.as_deref(),
                    session_id,
                    prepared_turn_id,
                    &mut announced,
                )
                .await;
                notify_workflow();
            }
            AgentEvent::ProviderRoundSettled {
                turn_id: round_turn_id,
                round,
                at,
                outcome,
            } => {
                flush_pending_snapshot(
                    state,
                    session_id,
                    None,
                    &mut report,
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
                    at,
                    outcome,
                    &mut record_integrity_lost,
                )
                .await;
                super::steering::announce(
                    corrections.as_deref(),
                    session_id,
                    prepared_turn_id,
                    &mut announced,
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
                    &mut report,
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
                    &mut report,
                    event,
                    ProviderSnapshotCapturePath::Ordinary,
                )
                .await;
                pending_snapshot_flush = None;
                if let Err(error) = report.store(state.storage.as_ref(), snapshot_turn_id).await {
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
            AgentEvent::OutputSchemaFailed {
                turn_id,
                attempts,
                errors,
            } => {
                flush_pending_snapshot(
                    state,
                    session_id,
                    Some(turn_id),
                    &mut report,
                    &mut pending_snapshot_flush,
                    &mut record_integrity_lost,
                )
                .await;
                let message =
                    swage_agent::failure_explanation::describe_schema_failure(attempts, &errors);
                if confirm_runtime_failure(state, session_id, turn_id, &message, None).await {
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
                    Some(turn_id),
                    &mut report,
                    &mut pending_snapshot_flush,
                    &mut record_integrity_lost,
                )
                .await;
                let cost_microcents = compute_turn_cost(
                    turn_id,
                    report.value(),
                    pricing_config,
                    Some(model_name),
                    input_tokens,
                    output_tokens,
                    cached_input,
                )
                .await;
                if let Some(cost) = cost_microcents
                    && let Err(error) = state
                        .storage
                        .update_cost(turn_id, swage_storage::TurnCost::whole(cost))
                        .await
                {
                    tracing::warn!(%session_id, %turn_id, %error, "failed to persist turn cost");
                }
                let input_unavailable_reason = input_tokens
                    .is_none()
                    .then_some("provider reported no input count");
                let output_unavailable_reason = output_tokens
                    .is_none()
                    .then_some("provider reported no output count");
                let cost_unavailable_reason = cost_microcents.is_none().then(|| {
                    if crate::completion_record::turn_cost::more_to_come(turn_id) {
                        "more can still be charged to the turn"
                    } else if input_tokens.is_none() || output_tokens.is_none() {
                        "provider reported no cost and token usage is incomplete"
                    } else {
                        "a call lacks usage or pricing needed to establish the turn cost"
                    }
                });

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

                let _ = ws_tx.send(ServerEvent::TurnComplete {
                    incomplete_reason,
                    turn_id,
                    input_tokens,
                    output_tokens,
                    cost_microcents,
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
                    turn_id,
                    &mut report,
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
            event @ (AgentEvent::Error { .. } | AgentEvent::ProviderFailure(_)) => {
                let (message, provider_failure, notice) = match event {
                    AgentEvent::Error {
                        message,
                        provider_failure,
                    } => (
                        failure_wording.error(message, provider_failure),
                        provider_failure,
                        None,
                    ),
                    AgentEvent::ProviderFailure(failure) => (
                        failure_wording.provider_error(&failure),
                        true,
                        Some(failure),
                    ),
                    _ => unreachable!(),
                };
                flush_pending_snapshot(
                    state,
                    session_id,
                    turn_id,
                    &mut report,
                    &mut pending_snapshot_flush,
                    &mut record_integrity_lost,
                )
                .await;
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
                    notice.clone(),
                )
                .await
                {
                    let code = "agent_error".to_owned();
                    let _ = ws_tx.send(match notice {
                        Some(failure) => ServerEvent::TurnFailed {
                            turn_id: turn_id.unwrap_or(prepared_turn_id),
                            provider_failure: Some(failure),
                            code,
                            message,
                        },
                        None => ServerEvent::Error { code, message },
                    });
                }
            }
            AgentEvent::RecordIntegrityLost { reason, .. } => {
                // Constitutive record (record_durability.rs): the coordinator
                // performs the Failed transition after the agent settles.
                record_integrity_lost.get_or_insert(reason);
            }
            // Shown above, and nothing of them is recorded here.
            AgentEvent::ToolPreparing { .. }
            | AgentEvent::ToolPrepared { .. }
            | AgentEvent::Reasoning { .. }
            | AgentEvent::Token { .. }
            | AgentEvent::ToolStart { .. }
            | AgentEvent::ToolProgress { .. }
            | AgentEvent::ToolEnd { .. }
            | AgentEvent::OutputSchemaRetry { .. }
            | AgentEvent::ProviderRetryStarted { .. }
            | AgentEvent::ProviderRetrySettled { .. }
            | AgentEvent::DelegationStarted { .. }
            | AgentEvent::DelegationCompleted { .. }
            | AgentEvent::ApprovalRequired { .. }
            | AgentEvent::ApprovalConfirmed { .. }
            | AgentEvent::ApprovalExpired { .. } => {}
        }
    }
    // The channel can close long before the runtime returns, and what is in
    // hand is not kept waiting for that.
    flush_pending_snapshot(
        state,
        session_id,
        None,
        &mut report,
        &mut pending_snapshot_flush,
        &mut record_integrity_lost,
    )
    .await;
    super::steering::announce(
        corrections.as_deref(),
        session_id,
        prepared_turn_id,
        &mut announced,
    )
    .await;
    // The channel can close before the runtime returns or panics.
    let result = match joined {
        Some(result) => result,
        None => runtime.await,
    };
    // Nothing writes the report after this. A value the runtime registered as
    // a secret up to its return is taken out of what is stored, and a write
    // that failed is tried a last time.
    if let Some(turn_id) = turn_id {
        report.finish(state.storage.as_ref(), turn_id).await;
    }
    (
        ProjectedTurn {
            turn_id,
            record_integrity_lost,
        },
        result,
    )
}

/// Store what of the report waits to be written. Given the turn that is
/// `ending`, the report is stored in any case, before anyone is told of the
/// ending: that tries a failed write again, and takes out of what is stored a
/// value registered as a secret since the last write. Where nothing waited, a
/// failure leaves the turn as it is: what failed earlier was noted then, and
/// the report's last write is still to come.
async fn flush_pending_snapshot(
    state: &AppState,
    session_id: Uuid,
    ending: Option<Uuid>,
    report: &mut TurnReport,
    pending: &mut Option<(Uuid, &'static str)>,
    record_integrity_lost: &mut Option<String>,
) {
    let Some((snapshot_turn_id, record_kind)) = pending.take() else {
        if let Some(turn_id) = ending
            && let Err(error) = report.store(state.storage.as_ref(), turn_id).await
        {
            tracing::warn!(%turn_id, %error, "an ending turn's context report could not be stored");
        }
        return;
    };
    if let Err(error) = report.store(state.storage.as_ref(), snapshot_turn_id).await {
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

/// A runtime can emit its last error after a failed terminal write. Keep
/// the explanation for hand-off and emit only once the record has ended.
async fn confirm_runtime_failure(
    state: &AppState,
    session_id: Uuid,
    turn_id: Uuid,
    message: &str,
    failure: Option<ProviderFailure>,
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
    match super::turn_release::record_failure(state, session_id, turn_id, message, failure).await {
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
mod completion_event_tests;
#[cfg(test)]
mod context_report_tests;
#[cfg(test)]
mod operation_outcome_tests;
#[cfg(test)]
mod tool_round_tests;
