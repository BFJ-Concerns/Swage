//! Compact the complete native request between rounds. A conversation's
//! saved stretches survive the turn, including a summary whose synthesis
//! was interrupted.

mod descriptions;
mod size;
mod writing;

use self::writing::Boundary;
use crate::{Agent, AgentError, AgentEvent, CompactionThreshold, context::TurnExecutionContext};
pub use size::{SuppliedReasoning, ThresholdEvaluation, exceeds_threshold_with_model};
use std::collections::{HashMap, HashSet};
use swage_context::compaction::{request_position, rounds};
use swage_context::succession::{
    self, SuccessionError,
    compacting::{CompactionWording, Piece, SUMMARY_AND_ACCOUNT, Shown},
};

use swage_context::tokeniser::{TiktokenTokeniser, Tokeniser};
use swage_core::{ChatMessage, CompletionRequest, ResolvedEffort, Role};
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
/// A replaceable writer for both kinds of summary.
#[async_trait::async_trait]
pub trait CompactionSummariser: Send + Sync {
    /// The text, or why there is none. Put each model call in `calls` as it
    /// is made. A Stop drops this where it stands, and those calls were made
    /// and paid for all the same. A provider's own refusal is returned as
    /// one, since a request too long for the model is asked again in parts.
    async fn summarise(
        &self,
        request: CompletionRequest,
        calls: &mut Vec<SuccessionCall>,
    ) -> Result<String, SuccessionError>;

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

/// A view for this turn alone. A temporary message has no record in the
/// thread. A portion of a saved stretch has its original summary number.
struct Passing {
    portion: Option<usize>,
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
        } else if let Some(number) = self.portion {
            Shown::Summary {
                number,
                text: &self.text,
            }
        } else {
            Shown::Unstored { text: &self.text }
        }
    }
}

/// An exchange that stays as it is between texts of what came before and
/// after it: too short to sum up, with a picture that words would lose.
struct Left {
    /// Every message of it.
    messages: Vec<Uuid>,
    /// The record its last round has in the thread.
    record: Uuid,
    /// The request or correction it followed, if any.
    on: Option<Uuid>,
    /// How many of the saved stretches it comes after.
    after: usize,
}

impl Left {
    /// What a text that follows it is placed after.
    fn end(&self) -> Uuid {
        *self.messages.last().expect("an exchange has messages")
    }
}

/// Historical questions and corrections apply through the answer. A cut
/// can read further than it saves, so remember where the saved prefix ends.
#[derive(Default)]
struct HistoricalInputs<'m> {
    inputs: Vec<&'m ChatMessage>,
    after_reply: usize,
    saved: std::ops::Range<usize>,
}

impl<'m> HistoricalInputs<'m> {
    fn observe(&mut self, boundary: Boundary<'m>) {
        match boundary {
            Boundary::Input { original, .. } => self.inputs.push(original),
            Boundary::Reply => self.after_reply = self.inputs.len(),
            Boundary::None => {}
        }
    }

    fn mark_saved(&mut self) {
        self.saved = self.after_reply..self.inputs.len();
    }

