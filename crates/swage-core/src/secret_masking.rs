//! Masking of registered secret values.
//!
//! A value registered as a secret is replaced by [`REDACTED_SECRET`] wherever
//! the gateway records or forwards text that could carry it. The set of values
//! is held in one shared [`RegisteredSecretValues`]: the secret store refreshes
//! it whenever it reads the values from their backends, and every writer of a
//! durable record masks through it, so a value reaches no record however it
//! came in.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, RwLock};

use uuid::Uuid;

/// The text a registered value is replaced by.
pub const REDACTED_SECRET: &str = "[REDACTED_SECRET]";

/// The fewest characters a secret's value has for it to be masked. A shorter
/// one turns up by chance in ordinary text, and masking it there would leave
/// the record unreadable. Four keeps a four-digit PIN masked.
pub const SHORTEST_MASKED_SECRET: usize = 4;

/// Whether a registered `value` is long enough to be masked
/// ([`SHORTEST_MASKED_SECRET`]).
pub fn is_long_enough_to_mask(value: &str) -> bool {
    value.chars().nth(SHORTEST_MASKED_SECRET - 1).is_some()
}

/// The current registered values, shared between the secret store that knows
/// them and every record writer that masks them.
///
/// The secret store reads the values from their backends one after another,
/// while secrets change and other readings go on. A reading is opened with
/// [`Self::begin_read`] before its first value is read, and a value about to
/// be stored is announced with [`Self::hold`], so that no order in which they
/// finish leaves out a value that is stored.
#[derive(Debug, Clone, Default)]
pub struct RegisteredSecretValues {
    set: Arc<RwLock<RegisteredSet>>,
}

#[derive(Debug, Default)]
struct RegisteredSet {
    /// What is masked, longest first.
    current: Arc<Vec<String>>,
    /// The last value read for each secret, by the newest reading to have
    /// read one, among the secrets the newest finished reading named and those
    /// a reading it overtook has read since.
    last_read: HashMap<Uuid, ReadValue>,
    /// Values announced by a change that no reading has yet caught up with.
    held: Vec<HeldValue>,
    /// Values a program or a page has been given. What was given one can go
    /// on printing it whatever has become of the secret since.
    given: HashSet<String>,
    /// The secrets whose value could not be read when it was last asked for
    /// on its own.
    unread: HashSet<Uuid>,
    /// Counts the readings begun and the changes settled, to order them.
    clock: u64,
    /// When the newest finished reading began.
    newest_read: u64,
}

#[derive(Debug)]
struct ReadValue {
    value: String,
    /// When the reading that read it began.
    began: u64,
}

#[derive(Debug)]
struct HeldValue {
    value: String,
    /// When its change settled; `None` while the change is under way.
    settled_at: Option<u64>,
    /// The secret that was given the value; `None` until it is stored, and
    /// for one the store refused.
    secret: Option<Uuid>,
}

/// One reading of every registered value, from [`RegisteredSecretValues::begin_read`].
#[must_use = "a reading changes the set only when it finishes"]
pub struct SecretValuesRead {
    values: RegisteredSecretValues,
    began: u64,
}

impl SecretValuesRead {
    /// Make what was read the set: each secret with its value, or `None` for
    /// one that could not be read, which keeps the last value read for it.
    /// A reading that a newer one overtook only adds to the set, since what
    /// it read may be out of date. Returns the set as it then stands.
    pub fn finish(self, read: Vec<(Uuid, Option<String>)>) -> Arc<Vec<String>> {
        let mut set = self.values.write();
        let values = if self.began < set.newest_read {
            let mut values = set.current.as_ref().clone();
            for (id, value) in read {
                let Some(value) = value else { continue };
                values.push(value.clone());
                // The newer reading may have failed to read this secret, and
                // a later one may again.
                if set
                    .last_read
                    .get(&id)
                    .is_none_or(|last| last.began < self.began)
                {
                    let began = self.began;
                    set.last_read.insert(id, ReadValue { value, began });
                }
            }
            values
        } else {
            // A value stored since the last one read for its secret stays
            // held while that secret cannot be read.
            let unread: HashSet<Uuid> = read
                .iter()
                .filter(|(_, value)| value.is_none())
                .map(|(id, _)| *id)
                .collect();
            set.held.retain(|held| {
                held.settled_at.is_none_or(|at| at > self.began)
                    || held.secret.is_some_and(|id| unread.contains(&id))
            });
            let mut earlier = std::mem::take(&mut set.last_read);
            set.last_read = read
                .into_iter()
                .filter_map(|(id, value)| {
                    let began = self.began;
                    // One read on its own since this reading began is newer.
                    let last = match (value, earlier.remove(&id)) {
                        (Some(value), last) if last.as_ref().is_none_or(|it| it.began < began) => {
                            ReadValue { value, began }
                        }
                        (_, last) => last?,
                    };
                    Some((id, last))
                })
                .collect();
            set.newest_read = self.began;
            set.last_read
                .values()
                .map(|last| &last.value)
                .chain(set.held.iter().map(|held| &held.value))
                .chain(&set.given)
                .cloned()
                .collect()
        };
        set.current = Arc::new(masked_values(values));
        Arc::clone(&set.current)
    }
}

/// A value announced by [`RegisteredSecretValues::hold`]. Once stored, it is
/// given its secret with [`Self::stored_as`] and stays masked until a reading
/// begun later reads that secret or no longer finds it. Dropped without, as
/// when the store refused it, it leaves the set at the next reading begun.
#[must_use = "the change is taken as settled when this is dropped"]
pub struct HeldSecretValue {
    values: RegisteredSecretValues,
    value: String,
    secret: Option<Uuid>,
}

impl HeldSecretValue {
    /// The value is stored as the one `secret` has now.
    pub fn stored_as(mut self, secret: Uuid) {
        self.secret = Some(secret);
    }
}

impl Drop for HeldSecretValue {
    fn drop(&mut self) {
        let mut set = self.values.write();
        set.clock += 1;
        let now = set.clock;
        if let Some(held) = set
            .held
            .iter_mut()
            .find(|held| held.settled_at.is_none() && held.value == self.value)
        {
            held.settled_at = Some(now);
            held.secret = self.secret;
        }
    }
}

/// `values` as the set holds them: those long enough to mask, longest first
/// so that a value containing another is masked whole. A key file ends in a
/// line ending that is lost where the key is quoted, so the set holds each
/// without it if that still masks the value. Otherwise only the complete
/// spelling qualifies, just as the warning in the login list says.
fn masked_values(mut values: Vec<String>) -> Vec<String> {
    for value in &mut values {
        let trimmed = value.trim_end_matches(['\r', '\n']);
        if is_long_enough_to_mask(trimmed) {
            value.truncate(trimmed.len());
        }
    }
    values.retain(|value| is_long_enough_to_mask(value));
    values.sort_unstable_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    values.dedup();
    values
}

impl RegisteredSecretValues {
    fn write(&self) -> std::sync::RwLockWriteGuard<'_, RegisteredSet> {
        self.set
            .write()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    /// Make the set exactly `values`, whatever was read or announced before.
    pub fn replace(&self, values: Vec<String>) {
        let mut set = self.write();
        set.last_read.clear();
        set.held.clear();
        set.given.clear();
        set.unread.clear();
        set.current = Arc::new(masked_values(values));
    }

    /// Open a reading of every registered value, before the first is read.
    pub fn begin_read(&self) -> SecretValuesRead {
        let mut set = self.write();
        set.clock += 1;
        SecretValuesRead {
            values: self.clone(),
            began: set.clock,
        }
    }

    /// Mask `value`, which was just read for `secret` on its own, in place of
    /// the value last read for it. It stays while readings of every value
    /// name the secret and read nothing for it.
    pub fn keep_read(&self, secret: Uuid, value: &str) {
        let mut set = self.write();
        set.clock += 1;
        let read = ReadValue {
            value: value.to_owned(),
            began: set.clock,
        };
        set.last_read.insert(secret, read);
        set.unread.remove(&secret);
        let mut values = set.current.as_ref().clone();
        values.push(value.to_owned());
        set.current = Arc::new(masked_values(values));
    }

