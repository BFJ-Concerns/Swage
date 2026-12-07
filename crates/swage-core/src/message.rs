//! Conversation message types with multimodal content support.
//!
//! Defines `ChatMessage`, `ContentPart`, `Role`, `ToolCall`, and
//! `sanitize_tool_messages` for representing conversation history across LLM
//! providers. Supports text and image content plus provider-neutral tool replay.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use swage_protocol::provider::message::ProviderMessage;
pub use swage_protocol::provider::message::{
    ContentPart, NativeReasoning, NativeReasoningFormat, Role, RoleParseError, ToolReplayPart,
};

/// A conversation message, with constructors for valid content and tool replay.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ChatMessage(ProviderMessage);

impl AsRef<ProviderMessage> for ChatMessage {
    fn as_ref(&self) -> &ProviderMessage {
        &self.0
    }
}

/// A message that arrived in its wire shape, as deserialising one admits
/// it: the constructors' rules are not re-checked.
impl From<ProviderMessage> for ChatMessage {
    fn from(message: ProviderMessage) -> Self {
        Self(message)
    }
}

/// A message a step hands on, as the host takes it: one in the
/// conversation's own shape, received and handed back as it came or changed
/// within that shape, or text the step wrote under a conversational role. A
/// tool result cannot be written as text, since it answers a call by the
/// call's id. A refusal reads after the message's position, as "message 3
/// is …".
pub fn step_message(
    message: swage_protocol::plugin::isolate::StepMessage,
) -> Result<ChatMessage, String> {
    use swage_protocol::plugin::isolate::StepMessage;
    match message {
        StepMessage::Whole(message) => Ok(ChatMessage::from(message)),
        StepMessage::Text {
            role: Role::Tool, ..
        } => Err(
            "is a tool result written as text: a tool result is returned in the \
             shape it was given in"
                .into(),
        ),
        StepMessage::Text { role, content } => Ok(ChatMessage::new(role, content)),
    }
}

/// [`step_message`] for a message a step returned as JSON.
pub fn step_message_value(message: &serde_json::Value) -> Result<ChatMessage, String> {
    let message = serde_json::from_value(message.clone()).map_err(|_| {
        "is neither a message in the conversation's shape nor text as { role, content }".to_owned()
    })?;
    step_message(message)
}

impl ChatMessage {
    /// Create a new text message with a generated UUID and current UTC timestamp.
    ///
    /// The `content` string is wrapped in a single `ContentPart::Text`.
    pub fn new(role: Role, content: impl Into<String>) -> Self {
        assert!(
            !matches!(role, Role::Tool),
            "tool messages must be built with ChatMessage::tool_result"
        );
        Self(ProviderMessage {
            id: Uuid::new_v4(),
            role,
            content: vec![ContentPart::Text {
                text: content.into(),
            }],
            created_at: Utc::now(),
            name: None,
            tool_call_id: None,
            tool_calls: None,
            tool_replay: None,
            reasoning: Vec::new(),
        })
    }

    /// Create a message with provider-neutral tool replay.
    pub fn with_tool_replay(role: Role, replay: Vec<ToolReplayPart>) -> Self {
        assert!(
            matches!(role, Role::Assistant | Role::User),
            "tool replay is only valid for assistant and user messages"
        );
        Self(ProviderMessage {
            id: Uuid::new_v4(),
            role,
            content: Vec::new(),
            created_at: Utc::now(),
            name: None,
            tool_call_id: None,
            tool_calls: None,
            tool_replay: Some(replay),
            reasoning: Vec::new(),
        })
    }

    /// Create a new message from explicit content parts, with a generated UUID
    /// and current UTC timestamp.
    ///
    /// Use this when constructing multimodal messages (e.g. text + image).
    pub fn new_parts(role: Role, content: Vec<ContentPart>) -> Self {
        assert!(
            !matches!(role, Role::Tool),
            "tool messages must be built with ChatMessage::tool_result"
        );
        Self(ProviderMessage {
            id: Uuid::new_v4(),
            role,
            content,
            created_at: Utc::now(),
            name: None,
            tool_call_id: None,
            tool_calls: None,
            tool_replay: None,
            reasoning: Vec::new(),
        })
    }

