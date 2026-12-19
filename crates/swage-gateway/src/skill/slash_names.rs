//! Which words of a person's message name a skill. A message is Markdown,
//! so a name inside code is an example, not a command: code is told from
//! prose by a CommonMark reader.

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

/// Whitespace-separated words with their byte offsets.
fn words(input: &str) -> impl Iterator<Item = (usize, &str)> {
    input
        .split_whitespace()
        .map(move |word| (word.as_ptr() as usize - input.as_ptr() as usize, word))
}

/// The byte ranges of a message that are code, as the conversation view
/// shows them: inline code spans, and fenced or indented code blocks,
/// including those inside block quotes, list items and table cells.
fn code_ranges(input: &str) -> Vec<Range<usize>> {
    use pulldown_cmark::{Event, Options, Parser, Tag};

    Parser::new_ext(input, Options::ENABLE_TABLES)
        .into_offset_iter()
        .filter_map(|(event, range)| match event {
            Event::Code(_) | Event::Start(Tag::CodeBlock(_)) => Some(range),
            // GitHub's table rule reads a line indented four columns after
            // a table as one more row; the view's Markdown reader ends the
            // table there and shows the line as an indented code block.
            Event::Start(Tag::TableRow) => {
                let line = input[..range.start].rfind('\n').map_or(0, |end| end + 1);
                indented_as_code(&input[line..]).then_some(line..range.end)
            }
            _ => None,
        })
        .collect()
}

fn indented_as_code(line: &str) -> bool {
    let mut columns = 0;
    for character in line.chars() {
        match character {
            ' ' => columns += 1,
            '\t' => columns += 4 - columns % 4,
            _ => break,
        }
        if columns >= 4 {
            return true;
        }
    }
    false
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
            ("Try \\` then /notes and `foo`", vec!["notes"]),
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
            "> ~~~\n> /notes arg\n> ~~~",
            "Example:\n\n- ~~~~\n  /notes arg\n  ~~~~",
            "Example:\n\n    /notes arg",
            "| Character | Example |\n| --- | --- |\n| ` | `try /notes now` |",
            "| Example |\n| --- |\n| sample |\n    /notes example",
            "| `try /notes now` |\n| --- |\n| cell |",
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
}
