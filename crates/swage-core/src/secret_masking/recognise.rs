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
pub(super) fn literal_forms<'a>(values: &'a [String]) -> Vec<Cow<'a, str>> {
    let mut forms = Vec::new();
    for value in values.iter().filter(|value| !value.is_empty()) {
        let mut add = |form: Cow<'a, str>| {
            if form.contains(['\\', '"']) || form.chars().any(char::is_control) {
                let quoted = serde_json::to_string(form.as_ref()).expect("secret text serialises");
                forms.push(Cow::Owned(quoted[1..quoted.len() - 1].to_owned()));
            }
            forms.push(form);
        };
        add(Cow::Borrowed(value.as_str()));
        super::shell::spellings(value, |form| add(Cow::Owned(form)));
    }
    forms.sort_unstable_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    forms.dedup();
    forms
}

/// The longest suffix that could still grow into a registered value.
pub(super) fn unfinished_literal(text: &str, forms: &[Cow<'_, str>]) -> usize {
    let longest = forms.first().map_or(0, |form| form.len());
    let from = text.ceil_char_boundary(text.len().saturating_sub(longest.saturating_sub(1)));
    for (index, _) in text[from..].char_indices() {
        let start = from + index;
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

/// An escaped JSON fragment in prose may lack the outer pair of quotes.
/// Supply the delimiters for serde and map any matching document back to
/// the original spelling. An ordinary quote ends one such fragment.
pub(super) fn escaped_documents(
    text: &str,
    documents: &[serde_json::Value],
    spans: &mut Vec<Range<usize>>,
) {
    if !text.contains(r#"\""#) || !text.contains(['{', '[']) {
        return;
    }
    let mut base = 0;
    for line in text.split_inclusive('\n') {
        let body = line.trim_end_matches(['\r', '\n']);
        let quoted = format!("\"{body}\"");
        let mut from = 0;
        while from < body.len() {
            let Candidate::Complete { source, value } = json::<String>(&quoted, from) else {
                break;
            };
            from = source.end - 1;
            if !value.contains(['{', '[']) || !quoted[source.clone()].contains('\\') {
                continue;
            }
            let mut characters = json_characters(&quoted, source, &value).peekable();
            for span in super::document_spans(&value, documents) {
                while characters
                    .next_if(|(offset, _)| *offset < span.start)
                    .is_some()
                {}
                let Some((_, first)) = characters.peek() else {
                    break;
                };
                let start = first.start;
                let mut end = start;
                while let Some((_, range)) = characters.next_if(|(offset, _)| *offset < span.end) {
                    end = range.end;
                }
                spans.push(base + start - 1..base + end - 1);
            }
        }
        base += line.len();
    }
}
