//! Release text only here. A consumer chooses whether it needs complete
//! documents and signals pauses and the end of input.

use super::{MAX_LAYERS, Matcher, RecordMask, decoded_layers, recognise};

/// A stream of fragments, such as a preview of tool arguments. Use
/// [Self::records] for a stream that must preserve whole JSON documents.
#[derive(Default)]
pub struct StreamMasking {
    pending: String,
    records: bool,
    matcher: Option<Matcher<'static>>,
}

impl std::fmt::Debug for StreamMasking {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StreamMasking")
            .field("pending_bytes", &self.pending.len())
            .field("records", &self.records)
            .finish_non_exhaustive()
    }
}

enum Boundary<'a> {
    Piece(&'a str),
    Pause,
    End,
}

impl StreamMasking {
    /// A reply that may be written to a file or piped to another program.
    /// Keep a document together so record masking sees its structure.
    pub fn records() -> Self {
        Self {
            records: true,
            ..Self::default()
        }
    }

    /// Take the next piece and return what can be passed on now.
    pub fn push(&mut self, piece: &str, values: &[String]) -> String {
        self.release(Boundary::Piece(piece), values)
    }

    /// Flush words before an intervening event, keeping unfinished documents.
    pub fn pause(&mut self, values: &[String]) -> String {
        self.release(Boundary::Pause, values)
    }

    /// Mask and return everything still held, even a fragment at end of input.
    pub fn finish(&mut self, values: &[String]) -> String {
        self.release(Boundary::End, values)
    }

    fn release(&mut self, boundary: Boundary<'_>, values: &[String]) -> String {
        if let Boundary::Piece(piece) = boundary {
            self.pending.push_str(piece);
        }
        if self
            .matcher
            .as_ref()
            .is_some_and(|cached| cached.values.as_ref() != values)
        {
            self.matcher = None;
        }
        if self.pending.is_empty() || values.is_empty() {
            return std::mem::take(&mut self.pending);
        }
        let matcher = self
            .matcher
            .get_or_insert_with(|| Matcher::new(values).into_owned());
        let end = if matches!(boundary, Boundary::End) {
            self.pending.len()
        } else {
            matcher.ready_end(&self.pending, self.records)
        };
        if end == 0 {
            return String::new();
        }
        let mut ready: String = self.pending.drain(..end).collect();
        // A held prefix can precede a fresh document. Preserve the
        // document's syntax unless a match crosses the boundary.
        if self.records
            && let Some(start) = ready.find(['{', '['])
            && start > 0
            && matcher.before_matches(&ready, start) == start
            && let recognise::Candidate::Complete { source, .. } =
                recognise::json::<serde::de::IgnoredAny>(&ready, start)
            && source.end == ready.len()
        {
            let mut document = ready.split_off(start);
            matcher.record(&mut ready);
            matcher.record(&mut document);
            ready.push_str(&document);
            return ready;
        }
        matcher.record(&mut ready);
        ready
    }
}

