//! The entries a turn's report has gained since it was assembled, each in a
//! row of its own (`crate::report_update`).

use chrono::Utc;
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::super::record_content::{self, Record};
use super::{Requests, json_error, redaction};
use crate::report_update::{PROVIDER_VISIBLE, ReportEntry, ReportList, ReportUpdate};

/// An update masked and serialised, ready to write.
#[derive(Default)]
pub(super) struct Prepared {
    update: ReportUpdate,
    base: Option<String>,
    /// The text of each of the update's entries, in their order.
    entries: Vec<String>,
}

impl Prepared {
    pub(super) fn new(mut update: ReportUpdate, secrets: &[String]) -> Self {
        let base = update.base.as_ref().map(|base| {
            let mut text = base.to_string();
            redaction::prepare_for_store(&mut text, secrets);
            text
        });
        let entries = update
            .entries
            .iter_mut()
            .map(|entry| {
                crate::mask_report_entry(entry.list, &mut entry.value, secrets);
                entry.value.to_string()
            })
            .collect();
        Self {
            update,
            base,
            entries,
        }
    }

    pub(super) fn masked_again(self, secrets: &[String]) -> Self {
        Self::new(self.update, secrets)
    }

    pub(super) fn write(self, tx: &Transaction<'_>, turn_id: Uuid) -> rusqlite::Result<()> {
        let id = turn_id.to_string();
        let now = Utc::now().to_rfc3339();
        match &self.base {
            Some(base) => write_base(tx, &id, base, &now)?,
            None => {
                let known = tx
                    .prepare_cached(
                        "UPDATE context_snapshots SET created_at = ?2 WHERE turn_id = ?1",
                    )?
                    .execute(params![id, now])?;
                if known == 0 {
                    return Err(rusqlite::Error::QueryReturnedNoRows);
                }
            }
        }
        for (list, length) in &self.update.shortened {
            tx.prepare_cached(
                "DELETE FROM context_report_entries
                 WHERE turn_id = ?1 AND list = ?2 AND position >= ?3",
            )?
            .execute(params![id, list.field(), *length as i64])?;
        }
        for (entry, text) in self.update.entries.iter().zip(&self.entries) {
            write_entry(tx, &id, entry, text)?;
        }
        // A turn that has compacted its history has done so for good.
        let compactions = self
            .update
            .base
            .iter()
            .flat_map(|base| ReportList::Compactions.entries(base))
            .chain(
                self.update
                    .entries
                    .iter()
                    .filter(|entry| entry.list == ReportList::Compactions)
                    .map(|entry| &entry.value),
            );
        if compactions.into_iter().any(shortened_history) {
            tx.execute(
                "UPDATE turns SET history_compacted = 1 WHERE id = ?1",
                [&id],
            )?;
        }

        let mut written = json!({});
        for entry in self.update.entries {
            if matches!(entry.list, ReportList::Attempts | ReportList::Requests) {
                entry.list.entries_mut(&mut written).push(entry.value);
            }
        }
        if written.as_object().is_some_and(Map::is_empty) {
            return Ok(());
        }
        let written = Requests::JustWritten(&written);
        crate::sqlite::workflow::record_deliveries(tx, turn_id, written)?;
        crate::sqlite::turn_queue::steering::record(tx, turn_id, written)
    }
}

/// Whether a compaction shortened the conversation the agent is given.
fn shortened_history(record: &Value) -> bool {
    matches!(
        record["element"].as_str(),
        Some("history" | "agent_history")
    ) && record["messages_removed"]
        .as_u64()
        .is_some_and(|removed| removed > 0)
}

/// Write the report without the entries that have rows of their own.
fn write_base(tx: &Connection, id: &str, text: &str, now: &str) -> rusqlite::Result<()> {
    let shared = text.len() >= record_content::MIN_BYTES;
    tx.execute(
        "INSERT INTO context_snapshots
             (turn_id, report_json, created_at, shared_bytes, unfinished)
         VALUES (?1, ?2, ?3, ?4, 1)
         ON CONFLICT (turn_id) DO UPDATE SET report_json = excluded.report_json,
             created_at = excluded.created_at, shared_bytes = excluded.shared_bytes",
        params![
            id,
            if shared { "" } else { text },
            now,
            shared.then_some(text.len() as i64)
        ],
    )?;
    if shared {
        Record::Snapshot(id).store(tx, text)?;
    } else {
        Record::Snapshot(id).remove(tx)?;
    }
    tx.execute(
        "UPDATE turns SET loaded_skills = json_extract(?2, '$.loaded_skills') WHERE id = ?1",
        params![id, text],
    )?;
    Ok(())
}

