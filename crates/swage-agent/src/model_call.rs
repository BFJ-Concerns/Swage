//! The steps a turn runs after its model call.
//!
//! A round of a turn ends with the model's reply: its text, the tool calls it
//! asks for and why it stopped. Where the embedder serves steps after the
//! model call, the runtime that made the round hands them that reply whole,
//! as a [`ModelReply`], and the turn goes on with the reply they return.
//! [`ModelCallSteps`] is that seam. The agent loop takes it from
//! [`AgentBuilder::model_call_steps`](crate::AgentBuilder::model_call_steps),
//! and a runtime that drives its own model takes the same value and follows
//! the same rules.
//!
//! # What holds on every runtime
//!
//! - **One visit for each round that produced a reply.** A round the provider
//!   refused, one that failed and one the person stopped have no reply for
//!   the turn to go on with, and are not visited. A round made to re-shape an
//!   answer against an output schema is a round like any other.
//! - **The provider's round is settled first.** Its record says what the
//!   provider did, and a step's visit is recorded as the step's own, so the
//!   reply as the model gave it and the reply as each step left it can both
//!   be read back afterwards.
//! - **Nothing of a round is shown before its steps have run.** While steps
//!   are served the round's text is held back: no token of it reaches the
//!   person, and none of it is kept if the round does not complete. When the
//!   steps return, the text they returned is sent as one piece. A turn with
//!   no steps served streams as the provider sends.
//! - **The turn goes on with the returned reply, everywhere.** The calls
//!   that run, the text the next round is told the model said, the stored
//!   reply and the history later turns are assembled from are all the
//!   returned reply. Whatever reads a past round back reads that record: no
//!   step runs a second time over a reply already settled.
//! - **Reasoning is not part of the reply.** It is captured and replayed as
//!   the provider sent it.
//! - **A step that fails leaves the reply as it received it**, as the steps
//!   after assembly and after a tool call do. The failure is the step's
//!   record, never the turn's ending.
//! - **Stop ends the visit.** The runtime races the visit against the turn's
//!   Stop and settles a stopped turn with nothing of the held round.
//!
//! # Where the visit sits
//!
//! In the agent loop, a round is one provider stream. The visit comes when
//! that stream has ended and its round is settled, before the loop reads the
//! reply: before a call's record opens, before any call is dispatched and
//! before the text joins the turn's reply. The calls returned are therefore
//! simply the calls the loop goes on with ([`ReplyCalls::Open`]), each
//! through the same hooks, grants and approvals as a call the model raised.
//! Returning none makes the round the turn's last, and adding one to a reply
//! that had none keeps the turn going.
//!
//! A runtime that drives its own model (the Codex runtime) makes its model
//! calls and runs its calls inside one round, and shows the kernel the reply
//! only when the round completes. Its visit comes when the round has
//! completed and the calls it raised have finished, before the answer is
//! checked against an output schema and before the reply is stored. Nothing
//! is left to run a call ([`ReplyCalls::Closed`]): the calls the round asked
//! the kernel for passed the steps around tool dispatch as they ran. The
//! returned text is what the turn shows, stores and later assembles from.
//! The thread the runtime keeps for itself still holds the model's own
//! words, and the kernel cannot rewrite it.

use std::collections::HashSet;

use async_trait::async_trait;
pub use swage_protocol::plugin::isolate::ModelReply;

/// Whether anything runs the calls a reply carries once its steps return.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplyCalls {
    /// The kernel runs the calls returned: a step may drop one, rewrite one
    /// or add one.
    Open,
    /// Nothing runs a call after the steps: the reply arrives with none and
    /// returns with none. So it is for a runtime that ran its calls inside
    /// the round, for a round made only to re-shape an answer, and for a
    /// reply the provider cut short.
    Closed,
}

