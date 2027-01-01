//! All writing goes through the turn's captured step. Reduce consecutive
//! portions in order if either a transcript or the set of original summaries
//! is too long for the writer. Never replace the stored originals with these
//! intermediate results.

use super::{Agent, AgentError, ChatMessage, CompletionRequest, SuccessionCall, succession};
use std::collections::VecDeque;
use swage_context::succession::SuccessionError;
use swage_context::succession::compacting::{Beside, CompactionWording, Piece, PieceKind};
use swage_context::tokeniser::{TiktokenTokeniser, Tokeniser};
use swage_core::{Effort, EffortCapability, EffortControl, ResolvedEffort, Role, resolve_effort};
use swage_protocol::client::context::SuccessionStage;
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
    calls: Vec<SuccessionCall>,
    /// The request being answered, on record even if nothing answers it.
    asking: Option<SuccessionCall>,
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
            asking: None,
        }
    }

    pub fn take_calls(&mut self) -> Vec<SuccessionCall> {
        self.calls.extend(self.asking.take());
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
        let texts = stretches
            .iter()
            .map(|s| succession::compacting::Shown::Summary {
                number: s.sequence,
                text: &s.summary,
            })
            .collect::<Vec<_>>();
        let size = self.codec.count_text(&self.wording.note(&texts, None));
        size >= text_allowance(self.window as u64) as usize
    }

    /// One summary in place of several of consecutive parts, or of one that
    /// is too long.
    pub async fn joined(
        &mut self,
        texts: impl Iterator<Item = &str>,
    ) -> Result<String, AgentError> {
        let source = texts.map(|text| Piece {
            text: text.to_owned(),
            kind: PieceKind::PartSummary,
        });
        self.write(summaries(source), &[], None)
            .await?
            .ok_or_else(|| AgentError::CompactionFailed(NO_SHORTER.into()))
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
            let excerpt = format!("{head}\n…\n{tail}");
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
                let answer = match self.ask(request).await {
                    Err(error) if length_refusal(&error) => {
                        // The refused portion includes the questions that
                        // still apply. Refit them to the smaller budget along
                        // with the remaining work, including later corrections.
                        self.window = (self.window - self.window / 4).min(input);
                        for piece in portion.into_iter().zip(boundaries).rev() {
                            remaining.push_front(piece);
                        }
                        budget = self.budget(kind, &mut beside, &mut remaining)?;
                        continue;
                    }
                    outcome => outcome?,
                };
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
                        // A transcript message starts with its speaker. A
                        // tool result carried on a user role is still a tool.
                        let tail = match piece.kind {
                            PieceKind::Message { kept: false }
                                if self.wording.labels_messages() =>
                            {
                                let (speaker, _) = head.split_once(']').ok_or_else(|| {
                                    AgentError::CompactionFailed(
                                        "The speaker cannot fit in the summary request.".into(),
                                    )
                                })?;
                                let prefix = format!("{speaker}] continued: ");
                                if head.len() <= prefix.len() && piece.text.starts_with(&prefix) {
                                    return Err(AgentError::CompactionFailed(
                                        "A message cannot fit in the summary request.".into(),
                                    ));
                                }
                                prefix + tail
                            }
                            _ => tail.to_owned(),
                        };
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

    async fn ask(&mut self, request: CompletionRequest) -> Result<String, AgentError> {
        self.asking = Some(SuccessionCall {
            stage: SuccessionStage::Summary,
            model: request
                .model
                .clone()
                .unwrap_or_else(|| self.agent.provider.model_id().to_owned()),
            input_tokens: None,
            output_tokens: None,
            cost: None,
            report: None,
            failure_reason: Some("The turn ended before this was answered.".into()),
            request: Some(succession::summary_request_record(&request)),
            response: None,
            provider_stop_reason: None,
            duration_ms: None,
        });
        let text = if let Some(step) = self.agent.compaction_summariser.as_deref() {
            let answer = match step.summarise(request).await {
                Ok(answer) => answer,
                Err(error) => {
                    if let Some(mut call) = self.asking.take() {
                        call.failure_reason = Some(error.to_string());
                        self.calls.push(call);
                    }
                    return Err(error.into());
                }
            };
            self.asking = None;
            self.calls.extend(answer.calls);
            if let Some(reason) = step.required_step_failure() {
                return Err(AgentError::RequiredStepFailed(reason.to_owned()));
            }
            answer.summary.map_err(AgentError::CompactionFailed)?
        } else {
            let answer = succession::complete_summary(
                self.agent.provider.as_ref(),
                request,
                &mut self.calls,
            )
            .await;
            self.asking = None;
            match answer {
                Ok(text) => text,
                Err(SuccessionError::Provider(error)) if error.is_key_failure() => {
                    return Err(error.into());
                }
                Err(error) => return Err(AgentError::CompactionFailed(error.to_string())),
            }
        };
        Ok(self.agent.scan_output(text.trim()))
    }
}

/// A captured step reports a failed completion in its answer. An
/// embedder can return a provider error directly. Required steps and
/// key failures must still stop the turn.
fn length_refusal(error: &AgentError) -> bool {
    match error {
        AgentError::CompactionFailed(reason) => swage_provider::is_context_length_refusal(reason),
        AgentError::ProviderFailed(error) if !error.is_key_failure() => {
            swage_provider::is_context_length_refusal(&error.to_string())
        }
        _ => false,
    }
}

/// The start of `text` that `budget` holds, and the rest. Prefer the end of
/// a paragraph, then a break between words or fields. A receipt, path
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
        return Err(AgentError::CompactionFailed(
            "A message cannot fit in the summary request.".into(),
        ));
    }
    if end < text.len() {
        let head = &text[..end];
        let boundary = |c: char| c.is_whitespace() || r#""'`,;=[]{}()<>"#.contains(c);
        if let Some(split) = head.rfind("\n\n").filter(|&at| at > end / 2) {
            end = split + 2;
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
