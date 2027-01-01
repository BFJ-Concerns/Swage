//! SQLite implementation of [`AgentMessageStore`].
//!
//! Follows the same `with_conn` + row-mapping pattern as the approval store.
//! Status transitions use optimistic concurrency: `WHERE status = 'pending'`
//! ensures only one transition succeeds when concurrent deliveries race.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use rusqlite::{OptionalExtension, params};
use uuid::Uuid;

use swage_core::{MessageStatus, StorageError};

use crate::model::{AgentMessage, NewAgentMessage, ResultInAnswer};
use crate::sqlite::SqliteStorage;
use crate::store::AgentMessageStore;

// ---------------------------------------------------------------------------
// Parse helpers (private, following per-module duplication pattern)
// ---------------------------------------------------------------------------

/// A simple wrapper to shuttle parse-error strings through rusqlite's error type.
#[derive(Debug)]
struct ParseError(String);

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for ParseError {}

fn parse_uuid(s: &str) -> rusqlite::Result<Uuid> {
    Uuid::parse_str(s).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(
            0,
            rusqlite::types::Type::Text,
            Box::new(ParseError(e.to_string())),
        )
    })
}

fn parse_dt(s: &str) -> rusqlite::Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s)
        .map(|dt| dt.with_timezone(&Utc))
        .map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(
                0,
                rusqlite::types::Type::Text,
                Box::new(ParseError(e.to_string())),
            )
        })
}

fn parse_json(text: &str, col: usize) -> rusqlite::Result<serde_json::Value> {
    serde_json::from_str(text).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(
            col,
            rusqlite::types::Type::Text,
            Box::new(ParseError(e.to_string())),
        )
    })
}

fn parse_error(col: usize, msg: String) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        col,
        rusqlite::types::Type::Text,
        Box::new(ParseError(msg)),
    )
}

// ---------------------------------------------------------------------------
// Row mapping
// ---------------------------------------------------------------------------

/// Column order: id, sender_agent_id, recipient_agent_id, kind, correlation_id,
/// payload, status, failure_reason, created_at, delivered_at, topic_id, expires_at_ms
fn row_to_agent_message(row: &rusqlite::Row<'_>) -> rusqlite::Result<AgentMessage> {
    let id: String = row.get(0)?;
    let sender_agent_id: String = row.get(1)?;
    let recipient_agent_id: String = row.get(2)?;
    let kind_str: String = row.get(3)?;
    let correlation_id_str: Option<String> = row.get(4)?;
    let payload_str: String = row.get(5)?;
    let status_str: String = row.get(6)?;
    let failure_reason: Option<String> = row.get(7)?;
    let created_at_str: String = row.get(8)?;
    let delivered_at_str: Option<String> = row.get(9)?;

    let topic: Option<String> = row.get(10)?;
    let topic_id = topic.as_deref().map(parse_uuid).transpose()?;
    let id = parse_uuid(&id)?;
    let correlation_id = correlation_id_str.as_deref().map(parse_uuid).transpose()?;
    let payload = parse_json(&payload_str, 5)?;
    let kind = kind_str
        .parse::<swage_core::MessageKind>()
        .map_err(|e| parse_error(3, e.to_string()))?;
    let status = status_str
        .parse::<swage_core::MessageStatus>()
        .map_err(|e| parse_error(6, e.to_string()))?;
    let created_at = parse_dt(&created_at_str)?;
    let delivered_at = delivered_at_str.as_deref().map(parse_dt).transpose()?;

    Ok(AgentMessage {
        id,
        topic_id,
        expires_at_ms: Some(row.get(11)?),
        sender_agent_id,
        recipient_agent_id,
        kind,
        correlation_id,
        payload,
        status,
        failure_reason,
        created_at,
        delivered_at,
    })
}

// ---------------------------------------------------------------------------
// Trait implementation
// ---------------------------------------------------------------------------

