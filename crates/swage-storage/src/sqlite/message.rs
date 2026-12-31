use async_trait::async_trait;
use chrono::{DateTime, Utc};
use rusqlite::{OptionalExtension, params};
use std::collections::HashSet;
use std::str::FromStr;
use uuid::Uuid;

use swage_core::{Role, StorageError};

use crate::model::{
    AppendMessage, Message, MessageHistory, MessageOrigin, NewMessage, QueuedInputAdmission,
    QueuedMessageRefusal, VetoedMessage,
};
use crate::sqlite::SqliteStorage;
use crate::store::{MessageStore, RecordedText};

// ---------------------------------------------------------------------------
// Row mapping
// ---------------------------------------------------------------------------

/// Column order consumed by `row_to_message`.
const MESSAGE_COLUMNS: &str = "id, thread_id, turn_id, role, content, position, agent_id,
                        tool_call_id, tool_name, created_at, attachments, origin, delivered, transcript_only, client_id, workflow_run_id";

fn row_to_message(row: &rusqlite::Row<'_>) -> rusqlite::Result<Message> {
    let id: String = row.get(0)?;
    let thread_id: String = row.get(1)?;
    let turn_id: Option<String> = row.get(2)?;
    let created: String = row.get(9)?;
    let attachments: String = row.get(10)?;
    let origin: String = row.get(11)?;
    let delivered: bool = row.get(12)?;
    let client_id: Option<String> = row.get(14)?;

    let role: String = row.get(3)?;

    Ok(Message {
        workflow_run_id: row
            .get::<_, Option<String>>(15)?
            .map(read_uuid)
            .transpose()?,
        id: parse_uuid(&id)?,
        client_id: client_id.as_deref().map(parse_uuid).transpose()?,
        thread_id: parse_uuid(&thread_id)?,
        turn_id: turn_id.as_deref().map(parse_uuid).transpose()?,
        role: Role::from_str(&role).map_err(|err| {
            rusqlite::Error::FromSqlConversionFailure(3, rusqlite::types::Type::Text, Box::new(err))
        })?,
        origin: origin.parse::<MessageOrigin>().map_err(|err| {
            rusqlite::Error::FromSqlConversionFailure(11, rusqlite::types::Type::Text, err.into())
        })?,
        delivered,
        history: if row.get::<_, bool>(13)? {
            MessageHistory::TranscriptOnly
        } else {
            MessageHistory::Replay
        },
        content: row.get(4)?,
        attachments: parse_attachments(&attachments)?,
        position: row.get(5)?,
        agent_id: row.get(6)?,
        tool_call_id: row.get(7)?,
        tool_name: row.get(8)?,
        created_at: parse_dt(&created)?,
    })
}

/// The stored attachment array. Storage holds the parts as opaque JSON; a
/// column that is not a JSON array is corruption, reported as such rather
/// than read as "no attachments".
fn parse_attachments(stored: &str) -> rusqlite::Result<Vec<serde_json::Value>> {
    serde_json::from_str(stored).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(10, rusqlite::types::Type::Text, Box::new(error))
    })
}

pub(crate) fn encode_attachments(attachments: &[serde_json::Value]) -> rusqlite::Result<String> {
    serde_json::to_string(attachments)
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))
}

fn parse_uuid(s: &str) -> rusqlite::Result<Uuid> {
    s.parse::<Uuid>().map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e))
    })
}

fn parse_dt(s: &str) -> rusqlite::Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s)
        .map(|d| d.with_timezone(&Utc))
        .map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e))
        })
}

// ---------------------------------------------------------------------------
// MessageStore
// ---------------------------------------------------------------------------

/// Append `message`, its content already masked, after the last message of
/// its thread, in the caller's write.
pub(super) fn append_message_row(
    conn: &rusqlite::Connection,
    message: AppendMessage,
    history: MessageHistory,
) -> rusqlite::Result<Message> {
    let id = Uuid::new_v4();
    let now = Utc::now();
    let now_str = now.to_rfc3339();
    let position = conn.query_row(
        "SELECT COALESCE(MAX(position) + 1, 0)
         FROM messages
         WHERE thread_id = ?1",
        params![message.thread_id.to_string()],
        |row| row.get::<_, i32>(0),
    )?;

    conn.execute(
        "INSERT INTO messages
             (id, thread_id, turn_id, role, content, position, agent_id, tool_call_id, tool_name, created_at, attachments, origin, delivered, transcript_only, client_id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
        params![
            id.to_string(),
            message.thread_id.to_string(),
            message.turn_id.map(|turn_id| turn_id.to_string()),
            message.role.to_string(),
            &message.content,
            position,
            &message.agent_id,
            Option::<&str>::None,
            Option::<&str>::None,
            &now_str,
            encode_attachments(&message.attachments)?,
            message.origin.as_str(),
            message.delivered,
            history == MessageHistory::TranscriptOnly,
            message.client_id.map(|id| id.to_string()),
        ],
    )?;

    Ok(Message {
        workflow_run_id: None,
        id,
        client_id: message.client_id,
        thread_id: message.thread_id,
        attachments: message.attachments,
        turn_id: message.turn_id,
        role: message.role,
        origin: message.origin,
        delivered: message.delivered,
        history,
        content: message.content,
        position,
        agent_id: message.agent_id,
        tool_call_id: None,
        tool_name: None,
        created_at: now,
    })
}

fn read_uuid(text: String) -> rusqlite::Result<Uuid> {
    Uuid::parse_str(&text).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(error))
    })
}

fn append_veto_notice(
    conn: &rusqlite::Connection,
    turn_id: Uuid,
    thread_id: Uuid,
    agent_id: String,
    content: String,
) -> rusqlite::Result<()> {
    append_message_row(
        conn,
        AppendMessage {
            client_id: None,
            thread_id,
            turn_id: Some(turn_id),
            role: Role::User,
            origin: MessageOrigin::Platform,
            delivered: true,
            content,
            attachments: Vec::new(),
            agent_id,
        },
        MessageHistory::Replay,
    )?;
    Ok(())
}