    /// Mask `value` from now until this process ends: it is about to be given
    /// to something that can print it later, when its secret may have been
    /// revoked, removed or given another value.
    pub fn keep_given(&self, value: &str) {
        let mut set = self.write();
        set.given.insert(value.to_owned());
        let mut values = set.current.as_ref().clone();
        values.push(value.to_owned());
        set.current = Arc::new(masked_values(values));
    }

    /// Take note that `secret` could not be read just now, until it is
    /// ([`Self::keep_read`]). What was last read for it stays masked.
    pub fn note_unread(&self, secret: Uuid) {
        self.write().unread.insert(secret);
    }

    /// Whether the last reading of `secret` on its own failed.
    pub fn is_unread(&self, secret: Uuid) -> bool {
        self.set
            .read()
            .unwrap_or_else(|poison| poison.into_inner())
            .unread
            .contains(&secret)
    }

    /// The value last read for `secret`, where one has been.
    pub fn last_read(&self, secret: Uuid) -> Option<String> {
        self.set
            .read()
            .unwrap_or_else(|poison| poison.into_inner())
            .last_read
            .get(&secret)
            .map(|last| last.value.clone())
    }

    /// Mask `value` from now, ahead of the change that stores it. What this
    /// returns is told how the change ended ([`HeldSecretValue`]).
    pub fn hold(&self, value: &str) -> HeldSecretValue {
        let mut set = self.write();
        set.held.push(HeldValue {
            value: value.to_owned(),
            settled_at: None,
            secret: None,
        });
        let mut values = set.current.as_ref().clone();
        values.push(value.to_owned());
        set.current = Arc::new(masked_values(values));
        HeldSecretValue {
            values: self.clone(),
            value: value.to_owned(),
            secret: None,
        }
    }

    /// The values as they stand, longest first.
    pub fn current(&self) -> Arc<Vec<String>> {
        Arc::clone(
            &self
                .set
                .read()
                .unwrap_or_else(|poison| poison.into_inner())
                .current,
        )
    }

    /// Whether the set masks `value`, or `value` is too short to be masked.
    pub fn covers(&self, value: &str) -> bool {
        let current = self.current();
        masked_values(vec![value.to_owned()])
            .iter()
            .all(|value| current.contains(value))
    }

    /// Use the current set for a synchronous operation that must finish
    /// before a replacement can take effect. The operation must not re-enter
    /// the registry.
    pub fn with_current<T>(&self, use_values: impl FnOnce(&[String]) -> T) -> T {
        let set = self.set.read().unwrap_or_else(|poison| poison.into_inner());
        use_values(&set.current)
    }

    /// Mask every registered value in `text` ([`mask_record_text`]).
    /// Returns whether anything was replaced.
    pub fn mask(&self, text: &mut String) -> bool {
        mask_record_text(text, &self.current())
    }

    /// Whether `text` holds any registered value, by the same reading as
    /// [`Self::mask`].
    pub fn holds_any(&self, text: &str) -> bool {
        let mut copy = text.to_owned();
        self.mask(&mut copy)
    }

    /// [`Self::mask`] over an optional text.
    pub fn mask_option(&self, text: &mut Option<String>) -> bool {
        text.as_mut().is_some_and(|text| self.mask(text))
    }
}

/// Replace each of `values` in `text`, which must be ordered longest first.
pub fn mask_text(text: &mut String, values: &[impl AsRef<str>]) -> bool {
    let mut replaced = false;
    for value in values {
        let value = value.as_ref();
        if !value.is_empty() && text.contains(value) {
            *text = text.replace(value, REDACTED_SECRET);
            replaced = true;
        }
    }
    replaced
}

/// Why a record's text was redacted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecordMask {
    Unchanged,
    Secret,
    DecodeLimit,
}

impl RecordMask {
    fn merge(self, other: Self) -> Self {
        match (self, other) {
            (Self::Secret, _) | (_, Self::Secret) => Self::Secret,
            (Self::DecodeLimit, _) | (_, Self::DecodeLimit) => Self::DecodeLimit,
            _ => Self::Unchanged,
        }
    }
}

/// Mask every value in `text`, reading it as the record it is.
///
/// A JSON object or array stays a JSON document: its decoded strings and
/// keys are masked, a number or a part of the document holding a value
/// becomes the marker string, and a document still holding a value across
/// its own syntax becomes the marker string whole. It is written out again
/// only when something was replaced, so no record is left holding the value
/// and none is left unparsable. Any other text is masked as text, in the
/// value's plain form, JSON, URL percent encoding and form encoding.
pub fn mask_record_text(text: &mut String, values: &[String]) -> bool {
    mask_record_text_with_reason(text, values) != RecordMask::Unchanged
}

/// Mask record text, distinguishing a match from a fail-closed decode limit.
pub fn mask_record_text_with_reason(text: &mut String, values: &[String]) -> RecordMask {
    if values.is_empty() {
        return RecordMask::Unchanged;
    }
    let documents = registered_documents(values);
    let trimmed = text.trim_start();
    if (trimmed.starts_with('{') || trimmed.starts_with('['))
        && let Ok(mut document) = serde_json::from_str::<serde_json::Value>(text)
    {
        let changed = mask_document(&mut document, values, &documents);
        if holds_any_form(&document.to_string(), values) {
            *text = serde_json::Value::String(REDACTED_SECRET.to_owned()).to_string();
            return RecordMask::Secret;
        }
        if changed != RecordMask::Unchanged {
            *text = document.to_string();
        }
        return changed;
    }
    let encoded = encoded_secret(text, values, &documents);
    if encoded == RecordMask::Secret {
        *text = REDACTED_SECRET.to_owned();
        return RecordMask::Secret;
    }
    if encoded == RecordMask::DecodeLimit {
        let found = holds_any_form(text, values) || embedded_document(text, &documents).is_some();
        *text = REDACTED_SECRET.to_owned();
        return if found {
            RecordMask::Secret
        } else {
            RecordMask::DecodeLimit
        };
    }
    let mut offset = 0;
    while let Some(span) = embedded_document(&text[offset..], &documents) {
        text.replace_range(offset + span.start..offset + span.end, REDACTED_SECRET);
        offset += span.start + REDACTED_SECRET.len();
    }
    if mask_plain_text(text, values) || offset != 0 {
        RecordMask::Secret
    } else {
        RecordMask::Unchanged
    }
}

fn mask_plain_text(text: &mut String, values: &[String]) -> bool {
    let mut changed = false;
    for value in values {
        let encoded = serde_json::to_string(value).expect("secret text serialises");
        let escaped = &encoded[1..encoded.len() - 1];
        if escaped != value.as_str() {
            changed |= mask_text(text, &[escaped]);
        }
        changed |= mask_text(text, &[value.as_str()]);
    }
    changed
}

/// Try every JSON object or array start, including one inside another
/// format such as the query in an address. The parser supplies the value's
/// end and handles whitespace, key order and JSON escapes.
fn embedded_document(text: &str, secrets: &[serde_json::Value]) -> Option<std::ops::Range<usize>> {
    document_spans(text, secrets).next()
}

fn document_spans<'a>(text: &'a str, secrets: &'a [serde_json::Value]) -> DocumentSpans<'a> {
    let may_embed_in_string = secrets.iter().any(is_quoteless_document);
    DocumentSpans {
        text,
        secrets,
        may_embed_in_string,
        cursor: 0,
    }
}

struct DocumentSpans<'a> {
    text: &'a str,
    secrets: &'a [serde_json::Value],
    may_embed_in_string: bool,
    cursor: usize,
}

impl Iterator for DocumentSpans<'_> {
    type Item = std::ops::Range<usize>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.secrets.is_empty() {
            return None;
        }
        while self.cursor < self.text.len() {
            let Some(rel) = self.text[self.cursor..].find(['{', '[']) else {
                self.cursor = self.text.len();
                return None;
            };
            let start = self.cursor + rel;
            let mut values = serde_json::Deserializer::from_str(&self.text[start..])
                .into_iter::<ParsedDocument>();
            if let Some(Ok(parsed)) = values.next() {
                let end = start + values.byte_offset();
                let has_nested = has_nested_document_match(
                    &parsed.value,
                    &parsed.overwritten,
                    self.secrets,
                    self.may_embed_in_string,
                );
                if self.secrets.contains(&parsed.value) {
                    self.cursor = if has_nested { start + 1 } else { end };
                    return Some(start..end);
                }
                // None of the inner objects/arrays (including overwritten
                // duplicate-key members) matched any registered JSON secret, so
                // skip the entire parsed value instead of reparsing every
                // nested `{` or `[` inside it.
                if !has_nested {
                    self.cursor = end;
                    continue;
                }
            }
            self.cursor = start + 1;
        }
        None
    }
}

