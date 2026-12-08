//! The model-call site's added steps. Each step before the model call
//! receives a round's messages as a [`ModelRequest`](swage_agent::ModelRequest)
//! and returns the messages the round sends; each step after it receives
//! the round's reply as a [`ModelReply`] and returns the reply the turn goes
//! on with. The runtime decides when a round is visited and what a step may
//! return there (`swage_agent::model_call`); this adapter runs the captured
//! revision's steps on each side in order through the shared step runner,
//! checks each return with [`accept_request`] or [`accept_reply`], and
//! records each visit with what the step was given beside what it returned.
//!
//! A step after the call is handed the reply as the person and the record
//! see it, each registered secret value masked in its text and in its calls'
//! arguments. What a step hands back unchanged is the model's own: the text,
//! and each call, the turn goes on with as the model gave them.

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

    async fn after(&self, _round: usize, reply: ModelReply, calls: ReplyCalls) -> ModelReply {
        let original = reply;
        let masked = masked_reply(&self.runner.state, &original);
        let mut reply = masked.clone();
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
        unmasked_reply(original, &masked, reply)
    }
}

/// `reply` with each registered secret value masked in its text and in its
/// calls' arguments.
fn masked_reply(state: &AppState, reply: &ModelReply) -> ModelReply {
    let mut masked = reply.clone();
    super::steps::mask_for_step(state, &mut masked.text);
    let secrets = state.storage.registered_secret_values().current();
    for call in &mut masked.tool_calls {
        swage_core::secret_masking::mask_json_strings(&mut call.arguments, &secrets);
    }
    masked
}

/// The reply the turn goes on with once the steps `returned`: where they
/// handed back the `masked` text or a masked call unchanged, the model's own
/// from `original`, so masking for the steps changes nothing they left alone.
fn unmasked_reply(
    original: ModelReply,
    masked: &ModelReply,
    mut returned: ModelReply,
) -> ModelReply {
    if returned.text == masked.text {
        returned.text = original.text;
    }
    for call in &mut returned.tool_calls {
        let kept = masked
            .tool_calls
            .iter()
            .zip(&original.tool_calls)
            .find(|(given, _)| *given == call);
        if let Some((_, own)) = kept {
            *call = own.clone();
        }
    }
    returned
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use swage_core::{FinishReason, ToolCall};

    use super::*;

    fn call(id: &str, arguments: serde_json::Value) -> ToolCall {
        ToolCall {
            call_id: id.into(),
            name: "read".into(),
            arguments,
        }
    }

    /// What the steps hand back as they were given it is the model's own;
    /// what they changed is theirs.
    #[test]
    fn what_the_steps_left_alone_goes_on_as_the_model_gave_it() {
        let original = ModelReply {
            text: "the key is HUSH".into(),
            tool_calls: vec![
                call("a", json!({ "key": "HUSH" })),
                call("b", json!({ "key": "HUSH" })),
            ],
            finish_reason: FinishReason::ToolUse,
        };
        let masked = ModelReply {
            text: "the key is [REDACTED_SECRET]".into(),
            tool_calls: vec![
                call("a", json!({ "key": "[REDACTED_SECRET]" })),
                call("b", json!({ "key": "[REDACTED_SECRET]" })),
            ],
            finish_reason: FinishReason::ToolUse,
        };

        let untouched = unmasked_reply(original.clone(), &masked, masked.clone());
        assert_eq!(untouched, original);

        let returned = ModelReply {
            text: "edited".into(),
            tool_calls: vec![
                call("b", json!({ "key": "[REDACTED_SECRET]" })),
                call("c", json!({ "path": "x" })),
            ],
            finish_reason: FinishReason::ToolUse,
        };
        let edited = unmasked_reply(original.clone(), &masked, returned);
        assert_eq!(edited.text, "edited");
        assert_eq!(
            edited.tool_calls,
            vec![
                call("b", json!({ "key": "HUSH" })),
                call("c", json!({ "path": "x" }))
            ],
            "a call kept as given is the model's own; an added one is the step's"
        );
    }
}
