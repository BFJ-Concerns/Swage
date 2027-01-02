//! One engine generation of a run, from launch to its settled record.
//!
//! A launch replays the journal, starts the command loop and the engine on
//! a thread of its own, and when the engine ends settles the run: its state,
//! terminal budget, terminal account and handover. A parked run gives its
//! generation up and a resumed one starts another, so a generation removes
//! only its own entry from the active runs.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use serde_json::Value;
use swage_protocol::client::workflow::{WorkflowRun, WorkflowRunCancellation};
use swage_provider::live_work::LiveWork;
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
use super::store_retry::Pauses;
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
/// an ending the script came to itself: a Stop after it halts the work still
/// draining and leaves the run's ending the script's own. A run that parked,
/// or that the gateway's shutdown halted, has come to no ending, and a Stop
/// ends it however late it comes. The Stop's requester is kept with it, so
/// the ending names who stopped the run even where the request's own record
/// could not be written.
#[derive(Clone, Debug)]
pub(crate) struct ActiveWorkflowRun {
    stop: CancellationToken,
    halt: CancellationToken,
    closed: CancellationToken,
    // A specialist's children stop even on a normal return, while the
    // script's own children can keep running. A wake can launch either
    // independently, so keep their journal positions on the generation.
    specialist_children: CancellationToken,
    specialist_calls: Arc<StdMutex<HashMap<u64, Option<CancellationToken>>>>,
    parent_call: Option<ParentCall>,
    result_taken: Arc<AtomicBool>,
    requester: Arc<StdMutex<Option<StopRequester>>>,
}

