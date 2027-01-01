use async_trait::async_trait;
use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use swage_core::StorageError;
use uuid::Uuid;

use super::SqliteStorage;
use crate::agent_questions::{
    AgentQuestionStore, AskingTurn, Change, Changed, ChangedIn, Record, Refused, RemovedCopy, Scope,
};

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

/// Whether the result of a call has been recorded as the call returned it.
fn recorded(conn: &Connection, call: Uuid) -> rusqlite::Result<bool> {
    conn.prepare_cached("SELECT 1 FROM tool_calls WHERE id = ?1 AND status = 'success'")?
        .exists([call.to_string()])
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
        "SELECT q.record, t.state FROM agent_questions q JOIN turns t ON q.turn_id = t.id
         WHERE {condition} ORDER BY q.rowid"
    ))?;
    let mut rows = statement
        .query_map(rusqlite::params_from_iter(id), |row| {
            let mut record: Record =
                serde_json::from_str(&row.get::<_, String>(0)?).map_err(invalid)?;
            let state: crate::TurnState = row.get::<_, String>(1)?.parse().map_err(invalid)?;
            let mut changed = record.refresh(&state, now);
            if matches!(scope, Scope::PendingDelivery) && state.is_terminal() {
                changed |= record.account_for_taken(|call| recorded(conn, call))?;
            }
            Ok((changed, record))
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
                    "SELECT h.session_id, h.id, t.id, t.agent_id, t.state,
                            (SELECT COALESCE(MAX(json_extract(q.record, '$.number')), 0) + 1
                             FROM agent_questions q JOIN turns asked ON asked.id = q.turn_id
                             JOIN threads beside ON beside.id = asked.thread_id
                             WHERE beside.session_id = h.session_id)
                     FROM turns t JOIN threads h ON t.thread_id = h.id WHERE t.id = {turn}"
                ),
                [id.to_string()],
                |row| {
                    Ok(AskingTurn {
                        session_id: row.get::<_, String>(0)?.parse().map_err(invalid)?,
                        thread_id: row.get::<_, String>(1)?.parse().map_err(invalid)?,
                        turn_id: row.get::<_, String>(2)?.parse().map_err(invalid)?,
                        agent_id: row.get(3)?,
                        state: row.get::<_, String>(4)?.parse().map_err(invalid)?,
                        next_number: row.get(5)?,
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
            let result = owner.apply(&rows, change, now);
            if let Ok(changed) = &result {
                if let Some(source) = source {
                    super::channel_queue::consume_answer(&tx, &source.chat, source.inbox_id)?;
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
