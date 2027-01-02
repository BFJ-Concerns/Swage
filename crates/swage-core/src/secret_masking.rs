//! Masking of registered secret values.
//!
//! A value registered as a secret is replaced by [`REDACTED_SECRET`] wherever
//! the gateway records or forwards text that could carry it. The set of values
//! is held in one shared [`RegisteredSecretValues`]: the secret store refreshes
//! it whenever it reads the values from their backends, and every writer of a
//! durable record masks through it, so a value reaches no record however it
//! came in.

mod cut;
mod open_document;
mod recognise;
mod shell;
mod stream;

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, RwLock, RwLockReadGuard};

use uuid::Uuid;

pub use cut::{mask_passage, value_across, whole_characters};
pub use recognise::unfinished_document;
use recognise::{Candidate, literal_forms};
pub use stream::StreamMasking;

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
    /// Told whenever `current` becomes another set.
    changes: tokio::sync::watch::Sender<()>,
    /// The last value read for each secret, by the newest reading to have
    /// read one, among the secrets the newest finished reading named and those
    /// a reading it overtook has read since.
    last_read: HashMap<Uuid, ReadValue>,
    /// Values announced by a change that no reading has yet caught up with.
    held: Vec<HeldValue>,
    /// Values a program or a page has been given. What was given one can go
    /// on printing it whatever has become of the secret since.
    given: HashSet<String>,
    /// A program can write new values before it says that it has. Count
    /// overlapping requests so the first answer cannot end the last watch.
    renewing: HashMap<RenewingFile, usize>,
    /// The secrets whose value could not be read when it was last asked for
    /// on its own.
    unread: HashSet<Uuid>,
    /// Counts the readings begun and the changes settled, to order them.
    clock: u64,
    /// When the newest finished reading began.
    newest_read: u64,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq)]
struct RenewingFile {
    path: PathBuf,
    fields: &'static [&'static str],
}

/// A file whose values can change until a program answers.
#[must_use = "keep this until the program finishes renewing its credentials"]
pub struct RenewingSecretFile {
    values: RegisteredSecretValues,
    file: RenewingFile,
}

impl Drop for RenewingSecretFile {
    fn drop(&mut self) {
        let mut set = self.values.write();
        if let Some(count) = set.renewing.get_mut(&self.file) {
            *count -= 1;
            if *count == 0 {
                set.renewing.remove(&self.file);
            }
        }
    }
}

impl RegisteredSet {
    /// Mask `values` from now on, and no others. Returns whether the set
    /// changed.
    fn set_current(&mut self, values: Vec<String>) -> bool {
        let values = masked_values(values);
        if *self.current != values {
            self.current = Arc::new(values);
            self.changes.send_replace(());
            return true;
        }
        false
    }

    /// Whether the value kept for `secret` is from a reading begun after `began`.
    fn read_since(&self, secret: Uuid, began: u64) -> bool {
        self.last_read
            .get(&secret)
            .is_some_and(|last| last.began > began)
    }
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
        if !set.set_current(values) {
            set.changes.send_replace(());
        }
        if set.renewing.is_empty() {
            return Arc::clone(&set.current);
        }
        drop(set);
        self.values.current()
    }
}

/// One reading of a single secret, from
/// [`RegisteredSecretValues::begin_read_of`]. What it says of the secret stands
/// unless a value given or read since says otherwise: the secret can have been
/// given another place to be read from meanwhile.
#[must_use = "a reading changes the set only when its outcome is told"]
pub struct SecretValueRead {
    values: RegisteredSecretValues,
    secret: Uuid,
    began: u64,
}

impl SecretValueRead {
    /// Mask `value`, which was read for the secret. It stays while readings of
    /// every value name the secret and read nothing for it.
    pub fn found(self, value: &str) {
        let mut set = self.values.write();
        let newly_read = !set.read_since(self.secret, self.began);
        if newly_read {
            let read = ReadValue {
                value: value.to_owned(),
                began: self.began,
            };
            set.last_read.insert(self.secret, read);
            set.unread.remove(&self.secret);
        }
        let mut values = set.current.as_ref().clone();
        values.push(value.to_owned());
        if !set.set_current(values) && newly_read {
            set.changes.send_replace(());
        }
    }