/// The results that a call still running is to give in its answer.
pub(super) fn results_being_answered() -> String {
    format!(
        "SELECT g.agent_message_id FROM delegation_answers g
         JOIN tool_calls c ON c.id = g.tool_call_id AND c.status IS NULL
         JOIN turns t ON t.id = c.turn_id AND t.state IN {}",
        super::turn::LIVE_TURN_STATES
    )
}

/// Take the results that a call gives in its answer out of the mailbox, in the
/// write that records the answer. One a program's own call was given is the
/// program's to give, and goes with the answer of the call that runs it. An
/// ending without an answer leaves them all waiting.
pub(super) fn settle_answer(
    conn: &rusqlite::Connection,
    tool_call_id: Uuid,
    status: &str,
) -> rusqlite::Result<()> {
    let id = tool_call_id.to_string();
    // A waiting delegate gives a child's failure as its own error.
    // A failed wait or enclosing script, in contrast, gave no answers.
    let child_error = status == "error"
        && conn.query_row(
            "SELECT EXISTS (
             SELECT 1 FROM delegation_answers g
             JOIN agent_messages a ON a.id = g.agent_message_id
             JOIN agent_messages d ON d.id = a.correlation_id
             WHERE g.tool_call_id = ?1 AND json_extract(d.payload, '$.wait_call_id') = ?1
               AND json_extract(a.payload, '$.error') IS NOT NULL
         )",
            [&id],
            |row| row.get::<_, bool>(0),
        )?;
    if status == "success" || child_error {
        let passed_on = conn.execute(
            "UPDATE delegation_answers SET tool_call_id = parent.id
             FROM tool_calls own JOIN tool_calls parent
               ON parent.turn_id = own.turn_id AND parent.call_id = own.parent_call_id
             WHERE delegation_answers.tool_call_id = ?1 AND own.id = ?1
               AND parent.status IS NULL",
            [&id],
        )?;
        if passed_on > 0 {
            return Ok(());
        }
        conn.execute(
            "UPDATE agent_messages
             SET status = CASE WHEN given.refused IS NULL THEN 'delivered' ELSE 'failed' END,
                 failure_reason = given.refused,
                 delivered_at = CASE WHEN given.refused IS NULL THEN ?2 END
             FROM delegation_answers given
             WHERE given.agent_message_id = agent_messages.id AND given.tool_call_id = ?1
               AND agent_messages.status = 'pending'",
            params![&id, Utc::now().to_rfc3339()],
        )?;
    }
    conn.execute(
        "DELETE FROM delegation_answers WHERE tool_call_id = ?1",
        [&id],
    )?;
    Ok(())
}

#[async_trait]
impl AgentMessageStore for SqliteStorage {
    async fn create_agent_message(
        &self,
        msg: NewAgentMessage,
    ) -> Result<AgentMessage, StorageError> {
        msg.validate()?;

        // Pre-serialise outside the closure — serde errors are not rusqlite errors.
        let payload_str = serde_json::to_string(&msg.payload)
            .map_err(|e| StorageError::QueryFailed(e.to_string()))?;

        let now = Utc::now();
        let expires_at_ms = msg.expires_at_ms(now)?;

        self.with_conn(move |conn| {
            let id = Uuid::new_v4();
            let now_str = now.to_rfc3339();
            let correlation_str = msg.correlation_id.map(|c| c.to_string());
            let kind_str = msg.kind.to_string();

            let tx = conn.unchecked_transaction()?;
            tx.execute(
                "INSERT INTO agent_messages
                    (id, sender_agent_id, recipient_agent_id, kind, correlation_id,
                     payload, status, created_at, topic_id, expires_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'pending', ?7, ?8, ?9)",
                params![
                    id.to_string(),
                    &msg.sender_agent_id,
                    &msg.recipient_agent_id,
                    &kind_str,
                    &correlation_str,
                    &payload_str,
                    &now_str,
                    msg.topic_id.map(|topic| topic.to_string()),
                    expires_at_ms,
                ],
            )?;

            // The child writes its result before its end hooks run. Bind
            // it to the waiting delegate call in the same write, so a poll
            // during the hooks cannot also send it as a message. A call
            // that ends without answering releases it like any other wait.
            if msg.kind == swage_core::MessageKind::Result {
                tx.execute(
                    "INSERT INTO delegation_answers (agent_message_id, tool_call_id)
                     SELECT ?1, c.id FROM agent_messages d
                     JOIN tool_calls c ON c.id = json_extract(d.payload, '$.wait_call_id')
                     WHERE d.id = ?2 AND d.kind = 'delegate' AND c.status IS NULL",
                    params![id.to_string(), correlation_str],
                )?;
            }
            tx.commit()?;

            Ok(AgentMessage {
                id,
                topic_id: msg.topic_id,
                expires_at_ms: Some(expires_at_ms),
                sender_agent_id: msg.sender_agent_id,
                recipient_agent_id: msg.recipient_agent_id,
                kind: msg.kind,
                correlation_id: msg.correlation_id,
                payload: msg.payload,
                status: MessageStatus::Pending,
                failure_reason: None,
                created_at: now,
                delivered_at: None,
            })
        })
        .await
    }