/// A parsed JSON document together with any object-member values overwritten by
/// duplicate keys so `DocumentSpans` never skips a secret hidden in a discarded
/// member.
struct ParsedDocument {
    value: serde_json::Value,
    overwritten: Vec<serde_json::Value>,
}

impl ParsedDocument {
    fn leaf(value: serde_json::Value) -> Self {
        Self {
            value,
            overwritten: Vec::new(),
        }
    }
}

impl<'de> serde::Deserialize<'de> for ParsedDocument {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct ParsedDocumentVisitor;

        impl<'de> serde::de::Visitor<'de> for ParsedDocumentVisitor {
            type Value = ParsedDocument;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("any valid JSON value")
            }

            fn visit_bool<E>(self, value: bool) -> Result<Self::Value, E> {
                Ok(ParsedDocument::leaf(serde_json::Value::Bool(value)))
            }

            fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E> {
                Ok(ParsedDocument::leaf(serde_json::Value::Number(
                    value.into(),
                )))
            }

            fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E> {
                Ok(ParsedDocument::leaf(serde_json::Value::Number(
                    value.into(),
                )))
            }

            fn visit_f64<E>(self, value: f64) -> Result<Self::Value, E> {
                let number = serde_json::Number::from_f64(value)
                    .map_or(serde_json::Value::Null, serde_json::Value::Number);
                Ok(ParsedDocument::leaf(number))
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E> {
                Ok(ParsedDocument::leaf(serde_json::Value::String(
                    value.to_owned(),
                )))
            }

            fn visit_string<E>(self, value: String) -> Result<Self::Value, E> {
                Ok(ParsedDocument::leaf(serde_json::Value::String(value)))
            }

            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(ParsedDocument::leaf(serde_json::Value::Null))
            }

            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(ParsedDocument::leaf(serde_json::Value::Null))
            }

            fn visit_some<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
            where
                D: serde::Deserializer<'de>,
            {
                serde::Deserialize::deserialize(deserializer)
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::SeqAccess<'de>,
            {
                let mut items = Vec::new();
                let mut overwritten = Vec::new();
                while let Some(item) = seq.next_element::<ParsedDocument>()? {
                    overwritten.extend(item.overwritten);
                    items.push(item.value);
                }
                Ok(ParsedDocument {
                    value: serde_json::Value::Array(items),
                    overwritten,
                })
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                let mut entries = serde_json::Map::new();
                let mut overwritten = Vec::new();
                while let Some((key, item)) = map.next_entry::<String, ParsedDocument>()? {
                    overwritten.extend(item.overwritten);
                    if let Some(previous) = entries.insert(key, item.value) {
                        overwritten.push(previous);
                    }
                }
                Ok(ParsedDocument {
                    value: serde_json::Value::Object(entries),
                    overwritten,
                })
            }
        }

        deserializer.deserialize_any(ParsedDocumentVisitor)
    }
}

/// Whether `value` serialises without any `"` character (e.g. `[1, 2, 3]`),
/// meaning it could appear unescaped inside a JSON string literal.
fn is_quoteless_document(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Array(items) => items.iter().all(is_quoteless_document),
        serde_json::Value::Object(map) => map.is_empty(),
        serde_json::Value::String(_) => false,
        serde_json::Value::Null | serde_json::Value::Bool(_) | serde_json::Value::Number(_) => true,
    }
}

/// Whether any proper descendant of `value` or any overwritten duplicate-key
/// member equals one of `secrets` (or, when a quoteless document secret is
/// registered, whether a string or object-key descendant contains `{` or `[`
/// and could hold one raw).
fn has_nested_document_match(
    value: &serde_json::Value,
    overwritten: &[serde_json::Value],
    secrets: &[serde_json::Value],
    may_embed_in_string: bool,
) -> bool {
    fn has_child_match(
        node: &serde_json::Value,
        secrets: &[serde_json::Value],
        may_embed_in_string: bool,
    ) -> bool {
        match node {
            serde_json::Value::Array(items) => items
                .iter()
                .any(|item| visit(item, secrets, may_embed_in_string)),
            serde_json::Value::Object(map) => map.iter().any(|(key, item)| {
                (may_embed_in_string && key.contains(['{', '[']))
                    || visit(item, secrets, may_embed_in_string)
            }),
            _ => false,
        }
    }

    fn visit(
        node: &serde_json::Value,
        secrets: &[serde_json::Value],
        may_embed_in_string: bool,
    ) -> bool {
        if (node.is_object() || node.is_array()) && secrets.contains(node) {
            return true;
        }
        match node {
            serde_json::Value::String(text) if may_embed_in_string => text.contains(['{', '[']),
            _ => has_child_match(node, secrets, may_embed_in_string),
        }
    }

    has_child_match(value, secrets, may_embed_in_string)
        || overwritten
            .iter()
            .any(|item| visit(item, secrets, may_embed_in_string))
}

/// One decoding pass, with the byte offsets that the pass changed. A
/// match elsewhere in the decoded text has the same spelling as before.
fn decode_layer(text: &str, form: bool) -> Option<(String, Vec<usize>)> {
    use percent_encoding::percent_decode;

    let mut bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut changed = Vec::new();
    while let Some((&byte, rest)) = bytes.split_first() {
        match byte {
            b'+' if form => {
                changed.push(decoded.len());
                decoded.push(b' ');
                bytes = rest;
            }
            b'%' if rest
                .get(..2)
                .is_some_and(|pair| pair.iter().all(u8::is_ascii_hexdigit)) =>
            {
                changed.push(decoded.len());
                decoded.extend(percent_decode(&bytes[..3]));
                bytes = &rest[2..];
            }
            _ => {
                decoded.push(byte);
                bytes = rest;
            }
        }
    }
    if changed.is_empty() {
        return None;
    }
    match String::from_utf8(decoded) {
        Ok(text) => Some((text, changed)),
        Err(error) => {
            // A decoded byte can be invalid UTF-8. Keep scanning after it,
            // and keep match offsets aligned with the replacement character.
            let mut text = String::new();
            let mut offsets = Vec::new();
            let mut consumed = 0;
            let mut changed = changed.into_iter().peekable();
            for chunk in error.as_bytes().utf8_chunks() {
                let valid_end = consumed + chunk.valid().len();
                while let Some(index) = changed.next_if(|index| *index < valid_end) {
                    offsets.push(text.len() + index - consumed);
                }
                text.push_str(chunk.valid());
                consumed = valid_end + chunk.invalid().len();
                if !chunk.invalid().is_empty() {
                    while changed.next_if(|index| *index < consumed).is_some() {}
                    offsets.push(text.len());
                    text.push(char::REPLACEMENT_CHARACTER);
                }
            }
            Some((text, offsets))
        }
    }
}

fn touches_change(changed: &[usize], span: std::ops::Range<usize>) -> bool {
    changed
        .get(changed.partition_point(|index| *index < span.start))
        .is_some_and(|index| *index < span.end)
}

enum JsonStringScan {
    Closed {
        end: usize,
        has_backslash: bool,
        first_changed_escaped_quote: Option<usize>,
    },
    Aborted(usize),
}

fn parse_hex4(bytes: &[u8]) -> Option<u16> {
    let mut value = 0u16;
    for &byte in bytes.get(..4)? {
        let digit = match byte {
            b'0'..=b'9' => (byte - b'0') as u16,
            b'a'..=b'f' => (byte - b'a' + 10) as u16,
            b'A'..=b'F' => (byte - b'A' + 10) as u16,
            _ => return None,
        };
        value = (value << 4) | digit;
    }
    Some(value)
}

