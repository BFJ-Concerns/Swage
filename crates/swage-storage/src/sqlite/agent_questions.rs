use async_trait::async_trait;
use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use swage_core::StorageError;
use uuid::Uuid;

use super::{SqliteStorage, turn::LIVE_TURN_STATES, turn_queue::TURN_STOP_REQUESTED};
use crate::agent_questions::{
    AgentQuestionStore, AskingTurn, Change, Changed, ChangedIn, Record, Refused, RemovedCopy,
    Scope, TakingCall, ending,
};
use crate::{INSTALLED_PROGRAM_TURN_EVENT, QueuedTurnOptions};

fn invalid(error: impl std::fmt::Display) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        0,
        rusqlite::types::Type::Text,
        Box::new(std::io::Error::other(error.to_string())),
    )
}

fn save(conn: &Connection, row: &Record) -> rusqlite::Result<()> {
    let json = serde_json::to_string(row)
        .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
    conn.execute(
        "INSERT INTO agent_questions (id, turn_id, record) VALUES (?1, ?2, ?3)
        ON CONFLICT(id) DO UPDATE SET record = excluded.record, turn_id = excluded.turn_id",
        params![row.view.id.to_string(), row.view.turn_id.to_string(), json],
    )?;
    Ok(())
}

fn became(conn: &Connection, call: Uuid) -> rusqlite::Result<TakingCall> {
    let status: Option<Option<String>> = conn
        .prepare_cached("SELECT status FROM tool_calls WHERE id = ?1")?
        .query_row([call.to_string()], |row| row.get(0))
        .optional()?;
    Ok(match status.flatten().as_deref() {
        None => TakingCall::Running,
        Some("success") => TakingCall::Returned,
        Some(_) => TakingCall::Lost,
    })
}

/// The columns of `turns t` that say how it ended, as [`read_ending`] takes
/// them. A Stop from before the turn there is now is not one of it.
fn ending_columns() -> String {
    format!(
        "t.state, t.failure_message,
         EXISTS (SELECT 1 FROM audit_events e WHERE e.entity_kind = 'turn' AND e.entity_id = t.id
                 AND e.event_kind = '{TURN_STOP_REQUESTED}' AND e.created_at >= t.created_at)"
    )
}

fn read_ending(row: &rusqlite::Row<'_>, from: usize) -> rusqlite::Result<crate::TurnState> {
    let state = row.get::<_, String>(from)?.parse().map_err(invalid)?;
    let reason: Option<String> = row.get(from + 1)?;
    Ok(ending(state, reason.as_deref(), row.get(from + 2)?))
}

fn read(conn: &Connection, scope: Scope, now: DateTime<Utc>) -> rusqlite::Result<Vec<Record>> {
    let (condition, id) = match &scope {
        Scope::Chat(chat) => (
            "EXISTS (SELECT 1 FROM json_each(q.record, '$.chats') c
                     WHERE json_extract(c.value, '$.chat') = ?1)",
            Some(serde_json::to_string(chat).map_err(invalid)?),
        ),
        Scope::Open => ("q.open", None),
        Scope::Session(id) => (
            "t.thread_id IN (SELECT id FROM threads WHERE session_id = ?1)",
            Some(id.to_string()),
        ),
        Scope::Thread(id) => ("t.thread_id = ?1", Some(id.to_string())),
        Scope::Turn(id) => ("q.turn_id = ?1", Some(id.to_string())),
        Scope::One(id) => ("q.id = ?1", Some(id.to_string())),
        Scope::PendingDelivery => ("q.due", None),
    };
    let mut statement = conn.prepare_cached(&format!(
        "SELECT q.record, {} FROM agent_questions q JOIN turns t ON q.turn_id = t.id
         WHERE {condition} ORDER BY q.rowid",
        ending_columns()
    ))?;
    let mut rows = statement
        .query_map(rusqlite::params_from_iter(id), |row| {
            let mut record: Record =
                serde_json::from_str(&row.get::<_, String>(0)?).map_err(invalid)?;
            let state = read_ending(row, 1)?;
            let settled =
                record.account_for_taken(state.is_terminal(), |call| became(conn, call))?;
            Ok((record.refresh(&state, now) || settled, record))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (changed, row) in &rows {
        if *changed {
            save(conn, row)?;
        }
    }
    rows.retain(|(_, row)| match scope {
        Scope::Open => row.open(),
        Scope::PendingDelivery => !row.arrivals.is_empty(),
        _ => true,
    });
    Ok(rows.into_iter().map(|(_, row)| row).collect())
}

/// Keep that the reply of a running turn is owed to a chat.
fn owe_reply(conn: &Connection, turn: Uuid) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE turns SET reply_pending = 'all' WHERE id = ?1 AND reply_pending IS NULL",
        [turn.to_string()],
    )?;
    Ok(())
}

/// Whether a message the person wrote instead of answering is still waiting
/// for the agent of `thread`, at work on `turn`, to read it. One sent to
/// another turn is not ([`QueuedTurnOptions::lets_go_of`]).
///
/// A message stays in the queue until the record shows that it was read, which
/// can come after the agent's next call. One that was in a request of the
/// turn's own was read by whatever asks now, as the reply to that request. An
/// installed program is handed messages apart from the requests it makes, so
/// there only the record tells.
fn unread_message(conn: &Connection, thread: Uuid, turn: Uuid) -> rusqlite::Result<bool> {
    conn.prepare_cached(&format!(
        "SELECT 1 FROM turn_queue q
         WHERE thread_id = ?1 AND json_extract(turn_options, '$.lets_go')
           AND COALESCE(json_extract(turn_options, '$.steer_turn_id'), ?2) = ?2
           AND (NOT EXISTS (SELECT 1 FROM steering_offers o
                            WHERE o.queued_id = q.id AND o.turn_id = ?2)
                OR EXISTS (SELECT 1 FROM audit_events e
                           WHERE e.entity_kind = 'turn' AND e.entity_id = ?2
                             AND e.event_kind = '{INSTALLED_PROGRAM_TURN_EVENT}'))"
    ))?
    .exists([thread.to_string(), turn.to_string()])
}

