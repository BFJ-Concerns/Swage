//! All writing goes through the turn's captured step. Reduce consecutive
//! portions in order if either a transcript or the set of original summaries
//! is too long for the writer. Never replace the stored originals with these
//! intermediate results.

use super::{
    Agent, AgentError, ChatMessage, CompletionRequest, Passing, SuccessionCall, succession,
};
use std::collections::VecDeque;
use swage_context::succession::SuccessionError;
use swage_context::succession::compacting::{
    Beside, CompactionWording, Piece, PieceKind, unindented,
};
use swage_context::tokeniser::{TiktokenTokeniser, Tokeniser};
use swage_core::{Effort, EffortCapability, EffortControl, ResolvedEffort, Role, resolve_effort};
use swage_storage::model::ConversationStretch;

pub(super) const NO_SHORTER: &str = "The summary did not shorten the conversation.";

// Room for a piece's tags, separators and speaker.
const FRAMING: usize = 16;

pub(super) fn text_allowance(window: u64) -> u64 {
    (window / 12).clamp(1, 4096)
}

// Only the last fragment of a historical question or completed answer
// changes the context for the following portion. Keep its source so a
// question spanning several requests can be repeated from the original.
#[derive(Clone, Copy)]
pub(super) enum Boundary<'m> {
    None,
    Input {
        original: &'m ChatMessage,
        split: bool,
    },
    Reply,
}

impl<'m> Boundary<'m> {
    pub(super) fn of(message: &'m ChatMessage, kept: bool) -> Self {
        if kept || message.carries_tool_result() {
            return Self::None;
        }
        match message.role() {
            Role::User => Self::Input {
                original: message,
                split: false,
            },
            Role::Assistant if message.raised_call_ids().next().is_none() => Self::Reply,
            _ => Self::None,
        }
    }
}

type Pending<'m> = (Piece, Boundary<'m>);

fn summaries<'m>(pieces: impl IntoIterator<Item = Piece>) -> Vec<Pending<'m>> {
    pieces
        .into_iter()
        .map(|piece| (piece, Boundary::None))
        .collect()
}

pub(super) struct Writer<'a> {
    agent: &'a Agent,
    model: Option<&'a str>,
    focus: Option<&'a str>,
    wording: &'static CompactionWording,
    /// As little thinking as the model can do. These texts retell what is in
    /// front of it, and thinking is paid for out of the same reply.
    effort: ResolvedEffort,
    codec: TiktokenTokeniser,
    /// Shared by all portions and joins of this cut. A refusal can lower it.
    window: usize,
    /// A Stop can drop the writer's request where it stands, so each call is
    /// put here as it is made.
    calls: Vec<SuccessionCall>,
    /// The most the conversation's own model has answered here: what it was
    /// sent, and that with the room asked for its reply.
    taken: (u64, u64),
}

impl<'a> Writer<'a> {
    pub fn new(
        agent: &'a Agent,
        model: Option<&'a str>,
        focus: Option<&'a str>,
        wording: &'static CompactionWording,
        refused_input: Option<u64>,
    ) -> Self {
        let model_id = model.unwrap_or_else(|| agent.provider.model_id());
        let effort = agent
            .compaction_summariser
            .as_deref()
            .and_then(super::CompactionSummariser::effort)
            .unwrap_or_else(|| {
                let capability = agent.provider.effort_capability(model_id);
                resolve_effort(
                    Effort::Off,
                    capability.as_ref().unwrap_or(&EffortCapability::None),
                )
            });
        // Usually the writer is the very model that refused the conversation.
        // Start below that input, but allow room for the writing instruction
        // even if our local count grossly underestimated the request.
        let mut window = agent.config.planning_window();
        if let Some(input) = refused_input {
            window = window.min((input - input / 4).max(4096));
        }
        Self {
            window: window as usize,
            agent,
            model,
            focus,
            wording,
            effort,
            codec: TiktokenTokeniser::new(model_id),
            calls: Vec::new(),
            taken: (0, 0),
        }
    }