pub(super) fn thread_messages(
    conn: &rusqlite::Connection,
    thread_id: Uuid,
) -> rusqlite::Result<Vec<Message>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {MESSAGE_COLUMNS}
                 FROM messages
                 WHERE thread_id = ?1
                 ORDER BY position ASC"
    ))?;
    let rows = stmt.query_map(params![thread_id.to_string()], row_to_message)?;
    rows.collect()
}

/// How long one look through recorded text keeps the store's connection from
/// the turns that write to it.
const LONGEST_LOOK: std::time::Duration = std::time::Duration::from_millis(20);

/// Where a search reads, a table at a time in the order its rows lie on
/// disk: a store not yet in memory is read several times slower thread by
/// thread. Each row gives its place, what it belongs to and its text.
#[derive(Clone, Copy)]
enum Searched {
    Messages,
    SubmittedInputs,
    ToolResults,
}

impl Searched {
    // Keep nulls in the cursor. Filtering in SQL can leave a single
    // rows.next() reading every turn before we can release the connection.
    fn rows(self) -> &'static str {
        match self {
            Self::Messages => {
                "SELECT rowid, thread_id, content FROM messages
                 WHERE rowid > ?1 ORDER BY rowid"
            }
            Self::SubmittedInputs => {
                "SELECT rowid, thread_id, inbound_audit ->> '$.submitted_inputs' FROM turns
                 WHERE rowid > ?1 ORDER BY rowid"
            }
            Self::ToolResults => {
                "SELECT rowid, turn_id, result FROM tool_calls
                 WHERE rowid > ?1 ORDER BY rowid"
            }
        }
    }

    fn holds(
        self,
        text: &str,
        wanted: &(dyn for<'a> Fn(RecordedText<'a>) -> bool + Send + Sync),
    ) -> rusqlite::Result<bool> {
        Ok(match self {
            Self::Messages => wanted(RecordedText::Message(text)),
            Self::ToolResults => wanted(RecordedText::ToolResult(text)),
            Self::SubmittedInputs => serde_json::from_str::<Vec<Option<String>>>(text)
                .map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(
                        2,
                        rusqlite::types::Type::Text,
                        Box::new(error),
                    )
                })?
                .iter()
                .flatten()
                .any(|text| wanted(RecordedText::Message(text))),
        })
    }
}

/// The threads found so far, and the turns of each. Neither is looked in
/// again, so words found everywhere cost no more than words found nowhere.
#[derive(Default)]
struct FoundThreads {
    threads: HashSet<String>,
    turns: HashSet<String>,
}

impl FoundThreads {
    fn add(&mut self, conn: &rusqlite::Connection, thread_id: String) -> rusqlite::Result<()> {
        let mut turns = conn.prepare_cached("SELECT id FROM turns WHERE thread_id = ?1")?;
        for turn in turns.query_map([&thread_id], |row| row.get(0))? {
            self.turns.insert(turn?);
        }
        self.threads.insert(thread_id);
        Ok(())
    }
}