    fn saved_inputs(&self) -> Vec<ChatMessage> {
        self.inputs[self.saved.clone()]
            .iter()
            .copied()
            .cloned()
            .collect()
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
    left: Vec<Left>,
    /// What an optional cut had to work with when nothing shorter could be
    /// written of it. Trying again before there is more would pay for the
    /// same answer every round.
    futile: Option<u64>,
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
    /// How many stretches precede each message still visible among the
    /// saved rounds. Temporary messages hold a place there too.
    restored_after: HashMap<Uuid, usize>,
    /// A message inserted inside one summary separates its original rounds.
    /// Use those rounds for this turn without rewriting the saved account.
    divided: HashSet<usize>,
    /// Questions in force at the start of each separately replayed part.
    /// An answer later in the saved prefix may already have ended them.
    portion_inputs: HashMap<Uuid, Vec<std::sync::Arc<ChatMessage>>>,
    /// Inputs already shown to the writer beside the work now restored.
    /// They can still be visible, but are never part of a later stretch.
    restored_inputs: HashSet<Uuid>,
    /// Context for the unfinished exchange. The question itself can
    /// already be covered, leaving only the answer in the next cut.
    tail_inputs: Vec<ChatMessage>,
    /// Which visible request or correction each stretch of work follows.
    steps: HashMap<usize, Uuid>,
    /// Local joins after the account, keyed by first summary number.
    /// The full stretches still feed the next saved account.
    joins: HashMap<usize, (usize, String)>,
    /// Share repeated descriptions only once the separate reports no longer fit.
    report_codec: Option<TiktokenTokeniser>,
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

    /// The request or correction behind a place, looking past exchanges left
    /// where they are.
    fn asked(&self, mut on: Option<Uuid>) -> Option<Uuid> {
        while let Some(left) = self.left.iter().find(|left| Some(left.end()) == on) {
            on = left.on;
        }
        on
    }

    /// The tokens a cut of `runs` adds around its texts.
    async fn frame(&mut self, agent: &Agent, request: &CompletionRequest, runs: usize) -> u64 {
        let wording = self.wording(agent).await.unwrap_or(&SUMMARY_AND_ACCOUNT);
        let model = request.model.as_deref();
        let codec = TiktokenTokeniser::new(model.unwrap_or_else(|| agent.provider.model_id()));
        let text = Shown::Summary {
            number: 1,
            text: "",
        };
        let opening = match self.opening {
            Some(_) => 0,
            None => codec.count_text(&wording.opening(&[text], self.readable_thread)),
        };
        (opening + runs * codec.count_text(&wording.note(&[text], Some(1)))) as u64
    }

    /// Give up something the conversation can go on without, where it still
    /// doesn't fit, and say what it goes on from. None once there is nothing
    /// of the kind.
    fn let_go(&mut self, agent: &Agent, messages: &mut Vec<ChatMessage>) -> Option<&'static str> {
        let goes_on_from;
        if !self.restored_inputs.is_empty() {
            // A long paste or many older turns can fill the window
            // even after cutting the tail. The saved summaries already
            // cover what those inputs asked for. Let those summaries
            // or their account stand alone, keeping live inputs whole.
            messages.retain(|m| {
                !self.restored_inputs.contains(&m.id()) || self.pinned.contains(&m.id())
            });
            self.restored_inputs.clear();
            goes_on_from = self.saved_texts();
        } else if !self.left.is_empty() {
            goes_on_from = succession::OWN_WORDS_STRATEGY;
            // The words of an exchange still say what its picture was for.
            // The thread keeps the picture, and the next turn has it again.
            while !self.left.is_empty() {
                let left = self.left.remove(0);
                let (exchange, rest) = std::mem::take(messages)
                    .into_iter()
                    .partition::<Vec<_>, _>(|m| left.messages.contains(&m.id()));
                *messages = rest;
                // What followed it now follows what it followed.
                let end = left.end();
                let passing = self.passing.iter().position(|p| p.on == Some(end));
                let later = self.left.iter_mut().map(|l| &mut l.on);
                for on in later.chain(self.passing.iter_mut().map(|p| &mut p.on)) {
                    if *on == Some(end) {
                        *on = left.on;
                    }
                }
                self.steps = std::mem::take(&mut self.steps)
                    .into_iter()
                    .filter_map(|(n, id)| Some((n, if id == end { left.on? } else { id })))
                    .collect();
                let at = passing
                    .unwrap_or_else(|| self.passing.partition_point(|p| p.after <= left.after));
                self.passing.insert(
                    at,
                    Passing {
                        portion: None,
                        text: agent.scan_output(&succession::transcript(&exchange)),
                        verbatim: true,
                        after: left.after,
                        on: left.on,
                    },
                );
            }
            self.passing_account = None;
        } else {
            return None;
        }
        self.place_opening(messages, None);
        if let Some(dispatcher) = &agent.tool_dispatcher {
            dispatcher.conversation_compacted(messages);
        }
        Some(goes_on_from)
    }

