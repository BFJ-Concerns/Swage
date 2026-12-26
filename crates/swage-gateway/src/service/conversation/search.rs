//! Search what opening a thread shows, including results placed on a reply.
//! Neither model replay nor the memory indexes represent that transcript.

use chrono::{DateTime, Utc};
use regex::{Regex, RegexBuilder};
use serde_json::Value;
use swage_core::GatewayError;
use swage_protocol::client::conversation::{
    ConversationMatch, ConversationSearchQuery, ConversationSearchResponse, MessageOrigin,
};
use uuid::Uuid;

use super::{ConversationService, MessageView, SessionListing};
use crate::answer_masking::mask_thread_detail;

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
        let pattern = RegexBuilder::new(&regex::escape(&query.text))
            .case_insensitive(true)
            .build()
            .map_err(|error| GatewayError::ValidationError(error.to_string()))?;
        let cursor: Option<Cursor> = query
            .cursor
            .as_deref()
            .map(serde_json::from_str)
            .transpose()
            .map_err(|_| GatewayError::ValidationError("Invalid search cursor.".into()))?;
        let general = self.topic_store.general_scope().await?.id;
        let mut sessions = self
            .storage
            .list_recent_sessions(SessionListing {
                include_archived: true,
                ..Default::default()
            })
            .await?;
        sessions.sort_unstable_by_key(|row| (row.session.created_at, row.session.id));
        let mut page = ConversationSearchResponse::default();
        for row in sessions.into_iter().rev() {
            let session = row.session;
            let session_key = (session.created_at, session.id);
            if cursor.is_some_and(|((first, _, _), _)| session_key > first) {
                continue;
            }
            let mut threads = self.storage.list_by_session(session.id).await?;
            threads.sort_unstable_by_key(|thread| (thread.created_at, thread.id));
            for thread in threads.into_iter().rev() {
                let thread_key = (thread.created_at, thread.id);
                if cursor.is_some_and(|((s, t, _), _)| (session_key, thread_key) > (s, t)) {
                    continue;
                }
                let mut detail = self.get_thread_detail(thread.id).await?;
                // Mask before matching as well as on delivery. Otherwise a
                // hit reveals a secret fragment even if the excerpt hides it.
                let secrets = self.storage.registered_secret_values().current();
                if !secrets.is_empty() {
                    mask_thread_detail(&mut detail, &secrets);
                }
                for message in detail.messages.iter().rev() {
                    let key = (session_key, thread_key, message.position);
                    if cursor.is_some_and(|(start, _)| key > start) {
                        continue;
                    }
                    let skip = match cursor {
                        Some((start, ordinal)) if start == key => ordinal,
                        _ => 0,
                    };
                    for (ordinal, (tool, excerpt)) in
                        matches_in(message, &pattern).enumerate().skip(skip)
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
                            thread_id: thread.id,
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
        }
        Ok(page)
    }
}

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

// Read decoded strings so quotes, backslashes and line breaks match
// literally even inside structured results.
fn result_excerpt(value: &Value, pattern: &Regex) -> Option<String> {
    match value {
        Value::String(text) => excerpt(text, pattern),
        Value::Object(fields) => fields.iter().find_map(|(key, value)| {
            excerpt(key, pattern).or_else(|| result_excerpt(value, pattern))
        }),
        Value::Array(values) => values.iter().find_map(|v| result_excerpt(v, pattern)),
        scalar => excerpt(&scalar.to_string(), pattern),
    }
}

fn excerpt(text: &str, pattern: &Regex) -> Option<String> {
    let found = pattern.find(text)?;
    let start = text[..found.start()]
        .char_indices()
        .rev()
        .nth(CONTEXT - 1)
        .map_or(0, |(index, _)| index);
    let end = text[found.end()..]
        .char_indices()
        .nth(CONTEXT)
        .map_or(text.len(), |(index, _)| found.end() + index);
    let mut snippet = String::new();
    if start > 0 {
        snippet.push('…');
    }
    snippet.push_str(&text[start..end]);
    if end < text.len() {
        snippet.push('…');
    }
    Some(snippet)
}
