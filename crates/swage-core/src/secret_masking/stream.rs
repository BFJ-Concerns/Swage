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
        let mut end = text.len();
        if records || !self.documents.is_empty() {
            end = recognise::unfinished_document(text);
        }
        if !self.documents.is_empty() {
            // A JSON-escaped opening quote makes the raw document invalid.
            // Keep the fragment until its decoded document has an ending.
            if let Some(start) = text.find(['{', '[']) {
                let tail = &text[start..];
                if tail.contains('\\') {
                    let quoted = format!("\"{tail}\"");
                    match recognise::json::<String>(&quoted, 0) {
                        recognise::Candidate::Complete { value, .. }
                            if recognise::unfinished_document(&value) < value.len() =>
                        {
                            end = end.min(start)
                        }
                        recognise::Candidate::Invalid | recognise::Candidate::Incomplete { .. }
                            if tail.ends_with('\\') =>
                        {
                            end = end.min(start)
                        }
                        _ => {}
                    }
                }
            }
        }
        if self.encoded_prefix(&text[..end], 0) {
            // The source may contain a mixture of plain and escaped bytes.
            // Never split a candidate by using an offset in its decoded form.
            return 0;
        }
        let mut held = recognise::unfinished_literal(&text[..end], &self.forms);
        if held < text.len() {
            for form in &self.forms {
                for (start, _) in text.match_indices(form.as_ref()) {
                    if start < held && start + form.len() > held {
                        held = start;
                    }
                }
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
        decoded_layers(text).any(|(decoded, _)| {
            recognise::unfinished_literal(&decoded, &self.forms) < decoded.len()
                || recognise::unfinished_document(&decoded) < decoded.len()
                || unfinished_string(&decoded)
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
