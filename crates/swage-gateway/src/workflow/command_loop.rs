//! One engine generation serves host commands in script order. Handlers
//! borrow the run for admission and return what remains to be done. Only
//! the loop owns the channel, parking, replay order and outstanding tasks.

use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use serde_json::Value;
use swage_protocol::client::workflow::WorkflowBudget;
use swage_provider::live_work::{LiveWork, carried};
use swage_storage::{NewWorkflowJournalIntent, WorkflowJournalRecord};
use swage_workflow::{
    HeldWorkerOpen, ResolvedWorkerPlacement, WorkflowHostError, journal_args_hash,
};
use tokio::sync::{Mutex, Semaphore, mpsc, oneshot};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::agent_call::validate_agent_call;
use super::budget::{
    AttemptAdmission, CallSpend, LiveBudgetReading, RouteTokenBudgetState,
    closing_partition_remaining, fallback_agent_usage_before, terminal_budget_reading,
    token_reservation_per_call,
};
use super::captured_sources::complete_captured_sources;
use super::child_run::{
    admit_child_workflow, complete_workflow_call_entry, find_composed_workflow,
    missing_composed_workflow,
};
use super::handover::FailedAgentCallRef;
use super::held_worker::{
    HeldWorker, check_held_worker_turn, complete_worker_close, complete_worker_open,
    held_worker_replay_matches, held_worker_staleness_reading, resolve_held_worker_open,
};
use super::host::{HostCommand, HostCommandAdmission};
use super::journal::{journal_entry_at, recorded_call};
use super::parking::{Question, RunParking, Waiting, Wake};
use super::replay_order::{Answering, ReplayOrder};
use super::run_event::{
    complete_await_event, complete_event_post, complete_events_delivery, normalise_run_event_kind,
};
use super::wake_gate::complete_gate_entry;
use super::worker_placement::{
    classify_agent_placement_error, complete_worker_placement_listing, provision_worker_command,
    resolve_agent_placement_command, resolve_worker_directory_command,
};

use crate::state::AppState;

mod agent;
mod budget;
mod child;
mod delivery;
mod events;
mod gate;
mod held_worker;
mod hold;
mod placement;
mod record;
mod sources;
mod timer;

#[cfg(test)]
use super::budget::TokenBudgetState;

/// The shortest timer worth tearing an engine down for. Below it, an
/// in-process sleep is cheaper than a replay; above it, a parked run frees
/// its thread and survives restarts. Explicit here until workflow settings
/// join the resolved configuration model.
pub(super) const PARK_TIMER_THRESHOLD_MS: u64 = 60_000;

#[cfg(test)]
pub(super) fn run_host_commands(
    state: AppState,
    run_id: Uuid,
    topic_id: Uuid,
    dispatch_bound_agent_ids: Vec<String>,
    dispatch_bound_task_definition_ids: Vec<String>,
    inherited_worker_placement: Option<ResolvedWorkerPlacement>,
    delivery_grant: Option<Value>,
    budget: WorkflowBudget,
    replay: Vec<WorkflowJournalRecord>,
    agent_calls: Arc<AtomicU32>,
    live_budget: Arc<StdMutex<LiveBudgetReading>>,
    failed_agent_calls: Arc<Mutex<HashMap<String, FailedAgentCallRef>>>,
    park: CancellationToken,
    park_threshold_ms: u64,
    commands: mpsc::UnboundedReceiver<HostCommand>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
    let initial_budget = RouteTokenBudgetState {
        default: TokenBudgetState {
            spent: live_budget.lock().expect("live budget reading").spent,
            ..Default::default()
        },
        ..Default::default()
    };
    *live_budget.lock().expect("live budget reading") = initial_budget.live_reading(&budget);
    let token_budget = Arc::new(Mutex::new(initial_budget));
    run_host_commands_with_budget(
        state,
        run_id,
        topic_id,
        dispatch_bound_agent_ids,
        dispatch_bound_task_definition_ids,
        inherited_worker_placement,
        delivery_grant,
        budget,
        replay,
        agent_calls,
        live_budget,
        token_budget,
        failed_agent_calls,
        park,
        park_threshold_ms,
        Arc::new(StdMutex::new(HostCommandAdmission::default())),
        commands,
    )
}

// Child workflows construct another host-command loop. Erase the loop future at
// that recursive boundary so rustc can use the explicit `Send` contract instead
// of recursively inspecting the async function's opaque type.
pub(super) fn run_host_commands_with_budget(
    state: AppState,
    run_id: Uuid,
    topic_id: Uuid,
    dispatch_bound_agent_ids: Vec<String>,
    dispatch_bound_task_definition_ids: Vec<String>,
    inherited_worker_placement: Option<ResolvedWorkerPlacement>,
    delivery_grant: Option<Value>,
    budget: WorkflowBudget,
    replay: Vec<WorkflowJournalRecord>,
    agent_calls: Arc<AtomicU32>,
    live_budget: Arc<StdMutex<LiveBudgetReading>>,
    token_budget: Arc<Mutex<RouteTokenBudgetState>>,
    failed_agent_calls: Arc<Mutex<HashMap<String, FailedAgentCallRef>>>,
    park: CancellationToken,
    park_threshold_ms: u64,
    admission: Arc<StdMutex<HostCommandAdmission>>,
    commands: mpsc::UnboundedReceiver<HostCommand>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
    Box::pin(run_host_commands_inner(
        state,
        run_id,
        topic_id,
        dispatch_bound_agent_ids,
        dispatch_bound_task_definition_ids,
        inherited_worker_placement,
        delivery_grant,
        budget,
        replay,
        agent_calls,
        live_budget,
        token_budget,
        failed_agent_calls,
        park,
        park_threshold_ms,
        admission,
        commands,
    ))
}

/// State rebuilt for each generation. Only the loop advances the script
/// position. Tasks take owned handles to the parts they can update.
struct Run {
    state: AppState,
    run_id: Uuid,
    topic_id: Uuid,
    seq: Arc<AtomicU64>,
    replay: Arc<Vec<WorkflowJournalRecord>>,
    admission: Arc<StdMutex<HostCommandAdmission>>,

    dispatch_bound_agent_ids: Vec<String>,
    dispatch_bound_task_definition_ids: Vec<String>,
    inherited_worker_placement: Option<ResolvedWorkerPlacement>,
    held_workers: HashMap<Uuid, HeldWorker>,
    semaphore: Arc<Semaphore>,
    failed_agent_calls: Arc<Mutex<HashMap<String, FailedAgentCallRef>>>,

    budget: Arc<WorkflowBudget>,
    agent_calls: Arc<AtomicU32>,
    token_budget: Arc<Mutex<RouteTokenBudgetState>>,
    live_budget: Arc<StdMutex<LiveBudgetReading>>,
    recovered_spend: Arc<HashMap<Uuid, CallSpend>>,
    working_token_reservation: Option<u64>,
    closing_token_reservation: Option<u64>,
    // A transition later in the journal must not classify earlier calls as closing work.
    winding_down: bool,

    delivery_grant: Option<Value>,
    // Only successful deliveries advance this count, including on replay.
    effect_seq: u64,
    timer_entries: HashMap<u64, Option<Uuid>>,
}

impl Run {
    fn next_seq(&self) -> u64 {
        self.seq.load(Ordering::SeqCst)
    }

    fn take_seq(&self) -> u64 {
        self.seq.fetch_add(1, Ordering::SeqCst)
    }
}

