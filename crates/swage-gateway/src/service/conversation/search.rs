//! Search what opening a thread shows, including results placed on a reply.
//! Neither model replay nor the memory indexes represent that transcript.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet, hash_map::Entry};
use std::ops::Range;
use std::sync::{Arc, LazyLock};

use chrono::{DateTime, Utc};
use regex::{Regex, RegexBuilder};
use serde_json::Value;
use swage_core::{GatewayError, StorageError, secret_masking::mask_record_text};
use swage_protocol::client::conversation::{
    ConversationMatch, ConversationSearchQuery, ConversationSearchResponse, MessageOrigin,
    MessagePart, ToolCallView,
};
use swage_storage::{Session, SessionOrigin, store::RecordedText};
use uuid::Uuid;

use super::{ConversationService, MessageView, SearchHit, SearchHits};
use crate::answer_masking::mask_message;

const PAGE_SIZE: usize = 12;
const CONTEXT: usize = 90;

// Newer sessions and threads first, then later messages first. Creation
// order stays put when another turn arrives or a session is archived.
// The final ordinal distinguishes the message and each attached result.
type Created = (DateTime<Utc>, Uuid);
type Cursor = ((Created, Created, i32), usize);

enum SessionLabel {
    Opening(String),
    Preview(String),
}

impl ConversationService {
    pub(crate) async fn search_conversations(
        &self,
        query: ConversationSearchQuery,
    ) -> Result<(ConversationSearchResponse, SearchHits), GatewayError> {
        validate_query(&query.text)?;
        let registry = self.storage.registered_secret_values();
        loop {
            let sought = SoughtText::new(&query.text, registry.current())?;
            let page = self.search_page(&query, &sought).await?;
            // A newly registered value can straddle the edge of an excerpt.
            // Masking an already shortened page cannot hide that or undo a hit.
            if registry.current() == sought.secrets {
                return Ok(page);
            }
        }
    }

    async fn session_label(
        &self,
        session: &Session,
        secrets: &[String],
    ) -> Result<SessionLabel, GatewayError> {
        let preview = |text| super::message_preview(text, secrets);
        if let Some(opening) = self
            .storage
            .session_opening(session.id)
            .await?
            .map(preview)
            .filter(|text| !text.is_empty())
        {
            return Ok(SessionLabel::Opening(opening));
        }
        let latest = self
            .storage
            .session_preview(session.id)
            .await?
            .map(preview)
            .filter(|text| !text.is_empty());
        // A call may be the only visible part of a reply. Use the same
        // fallback as the session list when there is no text to preview.
        let label = latest.unwrap_or_else(|| {
            match session.origin {
                SessionOrigin::Direct => "New session",
                SessionOrigin::ScheduleRun { .. } => "Scheduled run",
                SessionOrigin::WorkflowWorker { .. } => "Workflow worker",
                SessionOrigin::Delegation { .. } => "Delegated",
                SessionOrigin::MemoryCuration { .. } => "Memory curation",
            }
            .to_owned()
        });
        Ok(SessionLabel::Preview(label))
    }

