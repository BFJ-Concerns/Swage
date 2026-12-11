//! A conversation as any provider's adapter can send it, whichever models
//! wrote it. A conversation carried on by another model holds what the
//! earlier model's provider returned, in shapes and spellings the next
//! provider may refuse; these functions put it in the shapes every adapter
//! sends in its own provider's form.

use std::borrow::Cow;

use sha2::{Digest, Sha256};
use swage_core::{ChatMessage, Role, ToolReplayPart};

/// `messages` with every tool round in the replay shape: an assistant
/// message's tool calls as replayed calls after its text, and a tool-role
/// message as a user message replaying its result. Each adapter sends the
/// replay shape in its provider's own form, where the older shapes reach
/// some providers in a role they refuse or as plain text.
pub(crate) fn tool_rounds_replayed(messages: &[ChatMessage]) -> Cow<'_, [ChatMessage]> {
    let older_shape = |message: &ChatMessage| {
        message.tool_replay().is_none()
            && (message.role() == Role::Tool || message.tool_calls().is_some())
    };
    if !messages.iter().any(older_shape) {
        return Cow::Borrowed(messages);
    }
    Cow::Owned(
        messages
            .iter()
            .map(|message| {
                if !older_shape(message) {
                    return message.clone();
                }
                let replayed = if message.role() == Role::Tool {
                    ChatMessage::with_tool_replay(
                        Role::User,
                        vec![ToolReplayPart::ToolResult {
                            call_id: message.tool_call_id().unwrap_or_default().to_owned(),
                            content: message.text_content(),
                            is_error: false,
                            images: Vec::new(),
                        }],
                    )
                } else {
                    let text = message.text_content();
                    let parts = (!text.is_empty())
                        .then_some(ToolReplayPart::Text { text })
                        .into_iter()
                        .chain(message.tool_calls().into_iter().flatten().map(|call| {
                            ToolReplayPart::ToolCall {
                                call_id: call.call_id.clone(),
                                name: call.name.clone(),
                                arguments: call.arguments.clone(),
                            }
                        }))
                        .collect();
                    ChatMessage::with_tool_replay(message.role(), parts)
                };
                carry_over(message, replayed)
            })
            .collect(),
    )
}

/// The longest call id every adapter's provider takes: Chat Completions
/// refuses one over 40 characters.
const PORTABLE_CALL_ID_LENGTH: usize = 40;

/// `id` as a tool call's id every provider takes: letters, digits, `_` and
/// `-`, no more than 40 of them, which Anthropic and Chat Completions both
/// accept. An id already in that form is kept; any other is replaced by one
/// derived from it, the same each time, so a call and its result still
/// match and a later request repeats the earlier one's bytes. The SHA-256
/// digest is an identifier and guards nothing, so it stays SHA-256.
pub(crate) fn portable_call_id(id: &str) -> Cow<'_, str> {
    let portable = !id.is_empty()
        && id.len() <= PORTABLE_CALL_ID_LENGTH
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-');
    if portable {
        return Cow::Borrowed(id);
    }
    let digest = Sha256::digest(id.as_bytes());
    let hex: String = digest
        .iter()
        .take(16)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    Cow::Owned(format!("call_{hex}"))
}

/// `messages` with every tool call's id, and every result's, in the form
/// [`portable_call_id`] gives.
pub(crate) fn portable_call_ids(messages: &[ChatMessage]) -> Cow<'_, [ChatMessage]> {
    let carries_unportable = |message: &ChatMessage| {
        message
            .raised_call_ids()
            .chain(message.answered_call_ids())
            .any(|id| matches!(portable_call_id(id), Cow::Owned(_)))
    };
    if !messages.iter().any(carries_unportable) {
        return Cow::Borrowed(messages);
    }
    Cow::Owned(
        messages
            .iter()
            .map(|message| {
                if !carries_unportable(message) {
                    return message.clone();
                }
                let Some(replay) = message.tool_replay() else {
                    // Only the older shapes carry ids outside a replay, and
                    // each adapter is given the replay shape.
                    return message.clone();
                };
                let parts = replay
                    .iter()
                    .map(|part| match part {
                        ToolReplayPart::ToolCall {
                            call_id,
                            name,
                            arguments,
                        } => ToolReplayPart::ToolCall {
                            call_id: portable_call_id(call_id).into_owned(),
                            name: name.clone(),
                            arguments: arguments.clone(),
                        },
                        ToolReplayPart::ToolResult {
                            call_id,
                            content,
                            is_error,
                            images,
                        } => ToolReplayPart::ToolResult {
                            call_id: portable_call_id(call_id).into_owned(),
                            content: content.clone(),
                            is_error: *is_error,
                            images: images.clone(),
                        },
                        ToolReplayPart::Text { .. } => part.clone(),
                    })
                    .collect();
                carry_over(
                    message,
                    ChatMessage::with_tool_replay(message.role(), parts),
                )
            })
            .collect(),
    )
}

