//! One engine generation of a run, from launch to its settled record.
//!
//! A launch replays the journal, starts the command loop and the engine on
//! a thread of its own, and when the engine ends settles the run: its state,
//! terminal budget, terminal account and handover. A parked run gives its
//! generation up and a resumed one starts another, so a generation removes
//! only its own entry from the active runs.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use serde_json::Value;
use swage_protocol::client::workflow::{WorkflowRun, WorkflowRunCancellation};
use swage_storage::{NewAuditEvent, WorkflowRunRecord};
use swage_workflow::{EngineLimits, ScriptCapabilities, WorkflowEngine, WorkflowHost};
use tokio::sync::{Mutex, mpsc};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::budget::terminal_budget_accounting_from_journal;
use super::captured_sources::captured_sources_grant_for_run;
use super::command_loop::{PARK_TIMER_THRESHOLD_MS, run_host_commands_with_budget};
use super::ending::{WorkflowRunOutcome, finalise_workflow_run};
use super::handover::{degraded_failed_run_handover, durable_failed_agent_call_handover};
use super::host::{ChannelWorkflowHost, HostCommandAdmission};
use super::internal;
use super::journal::{is_agent_call_admission_refusal, is_positional_journal_entry};
use super::run_projection::{budget_wire, run_wire};
use super::start::ServedTurn;
use super::worker_placement::runtime_worker_placement;

use crate::error::ApiError;
use crate::state::AppState;
use crate::websocket::ServerEvent;

#[cfg(test)]
use super::staged_pauses::workflow_cleanup_test_hook;

/// One engine generation of a run as a Stop reaches it.
///
/// `stop` records that a Stop was accepted; `halt` is the engine's own halt,
/// a child of the gateway's shutdown. A Stop cancels both together, under the
/// active-run lock, so from the moment it is accepted the engine is halted,
/// and a generation whose engine has not started yet never starts it.
/// `result_taken` is set, under the same lock, once the supervisor has taken
/// the engine's result: a Stop after it halts the work still draining and
/// leaves the run's ending the engine's own. The Stop's requester is kept
/// with it, so a cancelled ending names who stopped the run even where the
/// request's own record could not be written.
#[derive(Clone, Debug)]
pub(crate) struct ActiveWorkflowRun {
    stop: CancellationToken,
    halt: CancellationToken,
    result_taken: Arc<AtomicBool>,
    requester: Arc<StdMutex<Option<StopRequester>>>,
}

/// Who stopped a generation, and whether that request is already recorded.
#[derive(Clone, Debug)]
struct StopRequester {
    cancellation: WorkflowRunCancellation,
    recorded: bool,
}

impl PartialEq for ActiveWorkflowRun {
    fn eq(&self, other: &Self) -> bool {
        self.stop == other.stop
    }
}

impl ActiveWorkflowRun {
    fn new(halt: CancellationToken) -> Self {
        Self {
            stop: CancellationToken::new(),
            halt,
            result_taken: Arc::new(AtomicBool::new(false)),
            requester: Arc::new(StdMutex::new(None)),
        }
    }

    /// Stop the run for `cancellation`'s requester, `recorded` saying whether
    /// that request is already in the audit trail: mark the Stop and halt
    /// the engine and its in-flight work.
    pub(crate) fn request_stop(&self, cancellation: WorkflowRunCancellation, recorded: bool) {
        self.requester
            .lock()
            .expect("stop requester")
            .get_or_insert(StopRequester {
                cancellation,
                recorded,
            });
        self.stop.cancel();
        self.halt.cancel();
    }

    fn requester(&self) -> Option<StopRequester> {
        self.requester.lock().expect("stop requester").clone()
    }

    /// Whether a Stop has been accepted for this generation.
    pub(crate) fn is_stopped(&self) -> bool {
        self.stop.is_cancelled()
    }

    /// Whether the engine's result was taken before a Stop could end the run
    /// as cancelled. Read and set under the active-run lock.
    pub(crate) fn result_taken(&self) -> bool {
        self.result_taken.load(Ordering::SeqCst)
    }

