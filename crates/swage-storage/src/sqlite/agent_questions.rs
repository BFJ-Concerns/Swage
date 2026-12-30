use async_trait::async_trait;
use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use swage_core::StorageError;
use uuid::Uuid;

use super::SqliteStorage;
use crate::agent_questions::{
    AgentQuestionStore, AskingTurn, Change, Changed, Record, Refused, Scope,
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
        ON CONFLICT(id) DO UPDATE SET record = excluded.record",
        params![row.view.id.to_string(), row.view.turn_id.to_string(), json],
    )?;
    Ok(())
}

fn read(conn: &Connection, scope: Scope, now: DateTime<Utc>) -> rusqlite::Result<Vec<Record>> {
    let (condition, id) = match scope {
        Scope::Open => ("q.open", None),
        Scope::Thread(id) => ("t.thread_id = ?1", Some(id)),
        Scope::Turn(id) => ("q.turn_id = ?1", Some(id)),
        Scope::One(id) => ("q.id = ?1", Some(id)),
        Scope::PendingDelivery => ("q.due", None),
    };
    let mut statement = conn.prepare_cached(&format!(
        "SELECT q.record, t.state FROM agent_questions q JOIN turns t ON q.turn_id = t.id
         WHERE {condition} ORDER BY q.rowid"
    ))?;
    let mut rows = statement
        .query_map(
            rusqlite::params_from_iter(id.map(|v| v.to_string())),
            |row| {
                let mut record: Record =
                    serde_json::from_str(&row.get::<_, String>(0)?).map_err(invalid)?;
                let changed =
                    record.refresh(&row.get::<_, String>(1)?.parse().map_err(invalid)?, now);
                Ok((changed, record))
            },
        )?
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

    async fn change_agent_questions(
        &self,
        turn: Uuid,
        mut change: Change,
    ) -> Result<Changed, StorageError> {
        self.with_conn(|conn| {
            let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
            let Some(owner) = tx.query_row(
                "SELECT h.session_id, h.id, t.agent_id, t.state FROM turns t JOIN threads h ON t.thread_id=h.id WHERE t.id=?1",
                [turn.to_string()], |row| Ok(AskingTurn {
                    session_id: row.get::<_, String>(0)?.parse().map_err(invalid)?,
                    thread_id: row.get::<_, String>(1)?.parse().map_err(invalid)?,
                    turn_id: turn, agent_id: row.get(2)?, state: row.get::<_, String>(3)?.parse().map_err(invalid)?,
                })).optional()? else { return Ok(Err(Refused::Closed)); };
            let now = Utc::now();
            let rows = read(&tx, Scope::Turn(turn), now)?;
            change.mask(|s| self.mask(s));
            let result = owner.apply(&rows, change, now);
            if let Ok(changed) = &result {
                for row in changed { save(&tx, row)?; }
            }
            // A refused write still observes an expiry or a closed turn.
            tx.commit()?;
            Ok(result)
        }).await
    }
}

#[cfg(test)]
mod tests;