    async fn search_page(
        &self,
        query: &ConversationSearchQuery,
        sought: &SoughtText,
    ) -> Result<(ConversationSearchResponse, SearchHits), GatewayError> {
        let cursor: Option<Cursor> = query
            .cursor
            .as_deref()
            .map(serde_json::from_str)
            .transpose()
            .map_err(|_| GatewayError::ValidationError("Invalid search cursor.".into()))?;
        let general = self.topic_store.general_scope().await?.id;
        // Building what a thread shows costs far more than reading its
        // recorded text, so only a thread that can match is built.
        let holding = self
            .storage
            .threads_holding(&|text| sought.is_in(text))
            .await?;
        let mut sessions = HashMap::new();
        let mut threads = Vec::new();
        // Either can have been deleted since it was found.
        for id in holding {
            let Some(thread) = self.storage.get(id).await? else {
                continue;
            };
            let session = match sessions.entry(thread.session_id) {
                Entry::Occupied(session) => session.into_mut(),
                Entry::Vacant(place) => {
                    let Some(session) = self.storage.get_session(thread.session_id).await? else {
                        continue;
                    };
                    place.insert(Arc::new(session))
                }
            };
            let key = (
                (session.created_at, session.id),
                (thread.created_at, thread.id),
            );
            if cursor.is_none_or(|((s, t, _), _)| key <= (s, t)) {
                threads.push((key, Arc::clone(session)));
            }
        }
        threads.sort_unstable_by_key(|(key, _)| Reverse(*key));
        let mut page = ConversationSearchResponse::default();
        let mut hits = SearchHits::default();
        let mut labels = HashMap::new();
        for ((session_key, thread_key), session) in threads {
            tokio::task::yield_now().await;
            let thread_id = thread_key.1;
            let (detail, provenance) = match self.thread_with_provenance(thread_id).await {
                Err(GatewayError::Storage(StorageError::NotFound { .. })) => continue,
                detail => detail?,
            };
            // A branch gives copies fresh ids but keeps their position and
            // creation time. An exclusive cut can reuse the anchor position
            // for a new message, even one with exactly the same words.
            let inherited: HashSet<_> = match detail.branch {
                Some(branch) => self
                    .storage
                    .list_messages_by_thread(branch.parent_thread_id)
                    .await?
                    .into_iter()
                    .map(|row| (row.position, row.created_at))
                    .collect(),
                None => HashSet::new(),
            };
            for mut message in detail.messages.into_iter().rev() {
                // The only hit can be the oldest reply in a long thread.
                // Give Stop a turn even on a miss or an inherited message.
                tokio::task::yield_now().await;
                let key = (session_key, thread_key, message.position);
                if inherited.contains(&(message.position, message.timestamp))
                    || cursor.is_some_and(|(start, _)| key > start)
                {
                    continue;
                }
                exclude_transcript_copies(&mut message);
                // Match again once masked, not only mask on delivery. Otherwise
                // a hit reveals a secret fragment even if the excerpt hides it.
                if !sought.secrets.is_empty() {
                    if matches_in(&message, &sought.text).next().is_none() {
                        continue;
                    }
                    mask_message(&mut message, &sought.secrets);
                }
                let skip = match cursor {
                    Some((start, ordinal)) if start == key => ordinal,
                    _ => 0,
                };
                for (ordinal, (call, excerpt)) in
                    matches_in(&message, &sought.text).enumerate().skip(skip)
                {
                    if page.matches.len() == PAGE_SIZE {
                        page.next_cursor = Some(
                            serde_json::to_string(&(key, ordinal))
                                .expect("timestamps, UUIDs and integers serialise"),
                        );
                        return Ok((page, hits));
                    }
                    let label = match labels.entry(session.id) {
                        Entry::Occupied(entry) => entry.into_mut(),
                        Entry::Vacant(entry) => {
                            entry.insert(self.session_label(&session, &sought.secrets).await?)
                        }
                    };
                    let (opening_message, message_preview) = match label {
                        SessionLabel::Opening(text) => (Some(text.clone()), None),
                        SessionLabel::Preview(text) => (None, Some(text.clone())),
                    };
                    hits.0.push(SearchHit {
                        number: call.map(|(number, _)| number),
                        delivered: provenance.is_delivered(message.id),
                    });
                    let call = call.map(|(_, call)| call);
                    page.matches.push(ConversationMatch {
                        opening_message,
                        message_preview,
                        call_id: call.map(|call| call.call_id.clone()),
                        session_id: session.id,
                        topic_id: (session.topic_id != general).then_some(session.topic_id),
                        archived: session.archived_at.is_some(),
                        thread_id,
                        message_id: message.id,
                        timestamp: message.timestamp,
                        speaker: if call.is_some() {
                            MessageOrigin::Tool
                        } else {
                            message.origin
                        },
                        agent_id: detail.agent_id.clone(),
                        tool: call.map(|call| call.tool.clone()),
                        excerpt,
                    });
                }
            }
        }
        Ok((page, hits))
    }
}