    /// Whether `request`, of `tokens`, and its reply take no more than the
    /// conversation's model has just been sent and answered. After a refusal
    /// that is all we know of its window. A model counts all the room asked
    /// for the reply, so none of it is left out here, and an adapter can ask
    /// for room that the request doesn't name.
    pub fn is_known_to_fit(&self, tokens: u64, request: &CompletionRequest) -> bool {
        let (input, whole) = self.taken;
        let sent = self.agent.provider.provider_request_snapshot(request, true);
        let reply = reply_room(&sent).max(request.max_tokens.map(u64::from));
        if reply.is_none() && sent["body"].is_null() {
            // The adapter can't say yet what it will ask for.
            return false;
        }
        let room = reply.map_or_else(
            || crate::config::input_capacity(whole, None),
            |reply| whole.saturating_sub(reply),
        );
        tokens <= input.min(room)
    }

    /// Note what an answered call shows of the model's window. Go by the
    /// request as it left, since a step or a plugin can shorten ours or send
    /// it to another model.
    fn answered(&mut self, calls_before: usize) {
        let answered = self.calls[calls_before..]
            .iter()
            .filter(|call| call.to_conversation_model && call.failure_reason.is_none());
        for call in answered {
            let Some(request) = &call.request else {
                continue;
            };
            let sent = sent_text(request, &self.codec);
            // A provider can also read less than it was sent.
            let read = call.input_tokens.map_or(sent, |read| sent.min(read.into()));
            let whole = read + reply_room(request).unwrap_or_default();
            self.taken = (self.taken.0.max(read), self.taken.1.max(whole));
        }
    }

    pub fn take_calls(&mut self) -> Vec<SuccessionCall> {
        std::mem::take(&mut self.calls)
    }

    /// None means a complete reply was no shorter than the stretch.
    /// The caller may keep the original text alongside a later summary.
    pub async fn summary(
        &mut self,
        source: Vec<Pending<'_>>,
        carried: &[ChatMessage],
    ) -> Result<Option<String>, AgentError> {
        // The request and corrections are already in the source, at the
        // points from which they apply. Count and carry them only once.
        let standing = carried
            .iter()
            .filter(|m| m.role() == Role::System)
            .cloned()
            .collect::<Vec<_>>();
        self.write(source, &standing, None).await
    }

    pub fn worth_joining(&self, stretches: &[ConversationStretch]) -> bool {
        let texts = stretches.iter().map(super::shown).collect::<Vec<_>>();
        let size = self.codec.count_text(&self.wording.note(&texts, None));
        size >= text_allowance(self.window as u64) as usize
    }

    /// One summary in place of several of consecutive parts, or of one that
    /// is too long. A part nothing shorter could be written of is the
    /// messages themselves, and its writer is told so.
    async fn joined(&mut self, parts: impl Iterator<Item = Piece>) -> Result<String, AgentError> {
        self.write(summaries(parts), &[], None)
            .await?
            .ok_or_else(|| AgentError::CompactionFailed(NO_SHORTER.into()))
    }

    pub async fn joined_stretches(
        &mut self,
        stretches: &[ConversationStretch],
    ) -> Result<String, AgentError> {
        self.joined(stretches.iter().map(|s| part(&s.summary, s.verbatim)))
            .await
    }

    pub async fn joined_passing(&mut self, passing: &[Passing]) -> Result<String, AgentError> {
        self.joined(passing.iter().map(|p| part(&p.text, p.verbatim)))
            .await
    }

    /// The account of the whole conversation, from every stored summary.
    pub async fn account(
        &mut self,
        stretches: &[ConversationStretch],
        carried: &[ChatMessage],
    ) -> Result<String, AgentError> {
        let previous = stretches.iter().rev().find_map(|s| s.account.as_deref());
        let source = stretches.iter().map(|stretch| Piece {
            text: stretch.summary.clone(),
            kind: PieceKind::Summary {
                number: stretch.sequence,
            },
        });
        self.write(summaries(source), carried, previous)
            .await?
            .ok_or_else(|| AgentError::CompactionFailed(NO_SHORTER.into()))
    }

    fn request(&self, pieces: &[Piece], beside: Beside<'_>) -> CompletionRequest {
        let window = self.window;
        let text = text_allowance(window as u64) as u32;
        // A model that can't be kept from thinking does it in the same reply
        // and would leave no room for the text.
        let thinking = match self.effort.control {
            EffortControl::Disabled => 0,
            _ => (window / 8).min(8192) as u32,
        };
        // The turn leaves an adapter-supplied limit implicit. A summary
        // names its own allowance, so apply that limit here too.
        let limit = self
            .agent
            .config
            .max_tokens
            .or_else(|| {
                let provider = &self.agent.provider;
                provider.output_limit(self.model.unwrap_or_else(|| provider.model_id()))
            })
            .unwrap_or(u32::MAX);
        let mut request = self.wording.request(pieces, beside, text.min(limit));
        request.model = self.model.map(str::to_owned);
        request.effort = Some(self.effort.clone());
        request.max_tokens = Some((text + thinking).min(limit));
        request
    }

