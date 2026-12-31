//! What a turn is to answer, told apart from what was said before it.
//!
//! A program is asked the one and told the other. A request it is asked again
//! it carries out again, so what earlier turns answered is never taken for the
//! request, whatever has been left out of the context after it.

use swage_core::{ChatMessage, ContentPart, DeliveredMaterialFrame, Role};

/// The turn's context, and which of its messages the turn is to answer.
pub(super) struct Conversation {
    messages: Vec<ChatMessage>,
    /// Whether each message is to be answered.
    asked: Vec<bool>,
}

/// Whether `message` is one somebody sent, and not the result of a tool, which
/// is kept under the same role.
fn is_sent(message: &ChatMessage) -> bool {
    message.role() == Role::User && !message.carries_tool_result()
}

fn is_reply(message: &ChatMessage) -> bool {
    message.role() == Role::Assistant
}

/// Whether two messages say the same, whenever each was put together: a step
/// can hand a message back as its text alone.
fn is_same(one: &ChatMessage, other: &ChatMessage) -> bool {
    one.role() == other.role()
        && one.text_content() == other.text_content()
        && one.tool_replay() == other.tool_replay()
}

fn copies(messages: &[ChatMessage], of: &ChatMessage) -> usize {
    messages
        .iter()
        .filter(|message| is_same(message, of))
        .count()
}

impl Conversation {
    /// `context`, which is to answer `user_message`. That is added where
    /// whoever put the context together left it out. `frame` is what marks
    /// delivered material there.
    pub(super) fn asking(
        mut context: Vec<ChatMessage>,
        user_message: &str,
        frame: &DeliveredMaterialFrame,
    ) -> Self {
        let from = request_in(&context, user_message, frame).unwrap_or_else(|| {
            context.push(ChatMessage::new(Role::User, user_message.to_owned()));
            context.len() - 1
        });
        let asked = context
            .iter()
            .enumerate()
            .map(|(at, message)| at >= from && is_sent(message))
            .collect();
        Self {
            messages: context,
            asked,
        }
    }

    /// What the steps before the model call `returned` of this, with the
    /// request where they left it. They can rewrite any message, so it is
    /// known by its place: after the last reply, and after whatever was said
    /// before and still stands behind that.
    pub(super) fn as_returned(&self, returned: Vec<ChatMessage>) -> Self {
        let first_asked = self.asked.iter().position(|asked| *asked);
        let (before, since) = self.messages.split_at(first_asked.unwrap_or(0));
        let asked: Vec<_> = self.asked().cloned().collect();
        // A turn that makes an attempt again has the replies to it as well.
        let own_replies = since.iter().filter(|message| is_reply(message)).count();
        let answered = returned
            .iter()
            .enumerate()
            .rev()
            .filter(|(_, message)| is_reply(message))
            .nth(own_replies)
            .map_or(0, |(at, _)| at + 1);
        // What was said after that reply. One that was rewritten is taken for
        // the last there was.
        let last_reply = answered.checked_sub(1).and_then(|at| {
            let as_it_was = |given: &ChatMessage| is_same(given, &returned[at]);
            before
                .iter()
                .rposition(as_it_was)
                .or_else(|| before.iter().rposition(is_reply))
        });
        let mut said_after = &before[last_reply.map_or(0, |at| at + 1)..];
        let mut begins = answered;
        for (at, message) in returned.iter().enumerate().skip(answered) {
            if message.role() == Role::System {
                continue;
            }
            // The person can ask in words they have used before: the last
            // messages in those words are the request.
            let is_asked_later = copies(&returned[at + 1..], message) >= copies(&asked, message);
            let stands = said_after.iter().position(|given| is_same(given, message));
            let Some(found) = stands.filter(|_| is_asked_later) else {
                break;
            };
            said_after = &said_after[found + 1..];
            begins = at + 1;
        }
        // All the person says from there on is asked, what a step added
        // included. Where replies are gone, a step may have put a summary of
        // them ahead of the request, so of messages in other words than the
        // person's only as many as there were are asked, the latest.
        let of_the_person = (begins..returned.len()).filter(|at| returned[*at].is_from_person());
        let of_the_person: Vec<_> = of_the_person.collect();
        let many = asked
            .iter()
            .filter(|message| message.is_from_person())
            .count();
        let ahead = if said_after.iter().any(is_reply) {
            of_the_person.len().saturating_sub(many.max(1))
        } else {
            0
        };
        let unchanged = (begins..returned.len()).find(|at| copies(&asked, &returned[*at]) > 0);
        let from = of_the_person
            .get(ahead)
            .copied()
            .into_iter()
            .chain(unchanged)
            .min()
            .unwrap_or(begins);
        let asked = returned
            .iter()
            .enumerate()
            .map(|(at, message)| at >= from && is_sent(message))
            .collect();
        Self {
            messages: returned,
            asked,
        }
    }

