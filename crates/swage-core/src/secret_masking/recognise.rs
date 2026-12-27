//! A recogniser reads at a byte boundary in the original input. A record
//! can use the decoded value immediately. A stream must keep the source of
//! an incomplete candidate intact so it can try again with the next piece.

use std::borrow::Cow;
use std::ops::Range;

use serde::Deserialize;

pub(super) enum Candidate<T> {
    Complete { source: Range<usize>, value: T },
    Incomplete { from: usize },
    Invalid,
}

/// The caller has located a possible opening delimiter. Serde decides
/// both what the token means and exactly where it ends, even in prose.
pub(super) fn json<'a, T: Deserialize<'a>>(text: &'a str, start: usize) -> Candidate<T> {
    let mut parser = serde_json::Deserializer::from_str(&text[start..]).into_iter::<T>();
    match parser.next() {
        Some(Ok(value)) => Candidate::Complete {
            source: start..start + parser.byte_offset(),
            value,
        },
        Some(Err(error)) if error.is_eof() => Candidate::Incomplete { from: start },
        _ => Candidate::Invalid,
    }
}

/// Pair each decoded character with the bytes it came from. Only called
/// on a string already decoded by serde. A Unicode escape occupies six
/// source bytes per UTF-16 unit, including both halves of a surrogate pair.
pub(super) fn json_characters<'a>(
    text: &'a str,
    source: Range<usize>,
    decoded: &'a str,
) -> impl Iterator<Item = (usize, Range<usize>)> + 'a {
    let mut at = source.start + 1;
    decoded.char_indices().map(move |(offset, ch)| {
        let start = at;
        let rest = &text[start..source.end];
        at += if rest.starts_with(r"\u") {
            6 * ch.len_utf16()
        } else if rest.starts_with('\\') {
            2
        } else {
            ch.len_utf8()
        };
        (offset, start..at)
    })
}

/// Where a JSON object or array that `text` ends inside begins, or the end of
/// `text` where it ends inside none.
pub fn unfinished_document(text: &str) -> usize {
    let mut from = 0;
    while let Some(opening) = text[from..].find(['{', '[']) {
        let start = from + opening;
        from = match json::<serde::de::IgnoredAny>(text, start) {
            Candidate::Complete { source, .. } => source.end,
            Candidate::Incomplete { from } => return from,
            Candidate::Invalid => start + 1,
        };
    }
    text.len()
}

/// The spellings matched verbatim, longest first. A stream must hold
/// prefixes of exactly the spellings a complete record would mask.
pub(super) fn literal_forms(values: &[String]) -> Vec<Cow<'_, str>> {
    let mut forms = Vec::new();
    for value in values.iter().filter(|value| !value.is_empty()) {
        forms.push(Cow::Borrowed(value.as_str()));
        let quoted = serde_json::to_string(value).expect("secret text serialises");
        let escaped = &quoted[1..quoted.len() - 1];
        if escaped != value {
            forms.push(Cow::Owned(escaped.to_owned()));
        }
    }
    forms.sort_unstable_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    forms.dedup();
    forms
}

/// The longest suffix that could still grow into a registered value.
pub(super) fn unfinished_literal(text: &str, forms: &[Cow<'_, str>]) -> usize {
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
