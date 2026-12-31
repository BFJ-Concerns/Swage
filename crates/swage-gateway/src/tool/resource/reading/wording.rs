//! What an agent reads inside the answers of a conversation reading: the
//! note of a first read, the answer of a `find` that matched nothing, and
//! the refusal of a `view` that selects nothing to read.
//!
//! A first read is short. An agent that takes it for the whole tells the
//! person that something was never said when it was only left out, which is
//! worse than an answer that is too long. So every part of a first read
//! carries its note under `note`, after what was read and before `truncated`
//! and `follow_up`: that is where the agent chooses what to do next.

/// The note of a first read that leaves nothing out.
#[expect(dead_code, reason = "awaits the answer that carries it")]
pub(super) const WHOLE: &str = "This is the whole conversation so far: every message, and \
    every call with its result.";

/// Why an agent reading another conversation goes on from its first read.
#[expect(dead_code, reason = "awaits the answer that carries it")]
const LEFT_OUT_MAY_HOLD_IT: &str = " Something you do not find here may still be in the \
    conversation, so search before saying it is not.";

/// How an agent goes on from a first read that leaves something out.
#[expect(dead_code, reason = "awaits the answer that carries it")]
const READ_FURTHER: &str = " To search, send a word the thing would contain as `view.find`, \
    with this call's `operation` and `path`: that looks through every message and every \
    call's result. To read one message whole, with its calls listed, send its `id` as \
    `view.message_id`.";

/// Added where the conversation has been compacted.
#[expect(dead_code, reason = "awaits the answer that carries it")]
const READ_A_STRETCH: &str = " To read one stretch's own summary, send its `number` from \
    `stretches` as `view.stretch`, and add `detail` `speech` for its messages.";

/// The note of an outline. `calls` is how many calls the conversation
/// holds, none of whose results the outline shows.
#[expect(dead_code, reason = "awaits the answer that carries it")]
pub(super) fn outline(calls: usize) -> String {
    format!(
        "This is an outline, not the whole conversation: a message with `content_bytes` is \
         cut short, and tool calls are only counted, without their results ({calls} calls \
         in all).{LEFT_OUT_MAY_HOLD_IT}{READ_FURTHER}"
    )
}

/// The note of a compacted conversation's first read, whichever of the
/// account and the summaries it opens with.
#[expect(dead_code, reason = "awaits the answer that carries it")]
pub(super) fn compacted() -> String {
    format!(
        "The earlier part of this conversation is here in summary only, and the messages \
         since are in outline: a message with `content_bytes` is cut short, and tool calls \
         are only counted, without their results.\
         {LEFT_OUT_MAY_HOLD_IT}{READ_FURTHER}{READ_A_STRETCH}"
    )
}

/// The note of an agent's first read of the conversation it is working in.
#[expect(dead_code, reason = "awaits the answer that carries it")]
pub(super) fn own(compacted: bool) -> String {
    format!(
        "This is your own conversation, so it is listed without what you already have \
         before you: the text of these messages, and this turn's calls. What is no longer \
         before you can still be read.{READ_FURTHER}{}",
        if compacted { READ_A_STRETCH } else { "" }
    )
}

/// What `stretch` is in the `view` of a reading.
#[expect(dead_code, reason = "awaits the answer that carries it")]
pub(super) const STRETCH_FIELD: &str = "A `number` from `stretches`: reads that summarised \
    part's own summary. With `detail`: its messages.";

/// The note of a `find` that matched nothing anywhere. It holds whether the
/// search took the text as one phrase or as words that may stand apart.
#[expect(dead_code, reason = "awaits the answer that carries it")]
pub(super) const NOTHING_FOUND: &str = "Nothing in this conversation holds that text. That \
    does not show it was never said: `find` matches the words as they are written, so the \
    same thing in other words is missed. Search again for one word it would contain.";

/// The note of matches that hold every word of the text and not the phrase.
#[expect(dead_code, reason = "awaits the answer that carries it")]
pub(super) const WORDS_FOUND_APART: &str = "Nothing holds that text as one phrase. These \
    hold every word of it, apart.";

/// The note of a `find` within one message or one call's result that does
/// not hold the text.
#[expect(dead_code, reason = "awaits the answer that carries it")]
pub(super) const NOT_FOUND_THERE: &str = "That one does not hold that text. `find` alone \
    looks through the whole conversation.";

/// The refusal of a `call` that names no message.
#[expect(dead_code, reason = "awaits the answer that carries it")]
pub(super) const CALL_NEEDS_MESSAGE: &str = "`call` needs `message_id` beside it: the `id` \
    of the message that made the call. Reading that message by `message_id` alone lists \
    its calls by `number`.";

/// The refusal of any other set of `view` fields that selects nothing.
#[expect(dead_code, reason = "awaits the answer that carries it")]
pub(super) const FIELDS_APART: &str = "These `view` fields do not go together. Send one of: \
    `find`; `message_id`; `message_id` with `call`; `stretch`; `detail`. `find` can be \
    added to `message_id`, with or without `call`. `detail` can be added to `message_id` \
    or `stretch`, except `queued`, which goes alone.";

/// The refusal of a `message_id` the branch does not hold.
#[expect(dead_code, reason = "awaits the answer that carries it")]
pub(super) const NO_SUCH_MESSAGE: &str = "This branch has no message with that \
    `message_id`. An outline of the branch gives each message's `id`. A message on another \
    branch is read with that branch's `thread_id` as `path.id`.";

/// The refusal of a `call` the message does not have. `calls` is how many
/// it made.
#[expect(dead_code, reason = "awaits the answer that carries it")]
pub(super) fn no_such_call(calls: usize) -> String {
    if calls == 0 {
        "That message made no calls.".to_owned()
    } else {
        format!(
            "That message made {calls} calls, numbered from 1. Reading it by `message_id` \
             alone lists them."
        )
    }
}

/// The refusal of a `stretch` the conversation does not have. `stretches`
/// is how many it has.
#[expect(dead_code, reason = "awaits the answer that carries it")]
pub(super) fn no_such_stretch(stretches: usize) -> String {
    if stretches == 0 {
        "This conversation has not been compacted, so it has no stretches. `detail` or \
         `message_id` reads its messages."
            .to_owned()
    } else {
        format!(
            "This conversation has {stretches} stretches, numbered from 1 in `stretches` \
             of its first read."
        )
    }
}
