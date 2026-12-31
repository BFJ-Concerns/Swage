//! One worker call, from its resolved options to its settled entry.
//!
//! A call resolves the model, effort, tools and provider route it runs
//! with, refuses below its effort floor, runs the worker's turn in a
//! session of its own, and falls back to a declared model only before any
//! output. Its entry records each attempt, the worker's liveness, and the
//! result or the failure by its kind.

use std::sync::Arc;

use serde_json::Value;
use swage_core::GatewayError;
use swage_protocol::client::workflow::{
    WorkflowAgentCallDispatch, WorkflowAttemptCause, WorkflowBudgetLedger, WorkflowCallUsage,
    WorkflowUsageUnavailableReason, WorkflowWorkerPlacementRecord,
};
use swage_storage::{NewSession, NewThread, Storage, ThreadStore};
use swage_workflow::{
    AgentCallRequest, AgentCallResult, ResolvedWorkerPlacement, WorkflowHostError,
};
use tokio::sync::{Mutex, mpsc};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::budget::{
    AttemptAdmission, AttemptSpend, CallReservations, CallSpend, RecordedCallSpend, RouteAdmission,
};
use super::journal::{
    interrupt_outstanding_rounds, open_agent_call_attempt, provider_round_wire,
    recorded_dispatch_attempts, worker_call_spend,
};

use crate::state::AppState;
use crate::subscription::SubscriptionState;
use crate::websocket::ServerEvent;

pub(super) const BARE_WORKFLOW_AGENT_ID: &str = swage_config::RESERVED_WORKFLOW_AGENT_ID;

/// Resolve the name of any session agent in its own scope, including workers
/// whose definition belongs to their workflow rather than the registry.
pub(crate) async fn session_agent_display_name(
    storage: &dyn swage_storage::Storage,
    agent_id: &str,
    topic_id: Uuid,
) -> Result<String, swage_core::GatewayError> {
    if agent_id == BARE_WORKFLOW_AGENT_ID {
        return Ok("Workflow worker".into());
    }
    Ok(
        crate::service::resolve_effective_agent_definition(storage, agent_id, topic_id)
            .await?
            .map(|agent| agent.definition.display_name)
            .unwrap_or_else(|| "Unavailable agent".into()),
    )
}

struct WorkflowTurnAttempt {
    outcome: Result<(), GatewayError>,
    events: Vec<ServerEvent>,
    observations: crate::turn::WorkflowTurnObservations,
}

#[derive(Clone, Copy)]
enum FallbackFailure {
    Provider,
    UnknownModel,
}

fn fallback_failure(error: &GatewayError) -> Option<FallbackFailure> {
    match error {
        GatewayError::Provider(_) => Some(FallbackFailure::Provider),
        GatewayError::ValidationError(message) if message.starts_with("unknown model ") => {
            Some(FallbackFailure::UnknownModel)
        }
        _ => None,
    }
}

fn fallback_is_eligible(
    failure: FallbackFailure,
    emitted_output: bool,
    dispatched_tool: bool,
) -> bool {
    if emitted_output || dispatched_tool {
        return false;
    }

    matches!(
        failure,
        FallbackFailure::Provider | FallbackFailure::UnknownModel
    )
}

fn record_workflow_worker_evidence(
    state: &AppState,
    run_id: Uuid,
    entry_id: Uuid,
    event: &ServerEvent,
) {
    if matches!(event, ServerEvent::ContextAssembled { .. }) {
        let _ = state
            .broadcast
            .send(ServerEvent::WorkflowRunUpdated { run_id });
    }
    if matches!(
        event,
        ServerEvent::Token { .. } | ServerEvent::ToolStart { .. }
    ) && let Some(liveness) = state
        .active_workflow_workers
        .lock()
        .expect("workflow worker liveness")
        .get_mut(&entry_id)
        && liveness.first_evidence_at.is_none()
    {
        liveness.first_evidence_at = Some(chrono::Utc::now().to_rfc3339());
        let _ = state
            .broadcast
            .send(ServerEvent::WorkflowRunUpdated { run_id });
    }
}

fn workflow_worker_liveness(
    state: &AppState,
    entry_id: Uuid,
) -> Option<swage_workflow::WorkerLiveness> {
    state
        .active_workflow_workers
        .lock()
        .expect("workflow worker liveness")
        .get(&entry_id)
        .cloned()
}

/// A replayed call can name the last attempt's recorded provider failure.
/// Without that record, the interruption leaves the attempt's outcome unknown.
pub(super) async fn attempt_cause_for(
    storage: &dyn Storage,
    run_id: Uuid,
    journal_entry_id: Uuid,
) -> Result<WorkflowAttemptCause, WorkflowHostError> {
    let journal = storage
        .list_workflow_journal(run_id)
        .await
        .map_err(|error| error.to_string())?;
    let attempts = journal
        .iter()
        .find(|entry| entry.id == journal_entry_id)
        .map(recorded_dispatch_attempts)
        .transpose()?;
    let Some(attempt) = attempts.flatten().and_then(|mut attempts| attempts.pop()) else {
        return Ok(WorkflowAttemptCause::First);
    };
    if let Some(turn_id) = attempt.turn_id {
        let rounds = storage
            .list_provider_rounds_by_turn(turn_id)
            .await
            .map_err(|error| error.to_string())?;
        if let Some(last) = rounds.into_iter().last()
            && let swage_protocol::client::workflow::WorkflowProviderRoundOutcome::Failed {
                message,
            } = provider_round_wire(last, 1)?.outcome
        {
            return Ok(WorkflowAttemptCause::AfterProviderFailure { failure: message });
        }
    }
    Ok(WorkflowAttemptCause::AfterInterruption)
}

async fn execute_workflow_agent_turn(
    state: &AppState,
    run_id: Uuid,
    session_id: Uuid,
    thread_id: Uuid,
    prompt: String,
    schema: Option<Value>,
    schema_retries: Option<u32>,
    effort: Option<swage_core::Effort>,
    timeout_ms: Option<u64>,
    cancellation: CancellationToken,
    composition: crate::turn::DispatchContextComposition,
    journal_entry_id: Uuid,
    requested_model: Option<String>,
    admitted_workflow_model: crate::turn::WorkflowTurnModel,
    reuse_persisted_input: bool,
    cause: WorkflowAttemptCause,
    budget_admission: Option<&AttemptAdmission>,
) -> Result<WorkflowTurnAttempt, WorkflowHostError> {
    // The attempt is opened with its cause before the turn exists, so the
    // record says why a worker was dispatched even if nothing ever resolves
    // what it ran with.
    open_agent_call_attempt(
        state.storage.as_ref(),
        journal_entry_id,
        cause,
        budget_admission,
    )
    .await
    .map_err(|error| format!("failed to open the agent call attempt: {error}"))?;
    let _ = state
        .broadcast
        .send(ServerEvent::WorkflowRunUpdated { run_id });
    let (event_tx, mut events_rx) = mpsc::unbounded_channel::<ServerEvent>();
    let mut events = Vec::new();
    let observer = crate::turn::WorkflowTurnObserver::default();
    let call_cancellation = cancellation.child_token();
    let mut processing = Box::pin(crate::turn::process_turn_with_composition_and_model(
        state,
        session_id,
        Some(thread_id),
        crate::turn::TurnInput::text(prompt).with_origin(swage_storage::MessageOrigin::Workflow),
        // Workflow fallback decisions must see tool dispatches as output
        // activity, so this reads every event whatever a view subscribes to.
        Some(crate::turn_queue::TurnEventReader::new(
            event_tx,
            Arc::new(Mutex::new(SubscriptionState::new(true))),
        )),
        schema,
        schema_retries,
        effort,
        crate::turn::TurnAuthority::New(Some(call_cancellation.clone())),
        crate::turn::TurnAttendance::Unattended,
        composition,
        Some(journal_entry_id),
        requested_model,
        Some(Box::new(admitted_workflow_model)),
        Some(observer.clone()),
        Some(run_id),
        reuse_persisted_input,
    ));
    let timeout = timeout_ms.map(std::time::Duration::from_millis);
    let mut timeout_wait = Box::pin(async {
        match timeout {
            Some(duration) => {
                #[cfg(test)]
                super::staged_pauses::workflow_pause_test_hook::pause(
                    super::staged_pauses::PAUSE_BEFORE_AGENT_CALL_DEADLINE,
                    run_id,
                )
                .await;
                tokio::time::sleep(duration).await;
            }
            None => std::future::pending().await,
        }
    });
    let outcome = loop {
        tokio::select! {
            biased;
            result = &mut processing => {
                if cancellation.is_cancelled() {
                    let completed = result.is_ok()
                        && latest_turn(state, thread_id).await?.is_some_and(|turn| {
                            turn.state == swage_storage::TurnState::Completed
                        });
                    if !completed {
                        if let Err(error) = result {
                            tracing::warn!(%error, "cancelled agent turn failed while settling cancellation");
                        }
                        return Err("WorkflowCancelledError".into());
                    }
                }
                break result;
            }
            Some(event) = events_rx.recv() => {
                record_workflow_worker_evidence(state, run_id, journal_entry_id, &event);
                events.push(event);
            }
            () = cancellation.cancelled() => {
                call_cancellation.cancel();
                if let Err(error) = processing.await {
                    tracing::warn!(%error, "cancelled agent turn failed while settling cancellation");
                }
                return Err("WorkflowCancelledError".into());
            }
            () = &mut timeout_wait => {
                call_cancellation.cancel();
                if let Err(error) = processing.await {
                    tracing::warn!(%error, "timed-out agent turn failed while settling cancellation");
                }
                // The worker has stopped, so nothing can answer the rounds it
                // left open. They end here, as interrupted, rather than
                // reading forever as requests that never finished.
                let turns = state
                    .storage
                    .list_turns_by_thread(thread_id)
                    .await
                    .unwrap_or_default();
                if let Some(turn) = turns.into_iter().max_by_key(|turn| turn.created_at)
                    && let Err(error) =
                        interrupt_outstanding_rounds(state.storage.as_ref(), [turn.id]).await
                {
                    tracing::warn!(
                        %error,
                        turn_id = %turn.id,
                        "timed-out agent turn left provider rounds unsettled"
                    );
                }
                return Err(format!(
                    "AgentCallTimeoutError: agent call exceeded its {}ms deadline",
                    timeout_ms.expect("timeout branch requires a deadline")
                ).into());
            }
        }
    };
    // The turn's event relay can finish immediately after the turn future.
    // Give already-dispatched relay work a bounded chance to publish before
    // deciding whether the attempt was safe to replace with a fallback.
    while let Ok(Some(event)) =
        tokio::time::timeout(std::time::Duration::from_millis(50), events_rx.recv()).await
    {
        record_workflow_worker_evidence(state, run_id, journal_entry_id, &event);
        events.push(event);
    }
    while let Ok(event) = events_rx.try_recv() {
        record_workflow_worker_evidence(state, run_id, journal_entry_id, &event);
        events.push(event);
    }
    Ok(WorkflowTurnAttempt {
        outcome,
        events,
        observations: std::mem::take(
            &mut *observer.lock().unwrap_or_else(|error| error.into_inner()),
        ),
    })
}

