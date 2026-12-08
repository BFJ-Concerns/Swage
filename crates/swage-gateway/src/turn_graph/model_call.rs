//! The model-call site's added steps. Each step before the model call
//! receives a round's messages as a [`ModelRequest`](swage_agent::ModelRequest)
//! and returns the messages the round sends; each step after it receives
//! the round's reply as a [`ModelReply`] and returns the reply the turn goes
//! on with. The runtime decides when a round is visited and what a step may
//! return there (`swage_agent::model_call`); this adapter runs the captured
//! revision's steps on each side in order through the shared step runner,
//! checks each return with [`accept_request`] or [`accept_reply`], and
//! records each visit with what the step was given beside what it returned.
//! A step on either side is handed its value with registered secret values
//! masked, as every added step is (`super::steps`).

use std::sync::Arc;

use async_trait::async_trait;
use swage_agent::model_call::{
    ModelCallSteps, ModelReply, ModelRequest, ReplyCalls, accept_reply, accept_request,
    model_request,
};
use swage_core::ChatMessage;
use swage_protocol::client::turn_graph::{StepPosition, TurnSlot};

use super::ActiveGraph;
use super::execution::StepInvocation;
use super::steps::{StepRunner, StepTurn};
use crate::state::AppState;

pub(crate) struct ModelCallSite {
    graph: Arc<ActiveGraph>,
    runner: StepRunner,
    serves_after: bool,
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
    async fn before(&self, _round: usize, mut messages: Vec<ChatMessage>) -> Vec<ChatMessage> {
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
                    |value| {
                        let returned: ModelRequest =
                            serde_json::from_value(value).map_err(|error| error.to_string())?;
                        accept_request(returned)
                    },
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
