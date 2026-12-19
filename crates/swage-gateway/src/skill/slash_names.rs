//! Which words of a person's message name a skill. A message is Markdown,
//! so a name inside a code span or a fenced code block is an example, not
//! a command: code is told from prose by CommonMark's rules for both.

use std::ops::Range;

/// Standalone slash names outside code, in message order. A path or URL is
/// a single word too, so never match a prefix or a slash inside it.
pub(crate) fn slash_skill_names(input: &str) -> impl Iterator<Item = &str> {
    let code = code_ranges(input);
    words(input).filter_map(move |(start, word)| {
        if word.contains('`') || code.iter().any(|range| range.contains(&start)) {
            return None;
        }
        command_name(word)
    })
}

/// The name a word commands, if it is `/name` with an opening bracket or
/// closing punctuation around it.
fn command_name(word: &str) -> Option<&str> {
    let name = word
        .trim_start_matches(['(', '['])
        .strip_prefix('/')?
        .trim_end_matches(['.', ',', '!', '?', ':', ';', ')', ']']);
    swage_core::is_lowercase_identifier(name).then_some(name)
}

/// How much of a message its leading commands take: each `/name` at its
/// start that `names_skill` accepts, with the spaces after it and the line
/// break ending their line. Zero when only commands and whitespace remain,
/// so a bare command still reaches the model as its message. Everything
/// after the prefix, the next line's indentation included, is left as
/// typed.
pub(crate) fn leading_commands_len(input: &str, names_skill: impl Fn(&str) -> bool) -> usize {
    let mut rest = input;
    while let Some(after) = rest.strip_prefix('/').and_then(|text| {
        let end = text.find(char::is_whitespace).unwrap_or(text.len());
        names_skill(&text[..end]).then(|| &text[end..])
    }) {
        rest = after.trim_start_matches([' ', '\t']);
    }
    if rest.len() == input.len() {
        return 0;
    }
    rest = rest
        .strip_prefix("\r\n")
        .or_else(|| rest.strip_prefix('\n'))
        .unwrap_or(rest);
    if rest.trim().is_empty() {
        0
    } else {
        input.len() - rest.len()
    }
}

/// Whitespace-separated words with their byte offsets.
fn words(input: &str) -> impl Iterator<Item = (usize, &str)> {
    input
        .split_whitespace()
        .map(move |word| (word.as_ptr() as usize - input.as_ptr() as usize, word))
}

/// The byte ranges of a message that are code: fenced code blocks, fences
/// included, and inline code spans. A fence opens on a line of three or
/// more backticks or tildes indented by at most three spaces, and runs to a
/// line of at least as many of the same character, or to the end of the
/// message. A run of backticks outside a fence opens a span that the next
/// run of the same length in its paragraph closes; a run nothing closes is
/// literal text.
fn code_ranges(input: &str) -> Vec<Range<usize>> {
    let mut code = Vec::new();
    let mut fence: Option<(u8, usize, usize)> = None;
    let mut paragraph: Option<usize> = None;
    let mut offset = 0;
    for line in input.split_inclusive('\n') {
        let start = offset;
        offset += line.len();
        if let Some((marker, length, opened)) = fence {
            if closes_fence(line, marker, length) {
                code.push(opened..offset);
                fence = None;
            }
            continue;
        }
        if let Some((marker, length)) = opens_fence(line) {
            if let Some(begun) = paragraph.take() {
                code.extend(code_spans(input, begun..start));
            }
            fence = Some((marker, length, start));
            continue;
        }
        if line.trim().is_empty() {
            if let Some(begun) = paragraph.take() {
                code.extend(code_spans(input, begun..start));
            }
        } else if paragraph.is_none() {
            paragraph = Some(start);
        }
    }
    if let Some((_, _, opened)) = fence {
        code.push(opened..input.len());
    }
    if let Some(begun) = paragraph {
        code.extend(code_spans(input, begun..input.len()));
    }
    code
}

/// The marker and length of the fence a line opens, if it opens one.
fn opens_fence(line: &str) -> Option<(u8, usize)> {
    let body = fence_body(line)?;
    let marker = body.as_bytes()[0];
    let length = body.bytes().take_while(|&byte| byte == marker).count();
    // A backtick fence's info string cannot hold a backtick, or the line
    // would read as inline code.
    (length >= 3 && !(marker == b'`' && body[length..].contains('`'))).then_some((marker, length))
}

