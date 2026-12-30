//! Tool work owned by a single provider round. Poll it alongside the
//! provider, so no call outlives the turn that must account for it.

use futures::{StreamExt, future::BoxFuture, stream::FuturesUnordered};
use swage_storage::model::ToolCallSettlement;
use tokio::sync::{RwLock, mpsc};
use tokio_util::sync::CancellationToken;

use super::tool_call::{IdenticalFailures, SettledCall};
use super::{
    Agent, AgentError, AgentEvent, ChatMessage, ReplyEvents, ToolCall, TurnApprovalScope,
    TurnExecutionContext,
};

pub(super) struct TurnCalls {
    pub approval: TurnApprovalScope,
    pub failures: IdenticalFailures,
    pub position: i32,
}

struct Finished {
    index: usize,
    call: ToolCall,
    result: Result<SettledCall, AgentError>,
    ending: Vec<ToolCallSettlement>,
}

enum Slot {
    Preparing { provider_index: u64, name: String },
    Complete { call: ToolCall, started: bool },
}

pub(super) struct RoundCalls<'a> {
    agent: &'a Agent,
    execution: &'a TurnExecutionContext,
    messages: &'a [ChatMessage],
    events: &'a mpsc::UnboundedSender<AgentEvent>,
    round: usize,
    turn: Option<&'a mut TurnCalls>,
    stop: CancellationToken,
    order: std::sync::Arc<RwLock<()>>,
    ids: swage_core::tool::CallIds,
    slots: Vec<Slot>,
    running: FuturesUnordered<BoxFuture<'a, Finished>>,
    results: Vec<(usize, SettledCall)>,
}

impl<'a> RoundCalls<'a> {
    pub fn new(
        agent: &'a Agent,
        execution: &'a TurnExecutionContext,
        messages: &'a [ChatMessage],
        events: &'a mpsc::UnboundedSender<AgentEvent>,
        round: usize,
        turn: Option<&'a mut TurnCalls>,
        cancel: &CancellationToken,
    ) -> Self {
        Self {
            agent,
            execution,
            messages,
            events,
            round,
            turn,
            stop: cancel.child_token(),
            order: Default::default(),
            ids: Default::default(),
            slots: Vec::new(),
            running: FuturesUnordered::new(),
            results: Vec::new(),
        }
    }

    /// The source order belongs to the reply, even if another call
    /// finishes writing first. A reply step sees that order too.
    pub fn receive(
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
        let index = if earlier.is_empty() {
            self.slots
                .iter()
                .position(|slot| matches!(slot, Slot::Preparing { .. }))
                .unwrap_or(self.slots.len())
        } else {
            earlier.len()
        };
        // A preview belongs to its slot even if another call has the
        // same name and provider id. Connect it to the id execution uses.
        if !held && let Ok(index) = u32::try_from(provider_index.unwrap_or(index as u64)) {
            let _ = self.events.send(AgentEvent::ToolPrepared {
                index,
                call_id: call.call_id.clone(),
            });
        }
        for (position, (provider_index, name)) in earlier.into_iter().enumerate() {
            self.place(
                position,
                Slot::Preparing {
                    provider_index,
                    name,
                },
            );
        }
        self.place(
            index,
            Slot::Complete {
                call,
                started: false,
            },
        );
        if !held {
            self.start_ready();
        }
    }

    /// Later calls can fill in more names but cannot replace a call
    /// that has already been received.
    fn place(&mut self, position: usize, slot: Slot) {
        match self.slots.get_mut(position) {
            Some(place @ Slot::Preparing { .. }) => *place = slot,
            Some(Slot::Complete { .. }) => {}
            None => self.slots.push(slot),
        }
    }

    /// A provider can send the name after the first argument bytes.
    /// Only revisit calls that were already complete and waiting.
    pub fn named(&mut self, index: u64, name: &str) {
        for slot in &mut self.slots {
            if let Slot::Preparing {
                provider_index,
                name: previous,
            } = slot
                && *provider_index == index
                && previous != name
            {
                name.clone_into(previous);
                self.start_ready();
                break;
            }
        }
    }