/// Scan a candidate JSON string starting at `bytes[start] == b'"'` in a single
/// linear pass. Any internal escaped quote (`\"`) inside a valid string parses
/// to a strict suffix of the outer string, so skipping straight to the closing
/// quote avoids O(quotes * length) reparsing while still recording the first
/// decoded-into-existence `\"` delimiter in case it activates later escapes.
fn scan_json_string(bytes: &[u8], start: usize, changed: &[usize]) -> JsonStringScan {
    let mut i = start + 1;
    let mut has_backslash = false;
    let mut first_changed_escaped_quote = None;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => {
                return JsonStringScan::Closed {
                    end: i,
                    has_backslash,
                    first_changed_escaped_quote,
                };
            }
            b'\\' => {
                has_backslash = true;
                let Some(&escaped) = bytes.get(i + 1) else {
                    return JsonStringScan::Aborted(bytes.len());
                };
                match escaped {
                    b'"' => {
                        if first_changed_escaped_quote.is_none()
                            && touches_change(changed, i + 1..i + 2)
                        {
                            first_changed_escaped_quote = Some(i + 1);
                        }
                        i += 2;
                    }
                    b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => {
                        i += 2;
                    }
                    b'u' => {
                        let Some(code) = bytes.get(i + 2..i + 6).and_then(parse_hex4) else {
                            return JsonStringScan::Aborted(i + 1);
                        };
                        if (0xD800..=0xDBFF).contains(&code) {
                            let valid_pair = bytes.get(i + 6..i + 8) == Some(b"\\u")
                                && bytes
                                    .get(i + 8..i + 12)
                                    .and_then(parse_hex4)
                                    .is_some_and(|low| (0xDC00..=0xDFFF).contains(&low));
                            if valid_pair {
                                i += 12;
                            } else {
                                return JsonStringScan::Aborted(i + 6);
                            }
                        } else if (0xDC00..=0xDFFF).contains(&code) {
                            return JsonStringScan::Aborted(i + 6);
                        } else {
                            i += 6;
                        }
                    }
                    _ => return JsonStringScan::Aborted(i + 1),
                }
            }
            0x00..=0x1F => return JsonStringScan::Aborted(i + 1),
            _ => i += 1,
        }
    }
    JsonStringScan::Aborted(bytes.len())
}

fn check_json_string_span(
    text: &str,
    start: usize,
    end: usize,
    changed: &[usize],
    forms: &[String],
    documents: &[serde_json::Value],
    delimiter_changed: bool,
) -> bool {
    let Ok(decoded) = serde_json::from_str::<String>(&text[start..=end]) else {
        return false;
    };
    let decoded_changes =
        json_string_changes(text, start + 1, &decoded, changed, delimiter_changed);
    // This also covers a JSON document serialised inside a string.
    // Each unquoting step shortens the input.
    !decoded_changes.is_empty()
        && decoded_layer_matches(&decoded, &decoded_changes, forms, documents)
}

fn decoded_layer_matches(
    text: &str,
    changed: &[usize],
    forms: &[String],
    documents: &[serde_json::Value],
) -> bool {
    if matches_at_changed_bytes(text, changed, forms, documents) {
        return true;
    }
    if !text.contains('\\') {
        return false;
    }
    let bytes = text.as_bytes();
    let mut cursor = 0;
    while cursor < bytes.len() {
        let Some(rel) = text[cursor..].find('"') else {
            break;
        };
        let start = cursor + rel;
        match scan_json_string(bytes, start, changed) {
            JsonStringScan::Closed {
                end,
                has_backslash,
                first_changed_escaped_quote,
            } => {
                if has_backslash && touches_change(changed, start..end + 1) {
                    let delimiter_changed = touches_change(changed, start..start + 1)
                        || touches_change(changed, end..end + 1);
                    if check_json_string_span(
                        text,
                        start,
                        end,
                        changed,
                        forms,
                        documents,
                        delimiter_changed,
                    ) {
                        return true;
                    }
                    if !delimiter_changed
                        && let Some(esc_start) = first_changed_escaped_quote
                        && text[esc_start + 1..end].contains('\\')
                        && check_json_string_span(
                            text, esc_start, end, changed, forms, documents, true,
                        )
                    {
                        return true;
                    }
                }
                cursor = end;
            }
            JsonStringScan::Aborted(next_cursor) => {
                cursor = next_cursor;
            }
        }
    }
    false
}

fn matches_at_changed_bytes(
    text: &str,
    changed: &[usize],
    forms: &[String],
    documents: &[serde_json::Value],
) -> bool {
    if changed.is_empty() {
        return false;
    }
    forms.iter().filter(|form| !form.is_empty()).any(|form| {
        let mut remaining = text;
        let mut offset = 0;
        while let Some(start) = remaining.find(form.as_str()) {
            let found = offset + start;
            if touches_change(changed, found..found + form.len()) {
                return true;
            }
            let advance = start + form.chars().next().expect("nonempty form").len_utf8();
            offset += advance;
            remaining = &remaining[advance..];
        }
        false
    }) || document_spans(text, documents).any(|span| touches_change(changed, span))
}

/// Map the URL decoder's offsets through a JSON string that serde has
/// already validated, including escapes that form a UTF-16 surrogate pair.
fn json_string_changes(
    text: &str,
    mut source: usize,
    decoded: &str,
    changed: &[usize],
    delimiter_changed: bool,
) -> Vec<usize> {
    let bytes = text.as_bytes();
    let mut offsets = Vec::new();
    for (index, character) in decoded.char_indices() {
        let width = match bytes[source] {
            b'\\' if bytes[source + 1] == b'u' => 6 * character.len_utf16(),
            b'\\' => 2,
            _ => character.len_utf8(),
        };
        // A new quote delimiter can make an existing escape meaningful.
        // Plain characters still need evidence within their own span.
        if (delimiter_changed && bytes[source] == b'\\')
            || touches_change(changed, source..source + width)
        {
            offsets.push(index);
        }
        source += width;
    }
    offsets
}

fn encoded_secret(text: &str, values: &[String], documents: &[serde_json::Value]) -> RecordMask {
    use std::borrow::Cow;

    if !text.contains(['%', '+']) {
        return RecordMask::Unchanged;
    }
    let forms = stream_forms(values);
    let mut layer = Cow::Borrowed(text);
    for depth in 0..=8 {
        // A plus uncovered by the last percent pass can still be a form
        // separator. Check form spelling before advancing the percent layer.
        if layer.contains('+')
            && let Some((form, changed)) = decode_layer(&layer, true)
            && decoded_layer_matches(&form, &changed, &forms, documents)
        {
            return RecordMask::Secret;
        }
        if !layer.contains('%') {
            return RecordMask::Unchanged;
        }
        let Some((decoded, changed)) = decode_layer(&layer, false) else {
            return RecordMask::Unchanged;
        };
        if decoded_layer_matches(&decoded, &changed, &forms, documents) {
            return RecordMask::Secret;
        }
        if depth == 8 {
            return RecordMask::DecodeLimit;
        }
        layer = Cow::Owned(decoded);
    }
    unreachable!("the final decoding pass returns");
}

/// Mask every value in the strings of a JSON document, keys included. A
/// string that is itself a serialised document is masked as one, and a part
/// of the document equal to a registered value that is itself a JSON object
/// or array becomes the marker.
pub fn mask_json_strings(value: &mut serde_json::Value, values: &[String]) -> bool {
    mask_document(value, values, &registered_documents(values)) != RecordMask::Unchanged
}

/// The registered values that are JSON objects or arrays, decoded, so a
/// record holding one as structure rather than as text is still found.
fn registered_documents(values: &[String]) -> Vec<serde_json::Value> {
    values
        .iter()
        .filter(|value| {
            let trimmed = value.trim_start();
            trimmed.starts_with('{') || trimmed.starts_with('[')
        })
        .filter_map(|value| serde_json::from_str(value).ok())
        .collect()
}

/// Whether a name is one the product gives its own keys: an identifier
/// (`id`, `*_id`) or a slug (`slug`, `*_slug`). The name alone exempts
/// nothing. The store leaves its own columns of such a name unmasked, and an
/// answer keeps such a field only when the store confirms the value is one of
/// its keys ([`mask_answer`]), so a field of that name in what a tool, a
/// model or a person wrote is masked like any other.
pub fn is_key_field(name: &str) -> bool {
    name == "id" || name.ends_with("_id") || name == "slug" || name.ends_with("_slug")
}

/// The string values of an answer's key-named fields that hold a registered
/// value: the candidates [`mask_answer`] keeps when the store confirms they
/// are its keys. Strings that hold a document of their own are content, so
/// their fields are never candidates.
pub fn answer_key_candidates(answer: &serde_json::Value, values: &[String]) -> Vec<String> {
    let mut found = Vec::new();
    collect_key_candidates(answer, values, &mut found);
    found.sort_unstable();
    found.dedup();
    found
}

