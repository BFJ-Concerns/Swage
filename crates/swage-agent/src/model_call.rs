//! The steps a turn runs around its model call.
//!
//! A round of a turn opens with the messages it is about to send the model
//! and ends with the model's reply: its text, the tool calls it asks for and
//! why it stopped. Where the embedder serves steps around the model call,
//! the runtime that makes the round hands the steps before the call those
//! messages and sends the messages they return, and hands the steps after
//! the call the reply whole, as a [`ModelReply`], and goes on with the reply
//! they return. [`ModelCallSteps`] is that seam, one value bound to the turn
//! for both sides. The agent loop takes it from
//! [`AgentBuilder::model_call_steps`](crate::AgentBuilder::model_call_steps),
//! and a runtime that drives its own model takes the same value and follows
//! the same rules.
//!
//! # Before the call: what holds on every runtime
//!
//! - **One visit before each request that carries the turn's messages to
//!   its model.** A request made to re-shape an answer against an output
//!   schema, or to ask for a closing account, is a request like any other.
//! - **A step receives the round's messages and nothing else.** They are the
//!   request's messages whole and in order, as a [`ModelRequest`]: the
//!   context the turn was assembled with and, from the second round on, each
//!   earlier round's reply and tool results, the latest last. The model, its
//!   limits and the tools it is offered are settled before the visit and are
//!   not a step's to change.
//! - **The round is sent the returned messages, and the turn goes on from
//!   them.** The next round's messages are the ones returned, followed by
//!   this round's reply and results. So a step on a later round receives
//!   what the visit before it left, a message a step wrote among them, and
//!   an edit made once stays made. Whatever else reads the turn's messages,
//!   such as the context handed to a delegated agent, reads the same ones.
//! - **The record is not a step's to change.** The turn's tool calls, their
//!   results and its reply are stored as they happened, and a later turn is
//!   assembled from that record, never from what a step sent. The visit is
//!   recorded as the step's own, and the round's request is recorded after
//!   it, so the messages a step was given and the request as it was sent can
//!   both be read back.
//! - **By default a failed step leaves the messages as it received them**,
//!   as the steps after assembly do. A failed step required by the reply
//!   ends the turn before the request is sent. [`accept_request`] refuses
//!   what every provider refuses. If a provider refuses an accepted request,
//!   the round fails on the provider's refusal.
//! - **Stop ends the visit.** The runtime races the visit against the turn's
//!   Stop, and a turn stopped there sends nothing.
//!
//! # Where the visit before the call sits
//!
//! In the agent loop every round is a request. The visit follows the
//! [arrivals for this request](crate::request_input) and precedes recording
//! the request and calling the provider. The first round is visited like
//! the rest. Its messages have passed assembly and the steps after it,
//! which run once for each assembly and shape the context the turn starts
//! from; the steps here run once for each round, on everything the round
//! sends, which includes what the loop itself added after assembly.
//!
//! A runtime that drives its own model (the Codex runtime) is handed the
//! turn's context once, when its thread is started or resumed, and makes its
//! model calls inside that thread, where the kernel sees no request. Its
//! visit comes once in a turn, as round 1, before the thread is started or
//! resumed, and the messages returned are the context the runtime is handed.
//! The calls and results of its own rounds stay in the thread it keeps and
//! reach no step here, and a round the kernel asks of it to re-shape an
//! answer sends no context and is not visited.
//!
//! # After the call: what holds on every runtime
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
//!   are served after the call ([`ModelCallSteps::serves_after`]) the
//!   round's text is held back: no token of it reaches the person, and none
//!   of it is kept if the round does not complete. When the steps return,
//!   the text they returned is sent as one piece. A turn with no step served
//!   after the call streams as the provider sends, whatever is served before
//!   it.
//! - **The turn goes on with the returned reply, everywhere.** The calls
//!   that run, the text the next round is told the model said, the stored
//!   reply and the history later turns are assembled from are all the
//!   returned reply. Whatever reads a past round back reads that record: no
//!   step runs a second time over a reply already settled.
//! - **Reasoning is not part of the reply.** It is captured and replayed as
//!   the provider sent it.
//! - **By default a failed step leaves the reply as it received it**, as
//!   the steps after assembly and after a tool call do. A failed step
//!   required by the reply ends the turn without publishing the held round.
//! - **Stop ends the visit.** The runtime races the visit against the turn's
//!   Stop and settles a stopped turn with nothing of the held round.
//!
//! # Where the visit after the call sits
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
use swage_core::{ChatMessage, incomplete_tool_round, step_message, step_message_value};
pub use swage_protocol::plugin::isolate::{ModelReply, ModelRequest, StepMessage};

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