async fn latest_turn(
    state: &AppState,
    thread_id: Uuid,
) -> Result<Option<swage_storage::Turn>, WorkflowHostError> {
    state
        .storage
        .list_turns_by_thread(thread_id)
        .await
        .map_err(|error| error.to_string())
        .map(|turns| turns.into_iter().max_by_key(|turn| turn.created_at))
        .map_err(Into::into)
}

fn saw_schema_failure(events: &[ServerEvent], turn_id: Uuid) -> bool {
    events.iter().any(|event| {
        matches!(event, ServerEvent::OutputSchemaFailed { turn_id: failed, .. } if *failed == turn_id)
    })
}

const SCHEMA_REPLY_SUFFIX_BYTES: usize = 2048;

fn schema_exhausted(
    state: &AppState,
    turn: &swage_storage::Turn,
    final_reply: Option<String>,
) -> WorkflowHostError {
    let reply = final_reply
        .as_deref()
        .or(turn.assistant_response.as_deref())
        .unwrap_or_default();
    let secrets = state.storage.registered_secret_values().current();
    let reply = swage_agent::extraction::mask_reply_secrets(reply, &secrets);
    let mut message = format!(
        "SchemaExhaustedError: agent turn {} produced no schema-valid output",
        turn.id
    );
    if !reply.is_empty() {
        message.push_str("\nFinal reply:\n");
        if reply.len() > SCHEMA_REPLY_SUFFIX_BYTES {
            let start = reply.ceil_char_boundary(reply.len() - SCHEMA_REPLY_SUFFIX_BYTES);
            message.push_str("[…]");
            message.push_str(&reply[start..]);
        } else {
            message.push_str(&reply);
        }
    }
    WorkflowHostError::SchemaExhausted {
        host_reference: None,
        message,
    }
}

#[cfg(test)]
pub(super) async fn run_ephemeral_agent_call(
    state: &AppState,
    run_id: Uuid,
    topic_id: Uuid,
    dispatch_bound_agent_ids: &[String],
    dispatch_bound_task_definition_ids: &[String],
    journal_entry_id: Uuid,
    request: AgentCallRequest,
    resolved_working_directory: Option<ResolvedWorkerPlacement>,
    cancellation: CancellationToken,
) -> Result<AgentCallResult, WorkflowHostError> {
    run_ephemeral_agent_call_with_admission(
        state,
        run_id,
        topic_id,
        dispatch_bound_agent_ids,
        dispatch_bound_task_definition_ids,
        journal_entry_id,
        request,
        resolved_working_directory,
        cancellation,
        None,
        None,
        None,
        None,
    )
    .await
}

/// Why a continued worker is refused a task it was not created with.
fn task_on_continuation(task: &str) -> String {
    format!(
        "AgentCallError: task {task:?} cannot be selected on a continued session; select it when creating the worker"
    )
}

#[allow(clippy::too_many_arguments)]
async fn run_ephemeral_agent_call_with_admission(
    state: &AppState,
    run_id: Uuid,
    topic_id: Uuid,
    dispatch_bound_agent_ids: &[String],
    dispatch_bound_task_definition_ids: &[String],
    journal_entry_id: Uuid,
    mut request: AgentCallRequest,
    resolved_working_directory: Option<ResolvedWorkerPlacement>,
    cancellation: CancellationToken,
    replay: Option<&swage_storage::WorkflowJournalRecord>,
    mut attempt_budget: Option<&mut WorkerBudget<'_>>,
    mut admission: Option<AgentCallAdmission>,
    mut worker_model: Option<WorkerModel>,
) -> Result<AgentCallResult, WorkflowHostError> {
    use super::worker_answers;
    let mut answer = if let Some(entry) = replay {
        worker_answers::on_replay(
            state,
            entry,
            &cancellation,
            attempt_budget.as_mut().map(|b| &mut *b.place),
        )
        .await?
    } else {
        None
    };
    loop {
        let continuing = answer.is_some();
        if let Some(answer) = answer {
            request.session = Some(answer.session);
            request.prompt = answer.message;
            // The session already holds its model, task and limits. Re-read
            // them at admission as for a script continuing the same worker.
            request.model = None;
            request.fallback_model = None;
            if request.worker.is_none() {
                request.task = None;
            }
            admission = None;
            worker_model = None;
        }
        if cancellation.is_cancelled() {
            return Err("WorkflowCancelledError".into());
        }
        match Box::pin(run_worker_attempt(
            state,
            run_id,
            topic_id,
            dispatch_bound_agent_ids,
            dispatch_bound_task_definition_ids,
            journal_entry_id,
            request.clone(),
            resolved_working_directory.clone(),
            cancellation.clone(),
            attempt_budget.as_deref_mut(),
            admission.take(),
            worker_model.take(),
            continuing,
        ))
        .await?
        {
            WorkerStep::Reply(result) => return Ok(*result),
            WorkerStep::Answered(next) => answer = Some(next),
        }
    }
}

enum WorkerStep {
    Reply(Box<AgentCallResult>),
    Answered(super::worker_answers::Answer),
}

#[allow(clippy::too_many_arguments)]
/// The tools a call allows its worker: those it asks for, within those its
/// run was itself allowed. None adds no limit.
pub(super) fn effective_call_tools(
    inherited: Option<&Vec<String>>,
    requested: Option<&Vec<String>>,
) -> Option<Vec<String>> {
    match (inherited, requested) {
        (Some(inherited), Some(requested)) => Some(
            requested
                .iter()
                .filter(|tool| inherited.contains(tool))
                .cloned()
                .collect(),
        ),
        (only, None) | (None, only) => only.cloned(),
    }
}