/// A direct reply bypasses replay order (e.g. validation before admission).
/// Ordered answers and pending work carry their journal position. The
/// type of the pending work determines how the loop can run it. Inline
/// commands have no pending case.
enum Outcome<T, P = Infallible> {
    Direct(T),
    Ordered(u64, T),
    Pending(u64, P),
}

struct CommandLoop {
    // The watch must be able to check questions while a handler borrows Run.
    state: AppState,
    run_id: Uuid,
    commands: mpsc::UnboundedReceiver<HostCommand>,
    replay_order: Arc<ReplayOrder>,
    parking: RunParking,
    host_tasks: JoinSet<()>,
    watch: tokio::time::Interval,
    park_threshold_ms: u64,
}

async fn run_host_commands_inner(
    state: AppState,
    run_id: Uuid,
    topic_id: Uuid,
    dispatch_bound_agent_ids: Vec<String>,
    dispatch_bound_task_definition_ids: Vec<String>,
    inherited_worker_placement: Option<ResolvedWorkerPlacement>,
    delivery_grant: Option<Value>,
    budget: WorkflowBudget,
    replay: Vec<WorkflowJournalRecord>,
    agent_calls: Arc<AtomicU32>,
    live_budget: Arc<StdMutex<LiveBudgetReading>>,
    token_budget: Arc<Mutex<RouteTokenBudgetState>>,
    failed_agent_calls: Arc<Mutex<HashMap<String, FailedAgentCallRef>>>,
    park: CancellationToken,
    park_threshold_ms: u64,
    admission: Arc<StdMutex<HostCommandAdmission>>,
    commands: mpsc::UnboundedReceiver<HostCommand>,
) {
    // Working calls reserve one equal share of the working partition so the
    // closing reserve cannot crowd configured parallelism out. Once wind-down
    // begins, calls keep the full-ceiling estimate: shrinking the estimate a
    // second time would admit work that the closing partition cannot fund.
    // These are estimates, not provider caps; actual usage replaces the
    // reservation at settlement under the same accounting lock.
    let working_token_reservation = budget.max_total_tokens.map(|limit| {
        token_reservation_per_call(
            limit.saturating_sub(budget.reserved_closing_tokens.unwrap_or(0)),
            &budget,
        )
    });
    let closing_token_reservation = budget
        .max_total_tokens
        .map(|limit| token_reservation_per_call(limit, &budget));
    // Held workers this run has open, by the journal entry id that opened
    // them. A resumed run rebuilds this table by replaying the script's own
    // session()/send()/close() calls, so it never needs to survive the
    // process — which is what keeps a parked run free of resident state.
    let held_workers = HashMap::new();
    // The script must know which defaults to apply before it can issue a
    // command. Share the journal cursor, including positions taken by
    // placement, waits and other commands the script does not count.
    let seq = Arc::clone(&admission.lock().expect("host command admission").seq);
    let semaphore = Arc::new(Semaphore::new(
        budget.max_concurrent_agent_calls.unwrap_or(4).max(1) as usize,
    ));
    let budget = Arc::new(budget);
    let replay = Arc::new(replay);
    // An interrupted dispatch may already have spent tokens. Expose that
    // spend before replay admits any new work, then replace its charge when
    // the call settles with all attempts.
    let mut recovered_spend = HashMap::new();
    for entry in replay
        .iter()
        .filter(|entry| entry.kind == "agent_call" && entry.status == "started")
    {
        let legacy = AttemptAdmission::legacy(entry, &replay, &budget);
        let spend = super::journal::worker_call_spend(state.storage.as_ref(), entry, &legacy).await;
        recovered_spend.insert(entry.id, spend);
    }
    if !recovered_spend.is_empty() {
        let mut accounting = token_budget.lock().await;
        for spend in recovered_spend.values() {
            spend.record(&mut accounting, &budget, true);
        }
        *live_budget.lock().expect("live budget reading") = accounting.live_reading(&budget);
    }
    let recovered_spend = Arc::new(recovered_spend);
    let replay_order = Arc::new(ReplayOrder::new(&replay));
    // Timer firing never writes the journal; the race's verdict does —
    // ConfirmTimer completes the entry (timer won), AbandonTimer cancels the
    // armed sleep and leaves it `started` (timer beaten) — so a completed
    // timer entry always means the timer won a wait, however close the race.
    // The entry id is None when replay found the entry already completed
    // (confirm is then a no-op).
    let timer_entries = HashMap::new();
    let parking = RunParking::new(Arc::clone(&admission), park, Arc::clone(&replay_order));
    let mut watch = tokio::time::interval(std::time::Duration::from_millis(
        REFUSED_PARK_WATCH_INTERVAL_MS,
    ));
    watch.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    let run = Run {
        state,
        run_id,
        topic_id,
        seq,
        replay,
        admission,
        dispatch_bound_agent_ids,
        dispatch_bound_task_definition_ids,
        inherited_worker_placement,
        held_workers,
        semaphore,
        failed_agent_calls,
        budget,
        agent_calls,
        token_budget,
        live_budget,
        recovered_spend,
        working_token_reservation,
        closing_token_reservation,
        winding_down: false,
        delivery_grant,
        effect_seq: 0,
        timer_entries,
    };
    let driver = CommandLoop {
        state: run.state.clone(),
        run_id,
        commands,
        replay_order,
        parking,
        host_tasks: JoinSet::new(),
        watch,
        park_threshold_ms,
    };
    serve(driver, run).await;
}

impl CommandLoop {
    /// A refused park hands back commands ahead of the channel. Reaching
    /// the same position again after a watch tick also wakes replay waiters.
    async fn next(&mut self, run: &Run) -> Option<HostCommand> {
        loop {
            self.replay_order.reached(run.next_seq());
            if let Some(command) = self.parking.next_deferred() {
                return Some(command);
            }
            tokio::select! {
                command = self.commands.recv() => return command,
                _ = self.watch.tick(), if self.parking.watching() => {
                    self.parking.check_waits(&self.state, self.run_id, &mut self.host_tasks).await;
                }
            }
        }
    }

    /// A replayed answer waiting for its turn must leave the loop free
    /// to read the command it is waiting behind.
    fn respond<T: Send + 'static, P>(
        &mut self,
        heard: &Option<CancellationToken>,
        reply: oneshot::Sender<T>,
        outcome: Outcome<T, P>,
    ) -> Option<(u64, P, oneshot::Sender<T>)> {
        match outcome {
            Outcome::Direct(result) => {
                let _ = reply.send(result);
            }
            Outcome::Ordered(seq, result) => {
                Answering::new(self.run_id, self.replay_order.clone(), seq, heard.clone()).answer(
                    reply,
                    result,
                    &self.parking,
                    &mut self.host_tasks,
                );
            }
            Outcome::Pending(seq, pending) => return Some((seq, pending, reply)),
        }
        None
    }

    /// Inline work, including delivery, occupies the loop through to its
    /// verdict. No further commands or checks of open questions meanwhile.
    async fn inline<T: Send + 'static>(
        &mut self,
        heard: Option<CancellationToken>,
        reply: oneshot::Sender<T>,
        command: impl Future<Output = Outcome<T>>,
    ) {
        self.respond(&heard, reply, command.await);
    }

    /// Claim the reply before the loop advances. Keep the run awake until
    /// the work settles, even if Stop arrives or the script drops its end.
    fn alongside<T: Send + 'static>(
        &mut self,
        heard: Option<CancellationToken>,
        reply: oneshot::Sender<T>,
        outcome: Outcome<T, impl Future<Output = T> + Send + 'static>,
        scope: Option<LiveWork>,
    ) {
        let Some((seq, task, reply)) = self.respond(&heard, reply, outcome) else {
            return;
        };
        let answering = Answering::new(self.run_id, self.replay_order.clone(), seq, heard);
        let work = self.parking.begin_work();
        let task = async move {
            let result = task.await;
            answering.give(work, reply, result).await;
        };
        match scope {
            Some(scope) => self.host_tasks.spawn(scope.within(task)),
            None => self.host_tasks.spawn(task),
        };
    }

    /// An open question may sleep. Claim its place in replay order only
    /// when it has an answer. RunParking owns the park attempt and watches
    /// the question here if parking is refused.
    async fn question(
        &mut self,
        heard: Option<CancellationToken>,
        reply: oneshot::Sender<Result<Value, String>>,
        outcome: Outcome<Result<Value, String>, (Uuid, Question)>,
    ) {
        if let Some((seq, (entry_id, question), reply)) = self.respond(&heard, reply, outcome) {
            self.parking
                .wait_for_answer(
                    &self.state,
                    self.run_id,
                    &mut self.commands,
                    Waiting {
                        question,
                        entry_id,
                        seq,
                        heard,
                        reply,
                    },
                )
                .await;
        }
    }
}