    fn counting_margin(&self) -> usize {
        self.window / 10
    }

    /// The tokens a request has for pieces of `kind` beside everything else.
    fn room(&self, kind: PieceKind, beside: Beside<'_>) -> usize {
        let nothing = Piece {
            text: String::new(),
            kind,
        };
        let request = self.request(&[nothing], beside);
        self.window.saturating_sub(
            self.codec.count_messages(&request.messages)
                + request.max_tokens.unwrap_or_default() as usize
                + self.counting_margin(),
        )
    }

    /// A piece with the tag it may come in.
    fn cost(&self, piece: &Piece) -> usize {
        self.codec.count_text(&piece.text) + FRAMING
    }

    /// What has to be told in fewer words. A kept message stays as it is.
    fn size<'p>(&self, pieces: impl Iterator<Item = &'p Piece>) -> usize {
        let told = pieces.filter(|piece| !piece.is_kept());
        told.map(|piece| self.codec.count_text(&piece.text)).sum()
    }

    fn budget(
        &self,
        kind: PieceKind,
        beside: &mut Beside<'_>,
        pieces: &mut VecDeque<Pending<'_>>,
    ) -> Result<usize, AgentError> {
        // Standing material is an aid to avoiding repetition. It must
        // never crowd out the transcript itself.
        if self.room(kind, *beside) < self.window / 2 {
            beside.carried = &[];
        }
        let budget = self.room(kind, *beside);
        let questions = pieces
            .iter()
            .map(|(piece, _)| piece)
            .filter(|p| p.is_kept());
        let count = questions.clone().count();
        let available = budget + self.counting_margin().saturating_sub(32);
        if budget < 32 || (count > 0 && available < 64) {
            return Err(AgentError::CompactionFailed(
                "There is no room for the summary request on this model.".into(),
            ));
        }
        if count == 0 {
            return Ok(budget);
        }
        // Use some of the counting margin if this lets us repeat the
        // entire request with a useful portion of the result. The reply
        // allowance and room for framing still stand.
        let needed: usize = questions.map(|p| self.cost(p)).sum();
        if needed + 128 <= available {
            return Ok(budget.max((needed + 256).min(available)));
        }
        // Otherwise share the space between the question and the work.
        let budget = budget.max(64);
        self.fit_questions(pieces, count, budget / 2);
        Ok(budget)
    }

    /// Give short corrections their full text before sharing the rest
    /// between longer messages.
    fn fit_questions(&self, pieces: &mut VecDeque<Pending<'_>>, count: usize, mut room: usize) {
        // At the smallest sizes prefer the original request and the most
        // recent corrections to a fragment of every message.
        let capacity = room / 32;
        if count > capacity {
            let mut index = 0;
            pieces.retain(|(p, _)| {
                if !p.is_kept() {
                    return true;
                }
                index += 1;
                index == 1 || count - index < capacity - 1
            });
        }
        let mut questions = pieces
            .iter_mut()
            .map(|(piece, _)| piece)
            .filter(|p| p.is_kept())
            .collect::<Vec<_>>();
        questions.sort_by_cached_key(|p| self.cost(p));
        let total = questions.len();
        for (i, question) in questions.into_iter().enumerate() {
            let allowance = room / (total - i);
            if self.cost(question) > allowance {
                // Mask first so an excerpt cannot split a registered value.
                self.agent
                    .storage
                    .registered_secret_values()
                    .mask(&mut question.text);
                self.excerpt(&mut question.text, allowance - FRAMING);
            }
            room -= self.cost(question);
        }
    }

    /// A paste can precede or follow the instruction. Keep both ends in
    /// the writer's copy. The continuing agent retains the whole message.
    fn excerpt(&self, text: &mut String, budget: usize) {
        if self.codec.count_text(text) <= budget {
            return;
        }
        let mut bytes = (text.len() / 2).min(budget * 4);
        loop {
            let head = &text[..text.floor_char_boundary(bytes)];
            let tail = &text[text.ceil_char_boundary(text.len() - bytes)..];
            // On the mark's own line, so that the rest of a pasted line
            // never opens as a message would.
            let excerpt = format!("{head}\n… {tail}");
            let tokens = self.codec.count_text(&excerpt);
            if tokens <= budget {
                *text = excerpt;
                return;
            }
            bytes = (bytes * budget / tokens).min(bytes - 1);
        }
    }

    async fn write(
        &mut self,
        source: Vec<Pending<'_>>,
        carried: &[ChatMessage],
        mut previous: Option<&str>,
    ) -> Result<Option<String>, AgentError> {
        let Some(kind) = source
            .iter()
            .map(|(piece, _)| piece)
            .find(|piece| !piece.is_kept() && !piece.text.trim().is_empty())
            .map(|piece| piece.kind)
        else {
            return Err(AgentError::CompactionFailed(
                "There was nothing to sum up.".into(),
            ));
        };
        let mut beside = Beside {
            carried,
            previous_account: None,
            focus: self.focus,
        };
        let whole = self.size(source.iter().map(|(piece, _)| piece));
        let mut before = whole;
        let mut pieces = source;
        loop {
            let mut remaining = VecDeque::from(pieces);
            let mut budget = self.budget(kind, &mut beside, &mut remaining)?;
            let mut parts = Vec::new();
            while !remaining.is_empty() {
                let (portion, boundaries): (Vec<_>, Vec<_>) = self
                    .portion(&mut remaining, budget, !parts.is_empty())?
                    .into_iter()
                    .unzip();
                if portion.iter().all(Piece::is_kept) {
                    return Err(AgentError::CompactionFailed(NO_SHORTER.into()));
                }
                // The account before says nothing of a part of the summaries
                // that it wouldn't take for the whole.
                let with_previous = Beside {
                    previous_account: previous,
                    ..beside
                };
                let request = if previous.is_some()
                    && parts.is_empty()
                    && remaining.is_empty()
                    && portion.iter().map(|piece| self.cost(piece)).sum::<usize>()
                        <= self.room(kind, with_previous)
                {
                    self.request(&portion, with_previous)
                } else {
                    self.request(&portion, beside)
                };
                // Whether the answer kept to its allowance is the model's to
                // say, and a cut one never gets this far: another count of
                // the same text can come out well above the model's own.
                let input = self.codec.count_messages(&request.messages);
                let asked = input + request.max_tokens.unwrap_or_default() as usize;
                let calls_before = self.calls.len();
                let answer = match self.ask(request).await? {
                    Err(SuccessionError::Provider(error))
                        if swage_provider::refused_for_length(&error) =>
                    {
                        // The refused portion includes the questions that
                        // still apply. Refit them to the smaller budget along
                        // with the remaining work, including later corrections.
                        // The room asked for the reply counts towards what a
                        // model refuses, as the input does.
                        self.window = (self.window - self.window / 4).min(asked);
                        for piece in portion.into_iter().zip(boundaries).rev() {
                            remaining.push_front(piece);
                        }
                        budget = self.budget(kind, &mut beside, &mut remaining)?;
                        continue;
                    }
                    outcome => outcome.map_err(|e| AgentError::CompactionFailed(e.to_string()))?,
                };
                self.answered(calls_before);
                if answer.trim().is_empty() {
                    return Err(AgentError::CompactionFailed(
                        "The summary was empty.".into(),
                    ));
                }
                parts.push(Piece::standing_for(&portion, answer));
                if remaining.is_empty() {
                    break;
                }
                // A historical request is material once, in its own place.
                // After that it guides further portions just like a live
                // request, until its answer is complete.
                let mut refit = false;
                for (piece, boundary) in portion.into_iter().zip(boundaries).rev() {
                    match boundary {
                        Boundary::Reply => break,
                        Boundary::Input { original, .. } => {
                            remaining.push_front((Piece::message(original, true), Boundary::None));
                            refit = true;
                        }
                        Boundary::None if piece.is_kept() => {
                            remaining.push_front((piece, boundary))
                        }
                        Boundary::None => {}
                    }
                }
                if refit {
                    budget = self.budget(kind, &mut beside, &mut remaining)?;
                }
            }
            previous = None;
            // The last text only has to be shorter than all it stands for.
            // Each step before it has to get nearer to one.
            let size = self.size(parts.iter());
            if parts.len() == 1 {
                return Ok((size < whole).then(|| parts.remove(0).text));
            }
            if size >= before {
                return Ok(None);
            }
            before = size;
            pieces = summaries(parts);
        }
    }

    /// As many whole pieces as `budget` holds. One that is too large by
    /// itself can span requests.
    fn portion<'m>(
        &self,
        remaining: &mut VecDeque<Pending<'m>>,
        budget: usize,
        continuing: bool,
    ) -> Result<Vec<Pending<'m>>, AgentError> {
        let repeats_question = continuing && remaining.front().is_some_and(|(p, _)| p.is_kept());
        let mut portion = Vec::new();
        let mut left = budget;
        let mut only_context = true;
        let mut answered = 0;
        while let Some((piece, boundary)) = remaining.pop_front() {
            // Bound the text tokenised here, for a very large old message.
            let cost = (piece.is_kept() || piece.text.len() <= budget.saturating_mul(8))
                .then(|| self.cost(&piece));
            // One that needs several requests anyway can start in this one.
            let starts_here =
                only_context || (cost.is_none_or(|cost| cost > budget) && left > budget / 2);
            match cost {
                Some(cost) if cost <= left => {
                    left -= cost;
                    only_context &= piece.is_kept();
                    portion.push((piece, boundary));
                    match boundary {
                        // The end of a long paste can lack the question.
                        // Start the work with the fitted copy of both ends.
                        Boundary::Input { split: true, .. } => break,
                        Boundary::Reply if repeats_question => break,
                        Boundary::Reply => answered = portion.len(),
                        _ => {}
                    }
                }
                _ if answered > 0 || !starts_here || piece.is_kept() => {
                    remaining.push_front((piece, boundary));
                    break;
                }
                _ => {
                    let (head, tail) =
                        split(&piece.text, left.saturating_sub(FRAMING), &self.codec)?;
                    if !tail.is_empty() {
                        let tail = self.wording.continued(head, tail).ok_or_else(no_headway)?;
                        let boundary = match boundary {
                            Boundary::Input { original, .. } => Boundary::Input {
                                original,
                                split: true,
                            },
                            other => other,
                        };
                        remaining.push_front((
                            Piece {
                                text: tail,
                                kind: piece.kind,
                            },
                            boundary,
                        ));
                        portion.push((
                            Piece {
                                text: head.to_owned(),
                                kind: piece.kind,
                            },
                            Boundary::None,
                        ));
                    } else {
                        portion.push((piece, boundary));
                    }
                    break;
                }
            }
        }
        // Prefer the end of a complete exchange when the rest needs
        // another portion. Start the next one with its own question.
        if !remaining.is_empty() && answered > 0 {
            for piece in portion.drain(answered..).rev() {
                remaining.push_front(piece);
            }
        }
        Ok(portion)
    }

    /// Why a text could not be had, where the turn can go on without it.
    /// A provider's own refusal keeps its type: a step can fail in the same
    /// words for a reason no shorter request would answer.
    async fn ask(
        &mut self,
        request: CompletionRequest,
    ) -> Result<Result<String, SuccessionError>, AgentError> {
        let answer = if let Some(step) = self.agent.compaction_summariser.as_deref() {
            let answer = step.summarise(request, &mut self.calls).await;
            if let Some(reason) = step.required_step_failure() {
                return Err(AgentError::RequiredStepFailed(reason.to_owned()));
            }
            answer
        } else {
            succession::complete_conversation_summary(
                self.agent.provider.as_ref(),
                request,
                &mut self.calls,
            )
            .await
        };
        match answer {
            Err(SuccessionError::Provider(error)) if error.is_key_failure() => Err(error.into()),
            answer => Ok(answer.map(|text| self.agent.scan_output(&unindented(&text)))),
        }
    }
}