/// A child can wake before or after its parent. Once both are active the
/// parent can halt it without waiting for the active-run lock or audit I/O.
#[derive(Clone, Debug)]
struct ParentCall {
    run_id: Uuid,
    seq: u64,
    finished: CancellationToken,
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

/// Whether a run may start, settled in one place: under the active-run lock.
///
/// A generation is installed before anything of the run is read or started,
/// in the same hold of the lock that claims the run where it was parked or
/// interrupted. A Stop is accepted under that lock too. So of a start and a
/// Stop one always finds the other: a run claimed first has a generation for
/// the Stop to halt, and a run stopped first is not claimed.
pub(super) async fn claim_run(
    state: &AppState,
    run: &WorkflowRunRecord,
) -> Result<Option<ActiveWorkflowRun>, ApiError> {
    let mut active = state.active_workflow_runs.lock().await;
    // The generation that parked may not have let go yet. Its Stop is its
    // supervisor's to write as the run's ending.
    if active
        .get(&run.id)
        .is_some_and(ActiveWorkflowRun::is_stopped)
    {
        return Ok(None);
    }
    // A parent that hit a limit has closed dispatch but may still be
    // recording why. Leave its children for the next wake pass.
    if run
        .parent_run_id
        .and_then(|id| active.get(&id))
        .is_some_and(|parent| {
            parent.dispatch_closed() || parent.stop_for_child(run.parent_seq).is_cancelled()
        })
    {
        return Ok(None);
    }
    // Another generation may have claimed this row, accepted Stop
    // and failed back to the very same state since the caller read it.
    if super::resumption::owed_ending(state, run).await?.is_some() {
        return Ok(None);
    }
    // The transition is a compare-and-swap on the state the caller read:
    // losing it means someone else moved the run first, by ending it or by
    // waking it, and launching would resurrect what they settled.
    if !state
        .storage
        .try_transition_workflow_run_state(run.id, &run.state, "running")
        .await
        .map_err(internal)?
    {
        return Ok(None);
    }
    Ok(Some(install_generation(state, &mut active, run)))
}

fn install_generation(
    state: &AppState,
    active: &mut std::collections::HashMap<Uuid, ActiveWorkflowRun>,
    run: &WorkflowRunRecord,
) -> ActiveWorkflowRun {
    // The engine's halt is a child of the gateway's shutdown, so the gateway
    // stopping halts each engine at once (see `AppState::workflow_shutdown`);
    // a person's Stop halts it through the generation. Parking halts it too,
    // without marking a Stop: the park guard admits no in-flight work or
    // armed timers, so a park halts nothing else alive.
    let generation = if let Some((run_id, seq)) = run.parent_run_id.zip(run.parent_seq) {
        let call = ParentCall {
            run_id,
            seq,
            finished: state.workflow_shutdown.child_token(),
        };
        if let Some(parent) = active.get(&run_id) {
            parent.attach_child(&call);
        }
        ActiveWorkflowRun::new(call.finished.child_token(), Some(call))
    } else {
        ActiveWorkflowRun::new(state.workflow_shutdown.child_token(), None)
    };
    active.insert(run.id, generation.clone());
    generation
}

impl ActiveWorkflowRun {
    fn new(halt: CancellationToken, parent_call: Option<ParentCall>) -> Self {
        Self {
            stop: CancellationToken::new(),
            closed: halt.child_token(),
            specialist_children: halt.child_token(),
            specialist_calls: Default::default(),
            parent_call,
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

    /// Take an ending under the same lock that accepts Stop. Before
    /// this point Stop decides the ending. Afterwards it only halts work
    /// still draining. A park or gateway shutdown has no ending to take.
    async fn take_result(&self, state: &AppState, ended: bool) -> bool {
        let _active = state.active_workflow_runs.lock().await;
        // The engine may already have halted before the parent's ordinary
        // cancellation task could record the request. In that case include
        // it with the child's ending. A shutdown leaves both to resume.
        if self
            .parent_call
            .as_ref()
            .is_some_and(|call| call.finished.is_cancelled())
            && !state.workflow_shutdown.is_cancelled()
            && !self.is_stopped()
        {
            self.request_stop(super::child_run::parent_stop(chrono::Utc::now()), false);
        }
        self.result_taken.store(ended, Ordering::SeqCst);
        self.is_stopped()
    }

    fn requester(&self) -> Option<StopRequester> {
        self.requester.lock().expect("stop requester").clone()
    }

    pub(super) fn note_specialist_child(&self, seq: u64) {
        self.specialist_calls
            .lock()
            .expect("specialist calls")
            .entry(seq)
            .or_default();
    }

    fn attach_child(&self, call: &ParentCall) {
        let mut calls = self.specialist_calls.lock().expect("specialist calls");
        if let Some(child) = calls.get_mut(&call.seq) {
            *child = Some(call.finished.clone());
            if self.specialist_children.is_cancelled() {
                call.finished.cancel();
            }
        }
    }

    fn finish_specialist_children(&self) {
        self.specialist_children.cancel();
        let calls = self.specialist_calls.lock().expect("specialist calls");
        for child in calls.values().flatten() {
            child.cancel();
        }
    }

    /// The script returned in an earlier generation: its specialists'
    /// children are over, and a Stop leaves the ending the script's own.
    fn take_up_after_return(&self) {
        self.finish_specialist_children();
        self.result_taken.store(true, Ordering::SeqCst);
    }

    fn stop_for_child(&self, seq: Option<u64>) -> CancellationToken {
        if seq.is_some_and(|seq| {
            self.specialist_calls
                .lock()
                .expect("specialist calls")
                .contains_key(&seq)
        }) {
            self.specialist_children.clone()
        } else {
            self.halt.clone()
        }
    }

    pub(super) fn dispatch_closed(&self) -> bool {
        self.closed.is_cancelled()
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
        Self::new(CancellationToken::new(), None)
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

pub(super) async fn launch_existing_run(
    state: AppState,
    record: WorkflowRunRecord,
    source: String,
    delivery_grant: Option<Value>,
) -> Result<WorkflowRun, ApiError> {
    launch_existing_run_for_start(state, record, source, delivery_grant, None).await
}

/// Launch the first generation of a run its record already holds as running.
///
/// The launch runs apart from its caller, so a caller that goes away while
/// the journal is read cannot leave the run recorded as running with nothing
/// to run it. A launch that fails before its engine starts ends the run as
/// failed: its caller is told that the run did not start, so nothing runs
/// its script later.
pub(super) async fn launch_existing_run_for_start(
    state: AppState,
    record: WorkflowRunRecord,
    source: String,
    delivery_grant: Option<Value>,
    served: Option<ServedTurn>,
) -> Result<WorkflowRun, ApiError> {
    tokio::spawn(async move {
        let generation = {
            let mut active = state.active_workflow_runs.lock().await;
            install_generation(&state, &mut active, &record)
        };
        match prepare_generation(&state, &record, &generation, false).await {
            Ok(prepared) => Ok(start_generation(
                state,
                record,
                source,
                delivery_grant,
                served,
                generation,
                prepared,
            )
            .await),
            Err(error) => {
                fail_unlaunched_run(&state, &record, generation, error.message()).await;
                Err(error)
            }
        }
    })
    .await
    .map_err(internal)?
}

/// Launch again a run claimed by [`claim_run`]. A launch that fails before
/// its engine starts returns the run to `interrupted` for the next wake pass
/// rather than ending it: its script ran before, and the failure is the
/// launch's, not the run's.
pub(super) async fn relaunch_claimed_run(
    state: AppState,
    record: WorkflowRunRecord,
    source: String,
    delivery_grant: Option<Value>,
    generation: ActiveWorkflowRun,
) -> Result<WorkflowRun, ApiError> {
    match prepare_generation(&state, &record, &generation, true).await {
        Ok(prepared) => Ok(start_generation(
            state,
            record,
            source,
            delivery_grant,
            None,
            generation,
            prepared,
        )
        .await),
        Err(error) => {
            return_unlaunched_run(&state, record.id, generation).await;
            Err(error)
        }
    }
}

/// What a generation reads from the record before anything of it runs.
struct PreparedGeneration {
    started: WorkflowRun,
    captured_sources_grant: bool,
    journal: Vec<swage_storage::WorkflowJournalRecord>,
    args_json: String,
    work: Option<LiveWork>,
    /// What the script returned in an earlier generation, as its JSON.
    returned: Option<String>,
}

async fn prepare_generation(
    state: &AppState,
    record: &WorkflowRunRecord,
    generation: &ActiveWorkflowRun,
    resuming: bool,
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
    // A parked child can wake before the parent replays its call.
    for entry in &journal {
        if super::journal::is_specialist_child(entry) {
            generation.note_specialist_child(entry.seq);
        }
    }
    if resuming && record.parent_run_id.is_none() {
        let active = state.active_workflow_runs.lock().await;
        for call in active
            .values()
            .filter_map(|child| child.parent_call.as_ref())
        {
            if call.run_id == record.id {
                generation.attach_child(call);
            }
        }
    }
    let returned = if resuming {
        super::reached_ending::recorded_script_return(state.storage.as_ref(), record.id)
            .await
            .map_err(internal)?
            .map(|(output, _)| output)
    } else {
        None
    };
    if returned.is_some() {
        generation.take_up_after_return();
    }
    // A composed child whose parent was stopped before this never starts.
    // One whose parent is stopped after it finds the child's generation.
    if let Some(stop) = super::child_run::stop_of_its_parent(state, record).await? {
        generation.request_stop(stop, false);
    }
    Ok(PreparedGeneration {
        started,
        captured_sources_grant,
        journal,
        args_json,
        work: provider_work(state, record, resuming),
        returned,
    })
}

/// Reconsider only at a wake, never between workers or their fallbacks.
/// A child inherits the parent's work until it resumes in its own right.
fn provider_work(state: &AppState, record: &WorkflowRunRecord, resuming: bool) -> Option<LiveWork> {
    let mut runs = state
        .workflow_work
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let work = runs
        .get(&record.id)
        .or_else(|| runs.get(&record.parent_run_id?))?;
    if !resuming {
        return Some(work.clone());
    }
    let resumed = work.resumed(|account, at| state.provider_standings.recovered(account, at));
    runs.insert(record.id, resumed.clone());
    Some(resumed)
}

/// Put a run whose launch failed back to `interrupted`, where the wake pass
/// takes it up again, rather than leave it recorded as running with no
/// engine. A write that fails is tried again apart from the caller, so the
/// wake pass is not held up, until it succeeds; a gateway that stops first
/// leaves the run `running`, and the next start marks it interrupted. The
/// generation is kept until then, so a Stop meanwhile is accepted, and the
/// wake pass ends the run with it.
pub(super) async fn return_unlaunched_run(
    state: &AppState,
    run_id: Uuid,
    generation: ActiveWorkflowRun,
) {
    let active = Arc::clone(&state.active_workflow_runs);
    if try_return_unlaunched_run(state, run_id).await {
        remove_active_workflow_generation(&active, run_id, &generation).await;
        return;
    }
    let state = state.clone();
    tokio::spawn(async move {
        let mut pauses = Pauses::default();
        loop {
            tokio::select! {
                () = state.workflow_shutdown.cancelled() => break,
                () = tokio::time::sleep(pauses.next()) => {}
            }
            if try_return_unlaunched_run(&state, run_id).await {
                break;
            }
        }
        remove_active_workflow_generation(&active, run_id, &generation).await;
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

/// End a run whose generation could not be prepared. Where that cannot be
/// written yet it is tried again apart from the caller, as any ending is, so
/// a start that was refused is never taken up later.
async fn fail_unlaunched_run(
    state: &AppState,
    record: &WorkflowRunRecord,
    generation: ActiveWorkflowRun,
    problem: &str,
) {
    let stopped = generation.take_result(state, true).await;
    let mut outcome = WorkflowRunOutcome {
        expected_state: "running",
        state: if stopped { "cancelled" } else { "failed" },
        output: None,
        handover: None,
        error: None,
        cancellation: None,
        events: Vec::new(),
    };
    if stopped {
        if let Some(requester) = generation.requester() {
            if !requester.recorded {
                outcome
                    .events
                    .push(super::cancellation::cancellation_request_event(
                        record.id,
                        record.dispatching_session_id,
                        &requester.cancellation,
                    ));
            }
            outcome.cancellation = Some(requester.cancellation);
        }
    } else {
        let error = format!("the workflow run could not be launched: {problem}");
        outcome.handover = Some(
            serde_json::to_value(degraded_failed_run_handover(Some(&error)))
                .expect("workflow handover serialises to JSON"),
        );
        outcome.error = Some(error);
    }
    let budget = budget_wire(&record.budget);
    let settle = {
        let state = state.clone();
        let run_id = record.id;
        async move |written: bool| {
            remove_active_workflow_generation(&state.active_workflow_runs, run_id, &generation)
                .await;
            if written {
                announce_ending(&state, run_id).await;
            }
        }
    };
    match finalise_workflow_run(state, record.id, &budget, outcome.clone()).await {
        Ok(written) => settle(written).await,
        Err(problem) => {
            tracing::warn!(run_id = %record.id, %problem, "could not end a workflow run that failed to launch; trying again");
            let state = state.clone();
            let run_id = record.id;
            tokio::spawn(async move {
                let written =
                    write_ending_until_written(&state, run_id, &budget, outcome, false).await;
                settle(written).await;
            });
        }
    }
}

async fn record_reached_ending(
    state: &AppState,
    run_id: Uuid,
    outcome: &WorkflowRunOutcome,
) -> bool {
    let event = super::reached_ending::reached_ending_event(run_id, outcome);
    match state.storage.create_audit_event(event).await {
        Ok(_) => true,
        Err(error) => {
            tracing::warn!(%run_id, %error, "could not record the workflow run's reached ending; trying again");
            false
        }
    }
}

/// A child can be durably cancelled as soon as halt fires. A restart
/// during that work must settle the parent with its limit, not replay
/// it against the cancelled child.
async fn record_limit_before_halt(
    state: &AppState,
    run_id: Uuid,
    error: String,
    events: Vec<NewAuditEvent>,
    halt: &CancellationToken,
) -> bool {
    let outcome = WorkflowRunOutcome {
        expected_state: "running",
        state: "failed",
        output: None,
        handover: Some(
            serde_json::to_value(degraded_failed_run_handover(Some(&error)))
                .expect("workflow handover serialises to JSON"),
        ),
        error: Some(error),
        cancellation: None,
        events,
    };
    let mut pauses = Pauses::default();
    while !record_reached_ending(state, run_id, &outcome).await {
        tokio::select! {
            () = halt.cancelled() => return false,
            () = tokio::time::sleep(pauses.next()) => {}
        }
    }
    true
}

/// Put it on record that a script returned while calls it did not wait for
/// are at work, trying again until it is or the gateway stops. Until then a
/// start could not tell that its specialists have nothing more to do.
async fn record_script_return(state: &AppState, run_id: Uuid, output: &str) {
    let mut pauses = Pauses::default();
    loop {
        let event = super::reached_ending::script_return_event(run_id, output);
        match state.storage.create_audit_event(event).await {
            Ok(_) => break,
            Err(error) => {
                tracing::warn!(%run_id, %error, "could not record that a workflow's script returned; trying again");
            }
        }
        tokio::select! {
            () = state.workflow_shutdown.cancelled() => return,
            () = tokio::time::sleep(pauses.next()) => {}
        }
    }
    withdraw_ended_questions(state, run_id).await;
}

/// Take back the permission questions of work that has ended, which nobody's
/// answer can matter to any more.
pub(super) async fn withdraw_ended_questions(state: &AppState, run_id: Uuid) {
    match state.storage.withdraw_ended_worker_questions(run_id).await {
        Ok(0) => {}
        Ok(_) => {
            let _ = state
                .broadcast
                .send(ServerEvent::WorkflowRunUpdated { run_id });
        }
        // The run's ending takes them back too.
        Err(error) => {
            tracing::warn!(%run_id, %error, "could not withdraw the questions of ended workflow work");
        }
    }
}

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
    mut reached_recorded: bool,
) -> bool {
    let mut pauses = Pauses::default();
    let mut told = false;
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
                    reached_recorded = record_reached_ending(state, run_id, &outcome).await;
                }
            }
        }
        tokio::select! {
            () = state.workflow_shutdown.cancelled() => {
                tracing::warn!(%run_id, "the gateway stopped before the workflow run's ending was written");
                return false;
            }
            () = tokio::time::sleep(pauses.next()) => {}
        }
    }
}

/// Tell open views a run has ended, with the record as it now stands.
pub(super) async fn announce_ending(state: &AppState, run_id: Uuid) {
    // A child may have resumed independently before its parent got
    // back to the call. The wake pass repeats any missed Stop.
    super::child_run::stop_children(state, run_id).await;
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

/// Start the engine and supervisor of an installed generation. Nothing here
/// fails: from here on its supervisor is what ends the run.
async fn start_generation(
    state: AppState,
    record: WorkflowRunRecord,
    source: String,
    delivery_grant: Option<Value>,
    served: Option<ServedTurn>,
    generation: ActiveWorkflowRun,
    prepared: PreparedGeneration,
) -> WorkflowRun {
    let PreparedGeneration {
        started,
        captured_sources_grant,
        journal,
        args_json,
        work,
        returned,
    } = prepared;
    let topic_id = record.topic_id;
    let run_budget = budget_wire(&record.budget);
    let halt = generation.halt.clone();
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
    let (result_tx, result_rx) = tokio::sync::oneshot::channel();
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
    // The engine is the only script on this current-thread runtime. Its
    // idle boundary includes promise continuations and any immediate
    // re-poll, even when the host queue was briefly empty between calls.
    let (idle, script_idle) = tokio::sync::watch::channel(false);
    // Close admission as soon as the engine reports a limit. Work already
    // running gets its halt only once the reason is durable.
    let closed = generation.closed.clone();
    // Specialists cannot publish once the script returns. A slow inline
    // delivery must not delay their cancellation until the queue drains.
    let specialists = closed.child_token();
    let offers_specialists = Arc::new(AtomicBool::new(false));
    let host_admission = Arc::new(StdMutex::new(HostCommandAdmission {
        offers_specialists: Arc::clone(&offers_specialists),
        closed: closed.clone(),
        specialists: specialists.clone(),
        specialist_children: generation.specialist_children.clone(),
        returned: returned.is_some(),
        script_idle: Some(script_idle),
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
    let host_task = match work {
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
    // The launch and a wake both pass here. Keep the parent's signal
    // through thread creation: it can return while this child is starting.
    let parent = if let Some(parent_id) = record.parent_run_id {
        let parent = state
            .active_workflow_runs
            .lock()
            .await
            .get(&parent_id)
            .cloned();
        #[cfg(test)]
        super::staged_pauses::workflow_pause_test_hook::pause(
            super::staged_pauses::PAUSE_BEFORE_CHILD_SCRIPT,
            parent_id,
        )
        .await;
        parent
    } else {
        None
    };
    let launching = generation.clone();
    let returning = generation.clone();
    let parking = park.clone();
    let shutdown = state.workflow_shutdown.clone();
    let engine_halt = halt.clone();
    let spawned = std::thread::Builder::new()
        .name(format!("workflow-{}", record.id))
        .spawn(move || {
            let ended = idle.clone();
            let busy = idle.clone();
            let runtime = tokio::runtime::Builder::new_current_thread()
                .on_thread_park(move || {
                    idle.send_replace(true);
                })
                .on_thread_unpark(move || {
                    busy.send_replace(false);
                })
                .enable_all()
                .build()
                .expect("workflow runtime");
            let result = runtime.block_on(async move {
                if let Some(parent) = parent {
                    let stop = parent.stop_for_child(record.parent_seq);
                    // On an engine limit, admission closes before the
                    // reason is durable. Only the later halt permits Stop.
                    if parent.dispatch_closed() {
                        stop.cancelled().await;
                    }
                    if stop.is_cancelled() && !shutdown.is_cancelled() && !launching.is_stopped() {
                        launching
                            .request_stop(super::child_run::parent_stop(chrono::Utc::now()), false);
                    }
                }
                if engine_halt.is_cancelled() {
                    return Err(swage_workflow::WorkflowEngineError::Cancelled);
                }
                WorkflowEngine::new(EngineLimits::default())
                    .execute_with_models(
                        &source,
                        &args_json,
                        engine_halt,
                        Some(host),
                        capabilities,
                        &models,
                    )
                    .await
            });
            if matches!(
                result,
                Err(swage_workflow::WorkflowEngineError::Terminated(_))
            ) {
                // This stops agents, gates and deliveries now. A child's
                // durable Stop waits for record_limit_before_halt.
                closed.cancel();
            } else {
                specialists.cancel();
                if !parking.is_cancelled() {
                    returning.finish_specialist_children();
                }
            }
            // A script that has ended does no more. The channel does not
            // close to say so while an unsent reply keeps the runtime.
            ended.send_replace(true);
            let _ = result_tx.send(result);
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
        returned,
        offers_specialists,
        result_rx,
        host_task,
        failed_agent_calls,
    ));
    started
}

/// Settle one generation once its engine hands back its result.
///
/// A Stop accepted before the result is taken here ends the run as cancelled,
/// and so does one accepted while a run that was to go on later, parked or
/// halted by the gateway stopping, winds down. One accepted while unfinished
/// work still drains behind a script that came to its own ending halts that
/// work and leaves the ending the script's own. The generation stays open to
/// Stop until the run's ending is written, a park is recorded, or the run is
/// left to resume.
async fn supervise_generation(
    state: AppState,
    run_id: Uuid,
    dispatched_from: Option<Uuid>,
    terminal_budget: swage_protocol::client::workflow::WorkflowBudget,
    generation: ActiveWorkflowRun,
    park: CancellationToken,
    generation_ended: CancellationToken,
    returned: Option<String>,
    offers_specialists: Arc<AtomicBool>,
    result_rx: tokio::sync::oneshot::Receiver<Result<String, swage_workflow::WorkflowEngineError>>,
    mut host_task: tokio::task::JoinHandle<()>,
    failed_agent_calls: Arc<
        Mutex<std::collections::HashMap<String, super::handover::FailedAgentCallRef>>,
    >,
) {
    let _generation_ended = generation_ended.drop_guard();
    let storage = Arc::clone(&state.storage);
    let active = Arc::clone(&state.active_workflow_runs);
    let mut engine_result = result_rx.await;
    // An engine halted before its script came to an ending says so, whatever
    // else was happening: any other result is the script's own.
    let mut halted = matches!(
        &engine_result,
        Ok(Err(swage_workflow::WorkflowEngineError::Cancelled))
    );
    // A script that returned in an earlier generation keeps what it returned,
    // whatever this one came to. Where it would sleep, a Stop ended it or a
    // limit did, nothing is left for the run to wait for. Only the gateway
    // stopping leaves its calls for the next start.
    let returned_before = returned.is_some();
    let cut_off = halted
        && state.workflow_shutdown.is_cancelled()
        && !park.is_cancelled()
        && !generation.is_stopped();
    let output_settled = match returned.filter(|_| !cut_off) {
        Some(output) => {
            engine_result = Ok(Ok(output));
            halted = false;
            true
        }
        None => false,
    };
    #[cfg(test)]
    super::staged_pauses::workflow_pause_test_hook::pause(
        super::staged_pauses::PAUSE_AFTER_ENGINE_RESULT,
        run_id,
    )
    .await;
    // A Stop records its request and halts under the active-run lock, so
    // reading it under the same lock sees a Stop whole or not at all.
    let mut stopped = generation
        .take_result(&state, returned_before || (!halted && !park.is_cancelled()))
        .await
        && !output_settled;
    // A Stop the generation took on by itself, as when its parent ended,
    // reached the work in flight but not what had gone on from it.
    if generation
        .requester()
        .is_some_and(|requester| !requester.recorded)
    {
        crate::resumption::stop_what_follows(&state, run_id, None).await;
    }
    let mut events = Vec::new();
    let mut reached_recorded = false;
    if let Ok(Err(problem @ swage_workflow::WorkflowEngineError::Terminated(reason))) =
        &engine_result
    {
        events.push(engine_termination_event(run_id, *reason));
        if !stopped && !park.is_cancelled() {
            reached_recorded = record_limit_before_halt(
                &state,
                run_id,
                problem.to_string(),
                events.clone(),
                &generation.halt,
            )
            .await;
        }
    }
    // A failed script can leave a sibling waiting indefinitely for
    // permission. Halt outstanding work before joining it. The engine's
    // error still decides the ending. A normal return lets work finish,
    // except a specialist's, which ends with the script.
    if !matches!(&engine_result, Ok(Ok(_))) {
        generation.halt.cancel();
        if !park.is_cancelled() {
            generation.finish_specialist_children();
        }
    }
    // The engine drops its host sender before producing the result. Drain the
    // command loop so fire-and-forget log/phase records are durable before the
    // run becomes terminal and visible to trace readers.
    #[cfg(test)]
    super::staged_pauses::workflow_pause_test_hook::pause(
        super::staged_pauses::PAUSE_BEFORE_HOST_DRAIN,
        run_id,
    )
    .await;
    match &engine_result {
        Ok(Ok(output))
            if !returned_before
                && !park.is_cancelled()
                && offers_specialists.load(Ordering::SeqCst) =>
        {
            tokio::select! {
                biased;
                _ = &mut host_task => {}
                () = record_script_return(&state, run_id, output) => {
                    let _ = host_task.await;
                }
            }
        }
        _ => {
            let _ = host_task.await;
        }
    }
    // A run that goes on later has not ended. One that parked is recorded so
    // with its wake time, and the waker relaunches it by replay. One the
    // gateway's shutdown halted stays `running`, its in-flight entries
    // `started`, and the next start marks it interrupted and resumes it from
    // the journal, as it would after a hard stop. The generation gives the
    // run up under the active-run lock, so a Stop accepted until then is seen
    // here and ends the run, and a later one of a parked run finds no
    // generation and ends it in its record.
    let parked = park.is_cancelled();
    let left_to_resume =
        !output_settled && (parked || (halted && state.workflow_shutdown.is_cancelled()));
    if left_to_resume && !stopped {
        stopped = release_generation(&active, run_id, &generation, true).await;
        if !stopped && parked {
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
        }
        if !stopped {
            tracing::info!(%run_id, parked, "workflow run left to go on later");
            return;
        }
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
    // A cancelled ending names who stopped the run. Where a Stop's own record
    // could not be written, it is written with the ending, whichever it is.
    let mut cancellation = None;
    if let Some(requester) = generation.requester() {
        let cancelled = run_state == "cancelled";
        if !requester.recorded {
            let event = if cancelled {
                super::cancellation::cancellation_request_event
            } else {
                super::cancellation::drain_stop_event
            };
            events.push(event(run_id, dispatched_from, &requester.cancellation));
        }
        cancellation = cancelled.then_some(requester.cancellation);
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
    if !write_ending_until_written(&state, run_id, &terminal_budget, outcome, reached_recorded)
        .await
    {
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

/// Remove this generation from the active runs, where it is still the one
/// installed — a resumed run's replacement is left alone. With
/// `keep_if_stopped`, a generation a Stop was accepted for is kept until the
/// run's cancellation is written, and the answer is whether one was; the
/// check and the removal share the lock a Stop is accepted under.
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
