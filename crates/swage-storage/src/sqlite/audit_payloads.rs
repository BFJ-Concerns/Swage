//! Keep each large inline payload in audit metadata once, and restore it for readers.
//!
//! The Rust audit writer masks an event's metadata, then moves each base64
//! `data:` URL body of at least [`MIN_PAYLOAD_BYTES`] decoded into
//! `audit_payloads`, keyed by the SHA-256 of its bytes, and records where it
//! was in `audit_payload_refs`. It keeps the event whole instead when taking
//! a body out would join the text around it into a registered value. Packing
//! happens only in that writer: an event a schema trigger writes stays inline
//! whatever its size.

use std::{collections::BTreeMap, fmt::Write as _};

use base64::{
    Engine as _,
    engine::general_purpose::{STANDARD, STANDARD_NO_PAD},
};
use rusqlite::{Connection, params};
use serde_json::Value;
use sha2::{Digest, Sha256};

const MIN_PAYLOAD_BYTES: usize = 4096;

/// An event's masked metadata, ready to store, with the payloads moved out of it.
#[derive(Default)]
pub(super) struct PackedMetadata {
    pub(super) metadata_json: String,
    payloads: BTreeMap<String, Payload>,
    references: Vec<PayloadReference>,
}

struct Payload {
    base64: String,
    size: usize,
}

struct PayloadReference {
    pointer: String,
    offset: usize,
    digest: String,
    media_type: String,
    padding: usize,
}

/// Mask registered secrets in `metadata`, then move its large payloads out.
///
/// Masking runs before hashing, so no digest is taken of a registered value.
/// It uses the function the `metadata_json` column's masking trigger applies,
/// and the trigger masks the stored text again; packing keeps that second
/// pass a no-op, so it never moves a recorded offset.
pub(super) fn pack(conn: &Connection, metadata: &Value) -> rusqlite::Result<PackedMetadata> {
    let mut value = mask_value(conn, metadata)?;
    let masked = to_json(&value)?;
    let mut packed = PackedMetadata::default();
    collect(&mut value, &mut String::new(), &mut packed);
    if packed.references.is_empty() {
        packed.metadata_json = masked;
        return Ok(packed);
    }
    // A media type is read from the event's text, so it is masked like it.
    for reference in &mut packed.references {
        reference.media_type = mask(conn, &reference.media_type)?;
    }
    let compact = to_json(&value)?;
    // Taking a body out can join the text around it into a registered value.
    // The trigger would mask that and shift the offsets after it, so such an
    // event is kept whole instead.
    if mask(conn, &compact)? != compact {
        return Ok(PackedMetadata {
            metadata_json: masked,
            ..PackedMetadata::default()
        });
    }
    packed.metadata_json = compact;
    Ok(packed)
}

/// Mask `metadata` as a JSON value, whatever its kind. Masking it as the one
/// item of an array reads a scalar as a value too — a number becomes the
/// marker string, and a string holding a document is masked as one — so the
/// result always parses.
fn mask_value(conn: &Connection, metadata: &Value) -> rusqlite::Result<Value> {
    let masked = mask(conn, &to_json(&[metadata])?)?;
    let masked = serde_json::from_str(&masked)
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
    Ok(match masked {
        Value::Array(mut items) if items.len() == 1 => {
            items.pop().expect("the array holds one item")
        }
        // A value held across the array's own syntax masks it whole.
        whole => whole,
    })
}

fn to_json(value: &impl serde::Serialize) -> rusqlite::Result<String> {
    serde_json::to_string(value)
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))
}

fn mask(conn: &Connection, text: &str) -> rusqlite::Result<String> {
    conn.prepare_cached("SELECT swage_mask(?1)")?
        .query_row([text], |row| row.get(0))
}

