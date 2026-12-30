//! Tool types shared across the Swage platform.
//!
//! Defines the contract between the tool system, provider layer, storage, and
//! gateway. Types here are provider-agnostic — Anthropic-specific wire format
//! lives in swage-provider.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha384};
use uuid::Uuid;

pub use swage_protocol::provider::{ToolCall, ToolResult};

use crate::message::{ChatMessage, Role, ToolReplayPart};

/// IDs in one reply, or among an installed program's open calls.
/// Keep the provider's spelling where possible. A substitute must travel
/// with the call everywhere, including its result and any signed part.
#[derive(Default)]
pub struct CallIds(std::collections::HashSet<String>);

impl CallIds {
    pub fn claim(&mut self, id: &mut String) {
        while id.is_empty() || !self.0.insert(id.clone()) {
            *id = format!("call_{}", Uuid::new_v4().simple());
        }
    }

    pub fn release(&mut self, id: &str) {
        self.0.remove(id);
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// Describes a tool the agent can invoke.
///
/// The `input_schema` is a JSON Schema object (type: "object") describing
/// the parameters the tool accepts. Providers use this to tell the model
/// what arguments to supply.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    /// JSON Schema for the tool's input parameters.
    pub input_schema: serde_json::Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolResultMetadata {
    pub truncated: bool,
    pub total_bytes: Option<i64>,
}

const MODEL_REPLAY_PREVIEW_CHARS: usize = 2000;
const MODEL_ARGUMENT_STRING_CHARS: usize = 2000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactToolReplay {
    /// The model's account of an elided replay, read before the fields it
    /// explains: which field holds what, that the result was handed back
    /// whole when the call returned, and how this turn reads the rest.
    /// Written for the turn that reads the replay (`with_elision_note`),
    /// never stored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    pub kind: String,
    pub bytes: usize,
    /// [`replay_digest`] of the whole result the preview opens: what a later
    /// read checks a stored result against before it replays that result in
    /// place of the preview.
    pub sha384: String,
    pub truncated: bool,
    pub preview: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub full_result_ref: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_error: Option<bool>,
    /// The result is material produced elsewhere — a delegated agent's
    /// answer — so whatever reads it to the model wraps it in the
    /// delivered-material frame. The preview and digest cover the bare
    /// result. Stored, never shown: [`Self::for_model`] clears it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub delivered: bool,
}

impl CompactToolReplay {
    pub fn to_stable_json(&self) -> String {
        serde_json::to_string(self).expect("compact replay envelope serialises")
    }

    /// The replay as the model reads it: the envelope without the stored
    /// delivered flag, inside `frame` when the flag is set.
    pub fn for_model(mut self, frame: &crate::DeliveredMaterialFrame) -> String {
        let delivered = std::mem::take(&mut self.delivered);
        let envelope = self.to_stable_json();
        if delivered {
            frame.wrap(&envelope)
        } else {
            envelope
        }
    }

    /// The replay as the model of a later turn reads it. An elided result
    /// carries the note that the result was handed back whole and the route
    /// this turn has to the rest; a result replayed whole carries none.
    pub fn with_elision_note(mut self, retrieval: ReplayRetrieval) -> Self {
        self.note = self.truncated.then(|| self.elision_note(retrieval));
        self
    }

    /// The note speaks of the call and the result, never of "you" having
    /// read it: the turn that made the call may have ended before any reply
    /// was written, and the model reading the note may not be the one that
    /// made the call. "As the tool returned it" is the stored result, which
    /// for a tool that bounds its own output is that bounded output.
    fn elision_note(&self, retrieval: ReplayRetrieval) -> String {
        let shown = self.preview.chars().count();
        let bytes = self.bytes;
        let route = match retrieval {
            ReplayRetrieval::ByReference if self.full_result_ref.is_some() => {
                ELIDED_READ_AGAIN_BY_REFERENCE
            }
            ReplayRetrieval::ByReference | ReplayRetrieval::None => ELIDED_NO_READ_AGAIN,
        };
        format!(
            "This is a shortened copy of a tool result. `preview` holds the first {shown} \
             characters of the result as the tool returned it; `bytes` ({bytes}) and `sha384` \
             describe that whole result. The whole result was handed back when the call \
             returned, and whatever was written next was written with all of it available: \
             the shortening was made afterwards, for this conversation's history, and says \
             nothing about how much was read at the time. {route}"
        )
    }
}

/// How a turn reaches the whole of a tool result an earlier turn received,
/// when its replay keeps only the opening characters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplayRetrieval {
    /// `tool_result_read` is among the turn's tools: the whole result is
    /// read again by the replay's `full_result_ref`.
    ByReference,
    /// No tool of the turn reads a stored result again: the replay's head
    /// is all of it the turn can read.
    None,
}

impl ReplayRetrieval {
    /// The retrieval a turn has when `tool_result_read` is, or is not,
    /// among the tools it offers.
    pub fn with_read_tool(offered: bool) -> Self {
        if offered {
            Self::ByReference
        } else {
            Self::None
        }
    }
}

const ELIDED_READ_AGAIN_BY_REFERENCE: &str = "\
To read beyond the preview, call `tool_result_read` with this `full_result_ref`, \
copied exactly, as its `reference`.";

const ELIDED_NO_READ_AGAIN: &str = "\
The rest of this result cannot be read back in this session, so a detail beyond \
`preview` is no longer available here; say that where it matters.";

/// A tool call's full result, as a `full_result_ref` names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolResultReference {
    pub turn_id: Uuid,
    pub call_id: String,
    /// The call's own record. A call id can recur within a turn, so the turn
    /// and call id alone may name more than one call; a reference written
    /// without its record (a call that had none) names the first of them.
    pub record_id: Option<Uuid>,
}

