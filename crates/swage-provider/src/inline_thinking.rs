//! Reasoning that an OpenAI-compatible server leaves inline in a reply's
//! text, as a `<think>…</think>` block opening the content, as open reasoning
//! models emit it when the server does not separate it into a field of its
//! own. The block is the model's reasoning, not what it said: it is read
//! out of the reply's text so that the reply is kept, shown and sent to the
//! next model without it.
//!
//! A provider stream only adds to what it has sent, so the reading stands
//! once any of the block has gone out as reasoning: reasoning the server
//! gives in a field of its own after that is recorded as reasoning as it
//! comes, and the block still goes back to the model as the server sent it.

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
/// tag, leading whitespace aside, passes through unchanged, as does every
/// reply once the server has given reasoning in a field of its own: a
/// server that separates reasoning leaves none in the text, so a block
/// there is something the model said.
#[derive(Debug, Default)]
pub(crate) struct InlineThinking {
    state: State,
    /// Text held back because it may be the start of a tag, or the
    /// whitespace between the block and the reply.
    pending: String,
    /// The text read out of the reply ahead of its first word, block and
    /// surrounding whitespace, exactly as it came.
    opening: String,
    /// Whether any of the block has gone out as reasoning, after which the
    /// reading stands.
    gave_reasoning: bool,
    /// The reply text the stream last said this splitter holds back.
    stated_held: String,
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
    /// The server supplies reasoning separately and reply text has yet to arrive.
    LiteralOpening,
    /// Reply text has begun.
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
                        let read = self.pending.len() - rest.len();
                        self.opening.push_str(&self.pending[..read]);
                        self.pending.drain(..read);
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
                        self.opening.push_str(&self.pending[..end + CLOSE.len()]);
                        self.pending.drain(..end + CLOSE.len());
                        self.give_reasoning(&mut pieces, reasoning);
                        self.state = State::Closed;
                    } else {
                        let keep = partial_suffix(&self.pending, CLOSE);
                        let split = self.pending.len() - keep;
                        let reasoning: String = self.pending.drain(..split).collect();
                        self.opening.push_str(&reasoning);
                        self.give_reasoning(&mut pieces, reasoning);
                        return pieces;
                    }
                }
                State::Closed => {
                    if self.pending.trim_start().is_empty() {
                        // The reply may yet open with an indented line.
                        return pieces;
                    }
                    self.separate_lines_after_block();
                    self.state = State::Reply;
                }
                State::LiteralOpening => {
                    if self.pending.trim_start().is_empty() {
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

    /// The server gave reasoning in a field of its own: what is held back
    /// is the reply's, and so is everything after it, unless some of the
    /// block has already gone out as reasoning, which stands.
    pub(crate) fn reasoning_given_apart(&mut self) -> Vec<ReplyPiece> {
        if matches!(self.state, State::LiteralOpening | State::Reply) || self.gave_reasoning {
            return Vec::new();
        }
        self.state = State::LiteralOpening;
        self.pending
            .insert_str(0, &std::mem::take(&mut self.opening));
        self.push("")
    }

    /// What is still held back when the reply's text ends: text that only
    /// looked like the start of a tag is the reply's, an unclosed block is
    /// unfinished reasoning, and whitespace before any reply stays out of
    /// the reply.
    pub(crate) fn finish(&mut self) -> Vec<ReplyPiece> {
        let rest = std::mem::take(&mut self.pending);
        let mut pieces = Vec::new();
        match self.state {
            State::Thinking => {
                self.opening.push_str(&rest);
                self.give_reasoning(&mut pieces, rest);
            }
            State::Closed => self.opening.push_str(&rest),
            _ if !rest.trim().is_empty() => {
                pieces.push(ReplyPiece::Text(rest));
            }
            _ => {}
        }
        self.state = State::Reply;
        pieces
    }

    /// The reply text held back now: what [`finish`](Self::finish) would
    /// give as the reply's were the text to end here. Whitespace alone is
    /// none, as `finish` leaves it out, and text held inside or after a
    /// block is the block's.
    fn held_reply(&self) -> &str {
        match self.state {
            State::Opening | State::LiteralOpening | State::Reply
                if !self.pending.trim().is_empty() =>
            {
                &self.pending
            }
            _ => "",
        }
    }

    /// The statement that nothing is held back any more, where the stream
    /// last said something was: sent ahead of the reasoning a recognised
    /// tag opens, so that a reader stopping between the two keeps no part
    /// of the tag as reply text.
    pub(crate) fn let_go_held(&mut self) -> Option<String> {
        if self.stated_held.is_empty() {
            return None;
        }
        self.stated_held.clear();
        Some(String::new())
    }

    /// The statement of what reply text is held back, where it differs
    /// from the one the stream last made; `gave_text` says the pieces just
    /// sent gave reply text, which ends what was held before them.
    pub(crate) fn held_change(&mut self, gave_text: bool) -> Option<String> {
        if gave_text {
            self.stated_held.clear();
        }
        let held = self.held_reply();
        if held == self.stated_held {
            return None;
        }
        let held = held.to_owned();
        self.stated_held.clone_from(&held);
        Some(held)
    }

    /// The text read out ahead of the reply, where an opening block was:
    /// the block as the server sent it, with the whitespace around it, so
    /// that the reply's text sent back after it reads as it came.
    pub(crate) fn opening(&self) -> &str {
        &self.opening
    }

    /// Moves the line breaks between a closed block and the reply into the
    /// opening, leaving the spaces that indent the reply's first line.
    fn separate_lines_after_block(&mut self) {
        let leading = self.pending.len() - self.pending.trim_start().len();
        let breaks = self.pending[..leading].rfind('\n').map_or(0, |at| at + 1);
        self.opening.extend(self.pending.drain(..breaks));
    }
}

/// Add a kept opening to the same leading block, in transcript order.
pub(crate) fn join_openings(earlier: &mut String, later: &str) {
    if earlier.is_empty() {
        earlier.push_str(later);
    } else if let Some(body) = later.trim_start().strip_prefix(OPEN) {
        if let Some(close) = earlier.find(CLOSE) {
            earlier.truncate(close);
        }
        earlier.push_str("\n\n");
        earlier.push_str(body);
    }
}

/// A whole reply's text, split as a stream of it would be.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct SplitReply {
    /// The opening block's reasoning, where there was one.
    pub(crate) reasoning: Option<String>,
    /// What the model said.
    pub(crate) reply: String,
    /// The text read out ahead of the reply, as [`InlineThinking::opening`]
    /// gives it.
    pub(crate) opening: String,
}