fn part(text: &str, verbatim: bool) -> Piece {
    Piece {
        text: text.to_owned(),
        kind: if verbatim {
            PieceKind::PartMessages
        } else {
            PieceKind::PartSummary
        },
    }
}

/// The tokens of the text in a request, whichever protocol it was written
/// for. What can't be recognised counts for nothing.
fn sent_text(request: &serde_json::Value, codec: &dyn Tokeniser) -> u64 {
    use serde_json::Value;
    match request {
        Value::Array(parts) => parts.iter().map(|part| sent_text(part, codec)).sum(),
        Value::Object(fields) => fields
            .iter()
            .map(|(name, value)| match (name.as_str(), value) {
                (
                    "content" | "text" | "system" | "instructions" | "input" | "prompt",
                    Value::String(text),
                ) => codec.count_text(text) as u64,
                _ => sent_text(value, codec),
            })
            .sum(),
        _ => 0,
    }
}

/// The room a request as its adapter wrote it asks for the reply, where it
/// names any.
fn reply_room(request: &serde_json::Value) -> Option<u64> {
    let body = &request["body"];
    [body, &body["generationConfig"]]
        .into_iter()
        .flat_map(|fields| {
            [
                "max_tokens",
                "max_completion_tokens",
                "max_output_tokens",
                "maxOutputTokens",
            ]
            .map(|name| fields[name].as_u64())
        })
        .flatten()
        .max()
}