/// The steps the embedder serves around the model call, bound to one turn.
#[async_trait]
pub trait ModelCallSteps: Send + Sync {
    /// Settle `messages`, the messages `round` of the turn is about to send
    /// the model, and answer the messages it sends. Each step receives the
    /// messages the one before it returned, as the [`ModelRequest`] that
    /// [`model_request`] makes of them, and its return is checked with
    /// [`accept_request`]: a step that fails, or returns messages that
    /// check refuses, leaves the messages as it received them. With no step
    /// served before the call, the messages return as they came.
    async fn before(&self, round: usize, messages: Vec<ChatMessage>) -> Vec<ChatMessage>;

    /// Whether a step is served after the model call. Where none is, the
    /// runtime holds none of a round's text and does not call
    /// [`after`](Self::after). A visit before the call holds nothing back,
    /// so nothing asks whether one is served there.
    fn serves_after(&self) -> bool;

    /// Settle `reply`, the model's reply for `round` of the turn, and answer
    /// the reply the turn goes on with. Each step receives the reply the one
    /// before it returned, and its return is checked with [`accept_reply`]:
    /// a step that fails, or returns a reply that check refuses, leaves the
    /// reply as it received it.
    async fn after(&self, round: usize, reply: ModelReply, calls: ReplyCalls) -> ModelReply;
}

/// A round's `messages` as a step before the model call receives them.
pub fn model_request(messages: &[ChatMessage]) -> ModelRequest {
    ModelRequest {
        messages: messages
            .iter()
            .map(|message| StepMessage::Whole(message.as_ref().clone()))
            .collect(),
    }
}

/// Check the request a step `returned`, and answer the messages the round
/// sends.
///
/// There is at least one message. Text a step wrote becomes a message under
/// the conversational role it names; a tool result cannot be written that
/// way, since it answers a call by the call's id. Every tool round is whole:
/// a call has its result after it and a result its call before it, as every
/// provider requires. These are the rules the messages a step returns after
/// context assembly follow.
pub fn accept_request(returned: ModelRequest) -> Result<Vec<ChatMessage>, String> {
    whole_request(returned.messages.into_iter().map(step_message))
}

/// [`accept_request`] for the request a step returned as JSON. Each message
/// is read on its own, so that a refusal names the message it is about;
/// the request around them is read as [`ModelRequest`] defines it.
pub fn accept_request_value(returned: serde_json::Value) -> Result<Vec<ChatMessage>, String> {
    let accepted = match returned.get("messages") {
        Some(serde_json::Value::Array(messages)) => {
            Some(whole_request(messages.iter().map(step_message_value))?)
        }
        _ => None,
    };
    serde_json::from_value::<ModelRequest>(returned)
        .map_err(|error| format!("the step did not return a model request: {error}"))?;
    Ok(accepted.expect("a model request carries a list of messages"))
}