/// Keep tool parameters in their native JSON shape, bounding each string value.
pub fn compact_tool_arguments_for_model(arguments: &serde_json::Value) -> String {
    let mut arguments = arguments.clone();
    compact_argument_values(&mut arguments);
    serde_json::to_string(&arguments).expect("tool arguments serialise")
}

pub fn compact_tool_result_for_model(content: &str, is_error: bool) -> String {
    compact_tool_replay("tool_result", content, Some(is_error), None).to_stable_json()
}

pub fn compact_tool_result_for_model_with_reference(
    content: &str,
    is_error: bool,
    full_result_ref: impl Into<String>,
) -> String {
    compact_tool_replay(
        "tool_result",
        content,
        Some(is_error),
        Some(full_result_ref.into()),
    )
    .to_stable_json()
}

/// The stored replay of a result that is delivered material: compacted from
/// the bare result, with the flag that has every reader frame it.
pub fn compact_delivered_tool_result_for_model(
    content: &str,
    is_error: bool,
    full_result_ref: Option<String>,
) -> String {
    let mut replay = compact_tool_replay("tool_result", content, Some(is_error), full_result_ref);
    replay.delivered = true;
    replay.to_stable_json()
}

/// The reference a replay gives for a call's full result: its turn, its
/// call id and, where the call has one, its own record.
pub fn tool_result_reference(turn_id: &str, call_id: &str, record_id: Option<Uuid>) -> String {
    match record_id {
        Some(record_id) => format!("tool_call:{turn_id}:{call_id}:{record_id}:result"),
        None => format!("tool_call:{turn_id}:{call_id}:result"),
    }
}

/// Read a reference [`tool_result_reference`] wrote. A call id may itself
/// end in `:<uuid>`, so a record read from the reference is only a claim:
/// the reader resolves it and, where no record of that id carries the rest
/// as its call id, reads the whole remainder as the call id, which
/// `<call_id>:<record_id>` gives back exactly. The call id is kept as
/// written, spaces and all; only a record written as
/// [`tool_result_reference`] writes one is read as a record.
pub fn parse_tool_result_reference(reference: &str) -> Option<ToolResultReference> {
    let body = reference
        .strip_prefix("tool_call:")?
        .strip_suffix(":result")?;
    let (turn_id, call_id) = body.split_once(':')?;
    if call_id.is_empty() {
        return None;
    }
    let (call_id, record_id) = match call_id.rsplit_once(':') {
        Some((call, record)) if !call.is_empty() => match record.parse::<Uuid>() {
            Ok(record_id) if record_id.to_string() == record => (call, Some(record_id)),
            _ => (call_id, None),
        },
        _ => (call_id, None),
    };
    Some(ToolResultReference {
        turn_id: turn_id.parse().ok()?,
        call_id: call_id.to_string(),
        record_id,
    })
}