    /// Take note that the secret could not be read, until it is. What was last
    /// read for it stays masked.
    pub fn failed(self) {
        let mut set = self.values.write();
        if !set.read_since(self.secret, self.began) {
            set.unread.insert(self.secret);
        }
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
    pub fn value(&self) -> &str {
        &self.value
    }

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
        set.set_current(values);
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

    /// Open a reading of `secret` on its own, before it is read.
    pub fn begin_read_of(&self, secret: Uuid) -> SecretValueRead {
        let mut set = self.write();
        set.clock += 1;
        SecretValueRead {
            values: self.clone(),
            secret,
            began: set.clock,
        }
    }

    /// Mask `value`, which `secret` has just been given, in place of the value
    /// last read for it. It stays while readings of every value name the
    /// secret and read nothing for it.
    pub fn keep_read(&self, secret: Uuid, value: &str) {
        self.begin_read_of(secret).found(value);
    }

    /// Mask `value` from now until this process ends: it is about to be given
    /// to something that can print it later, when its secret may have been
    /// revoked, removed or given another value.
    pub fn keep_given(&self, value: &str) {
        let mut set = self.write();
        if !set.given.insert(value.to_owned()) {
            return;
        }
        let mut values = set.current.as_ref().clone();
        values.push(value.to_owned());
        set.set_current(values);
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
        set.set_current(values);
        HeldSecretValue {
            values: self.clone(),
            value: value.to_owned(),
            secret: None,
        }
    }

    /// Keep each value a program writes at these JSON pointers hidden,
    /// including values it has since replaced. A missing file or a partial
    /// rewrite leaves every earlier value in place.
    pub fn keep_json_fields(&self, bytes: &[u8], fields: &[&str]) {
        let Ok(document) = serde_json::from_slice::<serde_json::Value>(bytes) else {
            return;
        };
        for field in fields {
            if let Some(value) = document.pointer(field).and_then(serde_json::Value::as_str)
                && !value.is_empty()
            {
                self.keep_given(value);
            }
        }
    }

    /// While the program can renew its credentials, read them at the point
    /// of masking. A notification or a poll can arrive after the first use.
    pub fn renewing_json_fields(
        &self,
        path: PathBuf,
        fields: &'static [&'static str],
    ) -> RenewingSecretFile {
        let file = RenewingFile { path, fields };
        *self.write().renewing.entry(file.clone()).or_default() += 1;
        RenewingSecretFile {
            values: self.clone(),
            file,
        }
    }