/// `replayed` carrying what else `message` holds besides its content.
fn carry_over(message: &ChatMessage, replayed: ChatMessage) -> ChatMessage {
    let replayed = replayed
        .with_reasoning(message.reasoning().to_vec())
        .with_supplied_reasoning(message.supplied_reasoning().map(ToOwned::to_owned));
    match message.name() {
        Some(name) => replayed.with_name(name),
        None => replayed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use swage_core::ToolCall;

    fn call(id: &str) -> ToolCall {
        ToolCall {
            call_id: id.to_owned(),
            name: "file_read".to_owned(),
            arguments: serde_json::json!({"path": "a"}),
        }
    }

    #[test]
    fn the_older_tool_shapes_become_a_replayed_round() {
        let messages = vec![
            ChatMessage::new(Role::User, "read a"),
            ChatMessage::assistant_tool_calls("Reading.", vec![call("c1")]),
            ChatMessage::tool_result("c1", "contents"),
        ];
        let replayed = tool_rounds_replayed(&messages);
        assert_eq!(replayed[0].text_content(), "read a");
        assert_eq!(
            replayed[1].tool_replay().unwrap(),
            [
                ToolReplayPart::Text {
                    text: "Reading.".to_owned()
                },
                ToolReplayPart::ToolCall {
                    call_id: "c1".to_owned(),
                    name: "file_read".to_owned(),
                    arguments: serde_json::json!({"path": "a"}),
                },
            ]
        );
        assert_eq!(replayed[2].role(), Role::User);
        assert_eq!(
            replayed[2].tool_replay().unwrap(),
            [ToolReplayPart::ToolResult {
                call_id: "c1".to_owned(),
                content: "contents".to_owned(),
                is_error: false,
                images: Vec::new(),
            }]
        );
    }

    #[test]
    fn a_conversation_in_the_replay_shape_is_left_as_it_is() {
        let messages = swage_core::tool::build_tool_round_messages(
            &[call("c1")],
            &[swage_core::ToolResult {
                call_id: "c1".to_owned(),
                content: "x".to_owned(),
                is_error: false,
            }],
            "",
        );
        assert!(matches!(tool_rounds_replayed(&messages), Cow::Borrowed(_)));
        assert!(matches!(portable_call_ids(&messages), Cow::Borrowed(_)));
    }

    #[test]
    fn an_id_another_provider_refuses_is_replaced_the_same_way_for_call_and_result() {
        assert_eq!(portable_call_id("toolu_01AbC-9"), "toolu_01AbC-9");
        for refused in [
            "functions.file_read:0",
            "swage-gemini-123e4567-e89b-12d3-a456-426614174000",
            "",
        ] {
            let portable = portable_call_id(refused);
            assert!(portable.len() <= PORTABLE_CALL_ID_LENGTH, "{portable}");
            assert!(
                portable
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_'),
                "{portable}"
            );
            assert_eq!(portable, portable_call_id(refused));
        }
        let messages = swage_core::tool::build_tool_round_messages(
            &[call("functions.file_read:0")],
            &[swage_core::ToolResult {
                call_id: "functions.file_read:0".to_owned(),
                content: "x".to_owned(),
                is_error: false,
            }],
            "",
        );
        let portable = portable_call_ids(&messages);
        let raised: Vec<&str> = portable[0].raised_call_ids().collect();
        let answered: Vec<&str> = portable[1].answered_call_ids().collect();
        assert_eq!(raised, answered);
        assert_eq!(raised, [portable_call_id("functions.file_read:0")]);
    }
}
