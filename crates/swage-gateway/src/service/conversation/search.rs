//! Search what opening a thread shows, including results placed on a reply.
//! Neither model replay nor the memory indexes represent that transcript.

use std::cmp::Reverse;
use std::collections::{HashMap, hash_map::Entry};
use std::ops::Range;
use std::sync::{Arc, LazyLock};

use chrono::{DateTime, Utc};
use regex::{Regex, RegexBuilder};
use serde_json::Value;
use swage_core::{GatewayError, StorageError, secret_masking::mask_record_text};
use swage_protocol::client::conversation::{
    ConversationMatch, ConversationSearchQuery, ConversationSearchResponse, MessageOrigin,
};
use swage_storage::store::RecordedText;
use uuid::Uuid;

use super::{ConversationService, MessageView};
use crate::answer_masking::mask_message;

const PAGE_SIZE: usize = 12;
const CONTEXT: usize = 90;

// Newer sessions and threads first, then later messages first. Creation
// order stays put when another turn arrives or a session is archived.
// The final ordinal distinguishes the message and each attached result.
type Created = (DateTime<Utc>, Uuid);
type Cursor = ((Created, Created, i32), usize);

impl ConversationService {
    pub(crate) async fn search_conversations(
        &self,
        query: ConversationSearchQuery,
    ) -> Result<ConversationSearchResponse, GatewayError> {
        if query.text.trim().is_empty() || query.text.chars().count() > 512 {
            return Err(GatewayError::ValidationError(
                "Search text must contain a word or symbol and be at most 512 characters.".into(),
            ));
        }
        let sought = SoughtText::new(
            &query.text,
            self.storage.registered_secret_values().current(),
        )?;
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
        for ((session_key, thread_key), session) in threads {
            let thread_id = thread_key.1;
            let detail = match self.get_thread_detail(thread_id).await {
                Err(GatewayError::Storage(StorageError::NotFound { .. })) => continue,
                detail => detail?,
            };
            let secrets = self.storage.registered_secret_values().current();
            for mut message in detail.messages.into_iter().rev() {
                let key = (session_key, thread_key, message.position);
                if cursor.is_some_and(|(start, _)| key > start)
                    || matches_in(&message, &sought.text).next().is_none()
                {
                    continue;
                }
                // Match again once masked, not only mask on delivery. Otherwise
                // a hit reveals a secret fragment even if the excerpt hides it.
                if !secrets.is_empty() {
                    mask_message(&mut message, &secrets);
                }
                let skip = match cursor {
                    Some((start, ordinal)) if start == key => ordinal,
                    _ => 0,
                };
                for (ordinal, (tool, excerpt)) in
                    matches_in(&message, &sought.text).enumerate().skip(skip)
                {
                    if page.matches.len() == PAGE_SIZE {
                        page.next_cursor = Some(
                            serde_json::to_string(&(key, ordinal))
                                .expect("timestamps, UUIDs and integers serialise"),
                        );
                        return Ok(page);
                    }
                    page.matches.push(ConversationMatch {
                        session_id: session.id,
                        topic_id: (session.topic_id != general).then_some(session.topic_id),
                        archived: session.archived_at.is_some(),
                        thread_id,
                        message_id: message.id,
                        timestamp: message.timestamp,
                        speaker: if tool.is_some() {
                            MessageOrigin::Tool
                        } else {
                            message.origin
                        },
                        agent_id: detail.agent_id.clone(),
                        tool,
                        excerpt,
                    });
                }
            }
        }
        Ok(page)
    }
}

/// The text a search looks for, as a view shows it and as a record keeps it.
struct SoughtText {
    text: Regex,
    /// `text`, or the way JSON writes it inside a string.
    recorded: Regex,
    secrets: Arc<Vec<String>>,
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
) -> impl Iterator<Item = (Option<String>, String)> + 'a {
    let text = message
        .submitted_content
        .as_deref()
        .and_then(|text| excerpt(text, pattern))
        .or_else(|| excerpt(&message.content, pattern))
        .map(|text| (None, text));
    text.into_iter()
        .chain(message.tool_calls().filter_map(move |call| {
            let text = result_excerpt(call.result.as_ref()?, pattern)?;
            Some((Some(call.tool.clone()), text))
        }))
}

fn result_excerpt(value: &Value, pattern: &Regex) -> Option<String> {
    let mut reading = ResultReading::default();
    reading.read(value, pattern);
    Some(quoted(&reading.text, reading.found?))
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
    Some(quoted(text, pattern.find(text)?.range()))
}

/// The words at `found` with those around them.
fn quoted(text: &str, found: Range<usize>) -> String {
    let start = text[..found.start]
        .char_indices()
        .rev()
        .nth(CONTEXT - 1)
        .map_or(0, |(index, _)| index);
    let end = text[found.end..]
        .char_indices()
        .nth(CONTEXT)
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
