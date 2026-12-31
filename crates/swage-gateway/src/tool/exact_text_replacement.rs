//! Replace a passage where it stands in a text, exactly as it was quoted.
//!
//! Line endings are the one thing a passage need not match. A model writes
//! plain ones whatever the text it read holds, so a passage of several lines
//! is found in a text with Windows line endings too, and one copied out of
//! such a text is found where the endings are plain. What takes its place is
//! written with the endings that stood there. Only a replacement that differs
//! from its passage in nothing else changes them.

use std::borrow::Cow;
use std::ops::Range;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum ReplacementError {
    Missing,
    Ambiguous(usize),
}

/// Replace a passage only when it occurs at exactly one position.
/// Overlapping occurrences count too: `aa` in `aaa` names two positions.
/// An empty passage cannot identify a replacement position.
pub(super) fn replace_exact_text(
    content: &str,
    old: &str,
    new: &str,
) -> Result<String, ReplacementError> {
    match places(content, old, true).as_slice() {
        [] => Err(ReplacementError::Missing),
        [place] => Ok(replace_at(content, std::slice::from_ref(place), old, new)),
        several => Err(ReplacementError::Ambiguous(several.len())),
    }
}

/// Replace a passage wherever it occurs, each occurrence starting after the
/// one before it ends. Gives the text and how many there were.
pub(super) fn replace_every_text(
    content: &str,
    old: &str,
    new: &str,
) -> Result<(String, usize), ReplacementError> {
    let places = places(content, old, false);
    if places.is_empty() {
        return Err(ReplacementError::Missing);
    }
    Ok((replace_at(content, &places, old, new), places.len()))
}

/// `text` with every line ending a plain one.
pub(super) fn plain_line_endings(text: &str) -> Cow<'_, str> {
    if text.contains("\r\n") {
        Cow::Owned(text.replace("\r\n", "\n"))
    } else {
        Cow::Borrowed(text)
    }
}

/// `new` with the line endings of the part of `content` it takes the place
/// of, one for one, the last of them serving for any further line. A part on
/// a single line gives the ending of the line it is on, and a text of one
/// line, which has none to keep, takes those `new` gives.
pub(super) fn in_the_endings_of(content: &str, place: &Range<usize>, new: &str) -> String {
    if let Some(new) = alike_anywhere(content, new) {
        return new.into_owned();
    }
    let new = plain_line_endings(new);
    let mut there = line_endings(&content[place.clone()]);
    let mut ending = there
        .next()
        .or_else(|| line_endings(&content[place.end..]).next())
        .or_else(|| line_endings(&content[..place.start]).next_back())
        .unwrap_or("\n");
    let mut written = String::with_capacity(new.len());
    for line in new.split_inclusive('\n') {
        let Some(text) = line.strip_suffix('\n') else {
            written.push_str(line);
            break;
        };
        written.push_str(text);
        written.push_str(ending);
        ending = there.next().unwrap_or(ending);
    }
    written
}

/// `new` as it is written wherever in `content` it goes, unless its line
/// endings depend on the place.
fn alike_anywhere<'a>(content: &str, new: &'a str) -> Option<Cow<'a, str>> {
    if !new.contains('\n') || !content.contains('\n') {
        Some(Cow::Borrowed(new))
    } else if !content.contains("\r\n") {
        Some(plain_line_endings(new))
    } else {
        None
    }
}

fn line_endings(text: &str) -> impl DoubleEndedIterator<Item = &'static str> + '_ {
    text.match_indices('\n').map(move |(at, _)| {
        if text[..at].ends_with('\r') {
            "\r\n"
        } else {
            "\n"
        }
    })
}

/// Where `old` stands in `content`, in order, whatever either's lines end in.
fn places(content: &str, old: &str, overlapping: bool) -> Vec<Range<usize>> {
    // A passage that stops at a carriage return can be half a line ending,
    // which is there only while the endings are left as they are.
    if old.ends_with('\r') {
        return occurrences(content, old, overlapping);
    }
    let found = occurrences(
        &plain_line_endings(content),
        &plain_line_endings(old),
        overlapping,
    );
    // Where the carriage returns taken out of `content` stood, as places in
    // what was left. One counts towards every place behind it.
    let taken_out: Vec<usize> = content
        .match_indices("\r\n")
        .enumerate()
        .map(|(before, (at, _))| at - before)
        .collect();
    let in_content = |at: usize| at + taken_out.partition_point(|taken| *taken < at);
    found
        .into_iter()
        .map(|place| in_content(place.start)..in_content(place.end))
        .collect()
}

fn occurrences(text: &str, passage: &str, overlapping: bool) -> Vec<Range<usize>> {
    let Some(first) = passage.chars().next() else {
        return Vec::new();
    };
    let step = if overlapping {
        first.len_utf8()
    } else {
        passage.len()
    };
    let mut found = Vec::new();
    let mut from = 0;
    while let Some(at) = text[from..].find(passage) {
        let start = from + at;
        found.push(start..start + passage.len());
        from = start + step;
    }
    found
}