/// Admission and inline work hold up both the next command and the
/// watch. Stop reaches operations through their own cancellation tokens.
/// Never race an accepted journal write against Stop or a park.
async fn serve(mut driver: CommandLoop, mut run: Run) {
    let (run_id, topic_id) = (run.run_id, run.topic_id);
    while let Some(command) = driver.next(&run).await {
        let (command, heard) = command.attended();
        driver.parking.track_reply(&heard);
        let answering =
            |seq| Answering::new(run_id, Arc::clone(&driver.replay_order), seq, heard.clone());
        let command = match command {
            HostCommand::DispatchAgent {
                mut request,
                cancellation,
                reply,
            } => {
                // A turn addressed to a held worker is checked against the
                // table before anything is journalled: the worker must be one
                // this run opened and has not closed, and the turn must not
                // ask for a bigger model or more effort than the worker was
                // opened with. Refusing here rather than in the shim means a
                // direct agent() call carrying a session token cannot walk
                // around it.
                let session_worker = request.session.as_ref().and_then(|session| {
                    run.held_workers.iter().find_map(|(worker_id, worker)| {
                        let held_session = worker
                            .session
                            .lock()
                            .unwrap_or_else(|error| error.into_inner());
                        (held_session.as_ref() == Some(session)).then_some(*worker_id)
                    })
                });
                if let (Some(explicit), Some(resolved)) = (request.worker, session_worker)
                    && explicit != resolved
                {
                    let _ = reply.send(Err(WorkflowHostError::Message(format!(
                        "HeldWorkerError: session token belongs to worker {resolved}, not {explicit}"
                    ))));
                    continue;
                }
                let worker_id = request.worker.or(session_worker);
                if let Some(worker_id) = worker_id {
                    let Some(worker) = run.held_workers.get(&worker_id) else {
                        let _ = reply.send(Err(WorkflowHostError::Message(format!(
                            "HeldWorkerError: worker {worker_id} is not an open worker of this run"
                        ))));
                        continue;
                    };
                    request.worker = Some(worker_id);
                    let legacy = run
                        .admission
                        .lock()
                        .expect("host command admission")
                        .replaying_legacy_worker_options();
                    if let Err(error) = check_held_worker_turn(worker, worker_id, &request, legacy)
                    {
                        let _ = reply.send(Err(WorkflowHostError::Message(error)));
                        continue;
                    }
                }
                // A requested placement consumes one sequence slot before the
                // agent call. Probe the following slot without provisioning so
                // fresh author errors are reported before any journal intent
                // or worktree work, while an already journalled call replays
                // from its own recorded row.
                let agent_call_seq = run.next_seq()
                    + u64::from(request.isolation.is_some() || request.cwd.is_some());
                let request_hash = journal_args_hash(
                    &serde_json::to_value(&request).expect("agent request serialises"),
                );
                if recorded_call(&run.replay, agent_call_seq, "agent_call", &request_hash).is_none()
                    && let Err(error) = validate_agent_call(&request)
                {
                    let _ = reply.send(Err(WorkflowHostError::Message(error)));
                    continue;
                }
                let placement_seq = run.next_seq();
                let resolved_working_directory = match resolve_agent_placement_command(
                    &run.state,
                    run_id,
                    topic_id,
                    &run.replay,
                    &run.seq,
                    run.inherited_worker_placement.as_ref(),
                    &request,
                )
                .await
                {
                    Ok(resolved) => resolved,
                    Err(error) => {
                        let refusal = Err(WorkflowHostError::Message(
                            classify_agent_placement_error(error),
                        ));
                        // A placement that took a position is recorded there
                        // as failed, so its answer has a place to keep.
                        if run.next_seq() == placement_seq {
                            let _ = reply.send(refusal);
                        } else {
                            answering(placement_seq).answer(
                                reply,
                                refusal,
                                &driver.parking,
                                &mut driver.host_tasks,
                            );
                        }
                        continue;
                    }
                };
                HostCommand::Agent {
                    request,
                    resolved_working_directory,
                    cancellation,
                    reply,
                }
            }
            command => command,
        };
        match command {
            HostCommand::Agent {
                request,
                resolved_working_directory,
                cancellation,
                reply,
            } => {
                // Stop reaches the worker after the wait for a slot. The
                // worker owns every attempt, including its fallback.
                let outcome =
                    agent::admit(&mut run, request, resolved_working_directory, cancellation).await;
                driver.alongside(
                    heard,
                    reply,
                    outcome,
                    Some(LiveWork::current().unwrap_or_default()),
                );
            }
            HostCommand::Deliver {
                payload,
                cancellation,
                reply,
            } => {
                let command = delivery::deliver(&mut run, payload, cancellation);
                driver.inline(heard, reply, command).await;
            }
            HostCommand::Hold {
                request,
                cancellation,
                reply,
            } => {
                let outcome = hold::raise(&run, request, cancellation).await;
                driver.question(heard, reply, outcome).await;
            }
            HostCommand::Record { kind, message } => {
                let request = serde_json::json!({ "message": message });
                let current_seq = run.take_seq();
                // Replay check like every other journalled command: a resumed
                // script re-emits its logs, and the recorded row already
                // holds them — re-inserting would collide on (run_id, seq).
                if journal_entry_at(&run.replay, current_seq).is_some() {
                    continue;
                }
                if let Ok(intent) = run
                    .state
                    .create_workflow_journal_intent(NewWorkflowJournalIntent {
                        run_id,
                        seq: current_seq,
                        kind,
                        args_hash: journal_args_hash(&request),
                        request,
                        effect_kind: None,
                        idempotency_key: None,
                        target_kind: None,
                    })
                    .await
                {
                    let _ = run
                        .state
                        .complete_workflow_journal_entry(intent.id, Value::Null)
                        .await;
                }
            }
            HostCommand::ProvisionWorker {
                cwd,
                isolation,
                reply,
            } => {
                let current_seq = run.take_seq();
                let result = provision_worker_command(
                    &run.state,
                    run_id,
                    topic_id,
                    &run.replay,
                    current_seq,
                    run.inherited_worker_placement.as_ref(),
                    cwd,
                    isolation,
                )
                .await;
                answering(current_seq).answer(
                    reply,
                    result,
                    &driver.parking,
                    &mut driver.host_tasks,
                );
            }
            HostCommand::ResolveWorkerDirectory { cwd, reply } => {
                let current_seq = run.take_seq();
                let result = resolve_worker_directory_command(
                    &run.state,
                    run_id,
                    topic_id,
                    &run.replay,
                    current_seq,
                    run.inherited_worker_placement.as_ref(),
                    cwd,
                )
                .await;
                answering(current_seq).answer(
                    reply,
                    result,
                    &driver.parking,
                    &mut driver.host_tasks,
                );
            }
            HostCommand::ListWorkerPlacements { reply } => {
                let current_seq = run.take_seq();
                let request = serde_json::json!({"action": "list"});
                let hash = journal_args_hash(&request);
                let existing = journal_entry_at(&run.replay, current_seq);
                let result = if let Some(entry) = existing {
                    if entry.kind != "worker_placement" || entry.args_hash != hash {
                        Err("NondeterministicReplayError".into())
                    } else if entry.status == "completed" {
                        entry
                            .result
                            .clone()
                            .ok_or_else(|| "completed placement listing has no result".into())
                    } else if entry.status == "failed" {
                        Err(entry
                            .error_message
                            .clone()
                            .unwrap_or_else(|| "recorded placement listing failure".into()))
                    } else {
                        complete_worker_placement_listing(&run.state, run_id, entry.id).await
                    }
                } else {
                    match run
                        .state
                        .create_workflow_journal_intent(NewWorkflowJournalIntent {
                            run_id,
                            seq: current_seq,
                            kind: "worker_placement".into(),
                            args_hash: hash,
                            request,
                            effect_kind: None,
                            idempotency_key: None,
                            target_kind: None,
                        })
                        .await
                    {
                        Ok(intent) => {
                            complete_worker_placement_listing(&run.state, run_id, intent.id).await
                        }
                        Err(error) => Err(error.to_string()),
                    }
                };
                answering(current_seq).answer(
                    reply,
                    result,
                    &driver.parking,
                    &mut driver.host_tasks,
                );
            }
            HostCommand::CapturedSources { reply } => {
                let current_seq = run.take_seq();
                let request = serde_json::json!({"action": "captured_sources"});
                let hash = journal_args_hash(&request);
                let result = match journal_entry_at(&run.replay, current_seq) {
                    Some(entry) if entry.kind != "captured_sources" || entry.args_hash != hash => {
                        Err("NondeterministicReplayError".into())
                    }
                    Some(entry) if entry.status == "completed" => entry
                        .result
                        .clone()
                        .ok_or_else(|| "completed captured-sources entry has no result".into()),
                    Some(entry) if entry.status == "failed" => Err(entry
                        .error_message
                        .clone()
                        .unwrap_or_else(|| "recorded captured-sources failure".into())),
                    Some(entry) => {
                        complete_captured_sources(&run.state, run_id, topic_id, entry.id).await
                    }
                    None => match run
                        .state
                        .create_workflow_journal_intent(NewWorkflowJournalIntent {
                            run_id,
                            seq: current_seq,
                            kind: "captured_sources".into(),
                            args_hash: hash,
                            request,
                            effect_kind: None,
                            idempotency_key: None,
                            target_kind: None,
                        })
                        .await
                    {
                        Ok(intent) => {
                            complete_captured_sources(&run.state, run_id, topic_id, intent.id).await
                        }
                        Err(error) => Err(error.to_string()),
                    },
                };
                answering(current_seq).answer(
                    reply,
                    result,
                    &driver.parking,
                    &mut driver.host_tasks,
                );
            }
            HostCommand::DispatchAgent { .. } | HostCommand::Attended { .. } => {
                unreachable!("a command is unwrapped and a dispatch resolved before its turn")
            }
            HostCommand::Workflow {
                request,
                cancellation,
                reply,
            } => {
                let request_json =
                    serde_json::to_value(&request).expect("workflow request serialises");
                let hash = journal_args_hash(&request_json);
                let current_seq = run.next_seq();
                let (entry, resolved) = if let Some(entry) =
                    recorded_call(&run.replay, current_seq, "workflow_call", &hash)
                {
                    (entry.clone(), None)
                } else {
                    if journal_entry_at(&run.replay, current_seq).is_some() {
                        let _ = reply.send(Err("NondeterministicReplayError".into()));
                        continue;
                    }
                    let admission = match find_composed_workflow(
                        &run.state, run_id, topic_id, &request,
                    )
                    .await
                    {
                        Ok(Some(script)) => {
                            admit_child_workflow(&run.state, run_id, topic_id, &request, script)
                                .await
                        }
                        Ok(None) => Ok(Err(missing_composed_workflow(&request.name))),
                        Err(error) => Err(error),
                    };
                    let admission = match admission {
                        Ok(admission) => admission,
                        Err(error) => {
                            let _ = reply.send(Err(error));
                            continue;
                        }
                    };
                    let intent = NewWorkflowJournalIntent {
                        run_id,
                        seq: current_seq,
                        kind: "workflow_call".into(),
                        args_hash: hash,
                        request: request_json,
                        effect_kind: None,
                        idempotency_key: None,
                        target_kind: None,
                    };
                    // A caught admission refusal occupies the same position on replay.
                    // Only an admitted child gets an intent the gateway can restart.
                    let saved = match admission {
                        Ok(script) => run
                            .state
                            .create_workflow_journal_intent(intent)
                            .await
                            .map(|entry| (entry, Some(script))),
                        Err(error) => run
                            .state
                            .create_failed_workflow_journal_entry(intent, &error)
                            .await
                            .map(|entry| (entry, None)),
                    };
                    match saved {
                        Ok(call) => call,
                        Err(error) => {
                            let _ = reply.send(Err(error.to_string()));
                            continue;
                        }
                    }
                };
                run.take_seq();
                if entry.status == "failed" {
                    let error = entry
                        .error_message
                        .unwrap_or_else(|| "recorded child workflow failure".into());
                    answering(current_seq).answer(
                        reply,
                        Err(error),
                        &driver.parking,
                        &mut driver.host_tasks,
                    );
                    continue;
                }

                let state = run.state.clone();
                let work = driver.parking.begin_work();
                let answering = answering(current_seq);
                // A slow child must leave the host loop free to serve other commands.
                driver.host_tasks.spawn(async move {
                    let result = if entry.status == "completed" {
                        entry
                            .result
                            .ok_or_else(|| "completed workflow entry has no result".to_string())
                    } else {
                        Box::pin(complete_workflow_call_entry(
                            &state,
                            run_id,
                            topic_id,
                            entry.id,
                            current_seq,
                            request,
                            cancellation,
                            resolved,
                        ))
                        .await
                    };
                    answering.give(work, reply, result).await;
                });
            }
            HostCommand::AbandonTimer { timer_id } => {
                if let Some(token) = driver.parking.disarm_timer(timer_id) {
                    token.cancel();
                }
            }
            HostCommand::Timer {
                ms,
                timer_id,
                cancellation,
                reply,
            } => {
                let current_seq = run.take_seq();
                let request_json = serde_json::json!({ "ms": ms });
                let hash = journal_args_hash(&request_json);
                // A completed timer entry replays instantly, so a wait the
                // timer won wakes the same way on resume. A started entry is
                // re-armed with its REMAINING time from the recorded start —
                // durable waits are wall-clock, so a four-hour sleep
                // interrupted at hour three owes one hour, not four (a
                // parked run's wake replays through exactly this arm). The
                // intent is written here, in the loop, so timer_entries is
                // populated before any ConfirmTimer can arrive.
                let (entry_id, effective_ms) = match journal_entry_at(&run.replay, current_seq) {
                    Some(entry) if entry.args_hash != hash => {
                        let _ = reply.send(Err("NondeterministicReplayError".into()));
                        continue;
                    }
                    Some(entry) if entry.status == "completed" => {
                        run.timer_entries.insert(timer_id, None);
                        let result = entry
                            .result
                            .clone()
                            .ok_or_else(|| "completed timer entry has no result".to_string());
                        answering(current_seq).answer(
                            reply,
                            result,
                            &driver.parking,
                            &mut driver.host_tasks,
                        );
                        continue;
                    }
                    Some(entry) => {
                        let elapsed = (chrono::Utc::now() - entry.started_at)
                            .num_milliseconds()
                            .max(0) as u64;
                        (entry.id, ms.saturating_sub(elapsed))
                    }
                    None => {
                        match run
                            .state
                            .create_workflow_journal_intent(NewWorkflowJournalIntent {
                                run_id,
                                seq: current_seq,
                                kind: "timer".into(),
                                args_hash: hash,
                                request: request_json,
                                effect_kind: None,
                                idempotency_key: None,
                                target_kind: None,
                            })
                            .await
                        {
                            Ok(intent) => (intent.id, ms),
                            Err(error) => {
                                let _ = reply.send(Err(error.to_string()));
                                continue;
                            }
                        }
                    }
                };
                run.timer_entries.insert(timer_id, Some(entry_id));
                driver.parking.begin_wait(&heard);
                let due = chrono::Utc::now()
                    + chrono::Duration::milliseconds(effective_ms.min(i64::MAX as u64) as i64);
                // Once parked, every further timer draining from the queue
                // joins the park — a run wakes at its EARLIEST due, so a
                // later, shorter timer lowers wake_at and a longer one
                // changes nothing.
                let reply = match driver.parking.join_park(reply) {
                    Ok(()) => {
                        if let Some(current_due) = driver.parking.parked_due()
                            && due < current_due
                        {
                            if let Err(error) =
                                run.state.storage.set_workflow_run_parked(run_id, due).await
                            {
                                tracing::warn!(%run_id, %error, "could not lower a parked run's wake time");
                            } else {
                                driver.parking.lower_wake(due);
                            }
                        }
                        continue;
                    }
                    Err(reply) => reply,
                };
                // A durable parked wait: a long enough sleep, with nothing
                // alive the park would lose (the guard in
                // workflow/parking.rs), tears the engine down instead of
                // holding an OS thread on a timer. The run records when it
                // is due; the waker resumes it by replay, and this same arm
                // then fires the remainder.
                let reply = if effective_ms >= driver.park_threshold_ms {
                    let Some(reply) = driver
                        .parking
                        .park(
                            &run.state,
                            run_id,
                            &mut driver.commands,
                            Wake::Timer(due),
                            reply,
                        )
                        .await
                    else {
                        continue;
                    };
                    reply
                } else {
                    reply
                };
                let abandon = CancellationToken::new();
                driver.parking.arm_timer(timer_id, abandon.clone());
                let order = Arc::clone(&driver.replay_order);
                // The firing only reports; it writes nothing. The journal
                // settles on the race's verdict via ConfirmTimer.
                tokio::spawn(async move {
                    tokio::select! {
                        // One that ran out while the run was down, or as it
                        // was taken up, comes after all the script had heard.
                        () = async {
                            tokio::time::sleep(std::time::Duration::from_millis(effective_ms)).await;
                            order.turn_of(current_seq).await;
                        } => {
                            // Reporting only — the entry is completed by
                            // ConfirmTimer once the race declares this
                            // firing the winner. A firing the race ignores
                            // (its wait() already took a completion) leaves
                            // the entry `started`.
                            let _ = reply.send(Ok(serde_json::json!({ "fired": true })));
                        }
                        () = abandon.cancelled() => {}
                        () = cancellation.cancelled() => {
                            let _ = reply.send(Err("WorkflowCancelledError: timer cancelled".into()));
                        }
                    }
                });
            }
            HostCommand::ConfirmTimer { timer_id, reply } => {
                driver.parking.disarm_timer(timer_id);
                let result = match run.timer_entries.get(&timer_id) {
                    // Replayed-completed: nothing to write.
                    Some(None) => Ok(()),
                    Some(Some(entry_id)) => run
                        .state
                        .complete_workflow_journal_entry(
                            *entry_id,
                            serde_json::json!({"fired": true}),
                        )
                        .await
                        .map(|_| ())
                        .map_err(|error| error.to_string()),
                    None => Err("WaitTimerError: unknown timer id".into()),
                };
                let _ = reply.send(result);
            }
            HostCommand::PostEvent { mut event, reply } => {
                // Kind validation consumes no journal seq, so it is
                // deterministic across live runs and replays alike.
                event.kind = match normalise_run_event_kind(&event.kind) {
                    Ok(kind) => kind,
                    Err(error) => {
                        let _ = reply.send(Err(error));
                        continue;
                    }
                };
                let current_seq = run.take_seq();
                let request_json = serde_json::json!({
                    "action": "post", "kind": event.kind, "payload": event.payload,
                });
                let hash = journal_args_hash(&request_json);
                let result = match journal_entry_at(&run.replay, current_seq) {
                    Some(entry) if entry.args_hash != hash => {
                        Err("NondeterministicReplayError".into())
                    }
                    Some(entry) if entry.status == "completed" => entry
                        .result
                        .clone()
                        .ok_or_else(|| "completed event entry has no result".to_string()),
                    Some(entry) if entry.status == "failed" => Err(entry
                        .error_message
                        .clone()
                        .unwrap_or_else(|| "recorded event failure".to_string())),
                    // Started: the original run crashed between intent and
                    // completion. The row insert is idempotent on the entry
                    // id, so re-completing never duplicates the event.
                    Some(entry) => complete_event_post(&run.state, run_id, entry.id, event).await,
                    None => {
                        match run
                            .state
                            .create_workflow_journal_intent(NewWorkflowJournalIntent {
                                run_id,
                                seq: current_seq,
                                kind: "event".into(),
                                args_hash: hash,
                                request: request_json,
                                effect_kind: None,
                                idempotency_key: None,
                                target_kind: None,
                            })
                            .await
                        {
                            Ok(intent) => {
                                complete_event_post(&run.state, run_id, intent.id, event).await
                            }
                            Err(error) => Err(error.to_string()),
                        }
                    }
                };
                answering(current_seq).answer(
                    reply,
                    result,
                    &driver.parking,
                    &mut driver.host_tasks,
                );
            }
            HostCommand::AwaitEvent { request, reply } => {
                if request.kinds.is_empty() {
                    let _ = reply.send(Err(
                        "RunEventError: kinds must contain at least one namespaced event kind"
                            .into(),
                    ));
                    continue;
                }
                let kinds = match request
                    .kinds
                    .iter()
                    .map(|kind| normalise_run_event_kind(kind))
                    .collect::<Result<Vec<_>, _>>()
                {
                    Ok(kinds) => kinds,
                    Err(error) => {
                        let _ = reply.send(Err(error));
                        continue;
                    }
                };
                let current_seq = run.take_seq();
                let request_json = serde_json::json!({"action": "await", "kinds": kinds});
                let hash = journal_args_hash(&request_json);
                let existing = journal_entry_at(&run.replay, current_seq).cloned();
                if existing
                    .as_ref()
                    .is_some_and(|entry| entry.args_hash != hash)
                {
                    let _ = reply.send(Err("NondeterministicReplayError".into()));
                    continue;
                }
                if let Some(entry) = existing
                    .as_ref()
                    .filter(|entry| entry.status == "completed")
                {
                    let result = entry
                        .result
                        .clone()
                        .ok_or_else(|| "completed await-event entry has no result".to_string());
                    answering(current_seq).answer(
                        reply,
                        result,
                        &driver.parking,
                        &mut driver.host_tasks,
                    );
                    continue;
                }
                if let Some(entry) = existing.as_ref().filter(|entry| entry.status == "failed") {
                    let error = entry
                        .error_message
                        .clone()
                        .unwrap_or_else(|| "recorded await-event failure".into());
                    answering(current_seq).answer(
                        reply,
                        Err(error),
                        &driver.parking,
                        &mut driver.host_tasks,
                    );
                    continue;
                }
                let entry_id = match existing {
                    Some(entry) => entry.id,
                    None => match run
                        .state
                        .create_workflow_journal_intent(NewWorkflowJournalIntent {
                            run_id,
                            seq: current_seq,
                            kind: "await_event".into(),
                            args_hash: hash,
                            request: request_json,
                            effect_kind: None,
                            idempotency_key: None,
                            target_kind: None,
                        })
                        .await
                    {
                        Ok(entry) => entry.id,
                        Err(error) => {
                            let _ = reply.send(Err(error.to_string()));
                            continue;
                        }
                    },
                };
                let reply =
                    match complete_await_event(&run.state, run_id, entry_id, current_seq, &kinds)
                        .await
                    {
                        Ok(Some(result)) => {
                            answering(current_seq).answer(
                                reply,
                                Ok(result),
                                &driver.parking,
                                &mut driver.host_tasks,
                            );
                            continue;
                        }
                        Ok(None) => reply,
                        Err(error) => {
                            let _ = reply.send(Err(error));
                            continue;
                        }
                    };
                driver
                    .parking
                    .wait_for_answer(
                        &run.state,
                        run_id,
                        &mut driver.commands,
                        Waiting {
                            question: Question::Event { kinds },
                            entry_id,
                            seq: current_seq,
                            heard,
                            reply,
                        },
                    )
                    .await;
            }
            HostCommand::DeliverEvents { selection, reply } => {
                let current_seq = run.take_seq();
                let mut request_json = serde_json::to_value(&selection).expect("event selection");
                request_json["action"] = serde_json::json!("deliver");
                let hash = journal_args_hash(&request_json);
                let result = match journal_entry_at(&run.replay, current_seq) {
                    Some(entry) if entry.args_hash != hash => {
                        Err("NondeterministicReplayError".into())
                    }
                    Some(entry) if entry.status == "completed" => entry
                        .result
                        .clone()
                        .ok_or_else(|| "completed event entry has no result".to_string()),
                    Some(entry) if entry.status == "failed" => Err(entry
                        .error_message
                        .clone()
                        .unwrap_or_else(|| "recorded event failure".to_string())),
                    // Started: the stamp is idempotent, so redoing it is safe.
                    Some(entry) => {
                        complete_events_delivery(
                            &run.state,
                            run_id,
                            entry.id,
                            current_seq,
                            &selection,
                        )
                        .await
                    }
                    None => {
                        match run
                            .state
                            .create_workflow_journal_intent(NewWorkflowJournalIntent {
                                run_id,
                                seq: current_seq,
                                kind: "event".into(),
                                args_hash: hash,
                                request: request_json,
                                effect_kind: None,
                                idempotency_key: None,
                                target_kind: None,
                            })
                            .await
                        {
                            Ok(intent) => {
                                complete_events_delivery(
                                    &run.state,
                                    run_id,
                                    intent.id,
                                    current_seq,
                                    &selection,
                                )
                                .await
                            }
                            Err(error) => Err(error.to_string()),
                        }
                    }
                };
                answering(current_seq).answer(
                    reply,
                    result,
                    &driver.parking,
                    &mut driver.host_tasks,
                );
            }
            HostCommand::OpenHeldWorker { open, reply } => {
                let requested_agent = open.agent.clone();
                let current_seq = run.next_seq();
                let run_models = match run.state.storage.get_workflow_run(run_id).await {
                    Ok(run) => run.map(|run| run.models).unwrap_or_default(),
                    Err(error) => {
                        let _ = reply.send(Err(format!("HeldWorkerError: {error}")));
                        continue;
                    }
                };
                // The worker's model is chosen from what the script asked
                // for; a replayed opening keeps the choice it recorded, so
                // its names are read in the catalogues they were read in
                // even where its agent's settings have changed since.
                let mut chosen = super::agent_call::choose_worker_model(
                    &run.state,
                    topic_id,
                    &run_models,
                    open.agent.as_deref(),
                    open.task.as_deref(),
                    open.model.as_deref(),
                )
                .await;
                // A refused open leaves no row. The next recorded open may
                // belong to a later request naming a different agent.
                let open = match journal_entry_at(&run.replay, current_seq) {
                    Some(entry)
                        if entry.kind == "worker"
                            && entry.request.get("action").and_then(Value::as_str)
                                == Some("open")
                            && entry.request["open"]["agent"].as_str() == open.agent.as_deref() =>
                    {
                        let recorded = entry
                            .request
                            .get("open")
                            .cloned()
                            .ok_or_else(|| {
                                "recorded worker open has no creation envelope".to_string()
                            })
                            .and_then(|value| {
                                serde_json::from_value::<HeldWorkerOpen>(value)
                                    .map_err(|error| error.to_string())
                            });
                        let recorded = match recorded {
                            Ok(recorded) => recorded,
                            Err(error) => {
                                let _ = reply.send(Err(error));
                                continue;
                            }
                        };
                        if let Some(choice) = entry
                            .request
                            .get("model_choice")
                            .cloned()
                            .and_then(|choice| serde_json::from_value(choice).ok())
                        {
                            chosen.choice = choice;
                        }
                        // The opening settled the worker's model, so what
                        // its task names now is left unread.
                        chosen.key.clone_from(&recorded.model);
                        chosen.opened_on = entry
                            .request
                            .get("opened_on")
                            .cloned()
                            .and_then(|identity| serde_json::from_value(identity).ok());
                        // The script's names are read again in the
                        // catalogues the opening read them in.
                        let resolved_agent = entry.request["resolved_agent"]
                            .as_str()
                            .map(str::to_owned)
                            .or_else(|| recorded.agent.clone())
                            .unwrap_or_else(|| {
                                super::agent_call::BARE_WORKFLOW_AGENT_ID.to_owned()
                            });
                        let catalogues = match super::held_worker::held_worker_catalogues(
                            &run.state,
                            topic_id,
                            &run_models,
                            &chosen,
                            &resolved_agent,
                            recorded.task.as_deref(),
                            recorded.fallback_model.is_some(),
                        )
                        .await
                        {
                            Ok(catalogues) => catalogues,
                            Err(error) => {
                                let _ = reply.send(Err(format!("HeldWorkerError: {error}")));
                                continue;
                            }
                        };
                        if !held_worker_replay_matches(&catalogues, &open, &recorded) {
                            let _ = reply.send(Err("NondeterministicReplayError".into()));
                            continue;
                        }
                        let mut creation = recorded;
                        if let Some(id) = entry.request["resolved_agent"].as_str() {
                            creation.agent = Some(id.to_owned());
                        }
                        creation
                    }
                    _ => {
                        match resolve_held_worker_open(
                            &run.state,
                            topic_id,
                            &run_models,
                            &chosen,
                            open,
                        )
                        .await
                        {
                            Ok((open, opened_on)) => {
                                chosen.opened_on = opened_on;
                                open
                            }
                            Err(error) => {
                                let _ = reply.send(Err(format!("HeldWorkerError: {error}")));
                                continue;
                            }
                        }
                    }
                };
                let mut request = serde_json::json!({
                    "action": "open",
                    "open": serde_json::to_value(&open).expect("held worker open serialises"),
                });
                if open.agent != requested_agent {
                    // Match the script's selector on replay and keep the identity chosen at open.
                    request["open"]["agent"] = serde_json::json!(requested_agent);
                    request["resolved_agent"] = serde_json::json!(open.agent);
                }
                let hash = journal_args_hash(&request);
                // Who chose the model, and which model its key named, are a
                // record of the opening, not part of what the script asked
                // for.
                request["model_choice"] = serde_json::json!(chosen.choice);
                request["opened_on"] = serde_json::json!(chosen.opened_on);
                run.take_seq();
                let result = match journal_entry_at(&run.replay, current_seq) {
                    Some(entry) if entry.kind != "worker" || entry.args_hash != hash => {
                        Err("NondeterministicReplayError".into())
                    }
                    Some(entry) if entry.status == "completed" => entry
                        .result
                        .clone()
                        .ok_or_else(|| "completed worker entry has no result".to_string()),
                    Some(entry) if entry.status == "failed" => Err(entry
                        .error_message
                        .clone()
                        .unwrap_or_else(|| "recorded worker failure".to_string())),
                    // Started: the original run crashed between intent and
                    // completion. The worker id is the entry id, so
                    // re-completing lands the same identity it would have.
                    Some(entry) => complete_worker_open(&run.state, entry.id, &open).await,
                    None => {
                        match run
                            .state
                            .create_workflow_journal_intent(NewWorkflowJournalIntent {
                                run_id,
                                seq: current_seq,
                                kind: "worker".into(),
                                args_hash: hash,
                                request,
                                effect_kind: None,
                                idempotency_key: None,
                                target_kind: None,
                            })
                            .await
                        {
                            Ok(intent) => complete_worker_open(&run.state, intent.id, &open).await,
                            Err(error) => Err(error.to_string()),
                        }
                    }
                };
                if let Ok(value) = result.as_ref()
                    && let Some(worker_id) = value
                        .get("worker_id")
                        .and_then(Value::as_str)
                        .and_then(|id| Uuid::parse_str(id).ok())
                {
                    run.held_workers.insert(
                        worker_id,
                        HeldWorker {
                            model: super::agent_call::WorkerModel {
                                choice: chosen.choice,
                                key: open.model.clone(),
                                opened_on: chosen.opened_on,
                            },
                            selected_model: Arc::new(std::sync::Mutex::new(open.model.clone())),
                            open,
                            session: Arc::new(std::sync::Mutex::new(None)),
                            last_completed_at: Arc::new(std::sync::Mutex::new(chrono::Utc::now())),
                        },
                    );
                }
                answering(current_seq).answer(
                    reply,
                    result,
                    &driver.parking,
                    &mut driver.host_tasks,
                );
            }
            HostCommand::CloseHeldWorker { worker_id, reply } => {
                // Closing a worker that was never open, or is already closed,
                // is a script error and consumes no journal seq — the same
                // treatment event-kind validation gets, so the verdict is
                // identical live and on replay.
                if !run.held_workers.contains_key(&worker_id) {
                    let _ = reply.send(Err(format!(
                        "HeldWorkerError: worker {worker_id} is not an open worker of this run"
                    )));
                    continue;
                }
                let current_seq = run.take_seq();
                let request = serde_json::json!({
                    "action": "close", "worker_id": worker_id, "closed_by": "script",
                });
                let hash = journal_args_hash(&request);
                let result = match journal_entry_at(&run.replay, current_seq) {
                    Some(entry) if entry.kind != "worker" || entry.args_hash != hash => {
                        Err("NondeterministicReplayError".into())
                    }
                    Some(entry) if entry.status == "completed" => entry
                        .result
                        .clone()
                        .ok_or_else(|| "completed worker entry has no result".to_string()),
                    Some(entry) if entry.status == "failed" => Err(entry
                        .error_message
                        .clone()
                        .unwrap_or_else(|| "recorded worker failure".to_string())),
                    Some(entry) => {
                        complete_worker_close(&run.state, entry.id, worker_id, "script").await
                    }
                    None => {
                        match run
                            .state
                            .create_workflow_journal_intent(NewWorkflowJournalIntent {
                                run_id,
                                seq: current_seq,
                                kind: "worker".into(),
                                args_hash: hash,
                                request,
                                effect_kind: None,
                                idempotency_key: None,
                                target_kind: None,
                            })
                            .await
                        {
                            Ok(intent) => {
                                complete_worker_close(&run.state, intent.id, worker_id, "script")
                                    .await
                            }
                            Err(error) => Err(error.to_string()),
                        }
                    }
                };
                if result.is_ok() {
                    run.held_workers.remove(&worker_id);
                }
                answering(current_seq).answer(
                    reply,
                    result,
                    &driver.parking,
                    &mut driver.host_tasks,
                );
            }
            HostCommand::HeldWorkerStaleness { worker_id, reply } => {
                let Some(worker) = run.held_workers.get(&worker_id) else {
                    let _ = reply.send(Err(format!(
                        "HeldWorkerError: worker {worker_id} is not an open worker of this run"
                    )));
                    continue;
                };
                let current_seq = run.take_seq();
                let request = serde_json::json!({
                    "action": "staleness", "worker_id": worker_id,
                });
                let hash = journal_args_hash(&request);
                let result = match journal_entry_at(&run.replay, current_seq) {
                    Some(entry) if entry.kind != "worker" || entry.args_hash != hash => {
                        Err("NondeterministicReplayError".into())
                    }
                    // Replay returns the RECORDED reading. Idle time is
                    // wall-clock, so a fresh measurement here would differ
                    // from the one the script branched on live.
                    Some(entry) if entry.status == "completed" => entry
                        .result
                        .clone()
                        .ok_or_else(|| "completed worker entry has no result".to_string()),
                    Some(entry) if entry.status == "failed" => Err(entry
                        .error_message
                        .clone()
                        .unwrap_or_else(|| "recorded worker failure".to_string())),
                    existing => {
                        let reading =
                            held_worker_staleness_reading(&run.state.active_config(), worker);
                        match existing {
                            Some(entry) => run
                                .state
                                .complete_workflow_journal_entry(entry.id, reading.clone())
                                .await
                                .map(|_| reading)
                                .map_err(|error| error.to_string()),
                            None => {
                                match run
                                    .state
                                    .create_workflow_journal_intent(NewWorkflowJournalIntent {
                                        run_id,
                                        seq: current_seq,
                                        kind: "worker".into(),
                                        args_hash: hash,
                                        request,
                                        effect_kind: None,
                                        idempotency_key: None,
                                        target_kind: None,
                                    })
                                    .await
                                {
                                    Ok(intent) => run
                                        .state
                                        .complete_workflow_journal_entry(intent.id, reading.clone())
                                        .await
                                        .map(|_| reading)
                                        .map_err(|error| error.to_string()),
                                    Err(error) => Err(error.to_string()),
                                }
                            }
                        }
                    }
                };
                answering(current_seq).answer(
                    reply,
                    result,
                    &driver.parking,
                    &mut driver.host_tasks,
                );
            }
            HostCommand::BudgetSnapshot { reply } => {
                let current_seq = run.take_seq();
                let request_json = serde_json::json!({ "budget": "snapshot" });
                let hash = journal_args_hash(&request_json);
                let result = match journal_entry_at(&run.replay, current_seq) {
                    Some(entry) if entry.args_hash != hash => {
                        Err("NondeterministicReplayError".into())
                    }
                    // Replay returns the RECORDED reading: the live counters
                    // hold end-state by now, and a script that branched on
                    // this value live must branch the same way again.
                    Some(entry) if entry.status == "completed" => {
                        let reading = entry
                            .result
                            .clone()
                            .ok_or_else(|| "completed budget entry has no result".to_string());
                        if reading
                            .as_ref()
                            .is_ok_and(|reading| reading["winding_down"] == true)
                        {
                            run.winding_down = true;
                            let mut accounting = run.token_budget.lock().await;
                            if accounting.closing_limit.is_none() && reading.is_ok() {
                                accounting.closing_limit = Some(
                                    fallback_agent_usage_before(
                                        &run.replay,
                                        current_seq,
                                        &run.budget,
                                    )
                                    .0
                                    .saturating_add(run.budget.reserved_closing_tokens.unwrap_or(0))
                                    .saturating_add(accounting.replayed_working_credit),
                                );
                                accounting.replayed_working_credit = 0;
                                *run.live_budget.lock().expect("live budget reading") =
                                    accounting.live_reading(&run.budget);
                            }
                        }
                        reading
                    }
                    Some(entry) if entry.status == "failed" => Err(entry
                        .error_message
                        .clone()
                        .unwrap_or_else(|| "recorded budget failure".to_string())),
                    existing => {
                        let mut accounting = run.token_budget.lock().await;
                        let spent = accounting.spent;
                        let committed = spent
                            .saturating_add(accounting.working_reserved)
                            .saturating_add(accounting.closing_reserved);
                        let snapshot_starts_wind_down = !run.winding_down
                            && accounting.usage_unavailable_calls == 0
                            && run
                                .budget
                                .reserved_closing_tokens
                                .filter(|reserve| *reserve > 0)
                                .is_some_and(|reserve| {
                                    let working_limit = run
                                        .budget
                                        .max_total_tokens
                                        .unwrap_or(0)
                                        .saturating_sub(reserve);
                                    working_limit.saturating_sub(committed)
                                        < run.working_token_reservation.unwrap_or(0)
                                });
                        let reading_winding_down = run.winding_down || snapshot_starts_wind_down;
                        let usage_complete = accounting.usage_unavailable_calls == 0;
                        let working_remaining = usage_complete
                            .then(|| {
                                run.budget.max_total_tokens.map(|limit| {
                                    limit
                                        .saturating_sub(
                                            run.budget.reserved_closing_tokens.unwrap_or(0),
                                        )
                                        .saturating_sub(spent)
                                })
                            })
                            .flatten();
                        let proposed_closing_limit = snapshot_starts_wind_down.then(|| {
                            spent.saturating_add(run.budget.reserved_closing_tokens.unwrap_or(0))
                        });
                        let closing_limit = proposed_closing_limit.or(accounting.closing_limit);
                        let remaining =
                            accounting.remaining(run.budget.max_total_tokens, closing_limit);
                        let closing_remaining = usage_complete
                            .then(|| {
                                closing_partition_remaining(
                                    run.budget.max_total_tokens,
                                    run.budget.reserved_closing_tokens,
                                    closing_limit,
                                    spent,
                                )
                            })
                            .flatten();
                        let working_remaining = if !usage_complete {
                            None
                        } else if reading_winding_down {
                            run.budget.max_total_tokens.map(|_| 0)
                        } else {
                            working_remaining
                        };
                        let mut reading = serde_json::json!({
                            "spent": spent,
                            "remaining": remaining,
                            "working_remaining": working_remaining,
                            "closing_remaining": closing_remaining,
                            "winding_down": reading_winding_down,
                            "usage_unavailable_calls": accounting.usage_unavailable_calls,
                        });
                        reading["per_route"] =
                            terminal_budget_reading(&accounting, &run.budget)["per_route"].clone();
                        let entry_id = match existing {
                            Some(entry) => Ok(entry.id),
                            None => run
                                .state
                                .create_workflow_journal_intent(NewWorkflowJournalIntent {
                                    run_id,
                                    seq: current_seq,
                                    kind: "budget".into(),
                                    args_hash: hash,
                                    request: request_json,
                                    effect_kind: None,
                                    idempotency_key: None,
                                    target_kind: None,
                                })
                                .await
                                .map(|intent| intent.id)
                                .map_err(|error| error.to_string()),
                        };
                        match entry_id {
                            Ok(entry_id) => match run
                                .state
                                .complete_workflow_journal_entry(entry_id, reading.clone())
                                .await
                            {
                                Ok(_) => {
                                    if snapshot_starts_wind_down {
                                        run.winding_down = true;
                                        accounting.closing_limit = proposed_closing_limit;
                                        accounting.replayed_working_credit = 0;
                                        *run.live_budget.lock().expect("live budget reading") =
                                            accounting.live_reading(&run.budget);
                                    }
                                    Ok(reading)
                                }
                                Err(error) => Err(error.to_string()),
                            },
                            Err(error) => Err(error),
                        }
                    }
                };
                answering(current_seq).answer(
                    reply,
                    result,
                    &driver.parking,
                    &mut driver.host_tasks,
                );
            }
            HostCommand::Gate {
                request,
                cancellation,
                reply,
            } => {
                let current_seq = run.take_seq();
                let request_json = serde_json::to_value(&request).expect("gate request serialises");
                let hash = journal_args_hash(&request_json);
                let existing = journal_entry_at(&run.replay, current_seq).cloned();
                let state = run.state.clone();
                let work = driver.parking.begin_work();
                let answering = answering(current_seq);
                // Spawned like agent calls: a model evaluation must not block
                // log records and timer arms.
                driver.host_tasks.spawn(carried(async move {
                    let result = match existing {
                        Some(entry) if entry.args_hash != hash => {
                            Err("NondeterministicReplayError".into())
                        }
                        Some(entry) if entry.status == "completed" => {
                            entry
                                .result
                                .clone()
                                .ok_or_else(|| "completed gate entry has no result".to_string())
                        }
                        Some(entry) if entry.status == "failed" => Err(entry
                            .error_message
                            .clone()
                            .unwrap_or_else(|| "recorded gate failure".to_string())),
                        Some(entry) => {
                            complete_gate_entry(&state, run_id, entry.id, request, cancellation)
                                .await
                        }
                        None if request.criteria.trim().is_empty() => Err(
                            "RunEventError: gate() needs `criteria`, a sentence saying what would be worth waking for"
                                .into(),
                        ),
                        None => {
                            match state
                                .create_workflow_journal_intent(NewWorkflowJournalIntent {
                                    run_id,
                                    seq: current_seq,
                                    kind: "gate".into(),
                                    args_hash: hash,
                                    request: request_json,
                                    effect_kind: None,
                                    idempotency_key: None,
                                    target_kind: None,
                                })
                                .await
                            {
                                Ok(intent) => {
                                    complete_gate_entry(
                                        &state,
                                        run_id,
                                        intent.id,
                                        request,
                                        cancellation,
                                    )
                                    .await
                                }
                                Err(error) => Err(error.to_string()),
                            }
                        }
                    };
                    answering.give(work, reply, result).await;
                }));
            }
        }
    }
    // On channel close (including Stop or sleep), release ordered replies
    // and drain every journal writer before terminal handover. A timer's
    // firing writes nothing and is never joined here.
    driver.replay_order.end();
    while driver.host_tasks.join_next().await.is_some() {}
}

/// How often a wait that could not park — a hold, an event wait — re-reads
/// what it waits for. Only reached when the park guard refused; a parked run
/// is woken by the answer or the post itself.
const REFUSED_PARK_WATCH_INTERVAL_MS: u64 = 200;

#[cfg(test)]
mod tests;
