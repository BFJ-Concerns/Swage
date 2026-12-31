//! Compact the complete native request between rounds. A conversation's
//! saved stretches survive the turn, including a summary whose synthesis
//! was interrupted.

mod size;
mod writing;

use crate::{Agent, AgentError, AgentEvent, CompactionThreshold, context::TurnExecutionContext};
pub use size::{SuppliedReasoning, ThresholdEvaluation, exceeds_threshold_with_model};
use std::collections::{HashMap, HashSet};
use swage_context::compaction::{request_position, rounds};
use swage_context::succession::{
    self,
    compacting::{CompactionWording, Piece, SUMMARY_AND_ACCOUNT, Shown},
};

use swage_core::{ChatMessage, CompletionRequest, ProviderError, ResolvedEffort, Role};
use swage_protocol::client::context::{CompactionRecord, SuccessionCall};
use swage_storage::model::ConversationStretch;
use uuid::Uuid;

// ---------------------------------------------------------------------------

/// Drop preparation work as soon as its provider calls are withdrawn. Stop
/// records unanswered questions before signalling turn cancellation, so
/// let that finish before the caller settles the turn. Give Stop priority
/// even if the next stage could finish on its first poll.
pub async fn while_active<T>(
    stop: Option<&tokio_util::sync::CancellationToken>,
    work: impl Future<Output = T>,
) -> Option<T> {
    let Some(stop) = stop else {
        return Some(work.await);
    };
    let withdrawal = swage_provider::withdrawal::current().unwrap_or_else(|| stop.clone());
    tokio::select! {
        biased;
        () = stop.cancelled() => return None,
        () = withdrawal.cancelled() => {}
        result = work => return Some(result),
    }
    stop.cancelled().await;
    None
}
/// A replaceable writer for both kinds of summary. Returned calls are
/// recorded with the turn even when no usable text came back.
#[async_trait::async_trait]
pub trait CompactionSummariser: Send + Sync {
    async fn summarise(&self, request: CompletionRequest) -> Result<SummaryAnswer, ProviderError>;

    /// The words the texts are asked for and shown in.
    async fn wording(&self) -> Result<&'static CompactionWording, String> {
        Ok(&SUMMARY_AND_ACCOUNT)
    }

    /// The least effort the writing model can be asked for, where the
    /// embedder knows more of the model than its provider's adapter does.
    fn effort(&self) -> Option<ResolvedEffort> {
        None
    }

    fn required_step_failure(&self) -> Option<&str> {
        None
    }
}

impl std::fmt::Debug for dyn CompactionSummariser {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CompactionSummariser")
    }
}

/// What a conversation was told in passing that must still hold once it is
/// cut: an embedder that tells the model of changes to its instructions on
/// the messages of the conversation restates them here, since a summary or a
/// cut takes those messages away and leaves the instructions they changed.
pub trait StandingChanges: Send + Sync {
    /// Restate them on `messages[on]`, the current request, in
    /// place of wherever `messages` tells them now.
    fn restate(&self, messages: &mut [ChatMessage], on: usize);
}

impl std::fmt::Debug for dyn StandingChanges {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("StandingChanges")
    }
}

/// A summariser's answer: the summary, or why none could stand in for the
/// messages, and the model calls made either way.
pub struct SummaryAnswer {
    pub summary: Result<String, String>,
    pub calls: Vec<SuccessionCall>,
}

/// Material with no record in the thread, such as a note a plugin
/// supplied. Keep its summary or, where that would be longer, the note
/// itself. It holds for this turn alone and is never saved.
struct Passing {
    text: String,
    verbatim: bool,
    /// How many of the saved stretches it comes after.
    after: usize,
    /// The request or correction it followed, if any.
    on: Option<Uuid>,
}

impl Passing {
    fn shown(&self) -> Shown<'_> {
        if self.verbatim {
            Shown::Verbatim { text: &self.text }
        } else {
            Shown::Unstored { text: &self.text }
        }
    }
}

/// The state belongs to a turn, including retries of its current request.
#[derive(Default)]
pub(crate) struct Conversation {
    focus: Option<String>,
    // Only stretches with records in the thread belong in its account.
    stretches: Vec<ConversationStretch>,
    passing: Vec<Passing>,
    /// One text in place of all of `passing`, once there are several.
    passing_account: Option<Passing>,
    /// The assembly left the thread's history out. What this turn sums up
    /// then opens this turn alone, and is saved to nothing.
    apart: bool,
    opening: Option<Uuid>,
    /// Settled when a text is first asked for or shown.
    wording: Option<&'static CompactionWording>,
    // Set where the agent has the tool that opens this thread again.
    readable_thread: Option<Uuid>,
    pinned: HashSet<Uuid>,
    current: Option<Uuid>,
    /// Which visible request or correction each stretch of work follows.
    steps: HashMap<usize, Uuid>,
    /// Local joins after the account, keyed by first summary number.
    /// The full stretches still feed the next saved account.
    joins: HashMap<usize, (usize, String)>,
    /// Remove our own notes before writing from the messages again.
    reminder: Option<String>,
    followups: HashSet<Uuid>,
    tried_account: bool,
    restored: bool,
}

impl Conversation {
    pub fn new(focus: Option<String>) -> Self {
        Self {
            focus,
            ..Self::default()
        }
    }

