//! Reuse repeated text locally, keeping the original order around
//! temporary notes. Only complete summaries go to storage or the writer.

use std::collections::HashMap;
use swage_context::{
    succession::compacting::{CompactionWording, Shown},
    tokeniser::Tokeniser,
};

/// The literal text around and between whole values in a series
/// of reports. Keep punctuation and signs with the words they touch.
#[derive(PartialEq, Eq)]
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

    fn has_shared_text(&self) -> bool {
        !self.prefix.is_empty() || !self.suffix.is_empty() || !self.separators.is_empty()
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

    fn definition(&self, name: &str, wording: &CompactionWording) -> String {
        let mut text = format!("{}□1", self.prefix);
        for (i, separator) in self.separators.iter().enumerate() {
            text.push_str(&format!("{separator}□{}", i + 2));
        }
        text.push_str(self.suffix);
        wording.shared_text(name, &text)
    }

    /// Charge the definition once and each use with its own source.
    /// Only the text changes. Every view stays in its original position.
    fn group(
        &self,
        reports: &[(Report<'_>, usize)],
        claimed: &Views,
        wording: &CompactionWording,
        count: impl Fn(Shown<'_>) -> usize,
    ) -> (usize, Views) {
        let first = reports[0].0.first;
        let name = ('A'..='Z')
            .nth(first - 1)
            .map_or_else(|| format!("S{first}"), |c| c.to_string());
        let mut group = Views::new();
        let mut original = 0usize;
        let mut shortened = 0;
        for &(row, cost) in reports {
            if claimed.contains_key(&row.first) {
                continue;
            }
            let Some(value) = self.values(row.text) else {
                if row.first == first {
                    return (0, group);
                }
                continue;
            };
            let mut text = wording.shared_text_use(&name, &value);
            if row.first == first {
                text.insert_str(0, &self.definition(&name, wording));
            }
            let view = (first, text);
            original += cost;
            shortened += count(row.shown(Some(&view)));
            group.insert(row.first, view);
        }
        (original.saturating_sub(shortened), group)
    }
}

#[derive(Clone, Copy)]
pub(super) struct Report<'a> {
    pub first: usize,
    pub last: usize,
    pub text: &'a str,
    /// The stretch's own messages, in place of a summary.
    pub verbatim: bool,
}

pub(super) type Views = HashMap<usize, (usize, String)>;

impl<'a> Report<'a> {
    /// Count and show the same attribution, including ranges where
    /// consecutive summaries already stand together.
    pub fn shown(self, view: Option<&'a (usize, String)>) -> Shown<'a> {
        let Self {
            first,
            last,
            text,
            verbatim,
        } = self;
        let (definition, text) = view.map_or((first, text), |(n, s)| (*n, s.as_str()));
        if definition != first {
            Shown::Reference { first, last, text }
        } else if last > first {
            Shown::Joined { first, last, text }
        } else if verbatim {
            Shown::Messages {
                number: first,
                text,
            }
        } else {
            Shown::Summary {
                number: first,
                text,
            }
        }
    }
}

fn plan(
    reports: &[(Report<'_>, usize)],
    wording: &CompactionWording,
    count: impl Fn(Shown<'_>) -> usize,
    per_report: bool,
) -> (usize, Views) {
    let mut views = Views::new();
    let mut total = 0;
    for (at, (report, _)) in reports.iter().enumerate() {
        if views.contains_key(&report.first) || report.text.contains('□') {
            continue;
        }
        let remaining = &reports[at..];
        let mut candidates = Vec::new();
        for (peer, _) in remaining
            .iter()
            .filter(|(r, _)| !views.contains_key(&r.first) && r.text != report.text)
            .take(8)
        {
            let shared = Description::shared(report.text, peer.text);
            if shared.has_shared_text() && !candidates.contains(&shared) {
                candidates.push(shared);
            }
        }
        let mut chosen = Views::new();
        let mut saving = 0;
        for description in candidates {
            let (gain, group) = description.group(remaining, &views, wording, &count);
            let better = if per_report {
                gain * chosen.len().max(1) > saving * group.len()
            } else {
                gain > saving
            };
            if better {
                saving = gain;
                chosen = group;
            }
        }
        views.extend(chosen);
        total += saving;
    }
    (total, views)
}

/// Messages standing as themselves are left alone, since the words round a
/// shared text speak of summaries.
///
/// The biggest saving in one group can leave several smaller groups
/// repeating their descriptions. Compare two complete plans, favouring
/// either the total saving or the saving per report at each choice.
pub(super) fn abbreviate(
    reports: &[Report<'_>],
    views: &mut Views,
    codec: &dyn Tokeniser,
    wording: &CompactionWording,
) {
    let count = |entry: Shown<'_>| codec.count_text(&wording.render(entry));
    // Limit both the number of peers tried per report and how far
    // a candidate has to look for matches in a long history.
    let summaries = reports.iter().filter(|r| !r.verbatim).copied();
    for block in summaries.collect::<Vec<_>>().chunks(64) {
        let priced = block
            .iter()
            .map(|&r| (r, count(r.shown(None))))
            .collect::<Vec<_>>();
        let (broad, together) = plan(&priced, wording, count, false);
        let (specific, separate) = plan(&priced, wording, count, true);
        views.extend(if specific > broad { separate } else { together });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use swage_context::{
        succession::compacting::SUMMARY_AND_ACCOUNT, tokeniser::TiktokenTokeniser,
    };

    /// What stands round a shared text calls each user of it a summary.
    #[test]
    fn only_summaries_share_their_wording() {
        let text = |n: usize, said: &str| {
            format!(
                "{said} Shelf {n} was checked against the register of the north store, \
                 every label was read twice, and nothing on it was missing or out of place. \
                 The key went back to the porter with a note of the time."
            )
        };
        let texts = (1..=8)
            .map(|n| text(n, if n % 2 == 0 { "Done:" } else { "[user]" }))
            .collect::<Vec<_>>();
        let reports = texts.iter().zip(1..).map(|(text, n)| Report {
            first: n,
            last: n,
            text,
            verbatim: n % 2 == 1,
        });
        let mut views = Views::new();
        abbreviate(
            &reports.collect::<Vec<_>>(),
            &mut views,
            &TiktokenTokeniser::new("gpt-4o"),
            &SUMMARY_AND_ACCOUNT,
        );
        let mut shared = views.into_keys().collect::<Vec<_>>();
        shared.sort_unstable();
        assert_eq!(shared, [2, 4, 6, 8]);
    }
}
