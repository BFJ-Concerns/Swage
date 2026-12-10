//! The time a turn began, carried on the message that opened it.
//!
//! The time is part of what each turn adds to a conversation rather than of
//! the standing context ahead of it: a later turn sends the earlier turns
//! exactly as they were sent, each with the time it began, so the part of
//! the request a provider caches is the same from one turn to the next.

use chrono::{DateTime, Utc};
use swage_core::ChatMessage;

/// The words that tell the model when a turn began.
pub fn turn_time_text(began: DateTime<Utc>) -> String {
    // Seconds-only formatting must not put the clock before its capture.
    let shown = if began.timestamp_subsec_nanos() == 0 {
        began
    } else {
        began + chrono::Duration::seconds(1)
    };
    format!("Current time: {}", shown.format("%Y-%m-%d %H:%M:%S UTC"))
}

/// `opening`, the message a turn opened with, carrying when the turn began
/// after its own content. The time is a part of its own, set apart from
/// the content by a blank line wherever a provider is sent the message's
/// text parts as one text.
pub fn stamped(opening: ChatMessage, began: DateTime<Utc>) -> ChatMessage {
    opening.with_text_part(stamp(began))
}

fn stamp(began: DateTime<Utc>) -> String {
    format!("\n\n{}", turn_time_text(began))
}

/// `history` with its last message, where that is a person's message that
/// does not already carry it, carrying the time the turn it opens began.
pub fn opening_stamped(mut history: Vec<ChatMessage>, began: DateTime<Utc>) -> Vec<ChatMessage> {
    let stamp = stamp(began);
    let Some(opening) = history.pop() else {
        return history;
    };
    let carries = opening.content().last().is_some_and(
        |part| matches!(part, swage_core::ContentPart::Text { text } if *text == stamp),
    );
    history.push(if opening.is_from_person() && !carries {
        opening.with_text_part(stamp)
    } else {
        opening
    });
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
            let text = turn_time_text(captured);
            let rendered = chrono::NaiveDateTime::parse_from_str(
                text.trim_start_matches("Current time: "),
                "%Y-%m-%d %H:%M:%S UTC",
            )
            .unwrap()
            .and_utc();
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
                    text: format!("\n\n{}", turn_time_text(began))
                },
            ]
        );
        assert!(message.is_from_person());
        let once = opening_stamped(vec![ChatMessage::new(Role::User, "Hello")], began);
        assert_eq!(once[0].content(), message.content());
        assert_eq!(
            opening_stamped(once.clone(), began)[0].content(),
            message.content()
        );
    }
}
