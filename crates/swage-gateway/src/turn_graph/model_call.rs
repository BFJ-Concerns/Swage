//! The model-call site's added steps. Each step before the model call
//! receives a round's messages as a [`ModelRequest`](swage_agent::ModelRequest)
//! and returns the messages the round sends; each step after it receives
//! the round's reply as a [`ModelReply`] and returns the reply the turn goes
//! on with. The runtime decides when a round is visited and what a step may
//! return there (`swage_agent::model_call`); this adapter runs the captured
//! revision's steps on each side in order through the shared step runner,
//! checks each return with [`accept_request`] or [`accept_reply`], and
//! records each visit with what the step was given beside what it returned.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::json;
use swage_agent::model_call::{
    ModelCallSteps, ModelReply, ReplyCalls, accept_reply, accept_request_value, model_request,
};
use swage_core::ChatMessage;
use swage_protocol::client::turn_graph::{StepPosition, TurnSlot};
use swage_storage::NewAuditEvent;
use uuid::Uuid;

use super::ActiveGraph;
use super::execution::StepInvocation;
use super::steps::{StepRunner, StepTurn};
use crate::state::AppState;

pub(crate) struct ModelCallSite {
    graph: Arc<ActiveGraph>,
    runner: StepRunner,
    serves_after: bool,
}

/// Record that a round's request leaves out the reasoning steps supplied,
/// where the turn's model does not accept supplied reasoning: which
/// messages carried it, and why the model does not take it. The adapter
/// leaves it out of what it sends; the messages keep it, so a later step
/// receives what it returned.
async fn record_unaccepted_reasoning(runner: &StepRunner, round: usize, messages: &[ChatMessage]) {
    let positions: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter(|(_, message)| message.supplied_reasoning().is_some())
        .map(|(position, _)| position)
        .collect();
    if positions.is_empty() {
        return;
    }
    let Some(model) = runner.serving.session_model.as_ref() else {
        return;
    };
    if model.accepts_supplied_reasoning.answer {
        return;
    }
    let turn_id = runner.serving.turn_id;
    if let Err(error) = runner
        .state
        .storage
        .create_audit_event(NewAuditEvent {
            id: Uuid::new_v4().to_string(),
            session_id: Some(runner.session_id),
            entity_kind: "turn".into(),
            entity_id: turn_id.to_string(),
            event_kind: "supplied_reasoning_left_out".into(),
            summary: format!(
                "Reasoning supplied for the model was left out: {} does not accept it",
                model.model
            ),
            metadata: json!({
                "turn_id": turn_id,
                "round": round,
                "model": model.model,
                "messages": positions,
                "why": model.accepts_supplied_reasoning.why,
            }),
        })
        .await
    {
        tracing::warn!(%error, "could not record the reasoning left out of a model request");
    }
}

impl ModelCallSite {
    /// The steps around `turn`'s model calls, or `None` when its revision
    /// adds none on either side.
    pub(crate) fn for_turn(
        state: &AppState,
        graph: &Arc<ActiveGraph>,
        turn: &StepTurn<'_>,
    ) -> Option<Arc<dyn ModelCallSteps>> {
        let serves = |position| {
            graph
                .graph
                .steps_at(TurnSlot::ModelCall, position)
                .next()
                .is_some()
        };
        let serves_after = serves(StepPosition::After);
        if !serves_after && !serves(StepPosition::Before) {
            return None;
        }
        Some(Arc::new(Self {
            graph: Arc::clone(graph),
            runner: StepRunner::for_turn(state, TurnSlot::ModelCall.as_str(), turn),
            serves_after,
        }))
    }
}

#[async_trait]
impl ModelCallSteps for ModelCallSite {
    async fn before(&self, round: usize, mut messages: Vec<ChatMessage>) -> Vec<ChatMessage> {
        for step in self
            .graph
            .graph
            .steps_at(TurnSlot::ModelCall, StepPosition::Before)
        {
            let input =
                serde_json::to_value(model_request(&messages)).expect("a model request serialises");
            let returned = self
                .runner
                .transform(
                    StepInvocation {
                        graph_revision: self.graph.revision,
                        step,
                    },
                    input,
                    accept_request_value,
                )
                .await;
            match returned {
                Ok(returned) => messages = returned,
                Err(error) => {
                    tracing::warn!(
                        %error,
                        "a step before the model call failed; the messages stand"
                    );
                }
            }
        }
        record_unaccepted_reasoning(&self.runner, round, &messages).await;
        messages
    }

    fn serves_after(&self) -> bool {
        self.serves_after
    }

    async fn after(&self, _round: usize, mut reply: ModelReply, calls: ReplyCalls) -> ModelReply {
        for step in self
            .graph
            .graph
            .steps_at(TurnSlot::ModelCall, StepPosition::After)
        {
            let given = reply.clone();
            let input = serde_json::to_value(&given).expect("a model reply serialises");
            let returned = self
                .runner
                .transform(
                    StepInvocation {
                        graph_revision: self.graph.revision,
                        step,
                    },
                    input,
                    |value| {
                        let returned: ModelReply =
                            serde_json::from_value(value).map_err(|error| error.to_string())?;
                        accept_reply(&given, returned, calls)
                    },
                )
                .await;
            match returned {
                Ok(returned) => reply = returned,
                Err(error) => {
                    tracing::warn!(%error, "a step after the model call failed; the reply stands");
                }
            }
        }
        reply
    }
}