    /// What the texts held so far are, for the record of a pass that wrote
    /// none of its own.
    fn saved_texts(&self) -> &'static str {
        let summarised =
            self.stretches.iter().any(|s| !s.verbatim) || self.passing.iter().any(|p| !p.verbatim);
        if summarised {
            succession::SAVED_TEXTS_STRATEGY
        } else {
            succession::OWN_WORDS_STRATEGY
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
        self.apart = agent.history_left_out && !stands_for_any(&stretches, messages);
        if self.apart || stretches.is_empty() {
            return Ok(());
        }
        // A summary has no boundary at which we could insert a new
        // message. Replay both sides when the original stretch is present.
        let replay: Vec<_> = rounds(messages)
            .map(|range| &messages[range.start])
            .filter(|first| first.role() != Role::System && !self.pinned.contains(&first.id()))
            .collect();
        let positions: HashMap<_, _> = replay
            .iter()
            .enumerate()
            .map(|(at, first)| (first.id(), at))
            .collect();
        'stretch: for stretch in &stretches {
            if !stretch.covered.iter().all(|id| positions.contains_key(id)) {
                continue;
            }
            for pair in stretch.covered.windows(2) {
                let gap = positions[&pair[0]] + 1..positions[&pair[1]];
                for message in replay.get(gap).unwrap_or_default() {
                    // A request kept whole when the stretch was saved
                    // can sit between its records. Unlike a new note, it
                    // already guided the writer of the saved summary.
                    if message.role() == Role::User
                        && agent
                            .storage
                            .get_message(message.id())
                            .await?
                            .is_some_and(|row| row.thread_id == thread_id && row.role == Role::User)
                    {
                        continue;
                    }
                    self.divided.insert(stretch.sequence);
                    continue 'stretch;
                }
            }
        }
        // The replay can lack what a stretch covers, such as the rounds of
        // a turn that was stopped. Its place is still after what it followed.
        let mut absent = HashMap::<Uuid, Vec<usize>>::new();
        for stretch in &stretches {
            if !stretch.covered.iter().any(|id| positions.contains_key(id))
                && let Some(id) = stretch.follows
            {
                absent.entry(id).or_default().push(stretch.sequence);
            }
        }
        let last_saved = rounds(messages)
            .filter(|range| {
                let id = messages[range.start].id();
                absent.contains_key(&id)
                    || (positions.contains_key(&id) && covered.contains_key(&id))
            })
            .last()
            .map_or(0, |range| range.start);
        self.stretches = stretches;
        let mut kept = Vec::new();
        restate(agent, messages, self.current);
        // The replay puts a steer between the rounds it separated.
        // Recover that relationship before removing any covered rounds.
        // A user-role result belongs to its call, never to a new request.
        let mut on = None;
        let mut visible = Vec::new();
        // The questions since the last saved work, each with what it follows.
        let mut questions = Vec::new();
        let mut through = 0;
        let mut history = HistoricalInputs::default();
        let mut previous = None;
        // A long question can guide many parts of one interrupted stretch.
        let mut shared = HashMap::new();
        for range in rounds(messages) {
            let round = &messages[range.clone()];
            let (first, last) = (&round[0], round[round.len() - 1].id());
            let pinned = self.pinned.contains(&first.id());
            let number = covered.get(&first.id());
            if number != previous && number.is_some_and(|n| self.divided.contains(n)) {
                self.portion_inputs.insert(
                    first.id(),
                    history.inputs[history.after_reply..]
                        .iter()
                        .map(|&message| {
                            shared
                                .entry(message.id())
                                .or_insert_with(|| std::sync::Arc::new(message.clone()))
                                .clone()
                        })
                        .collect(),
                );
            }
            previous = number;
            // Only a saved answer ends the exchange in the saved prefix.
            // A temporary assistant message can stand between its rounds.
            if first.role() == Role::User || number.is_some() {
                history.observe(Boundary::of(first, pinned));
            }
            if first.role() != Role::System
                && !pinned
                && let Some(&number) = number
            {
                // A covered message, even a later request, no longer
                // separates this work from the last *visible* input.
                history.mark_saved();
                questions.clear();
                through = number;
                self.restored_after
                    .extend(visible.drain(..).map(|id| (id, number - 1)));
                if self.divided.contains(&number) {
                    self.restored_after.insert(first.id(), number - 1);
                    self.restored_after.insert(last, number - 1);
                    on = Some(last);
                    kept.extend_from_slice(round);
                } else if let Some(id) = on {
                    self.steps.insert(number, id);
                }
                continue;
            }
            if first.role() != Role::System && !round[0].carries_tool_result() {
                let calls = round.len() > 1;
                if first.role() == Role::User && !pinned {
                    questions.push((first.id(), on));
                } else if !pinned
                    && (range.start < last_saved || absent.contains_key(&first.id()))
                    && in_thread(agent, thread_id, round).await?
                {
                    // An earlier cut left this exchange between the texts
                    // of what stood on each side. Its question stays too.
                    self.left.push(Left {
                        on: questions.first().map_or(on, |&(_, before)| before),
                        messages: questions
                            .drain(..)
                            .map(|(id, _)| id)
                            .chain(round.iter().map(ChatMessage::id))
                            .collect(),
                        record: first.id(),
                        after: through,
                    });
                }
                let left = self.left.last().is_some_and(|left| left.end() == last);
                if left || !calls {
                    visible.push(last);
                    on = Some(last);
                }
            }
            for number in absent.remove(&first.id()).unwrap_or_default() {
                history.mark_saved();
                questions.clear();
                through = number;
                self.restored_after
                    .extend(visible.drain(..).map(|id| (id, number - 1)));
                if let Some(id) = on {
                    self.steps.insert(number, id);
                }
            }
            kept.extend_from_slice(round);
        }
        // What one followed can be gone as well. It still comes after the
        // stretch before it.
        let mut adrift = absent.into_values().flatten().collect::<Vec<_>>();
        adrift.sort_unstable();
        for number in adrift {
            if let Some(&id) = self.steps.get(&(number - 1)) {
                self.steps.insert(number, id);
            }
        }
        // Include the entire batch, even when several inputs came
        // before the first round of work. Messages after the last
        // covered round still belong to the next stretch.
        self.restored_inputs.extend(
            history.inputs[..history.saved.end]
                .iter()
                .map(|m| m.id())
                .filter(|id| {
                    !covered.contains_key(id) && !self.left.iter().any(|l| l.messages.contains(id))
                }),
        );
        self.tail_inputs = history.saved_inputs();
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
        self.asked(self.steps.get(&n).copied())
            .filter(|id| self.pinned.contains(id))
            .map(|_| n)
    }

    /// An account can stand for a prefix only while all its stretches
    /// belong in the same place. Keep the latest steps separate.
    fn account_limit(&self) -> usize {
        let n = self.stretches.len();
        let through = self.latest_steps().map_or(n, |last| (last - 1).max(1));
        let through = self
            .divided
            .iter()
            .min()
            .map_or(through, |n| through.min(n - 1));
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
    fn joinable(&self) -> Vec<std::ops::RangeInclusive<usize>> {
        let mut first = self.saved_account().map_or(1, |(n, _)| n + 1);
        let end = self.latest_steps().unwrap_or(self.stretches.len() + 1);
        let mut ranges = Vec::new();
        for next in first + 1..=end {
            let last = next - 1;
            if next == end
                || self.divided.contains(&last)
                || self.divided.contains(&next)
                || self.steps.get(&last) != self.steps.get(&next)
                || self.passing.iter().any(|p| p.after == last)
            {
                if first < last {
                    ranges.push(first..=last);
                }
                first = next;
            }
        }
        ranges
    }

    fn report(&self, number: usize) -> descriptions::Report<'_> {
        let stretch = &self.stretches[number - 1];
        self.joins.get(&number).map_or(
            descriptions::Report {
                first: number,
                last: number,
                text: &stretch.summary,
                verbatim: stretch.verbatim,
            },
            |(last, text)| descriptions::Report {
                first: number,
                last: *last,
                text,
                verbatim: false,
            },
        )
    }

    /// When notes separate many short reports, the same description
    /// can take more room than the results. Keep its first occurrence
    /// and show the distinct part of each later report in its own slot.
    /// Only compare reports following the same visible input. Never
    /// shorten the newest steps or use excerpts to write the account.
    fn excerpts(&self, mut number: usize) -> descriptions::Views {
        let mut excerpts = HashMap::new();
        let Some(codec) = &self.report_codec else {
            return excerpts;
        };
        let end = self.latest_steps().unwrap_or(self.stretches.len() + 1);
        let mut reports = Vec::new();
        let wording = self.wording.unwrap_or(&SUMMARY_AND_ACCOUNT);
        while number < end {
            if self.divided.contains(&number)
                || self.steps.get(&number) != self.steps.get(&(number - 1))
            {
                descriptions::abbreviate(&reports, &mut excerpts, codec, wording);
                reports.clear();
            }
            if self.divided.contains(&number) {
                number += 1;
                continue;
            }
            let report = self.report(number);
            reports.push(report);
            number = report.last + 1;
        }
        descriptions::abbreviate(&reports, &mut excerpts, codec, wording);
        excerpts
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
        // If a cut removes a note or an old request, keep its work after
        // the last preceding message still visible on replay.
        self.steps.retain(|number, id| {
            if messages.iter().any(|m| m.id() == *id) {
                return true;
            }
            if self.restored_after.contains_key(id)
                && let Some(previous) = messages.iter().rev().find(|m| {
                    self.restored_after
                        .get(&m.id())
                        .is_some_and(|after| after < number)
                })
            {
                *id = previous.id();
                return true;
            }
            false
        });
        let through = self.account_limit();
        let account = match local {
            Some(text) if through > 1 => Some((through, text)),
            _ => self.saved_account(),
        };
        let first = account.map_or(0, |(number, _)| number - 1);
        // Always start from the full texts being shown now. An earlier
        // cut may have used a different account or a shorter local join.
        let covered = account.map_or(usize::from(local.is_some()), |(number, _)| number);
        let excerpts = self.excerpts(covered + 1);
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
            if self.divided.contains(&number) {
                continue;
            }
            let shown = if let Some((through, text)) = account.filter(|(n, _)| *n == number) {
                Shown::Account { through, text }
            } else {
                let mut report = self.report(number);
                joined_through = report.last;
                if number == 1
                    && report.last == 1
                    && let Some(text) = local
                {
                    (report.text, report.verbatim) = (text, false);
                }
                report.shown(excerpts.get(&number))
            };
            show(self.steps.get(&number).copied(), shown);
        }
        for p in passing {
            show(p.on, p.shown());
        }
        if opening.is_empty() && placed.is_empty() {
            return;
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
            .all(|p| p.portion.is_none() && p.after == first.after && p.on == first.on)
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
            && !self.joinable().is_empty();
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
                let sizes = cut.sizes(request, agent);
                let removable = sizes.iter().sum::<u64>();
                cut.removable = removable;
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
                let allowance = writing::text_allowance(config.planning_window());
                let waits = !by_messages && retained >= limit && removable < allowance.min(limit);
                // Nor pay again for an answer already had, or for texts that
                // could come out longer than what they stand for when there
                // is no room to spare for them.
                let futile = self.futile.is_some_and(|had| removable < had * 2);
                if !must_shorten
                    && !cut.is_empty()
                    && (waits
                        || futile
                        || exceeds_window(first.scaled(
                            whole - removable.min(whole)
                                + sizes.iter().map(|&n| n.min(allowance)).sum::<u64>()
                                + self.frame(agent, request, sizes.len()).await,
                            whole,
                        )))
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
            let mut used_saved = false;
            let (shorter, after) = loop {
                let shortened = estimate(request);
                let counted = count(request).await?;
                // A count can be had for one request and not for the next.
                // The first then says how far the estimate is out.
                let after = if first.confirmed && !counted.confirmed {
                    first.scaled(shortened, whole)
                } else {
                    counted.tokens
                };
                let shorter = if first.confirmed && counted.confirmed {
                    counted.tokens < first.tokens
                } else {
                    shortened < whole
                };
                // A refusal says that the window is not what we took it for.
                // Go by what the same model has answered since.
                let reply = request.max_tokens;
                let fits = !exceeds_window(after)
                    && (!refused
                        || (shorter && work.writer.is_known_to_fit(after.max(shortened), reply)));
                if rebuild || held_latest || fits {
                    break (shorter, after);
                }
                let before = request.messages.len();
                let Some(goes_on_from) = self.let_go(agent, &mut request.messages) else {
                    break (shorter, after);
                };
                used_saved = true;
                work.record.messages_removed += before.saturating_sub(request.messages.len());
                work.goes_on_from(goes_on_from);
            };
            work.record.tokens_after = after as usize;
            // One exchange that no summary could shorten is no failure of a
            // pass that made the request shorter. Work left out unread is.
            work.record.failure_reason = failure.clone().filter(|reason| {
                reason != writing::NO_SHORTER
                    || !shorter
                    || work.record.actual_strategy == TRUNCATION_STRATEGY
            });
            work.settled = true;
            drop(work);
            if (rebuild && (exceeds_window(after) || !shorter))
                || (used_saved && exceeds_window(after))
            {
                rebuild = false;
                before = after;
                continue;
            }
            if exceeds_window(after) || (refused && !shorter) {
                // A cut made ahead of need can come out longer, by the words
                // around its texts. What was saved stands, so make room.
                if held_latest || !must_shorten {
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
            live_inputs,
            restored_at,
            removable,
            ..
        } = cut;
        let mut history = HistoricalInputs::default();
        history.inputs.extend(&self.tail_inputs);
        let before = self.stretches.len();
        let supplied_before = self.passing.len();
        // An exchange too short to summarise must not prevent a later
        // batch from fitting. Leave originals where they are until a
        // following stretch makes room, even for this turn alone.
        let mut waiting = Vec::new();
        // Where a text goes that follows an exchange this cut left alone.
        let mut beyond = HashMap::new();
        for run in &parts {
            let on = beyond.get(&run.on).copied().or(run.on);
            let part = &run.indices;
            let saved = run.stored();
            let last = run.last();
            // The tail of an earlier exchange needs its own question and
            // corrections. Never repeat them with work on the live request.
            let asked = self.asked(run.on);
            let historical = asked.is_none_or(|id| self.restored_inputs.contains(&id));
            let mut pieces = Vec::new();
            let mut source = part.iter().map(|&at| (at, false)).collect::<Vec<_>>();
            if let Some(inputs) = self.portion_inputs.get(&request.messages[part[0]].id()) {
                for message in inputs {
                    pieces.push((Piece::message(message, true), Boundary::None));
                }
            } else if historical {
                for message in &history.inputs[history.after_reply..] {
                    // A temporary message can precede a visible correction
                    // even when the saved work already extends beyond it.
                    if restored_at.get(&message.id()).is_some_and(|&at| at > last) {
                        break;
                    }
                    pieces.push((Piece::message(message, true), Boundary::None));
                }
            } else {
                source.extend(
                    live_inputs
                        .iter()
                        .filter(|&&at| at <= last)
                        .map(|&at| (at, true)),
                );
                source.sort_unstable();
            }
            for (at, kept) in source {
                let message = &request.messages[at];
                let boundary = Boundary::of(message, kept);
                // A temporary note can divide a stored exchange into
                // separate runs. Only stored inputs cross that gap.
                if historical && run.needs_record() {
                    history.observe(boundary);
                }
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
                    for (index, part) in replay.iter().enumerate() {
                        let one = ChatMessage::with_tool_replay(message.role(), vec![part.clone()]);
                        let end = if index + 1 == replay.len() {
                            boundary
                        } else {
                            Boundary::None
                        };
                        pieces.push((Piece::message(&one, false), end));
                    }
                } else {
                    pieces.push((Piece::message(message, kept), boundary));
                }
            }
            let summary = match work.writer.summary(pieces, &carried).await {
                Ok(Some(text)) => Some(text),
                Ok(None) => {
                    failure.get_or_insert_with(|| writing::NO_SHORTER.into());
                    None
                }
                Err(AgentError::CompactionFailed(reason)) => {
                    note_failure(&mut failure, reason);
                    if saved {
                        break;
                    }
                    None
                }
                Err(error) => return Err(error),
            };
            if summary.is_none() {
                if !run.is_text(&request.messages) {
                    // Words would lose its picture, so it keeps its place.
                    // What follows can still make room, and goes after it.
                    let exchange = part.iter().map(|&at| &request.messages[at]);
                    let coming = waiting
                        .iter()
                        .filter(|(earlier, _): &&(&Run, _)| earlier.needs_record())
                        .count();
                    let left = Left {
                        messages: exchange.map(ChatMessage::id).collect(),
                        record: *run.covered.last().unwrap_or(&request.messages[last].id()),
                        on,
                        after: run.after.unwrap_or(self.stretches.len() + coming),
                    };
                    beyond.insert(run.on, left.end());
                    self.left.push(left);
                    continue;
                }
                waiting.push((run, on));
                // Once an earlier cut has made room, a short temporary
                // note can still save a message by riding on the request.
                let remaining =
                    request.messages.len() - gone.len() + usize::from(self.opening.is_none());
                let over_cap = matches!(config.compaction_threshold,
                    CompactionThreshold::MessageCount(n) if remaining > n as usize);
                if !over_cap
                    || gone.is_empty()
                    || saved
                    || asked != self.current
                    || waiting.len() > 1
                {
                    continue;
                }
            }
            let originals = waiting.drain(..).map(|(earlier, on)| {
                let messages = earlier
                    .indices
                    .iter()
                    .map(|&at| request.messages[at].clone())
                    .collect::<Vec<_>>();
                let text = agent.scan_output(&succession::transcript(&messages));
                (earlier, on, text, true)
            });
            let strategy = if summary.is_some() {
                succession::THRESHOLD_STRATEGY
            } else {
                succession::OWN_WORDS_STRATEGY
            };
            for (run, on, text, verbatim) in
                originals.chain(summary.map(|text| (run, on, text, false)))
            {
                if run.needs_record() {
                    let stretch = ConversationStretch {
                        thread_id: execution.thread_id,
                        sequence: self.stretches.len() + 1,
                        turn_id: execution.turn_id,
                        round: work.round,
                        covered: run.covered.clone(),
                        summary: text,
                        account: None,
                        reason: work.reason.into(),
                        // The thread knows an exchange by its first record.
                        follows: on.map(|id| {
                            let left = self.left.iter().find(|left| left.end() == id);
                            left.map_or(id, |left| left.record)
                        }),
                        verbatim,
                    };
                    agent.storage.save_stretch(stretch.clone()).await?;
                    if let Some(id) = on {
                        self.steps.insert(stretch.sequence, id);
                    }
                    self.stretches.push(stretch);
                } else {
                    self.passing.push(Passing {
                        portion: run.after.filter(|_| run.stored()).map(|n| n + 1),
                        text,
                        verbatim,
                        after: run.after.unwrap_or(self.stretches.len()),
                        on,
                    });
                    self.passing_account = None;
                }
                gone.extend_from_slice(&run.indices);
            }
            // This also commits any waiting originals. A reply still
            // waiting at the end of the cut needs its question next time.
            history.mark_saved();
            work.goes_on_from(strategy);
            work.record.messages_removed = gone.len();
        }
        if self.stretches.len() > before {
            self.tail_inputs = history.saved_inputs();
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
            self.left.clear();
            work.record.actual_strategy = TRUNCATION_STRATEGY.into();
            work.record.messages_removed = gone.len();
        }
        let removed = gone.len();
        if removed == 0 {
            // Only an answer that came back no shorter would be the same
            // again. A writer that failed can do better next time.
            self.futile = (failure.as_deref() == Some(writing::NO_SHORTER)).then_some(removable);
            request.messages = original;
        } else {
            self.futile = None;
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
            match work.writer.joined_passing(&self.passing).await {
                Ok(text) => {
                    self.passing_account = Some(Passing {
                        portion: None,
                        text,
                        after,
                        on,
                        verbatim: false,
                    })
                }
                Err(AgentError::CompactionFailed(reason)) => note_failure(&mut failure, reason),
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
                Err(AgentError::CompactionFailed(reason)) => note_failure(&mut failure, reason),
                Err(error) => return Err(error),
            }
        }
        // Bound the material an overall account cannot replace here.
        // Reuse a local join until another summary's worth has built up.
        for range in self.joinable() {
            let (first, last) = range.into_inner();
            let covered = self.joins.get(&first).map_or(first - 1, |(n, _)| *n);
            if covered >= last {
                continue;
            }
            if !work.must_shorten && !work.writer.worth_joining(&self.stretches[covered..last]) {
                continue;
            }
            match work
                .writer
                .joined_stretches(&self.stretches[first - 1..last])
                .await
            {
                Ok(text) => {
                    self.joins.insert(first, (last, text));
                    synthesised = true;
                }
                Err(AgentError::CompactionFailed(reason)) => note_failure(&mut failure, reason),
                Err(error) => return Err(error),
            }
        }
        let mut local = None;
        if updated || synthesised {
            self.place_opening(&mut request.messages, None);
        } else if !pending
            // Try the saved texts without their old inputs before
            // paying for another version of the same material.
            && self.restored_inputs.is_empty()
            && failure.is_none()
            && self.opening.is_some()
            && (self.account_limit() > 0 || (self.stretches.is_empty() && passing_place.is_some()))
        {
            // A smaller model may not fit even the previous opening.
            // Fit a local version from the originals, leaving the saved
            // summary and account available in full.
            let shorter = match &self.stretches[..self.account_limit()] {
                [] => work.writer.joined_passing(&self.passing).await,
                only @ [_] => work.writer.joined_stretches(only).await,
                several => work.writer.account(several, &carried).await,
            };
            match shorter {
                Ok(text) => {
                    if self.stretches.is_empty() {
                        self.passing_account = passing_place.map(|(after, on)| Passing {
                            portion: None,
                            text,
                            after,
                            on,
                            verbatim: false,
                        });
                        self.place_opening(&mut request.messages, None);
                    } else {
                        local = Some(text);
                        self.place_opening(&mut request.messages, local.as_deref());
                    }
                    synthesised = true;
                }
                Err(AgentError::CompactionFailed(reason)) => note_failure(&mut failure, reason),
                Err(error) => return Err(error),
            }
        }
        // A joint reply has no reliable boundary for a note. Use only
        // the reports already on each side, even after a length refusal.
        if work.must_shorten
            && self.report_codec.is_none()
            && !self.passing.is_empty()
            && !self.stretches.is_empty()
            && (estimated_size(request)
                > crate::config::input_capacity(config.planning_window(), request.max_tokens)
                || (work.refused
                    && !work
                        .writer
                        .is_known_to_fit(estimated_size(request), request.max_tokens)))
        {
            let model = request
                .model
                .as_deref()
                .unwrap_or_else(|| agent.provider.model_id());
            self.report_codec = Some(TiktokenTokeniser::new(model));
            self.place_opening(&mut request.messages, local.as_deref());
            work.goes_on_from(self.saved_texts());
        }
        if removed > 0
            && let Some(dispatcher) = &agent.tool_dispatcher
        {
            dispatcher.conversation_compacted(&request.messages);
        }
        if synthesised {
            work.goes_on_from(succession::THRESHOLD_STRATEGY);
        }
        Ok(failure)
    }

    async fn cut(
        &mut self,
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
        // Replay can also include temporary user messages. Only inputs
        // belonging to the thread may guide a new saved summary.
        self.restored_inputs.retain(|id| stored.contains(id));
        for inputs in self.portion_inputs.values_mut() {
            inputs.retain(|message| stored.contains(&message.id()));
        }
        self.tail_inputs
            .retain(|message| stored.contains(&message.id()));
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
                    cut.live_inputs.extend(range);
                }
            } else if self.restored_inputs.contains(&first.id()) {
                // Keep the input in place. It can explain the remaining
                // work without becoming part of a later stretch.
                on = Some(first.id());
                cut.restored_at.insert(first.id(), range.start);
            } else if let Some(left) = self.left.iter().find(|l| l.messages.contains(&first.id())) {
                on = Some(left.end());
            } else if cut.held_latest
                || (range.start >= last_request && Some(range.start) == latest && !include_latest)
            {
                // A later correction must stay behind the whole exchange.
                cut.held_latest = true;
            } else {
                let after = self.restored_after.get(&first.id()).copied();
                let replayed = after.is_some_and(|n| {
                    self.divided.contains(&(n + 1))
                        && self.stretches[n].covered.contains(&first.id())
                });
                let recorded = replayed
                    || stored.contains(&first.id())
                    || is_recorded_call(agent, group).await?;
                let record = (recorded && !self.apart).then_some(first.id());
                cut.take(range, record, on, after.filter(|_| replayed || !recorded));
            }
        }
        Ok(cut)
    }
}

