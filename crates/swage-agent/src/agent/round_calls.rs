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

pub(super) struct RoundCalls<'a> {
    agent: &'a Agent,
    execution: &'a TurnExecutionContext,
    messages: &'a [ChatMessage],
    events: &'a mpsc::UnboundedSender<AgentEvent>,
    round: usize,
    turn: Option<&'a mut TurnCalls>,
    stop: CancellationToken,
    order: std::sync::Arc<RwLock<()>>,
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
            running: FuturesUnordered::new(),
            results: Vec::new(),
        }
    }

    pub fn start(&mut self, call: ToolCall) {
        let Some(turn) = self.turn.as_deref_mut() else {
            return;
        };
        let position = turn.position;
        turn.position += 1;
        let index = self.running.len() + self.results.len();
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
