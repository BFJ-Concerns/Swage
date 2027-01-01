//! Tool work owned by a single provider round. Driven alongside the
//! provider loop on the same task via `tokio::join!`, so nothing the round
//! awaits can ever leave a running call undriven while keeping every
//! task-local on the turn's task intact.

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use futures::{StreamExt, future::BoxFuture, stream::FuturesUnordered};
use swage_storage::model::ToolCallSettlement;
use swage_tool::session_policy::CallConcurrency;
use tokio::sync::{Notify, mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use super::tool_call::{CallEnding, IdenticalFailures, SettledCall};
use super::{
    Agent, AgentError, AgentEvent, ChatMessage, ReplyEvents, ToolCall, TurnApprovalScope,
    TurnExecutionContext,
};

pub(super) struct TurnCalls {
    pub approval: TurnApprovalScope,
    pub failures: IdenticalFailures,
    pub position: i32,
}

pub(super) type CallFailure = (AgentError, Vec<ToolCallSettlement>, Vec<AgentEvent>);
type RoundFinish = Result<(Vec<ToolCall>, Vec<SettledCall>), CallFailure>;

struct Finished {
    key: u64,
    concurrency: CallConcurrency,
    call: ToolCall,
    result: Result<SettledCall, AgentError>,
    ending: Vec<ToolCallSettlement>,
    deferred_ends: Vec<AgentEvent>,
}

enum Slot {
    Preparing { name: String },
    Complete { call: ToolCall },
    Running,
    Done,
}

enum CallCommand {
    Receive {
        provider_index: Option<u64>,
        earlier: Vec<(u64, String)>,
        call: ToolCall,
        held: bool,
    },
    Named {
        index: u64,
        name: String,
    },
    CloseQueue,
    TakeForSteps {
        reply: oneshot::Sender<Vec<ToolCall>>,
    },
    StartDirect {
        calls: Vec<ToolCall>,
    },
    WaitStarted {
        reply: oneshot::Sender<Result<usize, CallFailure>>,
    },
    FinishRound {
        reply: oneshot::Sender<RoundFinish>,
    },
    Interrupt {
        initial: CallFailure,
        reply: oneshot::Sender<CallFailure>,
    },
}

enum PendingWait {
    Started(oneshot::Sender<Result<usize, CallFailure>>),
    FinishRound(oneshot::Sender<RoundFinish>),
    Interrupt {
        initial: CallFailure,
        reply: oneshot::Sender<CallFailure>,
    },
}

/// Handle used by `consume_provider_stream` to submit calls and coordinate
/// round settlement with [`RoundCallsRunner`].
pub(super) struct RoundCallsHandle {
    cmd_tx: mpsc::UnboundedSender<CallCommand>,
    queue_closed: CancellationToken,
    stop: CancellationToken,
    error_notify: Arc<Notify>,
}

impl RoundCallsHandle {
    pub fn receive(
        &self,
        provider_index: Option<u64>,
        earlier: Vec<(u64, String)>,
        call: ToolCall,
        held: bool,
    ) {
        let _ = self.cmd_tx.send(CallCommand::Receive {
            provider_index,
            earlier,
            call,
            held,
        });
    }

    pub fn named(&self, index: u64, name: &str) {
        let _ = self.cmd_tx.send(CallCommand::Named {
            index,
            name: name.to_owned(),
        });
    }

    /// Synchronously prevent any further queued calls or questions from
    /// starting (e.g. as soon as Stop is accepted).
    pub fn close_queue(&self) {
        self.queue_closed.cancel();
        let _ = self.cmd_tx.send(CallCommand::CloseQueue);
    }

    /// Close the queue in FIFO order after any earlier received calls have
    /// been admitted (e.g. on an output limit or content filter cut-off).
    pub fn close_queue_after_pending(&self) {
        let _ = self.cmd_tx.send(CallCommand::CloseQueue);
    }

    /// Resolves when any running call produces an interrupting error while
    /// the stream loop is still active.
    pub async fn error_occurred(&self) {
        self.error_notify.notified().await;
    }

    /// Close the queue after all previously sent calls are processed and
    /// wait for already-started calls to finish. Returns how many calls
    /// actually executed, or an interrupting failure from one of them.
    pub async fn wait_started(&self) -> Result<usize, CallFailure> {
        let (reply, rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(CallCommand::WaitStarted { reply })
            .is_err()
        {
            return Ok(0);
        }
        rx.await.unwrap_or(Ok(0))
    }

    /// Drain held calls in provider order for `steps_after`.
    pub async fn take_for_steps(&self) -> Vec<ToolCall> {
        let (reply, rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(CallCommand::TakeForSteps { reply })
            .is_err()
        {
            return Vec::new();
        }
        rx.await.unwrap_or_default()
    }

    /// Start calls settled by `steps_after`.
    pub fn start_direct(&self, calls: Vec<ToolCall>) {
        let _ = self.cmd_tx.send(CallCommand::StartDirect { calls });
    }

    /// Finish the round: wait for all started and queued complete calls
    /// (excluding unstarted calls behind unfinished gaps), and return
    /// executed calls and their results in provider order.
    pub async fn finish_round(&self) -> Result<(Vec<ToolCall>, Vec<SettledCall>), CallFailure> {
        let (reply, rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(CallCommand::FinishRound { reply })
            .is_err()
        {
            return Ok((Vec::new(), Vec::new()));
        }
        rx.await.unwrap_or(Ok((Vec::new(), Vec::new())))
    }

    /// Stop every running sibling call, collect all settlements and
    /// deferred `ToolEnd` events, and settle the turn's ending.
    pub async fn interrupt(
        &self,
        agent: &Agent,
        execution: &TurnExecutionContext,
        initial: CallFailure,
        partial: &str,
        views: &mut ReplyEvents<'_>,
    ) -> AgentError {
        self.queue_closed.cancel();
        self.stop.cancel();
        let (reply, rx) = oneshot::channel();
        let (error, ending, deferred_ends) = if self
            .cmd_tx
            .send(CallCommand::Interrupt { initial, reply })
            .is_ok()
        {
            rx.await
                .unwrap_or_else(|_| (AgentError::Cancelled, Vec::new(), Vec::new()))
        } else {
            (AgentError::Cancelled, Vec::new(), Vec::new())
        };
        settle_interrupted(
            agent,
            execution,
            error,
            ending,
            deferred_ends,
            partial,
            views,
        )
        .await
    }
}

/// Settle an interrupted or stopped turn with all collected call settlements,
/// emitting deferred `ToolEnd` events only after the ending commit succeeds.
async fn settle_interrupted(
    agent: &Agent,
    execution: &TurnExecutionContext,
    error: AgentError,
    ending: Vec<ToolCallSettlement>,
    deferred_ends: Vec<AgentEvent>,
    partial: &str,
    views: &mut ReplyEvents<'_>,
) -> AgentError {
    if matches!(error, AgentError::Cancelled) {
        let result = agent
            .settle_stopped_turn_with_calls(
                execution.thread_id,
                execution.turn_id,
                partial,
                ending,
                views,
            )
            .await;
        for event in deferred_ends {
            let _ = views.sender.send(event);
        }
        return result;
    }
    let reply = agent.terminal_reply(execution, partial).await;
    let mut event = None;
    let reason = if matches!(
        error,
        AgentError::ApprovalTimedOut | AgentError::ToolQuestionTimedOut { .. }
    ) {
        swage_storage::model::TurnEnding::Interrupted(error.to_string())
    } else {
        let failure = AgentEvent::Error {
            message: error.to_string(),
            provider_failure: false,
        };
        let reason = crate::failure_explanation::failed_ending(
            agent.failure_explanation.as_deref(),
            &error.to_string(),
            &failure,
        );
        event = Some(failure);
        reason
    };
    agent
        .end_turn_with_reply(
            execution.thread_id,
            execution.turn_id,
            reply,
            ending,
            reason,
            views,
        )
        .await;
    for end_event in deferred_ends {
        let _ = views.sender.send(end_event);
    }
    if let Some(event) = event {
        let _ = views.sender.send(event);
    }
    error
}

pub(super) struct RoundCallsRunner<'a> {
    agent: &'a Agent,
    execution: &'a TurnExecutionContext,
    messages: &'a [ChatMessage],
    events: &'a mpsc::UnboundedSender<AgentEvent>,
    round: usize,
    turn: Option<&'a mut TurnCalls>,
    base_position: i32,
    max_position: i32,
    queue_closed: CancellationToken,
    stop: CancellationToken,
    ids: swage_core::tool::CallIds,
    slots: BTreeMap<u64, Slot>,
    next_synthetic_index: u64,
    in_flight_concurrent: usize,
    in_flight_scoped: HashSet<String>,
    in_flight_serial: bool,
    running: FuturesUnordered<BoxFuture<'a, Finished>>,
    results: BTreeMap<u64, (ToolCall, SettledCall)>,
    first_error: Option<CallFailure>,
    pending_wait: Option<PendingWait>,
    cmd_rx: mpsc::UnboundedReceiver<CallCommand>,
    error_notify: Arc<Notify>,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn open<'a>(
    agent: &'a Agent,
    execution: &'a TurnExecutionContext,
    messages: &'a [ChatMessage],
    events: &'a mpsc::UnboundedSender<AgentEvent>,
    round: usize,
    turn: Option<&'a mut TurnCalls>,
    cancel: &CancellationToken,
    withdrawal: &CancellationToken,
) -> (RoundCallsHandle, RoundCallsRunner<'a>) {
    let queue_closed = withdrawal.child_token();
    let stop = cancel.child_token();
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let error_notify = Arc::new(Notify::new());
    let base_position = turn.as_ref().map_or(0, |t| t.position);
    let handle = RoundCallsHandle {
        cmd_tx,
        queue_closed: queue_closed.clone(),
        stop: stop.clone(),
        error_notify: Arc::clone(&error_notify),
    };
    let runner = RoundCallsRunner {
        agent,
        execution,
        messages,
        events,
        round,
        turn,
        base_position,
        max_position: base_position,
        queue_closed,
        stop,
        ids: Default::default(),
        slots: BTreeMap::new(),
        next_synthetic_index: 0,
        in_flight_concurrent: 0,
        in_flight_scoped: HashSet::new(),
        in_flight_serial: false,
        running: FuturesUnordered::new(),
        results: BTreeMap::new(),
        first_error: None,
        pending_wait: None,
        cmd_rx,
        error_notify,
    };
    (handle, runner)
}

impl RoundCallsRunner<'_> {
    pub async fn run(mut self) {
        loop {
            tokio::select! {
                biased;
                cmd = self.cmd_rx.recv() => {
                    match cmd {
                        Some(cmd) => self.handle_command(cmd),
                        None => {
                            if !self.running.is_empty() {
                                self.queue_closed.cancel();
                                self.stop.cancel();
                                while let Some(done) = self.running.next().await {
                                    self.handle_finished(done);
                                }
                            }
                            break;
                        }
                    }
                }
                Some(done) = self.running.next(), if !self.running.is_empty() => {
                    self.handle_finished(done);
                }
            }
        }
    }

    fn handle_command(&mut self, cmd: CallCommand) {
        match cmd {
            CallCommand::Receive {
                provider_index,
                earlier,
                call,
                held,
            } => self.receive(provider_index, earlier, call, held),
            CallCommand::Named { index, name } => self.named(index, &name),
            CallCommand::CloseQueue => {
                self.queue_closed.cancel();
            }
            CallCommand::TakeForSteps { reply } => {
                let calls = std::mem::take(&mut self.slots)
                    .into_values()
                    .filter_map(|slot| match slot {
                        Slot::Complete { call } => Some(call),
                        _ => None,
                    })
                    .collect();
                let _ = reply.send(calls);
            }
            CallCommand::StartDirect { calls } => {
                self.slots.clear();
                self.next_synthetic_index = 0;
                for (index, call) in calls.into_iter().enumerate() {
                    self.slots.insert(index as u64, Slot::Complete { call });
                }
                self.start_ready();
            }
            CallCommand::WaitStarted { reply } => {
                self.queue_closed.cancel();
                self.pending_wait = Some(PendingWait::Started(reply));
                self.try_resolve_wait();
            }
            CallCommand::FinishRound { reply } => {
                self.pending_wait = Some(PendingWait::FinishRound(reply));
                self.start_ready();
                self.try_resolve_wait();
            }
            CallCommand::Interrupt { initial, reply } => {
                self.queue_closed.cancel();
                self.stop.cancel();
                self.pending_wait = Some(PendingWait::Interrupt { initial, reply });
                self.try_resolve_wait();
            }
        }
    }

    fn receive(
        &mut self,
        provider_index: Option<u64>,
        earlier: Vec<(u64, String)>,
        call: ToolCall,
        held: bool,
    ) {
        if self.turn.is_none() {
            return;
        }
        let mut call = self.agent.resolve_call(&call).unwrap_or(call);
        self.ids.claim(&mut call.call_id);
        for (earlier_index, name) in earlier {
            self.next_synthetic_index = self
                .next_synthetic_index
                .max(earlier_index.saturating_add(1));
            match self.slots.get_mut(&earlier_index) {
                Some(Slot::Preparing { name: prev }) if prev.is_empty() && !name.is_empty() => {
                    *prev = name;
                }
                Some(_) => {}
                None => {
                    self.slots.insert(earlier_index, Slot::Preparing { name });
                }
            }
        }
        let key = match provider_index {
            Some(index) => {
                self.next_synthetic_index = self.next_synthetic_index.max(index.saturating_add(1));
                index
            }
            None => self
                .slots
                .iter()
                .find_map(|(&k, slot)| matches!(slot, Slot::Preparing { .. }).then_some(k))
                .unwrap_or_else(|| {
                    let k = self.next_synthetic_index;
                    self.next_synthetic_index = self.next_synthetic_index.saturating_add(1);
                    k
                }),
        };
        // A preview belongs to its slot even if another call has the
        // same name and provider id. Connect it to the id execution uses.
        if !held && let Ok(preview_index) = u32::try_from(key) {
            let _ = self.events.send(AgentEvent::ToolPrepared {
                index: preview_index,
                call_id: call.call_id.clone(),
            });
        }
        // Never overwrite an already-received complete/running/done slot.
        match self.slots.get_mut(&key) {
            Some(slot @ Slot::Preparing { .. }) => *slot = Slot::Complete { call },
            Some(_) => {}
            None => {
                self.slots.insert(key, Slot::Complete { call });
            }
        }
        if !held {
            self.start_ready();
        }
    }

    /// A provider can send the name after the first argument bytes.
    /// Only revisit calls that were already complete and waiting.
    fn named(&mut self, index: u64, name: &str) {
        if let Some(Slot::Preparing { name: previous }) = self.slots.get_mut(&index)
            && previous != name
        {
            name.clone_into(previous);
            self.start_ready();
        }
    }

    fn start_ready(&mut self) {
        if self.queue_closed.is_cancelled() || self.stop.is_cancelled() || self.in_flight_serial {
            return;
        }
        let mut gap = false;
        let mut skipped = false;
        let mut blocked_scopes: HashSet<String> = HashSet::new();
        let mut to_start = Vec::new();
        for (&key, slot) in &mut self.slots {
            match slot {
                Slot::Running | Slot::Done => continue,
                Slot::Preparing { name } => {
                    if !self
                        .agent
                        .tool_dispatcher
                        .as_ref()
                        .is_some_and(|dispatcher| dispatcher.always_concurrent(name))
                    {
                        break;
                    }
                    gap = true;
                }
                Slot::Complete { call } => {
                    let concurrency = self
                        .agent
                        .tool_dispatcher
                        .as_ref()
                        .map_or(CallConcurrency::Serial, |dispatcher| {
                            dispatcher.call_concurrency(call)
                        });
                    match concurrency {
                        CallConcurrency::Concurrent => {
                            to_start.push((key, call.clone(), CallConcurrency::Concurrent));
                            *slot = Slot::Running;
                        }
                        CallConcurrency::Scoped(scope) => {
                            if self.in_flight_scoped.contains(scope.as_ref())
                                || blocked_scopes.contains(scope.as_ref())
                            {
                                blocked_scopes.insert(scope.into_owned());
                                skipped = true;
                                continue;
                            }
                            blocked_scopes.insert(scope.as_ref().to_owned());
                            to_start.push((key, call.clone(), CallConcurrency::Scoped(scope)));
                            *slot = Slot::Running;
                        }
                        CallConcurrency::Serial => {
                            if gap
                                || skipped
                                || self.in_flight_concurrent > 0
                                || !self.in_flight_scoped.is_empty()
                                || !to_start.is_empty()
                            {
                                break;
                            }
                            to_start.push((key, call.clone(), CallConcurrency::Serial));
                            *slot = Slot::Running;
                            break;
                        }
                    }
                }
            }
        }
        for (key, call, concurrency) in to_start {
            match &concurrency {
                CallConcurrency::Concurrent => self.in_flight_concurrent += 1,
                CallConcurrency::Scoped(scope) => {
                    self.in_flight_scoped.insert(scope.as_ref().to_owned());
                }
                CallConcurrency::Serial => self.in_flight_serial = true,
            }
            self.spawn_call(key, call, concurrency);
        }
    }

    fn spawn_call(&mut self, key: u64, call: ToolCall, concurrency: CallConcurrency) {
        let Some(turn) = self.turn.as_deref_mut() else {
            return;
        };
        let position = self
            .base_position
            .saturating_add(i32::try_from(key).unwrap_or(i32::MAX));
        self.max_position = self.max_position.max(position.saturating_add(1));
        let mut scope = turn.approval.for_call_under(&self.queue_closed);
        let stop = self.stop.clone();
        let (agent, execution, messages, events, round) = (
            self.agent,
            self.execution,
            self.messages,
            self.events,
            self.round,
        );
        self.running.push(Box::pin(async move {
            let mut ending = CallEnding::default();
            let result = agent
                .run_tool_call(
                    &call,
                    round,
                    position,
                    execution,
                    messages,
                    events,
                    &stop,
                    &mut scope,
                    &mut ending,
                )
                .await;
            Finished {
                key,
                concurrency,
                call,
                result,
                ending: ending.settlements,
                deferred_ends: ending.events,
            }
        }));
    }

    fn handle_finished(&mut self, done: Finished) {
        match &done.concurrency {
            CallConcurrency::Concurrent => {
                self.in_flight_concurrent = self.in_flight_concurrent.saturating_sub(1);
            }
            CallConcurrency::Scoped(scope) => {
                self.in_flight_scoped.remove(scope.as_ref());
            }
            CallConcurrency::Serial => {
                self.in_flight_serial = false;
            }
        }
        if let Some(slot) = self.slots.get_mut(&done.key) {
            *slot = Slot::Done;
        }
        let result = done.result.and_then(|result| {
            if let Some(turn) = self.turn.as_deref_mut() {
                turn.failures
                    .note(&done.call, &result, &self.agent.config)?;
            }
            Ok(result)
        });
        match result {
            Ok(settled) => {
                self.results.insert(done.key, (done.call, settled));
                self.start_ready();
            }
            Err(error) => {
                self.queue_closed.cancel();
                self.stop.cancel();
                if let Some((prev_err, prev_ending, prev_ends)) = &mut self.first_error {
                    if matches!(prev_err, AgentError::Cancelled)
                        && !matches!(error, AgentError::Cancelled)
                    {
                        *prev_err = error;
                    }
                    prev_ending.extend(done.ending);
                    prev_ends.extend(done.deferred_ends);
                } else {
                    self.first_error = Some((error, done.ending, done.deferred_ends));
                    self.error_notify.notify_one();
                }
            }
        }
        self.try_resolve_wait();
    }

    fn try_resolve_wait(&mut self) {
        match self.pending_wait.take() {
            None => {}
            Some(PendingWait::Started(reply)) => {
                if !self.running.is_empty() {
                    self.pending_wait = Some(PendingWait::Started(reply));
                    return;
                }
                if let Some(failure) = self.first_error.take() {
                    if let Err(Err(failure)) = reply.send(Err(failure)) {
                        self.first_error = Some(failure);
                    }
                } else {
                    let _ = reply.send(Ok(self.results.len()));
                }
            }
            Some(PendingWait::FinishRound(reply)) => {
                if let Some(failure) = self.first_error.take() {
                    if let Err(Err(failure)) = reply.send(Err(failure)) {
                        self.first_error = Some(failure);
                    }
                    return;
                }
                if !self.running.is_empty() {
                    self.pending_wait = Some(PendingWait::FinishRound(reply));
                    return;
                }
                if let Some(turn) = self.turn.as_deref_mut() {
                    turn.position = self.max_position;
                }
                let results = std::mem::take(&mut self.results);
                let mut calls = Vec::with_capacity(results.len());
                let mut settled = Vec::with_capacity(results.len());
                for (_, (call, result)) in results {
                    calls.push(call);
                    settled.push(result);
                }
                let _ = reply.send(Ok((calls, settled)));
            }
            Some(PendingWait::Interrupt { mut initial, reply }) => {
                if !self.running.is_empty() {
                    self.pending_wait = Some(PendingWait::Interrupt { initial, reply });
                    return;
                }
                if let Some((err, ending, deferred)) = self.first_error.take() {
                    if matches!(initial.0, AgentError::Cancelled)
                        && !matches!(err, AgentError::Cancelled)
                    {
                        initial.0 = err;
                    }
                    initial.1.extend(ending);
                    initial.2.extend(deferred);
                }
                let _ = reply.send(initial);
            }
        }
    }
}