fn no_headway() -> AgentError {
    AgentError::CompactionFailed("A message cannot fit in the summary request.".into())
}

/// The start of `text` that `budget` holds, and the rest. Prefer the end of
/// a paragraph, then of a line, then a break between words or fields. A receipt, path
/// or other identifier split across portions can disappear from both.
/// Bound the text tokenised at each probe.
fn split<'a>(
    text: &'a str,
    budget: usize,
    codec: &dyn Tokeniser,
) -> Result<(&'a str, &'a str), AgentError> {
    let mut end = text.floor_char_boundary(text.len().min(budget.saturating_mul(8)));
    loop {
        let tokens = codec.count_text(&text[..end]);
        if tokens <= budget {
            break;
        }
        end = text.floor_char_boundary((end * budget / tokens).min(end - 1));
    }
    if end == 0 {
        return Err(no_headway());
    }
    if end < text.len() {
        let head = &text[..end];
        let boundary = |c: char| c.is_whitespace() || r#""'`,;=[]{}()<>"#.contains(c);
        let paragraph = ["\n\n", "\n"]
            .into_iter()
            .find_map(|gap| Some(head.rfind(gap).filter(|&at| at > end / 2)? + gap.len()));
        if let Some(split) = paragraph {
            end = split;
        } else if !text[end..].starts_with(boundary)
            && let Some((at, separator)) = head.rmatch_indices(boundary).next()
            && at >= end / 2
        {
            // With no nearby break (e.g. a very long value) still make
            // progress rather than sending just the continuation label.
            end = at + separator.len();
        }
    }
    Ok(text.split_at(end))
}