    #[cfg(test)]
    pub(super) fn new_for_test() -> Self {
        Self::new(CancellationToken::new())
    }
}

/// A limit crossed inside the isolate is the engine's doing, not the
/// script's: the record names the reason beside the failed run.
fn engine_termination_event(run_id: Uuid, reason: swage_workflow::Termination) -> NewAuditEvent {
    NewAuditEvent {
        id: Uuid::new_v4().to_string(),
        session_id: None,
        entity_kind: "workflow_run".into(),
        entity_id: run_id.to_string(),
        event_kind: "engine_terminated".into(),
        summary: reason.to_string(),
        metadata: serde_json::json!({"reason": reason.reason()}),
    }
}

/// What the engine handed back, and whether its halt had been signalled by
/// the time it did: an engine that returned unhalted ended on its own,
/// whatever stops the gateway afterwards.
struct EngineReturn {
    result: Result<String, swage_workflow::WorkflowEngineError>,
    halted: bool,
}

pub(super) async fn launch_existing_run(
    state: AppState,
    record: WorkflowRunRecord,
    source: String,
    delivery_grant: Option<Value>,
) -> Result<WorkflowRun, ApiError> {
    launch_existing_run_for_start(state, record, source, delivery_grant, None).await
}

/// Launch a generation of a run its record already holds as running.
///
/// The launch runs apart from its caller, so a caller that goes away while
/// the journal is read cannot leave the run recorded as running with nothing
/// to run it; and a launch that fails before its engine is installed ends
/// the run as failed rather than leaving it so.
pub(super) async fn launch_existing_run_for_start(
    state: AppState,
    record: WorkflowRunRecord,
    source: String,
    delivery_grant: Option<Value>,
    served: Option<ServedTurn>,
) -> Result<WorkflowRun, ApiError> {
    launch_detached(
        state,
        record,
        source,
        delivery_grant,
        served,
        UnlaunchedRun::Ends,
    )
    .await
}

/// Launch again a run claimed back to running from `interrupted` or
/// `parked`, as [`launch_existing_run`] does, except that a launch which
/// fails before its engine is installed returns the run to `interrupted`
/// for the next wake pass rather than ending it: its script ran before and
/// the failure is the launch's, not the run's.
pub(super) async fn relaunch_existing_run(
    state: AppState,
    record: WorkflowRunRecord,
    source: String,
    delivery_grant: Option<Value>,
) -> Result<WorkflowRun, ApiError> {
    launch_detached(
        state,
        record,
        source,
        delivery_grant,
        None,
        UnlaunchedRun::ReturnsToInterrupted,
    )
    .await
}

/// What becomes of a run whose launch failed before its engine was installed.
#[derive(Clone, Copy)]
enum UnlaunchedRun {
    Ends,
    ReturnsToInterrupted,
}

async fn launch_detached(
    state: AppState,
    record: WorkflowRunRecord,
    source: String,
    delivery_grant: Option<Value>,
    served: Option<ServedTurn>,
    unlaunched: UnlaunchedRun,
) -> Result<WorkflowRun, ApiError> {
    tokio::spawn(async move {
        let prepared = match prepare_generation(&state, &record).await {
            Ok(prepared) => prepared,
            Err(error) => {
                match unlaunched {
                    UnlaunchedRun::Ends => {
                        fail_unlaunched_run(&state, &record, error.message()).await;
                    }
                    UnlaunchedRun::ReturnsToInterrupted => {
                        return_unlaunched_run(&state, record.id).await;
                    }
                }
                return Err(error);
            }
        };
        Ok(start_generation(state, record, source, delivery_grant, served, prepared).await)
    })
    .await
    .map_err(internal)?
}

/// What a generation reads from the record before anything of it runs.
struct PreparedGeneration {
    started: WorkflowRun,
    captured_sources_grant: bool,
    journal: Vec<swage_storage::WorkflowJournalRecord>,
    args_json: String,
}