async fn run_worker_attempt(
    state: &AppState,
    run_id: Uuid,
    topic_id: Uuid,
    dispatch_bound_agent_ids: &[String],
    dispatch_bound_task_definition_ids: &[String],
    journal_entry_id: Uuid,
    request: AgentCallRequest,
    resolved_working_directory: Option<ResolvedWorkerPlacement>,
    cancellation: CancellationToken,
    attempt_budget: Option<&mut WorkerBudget<'_>>,
    admission: Option<AgentCallAdmission>,
    worker_model: Option<WorkerModel>,
    continuing: bool,
) -> Result<WorkerStep, WorkflowHostError> {
    // A held worker's every send repeats the task it was opened with, which
    // is checked against its session below; any other continuation names none.
    if request.session.is_some()
        && request.worker.is_none()
        && let Some(task) = request.task.as_deref()
    {
        return Err(task_on_continuation(task).into());
    }
    let run_models_and_tools = state
        .storage
        .get_workflow_run(run_id)
        .await
        .map_err(|error| error.to_string())?;
    let (inherited_workflow_call_tools, run_models) = run_models_and_tools
        .map(|run| (run.workflow_call_tools, run.models))
        .unwrap_or_default();
    let AgentCallAdmission {
        agent_id,
        config: call_config,
        primary_model,
        refusal,
        source,
        route,
        catalogue_scope: model_catalogue_scope,
        fallback: fallback_catalogue,
    } = match admission {
        Some(admitted) => admitted,
        None => {
            let worker_model = match (worker_model, request.session.is_some()) {
                (Some(chosen), _) => Some(chosen),
                (None, true) => None,
                (None, false) => Some(
                    choose_worker_model(
                        state,
                        topic_id,
                        &run_models,
                        request.agent.as_deref(),
                        request.task.as_deref(),
                        request.model.as_deref(),
                    )
                    .await,
                ),
            };
            resolve_agent_admission(
                state,
                topic_id,
                &run_models,
                &request,
                worker_model.as_ref(),
            )
            .await
            .map_err(|error| error.to_string())?
        }
    };
    let effective_call_tools = effective_call_tools(
        inherited_workflow_call_tools.as_ref(),
        request.tools.as_ref(),
    );
    if request.worker.is_some() && (request.model.is_none() || primary_model.is_some()) {
        check_agent_effort_floor(state, &call_config, &request)
            .await
            .map_err(|error| error.to_string())?;
    }
    // This identity deliberately cannot name an agent definition: definition
    // ids exclude underscores. Bare workflow workers therefore receive the
    // inherited session configuration, bounded by their dispatch ancestry,
    // without inventing or resolving a default definition.
    let (session_id, thread_id, persisted_skills) = match request.session.as_ref() {
        // Continuation: the next turn lands on a session this run already
        // created. The token must name one of the run's own journalled
        // workers — an id from anywhere else (another run, an interactive
        // session) is refused, so a script can never walk into a session
        // its run does not own. Turn admission reads the session's dispatch
        // bounds again, so grants are
        // re-derived at this start like any other.
        Some(session_ref) => {
            if let Some(task) = request.task.as_deref() {
                let persisted_task = state
                    .storage
                    .get_session(session_ref.session_id)
                    .await
                    .map_err(|error| error.to_string())?
                    .and_then(|session| session.dispatch_bounds.task_definition_id);
                if persisted_task.as_deref() != Some(task) {
                    return Err(task_on_continuation(task).into());
                }
            }
            if request.model.is_some() && request.worker.is_none() {
                return Err(
                    "AgentCallError: model cannot be selected on a continued session; the worker keeps the model resolved at creation"
                        .into(),
                );
            }
            let created_here = state
                .storage
                .list_workflow_journal(run_id)
                .await
                .map_err(|error| error.to_string())?
                .iter()
                .filter(|entry| entry.kind == "agent_call" && entry.status == "completed")
                .filter_map(|entry| entry.result.as_ref())
                .any(|result| {
                    result.get("session_id").and_then(Value::as_str)
                        == Some(session_ref.session_id.to_string().as_str())
                });
            // Only the host can supply an answer. Its session came from
            // the attempt on this very entry, which is still in progress.
            if !created_here && !continuing {
                return Err(format!(
                    "AgentCallError: session {} was not created by this run; \
                     continuation tokens come from this run's own agentStart handles",
                    session_ref.session_id
                )
                .into());
            }
            let session = state
                .storage
                .get_session(session_ref.session_id)
                .await
                .map_err(|error| error.to_string())?
                .ok_or_else(|| {
                    format!(
                        "AgentCallError: continued session {} no longer exists",
                        session_ref.session_id
                    )
                })?;
            if continuing
                && session.origin != (swage_storage::SessionOrigin::WorkflowWorker { run_id })
            {
                return Err(
                    "AgentCallError: the answering session does not belong to this run".into(),
                );
            }
            if let Some(requested) = request.agent.as_deref()
                && requested != session.agent_id
            {
                let selected = admitted_call_agent(state, topic_id, Some(requested))
                    .await
                    .map_err(|error| error.to_string())?;
                if selected != session.agent_id {
                    return Err(format!(
                        "AgentCallError: continued session belongs to agent {:?}, not {requested:?}",
                        session.agent_id
                    )
                    .into());
                }
            }
            if let Some(model) = request.model.as_deref()
                && session.selected_model_id.as_deref() != Some(model)
            {
                return Err(format!(
                    "AgentCallError: continued session keeps model {:?}, not {model:?}",
                    session.selected_model_id
                )
                .into());
            }
            let persisted_skills = session
                .metadata
                .as_ref()
                .and_then(|metadata| metadata.get("workflow_call_skills"))
                .map(|skills| serde_json::from_value::<Vec<String>>(skills.clone()))
                .transpose()
                .map_err(|error| {
                    format!(
                        "AgentCallError: continued session has invalid requested skills: {error}"
                    )
                })?
                .unwrap_or_default();
            if let Some(requested_skills) = request.skills.as_ref()
                && requested_skills != &persisted_skills
            {
                return Err(
                    "AgentCallError: skills cannot be changed on a continued session; select them when creating the worker"
                        .into(),
                );
            }
            if !persisted_skills.is_empty() {
                let topic = state
                    .topic_store
                    .get(topic_id)
                    .await
                    .map_err(|error| error.to_string())?
                    .ok_or_else(|| format!("AgentCallError: topic {topic_id} no longer exists"))?;
                crate::turn::resolve_requested_skills_for_agent(
                    &topic.location(),
                    &session.agent_id,
                    Some(crate::turn::resolve_swage_root(state)),
                    &state.skill_switches.current(),
                    &persisted_skills,
                )
                .map_err(|error| format!("AgentCallError: {error}"))?;
            }
            if request.tools.is_some() && session.dispatch_bounds.tools != effective_call_tools {
                return Err(
                    "AgentCallError: tools cannot be changed on a continued session; select them when creating the worker"
                        .into(),
                );
            }
            let thread = ThreadStore::get(state.storage.as_ref(), session_ref.thread_id)
                .await
                .map_err(|error| error.to_string())?
                .filter(|thread| thread.session_id == session.id)
                .ok_or_else(|| {
                    format!(
                        "AgentCallError: thread {} does not belong to continued session {}",
                        session_ref.thread_id, session_ref.session_id
                    )
                })?;
            if request.worker.is_some()
                && request.effort.is_none()
                && session
                    .metadata
                    .as_ref()
                    .and_then(|metadata| metadata.get("effort"))
                    .is_none()
            {
                state
                    .storage
                    .set_session_metadata_key(session.id, "effort", Value::Null)
                    .await
                    .map_err(|error| error.to_string())?;
            }
            (session.id, thread.id, Some(persisted_skills))
        }
        None => {
            let mut metadata = serde_json::json!({});
            // The journal entry id survives an interrupted call's re-run
            // (replay reuses the started entry), so the worker's idempotent
            // writes — knowledge captures — dedup against the first attempt.
            metadata[crate::turn::AGENT_CALL_SCOPE_METADATA_KEY] =
                Value::String(journal_entry_id.to_string());
            if let Some(placement) = resolved_working_directory.as_ref() {
                metadata[crate::turn::WORKER_PLACEMENT_CWD_METADATA_KEY] =
                    Value::String(placement.path.clone());
                metadata[crate::turn::WORKER_PLACEMENT_CAN_WRITE_METADATA_KEY] =
                    Value::Bool(placement.can_write);
                metadata[crate::turn::WORKER_PLACEMENT_AUTHORITY_PATH_METADATA_KEY] =
                    Value::String(placement.authority_path.clone());
                metadata[crate::turn::WORKER_PLACEMENT_AUTHORITY_CONTEXT_METADATA_KEY] =
                    Value::String(placement.authority_context_id.to_string());
            }
            if let Some(task) = request.task.as_ref() {
                // Resolve now to fail the dispatch before creating a child,
                // but persist only its name; the turn path re-resolves the
                // current definition and keeps the journalled request stable.
                crate::service::resolve_task_definition(state.storage.as_ref(), task)
                    .await
                    .map_err(|error| error.to_string())?;
            }
            if request.worker.is_some() || request.effort.is_some() {
                metadata["effort"] = serde_json::json!(request.effort);
            }
            // The worker's own delegations and workflows run on its model
            // as this catalogue serves it.
            if let Some(scope) = model_catalogue_scope.as_ref() {
                metadata[crate::turn::MODEL_CATALOGUE_SCOPE_METADATA_KEY] =
                    serde_json::json!(scope);
            }
            if let Some(skills) = request.skills.as_ref() {
                let topic = state
                    .topic_store
                    .get(topic_id)
                    .await
                    .map_err(|error| error.to_string())?
                    .ok_or_else(|| format!("AgentCallError: topic {topic_id} no longer exists"))?;
                crate::turn::resolve_requested_skills_for_agent(
                    &topic.location(),
                    &agent_id,
                    Some(crate::turn::resolve_swage_root(state)),
                    &state.skill_switches.current(),
                    skills,
                )
                .map_err(|error| format!("AgentCallError: {error}"))?;
                metadata["workflow_call_skills"] = serde_json::json!(skills);
            }
            let session = state
                .storage
                .create_session_with_dispatch_bounds(
                    NewSession {
                        topic_id,
                        agent_id: agent_id.clone(),
                        origin: swage_storage::SessionOrigin::WorkflowWorker { run_id },
                        metadata: Some(metadata),
                        active_workspace_attachment_id: None,
                    },
                    swage_storage::SessionDispatchBounds {
                        agent_ids: dispatch_bound_agent_ids.to_vec(),
                        task_definition_ids: dispatch_bound_task_definition_ids.to_vec(),
                        task_definition_id: request.task.clone(),
                        tools: effective_call_tools.clone(),
                    },
                )
                .await
                .map_err(|error| error.to_string())?;
            // The worker keeps the model it opens on, whoever chose it, so
            // its later turns, delegations and workflows run on it.
            if let Some(model) = primary_model.as_deref() {
                record_worker_model(
                    state,
                    session.id,
                    Some(model.to_owned()),
                    model_catalogue_scope.as_ref(),
                    model_identity(&call_config, model),
                )
                .await?;
            }
            let thread = ThreadStore::create(
                state.storage.as_ref(),
                NewThread {
                    session_id: session.id,
                    agent_id,
                },
            )
            .await
            .map_err(|error| error.to_string())?;
            (session.id, thread.id, None)
        }
    };
    // The dispatch record is written before any provider work, so a call the
    // run's end kills mid-flight still leaves an account of what it was asked
    // to do. It lives in its own journal field rather than in the request:
    // `args_hash` covers the serialised request and must stay stable across
    // replay.
    if !continuing {
        let dispatch = WorkflowAgentCallDispatch {
            prompt: request.prompt.clone(),
            agent_definition_id: request.agent.clone(),
            requested_model: request.model.clone(),
            requested_effort: request.effort,
            placement: resolved_working_directory.as_ref().map(|placement| {
                WorkflowWorkerPlacementRecord {
                    path: placement.path.clone(),
                    can_write: placement.can_write,
                }
            }),
            grants: effective_call_tools.clone(),
            // The attempts are appended to their own field as each turn resolves;
            // the dispatch record carries only what the call asked for.
            attempts: Vec::new(),
        };
        // The record is constitutive, not a trace: a call that ran without one
        // is a worker nobody can say what was asked of. Refusing to dispatch is
        // the honest failure — starting anyway would spend a provider round that
        // the account can never explain.
        let dispatch_record = serde_json::to_value(&dispatch)
            .map_err(|error| format!("failed to serialise agent call dispatch: {error}"))?;
        state
            .storage
            .record_workflow_call_dispatch(journal_entry_id, dispatch_record)
            .await
            .map_err(|error| format!("failed to record agent call dispatch: {error}"))?;
    }
    let mut attempt_budget = attempt_budget;
    let next_admission = if continuing && let Some(budget) = attempt_budget.as_deref_mut() {
        let pending = read_worker_spend(state, run_id, journal_entry_id, budget.legacy, None).await;
        Some(
            budget
                .routes
                .admit(
                    route.as_deref(),
                    &pending,
                    budget.already_charged,
                    Some(budget.reservations),
                )
                .await?,
        )
    } else {
        None
    };
    let request_schema = request.schema.clone();
    let request_schema_retries = request
        .schema
        .as_ref()
        .map(|_| request.max_attempts.saturating_sub(1));
    let composition = crate::turn::DispatchContextComposition {
        elements: request.elements.clone(),
        variables: request.variables.clone(),
        assembly: request.assembly.clone(),
        skills: persisted_skills.or_else(|| request.skills.clone()),
    };
    let cause = if continuing {
        WorkflowAttemptCause::AfterAnswer
    } else {
        attempt_cause_for(state.storage.as_ref(), run_id, journal_entry_id).await?
    };
    let admitted_model = crate::turn::WorkflowTurnModel {
        catalogue: crate::turn::WorkflowModelCatalogue::capture(&call_config),
        key: primary_model,
        refusal,
        source,
    };
    let primary = execute_workflow_agent_turn(
        state,
        run_id,
        session_id,
        thread_id,
        request.prompt.clone(),
        request.schema.clone(),
        request_schema_retries,
        request.effort,
        request.timeout_ms,
        cancellation.clone(),
        composition.clone(),
        journal_entry_id,
        request.model.clone(),
        admitted_model,
        false,
        cause,
        next_admission
            .as_ref()
            .or_else(|| attempt_budget.as_ref().map(|budget| budget.primary)),
    )
    .await?;
    let emitted_output = primary
        .events
        .iter()
        .any(|event| matches!(event, ServerEvent::Token { .. }));
    let dispatched_tool = primary.events.iter().any(|event| {
        matches!(
            event,
            ServerEvent::ToolStart { .. } | ServerEvent::ToolEnd { .. }
        )
    });
    let primary_error = match &primary.outcome {
        Err(error) => {
            if let Some(failure) = fallback_failure(error)
                && fallback_is_eligible(failure, emitted_output, dispatched_tool)
            {
                Some((error.to_string(), failure))
            } else {
                return Err(error.to_string().into());
            }
        }
        Ok(()) => {
            let turn = latest_turn(state, thread_id).await?;
            if let Some(turn) = turn
                .as_ref()
                .filter(|turn| turn.state != swage_storage::TurnState::Completed)
                && (primary.observations.schema_exhaustion.is_some()
                    || saw_schema_failure(&primary.events, turn.id))
            {
                return Err(schema_exhausted(
                    state,
                    turn,
                    primary.observations.schema_exhaustion,
                ));
            }
            if let Some(message) = &primary.observations.provider_failure {
                if !fallback_is_eligible(FallbackFailure::Provider, emitted_output, dispatched_tool)
                {
                    return Err(format!("AgentCallError: provider failed: {message}").into());
                }
                Some((
                    format!("AgentCallError: provider failed before output: {message}"),
                    FallbackFailure::Provider,
                ))
            } else if let Some(turn) =
                turn.filter(|turn| turn.state != swage_storage::TurnState::Completed)
            {
                return Err(format!(
                    "AgentCallError: agent turn {} failed before completion",
                    turn.id
                )
                .into());
            } else {
                None
            }
        }
    };
    let (final_attempt, primary_spend) = match primary_error {
        None => (primary, RecordedCallSpend::default()),
        Some((error, failure)) => {
            let Some(fallback_model) = request
                .session
                .is_none()
                .then(|| request.fallback_model.clone())
                .flatten()
            else {
                return Err(error.into());
            };
            let unavailable = |fallback_error: String| {
                format!(
                    "AgentCallError: selected model failed before output ({error}); declared fallback {fallback_model:?} is unavailable: {fallback_error}"
                )
            };
            let fallback_catalogue = fallback_catalogue
                .unwrap_or_else(|| Err("its catalogue was not read".to_owned()))
                .map_err(unavailable)?;
            let fallback_config = &fallback_catalogue.config;
            let fallback_key =
                resolve_call_model(fallback_config, &fallback_model, request.worker.is_some())
                    .map_err(|fallback_error| unavailable(fallback_error.to_string()))?;
            let fallback_admission = if let Some(budget) = attempt_budget.as_deref_mut() {
                let route = swage_config::resolve_provider_route(
                    &fallback_config.models,
                    &fallback_config.providers,
                    Some(&fallback_key),
                );
                let pending =
                    read_worker_spend(state, run_id, journal_entry_id, budget.legacy, None).await;
                let admitted = budget
                    .routes
                    .admit(
                        route.map(|route| route.provider_id),
                        &pending,
                        budget.already_charged,
                        Some(budget.reservations),
                    )
                    .await
                    .map_err(|refusal| {
                        format!(
                            "{error}; declared fallback {fallback_model:?} was refused: {refusal}"
                        )
                    })?;
                Some(admitted)
            } else {
                None
            };
            // Catalogue resolution fails before input is persisted; a
            // provider failure occurs after the prompt is in the thread.
            let reuse_persisted_input = matches!(failure, FallbackFailure::Provider);
            let primary_spend = if reuse_persisted_input
                && let Some(turn) = latest_turn(state, thread_id).await?
            {
                match super::journal::worker_turn_spend(state.storage.as_ref(), turn.id).await {
                    Ok(spend) => spend,
                    Err(error) => {
                        tracing::warn!(turn_id = %turn.id, %error, "could not read primary attempt's token usage");
                        RecordedCallSpend::from_usage(None)
                    }
                }
            } else {
                RecordedCallSpend::default()
            };
            // The worker is on its fallback model from here, so work its turn
            // sets going (a delegation, a workflow) runs on that model too.
            // It is also read in the fallback's catalogue from here.
            let selected_before = if request.session.is_none() {
                let before = state
                    .storage
                    .get_session(session_id)
                    .await
                    .map_err(|error| error.to_string())?
                    .map(|session| {
                        (
                            session.selected_model_id.clone(),
                            crate::turn::recorded_catalogue_scope(&session),
                            crate::turn::recorded_worker_model(&session),
                        )
                    })
                    .unwrap_or_default();
                record_worker_model(
                    state,
                    session_id,
                    Some(fallback_key.clone()),
                    fallback_catalogue.scope.as_ref(),
                    model_identity(&fallback_catalogue.config, &fallback_key),
                )
                .await?;
                Some(before)
            } else {
                None
            };
            let fallback = execute_workflow_agent_turn(
                state,
                run_id,
                session_id,
                thread_id,
                request.prompt.clone(),
                request.schema.clone(),
                request_schema_retries,
                request.effort,
                request.timeout_ms,
                cancellation.clone(),
                composition,
                journal_entry_id,
                Some(fallback_key.clone()),
                crate::turn::WorkflowTurnModel {
                    catalogue: crate::turn::WorkflowModelCatalogue::capture(fallback_config),
                    key: Some(fallback_key.clone()),
                    refusal: None,
                    source: "request",
                },
                reuse_persisted_input,
                WorkflowAttemptCause::ProviderFallback {
                    primary_failure: error.clone(),
                },
                fallback_admission.as_ref(),
            )
            .await;
            let answered = fallback
                .as_ref()
                .is_ok_and(|attempt| attempt.outcome.is_ok());
            if !answered && let Some((model, scope, identity)) = selected_before {
                // Neither model answered, a fallback stopped or timed out
                // included: the worker keeps the selection it was created
                // with.
                record_worker_model(state, session_id, model, scope.as_ref(), identity).await?;
            }
            let fallback = fallback?;
            fallback.outcome.as_ref().map_err(|fallback_error| {
                format!(
                    "AgentCallError: selected model failed before output ({error}); fallback model {fallback_model:?} failed: {fallback_error}"
                )
            })?;
            (fallback, primary_spend)
        }
    };
    let turn = latest_turn(state, thread_id)
        .await?
        .ok_or_else(|| "agent call produced no turn".to_string())?;
    // The turn's failure must surface as this call's error — the shared turn
    // path reports failures over its event channel, which nobody holds here.
    // Falling through would hand the script raw text (or an empty string)
    // where its schema promised an object, silently.
    if turn.state != swage_storage::TurnState::Completed {
        if final_attempt.observations.schema_exhaustion.is_some()
            || saw_schema_failure(&final_attempt.events, turn.id)
        {
            return Err(schema_exhausted(
                state,
                &turn,
                final_attempt.observations.schema_exhaustion,
            ));
        }
        if let Some(message) = final_attempt.observations.provider_failure {
            return Err(format!("AgentCallError: provider failed: {message}").into());
        }
        return Err(format!(
            "AgentCallError: agent turn {} {}",
            turn.id,
            match turn.state {
                swage_storage::TurnState::Failed => "failed".to_string(),
                other => format!("ended {other:?}"),
            }
        )
        .into());
    }
    if let Some(answer) = super::worker_answers::after_turn(
        state,
        run_id,
        session_id,
        thread_id,
        turn.id,
        &cancellation,
        attempt_budget.map(|b| &mut *b.place),
    )
    .await?
    {
        return Ok(WorkerStep::Answered(answer));
    }
    if request_schema.is_some() && turn.structured_output.is_none() {
        return Err(schema_exhausted(
            state,
            &turn,
            final_attempt.observations.schema_exhaustion,
        ));
    }
    let output = match (&request_schema, turn.structured_output) {
        (Some(_), Some(structured)) => structured,
        (Some(_), None) => unreachable!("schema exhaustion handled above"),
        (None, structured) => {
            structured.unwrap_or_else(|| Value::String(turn.assistant_response.unwrap_or_default()))
        }
    };
    // The turn resolves its model after applying the agent, task, and topic
    // overlays. Its persisted effective-model snapshot is therefore the
    // authoritative identity for this call; re-resolving from the gateway
    // configuration here would misattribute an overlay-served turn.
    let effective_model = state
        .storage
        .get_snapshot(turn.id)
        .await
        .map_err(|error| error.to_string())?
        .and_then(|snapshot| serde_json::from_str::<Value>(&snapshot).ok());
    let served_model = effective_model
        .as_ref()
        .and_then(|snapshot| snapshot.pointer("/provider_visible/effective_model/catalogue_entry"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    // The family is read from the model id the same snapshot records, so it
    // names the model this turn ran on even where the catalogue key has since
    // been given to another model.
    let served_family = effective_model
        .as_ref()
        .and_then(|snapshot| snapshot.pointer("/provider_visible/effective_model/model_id"))
        .and_then(Value::as_str)
        .and_then(|model_id| {
            swage_context::working_norms::ModelFamily::from_model_id(model_id).name()
        })
        .map(str::to_owned);
    let provider_route = effective_model
        .as_ref()
        .and_then(|snapshot| snapshot.pointer("/provider_visible/effective_model/provider_id"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let usage = match (turn.input_tokens, turn.output_tokens) {
        (Some(input), Some(output)) => WorkflowCallUsage::Known {
            input_tokens: input.max(0) as u64,
            output_tokens: output.max(0) as u64,
        },
        // A missing count leaves the total unknown, including when the
        // provider reported only one side of the pair.
        _ => WorkflowCallUsage::Unavailable {
            reason: WorkflowUsageUnavailableReason::ProviderReportedNoUsage,
        },
    };
    let usage = if primary_spend.incomplete || primary_spend.reported_usage {
        let spend = RecordedCallSpend::from_call_usage(&usage).with_attempt(primary_spend);
        if spend.reported_usage {
            WorkflowCallUsage::RecordedSpend {
                tokens: spend.tokens,
                incomplete: spend.incomplete,
            }
        } else {
            usage
        }
    } else {
        usage
    };
    Ok(WorkerStep::Reply(Box::new(AgentCallResult {
        output,
        usage,
        working_directory: resolved_working_directory.map(|placement| placement.path),
        served_model,
        served_family,
        provider_route,
        session_id: Some(session_id),
        thread_id: Some(thread_id),
        turn_id: Some(turn.id),
        worktree: None,
    })))
}

#[derive(Debug, thiserror::Error)]
pub(super) enum AgentCallRouteError {
    #[error("{0}")]
    Refused(String),
    #[error("AgentCallError: {0}")]
    Configuration(String),
}

impl From<GatewayError> for AgentCallRouteError {
    fn from(error: GatewayError) -> Self {
        match error {
            GatewayError::ValidationError(_) => Self::Refused(format!("AgentCallError: {error}")),
            _ => Self::Configuration(error.to_string()),
        }
    }
}

impl From<String> for AgentCallRouteError {
    fn from(message: String) -> Self {
        Self::Configuration(message)
    }
}

/// The catalogue selection and allowance for one dispatch attempt.
pub(super) struct AgentCallAdmission {
    agent_id: String,
    config: Box<swage_config::ResolvedConfig>,
    pub(super) primary_model: Option<String>,
    refusal: Option<GatewayError>,
    pub(super) route: Option<String>,
    /// Where the worker's model came from, as its turn records it.
    source: &'static str,
    /// The scope whose catalogue the worker's model was read in, where it
    /// is not the worker's own.
    catalogue_scope: Option<swage_storage::ModelProviderScope>,
    /// The catalogue a declared fallback is read in, where the call declares
    /// one, or why it could not be read.
    fallback: Option<Result<FallbackCatalogue, String>>,
}

/// The catalogue a declared fallback model is read in: the run's own, as
/// for any model the script names.
pub(super) struct FallbackCatalogue {
    config: Box<swage_config::ResolvedConfig>,
    /// The scope whose catalogue it is, where it is not the worker's own.
    scope: Option<swage_storage::ModelProviderScope>,
}

/// Held workers resolve their primary and fallback names when opened.
fn resolve_call_model(
    config: &swage_config::ResolvedConfig,
    model: &str,
    held_worker: bool,
) -> Result<String, GatewayError> {
    if !held_worker {
        return crate::turn::resolve_requested_turn_model(config, model);
    }
    if config.models.entries.contains_key(model) {
        return Ok(model.to_owned());
    }
    Err(GatewayError::ValidationError(format!(
        "unknown model '{model}': it is {}. Start a new worker with an offered model.",
        crate::turn::model_unavailable_reason(&config.models, model)
    )))
}

/// Record `model` as the worker session's own selection, read in `scope`'s
/// catalogue, or in the worker's own where `scope` is `None`, and
/// `identity` as the model its key named there.
async fn record_worker_model(
    state: &AppState,
    session_id: Uuid,
    model: Option<String>,
    scope: Option<&swage_storage::ModelProviderScope>,
    identity: Option<swage_storage::WorkflowModelIdentity>,
) -> Result<(), String> {
    state
        .storage
        .set_session_selected_model(session_id, model)
        .await
        .map_err(|error| error.to_string())?;
    for (key, value) in [
        (
            crate::turn::MODEL_CATALOGUE_SCOPE_METADATA_KEY,
            scope.map_or(Value::Null, |scope| serde_json::json!(scope)),
        ),
        (
            crate::turn::WORKER_MODEL_METADATA_KEY,
            identity.map_or(Value::Null, |identity| serde_json::json!(identity)),
        ),
    ] {
        state
            .storage
            .set_session_metadata_key(session_id, key, value)
            .await
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

/// Admit one dispatch attempt. A new worker's model is `worker_model`, as
/// it was chosen, read in the catalogue its choice names; a continued
/// worker keeps the model and catalogue it was created with.
pub(super) async fn resolve_agent_admission(
    state: &AppState,
    topic_id: Uuid,
    run_models: &swage_storage::WorkflowRunModels,
    request: &AgentCallRequest,
    worker_model: Option<&WorkerModel>,
) -> Result<AgentCallAdmission, AgentCallRouteError> {
    let chosen_by = worker_model.map_or(WorkerModelChoice::RunDefault, |model| model.choice);
    let pinned_model = worker_model.and_then(|model| model.key.as_deref());
    // Work on the conversation's model is refused by that model's name
    // before anything else can refuse it in other words.
    if request.session.is_none() && chosen_by == WorkerModelChoice::Conversation {
        let origin = super::staffing::inherited_catalogue_config(state, topic_id, run_models)
            .await
            .map_err(|error| error.message().to_owned())?;
        super::staffing::ensure_inherited_model_offered(&origin, run_models)
            .map_err(|error| AgentCallRouteError::Refused(format!("AgentCallError: {error}")))?;
    }
    // A continued worker's own selection decides whether its task's model is
    // read, so that is settled where its session is.
    let task_model =
        request.session.is_some() || worker_model.is_some_and(WorkerModel::left_to_configuration);
    let CallConfig {
        agent_id,
        mut config,
        selected_model,
        applied_scope,
        created_on,
        unmatched_refusal,
    } = resolve_agent_call_config(
        state,
        topic_id,
        chosen_by.catalogue(run_models),
        request,
        task_model,
    )
    .await?;
    // A declared fallback is a model the script names, so it is read in the
    // run's own catalogue, whichever catalogue the primary came from.
    let fallback = match declared_fallback_model(request) {
        None => None,
        Some(_) => {
            let named = WorkerModelChoice::Named.catalogue(run_models);
            Some(if named == chosen_by.catalogue(run_models) {
                Ok(FallbackCatalogue {
                    config: Box::new(config.clone()),
                    scope: applied_scope.clone(),
                })
            } else {
                resolve_agent_call_config(state, topic_id, named, request, false)
                    .await
                    .map(|call| FallbackCatalogue {
                        config: Box::new(call.config),
                        scope: call.applied_scope,
                    })
                    .map_err(|error| error.to_string())
            })
        }
    };
    let created_on = created_on.or_else(|| worker_model.and_then(|model| model.opened_on.clone()));
    let selected_model = selected_model
        .as_deref()
        .filter(|key| !key.trim().is_empty());
    if let (Some(captured), Some(selected)) = (pinned_model, selected_model)
        && captured != selected
    {
        return Err(AgentCallRouteError::Refused(format!(
            "AgentCallError: the captured model '{captured}' differs from the worker's model '{selected}'. Start a new worker with an offered model."
        )));
    }
    let stored_key = selected_model.or(pinned_model);
    // The worker's own model is refused by its name before anything else
    // can refuse the call in other words, even where it was the last model
    // offered: once switched off or gone, and once its key names a model
    // other than the one the worker was created on.
    if let Some(key) = stored_key {
        crate::turn::ensure_model_offered(
            &config.models,
            key,
            "The workflow worker's model",
            "Start a new worker with an offered model.",
        )?;
        if created_on.is_some() && model_identity(&config, key) != created_on {
            return Err(AgentCallRouteError::Refused(format!(
                "AgentCallError: The workflow worker's model '{key}' is now the name of a different model. Start a new worker with an offered model."
            )));
        }
    }
    // Nobody can choose another model while every model is switched off,
    // so that is said before any remedy that asks for one.
    crate::turn::ensure_any_model_offered(
        &config.models,
        "the workflow call",
        "Switch one on and try again.",
    )
    .map_err(AgentCallRouteError::from)?;
    if let Some(refusal) = unmatched_refusal {
        return Err(AgentCallRouteError::Refused(format!(
            "AgentCallError: {refusal}"
        )));
    }
    let primary = if let Some(key) = stored_key {
        Ok(Some(key.to_owned()))
    } else if let Some(model) = request.model.as_deref() {
        resolve_call_model(&config, model, request.worker.is_some()).map(Some)
    } else if let Err(error) = crate::turn::ensure_some_model_offered(
        &config.models,
        "the workflow call",
        "Switch one on or name an offered model on the call.",
    ) {
        Err(error)
    } else if !config.models.default.is_empty() && config.models.default_model().is_none() {
        let model = &config.models.default;
        let reason = crate::turn::model_unavailable_reason(&config.models, model);
        Err(GatewayError::ValidationError(format!(
            "unknown model '{model}': the workflow call's configured model is {reason}. Name an offered model on the call or update the agent's model."
        )))
    } else {
        Ok(None)
    };
    let (choice, primary_model, refusal) = match primary {
        Ok(key) => {
            config = crate::turn::effective_session_config(config, key.as_deref());
            if request.worker.is_none() {
                check_agent_effort_floor(state, &config, request).await?;
            }
            let key = key.or_else(|| {
                config
                    .models
                    .default_model()
                    .map(|_| config.models.default.clone())
            });
            (key.clone(), key, None)
        }
        Err(error) => {
            let Some((fallback, catalogue)) = declared_fallback_model(request)
                .filter(|_| pinned_model.is_none() && fallback_failure(&error).is_some())
                .zip(
                    fallback
                        .as_ref()
                        .and_then(|catalogue| catalogue.as_ref().ok()),
                )
                .and_then(|(model, catalogue)| {
                    resolve_call_model(&catalogue.config, model, request.worker.is_some())
                        .ok()
                        .map(|key| (key, catalogue))
                })
            else {
                return Err(AgentCallRouteError::from(error));
            };
            let route = swage_config::resolve_provider_route(
                &catalogue.config.models,
                &catalogue.config.providers,
                Some(&fallback),
            )
            .map(|route| route.provider_id.to_owned());
            (Some(fallback), None, Some((error, route)))
        }
    };
    let (refusal, route) = match refusal {
        Some((error, route)) => (Some(error), route),
        None => (
            None,
            swage_config::resolve_provider_route(
                &config.models,
                &config.providers,
                choice.as_deref(),
            )
            .map(|route| route.provider_id.to_owned()),
        ),
    };
    let source = if request.session.is_none() {
        chosen_by.source()
    } else if selected_model.is_some() {
        "conversation"
    } else {
        "configured_default"
    };
    Ok(AgentCallAdmission {
        agent_id,
        config: Box::new(config),
        primary_model,
        refusal,
        route,
        source,
        catalogue_scope: applied_scope,
        fallback,
    })
}

/// Who chose a new workflow worker's model. It is settled where the model
/// is chosen, and decides the catalogue the model is read in and how the
/// choice is recorded.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum WorkerModelChoice {
    /// The script named it: on the call, through a model role or with
    /// `workerModel(role)`. It is read in the run's own catalogue, and wins
    /// over anything the worker's agent says.
    Named,
    /// The worker's task or agent names it, in a definition or in the
    /// agent's own configuration, which it is read in.
    Agent,
    /// The agent's definition marks its work light: the Light work model of
    /// the agent's own configuration.
    LightWork,
    /// Nobody named it: the model of the conversation that started the run,
    /// read in the catalogue it came from.
    Conversation,
    /// Nobody named it and no conversation started the run: the run
    /// catalogue's default.
    RunDefault,
}

impl WorkerModelChoice {
    /// The catalogue the model is read in: a scope whose catalogue replaces
    /// the agent's own, or `None` for the agent's own.
    pub(super) fn catalogue(
        self,
        run_models: &swage_storage::WorkflowRunModels,
    ) -> Option<&swage_storage::WorkflowCatalogueScope> {
        match self {
            Self::Named | Self::RunDefault => run_models.catalogue_scope.as_ref(),
            Self::Conversation => run_models
                .inherited_scope
                .as_ref()
                .or(run_models.catalogue_scope.as_ref()),
            Self::Agent | Self::LightWork => None,
        }
    }

    /// How the worker's turn records where its model came from.
    fn source(self) -> &'static str {
        match self {
            Self::Named => "request",
            Self::LightWork => "light_work",
            Self::Conversation => "conversation",
            Self::Agent | Self::RunDefault => "configured_default",
        }
    }
}

/// A new workflow worker's model as it was chosen: who chose it, and the
/// catalogue key it is pinned to, where the choice pins one. A choice left
/// to the worker's configuration (its agent's or task's model, or a run
/// catalogue's default) pins none.
#[derive(Clone, Debug)]
pub(super) struct WorkerModel {
    pub(super) choice: WorkerModelChoice,
    pub(super) key: Option<String>,
    /// The model `key` named when a held worker opened on it, which its
    /// first turn has no session to read from.
    pub(super) opened_on: Option<swage_storage::WorkflowModelIdentity>,
}

impl WorkerModel {
    /// Whether the worker's task or agent still decides its model. Once a
    /// key is settled, or where neither named a model when it was chosen,
    /// what the task names now is not the worker's and is left unread.
    pub(super) fn left_to_configuration(&self) -> bool {
        self.choice == WorkerModelChoice::Agent && self.key.is_none()
    }
}

/// Choose the model of a new worker for agent `agent` and task `task`,
/// where the script names `named` or no model, as a delegated agent's is
/// chosen. A model the script names wins. Otherwise a model named for the
/// work, by its task or its agent's definition or agent configuration, is
/// left to the worker's own configuration; work the agent's definition
/// marks light takes the Light work model its own configuration offers;
/// anything else takes the model the run inherited from the conversation
/// that started it, else the run catalogue's default. A task or agent that
/// cannot be read here is refused when the call is admitted, in the call's
/// own words, so it is chosen for as one that names nothing.
pub(super) async fn choose_worker_model(
    state: &AppState,
    topic_id: Uuid,
    run_models: &swage_storage::WorkflowRunModels,
    agent: Option<&str>,
    task: Option<&str>,
    named: Option<&str>,
) -> WorkerModel {
    if let Some(named) = named {
        // A role's model was resolved when the run started.
        return WorkerModel {
            choice: WorkerModelChoice::Named,
            key: run_models
                .roles
                .values()
                .any(|bound| bound.as_deref() == Some(named))
                .then(|| named.to_owned()),
            opened_on: None,
        };
    }
    let unnamed = || match &run_models.inherited {
        Some(key) => WorkerModel {
            choice: WorkerModelChoice::Conversation,
            key: Some(key.clone()),
            opened_on: None,
        },
        None => WorkerModel {
            choice: WorkerModelChoice::RunDefault,
            key: None,
            opened_on: None,
        },
    };
    let left_to_agent = WorkerModel {
        choice: WorkerModelChoice::Agent,
        key: None,
        opened_on: None,
    };
    if let Some(task) = task {
        let Ok(definition) =
            crate::service::resolve_task_definition(state.storage.as_ref(), task).await
        else {
            return unnamed();
        };
        if definition
            .model_id
            .is_some_and(|model| !model.trim().is_empty())
        {
            return left_to_agent;
        }
    }
    let Ok(agent_id) = admitted_call_agent(state, topic_id, agent).await else {
        return unnamed();
    };
    let Ok(Some(topic)) = state.topic_store.get(topic_id).await else {
        return unnamed();
    };
    let Ok(own) =
        crate::turn::agent_model_choice(state, &topic.location(), &agent_id, topic_id).await
    else {
        return unnamed();
    };
    if own.names_model {
        return left_to_agent;
    }
    if own.light_work
        && let Ok(config) = crate::turn::load_session_config(state, &topic.location(), &agent_id)
        && let light = config.models.light_work_key("")
        && !light.is_empty()
    {
        return WorkerModel {
            choice: WorkerModelChoice::LightWork,
            key: Some(light.to_owned()),
            opened_on: None,
        };
    }
    unnamed()
}

/// The agent a new workflow worker runs as. A script that names one names
/// an agent as any caller does, admitted before its files are read; one that
/// names none runs the workflow's own bare worker.
pub(super) async fn admitted_call_agent(
    state: &AppState,
    topic_id: Uuid,
    agent: Option<&str>,
) -> Result<String, AgentCallRouteError> {
    match agent {
        Some(agent) => crate::service::admitted_agent_selector(state, topic_id, agent)
            .await
            .map_err(AgentCallRouteError::from),
        None => Ok(BARE_WORKFLOW_AGENT_ID.to_owned()),
    }
}

/// A call's configuration, read in one catalogue.
struct CallConfig {
    agent_id: String,
    config: swage_config::ResolvedConfig,
    /// A continued worker's own selection.
    selected_model: Option<String>,
    /// The scope whose catalogue replaced the agent's own, where one did.
    applied_scope: Option<swage_storage::ModelProviderScope>,
    /// The model a continued worker's key named when it was created.
    created_on: Option<swage_storage::WorkflowModelIdentity>,
    /// Why a continued worker has no model it can run on, where an upgrade
    /// could not match its earlier choice.
    unmatched_refusal: Option<String>,
}

/// A continued worker keeps the catalogue it opened on, including when
/// its right to post on a board is checked between turns.
pub(super) fn continued_catalogue(
    session: &swage_storage::Session,
) -> Option<swage_storage::WorkflowCatalogueScope> {
    crate::turn::recorded_catalogue_scope(session).map(|scope| {
        swage_storage::WorkflowCatalogueScope {
            topic_id: scope.topic_id,
            agent_id: Some(scope.agent_id),
        }
    })
}

/// Read a call's configuration in `catalogue_scope`'s catalogue (or, for a
/// continued worker, the one it was created on). `task_model` applies the
/// model the call's task names, except for a continued worker whose session
/// records the model it opened on.
async fn resolve_agent_call_config(
    state: &AppState,
    topic_id: Uuid,
    catalogue_scope: Option<&swage_storage::WorkflowCatalogueScope>,
    request: &AgentCallRequest,
    task_model: bool,
) -> Result<CallConfig, AgentCallRouteError> {
    let (agent_id, selected_model, task_id, unmatched_refusal, catalogue_scope, created_on) =
        match request.session.as_ref() {
            Some(session_ref) => {
                let session = state
                    .storage
                    .get_session(session_ref.session_id)
                    .await
                    .map_err(|error| error.to_string())?
                    .ok_or_else(|| {
                        format!("session {} no longer exists", session_ref.session_id)
                    })?;
                let unmatched_refusal = crate::turn::unmatched_model_refusal(
                    &session,
                    "Choose an offered model and try again.",
                );
                // A continued worker keeps the catalogue its model was read in
                // when it was created.
                let recorded = continued_catalogue(&session);
                let created_on = crate::turn::recorded_worker_model(&session);
                (
                    session.agent_id,
                    session.selected_model_id,
                    session.dispatch_bounds.task_definition_id,
                    unmatched_refusal,
                    recorded,
                    created_on,
                )
            }
            None => {
                let agent_id = match (request.worker, request.agent.as_deref()) {
                    // A held worker's opening pinned its agent, just as it pinned its model.
                    (Some(_), Some(id)) => {
                        crate::service::admit_named_agent(state.storage.as_ref(), id, topic_id)
                            .await?
                            .definition
                            .id
                    }
                    (_, agent) => admitted_call_agent(state, topic_id, agent).await?,
                };
                (
                    agent_id,
                    None,
                    request.task.clone(),
                    None,
                    catalogue_scope.cloned(),
                    None,
                )
            }
        };
    let topic = state
        .topic_store
        .get(topic_id)
        .await
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("topic {topic_id} no longer exists"))?;
    let mut config = crate::turn::load_session_config(state, &topic.location(), &agent_id)
        .map_err(|error| error.to_string())?;
    let mut applied_scope = None;
    if let Some(scope) = catalogue_scope {
        let scoped = super::staffing::scoped_catalogue_config(state, &scope)
            .await
            .map_err(|error| error.message().to_owned())?;
        crate::turn::WorkflowModelCatalogue::capture(&scoped).apply(&mut config);
        applied_scope = Some(swage_storage::ModelProviderScope {
            topic_id: scope.topic_id,
            agent_id: scope
                .agent_id
                .unwrap_or_else(|| swage_config::RESERVED_WORKFLOW_AGENT_ID.to_owned()),
        });
    }
    config = crate::turn::apply_stored_agent_definition(state, config, &agent_id, topic_id, None)
        .await?;
    if let Some(task_id) = task_id {
        let mut definition =
            crate::service::resolve_task_definition(state.storage.as_ref(), &task_id).await?;
        let holds_its_model = selected_model
            .as_deref()
            .is_some_and(|model| !model.trim().is_empty());
        if !task_model || holds_its_model {
            definition.model_id = None;
        }
        config = crate::turn::apply_task_definition(config, &definition, &state.tool_names())
            .map_err(|error| error.to_string())?;
    }
    Ok(CallConfig {
        agent_id,
        config,
        selected_model,
        applied_scope,
        created_on,
        unmatched_refusal,
    })
}

/// Which model `key` names in `config`, where it names one.
pub(super) fn model_identity(
    config: &swage_config::ResolvedConfig,
    key: &str,
) -> Option<swage_storage::WorkflowModelIdentity> {
    config
        .models
        .entries
        .get(key)
        .map(|entry| swage_storage::WorkflowModelIdentity {
            provider_id: entry.provider_id.clone(),
            model_id: entry.model_id.clone(),
        })
}

/// Check whether the resolved model can serve the call's minimum effort.
async fn check_agent_effort_floor(
    state: &AppState,
    config: &swage_config::ResolvedConfig,
    request: &AgentCallRequest,
) -> Result<(), AgentCallRouteError> {
    let Some(floor) = request.min_effort else {
        return Ok(());
    };
    let continued_session_metadata = match request.session.as_ref() {
        Some(session_ref) => state
            .storage
            .get_session(session_ref.session_id)
            .await
            .map_err(|error| error.to_string())?
            .and_then(|session| session.metadata),
        None => None,
    };
    let pinned_no_effort = serde_json::json!({"effort": null});
    let requested = crate::turn::requested_effort(
        request.effort,
        if request.worker.is_some() {
            Some(&pinned_no_effort)
        } else {
            continued_session_metadata.as_ref()
        },
        None,
        config,
    )
    .map_err(AgentCallRouteError::from)?;
    // The catalogue id, as a script names the model.
    let model = &config.models.default;
    let shortfall = match requested {
        None => Some(format!(
            "no effort is set for the call and model '{model}' has no default effort"
        )),
        Some(requested) => {
            let resolved = crate::turn::served_effort(config, requested);
            match (resolved.control, resolved.served_level()) {
                (swage_core::EffortControl::Omitted, _) => {
                    Some(format!("model '{model}' takes no effort control"))
                }
                // Every level is at or above `off`, so that floor admits a
                // switch whichever way it is served.
                (_, None) if floor == swage_core::Effort::Off => None,
                (_, None) => Some(format!(
                    "model '{model}' takes no effort level: {requested} switches its reasoning on at its own depth"
                )),
                (_, Some(served)) => (served < floor)
                    .then(|| format!("model '{model}' would serve {requested} as {served}")),
            }
        }
    };
    match shortfall {
        None => Ok(()),
        Some(shortfall) => Err(AgentCallRouteError::Refused(format!(
            "EffortFloorError: the call accepts no effort below {floor} (minEffort), but {shortfall}"
        ))),
    }
}

/// The fallback model a call may fall back to, if it declared one it is
/// eligible to use. A continued worker keeps the model resolved at creation.
fn declared_fallback_model(request: &AgentCallRequest) -> Option<&str> {
    request
        .session
        .is_none()
        .then_some(request.fallback_model.as_deref())
        .flatten()
}

struct LiveWorker<'a> {
    state: &'a AppState,
    run_id: Uuid,
    entry_id: Uuid,
}

impl Drop for LiveWorker<'_> {
    fn drop(&mut self) {
        self.state
            .active_workflow_workers
            .lock()
            .expect("workflow worker liveness")
            .remove(&self.entry_id);
        let _ = self.state.broadcast.send(ServerEvent::WorkflowRunUpdated {
            run_id: self.run_id,
        });
    }
}

/// A worker occupies one of the run's places while dispatching and
/// settling, but gives it back while the person considers a question.
pub(super) struct WorkerPlace {
    semaphore: Arc<tokio::sync::Semaphore>,
    permit: Option<tokio::sync::OwnedSemaphorePermit>,
}

impl WorkerPlace {
    pub(super) async fn take(
        semaphore: Arc<tokio::sync::Semaphore>,
        stop: &CancellationToken,
    ) -> Result<Self, WorkflowHostError> {
        let mut place = Self {
            semaphore,
            permit: None,
        };
        place.acquire(stop).await?;
        Ok(place)
    }

    pub(super) fn release(&mut self) {
        self.permit = None;
    }

    pub(super) async fn acquire(
        &mut self,
        stop: &CancellationToken,
    ) -> Result<(), WorkflowHostError> {
        let permit = tokio::select! {
            biased;
            () = stop.cancelled() => return Err("WorkflowCancelledError".into()),
            permit = self.semaphore.clone().acquire_owned() => permit.map_err(|_| "workflow concurrency gate closed")?,
        };
        if stop.is_cancelled() {
            return Err("WorkflowCancelledError".into());
        }
        self.permit = Some(permit);
        Ok(())
    }
}

pub(super) struct WorkerBudget<'a> {
    pub(super) place: &'a mut WorkerPlace,
    pub(super) routes: &'a RouteAdmission,
    pub(super) primary: &'a AttemptAdmission,
    pub(super) legacy: &'a AttemptAdmission,
    pub(super) reservations: &'a mut CallReservations,
    pub(super) already_charged: Option<&'a CallSpend>,
}

