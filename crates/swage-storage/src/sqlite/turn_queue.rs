//! The turn queue: messages accepted while a session's turn was running,
//! held durably in enqueue order until the next turn takes them as its input.

pub(super) mod steering;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use rusqlite::{OptionalExtension, params};
use uuid::Uuid;

use swage_core::StorageError;

use crate::model::{
    DrainedTurnQueue, Message, MessageOrigin, NewAuditEvent, NewQueuedTurnInput, QueuedApiRequest,
    QueuedTurnInput, Turn, TurnState,
};
use crate::sqlite::SqliteStorage;
use crate::sqlite::message::encode_attachments;
use crate::sqlite::turn::WAITS_FOR_HELPER;
use crate::store::TurnQueueStore;
use swage_core::Role;

const COLUMNS: &str = "id, session_id, thread_id, seq, origin, content, attachments, created_at, schedule_run_id, attended, client_id, delivery_targets, requested_model, own_turn, turn_options, skill_names, limits_handed_on_json";

/// The audit event recording an API request removed from its queue before
/// it ran. It belongs to no conversation, so it outlives the one deleted.
const DISCARDED_API_REQUEST: &str = "queued_request_discarded";

/// Which queued rows a deletion takes with it, as an SQL condition on the
/// queue's columns over the `?1` parameter.
pub(super) enum QueueRemoval {
    /// The conversation `?1` is deleted.
    Conversation,
    /// The topic `?1` is deleted, with its conversations.
    Topic,
    /// The thread `?1` is deleted.
    Thread,
}

impl QueueRemoval {
    fn rows(&self) -> &'static str {
        match self {
            Self::Conversation => "session_id = ?1",
            Self::Topic => "session_id IN (SELECT id FROM sessions WHERE topic_id = ?1)",
            Self::Thread => "thread_id = ?1",
        }
    }

    fn reason(&self) -> &'static str {
        match self {
            Self::Conversation => "The conversation was deleted before this request ran.",
            Self::Topic => {
                "The topic holding the conversation was deleted before this request ran."
            }
            Self::Thread => "The thread was deleted before this request ran.",
        }
    }
}

/// Keep the outcome of queued requests for chats and for callers polling
/// a turn ID. Call in the deleting transaction, before the delete.
pub(super) fn record_discarded_requests(
    tx: &rusqlite::Transaction<'_>,
    removal: QueueRemoval,
    id: Uuid,
) -> rusqlite::Result<()> {
    // Removing the queue must not put the same messages back in the
    // inbox. Retain only the addresses for a notice, never the question.
    tx.execute(
        &format!(
            "INSERT INTO discarded_chat_inputs (id, session_id, targets, message_ids)
             SELECT q.id, session_id, delivery_targets,
                    (SELECT json_group_array(message_id) FROM turn_queue_channel_messages
                     WHERE queued_id = q.id)
             FROM turn_queue q WHERE ({}) AND origin = 'user'
               AND (delivery_targets <> '[]' OR EXISTS (
                    SELECT 1 FROM turn_queue_channel_messages WHERE queued_id = q.id))",
            removal.rows(),
        ),
        [id.to_string()],
    )?;
    tx.execute(
        &format!(
            "UPDATE channel_inbound_messages SET state = 'discarded', discard_reason = ?2
             WHERE state = 'pending' AND id IN (
                 SELECT message_id FROM turn_queue_channel_messages
                 WHERE queued_id IN (SELECT id FROM turn_queue WHERE {}))",
            removal.rows(),
        ),
        params![id.to_string(), removal.reason()],
    )?;
    let discarded = {
        let mut stmt = tx.prepare(&format!(
            "WITH claiming AS (
                 SELECT a.batch_turn_id AS id, t.thread_id, h.session_id
                 FROM turn_input_accounts a JOIN turns t ON t.id = a.batch_turn_id
                 JOIN threads h ON h.id = t.thread_id
                 WHERE t.state = 'pending' AND a.outcome = 'awaiting'
                   AND json_extract(a.source, '$.queued_id') = a.batch_turn_id
             )
             SELECT id FROM turn_queue WHERE own_turn = 1 AND {condition}
             UNION
             SELECT id FROM claiming WHERE {condition}",
            condition = removal.rows(),
        ))?;
        let rows = stmt.query_map(params![id.to_string()], |row| row.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    for turn_id in discarded {
        super::audit::insert_audit_event(
            tx,
            NewAuditEvent {
                id: Uuid::new_v4().to_string(),
                session_id: None,
                entity_kind: "turn".into(),
                entity_id: turn_id,
                event_kind: DISCARDED_API_REQUEST.into(),
                summary: removal.reason().into(),
                metadata: serde_json::json!({}),
            },
        )?;
    }
    Ok(())
}

fn json_write_error(error: serde_json::Error) -> rusqlite::Error {
    rusqlite::Error::ToSqlConversionFailure(Box::new(error))
}

fn parse_uuid(value: &str) -> rusqlite::Result<Uuid> {
    value.parse::<Uuid>().map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(error))
    })
}

fn parse_dt(value: &str) -> rusqlite::Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value)
        .map(|value| value.with_timezone(&Utc))
        .map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                7,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })
}

fn row_to_queued(row: &rusqlite::Row<'_>) -> rusqlite::Result<QueuedTurnInput> {
    let id: String = row.get(0)?;
    let session_id: String = row.get(1)?;
    let thread_id: String = row.get(2)?;
    let origin: String = row.get(4)?;
    let attachments: String = row.get(6)?;
    let created_at: String = row.get(7)?;
    Ok(QueuedTurnInput {
        delivery_targets: serde_json::from_str(&row.get::<_, String>(11)?).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                11,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?,
        attended: row.get(9)?,
        client_id: row
            .get::<_, Option<String>>(10)?
            .as_deref()
            .map(parse_uuid)
            .transpose()?,
        id: parse_uuid(&id)?,
        session_id: parse_uuid(&session_id)?,
        thread_id: parse_uuid(&thread_id)?,
        seq: row.get(3)?,
        origin: origin.parse::<MessageOrigin>().map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(4, rusqlite::types::Type::Text, error.into())
        })?,
        content: row.get(5)?,
        attachments: serde_json::from_str(&attachments).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                6,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?,
        created_at: parse_dt(&created_at)?,
        schedule_run_id: row
            .get::<_, Option<String>>(8)?
            .as_deref()
            .map(parse_uuid)
            .transpose()?,
        channel_message_ids: Vec::new(),
        requested_model: row.get(12)?,
        own_turn: row.get(13)?,
        turn_options: row
            .get::<_, Option<String>>(14)?
            .map(|json| {
                serde_json::from_str(&json).map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(
                        14,
                        rusqlite::types::Type::Text,
                        Box::new(error),
                    )
                })
            })
            .transpose()?,
        skill_names: serde_json::from_str(&row.get::<_, String>(15)?).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                15,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?,
        limits_handed_on: crate::sqlite::optional_json(row, 16)?,
    })
}

fn channel_message_ids(
    conn: &rusqlite::Connection,
    queued_id: Uuid,
) -> rusqlite::Result<Vec<Uuid>> {
    let mut stmt =
        conn.prepare("SELECT message_id FROM turn_queue_channel_messages WHERE queued_id = ?1")?;
    let rows = stmt.query_map(params![queued_id.to_string()], |row| {
        parse_uuid(&row.get::<_, String>(0)?)
    })?;
    rows.collect()
}

fn enqueue_inputs(
    tx: &rusqlite::Transaction<'_>,
    inputs: Vec<NewQueuedTurnInput>,
    mut reserved_id: Option<Uuid>,
) -> rusqlite::Result<Vec<QueuedTurnInput>> {
    let mut queued = Vec::with_capacity(inputs.len());
    for input in inputs {
        let id = reserved_id.take().unwrap_or_else(Uuid::new_v4);
        let created_at = Utc::now();
        let attachments = serde_json::to_string(&input.attachments)
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
        let turn_options = input
            .turn_options
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
        // A Stop during admission puts its inputs back in their original
        // positions. Reserve ahead of those too, even if the queue is empty.
        let first = input
            .turn_options
            .as_ref()
            .is_some_and(|o| o.interrupt_turn_id.is_some());
        let seq: i64 = tx.query_row(
            "SELECT COALESCE(CASE WHEN ?2 THEN MIN(seq) - 1 ELSE MAX(seq) + 1 END, 0) FROM (
                SELECT seq FROM turn_queue WHERE session_id = ?1
                UNION ALL
                SELECT a.seq FROM turn_input_accounts a
                JOIN turns t ON t.id = a.batch_turn_id
                JOIN threads th ON th.id = t.thread_id
                WHERE th.session_id = ?1 AND a.outcome = 'awaiting'
            )",
            params![input.session_id.to_string(), first],
            |row| row.get(0),
        )?;
        tx.execute(
                &format!(
                    "INSERT INTO turn_queue ({COLUMNS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)"
                ),
                params![
                    id.to_string(),
                    input.session_id.to_string(),
                    input.thread_id.to_string(),
                    seq,
                    input.origin.as_str(),
                    &input.content,
                    attachments,
                    created_at.to_rfc3339(),
                    input.schedule_run_id.map(|id| id.to_string()),
                    input.attended,
                    input.client_id.map(|id| id.to_string()),
                    serde_json::to_string(&input.delivery_targets).map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?,
                    &input.requested_model,
                    input.own_turn,
                    turn_options,
                    serde_json::to_string(&input.skill_names).map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?,
                    crate::sqlite::json_text(input.limits_handed_on.as_ref()),
                ],
            )?;
        for message_id in &input.channel_message_ids {
            let claimed = tx.execute(
                    "INSERT INTO turn_queue_channel_messages (queued_id, message_id)
                     SELECT ?1, id FROM channel_inbound_messages WHERE id = ?2 AND state = 'pending'",
                    params![id.to_string(), message_id.to_string()],
                )?;
            if claimed != 1 {
                return Err(rusqlite::Error::QueryReturnedNoRows);
            }
        }
        queued.push(QueuedTurnInput {
            requested_model: input.requested_model,
            turn_options: input.turn_options,
            skill_names: input.skill_names,
            delivery_targets: input.delivery_targets,
            attended: input.attended,
            own_turn: input.own_turn,
            client_id: input.client_id,
            id,
            session_id: input.session_id,
            thread_id: input.thread_id,
            seq,
            origin: input.origin,
            content: input.content,
            attachments: input.attachments,
            created_at,
            schedule_run_id: input.schedule_run_id,
            channel_message_ids: input.channel_message_ids,
            limits_handed_on: input.limits_handed_on,
        });
    }
    Ok(queued)
}

/// The record of a Stop accepted for a turn, whatever ending its row takes,
/// or for a conversation, whether or not a turn was running in it.
pub const TURN_STOP_REQUESTED: &str = "stop_requested";

/// Whether `conversation` was stopped at or after `since`, both SQL
/// expressions. Its helpers, and what goes on from them, are part of what
/// such a Stop ends even where the turn that sent them had finished.
fn conversation_stopped_since(conversation: &str, since: &str) -> String {
    format!(
        "EXISTS (SELECT 1 FROM audit_events s
                 WHERE s.entity_kind = 'session' AND s.entity_id = {conversation}
                   AND s.event_kind = '{TURN_STOP_REQUESTED}' AND s.created_at >= {since})"
    )
}

/// SQL condition that audit event `event` is a Stop that reached `turn` (in
/// `thread`): a Stop of `turn` itself or of `thread`'s conversation recorded
/// at or after `turn` began.
fn stop_reached_turn(event: &str, turn: &str, thread: &str) -> String {
    format!(
        "{event}.event_kind = '{TURN_STOP_REQUESTED}' \
         AND {event}.created_at >= {turn}.created_at \
         AND (({event}.entity_kind = 'session' AND {event}.entity_id = {thread}.session_id) \
              OR ({event}.entity_kind = 'turn' AND {event}.entity_id = {turn}.id))"
    )
}

/// Whether `session_id`'s queue is held by a Stop at or after `since`:
/// - a Stop of `session_id` itself,
/// - a Stop of one of its turns that holds its queue (`hold_queue` absent or true), or
/// - a Stop that reached an ancestor of a delegated turn in `session_id` which
///   Stop ended (still open or cancelled at or after the Stop, and not marked
///   `hold_queue = false` on that turn itself).
fn queue_stopped_since(
    conn: &rusqlite::Connection,
    session_id: Uuid,
    since: DateTime<Utc>,
) -> rusqlite::Result<bool> {
    let reached = stop_reached_turn("s", "anc", "ah");
    conn.query_row(
        &format!(
            "WITH RECURSIVE ancestors(leaf_id, leaf_completed_at, anc_id) AS (
                 SELECT leaf.id, leaf.completed_at, leaf.parent_turn_id
                 FROM turns leaf
                 JOIN threads lh ON lh.id = leaf.thread_id
                 WHERE lh.session_id = ?1
                   AND leaf.parent_turn_id IS NOT NULL
                   AND leaf.state IN ('cancelled', 'pending', 'processing', 'awaiting_approval', 'delegating')
                   AND NOT EXISTS (
                       SELECT 1 FROM audit_events own
                       WHERE own.entity_kind = 'turn' AND own.entity_id = leaf.id
                         AND own.event_kind = ?3
                         AND COALESCE(json_extract(own.metadata_json, '$.hold_queue'), 1) = 0
                   )
                 UNION
                 SELECT a.leaf_id, a.leaf_completed_at, parent.parent_turn_id
                 FROM ancestors a
                 JOIN turns parent ON parent.id = a.anc_id
                 WHERE parent.parent_turn_id IS NOT NULL
             )
             SELECT EXISTS (
                 SELECT 1 FROM audit_events s
                 WHERE s.event_kind = ?3 AND s.created_at >= ?2
                   AND ((s.entity_kind = 'session' AND s.entity_id = ?1)
                        OR (s.entity_kind = 'turn' AND s.session_id = ?1
                            AND COALESCE(json_extract(s.metadata_json, '$.hold_queue'), 1) != 0))
             )
             OR EXISTS (
                 SELECT 1 FROM ancestors a
                 JOIN turns anc ON anc.id = a.anc_id
                 JOIN threads ah ON ah.id = anc.thread_id
                 JOIN audit_events s ON {reached}
                 WHERE s.created_at >= ?2
                   AND (a.leaf_completed_at IS NULL OR a.leaf_completed_at >= s.created_at)
             )"
        ),
        params![
            session_id.to_string(),
            since.to_rfc3339(),
            TURN_STOP_REQUESTED
        ],
        |row| row.get(0),
    )
}