/// The text a search looks for, as a view shows it and as a record keeps it.
struct SoughtText {
    text: Regex,
    /// `text`, or the way JSON writes it inside a string.
    recorded: Regex,
    secrets: Arc<Vec<String>>,
}

fn validate_query(text: &str) -> Result<(), GatewayError> {
    if text.trim().is_empty() || text.chars().count() > 512 {
        return Err(GatewayError::ValidationError(
            "Search text must contain a word or symbol and be at most 512 characters.".into(),
        ));
    }
    Ok(())
}

impl SoughtText {
    fn new(text: &str, secrets: Arc<Vec<String>>) -> Result<Self, GatewayError> {
        let literal = |pattern: &str| {
            RegexBuilder::new(pattern)
                .case_insensitive(true)
                .build()
                .map_err(|error| GatewayError::ValidationError(error.to_string()))
        };
        let plain = regex::escape(text);
        let quoted = Value::from(text).to_string();
        let in_json = regex::escape(&quoted[1..quoted.len() - 1]);
        Ok(Self {
            recorded: if in_json == plain {
                literal(&plain)?
            } else {
                literal(&format!("{plain}|{in_json}"))?
            },
            text: literal(&plain)?,
            secrets,
        })
    }

    /// Whether the text holds the words once every stored secret is masked.
    /// A value can be recorded before it is registered, and words found only
    /// inside one are not found.
    fn is_in(&self, recorded: RecordedText<'_>) -> bool {
        let (text, holds): (_, fn(&Self, &str) -> bool) = match recorded {
            RecordedText::Message(text) => (text, |sought, text| sought.text.is_match(text)),
            RecordedText::ToolResult(text) => (text, Self::is_in_result),
        };
        holds(self, text) && {
            let mut masked = text.to_owned();
            !mask_record_text(&mut masked, &self.secrets) || holds(self, &masked)
        }
    }

    /// The words a document is written with, such as its escapes, are not
    /// words it holds, so a match in its written form is read again.
    fn is_in_result(&self, text: &str) -> bool {
        (self.recorded.is_match(text) || UNUSUAL_ESCAPE.is_match(text))
            && match serde_json::from_str(text) {
                Ok(value) => result_excerpt(&value, &self.text).is_some(),
                Err(_) => self.text.is_match(text),
            }
    }
}

/// An escape that Swage's own JSON never writes. A document some other
/// program wrote can spell any character this way.
static UNUSUAL_ESCAPE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\\(?:/|u(?:[^0]|0[^0]|00[^01]))").expect("the pattern is a constant")
});

