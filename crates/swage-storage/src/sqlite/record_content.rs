//! Share stretches of already masked JSON between context reports and
//! audit events. A fixed block boundary would move at every change of a
//! header or removal of the oldest message. FastCDC finds boundaries from
//! the bytes themselves, so unchanged runs can meet again after an edit.
//! Keep byte offsets, not JSON paths or a delta against an earlier turn:
//! no reader needs a previous record, even after a deletion.

use std::collections::HashMap;

use fastcdc::v2020::FastCDC;
use rusqlite::{Connection, OptionalExtension, ToSql, params};
use sha2::{Digest, Sha384};

pub(super) const MIN_BYTES: usize = 4096;

#[derive(Clone, Copy)]
pub(super) enum Record<'a> {
    Event(&'a str),
    Snapshot(&'a str),
    ReportEntry(i64),
}

impl Record<'_> {
    /// The column of `record_documents` that names the owner, and its value.
    fn owner(&self) -> (&'static str, &dyn ToSql) {
        match self {
            Self::Event(id) => ("event_id", id),
            Self::Snapshot(id) => ("turn_id", id),
            Self::ReportEntry(id) => ("entry_id", id),
        }
    }

    fn document(self, conn: &Connection) -> rusqlite::Result<Option<i64>> {
        let (column, id) = self.owner();
        conn.prepare_cached(&format!(
            "SELECT id FROM record_documents WHERE {column} = ?1"
        ))?
        .query_row([id], |row| row.get(0))
        .optional()
    }

    /// Make `text` the owner's document, in the transaction that writes the
    /// owner. Only what differs from the document it replaces is written.
    pub(super) fn store(self, conn: &Connection, text: &str) -> rusqlite::Result<()> {
        let mut earlier = HashMap::new();
        let document = match self.document(conn)? {
            Some(document) => {
                let mut parts = conn.prepare_cached(
                    "SELECT byte_offset, chunk_id FROM record_parts WHERE document_id = ?1",
                )?;
                let mut rows = parts.query([document])?;
                while let Some(row) = rows.next()? {
                    earlier.insert(row.get::<_, i64>(0)?, row.get::<_, i64>(1)?);
                }
                document
            }
            None => {
                let (column, id) = self.owner();
                conn.prepare_cached(&format!(
                    "INSERT INTO record_documents ({column}) VALUES (?1)"
                ))?
                .insert([id])?
            }
        };
        let mut find = conn.prepare_cached("SELECT id FROM record_chunks WHERE digest = ?1")?;
        let mut insert =
            conn.prepare_cached("INSERT INTO record_chunks (digest, content) VALUES (?1, ?2)")?;
        let mut unlink = conn.prepare_cached(
            "DELETE FROM record_parts WHERE document_id = ?1 AND byte_offset = ?2",
        )?;
        let mut link = conn.prepare_cached(
            "INSERT INTO record_parts (document_id, byte_offset, chunk_id) VALUES (?1, ?2, ?3)",
        )?;
        let bytes = text.as_bytes();
        for chunk in FastCDC::new(bytes, 1024, 4096, 16384) {
            let content = &bytes[chunk.offset..chunk.offset + chunk.length];
            let digest = Sha384::digest(content);
            let id: i64 = match find
                .query_row([digest.as_slice()], |row| row.get(0))
                .optional()?
            {
                Some(id) => id,
                None => insert.insert(params![digest.as_slice(), content])?,
            };
            let offset = chunk.offset as i64;
            match earlier.remove(&offset) {
                Some(kept) if kept == id => continue,
                Some(_) => unlink.execute(params![document, offset])?,
                None => 0,
            };
            link.execute(params![document, offset, id])?;
        }
        for offset in earlier.into_keys() {
            unlink.execute(params![document, offset])?;
        }
        Ok(())
    }

    /// Remove the owner's document, where its text is now short enough to
    /// stand in the owner's own row.
    pub(super) fn remove(self, conn: &Connection) -> rusqlite::Result<()> {
        let (column, id) = self.owner();
        conn.prepare_cached(&format!("DELETE FROM record_documents WHERE {column} = ?1"))?
            .execute([id])?;
        Ok(())
    }

    /// A missing chunk must never look like a shorter, valid record.
    pub(super) fn read(self, conn: &Connection, size: i64) -> rusqlite::Result<String> {
        let (column, id) = self.owner();
        let mut statement = conn.prepare_cached(&format!(
            "SELECT part.byte_offset, chunk.content
             FROM record_parts part JOIN record_chunks chunk ON chunk.id = part.chunk_id
             WHERE part.document_id = (SELECT id FROM record_documents WHERE {column} = ?1)
             ORDER BY part.byte_offset"
        ))?;
        let mut rows = statement.query([id])?;
        let mut bytes = Vec::new();
        while let Some(row) = rows.next()? {
            if row.get::<_, i64>(0)? != bytes.len() as i64 {
                return Err(incomplete());
            }
            bytes.extend_from_slice(row.get_ref(1)?.as_blob()?);
        }
        if bytes.len() as i64 != size {
            return Err(incomplete());
        }
        String::from_utf8(bytes).map_err(|_| incomplete())
    }
}

pub(super) fn incomplete() -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        1,
        rusqlite::types::Type::Blob,
        Box::new(std::io::Error::other("incomplete shared record")),
    )
}

/// Keep the values read by the audit indexes beside the event. Selecting
/// them from the masked text keeps filtering independent of reconstruction.
pub(super) fn search_keys(conn: &Connection, metadata: &str) -> rusqlite::Result<String> {
    conn.prepare_cached(
        "SELECT json_object(
           'turn_id', json_extract(?1, '$.turn_id'),
           'agent_session_id', json_extract(?1, '$.agent_session_id'),
           'acted_on_session_id', json_extract(?1, '$.acted_on_session_id'))",
    )?
    .query_row([metadata], |row| row.get(0))
}

#[cfg(test)]
mod tests;