async fn prepare_generation(
    state: &AppState,
    record: &WorkflowRunRecord,
) -> Result<PreparedGeneration, ApiError> {
    let captured_sources_grant = captured_sources_grant_for_run(state, record).await?;
    let started = run_wire(record.clone())?;
    let args_json = serde_json::to_string(&record.args).map_err(internal)?;
    state
        .storage
        .create_audit_event(NewAuditEvent {
            id: Uuid::new_v4().to_string(),
            session_id: None,
            entity_kind: "workflow_run".into(),
            entity_id: record.id.to_string(),
            event_kind: "started".into(),
            summary: "Workflow run started".into(),
            metadata: serde_json::json!({"topic_id": record.topic_id, "models": &started.models}),
        })
        .await
        .map_err(internal)?;
    #[cfg(test)]
    super::staged_pauses::workflow_pause_test_hook::pause(
        super::staged_pauses::PAUSE_BEFORE_LAUNCH_JOURNAL_READ,
        record.id,
    )
    .await;
    let journal = state
        .storage
        .list_workflow_journal(record.id)
        .await
        .map_err(internal)?;
    Ok(PreparedGeneration {
        started,
        captured_sources_grant,
        journal,
        args_json,
    })
}

/// Put a run whose launch failed back to `interrupted`, where the wake pass
/// takes it up again, rather than leave it recorded as running with no
/// engine. A write that fails is tried again apart from the caller, so the
/// wake pass is not held up, until it succeeds; a gateway that stops first
/// leaves the run `running`, and the next start marks it interrupted.
pub(super) async fn return_unlaunched_run(state: &AppState, run_id: Uuid) {
    if try_return_unlaunched_run(state, run_id).await {
        return;
    }
    let state = state.clone();
    tokio::spawn(async move {
        let mut pause = ENDING_RETRY_FIRST;
        loop {
            tokio::select! {
                () = state.workflow_shutdown.cancelled() => return,
                () = tokio::time::sleep(pause) => {}
            }
            if try_return_unlaunched_run(&state, run_id).await {
                return;
            }
            pause = (pause * 2).min(ENDING_RETRY_LONGEST);
        }
    });
}

/// One attempt at [`return_unlaunched_run`]'s write. True once nothing is
/// left to do: the run is back to `interrupted`, or had already moved on.
async fn try_return_unlaunched_run(state: &AppState, run_id: Uuid) -> bool {
    match state
        .storage
        .try_transition_workflow_run_state(run_id, "running", "interrupted")
        .await
    {
        Ok(returned) => {
            if returned {
                let _ = state
                    .broadcast
                    .send(ServerEvent::WorkflowRunUpdated { run_id });
            }
            true
        }
        Err(problem) => {
            tracing::warn!(%run_id, %problem, "could not return a workflow run that failed to launch to interrupted; trying again");
            false
        }
    }
}

/// End a run whose generation could not be prepared. Where even this write
/// fails, the run is returned to `interrupted` for the wake pass.
async fn fail_unlaunched_run(state: &AppState, record: &WorkflowRunRecord, problem: &str) {
    let error = format!("the workflow run could not be launched: {problem}");
    let handover = serde_json::to_value(degraded_failed_run_handover(Some(&error)))
        .expect("workflow handover serialises to JSON");
    let ended = finalise_workflow_run(
        state,
        record.id,
        &budget_wire(&record.budget),
        WorkflowRunOutcome {
            expected_state: "running",
            state: "failed",
            output: None,
            handover: Some(handover),
            error: Some(error),
            cancellation: None,
            events: Vec::new(),
        },
    )
    .await;
    match ended {
        Ok(true) => announce_ending(state, record.id).await,
        Ok(false) => {}
        Err(problem) => {
            tracing::warn!(run_id = %record.id, %problem, "could not end a workflow run that failed to launch");
            return_unlaunched_run(state, record.id).await;
        }
    }
}