    async fn wording(&mut self, agent: &Agent) -> Result<&'static CompactionWording, String> {
        if let Some(wording) = self.wording {
            return Ok(wording);
        }
        let wording = match agent.compaction_summariser.as_deref() {
            Some(step) => step.wording().await?,
            None => &SUMMARY_AND_ACCOUNT,
        };
        self.wording = Some(wording);
        Ok(wording)
    }

    pub fn pin(&mut self, id: Uuid) {
        self.pinned.insert(id);
    }

    /// A step can replace the request, but adding a note under the user
    /// role must not turn that note into the request we keep whole.
    fn pin_request(&mut self, messages: &[ChatMessage]) {
        if self
            .current
            .is_some_and(|id| messages.iter().any(|m| m.id() == id))
        {
            return;
        }
        self.current = request_position(messages).map(|at| messages[at].id());
        if let Some(id) = self.current {
            self.pin(id);
        }
    }

    /// Restore before asking sources what has arrived or running plugins.
    /// Use durable record identities, since edits, retries, and tool replay
    /// can all change the number and positions of messages.
    pub async fn restore(
        &mut self,
        agent: &Agent,
        thread_id: Uuid,
        messages: &mut Vec<ChatMessage>,
    ) -> Result<(), AgentError> {
        if self.restored {
            return Ok(());
        }
        self.restored = true;
        self.pin_request(messages);
        let stretches = agent.storage.conversation_stretches(thread_id).await?;
        let covered: HashMap<_, _> = stretches
            .iter()
            .flat_map(|s| s.covered.iter().map(move |&id| (id, s.sequence)))
            .collect();
        // An assembly can declare history left out and still pass on
        // messages of it. The account then stands for those it covers.
        self.apart =
            agent.history_left_out && !messages.iter().any(|m| covered.contains_key(&m.id()));
        if self.apart || stretches.is_empty() {
            return Ok(());
        }
        self.stretches = stretches;
        let mut kept = Vec::new();
        restate(agent, messages, self.current);
        // The replay puts a steer between the rounds it separated.
        // Recover that relationship before removing any covered rounds.
        // A user-role result belongs to its call, never to a new request.
        let mut on = None;
        for range in rounds(messages) {
            let first = &messages[range.start];
            let user = first.role() == Role::User && !first.carries_tool_result();
            if first.role() != Role::System
                && !self.pinned.contains(&first.id())
                && let Some(&number) = covered.get(&first.id())
            {
                if user {
                    on = None;
                } else if let Some(id) = on {
                    self.steps.insert(number, id);
                }
                continue;
            }
            if user {
                on = Some(first.id());
            }
            kept.extend_from_slice(&messages[range]);
        }
        self.readable_thread = readable(agent, thread_id);
        // What was saved can be shown whether or not more could be written.
        if let Err(error) = self.wording(agent).await {
            tracing::warn!(%error, "the wording of the conversation's summaries could not be selected");
        }
        self.place_opening(&mut kept, None);
        if let Some(dispatcher) = &agent.tool_dispatcher {
            dispatcher.conversation_compacted(&kept);
        }
        *messages = kept;
        Ok(())
    }

    /// Keep the newest summary of work in progress beside the request.
    /// On a later turn a complete account can cover that summary too.
    fn latest_steps(&self) -> Option<usize> {
        let n = self.stretches.len();
        self.steps
            .get(&n)
            .filter(|id| self.pinned.contains(id))
            .map(|_| n)
    }

    /// An account can stand for a prefix only while all its stretches
    /// belong in the same place. Keep the latest steps separate.
    fn account_limit(&self) -> usize {
        let n = self.stretches.len();
        let through = self.latest_steps().map_or(n, |last| (last - 1).max(1));
        let position = self.steps.get(&1);
        let through = (2..=through)
            .find(|number| self.steps.get(number) != position)
            .map_or(through, |number| number - 1);
        self.passing
            .iter()
            .find(|p| p.after > 0)
            .map_or(through, |p| p.after.min(through))
    }

    fn saved_account(&self) -> Option<(usize, &str)> {
        self.stretches[..self.account_limit()]
            .iter()
            .rev()
            .find_map(|s| Some((s.sequence, s.account.as_deref()?)))
    }

    /// The account covers a prefix. Beyond it each uninterrupted run
    /// can have its own shorter view, without moving any work across a
    /// visible input or a temporary note. Leave the latest steps intact.
    fn joinable(&self, across_notes: bool) -> Vec<std::ops::RangeInclusive<usize>> {
        let mut first = self.saved_account().map_or(1, |(n, _)| n + 1);
        let end = self.latest_steps().unwrap_or(self.stretches.len() + 1);
        let mut ranges = Vec::new();
        for next in first + 1..=end {
            let last = next - 1;
            if next == end
                || self.steps.get(&last) != self.steps.get(&next)
                || (!across_notes && self.passing.iter().any(|p| p.after == last))
            {
                if first < last {
                    ranges.push(first..=last);
                }
                first = next;
            }
        }
        ranges
    }

    /// A joint list of results can be shown in place of several longer
    /// reports, provided we can still put each note between its neighbours.
    /// Leave the separate views alone if even one boundary is unclear.
    fn place_join(&mut self, first: usize, last: usize, text: &str) -> bool {
        let mut ends = self
            .passing
            .iter()
            .map(|p| p.after)
            .filter(|n| (first..last).contains(n))
            .collect::<Vec<_>>();
        ends.dedup();
        ends.push(last);
        let mut from = first;
        let runs = ends.iter().map(|&to| {
            let run = &self.stretches[from - 1..to];
            from = to + 1;
            run.iter().map(|s| s.summary.as_str())
        });
        let Some(parts) = divide_list(runs, text) else {
            return false;
        };
        let mut from = first;
        for (to, part) in ends.into_iter().zip(parts) {
            self.joins.insert(from, (to, part.to_owned()));
            from = to + 1;
        }
        true
    }

    fn clear_reminders(&self, messages: &mut Vec<ChatMessage>) {
        messages.retain(|m| !self.followups.contains(&m.id()));
        if let Some(note) = &self.reminder
            && let Some(message) = messages.iter_mut().find(|m| Some(m.id()) == self.current)
        {
            swage_context::opening::restated(
                std::slice::from_mut(message),
                0,
                std::slice::from_ref(note),
                None,
            );
        }
    }

    /// Use the last complete account and the summaries it leaves out.
    /// A shorter local version of the prefix can stand in on a small model.
    fn place_opening(&mut self, messages: &mut Vec<ChatMessage>, local: Option<&str>) {
        self.clear_reminders(messages);
        // A later cut can itself cover a formerly visible request.
        self.steps
            .retain(|_, id| messages.iter().any(|m| m.id() == *id));
        let through = self.account_limit();
        let account = match local {
            Some(text) if through > 1 => Some((through, text)),
            _ => self.saved_account(),
        };
        let first = account.map_or(0, |(number, _)| number - 1);
        let wording = self.wording.unwrap_or(&SUMMARY_AND_ACCOUNT);
        let mut opening = Vec::new();
        let mut placed = Vec::new();
        let mut notes = HashMap::<Uuid, Vec<Shown>>::new();
        let mut show = |on: Option<Uuid>, shown| {
            if let Some(id) = on.filter(|&id| messages.iter().any(|m| m.id() == id)) {
                notes.entry(id).or_default().push(shown);
                placed.push(shown);
            } else {
                opening.push(shown);
            }
        };
        let mut passing = self.passing_texts().iter().peekable();
        let mut joined_through = 0;
        for stretch in &self.stretches[first..] {
            let number = stretch.sequence;
            if number <= joined_through {
                continue;
            }
            while let Some(p) = passing.next_if(|p| p.after < number) {
                show(p.on, p.shown());
            }
            let shown = match (account, self.joins.get(&number)) {
                (Some((through, text)), _) if through == number => Shown::Account { through, text },
                (_, Some((last, text))) if *last == number => Shown::Summary { number, text },
                (_, Some((last, text))) => {
                    joined_through = *last;
                    Shown::Joined {
                        first: number,
                        last: *last,
                        text,
                    }
                }
                _ => Shown::Summary {
                    number,
                    text: local.filter(|_| number == 1).unwrap_or(&stretch.summary),
                },
            };
            show(self.steps.get(&number).copied(), shown);
        }
        for p in passing {
            show(p.on, p.shown());
        }
        let opening = wording.opening_with_notes(&opening, &placed, self.readable_thread);

        let latest = self.latest_steps();
        let mut reminder = None;
        let mut followups = HashSet::new();
        for at in (0..messages.len()).rev() {
            let id = messages[at].id();
            let Some(texts) = notes.remove(&id) else {
                continue;
            };
            let note = wording.note(&texts, latest);
            if Some(id) == self.current {
                messages[at] = swage_context::opening::noted(messages[at].clone(), &note);
                reminder = Some(note);
            } else {
                // A correction or board delivery must still match its
                // source exactly when the runtime records its offer.
                let message = ChatMessage::new(Role::User, note).with_delivered(true);
                followups.insert(message.id());
                messages.insert(at + 1, message);
            }
        }
        self.reminder = reminder;
        self.followups = followups;
        self.insert_opening(messages, opening);
    }

    fn passing_texts(&self) -> &[Passing] {
        self.passing_account
            .as_ref()
            .map_or(self.passing.as_slice(), std::slice::from_ref)
    }

    /// Joining across a kept message would put one side of it out of order.
    fn passing_place(&self) -> Option<(usize, Option<Uuid>)> {
        let first = self.passing.first()?;
        self.passing
            .iter()
            .all(|p| p.after == first.after && p.on == first.on)
            .then_some((first.after, first.on))
    }

    /// Put `opening` at the head of the conversation, in place of what stood
    /// there.
    fn insert_opening(&mut self, messages: &mut Vec<ChatMessage>, opening: String) {
        if let Some(id) = self.opening.take() {
            messages.retain(|m| m.id() != id);
        }
        let opening = ChatMessage::new(Role::System, opening);
        self.opening = Some(opening.id());
        let at = messages
            .iter()
            .take_while(|m| m.role() == Role::System)
            .count();
        messages.insert(at, opening);
    }

    /// Check exactly the request about to leave, once all additions and
    /// rewrites are present. The configured threshold is a trigger. The
    /// model's input capacity is also enforced after the cut.
    pub async fn fit(
        &mut self,
        agent: &Agent,
        execution: &TurnExecutionContext,
        request: &mut CompletionRequest,
        round: usize,
        refused: bool,
        events: &tokio::sync::mpsc::UnboundedSender<AgentEvent>,
    ) -> Result<(), AgentError> {
        self.pin_request(&request.messages);
        let config = &agent.config;
        let capacity = crate::config::input_capacity(config.planning_window(), request.max_tokens);
        let exceeds_window = |tokens| config.context_window.is_some() && tokens > capacity;
        let limit = match config.compaction_threshold {
            CompactionThreshold::TokenCount(n) => capacity.min(n),
            CompactionThreshold::MessageCount(_) => capacity,
        };
        let count = async |req: &CompletionRequest| {
            size::measure(
                req,
                agent.provider.as_ref(),
                limit,
                config.accepts_supplied_reasoning,
            )
            .await
        };
        let first = count(request).await?;
        if matches!(
            config.compaction_threshold,
            CompactionThreshold::MessageCount(0)
        ) {
            return Err(AgentError::CompactionFailed(
                "No room was allowed for the current request.".into(),
            ));
        }
        let by_messages = matches!(
            config.compaction_threshold,
            CompactionThreshold::MessageCount(max) if request.messages.len() > max as usize
        );
        let due = refused || by_messages || first.tokens > limit;
        let pending = !self.tried_account
            && self.stretches.last().is_some_and(|s| {
                s.sequence > 1 && s.account.is_none() && s.turn_id != execution.turn_id
            });
        if !due && !pending {
            return Ok(());
        }
        self.readable_thread = readable(agent, execution.thread_id);
        let estimate = |req: &CompletionRequest| {
            size::estimate(
                req,
                agent.provider.as_ref(),
                config.accepts_supplied_reasoning,
            )
        };
        let whole = estimate(request);
        // Keep the newest exchange whenever the rest of the conversation
        // can make enough room. If even the measured result won't fit, the
        // whole exchange can still go into a stretch before we send it.
        let mut before = first.tokens;
        let model = request.model.clone();
        // A length refusal says our window estimate cannot be relied on.
        // Spend the one retry on the whole batch, even if cutting earlier
        // history alone would make the request a little shorter.
        let mut include_latest = refused;
        // Only the originals are stored. If restoring them overfills the
        // window, recover the shorter views before cutting away the
        // requests and corrections that give those views their places.
        let mut rebuild = !refused
            && exceeds_window(first.tokens)
            && self.joins.is_empty()
            && !self.joinable(false).is_empty();
        loop {
            let started = std::time::Instant::now();
            let original = request.messages.clone();
            let mut cut = Cut::default();
            let must_shorten = refused || exceeds_window(before);
            if !rebuild && (due || include_latest) {
                // The writer sees what the person asked for, without a
                // previous summary masquerading as part of their request.
                self.clear_reminders(&mut request.messages);
                restate(agent, &mut request.messages, self.current);
                cut = self
                    .cut(&request.messages, execution, agent, include_latest)
                    .await?;
                let removable = cut.tokens(request, agent);
                let retained = first.scaled(whole.saturating_sub(removable), whole);
                // Don't ask for a separate summary of earlier rounds when
                // even removing them outright couldn't make this batch fit.
                if cut.held_latest && exceeds_window(retained) {
                    request.messages = original;
                    include_latest = true;
                    continue;
                }
                // If the material that stays already crosses the token
                // threshold, a few more tool results would pay for another
                // summary and account every round. Wait for at least a
                // summary's worth of work, unless we need the room now.
                if !must_shorten
                    && !by_messages
                    && retained >= limit
                    && removable < writing::text_allowance(config.planning_window()).min(limit)
                {
                    cut = Cut::default();
                }
                if cut.is_empty() && !pending && (self.opening.is_none() || !must_shorten) {
                    request.messages = original;
                    return if must_shorten {
                        Err(AgentError::ContextTooLong)
                    } else {
                        Ok(())
                    };
                }
            }
            let held_latest = cut.held_latest;
            let reason = if refused {
                "The provider refused the request because it was too long."
            } else if by_messages {
                "The conversation passed its message threshold."
            } else {
                "The request reached its token threshold."
            };
            let focus = self.focus.clone();
            let wording = self
                .wording(agent)
                .await
                .map_err(AgentError::RequiredStepFailed)?;
            let mut work = Compaction {
                writer: writing::Writer::new(
                    agent,
                    model.as_deref(),
                    focus.as_deref(),
                    wording,
                    refused.then_some(whole),
                ),
                events,
                execution,
                round,
                reason,
                must_shorten,
                refused,
                allow_truncation: round == 1
                    && !refused
                    && !include_latest
                    && self.stretches.is_empty(),
                started,
                settled: false,
                record: CompactionRecord {
                    element: "history".into(),
                    requested_strategy: succession::THRESHOLD_STRATEGY.into(),
                    actual_strategy: "none".into(),
                    messages_removed: 0,
                    tokens_before: before as usize,
                    tokens_after: before as usize,
                    source_message_range: None,
                    budget: Some(limit as usize),
                    failure_reason: None,
                    focus: focus.clone(),
                    wording: Some(wording.id.into()),
                    diagnosis: None,
                    calls: Vec::new(),
                    duration_ms: None,
                },
            };
            let failure = self
                .apply_cut(
                    agent,
                    request,
                    pending && !self.tried_account,
                    cut,
                    original,
                    &mut work,
                    |req| first.scaled(estimate(req), whole),
                )
                .await?;
            let shortened = estimate(request);
            let counted = count(request).await?;
            // A count can be had for one request and not for the next. The
            // first then says how far the estimate is out.
            let after = if first.confirmed && !counted.confirmed {
                first.scaled(shortened, whole)
            } else {
                counted.tokens
            };
            work.record.tokens_after = after as usize;
            work.record.failure_reason.clone_from(&failure);
            work.settled = true;
            drop(work);
            let shorter = if first.confirmed && counted.confirmed {
                counted.tokens < first.tokens
            } else {
                shortened < whole
            };
            if rebuild && (exceeds_window(after) || !shorter) {
                rebuild = false;
                before = after;
                continue;
            }
            if exceeds_window(after) || (refused && !shorter) {
                if held_latest {
                    include_latest = true;
                    before = after;
                    continue;
                }
                return Err(
                    failure.map_or(AgentError::ContextTooLong, AgentError::CompactionFailed)
                );
            }
            return Ok(());
        }
    }

    async fn apply_cut(
        &mut self,
        agent: &Agent,
        request: &mut CompletionRequest,
        pending: bool,
        cut: Cut,
        original: Vec<ChatMessage>,
        work: &mut Compaction<'_>,
        estimated_size: impl Fn(&CompletionRequest) -> u64,
    ) -> Result<Option<String>, AgentError> {
        let config = &agent.config;
        let execution = work.execution;
        let mut failure = None;
        let mut gone = Vec::new();
        let Cut {
            parts,
            carried,
            kept,
            ..
        } = cut;
        let before = self.stretches.len();
        let supplied_before = self.passing.len();
        // An exchange too short to summarise must not prevent a later
        // batch from fitting. Leave originals where they are until a
        // following stretch makes room, even for this turn alone.
        let mut waiting = Vec::new();
        for run in &parts {
            let part = &run.indices;
            let saved = run.stored();
            let last = run.last();
            // What stays before the agent is shown where work on it follows.
            let mut source = part
                .iter()
                .map(|&at| (at, false))
                .chain(kept.iter().map(|&at| (at, true)))
                .filter(|(at, _)| *at <= last)
                .collect::<Vec<_>>();
            source.sort_unstable();
            let mut pieces = Vec::new();
            for (at, kept) in source {
                let message = &request.messages[at];
                // A provider can carry a batch in one message. Give the
                // writer each replay entry as a separate piece so it can
                // break between results before splitting any one of them.
                if !kept
                    && message.content().is_empty()
                    && matches!(message.role(), Role::Assistant | Role::User)
                    && let Some(replay) = message.tool_replay()
                    && replay.len() > 1
                    // Keep any text carried alongside tool results under
                    // the tool's name, never under the user's.
                    && (!message.carries_tool_result()
                        || replay.iter().all(|part| matches!(part, swage_core::ToolReplayPart::ToolResult { .. })))
                {
                    for part in replay {
                        let one = ChatMessage::with_tool_replay(message.role(), vec![part.clone()]);
                        pieces.push(Piece::message(&one, false));
                    }
                } else {
                    pieces.push(Piece::message(message, kept));
                }
            }
            let summary = match work.writer.summary(pieces, &carried).await {
                Ok(Some(text)) => Some(text),
                Ok(None) => {
                    failure = Some(writing::NO_SHORTER.into());
                    None
                }
                Err(AgentError::CompactionFailed(reason)) => {
                    failure = Some(reason);
                    if saved {
                        break;
                    }
                    None
                }
                Err(error) => return Err(error),
            };
            if summary.is_none() {
                if !run.is_text(&request.messages) {
                    break;
                }
                waiting.push(run);
                // Once an earlier cut has made room, a short temporary
                // note can still save a message by riding on the request.
                let remaining =
                    request.messages.len() - gone.len() + usize::from(self.opening.is_none());
                let over_cap = matches!(config.compaction_threshold,
                    CompactionThreshold::MessageCount(n) if remaining > n as usize);
                if !over_cap
                    || gone.is_empty()
                    || saved
                    || run.on != self.current
                    || waiting.len() > 1
                {
                    continue;
                }
            }
            let originals = waiting.drain(..).map(|earlier| {
                let messages = earlier
                    .indices
                    .iter()
                    .map(|&at| request.messages[at].clone())
                    .collect::<Vec<_>>();
                (
                    earlier,
                    agent.scan_output(&succession::transcript(&messages)),
                    true,
                )
            });
            for (run, text, verbatim) in originals.chain(summary.map(|text| (run, text, false))) {
                if run.stored() {
                    let stretch = ConversationStretch {
                        thread_id: execution.thread_id,
                        sequence: self.stretches.len() + 1,
                        turn_id: execution.turn_id,
                        round: work.round,
                        covered: run.covered.clone(),
                        summary: text,
                        account: None,
                        reason: work.reason.into(),
                    };
                    agent.storage.save_stretch(stretch.clone()).await?;
                    if let Some(id) = run.on {
                        self.steps.insert(stretch.sequence, id);
                    }
                    self.stretches.push(stretch);
                } else {
                    self.passing.push(Passing {
                        text,
                        verbatim,
                        after: self.stretches.len(),
                        on: run.on,
                    });
                    self.passing_account = None;
                }
                gone.extend_from_slice(&run.indices);
            }
            work.record.actual_strategy = succession::THRESHOLD_STRATEGY.into();
            work.record.messages_removed = gone.len();
        }
        let updated = !gone.is_empty();
        // Preserve the explicit message cap for embedders whose writer is
        // unavailable, without discarding live rounds.
        let kept =
            request.messages.len() - parts.iter().map(|run| run.indices.len()).sum::<usize>();
        if failure.is_some()
            && !updated
            && matches!(config.compaction_threshold, CompactionThreshold::MessageCount(n) if kept >= n as usize)
            && work.allow_truncation
        {
            gone = parts.into_iter().flat_map(|run| run.indices).collect();
            work.record.actual_strategy = "truncation".into();
            work.record.messages_removed = gone.len();
        }
        let removed = gone.len();
        if removed == 0 {
            request.messages = original;
        } else {
            let gone = gone.into_iter().collect::<HashSet<_>>();
            let mut at = 0..;
            request
                .messages
                .retain(|_| !gone.contains(&at.next().expect("a message's place")));
        }
        if updated {
            // Stop can end the turn while an account is written. What was
            // cut by then is already so.
            self.place_opening(&mut request.messages, None);
            work.record.tokens_after = estimated_size(request) as usize;
        }
        let mut synthesised = false;
        let passing_place = self.passing_place();
        if self.passing.len() > supplied_before
            && self.passing.len() > 1
            && let Some((after, on)) = passing_place
        {
            match work
                .writer
                .joined(self.passing.iter().map(|p| p.text.as_str()))
                .await
            {
                Ok(text) => {
                    self.passing_account = Some(Passing {
                        text,
                        after,
                        on,
                        verbatim: false,
                    })
                }
                Err(AgentError::CompactionFailed(reason)) => failure = Some(reason),
                Err(error) => return Err(error),
            }
        }
        if (self.stretches.len() > before || pending) && self.stretches.len() > 1 {
            self.tried_account = true;
            match work.writer.account(&self.stretches, &carried).await {
                Ok(text) => {
                    let latest = self.stretches.last_mut().expect("two summaries");
                    agent
                        .storage
                        .save_stretch_account(execution.thread_id, latest.sequence, text.clone())
                        .await?;
                    latest.account = Some(text);
                    synthesised = true;
                }
                Err(AgentError::CompactionFailed(reason)) => failure = Some(reason),
                Err(error) => return Err(error),
            }
        }
        // Bound the material an overall account cannot replace here.
        // Reuse a local join until another summary's worth has built up.
        for range in self.joinable(false) {
            let (first, last) = range.into_inner();
            let covered = self.joins.get(&first).map_or(first - 1, |(n, _)| *n);
            if covered >= last {
                continue;
            }
            if !work.must_shorten && !work.writer.worth_joining(&self.stretches[covered..last]) {
                continue;
            }
            let texts = self.stretches[first - 1..last]
                .iter()
                .map(|s| s.summary.as_str());
            match work.writer.joined(texts).await {
                Ok(text) => {
                    self.joins.insert(first, (last, text));
                    synthesised = true;
                }
                Err(AgentError::CompactionFailed(reason)) => failure = Some(reason),
                Err(error) => return Err(error),
            }
        }
        if updated || synthesised {
            self.place_opening(&mut request.messages, None);
        } else if !pending
            && failure.is_none()
            && self.opening.is_some()
            && (!self.stretches.is_empty() || passing_place.is_some())
        {
            // A smaller model may not fit even the previous opening.
            // Fit a local version from the originals, leaving the saved
            // summary and account available in full.
            let shorter = match &self.stretches[..self.account_limit()] {
                [] => {
                    work.writer
                        .joined(self.passing.iter().map(|p| p.text.as_str()))
                        .await
                }
                [only] => {
                    work.writer
                        .joined(std::iter::once(only.summary.as_str()))
                        .await
                }
                several => work.writer.account(several, &carried).await,
            };
            match shorter {
                Ok(text) => {
                    if self.stretches.is_empty() {
                        self.passing_account = passing_place.map(|(after, on)| Passing {
                            text,
                            after,
                            on,
                            verbatim: false,
                        });
                        self.place_opening(&mut request.messages, None);
                    } else {
                        self.place_opening(&mut request.messages, Some(&text));
                    }
                    synthesised = true;
                }
                Err(AgentError::CompactionFailed(reason)) => failure = Some(reason),
                Err(error) => return Err(error),
            }
        }
        // If the separate runs still leave no room, let the writer
        // shorten them together, but only use a result we can divide
        // at every intervening note. Never cross a request or correction.
        if work.must_shorten
            && !self.passing.is_empty()
            && (work.refused
                || estimated_size(request)
                    > crate::config::input_capacity(config.planning_window(), request.max_tokens))
        {
            for range in self.joinable(true) {
                let (first, last) = range.into_inner();
                if !self
                    .passing
                    .iter()
                    .any(|p| (first..last).contains(&p.after))
                {
                    continue;
                }
                let texts = self.stretches[first - 1..last]
                    .iter()
                    .map(|s| s.summary.as_str());
                match work.writer.joined(texts).await {
                    Ok(text) => {
                        if self.place_join(first, last, &text) {
                            self.place_opening(&mut request.messages, None);
                            synthesised = true;
                        }
                    }
                    Err(AgentError::CompactionFailed(reason)) => failure = Some(reason),
                    Err(error) => return Err(error),
                }
            }
        }
        if removed > 0
            && let Some(dispatcher) = &agent.tool_dispatcher
        {
            dispatcher.conversation_compacted(&request.messages);
        }
        if synthesised {
            work.record.actual_strategy = succession::THRESHOLD_STRATEGY.into();
        }
        Ok(failure)
    }

    async fn cut(
        &self,
        messages: &[ChatMessage],
        execution: &TurnExecutionContext,
        agent: &Agent,
        include_latest: bool,
    ) -> Result<Cut, AgentError> {
        let mut cut = Cut::default();
        let mut pinned = self.pinned.clone();
        // All rows in the batched request, and any corrections, stay whole.
        let rows = agent
            .storage
            .list_messages_by_thread(execution.thread_id)
            .await?;
        let mut stored = HashSet::new();
        for row in rows {
            if row.turn_id == Some(execution.turn_id) {
                pinned.insert(row.id);
            }
            stored.insert(row.id);
        }
        let groups = rounds(messages).collect::<Vec<_>>();
        let latest = groups
            .iter()
            .rfind(|range| messages[range.end - 1].carries_tool_result())
            .map(|r| r.start);
        let last_request = messages
            .iter()
            .position(|m| pinned.contains(&m.id()))
            .unwrap_or(messages.len());
        let mut on = None;
        for range in groups {
            let first = &messages[range.start];
            if Some(first.id()) == self.opening {
                continue;
            }
            let group = &messages[range.clone()];
            if first.role() == Role::System || pinned.contains(&first.id()) {
                cut.carried.extend_from_slice(group);
                if first.role() != Role::System {
                    on = Some(first.id());
                    cut.kept.extend(range);
                }
            } else if cut.held_latest
                || (range.start >= last_request && Some(range.start) == latest && !include_latest)
            {
                // A later correction must stay behind the whole exchange.
                cut.held_latest = true;
            } else {
                let recorded = stored.contains(&first.id())
                    || (group.last().is_some_and(ChatMessage::carries_tool_result)
                        && agent.storage.get_tool_call(first.id()).await?.is_some());
                let record = (recorded && !self.apart).then_some(first.id());
                cut.take(range, record, on, self.current);
            }
        }
        Ok(cut)
    }
}