/// Store the payloads and references of the event `event_id`, which the
/// caller has just inserted in the same transaction.
pub(super) fn store(
    conn: &Connection,
    event_id: &str,
    packed: &PackedMetadata,
) -> rusqlite::Result<()> {
    for (digest, payload) in &packed.payloads {
        conn.prepare_cached(
            "INSERT INTO audit_payloads (digest, base64, size) VALUES (?1, ?2, ?3)
             ON CONFLICT(digest) DO NOTHING",
        )?
        .execute(params![
            digest,
            payload.base64,
            to_sql_integer(payload.size)?
        ])?;
    }
    for reference in &packed.references {
        conn.prepare_cached(
            "INSERT INTO audit_payload_refs
                 (event_id, pointer, byte_offset, digest, media_type, padding)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        )?
        .execute(params![
            event_id,
            reference.pointer,
            to_sql_integer(reference.offset)?,
            reference.digest,
            reference.media_type,
            to_sql_integer(reference.padding)?,
        ])?;
    }
    Ok(())
}

fn to_sql_integer(value: usize) -> rusqlite::Result<i64> {
    i64::try_from(value).map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))
}

fn collect(value: &mut Value, pointer: &mut String, packed: &mut PackedMetadata) {
    let parent = pointer.len();
    match value {
        Value::Object(entries) => {
            for (key, value) in entries {
                pointer.push('/');
                pointer.push_str(&key.replace('~', "~0").replace('/', "~1"));
                collect(value, pointer, packed);
                pointer.truncate(parent);
            }
        }
        Value::Array(items) => {
            for (index, value) in items.iter_mut().enumerate() {
                pointer.push('/');
                pointer.push_str(&index.to_string());
                collect(value, pointer, packed);
                pointer.truncate(parent);
            }
        }
        Value::String(text) if find_data_scheme(text.as_bytes(), 0).is_some() => {
            compact_string(text, pointer, packed);
        }
        _ => {}
    }
}

fn find_data_scheme(text: &[u8], from: usize) -> Option<usize> {
    text.get(from..)?
        .windows(5)
        .position(|bytes| bytes.eq_ignore_ascii_case(b"data:"))
        .map(|found| from + found)
}

/// Take each large base64 body out of `text`, keeping everything around it
/// (the URL's header included) exactly as it was. A URL may sit inside prose
/// or inside a string of serialised JSON, where its slashes may be escaped.
fn compact_string(text: &mut String, pointer: &str, packed: &mut PackedMetadata) {
    let bytes = text.as_bytes();
    let mut compact = String::new();
    let mut retained_from = 0;
    let mut search_from = 0;
    while let Some(start) = find_data_scheme(bytes, search_from) {
        // A `data:` that does not start a payload is skipped together with
        // every later one inside its header, which would end where it does
        // and fail the same way, so each byte is scanned once.
        let url = match DataUrl::parse(bytes, start + 5) {
            Ok(url) => url,
            Err(resume) => {
                search_from = resume;
                continue;
            }
        };
        let encoded = &text[url.body_start..url.body_end];
        let body = encoded.trim_end_matches('=');
        let padding = encoded.len() - body.len();
        let decoder = if padding == 0 {
            &STANDARD_NO_PAD
        } else {
            &STANDARD
        };
        let decoded = match decoder.decode(encoded) {
            Ok(decoded) if decoded.len() >= MIN_PAYLOAD_BYTES => decoded,
            _ => {
                search_from = resume_after_rejected_body(url.body_start, url.body_end);
                continue;
            }
        };
        search_from = url.body_end;
        // A content address that shares one copy of a payload between
        // events; nothing is checked against it, so it stays SHA-256.
        let mut digest = String::with_capacity(64);
        for byte in Sha256::digest(&decoded) {
            write!(digest, "{byte:02x}").expect("writing to a String cannot fail");
        }
        packed
            .payloads
            .entry(digest.clone())
            .or_insert_with(|| Payload {
                base64: body.to_owned(),
                size: decoded.len(),
            });
        compact.push_str(&text[retained_from..url.body_start]);
        packed.references.push(PayloadReference {
            pointer: pointer.into(),
            offset: compact.len(),
            digest,
            media_type: url.media_type,
            padding,
        });
        retained_from = url.body_end;
    }
    if retained_from != 0 {
        compact.push_str(&text[retained_from..]);
        *text = compact;
    }
}

/// A base64 `data:` URL found in text: its media type and where its body,
/// padding included, sits.
struct DataUrl {
    media_type: String,
    body_start: usize,
    body_end: usize,
}