/// The first pause before a failed ending's write is tried again, and the
/// longest.
const ENDING_RETRY_FIRST: std::time::Duration = std::time::Duration::from_millis(100);
const ENDING_RETRY_LONGEST: std::time::Duration = std::time::Duration::from_secs(5);

/// Write a run's ending, trying again while the write fails, so the outcome
/// the engine settled is the one written and never one a replay reaches.
/// Once a write has failed, the outcome is also recorded on its own
/// ([`super::reached_ending`]), so a gateway that stops before the ending is
/// written leaves the next start that ending to write rather than a script
/// to replay. Returns whether this ending was written. False when the run
/// had already moved on, or when the gateway began stopping with the ending
/// unwritten: the run then stays `running` for the next start, which writes
/// the recorded ending, or — where not even that record could be written —
/// ends it as cancelled if a Stop was recorded for it and otherwise replays
/// it from its journal, as after a crash before its ending.
async fn write_ending_until_written(
    state: &AppState,
    run_id: Uuid,
    budget: &swage_protocol::client::workflow::WorkflowBudget,
    outcome: WorkflowRunOutcome,
) -> bool {
    let mut pause = ENDING_RETRY_FIRST;
    let mut told = false;
    let mut reached_recorded = false;
    loop {
        match finalise_workflow_run(state, run_id, budget, outcome.clone()).await {
            Ok(written) => return written,
            Err(problem) => {
                tracing::warn!(%run_id, %problem, "could not write the workflow run's ending; trying again");
                if !told {
                    // Open views are told the run is still settling.
                    told = true;
                    let _ = state
                        .broadcast
                        .send(ServerEvent::WorkflowRunUpdated { run_id });
                }
                if !reached_recorded {
                    match state
                        .storage
                        .create_audit_event(super::reached_ending::reached_ending_event(
                            run_id, &outcome,
                        ))
                        .await
                    {
                        Ok(_) => reached_recorded = true,
                        Err(problem) => {
                            tracing::warn!(%run_id, %problem, "could not record the workflow run's reached ending; trying again");
                        }
                    }
                }
            }
        }
        tokio::select! {
            () = state.workflow_shutdown.cancelled() => {
                tracing::warn!(%run_id, "the gateway stopped before the workflow run's ending was written");
                return false;
            }
            () = tokio::time::sleep(pause) => {}
        }
        pause = (pause * 2).min(ENDING_RETRY_LONGEST);
    }
}

/// Tell open views a run has ended, with the record as it now stands.
pub(super) async fn announce_ending(state: &AppState, run_id: Uuid) {
    crate::turn::deliver_workflow_arrivals(state, Some(run_id)).await;
    match state.storage.get_workflow_run(run_id).await {
        Ok(Some(record)) => match run_wire(record) {
            Ok(run) => {
                let _ = state.broadcast.send(ServerEvent::WorkflowRunCompleted {
                    event: swage_protocol::client::workflow::WorkflowRunCompletedEvent { run },
                });
            }
            Err(_) => {
                let _ = state
                    .broadcast
                    .send(ServerEvent::WorkflowRunUpdated { run_id });
            }
        },
        _ => {
            let _ = state
                .broadcast
                .send(ServerEvent::WorkflowRunUpdated { run_id });
        }
    }
}