/// A bullet is a point in its own right. Keep the whole line together,
/// including the writer's description of the result. An inline list has
/// no such boundaries, so it still needs adjacent, identifiable words.
fn list_items(text: &str, by_point: bool) -> impl Iterator<Item = (usize, &str, bool)> {
    let mut offset = 0;
    text.split_inclusive('\n').flat_map(move |line| {
        let mut at = offset;
        offset += line.len();
        let point = line
            .trim_start()
            .strip_prefix(['-', '*', '+', '•'])
            .filter(|body| {
                by_point && body.starts_with(char::is_whitespace) && !body.trim().is_empty()
            });
        point
            .unwrap_or(line)
            .split_inclusive(move |c: char| point.is_none() && c.is_whitespace())
            .filter_map(move |item| {
                let start = at;
                at += item.len();
                let item = item.trim().trim_end_matches([',', ';']);
                (!item.is_empty()).then_some((start, item, point.is_some()))
            })
    })
}

/// Locate the breaks in an ordered list by details copied from the
/// originals. Every run must be represented in order and both sides of
/// each break must be unambiguous. Slice the untouched reply for display.
fn divide_list<'a, 'b>(
    runs: impl Iterator<Item = impl Iterator<Item = &'a str>>,
    text: &'b str,
) -> Option<Vec<&'b str>> {
    // Strip the surroundings of a source word, keeping signs and
    // internal punctuation. Never match a fragment of a longer name.
    fn part_of_name(c: char) -> bool {
        c.is_alphanumeric() || matches!(c, '_' | '-' | '+')
    }

    let mut owners = HashMap::new();
    let mut count = 0;
    for run in runs {
        for word in run
            .flat_map(|summary| list_items(summary, true))
            .flat_map(|(_, item, _)| item.split_whitespace())
            .map(|word| word.trim_matches(|c| !part_of_name(c)))
            .filter(|word| !word.is_empty())
        {
            // A word repeated even within one run can be connecting
            // prose. A numbered reference repeated in that same run
            // must still prevent us placing it elsewhere.
            owners
                .entry(word)
                .and_modify(|owner| {
                    if *owner != Some(count) || !word.contains(char::is_numeric) {
                        *owner = None;
                    }
                })
                .or_insert(Some(count));
        }
        count += 1;
    }
    // Look for the actual source strings throughout the reply. Testing
    // only whitespace-separated words can hide a reversed reference in
    // punctuation while a verb still points to the expected source.
    let (terms, runs): (Vec<_>, Vec<_>) = owners
        .into_iter()
        .filter_map(|(term, run)| Some((term, run?)))
        .unzip();
    // Where every run has a distinctive number or code, a copied
    // verb alone cannot place it. Require a reference from each run.
    let mut references = terms
        .iter()
        .zip(&runs)
        .filter_map(|(term, &run)| term.contains(char::is_numeric).then_some(run))
        .collect::<HashSet<_>>();
    if references.len() != count {
        references.clear();
    }
    // Prefer a complete reference to one that is a prefix of it.
    let search = aho_corasick::AhoCorasick::builder()
        .match_kind(aho_corasick::MatchKind::LeftmostLongest)
        .build(&terms)
        .ok()?;
    let evidence = |item: &'b str| {
        search.find_iter(item).filter_map(|found| {
            let before = &item[..found.start()];
            let after = &item[found.end()..];
            (!before.ends_with(part_of_name) && !after.starts_with(part_of_name))
                .then(|| found.pattern().as_usize())
        })
    };
    // A description can finish with an inline list, even when the
    // description itself is a bullet. Only use point boundaries when
    // the results really are spread over several lines.
    let by_point = text
        .lines()
        .filter(|line| evidence(line).next().is_some())
        .nth(1)
        .is_some();
    let mut parts = Vec::new();
    let mut seen = None;
    let mut previous = None;
    let mut start = 0;
    for (at, item, bullet) in list_items(text, by_point) {
        // Shared or new words say nothing about where this point belongs.
        // All its distinctive details must agree on one run.
        let mut matches = evidence(item).map(|index| {
            let run = runs[index];
            if terms[index].contains(char::is_numeric) {
                references.remove(&run);
            }
            run
        });
        let owner = matches.next();
        if (bullet && owner.is_none()) || matches.any(|other| Some(other) != owner) {
            return None;
        }
        if owner.is_some() && owner != seen {
            if owner != Some(seen.map_or(0, |n| n + 1)) || previous != seen {
                return None;
            }
            if seen.is_some() {
                parts.push(text[start..at].trim());
                start = at;
            }
            seen = owner;
        }
        previous = owner;
    }
    parts.push(text[start..].trim());
    (parts.len() == count && references.is_empty()).then_some(parts)
}