    fn start_ready(&mut self) {
        // A completed observation may pass an unfinished observation.
        // Nothing passes an unknown effect, nor can a change pass a gap.
        let mut gap = false;
        for index in 0..self.slots.len() {
            match &mut self.slots[index] {
                Slot::Complete { started: true, .. } => continue,
                Slot::Preparing { name, .. } => {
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
                Slot::Complete { call, started } => {
                    if gap
                        && !self
                            .agent
                            .tool_dispatcher
                            .as_ref()
                            .is_some_and(|dispatcher| dispatcher.only_observes(call))
                    {
                        break;
                    }
                    *started = true;
                    let call = call.clone();
                    self.start(index, call);
                }
            }
        }
    }

    pub fn take_calls(&mut self, held: bool) -> Vec<ToolCall> {
        self.slots
            .drain(..)
            .filter_map(|slot| match slot {
                Slot::Complete { call, started } if held || started => Some(call),
                _ => None,
            })
            .collect()
    }

    pub fn start(&mut self, index: usize, call: ToolCall) {
        let Some(turn) = self.turn.as_deref_mut() else {
            return;
        };
        let position = turn.position + index as i32;
        let mut scope = turn.approval.for_call();
        let stop = self.stop.clone();
        let order = self.order.clone();
        let (agent, execution, messages, events, round) = (
            self.agent,
            self.execution,
            self.messages,
            self.events,
            self.round,
        );
        self.running.push(Box::pin(async move {
            let _slot = agent.call_slot(&order, &call).await;
            let mut ending = Vec::new();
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
                index,
                call,
                result,
                ending,
            }
        }));
    }

    /// Resolves only on an error, or once every submitted call has
    /// finished. Safe to pause whenever the next provider chunk arrives.
    pub async fn finish(&mut self) -> Result<(), (AgentError, Vec<ToolCallSettlement>)> {
        while let Some(done) = self.running.next().await {
            let result = done.result.and_then(|result| {
                if let Some(turn) = self.turn.as_deref_mut() {
                    turn.failures
                        .note(&done.call, &result, &self.agent.config)?;
                }
                Ok(result)
            });
            match result {
                Ok(result) => self.results.push((done.index, result)),
                Err(error) => return Err((error, done.ending)),
            }
        }
        Ok(())
    }

    pub fn busy(&self) -> bool {
        !self.running.is_empty()
    }

    pub fn ordered(mut self) -> Vec<SettledCall> {
        if let Some(turn) = self.turn {
            turn.position += self.results.len() as i32;
        }
        self.results.sort_unstable_by_key(|(index, _)| *index);
        self.results.into_iter().map(|(_, result)| result).collect()
    }

    /// Give all siblings the same Stop and collect their accounts before
    /// the turn's one ending write. Keep the original cause of the stop.
    pub async fn interrupt(
        &mut self,
        (error, mut ending): (AgentError, Vec<ToolCallSettlement>),
        partial: &str,
        views: &mut ReplyEvents<'_>,
    ) -> AgentError {
        self.stop.cancel();
        while let Some(done) = self.running.next().await {
            ending.extend(done.ending);
        }
        let execution = self.execution;
        if matches!(error, AgentError::Cancelled) {
            return self
                .agent
                .settle_stopped_turn_with_calls(
                    execution.thread_id,
                    execution.turn_id,
                    partial,
                    ending,
                    views,
                )
                .await;
        }
        let reply = self.agent.terminal_reply(execution, partial).await;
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
                self.agent.failure_explanation.as_deref(),
                &error.to_string(),
                &failure,
            );
            event = Some(failure);
            reason
        };
        self.agent
            .end_turn_with_reply(
                execution.thread_id,
                execution.turn_id,
                reply,
                ending,
                reason,
                views,
            )
            .await;
        if let Some(event) = event {
            let _ = views.sender.send(event);
        }
        error
    }
}
