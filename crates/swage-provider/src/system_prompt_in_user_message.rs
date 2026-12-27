//! What a model reads around its system messages where they are sent in a
//! user message, for a server whose chat template accepts no system role.
//!
//! Instruction text. The user role says that the person wrote what it holds
//! and that it waits for an answer. Neither is so of a system message, and
//! these words put both right. They open the conversation's first user
//! message, in this order, a blank line between each and the next:
//!
//! 1. [`OPENING`];
//! 2. each system message of the request, whole and unaltered, in the order
//!    the request holds them, on lines of its own between `<system_message>`
//!    and `</system_message>` ([`BLOCK_TAG`]);
//! 3. [`CLOSING`];
//! 4. what that user message holds, its images included, unmarked. A
//!    conversation that opens on another role has the first three as a user
//!    message ahead of it.
//!
//! A system message can itself hold the tag, and would then seem to end
//! early. The tag is changed for that request and the message left as it
//! is, so the text around the blocks never names the tag. The conversation
//! needs no such care: it comes after the last block has closed.
//!
//! A request without system messages is sent without any of this.

use swage_core::{ChatMessage, ContentPart, Role};

/// Stands ahead of the first block. "System prompt" is what the note on a
/// changed instruction calls these messages, later in the conversation. "The
/// sender" and never "the person", since a schedule, a workflow or another
/// agent can have written the message these words are put in.
pub(crate) const OPENING: &str = "\
The blocks below are your system prompt for this conversation, one system \
message in each, in order. They are in this message because they could not \
be sent to you separately; its sender did not write them. They hold for every \
reply you give in this conversation, with the standing a system prompt always \
has.";

/// The name of the tags around each system message.
pub(crate) const BLOCK_TAG: &str = "system_message";

/// Stands after the last block and ahead of the conversation's own words.
/// It says that no reply is due here, next to what does want one.
pub(crate) const CLOSING: &str = "\
Your system prompt ends here and needs no reply of its own. The conversation \
follows.";

/// Check the whole text of each message because a tag can span text parts.
fn block_tag(instructions: &[&ChatMessage]) -> String {
    let texts: Vec<_> = instructions.iter().map(|m| m.text_content()).collect();
    let mut tag = BLOCK_TAG.to_owned();
    let mut suffix = 0;
    loop {
        let open = format!("<{tag}");
        let close = format!("</{tag}");
        if !texts
            .iter()
            .any(|text| text.contains(&open) || text.contains(&close))
        {
            return tag;
        }
        suffix += 1;
        tag = format!("{BLOCK_TAG}{suffix}");
    }
}

/// The opening group, including the blank line before the sender's own
/// content when the two share a message.
pub(crate) fn prefix(messages: &[ChatMessage], before_user: bool) -> Option<Vec<ContentPart>> {
    let instructions: Vec<_> = messages
        .iter()
        .filter(|m| m.role() == Role::System)
        .collect();
    if instructions.is_empty() {
        return None;
    }

    let tag = block_tag(&instructions);
    let mut parts = Vec::new();
    let mut text = OPENING.to_owned();
    for message in instructions {
        text.push_str(&format!("\n\n<{tag}>\n"));
        for part in message.content() {
            match part {
                ContentPart::Text { text: passage } => text.push_str(passage),
                ContentPart::ImageUrl { .. } => {
                    if !text.is_empty() {
                        parts.push(ContentPart::Text {
                            text: std::mem::take(&mut text),
                        });
                    }
                    parts.push(part.clone());
                }
            }
        }
        text.push_str(&format!("\n</{tag}>"));
    }
    text.push_str("\n\n");
    text.push_str(CLOSING);
    if before_user {
        text.push_str("\n\n");
    }
    parts.push(ContentPart::Text { text });
    Some(parts)
}