impl Matcher<'_> {
    /// A stream outlives the snapshot borrowed for a single push.
    fn into_owned(self) -> Matcher<'static> {
        use std::borrow::Cow;
        Matcher {
            values: Cow::Owned(self.values.into_owned()),
            forms: self
                .forms
                .into_iter()
                .map(|form| Cow::Owned(form.into_owned()))
                .collect(),
            documents: self.documents,
            search: self.search,
            scanned: self.scanned,
        }
    }

    /// Work on the original spelling until a boundary is safe. Replacing
    /// a complete short match first can reveal the rest of a longer one.
    fn ready_end(&self, text: &str, records: bool) -> usize {
        let end = if records {
            recognise::unfinished_document(text)
        } else {
            text.len()
        };
        let held = self.prefix_start(&text[..end], 0);
        self.before_matches(text, held)
    }

    fn before_matches(&self, text: &str, mut held: usize) -> usize {
        if held > 0 && held < text.len() {
            // Walk complete matches from right to left. Moving the
            // boundary can put it inside another, earlier match.
            let mut matches = Vec::new();
            // URL matches cover the entire field. JSON matches have
            // already been mapped back to their original byte ranges.
            if self.matches(text, &mut matches, 0) != RecordMask::Unchanged {
                return 0;
            }
            matches.sort_unstable_by_key(|span| std::cmp::Reverse(span.end));
            for span in matches {
                if span.end <= held {
                    break;
                }
                held = held.min(span.start);
            }
        }
        held
    }

    // A possible match may start before an unfinished escape, or be
    // visible only after decoding. Return a byte boundary in the source.
    fn prefix_start(&self, text: &str, depth: usize) -> usize {
        let mut held = recognise::unfinished_literal(text, &self.forms);
        if held == 0 || depth > MAX_LAYERS {
            return held;
        }
        let layer = recognise::JsonLayer::read(text);
        let end = layer
            .as_ref()
            .and_then(|layer| layer.incomplete)
            .unwrap_or(text.len())
            .min(unfinished_percent(text));
        if end < text.len() {
            // Trimming an incomplete escape is not another decoding
            // layer. A preceding percent sign is now known to be literal.
            let prefix = &text[..end];
            held = held.min(recognise::unfinished_literal(prefix, &self.forms));
            held = held.min(self.decoded_prefix(prefix, recognise::JsonLayer::read(prefix), depth));
        }
        held.min(self.decoded_prefix(text, layer, depth))
    }

    fn decoded_prefix(
        &self,
        text: &str,
        layer: Option<recognise::JsonLayer>,
        depth: usize,
    ) -> usize {
        let mut held = if self.documents.is_empty() {
            text.len()
        } else {
            recognise::unfinished_document(text)
        };
        if let Some(json) = layer {
            for decoded in json.decodings(text) {
                let start = self.prefix_start(&decoded.text, depth + 1);
                held = held.min(decoded.offset(start));
            }
        }
        for (decoded, changed) in decoded_layers(text) {
            let start = self.prefix_start(&decoded, depth + 1);
            // A percent-encoded opening quote can activate an escape
            // in a quoted value. Keep it while its body is a candidate.
            if changed.first() == Some(&0)
                && decoded.starts_with('"')
                && (start == 1
                    || (!decoded.ends_with('"')
                        && decoded.char_indices().next_back().is_some_and(|(last, _)| {
                            self.prefix_start(&decoded[..last], depth + 1) == 1
                        })))
            {
                return 0;
            }
            if start < decoded.len() {
                // A percent escape consumed two extra bytes. A form '+'
                // took just one. Invalid UTF-8 has no one-to-one mapping.
                if decoded.contains(char::REPLACEMENT_CHARACTER) {
                    return 0;
                }
                let mut extra = 0;
                for at in changed.into_iter().take_while(|&at| at < start) {
                    if text.as_bytes()[at + extra] == b'%' {
                        extra += 2;
                    }
                }
                held = held.min(start + extra);
            }
        }
        held
    }
}

/// A trailing % or %A may complete an escape. Up to three preceding
/// percent-encoded bytes can still be waiting for a UTF-8 continuation.
fn unfinished_percent(text: &str) -> usize {
    if !text.contains('%') {
        return text.len();
    }
    let mut end = text.len();
    if let Some((before, rest)) = text.rsplit_once('%')
        && rest.len() < 2
        && rest.bytes().all(|b| b.is_ascii_hexdigit())
    {
        end = before.len();
    }
    for count in 1..=3 {
        let Some(start) = end.checked_sub(3 * count) else {
            break;
        };
        let tail = &text.as_bytes()[start..end];
        if tail[0] != b'%' {
            break;
        }
        match percent_encoding::percent_decode(tail).decode_utf8() {
            Ok(_) => break,
            Err(error) if error.error_len().is_none() => return start,
            Err(_) => {}
        }
    }
    end
}
