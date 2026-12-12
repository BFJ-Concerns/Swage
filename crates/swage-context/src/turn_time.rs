//! The time a turn began, carried on each message the turn was sent.
//!
//! The time is part of what each turn adds to a conversation rather than of
//! the standing context ahead of it: a later turn sends the earlier turns
//! exactly as they were sent, each with the time it began, so the part of
//! the request a provider caches is the same from one turn to the next.

use chrono::{DateTime, Utc};
use swage_core::ChatMessage;

/// The words that tell the model when a turn began. Instruction text: the
/// line closes each user-role message the turn was sent, whose other text
/// is its sender's, most often the person's, and every later request
/// repeats it there unchanged; a retry carries its own time on the input it
/// reuses.
/// A model therefore reads such lines for each turn so far, all but the
/// latest turn's about a moment now past, and takes the latest as the
/// present.
/// So the line says by its label that the platform wrote it, dates the
/// message it sits on rather than naming "now", and is whole without any
/// other text: it goes wherever the message goes, a summariser's transcript
/// included. It names the weekday because a model asked about "next Friday"
/// works a weekday out of a date unreliably. Every turn's line is among the
/// bytes a provider caches, so a change of wording is read once uncached by
/// every conversation under way.
pub fn turn_time_text(began: DateTime<Utc>) -> String {
    shown(began).format(WORDS).to_string()
}

/// [`turn_time_text`]'s words, as the time is formatted into them.
const WORDS: &str = "[Platform note: this message reached you on %A %Y-%m-%d at %H:%M:%S UTC.]";

/// The time a message part states, where the part is the time a turn began
/// as [`stamped`] adds it; `None` for any other part.
pub fn turn_time_in(part: &swage_core::ContentPart) -> Option<DateTime<Utc>> {
    let swage_core::ContentPart::Text { text } = part else {
        return None;
    };
    let words = text.strip_prefix(SEPARATOR)?;
    chrono::NaiveDateTime::parse_from_str(words, WORDS)
        .ok()
        .map(|time| time.and_utc())
}

/// `began` as the words give it, to the second. A clock shown to the second
/// must not read earlier than the instant it stands for, so a part of a
/// second rounds up.
fn shown(began: DateTime<Utc>) -> DateTime<Utc> {
    let whole = began - chrono::Duration::nanoseconds(i64::from(began.timestamp_subsec_nanos()));
    if whole == began {
        whole
    } else {
        whole + chrono::Duration::seconds(1)
    }
}

/// What sets the time apart from the message's own content: a blank line,
/// so that the line is a paragraph of its own under whatever the person
/// wrote, however their text ends.
const SEPARATOR: &str = "\n\n";

/// `opening`, a message a turn was sent, carrying when the turn began after
/// its own content. The time is a part of its own, opening with
/// [`SEPARATOR`] so that it stands apart from the content wherever a
/// provider is sent the message's text parts as one text.
pub fn stamped(opening: ChatMessage, began: DateTime<Utc>) -> ChatMessage {
    opening.with_text_part(stamp(began))
}

fn stamp(began: DateTime<Utc>) -> String {
    format!("{SEPARATOR}{}", turn_time_text(began))
}

/// `message` carrying the time `began` in place of any turn time it
/// carried.
pub fn restamped(message: ChatMessage, began: DateTime<Utc>) -> ChatMessage {
    message
        .without_parts(|part| turn_time_in(part).is_some())
        .with_text_part(stamp(began))
}

/// `history` with each user-role message from `first` on that does not
/// already carry it carrying the time the turn they were sent in began:
/// material handed down with a task as well as the task, as the history
/// rebuild dates every message stored with a turn.
pub fn turn_stamped(
    mut history: Vec<ChatMessage>,
    first: usize,
    began: DateTime<Utc>,
) -> Vec<ChatMessage> {
    let stamp = stamp(began);
    for message in history.iter_mut().skip(first) {
        let carries = message.content().last().is_some_and(
            |part| matches!(part, swage_core::ContentPart::Text { text } if *text == stamp),
        );
        let sent = message.role() == swage_core::Role::User && !message.carries_tool_result();
        if sent && !carries {
            *message = message.clone().with_text_part(stamp.clone());
        }
    }
    history
}

#[cfg(test)]
mod tests {
    use super::*;
    use swage_core::{ContentPart, Role};

    #[test]
    fn the_time_shown_is_not_earlier_than_its_full_precision_capture() {
        for instant in [
            "2026-10-16T13:42:57.123456789Z",
            "2026-10-16T23:59:59.999999999Z",
            "2026-10-16T13:42:57Z",
        ] {
            let captured = DateTime::parse_from_rfc3339(instant)
                .unwrap()
                .with_timezone(&Utc);
            let rendered = shown(captured);
            assert_eq!(rendered.timestamp_subsec_nanos(), 0);
            assert!(turn_time_text(captured).contains(&rendered.format("%H:%M:%S").to_string()));
            assert!(
                rendered >= captured,
                "rendered clock {rendered} precedes captured instant {captured}"
            );
            assert!(rendered - captured < chrono::Duration::seconds(1));
        }
    }

    #[test]
    fn the_time_follows_the_opening_messages_own_content() {
        let began = DateTime::parse_from_rfc3339("2026-10-16T13:42:57Z")
            .unwrap()
            .with_timezone(&Utc);
        let message = stamped(ChatMessage::new(Role::User, "Hello"), began);
        assert_eq!(
            message.content(),
            [
                ContentPart::Text {
                    text: "Hello".to_owned()
                },
                ContentPart::Text {
                    text: format!("{SEPARATOR}{}", turn_time_text(began))
                },
            ]
        );
        assert!(message.is_from_person());
        assert_eq!(turn_time_in(&message.content()[1]), Some(began));
        assert_eq!(turn_time_in(&message.content()[0]), None);
        let once = turn_stamped(vec![ChatMessage::new(Role::User, "Hello")], 0, began);
        assert_eq!(once[0].content(), message.content());
        assert_eq!(
            turn_stamped(once.clone(), 0, began)[0].content(),
            message.content()
        );
        let later = began + chrono::Duration::minutes(5);
        let retried = restamped(message, later);
        assert_eq!(retried.content().len(), 2);
        assert_eq!(turn_time_in(&retried.content()[1]), Some(later));
    }
}