    async fn get_agent_message(&self, id: Uuid) -> Result<Option<AgentMessage>, StorageError> {
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT id, sender_agent_id, recipient_agent_id, kind, correlation_id,
                            payload, status, failure_reason, created_at, delivered_at, topic_id, expires_at_ms
                     FROM agent_messages WHERE id = ?1",
            )?;

            let result = stmt
                .query_row(params![id.to_string()], row_to_agent_message)
                .optional()?;

            Ok(result)
        })
        .await
    }

    async fn list_pending_for_agent(
        &self,
        agent_id: &str,
    ) -> Result<Vec<AgentMessage>, StorageError> {
        let agent_id = agent_id.to_string();
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT id, sender_agent_id, recipient_agent_id, kind, correlation_id,
                            payload, status, failure_reason, created_at, delivered_at, topic_id, expires_at_ms
                     FROM agent_messages
                     WHERE recipient_agent_id = ?1 AND status = 'pending'
                       AND id NOT IN ({})
                     ORDER BY created_at ASC",
                results_being_answered()
            ))?;

            let rows = stmt.query_map(params![&agent_id], row_to_agent_message)?;

            let mut messages = Vec::new();
            for row in rows {
                messages.push(row?);
            }
            Ok(messages)
        })
        .await
    }

    async fn update_agent_message_status(
        &self,
        id: Uuid,
        status: MessageStatus,
        failure_reason: Option<&str>,
    ) -> Result<bool, StorageError> {
        let status_str = status.to_string();
        let failure_reason = failure_reason.map(|s| s.to_string());
        let delivered_at = if status == MessageStatus::Delivered {
            Some(Utc::now().to_rfc3339())
        } else {
            None
        };

        self.with_conn(move |conn| {
            // Only transition from 'pending' — prevents duplicate delivery.
            let rows = conn.execute(
                "UPDATE agent_messages
                     SET status = ?1, failure_reason = ?2, delivered_at = ?3
                     WHERE id = ?4 AND status = 'pending'",
                params![&status_str, &failure_reason, &delivered_at, id.to_string(),],
            )?;
            // Whoever took it, a running turn is no longer being offered it.
            conn.execute(
                "DELETE FROM delegation_offers WHERE agent_message_id = ?1",
                [id.to_string()],
            )?;

            Ok(rows > 0)
        })
        .await
    }

    async fn update_agent_message_payload(
        &self,
        id: Uuid,
        payload: serde_json::Value,
    ) -> Result<(), StorageError> {
        let payload_str = payload.to_string();
        self.with_conn(move |conn| {
            conn.execute(
                "UPDATE agent_messages SET payload = ?1 WHERE id = ?2",
                params![&payload_str, id.to_string()],
            )?;
            Ok(())
        })
        .await
    }

    async fn find_delegate_for_thread(
        &self,
        thread_id: Uuid,
        started_by: DateTime<Utc>,
    ) -> Result<Option<AgentMessage>, StorageError> {
        let started_by = started_by.to_rfc3339();
        self.with_conn(move |conn| {
            conn.query_row(
                "SELECT id, sender_agent_id, recipient_agent_id, kind, correlation_id,
                        payload, status, failure_reason, created_at, delivered_at, topic_id, expires_at_ms
                 FROM agent_messages
                 WHERE kind = 'delegate'
                   AND json_extract(payload, '$._thread_id') = ?1
                   AND created_at <= ?2
                 ORDER BY created_at DESC
                 LIMIT 1",
                params![thread_id.to_string(), started_by],
                row_to_agent_message,
            )
            .optional()
        })
        .await
    }

    async fn list_by_correlation(
        &self,
        correlation_id: Uuid,
    ) -> Result<Vec<AgentMessage>, StorageError> {
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT id, sender_agent_id, recipient_agent_id, kind, correlation_id,
                            payload, status, failure_reason, created_at, delivered_at, topic_id, expires_at_ms
                     FROM agent_messages
                     WHERE correlation_id = ?1
                     ORDER BY created_at ASC",
            )?;

            let rows = stmt.query_map(params![correlation_id.to_string()], row_to_agent_message)?;

            let mut messages = Vec::new();
            for row in rows {
                messages.push(row?);
            }
            Ok(messages)
        })
        .await
    }

    async fn expire_due_messages(&self) -> Result<u64, StorageError> {
        self.with_conn(move |conn| {
            let rows = conn.execute(
                "UPDATE agent_messages
                     SET status = 'failed', failure_reason = 'delivery timeout'
                     WHERE status = 'pending' AND expires_at_ms <= ?1
                       AND NOT (kind = 'result'
                                AND json_extract(payload, '$.parent_thread_id') IS NOT NULL)",
                params![Utc::now().timestamp_millis()],
            )?;

            Ok(rows as u64)
        })
        .await
    }

    async fn list_waiting_helper_results(&self) -> Result<Vec<AgentMessage>, StorageError> {
        self.with_conn(move |conn| {
            conn.prepare(
                "SELECT id, sender_agent_id, recipient_agent_id, kind, correlation_id,
                        payload, status, failure_reason, created_at, delivered_at, topic_id, expires_at_ms
                 FROM agent_messages
                 WHERE status = 'pending' AND kind = 'result'
                   AND json_extract(payload, '$.parent_thread_id') IS NOT NULL
                 ORDER BY created_at ASC",
            )?
            .query_map([], row_to_agent_message)?
            .collect()
        })
        .await
    }

    async fn last_helper_result(
        &self,
        parent_thread_id: Uuid,
        helper: &str,
    ) -> Result<Option<AgentMessage>, StorageError> {
        let name = helper.to_owned();
        let id = Uuid::parse_str(helper).ok().map(|id| id.to_string());
        self.with_conn(move |conn| {
            conn.query_row(
                "WITH RECURSIVE history(thread_id, before) AS (
                     SELECT ?1, NULL
                     UNION ALL
                     SELECT b.parent_thread_id, MIN(m.created_at, COALESCE(h.before, m.created_at))
                     FROM history h
                     JOIN thread_branches b ON b.child_thread_id = h.thread_id
                     JOIN messages m ON m.id = b.branched_from_message_id
                 )
                 SELECT a.id, a.sender_agent_id, a.recipient_agent_id, a.kind, a.correlation_id,
                        a.payload, a.status, a.failure_reason, a.created_at, a.delivered_at,
                        a.topic_id, a.expires_at_ms
                 FROM agent_messages a
                 JOIN history h ON h.thread_id = json_extract(a.payload, '$.parent_thread_id')
                 WHERE a.kind = 'result'
                   AND (h.before IS NULL OR a.delivered_at < h.before)
                   AND (a.correlation_id = ?2
                        OR json_extract(a.payload, '$.child_session_id') = ?2
                        OR json_extract(a.payload, '$.child_name') = ?3)
                 ORDER BY a.created_at DESC LIMIT 1",
                params![parent_thread_id.to_string(), id, name],
                row_to_agent_message,
            )
            .optional()
        })
        .await
    }

    async fn give_results_in_answer(
        &self,
        tool_call_id: Uuid,
        results: Vec<ResultInAnswer>,
    ) -> Result<crate::model::HelperDeliveries, StorageError> {
        self.with_conn(move |conn| {
            let tx = conn.unchecked_transaction()?;
            let being_answered = results_being_answered();
            let mut taken = crate::model::HelperDeliveries::default();
            for ResultInAnswer {
                message_id,
                mut refused,
            } in results
            {
                self.mask_option(&mut refused);
                let id = message_id.to_string();
                // A transport write and its receipt can be a whole model
                // request apart. A turn that ended without a receipt leaves
                // the message available again.
                let sending: bool = tx.query_row(
                    &format!(
                        "SELECT EXISTS (
                         SELECT 1 FROM delegation_offers o JOIN turns t ON t.id = o.turn_id
                         WHERE o.agent_message_id = ?1 AND o.sending AND t.state IN {}
                     )",
                        super::turn::LIVE_TURN_STATES
                    ),
                    [&id],
                    |row| row.get(0),
                )?;
                if sending {
                    taken.in_conversation.push(message_id);
                    continue;
                }
                let added = tx.execute(
                    &format!(
                        "INSERT INTO delegation_answers (agent_message_id, tool_call_id, refused)
                         SELECT a.id, c.id, ?3
                         FROM agent_messages a
                         JOIN tool_calls c ON c.id = ?2 AND c.status IS NULL
                         WHERE a.id = ?1 AND a.kind = 'result' AND a.status = 'pending'
                           AND a.id NOT IN ({being_answered})
                         ON CONFLICT (agent_message_id) DO UPDATE
                             SET tool_call_id = excluded.tool_call_id, refused = excluded.refused"
                    ),
                    params![&id, tool_call_id.to_string(), &refused],
                )?;
                if added > 0 {
                    // A running turn is no longer being offered it.
                    tx.execute(
                        "DELETE FROM delegation_offers WHERE agent_message_id = ?1",
                        [&id],
                    )?;
                    taken.in_answer.push(message_id);
                }
            }
            tx.commit()?;
            Ok(taken)
        })
        .await
    }

    async fn list_unanswered_helpers(&self) -> Result<Vec<AgentMessage>, StorageError> {
        self.with_conn(move |conn| {
            conn.prepare(
                "SELECT id, sender_agent_id, recipient_agent_id, kind, correlation_id,
                        payload, status, failure_reason, created_at, delivered_at, topic_id, expires_at_ms
                 FROM agent_messages d
                 WHERE kind = 'delegate'
                   AND json_extract(payload, '$.completion_mode') = 'detach'
                   AND json_extract(payload, '$._turn_id') IS NOT NULL
                   AND NOT EXISTS (SELECT 1 FROM agent_messages r
                                   WHERE r.correlation_id = d.id AND r.kind = 'result')
                 ORDER BY created_at ASC",
            )?
            .query_map([], row_to_agent_message)?
            .collect()
        })
        .await
    }

    async fn helper_failures_in_a_row(
        &self,
        thread_id: Uuid,
    ) -> Result<crate::model::HelperFailures, StorageError> {
        self.with_conn(move |conn| {
            conn.query_row(
                "WITH results AS (
                     SELECT a.created_at,
                            COALESCE(t.parent_turn_id, a.id) AS sent_by,
                            json_extract(a.payload, '$.error') IS NOT NULL AS failed
                     FROM agent_messages a
                     LEFT JOIN turns t ON t.id = json_extract(a.payload, '$.child_turn_id')
                     WHERE a.kind = 'result'
                       AND json_extract(a.payload, '$.parent_thread_id') = ?1
                       AND json_extract(a.payload, '$.stopped') IS NOT 1
                 )
                 SELECT COUNT(*), COUNT(DISTINCT sent_by) FROM results
                 WHERE sent_by NOT IN (SELECT sent_by FROM results WHERE NOT failed)
                   AND created_at > COALESCE(
                       (SELECT MAX(created_at) FROM results WHERE NOT failed), '')
                   AND created_at > COALESCE(
                       (SELECT MAX(created_at) FROM messages
                        WHERE thread_id = ?1 AND origin = 'user'), '')",
                [thread_id.to_string()],
                |row| {
                    Ok(crate::model::HelperFailures {
                        helpers: row.get(0)?,
                        turns: row.get(1)?,
                    })
                },
            )
        })
        .await
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use swage_core::MessageKind;

    async fn make_storage() -> SqliteStorage {
        SqliteStorage::in_memory().unwrap()
    }

    fn delegate_msg() -> NewAgentMessage {
        NewAgentMessage {
            topic_id: None,
            lifetime_secs: 86_400,
            sender_agent_id: "agent-a".into(),
            recipient_agent_id: "agent-b".into(),
            kind: MessageKind::Delegate,
            correlation_id: None,
            payload: serde_json::json!({"task": "summarise report"}),
        }
    }

    /// The delegate that started a child thread is found by the thread the
    /// executor annotated it with; a thread no delegate names has none.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_delegate_is_found_by_the_child_thread_it_was_annotated_with() {
        let storage = make_storage().await;
        let delegate = storage
            .create_agent_message(NewAgentMessage {
                topic_id: None,
                lifetime_secs: 86_400,
                sender_agent_id: "parent".into(),
                recipient_agent_id: "child".into(),
                kind: MessageKind::Delegate,
                correlation_id: None,
                payload: serde_json::json!({ "task": "look into it" }),
            })
            .await
            .unwrap();
        let thread_id = Uuid::new_v4();
        let mut payload = delegate.payload.clone();
        payload["_thread_id"] = serde_json::json!(thread_id.to_string());
        storage
            .update_agent_message_payload(delegate.id, payload)
            .await
            .unwrap();

        let after = delegate.created_at + chrono::Duration::seconds(1);
        let found = storage
            .find_delegate_for_thread(thread_id, after)
            .await
            .unwrap();
        assert_eq!(found.map(|m| m.id), Some(delegate.id));
        assert!(
            storage
                .find_delegate_for_thread(Uuid::new_v4(), after)
                .await
                .unwrap()
                .is_none()
        );

        // A named child's thread is reused: a second delegation to it is a
        // newer delegate, and a turn started before it still resolves to
        // the first.
        let later = storage
            .create_agent_message(NewAgentMessage {
                topic_id: None,
                lifetime_secs: 86_400,
                sender_agent_id: "parent".into(),
                recipient_agent_id: "child".into(),
                kind: MessageKind::Delegate,
                correlation_id: None,
                payload: serde_json::json!({ "task": "look again", "_thread_id": thread_id.to_string() }),
            })
            .await
            .unwrap();
        assert_eq!(
            storage
                .find_delegate_for_thread(thread_id, delegate.created_at)
                .await
                .unwrap()
                .map(|m| m.id),
            Some(delegate.id),
            "a turn started at the first delegate's moment belongs to it"
        );
        assert_eq!(
            storage
                .find_delegate_for_thread(
                    thread_id,
                    later.created_at + chrono::Duration::seconds(1)
                )
                .await
                .unwrap()
                .map(|m| m.id),
            Some(later.id)
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn create_and_get() {
        let storage = make_storage().await;
        let msg = storage.create_agent_message(delegate_msg()).await.unwrap();

        assert_eq!(msg.sender_agent_id, "agent-a");
        assert_eq!(msg.recipient_agent_id, "agent-b");
        assert_eq!(msg.kind, MessageKind::Delegate);
        assert_eq!(msg.status, MessageStatus::Pending);
        assert!(msg.correlation_id.is_none());
        assert!(msg.failure_reason.is_none());
        assert!(msg.delivered_at.is_none());

        let fetched = storage.get_agent_message(msg.id).await.unwrap().unwrap();
        assert_eq!(fetched.id, msg.id);
        assert_eq!(fetched.kind, MessageKind::Delegate);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn get_nonexistent_returns_none() {
        let storage = make_storage().await;
        let result = storage.get_agent_message(Uuid::new_v4()).await.unwrap();
        assert!(result.is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn list_pending_for_agent_filters_correctly() {
        let storage = make_storage().await;

        // Create two messages for agent-b, one for agent-c.
        let m1 = storage.create_agent_message(delegate_msg()).await.unwrap();
        let m2 = storage
            .create_agent_message(NewAgentMessage {
                topic_id: None,
                lifetime_secs: 86_400,
                sender_agent_id: "agent-a".into(),
                recipient_agent_id: "agent-b".into(),
                kind: MessageKind::Shutdown,
                correlation_id: None,
                payload: serde_json::json!({}),
            })
            .await
            .unwrap();
        let _m3 = storage
            .create_agent_message(NewAgentMessage {
                topic_id: None,
                lifetime_secs: 86_400,
                sender_agent_id: "agent-a".into(),
                recipient_agent_id: "agent-c".into(),
                kind: MessageKind::Delegate,
                correlation_id: None,
                payload: serde_json::json!({}),
            })
            .await
            .unwrap();

        let pending = storage.list_pending_for_agent("agent-b").await.unwrap();
        assert_eq!(pending.len(), 2);
        assert_eq!(pending[0].id, m1.id);
        assert_eq!(pending[1].id, m2.id);

        // Mark m1 as delivered — no longer in pending list.
        storage
            .update_agent_message_status(m1.id, MessageStatus::Delivered, None)
            .await
            .unwrap();
        let pending = storage.list_pending_for_agent("agent-b").await.unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].id, m2.id);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn update_status_atomic_transition() {
        let storage = make_storage().await;
        let msg = storage.create_agent_message(delegate_msg()).await.unwrap();

        // First transition succeeds.
        let ok = storage
            .update_agent_message_status(msg.id, MessageStatus::Delivered, None)
            .await
            .unwrap();
        assert!(ok);

        // Verify delivered_at is set.
        let updated = storage.get_agent_message(msg.id).await.unwrap().unwrap();
        assert_eq!(updated.status, MessageStatus::Delivered);
        assert!(updated.delivered_at.is_some());

        // Second transition fails — already terminal.
        let nope = storage
            .update_agent_message_status(msg.id, MessageStatus::Failed, Some("too late"))
            .await
            .unwrap();
        assert!(!nope);

        // Status unchanged.
        let still = storage.get_agent_message(msg.id).await.unwrap().unwrap();
        assert_eq!(still.status, MessageStatus::Delivered);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn update_status_to_failed_with_reason() {
        let storage = make_storage().await;
        let msg = storage.create_agent_message(delegate_msg()).await.unwrap();

        let ok = storage
            .update_agent_message_status(msg.id, MessageStatus::Failed, Some("agent not found"))
            .await
            .unwrap();
        assert!(ok);

        let updated = storage.get_agent_message(msg.id).await.unwrap().unwrap();
        assert_eq!(updated.status, MessageStatus::Failed);
        assert_eq!(updated.failure_reason.as_deref(), Some("agent not found"));
        assert!(updated.delivered_at.is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn list_by_correlation_groups_messages() {
        let storage = make_storage().await;
        let correlation = Uuid::new_v4();

        // Delegate (origin).
        let _delegate = storage
            .create_agent_message(NewAgentMessage {
                topic_id: None,
                lifetime_secs: 86_400,
                sender_agent_id: "agent-a".into(),
                recipient_agent_id: "agent-b".into(),
                kind: MessageKind::Delegate,
                correlation_id: None,
                payload: serde_json::json!({"task": "work"}),
            })
            .await
            .unwrap();

        // Result correlated to the delegate.
        let _result = storage
            .create_agent_message(NewAgentMessage {
                topic_id: None,
                lifetime_secs: 86_400,
                sender_agent_id: "agent-b".into(),
                recipient_agent_id: "agent-a".into(),
                kind: MessageKind::Result,
                correlation_id: Some(correlation),
                payload: serde_json::json!({"output": "done"}),
            })
            .await
            .unwrap();

        // Cancel also correlated.
        let _cancel = storage
            .create_agent_message(NewAgentMessage {
                topic_id: None,
                lifetime_secs: 86_400,
                sender_agent_id: "agent-a".into(),
                recipient_agent_id: "agent-b".into(),
                kind: MessageKind::Cancel,
                correlation_id: Some(correlation),
                payload: serde_json::json!({}),
            })
            .await
            .unwrap();

        let correlated = storage.list_by_correlation(correlation).await.unwrap();
        assert_eq!(correlated.len(), 2);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn expire_stale_messages_transitions_to_failed() {
        let storage = make_storage().await;
        let _msg = storage
            .create_agent_message(NewAgentMessage {
                lifetime_secs: 0,
                ..delegate_msg()
            })
            .await
            .unwrap();

        // Zero-duration TTL forces immediate expiry.
        let expired = storage.expire_due_messages().await.unwrap();
        assert_eq!(expired, 1);

        let updated = storage.get_agent_message(_msg.id).await.unwrap().unwrap();
        assert_eq!(updated.status, MessageStatus::Failed);
        assert_eq!(updated.failure_reason.as_deref(), Some("delivery timeout"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn expire_skips_already_delivered() {
        let storage = make_storage().await;
        let msg = storage
            .create_agent_message(NewAgentMessage {
                lifetime_secs: 0,
                ..delegate_msg()
            })
            .await
            .unwrap();

        // Mark as delivered first.
        storage
            .update_agent_message_status(msg.id, MessageStatus::Delivered, None)
            .await
            .unwrap();

        // Expiry should not affect delivered messages.
        let expired = storage.expire_due_messages().await.unwrap();
        assert_eq!(expired, 0);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn create_agent_message_rejects_result_without_correlation_id() {
        let storage = make_storage().await;

        let result = storage
            .create_agent_message(NewAgentMessage {
                topic_id: None,
                lifetime_secs: 86_400,
                sender_agent_id: "agent-b".into(),
                recipient_agent_id: "agent-a".into(),
                kind: MessageKind::Result,
                correlation_id: None,
                payload: serde_json::json!({"output": "done"}),
            })
            .await;

        assert!(matches!(result, Err(StorageError::ConstraintViolation(_))));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn create_agent_message_rejects_delegate_with_correlation_id() {
        let storage = make_storage().await;

        let result = storage
            .create_agent_message(NewAgentMessage {
                topic_id: None,
                lifetime_secs: 86_400,
                sender_agent_id: "agent-a".into(),
                recipient_agent_id: "agent-b".into(),
                kind: MessageKind::Delegate,
                correlation_id: Some(Uuid::new_v4()),
                payload: serde_json::json!({"task": "work"}),
            })
            .await;

        assert!(matches!(result, Err(StorageError::ConstraintViolation(_))));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn update_payload_persists_new_value() {
        let storage = make_storage().await;
        let msg = storage.create_agent_message(delegate_msg()).await.unwrap();
        assert_eq!(msg.payload["task"], "summarise report");

        // Add a _thread_id annotation — the real use case for this method.
        let new_payload = serde_json::json!({
            "task": "summarise report",
            "_thread_id": "deadbeef-0000-0000-0000-000000000001",
        });
        storage
            .update_agent_message_payload(msg.id, new_payload.clone())
            .await
            .unwrap();

        let updated = storage.get_agent_message(msg.id).await.unwrap().unwrap();
        assert_eq!(updated.payload, new_payload);
        assert_eq!(
            updated.payload["_thread_id"],
            "deadbeef-0000-0000-0000-000000000001"
        );
        // Original fields preserved.
        assert_eq!(updated.payload["task"], "summarise report");
    }
}