    fn for_masking(&self) -> RwLockReadGuard<'_, RegisteredSet> {
        let read = || self.set.read().unwrap_or_else(|poison| poison.into_inner());
        let set = read();
        if set.renewing.is_empty() {
            return set;
        }
        // Live streams and record writers need a synchronous snapshot.
        // Never hold the registry lock over a file read.
        let files: Vec<_> = set.renewing.keys().cloned().collect();
        drop(set);
        for file in files {
            if let Ok(bytes) = std::fs::read(file.path) {
                self.keep_json_fields(&bytes, file.fields);
            }
        }
        read()
    }

    /// The values as they stand, longest first.
    pub fn current(&self) -> Arc<Vec<String>> {
        Arc::clone(&self.for_masking().current)
    }

    /// Whether the set masks `value`, or `value` is too short to be masked.
    pub fn covers(&self, value: &str) -> bool {
        let current = self.current();
        masked_values(vec![value.to_owned()])
            .iter()
            .all(|value| current.contains(value))
    }

    /// Told whenever what is masked changes or a reading settles, so a waiter
    /// can check again both what is masked and which logins have been read.
    pub fn changes(&self) -> tokio::sync::watch::Receiver<()> {
        self.write().changes.subscribe()
    }

    /// Use the current set for a synchronous operation that must finish
    /// before a replacement can take effect. The operation must not re-enter
    /// the registry.
    pub fn with_current<T>(&self, use_values: impl FnOnce(&[String]) -> T) -> T {
        use_values(&self.for_masking().current)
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
/// value's plain form, shell quoting, JSON, URL percent encoding and form
/// encoding. A match needing URL decoding withholds the field as a whole,
/// as does a field still encoded after the decoding limit.
pub fn mask_record_text(text: &mut String, values: &[String]) -> bool {
    mask_record_text_with_reason(text, values) != RecordMask::Unchanged
}

/// Mask record text, distinguishing a match from a fail-closed decode limit.
pub fn mask_record_text_with_reason(text: &mut String, values: &[String]) -> RecordMask {
    Matcher::new(values).record(text)
}

/// Reuse the same spellings and parsed documents across an entire answer.
struct Matcher<'a> {
    values: Cow<'a, [String]>,
    search: std::cell::OnceCell<Option<aho_corasick::AhoCorasick>>,
    scanned: std::cell::Cell<usize>,
    forms: Vec<Cow<'a, str>>,
    documents: Vec<serde_json::Value>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum Scope {
    Field,
    #[default]
    Fragment,
}

impl<'a> Matcher<'a> {
    fn new(values: &'a [String]) -> Self {
        Self {
            values: Cow::Borrowed(values),
            search: Default::default(),
            scanned: Default::default(),
            forms: literal_forms(values),
            documents: registered_documents(values),
        }
    }

    /// A short token costs less to search directly. Build one index
    /// when repeated scans across the fields would exceed 64 KiB. If
    /// the patterns exceed the index size limit, keep searching directly.
    fn any_match(
        &self,
        text: &str,
        mut accept: impl FnMut(std::ops::Range<usize>) -> bool,
    ) -> bool {
        let scans = self
            .scanned
            .get()
            .saturating_add(text.len().saturating_mul(self.forms.len()));
        self.scanned.set(scans);
        if scans >= 64 * 1024
            && let Some(search) = self.search.get_or_init(|| {
                aho_corasick::AhoCorasick::new(self.forms.iter().map(|form| form.as_bytes())).ok()
            })
        {
            return search
                .find_overlapping_iter(text)
                .any(|m| accept(m.range()));
        }
        self.forms.iter().any(|form| {
            let mut offset = 0;
            while let Some(start) = text[offset..].find(form.as_ref()) {
                let found = offset + start;
                if accept(found..found + form.len()) {
                    return true;
                }
                offset = found + form.chars().next().expect("nonempty spelling").len_utf8();
            }
            false
        })
    }

    fn record(&self, text: &mut String) -> RecordMask {
        if self.values.is_empty() || text.is_empty() {
            return RecordMask::Unchanged;
        }

        let trimmed = text.trim_start();
        if (trimmed.starts_with('{') || trimmed.starts_with('['))
            && let Ok(ParsedDocument {
                value: mut document,
                overwritten,
            }) = serde_json::from_str::<ParsedDocument>(text)
        {
            let mut changed = self.document(&mut document);
            // The source still contains earlier members of repeated keys.
            // If one needs masking, write out the effective document even
            // when its surviving members are all public.
            // A literal can also span JSON syntax or be a boolean or null.
            if !overwritten.is_empty() && self.holds(text) {
                changed = RecordMask::Secret;
            }
            for mut discarded in overwritten {
                if changed == RecordMask::Secret {
                    break;
                }
                changed = changed.merge(self.document(&mut discarded));
            }
            if self.holds(&document.to_string()) {
                *text = serde_json::Value::String(REDACTED_SECRET.to_owned()).to_string();
                return RecordMask::Secret;
            }
            if changed != RecordMask::Unchanged {
                *text = document.to_string();
            }
            return changed;
        }
        self.mask_spans(text, Scope::Field)
    }

    fn mask_spans(&self, text: &mut String, scope: Scope) -> RecordMask {
        let mut spans = Vec::new();
        let encoded = self.matches(text, &mut spans, 0, scope);
        if encoded == RecordMask::Secret {
            *text = REDACTED_SECRET.to_owned();
            return RecordMask::Secret;
        }
        if encoded == RecordMask::DecodeLimit {
            let found = self.holds(text) || document_spans(text, &self.documents).next().is_some();
            *text = REDACTED_SECRET.to_owned();
            return if found {
                RecordMask::Secret
            } else {
                RecordMask::DecodeLimit
            };
        }
        if spans.is_empty() {
            return RecordMask::Unchanged;
        }
        // Decide every match against the original text. A shorter replacement
        // could otherwise destroy the evidence for the longer one. Copy each
        // public passage once, even when there are thousands of matches.
        spans.sort_unstable_by_key(|span| span.start);
        let mut output = String::with_capacity(text.len());
        let mut copied = 0;
        for span in spans {
            if span.start >= copied {
                output.push_str(&text[copied..span.start]);
                output.push_str(REDACTED_SECRET);
            }
            copied = copied.max(span.end);
        }
        output.push_str(&text[copied..]);
        *text = output;
        RecordMask::Secret
    }

    /// Keep direct matches local, even in an embedded JSON string. Each
    /// decoding step maps matches back to their original source bytes.
    fn matches(
        &self,
        text: &str,
        spans: &mut Vec<std::ops::Range<usize>>,
        depth: usize,
        scope: Scope,
    ) -> RecordMask {
        if scope == Scope::Field {
            let encoded = encoded_secret(text, self, depth);
            if encoded != RecordMask::Unchanged {
                return encoded;
            }
        } else if depth <= MAX_LAYERS {
            // Provider fragments have no field boundaries. Map each match
            // through the URL layer just as we do through JSON below.
            for layer in decoded_layers(text) {
                if depth == MAX_LAYERS && !layer.ends.is_empty() {
                    return RecordMask::DecodeLimit;
                }
                let mut nested = Vec::new();
                let found = self.matches(&layer.text, &mut nested, depth + 1, scope);
                if found != RecordMask::Unchanged {
                    return found;
                }
                spans.extend(nested.into_iter().filter_map(|span| {
                    touches_change(&layer.changed, span.clone())
                        .then(|| layer.offset(span.start)..layer.offset(span.end))
                }));
            }
        }
        spans.extend(document_spans(text, &self.documents));
        self.any_match(text, |span| {
            spans.push(span);
            false
        });
        if depth < MAX_LAYERS
            && let Some(json) = recognise::JsonLayer::read(text)
        {
            for layer in json.decodings(text) {
                let mut nested = Vec::new();
                let result = self.matches(&layer.text, &mut nested, depth + 1, scope);
                if result != RecordMask::Unchanged {
                    return result;
                }
                spans.extend(nested.into_iter().filter_map(|span| layer.source(span)));
            }
        }
        RecordMask::Unchanged
    }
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
            if let Candidate::Complete {
                source,
                value: parsed,
            } = recognise::json::<ParsedDocument>(self.text, start)
            {
                let end = source.end;
                let has_nested = has_nested_document_match(
                    &parsed.value,
                    &parsed.overwritten,
                    self.secrets,
                    self.may_embed_in_string,
                );
                if matches_document(&parsed.value, self.secrets) {
                    self.cursor = if has_nested { start + 1 } else { end };
                    return Some(source);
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
        if matches_document(node, secrets) {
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
struct UrlLayer {
    text: String,
    changed: Vec<usize>,
    // Decoded end offsets and cumulative bytes removed by percent escapes.
    ends: Vec<(usize, usize)>,
}

impl UrlLayer {
    fn offset(&self, at: usize) -> usize {
        recognise::source_offset(&self.ends, at)
    }
}

fn decode_layer(text: &str, form: bool) -> Option<UrlLayer> {
    use percent_encoding::percent_decode;

    let mut bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut changed = Vec::new();
    let mut ends = Vec::new();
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
                ends.push((decoded.len(), (ends.len() + 1) * 2));
                bytes = &rest[2..];
            }
            _ => {
                let count = 1 + rest
                    .iter()
                    .position(|&b| b == b'%' || (form && b == b'+'))
                    .unwrap_or(rest.len());
                decoded.extend_from_slice(&bytes[..count]);
                bytes = &bytes[count..];
            }
        }
    }
    if changed.is_empty() {
        return None;
    }
    match String::from_utf8(decoded) {
        Ok(text) => Some(UrlLayer {
            text,
            changed,
            ends,
        }),
        Err(error) => {
            // A decoded byte can be invalid UTF-8. Keep scanning after it,
            // and keep match offsets aligned with the replacement character.
            let mut text = String::new();
            let mut offsets = Vec::new();
            let mut consumed = 0;
            let mut mapped = Vec::new();
            let mut escapes = ends.into_iter().peekable();
            let mut extra = 0;
            let mut changed = changed.into_iter().peekable();
            for chunk in error.as_bytes().utf8_chunks() {
                let valid_end = consumed + chunk.valid().len();
                while let Some(index) = changed.next_if(|index| *index < valid_end) {
                    offsets.push(text.len() + index - consumed);
                }
                while let Some((end, _)) = escapes.next_if(|&(end, _)| end <= valid_end) {
                    extra += 2;
                    mapped.push((text.len() + end - consumed, extra));
                }
                text.push_str(chunk.valid());
                consumed = valid_end + chunk.invalid().len();
                if !chunk.invalid().is_empty() {
                    while changed.next_if(|index| *index < consumed).is_some() {}
                    offsets.push(text.len());
                    text.push(char::REPLACEMENT_CHARACTER);
                    // Each invalid byte came from a three-byte %XX escape.
                    while escapes.next_if(|&(end, _)| end <= consumed).is_some() {}
                    extra += 3 * (chunk.invalid().len() - 1);
                    mapped.push((text.len(), extra));
                }
            }
            Some(UrlLayer {
                text,
                changed: offsets,
                ends: mapped,
            })
        }
    }
}

fn touches_change(changed: &[usize], span: std::ops::Range<usize>) -> bool {
    changed
        .get(changed.partition_point(|index| *index < span.start))
        .is_some_and(|index| *index < span.end)
}

fn decoded_layer_matches(
    text: &str,
    changed: &[usize],
    matcher: &Matcher,
    depth: usize,
) -> RecordMask {
    if matches_at_changed_bytes(text, changed, matcher) {
        return RecordMask::Secret;
    }
    if !text.contains('\\') {
        return RecordMask::Unchanged;
    }
    // URL decoding may expose a JSON escape in an unquoted field or
    // beside other quoted text. Only matches touching a changed byte
    // justify withholding the whole field.
    if depth < MAX_LAYERS
        && let Some(json) = recognise::JsonLayer::read(text)
    {
        for layer in json.decodings(text) {
            let mut spans = Vec::new();
            let found = matcher.matches(&layer.text, &mut spans, depth + 1, Scope::Field);
            if found != RecordMask::Unchanged {
                return found;
            }
            if spans
                .into_iter()
                .filter_map(|span| layer.source(span))
                .any(|span| touches_change(changed, span))
            {
                return RecordMask::Secret;
            }
        }
    }
    // Only a new quote can activate an escape outside the bytes
    // that changed. Otherwise the mapped matches above are complete.
    if !changed.iter().any(|&at| text.as_bytes()[at] == b'"') {
        return RecordMask::Unchanged;
    }
    let mut result = RecordMask::Unchanged;
    let mut cursor = 0;
    while let Some(rel) = text[cursor..].find('"') {
        let start = cursor + rel;
        let (source, decoded) = match recognise::json::<String>(text, start) {
            Candidate::Complete { source, value } => (source, value),
            Candidate::Incomplete { .. } => break,
            Candidate::Invalid => {
                cursor = start + 1;
                continue;
            }
        };
        // The closing quote may open another string. Every escaped quote
        // inside opens only a suffix, so visit the body just once.
        cursor = source.end - 1;
        if !text[source.clone()].contains('\\') || !touches_change(changed, source.clone()) {
            continue;
        }
        let delimiter_changed = touches_change(changed, start..start + 1)
            || touches_change(changed, cursor..cursor + 1);
        let mut offsets = Vec::new();
        let mut activated = None;
        for (offset, span) in recognise::json_characters(text, source, &decoded) {
            // A new delimiter makes escapes meaningful. Plain characters
            // still need evidence within their own source span.
            let spelling = &text[span.clone()];
            if (delimiter_changed && spelling.starts_with('\\'))
                || touches_change(changed, span.clone())
            {
                offsets.push(offset);
            }
            if !delimiter_changed
                && activated.is_none()
                && spelling == r#"\""#
                && touches_change(changed, span.start + 1..span.end)
            {
                activated = Some(span.start + 1);
            }
        }
        if !offsets.is_empty() {
            result = result.merge(decoded_layer_matches(&decoded, &offsets, matcher, depth));
            if depth < MAX_LAYERS {
                result = result.merge(encoded_secret(&decoded, matcher, depth + 1));
            }
            if result == RecordMask::Secret {
                return result;
            }
        }
        // A quote introduced by decoding can itself open a string. Only
        // its first occurrence matters, since later ones open suffixes.
        if let Some(quote) = activated {
            cursor = quote;
        }
    }
    result
}

fn matches_at_changed_bytes(text: &str, changed: &[usize], matcher: &Matcher) -> bool {
    if changed.is_empty() {
        return false;
    }
    matcher.any_match(text, |span| touches_change(changed, span))
        || document_spans(text, &matcher.documents).any(|span| touches_change(changed, span))
}

const MAX_LAYERS: usize = 8;

/// Keep the percent and form interpretations separate: a literal plus
/// may be a space while one uncovered later still means a plus.
fn decoded_layers(text: &str) -> impl Iterator<Item = UrlLayer> + '_ {
    [false, true].into_iter().filter_map(move |form| {
        text.contains(if form { '+' } else { '%' })
            .then(|| decode_layer(text, form))
            .flatten()
    })
}

fn encoded_secret(text: &str, matcher: &Matcher, depth: usize) -> RecordMask {
    let mut result = RecordMask::Unchanged;
    for UrlLayer {
        text: decoded,
        changed,
        ..
    } in decoded_layers(text)
    {
        let found = decoded_layer_matches(&decoded, &changed, matcher, depth);
        if found == RecordMask::Secret {
            return found;
        }
        if depth == MAX_LAYERS {
            if text.contains('%') && decode_layer(text, false).is_some() {
                result = RecordMask::DecodeLimit;
            }
            continue;
        }
        result = result.merge(found);
        // A plus already present was handled by this layer's form pass.
        // Only newly uncovered pluses or percent escapes need another.
        if decoded.contains('%')
            || changed
                .iter()
                .any(|&offset| decoded.as_bytes().get(offset) == Some(&b'+'))
        {
            result = result.merge(encoded_secret(&decoded, matcher, depth + 1));
        }
        if result == RecordMask::Secret {
            break;
        }
    }
    result
}

fn matches_document(value: &serde_json::Value, secrets: &[serde_json::Value]) -> bool {
    (value.is_object() || value.is_array())
        && secrets.iter().any(|secret| equivalent(value, secret))
}

/// A structured secret may arrive with just its keys or strings encoded.
/// Compare leaves so that URL escapes for quotes stay inside their field.
fn equivalent(value: &serde_json::Value, secret: &serde_json::Value) -> bool {
    use serde_json::Value;
    match (value, secret) {
        (Value::String(left), Value::String(right)) => same_text(left, right, 0),
        (Value::Array(left), Value::Array(right)) => {
            left.len() == right.len() && left.iter().zip(right).all(|(a, b)| equivalent(a, b))
        }
        (Value::Object(left), Value::Object(right)) => {
            if left.len() != right.len() {
                return false;
            }
            let mut decoded_keys = HashSet::new();
            left.iter().all(|(key, item)| {
                if let Some(other) = right.get(key) {
                    return equivalent(item, other);
                }
                key.contains(['%', '+'])
                    && right.iter().any(|(name, other)| {
                        !left.contains_key(name)
                            && same_text(key, name, 0)
                            && equivalent(item, other)
                            && decoded_keys.insert(name)
                    })
            })
        }
        _ => value == secret,
    }
}

fn same_text(text: &str, secret: &str, depth: usize) -> bool {
    if text == secret {
        return true;
    }
    if depth > MAX_LAYERS {
        return false;
    }
    decoded_layers(text).any(|UrlLayer { text: next, .. }| {
        same_text(&next, secret, depth + 1)
            || (next.contains('\\')
                && serde_json::from_str::<String>(&format!("\"{next}\""))
                    .is_ok_and(|decoded| same_text(&decoded, secret, depth + 1)))
    })
}

/// Mask every value in the strings of a JSON document, keys included. A
/// string that is itself a serialised document is masked as one, and a part
/// of the document equal to a registered value that is itself a JSON object
/// or array becomes the marker.
pub fn mask_json_strings(value: &mut serde_json::Value, values: &[String]) -> bool {
    Matcher::new(values).document(value) != RecordMask::Unchanged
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
    collect_key_candidates(answer, &Matcher::new(values), &mut found);
    found.sort_unstable();
    found.dedup();
    found
}

fn collect_key_candidates(value: &serde_json::Value, matcher: &Matcher, found: &mut Vec<String>) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, item) in map {
                match item {
                    serde_json::Value::String(text) if is_key_field(key) && matcher.holds(text) => {
                        found.push(text.clone());
                    }
                    item => collect_key_candidates(item, matcher, found),
                }
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                collect_key_candidates(item, matcher, found);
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
    let matcher = Matcher::new(values);
    let changed = mask_answer_part(answer, &matcher, keys);
    let serialised = if keys.is_empty() {
        answer.to_string()
    } else {
        without_keys(answer, keys).to_string()
    };
    if matcher.holds(&serialised) {
        *answer = serde_json::Value::String(REDACTED_SECRET.to_owned());
        return true;
    }
    changed
}