impl DataUrl {
    /// Read the URL whose header starts at `header_start`, just after `data:`.
    /// A header that does not end a base64 URL gives the position to search
    /// on from: the end of that header.
    fn parse(text: &[u8], header_start: usize) -> Result<Self, usize> {
        let header_end = text[header_start..]
            .iter()
            .position(|byte| {
                *byte == b','
                    || byte.is_ascii_whitespace()
                    || matches!(byte, b'"' | b'\'' | b'(' | b')' | b'<' | b'>')
            })
            .map_or(text.len(), |len| header_start + len);
        if text.get(header_end) != Some(&b',') {
            return Err(header_end);
        }
        // `text` is a string and the header starts after ASCII, so it is UTF-8.
        let header =
            std::str::from_utf8(&text[header_start..header_end]).map_err(|_| header_end)?;
        let Some((media, encoding)) = header.rsplit_once(';') else {
            return Err(header_end);
        };
        if !encoding.eq_ignore_ascii_case("base64") {
            return Err(header_end);
        }
        let body_start = header_end + 1;
        let body_len = text[body_start..]
            .iter()
            .position(|byte| !(byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/')))
            .unwrap_or(text.len() - body_start);
        let padding = text[body_start + body_len..]
            .iter()
            .take(2)
            .take_while(|byte| **byte == b'=')
            .count();
        if body_len + padding < MIN_PAYLOAD_BYTES.div_ceil(3) * 4 - 2 {
            return Err(resume_after_rejected_body(
                body_start,
                body_start + body_len + padding,
            ));
        }
        let media_type = media
            .split(';')
            .next()
            .filter(|value| !value.is_empty())
            .unwrap_or("text/plain")
            .replace("\\/", "/");
        Ok(Self {
            media_type,
            body_start,
            body_end: body_start + body_len + padding,
        })
    }
}

/// Where to search on from after a body that is not taken out. A body holds
/// no `:`, so a later URL can start inside it only with the `data` of its
/// scheme as the body's last four characters.
fn resume_after_rejected_body(body_start: usize, body_end: usize) -> usize {
    body_end.saturating_sub(4).max(body_start)
}

struct StoredReference {
    pointer: String,
    offset: usize,
    padding: usize,
    base64: String,
}

/// Put each payload body of the event `event_id` back into `metadata`.
pub(super) fn restore(
    conn: &Connection,
    event_id: &str,
    metadata: &mut Value,
) -> rusqlite::Result<()> {
    let mut statement = conn.prepare_cached(
        "SELECT r.pointer, r.byte_offset, r.padding, p.base64
         FROM audit_payload_refs r LEFT JOIN audit_payloads p ON p.digest = r.digest
         WHERE r.event_id = ?1 ORDER BY r.pointer, r.byte_offset",
    )?;
    let references = statement
        .query_map([event_id], |row| {
            Ok(StoredReference {
                pointer: row.get(0)?,
                offset: usize::try_from(row.get::<_, i64>(1)?).map_err(|_| invalid_position())?,
                padding: usize::from(row.get::<_, u8>(2)?),
                // A reference whose payload is missing fails here, so a
                // reader never gets a URL without its body.
                base64: row.get(3)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    // Each string is rebuilt once, with its bodies in order of position.
    for group in references.chunk_by(|left, right| left.pointer == right.pointer) {
        let Some(Value::String(text)) = metadata.pointer_mut(&group[0].pointer) else {
            return Err(invalid_position());
        };
        let added: usize = group
            .iter()
            .map(|reference| reference.base64.len() + reference.padding)
            .sum();
        let mut restored = String::with_capacity(text.len() + added);
        let mut copied = 0;
        for reference in group {
            let before = text
                .get(copied..reference.offset)
                .ok_or_else(invalid_position)?;
            restored.push_str(before);
            restored.push_str(&reference.base64);
            restored.extend(std::iter::repeat_n('=', reference.padding));
            copied = reference.offset;
        }
        restored.push_str(&text[copied..]);
        *text = restored;
    }
    Ok(())
}

fn invalid_position() -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        6,
        rusqlite::types::Type::Text,
        Box::new(std::io::Error::other("invalid audit payload position")),
    )
}

#[cfg(test)]
mod tests;
