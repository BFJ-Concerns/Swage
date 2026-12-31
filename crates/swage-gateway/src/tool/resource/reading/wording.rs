//! What an agent reads inside the answers of a conversation reading: the
//! note of a first read, the answer of a `find` that matched nothing, and
//! the refusal of a `view` that selects nothing to read.
//!
//! A first read is short. An agent that takes it for the whole tells the
//! person that something was never said when it was only left out, which is
//! worse than an answer that is too long. So every part of a first read
//! carries its note under `note`, after what was read and before `truncated`
//! and `follow_up`: that is where the agent chooses what to do next.
//!
//! A reading covers one thread. Where its conversation has others,
//! [`other_threads`] follows the note of a first read and of a `find` that
//! matched nothing, so that neither is taken to speak for all of them.

/// The note of a first read that leaves nothing out.
#[expect(dead_code, reason = "awaits the answer that carries it")]
pub(super) const WHOLE: &str = "Nothing is left out: every message so far is here whole, \
    with every call and its result.";

/// Why an agent reading another conversation goes on from its first read.
#[expect(dead_code, reason = "awaits the answer that carries it")]
const LEFT_OUT_MAY_HOLD_IT: &str = " Something you do not find here may still be in the \
    conversation, so search before saying it is not.";

/// How an agent goes on from a first read that leaves something out.
#[expect(dead_code, reason = "awaits the answer that carries it")]
const READ_FURTHER: &str = " To search what this call reads, send a word the thing would \
    contain as `view.find` with the same `operation` and `path`: every message and every \
    call's result is searched. To read one message whole, with its calls listed by \
    `number`, send its `id` as `view.message_id`, and add a `number` as `view.call` for \
    that call's arguments and result.";

/// Added where part of the thread has been summarised.
#[expect(dead_code, reason = "awaits the answer that carries it")]
const READ_A_STRETCH: &str = " To read one stretch's own summary, send its `number` from \
    `stretches` as `view.stretch`, and add `view.detail` `speech` for its messages.";

/// The note of an outline. `calls` is how many calls the thread holds, none
/// of whose results the outline shows.
#[expect(dead_code, reason = "awaits the answer that carries it")]
pub(super) fn outline(calls: usize) -> String {
    let uncounted = if calls == 0 {
        String::new()
    } else {
        format!(", and tool calls are only counted, without their results ({calls} in all)")
    };
    format!(
        "This is an outline, not the whole conversation: a message with `content_bytes` is \
         cut short{uncounted}.{LEFT_OUT_MAY_HOLD_IT}{READ_FURTHER}"
    )
}

/// The note of a summarised thread's first read, whichever of the account
/// and the summaries it opens with.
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
/// Where part of it has been summarised, the messages of that part are no
/// longer before the agent, which has only the notes written from them.
#[expect(dead_code, reason = "awaits the answer that carries it")]
pub(super) fn own(compacted: bool) -> String {
    if compacted {
        format!(
            "This is your own conversation, so it leaves out what you already have before \
             you: the notes on its earlier part, the text of the messages listed, and this \
             turn's calls. The messages behind the notes are not before you and may hold \
             what the notes leave out, so search before saying something is not in the \
             conversation.{READ_FURTHER}{READ_A_STRETCH}"
        )
    } else {
        format!(
            "This is your own conversation, so it leaves out what you already have before \
             you: the text of the messages listed, and this turn's calls.{READ_FURTHER}"
        )
    }
}

/// What follows the note of a first read, and of a `find` that matched
/// nothing, where the conversation has threads besides the one read. `others`
/// is how many; with none, nothing is added. The answer then carries, under
/// `other_threads`, the call that lists the conversation's branches.
#[expect(dead_code, reason = "awaits the answer that carries it")]
pub(super) fn other_threads(others: usize) -> String {
    if others == 0 {
        String::new()
    } else {
        format!(
            " This is one thread of a conversation that has others ({others}), which hold \
             messages this one does not. `other_threads` is the call that lists them, and \
             `get_thread` reads and searches each by its `thread_id`."
        )
    }
}

/// What `stretch` is in the `view` of a reading.
#[expect(dead_code, reason = "awaits the answer that carries it")]
pub(super) const STRETCH_FIELD: &str = "A `number` from `stretches`: reads that summarised \
    part's own summary. With `detail` `outline` or `speech`: its messages.";

/// The note of a `find` that matched nothing in the thread. It holds whether
/// the search took the text as one phrase or as words that may stand apart.
#[expect(dead_code, reason = "awaits the answer that carries it")]
pub(super) const NOTHING_FOUND: &str = "No message or call result searched holds that text. \
    That does not show the thing was never said or done: `find` matches the text as it is \
    written, so the same thing in other words is missed. Search for a different word it \
    would contain, or open a message where it would have come up with `view.message_id` \
    and read its calls. If it is still not found, report what you searched for, not that \
    the thing is absent.";

/// The note of matches that hold every word of the text and not the phrase.
#[expect(dead_code, reason = "awaits the answer that carries it")]
pub(super) const WORDS_FOUND_APART: &str = "Nothing holds that text as one phrase. These \
    hold every word of it, apart.";

/// The note of a `find` within one message or one call's result that does
/// not hold the text.
#[expect(dead_code, reason = "awaits the answer that carries it")]
pub(super) const NOT_FOUND_THERE: &str = "That message or result does not hold that text. \
    `find` without `message_id` searches every message and every call's result.";

/// The note of a `search_conversations` that matched nothing in any
/// conversation.
#[expect(dead_code, reason = "awaits the answer that carries it")]
pub(super) const NO_CONVERSATION_HOLDS_IT: &str = "No conversation holds that text. That \
    does not show the thing was never said or done: the search matches the text as it is \
    written, so the same thing in other words is missed. Search for a different word it \
    would contain. If it is still not found, report what you searched for, not that the \
    thing is absent.";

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

/// The refusal of a `message_id` the thread does not hold.
#[expect(dead_code, reason = "awaits the answer that carries it")]
pub(super) const NO_SUCH_MESSAGE: &str = "This thread has no message with that \
    `message_id`. `view.detail` `outline` lists its messages with their `id`s. A message \
    on another thread of the conversation is read with `get_thread`, by that thread's \
    `thread_id` as `path.id`.";

/// The refusal of a `call` the message does not have. `calls` is how many
/// it made.
#[expect(dead_code, reason = "awaits the answer that carries it")]
pub(super) fn no_such_call(calls: usize) -> String {
    match calls {
        0 => "That message made no calls.".to_owned(),
        1 => "That message made one call, which is number 1.".to_owned(),
        _ => format!(
            "That message's calls are numbered 1 to {calls}. Reading it by `message_id` \
             alone lists them."
        ),
    }
}

/// The refusal of a `stretch` the thread does not have. `stretches` is how
/// many it has.
#[expect(dead_code, reason = "awaits the answer that carries it")]
pub(super) fn no_such_stretch(stretches: usize) -> String {
    match stretches {
        0 => "No part of this thread has been summarised, so it has no stretches. \
              `detail` or `message_id` reads its messages."
            .to_owned(),
        1 => "This thread has one stretch, which is number 1.".to_owned(),
        _ => format!(
            "This thread's stretches are numbered 1 to {stretches}, as `stretches` in its \
             first read lists them."
        ),
    }
}