/// A whole reply's text without its opening `<think>` block, and the
/// block's reasoning where there was one.
pub(crate) fn split_reply(text: &str) -> SplitReply {
    let mut splitter = InlineThinking::default();
    let mut pieces = splitter.push(text);
    pieces.extend(splitter.finish());
    let mut split = SplitReply {
        opening: splitter.opening().to_owned(),
        ..SplitReply::default()
    };
    for piece in pieces {
        match piece {
            ReplyPiece::Reasoning(text) => split
                .reasoning
                .get_or_insert_with(String::new)
                .push_str(&text),
            ReplyPiece::Text(text) => split.reply.push_str(&text),
        }
    }
    split
}

impl InlineThinking {
    /// `pieces` with `reasoning` added, noting that the block has begun to
    /// go out as reasoning.
    fn give_reasoning(&mut self, pieces: &mut Vec<ReplyPiece>, reasoning: String) {
        self.gave_reasoning |= !reasoning.is_empty();
        push_piece(pieces, ReplyPiece::Reasoning(reasoning));
    }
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
            split_reply(" <think>x</think>\n\ny"),
            SplitReply {
                reasoning: Some("x".to_owned()),
                reply: "y".to_owned(),
                opening: " <think>x</think>\n\n".to_owned(),
            }
        );
        assert_eq!(
            split_reply("plain"),
            SplitReply {
                reply: "plain".to_owned(),
                ..SplitReply::default()
            }
        );
    }

    #[test]
    fn the_reply_keeps_the_indent_of_its_first_line() {
        assert_eq!(
            streamed(&["<think>a</think>\n", "\n  ", "  let x = 1;\n"]),
            ("a".to_owned(), "    let x = 1;\n".to_owned())
        );
        let split = split_reply("<think>a</think>\n\n\tindented");
        assert_eq!(split.reply, "\tindented");
        assert_eq!(split.opening, "<think>a</think>\n\n");
        assert_eq!(
            split_reply("<think>a</think> on the same line").reply,
            " on the same line"
        );
    }

    #[test]
    fn a_reply_whose_reasoning_came_apart_keeps_a_block_it_opens_with() {
        let mut splitter = InlineThinking::default();
        let mut pieces = splitter.push("  <thi");
        pieces.extend(splitter.reasoning_given_apart());
        pieces.extend(splitter.push("nk>an example</think> of the tags"));
        pieces.extend(splitter.finish());
        assert_eq!(
            pieces,
            [
                ReplyPiece::Text("  <thi".to_owned()),
                ReplyPiece::Text("nk>an example</think> of the tags".to_owned()),
            ]
        );
        assert_eq!(splitter.opening(), "");
    }

    /// A tag read but nothing yet given out as reasoning is still the
    /// reply's when the server then gives reasoning apart; once reasoning
    /// has gone out, the reading stands.
    #[test]
    fn reasoning_given_apart_settles_only_what_has_not_gone_out() {
        let mut splitter = InlineThinking::default();
        let mut pieces = splitter.push("<think>");
        pieces.extend(splitter.reasoning_given_apart());
        pieces.extend(splitter.push("a tag</think> shown"));
        pieces.extend(splitter.finish());
        assert_eq!(
            pieces,
            [
                ReplyPiece::Text("<think>".to_owned()),
                ReplyPiece::Text("a tag</think> shown".to_owned()),
            ]
        );
        assert_eq!(splitter.opening(), "");

        let mut splitter = InlineThinking::default();
        let mut pieces = splitter.push("<think>weigh");
        pieces.extend(splitter.reasoning_given_apart());
        pieces.extend(splitter.push(" it</think>Answer"));
        pieces.extend(splitter.finish());
        assert_eq!(
            pieces,
            [
                ReplyPiece::Reasoning("weigh".to_owned()),
                ReplyPiece::Reasoning(" it".to_owned()),
                ReplyPiece::Text("Answer".to_owned()),
            ]
        );
        assert_eq!(splitter.opening(), "<think>weigh it</think>");
    }

    /// An empty block held while only whitespace follows it has given
    /// nothing out as reasoning, so it is still the reply's.
    #[test]
    fn a_held_empty_block_is_the_replys_when_reasoning_comes_apart() {
        let mut splitter = InlineThinking::default();
        let mut pieces = splitter.push("<think></think>\n");
        pieces.extend(splitter.reasoning_given_apart());
        pieces.extend(splitter.push("  shown"));
        pieces.extend(splitter.finish());
        assert_eq!(
            pieces,
            [
                ReplyPiece::Text("<think></think>\n".to_owned()),
                ReplyPiece::Text("  shown".to_owned()),
            ]
        );
        assert_eq!(splitter.opening(), "");
    }

    #[test]
    fn whitespace_after_a_block_that_ends_the_reply_is_the_blocks() {
        let split = split_reply("<think>only this</think>\n\n");
        assert_eq!(split.reasoning.as_deref(), Some("only this"));
        assert_eq!(split.reply, "");
        assert_eq!(split.opening, "<think>only this</think>\n\n");
    }
}