    pub(super) fn messages(&self) -> &[ChatMessage] {
        &self.messages
    }

    /// The messages the turn is to answer.
    pub(super) fn asked(&self) -> impl Iterator<Item = &ChatMessage> {
        let messages = self.messages.iter().zip(&self.asked);
        messages
            .filter(|(_, asked)| **asked)
            .map(|(message, _)| message)
    }

    /// What was said and done before what the turn is to answer: each message
    /// under its speaker's name, the tools called and what they returned among
    /// them.
    pub(super) fn said_before(&self) -> String {
        let messages = self.messages.iter().zip(&self.asked);
        let before: Vec<_> = messages
            .filter(|(message, asked)| !**asked && message.role() != Role::System)
            .map(|(message, _)| message.clone())
            .collect();
        swage_core::transcript_for_model_context(&before)
    }

    /// Whether this still tells, with what is to be answered, all that `given`
    /// tells there of what no longer holds.
    pub(super) fn corrects_as(&self, given: &Self) -> bool {
        let texts = |conversation: &Self| -> Vec<String> {
            let parts = conversation.asked().flat_map(ChatMessage::content);
            parts
                .filter_map(|part| match part {
                    ContentPart::Text { text } => Some(text.clone()),
                    ContentPart::ImageUrl { .. } => None,
                })
                .collect()
        };
        let told = texts(self);
        texts(given)
            .iter()
            .filter(|text| swage_context::opening::is_change_note(text))
            .all(|note| told.iter().any(|text| text.contains(note.trim())))
    }
}

/// Where in `context` the request `user_message` begins, with whatever was
/// delivered to the thread after it; none where the context leaves it out.
fn request_in(
    context: &[ChatMessage],
    user_message: &str,
    frame: &DeliveredMaterialFrame,
) -> Option<usize> {
    let as_said = in_the_person_s_words(context, user_message);
    if let Some(from) = as_said.or_else(|| in_a_delivery(context, user_message, frame)) {
        return Some(from);
    }
    // In other words than the person's, it is still what came last. What has
    // been replied to is an earlier turn's.
    let last = context
        .iter()
        .rposition(ChatMessage::is_from_person)
        .or_else(|| context.iter().rposition(is_sent))?;
    (!context[last..].iter().any(is_reply)).then_some(last)
}

/// Where the person's last messages in `context` begin that together say
/// `user_message`: those that waited for one turn are joined in it by blank
/// lines. A turn that tries an earlier one again has its request before what
/// that one replied.
fn in_the_person_s_words(context: &[ChatMessage], user_message: &str) -> Option<usize> {
    let mut rest = user_message;
    let sent = context.iter().enumerate().rev();
    for (at, message) in sent.filter(|(_, message)| message.is_from_person()) {
        let words = message.content().iter().find_map(|part| match part {
            ContentPart::Text { text } => Some(text.as_str()),
            ContentPart::ImageUrl { .. } => None,
        })?;
        let before = rest.strip_suffix(words)?;
        if before.is_empty() {
            return Some(at);
        }
        rest = before.strip_suffix("\n\n")?;
    }
    None
}

/// Where the last message in `context` stands that delivered `user_message` to
/// the thread. What Swage starts a turn with, such as what a helper brought
/// back, is in the context under `frame`, which marks it as nobody's
/// instruction. Material that only holds the same words further in is not it.
fn in_a_delivery(
    context: &[ChatMessage],
    user_message: &str,
    frame: &DeliveredMaterialFrame,
) -> Option<usize> {
    if user_message.trim().is_empty() {
        return None;
    }
    let begins = format!("{}\n\n{user_message}\n\n", frame.opening);
    context.iter().rposition(|message| {
        message.is_delivered()
            && message
                .content()
                .iter()
                .any(|part| matches!(part, ContentPart::Text { text } if text.starts_with(&begins)))
    })
}