fn mask_answer_part(
    value: &mut serde_json::Value,
    matcher: &Matcher,
    keys: &HashSet<String>,
) -> bool {
    if matches_document(value, &matcher.documents) {
        *value = serde_json::Value::String(REDACTED_SECRET.into());
        return true;
    }
    let mut replaced = false;
    match value {
        serde_json::Value::Object(map) => {
            let entries = std::mem::take(map);
            for (mut key, mut item) in entries {
                if !is_kept_key(&key, &item, keys) {
                    replaced |= matcher.record(&mut key) != RecordMask::Unchanged;
                    replaced |= mask_answer_part(&mut item, matcher, keys);
                }
                map.insert(key, item);
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                replaced |= mask_answer_part(item, matcher, keys);
            }
        }
        other => replaced = matcher.document(other) != RecordMask::Unchanged,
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

impl Matcher<'_> {
    /// Whether `text` holds any value, plain or escaped, outside the markers
    /// already in it.
    fn holds(&self, text: &str) -> bool {
        self.forms
            .iter()
            .any(|form| form.contains(REDACTED_SECRET) && text.contains(form.as_ref()))
            || text
                .split(REDACTED_SECRET)
                .any(|part| self.any_match(part, |_| true))
    }

    fn document(&self, value: &mut serde_json::Value) -> RecordMask {
        if matches_document(value, &self.documents) {
            *value = serde_json::Value::String(REDACTED_SECRET.to_owned());
            return RecordMask::Secret;
        }
        let mut replaced = RecordMask::Unchanged;
        match value {
            serde_json::Value::String(text) => return self.record(text),
            serde_json::Value::Array(items) => {
                for item in items {
                    replaced = replaced.merge(self.document(item));
                }
            }
            serde_json::Value::Object(map) => {
                let entries = std::mem::take(map);
                for (mut key, mut item) in entries {
                    replaced = replaced.merge(self.record(&mut key));
                    replaced = replaced.merge(self.document(&mut item));
                    map.insert(key, item);
                }
            }
            serde_json::Value::Number(number) => {
                let digits = number.to_string();
                if self
                    .values
                    .iter()
                    .any(|value| digits.contains(value.as_str()))
                {
                    *value = serde_json::Value::String(REDACTED_SECRET.to_owned());
                    return RecordMask::Secret;
                }
            }
            serde_json::Value::Null | serde_json::Value::Bool(_) => {}
        }
        replaced
    }
}

#[cfg(test)]
mod tests {
    use super::coverage::check_boundaries;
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
        check_boundaries(&text, &set.current());
        assert!(set.mask(&mut text));
        assert_eq!(text, "see [REDACTED_SECRET] and [REDACTED_SECRET]");
    }

    #[test]
    fn a_value_shorter_than_four_characters_is_not_masked() {
        let set = RegisteredSecretValues::default();
        set.replace(vec!["a".into(), "éüß".into(), "1234".into()]);
        let mut text = "a PIN of 1234 for éüß".to_string();
        check_boundaries(&text, &set.current());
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
        check_boundaries(&text, &set.current());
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
            check_boundaries(&text, &set.current());
            assert!(set.mask(&mut text), "{record} holds {value}");
            let parsed: serde_json::Value = serde_json::from_str(&text).unwrap();
            assert_eq!(parsed, expected, "{record}");
            assert!(!Matcher::new(&[value.to_string()]).holds(&text));
        }
    }

    /// A string whose text looks like a document is masked as one, number
    /// included, and the outer record stays a document.
    #[test]
    fn a_string_holding_a_document_with_the_value_as_a_number_is_masked() {
        let set = RegisteredSecretValues::default();
        set.replace(vec!["73918264".into()]);
        let mut text = r#"{"description":"{\"pin\":73918264}"}"#.to_string();
        check_boundaries(&text, &set.current());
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
        check_boundaries(&text, &set.current());
        assert!(set.mask(&mut text));
        assert_eq!(text, format!("\"{REDACTED_SECRET}\""));

        let mut text = r#"{"meta": {"token": "verifier-json-84c2"}, "n": 1}"#.to_string();
        check_boundaries(&text, &set.current());
        assert!(set.mask(&mut text));
        let parsed: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(parsed, serde_json::json!({"meta": REDACTED_SECRET, "n": 1}));

        let mut text = format!("key {value} end");
        check_boundaries(&text, &set.current());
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
            check_boundaries(&text, values);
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
            check_boundaries(&text, &[secret.into()]);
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
            check_boundaries(&text, &values);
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
        check_boundaries(&record.to_string(), &values);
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
            check_boundaries(&text, &values);
            assert_eq!(
                mask_record_text_with_reason(&mut text, &values),
                RecordMask::Secret
            );
            assert_eq!(text, REDACTED_SECRET, "{input}");
            let mut record = serde_json::json!({"output": input, "elapsed": 3});
            check_boundaries(&record.to_string(), &values);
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
        check_boundaries(&text, &["password".into()]);
        assert!(mask_record_text(&mut text, &["password".into()]));
        assert_eq!(
            text,
            r#"note={"k":"[REDACTED_SECRET] %25 and \n"} then done"#
        );
    }

    #[test]
    fn excessive_encoding_is_withheld_without_claiming_a_secret_matched() {
        let mut text = format!("unrelated%{}20", "25".repeat(12));
        check_boundaries(&text, &["fixture-secret".into()]);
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
        let pieces = ["key: verifier-canary-", "7F29 done, verif"];
        check_boundaries(&pieces.concat(), &values);
        let mut passed = stream.push(pieces[0], &values);
        passed.push_str(&stream.push(pieces[1], &values));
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
        check_boundaries(&text, &set.current());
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
        check_boundaries(&answer.to_string(), &values);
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
        check_boundaries(r#"{"key":"verifier-\"quoted\"-credential"}"#, &values);
        let mut passed = stream.push(r#"{"key":"verifier-\"quoted"#, &values);
        passed.push_str(&stream.push(r#"\"-credential"}"#, &values));
        passed.push_str(&stream.finish(&values));
        assert_eq!(passed, r#"{"key":"[REDACTED_SECRET]"}"#);
    }

    #[test]
    fn json_keys_are_masked_as_well_as_values() {
        let values = vec!["hunter2".to_string()];
        let mut value = serde_json::json!({ "hunter2": ["a hunter2 b"] });
        check_boundaries(&value.to_string(), &values);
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
        check_boundaries(&text, &values);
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

        check_boundaries(
            r#"[tool_result tool_use_id=c1 content="{\"note\":\"testing\",\"k\":\"a+b %20 val\",\"k\":\"some text val\"}"]"#,
            &secrets,
        );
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

        check_boundaries(r#"prefix [{"a":{"b":1}},{"a":{"b":1}}]"#, &values);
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
        check_boundaries(&nested, &values);
        assert!(mask_record_text(&mut nested, &values));
        assert_eq!(nested, r#"outer {"wrap": [REDACTED_SECRET], "ok": true}"#);

        let mut in_string = r#"outer {"s": "val [1, 2, 3] end"}"#.to_string();
        check_boundaries(&in_string, &values);
        assert!(mask_record_text(&mut in_string, &values));
        assert_eq!(in_string, r#"outer {"s": "val [REDACTED_SECRET] end"}"#);

        let mut in_key = r#"prefix {"[1, 2, 3]":true}"#.to_string();
        check_boundaries(&in_key, &values);
        assert!(mask_record_text(&mut in_key, &values));
        assert_eq!(in_key, r#"prefix {"[REDACTED_SECRET]":true}"#);

        let mut in_nested_key = r#"prefix {"outer": {"[1, 2, 3]": true}}"#.to_string();
        check_boundaries(&in_nested_key, &values);
        assert!(mask_record_text(&mut in_nested_key, &values));
        assert_eq!(
            in_nested_key,
            r#"prefix {"outer": {"[REDACTED_SECRET]": true}}"#
        );

        let mut dup_key_arr = r#"prefix {"x":[1, 2, 3],"x":false}"#.to_string();
        check_boundaries(&dup_key_arr, &values);
        assert!(mask_record_text(&mut dup_key_arr, &values));
        assert_eq!(dup_key_arr, r#"prefix {"x":[REDACTED_SECRET],"x":false}"#);

        let mut dup_key_obj =
            r#"prefix {"outer":{"x":{"token": "nested-secret"},"x":false}}"#.to_string();
        check_boundaries(&dup_key_obj, &values);
        assert!(mask_record_text(&mut dup_key_obj, &values));
        assert_eq!(
            dup_key_obj,
            r#"prefix {"outer":{"x":[REDACTED_SECRET],"x":false}}"#
        );

        let mut dup_key_str = r#"prefix {"x":"val [1, 2, 3]","x":false}"#.to_string();
        check_boundaries(&dup_key_str, &values);
        assert!(mask_record_text(&mut dup_key_str, &values));
        assert_eq!(
            dup_key_str,
            r#"prefix {"x":"val [REDACTED_SECRET]","x":false}"#
        );

        let mut dup_key_nested_key = r#"prefix {"x":{"[1, 2, 3]":true},"x":false}"#.to_string();
        check_boundaries(&dup_key_nested_key, &values);
        assert!(mask_record_text(&mut dup_key_nested_key, &values));
        assert_eq!(
            dup_key_nested_key,
            r#"prefix {"x":{"[REDACTED_SECRET]":true},"x":false}"#
        );
    }
}

#[cfg(test)]
mod coverage;