/// The steps the embedder serves after the model call, bound to one turn.
#[async_trait]
pub trait ModelCallSteps: Send + Sync {
    /// Settle `reply`, the model's reply for `round` of the turn, and answer
    /// the reply the turn goes on with. Each step receives the reply the one
    /// before it returned, and its return is checked with [`accept_reply`]:
    /// a step that fails, or returns a reply that check refuses, leaves the
    /// reply as it received it.
    async fn after(&self, round: usize, reply: ModelReply, calls: ReplyCalls) -> ModelReply;
}

/// Check the reply a step `returned` for the reply it was `given`.
///
/// Why the model stopped is the provider's account and returns unchanged.
/// Each call names its tool and carries an id no other call in the reply
/// has, since a call's result is paired with it by that id when the round is
/// read back. Under [`ReplyCalls::Closed`] no call is returned.
pub fn accept_reply(
    given: &ModelReply,
    returned: ModelReply,
    calls: ReplyCalls,
) -> Result<ModelReply, String> {
    if returned.finish_reason != given.finish_reason {
        return Err("the step changed why the model stopped".into());
    }
    if calls == ReplyCalls::Closed && !returned.tool_calls.is_empty() {
        return Err("the step returned a tool call where nothing runs one after it".into());
    }
    let mut ids = HashSet::new();
    for call in &returned.tool_calls {
        if call.call_id.is_empty() || call.name.is_empty() {
            return Err("the step returned a tool call without an id or a tool name".into());
        }
        if !ids.insert(call.call_id.as_str()) {
            return Err(format!(
                "the step returned two tool calls with the id '{}'",
                call.call_id
            ));
        }
    }
    Ok(returned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use swage_core::{FinishReason, ToolCall};

    fn call(id: &str, name: &str) -> ToolCall {
        ToolCall {
            call_id: id.into(),
            name: name.into(),
            arguments: json!({}),
        }
    }

    fn reply(text: &str, tool_calls: Vec<ToolCall>, finish_reason: FinishReason) -> ModelReply {
        ModelReply {
            text: text.into(),
            tool_calls,
            finish_reason,
        }
    }

    #[test]
    fn a_step_may_rewrite_the_text_and_drop_rewrite_or_add_a_call_the_kernel_runs() {
        let given = reply(
            "Reading both.",
            vec![call("a", "read"), call("b", "read")],
            FinishReason::ToolUse,
        );
        let returned = reply(
            "Reading one, then noting it.",
            vec![call("a", "open"), call("note-1", "note")],
            FinishReason::ToolUse,
        );
        assert_eq!(
            accept_reply(&given, returned.clone(), ReplyCalls::Open),
            Ok(returned)
        );
        let last = reply("Reading neither.", Vec::new(), FinishReason::ToolUse);
        assert_eq!(
            accept_reply(&given, last.clone(), ReplyCalls::Open),
            Ok(last)
        );
    }

    #[test]
    fn a_reply_is_refused_when_it_changes_the_ending_or_cannot_be_read_back() {
        let given = reply("Cut off", Vec::new(), FinishReason::Length);
        let whole = reply("Cut off.", Vec::new(), FinishReason::Stop);
        assert!(accept_reply(&given, whole, ReplyCalls::Closed).is_err());

        let given = reply("", vec![call("a", "read")], FinishReason::ToolUse);
        for calls in [
            vec![call("a", "read"), call("a", "write")],
            vec![call("", "read")],
            vec![call("a", "")],
        ] {
            let returned = reply("", calls, FinishReason::ToolUse);
            assert!(accept_reply(&given, returned, ReplyCalls::Open).is_err());
        }
    }

    #[test]
    fn no_call_is_returned_where_nothing_runs_one() {
        let given = reply("Done.", Vec::new(), FinishReason::Stop);
        let edited = reply("Done, and checked.", Vec::new(), FinishReason::Stop);
        assert_eq!(
            accept_reply(&given, edited.clone(), ReplyCalls::Closed),
            Ok(edited)
        );
        let added = reply("Done.", vec![call("a", "note")], FinishReason::Stop);
        assert!(accept_reply(&given, added, ReplyCalls::Closed).is_err());
    }
}