/// Recheck the recorded chain in the transaction that takes the next step.
/// A Stop is effective as soon as it is accepted, before the work has ended.
pub(super) fn resumption_stopped(
    conn: &rusqlite::Connection,
    options: &crate::model::QueuedTurnOptions,
) -> rusqlite::Result<bool> {
    for turn in &options.resume_turns {
        // A message put back by a Stop runs again under the same id, and that
        // Stop, from before the turn there is now, is not one of it.
        let stopped: bool = conn.query_row(
            &format!(
                "SELECT NOT EXISTS (SELECT 1 FROM turns WHERE id = ?1 AND state <> 'cancelled')
                 OR EXISTS (SELECT 1 FROM audit_events e JOIN turns t ON t.id = ?1
                            WHERE e.entity_kind = 'turn' AND e.entity_id = ?1
                            AND e.event_kind = ?2 AND e.created_at >= t.created_at)
                 OR (?3 AND EXISTS (SELECT 1 FROM turns t JOIN threads h ON h.id = t.thread_id
                                    WHERE t.id = ?1 AND {}))",
                conversation_stopped_since("h.session_id", "t.created_at")
            ),
            // Only a helper's result is delivered this way.
            params![turn.to_string(), TURN_STOP_REQUESTED, options.delivered],
            |row| row.get(0),
        )?;
        if stopped {
            return Ok(true);
        }
    }
    for run in &options.resume_runs {
        let stopped: bool = conn.query_row(
            "SELECT NOT EXISTS (SELECT 1 FROM workflow_runs WHERE id = ?1 AND state <> 'cancelled')
                 OR EXISTS (SELECT 1 FROM audit_events WHERE entity_kind = 'workflow_run'
                            AND entity_id = ?1
                            AND event_kind IN ('cancellation_requested', 'drain_stop_requested'))",
            [run.to_string()],
            |row| row.get(0),
        )?;
        if stopped {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether an input queued at `queued_at` would go on with work that has been
/// stopped. What Swage itself queued to carry work on goes with a Stop of the
/// conversation, where a message somebody sent waits for the next.
fn goes_on_with_stopped_work(
    conn: &rusqlite::Connection,
    options: Option<&crate::model::QueuedTurnOptions>,
    origin: crate::model::MessageOrigin,
    session_id: Uuid,
    queued_at: DateTime<Utc>,
) -> rusqlite::Result<bool> {
    if let Some(options) = options
        && resumption_stopped(conn, options)?
    {
        return Ok(true);
    }
    if origin != crate::model::MessageOrigin::Delegation {
        return Ok(false);
    }
    conn.query_row(
        &format!("SELECT {}", conversation_stopped_since("?1", "?2")),
        params![session_id.to_string(), queued_at.to_rfc3339()],
        |row| row.get(0),
    )
}

/// Whether `item` holds a helper's result, which its conversation keeps even
/// where nothing is to go on from it.
fn holds_helper_result(options: Option<&crate::model::QueuedTurnOptions>) -> bool {
    options.is_some_and(|options| options.delivered)
}

/// An input that a turn took from the queue and has not admitted.
struct UnadmittedInput {
    seq: i64,
    source: crate::turn_input_account::QueuedInputSource,
    message_id: String,
    thread_id: String,
    content: String,
    attachments: String,
}

fn unadmitted_inputs(
    conn: &rusqlite::Connection,
    turn_id: &str,
) -> rusqlite::Result<Vec<UnadmittedInput>> {
    let mut stmt = conn.prepare(
        "SELECT a.seq, a.source, m.id, m.thread_id, m.content, m.attachments
         FROM turn_input_accounts a JOIN messages m ON m.id = a.message_id
         WHERE a.batch_turn_id = ?1 AND a.outcome = 'awaiting'
         ORDER BY a.seq",
    )?;
    stmt.query_map(params![turn_id], |row| {
        let source: String = row.get(1)?;
        Ok(UnadmittedInput {
            seq: row.get(0)?,
            source: serde_json::from_str(&source).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    1,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })?,
            message_id: row.get(2)?,
            thread_id: row.get(3)?,
            content: row.get(4)?,
            attachments: row.get(5)?,
        })
    })?
    .collect()
}

impl UnadmittedInput {
    /// Keep it in the conversation, for the agent to read when it next answers.
    fn keep(&self, tx: &rusqlite::Connection) -> rusqlite::Result<()> {
        tx.execute(
            "UPDATE messages SET transcript_only = 0 WHERE id = ?1",
            params![self.message_id],
        )?;
        tx.execute(
            "UPDATE turn_input_accounts SET outcome = 'admitted' WHERE message_id = ?1",
            params![self.message_id],
        )?;
        Ok(())
    }

    /// Put it back in the queue where it was before `turn_id` took it.
    fn put_back(
        self,
        tx: &rusqlite::Connection,
        session_id: Uuid,
        turn_id: &str,
    ) -> rusqlite::Result<QueuedTurnInput> {
        let source = self.source;
        let queue = source.queue.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
        let queued_id = source.queued_id.to_string();
        tx.execute(
            &format!("INSERT INTO turn_queue ({COLUMNS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)"),
            params![
                queued_id, session_id.to_string(), self.thread_id, self.seq, source.origin.as_str(), self.content,
                self.attachments, queue.created_at.to_rfc3339(), source.schedule_run_id.map(|id| id.to_string()),
                source.attended, source.client_id.map(|id| id.to_string()),
                serde_json::to_string(&source.delivery_targets).map_err(json_write_error)?,
                queue.requested_model, queue.own_turn,
                queue.turn_options.as_ref().map(serde_json::to_string).transpose().map_err(json_write_error)?,
                serde_json::to_string(&source.skill_names).map_err(json_write_error)?,
                crate::sqlite::json_text(queue.limits_handed_on.as_ref()),
            ],
        )?;
        if let Some(run_id) = source.schedule_run_id {
            tx.execute(
                "UPDATE schedule_runs SET state = 'pending', turn_id = NULL, started_at = NULL
                 WHERE id = ?1 AND turn_id = ?2 AND state = 'running'",
                params![run_id.to_string(), turn_id],
            )?;
        }
        for channel in &source.channel_message_ids {
            tx.execute(
                "UPDATE channel_inbound_messages SET state = 'pending', turn_id = NULL, presented_at = NULL
                 WHERE id = ?1 AND turn_id = ?2 AND state = 'presented'",
                params![channel.to_string(), turn_id],
            )?;
            tx.execute(
                "INSERT INTO turn_queue_channel_messages (queued_id, message_id) VALUES (?1, ?2)",
                params![queued_id, channel.to_string()],
            )?;
        }
        tx.execute(
            "DELETE FROM messages WHERE id = ?1",
            params![self.message_id],
        )?;
        tx.execute(
            "UPDATE turn_input_accounts SET outcome = 'requeued' WHERE message_id = ?1",
            params![self.message_id],
        )?;
        let mut input = tx.query_row(
            &format!("SELECT {COLUMNS} FROM turn_queue WHERE id = ?1"),
            params![queued_id],
            row_to_queued,
        )?;
        input.channel_message_ids = source.channel_message_ids;
        Ok(input)
    }
}

/// The text of the inputs that a turn still has, for its own record.
const INPUTS_LEFT: &str = "(SELECT GROUP_CONCAT(content, char(10) || char(10)) FROM
     (SELECT content FROM messages WHERE turn_id = ?1 AND role = 'user' ORDER BY position))";

/// Put each helper's result that `turn_id` ended without admitting back in
/// the queue: nothing else tells the agent what its helper came to, and the
/// person, who sends their own message again, cannot send that. The result of
/// work since stopped stays in the conversation instead, and starts nothing.
pub(super) fn put_back_unreached_results(
    tx: &rusqlite::Connection,
    turn_id: &str,
) -> rusqlite::Result<()> {
    let results: Vec<_> = unadmitted_inputs(tx, turn_id)?
        .into_iter()
        .filter(|input| {
            let queue = input.source.queue.as_ref();
            holds_helper_result(queue.and_then(|queue| queue.turn_options.as_ref()))
        })
        .collect();
    if results.is_empty() {
        return Ok(());
    }
    let (session_id, turn_stopped): (String, bool) = tx.query_row(
        "SELECT h.session_id, EXISTS (SELECT 1 FROM audit_events e
             WHERE e.entity_kind = 'turn' AND e.entity_id = t.id AND e.event_kind = ?2)
         FROM turns t JOIN threads h ON h.id = t.thread_id WHERE t.id = ?1",
        params![turn_id, TURN_STOP_REQUESTED],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let session_id = parse_uuid(&session_id)?;
    let mut put_back = false;
    for input in results {
        let Some(queue) = &input.source.queue else {
            continue;
        };
        let stopped = turn_stopped
            || goes_on_with_stopped_work(
                tx,
                queue.turn_options.as_ref(),
                input.source.origin,
                session_id,
                queue.created_at,
            )?;
        if stopped {
            input.keep(tx)?;
        } else {
            input.put_back(tx, session_id, turn_id)?;
            put_back = true;
        }
    }
    if put_back {
        tx.execute(
            &format!("UPDATE turns SET user_input = {INPUTS_LEFT} WHERE id = ?1"),
            params![turn_id],
        )?;
    }
    Ok(())
}

pub(super) fn session_queue(
    conn: &rusqlite::Connection,
    session_id: Uuid,
) -> rusqlite::Result<Vec<QueuedTurnInput>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {COLUMNS} FROM turn_queue WHERE session_id = ?1 ORDER BY seq ASC"
    ))?;
    let rows = stmt.query_map(params![session_id.to_string()], row_to_queued)?;
    let mut queued = rows.collect::<rusqlite::Result<Vec<_>>>()?;
    for item in &mut queued {
        item.channel_message_ids = channel_message_ids(conn, item.id)?;
    }
    Ok(queued)
}