#[cfg(test)]
mod tests {
    use super::*;
    use swage_provider::{
        LlmProvider, ProviderConfig, anthropic::AnthropicProvider, google::GoogleProvider,
        openai::OpenAiProvider, responses::ResponsesProvider,
    };

    /// Each protocol has its own names for the text and the reply's room.
    #[test]
    fn the_text_and_the_replys_room_are_read_from_every_protocols_request() {
        let config = || ProviderConfig::new("key", "model", "http://127.0.0.1:9");
        let adapters: [Box<dyn LlmProvider>; 4] = [
            Box::new(AnthropicProvider::from_config(config())),
            Box::new(GoogleProvider::from_config(config())),
            Box::new(OpenAiProvider::from_config(config())),
            Box::new(ResponsesProvider::from_config(config())),
        ];
        let codec = TiktokenTokeniser::new("model");
        let texts = ["Write a summary.", "The deeds are signed."];
        let size: usize = texts.iter().map(|text| codec.count_text(text)).sum();
        for adapter in adapters {
            let sent = adapter.provider_request_snapshot(
                &CompletionRequest {
                    messages: vec![
                        ChatMessage::new(Role::System, texts[0]),
                        ChatMessage::new(Role::User, texts[1]),
                    ],
                    model: None,
                    effort: None,
                    max_tokens: Some(700),
                    temperature: None,
                    stop_sequences: None,
                    metadata: None,
                    tool_definitions: vec![],
                },
                false,
            );
            assert_eq!(sent_text(&sent, &codec), size as u64, "{sent}");
            assert_eq!(reply_room(&sent), Some(700), "{sent}");
        }
    }
}
