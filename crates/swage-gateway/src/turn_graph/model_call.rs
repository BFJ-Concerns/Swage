//! The model-call site's added steps: each step after the model call
//! receives a round's reply as a [`ModelReply`] and returns the reply the
//! turn goes on with. The runtime decides when a round is visited and what
//! a step may return there (`swage_agent::model_call`); this adapter runs
//! the captured revision's steps in order through the shared step runner,
//! checks each return with [`accept_reply`], and records each visit with
//! the reply the step was given beside the one it returned.

use std::sync::Arc;

use async_trait::async_trait;
use swage_agent::model_call::{ModelCallSteps, ModelReply, ReplyCalls, accept_reply};
use swage_protocol::client::turn_graph::{StepPosition, TurnSlot};

use super::ActiveGraph;
use super::execution::StepInvocation;
use super::steps::{StepRunner, StepTurn};
use crate::state::AppState;

pub(crate) struct ModelCallSite {
    graph: Arc<ActiveGraph>,
    runner: StepRunner,
}

impl ModelCallSite {
    /// The steps after `turn`'s model calls, or `None` when its revision
    /// adds none, so the turn streams as the provider sends.
    pub(crate) fn for_turn(
        state: &AppState,
        graph: &Arc<ActiveGraph>,
        turn: &StepTurn<'_>,
    ) -> Option<Arc<dyn ModelCallSteps>> {
        graph
            .graph
            .steps_at(TurnSlot::ModelCall, StepPosition::After)
            .next()?;
        Some(Arc::new(Self {
            graph: Arc::clone(graph),
            runner: StepRunner::for_turn(state, TurnSlot::ModelCall.as_str(), turn),
        }))
    }
}

#[async_trait]
impl ModelCallSteps for ModelCallSite {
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