    /// Create an assistant message that requests tool calls.
    pub fn assistant_tool_calls(
        content: impl Into<String>,
        tool_calls: Vec<crate::tool::ToolCall>,
    ) -> Self {
        let content = content.into();
        Self(ProviderMessage {
            id: Uuid::new_v4(),
            role: Role::Assistant,
            content: if content.is_empty() {
                Vec::new()
            } else {
                vec![ContentPart::Text { text: content }]
            },
            created_at: Utc::now(),
            name: None,
            tool_call_id: None,
            tool_calls: Some(tool_calls),
            tool_replay: None,
            reasoning: Vec::new(),
        })
    }

    /// Create a tool-result message for a previously issued assistant tool call.
    pub fn tool_result(tool_call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Self(ProviderMessage {
            id: Uuid::new_v4(),
            role: Role::Tool,
            content: vec![ContentPart::Text {
                text: content.into(),
            }],
            created_at: Utc::now(),
            name: None,
            tool_call_id: Some(tool_call_id.into()),
            tool_calls: None,
            tool_replay: None,
            reasoning: Vec::new(),
        })
    }

    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.0.name = Some(name.into());
        self
    }

    pub fn id(&self) -> Uuid {
        self.0.id
    }

    pub fn role(&self) -> Role {
        self.0.role
    }

    pub fn content(&self) -> &[ContentPart] {
        &self.0.content
    }

    pub fn created_at(&self) -> DateTime<Utc> {
        self.0.created_at
    }

    pub fn name(&self) -> Option<&str> {
        self.0.name.as_deref()
    }

    pub fn tool_call_id(&self) -> Option<&str> {
        self.0.tool_call_id.as_deref()
    }

    pub fn tool_calls(&self) -> Option<&[crate::tool::ToolCall]> {
        self.0.tool_calls.as_deref()
    }

    pub fn tool_replay(&self) -> Option<&[ToolReplayPart]> {
        self.0.tool_replay.as_deref()
    }

    /// The reasoning that led to this message, as its provider returned it.
    pub fn reasoning(&self) -> &[NativeReasoning] {
        &self.0.reasoning
    }

    /// An estimate of the tokens the reasoning this message carries adds to
    /// a request that sends it back: a quarter of the length of its stored
    /// form. The reasoning is signed or encrypted, so its text cannot be
    /// tokenised; its stored form is at least as long as the text it holds,
    /// so the estimate errs towards compacting early rather than overflowing.
    pub fn reasoning_token_estimate(&self) -> usize {
        self.0
            .reasoning
            .iter()
            .map(|reasoning| reasoning.item.to_string().len() / 4)
            .sum()
    }

    /// This message with the reasoning that led to it, kept to be sent back
    /// to the model that produced it.
    #[must_use]
    pub fn with_reasoning(mut self, reasoning: Vec<NativeReasoning>) -> Self {
        self.0.reasoning = reasoning;
        self
    }

    /// Whether this message carries a tool's result, in either stored shape:
    /// a tool-role message answering a call id, or the user-role message a
    /// tool round's results are replayed in.
    /// Whether a person sent this message: a user-role message that is not
    /// a tool result replayed in that role. A conversation cut down to fit
    /// keeps from one on, so that it opens where a person spoke.
    pub fn is_from_person(&self) -> bool {
        self.0.role == Role::User && !self.carries_tool_result()
    }

    pub fn carries_tool_result(&self) -> bool {
        self.0.role == Role::Tool
            || self.0.tool_call_id.is_some()
            || self.0.tool_replay.as_deref().is_some_and(|parts| {
                parts
                    .iter()
                    .any(|part| matches!(part, ToolReplayPart::ToolResult { .. }))
            })
    }

    /// The ids of the tool calls this message raises, in either stored
    /// shape: an assistant message's calls, or the replayed parts of a tool
    /// round.
    pub fn raised_call_ids(&self) -> impl Iterator<Item = &str> {
        let calls = self
            .0
            .tool_calls
            .iter()
            .flatten()
            .map(|call| call.call_id.as_str());
        let replayed = self
            .0
            .tool_replay
            .iter()
            .flatten()
            .filter_map(|part| match part {
                ToolReplayPart::ToolCall { call_id, .. } => Some(call_id.as_str()),
                _ => None,
            });
        calls.chain(replayed)
    }

    /// The ids of the tool calls whose results this message carries, in
    /// either stored shape. A tool-role message with no call id answers none
    /// it could be matched to.
    pub fn answered_call_ids(&self) -> impl Iterator<Item = &str> {
        let answered = self.0.tool_call_id.as_deref().into_iter();
        let replayed = self
            .0
            .tool_replay
            .iter()
            .flatten()
            .filter_map(|part| match part {
                ToolReplayPart::ToolResult { call_id, .. } => Some(call_id.as_str()),
                _ => None,
            });
        answered.chain(replayed)
    }

    pub fn text_content(&self) -> String {
        self.0
            .content
            .iter()
            .filter_map(|part| match part {
                ContentPart::Text { text } => Some(text.as_str()),
                ContentPart::ImageUrl { .. } => None,
            })
            .collect::<Vec<_>>()
            .join("")
    }
}