/// Consecutive material of one kind. A temporary note between two
/// exchanges ends a stored stretch, even when one cut takes all three.
#[derive(Default)]
struct Run {
    on: Option<Uuid>,
    indices: Vec<usize>,
    /// Empty for material supplied for this turn alone.
    covered: Vec<Uuid>,
}

impl Run {
    fn last(&self) -> usize {
        *self
            .indices
            .last()
            .expect("each run covers at least one message")
    }

    fn is_text(&self, messages: &[ChatMessage]) -> bool {
        self.indices.iter().all(|&at| {
            let message = &messages[at];
            message.result_images().next().is_none()
                && message
                    .content()
                    .iter()
                    .all(|part| matches!(part, swage_core::ContentPart::Text { .. }))
        })
    }

    fn stored(&self) -> bool {
        !self.covered.is_empty()
    }
}

/// What a cut takes, by place in the messages it was made for.
#[derive(Default)]
struct Cut {
    /// An exchange left whole that could still be summarised if necessary.
    held_latest: bool,
    parts: Vec<Run>,
    /// What stands before the agent again afterwards.
    carried: Vec<ChatMessage>,
    /// The places of those of it that are part of the conversation.
    kept: Vec<usize>,
}

impl Cut {
    fn take(
        &mut self,
        range: std::ops::Range<usize>,
        record: Option<Uuid>,
        on: Option<Uuid>,
        current: Option<Uuid>,
    ) {
        // The first summary of work may include the end of the history.
        // A correction or a temporary note must keep its own place.
        if self.parts.last().is_none_or(|run| {
            let spans_request = run.on.is_none() && on == current && record.is_some();
            run.stored() != record.is_some() || (run.on != on && !spans_request)
        }) {
            self.parts.push(Run::default());
        }
        let run = self.parts.last_mut().expect("a run of messages");
        run.on = on;
        run.covered.extend(record);
        run.indices.extend(range);
    }