#[async_trait]
impl MessageStore for SqliteStorage {
    async fn conversation_position(
        &self,
        thread_id: Uuid,
        current_turn_id: Option<Uuid>,
        reply_position: Option<i32>,
    ) -> Result<swage_protocol::plugin::ConversationPosition, StorageError> {
        self.with_conn(move |conn| {
            conn.query_row(
                "WITH prior AS (
                    SELECT role, delivered, turn_id FROM messages
                    WHERE thread_id = ?1 AND NOT transcript_only
                      AND (?2 IS NULL OR turn_id IS NOT ?2)
                      AND (?3 IS NULL OR position < COALESCE(
                          (SELECT MIN(position) FROM messages WHERE thread_id = ?1 AND turn_id = ?2),
                          ?3
                      ))
                 )
                 SELECT (SELECT COUNT(*) FROM prior WHERE role = 'assistant' AND NOT delivered),
                        (SELECT COUNT(*) FROM turns WHERE id IN (SELECT turn_id FROM prior)
                         AND (history_compacted OR EXISTS
                             (SELECT 1 FROM conversation_stretches WHERE turn_id = turns.id)))",
                params![thread_id.to_string(), current_turn_id.map(|id| id.to_string()), reply_position],
                |row| {
                    Ok(swage_protocol::plugin::ConversationPosition {
                        prior_assistant_replies: row.get(0)?,
                        prior_compacted_turns: row.get(1)?,
                    })
                },
            )
        })
        .await
    }

    async fn create_message(&self, mut message: NewMessage) -> Result<Message, StorageError> {
        self.mask(&mut message.content);
        self.with_conn(|conn| {
            let id = Uuid::new_v4();
            let now = Utc::now();
            let now_str = now.to_rfc3339();

            conn.execute(
                "INSERT INTO messages
                     (id, thread_id, turn_id, role, content, position, agent_id, tool_call_id, tool_name, created_at, attachments, origin, delivered)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                params![
                    id.to_string(),
                    message.thread_id.to_string(),
                    message.turn_id.map(|turn_id| turn_id.to_string()),
                    message.role.to_string(),
                    &message.content,
                    message.position,
                    &message.agent_id,
                    Option::<&str>::None, // tool_call_id — not in NewMessage; callers update separately
                    Option::<&str>::None, // tool_name — same
                    &now_str,
                    encode_attachments(&message.attachments)?,
                    message.origin.as_str(),
                    message.delivered,
                ],
            )?;

            Ok(Message {
                workflow_run_id: None,
                id,
                client_id: None,
                thread_id: message.thread_id,
                attachments: message.attachments,
                turn_id: message.turn_id,
                role: message.role,
                origin: message.origin,
                delivered: message.delivered,
                history: MessageHistory::Replay,
                content: message.content,
                position: message.position,
                agent_id: message.agent_id,
                tool_call_id: None,
                tool_name: None,
                created_at: now,
            })
        })
        .await
    }

    async fn append_message_with_history(
        &self,
        mut message: AppendMessage,
        history: MessageHistory,
    ) -> Result<Message, StorageError> {
        self.mask(&mut message.content);
        self.with_conn(|conn| {
            let tx = conn.unchecked_transaction()?;
            let saved = append_message_row(&tx, message, history)?;
            if saved.role == Role::Assistant
                && let Some(turn_id) = saved.turn_id
            {
                super::workflow::record_deliveries(
                    &tx,
                    turn_id,
                    super::context_snapshot::Requests::OfTurn,
                )?;
            }
            tx.commit()?;
            Ok(saved)
        })
        .await
    }

    async fn settle_queued_input(
        &self,
        turn_id: Uuid,
        admission: QueuedInputAdmission,
    ) -> Result<(), StorageError> {
        const AWAITING: &str = "turn_id = ?1 AND role = 'user' AND transcript_only = 1
            AND id IN (SELECT message_id FROM turn_input_accounts
                       WHERE batch_turn_id = ?1 AND outcome = 'awaiting')";
        let mut admission = admission;
        if let QueuedInputAdmission::Admitted(rows) = &mut admission {
            for (_, content) in rows {
                self.mask(content);
            }
        }
        self.with_conn(move |conn| {
            let tx = conn.unchecked_transaction()?;
            let turn_id = turn_id.to_string();
            let refused = matches!(
                admission,
                QueuedInputAdmission::Refused
                    | QueuedInputAdmission::Discarded
                    | QueuedInputAdmission::Unreached
            );
            match admission {
                QueuedInputAdmission::Admitted(rows) => {
                    // Do this under the same write transaction as admission.
                    // A Stop can land while the gateway waits for the store.
                    let options: Option<String> = tx
                        .query_row(
                            "SELECT json_extract(source, '$.queue.turn_options')
                         FROM turn_input_accounts WHERE batch_turn_id = ?1 AND outcome = 'awaiting'
                         AND json_array_length(source, '$.queue.turn_options.resume_turns') > 0",
                            [&turn_id],
                            |row| row.get(0),
                        )
                        .optional()?;
                    if let Some(options) = options {
                        let options = serde_json::from_str(&options).map_err(|error| {
                            rusqlite::Error::FromSqlConversionFailure(
                                0,
                                rusqlite::types::Type::Text,
                                Box::new(error),
                            )
                        })?;
                        if super::turn_queue::resumption_stopped(&tx, &options)? {
                            return Ok(Err(StorageError::ConstraintViolation(
                                "The work that asked for this login was stopped or removed.".into(),
                            )));
                        }
                    }
                    for (id, content) in rows {
                        let changed = tx.execute(
                            &format!(
                                "UPDATE messages SET content = ?2, transcript_only = 0
                                 WHERE id = ?3 AND {AWAITING}"
                            ),
                            params![turn_id, content, id.to_string()],
                        )?;
                        if changed == 0 {
                            continue;
                        }
                        tx.execute(
                            "UPDATE messages SET content = ?2, transcript_only = 0,
                                 branch_input_source_id = NULL
                             WHERE branch_input_source_id = ?1",
                            params![id.to_string(), content],
                        )?;
                        tx.execute(
                            "UPDATE turn_input_accounts SET outcome = 'admitted'
                             WHERE batch_turn_id = ?1 AND message_id = ?2 AND outcome = 'awaiting'",
                            params![turn_id, id.to_string()],
                        )?;
                    }
                }
                QueuedInputAdmission::Refused => {
                    tx.execute(
                        &format!(
                            "UPDATE messages SET branch_input_source_id = NULL
                             WHERE ({AWAITING}) OR branch_input_source_id IN
                                 (SELECT id FROM messages WHERE {AWAITING})"
                        ),
                        params![turn_id],
                    )?;
                }
                QueuedInputAdmission::Discarded => {
                    tx.execute(
                        &format!("DELETE FROM messages WHERE {AWAITING}"),
                        params![turn_id],
                    )?;
                }
                QueuedInputAdmission::Unreached => {}
            }
            if refused {
                tx.execute(
                    "UPDATE turn_input_accounts SET outcome = 'refused'
                     WHERE batch_turn_id = ?1 AND outcome = 'awaiting'",
                    params![turn_id],
                )?;
            }
            tx.commit()?;
            Ok(Ok(()))
        })
        .await?
    }

    async fn fail_inbound_veto(
        &self,
        turn_id: Uuid,
        reason: &str,
    ) -> Result<Vec<VetoedMessage>, StorageError> {
        let mut reason = reason.to_owned();
        self.mask(&mut reason);
        let mut notice = crate::model::INBOUND_VETO_NOTICE.to_owned();
        self.mask(&mut notice);
        self.with_conn(move |conn| {
            let tx = conn.unchecked_transaction()?;
            let id = turn_id.to_string();
            let target: Option<(String, String)> = tx.query_row(
                "UPDATE turns SET state = 'failed', completed_at = ?2, failure_message = ?3
                 WHERE id = ?1 AND state IN ('pending', 'processing', 'awaiting_approval', 'delegating')
                 RETURNING thread_id, agent_id",
                params![id, Utc::now().to_rfc3339(), reason],
                |row| Ok((row.get(0)?, row.get(1)?)),
            ).optional()?;
            let mut removed = Vec::new();
            if let Some((thread, agent)) = target {
                {
                    let mut statement = tx.prepare(
                        "DELETE FROM messages WHERE turn_id = ?1 AND id IN
                         (SELECT message_id FROM turn_input_accounts WHERE batch_turn_id = ?1 AND outcome = 'awaiting') RETURNING id, client_id",
                    )?;
                    removed = statement
                        .query_map(params![id], |row| {
                            Ok(VetoedMessage {
                                id: read_uuid(row.get(0)?)?,
                                client_id: row.get::<_, Option<String>>(1)?.map(read_uuid).transpose()?,
                            })
                        })?
                        .collect::<rusqlite::Result<Vec<_>>>()?;
                }
                tx.execute(
                    "UPDATE turn_input_accounts SET outcome = 'refused' WHERE batch_turn_id = ?1 AND outcome = 'awaiting'",
                    params![id],
                )?;
                append_veto_notice(&tx, turn_id, read_uuid(thread)?, agent, notice)?;
            }
            tx.commit()?;
            Ok(removed)
        }).await
    }

    async fn refuse_queued_message(
        &self,
        message_id: Uuid,
        refusal: QueuedMessageRefusal,
        explanation: &str,
    ) -> Result<Option<Uuid>, StorageError> {
        let mut explanation = explanation.to_owned();
        self.mask(&mut explanation);
        let mut notice = crate::model::INBOUND_VETO_NOTICE.to_owned();
        self.mask(&mut notice);
        self.with_conn(move |conn| {
            let tx = conn.unchecked_transaction()?;
            let awaiting = tx
                .query_row(
                    "SELECT m.thread_id, m.turn_id, m.content, t.agent_id,
                            json_extract(a.source, '$.attended'), m.origin IN ('workflow','schedule'), t.created_at
                     FROM messages m JOIN turns t ON t.id = m.turn_id
                     JOIN turn_input_accounts a ON a.message_id = m.id AND a.outcome = 'awaiting'
                     WHERE m.id = ?1 AND m.role = 'user' AND m.transcript_only = 1
                       AND t.state IN ('pending', 'processing', 'awaiting_approval', 'delegating')",
                    params![message_id.to_string()],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, String>(3)?,
                            row.get::<_, bool>(4)?,
                            row.get::<_, bool>(5)?,
                            row.get::<_, String>(6)?,
                        ))
                    },
                )
                .optional()?;
            let Some((
                thread_id,
                draining_turn_id,
                content,
                agent_id,
                attended,
                automation_owned,
                draining_created_at,
            )) = awaiting
            else {
                return Ok(None);
            };
            let refused_turn_id = Uuid::new_v4();
            // The refused message was asked before the turn it was split
            // from runs, so its turn is created just before that one: the
            // turn the rest of the batch runs stays the session's latest.
            let created_at = (DateTime::parse_from_rfc3339(&draining_created_at)
                .map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(
                        6,
                        rusqlite::types::Type::Text,
                        Box::new(error),
                    )
                })?
                .with_timezone(&Utc)
                - chrono::Duration::nanoseconds(1))
            .to_rfc3339();
            let now = Utc::now().to_rfc3339();
            tx.execute(
                "INSERT INTO turns (id, thread_id, agent_id, user_input, state, created_at, completed_at, parent_turn_id, attended, delivery_targets, automation_owned, failure_message)
                 VALUES (?1, ?2, ?3, ?4, 'failed', ?5, ?6, NULL, ?7, '[]', ?8, ?9)",
                params![
                    refused_turn_id.to_string(),
                    thread_id,
                    agent_id,
                    content,
                    created_at,
                    now,
                    attended,
                    automation_owned,
                    explanation,
                ],
            )?;
            tx.execute(
                "UPDATE turn_input_accounts SET outcome = 'refused', turn_id = ?2
                 WHERE message_id = ?1 AND outcome = 'awaiting'",
                params![message_id.to_string(), refused_turn_id.to_string()],
            )?;
            // A schedule's run goes with its brief: whoever looks for what
            // became of it finds this turn, and not the one that answers the
            // messages it was waiting beside.
            tx.execute(
                "UPDATE schedule_runs SET turn_id = ?2
                 WHERE id = (SELECT json_extract(source, '$.schedule_run_id')
                             FROM turn_input_accounts WHERE message_id = ?1)",
                params![message_id.to_string(), refused_turn_id.to_string()],
            )?;
            match refusal {
                QueuedMessageRefusal::Kept => {
                    tx.execute(
                        "UPDATE messages SET turn_id = ?2 WHERE id = ?1",
                        params![message_id.to_string(), refused_turn_id.to_string()],
                    )?;
                    tx.execute(
                        "UPDATE messages SET branch_input_source_id = NULL
                         WHERE branch_input_source_id = ?1",
                        params![message_id.to_string()],
                    )?;
                }
                QueuedMessageRefusal::Discarded => {
                    tx.execute("DELETE FROM messages WHERE id = ?1", params![message_id.to_string()])?;
                    append_veto_notice(&tx, refused_turn_id, read_uuid(thread_id)?, agent_id, notice)?;
                }
            }
            // The draining turn's input is the texts still queued for it,
            // joined as the drain joined them.
            let remaining = {
                let mut stmt = tx.prepare(
                    "SELECT content FROM messages
                     WHERE turn_id = ?1 AND role = 'user' AND transcript_only = 1
                     ORDER BY position ASC",
                )?;
                let rows = stmt.query_map(params![draining_turn_id], |row| row.get::<_, String>(0))?;
                rows.collect::<rusqlite::Result<Vec<_>>>()?
            };
            tx.execute(
                "UPDATE turns SET user_input = ?2 WHERE id = ?1",
                params![draining_turn_id, remaining.join("\n\n")],
            )?;
            tx.commit()?;
            Ok(Some(refused_turn_id))
        })
        .await
    }

    async fn thread_snapshot(
        &self,
        session_id: Uuid,
        thread_id: Uuid,
    ) -> Result<crate::model::ThreadSnapshot, StorageError> {
        self.with_conn(|conn| {
            let tx = conn.unchecked_transaction()?;
            let messages = thread_messages(&tx, thread_id)?;
            let turns = super::turn::thread_turns(&tx, thread_id)?;
            let queued = super::turn_queue::session_queue(&tx, session_id)?;
            tx.commit()?;
            Ok(crate::model::ThreadSnapshot {
                messages,
                turns,
                queued,
            })
        })
        .await
    }

    async fn threads_holding(
        &self,
        wanted: &(dyn for<'a> Fn(RecordedText<'a>) -> bool + Send + Sync),
    ) -> Result<Vec<Uuid>, StorageError> {
        let mut found = FoundThreads::default();
        for searched in [
            Searched::Messages,
            Searched::SubmittedInputs,
            Searched::ToolResults,
        ] {
            let mut read_to = 0_i64;
            let mut finished = false;
            while !finished {
                finished = self
                    .with_conn(|conn| {
                        let until = std::time::Instant::now() + LONGEST_LOOK;
                        let mut statement = conn.prepare_cached(searched.rows())?;
                        let mut rows = statement.query([read_to])?;
                        while let Some(row) = rows.next()? {
                            read_to = row.get(0)?;
                            let owner = row.get_ref(1)?.as_str()?;
                            let of_turn = matches!(searched, Searched::ToolResults);
                            let known = if of_turn {
                                &found.turns
                            } else {
                                &found.threads
                            };
                            if !known.contains(owner)
                                && let Some(text) = row.get_ref(2)?.as_str_or_null()?
                                && searched.holds(text, wanted)?
                            {
                                let thread = if of_turn {
                                    conn.prepare_cached(
                                        "SELECT thread_id FROM turns WHERE id = ?1",
                                    )?
                                    .query_row([owner], |row| row.get(0))?
                                } else {
                                    owner.to_owned()
                                };
                                found.add(conn, thread)?;
                            }
                            if std::time::Instant::now() >= until {
                                return Ok(false);
                            }
                        }
                        Ok(true)
                    })
                    .await?;
                // An uncontested connection lock can be ready every time.
                // Let Stop drop this future before taking the next slice.
                tokio::task::yield_now().await;
            }
        }
        found
            .threads
            .iter()
            .map(|id| parse_uuid(id).map_err(|error| StorageError::QueryFailed(error.to_string())))
            .collect()
    }

    async fn list_messages_by_thread(&self, thread_id: Uuid) -> Result<Vec<Message>, StorageError> {
        self.with_conn(|conn| thread_messages(conn, thread_id))
            .await
    }

    async fn get_latest_for_session(
        &self,
        session_id: Uuid,
    ) -> Result<Option<Message>, StorageError> {
        // Join through threads to locate the session's messages, then take the
        // most recently created one (ties broken by descending position).
        self.with_conn(|conn| {
            conn.query_row(
                "SELECT m.id, m.thread_id, m.turn_id, m.role, m.content, m.position, m.agent_id,
                        m.tool_call_id, m.tool_name, m.created_at, m.attachments, m.origin, m.delivered, m.transcript_only, m.client_id, m.workflow_run_id
                 FROM messages m
                 JOIN threads t ON m.thread_id = t.id
                 WHERE t.session_id = ?1
                 ORDER BY m.created_at DESC, m.position DESC
                 LIMIT 1",
                params![session_id.to_string()],
                row_to_message,
            )
            .optional()
        })
        .await
    }

    async fn get_message(&self, id: Uuid) -> Result<Option<Message>, StorageError> {
        self.with_conn(|conn| {
            conn.query_row(
                &format!(
                    "SELECT {MESSAGE_COLUMNS}
                 FROM messages
                 WHERE id = ?1"
                ),
                params![id.to_string()],
                row_to_message,
            )
            .optional()
        })
        .await
    }

    async fn delete_by_thread(&self, thread_id: Uuid) -> Result<(), StorageError> {
        self.with_conn(|conn| {
            conn.execute(
                "DELETE FROM messages WHERE thread_id = ?1",
                params![thread_id.to_string()],
            )?;
            Ok(())
        })
        .await
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use rusqlite::params;
    use swage_core::Role;
    use uuid::Uuid;

    use crate::model::{NewMessage, NewSession, NewTopic};
    use crate::store::{MessageStore, SessionStore, TopicStore};

    use super::*;

    // Create a topic → session → thread chain.
    //
    // Threads are inserted via raw SQL because the ThreadStore SQLite
    // implementation lives in a separate task and may not be wired yet.
    async fn make_thread() -> (SqliteStorage, Uuid, Uuid) {
        let storage = SqliteStorage::in_memory().unwrap();
        let topic = storage
            .create(NewTopic {
                name: "p".into(),
                slug: "p".into(),
            })
            .await
            .unwrap();
        let session = storage
            .create_session(NewSession {
                agent_id: "test-agent".to_string(),
                ..crate::fixtures::new_session(topic.id)
            })
            .await
            .unwrap();

        let thread_id = Uuid::new_v4();
        let now = Utc::now().to_rfc3339();
        storage
            .with_conn(|conn| {
                conn.execute(
                    "INSERT INTO threads (id, session_id, agent_id, created_at, updated_at)
                     VALUES (?1, ?2, 'test-agent', ?3, ?3)",
                    params![thread_id.to_string(), session.id.to_string(), &now],
                )?;
                Ok(())
            })
            .await
            .unwrap();

        (storage, session.id, thread_id)
    }

    fn new_msg(thread_id: Uuid, role: Role, content: &str, position: i32) -> NewMessage {
        NewMessage {
            agent_id: "test-agent".into(),
            ..crate::fixtures::new_message(thread_id, role, content, position)
        }
    }

    fn append_msg(thread_id: Uuid, role: Role, content: &str) -> AppendMessage {
        AppendMessage {
            agent_id: "test-agent".into(),
            ..crate::fixtures::append_message(thread_id, role, content)
        }
    }

    // --- origin ---

    #[tokio::test(flavor = "multi_thread")]
    async fn a_platform_authored_row_keeps_its_origin_apart_from_its_role() {
        // Role is what the provider sees; origin is who wrote it. A schedule's
        // brief rides the user role so the model treats it as the task, yet
        // the record must still say a person did not type it.
        let (storage, session_id, thread_id) = make_thread().await;
        let mut brief = append_msg(thread_id, Role::User, "Summarise the inbox.");
        brief.origin = MessageOrigin::Schedule;

        let appended = storage.append_message(brief).await.unwrap();
        assert_eq!(appended.origin, MessageOrigin::Schedule);
        assert_eq!(appended.role, Role::User);

        let listed = storage.list_messages_by_thread(thread_id).await.unwrap();
        assert_eq!(listed[0].origin, MessageOrigin::Schedule);
        let fetched = storage.get_message(appended.id).await.unwrap().unwrap();
        assert_eq!(fetched.origin, MessageOrigin::Schedule);
        let latest = storage
            .get_latest_for_session(session_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(latest.origin, MessageOrigin::Schedule);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_row_with_an_unknown_origin_is_refused_as_corruption() {
        // The column constraint refuses the write; a reader never has to
        // guess an origin from the role.
        let (storage, _, thread_id) = make_thread().await;
        let error = storage
            .with_conn(move |conn| {
                conn.execute(
                    "INSERT INTO messages (id, thread_id, turn_id, role, content, position, agent_id, tool_call_id, tool_name, created_at, attachments, origin)
                     VALUES (?1, ?2, NULL, 'user', 'x', 0, 'test-agent', NULL, NULL, ?3, '[]', 'guesswork')",
                    params![Uuid::new_v4().to_string(), thread_id.to_string(), Utc::now().to_rfc3339()],
                )?;
                Ok(())
            })
            .await;
        assert!(error.is_err(), "an unknown origin must not be stored");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_transcript_only_input_keeps_its_author_and_replay_policy() {
        let (storage, _, thread_id) = make_thread().await;
        let input = append_msg(thread_id, Role::User, "read this document");

        storage
            .append_message_with_history(input, MessageHistory::TranscriptOnly)
            .await
            .unwrap();

        let transcript = storage.list_messages_by_thread(thread_id).await.unwrap();
        assert_eq!(transcript.len(), 1);
        assert_eq!(transcript[0].origin, MessageOrigin::User);
        assert_eq!(transcript[0].history, MessageHistory::TranscriptOnly);
    }

    // --- attachments ---

    #[tokio::test(flavor = "multi_thread")]
    async fn append_stores_attachment_values_opaquely_and_reads_them_back() {
        let (storage, _, thread_id) = make_thread().await;
        let mut message = append_msg(thread_id, Role::User, "what is this?");
        message.attachments =
            vec![serde_json::json!({"kind": "image_url", "url": "https://example.test/cat.png"})];

        let appended = storage.append_message(message).await.unwrap();
        assert_eq!(appended.attachments.len(), 1);

        let listed = storage.list_messages_by_thread(thread_id).await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(
            listed[0].attachments,
            vec![serde_json::json!({"kind": "image_url", "url": "https://example.test/cat.png"})]
        );
        let fetched = storage.get_message(appended.id).await.unwrap().unwrap();
        assert_eq!(fetched.attachments, listed[0].attachments);

        let plain = storage
            .append_message(append_msg(thread_id, Role::Assistant, "a cat"))
            .await
            .unwrap();
        assert!(plain.attachments.is_empty());
    }

    // --- create_message and list_by_thread ---

    #[tokio::test(flavor = "multi_thread")]
    async fn create_and_list_by_thread() {
        let (storage, _, thread_id) = make_thread().await;

        storage
            .create_message(new_msg(thread_id, Role::User, "hello", 0))
            .await
            .unwrap();
        storage
            .create_message(new_msg(thread_id, Role::Assistant, "hi", 1))
            .await
            .unwrap();

        let msgs = storage.list_messages_by_thread(thread_id).await.unwrap();
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0].position, 0);
        assert_eq!(msgs[1].position, 1);
        assert_eq!(msgs[0].role, Role::User);
        assert_eq!(msgs[1].role, Role::Assistant);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn list_by_thread_returns_empty_for_unknown_thread() {
        let (storage, _, _) = make_thread().await;
        let msgs = storage
            .list_messages_by_thread(Uuid::new_v4())
            .await
            .unwrap();
        assert!(msgs.is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn list_by_thread_orders_by_position_ascending() {
        let (storage, _, thread_id) = make_thread().await;

        // Insert out of position order to verify the ORDER BY clause works.
        storage
            .create_message(new_msg(thread_id, Role::Assistant, "second", 1))
            .await
            .unwrap();
        storage
            .create_message(new_msg(thread_id, Role::User, "first", 0))
            .await
            .unwrap();

        let msgs = storage.list_messages_by_thread(thread_id).await.unwrap();
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0].content, "first");
        assert_eq!(msgs[1].content, "second");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn append_message_assigns_monotonic_positions() {
        let (storage, _, thread_id) = make_thread().await;

        let first = storage
            .append_message(append_msg(thread_id, Role::User, "first"))
            .await
            .unwrap();
        let second = storage
            .append_message(append_msg(thread_id, Role::Assistant, "second"))
            .await
            .unwrap();

        assert_eq!(first.position, 0);
        assert_eq!(second.position, 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn append_message_continues_after_existing_highest_position() {
        let (storage, _, thread_id) = make_thread().await;

        storage
            .create_message(new_msg(thread_id, Role::User, "seed", 7))
            .await
            .unwrap();

        let appended = storage
            .append_message(append_msg(thread_id, Role::Assistant, "next"))
            .await
            .unwrap();

        assert_eq!(appended.position, 8);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn duplicate_message_position_in_thread_is_rejected() {
        let (storage, _, thread_id) = make_thread().await;

        storage
            .create_message(new_msg(thread_id, Role::User, "first", 0))
            .await
            .unwrap();

        let err = storage
            .create_message(new_msg(thread_id, Role::Assistant, "collision", 0))
            .await
            .unwrap_err();

        match err {
            StorageError::ConstraintViolation(message) => {
                assert!(
                    message.contains("UNIQUE") || message.contains("idx_messages_thread_position"),
                    "unexpected constraint message: {message}"
                );
            }
            other => panic!("expected constraint violation, got {other:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn concurrent_append_message_assigns_unique_positions() {
        let (storage, _, thread_id) = make_thread().await;
        let storage = std::sync::Arc::new(storage);

        let mut tasks = Vec::new();
        for i in 0..12 {
            let storage = storage.clone();
            tasks.push(tokio::spawn(async move {
                storage
                    .append_message(append_msg(thread_id, Role::Assistant, &format!("m{i}")))
                    .await
                    .expect("append should succeed")
                    .position
            }));
        }

        let mut positions = Vec::new();
        for task in tasks {
            positions.push(task.await.unwrap());
        }
        positions.sort_unstable();

        assert_eq!(positions, (0..12).collect::<Vec<_>>());
    }

    // --- get_message ---

    #[tokio::test(flavor = "multi_thread")]
    async fn get_message_by_id_returns_message() {
        let (storage, _, thread_id) = make_thread().await;

        let created = storage
            .create_message(new_msg(thread_id, Role::User, "hi", 0))
            .await
            .unwrap();
        let fetched = storage
            .get_message(created.id)
            .await
            .unwrap()
            .expect("should exist");

        assert_eq!(fetched.id, created.id);
        assert_eq!(fetched.thread_id, thread_id);
        assert_eq!(fetched.role, Role::User);
        assert_eq!(fetched.content, "hi");
        assert_eq!(fetched.agent_id, "test-agent");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn get_message_by_id_returns_none_for_unknown() {
        let (storage, _, _) = make_thread().await;
        let result = storage.get_message(Uuid::new_v4()).await.unwrap();
        assert!(result.is_none());
    }

    // --- delete_by_thread ---

    #[tokio::test(flavor = "multi_thread")]
    async fn delete_by_thread_removes_all_messages() {
        let (storage, _, thread_id) = make_thread().await;

        storage
            .create_message(new_msg(thread_id, Role::User, "a", 0))
            .await
            .unwrap();
        storage
            .create_message(new_msg(thread_id, Role::Assistant, "b", 1))
            .await
            .unwrap();

        storage.delete_by_thread(thread_id).await.unwrap();

        let msgs = storage.list_messages_by_thread(thread_id).await.unwrap();
        assert!(
            msgs.is_empty(),
            "all messages should be gone after delete_by_thread"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn delete_by_thread_is_scoped_to_thread() {
        let storage = SqliteStorage::in_memory().unwrap();
        let topic = storage
            .create(NewTopic {
                name: "p".into(),
                slug: "p".into(),
            })
            .await
            .unwrap();
        let session = storage
            .create_session(NewSession {
                agent_id: "a".to_string(),
                ..crate::fixtures::new_session(topic.id)
            })
            .await
            .unwrap();

        // Create two threads in the same session.
        let now = Utc::now().to_rfc3339();
        let t1 = Uuid::new_v4();
        let t2 = Uuid::new_v4();
        storage
            .with_conn(|conn| {
                conn.execute(
                    "INSERT INTO threads (id, session_id, agent_id, created_at, updated_at)
                     VALUES (?1, ?2, 'a', ?3, ?3), (?4, ?2, 'a', ?3, ?3)",
                    params![t1.to_string(), session.id.to_string(), &now, t2.to_string()],
                )?;
                Ok(())
            })
            .await
            .unwrap();

        storage
            .create_message(new_msg(t1, Role::User, "in t1", 0))
            .await
            .unwrap();
        storage
            .create_message(new_msg(t2, Role::User, "in t2", 0))
            .await
            .unwrap();

        storage.delete_by_thread(t1).await.unwrap();

        assert!(
            storage
                .list_messages_by_thread(t1)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(storage.list_messages_by_thread(t2).await.unwrap().len(), 1);
    }

    // --- get_latest_for_session ---

    #[tokio::test(flavor = "multi_thread")]
    async fn get_latest_for_session_returns_last_message() {
        let (storage, session_id, thread_id) = make_thread().await;

        storage
            .create_message(new_msg(thread_id, Role::User, "first", 0))
            .await
            .unwrap();
        storage
            .create_message(new_msg(thread_id, Role::Assistant, "last", 1))
            .await
            .unwrap();

        let latest = storage
            .get_latest_for_session(session_id)
            .await
            .unwrap()
            .expect("should exist");

        assert_eq!(latest.content, "last");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn get_latest_for_empty_session_returns_none() {
        let (storage, session_id, _) = make_thread().await;
        let result = storage.get_latest_for_session(session_id).await.unwrap();
        assert!(result.is_none());
    }

    // --- tool_call_id and tool_name round-trip ---

    #[tokio::test(flavor = "multi_thread")]
    async fn message_tool_fields_are_null_on_create() {
        // NewMessage has no tool fields; they default to NULL.
        let (storage, _, thread_id) = make_thread().await;
        let msg = storage
            .create_message(new_msg(thread_id, Role::User, "plain", 0))
            .await
            .unwrap();

        assert!(msg.tool_call_id.is_none(), "tool_call_id should be None");
        assert!(msg.tool_name.is_none(), "tool_name should be None");

        let fetched = storage.get_message(msg.id).await.unwrap().unwrap();
        assert!(fetched.tool_call_id.is_none());
        assert!(fetched.tool_name.is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn invalid_stored_role_is_rejected_by_schema() {
        let (storage, _, thread_id) = make_thread().await;
        let now = Utc::now().to_rfc3339();
        let error = storage
            .with_conn(|conn| {
                conn.execute(
                    "INSERT INTO messages (id, thread_id, turn_id, role, origin, content, position, agent_id, tool_call_id, tool_name, created_at)
                     VALUES (?1, ?2, NULL, 'bogus', 'user', 'oops', 0, 'test-agent', NULL, NULL, ?3)",
                    params![Uuid::new_v4().to_string(), thread_id.to_string(), now],
                )?;
                Ok(())
            })
            .await
            .expect_err("invalid stored role should fail closed");

        assert!(
            error
                .to_string()
                .contains("CHECK constraint failed: role IN"),
            "{error}"
        );
    }

    // --- conversation position ---

    async fn turn_on(
        storage: &SqliteStorage,
        thread_id: Uuid,
        state: crate::model::TurnState,
    ) -> Uuid {
        crate::store::TurnStore::create_turn(
            storage,
            crate::model::NewTurn {
                thread_id,
                agent_id: "test-agent".into(),
                state,
                user_input: None,
                parent_turn_id: None,
            },
        )
        .await
        .unwrap()
        .id
    }

    async fn message_in(
        storage: &SqliteStorage,
        thread_id: Uuid,
        turn_id: Option<Uuid>,
        role: Role,
        content: &str,
        position: i32,
    ) -> Uuid {
        storage
            .create_message(NewMessage {
                turn_id,
                ..new_msg(thread_id, role, content, position)
            })
            .await
            .unwrap()
            .id
    }

    async fn record_compaction(
        storage: &SqliteStorage,
        turn_id: Uuid,
        element: &str,
        removed: i64,
    ) {
        crate::store::ContextSnapshotStore::store_snapshot(
            storage,
            turn_id,
            &serde_json::json!({
                "compaction_applied": [{ "element": element, "messages_removed": removed }]
            })
            .to_string(),
        )
        .await
        .unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn conversation_position_counts_stored_replies_and_compacted_turns_only() {
        use crate::model::TurnState;
        let (storage, _, thread_id) = make_thread().await;

        // A failed turn's stored partial reply counts, and its runtime
        // compaction alone marks the turn compacted.
        let failed = turn_on(&storage, thread_id, TurnState::Failed).await;
        message_in(&storage, thread_id, Some(failed), Role::User, "ask", 0).await;
        message_in(
            &storage,
            thread_id,
            Some(failed),
            Role::Assistant,
            "half a",
            1,
        )
        .await;
        record_compaction(&storage, failed, "agent_history", 1).await;

        // An empty reply row holding a turn's tool effects counts; a
        // compaction that removed nothing does not.
        let tools = turn_on(&storage, thread_id, TurnState::Completed).await;
        message_in(
            &storage,
            thread_id,
            Some(tools),
            Role::User,
            "use a tool",
            2,
        )
        .await;
        message_in(&storage, thread_id, Some(tools), Role::Assistant, "", 3).await;
        record_compaction(&storage, tools, "history", 0).await;

        // Delivered material and transcript-only rows are not replies.
        storage
            .create_message(NewMessage {
                delivered: true,
                ..new_msg(thread_id, Role::Assistant, "delivered", 4)
            })
            .await
            .unwrap();
        let transcript_only = message_in(
            &storage,
            thread_id,
            None,
            Role::Assistant,
            "kept for the record",
            5,
        )
        .await;
        storage
            .with_conn(move |conn| {
                conn.execute(
                    "UPDATE messages SET transcript_only = 1 WHERE id = ?1",
                    params![transcript_only.to_string()],
                )?;
                Ok(())
            })
            .await
            .unwrap();

        let current = turn_on(&storage, thread_id, TurnState::Processing).await;
        message_in(&storage, thread_id, Some(current), Role::User, "next", 6).await;
        let position = storage
            .conversation_position(thread_id, Some(current), None)
            .await
            .unwrap();
        assert_eq!(position.prior_assistant_replies, 2);
        assert_eq!(position.prior_compacted_turns, 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_reply_with_no_turn_counts_only_the_history_before_it() {
        use crate::model::TurnState;
        let (storage, _, thread_id) = make_thread().await;
        let earlier = turn_on(&storage, thread_id, TurnState::Completed).await;
        message_in(&storage, thread_id, Some(earlier), Role::User, "ask", 0).await;
        message_in(
            &storage,
            thread_id,
            Some(earlier),
            Role::Assistant,
            "first",
            1,
        )
        .await;
        message_in(&storage, thread_id, None, Role::Assistant, "a notice", 2).await;
        let later = turn_on(&storage, thread_id, TurnState::Completed).await;
        message_in(&storage, thread_id, Some(later), Role::User, "again", 3).await;
        message_in(
            &storage,
            thread_id,
            Some(later),
            Role::Assistant,
            "second",
            4,
        )
        .await;
        record_compaction(&storage, earlier, "history", 1).await;
        record_compaction(&storage, later, "history", 1).await;

        let position = storage
            .conversation_position(thread_id, None, Some(2))
            .await
            .unwrap();
        assert_eq!(position.prior_assistant_replies, 1);
        assert_eq!(position.prior_compacted_turns, 1);
    }

    // --- threads_holding ---

    #[tokio::test(flavor = "multi_thread")]
    async fn a_search_can_be_stopped_between_rows_without_a_waiting_writer() {
        let (storage, _, thread) = make_thread().await;
        const ROWS: usize = 8;
        for position in 0..ROWS {
            message_in(
                &storage,
                thread,
                None,
                Role::User,
                "a parcel",
                position as i32,
            )
            .await;
        }
        let seen = std::sync::atomic::AtomicUsize::new(0);
        let started = tokio::sync::Notify::new();
        let slow_read = |_: RecordedText<'_>| {
            seen.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            started.notify_one();
            std::thread::sleep(std::time::Duration::from_millis(10));
            false
        };
        tokio::select! {
            biased;
            _ = storage.threads_holding(&slow_read) => panic!("read to completion before Stop"),
            _ = started.notified() => {}
        }
        assert!(seen.into_inner() < ROWS, "Stop waited for the entire scan");
        assert_eq!(
            storage.list_messages_by_thread(thread).await.unwrap().len(),
            ROWS
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_threads_holding_words_are_those_that_show_them() {
        let (storage, session_id, spoken) = make_thread().await;
        let mut threads = vec![spoken];
        for _ in 0..3 {
            let thread = crate::store::ThreadStore::create(
                &storage,
                crate::model::NewThread {
                    session_id,
                    agent_id: "test-agent".into(),
                },
            )
            .await
            .unwrap();
            threads.push(thread.id);
        }
        message_in(&storage, spoken, None, Role::User, "a brass parcel", 0).await;
        let returned = turn_on(&storage, threads[2], crate::model::TurnState::Completed).await;
        let rewritten = turn_on(&storage, threads[3], crate::model::TurnState::Completed).await;
        storage
            .with_conn(|conn| {
                conn.execute(
                    "INSERT INTO tool_calls (id, turn_id, call_id, tool, arguments, agent_id,
                                             result, model_result, position, created_at)
                     VALUES ('c', ?1, 'c', 'look', 'argued', 'a', 'tin parcel', 'replayed', 0, 'now')",
                    [returned.to_string()],
                )?;
                conn.execute(
                    "UPDATE turns SET inbound_audit = ?2 WHERE id = ?1",
                    [
                        rewritten.to_string(),
                        r#"{"canonical_input":"canonical","modified_by_hooks":[],
                            "submitted_inputs":[null,"copper \"parcel\""]}"#
                            .into(),
                    ],
                )
            })
            .await
            .unwrap();

        for (words, holding) in [
            ("brass", vec![threads[0]]),
            ("parcel", vec![threads[0], threads[2], threads[3]]),
            ("tin", vec![threads[2]]),
            ("copper \"", vec![threads[3]]),
            ("argued", vec![]),
            ("replayed", vec![]),
            ("canonical", vec![]),
        ] {
            let found = storage
                .threads_holding(&|text| match text {
                    RecordedText::Message(text) | RecordedText::ToolResult(text) => {
                        text.contains(words)
                    }
                })
                .await
                .unwrap();
            assert_eq!(found.len(), holding.len(), "{words}");
            assert!(holding.iter().all(|id| found.contains(id)), "{words}");
        }
    }
}
