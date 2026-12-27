//! Release text only here. A consumer chooses whether it needs complete
//! documents and signals pauses and the end of input.

use super::{MAX_LAYERS, Matcher, decoded_layers, recognise};

/// A stream of fragments, such as a preview of tool arguments. Use
/// [Self::records] for a stream that must preserve whole JSON documents.
#[derive(Debug, Default)]
pub struct StreamMasking {
    pending: String,
    records: bool,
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
        if self.pending.is_empty() || values.is_empty() {
            return std::mem::take(&mut self.pending);
        }
        let matcher = Matcher::new(values);
        let end = if matches!(boundary, Boundary::End) {
            self.pending.len()
        } else {
            matcher.ready_end(&self.pending, self.records)
        };
        let mut ready: String = self.pending.drain(..end).collect();
        // A held prefix can precede a fresh document. Preserve the
        // document's syntax unless a match crosses the boundary.
        if self.records
            && let Some(start) = ready.find(['{', '['])
            && start > 0
            && !ready[..start].contains(['%', '+'])
            && !matcher.any_match(&ready, |span| span.start < start && span.end > start)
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
    /// Work on the original spelling until a boundary is safe. Replacing
    /// a complete short match first can reveal the rest of a longer one.
    fn ready_end(&self, text: &str, records: bool) -> usize {
        // A bare final backslash can start either a shell or JSON
        // escape. Hold it together with the prefix just before it.
        let prefix = text.strip_suffix('\\').unwrap_or(text);
        let end = if records || !self.documents.is_empty() {
            recognise::unfinished_document(prefix)
        } else {
            prefix.len()
        };
        if self.encoded_prefix(&text[..end], 0) {
            // The source may contain a mixture of plain and escaped bytes.
            // Never split a candidate by using an offset in its decoded form.
            return 0;
        }
        let mut held = recognise::unfinished_literal(&text[..end], &self.forms);
        if held < text.len() {
            // Walk complete matches from right to left. Moving the
            // boundary can put it inside another, earlier match.
            let mut matches = Vec::new();
            self.any_match(text, |span| {
                matches.push(span);
                false
            });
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

    fn encoded_prefix(&self, text: &str, depth: usize) -> bool {
        if depth > MAX_LAYERS {
            return false;
        }
        if let Some((_, rest)) = text.rsplit_once('%')
            && (rest.len() < 2 && rest.bytes().all(|b| b.is_ascii_hexdigit())
                || rest.len() == 2 && u8::from_str_radix(rest, 16).is_ok_and(|b| b >= 128))
        {
            return true;
        }
        if let Some(layer) = recognise::JsonLayer::read(text)
            && (layer.incomplete
                || (layer.changed()
                    && (recognise::unfinished_literal(&layer.text, &self.forms)
                        < layer.text.len()
                        || (!self.documents.is_empty()
                            && recognise::unfinished_document(&layer.text) < layer.text.len())
                        || self.encoded_prefix(&layer.text, depth + 1))))
        {
            return true;
        }
        decoded_layers(text).any(|(decoded, changed)| {
            recognise::unfinished_literal(&decoded, &self.forms) < decoded.len()
                || recognise::unfinished_document(&decoded) < decoded.len()
                || (changed.iter().any(|&at| decoded.as_bytes()[at] == b'"')
                    && unfinished_string(&decoded))
                || self.encoded_prefix(&decoded, depth + 1)
        })
    }
}

/// An opening quote revealed by a URL escape can give a later JSON
/// backslash meaning, even in prose outside an object.
fn unfinished_string(text: &str) -> bool {
    let mut from = 0;
    while let Some(index) = text[from..].find('"') {
        let start = from + index;
        match recognise::json::<serde::de::IgnoredAny>(text, start) {
            recognise::Candidate::Complete { source, .. } => from = source.end,
            recognise::Candidate::Incomplete { .. } => return true,
            recognise::Candidate::Invalid => from = start + 1,
        }
    }
    false
}