    fn tokens(&self, request: &CompletionRequest, agent: &Agent) -> u64 {
        use swage_context::tokeniser::{TiktokenTokeniser, Tokeniser};
        let model = request
            .model
            .as_deref()
            .unwrap_or_else(|| agent.provider.model_id());
        let codec = TiktokenTokeniser::new(model)
            .for_supplied_reasoning(agent.config.accepts_supplied_reasoning);
        let priming = codec.count_messages(&[]);
        self.parts
            .iter()
            .flat_map(|run| &run.indices)
            .map(|&index| {
                let one = std::slice::from_ref(&request.messages[index]);
                (codec.count_messages(one) - priming) as u64
            })
            .sum()
    }

    fn is_empty(&self) -> bool {
        self.parts.is_empty()
    }
}

/// A compaction under way. It is reported when it is over, and that is also
/// where the turn is stopped or fails in the middle of it: what was saved by
/// then is what the conversation goes on from.
struct Compaction<'a> {
    writer: writing::Writer<'a>,
    record: CompactionRecord,
    events: &'a tokio::sync::mpsc::UnboundedSender<AgentEvent>,
    execution: &'a TurnExecutionContext,
    round: usize,
    reason: &'static str,
    must_shorten: bool,
    refused: bool,
    allow_truncation: bool,
    started: std::time::Instant,
    settled: bool,
}