/// Consecutive material of one kind. A temporary note between two
/// exchanges ends a stored stretch, even when one cut takes all three.
#[derive(Default)]
struct Run {
    on: Option<Uuid>,
    /// A temporary note or part of a divided stretch has a place among
    /// already saved summaries. Neither needs another record.
    after: Option<usize>,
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

    fn needs_record(&self) -> bool {
        self.stored() && self.after.is_none()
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
    /// Kept context for work on the current request.
    live_inputs: Vec<usize>,
    /// The tokens its runs hold.
    removable: u64,
    /// Positions of inputs still visible after restoring a saved stretch.
    restored_at: HashMap<Uuid, usize>,
}

impl Cut {
    fn take(
        &mut self,
        range: std::ops::Range<usize>,
        record: Option<Uuid>,
        on: Option<Uuid>,
        after: Option<usize>,
    ) {
        // The request stays visible but its ID is not covered. Keep each
        // stretch on one side so it still has one place on the next turn.
        if self.parts.last().is_none_or(|run| {
            run.after != after || run.stored() != record.is_some() || run.on != on
        }) {
            self.parts.push(Run::default());
        }
        let run = self.parts.last_mut().expect("a run of messages");
        run.on = on;
        run.after = after;
        run.covered.extend(record);
        run.indices.extend(range);
    }