pub(super) async fn complete_agent_entry(
    state: &AppState,
    run_id: Uuid,
    topic_id: Uuid,
    dispatch_bound_agent_ids: &[String],
    dispatch_bound_task_definition_ids: &[String],
    entry: &swage_storage::WorkflowJournalRecord,
    request: AgentCallRequest,
    resolved_working_directory: Option<ResolvedWorkerPlacement>,
    cancellation: CancellationToken,
    mut budget: WorkerBudget<'_>,
    admission: Option<AgentCallAdmission>,
    worker_model: Option<WorkerModel>,
) -> (Result<AgentCallResult, WorkflowHostError>, CallSpend) {
    let entry_id = entry.id;
    state
        .active_workflow_workers
        .lock()
        .expect("workflow worker liveness")
        .insert(
            entry_id,
            swage_workflow::WorkerLiveness {
                started_at: entry.started_at.to_rfc3339(),
                first_evidence_at: None,
            },
        );
    let _live = LiveWorker {
        state,
        run_id,
        entry_id,
    };
    let _ = state
        .broadcast
        .send(ServerEvent::WorkflowRunUpdated { run_id });
    let worktree_seq = resolved_working_directory
        .as_ref()
        .and_then(|placement| placement.worktree_seq);
    let result = run_ephemeral_agent_call_with_admission(
        state,
        run_id,
        topic_id,
        dispatch_bound_agent_ids,
        dispatch_bound_task_definition_ids,
        entry_id,
        request,
        resolved_working_directory,
        cancellation,
        Some(entry),
        Some(&mut budget),
        admission,
        worker_model,
    )
    .await;
    let spend =
        read_worker_spend(state, run_id, entry_id, budget.legacy, result.as_ref().ok()).await;
    let liveness = workflow_worker_liveness(state, entry_id);
    let result = async {
        let mut result = result?;
        if let Some(worktree_seq) = worktree_seq {
            #[cfg(test)]
            super::staged_pauses::workflow_pause_test_hook::pause(
                super::staged_pauses::PAUSE_BEFORE_WORKER_WORKTREE_FINISH,
                topic_id,
            )
            .await;
            let completion = state.worktree_host.finish(run_id, worktree_seq).await?;
            result.worktree = Some(swage_workflow::WorktreeCompletion {
                base_commit: completion.base_commit,
                tip_commit: completion.tip_commit,
                changed: completion.changed,
                removed: completion.removed,
            });
        }
        Ok::<_, WorkflowHostError>(result)
    }
    .await;
    let cancelled = result
        .as_ref()
        .is_err_and(|error| error.to_string() == "WorkflowCancelledError");
    if (result.is_ok() || cancelled)
        && let Some(liveness) = &liveness
        && let Err(error) = state
            .storage
            .set_workflow_journal_terminal_metadata(
                entry_id,
                serde_json::json!({ "liveness": liveness }),
            )
            .await
    {
        tracing::warn!(journal_entry_id = %entry_id, %error, "could not persist workflow worker liveness");
    }
    let result = match result {
        Ok(mut result) => {
            let total = spend.aggregate();
            if total.reported_usage
                && (total.incomplete || result.usage.known_total() != Some(total.tokens))
            {
                result.usage = WorkflowCallUsage::RecordedSpend {
                    tokens: total.tokens,
                    incomplete: total.incomplete,
                };
            }
            let mut journal_result =
                serde_json::to_value(&result).expect("agent result serialises");
            if result.provider_route.is_none() {
                journal_result["ledger"] = serde_json::json!(WorkflowBudgetLedger::Fallback);
            }
            journal_result["attempt_spend"] = serde_json::json!(spend.attempts);
            state
                .complete_workflow_journal_entry(entry_id, journal_result)
                .await
                .map(|_| result)
                .map_err(|error| WorkflowHostError::Message(error.to_string()))
        }
        Err(error) => Err(error),
    };
    // If success could not be recorded, persist the failure with the spend
    // already read from its turns. The charge also survives a second write failure.
    if let Err(error) = &result
        && !cancelled
        && let Err(problem) = state
            .fail_workflow_worker(entry_id, &error.to_string(), None, liveness, &spend)
            .await
    {
        tracing::warn!(journal_entry_id = %entry_id, %problem, "could not settle failed workflow worker");
    }
    (result, spend)
}

