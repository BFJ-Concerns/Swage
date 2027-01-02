//! Summaries live with the conversation, independently of the report for
//! any one request. The coverage and its summary are written together.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use rusqlite::{Connection, Transaction, params};
use uuid::Uuid;

use super::parse_dt;
use crate::branch_copy::WrittenStretch;
use crate::model::ConversationStretch;

pub(super) fn read(conn: &Connection, thread_id: Uuid) -> rusqlite::Result<Vec<WrittenStretch>> {
    let mut stmt = conn.prepare(
        "SELECT sequence, turn_id, round, swage_mask(summary), swage_mask(account),
                swage_mask(reason), written_at, account_written_at,
                (SELECT json_group_array(record_id ORDER BY position)
                 FROM conversation_stretch_records r
                 WHERE r.thread_id = s.thread_id AND r.sequence = s.sequence),
                follows_id, verbatim
         FROM conversation_stretches s WHERE thread_id = ?1 ORDER BY sequence",
    )?;
    stmt.query_map([thread_id.to_string()], |row| {
        let turn_id = row.get_ref(1)?.as_str()?.parse().map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                1,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?;
        let covered = serde_json::from_str(row.get_ref(8)?.as_str()?).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                8,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?;
        let follows = row
            .get_ref(9)?
            .as_str_or_null()?
            .map(str::parse)
            .transpose()
            .map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    9,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })?;
        Ok(WrittenStretch {
            stretch: ConversationStretch {
                thread_id,
                sequence: row.get::<_, u32>(0)? as usize,
                turn_id,
                round: row.get::<_, u32>(2)? as usize,
                covered,
                follows,
                summary: row.get(3)?,
                verbatim: row.get(10)?,
                account: row.get(4)?,
                reason: row.get(5)?,
            },
            written_at: parse_dt(row.get_ref(6)?.as_str()?)?,
            account_written_at: row
                .get::<_, Option<String>>(7)?
                .as_deref()
                .map(parse_dt)
                .transpose()?,
        })
    })?
    .collect()
}

/// A false result must roll back the transaction, including any records
/// which did belong to this thread.
pub(super) fn append(tx: &Transaction<'_>, entry: &WrittenStretch) -> rusqlite::Result<bool> {
    let s = &entry.stretch;
    let thread = s.thread_id.to_string();
    if s.covered.is_empty()
        || s.summary.trim().is_empty()
        || s.account
            .as_ref()
            .is_some_and(|text| text.trim().is_empty())
    {
        return Ok(false);
    }
    let inserted = tx.execute(
        "INSERT INTO conversation_stretches
             (thread_id, sequence, turn_id, round, summary, reason, written_at, account, account_written_at,
              follows_id, verbatim)
         SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11
         WHERE EXISTS (SELECT 1 FROM turns WHERE thread_id = ?1 AND id = ?3)
           AND ?2 = (SELECT coalesce(max(sequence), 0) + 1
                     FROM conversation_stretches WHERE thread_id = ?1)",
        params![thread, s.sequence as i64, s.turn_id.to_string(), s.round as i64, s.summary, s.reason,
            entry.written_at.to_rfc3339(), s.account, entry.account_written_at.map(|at| at.to_rfc3339()),
            s.follows.map(|id| id.to_string()), s.verbatim],
    )?;
    if inserted == 0 {
        return Ok(false);
    }
    let covered = serde_json::to_string(&s.covered).expect("UUIDs serialise");
    // The history reader chooses the first call of each replayed round.
    // A steering receipt can split a provider round into several of them.
    let count = tx.execute(
        "INSERT INTO conversation_stretch_records (thread_id, sequence, position, record_id)
         SELECT ?1, ?2, item.key, item.value FROM json_each(?3) item
         WHERE EXISTS (SELECT 1 FROM messages WHERE id = item.value AND thread_id = ?1)
            OR EXISTS (SELECT 1 FROM tool_calls c JOIN turns t ON t.id = c.turn_id
                       WHERE c.id = item.value AND t.thread_id = ?1 AND c.parent_call_id IS NULL)",
        params![thread, s.sequence as i64, covered],
    )?;
    Ok(count == s.covered.len())
}

pub(in crate::sqlite) fn copy_to_branch(
    tx: &Transaction<'_>,
    parent: Uuid,
    child: Uuid,
    through: DateTime<Utc>,
    turns: &HashMap<Uuid, Uuid>,
    records: &HashMap<Uuid, Uuid>,
) -> rusqlite::Result<()> {
    for entry in read(tx, parent)? {
        let Some(copy) = entry.into_branch(child, through, turns, records) else {
            break;
        };
        if !append(tx, &copy)? {
            return Err(rusqlite::Error::QueryReturnedNoRows);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