fn write_entry(
    tx: &Connection,
    turn_id: &str,
    entry: &ReportEntry,
    text: &str,
) -> rusqlite::Result<()> {
    let shared = text.len() >= record_content::MIN_BYTES;
    let id = tx
        .prepare_cached(
            "INSERT INTO context_report_entries
                 (turn_id, list, position, round, entry_json, shared_bytes)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT (turn_id, list, position) DO UPDATE SET round = excluded.round,
                 entry_json = excluded.entry_json, shared_bytes = excluded.shared_bytes
             RETURNING id",
        )?
        .query_row(
            params![
                turn_id,
                entry.list.field(),
                entry.position as i64,
                entry.value["round"].as_i64(),
                if shared { "" } else { text },
                shared.then_some(text.len() as i64)
            ],
            |row| row.get(0),
        )?;
    if shared {
        Record::ReportEntry(id).store(tx, text)
    } else {
        Record::ReportEntry(id).remove(tx)
    }
}

/// Note that the report of `turn_id` has had its last write. A turn that has
/// yet to end still has a write to come, its ending's, and a crash before it
/// would leave the report as it is now.
pub(super) fn finish(tx: &Connection, turn_id: Uuid) -> rusqlite::Result<()> {
    tx.execute(
        "UPDATE context_snapshots SET unfinished = 0
         WHERE turn_id = ?1 AND unfinished AND (
             SELECT state NOT IN ('pending', 'processing', 'awaiting_approval', 'delegating')
             FROM turns WHERE id = ?1)",
        [turn_id.to_string()],
    )?;
    Ok(())
}