async fn read_worker_spend(
    state: &AppState,
    run_id: Uuid,
    entry_id: Uuid,
    admission: &AttemptAdmission,
    result: Option<&AgentCallResult>,
) -> CallSpend {
    match state.storage.list_workflow_journal(run_id).await {
        Ok(journal) => {
            if let Some(entry) = journal.iter().find(|entry| entry.id == entry_id) {
                return worker_call_spend(state.storage.as_ref(), entry, admission).await;
            }
        }
        Err(error) => {
            tracing::warn!(journal_entry_id = %entry_id, %error, "could not read worker attempts for token accounting")
        }
    }
    let usage = result.map_or_else(
        || RecordedCallSpend::from_usage(None),
        |result| RecordedCallSpend::from_call_usage(&result.usage),
    );
    CallSpend {
        attempts: vec![AttemptSpend {
            admission: admission.clone(),
            usage,
        }],
    }
}

pub(super) fn classify_agent_call_failure(
    error: WorkflowHostError,
    host_reference: String,
    decode_replayed_schema_marker: bool,
) -> WorkflowHostError {
    match error {
        WorkflowHostError::SchemaExhausted { message, .. } => WorkflowHostError::SchemaExhausted {
            host_reference: Some(host_reference),
            message,
        },
        WorkflowHostError::Message(message)
            if decode_replayed_schema_marker && message.starts_with("SchemaExhaustedError:") =>
        {
            WorkflowHostError::SchemaExhausted {
                host_reference: Some(host_reference),
                message,
            }
        }
        WorkflowHostError::AgentCall { .. } => error,
        WorkflowHostError::Message(message)
            if message.starts_with("BudgetExceededError:")
                || message.starts_with("BudgetUsageUnavailableError:") =>
        {
            WorkflowHostError::Message(message)
        }
        WorkflowHostError::Message(message) => WorkflowHostError::AgentCall {
            host_reference,
            message,
        },
    }
}

pub(super) fn validate_agent_call(request: &AgentCallRequest) -> Result<(), String> {
    let Some(schema) = request.schema.as_ref() else {
        return Ok(());
    };
    jsonschema::validator_for(schema)
        .map(|_| ())
        .map_err(|error| format!("InvalidAgentSchemaError: agent schema is invalid: {error}"))
}

#[cfg(test)]
mod tests;
