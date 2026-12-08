//! Compact audit metadata at the SQLite write boundary and restore it for readers.

use std::{collections::BTreeMap, fmt::Write as _};

use base64::{
    Engine as _,
    engine::general_purpose::{STANDARD, STANDARD_NO_PAD},
};
use rusqlite::{Connection, functions::FunctionFlags};
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use swage_core::{
    RegisteredSecretValues,
    secret_masking::{mask_json_strings, mask_record_text},
};

const MIN_PAYLOAD_BYTES: usize = 4096;

#[derive(Default, Serialize)]
struct PackedMetadata {
    metadata: Value,
    payloads: BTreeMap<String, Payload>,
    references: Vec<PayloadReference>,
}

#[derive(Serialize)]
struct Payload {
    base64: String,
    size: usize,
}

#[derive(Serialize)]
struct PayloadReference {
    pointer: String,
    offset: usize,
    digest: String,
    media_type: String,
    padding: usize,
}

pub(super) fn install(conn: &Connection, values: &RegisteredSecretValues) -> rusqlite::Result<()> {
    let values = values.clone();
    conn.create_scalar_function(
        "swage_pack_audit_metadata",
        1,
        FunctionFlags::SQLITE_UTF8,
        move |ctx| {
            let mut text = ctx.get::<String>(0)?;
            let values = values.current();
            let structured = text.trim_start().starts_with(['{', '[']);
            if structured {
                mask_record_text(&mut text, &values);
            }
            let mut metadata: Value = serde_json::from_str(&text)
                .map_err(|error| rusqlite::Error::UserFunctionError(Box::new(error)))?;
            if !structured {
                mask_json_strings(&mut metadata, &values);
            }
            let mut packed = PackedMetadata::default();
            collect(&mut metadata, &mut String::new(), &mut packed);
            packed.metadata = metadata;
            serde_json::to_string(&packed)
                .map_err(|error| rusqlite::Error::UserFunctionError(Box::new(error)))
        },
    )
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
        Value::String(text)
            if text
                .as_bytes()
                .windows(5)
                .any(|bytes| bytes.eq_ignore_ascii_case(b"data:")) =>
        {
            compact_string(text, pointer, packed);
        }
        _ => {}
    }
}

/// Keep the exact surrounding text (including the URL's header), even when
/// the event contains the URL inside a string of serialised JSON.
fn compact_string(text: &mut String, pointer: &str, packed: &mut PackedMetadata) {
    let delimiter =
        |ch: char| ch.is_whitespace() || matches!(ch, '"' | '\'' | '\\' | '(' | ')' | '<' | '>');
    let mut compact = String::new();
    let mut offset = 0;
    let mut retained_from = 0;
    for piece in text.split_inclusive(delimiter) {
        let start = offset;
        offset += piece.len();
        let token = piece.trim_end_matches(delimiter);
        let Some((scheme, url)) = token.split_once(':') else {
            continue;
        };
        if !scheme.eq_ignore_ascii_case("data") {
            continue;
        }
        let Some((header, encoded)) = url.split_once(',') else {
            continue;
        };
        let Some((media, encoding)) = header.rsplit_once(';') else {
            continue;
        };
        if !encoding.eq_ignore_ascii_case("base64") {
            continue;
        }
        if encoded.len() < MIN_PAYLOAD_BYTES.div_ceil(3) * 4 - 2 {
            continue;
        }
        let body = encoded.trim_end_matches('=');
        let padding = encoded.len() - body.len();
        let decoder = if padding == 0 {
            &STANDARD_NO_PAD
        } else {
            &STANDARD
        };
        let Ok(bytes) = decoder.decode(encoded) else {
            continue;
        };
        if bytes.len() < MIN_PAYLOAD_BYTES {
            continue;
        }
        let mut digest = String::with_capacity(64);
        for byte in Sha256::digest(&bytes) {
            write!(digest, "{byte:02x}").expect("writing to a String cannot fail");
        }
        // Keep the body in the same textual representation that was masked.
        packed
            .payloads
            .entry(digest.clone())
            .or_insert_with(|| Payload {
                base64: body.to_owned(),
                size: bytes.len(),
            });
        let body_start = start + token.len() - encoded.len();
        compact.push_str(&text[retained_from..body_start]);
        let media_type = media
            .split(';')
            .next()
            .filter(|value| !value.is_empty())
            .unwrap_or("text/plain");
        packed.references.push(PayloadReference {
            pointer: pointer.into(),
            offset: compact.len(),
            digest,
            media_type: media_type.into(),
            padding,
        });
        retained_from = start + token.len();
    }
    if retained_from != 0 {
        compact.push_str(&text[retained_from..]);
        *text = compact;
    }
}

pub(super) fn restore(
    conn: &Connection,
    event_id: &str,
    metadata: &mut Value,
) -> rusqlite::Result<()> {
    // Restore each string from right to left so the offsets within its
    // compact form still point to the same positions after each insertion.
    let mut statement = conn.prepare_cached(
        "SELECT r.pointer, r.byte_offset, r.padding, p.base64
         FROM audit_payload_refs r LEFT JOIN audit_payloads p ON p.digest = r.digest
         WHERE r.event_id = ?1 ORDER BY r.pointer, r.byte_offset DESC",
    )?;
    let mut rows = statement.query([event_id])?;
    while let Some(row) = rows.next()? {
        let pointer: String = row.get(0)?;
        let offset = usize::try_from(row.get::<_, i64>(1)?).map_err(|_| invalid_position())?;
        let padding = usize::from(row.get::<_, u8>(2)?);
        let mut encoded: String = row.get(3)?;
        encoded.extend(std::iter::repeat_n('=', padding));
        let Some(Value::String(text)) = metadata.pointer_mut(&pointer) else {
            return Err(invalid_position());
        };
        if !text.is_char_boundary(offset) {
            return Err(invalid_position());
        }
        text.insert_str(offset, &encoded);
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