pub fn extract_tool_result_metadata(value: &serde_json::Value) -> ToolResultMetadata {
    let Some(object) = value.as_object() else {
        return ToolResultMetadata {
            truncated: false,
            total_bytes: None,
        };
    };

    let stdout_truncated = json_bool(object.get("stdout_truncated")).unwrap_or(false);
    let stderr_truncated = json_bool(object.get("stderr_truncated")).unwrap_or(false);
    let truncated =
        json_bool(object.get("truncated")).unwrap_or(false) || stdout_truncated || stderr_truncated;

    let total_bytes = [
        json_i64(object.get("total_bytes")),
        sum_i64(
            json_i64(object.get("stdout_total_bytes")),
            json_i64(object.get("stderr_total_bytes")),
        ),
    ]
    .into_iter()
    .flatten()
    .max();

    ToolResultMetadata {
        truncated,
        total_bytes,
    }
}

fn json_bool(value: Option<&serde_json::Value>) -> Option<bool> {
    value.and_then(serde_json::Value::as_bool)
}

fn json_i64(value: Option<&serde_json::Value>) -> Option<i64> {
    let value = value?;
    if let Some(number) = value.as_i64() {
        return (number >= 0).then_some(number);
    }
    value.as_u64().and_then(|number| i64::try_from(number).ok())
}

fn sum_i64(left: Option<i64>, right: Option<i64>) -> Option<i64> {
    match (left, right) {
        (Some(left), Some(right)) => left.checked_add(right),
        (Some(value), None) | (None, Some(value)) => Some(value),
        (None, None) => None,
    }
}

fn compact_tool_replay(
    kind: &'static str,
    raw: &str,
    is_error: Option<bool>,
    full_result_ref: Option<String>,
) -> CompactToolReplay {
    let preview = preview_chars(raw, MODEL_REPLAY_PREVIEW_CHARS);
    CompactToolReplay {
        kind: kind.to_string(),
        bytes: raw.len(),
        sha384: replay_digest(raw),
        truncated: preview.len() < raw.len(),
        preview,
        note: None,
        full_result_ref,
        is_error,
        delivered: false,
    }
}

fn compact_argument_values(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::String(text) => {
            if let Some((end, _)) = text.char_indices().nth(MODEL_ARGUMENT_STRING_CHARS) {
                text.truncate(end);
            }
        }
        serde_json::Value::Array(values) => {
            for value in values {
                compact_argument_values(value);
            }
        }
        serde_json::Value::Object(values) => {
            for value in values.values_mut() {
                compact_argument_values(value);
            }
        }
        serde_json::Value::Null | serde_json::Value::Bool(_) | serde_json::Value::Number(_) => {}
    }
}

fn preview_chars(raw: &str, max_chars: usize) -> String {
    raw.chars().take(max_chars).collect()
}

