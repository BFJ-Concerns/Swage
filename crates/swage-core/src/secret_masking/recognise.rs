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

/// One layer of JSON string escapes, including fragments in command output.
/// An escape is at most a UTF-16 surrogate pair. Give serde just that
/// bounded candidate with synthetic delimiters so unrelated quotes, lines
/// and invalid escapes cannot change which characters it accepts.
pub(super) struct JsonLayer {
    pub text: String,
    pub incomplete: Option<usize>,
    shell_quoted: bool,
    // Decoded end offset and cumulative bytes removed, one per escape.
    ends: Vec<(usize, usize)>,
}

impl JsonLayer {
    pub fn read(input: &str) -> Option<Self> {
        let mut start = input.find('\\')?;
        let mut text = String::with_capacity(input.len());
        let mut ends = Vec::new();
        let mut copied = 0;
        let mut incomplete = None;
        loop {
            let rest = &input[start..];
            let mut candidate = [b'"'; 14];
            let mut next = start + 1;
            for width in [2, 6, 12] {
                if rest.len() < width {
                    // Ask serde about the open token, without a closing
                    // delimiter that could be mistaken for part of it.
                    candidate[1..=rest.len()].copy_from_slice(rest.as_bytes());
                    if serde_json::from_slice::<char>(&candidate[..=rest.len()])
                        .is_err_and(|error| error.is_eof())
                    {
                        incomplete.get_or_insert(start);
                    }
                    break;
                }
                candidate[1..=width].copy_from_slice(&rest.as_bytes()[..width]);
                if let Ok(ch) = serde_json::from_slice::<char>(&candidate[..width + 2]) {
                    text.push_str(&input[copied..start]);
                    text.push(ch);
                    next = start + width;
                    copied = next;
                    ends.push((text.len(), copied - text.len()));
                    break;
                }
                if !rest.starts_with(r"\u") {
                    break;
                }
            }
            let Some(index) = input[next..].find('\\') else {
                break;
            };
            start = next + index;
        }
        if ends.is_empty() && incomplete.is_none() {
            return None;
        }
        text.push_str(&input[copied..]);
        Some(Self {
            text,
            incomplete,
            shell_quoted: false,
            ends,
        })
    }

    /// Bash %q can quote a JSON string before a command prints it.
    /// Keep this interpretation separate from ordinary JSON decoding:
    /// shell escapes for spaces and punctuation must come off together
    /// with the extra backslashes around the inner JSON escapes.
    pub fn decodings(self, input: &str) -> impl Iterator<Item = Self> {
        let changed = !self.ends.is_empty();
        changed
            .then_some(self)
            .into_iter()
            .chain(Self::shell_quoted_json(input))
    }

    fn shell_quoted_json(input: &str) -> Option<Self> {
        // An inner JSON escape always has a doubled backslash. With
        // only escaped quotes and backslashes, serde already does this.
        if !input.contains(r"\\") {
            return None;
        }
        let mut chars = input.char_indices().peekable();
        let mut text = String::with_capacity(input.len());
        let mut ends = Vec::new();
        let mut shell_only = false;
        while let Some((_, ch)) = chars.next() {
            if ch == '\\'
                && let Some((at, escaped)) = chars
                    .next_if(|&(_, c)| super::shell::word_escape(c, text.ends_with(['=', ':'])))
            {
                shell_only |= !matches!(escaped, '\\' | '"');
                text.push(escaped);
                ends.push((text.len(), at + escaped.len_utf8() - text.len()));
            } else {
                text.push(ch);
            }
        }
        shell_only.then_some(Self {
            text,
            incomplete: None,
            shell_quoted: true,
            ends,
        })
    }

    pub fn source(&self, span: Range<usize>) -> Option<Range<usize>> {
        // An unrelated escape elsewhere on the line is no reason to
        // reinterpret public prose as a shell-quoted JSON value.
        if self.shell_quoted && !self.text[span.clone()].contains('\\') {
            return None;
        }
        Some(self.offset(span.start)..self.offset(span.end))
    }

    pub fn offset(&self, at: usize) -> usize {
        source_offset(&self.ends, at)
    }
}

/// JSON and percent escapes shorten the source. The last escape ending
/// at or before this boundary supplies the cumulative difference.
pub(super) fn source_offset(ends: &[(usize, usize)], at: usize) -> usize {
    let prior = ends.partition_point(|&(end, _)| end <= at);
    at + ends[..prior].last().map_or(0, |&(_, extra)| extra)
}