/// Mask what is stored of the report of `turn_id`, and write what held one of
/// `secrets`. Each row is read by itself: together they can be far larger
/// than any one request.
pub(super) fn mask_stored(
    tx: &Connection,
    turn_id: Uuid,
    secrets: &[String],
) -> rusqlite::Result<()> {
    let id = turn_id.to_string();
    let base = tx
        .query_row(
            "SELECT report_json, shared_bytes, created_at FROM context_snapshots
             WHERE turn_id = ?1",
            [&id],
            |row| {
                let text = match row.get(1)? {
                    Some(size) => Record::Snapshot(&id).read(tx, size)?,
                    None => row.get(0)?,
                };
                Ok((text, row.get::<_, String>(2)?))
            },
        )
        .optional()?;
    let Some((base, written)) = base else {
        return Ok(());
    };
    let mut masked = base.clone();
    redaction::prepare_for_store(&mut masked, secrets);
    if masked != base {
        write_base(tx, &id, &masked, &written)?;
    }
    let rows: Vec<i64> = tx
        .prepare_cached("SELECT id FROM context_report_entries WHERE turn_id = ?1")?
        .query_map([&id], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    let mut read = tx.prepare_cached(
        "SELECT id, entry_json, shared_bytes, list, position FROM context_report_entries
         WHERE id = ?1",
    )?;
    for row in rows {
        let mut entry = read.query_row([row], |row| {
            Ok(ReportEntry {
                list: ReportList::from_field(row.get_ref(3)?.as_str()?)
                    .ok_or_else(record_content::incomplete)?,
                position: row.get::<_, i64>(4)? as usize,
                value: serde_json::from_str(&read_entry(tx, row)?).map_err(json_error)?,
            })
        })?;
        if crate::mask_report_entry(entry.list, &mut entry.value, secrets) {
            let text = entry.value.to_string();
            write_entry(tx, &id, &entry, &text)?;
        }
    }
    Ok(())
}

/// Text of the entry in a row of `id, entry_json, shared_bytes`.
fn read_entry(conn: &Connection, row: &rusqlite::Row<'_>) -> rusqlite::Result<String> {
    match row.get(2)? {
        Some(size) => Record::ReportEntry(row.get(0)?).read(conn, size),
        None => row.get(1),
    }
}

/// The report `assembled` with the entries written since in their places.
pub(super) fn put_in_place(
    conn: &Connection,
    turn_id: &str,
    assembled: String,
) -> rusqlite::Result<String> {
    let mut statement = conn.prepare_cached(
        "SELECT id, entry_json, shared_bytes, list, position FROM context_report_entries
         WHERE turn_id = ?1 ORDER BY list, position",
    )?;
    let mut rows = statement.query([turn_id])?;
    let mut lists: Vec<(ReportList, Vec<String>)> = Vec::new();
    let mut report = None;
    while let Some(row) = rows.next()? {
        let report = match &mut report {
            Some(report) => report,
            none => none.insert(serde_json::from_str::<Value>(&assembled).map_err(json_error)?),
        };
        let list = ReportList::from_field(row.get_ref(3)?.as_str()?)
            .ok_or_else(record_content::incomplete)?;
        let position = row.get::<_, i64>(4)? as usize;
        if lists.last().is_none_or(|(last, _)| *last != list) {
            // The report as assembled may hold the beginning of the list.
            let mut entries = std::mem::take(list.entries_mut(report));
            entries.truncate(position);
            lists.push((list, entries.iter().map(Value::to_string).collect()));
        }
        let (_, entries) = lists.last_mut().expect("the row's list is the last one");
        // An entry that is missing must not look like a shorter record.
        if entries.len() != position {
            return Err(record_content::incomplete());
        }
        entries.push(read_entry(conn, row)?);
    }
    let Some(Value::Object(mut report)) = report else {
        return Ok(assembled);
    };
    // The entries go in as the text they were stored as: parsing a long
    // turn's requests only to write them out again would double the read.
    let list_texts = |visible: bool| {
        lists
            .iter()
            .filter(move |(list, _)| list.is_provider_visible() == visible)
            .map(|(list, entries)| (list.field(), format!("[{}]", entries.join(","))))
            .collect::<Vec<_>>()
    };
    let mut own = list_texts(false);
    let visible = list_texts(true);
    if !visible.is_empty()
        && let Some(Value::Object(fields)) = report.remove(PROVIDER_VISIBLE)
    {
        own.push((PROVIDER_VISIBLE, object_text(fields, visible)));
    }
    Ok(object_text(report, own))
}

/// `fields` as JSON text, with each of `texts` as the value of its field.
fn object_text(mut fields: Map<String, Value>, texts: Vec<(&str, String)>) -> String {
    for (field, _) in &texts {
        fields.remove(*field);
    }
    let mut members: Vec<String> = Vec::with_capacity(texts.len() + 1);
    let kept = Value::Object(fields).to_string();
    let kept = &kept[1..kept.len() - 1];
    if !kept.is_empty() {
        members.push(kept.to_owned());
    }
    members.extend(
        texts
            .into_iter()
            .map(|(field, text)| format!("\"{field}\":{text}")),
    );
    format!("{{{}}}", members.join(","))
}

/// A report holding only the requests of `round`, or `None` where none of
/// them has a row of its own: the report as assembled may hold them.
pub(super) fn requests_of_round(
    conn: &Connection,
    turn_id: &str,
    round: i64,
) -> rusqlite::Result<Option<Value>> {
    let mut report = json!({});
    let mut statement = conn.prepare_cached(
        "SELECT id, entry_json, shared_bytes, list FROM context_report_entries
         WHERE turn_id = ?1 AND list IN ('provider_attempts', 'requests') AND round = ?2
         ORDER BY list, position",
    )?;
    let mut rows = statement.query(params![turn_id, round])?;
    while let Some(row) = rows.next()? {
        let list = ReportList::from_field(row.get_ref(3)?.as_str()?)
            .ok_or_else(record_content::incomplete)?;
        let entry = serde_json::from_str(&read_entry(conn, row)?).map_err(json_error)?;
        list.entries_mut(&mut report).push(entry);
    }
    Ok(report
        .as_object()
        .is_some_and(|lists| !lists.is_empty())
        .then_some(report))
}

#[cfg(test)]
mod tests;