impl Drop for Compaction<'_> {
    fn drop(&mut self) {
        let mut record = self.record.clone();
        record.calls = self.writer.take_calls();
        record.duration_ms = Some(succession::elapsed_ms(self.started));
        if !self.settled {
            record.failure_reason = Some("The turn ended before this was finished.".into());
        }
        let _ = self.events.send(AgentEvent::CompactionApplied {
            turn_id: self.execution.turn_id,
            record,
        });
    }
}

/// The thread, where this agent can read it again with the tools it has.
fn readable(agent: &Agent, thread_id: Uuid) -> Option<Uuid> {
    let tool = swage_tool::configuration::CONVERSATION.kind();
    agent
        .tool_dispatcher
        .as_ref()
        .filter(|dispatcher| dispatcher.offered().is_offered(tool))
        .map(|_| thread_id)
}

fn restate(agent: &Agent, messages: &mut [ChatMessage], current: Option<Uuid>) {
    if let Some(changes) = &agent.standing_changes
        && let Some(at) = messages.iter().position(|m| Some(m.id()) == current)
    {
        changes.restate(messages, at);
    }
}

impl Agent {
    /// An installed program compacts its own session. Give a fresh session
    /// the same saved history as a native request, without calling a writer.
    pub async fn restored_conversation(
        &self,
        thread_id: Uuid,
        mut messages: Vec<ChatMessage>,
    ) -> Result<Vec<ChatMessage>, AgentError> {
        Conversation::default()
            .restore(self, thread_id, &mut messages)
            .await?;
        Ok(messages)
    }
}

