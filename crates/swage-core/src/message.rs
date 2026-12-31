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
    ToolResultImage,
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
/// within that shape, or text the step wrote under a conversational role.
/// Reasoning is supplied only for what the model said, and never beside the
/// model's own reasoning for the same message, which a provider would read
/// as one account. Empty supplied reasoning is none. Whether a user message
/// is delivered material ([`ChatMessage::is_delivered`]) is as the step
/// says, in either shape: a message handed back keeps the mark it came
/// with, and the step alone knows whether text it wrote is someone's
/// message to the agent. The mark is taken on a user message only. A
/// refusal reads after the message's position, as "message 3 is …".
pub fn step_message(
    message: swage_protocol::plugin::isolate::StepMessage,
) -> Result<ChatMessage, String> {
    use swage_protocol::plugin::isolate::StepMessage;
    let mut message = match message {
        StepMessage::Whole(message) => ChatMessage::from(message),
        StepMessage::Text {
            role,
            content,
            supplied_reasoning,
            delivered,
        } => {
            let mut message =
                ChatMessage::new(role.into(), content).with_supplied_reasoning(supplied_reasoning);
            message.0.delivered = delivered;
            message
        }
    };
    if message.0.delivered && message.role() != Role::User {
        return Err(format!(
            "is a {} message marked as delivered: only a user message is delivered material",
            message.role()
        ));
    }
    if message
        .0
        .supplied_reasoning
        .as_deref()
        .is_some_and(|text| text.trim().is_empty())
    {
        message.0.supplied_reasoning = None;
    }
    if message.0.supplied_reasoning.is_some() {
        if message.role() != Role::Assistant {
            return Err(format!(
                "is a {} message with supplied reasoning: reasoning is supplied only \
                 on an assistant message",
                message.role()
            ));
        }
        if !message.reasoning().is_empty() {
            return Err(BESIDE_OWN_REASONING.to_owned());
        }
    }
    Ok(message)
}

/// Whether a message a step returned, as JSON, carries a tool's result: a
/// `tool` message, or a result in its tool replay.
fn carries_tool_result(message: &serde_json::Value) -> bool {
    message.get("role").and_then(serde_json::Value::as_str) == Some("tool")
        || message
            .get("tool_replay")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|parts| {
                parts.iter().any(|part| {
                    part.get("type").and_then(serde_json::Value::as_str) == Some("tool_result")
                })
            })
}

/// What a message carrying supplied reasoning beside the model's own is told.
const BESIDE_OWN_REASONING: &str = "carries the model's own reasoning beside supplied \
     reasoning: clear `reasoning` to supply reasoning in its place";

