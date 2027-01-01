//! Tool work owned by a single provider round. Driven alongside the
//! provider loop on the same task via `tokio::join!`, so nothing the round
//! awaits can ever leave a running call undriven while keeping every
//! task-local on the turn's task intact.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use crate::ProviderRoundOutcome;
use futures::{StreamExt, future::BoxFuture, stream::FuturesUnordered};
use swage_core::{OrderedCall, StreamChunk};
use swage_storage::model::ToolCallSettlement;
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
    position: i32,
    observes: bool,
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
        received: oneshot::Sender<()>,
        provider_index: Option<u64>,
        earlier: Vec<(u64, String)>,
        call: ToolCall,
        held: bool,
    },
    Named {
        index: u64,
        name: String,
    },
    Ordered {
        calls: Vec<OrderedCall>,
        held: bool,
    },
    TakeForSteps {
        reply: oneshot::Sender<Vec<ToolCall>>,
    },
    StartDirect {
        calls: Vec<ToolCall>,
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
    call_interruption: Arc<std::sync::OnceLock<String>>,
    turn_ending: CancellationToken,
    queue_closed: CancellationToken,
    reply_closed: CancellationToken,
    stop: CancellationToken,
    error_notify: Arc<Notify>,
}

impl RoundCallsHandle {
    pub async fn receive(
        &self,
        provider_index: Option<u64>,
        earlier: Vec<(u64, String)>,
        call: ToolCall,
        held: bool,
    ) {
        // Let the runner take the call before reading another buffered
        // frame. Wait for admission to be considered, never for execution.
        let (received, ready) = oneshot::channel();
        let _ = self.cmd_tx.send(CallCommand::Receive {
            received,
            provider_index,
            earlier,
            call,
            held,
        });
        let _ = ready.await;
    }

    pub fn named(&self, index: u64, name: &str) {
        let _ = self.cmd_tx.send(CallCommand::Named {
            index,
            name: name.to_owned(),
        });
    }

    /// Take the order of the calls so far from the provider.
    pub fn ordered(&self, calls: Vec<OrderedCall>, held: bool) {
        let _ = self.cmd_tx.send(CallCommand::Ordered { calls, held });
    }

    /// Close admission as soon as the provider rules out further work,
    /// without cancelling calls that already crossed the execution boundary.
    /// The provider's account counts requests, including calls that never ran.
    pub fn provider_outcome(
        &self,
        chunk: Option<&StreamChunk>,
        tool_calls: u32,
    ) -> Option<ProviderRoundOutcome> {
        let outcome = match chunk {
            Some(
                StreamChunk::Error { message }
                | StreamChunk::ProviderClientUnavailable { message }
                | StreamChunk::ProviderRedirected { message }
                | StreamChunk::ProviderCallStopped { message, .. },
            ) => Some(ProviderRoundOutcome::Failed {
                message: message.clone(),
            }),
            Some(StreamChunk::ProviderFailure(error)) => Some(ProviderRoundOutcome::Failed {
                message: error.to_string(),
            }),
            Some(StreamChunk::ProviderAnomaly { message }) => Some(ProviderRoundOutcome::Failed {
                message: format!("provider response anomaly: {message}"),
            }),
            Some(StreamChunk::ToolCallsClosed) => None,
            Some(StreamChunk::Done { .. }) | None => {
                Some(ProviderRoundOutcome::Responded { tool_calls })
            }
            _ => return None,
        };
        if chunk.is_some_and(StreamChunk::cuts_off_tool_calls) {
            self.turn_ending.cancel();
            self.reply_closed.cancel();
        } else if chunk.is_none() {
            // A bare stream end closes this queue, but the results of
            // calls already running can still lead to another round.
            self.queue_closed.cancel();
            self.reply_closed.cancel();
        }
        outcome
    }