#[cfg(test)]
mod tests {
    use super::divide_list;

    #[test]
    fn the_verbs_cannot_place_reordered_receipts() {
        for sources in [
            ["Checked invoice-01-paid.", "Verified invoice-02-paid."],
            ["Checked (invoice-01-paid).", "Verified [invoice-02-paid]."],
            [
                "Checked invoice-01-paid (invoice-01-paid).",
                "Verified invoice-02-paid (invoice-02-paid).",
            ],
            [
                "Checked invoice-01-paid: settled",
                "Verified invoice-02-paid: settled",
            ],
        ] {
            for reply in [
                "- Checked (invoice-02-paid).\n- Verified (invoice-01-paid).",
                "- Checked invoice-02-paid: settled\n- Verified invoice-01-paid: settled",
                "- Checked ‘[invoice-02-paid]’\n- Verified ‘[invoice-01-paid]’",
                "- Checked(receipt=invoice-02-paid)\n- Verified(receipt=invoice-01-paid)",
                "Checked (invoice-02-paid) Verified (invoice-01-paid)",
                "- Checked invoice-01-paid-extra\n- Verified invoice-02-paid-extra",
                "- Checked.\n- Verified.",
            ] {
                assert!(
                    divide_list(sources.into_iter().map(std::iter::once), reply).is_none(),
                    "{reply}"
                );
            }
        }
    }

