//! Reuse repeated text locally, keeping the original order around
//! temporary notes. Only complete summaries go to storage or the writer.

use std::collections::HashMap;
use swage_context::tokeniser::Tokeniser;

/// The literal text around and between whole values in a series
/// of reports. Keep punctuation and signs with the words they touch.
struct Description<'a> {
    prefix: &'a str,
    separators: Vec<&'a str>,
    suffix: &'a str,
}

impl<'a> Description<'a> {
    fn shared(left: &'a str, right: &str) -> Self {
        let start = left
            .split_inclusive(char::is_whitespace)
            .zip(right.split_inclusive(char::is_whitespace))
            .take_while(|(a, b)| a == b)
            .map(|(word, _)| word.len())
            .sum::<usize>();
        let (prefix, rest) = left.split_at(start);
        let other = &right[start..];
        let same = rest
            .bytes()
            .rev()
            .zip(other.bytes().rev())
            .take_while(|(a, b)| a == b)
            .count();
        let tail = &rest[rest.ceil_char_boundary(rest.len() - same)..];
        let suffix = tail.find(char::is_whitespace).map_or("", |at| &tail[at..]);

        // Aligned reports can share the words between changing fields
        // too. If they differ in length, keep the middle as one value.
        let a = &rest[..rest.len() - suffix.len()];
        let b = &other[..other.len() - suffix.len()];
        let mut separators = Vec::new();
        if a.split_whitespace().count() == b.split_whitespace().count() {
            let mut end = 0;
            for (word, peer) in a.split_whitespace().zip(b.split_whitespace()) {
                if word != peer {
                    let range = a.substr_range(word).expect("word from this report");
                    let between = &a[end..range.start];
                    if !between.trim().is_empty() {
                        separators.push(between);
                    }
                    end = range.end;
                }
            }
        }
        Self {
            prefix,
            separators,
            suffix,
        }
    }

    fn shared_len(&self) -> usize {
        self.prefix.len()
            + self.suffix.len()
            + self.separators.iter().map(|s| s.len()).sum::<usize>()
    }

    fn values(&self, report: &str) -> Option<String> {
        let mut rest = report
            .strip_prefix(self.prefix)?
            .strip_suffix(self.suffix)?;
        if rest.is_empty() || report.contains('□') {
            return None;
        }
        let mut values = Vec::new();
        for separator in &self.separators {
            let (value, after) = rest.split_once(separator)?;
            values.push(value);
            rest = after;
        }
        values.push(rest);
        if values.iter().any(|v| v.is_empty()) {
            return None;
        }
        // A comma in a field belongs to that value. Quote it to keep
        // the arguments distinct without changing the original text.
        if values.len() > 1 && values.iter().any(|v| v.contains(',')) {
            return Some(
                values
                    .into_iter()
                    .map(|value| {
                        if value.contains(',') {
                            serde_json::to_string(value).expect("a text value")
                        } else {
                            value.to_owned()
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(","),
            );
        }
        Some(values.join(","))
    }

    fn definition(&self, first: usize) -> String {
        let slots = (1..=self.separators.len() + 1)
            .map(|n| format!("□{n}"))
            .collect::<Vec<_>>();
        let mut text = format!(
            "S{first}({}) = {}{}",
            slots.join(", "),
            self.prefix,
            slots[0]
        );
        for (separator, slot) in self.separators.iter().zip(&slots[1..]) {
            text.push_str(separator);
            text.push_str(slot);
        }
        text.push_str(self.suffix);
        text.push('\n');
        text
    }
}

/// Reuse an exact description by giving it a name at its first
/// occurrence. Each report supplies its own values in order. A different
/// outcome needs its own name or has to stay in one of the values.
pub(super) fn abbreviate(
    reports: &[(usize, &str)],
    views: &mut HashMap<usize, (usize, String)>,
    codec: &dyn Tokeniser,
) {
    for (at, &(first, text)) in reports.iter().enumerate() {
        if views.contains_key(&first) || text.contains('□') {
            continue;
        }
        // Prefer the closest match so alternating outcomes get their
        // own definitions instead of sharing just an introduction.
        let Some(description) = reports[at + 1..]
            .iter()
            .filter(|(number, other)| !views.contains_key(number) && *other != text)
            .map(|(_, other)| Description::shared(text, other))
            .filter(|d| d.shared_len() > 0 && d.values(text).is_some())
            .max_by_key(Description::shared_len)
        else {
            continue;
        };
        let definition = description.definition(first);
        let mut group = Vec::new();
        let mut original = 0;
        let mut shortened = 0;
        for &(number, report) in &reports[at..] {
            if views.contains_key(&number) {
                continue;
            }
            let Some(value) = description.values(report) else {
                continue;
            };
            let label = if number == first {
                definition.as_str()
            } else {
                ""
            };
            let view = format!("{label}S{first}({value})");
            original += codec.count_text(report);
            shortened += codec.count_text(&view);
            group.push((number, (first, view)));
        }
        if shortened < original {
            views.extend(group);
        }
    }
}