    /// Resolves when any running call produces an interrupting error while
    /// the stream loop is still active.
    pub async fn error_occurred(&self) {
        self.error_notify.notified().await;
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
        if !matches!(initial.0, AgentError::Cancelled) {
            let _ = self.call_interruption.set(initial.0.to_string());
        }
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
        if result.is_some() {
            agent
                .show_call_ends(execution.turn_id, deferred_ends, views.sender)
                .await;
        }
        return AgentError::Cancelled;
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
    if agent
        .end_turn_with_reply(
            execution.thread_id,
            execution.turn_id,
            reply,
            ending,
            reason,
            views,
        )
        .await
        .is_some()
    {
        agent
            .show_call_ends(execution.turn_id, deferred_ends, views.sender)
            .await;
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
    /// The places among the turn's calls that this round's have taken.
    positions: BTreeSet<i32>,
    turn_ending: CancellationToken,
    queue_closed: CancellationToken,
    reply_closed: CancellationToken,
    stop: CancellationToken,
    ids: swage_core::tool::CallIds,
    /// The round's calls, each under the index that its preview has.
    slots: BTreeMap<u64, Slot>,
    /// Where the calls stand in the reply, where that is not their indexes.
    places: BTreeMap<u64, u64>,
    next_synthetic_index: u64,
    in_flight_reads: usize,
    in_flight_write: bool,
    running: FuturesUnordered<BoxFuture<'a, Finished>>,
    /// What has finished, by its place among the turn's calls.
    results: BTreeMap<i32, (ToolCall, SettledCall)>,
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
    let turn_ending = withdrawal.child_token();
    let queue_closed = turn_ending.child_token();
    let stop = cancel.child_token();
    let reply_closed = CancellationToken::new();
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let error_notify = Arc::new(Notify::new());
    let base_position = turn.as_ref().map_or(0, |t| t.position);
    let handle = RoundCallsHandle {
        cmd_tx,
        call_interruption: turn
            .as_ref()
            .map(|turn| turn.approval.call_interruption.clone())
            .unwrap_or_default(),
        turn_ending: turn_ending.clone(),
        queue_closed: queue_closed.clone(),
        reply_closed: reply_closed.clone(),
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
        positions: BTreeSet::new(),
        turn_ending,
        queue_closed,
        reply_closed,
        stop,
        ids: Default::default(),
        slots: BTreeMap::new(),
        places: BTreeMap::new(),
        next_synthetic_index: 0,
        in_flight_reads: 0,
        in_flight_write: false,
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
                received,
                provider_index,
                earlier,
                call,
                held,
            } => {
                self.receive(provider_index, earlier, call, held);
                let _ = received.send(());
            }
            CallCommand::Named { index, name } => self.named(index, &name),
            CallCommand::Ordered { calls, held } => self.ordered(calls, held),
            CallCommand::TakeForSteps { reply } => {
                let order = self.in_order();
                let mut slots = std::mem::take(&mut self.slots);
                let calls = order
                    .into_iter()
                    .filter_map(|key| match slots.remove(&key) {
                        Some(Slot::Complete { call }) => Some(call),
                        _ => None,
                    })
                    .collect();
                let _ = reply.send(calls);
            }
            CallCommand::StartDirect { calls } => {
                self.slots.clear();
                self.places.clear();
                self.next_synthetic_index = 0;
                for (index, call) in calls.into_iter().enumerate() {
                    self.slots.insert(index as u64, Slot::Complete { call });
                }
                self.start_ready();
            }
            CallCommand::FinishRound { reply } => {
                self.pending_wait = Some(PendingWait::FinishRound(reply));
                // Nothing more comes of a call the reply began and left. It
                // must not keep the whole ones after it from their turn.
                self.slots
                    .retain(|_, slot| !matches!(slot, Slot::Preparing { .. }));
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
            self.expect(earlier_index, name);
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

    /// What was still to come and is not among `calls` was no call of its own.
    fn ordered(&mut self, calls: Vec<OrderedCall>, held: bool) {
        if self.turn.is_none() {
            return;
        }
        self.places = calls.iter().map(|call| (call.index, call.place)).collect();
        let places = &self.places;
        self.slots.retain(|key, slot| {
            !matches!(slot, Slot::Preparing { .. }) || places.contains_key(key)
        });
        for call in calls {
            self.expect(call.index, call.name);
        }
        if !held {
            self.start_ready();
        }
    }

    /// Keep the turn of a call that is still to come.
    fn expect(&mut self, index: u64, name: String) {
        self.next_synthetic_index = self.next_synthetic_index.max(index.saturating_add(1));
        match self.slots.get_mut(&index) {
            Some(Slot::Preparing { name: known }) if known.is_empty() => *known = name,
            Some(_) => {}
            None => {
                self.slots.insert(index, Slot::Preparing { name });
            }
        }
    }

    fn place_of(&self, key: u64) -> u64 {
        self.places.get(&key).copied().unwrap_or(key)
    }

    /// The calls in the order that the reply has them.
    fn in_order(&self) -> Vec<u64> {
        let mut keys: Vec<u64> = self.slots.keys().copied().collect();
        keys.sort_by_key(|&key| self.place_of(key));
        keys
    }

    fn start_ready(&mut self) {
        if self.queue_closed.is_cancelled() || self.stop.is_cancelled() || self.in_flight_write {
            return;
        }
        let mut gap = false;
        let mut to_start = Vec::new();
        for key in self.in_order() {
            let Some(slot) = self.slots.get_mut(&key) else {
                continue;
            };
            match slot {
                Slot::Running | Slot::Done => continue,
                Slot::Preparing { name } => {
                    if !self
                        .agent
                        .tool_dispatcher
                        .as_ref()
                        .is_some_and(|dispatcher| dispatcher.always_observes(name))
                    {
                        break;
                    }
                    gap = true;
                }
                Slot::Complete { call } => {
                    let observes = self
                        .agent
                        .tool_dispatcher
                        .as_ref()
                        .is_some_and(|dispatcher| dispatcher.only_observes(call));
                    if observes {
                        to_start.push((key, call.clone(), true));
                        *slot = Slot::Running;
                    } else {
                        if gap || self.in_flight_reads > 0 || !to_start.is_empty() {
                            break;
                        }
                        to_start.push((key, call.clone(), false));
                        *slot = Slot::Running;
                        break;
                    }
                }
            }
        }
        for (key, call, observes) in to_start {
            if observes {
                self.in_flight_reads += 1;
            } else {
                self.in_flight_write = true;
            }
            self.spawn_call(key, call, observes);
        }
    }

    fn spawn_call(&mut self, key: u64, call: ToolCall, observes: bool) {
        let position = self.take_position(key);
        let Some(turn) = self.turn.as_deref_mut() else {
            return;
        };
        let mut scope = turn.approval.for_call_under(&self.queue_closed);
        scope.reply_closed = self.reply_closed.clone();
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
                position,
                observes,
                call,
                result,
                ending: ending.settlements,
                deferred_ends: ending.events,
            }
        }));
    }

    /// Count how the call at `position` ended towards the limit on a call that
    /// keeps failing. A call still running holds back no other's count: each
    /// takes its place among the turn's calls whenever it finishes.
    fn count(&mut self, position: i32) -> Result<(), AgentError> {
        // The limit prevents another attempt. Once the turn is ending,
        // keep running calls' results without replacing its cause.
        if self.turn_ending.is_cancelled() || self.stop.is_cancelled() {
            return Ok(());
        }
        let Some(turn) = self.turn.as_deref_mut() else {
            return Ok(());
        };
        let Some((call, result)) = self.results.get_mut(&position) else {
            return Ok(());
        };
        let Some(outcome) = result.outcome.take() else {
            return Ok(());
        };
        turn.failures
            .note(position, call, outcome, &result.content, &self.agent.config)
    }

    /// Give the call at `key` its place among the turn's calls as it starts.
    /// One that started before the reply told of a call ahead of it can have
    /// that place already. Then this takes the next, as it ran after it.
    fn take_position(&mut self, key: u64) -> i32 {
        let place = i32::try_from(self.place_of(key)).unwrap_or(i32::MAX);
        let mut position = self.base_position.saturating_add(place);
        while !self.positions.insert(position) && position < i32::MAX {
            position += 1;
        }
        position
    }

    fn handle_finished(&mut self, done: Finished) {
        if done.observes {
            self.in_flight_reads = self.in_flight_reads.saturating_sub(1);
        } else {
            self.in_flight_write = false;
        }
        if let Some(slot) = self.slots.get_mut(&done.key) {
            *slot = Slot::Done;
        }
        let result = done.result.and_then(|settled| {
            self.results.insert(done.position, (done.call, settled));
            self.count(done.position)
        });
        match result {
            Ok(()) => self.start_ready(),
            Err(error) => {
                if !matches!(error, AgentError::Cancelled)
                    && let Some(turn) = &self.turn
                {
                    let _ = turn.approval.call_interruption.set(error.to_string());
                }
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
                    turn.position = self
                        .positions
                        .last()
                        .map_or(self.base_position, |last| last.saturating_add(1));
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
