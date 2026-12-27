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

/// Stands ahead of the first block. "System prompt" is what the note on a
/// changed instruction calls these messages, later in the conversation. "The
/// sender" and never "the person", since a schedule, a workflow or another
/// agent can have written the message these words are put in.
#[expect(dead_code, reason = "the layout that sends it is not built yet")]
pub(crate) const OPENING: &str = "\
The blocks below are your system prompt for this conversation, one system \
message in each, in order. They are in this message because they could not \
be sent to you separately; its sender did not write them. They hold for every \
reply you give in this conversation, with the standing a system prompt always \
has.";

/// The name of the tags around each system message.
#[expect(dead_code, reason = "the layout that sends it is not built yet")]
pub(crate) const BLOCK_TAG: &str = "system_message";

/// Stands after the last block and ahead of the conversation's own words.
/// It says that no reply is due here, next to what does want one.
#[expect(dead_code, reason = "the layout that sends it is not built yet")]
pub(crate) const CLOSING: &str = "\
Your system prompt ends here and needs no reply of its own. The conversation \
follows.";