/// Install a generation and start its engine and supervisor. Nothing here
/// fails: from the moment the generation is installed, its supervisor is
/// what ends the run.
async fn start_generation(
    state: AppState,
    record: WorkflowRunRecord,
    source: String,
    delivery_grant: Option<Value>,
    served: Option<ServedTurn>,
    prepared: PreparedGeneration,
) -> WorkflowRun {
    let PreparedGeneration {
        started,
        captured_sources_grant,
        journal,
        args_json,
    } = prepared;
    let topic_id = record.topic_id;
    let run_budget = budget_wire(&record.budget);
    // The engine's halt is a child of the gateway's shutdown, so the gateway
    // stopping halts each engine at once (see `AppState::workflow_shutdown`);
    // a person's Stop halts it through the generation. Parking halts it too,
    // without marking a Stop: the park guard admits no in-flight work or
    // armed timers, so a park halts nothing else alive.
    let halt = state.workflow_shutdown.child_token();
    let generation = ActiveWorkflowRun::new(halt.clone());
    state
        .active_workflow_runs
        .lock()
        .await
        .insert(record.id, generation.clone());
    let _ = state.broadcast.send(ServerEvent::WorkflowRunStarted {
        event: swage_protocol::client::workflow::WorkflowRunStartedEvent {
            run: started.clone(),
        },
    });
    #[cfg(test)]
    super::staged_pauses::workflow_pause_test_hook::pause(
        super::staged_pauses::PAUSE_AFTER_START_ANNOUNCEMENT,
        record.id,
    )
    .await;
    let park = CancellationToken::new();
    let generation_ended = CancellationToken::new();
    {
        let generation_ended = generation_ended.clone();
        let park = park.clone();
        let halt = halt.clone();
        tokio::spawn(async move {
            tokio::select! {
                biased;
                () = generation_ended.cancelled() => {}
                () = park.cancelled() => halt.cancel(),
            }
        });
    }
    let (result_tx, result_rx) = tokio::sync::oneshot::channel::<EngineReturn>();
    let (host_tx, host_rx) = mpsc::unbounded_channel();
    // Terminal budget rows are audit records, not script commands. Keeping
    // them out of positional replay preserves the command sequence when a
    // failed or cancelled run is later resumed for recovery.
    let replay = journal
        .into_iter()
        .filter(is_positional_journal_entry)
        .collect::<Vec<_>>();
    // Admission and budget refusals use no call allowance.
    let initial_agent_calls = replay
        .iter()
        .filter(|entry| entry.kind == "agent_call" && !is_agent_call_admission_refusal(entry))
        .count() as u32;
    let initial_accounting = terminal_budget_accounting_from_journal(&replay, &run_budget);
    let live_budget = Arc::new(StdMutex::new(initial_accounting.live_reading(&run_budget)));
    let agent_calls = Arc::new(AtomicU32::new(initial_agent_calls));
    let token_budget = Arc::new(Mutex::new(initial_accounting));
    let failed_agent_calls = Arc::new(Mutex::new(std::collections::HashMap::new()));
    let host_admission = Arc::new(StdMutex::new(HostCommandAdmission {
        legacy_worker_options_through: record.legacy_worker_options_through,
        ..Default::default()
    }));
    let host = run_host_commands_with_budget(
        state.clone(),
        record.id,
        topic_id,
        record.dispatch_bound_agent_ids.clone(),
        record.dispatch_bound_task_definition_ids.clone(),
        record
            .inherited_worker_placement
            .as_ref()
            .map(runtime_worker_placement),
        delivery_grant.clone(),
        run_budget.clone(),
        replay,
        Arc::clone(&agent_calls),
        Arc::clone(&live_budget),
        Arc::clone(&token_budget),
        Arc::clone(&failed_agent_calls),
        park.clone(),
        PARK_TIMER_THRESHOLD_MS,
        Arc::clone(&host_admission),
        host_rx,
    );
    let host_task = match served.as_ref().and_then(|served| served.work.clone()) {
        Some(work) => tokio::spawn(work.within(host)),
        None => tokio::spawn(host),
    };
    let host: Arc<dyn WorkflowHost> = Arc::new(ChannelWorkflowHost {
        tx: host_tx,
        admission: host_admission,
        live_budget,
    });
    let models = swage_workflow::RoleModels {
        predates_role_work: record.legacy_worker_options_through.is_some()
            && record.models.predates_role_work,
        keys: record.models.roles.clone(),
        families: record.models.role_families.clone(),
        family_names: swage_context::working_norms::ModelFamily::names()
            .map(str::to_owned)
            .collect(),
    };
    // Composition is a top-level capability only: a child run (one carrying
    // parentage) gets no `workflow()`, which bounds nesting to one level.
    let capabilities = ScriptCapabilities {
        delivery: delivery_grant.is_some(),
        composition: record.parent_run_id.is_none(),
        captured_sources: captured_sources_grant,
    };
    #[cfg(test)]
    if served.is_some()
        && let Some(session_id) = record.dispatching_session_id
    {
        super::staged_pauses::workflow_pause_test_hook::pause(
            super::staged_pauses::PAUSE_BEFORE_SLOT_ENGINE_START,
            session_id,
        )
        .await;
    }
    if served.as_ref().is_some_and(ServedTurn::is_stopped) {
        // The step that owns this run let go of it while it started: stop
        // it as a Stop would, unless an operator already has.
        let active = state.active_workflow_runs.lock().await;
        if !generation.is_stopped() {
            let cancellation = super::start::slot_run_cancellation(record.dispatching_session_id);
            let recorded = match super::cancellation::record_cancellation_request(
                state.storage.as_ref(),
                record.id,
                record.dispatching_session_id,
                &cancellation,
            )
            .await
            {
                Ok(()) => true,
                Err(error) => {
                    tracing::warn!(run_id = %record.id, error = error.message(), "could not record the slot's cancellation request; the ending will");
                    false
                }
            };
            generation.request_stop(cancellation, recorded);
        }
        drop(active);
    }
    let engine_halt = halt.clone();
    let spawned = std::thread::Builder::new()
        .name(format!("workflow-{}", record.id))
        .spawn(move || {
            // A Stop accepted before this point halted the generation under
            // the active-run lock; the engine then never runs script code.
            let result = if engine_halt.is_cancelled() {
                Err(swage_workflow::WorkflowEngineError::Cancelled)
            } else {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("workflow runtime");
                runtime.block_on(
                    WorkflowEngine::new(EngineLimits::default()).execute_with_models(
                        &source,
                        &args_json,
                        engine_halt.clone(),
                        Some(host),
                        capabilities,
                        &models,
                    ),
                )
            };
            let halted = engine_halt.is_cancelled();
            let _ = result_tx.send(EngineReturn { result, halted });
        });
    if let Err(problem) = spawned {
        // The thread's closure, and with it the result sender, is dropped:
        // the supervisor below settles the run as failed.
        tracing::warn!(run_id = %record.id, %problem, "could not start the workflow engine thread");
    }
    tokio::spawn(supervise_generation(
        state,
        record.id,
        record.dispatching_session_id,
        run_budget,
        generation,
        park,
        generation_ended,
        result_rx,
        host_task,
        failed_agent_calls,
    ));
    started
}