/// [`step_message`] for a message a step returned as JSON, refused by what
/// it lacks where that can be named: a tool result without the `id` it was
/// given, or `supplied_reasoning` that is not text. Text written as
/// `{ role, content }` that keeps the model's own `reasoning` beside
/// supplied reasoning is refused, as the conversation's shape is.
pub fn step_message_value(message: &serde_json::Value) -> Result<ChatMessage, String> {
    use serde_json::Value;
    let parsed: swage_protocol::plugin::isolate::StepMessage =
        serde_json::from_value(message.clone()).map_err(|_| {
            let supplied = message.get("supplied_reasoning");
            if supplied.is_some_and(|value| !value.is_string() && !value.is_null()) {
                "has `supplied_reasoning` that is not text: supplied reasoning is a string"
                    .to_owned()
            } else if carries_tool_result(message) && message.get("id").is_none() {
                if message.get("content").is_some_and(Value::is_string)
                    && message.get("tool_replay").is_none()
                {
                    "is a tool result written as text: a tool result is returned in the \
                     shape it was given in"
                        .to_owned()
                } else {
                    "is a tool result without its `id`: a tool result is returned with \
                     the `id` it was given"
                        .to_owned()
                }
            } else {
                "is neither a message in the conversation's shape nor text as { role, content }"
                    .to_owned()
            }
        })?;
    let keeps_own_reasoning = message
        .get("reasoning")
        .is_some_and(|reasoning| match reasoning {
            Value::Null => false,
            Value::Array(items) => !items.is_empty(),
            _ => true,
        });
    if let swage_protocol::plugin::isolate::StepMessage::Text {
        supplied_reasoning: Some(supplied),
        ..
    } = &parsed
        && keeps_own_reasoning
        && !supplied.trim().is_empty()
    {
        return Err(BESIDE_OWN_REASONING.to_owned());
    }
    step_message(parsed)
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
            supplied_reasoning: None,
            delivered: false,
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
            supplied_reasoning: None,
            delivered: false,
        })
    }

    /// Create a new message from explicit content parts, with a generated UUID
    /// and current UTC timestamp.
    ///
    /// Use this when constructing multimodal messages (e.g. text + image).
    pub fn new_parts(role: Role, content: Vec<ContentPart>) -> Self {
        Self::recorded_parts(Uuid::new_v4(), Utc::now(), role, content)
    }

    /// Rebuild a message with the identity and time its source recorded.
    pub fn recorded_parts(
        id: Uuid,
        created_at: DateTime<Utc>,
        role: Role,
        content: Vec<ContentPart>,
    ) -> Self {
        assert!(
            !matches!(role, Role::Tool),
            "tool messages must be built with ChatMessage::tool_result"
        );
        Self(ProviderMessage {
            id,
            role,
            content,
            created_at,
            name: None,
            tool_call_id: None,
            tool_calls: None,
            tool_replay: None,
            reasoning: Vec::new(),
            supplied_reasoning: None,
            delivered: false,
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
            supplied_reasoning: None,
            delivered: false,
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
            supplied_reasoning: None,
            delivered: false,
        })
    }

    /// This message without the content parts `drop` picks out.
    #[must_use]
    pub fn without_parts(mut self, drop: impl Fn(&ContentPart) -> bool) -> Self {
        self.0.content.retain(|part| !drop(part));
        self
    }

    /// This message with `text` as a further part after its content.
    pub fn with_text_part(mut self, text: impl Into<String>) -> Self {
        self.0.content.push(ContentPart::Text { text: text.into() });
        self
    }

    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.0.name = Some(name.into());
        self
    }

    /// Keep the source row's identity across live delivery and history replay.
    pub fn with_record_id(mut self, id: Uuid) -> Self {
        self.0.id = id;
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

    /// This message with the content of each tool result for which `replace`,
    /// given the result's call id, returns another.
    pub fn with_result_contents(mut self, mut replace: impl FnMut(&str) -> Option<String>) -> Self {
        for part in self.0.tool_replay.iter_mut().flatten() {
            if let ToolReplayPart::ToolResult {
                call_id, content, ..
            } = part
                && let Some(replacement) = replace(call_id)
            {
                *content = replacement;
            }
        }
        self
    }

    /// This message's content, open to change.
    pub(crate) fn content_mut(&mut self) -> &mut Vec<ContentPart> {
        &mut self.0.content
    }

    /// The text and images of each tool result this message carries, oldest
    /// first, open to change.
    pub(crate) fn tool_results_mut(
        &mut self,
    ) -> impl DoubleEndedIterator<
        Item = (
            &mut String,
            &mut Vec<swage_protocol::provider::message::ToolResultImage>,
        ),
    > {
        self.0
            .tool_replay
            .iter_mut()
            .flatten()
            .filter_map(|part| match part {
                ToolReplayPart::ToolResult {
                    content, images, ..
                } => Some((content, images)),
                _ => None,
            })
    }

    /// The images of this message's `position`th tool result, where it
    /// carries that many.
    pub(crate) fn result_images_at_mut(
        &mut self,
        position: usize,
    ) -> Option<&mut Vec<swage_protocol::provider::message::ToolResultImage>> {
        self.0
            .tool_replay
            .iter_mut()
            .flatten()
            .filter_map(|part| match part {
                ToolReplayPart::ToolResult { images, .. } => Some(images),
                _ => None,
            })
            .nth(position)
    }

    /// The images of the result of tool call `call_id`, where this message
    /// carries that result.
    pub(crate) fn result_images_of_mut(
        &mut self,
        call_id: &str,
    ) -> Option<&mut Vec<swage_protocol::provider::message::ToolResultImage>> {
        self.0
            .tool_replay
            .iter_mut()
            .flatten()
            .find_map(|part| match part {
                ToolReplayPart::ToolResult {
                    call_id: answered,
                    images,
                    ..
                } if answered == call_id => Some(images),
                _ => None,
            })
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
            .sum::<usize>()
    }

    /// An estimate of the tokens the reasoning a step supplied for this
    /// message adds to a request to a model that accepts it: a quarter of
    /// its text's length. A model that does not accept it is sent none.
    pub fn supplied_reasoning_token_estimate(&self) -> usize {
        self.0
            .supplied_reasoning
            .as_ref()
            .map_or(0, |text| text.len() / 4)
    }

    /// Reasoning a step supplied for this message, to be sent where the
    /// model accepts supplied reasoning.
    pub fn supplied_reasoning(&self) -> Option<&str> {
        self.0.supplied_reasoning.as_deref()
    }

    /// This message with `reasoning` supplied for it.
    #[must_use]
    pub fn with_supplied_reasoning(mut self, reasoning: Option<String>) -> Self {
        self.0.supplied_reasoning = reasoning;
        self
    }

    /// This message with the reasoning that led to it, kept to be sent back
    /// to the model that produced it.
    #[must_use]
    pub fn with_reasoning(mut self, reasoning: Vec<NativeReasoning>) -> Self {
        self.0.reasoning = reasoning;
        self
    }

    /// Whether this user-role message is material delivered to the agent — a
    /// delegated agent's result, a notice from the platform — and not
    /// someone's message to it. The role cannot say so, since a provider
    /// accepts such material on no other. Whoever builds a user-role
    /// message from a record of how it arrived marks it
    /// ([`with_delivered`](Self::with_delivered)); no provider is sent the
    /// mark.
    pub fn is_delivered(&self) -> bool {
        self.0.delivered
    }

    /// This message, marked or not as delivered material
    /// ([`is_delivered`](Self::is_delivered)). Only a user-role message
    /// takes the mark: every other role already says who its message is
    /// from, so one under another role stays unmarked.
    #[must_use]
    pub fn with_delivered(mut self, delivered: bool) -> Self {
        self.0.delivered = delivered && self.0.role == Role::User;
        self
    }

    /// Whether a person sent this message: a user-role message that is
    /// neither a tool result replayed in that role nor delivered material
    /// ([`is_delivered`](Self::is_delivered)). A conversation cut down to
    /// fit keeps from one on, so that it opens where a person spoke.
    pub fn is_from_person(&self) -> bool {
        self.0.role == Role::User && !self.carries_tool_result() && !self.0.delivered
    }

    /// Whether this message carries a tool's result, in either stored shape:
    /// a tool-role message answering a call id, or the user-role message a
    /// tool round's results are replayed in.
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

    /// A user-role message says whether it is delivered material, and one
    /// that is was not sent by a person. The mark crosses to a step and
    /// back in either shape a step returns, and no other role takes it.
    #[test]
    fn delivered_material_is_marked_on_a_user_message_only() {
        let request = ChatMessage::new(Role::User, "Summarise the report.");
        assert!(request.is_from_person());
        assert!(
            serde_json::to_value(&request)
                .expect("a message")
                .get("delivered")
                .is_none()
        );

        let result =
            ChatMessage::new(Role::User, "The report runs to nine pages.").with_delivered(true);
        assert!(result.is_delivered());
        assert!(!result.is_from_person());

        let handed = serde_json::to_value(&result).expect("a message");
        assert_eq!(handed["delivered"], true);
        let returned = step_message_value(&handed).expect("a whole delivered message");
        assert_eq!(returned, result);

        let written = step_message_value(&serde_json::json!({
            "role": "user",
            "content": "Reference: the style guide.",
            "delivered": true,
        }))
        .expect("delivered text");
        assert!(written.is_delivered());
        let asked = step_message_value(&serde_json::json!({
            "role": "user",
            "content": "Go on.",
        }))
        .expect("a request as text");
        assert!(asked.is_from_person());

        let reply = ChatMessage::new(Role::Assistant, "Done.").with_delivered(true);
        assert!(!reply.is_delivered());
        let refusal = step_message_value(&serde_json::json!({
            "role": "assistant",
            "content": "Done.",
            "delivered": true,
        }))
        .expect_err("a delivered assistant message");
        assert!(refusal.contains("only a user message"), "{refusal}");
    }

    /// Reasoning a step supplies rides on the assistant message it is for,
    /// in either of the shapes a step returns; it is refused on any other
    /// message, and beside the model's own reasoning for the same message.
    #[test]
    fn supplied_reasoning_is_taken_only_on_an_assistant_message_of_its_own() {
        let written = step_message_value(&serde_json::json!({
            "role": "assistant",
            "content": "The file is short.",
            "supplied_reasoning": "It has three lines, so it is short.",
        }))
        .expect("text with supplied reasoning");
        assert_eq!(written.role(), Role::Assistant);
        assert_eq!(
            written.supplied_reasoning(),
            Some("It has three lines, so it is short.")
        );

        let whole = ChatMessage::new(Role::Assistant, "Done.")
            .with_supplied_reasoning(Some("Checked twice.".into()));
        let returned = step_message_value(&serde_json::to_value(&whole).expect("a message"))
            .expect("a whole message with supplied reasoning");
        assert_eq!(returned, whole);

        let refusal = step_message_value(&serde_json::json!({
            "role": "user",
            "content": "Go on.",
            "supplied_reasoning": "The person wants more.",
        }))
        .expect_err("supplied reasoning on a user message");
        assert!(
            refusal.contains("only on an assistant message"),
            "{refusal}"
        );

        let own = ChatMessage::new(Role::Assistant, "Done.")
            .with_reasoning(vec![NativeReasoning {
                format: NativeReasoningFormat::AnthropicMessages,
                provider: "house".into(),
                model: "claude-test".into(),
                item: serde_json::json!({ "type": "thinking", "thinking": "…", "signature": "s" }),
            }])
            .with_supplied_reasoning(Some("Checked twice.".into()));
        let refusal = step_message_value(&serde_json::to_value(&own).expect("a message"))
            .expect_err("supplied reasoning beside the model's own");
        assert!(refusal.contains("clear `reasoning`"), "{refusal}");

        let blank = step_message_value(&serde_json::json!({
            "role": "assistant",
            "content": "Done.",
            "supplied_reasoning": "  ",
        }))
        .expect("blank supplied reasoning");
        assert_eq!(blank.supplied_reasoning(), None);

        // Written as text, a message that keeps the model's own reasoning
        // is refused as the conversation's shape is, not taken without it.
        let refusal = step_message_value(&serde_json::json!({
            "role": "assistant",
            "content": "Done.",
            "reasoning": [{ "format": "anthropic_messages", "provider": "house", "model": "m", "item": {} }],
            "supplied_reasoning": "Checked twice.",
        }))
        .expect_err("text keeping the model's own reasoning beside supplied reasoning");
        assert!(refusal.contains("clear `reasoning`"), "{refusal}");

        // Supplied reasoning that is not text is told so.
        let refusal = step_message_value(&serde_json::json!({
            "role": "assistant",
            "content": "Done.",
            "supplied_reasoning": { "steps": ["one"] },
        }))
        .expect_err("supplied reasoning that is not text");
        assert!(
            refusal.starts_with("has `supplied_reasoning` that is not text"),
            "{refusal}"
        );
    }

    /// Text is written under the conversational roles alone: a tool result
    /// written as text is refused by name, not as a shape not understood.
    #[test]
    fn a_tool_result_written_as_text_is_refused_by_name() {
        let refusal = step_message_value(&serde_json::json!({
            "role": "tool",
            "content": "a result",
        }))
        .expect_err("a tool result written as text");
        assert!(
            refusal.starts_with("is a tool result written as text"),
            "{refusal}"
        );
    }
}
