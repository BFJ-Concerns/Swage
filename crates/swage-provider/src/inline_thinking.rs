//! Reasoning that an OpenAI-compatible server leaves inline in a reply's
//! text, as a `<think>…</think>` block opening the content, as open reasoning
//! models emit it when the server does not separate it into a field of its
//! own. The block is the model's reasoning, not what it said: it is read
//! out of the reply's text so that the reply is kept, shown and sent to the
//! next model without it.

const OPEN: &str = "<think>";
const CLOSE: &str = "</think>";

/// One piece of a streamed reply, as the splitter reads it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ReplyPiece {
    Reasoning(String),
    Text(String),
}

/// Reads a streamed reply's text a fragment at a time and separates an
/// opening `<think>` block from the reply. Text that does not open with the
/// tag, leading whitespace aside, passes through unchanged.
#[derive(Debug, Default)]
pub(crate) struct InlineThinking {
    state: State,
    /// Text held back because it may be the start of a tag.
    pending: String,
}

#[derive(Debug, Default, PartialEq, Eq)]
enum State {
    /// Nothing but whitespace has arrived yet.
    #[default]
    Opening,
    /// Inside the opening block.
    Thinking,
    /// The block has closed and only whitespace has followed it.
    Closed,
    /// The block has closed, or the reply never opened with one.
    Reply,
}

impl InlineThinking {
    /// The pieces `fragment` completes, in order.
    pub(crate) fn push(&mut self, fragment: &str) -> Vec<ReplyPiece> {
        self.pending.push_str(fragment);
        let mut pieces = Vec::new();
        loop {
            match self.state {
                State::Opening => {
                    let trimmed = self.pending.trim_start();
                    if let Some(rest) = trimmed.strip_prefix(OPEN) {
                        self.pending = rest.to_owned();
                        self.state = State::Thinking;
                    } else if OPEN.starts_with(trimmed) {
                        // All whitespace, or a prefix of the tag: wait.
                        return pieces;
                    } else {
                        self.state = State::Reply;
                    }
                }
                State::Thinking => {
                    if let Some(end) = self.pending.find(CLOSE) {
                        let reasoning = self.pending[..end].to_owned();
                        let after = self.pending[end + CLOSE.len()..].to_owned();
                        push_piece(&mut pieces, ReplyPiece::Reasoning(reasoning));
                        self.pending = after;
                        self.state = State::Closed;
                    } else {
                        let keep = partial_suffix(&self.pending, CLOSE);
                        let split = self.pending.len() - keep;
                        let reasoning = self.pending[..split].to_owned();
                        self.pending.drain(..split);
                        push_piece(&mut pieces, ReplyPiece::Reasoning(reasoning));
                        return pieces;
                    }
                }
                State::Closed => {
                    self.pending = self.pending.trim_start().to_owned();
                    if self.pending.is_empty() {
                        return pieces;
                    }
                    self.state = State::Reply;
                }
                State::Reply => {
                    let text = std::mem::take(&mut self.pending);
                    push_piece(&mut pieces, ReplyPiece::Text(text));
                    return pieces;
                }
            }
        }
    }

    /// What is still held back when the reply ends: text that only looked
    /// like the start of a tag is the reply's, and an unclosed block is
    /// reasoning the model never finished.
    pub(crate) fn finish(&mut self) -> Vec<ReplyPiece> {
        let rest = std::mem::take(&mut self.pending);
        let piece = match self.state {
            State::Thinking => ReplyPiece::Reasoning(rest),
            State::Opening | State::Closed | State::Reply => ReplyPiece::Text(rest),
        };
        self.state = State::Reply;
        let mut pieces = Vec::new();
        push_piece(&mut pieces, piece);
        pieces
    }
}

/// A whole reply's text without its opening `<think>` block, and the
/// block's reasoning where there was one.
pub(crate) fn split_reply(text: &str) -> (Option<String>, String) {
    let mut splitter = InlineThinking::default();
    let mut pieces = splitter.push(text);
    pieces.extend(splitter.finish());
    let mut reasoning: Option<String> = None;
    let mut reply = String::new();
    for piece in pieces {
        match piece {
            ReplyPiece::Reasoning(text) => {
                reasoning.get_or_insert_with(String::new).push_str(&text)
            }
            ReplyPiece::Text(text) => reply.push_str(&text),
        }
    }
    (reasoning, reply)
}

fn push_piece(pieces: &mut Vec<ReplyPiece>, piece: ReplyPiece) {
    match &piece {
        ReplyPiece::Reasoning(text) | ReplyPiece::Text(text) if text.is_empty() => {}
        _ => pieces.push(piece),
    }
}

/// The length of the longest suffix of `text` that begins `tag`.
fn partial_suffix(text: &str, tag: &str) -> usize {
    (1..tag.len())
        .rev()
        .find(|&length| text.ends_with(&tag[..length]))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn streamed(fragments: &[&str]) -> (String, String) {
        let mut splitter = InlineThinking::default();
        let mut pieces: Vec<ReplyPiece> = fragments
            .iter()
            .flat_map(|fragment| splitter.push(fragment))
            .collect();
        pieces.extend(splitter.finish());
        let mut reasoning = String::new();
        let mut reply = String::new();
        for piece in pieces {
            match piece {
                ReplyPiece::Reasoning(text) => reasoning.push_str(&text),
                ReplyPiece::Text(text) => reply.push_str(&text),
            }
        }
        (reasoning, reply)
    }

    #[test]
    fn an_opening_block_is_reasoning_and_the_rest_is_the_reply() {
        assert_eq!(
            streamed(&["<think>", "weigh it", "</think>", "\n\nThe answer."]),
            ("weigh it".to_owned(), "The answer.".to_owned())
        );
    }

    #[test]
    fn tags_split_across_fragments_are_still_read() {
        assert_eq!(
            streamed(&["  <th", "ink>a</th", "in", "k>b"]),
            ("a".to_owned(), "b".to_owned())
        );
    }

    #[test]
    fn a_reply_that_does_not_open_with_the_tag_passes_through() {
        assert_eq!(
            streamed(&["Use <think>", " tags </think> like this."]),
            (
                String::new(),
                "Use <think> tags </think> like this.".to_owned()
            )
        );
        assert_eq!(
            streamed(&["<th", "e end"]),
            (String::new(), "<the end".to_owned())
        );
    }

    #[test]
    fn an_unclosed_block_is_all_reasoning() {
        assert_eq!(
            streamed(&["<think>still going</"]),
            ("still going</".to_owned(), String::new())
        );
    }

    #[test]
    fn a_whole_reply_is_split_the_same_way() {
        assert_eq!(
            split_reply("<think>x</think>y"),
            (Some("x".to_owned()), "y".to_owned())
        );
        assert_eq!(split_reply("plain"), (None, "plain".to_owned()));
    }
}
