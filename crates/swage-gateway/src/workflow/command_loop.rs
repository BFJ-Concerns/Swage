//! One engine generation serves host commands in script order. Handlers
//! borrow the run for admission and return what remains to be done. Only
//! the loop owns the channel, parking, replay order and outstanding tasks.

use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use serde_json::Value;
use swage_protocol::client::workflow::WorkflowBudget;
use swage_provider::live_work::LiveWork;
use swage_storage::WorkflowJournalRecord;
use swage_workflow::ResolvedWorkerPlacement;
use tokio::sync::{Mutex, Semaphore, mpsc, oneshot};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::budget::{
    AttemptAdmission, CallSpend, LiveBudgetReading, RouteTokenBudgetState,
    token_reservation_per_call,
};
use super::handover::FailedAgentCallRef;
use super::held_worker::HeldWorker;
use super::host::{HostCommand, HostCommandAdmission, Received, WORK_STOPPED};
use super::parking::{Question, RunParking, Waiting, Wake};
use super::replay_order::{Answering, ReplayOrder};

use crate::state::AppState;

mod agent;
mod board;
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
    timer_entries: HashMap<u64, (u64, Option<Uuid>)>,
    /// The command in hand is a specialist's whose script has returned.
    withdrawn: bool,
}

impl Run {
    /// Whether the command in hand, whose place in the journal is `existing`,
    /// must start nothing. It still takes its position, so that the script's
    /// own calls keep theirs when a run is taken up again, and still hears
    /// what the journal holds.
    fn withdraws(&self, existing: Option<&WorkflowJournalRecord>) -> bool {
        self.withdrawn
            && existing.is_none_or(|entry| !matches!(entry.status.as_str(), "completed" | "failed"))
    }

    fn specialists_stopped(&self) -> bool {
        self.admission
            .lock()
            .expect("host command admission")
            .specialists_stopped()
    }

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
    let replay_order = Arc::new(ReplayOrder::new(&replay, &admission));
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
        withdrawn: false,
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
    Box::pin(serve(driver, run)).await;
}

impl CommandLoop {
    /// A refused park hands back commands ahead of the channel. A watch
    /// tick alone never advances the script.
    async fn next(&mut self, run: &Run) -> Option<HostCommand> {
        self.parking.reached(run.next_seq(), &self.commands);
        loop {
            if let Some(command) = self.parking.next_deferred() {
                return Some(command);
            }
            tokio::select! {
                command = self.commands.recv() => return command,
                _ = self.watch.tick(), if self.parking.watching() => {
                    self.parking.check_waits(&self.state, self.run_id, &mut self.commands, &mut self.host_tasks).await;
                }
            }
        }
    }