    #[test]
    fn copied_references_keep_internal_punctuation_and_the_whole_point() {
        let runs = [
            ["Paid: A:42"],
            ["Paid: A:42.1"],
            ["Paid: A:42.10"],
            ["Paid: A:42-10"],
        ];
        let reply = "Paid:\n- A:42.\n- Confirmed ‘[A:42.1]’.\n- (A:42.10): confirmed\n- Confirmed(ref=A:42-10)";
        assert_eq!(
            divide_list(runs.into_iter().map(IntoIterator::into_iter), reply),
            Some(vec![
                "Paid:\n- A:42.",
                "- Confirmed ‘[A:42.1]’.",
                "- (A:42.10): confirmed",
                "- Confirmed(ref=A:42-10)"
            ])
        );
    }

    #[test]
    fn a_bullet_goes_with_its_point_but_a_sign_is_part_of_the_value() {
        let divide = |reply: &'static str| {
            let runs = [
                ["Paid:\n- ref-42"],
                ["Paid:\n- ref.42"],
                ["Paid:\n- -42"],
                ["Paid:\n- +42"],
            ];
            divide_list(runs.into_iter().map(IntoIterator::into_iter), reply)
        };
        assert_eq!(
            divide("Paid:\r\n- ref-42;\r\n  *\tref.42,\r\n\r\n• -42\n+ +42"),
            Some(vec!["Paid:\r\n- ref-42;", "*\tref.42,", "• -42", "+ +42"])
        );
        // A shared label cannot place a point by itself. A distinct
        // reference on that same line places the whole point.
        assert_eq!(
            divide("- ref-42.\n- Paid: ref.42.\n- Paid: -42.\n- Paid: +42."),
            Some(vec![
                "- ref-42.",
                "- Paid: ref.42.",
                "- Paid: -42.",
                "- Paid: +42."
            ])
        );
        for reply in [
            "- ref.42\n- ref-42\n- -42\n- +42",
            "- ref-42\n- ref.42\n- 42\n- +42",
            "- ref-42 - ref.42\n- -42\n- +42",
            "- ref-42\n- Paid:\n- ref.42\n- -42\n- +42",
            "- ref-42\n- ref.42\n- -42\n- +42\n- Paid:",
            "- ref-42\n- Paid: ref.42 and -42.\n- +42",
        ] {
            assert!(divide(reply).is_none(), "{reply}");
        }
    }

    #[test]
    fn a_note_can_only_go_between_distinguishable_results_in_order() {
        let divide = |reply: &'static str| {
            let runs = [
                vec!["Paid: hôtel", "The assistant confirmed payment for lunch"],
                vec!["Checked the receipt for the taxi"],
                vec!["Paid: fuel"],
            ];
            divide_list(runs.into_iter().map(Vec::into_iter), reply)
        };
        assert_eq!(
            divide("Paid: hôtel lunch\n\n taxi  fuel"),
            Some(vec!["Paid: hôtel lunch", "taxi", "fuel"])
        );
        assert_eq!(
            divide("Paid: hôtel, lunch, taxi, fuel"),
            Some(vec!["Paid: hôtel, lunch,", "taxi,", "fuel"])
        );
        assert_eq!(
            divide("Paid: hôtel, lunch ; taxi ; fuel."),
            Some(vec!["Paid: hôtel, lunch ;", "taxi ;", "fuel."])
        );
        assert_eq!(
            divide("Paid:\n- Confirmed hôtel and lunch.\n- Confirmed taxi.\n- Fuel cost: fuel."),
            Some(vec![
                "Paid:\n- Confirmed hôtel and lunch.",
                "- Confirmed taxi.",
                "- Fuel cost: fuel."
            ])
        );
        assert_eq!(
            divide("Paid:\n- Confirmed the payments. hôtel lunch taxi fuel"),
            Some(vec![
                "Paid:\n- Confirmed the payments. hôtel lunch",
                "taxi",
                "fuel"
            ])
        );
        for reply in [
            "Paid: hôtel lunch fuel",
            "Paid: taxi hôtel lunch fuel",
            "Paid: hôtel taxi lunch fuel",
            "Paid: hôtel lunch pending taxi fuel",
            "Paid: hôtel lunch for taxi fuel",
            "Paid: all four items",
        ] {
            assert!(divide(reply).is_none(), "{reply}");
        }
    }
}