/// Settle one generation once its engine hands back its result.
///
/// A Stop accepted before the result ends the run as cancelled. One accepted
/// while unfinished work still drains halts that work and leaves the run's
/// ending the engine's own. The generation stays open to Stop until the run's
/// ending is written, a park is recorded, or the run is left to resume.
async fn supervise_generation(
    state: AppState,
    run_id: Uuid,
    dispatched_from: Option<Uuid>,
    terminal_budget: swage_protocol::client::workflow::WorkflowBudget,
    generation: ActiveWorkflowRun,
    park: CancellationToken,
    generation_ended: CancellationToken,
    result_rx: tokio::sync::oneshot::Receiver<EngineReturn>,
    host_task: tokio::task::JoinHandle<()>,
    failed_agent_calls: Arc<
        Mutex<std::collections::HashMap<String, super::handover::FailedAgentCallRef>>,
    >,
) {
    let _generation_ended = generation_ended.drop_guard();
    let storage = Arc::clone(&state.storage);
    let active = Arc::clone(&state.active_workflow_runs);
    let (engine_result, halted) = match result_rx.await {
        Ok(EngineReturn { result, halted }) => (Ok(result), halted),
        Err(problem) => (Err(problem), false),
    };
    #[cfg(test)]
    super::staged_pauses::workflow_pause_test_hook::pause(
        super::staged_pauses::PAUSE_AFTER_ENGINE_RESULT,
        run_id,
    )
    .await;
    // A Stop records its request and halts under the active-run lock, so
    // reading it under the same lock sees a Stop whole or not at all.
    let mut stopped = {
        let _active = active.lock().await;
        generation.result_taken.store(true, Ordering::SeqCst);
        generation.is_stopped()
    };
    // The engine drops its host sender before producing the result. Drain the
    // command loop so fire-and-forget log/phase records are durable before the
    // run becomes terminal and visible to trace readers.
    #[cfg(test)]
    super::staged_pauses::workflow_pause_test_hook::pause(
        super::staged_pauses::PAUSE_BEFORE_HOST_DRAIN,
        run_id,
    )
    .await;
    let _ = host_task.await;
    // A parked run is not terminal: the loop already recorded state `parked`
    // and its wake time, the engine halted on the park token, and the waker
    // will relaunch by replay. The generation gives the run up under the
    // active-run lock, so a Stop that came while it parked is seen here and
    // ends the parked run, and a later one finds the run parked and no
    // generation, and ends it in its record.
    let parked = park.is_cancelled();
    if parked && !stopped {
        stopped = release_parked_generation(&active, run_id, &generation).await;
        if !stopped {
            let _ = storage
                .create_audit_event(NewAuditEvent {
                    id: Uuid::new_v4().to_string(),
                    session_id: None,
                    entity_kind: "workflow_run".into(),
                    entity_id: run_id.to_string(),
                    event_kind: "parked".into(),
                    summary: "Workflow run parked on a durable wait".into(),
                    metadata: serde_json::json!({}),
                })
                .await;
            let _ = state
                .broadcast
                .send(ServerEvent::WorkflowRunUpdated { run_id });
            return;
        }
    }
    // A run the gateway's shutdown halted has not ended: it stays `running`,
    // its in-flight entries `started`, and the next start marks it
    // interrupted and resumes it from the journal, as it would after a hard
    // stop. A person's Stop, or an engine that returned before its halt, an
    // error included, still settles below.
    if halted && !stopped && !parked && state.workflow_shutdown.is_cancelled() {
        tracing::info!(%run_id, "workflow run left to resume after the gateway stopped");
        remove_active_workflow_generation(&active, run_id, &generation).await;
        return;
    }
    let mut events = Vec::new();
    if let Ok(Err(swage_workflow::WorkflowEngineError::Terminated(reason))) = &engine_result {
        events.push(engine_termination_event(run_id, *reason));
    }
    let terminal_failed_call_reference = match &engine_result {
        Ok(Err(swage_workflow::WorkflowEngineError::AgentCall { host_reference, .. })) => {
            Some(host_reference.clone())
        }
        _ => None,
    };
    let (run_state, output, error) = match engine_result {
        _ if stopped => ("cancelled", None, None),
        Ok(Ok(json)) => match serde_json::from_str(&json) {
            Ok(value) => ("completed", Some(value), None),
            Err(problem) => ("failed", None, Some(problem.to_string())),
        },
        Ok(Err(swage_workflow::WorkflowEngineError::Cancelled)) => ("cancelled", None, None),
        Ok(Err(swage_workflow::WorkflowEngineError::AgentCall { message, stack, .. })) => (
            "failed",
            None,
            Some(match stack {
                Some(stack)
                    if stack
                        .strip_prefix(&message)
                        .is_some_and(|rest| rest.is_empty() || rest.starts_with('\n')) =>
                {
                    stack
                }
                Some(stack) if !stack.is_empty() => format!("{message}\n{stack}"),
                _ => message,
            }),
        ),
        Ok(Err(problem)) => ("failed", None, Some(problem.to_string())),
        Err(problem) => ("failed", None, Some(problem.to_string())),
    };
    let handover = if run_state == "failed" && output.is_none() {
        match terminal_failed_call_reference {
            Some(host_reference) => {
                let failed_call = failed_agent_calls
                    .lock()
                    .await
                    .get(&host_reference)
                    .copied();
                match failed_call {
                    Some(failed_call) => Some(
                        durable_failed_agent_call_handover(
                            &storage,
                            run_id,
                            failed_call,
                            error.as_deref(),
                        )
                        .await,
                    ),
                    None => Some(degraded_failed_run_handover(error.as_deref())),
                }
            }
            _ => Some(degraded_failed_run_handover(error.as_deref())),
        }
    } else {
        None
    };
    // Serialisation of the typed handover cannot fail: every field is a
    // JSON-safe scalar, string, or list of the same.
    let handover = handover.map(|handover| {
        serde_json::to_value(&handover).expect("workflow handover serialises to JSON")
    });
    // A cancelled ending names who stopped the run. Where that request's own
    // record could not be written, it is written with the ending.
    let mut cancellation = None;
    if run_state == "cancelled"
        && let Some(requester) = generation.requester()
    {
        if !requester.recorded {
            events.push(super::cancellation::cancellation_request_event(
                run_id,
                dispatched_from,
                &requester.cancellation,
            ));
        }
        cancellation = Some(requester.cancellation);
    }
    let outcome = WorkflowRunOutcome {
        expected_state: if parked { "parked" } else { "running" },
        state: run_state,
        output,
        handover,
        error,
        cancellation,
        events,
    };
    if !write_ending_until_written(&state, run_id, &terminal_budget, outcome).await {
        remove_active_workflow_generation(&active, run_id, &generation).await;
        return;
    }
    // The ending is written: a Stop from here on finds the run ended.
    remove_active_workflow_generation(&active, run_id, &generation).await;
    #[cfg(test)]
    let returned_cleanup_pause = if run_state == "completed" {
        workflow_cleanup_test_hook::pause_at(
            run_id,
            workflow_cleanup_test_hook::Point::ReturnedCleanup,
        )
        .await
    } else {
        None
    };
    if run_state == "completed" {
        state.worktree_host.cleanup_owner(run_id).await;
    }
    #[cfg(test)]
    if let Some(pause) = returned_cleanup_pause {
        pause.finished.add_permits(1);
    }
    announce_ending(&state, run_id).await;
}