    /// A replayed answer waiting for its turn must leave the loop free
    /// to read the command it is waiting behind.
    async fn respond<T: Send + 'static, P: Send>(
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
                Answering::new(
                    self.state.storage.clone(),
                    self.run_id,
                    self.replay_order.clone(),
                    seq,
                    heard.clone(),
                )
                .answer(reply, result, &self.parking, &mut self.host_tasks)
                .await;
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
        let outcome = command.await;
        self.respond(&heard, reply, outcome).await;
    }

    /// Claim the reply before the loop advances. Keep the run awake until
    /// the work settles, even if Stop arrives or the script drops its end.
    async fn alongside<T: Send + 'static>(
        &mut self,
        heard: Option<CancellationToken>,
        reply: oneshot::Sender<T>,
        outcome: Outcome<T, impl Future<Output = T> + Send + 'static>,
        scope: Option<LiveWork>,
    ) {
        let Some((seq, task, reply)) = self.respond(&heard, reply, outcome).await else {
            return;
        };
        let answering = Answering::new(
            self.state.storage.clone(),
            self.run_id,
            self.replay_order.clone(),
            seq,
            heard,
        );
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
        if let Some((seq, (entry_id, question), reply)) = self.respond(&heard, reply, outcome).await
        {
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

    /// A timer may park or join a park. Only its verdict can write the
    /// journal, so an in-process firing stays outside the writer drain.
    async fn wait_for_timer(
        &mut self,
        heard: Option<CancellationToken>,
        reply: oneshot::Sender<Result<Value, String>>,
        timer_id: u64,
        cancellation: CancellationToken,
        outcome: Outcome<Result<Value, String>, u64>,
    ) {
        let Some((current_seq, effective_ms, reply)) = self.respond(&heard, reply, outcome).await
        else {
            return;
        };
        let run_id = self.run_id;
        self.parking.begin_wait(&heard);
        let due = chrono::Utc::now()
            + chrono::Duration::milliseconds(effective_ms.min(i64::MAX as u64) as i64);
        // Once parked, every further timer draining from the queue
        // joins the park — a run wakes at its EARLIEST due, so a
        // later, shorter timer lowers wake_at and a longer one
        // changes nothing.
        let reply = match self.parking.join_park(reply) {
            Ok(()) => {
                if let Some(current_due) = self.parking.parked_due()
                    && due < current_due
                {
                    if let Err(error) = self
                        .state
                        .storage
                        .set_workflow_run_parked(run_id, due)
                        .await
                    {
                        tracing::warn!(%run_id, %error, "could not lower a parked run's wake time");
                    } else {
                        self.parking.lower_wake(due);
                    }
                }
                return;
            }
            Err(reply) => reply,
        };
        // A durable parked wait: a long enough sleep, with nothing
        // alive the park would lose (the guard in
        // workflow/parking.rs), tears the engine down instead of
        // holding an OS thread on a timer. The run records when it
        // is due; the waker resumes it by replay, and this same arm
        // then fires the remainder.
        let reply = if effective_ms >= self.park_threshold_ms {
            let Some(reply) = self
                .parking
                .park(
                    &self.state,
                    run_id,
                    &mut self.commands,
                    Wake::Timer(due),
                    reply,
                )
                .await
            else {
                return;
            };
            reply
        } else {
            reply
        };
        let abandon = CancellationToken::new();
        self.parking.arm_timer(timer_id, abandon.clone());
        let order = Arc::clone(&self.replay_order);

        order.ask(current_seq);
        tokio::spawn(timer::fire(
            effective_ms,
            current_seq,
            order,
            abandon,
            cancellation,
            reply,
        ));
    }
}

/// Admission and inline work hold up both the next command and the
/// watch. Stop reaches operations through their own cancellation tokens.
/// Never race an accepted journal write against Stop or a park.
async fn serve(mut driver: CommandLoop, mut run: Run) {
    // A shutdown may cut a dispatch off before it writes any intent.
    // Leave the untouched suffix for replay: never let another command
    // write past that point. Already admitted writers still settle below.
    let closed = run
        .admission
        .lock()
        .expect("host command admission")
        .closed
        .clone();
    while let Some(command) = driver.next(&run).await {
        // A terminal run can still keep the script's log and phase
        // messages. A run left for restart must stop at the first gap.
        if run.state.workflow_shutdown.is_cancelled()
            || (closed.is_cancelled() && !matches!(command, HostCommand::Record { .. }))
        {
            command.reject(WORK_STOPPED);
            continue;
        }
        let Some(Received {
            command,
            heard,
            withdrawn,
        }) = command.attended(&run.admission)
        else {
            continue;
        };
        run.withdrawn = withdrawn;
        driver.parking.track_reply(&heard);

        match command {
            HostCommand::Attended { .. } => unreachable!("a command is unwrapped at receipt"),
            HostCommand::DispatchAgent {
                request,
                cancellation,
                reply,
            } => {
                let outcome = Box::pin(agent::dispatch(&mut run, request, cancellation)).await;
                Box::pin(driver.alongside(
                    heard,
                    reply,
                    outcome,
                    Some(LiveWork::current().unwrap_or_default()),
                ))
                .await;
            }
            HostCommand::Agent {
                request,
                resolved_working_directory,
                cancellation,
                reply,
            } => {
                // Stop covers the wait for a slot as well as each attempt.
                let outcome =
                    agent::admit(&mut run, request, resolved_working_directory, cancellation).await;
                Box::pin(driver.alongside(
                    heard,
                    reply,
                    outcome,
                    Some(LiveWork::current().unwrap_or_default()),
                ))
                .await;
            }
            HostCommand::Workflow {
                request,
                cancellation,
                reply,
            } => {
                let outcome = child::admit(&run, request, cancellation).await;
                driver.alongside(heard, reply, outcome, None).await;
            }
            HostCommand::Gate {
                request,
                cancellation,
                reply,
            } => {
                let outcome = gate::evaluate(&run, request, cancellation);
                driver
                    .alongside(heard, reply, outcome, LiveWork::current())
                    .await;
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
            HostCommand::AwaitEvent {
                request,
                cancellation,
                reply,
            } => {
                let outcome = events::await_event(&run, request, cancellation).await;
                driver.question(heard, reply, outcome).await;
            }
            HostCommand::Board {
                action,
                cancellation,
                reply,
            } => {
                let command = Box::pin(board::execute(&run, action, &cancellation));
                driver.inline(heard, reply, command).await;
            }
            HostCommand::PostEvent { event, reply } => {
                driver.inline(heard, reply, events::post(&run, event)).await;
            }
            HostCommand::DeliverEvents { selection, reply } => {
                driver
                    .inline(heard, reply, events::deliver(&run, selection))
                    .await;
            }
            HostCommand::Timer {
                ms,
                timer_id,
                cancellation,
                reply,
            } => {
                let outcome = timer::arm(&mut run, ms, timer_id).await;
                driver
                    .wait_for_timer(heard, reply, timer_id, cancellation, outcome)
                    .await;
            }
            HostCommand::ConfirmTimer { timer_id, reply } => {
                driver.parking.disarm_timer(timer_id);
                let Some((seq, entry)) = run.timer_entries.remove(&timer_id) else {
                    let _ = reply.send(Err("WaitTimerError: unknown timer id".into()));
                    continue;
                };
                let result = timer::confirm(&run, &driver.replay_order, seq, entry).await;
                let _ = reply.send(result);
                let order = driver.replay_order.clone();
                driver.host_tasks.spawn(async move {
                    order.heard(seq, heard).await;
                });
            }
            HostCommand::AbandonTimer { timer_id } => {
                if let Some(token) = driver.parking.disarm_timer(timer_id) {
                    token.cancel();
                }
                if let Some((seq, _)) = run.timer_entries.remove(&timer_id) {
                    driver.replay_order.release(seq);
                }
            }
            HostCommand::ProvisionWorker {
                cancellation,
                cwd,
                isolation,
                reply,
            } => {
                driver
                    .inline(
                        heard,
                        reply,
                        placement::provision(&run, cwd, isolation, &cancellation),
                    )
                    .await;
            }
            HostCommand::ResolveWorkerDirectory { cwd, reply } => {
                driver
                    .inline(heard, reply, placement::resolve_directory(&run, cwd))
                    .await;
            }
            HostCommand::ListWorkerPlacements { reply } => {
                driver.inline(heard, reply, placement::list(&run)).await;
            }
            HostCommand::OpenHeldWorker { open, reply } => {
                let command = Box::pin(held_worker::open(&mut run, open));
                driver.inline(heard, reply, command).await;
            }
            HostCommand::CloseHeldWorker { worker_id, reply } => {
                driver
                    .inline(heard, reply, held_worker::close(&mut run, worker_id))
                    .await;
            }
            HostCommand::HeldWorkerStaleness { worker_id, reply } => {
                driver
                    .inline(heard, reply, held_worker::staleness(&run, worker_id))
                    .await;
            }
            HostCommand::BudgetSnapshot { reply } => {
                driver
                    .inline(heard, reply, budget::snapshot(&mut run))
                    .await;
            }
            HostCommand::CapturedSources { reply } => {
                driver.inline(heard, reply, sources::captured(&run)).await;
            }
            HostCommand::Starting { .. } if run.specialists_stopped() => {}
            HostCommand::Starting { request, delegated } => {
                // A direct hand-off waits for its worker's place. If the
                // function is still computing at the next watch interval,
                // it is already doing work itself. Never wait for a promise.
                if let Some(delegated) = delegated
                    && matches!(
                        tokio::time::timeout(driver.watch.period(), delegated).await,
                        Ok(Ok(true))
                    )
                {
                    continue;
                }
                board::work_started(&run.state, run.run_id, Some(request)).await;
            }
            HostCommand::Record { kind, message } => record::write(&run, kind, message).await,
        }
    }
    // On channel close (including Stop or sleep), release ordered replies
    // and drain every journal writer before terminal handover. A timer's
    // firing writes nothing and is never joined here.
    driver.replay_order.end();
    while driver.host_tasks.join_next().await.is_some() {}
}

/// How often a wait that could not park — a hold, an event wait — re-reads
/// what it waits for and tries again to park. Only reached when the park guard
/// refused; a parked run is woken by the answer or the post itself.
const REFUSED_PARK_WATCH_INTERVAL_MS: u64 = 200;

#[cfg(test)]
mod tests;
