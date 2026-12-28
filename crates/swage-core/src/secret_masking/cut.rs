//! Text that is shown in part. A value is found by reading all of it, so a
//! piece of one, left at the edge of a cut, would pass every later masking.

use std::ops::Range;

use super::{Matcher, RecordMask, Scope};

/// The place in `text` of the registered values that a cut `at` falls
/// inside, and nothing where a cut there parts none. Values that overlap are
/// one place. Neither edge of a place is inside a value.
///
/// Text that goes on after its end (`goes_on`) can stop inside a value that
/// only the rest would show. The end of `text` is then taken for a value's
/// beginning wherever it could be one.
pub fn value_across(
    text: &str,
    at: usize,
    goes_on: bool,
    values: &[String],
) -> Option<Range<usize>> {
    if values.is_empty() || text.is_empty() {
        return None;
    }
    let matcher = Matcher::new(values);
    let mut spans = Vec::new();
    if matcher.matches(text, &mut spans, 0, Scope::Fragment) != RecordMask::Unchanged {
        // Encoded too deeply to say where anything in it is.
        return Some(0..text.len());
    }
    let unfinished = if goes_on {
        matcher.prefix_start(text, 0)
    } else {
        text.len()
    };
    if unfinished < text.len() {
        spans.push(unfinished..text.len());
    }
    spans.sort_unstable_by_key(|span| span.start);
    let mut place: Option<Range<usize>> = None;
    for span in spans {
        match &mut place {
            Some(place) if span.start < place.end => place.end = place.end.max(span.end),
            Some(place) if place.end >= at => break,
            _ => place = Some(span),
        }
    }
    place.filter(|place| {
        place.start < at && (at < place.end || (at == text.len() && unfinished < text.len()))
    })
}

/// `bytes` without the beginning of a character that their end splits. Decoded
/// with it, the end is no longer the beginning of any value.
pub fn whole_characters(bytes: &[u8]) -> &[u8] {
    let Some(followed_by) = bytes
        .iter()
        .rev()
        .take(3)
        .position(|byte| byte & 0b1100_0000 != 0b1000_0000)
    else {
        return bytes;
    };
    let begins = bytes.len() - 1 - followed_by;
    let width = match bytes[begins] {
        0xC2..=0xDF => 2,
        0xE0..=0xEF => 3,
        0xF0..=0xF4 => 4,
        _ => 1,
    };
    &bytes[..if width > followed_by + 1 {
        begins
    } else {
        bytes.len()
    }]
}

/// Mask every value in `text`, a passage for a reader, leaving all that
/// stands around each. A field of a record is withheld whole where a value in
/// it is URL-encoded ([`super::mask_record_text`]); here that value alone is.
pub fn mask_passage(text: &mut String, values: &[String]) -> bool {
    if values.is_empty() || text.is_empty() {
        return false;
    }
    Matcher::new(values).mask_spans(text, Scope::Fragment) != RecordMask::Unchanged
}

#[cfg(test)]
mod tests {
    use super::*;

    fn across(text: &str, at: usize, goes_on: bool, values: &[&str]) -> Option<Range<usize>> {
        let values: Vec<String> = values.iter().map(|value| (*value).to_owned()).collect();
        value_across(text, at, goes_on, &values)
    }

    #[test]
    fn a_cut_is_inside_a_value_only_between_its_edges() {
        for (text, values) in [
            ("a pass/word b", &["pass/word"][..]),
            ("a pass%2Fword b", &["pass/word"]),
            (r"a pass\/word b", &["pass/word"]),
            // One that overlaps another, and one that holds another.
            ("a pass/word b", &["pass/w", "/word"]),
            ("a pass/word b", &["pass/word", "word"]),
        ] {
            let place = 2..text.len() - 2;
            for at in 0..=text.len() {
                let inside = place.start < at && at < place.end;
                assert_eq!(
                    across(text, at, false, values),
                    inside.then(|| place.clone()),
                    "{text} {at}"
                );
            }
        }
        // Two side by side can be cut between.
        assert_eq!(across("pass/wordpass/word", 9, false, &["pass/word"]), None);
        assert_eq!(
            across("pass/wordpass/word", 10, false, &["pass/word"]),
            Some(9..18)
        );
    }

    #[test]
    fn text_that_goes_on_can_end_inside_a_value() {
        let values = &["pass/word"][..];
        for text in ["a pass", "a p", "a pass%2", "a pass%2Fwo", r"a pass\"] {
            assert_eq!(
                across(text, text.len(), true, values),
                Some(2..text.len()),
                "{text}"
            );
            assert_eq!(across(text, text.len(), false, values), None, "{text}");
        }
        assert_eq!(across("a pass/word", 11, true, values), None);
        // A whole value can be the beginning of a longer one.
        let longer = &["pass/word", "pass/words"][..];
        assert_eq!(across("a pass/word", 11, true, longer), Some(2..11));
    }

    #[test]
    fn only_a_character_the_end_splits_is_left_out() {
        for text in ["", "a", "aé", "a€", "a😀"] {
            assert_eq!(whole_characters(text.as_bytes()), text.as_bytes());
        }
        for character in ["é", "€", "😀"] {
            for width in 1..character.len() {
                let split = [b"a", &character.as_bytes()[..width]].concat();
                assert_eq!(whole_characters(&split), b"a", "{character} {width}");
            }
        }
    }

    #[test]
    fn a_passage_keeps_all_but_the_value() {
        let values = ["pass/word".to_owned()];
        for value in ["pass/word", "pass%2Fword", r"pass\/word", "pass%252Fword"] {
            let mut text = format!("to {value}@host, 100% done");
            assert!(mask_passage(&mut text, &values));
            assert_eq!(text, "to [REDACTED_SECRET]@host, 100% done", "{value}");
        }
    }
}