/// A tool round a message list holds only half of.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IncompleteToolRound {
    /// A message carries a tool result whose call no earlier message raises.
    ResultWithoutCall {
        /// The position of the message carrying the result.
        position: usize,
        /// The id of the call it answers, where it names one.
        call_id: Option<String>,
    },
    /// A message raises a tool call whose result no later message carries.
    CallWithoutResult {
        /// The position of the message raising the call.
        position: usize,
        /// The id of the call.
        call_id: String,
    },
}

impl std::fmt::Display for IncompleteToolRound {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ResultWithoutCall {
                position,
                call_id: Some(call_id),
            } => write!(
                f,
                "message {position} is the result of tool call '{call_id}', which no earlier message raises"
            ),
            Self::ResultWithoutCall {
                position,
                call_id: None,
            } => write!(f, "message {position} is a tool result that names no call"),
            Self::CallWithoutResult { position, call_id } => write!(
                f,
                "message {position} raises tool call '{call_id}', whose result no later message carries"
            ),
        }
    }
}

/// The first half-held tool round in `messages`: a tool result whose call no
/// earlier message raises, or a tool call whose result no later message
/// carries, whichever comes first.
///
/// Providers refuse a request holding either, so a context that would hold
/// one is not sent.
pub fn incomplete_tool_round(messages: &[ChatMessage]) -> Option<IncompleteToolRound> {
    let mut raised = std::collections::HashSet::new();
    let mut answered_later: std::collections::HashMap<&str, usize> =
        std::collections::HashMap::new();
    for (position, message) in messages.iter().enumerate() {
        for call_id in message.answered_call_ids() {
            answered_later.insert(call_id, position);
        }
    }
    for (position, message) in messages.iter().enumerate() {
        for call_id in message.raised_call_ids() {
            raised.insert(call_id);
            if answered_later
                .get(call_id)
                .is_none_or(|&answered| answered < position)
            {
                return Some(IncompleteToolRound::CallWithoutResult {
                    position,
                    call_id: call_id.to_owned(),
                });
            }
        }
        if !message.carries_tool_result() {
            continue;
        }
        let mut answered = message.answered_call_ids().peekable();
        if answered.peek().is_none() {
            return Some(IncompleteToolRound::ResultWithoutCall {
                position,
                call_id: None,
            });
        }
        if let Some(call_id) = answered.find(|call_id| !raised.contains(*call_id)) {
            return Some(IncompleteToolRound::ResultWithoutCall {
                position,
                call_id: Some(call_id.to_owned()),
            });
        }
    }
    None
}