fn collect_key_candidates(value: &serde_json::Value, values: &[String], found: &mut Vec<String>) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, item) in map {
                match item {
                    serde_json::Value::String(text)
                        if is_key_field(key) && holds_any_form(text, values) =>
                    {
                        found.push(text.clone());
                    }
                    item => collect_key_candidates(item, values, found),
                }
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                collect_key_candidates(item, values, found);
            }
        }
        _ => {}
    }
}

/// Mask every value in a JSON answer the product gives, as
/// [`mask_record_text`] masks a record, except that a key-named field whose
/// string value is in `keys` — the product's own keys, as its store confirms
/// them — is left as it is, so the answer still names what it points at.
pub fn mask_answer(
    answer: &mut serde_json::Value,
    values: &[String],
    keys: &HashSet<String>,
) -> bool {
    if values.is_empty() {
        return false;
    }
    let documents = registered_documents(values);
    let changed = mask_answer_part(answer, values, &documents, keys);
    if holds_any_form(&without_keys(answer, keys).to_string(), values) {
        *answer = serde_json::Value::String(REDACTED_SECRET.to_owned());
        return true;
    }
    changed
}

fn mask_answer_part(
    value: &mut serde_json::Value,
    values: &[String],
    documents: &[serde_json::Value],
    keys: &HashSet<String>,
) -> bool {
    if documents.contains(value) {
        return mask_document(value, values, documents) != RecordMask::Unchanged;
    }
    let mut replaced = false;
    match value {
        serde_json::Value::Object(map) => {
            let entries = std::mem::take(map);
            for (mut key, mut item) in entries {
                if !is_kept_key(&key, &item, keys) {
                    replaced |= mask_record_text(&mut key, values);
                    replaced |= mask_answer_part(&mut item, values, documents, keys);
                }
                map.insert(key, item);
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                replaced |= mask_answer_part(item, values, documents, keys);
            }
        }
        other => replaced = mask_document(other, values, documents) != RecordMask::Unchanged,
    }
    replaced
}

/// Whether an answer's field is one of the product's keys that
/// [`mask_answer`] leaves as it is.
fn is_kept_key(name: &str, item: &serde_json::Value, keys: &HashSet<String>) -> bool {
    is_key_field(name) && item.as_str().is_some_and(|text| keys.contains(text))
}

/// The answer without the key fields [`mask_answer`] kept.
fn without_keys(value: &serde_json::Value, keys: &HashSet<String>) -> serde_json::Value {
    match value {
        serde_json::Value::Object(map) => serde_json::Value::Object(
            map.iter()
                .filter(|(key, item)| !is_kept_key(key, item, keys))
                .map(|(key, item)| (key.clone(), without_keys(item, keys)))
                .collect(),
        ),
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.iter().map(|item| without_keys(item, keys)).collect())
        }
        other => other.clone(),
    }
}

/// Whether `text` holds any value, plain or escaped, outside the markers
/// already in it.
fn holds_any_form(text: &str, values: &[String]) -> bool {
    values
        .iter()
        .filter(|value| !value.is_empty())
        .any(|value| {
            let encoded = serde_json::to_string(value).expect("secret text serialises");
            [value.as_str(), &encoded[1..encoded.len() - 1]]
                .into_iter()
                .any(|form| {
                    if form.contains(REDACTED_SECRET) {
                        text.contains(form)
                    } else {
                        text.split(REDACTED_SECRET).any(|part| part.contains(form))
                    }
                })
        })
}

fn mask_document(
    value: &mut serde_json::Value,
    values: &[String],
    documents: &[serde_json::Value],
) -> RecordMask {
    if (value.is_object() || value.is_array()) && documents.contains(value) {
        *value = serde_json::Value::String(REDACTED_SECRET.to_owned());
        return RecordMask::Secret;
    }
    let mut replaced = RecordMask::Unchanged;
    match value {
        serde_json::Value::String(text) => return mask_record_text_with_reason(text, values),
        serde_json::Value::Array(items) => {
            for item in items {
                replaced = replaced.merge(mask_document(item, values, documents));
            }
        }
        serde_json::Value::Object(map) => {
            let entries = std::mem::take(map);
            for (mut key, mut item) in entries {
                replaced = replaced.merge(mask_record_text_with_reason(&mut key, values));
                replaced = replaced.merge(mask_document(&mut item, values, documents));
                map.insert(key, item);
            }
        }
        serde_json::Value::Number(number) => {
            let digits = number.to_string();
            if values.iter().any(|value| digits.contains(value.as_str())) {
                *value = serde_json::Value::String(REDACTED_SECRET.to_owned());
                return RecordMask::Secret;
            }
        }
        serde_json::Value::Null | serde_json::Value::Bool(_) => {}
    }
    replaced
}

/// Where a JSON object or array that `text` ends inside begins, or the end of
/// `text` where it ends inside none.
pub fn unfinished_document(text: &str) -> usize {
    let mut from = 0;
    while let Some(opening) = text[from..].find(['{', '[']) {
        let start = from + opening;
        let mut documents =
            serde_json::Deserializer::from_str(&text[start..]).into_iter::<serde::de::IgnoredAny>();
        from = match documents.next() {
            Some(Err(error)) if error.is_eof() => return start,
            Some(Ok(_)) => start + documents.byte_offset(),
            _ => start + 1,
        };
    }
    text.len()
}

/// Holds back the end of a stream of text that could be the start of a
/// registered value, in its plain form or the escaped form it takes inside
/// JSON text, so a value split across two pieces is masked whole. Each piece
/// pushed returns the text that is safe to pass on now; `finish` returns what
/// is left when the stream ends or pauses.
#[derive(Debug, Default)]
pub struct StreamMasking {
    pending: String,
}

impl StreamMasking {
    /// Take the next piece of the stream and return what can be passed on.
    pub fn push(&mut self, piece: &str, values: &[String]) -> String {
        let forms = stream_forms(values);
        self.pending.push_str(piece);
        mask_text(&mut self.pending, &forms);
        let held = self.held_back_from(&forms);
        let rest = self.pending.split_off(held);
        std::mem::replace(&mut self.pending, rest)
    }

    /// Everything still held back, masked.
    pub fn finish(&mut self, values: &[String]) -> String {
        let mut rest = std::mem::take(&mut self.pending);
        mask_text(&mut rest, &stream_forms(values));
        rest
    }

    /// The byte index from which `pending` could still begin a value: the
    /// start of the longest ending that is a proper prefix of one.
    fn held_back_from(&self, forms: &[String]) -> usize {
        let text = self.pending.as_str();
        for (start, _) in text.char_indices() {
            let ending = &text[start..];
            if forms
                .iter()
                .any(|form| form.len() > ending.len() && form.starts_with(ending))
            {
                return start;
            }
        }
        text.len()
    }
}