async fn remove_active_workflow_generation(
    active: &Mutex<std::collections::HashMap<Uuid, ActiveWorkflowRun>>,
    run_id: Uuid,
    generation: &ActiveWorkflowRun,
) {
    release_generation(active, run_id, generation, false).await;
}

/// Give the run up from a generation that has parked, unless a Stop was
/// accepted for it first. Returns whether one was, the generation then kept
/// until the parked run's cancellation is written.
async fn release_parked_generation(
    active: &Mutex<std::collections::HashMap<Uuid, ActiveWorkflowRun>>,
    run_id: Uuid,
    generation: &ActiveWorkflowRun,
) -> bool {
    release_generation(active, run_id, generation, true).await
}

/// Remove this generation from the active runs, where it is still the one
/// installed — a resumed run's replacement is left alone. With
/// `keep_if_stopped`, a generation a Stop was accepted for is kept, and the
/// answer is whether one was; the check and the removal share the lock a
/// Stop is accepted under.
async fn release_generation(
    active: &Mutex<std::collections::HashMap<Uuid, ActiveWorkflowRun>>,
    run_id: Uuid,
    generation: &ActiveWorkflowRun,
    keep_if_stopped: bool,
) -> bool {
    #[cfg(test)]
    let cleanup_pause = workflow_cleanup_test_hook::pause_once(run_id).await;
    let mut active = active.lock().await;
    let stopped = keep_if_stopped && generation.is_stopped();
    let removed = !stopped && active.get(&run_id) == Some(generation);
    if removed {
        active.remove(&run_id);
    }
    #[cfg(test)]
    if let Some(pause) = cleanup_pause {
        pause.record_removal(removed);
        pause.finished.add_permits(1);
    }
    stopped
}

#[cfg(test)]
mod tests;
