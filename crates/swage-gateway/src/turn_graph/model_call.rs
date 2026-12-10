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
//!
//! A call the steps after the model call leave on a tool other than the one
//! the model named, or add, goes on with every registered secret value in
//! its arguments masked, however many steps it passed through, and the
//! turn's [`ModelChoices`] remembers it, so the hooks and steps at dispatch
//! measure a call against the model's own choice rather than a step's.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use swage_agent::model_call::{
    ModelCallSteps, ModelReply, ReplyCalls, accept_reply, accept_request_value, model_request,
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
    choices: ModelChoices,
}

/// The tool the model named for each call a step after the model call
/// moved to another tool, or `None` for a call a step added, by call id:
/// one turn's record of its latest round, shared by its model-call site and
/// its dispatch. A round's reply replaces the record, so a later round that
/// reuses a call id is read by what that round's steps did.
#[derive(Clone, Default)]
pub(crate) struct ModelChoices(Arc<Mutex<HashMap<String, Option<String>>>>);

impl ModelChoices {
    /// Note each call in `sent` that is not the model's own call in
    /// `model`, in place of an earlier round's, and answer their ids.
    pub(crate) fn note(&self, model: &ModelReply, sent: &ModelReply) -> Vec<String> {
        let mut choices = self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        choices.clear();
        let mut moved = Vec::new();
        for call in &sent.tool_calls {
            let chosen = model
                .tool_calls
                .iter()
                .find(|given| given.call_id == call.call_id)
                .map(|given| given.name.clone());
            if chosen.as_deref() != Some(call.name.as_str()) {
                choices.insert(call.call_id.clone(), chosen);
                moved.push(call.call_id.clone());
            }
        }
        moved
    }

    /// The tool the model chose for the call `call_id`, raised at dispatch
    /// as `raised`: `None` where a step added the call.
    pub(crate) fn chosen(&self, call_id: Option<&str>, raised: &str) -> Option<String> {
        let choices = self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match call_id.and_then(|id| choices.get(id)) {
            Some(chosen) => chosen.clone(),
            None => Some(raised.to_owned()),
        }
    }
}

impl ModelCallSite {
    /// The steps around `turn`'s model calls, or `None` when its revision
    /// adds none on either side.
    pub(crate) fn for_turn(
        state: &AppState,
        graph: &Arc<ActiveGraph>,
        turn: &StepTurn<'_>,
        choices: &ModelChoices,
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
            choices: choices.clone(),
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
                    accept_request_value,
                )
                .await;
            if self.runner.stopped().is_some() {
                break;
            }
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
        let model = reply.clone();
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
            if self.runner.stopped().is_some() {
                break;
            }
            match returned {
                Ok(returned) => reply = returned,
                Err(error) => {
                    tracing::warn!(%error, "a step after the model call failed; the reply stands");
                }
            }
        }
        let moved = self.choices.note(&model, &reply);
        if !moved.is_empty() {
            let secrets = self
                .runner
                .state
                .storage
                .registered_secret_values()
                .current();
            for call in reply
                .tool_calls
                .iter_mut()
                .filter(|call| moved.contains(&call.call_id))
            {
                swage_core::secret_masking::mask_json_strings(&mut call.arguments, &secrets);
            }
        }
        reply
    }
}