/// Each value in its plain form and, where it differs, the escaped form it
/// takes inside JSON text, longest first so a form containing another is
/// masked whole.
fn stream_forms(values: &[String]) -> Vec<String> {
    let mut forms: Vec<String> = values
        .iter()
        .flat_map(|value| {
            let encoded = serde_json::to_string(value).expect("secret text serialises");
            [value.clone(), encoded[1..encoded.len() - 1].to_owned()]
        })
        .collect();
    forms.sort_unstable_by_key(|form| std::cmp::Reverse(form.len()));
    forms.dedup();
    forms
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bracket_in_a_finished_document_does_not_divide_it() {
        let document = r#"{ "key": "[" }"#;
        assert_eq!(unfinished_document(document), document.len());
        assert_eq!(unfinished_document(r#"{} then { "key": "["#), 8);
    }

    #[test]
    fn a_value_containing_another_is_masked_whole() {
        let set = RegisteredSecretValues::default();
        set.replace(vec!["abcd".into(), "xxabcdxx".into(), String::new()]);
        let mut text = "see xxabcdxx and abcd".to_string();
        assert!(set.mask(&mut text));
        assert_eq!(text, "see [REDACTED_SECRET] and [REDACTED_SECRET]");
    }

    #[test]
    fn a_value_shorter_than_four_characters_is_not_masked() {
        let set = RegisteredSecretValues::default();
        set.replace(vec!["a".into(), "éüß".into(), "1234".into()]);
        let mut text = "a PIN of 1234 for éüß".to_string();
        assert!(set.mask(&mut text));
        assert_eq!(text, "a PIN of [REDACTED_SECRET] for éüß");
    }

    #[test]
    fn a_value_announced_is_masked_until_a_later_reading_settles_it() {
        let set = RegisteredSecretValues::default();
        let (kept, changed) = (Uuid::new_v4(), Uuid::new_v4());
        let _ = set.begin_read().finish(vec![
            (kept, Some("kept-value".into())),
            (changed, Some("old-value".into())),
        ]);

        // A reading that began before the change was stored finishes during
        // it, and another after it: neither drops the announced value.
        let during = set.begin_read();
        let after = set.begin_read();
        let held = set.hold("new-value");
        let stale = || {
            vec![
                (kept, Some("kept-value".to_string())),
                (changed, Some("old-value".to_string())),
            ]
        };
        assert!(during.finish(stale()).contains(&"new-value".to_string()));
        drop(held);
        assert!(after.finish(stale()).contains(&"new-value".to_string()));

        // The next reading says what was stored: here the change was refused.
        let _ = set.begin_read().finish(stale());
        assert_eq!(*set.current(), ["kept-value", "old-value"]);
    }

    #[test]
    fn a_stored_value_stays_masked_while_its_secret_cannot_be_read_back() {
        let set = RegisteredSecretValues::default();
        let (rotated, created) = (Uuid::new_v4(), Uuid::new_v4());
        let _ = set
            .begin_read()
            .finish(vec![(rotated, Some("old-value".into()))]);
        set.hold("rotated-value").stored_as(rotated);
        set.hold("created-value").stored_as(created);
        for _ in 0..2 {
            let _ = set
                .begin_read()
                .finish(vec![(rotated, None), (created, None)]);
            for value in ["rotated-value", "created-value"] {
                assert!(set.current().contains(&value.to_string()), "{value}");
            }
        }

        // One read back, the other revoked.
        let _ = set
            .begin_read()
            .finish(vec![(rotated, Some("rotated-value".into()))]);
        assert_eq!(*set.current(), ["rotated-value"]);
    }

    #[test]
    fn a_value_only_an_overtaken_reading_read_stays_masked_until_its_secret_is_read() {
        let set = RegisteredSecretValues::default();
        let (unread, changed) = (Uuid::new_v4(), Uuid::new_v4());
        let _ = set
            .begin_read()
            .finish(vec![(changed, Some("first-value".into()))]);
        let (oldest, older) = (set.begin_read(), set.begin_read());
        let neither = || vec![(unread, None), (changed, None)];
        let _ = set.begin_read().finish(neither());
        let _ = older.finish(vec![
            (unread, Some("only-value".into())),
            (changed, Some("later-value".into())),
        ]);
        let _ = oldest.finish(vec![(changed, Some("first-value".into()))]);

        // Of two values read for one secret, the newer reading's is kept.
        for _ in 0..2 {
            let _ = set.begin_read().finish(neither());
            assert_eq!(*set.current(), ["later-value", "only-value"]);
        }

        // One read again, the other revoked.
        let _ = set
            .begin_read()
            .finish(vec![(unread, Some("next-value".into()))]);
        assert_eq!(*set.current(), ["next-value"]);
    }

    #[test]
    fn a_reading_overtaken_by_a_newer_one_does_not_put_the_old_set_back() {
        let set = RegisteredSecretValues::default();
        let id = Uuid::new_v4();
        let slow = set.begin_read();
        let held = set.hold("new-value");
        drop(held);
        let _ = set
            .begin_read()
            .finish(vec![(id, Some("new-value".into()))]);
        let _ = slow.finish(vec![(id, Some("old-value".into()))]);
        assert!(set.current().contains(&"new-value".to_string()));

        let _ = set
            .begin_read()
            .finish(vec![(id, Some("new-value".into()))]);
        assert_eq!(*set.current(), ["new-value"]);
    }

    #[test]
    fn a_secret_that_stops_being_readable_keeps_the_last_value_read() {
        let set = RegisteredSecretValues::default();
        let (id, never_read) = (Uuid::new_v4(), Uuid::new_v4());
        let _ = set
            .begin_read()
            .finish(vec![(id, Some("last-value".into())), (never_read, None)]);
        for _ in 0..2 {
            let _ = set
                .begin_read()
                .finish(vec![(id, None), (never_read, None)]);
            assert_eq!(*set.current(), ["last-value"]);
        }
        let _ = set.begin_read().finish(vec![(never_read, None)]);
        assert!(set.current().is_empty(), "a revoked secret leaves the set");
    }

    #[test]
    fn a_value_read_on_its_own_stays_masked_while_readings_leave_it_out() {
        let values = RegisteredSecretValues::default();
        let mail = Uuid::new_v4();
        assert_eq!(values.last_read(mail), None);
        let begun_before = values.begin_read();
        values.keep_read(mail, "correct horse");
        assert!(values.holds_any("a correct horse"));
        assert_eq!(values.last_read(mail).as_deref(), Some("correct horse"));
        // What such a reading knows of the secret is that it was not read.
        drop(begun_before.finish(vec![(mail, None)]));
        drop(values.begin_read().finish(vec![(mail, None)]));
        assert!(values.holds_any("a correct horse"));
        // Once the secret is gone, so is its value.
        drop(values.begin_read().finish(Vec::new()));
        assert!(!values.holds_any("a correct horse"));
    }

    #[test]
    fn a_value_read_on_its_own_outlasts_a_reading_that_found_the_one_before_it() {
        let values = RegisteredSecretValues::default();
        let mail = Uuid::new_v4();
        let begun_before = values.begin_read();
        values.keep_read(mail, "battery staple");
        drop(begun_before.finish(vec![(mail, Some("correct horse".into()))]));
        assert!(values.holds_any("a battery staple"));
        // A reading begun since has the newer value.
        drop(
            values
                .begin_read()
                .finish(vec![(mail, Some("a third value".into()))]),
        );
        assert!(values.holds_any("a third value"));
        assert!(!values.holds_any("a battery staple"));
    }

    #[test]
    fn a_fourth_character_that_ends_the_line_still_counts() {
        let values = RegisteredSecretValues::default();
        for secret in ["abc\n", "éü\r\n"] {
            assert!(is_long_enough_to_mask(secret));
            assert!(!values.covers(secret));
            values.replace(vec![secret.into()]);
            assert!(values.covers(secret));
            let mut text = format!("abc éü {secret}end");
            assert!(values.mask(&mut text));
            assert_eq!(text, "abc éü [REDACTED_SECRET]end");
        }
    }

    #[test]
    fn a_key_file_is_masked_with_and_without_its_line_ending() {
        let values = RegisteredSecretValues::default();
        assert!(!values.covers("a key of some lines\n"));
        values.replace(vec![
            "-----BEGIN KEY-----\nabcd\n-----END KEY-----\n".into(),
        ]);
        for ending in ["", "\n", "\r\n"] {
            let mut printed = format!("-----BEGIN KEY-----\nabcd\n-----END KEY-----{ending}");
            assert!(values.mask(&mut printed), "{ending:?}");
            assert!(!printed.contains("abcd"));
        }
    }

    #[test]
    fn the_escaped_form_inside_serialised_json_is_masked() {
        let set = RegisteredSecretValues::default();
        let secret = "line\"one\nline two";
        set.replace(vec![secret.into()]);
        let mut text = serde_json::json!({ "output": format!("key {secret} end") }).to_string();
        assert!(set.mask(&mut text));
        let parsed: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(parsed["output"], "key [REDACTED_SECRET] end");
    }

    /// Masking a document never leaves the value in it and never leaves it
    /// unparsable: a number holding the value, a part equal to it, the whole
    /// document equal to it, and the value across the document's own syntax
    /// each end as JSON holding only the marker where the value was.
    #[test]
    fn a_masked_document_holds_no_value_and_still_parses() {
        let set = RegisteredSecretValues::default();
        let cases: [(&str, &str, serde_json::Value); 4] = [
            (
                "73918264",
                r#"{"pin":73918264,"total_bytes":12}"#,
                serde_json::json!({"pin": REDACTED_SECRET, "total_bytes": 12}),
            ),
            (
                "73918264",
                r#"{"output":"PIN 73918264"}"#,
                serde_json::json!({"output": "PIN [REDACTED_SECRET]"}),
            ),
            (
                r#"{"kind":"created","id":"a"}"#,
                r#"{"kind": "created", "id": "a"}"#,
                serde_json::json!(REDACTED_SECRET),
            ),
            (
                r#"x","b"#,
                r#"{"a":"x","b":"y"}"#,
                serde_json::json!(REDACTED_SECRET),
            ),
        ];
        for (value, record, expected) in cases {
            set.replace(vec![value.into()]);
            let mut text = record.to_string();
            assert!(set.mask(&mut text), "{record} holds {value}");
            let parsed: serde_json::Value = serde_json::from_str(&text).unwrap();
            assert_eq!(parsed, expected, "{record}");
            assert!(!holds_any_form(&text, &[value.to_string()]));
        }
    }

    /// A string whose text looks like a document is masked as one, number
    /// included, and the outer record stays a document.
    #[test]
    fn a_string_holding_a_document_with_the_value_as_a_number_is_masked() {
        let set = RegisteredSecretValues::default();
        set.replace(vec!["73918264".into()]);
        let mut text = r#"{"description":"{\"pin\":73918264}"}"#.to_string();
        assert!(set.mask(&mut text));
        assert!(!text.contains("73918264"));
        let parsed: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert!(parsed["description"].is_string());
    }

    #[test]
    fn a_value_that_is_itself_a_document_is_masked_whole_or_within_one() {
        let set = RegisteredSecretValues::default();
        let value = r#"{"token":"verifier-json-84c2"}"#;
        set.replace(vec![value.into()]);

        let mut text = value.to_string();
        assert!(set.mask(&mut text));
        assert_eq!(text, format!("\"{REDACTED_SECRET}\""));

        let mut text = r#"{"meta": {"token": "verifier-json-84c2"}, "n": 1}"#.to_string();
        assert!(set.mask(&mut text));
        let parsed: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(parsed, serde_json::json!({"meta": REDACTED_SECRET, "n": 1}));

        let mut text = format!("key {value} end");
        assert!(set.mask(&mut text));
        assert_eq!(text, "key [REDACTED_SECRET] end");
    }

    #[test]
    fn plain_and_json_escaped_matches_keep_surrounding_text_with_other_encodings() {
        for (value, input, expected) in [
            (
                "fixture-token",
                "Line 1: x = a + b\nLine 2: token = fixture-token\nLine 3: done",
                "Line 1: x = a + b\nLine 2: token = [REDACTED_SECRET]\nLine 3: done",
            ),
            (
                "fixture-token",
                "Progress 100%25 complete; token fixture-token; UTF-8 %FF; done",
                "Progress 100%25 complete; token [REDACTED_SECRET]; UTF-8 %FF; done",
            ),
            (
                "fixture/é",
                "Progress %2525 + fixture/é done",
                "Progress %2525 + [REDACTED_SECRET] done",
            ),
            (
                r#"fixture-"quoted""#,
                r#"Progress %25 + fixture-\"quoted\" done"#,
                "Progress %25 + [REDACTED_SECRET] done",
            ),
            (
                r#"{"key":"fixture"}"#,
                r#"Progress 100%25 + {"key": "fixture"} done"#,
                "Progress 100%25 + [REDACTED_SECRET] done",
            ),
        ] {
            let values = &[value.to_owned()];
            let mut text = input.to_owned();
            assert_eq!(
                mask_record_text_with_reason(&mut text, values),
                RecordMask::Secret
            );
            assert_eq!(text, expected);

            let mut record = serde_json::json!({"value": input, "other": "kept"});
            assert!(mask_json_strings(&mut record, values));
            assert_eq!(
                record,
                serde_json::json!({"value": expected, "other": "kept"})
            );
        }
    }

    #[test]
    fn a_decoded_match_is_detected_alongside_an_already_visible_match() {
        for (secret, text) in [
            ("a/b", "a/b + %FF and a%252fb"),
            ("pass word", "pass word and pass%2Bword"),
            ("aba", "ab%61ba and aba"),
            ("é", "é plus %FF and %C3%A9"),
            (
                r#"{"key":"fixture"}"#,
                r#"{"key": "fixture"} and %7B%22key%22%3A%22fixture%22%7D"#,
            ),
        ] {
            let mut text = text.to_owned();
            assert!(mask_record_text(&mut text, &[secret.to_owned()]));
            assert_eq!(text, REDACTED_SECRET);
        }
    }

    #[test]
    fn records_mask_reformatted_json_inside_text_and_after_decoding() {
        let values = vec![r#"{"user":"fixture","pass":"password"}"#.to_owned()];
        for (input, expected) in [
            (
                r#"https://example.test/?key={ "pass": "password", "user": "fixture" }"#,
                "https://example.test/?key=[REDACTED_SECRET]",
            ),
            (
                "note: %7B%20%22pass%22%3A%22password%22%2C%22user%22%3A%22fixture%22%7D",
                REDACTED_SECRET,
            ),
        ] {
            let mut text = input.to_owned();
            assert_eq!(
                mask_record_text_with_reason(&mut text, &values),
                RecordMask::Secret
            );
            assert_eq!(text, expected);
        }
    }

    #[test]
    fn mixed_literal_and_encoded_secrets_are_removed_from_a_json_record() {
        let values = vec!["literal-canary".to_owned(), "last secret/value".to_owned()];
        let mut encoded = "last%2Bsecret%2Fvalue".to_owned();
        for _ in 0..7 {
            encoded = encoded.replace('%', "%25");
        }
        let mut record = serde_json::json!({
            "label": format!("literal-canary alongside {encoded}"),
            "other": "https://example.test/?q=a+b",
        });
        assert!(mask_json_strings(&mut record, &values));
        assert_eq!(record["label"], REDACTED_SECRET);
        assert_eq!(record["other"], "https://example.test/?q=a+b");
    }

    #[test]
    fn decoded_json_escapes_are_masked_in_values_keys_and_embedded_text() {
        for (secret, input) in [
            ("password", "%7B%22k%22%3A%22%5Cu0070assword%22%7D"),
            ("password", r#"url=/path?q={"k":"%255Cu0070assword"}"#),
            ("password", r#"url=/path?q={"%5Cu0070assword":"kept"}"#),
            ("a/b", r#"field=[ "a%5C/b" ]"#),
            ("key😀", r#"field=["key%5CuD83D%5CuDE00"]"#),
            ("password", r#"password and {"k":"%5Cu0070assword"}"#),
            ("password", r#"query=%22\u0070assword%22"#),
            ("password", r#"outer="{\"k\":\"%5C%5Cu0070assword\"}""#),
        ] {
            let values = [secret.to_owned()];
            let mut text = input.to_owned();
            assert_eq!(
                mask_record_text_with_reason(&mut text, &values),
                RecordMask::Secret
            );
            assert_eq!(text, REDACTED_SECRET, "{input}");
            let mut record = serde_json::json!({"output": input, "elapsed": 3});
            assert!(mask_json_strings(&mut record, &values));
            assert_eq!(
                record,
                serde_json::json!({"output": REDACTED_SECRET, "elapsed": 3})
            );
        }
    }

    #[test]
    fn unrelated_decoding_inside_a_json_string_keeps_plain_redaction_local() {
        let mut text = r#"note={"k":"password %25 and \n"} then done"#.to_owned();
        assert!(mask_record_text(&mut text, &["password".into()]));
        assert_eq!(
            text,
            r#"note={"k":"[REDACTED_SECRET] %25 and \n"} then done"#
        );
    }

    #[test]
    fn excessive_encoding_is_withheld_without_claiming_a_secret_matched() {
        let mut text = format!("unrelated%{}20", "25".repeat(12));
        assert_eq!(
            mask_record_text_with_reason(&mut text, &["fixture-secret".to_owned()]),
            RecordMask::DecodeLimit
        );
        assert_eq!(text, REDACTED_SECRET);
    }

    #[test]
    fn a_value_split_across_stream_pieces_is_masked_whole() {
        let values = vec!["verifier-canary-7F29".to_string()];
        let mut stream = StreamMasking::default();
        let mut passed = stream.push("key: verifier-canary-", &values);
        passed.push_str(&stream.push("7F29 done, verif", &values));
        passed.push_str(&stream.finish(&values));
        assert_eq!(passed, "key: [REDACTED_SECRET] done, verif");
    }

    /// Content is masked whatever its fields are called: a value under an
    /// identifier- or slug-named field, or inside an object under one, is
    /// masked like any other, and the record keeps its other fields.
    #[test]
    fn a_key_named_field_of_a_record_is_masked() {
        let set = RegisteredSecretValues::default();
        set.replace(vec!["vault-7Q2".into()]);
        let mut text = r#"{"output":"{\"secret_id\":\"vault-7Q2\",\"note\":\"ok\"}","session_id":"vault-7Q2","id":{"token":"vault-7Q2"},"slug":"x-vault-7Q2"}"#.to_string();
        assert!(set.mask(&mut text));
        let mut parsed: serde_json::Value = serde_json::from_str(&text).unwrap();
        let output: serde_json::Value =
            serde_json::from_str(parsed["output"].take().as_str().unwrap()).unwrap();
        assert_eq!(
            output,
            serde_json::json!({ "secret_id": REDACTED_SECRET, "note": "ok" })
        );
        assert_eq!(
            parsed,
            serde_json::json!({
                "output": null,
                "session_id": REDACTED_SECRET,
                "id": { "token": REDACTED_SECRET },
                "slug": "x-[REDACTED_SECRET]",
            })
        );
    }

    /// An answer keeps a key-named field only when its value is one of the
    /// keys given — the store's own — and masks the same name anywhere else,
    /// including in a tool's result inside the answer.
    #[test]
    fn an_answer_keeps_only_the_keys_it_is_given() {
        let values = vec!["7391".to_string()];
        let mut answer = serde_json::json!({
            "topics": [{ "id": "a-7391", "slug": "topic-7391", "name": "Topic 7391" }],
            "result": { "secret_id": "7391", "id": "b-7391" },
            "output": r#"{"slug":"topic-7391"}"#,
        });
        assert_eq!(
            answer_key_candidates(&answer, &values),
            vec![
                "7391".to_string(),
                "a-7391".into(),
                "b-7391".into(),
                "topic-7391".into()
            ]
        );
        let keys = HashSet::from(["a-7391".to_string(), "topic-7391".to_string()]);
        assert!(mask_answer(&mut answer, &values, &keys));
        assert_eq!(
            answer,
            serde_json::json!({
                "topics": [{ "id": "a-7391", "slug": "topic-7391", "name": "Topic [REDACTED_SECRET]" }],
                "result": { "secret_id": REDACTED_SECRET, "id": "b-[REDACTED_SECRET]" },
                "output": r#"{"slug":"topic-[REDACTED_SECRET]"}"#,
            })
        );
    }

    /// A value streamed in the escaped form it takes inside JSON text, split
    /// across pieces, is masked whole.
    #[test]
    fn an_escaped_value_split_across_stream_pieces_is_masked_whole() {
        let values = vec![r#"verifier-"quoted"-credential"#.to_string()];
        let mut stream = StreamMasking::default();
        let mut passed = stream.push(r#"{"key":"verifier-\"quoted"#, &values);
        passed.push_str(&stream.push(r#"\"-credential"}"#, &values));
        passed.push_str(&stream.finish(&values));
        assert_eq!(passed, r#"{"key":"[REDACTED_SECRET]"}"#);
    }

    #[test]
    fn json_keys_are_masked_as_well_as_values() {
        let values = vec!["hunter2".to_string()];
        let mut value = serde_json::json!({ "hunter2": ["a hunter2 b"] });
        assert!(mask_json_strings(&mut value, &values));
        assert_eq!(
            value,
            serde_json::json!({ "[REDACTED_SECRET]": ["a [REDACTED_SECRET] b"] })
        );
    }

    #[test]
    fn decoded_escaped_quote_inside_outer_json_string_still_masks_activated_escape() {
        let values = vec!["password".to_string()];
        let mut text = r#""abc\%22\u0070assword""#.to_string();
        assert_eq!(
            mask_record_text_with_reason(&mut text, &values),
            RecordMask::Secret
        );
        assert_eq!(text, REDACTED_SECRET);
    }

    #[test]
    fn large_escaped_json_tool_result_with_encodings_scans_linearly() {
        // Mirrors a large `[tool_result ... content="{...}"]` history line with
        // thousands of escaped quotes alongside `%` and `+` characters.
        let mut inner = String::with_capacity(200_000);
        inner.push_str(r#"{"note":"testing"#);
        for i in 0..3_000 {
            if i % 50 == 0 {
                inner.push_str(r#"","k":"a+b %20 val"#);
            } else {
                inner.push_str(r#"","k":"some text val"#);
            }
        }
        inner.push_str(r#""}"#);
        let escaped = serde_json::to_string(&inner).unwrap();
        let mut text = format!("[tool_result tool_use_id=c1 content={escaped}]");
        let secrets = vec!["sk-live-never-present-token-9999".to_string()];

        let started = std::time::Instant::now();
        assert!(!mask_record_text(&mut text, &secrets));
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "linear scan should finish promptly even in debug builds (took {:?})",
            started.elapsed()
        );
    }

    #[test]
    fn embedded_document_scan_skips_non_matching_nested_objects_and_still_catches_nested_secrets() {
        let secret_obj = r#"{"token":"nested-secret"}"#.to_string();
        let secret_arr = "[1,2,3]".to_string();
        let values = vec![secret_obj.clone(), secret_arr];

        let mut large_clean = String::from("prefix ");
        large_clean.push('[');
        for i in 0..500 {
            if i > 0 {
                large_clean.push(',');
            }
            large_clean.push_str(r#"{"a":{"b":1}}"#);
        }
        large_clean.push(']');
        let started = std::time::Instant::now();
        assert!(!mask_record_text(&mut large_clean, &values));
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "nested non-matching JSON should skip cleanly (took {:?})",
            started.elapsed()
        );

        let mut nested = r#"outer {"wrap": {"token": "nested-secret"}, "ok": true}"#.to_string();
        assert!(mask_record_text(&mut nested, &values));
        assert_eq!(nested, r#"outer {"wrap": [REDACTED_SECRET], "ok": true}"#);

        let mut in_string = r#"outer {"s": "val [1, 2, 3] end"}"#.to_string();
        assert!(mask_record_text(&mut in_string, &values));
        assert_eq!(in_string, r#"outer {"s": "val [REDACTED_SECRET] end"}"#);

        let mut in_key = r#"prefix {"[1, 2, 3]":true}"#.to_string();
        assert!(mask_record_text(&mut in_key, &values));
        assert_eq!(in_key, r#"prefix {"[REDACTED_SECRET]":true}"#);

        let mut in_nested_key = r#"prefix {"outer": {"[1, 2, 3]": true}}"#.to_string();
        assert!(mask_record_text(&mut in_nested_key, &values));
        assert_eq!(
            in_nested_key,
            r#"prefix {"outer": {"[REDACTED_SECRET]": true}}"#
        );

        let mut dup_key_arr = r#"prefix {"x":[1, 2, 3],"x":false}"#.to_string();
        assert!(mask_record_text(&mut dup_key_arr, &values));
        assert_eq!(dup_key_arr, r#"prefix {"x":[REDACTED_SECRET],"x":false}"#);

        let mut dup_key_obj =
            r#"prefix {"outer":{"x":{"token": "nested-secret"},"x":false}}"#.to_string();
        assert!(mask_record_text(&mut dup_key_obj, &values));
        assert_eq!(
            dup_key_obj,
            r#"prefix {"outer":{"x":[REDACTED_SECRET],"x":false}}"#
        );

        let mut dup_key_str = r#"prefix {"x":"val [1, 2, 3]","x":false}"#.to_string();
        assert!(mask_record_text(&mut dup_key_str, &values));
        assert_eq!(
            dup_key_str,
            r#"prefix {"x":"val [REDACTED_SECRET]","x":false}"#
        );

        let mut dup_key_nested_key = r#"prefix {"x":{"[1, 2, 3]":true},"x":false}"#.to_string();
        assert!(mask_record_text(&mut dup_key_nested_key, &values));
        assert_eq!(
            dup_key_nested_key,
            r#"prefix {"x":{"[REDACTED_SECRET]":true},"x":false}"#
        );
    }
}