/// Let the calls that stay for an answer in `thread` go on, as a message to
/// its agent is saved with `options`, where they say so. What an ended turn
/// left waiting goes on waiting.
pub(super) fn let_go(
    conn: &Connection,
    thread: Uuid,
    options: &QueuedTurnOptions,
) -> rusqlite::Result<()> {
    if !options.lets_go {
        return Ok(());
    }
    let running: Option<String> = conn
        .query_row(
            &format!("SELECT id FROM turns WHERE thread_id = ?1 AND state IN {LIVE_TURN_STATES}"),
            [thread.to_string()],
            |row| row.get(0),
        )
        .optional()?;
    let Some(turn) = running else {
        return Ok(());
    };
    let turn = turn.parse().map_err(invalid)?;
    if !options.lets_go_of(turn) {
        return Ok(());
    }
    for mut row in read(conn, Scope::Turn(turn), Utc::now())? {
        if row.open() && row.holds_call() {
            row.let_go();
            save(conn, &row)?;
        }
    }
    Ok(())
}

/// The running `turn` has read the queued input `message`. Where it was a
/// chat's answer, the turn's reply is that chat's as well.
pub(super) fn heard(conn: &Connection, turn: Uuid, message: &str) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE agent_questions SET record = json_set(record, '$.heard_in', ?1)
         WHERE turn_id = ?1 AND json_extract(record, '$.answered_as') = ?2",
        params![turn.to_string(), message],
    )?;
    Ok(())
}

#[async_trait]
impl AgentQuestionStore for SqliteStorage {
    async fn agent_questions(&self, scope: Scope) -> Result<Vec<Record>, StorageError> {
        self.with_conn(|conn| {
            let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
            let rows = read(&tx, scope, Utc::now())?;
            tx.commit()?;
            Ok(rows)
        })
        .await
    }

    async fn change_agent_questions(&self, mut change: Change) -> Result<Changed, StorageError> {
        self.with_conn(|conn| {
            let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
            let (turn, id) = match change.made_in() {
                ChangedIn::Turn(id) => ("?1", id),
                ChangedIn::TurnOf(id) => {
                    ("(SELECT turn_id FROM agent_questions WHERE id = ?1)", id)
                }
            };
            let owner = tx.query_row(
                &format!(
                    "SELECT h.session_id, h.id, t.id, t.agent_id,
                            (SELECT COALESCE(MAX(json_extract(q.record, '$.number')), 0) + 1
                             FROM agent_questions q JOIN turns asked ON asked.id = q.turn_id
                             JOIN threads beside ON beside.id = asked.thread_id
                             WHERE beside.session_id = h.session_id),
                            {}
                     FROM turns t JOIN threads h ON t.thread_id = h.id WHERE t.id = {turn}",
                    ending_columns()
                ),
                [id.to_string()],
                |row| {
                    Ok(AskingTurn {
                        session_id: row.get::<_, String>(0)?.parse().map_err(invalid)?,
                        thread_id: row.get::<_, String>(1)?.parse().map_err(invalid)?,
                        turn_id: row.get::<_, String>(2)?.parse().map_err(invalid)?,
                        agent_id: row.get(3)?,
                        next_number: row.get(4)?,
                        state: read_ending(row, 5)?,
                    })
                },
            );
            let Some(owner) = owner.optional()? else {
                return Ok(Err(Refused::Closed));
            };
            let now = Utc::now();
            let rows = read(&tx, Scope::Thread(owner.thread_id), now)?;
            change.mask(|s| self.mask(s));
            let source = match &change {
                Change::Respond { source, .. } => source.clone(),
                _ => None,
            };
            let holds = matches!(change, Change::Edit { hold: true, .. });
            let mut result = owner.apply(&rows, change, now);
            if let Ok(changed) = &mut result {
                if let Some(source) = source {
                    super::channel_queue::consume_answer(&tx, &source.chat, source.inbox_id)?;
                    // The turn's own reply answers the chat where the turn
                    // takes the answer up itself.
                    if !owner.state.is_terminal() {
                        owe_reply(&tx, owner.turn_id)?;
                    }
                }
                if holds && unread_message(&tx, owner.thread_id, owner.turn_id)? {
                    for row in changed.iter_mut().filter(|row| row.holds_call()) {
                        row.let_go();
                    }
                }
                for row in changed {
                    save(&tx, row)?;
                }
            }
            // A refused write still observes an expiry or a closed turn.
            tx.commit()?;
            Ok(result)
        })
        .await
    }

    async fn removed_question_copies(
        &self,
        chat: &crate::PendingChannelOrigin,
    ) -> Result<Vec<RemovedCopy>, StorageError> {
        self.with_conn(|conn| {
            let chat = serde_json::to_string(chat).map_err(invalid)?;
            conn.prepare_cached(
                "SELECT copy, closed_at FROM removed_question_copies WHERE chat = ?1 ORDER BY rowid",
            )?
            .query_map([chat], |row| {
                Ok(RemovedCopy {
                    copy: serde_json::from_str(&row.get::<_, String>(0)?).map_err(invalid)?,
                    closed_at: row.get::<_, String>(1)?.parse().map_err(invalid)?,
                })
            })?
            .collect()
        })
        .await
    }
}

#[cfg(test)]
mod tests;
