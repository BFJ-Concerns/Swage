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

/// How much of a message its leading commands take: the `/name` it opens
/// with and each after it, on that line or the next, that `names_skill`
/// accepts, with the spaces after the last and the line break ending its
/// line. Zero when only commands and whitespace remain, so a bare command
/// still reaches the model as its message. Everything after the prefix,
/// the next line's indentation included, is left as typed, and holds no
/// opening command of its own, so the prefix of what remains is empty.
pub(crate) fn leading_commands_len(input: &str, names_skill: impl Fn(&str) -> bool) -> usize {
    let command = |text: &str| -> Option<usize> {
        let name = text.strip_prefix('/')?;
        let end = name.find(char::is_whitespace).unwrap_or(name.len());
        names_skill(&name[..end]).then_some(end + 1)
    };
    let Some(mut taken) = command(input) else {
        return 0;
    };
    loop {
        let after = &input[taken..];
        let next = after.trim_start();
        match command(next) {
            Some(length) => taken += after.len() - next.len() + length,
            None => break,
        }
    }
    let rest = input[taken..].trim_start_matches([' ', '\t']);
    let rest = rest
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

/// The byte ranges of a message that are code, as a CommonMark reader
/// finds them: inline code spans, and fenced or indented code blocks,
/// including those inside block quotes and list items.
fn code_ranges(input: &str) -> Vec<Range<usize>> {
    use pulldown_cmark::{Event, Parser, Tag};

    Parser::new(input)
        .into_offset_iter()
        .filter_map(|(event, range)| match event {
            Event::Code(_) | Event::Start(Tag::CodeBlock(_)) => Some(range),
            _ => None,
        })
        .collect()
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
            ("/research\n/commission compare", "compare"),
            ("/research\n\n  /commission\n  indented", "  indented"),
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
