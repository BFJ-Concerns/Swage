//! Release text only here. A consumer chooses whether it needs complete
//! documents and signals pauses and the end of input.

use super::{literal_forms, mask_record_text, mask_text, recognise};

/// A stream of fragments, such as a preview of tool arguments. Use
/// [Self::records] for a stream that must preserve whole JSON documents.
#[derive(Debug, Default)]
pub struct StreamMasking {
    pending: String,
    // A preceding word fragment must not turn a JSON record into prose
    // before record masking has seen its keys, numbers and escaped strings.
    document: Option<String>,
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
            document: Some(String::new()),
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
            self.document
                .as_mut()
                .unwrap_or(&mut self.pending)
                .push_str(piece);
        }
        if let Some(document) = &mut self.document {
            let end = match boundary {
                Boundary::Pause => 0,
                Boundary::Piece(_) if !values.is_empty() => {
                    recognise::unfinished_document(document)
                }
                _ => document.len(),
            };
            if end > 0 {
                let mut ready = document.drain(..end).collect();
                mask_record_text(&mut ready, values);
                self.pending.push_str(&ready);
            }
        }

        let forms = literal_forms(values);
        mask_text(&mut self.pending, &forms);
        let mut ready = std::mem::take(&mut self.pending);
        if matches!(boundary, Boundary::Piece(_)) {
            let end = recognise::unfinished_literal(&ready, &forms);
            self.pending = ready.split_off(end);
        }
        if self.document.is_some() {
            // Joining pieces can reveal a spelling absent from either alone.
            mask_record_text(&mut ready, values);
        }
        ready
    }
}