/// Ensures tool-result messages (Role::Tool) always follow a corresponding
/// tool-use message. Orphaned tool results — those whose `tool_call_id` does
/// not match any `ToolCall.call_id` in preceding assistant messages — are
/// removed.
///
/// This prevents provider errors caused by dangling tool results in the
/// conversation history (e.g. after message truncation or editing).
pub fn sanitize_tool_messages(messages: Vec<ChatMessage>) -> Vec<ChatMessage> {
    // Collect all tool-call IDs issued by assistant messages seen so far.
    let mut issued_call_ids = std::collections::HashSet::new();

    messages
        .into_iter()
        .filter(|message| {
            // Accumulate tool-call IDs from assistant messages before filtering.
            // We handle both branches explicitly because the borrow checker
            // prevents mutating the set inside a closure that also borrows the
            // message for the Role::Tool check.
            match message.0.role {
                Role::Assistant => {
                    if let Some(ref calls) = message.0.tool_calls {
                        for call in calls {
                            issued_call_ids.insert(call.call_id.clone());
                        }
                    }
                    true
                }
                Role::Tool => {
                    // Keep only if the tool_call_id matches a previously issued call.
                    message
                        .0
                        .tool_call_id
                        .as_ref()
                        .is_some_and(|id| issued_call_ids.contains(id))
                }
                _ => true,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(call_id: &str) -> crate::tool::ToolCall {
        crate::tool::ToolCall {
            call_id: call_id.into(),
            name: "file_list".into(),
            arguments: serde_json::json!({}),
        }
    }

    #[test]
    fn a_tool_result_after_its_call_is_answered() {
        let messages = vec![
            ChatMessage::new(Role::User, "list the files"),
            ChatMessage::assistant_tool_calls("", vec![call("c1"), call("c2")]),
            ChatMessage::tool_result("c1", "a.txt"),
            ChatMessage::tool_result("c2", "b.txt"),
        ];
        assert_eq!(incomplete_tool_round(&messages), None);
    }

    #[test]
    fn a_tool_call_whose_result_was_cut_is_found() {
        let messages = vec![
            ChatMessage::new(Role::User, "list the files"),
            ChatMessage::assistant_tool_calls("", vec![call("c1"), call("c2")]),
            ChatMessage::tool_result("c1", "a.txt"),
        ];
        assert_eq!(
            incomplete_tool_round(&messages),
            Some(IncompleteToolRound::CallWithoutResult {
                position: 1,
                call_id: "c2".to_owned(),
            })
        );
    }

    #[test]
    fn a_tool_result_whose_call_was_cut_is_found() {
        let messages = vec![
            ChatMessage::tool_result("c1", "a.txt"),
            ChatMessage::new(Role::Assistant, "done"),
        ];
        assert_eq!(
            incomplete_tool_round(&messages),
            Some(IncompleteToolRound::ResultWithoutCall {
                position: 0,
                call_id: Some("c1".to_owned()),
            })
        );
    }

    // -- Construction ----------------------------------------------------------

    #[test]
    fn new_creates_text_message_with_id_and_timestamp() {
        let msg = ChatMessage::new(Role::User, "hello");
        assert_eq!(msg.0.role, Role::User);
        assert_eq!(
            msg.0.content,
            vec![ContentPart::Text {
                text: "hello".into()
            }]
        );
        // id should be a non-nil UUID
        assert_ne!(msg.0.id, Uuid::nil());
        // created_at should be recent (within last 5 seconds)
        let age = Utc::now() - msg.0.created_at;
        assert!(age.num_seconds() < 5);
    }

    #[test]
    fn new_has_no_optional_fields() {
        let msg = ChatMessage::new(Role::Assistant, "hi");
        assert!(msg.0.name.is_none());
        assert!(msg.0.tool_call_id.is_none());
        assert!(msg.0.tool_calls.is_none());
    }

    #[test]
    fn new_parts_creates_multimodal_message() {
        let parts = vec![
            ContentPart::Text {
                text: "Look at this:".into(),
            },
            ContentPart::ImageUrl {
                url: "https://example.com/photo.jpg".into(),
            },
        ];
        let msg = ChatMessage::new_parts(Role::User, parts.clone());
        assert_eq!(msg.0.content, parts);
        assert_ne!(msg.0.id, Uuid::nil());
        let age = Utc::now() - msg.0.created_at;
        assert!(age.num_seconds() < 5);
    }

    #[test]
    fn with_tool_replay_sets_canonical_replay_without_compatibility_blocks() {
        let replay = vec![ToolReplayPart::ToolCall {
            call_id: "call_1".into(),
            name: "echo".into(),
            arguments: serde_json::json!({"text": "hi"}),
        }];

        let msg = ChatMessage::with_tool_replay(Role::Assistant, replay.clone());

        assert_eq!(msg.0.role, Role::Assistant);
        assert!(msg.0.content.is_empty());
        assert_eq!(msg.0.tool_replay, Some(replay));
    }

    // -- Serialisation round-trip ---------------------------------------------

    #[test]
    fn role_serialises_lowercase() {
        assert_eq!(serde_json::to_string(&Role::System).unwrap(), "\"system\"");
        assert_eq!(serde_json::to_string(&Role::User).unwrap(), "\"user\"");
        assert_eq!(
            serde_json::to_string(&Role::Assistant).unwrap(),
            "\"assistant\""
        );
        assert_eq!(serde_json::to_string(&Role::Tool).unwrap(), "\"tool\"");
    }

    #[test]
    fn role_display_lowercase() {
        assert_eq!(Role::User.to_string(), "user");
        assert_eq!(Role::Assistant.to_string(), "assistant");
        assert_eq!(Role::System.to_string(), "system");
        assert_eq!(Role::Tool.to_string(), "tool");
    }

    #[test]
    fn role_from_str_rejects_unknown_role() {
        let error = "moderator"
            .parse::<Role>()
            .expect_err("unknown role should fail");
        assert_eq!(error.to_string(), "unknown chat role: moderator");
    }

    #[test]
    fn chat_message_roundtrips_through_json() {
        let original = ChatMessage::new_parts(
            Role::User,
            vec![
                ContentPart::Text {
                    text: "What is this?".into(),
                },
                ContentPart::ImageUrl {
                    url: "https://example.com/img.png".into(),
                },
            ],
        );
        let original = original.with_name("alice");

        let json = serde_json::to_string(&original).unwrap();
        let restored: ChatMessage = serde_json::from_str(&json).unwrap();

        assert_eq!(restored.role(), Role::User);
        assert_eq!(restored.content().len(), 2);
        assert_eq!(restored.name(), Some("alice"));
        assert!(restored.tool_call_id().is_none());
        assert!(restored.tool_calls().is_none());
    }

    #[test]
    fn optional_fields_omitted_from_json_when_none() {
        let msg = ChatMessage::new(Role::User, "hi");

        let json = serde_json::to_string(&msg).unwrap();
        assert!(!json.contains("\"name\""));
        assert!(!json.contains("tool_call_id"));
        assert!(!json.contains("tool_calls"));
        assert!(!json.contains("tool_replay"));
    }

    #[test]
    fn chat_message_with_tool_calls_roundtrips() {
        let mut msg = ChatMessage::new(Role::Assistant, "");
        msg.0.content = Vec::new();
        msg.0.tool_calls = Some(vec![crate::tool::ToolCall {
            call_id: "call_abc".into(),
            name: "search".into(),
            arguments: serde_json::json!({"query": "rust"}),
        }]);

        let json = serde_json::to_string(&msg).unwrap();
        let restored: ChatMessage = serde_json::from_str(&json).unwrap();

        let calls = restored.tool_calls().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].call_id, "call_abc");
    }

    #[test]
    fn chat_message_serde_round_trip() {
        let msg = ChatMessage::new(Role::Assistant, "world");
        let json = serde_json::to_string(&msg).unwrap();
        let decoded: ChatMessage = serde_json::from_str(&json).unwrap();
        assert_eq!(msg, decoded);
    }

    #[test]
    fn chat_message_with_tool_replay_serde_round_trip() {
        let replay = vec![
            ToolReplayPart::Text {
                text: "Running a tool.".into(),
            },
            ToolReplayPart::ToolCall {
                call_id: "call_1".into(),
                name: "echo".into(),
                arguments: serde_json::json!({"text": "hi"}),
            },
        ];
        let msg = ChatMessage::with_tool_replay(Role::Assistant, replay);

        let json = serde_json::to_string(&msg).unwrap();
        assert!(json.contains("tool_replay"));
        let decoded: ChatMessage = serde_json::from_str(&json).unwrap();

        assert_eq!(msg, decoded);
    }

    #[test]
    fn chat_message_deserialises_from_legacy_json_without_tool_replay() {
        // JSON produced before tool_replay existed must still deserialise.
        let json = r#"{"id":"00000000-0000-0000-0000-000000000001","role":"user","content":[{"type":"text","text":"hi"}],"created_at":"2024-01-01T00:00:00Z"}"#;
        let msg: ChatMessage = serde_json::from_str(json).unwrap();
        assert_eq!(msg.0.content, vec![ContentPart::Text { text: "hi".into() }]);
        assert!(msg.0.tool_replay.is_none());
    }

    // -- sanitize_tool_messages -----------------------------------------------

    #[test]
    fn sanitize_removes_orphaned_tool_result() {
        let messages = vec![
            ChatMessage::new(Role::User, "hello"),
            // Orphan: no preceding assistant message issued call_999
            ChatMessage::tool_result("call_999", "result"),
        ];

        let sanitized = sanitize_tool_messages(messages);
        assert_eq!(sanitized.len(), 1);
        assert_eq!(sanitized[0].role(), Role::User);
    }

    #[test]
    fn sanitize_keeps_valid_tool_result() {
        let assistant_msg = ChatMessage::assistant_tool_calls(
            "",
            vec![crate::tool::ToolCall {
                call_id: "call_1".into(),
                name: "search".into(),
                arguments: serde_json::json!({}),
            }],
        );
        let tool_msg = ChatMessage::tool_result("call_1", "found it");

        let sanitized = sanitize_tool_messages(vec![assistant_msg, tool_msg]);
        assert_eq!(sanitized.len(), 2);
        assert_eq!(sanitized[1].role(), Role::Tool);
    }

    #[test]
    fn sanitize_removes_tool_result_without_tool_call_id() {
        // A Tool message with no tool_call_id is always orphaned.
        let messages = vec![
            serde_json::from_value(serde_json::json!({
                "id": "00000000-0000-0000-0000-000000000001",
                "role": "tool",
                "content": [{ "type": "text", "text": "stray" }],
                "created_at": "2024-01-01T00:00:00Z"
            }))
            .expect("legacy malformed tool message should deserialize"),
        ];
        let sanitized = sanitize_tool_messages(messages);
        assert!(sanitized.is_empty());
    }

    #[test]
    fn sanitize_preserves_non_tool_messages() {
        let messages = vec![
            ChatMessage::new(Role::System, "system prompt"),
            ChatMessage::new(Role::User, "hi"),
            ChatMessage::new(Role::Assistant, "hello"),
        ];
        let sanitized = sanitize_tool_messages(messages);
        assert_eq!(sanitized.len(), 3);
    }

    #[test]
    fn sanitize_handles_mixed_valid_and_orphaned_tool_results() {
        let assistant_msg = ChatMessage::assistant_tool_calls(
            "",
            vec![crate::tool::ToolCall {
                call_id: "call_a".into(),
                name: "tool_a".into(),
                arguments: serde_json::json!({}),
            }],
        );
        // Valid — matches call_a
        let valid_tool = ChatMessage::tool_result("call_a", "result a");
        // Orphan — call_b was never issued
        let orphaned_tool = ChatMessage::tool_result("call_b", "result b");

        let sanitized = sanitize_tool_messages(vec![assistant_msg, valid_tool, orphaned_tool]);
        assert_eq!(sanitized.len(), 2);
        assert_eq!(sanitized[0].role(), Role::Assistant);
        assert_eq!(sanitized[1].role(), Role::Tool);
        assert_eq!(sanitized[1].tool_call_id(), Some("call_a"));
    }
}