/// The lowercase hex SHA-384 of `text`, as a compact replay records it. A
/// stored result stands in for its replay's preview only where this digest
/// of it is the replay's, so it protects the model-facing form of a result
/// and is SHA-384.
pub fn replay_digest(text: &str) -> String {
    Sha384::digest(text.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Build the message pair needed to continue a conversation after tool execution.
///
/// Returns two `ChatMessage`s with provider-neutral replay:
/// 1. An **assistant** message reconstructing the model's tool_use output
///    (optionally preceded by text the model produced before calling tools).
/// 2. A **user** message carrying one `tool_result` block per executed tool.
///
/// These are appended to the conversation history before the next streaming
/// request so the model can see its own invocations and their outcomes.
pub fn build_tool_round_messages(
    tool_calls: &[ToolCall],
    tool_results: &[ToolResult],
    assistant_text: &str,
) -> Vec<ChatMessage> {
    build_tool_round_messages_with_reasoning(tool_calls, tool_results, assistant_text, &[])
}

/// [`build_tool_round_messages`] with the reasoning that led to the round,
/// in its provider's own form, on the assistant message.
pub fn build_tool_round_messages_with_reasoning(
    tool_calls: &[ToolCall],
    tool_results: &[ToolResult],
    assistant_text: &str,
    reasoning: &[crate::message::NativeReasoning],
) -> Vec<ChatMessage> {
    let mut assistant_replay: Vec<ToolReplayPart> = Vec::new();

    if !assistant_text.is_empty() {
        assistant_replay.push(ToolReplayPart::Text {
            text: assistant_text.to_string(),
        });
    }

    for call in tool_calls {
        assistant_replay.push(ToolReplayPart::ToolCall {
            call_id: call.call_id.clone(),
            name: call.name.clone(),
            arguments: call.arguments.clone(),
        });
    }

    let user_replay: Vec<ToolReplayPart> = tool_results
        .iter()
        .map(|result| ToolReplayPart::ToolResult {
            call_id: result.call_id.clone(),
            content: result.content.clone(),
            is_error: result.is_error,
            images: Vec::new(),
        })
        .collect();

    vec![
        ChatMessage::with_tool_replay(Role::Assistant, assistant_replay)
            .with_reasoning(reasoning.to_vec()),
        ChatMessage::with_tool_replay(Role::User, user_replay),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_definition_serde_round_trip() {
        let def = ToolDefinition {
            name: "bash".into(),
            description: "Run a shell command".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": { "command": { "type": "string" } }
            }),
        };
        let json = serde_json::to_string(&def).unwrap();
        let decoded: ToolDefinition = serde_json::from_str(&json).unwrap();
        assert_eq!(def, decoded);
    }

    #[test]
    fn tool_call_serde_round_trip() {
        let call = ToolCall {
            call_id: "call_abc123".into(),
            name: "bash".into(),
            arguments: serde_json::json!({ "command": "ls -la" }),
        };
        let json = serde_json::to_string(&call).unwrap();
        let decoded: ToolCall = serde_json::from_str(&json).unwrap();
        assert_eq!(call, decoded);
    }

    #[test]
    fn tool_result_serde_round_trip() {
        // Successful tool output
        let result_ok = ToolResult {
            call_id: "call_abc123".into(),
            content: "total 42\ndrwxr-xr-x  2 user group  64 Jan  1 00:00 .".into(),
            is_error: false,
        };
        let json = serde_json::to_string(&result_ok).unwrap();
        let decoded: ToolResult = serde_json::from_str(&json).unwrap();
        assert_eq!(result_ok, decoded);

        // Error output — is_error distinguishes it from successful output
        let result_err = ToolResult {
            call_id: "call_xyz789".into(),
            content: "bash: notacommand: command not found".into(),
            is_error: true,
        };
        let json = serde_json::to_string(&result_err).unwrap();
        let decoded: ToolResult = serde_json::from_str(&json).unwrap();
        assert_eq!(result_err, decoded);
    }

    #[test]
    fn compact_tool_arguments_for_model_is_deterministic() {
        let arguments = serde_json::json!({
            "command": "pwd", "limit": 3,
            "options": [true, null, {"ratio": 1.5, "label": "short"}]
        });

        let first = compact_tool_arguments_for_model(&arguments);
        let second = compact_tool_arguments_for_model(&arguments);

        assert_eq!(first, second);
        let replayed: serde_json::Value = serde_json::from_str(&first).unwrap();
        assert_eq!(replayed, arguments);
    }

    #[test]
    fn compact_tool_result_for_model_truncates_and_preserves_error_flag() {
        let content = "x".repeat(MODEL_REPLAY_PREVIEW_CHARS + 20);

        let compact = compact_tool_result_for_model(&content, true);
        let envelope: CompactToolReplay = serde_json::from_str(&compact).unwrap();

        assert_eq!(envelope.kind, "tool_result");
        assert_eq!(envelope.bytes, content.len());
        assert_eq!(envelope.preview.len(), MODEL_REPLAY_PREVIEW_CHARS);
        assert!(envelope.truncated);
        assert_eq!(envelope.full_result_ref, None);
        assert_eq!(envelope.is_error, Some(true));
    }

    #[test]
    fn compact_tool_result_for_model_can_include_full_result_reference() {
        let reference = tool_result_reference("turn_1", "call_1", None);
        let compact =
            compact_tool_result_for_model_with_reference("full output", false, &reference);

        let envelope: CompactToolReplay = serde_json::from_str(&compact).unwrap();
        assert_eq!(envelope.kind, "tool_result");
        assert_eq!(envelope.preview, "full output");
        assert_eq!(
            envelope.full_result_ref.as_deref(),
            Some(reference.as_str())
        );
        assert_eq!(envelope.is_error, Some(false));
    }

    /// The stored envelope carries no note: the note is written for the
    /// turn that reads the replay, by the route that turn has.
    #[test]
    fn an_elided_replay_notes_the_whole_delivery_and_the_read_route() {
        let content = format!(
            "{}MARKER-7f3a",
            "x".repeat(MODEL_REPLAY_PREVIEW_CHARS + 500)
        );
        let reference =
            tool_result_reference("00000000-0000-0000-0000-000000000123", "call_1", None);
        let stored = compact_tool_result_for_model_with_reference(&content, false, &reference);
        assert!(!stored.contains("\"note\""));

        let replay: CompactToolReplay = serde_json::from_str(&stored).unwrap();
        let replay = replay.with_elision_note(ReplayRetrieval::ByReference);

        let note = replay
            .note
            .as_deref()
            .expect("an elided replay carries the note");
        // The note carries the record's own figures, and the route by
        // reference when the turn has one.
        assert!(note.contains(&format!("first {MODEL_REPLAY_PREVIEW_CHARS} characters")));
        assert!(note.contains(&format!("({})", content.len())));
        assert!(note.ends_with(ELIDED_READ_AGAIN_BY_REFERENCE));
        assert!(!note.contains(ELIDED_NO_READ_AGAIN));
        let parsed = parse_tool_result_reference(replay.full_result_ref.as_deref().unwrap());
        assert!(
            parsed.is_some(),
            "the reference the note points at resolves"
        );
        assert!(
            replay.to_stable_json().starts_with("{\"note\":\""),
            "the note is read before the fields it explains"
        );
    }

    #[test]
    fn an_elided_replay_without_a_read_tool_says_no_tool_reads_the_rest() {
        let content = "y".repeat(MODEL_REPLAY_PREVIEW_CHARS + 1);
        let reference = tool_result_reference("turn_1", "call_1", None);
        let stored = compact_tool_result_for_model_with_reference(&content, true, &reference);

        let replay: CompactToolReplay = serde_json::from_str(&stored).unwrap();
        let replay = replay.with_elision_note(ReplayRetrieval::with_read_tool(false));

        let note = replay.note.as_deref().unwrap();
        assert!(note.ends_with(ELIDED_NO_READ_AGAIN));
        assert!(!note.contains("tool_result_read"));
    }

    #[test]
    fn an_elided_replay_without_a_reference_offers_no_read_route() {
        let content = "z".repeat(MODEL_REPLAY_PREVIEW_CHARS + 1);
        let stored = compact_tool_result_for_model(&content, false);

        let replay: CompactToolReplay = serde_json::from_str(&stored).unwrap();
        let replay = replay.with_elision_note(ReplayRetrieval::ByReference);

        let note = replay.note.as_deref().unwrap();
        assert!(note.ends_with(ELIDED_NO_READ_AGAIN));
        assert!(!note.contains("tool_result_read"));
    }

    #[test]
    fn a_replay_carried_whole_takes_no_note() {
        let reference = tool_result_reference("turn_1", "call_1", None);
        let stored = compact_tool_result_for_model_with_reference("short", false, &reference);

        let replay: CompactToolReplay = serde_json::from_str(&stored).unwrap();
        let replay = replay.with_elision_note(ReplayRetrieval::ByReference);

        assert_eq!(replay.note, None);
        assert!(!replay.to_stable_json().contains("note"));
    }

    #[test]
    fn parse_tool_result_reference_recovers_turn_and_call_id() {
        let turn_id = Uuid::parse_str("00000000-0000-0000-0000-000000000123").unwrap();
        let reference = tool_result_reference(&turn_id.to_string(), "call_abc", None);

        let parsed = parse_tool_result_reference(&reference).unwrap();

        assert_eq!(parsed.turn_id, turn_id);
        assert_eq!(parsed.call_id, "call_abc");
        assert_eq!(parsed.record_id, None);
    }

    #[test]
    fn a_reference_names_the_calls_own_record_where_it_has_one() {
        let turn_id = Uuid::parse_str("00000000-0000-0000-0000-000000000123").unwrap();
        let record_id = Uuid::parse_str("00000000-0000-0000-0000-000000000456").unwrap();
        for call_id in ["call_abc", "ns:call"] {
            let reference = tool_result_reference(&turn_id.to_string(), call_id, Some(record_id));

            let parsed = parse_tool_result_reference(&reference).unwrap();

            assert_eq!(parsed.turn_id, turn_id);
            assert_eq!(parsed.call_id, call_id);
            assert_eq!(parsed.record_id, Some(record_id));
        }
    }

    /// A call id is read back as it was written: with the spaces it holds,
    /// and with a uuid at its end written in any other form than a record's.
    #[test]
    fn a_reference_keeps_its_call_id_as_written() {
        let turn_id = Uuid::new_v4();
        for call_id in [
            " spaced call ",
            "fetch:{00000000-0000-0000-0000-000000000001}",
            "x:ABCDEF00-0000-0000-0000-000000000001",
        ] {
            let reference = tool_result_reference(&turn_id.to_string(), call_id, None);
            let parsed = parse_tool_result_reference(&reference).unwrap();
            assert_eq!(parsed.call_id, call_id);
            assert_eq!(parsed.record_id, None);
        }
        let record_id = Uuid::new_v4();
        let reference = tool_result_reference(&turn_id.to_string(), " spaced ", Some(record_id));
        let parsed = parse_tool_result_reference(&reference).unwrap();
        assert_eq!(parsed.call_id, " spaced ");
        assert_eq!(parsed.record_id, Some(record_id));
    }

    #[test]
    fn parse_tool_result_reference_rejects_malformed_references() {
        assert!(parse_tool_result_reference("tool_call:not-a-uuid:call_abc:result").is_none());
        assert!(
            parse_tool_result_reference("tool_call:00000000-0000-0000-0000-000000000123::result")
                .is_none()
        );
        assert!(
            parse_tool_result_reference(
                "message:00000000-0000-0000-0000-000000000123:call_abc:result"
            )
            .is_none()
        );
    }

    #[test]
    fn call_id_correlates_call_and_result() {
        // The same call_id must appear on both the ToolCall and its ToolResult
        // so the execution loop can match them across async boundaries.
        let call = ToolCall {
            call_id: "call_correlation_test".into(),
            name: "read_file".into(),
            arguments: serde_json::json!({ "path": "/tmp/test.txt" }),
        };
        let result = ToolResult {
            call_id: call.call_id.clone(),
            content: "file contents".into(),
            is_error: false,
        };
        assert_eq!(call.call_id, result.call_id);
    }

    // -----------------------------------------------------------------------
    // build_tool_round_messages tests
    // -----------------------------------------------------------------------

    #[test]
    fn build_tool_round_messages_produces_assistant_and_user_pair() {
        let calls = vec![ToolCall {
            call_id: "call_1".into(),
            name: "echo".into(),
            arguments: serde_json::json!({ "text": "hello" }),
        }];
        let results = vec![ToolResult {
            call_id: "call_1".into(),
            content: "hello".into(),
            is_error: false,
        }];

        let messages = build_tool_round_messages(&calls, &results, "");
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].role(), Role::Assistant);
        assert_eq!(messages[1].role(), Role::User);
    }

    #[test]
    fn build_tool_round_messages_assistant_has_canonical_tool_replay() {
        let calls = vec![ToolCall {
            call_id: "call_abc".into(),
            name: "bash".into(),
            arguments: serde_json::json!({ "command": "ls" }),
        }];
        let results = vec![ToolResult {
            call_id: "call_abc".into(),
            content: "file.txt".into(),
            is_error: false,
        }];

        let messages = build_tool_round_messages(&calls, &results, "Checking files.");
        let replay = messages[0]
            .tool_replay()
            .expect("assistant should have canonical replay");

        assert_eq!(
            replay,
            [
                ToolReplayPart::Text {
                    text: "Checking files.".into()
                },
                ToolReplayPart::ToolCall {
                    call_id: "call_abc".into(),
                    name: "bash".into(),
                    arguments: serde_json::json!({ "command": "ls" }),
                }
            ]
        );
    }

    #[test]
    fn build_tool_round_messages_with_reasoning_puts_it_on_the_assistant_message() {
        let calls = vec![ToolCall {
            call_id: "call_abc".into(),
            name: "bash".into(),
            arguments: serde_json::json!({ "command": "ls" }),
        }];
        let results = vec![ToolResult {
            call_id: "call_abc".into(),
            content: "file.txt".into(),
            is_error: false,
        }];
        let reasoning = vec![crate::message::NativeReasoning {
            format: crate::message::NativeReasoningFormat::AnthropicMessages,
            provider: "anthropic".into(),
            model: "claude-test".into(),
            item: serde_json::json!({ "type": "thinking", "thinking": "", "signature": "sig" }),
        }];

        let messages = build_tool_round_messages_with_reasoning(
            &calls,
            &results,
            "Checking files.",
            &reasoning,
        );
        let replay = messages[0]
            .tool_replay()
            .expect("assistant should have canonical replay");

        assert_eq!(messages[0].reasoning(), reasoning.as_slice());
        assert!(messages[1].reasoning().is_empty());
        assert_eq!(
            replay,
            [
                ToolReplayPart::Text {
                    text: "Checking files.".into()
                },
                ToolReplayPart::ToolCall {
                    call_id: "call_abc".into(),
                    name: "bash".into(),
                    arguments: serde_json::json!({ "command": "ls" }),
                }
            ]
        );
    }

    #[test]
    fn build_tool_round_messages_user_has_canonical_result_replay() {
        let calls = vec![ToolCall {
            call_id: "call_1".into(),
            name: "echo".into(),
            arguments: serde_json::json!({}),
        }];
        let results = vec![ToolResult {
            call_id: "call_1".into(),
            content: "failed".into(),
            is_error: true,
        }];

        let messages = build_tool_round_messages(&calls, &results, "");
        let replay = messages[1]
            .tool_replay()
            .expect("user should have canonical replay");

        assert_eq!(
            replay,
            [ToolReplayPart::ToolResult {
                call_id: "call_1".into(),
                content: "failed".into(),
                is_error: true,
                images: Vec::new(),
            }]
        );
    }

    #[test]
    fn build_tool_round_messages_replay_preserves_error_flag() {
        let calls = vec![ToolCall {
            call_id: "call_err".into(),
            name: "bash".into(),
            arguments: serde_json::json!({}),
        }];
        let results = vec![ToolResult {
            call_id: "call_err".into(),
            content: "command not found".into(),
            is_error: true,
        }];

        let messages = build_tool_round_messages(&calls, &results, "");
        let replay = messages[1].tool_replay().unwrap();
        assert_eq!(
            replay,
            [ToolReplayPart::ToolResult {
                call_id: "call_err".into(),
                content: "command not found".into(),
                is_error: true,
                images: Vec::new(),
            }]
        );
    }

    #[test]
    fn build_tool_round_messages_multiple_tools() {
        let calls = vec![
            ToolCall {
                call_id: "c1".into(),
                name: "a".into(),
                arguments: serde_json::json!({}),
            },
            ToolCall {
                call_id: "c2".into(),
                name: "b".into(),
                arguments: serde_json::json!({}),
            },
        ];
        let results = vec![
            ToolResult {
                call_id: "c1".into(),
                content: "r1".into(),
                is_error: false,
            },
            ToolResult {
                call_id: "c2".into(),
                content: "r2".into(),
                is_error: false,
            },
        ];

        let messages = build_tool_round_messages(&calls, &results, "");
        let assistant_replay = messages[0].tool_replay().unwrap();
        assert_eq!(assistant_replay.len(), 2);
        let user_replay = messages[1].tool_replay().unwrap();
        assert_eq!(user_replay.len(), 2);
    }

    #[test]
    fn extract_tool_result_metadata_reads_standard_truncation_fields() {
        let value = serde_json::json!({
            "output": "preview",
            "truncated": true,
            "total_bytes": 5000
        });

        let metadata = extract_tool_result_metadata(&value);

        assert!(metadata.truncated);
        assert_eq!(metadata.total_bytes, Some(5000));
    }

    #[test]
    fn extract_tool_result_metadata_prefers_larger_shell_stream_totals() {
        let value = serde_json::json!({
            "output": "preview",
            "truncated": true,
            "total_bytes": 64,
            "stdout_truncated": true,
            "stdout_total_bytes": 7000,
            "stderr_truncated": true,
            "stderr_total_bytes": 3000
        });

        let metadata = extract_tool_result_metadata(&value);

        assert!(metadata.truncated);
        assert_eq!(metadata.total_bytes, Some(10_000));
    }
}