fn replace_at(content: &str, places: &[Range<usize>], old: &str, new: &str) -> String {
    let changes_only_endings = old != new && plain_line_endings(old) == plain_line_endings(new);
    let alike = if changes_only_endings {
        Some(Cow::Borrowed(new))
    } else {
        alike_anywhere(content, new)
    };
    let mut replaced = String::with_capacity(content.len());
    let mut from = 0;
    for place in places {
        replaced.push_str(&content[from..place.start]);
        match &alike {
            Some(new) => replaced.push_str(new),
            None => replaced.push_str(&in_the_endings_of(content, place, new)),
        }
        from = place.end;
    }
    replaced.push_str(&content[from..]);
    replaced
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replaces_a_unique_passage() {
        assert_eq!(
            replace_exact_text("café 🌱 fin", "🌱", "sapling"),
            Ok("café sapling fin".to_owned())
        );
    }

    #[test]
    fn refuses_a_missing_passage() {
        assert_eq!(
            replace_exact_text("alpha", "beta", "gamma"),
            Err(ReplacementError::Missing)
        );
        assert_eq!(
            replace_exact_text("alpha", "", "gamma"),
            Err(ReplacementError::Missing)
        );
    }

    #[test]
    fn refuses_overlapping_occurrences() {
        assert_eq!(
            replace_exact_text("aaa", "aa", "b"),
            Err(ReplacementError::Ambiguous(2))
        );
    }

    #[test]
    fn refuses_repeated_occurrences() {
        assert_eq!(
            replace_exact_text("aa aa aa", "aa", "b"),
            Err(ReplacementError::Ambiguous(3))
        );
    }

    /// Plain line endings find a passage whatever the text's own are, and
    /// every line of the text ends as it did.
    #[test]
    fn a_passage_of_several_lines_keeps_the_endings_it_had() {
        assert_eq!(
            replace_exact_text("é\r\none\r\ntwo\r\nthree\r\n", "one\ntwo\n", "1\n2\n2b\n"),
            Ok("é\r\n1\r\n2\r\n2b\r\nthree\r\n".to_owned())
        );
        // One for one where they are mixed.
        assert_eq!(
            replace_exact_text("a\nb\r\nc\nd\r\n", "b\nc\nd", "B\nC\nD"),
            Ok("a\nB\r\nC\nD\r\n".to_owned())
        );
        // A line added within one takes that line's ending.
        assert_eq!(
            replace_exact_text("a\nb c\r\nd\n", " ", "\n"),
            Ok("a\nb\r\nc\r\nd\n".to_owned())
        );
        // Copied from a text with Windows endings into one without.
        assert_eq!(
            replace_exact_text("a\nb\nc", "a\r\nb", "A\r\nB"),
            Ok("A\nB\nc".to_owned())
        );
        // A line break is a whole one.
        assert_eq!(
            replace_exact_text("a\r\nb", "\n", " "),
            Ok("a b".to_owned())
        );
    }

    #[test]
    fn a_passage_in_two_places_is_refused_however_their_lines_end() {
        assert_eq!(
            replace_exact_text("a\r\nb\na\nb", "a\nb", "c"),
            Err(ReplacementError::Ambiguous(2))
        );
        assert_eq!(
            replace_exact_text("a\r\nb\na\nb", "a\r\nb", "c"),
            Err(ReplacementError::Ambiguous(2))
        );
        assert_eq!(
            replace_every_text("a\r\nb\na\nb", "a\r\nb", "c"),
            Ok(("c\nc".to_owned(), 2))
        );
    }

    /// Whichever side of an edit gives Windows endings or plain ones, a
    /// change of words leaves the text's own endings alone.
    #[test]
    fn a_change_of_words_changes_no_line_ending() {
        for old in ["a\r\nb", "a\nb"] {
            for new in ["A\nB", "A\r\nB"] {
                assert_eq!(
                    replace_exact_text("a\r\nb\r\n", old, new),
                    Ok("A\r\nB\r\n".to_owned())
                );
                assert_eq!(
                    replace_exact_text("a\nb\n", old, new),
                    Ok("A\nB\n".to_owned())
                );
                assert_eq!(
                    replace_every_text("a\r\nb\na\nb\r\n", old, new),
                    Ok(("A\r\nB\nA\nB\r\n".to_owned(), 2))
                );
            }
        }
        // Nor does an edit that changes nothing.
        assert_eq!(
            replace_exact_text("a\r\nb\r\n", "a\nb", "a\nb"),
            Ok("a\r\nb\r\n".to_owned())
        );
        // On a single line of a text with either, and of one with none.
        assert_eq!(
            replace_exact_text("a\nb\n", "a", "a\r\nc"),
            Ok("a\nc\nb\n".to_owned())
        );
        assert_eq!(
            replace_exact_text("a", "a", "a\r\nc"),
            Ok("a\r\nc".to_owned())
        );
    }

    #[test]
    fn line_endings_can_be_changed_by_giving_them() {
        assert_eq!(
            replace_every_text("a\r\nb\r\n", "\r\n", "\n"),
            Ok(("a\nb\n".to_owned(), 2))
        );
        assert_eq!(
            replace_exact_text("a\nb", "a\nb", "a\r\nb"),
            Ok("a\r\nb".to_owned())
        );
        // Lines that end as wanted already stay so.
        assert_eq!(
            replace_every_text("a\r\nb\nc", "\n", "\r\n"),
            Ok(("a\r\nb\r\nc".to_owned(), 2))
        );
        // By taking the carriage returns out.
        assert_eq!(
            replace_every_text("a\r\nb\r\n", "\r", ""),
            Ok(("a\nb\n".to_owned(), 2))
        );
        assert_eq!(
            replace_exact_text("a\r\nb\r\n", "\r", ""),
            Err(ReplacementError::Ambiguous(2))
        );
    }

    #[test]
    fn every_occurrence_is_replaced_once() {
        assert_eq!(
            replace_every_text("a\r\n\r\n\r\n\r\nb", "\n\n", "\n"),
            Ok(("a\r\n\r\nb".to_owned(), 2))
        );
        assert_eq!(
            replace_every_text("a", "b", "c"),
            Err(ReplacementError::Missing)
        );
    }
}