    /// The tokens each run holds.
    fn sizes(&self, request: &CompletionRequest, agent: &Agent) -> Vec<u64> {
        let model = request
            .model
            .as_deref()
            .unwrap_or_else(|| agent.provider.model_id());
        let codec = TiktokenTokeniser::new(model)
            .for_supplied_reasoning(agent.config.accepts_supplied_reasoning);
        let priming = codec.count_messages(&[]);
        let size = |&index: &usize| {
            let one = std::slice::from_ref(&request.messages[index]);
            (codec.count_messages(one) - priming) as u64
        };
        self.parts
            .iter()
            .map(|run| run.indices.iter().map(size).sum())
            .collect()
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

/// What a pass records whose writer failed, where the earlier messages were
/// left out with nothing in their place.
const TRUNCATION_STRATEGY: &str = "truncation";

/// Keep why a pass fell short. A writer that could do no better says less
/// than one that failed.
fn note_failure(failure: &mut Option<String>, reason: String) {
    if failure.is_none() || reason != writing::NO_SHORTER {
        *failure = Some(reason);
    }
}

impl Compaction<'_> {
    /// Record what the conversation goes on from. A text written now says
    /// most of what was done, then summaries from before.
    fn goes_on_from(&mut self, strategy: &'static str) {
        let rank = |strategy: &str| match strategy {
            succession::THRESHOLD_STRATEGY => 3,
            succession::SAVED_TEXTS_STRATEGY => 2,
            succession::OWN_WORDS_STRATEGY => 1,
            _ => 0,
        };
        if rank(strategy) > rank(&self.record.actual_strategy) {
            self.record.actual_strategy = strategy.into();
        }
    }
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

/// Whether saved summaries cover any of `messages`.
pub fn stands_for_any(stretches: &[ConversationStretch], messages: &[ChatMessage]) -> bool {
    let covered: HashSet<_> = stretches.iter().flat_map(|s| &s.covered).collect();
    messages.iter().any(|m| covered.contains(&m.id()))
}

/// A stored stretch as an agent is shown it.
fn shown(stretch: &ConversationStretch) -> Shown<'_> {
    let (number, text) = (stretch.sequence, stretch.summary.as_str());
    if stretch.verbatim {
        Shown::Messages { number, text }
    } else {
        Shown::Summary { number, text }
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

/// Whether this is a call and its results that the thread holds.
async fn is_recorded_call(agent: &Agent, round: &[ChatMessage]) -> Result<bool, AgentError> {
    Ok(round.last().is_some_and(ChatMessage::carries_tool_result)
        && agent.storage.get_tool_call(round[0].id()).await?.is_some())
}

async fn in_thread(
    agent: &Agent,
    thread_id: Uuid,
    round: &[ChatMessage],
) -> Result<bool, AgentError> {
    let row = agent.storage.get_message(round[0].id()).await?;
    Ok(row.is_some_and(|row| row.thread_id == thread_id) || is_recorded_call(agent, round).await?)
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