fn closes_fence(line: &str, marker: u8, length: usize) -> bool {
    fence_body(line).is_some_and(|body| {
        let run = body.bytes().take_while(|&byte| byte == marker).count();
        run >= length && body[run..].trim().is_empty()
    })
}

/// A line's text after an indentation of at most three spaces, where that
/// text begins with a fence character.
fn fence_body(line: &str) -> Option<&str> {
    let indent = line.bytes().take_while(|&byte| byte == b' ').count();
    let body = &line[indent..];
    (indent <= 3 && (body.starts_with('`') || body.starts_with('~'))).then_some(body)
}

/// The inline code spans of one paragraph.
fn code_spans(input: &str, paragraph: Range<usize>) -> Vec<Range<usize>> {
    let runs = backtick_runs(&input[paragraph.clone()])
        .into_iter()
        .map(|run| run.start + paragraph.start..run.end + paragraph.start)
        .collect::<Vec<_>>();
    let mut spans = Vec::new();
    let mut index = 0;
    while index < runs.len() {
        let opener = &runs[index];
        let length = opener.len();
        match runs[index + 1..].iter().position(|run| run.len() == length) {
            Some(found) => {
                let closer = &runs[index + 1 + found];
                spans.push(opener.start..closer.end);
                index += found + 2;
            }
            None => index += 1,
        }
    }
    spans
}

fn backtick_runs(text: &str) -> Vec<Range<usize>> {
    let bytes = text.as_bytes();
    let mut runs = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'`' {
            let start = index;
            while index < bytes.len() && bytes[index] == b'`' {
                index += 1;
            }
            runs.push(start..index);
        } else {
            index += 1;
        }
    }
    runs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skill_names_can_appear_anywhere_in_prose() {
        for (text, expected) in [
            ("/code-review", vec!["code-review"]),
            ("/code-review fix the bug", vec!["code-review"]),
            ("Please use /123, then\n/research.", vec!["123", "research"]),
            (
                "Try (/notes) or /code-review?",
                vec!["notes", "code-review"],
            ),
            ("a literal ` then /notes", vec!["notes"]),
            ("``unclosed and /notes", vec!["notes"]),
            ("`one` then /notes then `two`", vec!["notes"]),
            ("```\ncode\n```\nthen /notes", vec!["notes"]),
            ("``a`` /notes ``b``", vec!["notes"]),
            ("first `paragraph\n\n/notes here` end", vec!["notes"]),
        ] {
            assert_eq!(
                slash_skill_names(text).collect::<Vec<_>>(),
                expected,
                "{text}"
            );
        }
    }

    #[test]
    fn paths_urls_code_and_invalid_names_are_plain_text() {
        for text in [
            "",
            "/",
            "/ topics",
            "plain text",
            "/Code-Review",
            "/path/to/file",
            "Open /notes.md and /notes/first",
            "https://example.org/notes",
            "a/b",
            "see `/notes`",
            "explain `try /notes here`",
            "```sh\n/notes\n```",
            "double ``a ` /notes`` ticks",
            "``x /notes y``",
            "````md\n```\n/notes\n```\n````",
            "~~~\n/notes\n~~~",
            "   ```\n/notes",
            "span over\nlines `a\n/notes b` end",
        ] {
            assert_eq!(slash_skill_names(text).next(), None, "{text}");
        }
    }

    #[test]
    fn a_four_space_indented_fence_marker_is_prose() {
        assert_eq!(
            slash_skill_names("    ```\n/notes").collect::<Vec<_>>(),
            vec!["notes"]
        );
    }

    #[test]
    fn leading_commands_leave_the_rest_as_typed() {
        let skill = |name: &str| ["research", "commission"].contains(&name);
        for (text, kept) in [
            ("/research compare these", "compare these"),
            ("/research\nCheck /commission too", "Check /commission too"),
            ("/research\n    let x = 1;", "    let x = 1;"),
            ("/research\r\n\tindented", "\tindented"),
            ("/research /commission do both", "do both"),
            ("/research /unknown do it", "/unknown do it"),
            ("/research\n\nsecond paragraph", "\nsecond paragraph"),
            ("/research", "/research"),
            ("/research /commission", "/research /commission"),
            ("/research \n ", "/research \n "),
            ("/research, then this", "/research, then this"),
            ("/unknown do it", "/unknown do it"),
            (" /research indented", " /research indented"),
        ] {
            assert_eq!(&text[leading_commands_len(text, skill)..], kept, "{text}");
        }
    }
}