/// The messages a step returned, each read or refused in turn, as a round
/// a provider would take.
fn whole_request(
    messages: impl Iterator<Item = Result<ChatMessage, String>>,
) -> Result<Vec<ChatMessage>, String> {
    let messages = messages
        .enumerate()
        .map(|(position, message)| message.map_err(|reason| format!("message {position} {reason}")))
        .collect::<Result<Vec<_>, _>>()?;
    if messages.is_empty() {
        return Err("the step returned no messages".into());
    }
    if let Some(incomplete) = incomplete_tool_round(&messages) {
        return Err(format!(
            "a provider would refuse the messages: {incomplete}"
        ));
    }
    Ok(messages)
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
    use swage_core::Role;
    use swage_core::{FinishReason, ToolCall};
    use swage_protocol::plugin::isolate::TextRole;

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

    /// A context, then a round that raised `read-1` and its result.
    fn round_with_a_result() -> Vec<ChatMessage> {
        let mut messages = vec![
            ChatMessage::new(Role::System, "Be brief."),
            ChatMessage::new(Role::User, "What does the file say?"),
        ];
        messages.extend(swage_core::build_tool_round_messages(
            &[call("read-1", "read")],
            &[swage_core::ToolResult {
                call_id: "read-1".into(),
                content: "a long file".into(),
                is_error: false,
            }],
            "Reading it.",
        ));
        messages
    }

    fn text(role: TextRole, content: &str) -> StepMessage {
        StepMessage::Text {
            role,
            content: content.into(),
            supplied_reasoning: None,
            delivered: false,
        }
    }

    #[test]
    fn messages_handed_back_as_given_are_the_messages_sent() {
        let given = round_with_a_result();
        assert_eq!(accept_request(model_request(&given)), Ok(given));
    }

    #[test]
    fn a_step_may_shorten_a_result_write_text_and_drop_a_tool_round_whole() {
        let given = round_with_a_result();

        let mut request = model_request(&given);
        let StepMessage::Whole(results) = &mut request.messages[3] else {
            panic!("a round's results are a whole message");
        };
        for part in results.tool_replay.iter_mut().flatten() {
            if let swage_core::ToolReplayPart::ToolResult { content, .. } = part {
                *content = "(cleared)".into();
            }
        }
        request
            .messages
            .push(text(TextRole::User, "Answer from what you have read."));
        let sent = accept_request(request).expect("a shortened result and a written message");
        assert_eq!(sent.len(), 5);
        assert_eq!(sent[..3], given[..3]);
        assert!(
            serde_json::to_string(&sent[3])
                .unwrap()
                .contains("(cleared)")
        );
        assert_eq!(sent[4].role(), Role::User);
        assert_eq!(sent[4].text_content(), "Answer from what you have read.");

        let mut request = model_request(&given);
        request.messages.truncate(2);
        assert_eq!(accept_request(request), Ok(given[..2].to_vec()));
    }

    #[test]
    fn a_request_is_refused_when_it_is_empty_or_a_provider_would_refuse_it() {
        let given = round_with_a_result();
        assert!(
            accept_request(ModelRequest {
                messages: Vec::new()
            })
            .is_err()
        );

        let mut call_without_result = model_request(&given);
        call_without_result.messages.pop();
        let refusal = accept_request(call_without_result).expect_err("a call with no result");
        assert!(refusal.contains("read-1"), "{refusal}");

        let mut result_without_call = model_request(&given);
        result_without_call.messages.remove(2);
        assert!(accept_request(result_without_call).is_err());

        let mut written_result = serde_json::to_value(model_request(&given)).expect("a request");
        written_result["messages"]
            .as_array_mut()
            .expect("messages")
            .push(json!({ "role": "tool", "content": "a result" }));
        let refusal =
            accept_request_value(written_result).expect_err("a tool result written as text");
        assert!(
            refusal.starts_with("message 4 is a tool result written as text"),
            "{refusal}"
        );

        // A result in the conversation's shape that has lost its id is told
        // so, not that it is text.
        let mut unnamed = serde_json::to_value(model_request(&given)).expect("a request");
        unnamed["messages"][3]
            .as_object_mut()
            .expect("the results")
            .remove("id");
        let refusal = accept_request_value(unnamed).expect_err("a tool result without its id");
        assert!(
            refusal.starts_with("message 3 is a tool result without its `id`"),
            "{refusal}"
        );

        // The request around the messages is the protocol's: a field it
        // does not define is refused by name.
        let mut widened = serde_json::to_value(model_request(&given)).expect("a request");
        widened["model"] = json!("another");
        let refusal = accept_request_value(widened).expect_err("a field a request lacks");
        assert!(refusal.contains("unknown field `model`"), "{refusal}");
        let refusal = accept_request_value(json!({})).expect_err("no messages");
        assert!(refusal.contains("missing field `messages`"), "{refusal}");
    }

    /// What a step returns arrives as JSON: a message in the conversation's
    /// shape is read whole, and `{ role, content }` as text the step wrote.
    #[test]
    fn a_returned_request_reads_each_message_in_one_of_its_two_shapes() {
        let given = round_with_a_result();
        let mut returned = serde_json::to_value(model_request(&given)).expect("a request");
        returned["messages"]
            .as_array_mut()
            .expect("messages")
            .push(json!({ "role": "user", "content": "Go on." }));
        let returned: ModelRequest = serde_json::from_value(returned).expect("both shapes");
        assert!(matches!(returned.messages[3], StepMessage::Whole(_)));
        assert_eq!(returned.messages[4], text(TextRole::User, "Go on."));

        let neither = json!({ "messages": [{ "role": "user", "text": "Go on." }] });
        let refusal = serde_json::from_value::<ModelRequest>(neither)
            .expect_err("a message in neither shape")
            .to_string();
        assert!(refusal.contains("{ role, content }"), "{refusal}");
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