#[async_trait]
impl TurnQueueStore for SqliteStorage {
    async fn pending_steers(
        &self,
        session_id: Uuid,
        thread_id: Uuid,
        turn_id: Uuid,
    ) -> Result<Vec<QueuedTurnInput>, StorageError> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare_cached(&format!(
                "SELECT {COLUMNS} FROM turn_queue WHERE session_id = ?1 AND thread_id = ?2
                 AND json_extract(turn_options, '$.steer_turn_id') = ?3
                 AND origin = 'user' AND attended AND NOT own_turn
                 AND schedule_run_id IS NULL AND limits_handed_on_json IS NULL
                 AND NOT EXISTS (SELECT 1 FROM turn_queue_channel_messages WHERE queued_id = turn_queue.id)
                 ORDER BY seq"
            ))?;
            stmt.query_map(params![session_id.to_string(), thread_id.to_string(), turn_id.to_string()], row_to_queued)?.collect()
        }).await
    }

    async fn offer_steering(
        &self,
        offers: Vec<crate::request_input::InputOffer>,
    ) -> Result<(), StorageError> {
        self.with_conn(move |conn| {
            let tx = conn.unchecked_transaction()?;
            for offer in offers {
                steering::offer(&tx, &offer)?;
            }
            tx.commit()
        })
        .await
    }

    async fn offer_delegation_results(
        &self,
        offers: Vec<crate::request_input::DelegationOffer>,
    ) -> Result<(), StorageError> {
        self.with_conn(move |conn| {
            let tx = conn.unchecked_transaction()?;
            for offer in offers {
                steering::offer_delegation(&tx, &offer)?;
            }
            tx.commit()
        })
        .await
    }

    async fn begin_sending_result(
        &self,
        offer: &crate::request_input::InputOffer,
    ) -> Result<bool, StorageError> {
        self.with_conn(move |conn| {
            // A wait deletes unsent offers in the write that reserves its
            // answers. Even a candidate held across a permission question
            // must win this write before the program can be sent it.
            let changed = conn.execute(
                &format!(
                    "UPDATE delegation_offers SET sending = 1
                 WHERE agent_message_id = ?1 AND turn_id = ?2 AND round = ?3 AND position = ?4
                   AND NOT sending AND EXISTS (SELECT 1 FROM turns WHERE id = ?2 AND state IN {})
                   AND EXISTS (SELECT 1 FROM agent_messages WHERE id = ?1 AND status = 'pending')",
                    super::turn::LIVE_TURN_STATES
                ),
                params![
                    offer.origin.message_id().to_string(),
                    offer.turn_id.to_string(),
                    offer.round as i64,
                    offer.position as i64
                ],
            )?;
            Ok(changed == 1)
        })
        .await
    }

    async fn refuse_result_offer(
        &self,
        offer: &crate::request_input::InputOffer,
    ) -> Result<(), StorageError> {
        self.with_conn(move |conn| {
            conn.execute(
                "DELETE FROM delegation_offers
                 WHERE agent_message_id = ?1 AND turn_id = ?2 AND round = ?3 AND position = ?4",
                params![
                    offer.origin.message_id().to_string(),
                    offer.turn_id.to_string(),
                    offer.round as i64,
                    offer.position as i64
                ],
            )?;
            Ok(())
        })
        .await
    }

    async fn enqueue_helper_result(
        &self,
        result_id: Uuid,
        mut refused: Option<String>,
        mut input: NewQueuedTurnInput,
    ) -> Result<Vec<QueuedTurnInput>, StorageError> {
        self.mask(&mut input.content);
        self.mask_option(&mut refused);
        self.with_conn(move |conn| {
            let tx = conn.unchecked_transaction()?;
            if let Some(options) = &input.turn_options
                && resumption_stopped(&tx, options)?
            {
                return Ok(Vec::new());
            }
            if !steering::take_helper_result(&tx, result_id, refused.as_deref())? {
                return Ok(Vec::new());
            }
            let queued = enqueue_inputs(&tx, vec![input], Some(result_id))?;
            tx.commit()?;
            Ok(queued)
        })
        .await
    }

    async fn append_helper_result(
        &self,
        result_id: Uuid,
        mut refused: Option<String>,
        mut message: crate::model::AppendMessage,
    ) -> Result<Option<crate::model::Message>, StorageError> {
        self.mask(&mut message.content);
        self.mask_option(&mut refused);
        self.with_conn(move |conn| {
            let tx = conn.unchecked_transaction()?;
            if !steering::take_helper_result(&tx, result_id, refused.as_deref())? {
                return Ok(None);
            }
            let row = crate::sqlite::message::append_message_row(
                &tx,
                message,
                crate::model::MessageHistory::Replay,
            )?;
            tx.commit()?;
            Ok(Some(row))
        })
        .await
    }

    async fn confirm_program_steering(
        &self,
        receipt: crate::request_input::InputReceipt,
    ) -> Result<(), StorageError> {
        use crate::request_input::{InputOrigin, ReceivedBy};
        let identified = match &receipt.request {
            ReceivedBy::Program { request_id, .. } => !request_id.trim().is_empty(),
            ReceivedBy::SentToProgram { program, .. } => !program.trim().is_empty(),
            _ => false,
        };
        if !identified {
            return Err(StorageError::ConstraintViolation(
                "A message needs an identified program hand-off or request.".into(),
            ));
        }
        self.with_conn(move |conn| {
            let tx = conn.unchecked_transaction()?;
            match receipt.offer.origin {
                InputOrigin::Person { .. } => steering::settle(&tx, &receipt)?,
                InputOrigin::Delegation { .. } => steering::settle_delegation(&tx, &receipt)?,
                InputOrigin::Board { .. } => {
                    return Ok(Err(StorageError::ConstraintViolation(
                        "A board post is not handed to a program.".into(),
                    )));
                }
            }
            tx.commit()?;
            Ok(Ok(()))
        })
        .await?
    }

    async fn queued_steering_targets(
        &self,
        messages: &[Uuid],
    ) -> Result<std::collections::HashMap<Uuid, Uuid>, StorageError> {
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT message_id, json_extract(source, '$.queue.turn_options.steer_turn_id') AS target
                 FROM turn_input_accounts
                 WHERE message_id IN (SELECT value FROM json_each(?1)) AND target IS NOT NULL",
            )?;
            stmt.query_map([serde_json::to_string(messages).map_err(json_write_error)?], |row| {
                Ok((parse_uuid(&row.get::<_, String>(0)?)?, parse_uuid(&row.get::<_, String>(1)?)?))
            })?.collect()
        }).await
    }

    async fn steering_receipts(
        &self,
        turn_ids: &[Uuid],
    ) -> Result<Vec<crate::request_input::InputReceipt>, StorageError> {
        self.with_conn(move |conn| steering::receipts(conn, turn_ids))
            .await
    }

    async fn enqueue_turn_input(
        &self,
        input: NewQueuedTurnInput,
    ) -> Result<QueuedTurnInput, StorageError> {
        self.enqueue_turn_inputs(vec![input])
            .await?
            .pop()
            .ok_or_else(|| StorageError::QueryFailed("enqueue returned no input".into()))
    }

    async fn enqueue_turn_inputs(
        &self,
        mut inputs: Vec<NewQueuedTurnInput>,
    ) -> Result<Vec<QueuedTurnInput>, StorageError> {
        for input in &mut inputs {
            self.mask(&mut input.content);
        }
        self.with_conn(move |conn| {
            let tx = conn.unchecked_transaction()?;
            let queued = enqueue_inputs(&tx, inputs, None)?;
            tx.commit()?;
            Ok(queued)
        })
        .await
    }

    async fn enqueue_reserved_turn_input(
        &self,
        id: Uuid,
        mut input: NewQueuedTurnInput,
    ) -> Result<QueuedTurnInput, StorageError> {
        self.mask(&mut input.content);
        self.with_conn(move |conn| {
            let tx = conn.unchecked_transaction()?;
            let queued = enqueue_inputs(&tx, vec![input], Some(id))?
                .pop()
                .ok_or(rusqlite::Error::QueryReturnedNoRows)?;
            tx.commit()?;
            Ok(queued)
        })
        .await
    }

    async fn enqueue_turn_input_once(
        &self,
        id: Uuid,
        mut input: NewQueuedTurnInput,
        receipt: NewAuditEvent,
    ) -> Result<Vec<QueuedTurnInput>, StorageError> {
        self.mask(&mut input.content);
        self.with_conn(move |conn| {
            let tx = conn.unchecked_transaction()?;
            let recorded: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM audit_events WHERE id = ?1)",
                [&receipt.id],
                |row| row.get(0),
            )?;
            if recorded {
                return Ok(Vec::new());
            }
            if let Some(options) = &input.turn_options
                && resumption_stopped(&tx, options)?
            {
                return Ok(Vec::new());
            }
            super::audit::insert_audit_event(&tx, receipt)?;
            let queued = enqueue_inputs(&tx, vec![input], Some(id))?;
            tx.commit()?;
            Ok(queued)
        })
        .await
    }

    async fn enqueue_delegation_continuation(
        &self,
        parent_turn_id: Uuid,
        reason: &str,
        mut input: NewQueuedTurnInput,
    ) -> Result<QueuedTurnInput, StorageError> {
        let mut reason = reason.to_owned();
        self.mask(&mut reason);
        self.mask(&mut input.content);
        self.with_conn(move |conn| {
            let tx = conn.unchecked_transaction()?;
            // Consume the recovery mark in the same transaction as the queue
            // write, so a second startup cannot enqueue this parent again.
            // The continuation answers the admitted inputs. A neighbour
            // refused at admission still needs its own answer.
            let interrupted = tx.execute(
                &format!("UPDATE turns SET state = 'interrupted', completed_at = COALESCE(completed_at, ?2),
                 failure_message = COALESCE(failure_message, ?5), resume_delegation = 0,
                 reply_pending = CASE WHEN reply_pending IS NOT NULL AND EXISTS (
                     SELECT 1 FROM turn_input_accounts WHERE batch_turn_id = ?1 AND outcome = 'refused'
                 ) THEN 'refused' END
                 WHERE id = ?1 AND ({WAITS_FOR_HELPER} OR resume_delegation) AND parent_turn_id IS NULL
                   AND thread_id = ?3
                   AND EXISTS (SELECT 1 FROM threads WHERE id = ?3 AND session_id = ?4)"),
                params![parent_turn_id.to_string(), Utc::now().to_rfc3339(),
                    input.thread_id.to_string(), input.session_id.to_string(), reason],
            )?;
            if interrupted != 1 {
                return Err(rusqlite::Error::QueryReturnedNoRows);
            }
            super::tool_call::settle_started_calls(
                &tx,
                parent_turn_id,
                crate::store::INTERRUPTED_TOOL_RESULT,
                crate::store::INTERRUPTED_TOOL_STATUS,
                None,
                &|text| self.mask(text),
            )?;
            tx.execute(
                "UPDATE threads SET state = 'idle', updated_at = ?2
                 WHERE id = ?1 AND state = 'processing'",
                params![input.thread_id.to_string(), Utc::now().to_rfc3339()],
            )?;
            for message_id in &input.channel_message_ids {
                let transferred = tx.execute(
                    "UPDATE channel_inbound_messages
                     SET state = 'pending', turn_id = NULL, presented_at = NULL
                     WHERE id = ?1 AND state = 'presented' AND turn_id = ?2
                       AND NOT EXISTS (SELECT 1 FROM turn_queue_channel_messages WHERE message_id = ?1)",
                    params![message_id.to_string(), parent_turn_id.to_string()],
                )?;
                if transferred != 1 {
                    return Err(rusqlite::Error::QueryReturnedNoRows);
                }
            }
            let queued = enqueue_inputs(&tx, vec![input], None)?
                .pop().ok_or(rusqlite::Error::QueryReturnedNoRows)?;
            tx.commit()?;
            Ok(queued)
        }).await
    }

    async fn queued_api_request(
        &self,
        turn_id: Uuid,
    ) -> Result<Option<QueuedApiRequest>, StorageError> {
        self.with_conn(move |conn| {
            let id = turn_id.to_string();
            let waiting: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM turn_queue WHERE id = ?1 AND own_turn = 1)",
                params![id],
                |row| row.get(0),
            )?;
            if waiting {
                return Ok(Some(QueuedApiRequest::Waiting));
            }
            conn.query_row(
                "SELECT summary FROM audit_events
                 WHERE entity_kind = 'turn' AND entity_id = ?1 AND event_kind = ?2
                 ORDER BY created_at DESC LIMIT 1",
                params![id, DISCARDED_API_REQUEST],
                |row| row.get(0),
            )
            .optional()
            .map(|reason| reason.map(|reason| QueuedApiRequest::Discarded { reason }))
        })
        .await
    }

    async fn list_queued_turn_inputs(
        &self,
        session_id: Uuid,
    ) -> Result<Vec<QueuedTurnInput>, StorageError> {
        self.with_conn(|conn| session_queue(conn, session_id)).await
    }

    async fn drain_queued_turn_inputs(
        &self,
        session_id: Uuid,
        agent_id: &str,
    ) -> Result<Option<DrainedTurnQueue>, StorageError> {
        self.drain_queued_turn_inputs_before_shutdown(session_id, agent_id, None)
            .await
    }

    async fn drain_queued_turn_inputs_before_shutdown(
        &self,
        session_id: Uuid,
        agent_id: &str,
        shutdown: Option<&std::sync::atomic::AtomicBool>,
    ) -> Result<Option<DrainedTurnQueue>, StorageError> {
        let agent_id = agent_id.to_owned();
        self.with_conn(move |conn| {
            if shutdown.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Acquire)) {
                return Ok(None);
            }
            let tx = conn.unchecked_transaction()?;
            let mut queued = {
                let mut stmt = tx.prepare(&format!(
                    "SELECT {COLUMNS} FROM turn_queue WHERE session_id = ?1 ORDER BY seq ASC"
                ))?;
                let rows = stmt.query_map(params![session_id.to_string()], row_to_queued)?;
                rows.collect::<rusqlite::Result<Vec<_>>>()?
            };
            for item in &mut queued {
                item.channel_message_ids = channel_message_ids(&tx, item.id)?;
            }
            // A Stop while the answer waited must not start a turn or
            // prevent the person's next message from running. The row itself
            // goes in `take_stopped_continuations`, which names it for the
            // views that show it.
            let mut waiting = Vec::with_capacity(queued.len());
            for item in queued {
                if !goes_on_with_stopped_work(&tx, item.turn_options.as_ref(), item.origin, item.session_id, item.created_at)? {
                    waiting.push(item);
                }
            }
            let mut queued = waiting;
            if queued.is_empty() {
                tx.commit()?;
                return Ok(None);
            }
            // Messages queued before a Stop wait for the person's next one,
            // live as after a restart: drain only once something came after.
            let mut has_after_stop = false;
            for item in &queued {
                if !queue_stopped_since(&tx, item.session_id, item.created_at)? {
                    has_after_stop = true;
                    break;
                }
            }
            if !has_after_stop {
                tx.commit()?;
                return Ok(None);
            }
            let first = &queued[0];
            let thread_id = first.thread_id;
            // A session runs one turn at a time, whichever thread it is on.
            let live: bool = tx.query_row(
                &format!("SELECT {}", crate::sqlite::turn::session_has_live_turn("?1")),
                params![session_id.to_string()],
                |row| row.get(0),
            )?;
            if live { return Ok(None); }
            let group_len = QueuedTurnInput::group_len(&queued);
            let turn_id = first.reserved_turn_id().unwrap_or_else(Uuid::new_v4);
            queued.truncate(group_len);
            let now = Utc::now();
            let now_str = now.to_rfc3339();

            // The session was free above, inside this transaction; the
            // thread's unique live-turn index still backs the insert, and a
            // refusal there leaves nothing here done.
            let user_input = queued
                .iter()
                .map(|item| item.content.as_str())
                .collect::<Vec<_>>()
                .join("\n\n");
            let attribution = crate::model::TurnAttribution::from_queue(&queued);
            let delivery_targets_json = serde_json::to_string(&attribution.delivery_targets)
                .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
            match tx.execute(
                "INSERT INTO turns (id, thread_id, agent_id, user_input, state, created_at, parent_turn_id, attended, delivery_targets, automation_owned, limits_handed_on_json, reply_pending)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, ?7, ?8, ?9, ?10, CASE WHEN ?11 THEN 'all' END)",
                params![
                    turn_id.to_string(),
                    thread_id.to_string(),
                    &agent_id,
                    &user_input,
                    TurnState::Pending.to_string(),
                    &now_str,
                    attribution.attended,
                    &delivery_targets_json,
                    attribution.automation_owned,
                    crate::sqlite::json_text(attribution.limits_handed_on.as_ref()),
                    queued.iter().any(|item| !item.delivery_targets.is_empty() || !item.channel_message_ids.is_empty()
                        || item.turn_options.as_ref().is_some_and(|options| !options.resume_schedules.is_empty())),
                ],
            ) {
                Ok(_) => {}
                Err(rusqlite::Error::SqliteFailure(failure, _))
                    if failure.code == rusqlite::ErrorCode::ConstraintViolation =>
                {
                    return Ok(None);
                }
                Err(error) => return Err(error),
            }

            // One recorded message per queued input, in enqueue order, each
            // with the origin it arrived with. Each is transcript-only until
            // the turn admits it (`settle_queued_input`): it has not yet
            // passed the checks a direct message passes before it is
            // recorded, so nothing replays it to a model before then.
            let mut messages = Vec::with_capacity(queued.len());
            for (index, item) in queued.iter().enumerate() {
                let recorded_at = now + chrono::Duration::nanoseconds(index as i64);
                let position: i32 = tx.query_row(
                    "SELECT COALESCE(MAX(position) + 1, 0) FROM messages WHERE thread_id = ?1",
                    params![thread_id.to_string()],
                    |row| row.get(0),
                )?;
                let message_id = Uuid::new_v4();
                let delivered = item
                    .turn_options
                    .as_ref()
                    .is_some_and(|options| options.delivered);
                tx.execute(
                    "INSERT INTO messages
                         (id, thread_id, turn_id, role, content, position, agent_id, tool_call_id, tool_name, created_at, attachments, origin, delivered, transcript_only, client_id)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL, NULL, ?8, ?9, ?10, ?11, 1, ?12)",
                    params![
                        message_id.to_string(),
                        thread_id.to_string(),
                        turn_id.to_string(),
                        Role::User.to_string(),
                        &item.content,
                        position,
                        &agent_id,
                        recorded_at.to_rfc3339(),
                        encode_attachments(&item.attachments)?,
                        item.origin.as_str(),
                        delivered,
                        item.client_id.map(|id| id.to_string()),
                    ],
                )?;
                let source = crate::turn_input_account::QueuedInputSource::from(item);
                tx.execute(
                    "INSERT INTO turn_input_accounts
                     (message_id, batch_turn_id, seq, source, turn_id, outcome)
                     VALUES (?1, ?2, ?3, ?4, ?2, 'awaiting')",
                    params![
                        message_id.to_string(), turn_id.to_string(), item.seq,
                        serde_json::to_string(&source).map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?,
                    ],
                )?;
                messages.push(Message {
                    workflow_run_id: None,
                    id: message_id,
                    client_id: item.client_id,
                    thread_id,
                    attachments: item.attachments.clone(),
                    turn_id: Some(turn_id),
                    role: Role::User,
                    origin: item.origin,
                    delivered,
                    history: crate::model::MessageHistory::TranscriptOnly,
                    content: item.content.clone(),
                    position,
                    agent_id: agent_id.clone(),
                    tool_call_id: None,
                    tool_name: None,
                    created_at: recorded_at,
                });
            }
            let mut schedule_run_ids = Vec::new();
            let mut channel_origins = Vec::new();
            for item in &queued {
                if let Some(run_id) = item.schedule_run_id {
                    tx.execute("UPDATE schedule_runs SET state = 'running', turn_id = ?2, started_at = ?3 WHERE id = ?1 AND state = 'pending'",
                        params![run_id.to_string(), turn_id.to_string(), &now_str])?;
                    schedule_run_ids.push(run_id);
                }
                for message_id in &item.channel_message_ids {
                    let origin = tx.query_row("SELECT integration, account, conversation FROM channel_inbound_messages WHERE id = ?1",
                        params![message_id.to_string()], |row| Ok(crate::model::PendingChannelOrigin {
                            integration: row.get(0)?, account: row.get(1)?, conversation: row.get(2)?,
                        }))?;
                    if !channel_origins.iter().any(|existing: &crate::model::PendingChannelOrigin|
                        existing.integration == origin.integration && existing.account == origin.account && existing.conversation == origin.conversation) {
                        channel_origins.push(origin);
                    }
                    tx.execute("UPDATE channel_inbound_messages SET state = 'presented', turn_id = ?2, presented_at = ?3 WHERE id = ?1 AND state = 'pending'",
                        params![message_id.to_string(), turn_id.to_string(), &now_str])?;
                }
            }
            for item in &queued {
                tx.execute("DELETE FROM turn_queue WHERE id = ?1", params![item.id.to_string()])?;
            }
            if shutdown.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Acquire)) {
                return Ok(None);
            }
            tx.commit()?;
            Ok(Some(DrainedTurnQueue {
                delivery_targets: attribution.delivery_targets.clone(),
                attended: attribution.attended,
                turn: Turn {
                    id: turn_id,
                    thread_id,
                    agent_id,
                    state: TurnState::Pending,
                    user_input: Some(user_input),
                    inbound_audit: None,
                    assistant_response: None,
                    input_tokens: None,
                    output_tokens: None,
                    cost_microcents: None,
                    known_cost_microcents: None,
                    structured_output: None,
                    parent_turn_id: None,
                    created_at: now,
                    completed_at: None,
                    delegated_input_tokens: None,
                    delegated_output_tokens: None,
                    execution_isolation: None,
                    failure_message: None,
                    provider_failure: None,
                    step_failure_notices: Vec::new(),
                    branch_source_turn_id: None,
                    attribution,
                    resume_delegation: false,
                    waited_helpers: 0,
                },
                messages,
                inputs: queued,
                schedule_run_ids,
                channel_origins,
            }))
        })
        .await
    }

    async fn work_stopped(
        &self,
        options: &crate::model::QueuedTurnOptions,
    ) -> Result<bool, StorageError> {
        let options = options.clone();
        self.with_conn(move |conn| resumption_stopped(conn, &options))
            .await
    }

    async fn record_conversation_stopped(
        &self,
        session_id: Uuid,
        reason: &str,
        at: DateTime<Utc>,
    ) -> Result<(), StorageError> {
        let reason = reason.to_owned();
        self.with_conn(move |conn| {
            super::audit::insert_audit_event_at(
                conn,
                NewAuditEvent {
                    id: Uuid::new_v4().to_string(),
                    session_id: Some(session_id),
                    entity_kind: "session".into(),
                    entity_id: session_id.to_string(),
                    event_kind: TURN_STOP_REQUESTED.into(),
                    summary: reason,
                    metadata: serde_json::json!({}),
                },
                at,
            )
            .map(|_| ())
        })
        .await
    }

    async fn end_stopped_turn(&self, thread_id: Uuid, turn_id: Uuid) -> Result<bool, StorageError> {
        let stopped = self
            .with_conn(move |conn| {
                let id = turn_id.to_string();
                let reached = stop_reached_turn("s", "t", "h");
                let stopped: bool = conn.query_row(
                    &format!(
                        "WITH RECURSIVE work(id) AS (
                             SELECT id FROM turns WHERE id = ?1
                             UNION SELECT t.parent_turn_id FROM work
                                 JOIN turns t ON t.id = work.id WHERE t.parent_turn_id IS NOT NULL)
                         SELECT EXISTS (
                             SELECT 1 FROM work
                             JOIN turns t ON t.id = work.id
                             JOIN threads h ON h.id = t.thread_id
                             JOIN audit_events s ON {reached})"
                    ),
                    params![id],
                    |row| row.get(0),
                )?;
                if stopped {
                    conn.execute(
                        "UPDATE turns SET resume_delegation = 0 WHERE id = ?1",
                        params![id],
                    )?;
                }
                Ok(stopped)
            })
            .await?;
        if stopped {
            let ending = crate::model::TurnEnding::Cancelled;
            crate::store::TurnStore::end_turn(self, thread_id, turn_id, None, Vec::new(), ending)
                .await?;
        }
        Ok(stopped)
    }

    async fn take_stopped_continuations(
        &self,
    ) -> Result<Vec<crate::model::StoppedContinuation>, StorageError> {
        self.with_conn(|conn| {
            let tx = conn.unchecked_transaction()?;
            let waiting = {
                let mut stmt = tx.prepare(&format!(
                    "SELECT {COLUMNS} FROM turn_queue
                     WHERE turn_options IS NOT NULL OR origin = 'delegation' ORDER BY seq"
                ))?;
                let rows = stmt.query_map([], row_to_queued)?;
                rows.collect::<rusqlite::Result<Vec<_>>>()?
            };
            let mut taken = Vec::new();
            for item in waiting {
                if !goes_on_with_stopped_work(
                    &tx,
                    item.turn_options.as_ref(),
                    item.origin,
                    item.session_id,
                    item.created_at,
                )? {
                    continue;
                }
                // The chat's message was part of the stopped work, and is not
                // to be taken for one that has yet to be read.
                for message in channel_message_ids(&tx, item.id)? {
                    tx.execute(
                        "UPDATE channel_inbound_messages
                         SET state = 'discarded', discard_reason = 'stopped'
                         WHERE id = ?1 AND state = 'pending'",
                        [message.to_string()],
                    )?;
                }
                tx.execute(
                    "DELETE FROM turn_queue WHERE id = ?1",
                    [item.id.to_string()],
                )?;
                let kept = if holds_helper_result(item.turn_options.as_ref()) {
                    let agent_id = tx.query_row(
                        "SELECT agent_id FROM threads WHERE id = ?1",
                        [item.thread_id.to_string()],
                        |row| row.get(0),
                    )?;
                    Some(crate::sqlite::message::append_message_row(
                        &tx,
                        crate::model::AppendMessage {
                            client_id: None,
                            thread_id: item.thread_id,
                            turn_id: None,
                            role: Role::User,
                            origin: item.origin,
                            delivered: true,
                            content: item.content,
                            attachments: Vec::new(),
                            agent_id,
                        },
                        crate::model::MessageHistory::Replay,
                    )?)
                } else {
                    None
                };
                taken.push(crate::model::StoppedContinuation {
                    session_id: item.session_id,
                    queued_id: item.id,
                    kept,
                });
            }
            tx.commit()?;
            Ok(taken)
        })
        .await
    }

    async fn restore_unadmitted_queue(
        &self,
        turn_id: Uuid,
    ) -> Result<Option<crate::model::RestoredTurnQueue>, StorageError> {
        self.with_conn(move |conn| {
            let tx = conn.unchecked_transaction()?;
            let id = turn_id.to_string();
            let Some(session_id) = tx.query_row(
                "SELECT h.session_id FROM threads h JOIN turns t ON t.thread_id = h.id
                 WHERE t.id = ?1 AND t.state = 'pending'",
                params![id], |row| parse_uuid(&row.get::<_, String>(0)?),
            ).optional()? else { return Ok(None) };
            let mut restored = Vec::new();
            let mut removed_messages = Vec::new();
            for input in unadmitted_inputs(&tx, &id)? {
                let Some(queue) = &input.source.queue else { continue };
                if holds_helper_result(queue.turn_options.as_ref()) {
                    // Back in the queue it would start the work again. The
                    // turn that was stopped keeps it instead.
                    input.keep(&tx)?;
                    continue;
                }
                removed_messages.push(parse_uuid(&input.message_id)?);
                restored.push(input.put_back(&tx, session_id, &id)?);
            }
            if restored.is_empty() {
                // A direct request has no queue row. Its initial turn field
                // is provisional until a message passes admission.
                tx.execute(
                    "UPDATE turns SET user_input = NULL, inbound_audit = NULL WHERE id = ?1
                     AND NOT EXISTS (SELECT 1 FROM messages WHERE turn_id = ?1 AND role = 'user' AND transcript_only = 0)",
                    params![id],
                )?;
                tx.commit()?;
                return Ok(None);
            }
            if restored.iter().any(|input| input.reserved_turn_id() == Some(turn_id)) {
                tx.execute("DELETE FROM turns WHERE id = ?1", params![id])?;
            } else {
                tx.execute(
                    &format!("UPDATE turns SET state = 'cancelled', completed_at = ?2,
                     inbound_audit = NULL, user_input = {INPUTS_LEFT}
                     WHERE id = ?1"),
                    params![id, Utc::now().to_rfc3339()],
                )?;
            }
            tx.commit()?;
            Ok(Some(crate::model::RestoredTurnQueue { session_id, inputs: restored, removed_messages }))
        }).await
    }

    async fn turn_input_accounts(
        &self,
        batch_turn_id: Uuid,
    ) -> Result<Vec<crate::turn_input_account::TurnInputAccount>, StorageError> {
        use crate::turn_input_account::{InputOutcome, TurnInputAccount};
        self.with_conn(move |conn| {
            let mut query = conn.prepare(
                "SELECT message_id, source, turn_id, outcome FROM turn_input_accounts
                 WHERE batch_turn_id = ?1 ORDER BY seq",
            )?;
            query
                .query_map(params![batch_turn_id.to_string()], |row| {
                    let source =
                        serde_json::from_str(&row.get::<_, String>(1)?).map_err(|error| {
                            rusqlite::Error::FromSqlConversionFailure(
                                1,
                                rusqlite::types::Type::Text,
                                Box::new(error),
                            )
                        })?;
                    let outcome = match row.get::<_, String>(3)?.as_str() {
                        "awaiting" => InputOutcome::AwaitingAdmission,
                        "admitted" => InputOutcome::Admitted,
                        "refused" => InputOutcome::Refused,
                        "requeued" => InputOutcome::Requeued,
                        other => {
                            return Err(rusqlite::Error::FromSqlConversionFailure(
                                3,
                                rusqlite::types::Type::Text,
                                format!("unknown admission outcome {other}").into(),
                            ));
                        }
                    };
                    Ok(TurnInputAccount {
                        message_id: parse_uuid(&row.get::<_, String>(0)?)?,
                        source,
                        turn_id: parse_uuid(&row.get::<_, String>(2)?)?,
                        outcome,
                    })
                })?
                .collect()
        })
        .await
    }

    async fn sessions_with_queue_to_run(&self) -> Result<Vec<Uuid>, StorageError> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT session_id, created_at FROM turn_queue ORDER BY session_id, seq",
            )?;
            let rows: Vec<(Uuid, DateTime<Utc>)> = stmt
                .query_map([], |row| {
                    Ok((
                        parse_uuid(&row.get::<_, String>(0)?)?,
                        parse_dt(&row.get::<_, String>(1)?)?,
                    ))
                })?
                .collect::<rusqlite::Result<_>>()?;
            let mut sessions = Vec::new();
            for (session_id, created_at) in rows {
                if sessions.last() == Some(&session_id) {
                    continue;
                }
                if !queue_stopped_since(conn, session_id, created_at)? {
                    sessions.push(session_id);
                }
            }
            Ok(sessions)
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    mod helper_results;
    mod steering;
    use super::*;
    use crate::fixtures::new_session;
    use crate::model::{NewThread, NewTopic, QueuedMessageRefusal};
    use crate::store::{MessageStore, SessionStore, ThreadStore, TopicStore, TurnStore};

    async fn session_and_thread() -> (SqliteStorage, Uuid, Uuid) {
        session_and_thread_in(SqliteStorage::in_memory().unwrap()).await
    }

    async fn session_and_thread_in(storage: SqliteStorage) -> (SqliteStorage, Uuid, Uuid) {
        let topic = TopicStore::create(
            &storage,
            NewTopic {
                name: "t".into(),
                slug: "t".into(),
            },
        )
        .await
        .unwrap();
        let session = storage.create_session(new_session(topic.id)).await.unwrap();
        let thread = ThreadStore::create(
            &storage,
            NewThread {
                session_id: session.id,
                agent_id: "gateway".into(),
            },
        )
        .await
        .unwrap();
        (storage, session.id, thread.id)
    }

    fn queued(session_id: Uuid, thread_id: Uuid, content: &str) -> NewQueuedTurnInput {
        NewQueuedTurnInput {
            own_turn: false,
            requested_model: None,
            turn_options: None,
            skill_names: Vec::new(),
            delivery_targets: Vec::new(),
            attended: true,
            client_id: None,
            session_id,
            thread_id,
            origin: MessageOrigin::User,
            content: content.into(),
            attachments: Vec::new(),
            schedule_run_id: None,
            channel_message_ids: Vec::new(),
            limits_handed_on: None,
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn shutdown_during_the_queue_take_rolls_back_the_transaction() {
        use rusqlite::functions::FunctionFlags;
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };

        let (storage, session, thread) = session_and_thread().await;
        let input = storage
            .enqueue_turn_input(queued(session, thread, "hold for restart"))
            .await
            .unwrap();
        let shutdown = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&shutdown);
        storage
            .with_conn(move |conn| {
                conn.create_scalar_function(
                    "start_shutdown",
                    0,
                    FunctionFlags::SQLITE_UTF8,
                    move |_| {
                        flag.store(true, Ordering::Release);
                        Ok(0)
                    },
                )?;
                conn.execute_batch(
                    "CREATE TEMP TRIGGER shutdown_on_take AFTER DELETE ON turn_queue
                BEGIN SELECT start_shutdown(); END;",
                )
            })
            .await
            .unwrap();
        assert!(
            storage
                .drain_queued_turn_inputs_before_shutdown(session, "gateway", Some(&shutdown))
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            shutdown.load(Ordering::Acquire),
            "shutdown was raised inside the transaction"
        );
        assert_eq!(
            storage.list_queued_turn_inputs(session).await.unwrap(),
            [input]
        );
        assert!(
            storage
                .list_turns_by_thread(thread)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            storage
                .list_messages_by_thread(thread)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_veto_notice_failure_rolls_back_the_ending_and_queue_account() {
        let (storage, session, thread) = session_and_thread().await;
        storage
            .enqueue_turn_input(NewQueuedTurnInput {
                client_id: Some(Uuid::new_v4()),
                ..queued(session, thread, "private input")
            })
            .await
            .unwrap();
        let batch = storage
            .drain_queued_turn_inputs(session, "gateway")
            .await
            .unwrap()
            .unwrap();
        storage
            .with_conn(|conn| {
                conn.execute_batch(
                    "CREATE TRIGGER fail_veto_notice BEFORE INSERT ON messages
             WHEN NEW.origin = 'platform' BEGIN SELECT RAISE(ABORT, 'notice write failed'); END;",
                )
            })
            .await
            .unwrap();
        assert!(
            storage
                .fail_inbound_veto(batch.turn.id, "blocked at intake")
                .await
                .is_err()
        );
        assert_eq!(
            storage
                .get_turn(batch.turn.id)
                .await
                .unwrap()
                .unwrap()
                .state,
            TurnState::Pending
        );
        assert_eq!(
            storage.turn_input_accounts(batch.turn.id).await.unwrap()[0].outcome,
            crate::turn_input_account::InputOutcome::AwaitingAdmission
        );
        assert_eq!(
            storage.list_messages_by_thread(thread).await.unwrap()[0].id,
            batch.messages[0].id
        );
        assert!(
            storage
                .refuse_queued_message(
                    batch.messages[0].id,
                    QueuedMessageRefusal::Discarded,
                    "blocked at intake"
                )
                .await
                .is_err()
        );
        assert_eq!(storage.list_turns_by_thread(thread).await.unwrap().len(), 1);

        storage
            .with_conn(|conn| conn.execute_batch("DROP TRIGGER fail_veto_notice"))
            .await
            .unwrap();
        let removed = storage
            .fail_inbound_veto(batch.turn.id, "blocked at intake")
            .await
            .unwrap();
        assert_eq!(
            removed,
            [crate::model::VetoedMessage {
                id: batch.messages[0].id,
                client_id: batch.messages[0].client_id,
            }]
        );
        assert!(
            storage
                .fail_inbound_veto(batch.turn.id, "blocked at intake")
                .await
                .unwrap()
                .is_empty(),
            "a turn vetoed already has nothing left to remove"
        );
        let turn = storage.get_turn(batch.turn.id).await.unwrap().unwrap();
        assert_eq!(turn.state, TurnState::Failed);
        assert_eq!(turn.failure_message.as_deref(), Some("blocked at intake"));
        let messages = storage.list_messages_by_thread(thread).await.unwrap();
        let [notice] = messages.as_slice() else {
            panic!("exactly one notice must replace the input")
        };
        assert_eq!(notice.content, crate::model::INBOUND_VETO_NOTICE);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn admission_accounts_survive_equal_text_and_discarded_messages() {
        use crate::model::{QueuedInputAdmission, QueuedMessageRefusal};
        use crate::store::{MessageStore, TurnStore};
        use crate::turn_input_account::{InputOutcome, QueuedInputSource};

        let (storage, session, thread) = session_and_thread().await;
        for attended in [false, true] {
            storage
                .enqueue_turn_input(NewQueuedTurnInput {
                    client_id: Some(Uuid::new_v4()),
                    attended,
                    delivery_targets: vec![serde_json::json!({"chat": Uuid::new_v4()})],
                    ..queued(session, thread, "same")
                })
                .await
                .unwrap();
        }
        let batch = storage
            .drain_queued_turn_inputs(session, "gateway")
            .await
            .unwrap()
            .unwrap();
        let split = storage
            .refuse_queued_message(
                batch.messages[0].id,
                QueuedMessageRefusal::Discarded,
                "vetoed",
            )
            .await
            .unwrap()
            .unwrap();
        storage
            .settle_queued_input(batch.turn.id, QueuedInputAdmission::Discarded)
            .await
            .unwrap();
        let rows = storage.turn_input_accounts(batch.turn.id).await.unwrap();
        assert_eq!(rows.len(), 2);
        for ((account, input), message) in rows.iter().zip(&batch.inputs).zip(&batch.messages) {
            assert_eq!(account.source, QueuedInputSource::from(input));
            assert_eq!(account.message_id, message.id);
            assert_eq!(account.outcome, InputOutcome::Refused);
            assert!(storage.get_message(message.id).await.unwrap().is_none());
        }
        assert_eq!(rows[0].turn_id, split);
        assert!(
            !storage
                .get_turn(split)
                .await
                .unwrap()
                .unwrap()
                .attribution
                .attended
        );
        assert_eq!(rows[1].turn_id, batch.turn.id);
        assert_eq!(
            storage
                .admitted_queued_sources(batch.turn.id)
                .await
                .unwrap(),
            Some(vec![])
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn continuation_handover_is_atomic_and_exclusive() {
        use crate::model::{NewChannelInboundMessage, NewTurn};
        use crate::store::{ChannelQueueStore, TurnStore};

        let (storage, session, thread) = session_and_thread().await;
        storage
            .ingest_channel_inbound(
                (0..4)
                    .map(|n| NewChannelInboundMessage {
                        integration: "telegram".into(),
                        account: "ops".into(),
                        conversation: "chat".into(),
                        external_id: n.to_string(),
                        sender: "ben".into(),
                        content: format!("message {n}"),
                        ..Default::default()
                    })
                    .collect(),
                "telegram",
                "ops",
                "4",
            )
            .await
            .unwrap();
        let rows = storage.list_pending_channel_messages().await.unwrap();
        let other_thread = ThreadStore::create(
            &storage,
            NewThread {
                session_id: session,
                agent_id: "other".into(),
            },
        )
        .await
        .unwrap();
        storage
            .enqueue_turn_input(NewQueuedTurnInput {
                attended: false,
                channel_message_ids: vec![rows[2].id],
                ..queued(session, other_thread.id, "unrelated")
            })
            .await
            .unwrap();
        let other = storage
            .drain_queued_turn_inputs(session, "other")
            .await
            .unwrap()
            .unwrap()
            .turn;
        storage
            .update_turn_state(other.id, TurnState::Completed)
            .await
            .unwrap();
        storage
            .enqueue_turn_input(NewQueuedTurnInput {
                attended: false,
                channel_message_ids: vec![rows[0].id, rows[1].id],
                ..queued(session, thread, "delegate")
            })
            .await
            .unwrap();
        let parent = storage
            .drain_queued_turn_inputs(session, "gateway")
            .await
            .unwrap()
            .unwrap()
            .turn;
        storage
            .update_turn_state(parent.id, TurnState::Delegating)
            .await
            .unwrap();
        let snapshot = serde_json::to_value(
            storage
                .list_channel_messages_by_turn(parent.id)
                .await
                .unwrap(),
        )
        .unwrap();
        let unrelated = serde_json::to_value(
            storage
                .list_channel_messages_by_turn(other.id)
                .await
                .unwrap(),
        )
        .unwrap();
        let continuation = NewQueuedTurnInput {
            origin: MessageOrigin::Delegation,
            channel_message_ids: vec![rows[0].id, rows[1].id],
            ..queued(session, thread, "continue")
        };
        // Each invalid claim fails after touching a valid first row. The
        // parent's recovery mark, row states and queue must all roll back.
        for invalid in [rows[2].id, rows[3].id, Uuid::new_v4(), rows[0].id] {
            assert!(
                storage
                    .enqueue_delegation_continuation(
                        parent.id,
                        "gateway restarted",
                        NewQueuedTurnInput {
                            channel_message_ids: vec![rows[0].id, invalid],
                            ..continuation.clone()
                        }
                    )
                    .await
                    .is_err()
            );
            assert_eq!(
                storage.get_turn(parent.id).await.unwrap().unwrap().state,
                TurnState::Delegating
            );
            assert_eq!(
                serde_json::to_value(
                    storage
                        .list_channel_messages_by_turn(parent.id)
                        .await
                        .unwrap()
                )
                .unwrap(),
                snapshot
            );
            assert!(
                storage
                    .list_queued_turn_inputs(session)
                    .await
                    .unwrap()
                    .is_empty()
            );
        }
        // A queue insertion failure also rolls back the hand-over.
        assert!(
            storage
                .enqueue_delegation_continuation(
                    parent.id,
                    "gateway restarted",
                    NewQueuedTurnInput {
                        schedule_run_id: Some(Uuid::new_v4()),
                        ..continuation.clone()
                    }
                )
                .await
                .is_err()
        );
        assert_eq!(
            serde_json::to_value(
                storage
                    .list_channel_messages_by_turn(parent.id)
                    .await
                    .unwrap()
            )
            .unwrap(),
            snapshot
        );
        assert_eq!(
            storage.get_turn(parent.id).await.unwrap().unwrap().state,
            TurnState::Delegating
        );
        assert!(
            storage
                .list_queued_turn_inputs(session)
                .await
                .unwrap()
                .is_empty()
        );

        let held = storage
            .enqueue_delegation_continuation(parent.id, "gateway restarted", continuation.clone())
            .await
            .unwrap();
        assert_eq!(held.channel_message_ids, vec![rows[0].id, rows[1].id]);
        assert_eq!(
            storage.get_turn(parent.id).await.unwrap().unwrap().state,
            TurnState::Interrupted
        );
        assert!(
            storage
                .list_channel_messages_by_turn(parent.id)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            storage
                .enqueue_delegation_continuation(
                    parent.id,
                    "gateway restarted",
                    continuation.clone()
                )
                .await
                .is_err()
        );
        // Both ordinary and recovery callers are unable to link a row to
        // another queued input, even though the row is pending again.
        assert!(
            storage
                .enqueue_turn_input(continuation.clone())
                .await
                .is_err()
        );
        // No live turn is registered while the continuation waits, so the
        // other delegating parent is written as recovery would find it.
        let another_parent = storage
            .create_turn(NewTurn {
                thread_id: thread,
                agent_id: "gateway".into(),
                state: TurnState::Completed,
                user_input: None,
                parent_turn_id: None,
            })
            .await
            .unwrap();
        let another_parent_id = another_parent.id.to_string();
        storage
            .with_conn(move |conn| {
                conn.execute(
                    "UPDATE turns SET state = 'delegating', completed_at = NULL WHERE id = ?1",
                    params![another_parent_id],
                )
            })
            .await
            .unwrap();
        assert!(
            storage
                .enqueue_delegation_continuation(
                    another_parent.id,
                    "gateway restarted",
                    continuation
                )
                .await
                .is_err()
        );
        assert_eq!(
            storage.list_queued_turn_inputs(session).await.unwrap(),
            vec![held]
        );
        assert_eq!(
            serde_json::to_value(
                storage
                    .list_channel_messages_by_turn(other.id)
                    .await
                    .unwrap()
            )
            .unwrap(),
            unrelated
        );
        assert_eq!(
            serde_json::to_value(storage.list_pending_channel_messages().await.unwrap()).unwrap(),
            serde_json::json!([rows[3]])
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_arrival_batch_is_not_partially_enqueued() {
        let (storage, session, thread) = session_and_thread().await;
        let result = storage
            .enqueue_turn_inputs(vec![
                queued(session, thread, "first"),
                queued(session, Uuid::new_v4(), "invalid destination"),
            ])
            .await;
        assert!(result.is_err());
        assert!(
            storage
                .list_queued_turn_inputs(session)
                .await
                .unwrap()
                .is_empty(),
            "an invalid arrival batch must leave no partially queued input"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn mixed_threads_drain_consecutive_groups_without_moving_messages() {
        use crate::store::TurnStore;
        let (storage, session, first_thread) = session_and_thread().await;
        let second_thread = ThreadStore::create(
            &storage,
            NewThread {
                session_id: session,
                agent_id: "gateway".into(),
            },
        )
        .await
        .unwrap()
        .id;
        for (thread, text) in [
            (first_thread, "a"),
            (first_thread, "b"),
            (second_thread, "c"),
            (first_thread, "d"),
        ] {
            storage
                .enqueue_turn_input(queued(session, thread, text))
                .await
                .unwrap();
        }
        for (thread, expected) in [
            (first_thread, vec!["a", "b"]),
            (second_thread, vec!["c"]),
            (first_thread, vec!["d"]),
        ] {
            let drained = storage
                .drain_queued_turn_inputs(session, "gateway")
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                drained
                    .messages
                    .iter()
                    .map(|row| (row.thread_id, row.content.as_str()))
                    .collect::<Vec<_>>(),
                expected
                    .iter()
                    .map(|text| (thread, *text))
                    .collect::<Vec<_>>(),
                "a drain must take only the consecutive inputs for its thread"
            );
            storage
                .update_turn_state(drained.turn.id, TurnState::Completed)
                .await
                .unwrap();
        }
        assert!(
            storage
                .list_queued_turn_inputs(session)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn interrupt_precedes_work_restored_by_the_stop_even_after_reopening() {
        use crate::model::QueuedTurnOptions;
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("queue.sqlite");
        let (storage, session, thread) =
            session_and_thread_in(SqliteStorage::open(&path).unwrap()).await;
        let earlier = storage
            .enqueue_turn_input(queued(session, thread, "Earlier"))
            .await
            .unwrap();
        let taking = storage
            .drain_queued_turn_inputs(session, "gateway")
            .await
            .unwrap()
            .unwrap();
        let next = storage
            .enqueue_turn_input(queued(session, thread, "Later"))
            .await
            .unwrap();
        let urgent = storage
            .enqueue_turn_input(NewQueuedTurnInput {
                turn_options: Some(QueuedTurnOptions {
                    interrupt_turn_id: Some(taking.turn.id),
                    ..Default::default()
                }),
                ..queued(session, thread, "Urgent")
            })
            .await
            .unwrap();
        storage
            .restore_unadmitted_queue(taking.turn.id)
            .await
            .unwrap()
            .unwrap();
        drop(storage);
        let storage = SqliteStorage::open(&path).unwrap();
        let first = storage
            .drain_queued_turn_inputs(session, "gateway")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first.inputs, [urgent]);
        assert_eq!(
            storage.list_queued_turn_inputs(session).await.unwrap(),
            [earlier, next]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_queued_request_with_turn_options_runs_in_its_own_batch() {
        use crate::{model::QueuedTurnOptions, store::TurnStore};

        let (storage, session, thread) = session_and_thread().await;
        let options = QueuedTurnOptions {
            retry_of: None,
            output_schema: Some(serde_json::json!({ "type": "object" })),
            compaction_focus: Some("Keep decision dates".into()),
            ..Default::default()
        };
        let retry = QueuedTurnOptions {
            retry_of: Some(Uuid::new_v4()),
            ..Default::default()
        };
        for (text, turn_options) in [
            ("plain", None),
            ("retry", Some(retry.clone())),
            ("first configured", Some(options.clone())),
            ("second configured", Some(options.clone())),
            ("plain again", None),
        ] {
            storage
                .enqueue_turn_input(NewQueuedTurnInput {
                    turn_options,
                    ..queued(session, thread, text)
                })
                .await
                .unwrap();
        }
        for (text, expected) in [
            ("plain", None),
            ("retry", Some(&retry)),
            ("first configured", Some(&options)),
            ("second configured", Some(&options)),
            ("plain again", None),
        ] {
            let drained = storage
                .drain_queued_turn_inputs(session, "gateway")
                .await
                .unwrap()
                .unwrap();
            let [input] = drained.inputs.as_slice() else {
                panic!("expected one input in the batch");
            };
            assert_eq!(input.content, text);
            assert_eq!(input.turn_options.as_ref(), expected);
            storage
                .update_turn_state(drained.turn.id, TurnState::Completed)
                .await
                .unwrap();
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn consecutive_inputs_share_a_turn_only_when_their_model_choices_match() {
        use crate::store::TurnStore;

        let (storage, session, thread) = session_and_thread().await;
        for (text, model) in [
            ("first", Some("alternate")),
            ("second", Some("alternate")),
            ("third", None),
            ("fourth", Some("alternate")),
        ] {
            storage
                .enqueue_turn_input(NewQueuedTurnInput {
                    requested_model: model.map(str::to_owned),
                    ..queued(session, thread, text)
                })
                .await
                .unwrap();
        }

        for (expected, model) in [
            (vec!["first", "second"], Some("alternate")),
            (vec!["third"], None),
            (vec!["fourth"], Some("alternate")),
        ] {
            let drained = storage
                .drain_queued_turn_inputs(session, "gateway")
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                drained
                    .inputs
                    .iter()
                    .map(|input| input.content.as_str())
                    .collect::<Vec<_>>(),
                expected
            );
            assert!(
                drained
                    .inputs
                    .iter()
                    .all(|input| input.requested_model.as_deref() == model)
            );
            storage
                .update_turn_state(drained.turn.id, TurnState::Completed)
                .await
                .unwrap();
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn inputs_held_to_different_limits_never_share_a_turn() {
        use crate::store::TurnStore;

        let (storage, session, thread) = session_and_thread().await;
        let limits = Some(serde_json::json!({"preset": "workspace"}));
        for (text, limits) in [
            ("agent's", limits.clone()),
            ("agent's next", limits.clone()),
            ("person's", None),
        ] {
            storage
                .enqueue_turn_input(NewQueuedTurnInput {
                    limits_handed_on: limits,
                    ..queued(session, thread, text)
                })
                .await
                .unwrap();
        }

        for (inputs, limits) in [(2, limits), (1, None)] {
            let drained = storage
                .drain_queued_turn_inputs(session, "gateway")
                .await
                .unwrap()
                .unwrap();
            assert_eq!(drained.inputs.len(), inputs);
            // The turn keeps what its messages waited with.
            let turn = storage.get_turn(drained.turn.id).await.unwrap().unwrap();
            assert_eq!(turn.attribution.limits_handed_on, limits);
            storage
                .update_turn_state(turn.id, TurnState::Completed)
                .await
                .unwrap();
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_live_sibling_thread_prevents_a_session_drain() {
        use crate::model::NewTurn;
        use crate::store::TurnStore;
        let (storage, session, thread) = session_and_thread().await;
        let sibling = ThreadStore::create(
            &storage,
            NewThread {
                session_id: session,
                agent_id: "gateway".into(),
            },
        )
        .await
        .unwrap();
        storage
            .create_turn(NewTurn {
                thread_id: sibling.id,
                agent_id: "gateway".into(),
                state: TurnState::Processing,
                user_input: None,
                parent_turn_id: None,
            })
            .await
            .unwrap();
        let sibling_start = storage
            .create_turn(NewTurn {
                thread_id: thread,
                agent_id: "gateway".into(),
                state: TurnState::Pending,
                user_input: None,
                parent_turn_id: None,
            })
            .await;
        assert!(matches!(
            sibling_start,
            Err(StorageError::ConstraintViolation(_))
        ));
        storage
            .enqueue_turn_input(queued(session, thread, "waiting"))
            .await
            .unwrap();
        assert!(
            storage
                .drain_queued_turn_inputs(session, "gateway")
                .await
                .unwrap()
                .is_none(),
            "a sibling's actual active turn must hold the whole session"
        );
        assert_eq!(
            storage
                .list_queued_turn_inputs(session)
                .await
                .unwrap()
                .len(),
            1
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_queue_receipt_survives_consumption_and_reopening_but_never_a_failed_insert() {
        let root = tempfile::tempdir().unwrap();
        let database = root.path().join("answers.db");
        let (storage, session, thread) =
            session_and_thread_in(SqliteStorage::open(&database).unwrap()).await;
        let id = Uuid::new_v4();
        let receipt = NewAuditEvent {
            id: format!("receipt-{id}"),
            session_id: Some(session),
            entity_kind: "queued_input".into(),
            entity_id: id.to_string(),
            event_kind: "queued".into(),
            summary: "Answer queued".into(),
            metadata: serde_json::json!({}),
        };
        let input = queued(session, thread, "answer");
        let mut invalid = input.clone();
        invalid.channel_message_ids.push(Uuid::new_v4());
        assert!(
            storage
                .enqueue_turn_input_once(id, invalid, receipt.clone())
                .await
                .is_err()
        );
        let accepted = storage
            .enqueue_turn_input_once(id, input.clone(), receipt.clone())
            .await
            .unwrap();
        let batch = storage
            .drain_queued_turn_inputs(session, "gateway")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(batch.inputs, accepted);
        drop(storage);
        let storage = SqliteStorage::open(&database).unwrap();
        assert!(
            storage
                .enqueue_turn_input_once(id, input, receipt)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            storage
                .list_queued_turn_inputs(session)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn queue_attendance_and_client_identity_survive_reopening() {
        let root = tempfile::tempdir().unwrap();
        let database = root.path().join("queue.db");
        let (storage, session_id, thread_id) =
            session_and_thread_in(SqliteStorage::open(&database).unwrap()).await;
        let held = storage
            .enqueue_turn_input(NewQueuedTurnInput {
                attended: false,
                client_id: Some(Uuid::new_v4()),
                ..queued(session_id, thread_id, "unattended send")
            })
            .await
            .unwrap();
        drop(storage);
        let reopened = SqliteStorage::open(&database).unwrap();
        let listed = reopened.list_queued_turn_inputs(session_id).await.unwrap();
        let drained = reopened
            .drain_queued_turn_inputs(session_id, "gateway")
            .await
            .unwrap()
            .unwrap();
        drop(reopened);
        let reopened = SqliteStorage::open(&database).unwrap();
        let recorded = crate::store::MessageStore::list_messages_by_thread(&reopened, thread_id)
            .await
            .unwrap();
        let [message] = recorded.as_slice() else {
            panic!("the drain should have recorded one request");
        };
        assert_eq!(message.client_id, held.client_id);
        assert_eq!(
            message.history,
            crate::model::MessageHistory::TranscriptOnly
        );

        let accounts = reopened.turn_input_accounts(drained.turn.id).await.unwrap();
        let [account] = accounts.as_slice() else {
            panic!("the drain should have accounted for one input");
        };
        assert_eq!(account.message_id, message.id);
        assert_eq!(account.source.client_id, held.client_id);
        assert_eq!(
            account.outcome,
            crate::turn_input_account::InputOutcome::AwaitingAdmission
        );
        assert_eq!(
            (listed, drained.attended),
            (vec![held], false),
            "a reopened queue must retain its client's identity and source attendance through the drain"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn api_and_attended_requests_keep_separate_execution() {
        let (storage, session_id, thread_id) = session_and_thread().await;
        let mut api_ids = Vec::new();
        for text in ["API request", "Next API request"] {
            let input = storage
                .enqueue_turn_input(NewQueuedTurnInput {
                    attended: false,
                    own_turn: true,
                    ..queued(session_id, thread_id, text)
                })
                .await
                .unwrap();
            assert_eq!(
                storage.queued_api_request(input.id).await.unwrap(),
                Some(QueuedApiRequest::Waiting)
            );
            api_ids.push(input.id);
        }
        storage
            .enqueue_turn_input(queued(session_id, thread_id, "Browser request"))
            .await
            .unwrap();

        let drained = storage
            .drain_queued_turn_inputs(session_id, "gateway")
            .await
            .unwrap()
            .unwrap();
        assert!(!drained.attended);
        assert_eq!(drained.inputs.len(), 1);
        assert_eq!(drained.inputs[0].content, "API request");
        assert_eq!(drained.turn.id, api_ids[0]);
        assert_eq!(storage.queued_api_request(api_ids[0]).await.unwrap(), None);
        assert_eq!(
            storage.queued_api_request(api_ids[1]).await.unwrap(),
            Some(QueuedApiRequest::Waiting)
        );
        let waiting = storage.list_queued_turn_inputs(session_id).await.unwrap();
        assert_eq!(waiting.len(), 2);
        assert_eq!(waiting[1].content, "Browser request");
        assert!(waiting[1].attended);
        assert_eq!(
            storage.queued_api_request(waiting[1].id).await.unwrap(),
            None
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn deleting_a_schedule_cancels_its_queued_brief_only() {
        use crate::model::{
            NewSchedule, NewScheduleRun, ScheduleCreator, ScheduleKind, ScheduleRunTrigger,
            ScheduleStatus, SessionPolicy,
        };
        use crate::store::{ScheduleStore, SessionStore};
        let (storage, session_id, thread_id) = session_and_thread().await;
        let topic_id = storage
            .get_session(session_id)
            .await
            .unwrap()
            .unwrap()
            .topic_id;
        let schedule = storage
            .create_schedule(NewSchedule {
                id: Uuid::new_v4(),
                message: "scheduled brief".into(),
                status: ScheduleStatus::Active,
                kind: ScheduleKind::Interval,
                expression: "every 5 seconds".into(),
                session_policy: SessionPolicy::Fresh {
                    topic_id: Some(topic_id),
                    agent_id: "gateway".into(),
                },
                creator: ScheduleCreator::User,
                delivery_routing: serde_json::json!({}),
                gate: None,
                script: None,
                next_run_at: None,
                last_run_at: None,
                limits_handed_on: None,
            })
            .await
            .unwrap();
        let run = storage
            .create_schedule_run(NewScheduleRun::pending(
                schedule.id,
                ScheduleRunTrigger::Tick,
                None,
            ))
            .await
            .unwrap();
        storage
            .enqueue_turn_input(NewQueuedTurnInput {
                schedule_run_id: Some(run.id),
                origin: MessageOrigin::Schedule,
                ..queued(session_id, thread_id, "scheduled brief")
            })
            .await
            .unwrap();
        storage
            .enqueue_turn_input(queued(session_id, thread_id, "person message"))
            .await
            .unwrap();
        let deleted = storage.delete_schedule(schedule.id).await;
        let remaining = storage.list_queued_turn_inputs(session_id).await.unwrap();
        assert_eq!(
            (
                deleted.is_ok(),
                storage.get_schedule_run(run.id).await.unwrap().is_none(),
                remaining
                    .iter()
                    .map(|input| input.content.as_str())
                    .collect::<Vec<_>>()
            ),
            (true, true, vec!["person message"]),
            "schedule deletion must succeed, cancelling its run and brief while retaining a person's queued input: {deleted:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn deleting_a_session_settles_its_pending_scheduled_work() {
        use crate::model::{
            NewSchedule, NewScheduleRun, ScheduleCreator, ScheduleKind, ScheduleRunTrigger,
            ScheduleStatus, SessionPolicy,
        };
        use crate::store::{ScheduleStore, SessionStore};
        let (storage, session_id, thread_id) = session_and_thread().await;
        let topic_id = storage
            .get_session(session_id)
            .await
            .unwrap()
            .unwrap()
            .topic_id;
        let schedule = storage
            .create_schedule(NewSchedule {
                id: Uuid::new_v4(),
                message: "scheduled brief".into(),
                status: ScheduleStatus::Active,
                kind: ScheduleKind::Interval,
                expression: "every 5 seconds".into(),
                session_policy: SessionPolicy::Fresh {
                    topic_id: Some(topic_id),
                    agent_id: "gateway".into(),
                },
                creator: ScheduleCreator::User,
                delivery_routing: serde_json::json!({}),
                gate: None,
                script: None,
                next_run_at: None,
                last_run_at: None,
                limits_handed_on: None,
            })
            .await
            .unwrap();
        let run = storage
            .create_schedule_run(NewScheduleRun::pending(
                schedule.id,
                ScheduleRunTrigger::Tick,
                None,
            ))
            .await
            .unwrap();
        storage
            .enqueue_turn_input(NewQueuedTurnInput {
                schedule_run_id: Some(run.id),
                origin: MessageOrigin::Schedule,
                ..queued(session_id, thread_id, "scheduled brief")
            })
            .await
            .unwrap();
        storage
            .enqueue_turn_input(queued(session_id, thread_id, "person message"))
            .await
            .unwrap();
        storage
            .update_schedule_run(
                run.id,
                crate::model::ScheduleRunUpdate {
                    session_id: Some(session_id),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        storage.delete_session(session_id).await.unwrap();
        let settled = storage.get_schedule_run(run.id).await.unwrap().unwrap();
        assert_eq!(
            settled.state,
            crate::model::ScheduleRunState::Failed,
            "deleting a session must settle its pending scheduled work"
        );
        assert!(
            storage
                .list_queued_turn_inputs(session_id)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn drained_rows_have_ordered_instants_in_storage_and_the_announcement() {
        use crate::store::MessageStore;

        let (storage, session_id, thread_id) = session_and_thread().await;
        for content in ["first", "second", "third"] {
            storage
                .enqueue_turn_input(queued(session_id, thread_id, content))
                .await
                .unwrap();
        }
        let drained = storage
            .drain_queued_turn_inputs(session_id, "gateway")
            .await
            .unwrap()
            .unwrap();
        assert!(
            drained
                .messages
                .windows(2)
                .all(|pair| pair[0].created_at < pair[1].created_at),
            "each drained input must have its own ordered instant"
        );
        let recorded = MessageStore::list_messages_by_thread(&storage, thread_id)
            .await
            .unwrap();
        assert_eq!(
            recorded
                .iter()
                .map(|row| (row.id, row.created_at))
                .collect::<Vec<_>>(),
            drained
                .messages
                .iter()
                .map(|row| (row.id, row.created_at))
                .collect::<Vec<_>>(),
            "announced instants must be the instants committed in the transaction"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn arrivals_keep_their_order_and_a_take_empties_the_queue_once() {
        let (storage, session_id, thread_id) = session_and_thread().await;
        let first = storage
            .enqueue_turn_input(queued(session_id, thread_id, "first"))
            .await
            .unwrap();
        let second = storage
            .enqueue_turn_input(NewQueuedTurnInput {
                origin: MessageOrigin::Schedule,
                ..queued(session_id, thread_id, "second")
            })
            .await
            .unwrap();
        assert!(first.seq < second.seq);
        assert_eq!(second.origin, MessageOrigin::Schedule);

        let listed = storage.list_queued_turn_inputs(session_id).await.unwrap();
        assert_eq!(
            listed
                .iter()
                .map(|q| q.content.as_str())
                .collect::<Vec<_>>(),
            vec!["first", "second"]
        );
        assert_eq!(
            storage.sessions_with_queue_to_run().await.unwrap(),
            vec![session_id]
        );

        let drained = storage
            .drain_queued_turn_inputs(session_id, "gateway")
            .await
            .unwrap()
            .expect("two queued inputs drain");
        assert_eq!(drained.turn.user_input.as_deref(), Some("first\n\nsecond"));
        assert_eq!(
            drained
                .messages
                .iter()
                .map(|message| (message.content.as_str(), message.origin, message.turn_id))
                .collect::<Vec<_>>(),
            vec![
                ("first", MessageOrigin::User, Some(drained.turn.id)),
                ("second", MessageOrigin::Schedule, Some(drained.turn.id)),
            ],
            "one recorded message per input, in order, with its origin"
        );
        assert!(
            storage
                .list_queued_turn_inputs(session_id)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            storage
                .drain_queued_turn_inputs(session_id, "gateway")
                .await
                .unwrap()
                .is_none(),
            "a second drain finds nothing: the queue hands over once"
        );
        assert!(
            storage
                .sessions_with_queue_to_run()
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_drain_that_loses_the_claim_leaves_the_queue_exactly_as_it_was() {
        use crate::model::NewTurn;
        use crate::store::TurnStore;

        let (storage, session_id, thread_id) = session_and_thread().await;
        // A live turn holds the session: the drain finds it and the
        // transaction rolls back whole.
        storage
            .create_turn(NewTurn {
                thread_id,
                agent_id: "gateway".into(),
                state: TurnState::Pending,
                user_input: None,
                parent_turn_id: None,
            })
            .await
            .unwrap();
        storage
            .enqueue_turn_input(queued(session_id, thread_id, "waiting"))
            .await
            .unwrap();
        assert!(
            storage
                .drain_queued_turn_inputs(session_id, "gateway")
                .await
                .unwrap()
                .is_none()
        );
        let still_queued = storage.list_queued_turn_inputs(session_id).await.unwrap();
        assert_eq!(still_queued.len(), 1);
        assert_eq!(still_queued[0].content, "waiting");
        assert_eq!(still_queued[0].seq, 0, "the same row, not a re-insertion");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn queued_history_masks_attachment_values_and_preserves_its_shape() {
        use crate::store::SecretStore;
        use serde_json::json;

        let (storage, session_id, thread_id) = session_and_thread().await;
        let year = Utc::now().format("%Y").to_string();
        let image = json!({"kind": "image_url", "url": "https://example.test/private.png"});
        storage.registered_secret_values().replace(vec![
            year.clone(),
            "user".into(),
            "image_url".into(),
            image.to_string(),
        ]);
        storage
            .enqueue_turn_input(NewQueuedTurnInput {
                attachments: vec![image],
                ..queued(session_id, thread_id, &format!("user in {year}"))
            })
            .await
            .unwrap();

        let listed = storage.list_queued_turn_inputs(session_id).await.unwrap();
        assert_eq!(listed[0].origin, MessageOrigin::User);
        assert_eq!(listed[0].content, "[REDACTED_SECRET] in [REDACTED_SECRET]");
        assert_eq!(
            listed[0].attachments,
            vec![json!({"kind": "image_url", "url": "[REDACTED_SECRET]"})]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_queued_message_keeps_its_attachments_opaquely() {
        let (storage, session_id, thread_id) = session_and_thread().await;
        let image = serde_json::json!({"kind": "image_url", "url": "https://example.test/x.png"});
        storage
            .enqueue_turn_input(NewQueuedTurnInput {
                attachments: vec![image.clone()],
                ..queued(session_id, thread_id, "see this")
            })
            .await
            .unwrap();
        let listed = storage.list_queued_turn_inputs(session_id).await.unwrap();
        assert_eq!(listed[0].attachments, vec![image]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn drained_input_waits_for_its_turn_to_admit_it() {
        use crate::model::{MessageHistory, QueuedInputAdmission};
        use crate::store::{MessageStore, TurnStore};

        let (storage, session, thread) = session_and_thread().await;
        let image = serde_json::json!({ "kind": "image_url", "url": "https://example.test/a.png" });
        let drain = |contents: &'static [&'static str]| {
            let storage = &storage;
            let image = image.clone();
            async move {
                for content in contents {
                    storage
                        .enqueue_turn_input(NewQueuedTurnInput {
                            attachments: vec![image.clone()],
                            ..queued(session, thread, content)
                        })
                        .await
                        .unwrap();
                }
                let drained = storage
                    .drain_queued_turn_inputs(session, "gateway")
                    .await
                    .unwrap()
                    .unwrap();
                storage
                    .update_turn_state(drained.turn.id, TurnState::Completed)
                    .await
                    .unwrap();
                drained
            }
        };
        let rows_of = |turn_id: Uuid| {
            let storage = &storage;
            async move {
                storage
                    .list_messages_by_thread(thread)
                    .await
                    .unwrap()
                    .into_iter()
                    .filter(|message| message.turn_id == Some(turn_id))
                    .collect::<Vec<_>>()
            }
        };

        let admitted = drain(&["one", "two"]).await;
        assert!(
            admitted
                .messages
                .iter()
                .all(|message| message.history == MessageHistory::TranscriptOnly)
        );
        assert!(
            rows_of(admitted.turn.id)
                .await
                .iter()
                .all(|message| message.history == MessageHistory::TranscriptOnly),
            "nothing replays a drained input before its turn admits it"
        );
        let admission = QueuedInputAdmission::Admitted(vec![
            (admitted.messages[0].id, "one".into()),
            (admitted.messages[1].id, "[two]".into()),
        ]);
        storage
            .settle_queued_input(admitted.turn.id, admission.clone())
            .await
            .unwrap();
        let rows = rows_of(admitted.turn.id).await;
        assert_eq!(
            rows.iter()
                .map(|message| (message.content.as_str(), message.history))
                .collect::<Vec<_>>(),
            [
                ("one", MessageHistory::Replay),
                ("[two]", MessageHistory::Replay)
            ]
        );
        assert!(rows.iter().all(|message| message.attachments.len() == 1));

        let refused = drain(&["three"]).await;
        storage
            .settle_queued_input(refused.turn.id, QueuedInputAdmission::Refused)
            .await
            .unwrap();
        let rows = rows_of(refused.turn.id).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].history, MessageHistory::TranscriptOnly);
        assert_eq!(
            rows[0].attachments.len(),
            1,
            "a refused input keeps its picture"
        );

        let vetoed = drain(&["four"]).await;
        storage
            .settle_queued_input(vetoed.turn.id, QueuedInputAdmission::Discarded)
            .await
            .unwrap();
        assert!(rows_of(vetoed.turn.id).await.is_empty());

        // A settled row is not settled again: admitted input stays admitted.
        storage
            .settle_queued_input(admitted.turn.id, QueuedInputAdmission::Discarded)
            .await
            .unwrap();
        assert_eq!(rows_of(admitted.turn.id).await.len(), 2);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_refused_queued_message_leaves_its_neighbours_with_their_turn() {
        use crate::model::{MessageHistory, QueuedMessageRefusal};
        use crate::store::{AuditStore, MessageStore, SessionStore, TurnStore};

        let (storage, session, thread) = session_and_thread().await;
        let image = serde_json::json!({ "kind": "image_url", "url": "ftp://example.test/a.png" });
        for content in ["one", "two", "three"] {
            storage
                .enqueue_turn_input(NewQueuedTurnInput {
                    attachments: vec![image.clone()],
                    ..queued(session, thread, content)
                })
                .await
                .unwrap();
        }
        let drained = storage
            .drain_queued_turn_inputs(session, "gateway")
            .await
            .unwrap()
            .unwrap();
        let [one, two, three] = &drained.messages[..] else {
            panic!("three rows were drained");
        };

        let kept = storage
            .refuse_queued_message(two.id, QueuedMessageRefusal::Kept, "refused")
            .await
            .unwrap()
            .expect("a queued row awaiting admission is refused");
        let vetoed = storage
            .refuse_queued_message(three.id, QueuedMessageRefusal::Discarded, "vetoed")
            .await
            .unwrap()
            .expect("a queued row awaiting admission is refused");
        let audit = storage.list_audit_events_by_session(session).await.unwrap();
        for (turn_id, reason) in [(kept, "refused"), (vetoed, "vetoed")] {
            let turn = storage.get_turn(turn_id).await.unwrap().unwrap();
            assert_eq!(turn.state, TurnState::Failed);
            assert_eq!(turn.failure_message.as_deref(), Some(reason));
            assert!(
                audit.iter().any(|event| {
                    event.entity_kind == "turn"
                        && event.entity_id == turn_id.to_string()
                        && event.metadata["to_state"] == "failed"
                        && event.metadata["reason"] == reason
                }),
                "{audit:?}"
            );
        }

        let rows = storage.list_messages_by_thread(thread).await.unwrap();
        let of = |turn_id: Uuid| {
            rows.iter()
                .filter(|message| message.turn_id == Some(turn_id))
                .map(|message| message.id)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            of(drained.turn.id),
            [one.id],
            "the neighbour keeps its turn"
        );
        assert_eq!(of(kept), [two.id]);
        let notice: Vec<_> = rows
            .iter()
            .filter(|message| message.turn_id == Some(vetoed))
            .collect();
        assert_eq!(notice.len(), 1, "the veto keeps exactly one notice");
        assert_eq!(notice[0].content, crate::model::INBOUND_VETO_NOTICE);
        assert!(
            rows.iter().all(|message| message.id != three.id),
            "the vetoed request is removed"
        );
        let two_row = rows.iter().find(|message| message.id == two.id).unwrap();
        assert_eq!(two_row.history, MessageHistory::TranscriptOnly);
        assert_eq!(
            two_row.attachments.len(),
            1,
            "a refused message keeps its picture"
        );
        let one_row = rows.iter().find(|message| message.id == one.id).unwrap();
        assert_eq!(
            one_row.attachments.len(),
            1,
            "the neighbour keeps its attachments"
        );

        storage
            .settle_queued_input(
                drained.turn.id,
                crate::QueuedInputAdmission::Admitted(vec![(one.id, one.content.clone())]),
            )
            .await
            .unwrap();
        assert_eq!(
            storage
                .admitted_queued_sources(drained.turn.id)
                .await
                .unwrap(),
            Some(vec![crate::turn_input_account::QueuedInputSource::from(
                &drained.inputs[0]
            )])
        );

        let draining = storage.get_turn(drained.turn.id).await.unwrap().unwrap();
        assert_eq!(draining.state, TurnState::Pending);
        assert_eq!(draining.user_input.as_deref(), Some("one"));
        for (turn_id, input) in [(kept, "two"), (vetoed, "three")] {
            let refused = storage.get_turn(turn_id).await.unwrap().unwrap();
            assert_eq!(refused.state, TurnState::Failed);
            assert_eq!(refused.thread_id, thread);
            assert_eq!(refused.user_input.as_deref(), Some(input));
            assert!(refused.completed_at.is_some());
        }

        assert_eq!(
            storage
                .refuse_queued_message(two.id, QueuedMessageRefusal::Kept, "refused")
                .await
                .unwrap(),
            None,
            "a row already refused is not refused again"
        );

        // The turn the rest runs stays the session's latest; the refusals
        // do not stand in for how its reply ended.
        storage
            .update_turn_state(drained.turn.id, TurnState::Completed)
            .await
            .unwrap();
        let activity = storage
            .get_session_activity(session)
            .await
            .unwrap()
            .unwrap();
        let latest = activity.latest_turn.expect("the session has a latest turn");
        assert_eq!(
            (latest.id, latest.state),
            (drained.turn.id, TurnState::Completed)
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn no_turn_of_its_own_is_registered_while_messages_wait() {
        use crate::model::NewTurn;
        use crate::store::TurnStore;

        let (storage, session_id, thread_id) = session_and_thread().await;
        let sibling = ThreadStore::create(
            &storage,
            NewThread {
                session_id,
                agent_id: "gateway".into(),
            },
        )
        .await
        .unwrap();
        storage
            .enqueue_turn_input(queued(session_id, thread_id, "asked first"))
            .await
            .unwrap();
        let direct = |thread_id| NewTurn {
            thread_id,
            agent_id: "gateway".into(),
            state: TurnState::Pending,
            user_input: Some("asked second".into()),
            parent_turn_id: None,
        };
        for thread in [thread_id, sibling.id] {
            assert!(matches!(
                storage.create_turn(direct(thread)).await,
                Err(StorageError::ConstraintViolation(_))
            ));
        }

        let drained = storage
            .drain_queued_turn_inputs(session_id, "gateway")
            .await
            .unwrap()
            .expect("the waiting message drains first");
        assert_eq!(drained.turn.user_input.as_deref(), Some("asked first"));
        storage
            .update_turn_state(drained.turn.id, TurnState::Completed)
            .await
            .unwrap();
        storage.create_turn(direct(sibling.id)).await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_queued_api_request_deleted_with_its_conversation_says_so() {
        let (storage, session_id, thread_id) = session_and_thread().await;
        let api = storage
            .enqueue_turn_input(NewQueuedTurnInput {
                own_turn: true,
                attended: false,
                ..queued(session_id, thread_id, "from the API")
            })
            .await
            .unwrap();
        let person = storage
            .enqueue_turn_input(queued(session_id, thread_id, "from the browser"))
            .await
            .unwrap();
        assert_eq!(
            storage.queued_api_request(api.id).await.unwrap(),
            Some(QueuedApiRequest::Waiting)
        );

        assert!(storage.delete_session(session_id).await.unwrap());

        assert_eq!(
            storage.queued_api_request(api.id).await.unwrap(),
            Some(QueuedApiRequest::Discarded {
                reason: "The conversation was deleted before this request ran.".into()
            })
        );
        assert_eq!(storage.queued_api_request(person.id).await.unwrap(), None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_queued_api_request_deleted_with_its_topic_says_so() {
        let (storage, session_id, thread_id) = session_and_thread().await;
        let topic_id = storage
            .get_session(session_id)
            .await
            .unwrap()
            .unwrap()
            .topic_id;
        let api = storage
            .enqueue_turn_input(NewQueuedTurnInput {
                own_turn: true,
                attended: false,
                ..queued(session_id, thread_id, "from the API")
            })
            .await
            .unwrap();

        TopicStore::delete(&storage, topic_id).await.unwrap();

        assert!(matches!(
            storage.queued_api_request(api.id).await.unwrap(),
            Some(QueuedApiRequest::Discarded { .. })
        ));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_stopped_turn_returns_its_message_to_the_same_snapshot() {
        let (storage, session, thread) = session_and_thread().await;
        let client_id = Some(Uuid::new_v4());
        storage
            .enqueue_turn_input(NewQueuedTurnInput {
                client_id,
                ..queued(session, thread, "saved for later")
            })
            .await
            .unwrap();
        let drained = storage
            .drain_queued_turn_inputs(session, "gateway")
            .await
            .unwrap()
            .unwrap();
        let crate::model::ThreadSnapshot {
            messages,
            queued: waiting,
            ..
        } = storage.thread_snapshot(session, thread).await.unwrap();
        assert!(waiting.is_empty());
        assert_eq!(messages[0].client_id, client_id);
        storage
            .restore_unadmitted_queue(drained.turn.id)
            .await
            .unwrap()
            .unwrap();
        let crate::model::ThreadSnapshot {
            messages,
            queued: waiting,
            ..
        } = storage.thread_snapshot(session, thread).await.unwrap();
        assert!(messages.is_empty());
        assert_eq!(waiting[0].client_id, client_id);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn input_a_turn_never_reached_is_accounted_unadmitted_and_kept() {
        use crate::model::QueuedInputAdmission;
        use crate::store::MessageStore;
        use crate::turn_input_account::InputOutcome;

        let (storage, session_id, thread_id) = session_and_thread().await;
        storage
            .enqueue_turn_input(queued(session_id, thread_id, "cut off"))
            .await
            .unwrap();
        let drained = storage
            .drain_queued_turn_inputs(session_id, "gateway")
            .await
            .unwrap()
            .unwrap();

        storage
            .settle_queued_input(drained.turn.id, QueuedInputAdmission::Unreached)
            .await
            .unwrap();

        let accounts = storage.turn_input_accounts(drained.turn.id).await.unwrap();
        assert_eq!(accounts.len(), 1);
        assert_eq!(accounts[0].outcome, InputOutcome::Refused);
        let messages = storage.list_messages_by_thread(thread_id).await.unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].id, drained.messages[0].id);
        assert_eq!(messages[0].content, "cut off");
        assert_eq!(
            messages[0].history,
            crate::model::MessageHistory::TranscriptOnly
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn scheduled_runs_do_not_share_a_turn_with_each_other_or_with_a_chat_message() {
        use crate::model::{
            NewSchedule, NewScheduleRun, ScheduleCreator, ScheduleKind, ScheduleRunTrigger,
            ScheduleStatus, SessionPolicy,
        };
        use crate::store::{ScheduleStore, TurnStore};

        let (storage, session_id, thread_id) = session_and_thread().await;
        let mut run_ids = Vec::new();
        for i in 0..4 {
            let schedule = storage
                .create_schedule(NewSchedule {
                    id: Uuid::new_v4(),
                    message: format!("scheduled brief {i}"),
                    status: ScheduleStatus::Active,
                    kind: ScheduleKind::Interval,
                    expression: "every 5 seconds".into(),
                    session_policy: SessionPolicy::Continuation { session_id },
                    creator: ScheduleCreator::User,
                    delivery_routing: serde_json::json!({}),
                    gate: None,
                    script: None,
                    next_run_at: None,
                    last_run_at: None,
                    limits_handed_on: None,
                })
                .await
                .unwrap();
            let run = storage
                .create_schedule_run(NewScheduleRun::pending(
                    schedule.id,
                    ScheduleRunTrigger::Tick,
                    None,
                ))
                .await
                .unwrap();
            run_ids.push(run.id);
        }
        let [run_a, run_b, run_c, run_d] = [run_ids[0], run_ids[1], run_ids[2], run_ids[3]];

        // A person's web message followed by two queued schedule runs:
        // pairwise compatibility admits [user, run_a], leaving run_b for its own turn.
        storage
            .enqueue_turn_input(queued(session_id, thread_id, "person on web"))
            .await
            .unwrap();
        storage
            .enqueue_turn_input(NewQueuedTurnInput {
                attended: false,
                origin: MessageOrigin::Schedule,
                schedule_run_id: Some(run_a),
                ..queued(session_id, thread_id, "schedule A")
            })
            .await
            .unwrap();
        storage
            .enqueue_turn_input(NewQueuedTurnInput {
                attended: false,
                origin: MessageOrigin::Schedule,
                schedule_run_id: Some(run_b),
                ..queued(session_id, thread_id, "schedule B")
            })
            .await
            .unwrap();

        let first = storage
            .drain_queued_turn_inputs(session_id, "gateway")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            first
                .messages
                .iter()
                .map(|m| m.content.as_str())
                .collect::<Vec<_>>(),
            ["person on web", "schedule A"]
        );
        storage
            .update_turn_state(first.turn.id, TurnState::Completed)
            .await
            .unwrap();
        let second = storage
            .drain_queued_turn_inputs(session_id, "gateway")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            second
                .messages
                .iter()
                .map(|m| m.content.as_str())
                .collect::<Vec<_>>(),
            ["schedule B"]
        );
        storage
            .update_turn_state(second.turn.id, TurnState::Completed)
            .await
            .unwrap();

        // A scheduled run also never shares a turn with an external channel message
        // in either order.
        let chat_target = serde_json::json!({
            "type": "webhook",
            "url": "https://example.invalid/hook",
        });
        storage
            .enqueue_turn_input(NewQueuedTurnInput {
                attended: false,
                delivery_targets: vec![chat_target.clone()],
                ..queued(session_id, thread_id, "chat first")
            })
            .await
            .unwrap();
        storage
            .enqueue_turn_input(NewQueuedTurnInput {
                attended: false,
                origin: MessageOrigin::Schedule,
                schedule_run_id: Some(run_c),
                ..queued(session_id, thread_id, "schedule C")
            })
            .await
            .unwrap();
        storage
            .enqueue_turn_input(NewQueuedTurnInput {
                attended: false,
                origin: MessageOrigin::Schedule,
                schedule_run_id: Some(run_d),
                ..queued(session_id, thread_id, "schedule D")
            })
            .await
            .unwrap();
        storage
            .enqueue_turn_input(NewQueuedTurnInput {
                attended: false,
                delivery_targets: vec![chat_target],
                ..queued(session_id, thread_id, "chat last")
            })
            .await
            .unwrap();

        for expected in ["chat first", "schedule C", "schedule D", "chat last"] {
            let drained = storage
                .drain_queued_turn_inputs(session_id, "gateway")
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                drained
                    .messages
                    .iter()
                    .map(|m| m.content.as_str())
                    .collect::<Vec<_>>(),
                [expected]
            );
            storage
                .update_turn_state(drained.turn.id, TurnState::Completed)
                .await
                .unwrap();
        }
        assert!(
            storage
                .drain_queued_turn_inputs(session_id, "gateway")
                .await
                .unwrap()
                .is_none()
        );
    }
}