/// Return one excerpt per matching message or call. A submitted input and
/// its rewritten text are two readings of the same message.
fn matches_in<'a>(
    message: &'a MessageView,
    pattern: &'a Regex,
) -> impl Iterator<Item = (Option<(usize, &'a ToolCallView)>, String)> + 'a {
    let text = message
        .submitted_content
        .as_deref()
        .and_then(|text| excerpt(text, pattern))
        .or_else(|| excerpt(&message.content, pattern))
        .map(|text| (None, text));
    text.into_iter().chain(
        message
            .tool_calls()
            .enumerate()
            .filter_map(move |(index, call)| {
                let text = result_excerpt(call.result.as_ref()?, pattern)?;
                Some((Some((index + 1, call)), text))
            }),
    )
}

// A read of history can contain earlier reads, including search answers.
// Classify the executed operation before masking can change its name.
// Only the search view is filtered. Opening the original thread still
// shows the complete record of what each call returned.
fn exclude_transcript_copies(message: &mut MessageView) {
    use swage_tool::configuration::{CONVERSATION, CONVERSATION_TURN};

    for part in &mut message.parts {
        let MessagePart::ToolCall { call } = part else {
            continue;
        };
        let Some(result) = &mut call.result else {
            continue;
        };
        let (tool, arguments) = match &call.admitted_as {
            Some(actual) => (&actual.tool, &actual.arguments),
            None => (&call.tool, &call.arguments),
        };
        // An explanation describes the operation without performing it.
        // A failed call reports its own error, even for a history reader.
        if arguments.get("explain") == Some(&Value::Bool(true))
            || call
                .status
                .as_deref()
                .is_some_and(|status| status != "success")
        {
            continue;
        }
        let operation = arguments.get("operation").and_then(Value::as_str);
        if crate::tool::tool_result_read::is_result_read(tool, arguments) {
            if let Some(fields) = result.as_object_mut() {
                fields.remove("output");
            }
        } else if tool == CONVERSATION.kind() {
            match operation {
                Some("search_conversations") => remove_all(result, &["matches", "next_cursor"]),
                Some("get_thread" | "get_conversation" | "abandon_thread") => {
                    remove_all(
                        result,
                        &[
                            "messages",
                            "queued",
                            "matches",
                            "account",
                            "summary",
                            "stretches",
                            "message",
                            "submitted_content",
                            "content",
                            "attachments",
                            "parts",
                            "call",
                            "result",
                        ],
                    );
                    if let Some(branch) = result.get_mut("branch") {
                        remove_previews(branch);
                    }
                }
                Some(
                    "list_recent_sessions"
                    | "list_conversations"
                    | "list_topic_sessions"
                    | "list_conversation_branches"
                    | "create_conversation_branch",
                ) => {
                    remove_previews(result);
                }
                _ => {}
            }
        } else if tool == CONVERSATION_TURN.kind() && operation == Some("get_turn") {
            remove_all(result, &["assistant_response", "structured_output"]);
        }
    }
}

// What an answer repeats of a conversation, with the words a reading adds
// about itself.
fn remove_all(result: &mut Value, copies: &[&str]) {
    if let Some(fields) = result.as_object_mut() {
        for key in copies
            .iter()
            .chain(&["output", "follow_up", "open", "note", "other_threads"])
        {
            fields.remove(*key);
        }
    }
}

// Lists also report facts of their own, such as a schedule's instructions.
// Remove only copied messages, including those in grouped sessions.
fn remove_previews(value: &mut Value) {
    match value {
        Value::Array(items) => items.iter_mut().for_each(remove_previews),
        Value::Object(fields) => {
            fields.remove("opening_message");
            fields.remove("message_preview");
            fields.remove("branched_from_preview");
            fields.values_mut().for_each(remove_previews);
        }
        _ => {}
    }
}

impl ConversationService {
    pub(crate) fn focus_result(
        message: &mut MessageView,
        call_id: &str,
        text: &str,
        secrets: Arc<Vec<String>>,
    ) -> Result<(), GatewayError> {
        validate_query(text)?;
        let sought = SoughtText::new(text, secrets)?;
        focus_passage(message, call_id, &sought.text, &sought.secrets)
    }
}

fn focus_passage(
    message: &mut MessageView,
    call_id: &str,
    pattern: &Regex,
    secrets: &[String],
) -> Result<(), GatewayError> {
    exclude_transcript_copies(message);
    mask_message(message, secrets);
    // Providers can reuse an id across rounds of a reply. Keep the
    // matching passages in order, even if more than one qualifies.
    let mut matched = false;
    message.parts.retain_mut(|part| {
        let MessagePart::ToolCall { call } = part else {
            return true;
        };
        if call.call_id != call_id {
            return false;
        }
        let Some(result) = &mut call.result else {
            return false;
        };
        let mut reading = ResultReading::default();
        reading.read(result, pattern);
        let Some(found) = reading.found else {
            return false;
        };
        let passage = quoted(&reading.text, found, 1500);
        call.truncated |= passage != reading.text;
        *result = Value::String(passage);
        matched = true;
        true
    });
    if !matched {
        return Err(GatewayError::Storage(StorageError::NotFound {
            entity: "matching tool result".into(),
            id: message.id.to_string(),
        }));
    }
    Ok(())
}

fn from_match(text: &str, at: usize) -> String {
    let start = text[..at]
        .char_indices()
        .rev()
        .nth(199)
        .map_or(0, |(i, _)| i);
    text[start..].to_owned()
}

/// Where one thread holds a text.
pub(crate) struct ThreadMatch {
    /// The message's place among those searched.
    pub message: usize,
    /// The call whose result holds it, by its number on the message.
    pub call: Option<usize>,
    pub excerpt: String,
}

/// What a search of one thread found, in the order it was said.
pub(crate) struct ThreadMatches {
    pub found: Vec<ThreadMatch>,
    /// The text each match holds. It is the one searched for, or, where
    /// nothing holds that, the longest of its words, all of which each match
    /// holds somewhere.
    pub holds: String,
    pub words_apart: bool,
}

/// Search the messages of one thread, already masked, as
/// [`ConversationService::search_conversations`] searches them all.
pub(crate) fn matches_in_thread(
    mut messages: Vec<MessageView>,
    text: &str,
) -> Result<ThreadMatches, GatewayError> {
    let pattern = sought(text)?;
    messages.iter_mut().for_each(exclude_transcript_copies);
    let matching = |pattern: &Regex, also: &[Regex]| {
        let mut found = Vec::new();
        for (index, message) in messages.iter().enumerate() {
            for (call, excerpt) in matches_in(message, pattern) {
                let all = match call {
                    None => message
                        .submitted_content
                        .iter()
                        .chain([&message.content])
                        .any(|text| also.iter().all(|word| word.is_match(text))),
                    Some((_, call)) => also.iter().all(|word| {
                        call.result
                            .as_ref()
                            .is_some_and(|result| result_excerpt(result, word).is_some())
                    }),
                };
                if all {
                    found.push(ThreadMatch {
                        message: index,
                        call: call.map(|(number, _)| number),
                        excerpt,
                    });
                }
            }
        }
        found
    };
    let found = matching(&pattern, &[]);
    let mut words: Vec<&str> = text
        .split_whitespace()
        .map(|word| word.trim_matches(|c: char| !c.is_alphanumeric()))
        .filter(|word| !word.is_empty())
        .collect();
    if !found.is_empty() || words.is_empty() || words == [text] {
        return Ok(ThreadMatches {
            found,
            holds: text.to_owned(),
            words_apart: false,
        });
    }
    words.sort_by_key(|word| Reverse(word.chars().count()));
    let patterns = words
        .iter()
        .map(|word| sought(word))
        .collect::<Result<Vec<_>, _>>()?;
    let found = matching(&patterns[0], &patterns);
    Ok(ThreadMatches {
        words_apart: !found.is_empty(),
        found,
        holds: words[0].to_owned(),
    })
}

fn sought(text: &str) -> Result<Regex, GatewayError> {
    validate_query(text)?;
    Ok(SoughtText::new(text, Arc::default())?.text)
}

/// A message's text from a little before the first match.
pub(crate) fn text_from_match(text: &str, find: &str) -> Result<Option<String>, GatewayError> {
    Ok(sought(find)?
        .find(text)
        .map(|hit| from_match(text, hit.start())))
}

/// A tool's result, written out as an excerpt writes it, from a little
/// before the first match.
pub(crate) fn result_from_match(value: &Value, find: &str) -> Result<Option<String>, GatewayError> {
    let mut reading = ResultReading::default();
    reading.read(value, &sought(find)?);
    Ok(reading
        .found
        .map(|found| from_match(&reading.text, found.start)))
}

fn result_excerpt(value: &Value, pattern: &Regex) -> Option<String> {
    let mut reading = ResultReading::default();
    reading.read(value, pattern);
    Some(quoted(&reading.text, reading.found?, CONTEXT))
}

/// A tool's result written out for a reader, one value to a line beside the
/// name of its field, with the place of the first match in what the tool
/// returned. The decoded strings are read, so quotes, backslashes and line
/// breaks match as themselves.
#[derive(Default)]
struct ResultReading {
    text: String,
    found: Option<Range<usize>>,
}

impl ResultReading {
    fn read(&mut self, value: &Value, pattern: &Regex) {
        match value {
            Value::Object(fields) => {
                for (name, value) in fields {
                    self.start_line();
                    // Every result of a tool has the same field names. They
                    // stand beside a match but are none themselves, unless
                    // the name is one the tool returned, such as a path.
                    if is_field_name(name) {
                        self.text.push_str(name);
                    } else {
                        self.write(name, pattern);
                    }
                    self.text.push_str(": ");
                    self.read(value, pattern);
                }
            }
            Value::Array(values) => {
                for value in values {
                    self.start_line();
                    self.read(value, pattern);
                }
            }
            Value::String(text) => self.write(text, pattern),
            Value::Number(number) => self.write(&number.to_string(), pattern),
            // Written by the format, like a field name.
            Value::Bool(_) | Value::Null => self.text.push_str(&value.to_string()),
        }
    }

    fn start_line(&mut self) {
        if !self.text.is_empty() && !self.text.ends_with('\n') {
            self.text.push('\n');
        }
    }

    fn write(&mut self, returned: &str, pattern: &Regex) {
        if self.found.is_none() {
            let before = self.text.len();
            self.found = pattern
                .find(returned)
                .map(|found| before + found.start()..before + found.end());
        }
        self.text.push_str(returned);
    }
}

fn is_field_name(name: &str) -> bool {
    name.starts_with(|first: char| first.is_ascii_alphabetic() || first == '_')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

fn excerpt(text: &str, pattern: &Regex) -> Option<String> {
    Some(quoted(text, pattern.find(text)?.range(), CONTEXT))
}

/// The words at `found` with those around them.
fn quoted(text: &str, found: Range<usize>, context: usize) -> String {
    let start = text[..found.start]
        .char_indices()
        .rev()
        .nth(context - 1)
        .map_or(0, |(index, _)| index);
    let end = text[found.end..]
        .char_indices()
        .nth(context)
        .map_or(text.len(), |(index, _)| found.end + index);
    let mut snippet = String::new();
    if start > 0 {
        snippet.push('…');
    }
    snippet.push_str(&text[start..end]);
    if end < text.len() {
        snippet.push('…');
    }
    snippet
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_recorded_result_holds_what_its_strings_say_and_not_how_json_writes_them() {
        let holds = |text: &str, result: &str| {
            SoughtText::new(text, Arc::new(vec!["late-secret".into()]))
                .unwrap()
                .is_in(RecordedText::ToolResult(result))
        };
        let result = r#"{"lines":["say \"Hi\"\nto Zoë"],"path":"C:\\temp","total":12}"#;
        for shown in ["say \"hi\"\nTO", "ZOË", r"c:\temp", "12", "\n"] {
            assert!(holds(shown, result), "{shown:?}");
        }
        for not_shown in [r#"":[""#, r"\n", r"\\", "nto", "\"total\":12", "lines"] {
            assert!(!holds(not_shown, result), "{not_shown:?}");
        }
        // Another program's JSON, and output that is no JSON at all.
        assert!(holds("<a/b>", r#"["\u003ca\/b\u003e"]"#));
        assert!(holds(r"\n here", r"plain \n here"));
        // A value registered after it was recorded.
        assert!(!holds("late-sec", r#"["has late-secret"]"#));
        assert!(holds("has", r#"["has late-secret"]"#));
    }
}
