//! Compact the complete native request between rounds. A conversation's
//! saved stretches survive the turn, including a summary whose synthesis
//! was interrupted.

mod size;
mod writing;

use crate::{Agent, AgentError, AgentEvent, CompactionThreshold, context::TurnExecutionContext};
pub use size::{SuppliedReasoning, ThresholdEvaluation, exceeds_threshold_with_model};
use std::collections::HashSet;
use swage_context::compaction::{request_position, rounds};
use swage_context::succession::{self, SuccessionElement};

use swage_core::{ChatMessage, CompletionRequest, ProviderError, Role};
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

    async fn instructions(&self) -> Result<&'static str, String> {
        Ok(succession::SUMMARY_INSTRUCTIONS)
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

/// The state belongs to a turn, including retries of its current request.
#[derive(Default)]
pub(crate) struct Conversation {
    focus: Option<String>,
    // Only stretches with records in the thread belong in its account.
    stretches: Vec<ConversationStretch>,
    // An assembly can also supply history with no stored counterpart.
    // Its notes travel beside the account for this turn alone.
    temporary: Vec<String>,
    temporary_account: Option<String>,
    opening: Option<Uuid>,
    // Set where the agent has the tool that opens this thread again.
    readable_thread: Option<Uuid>,
    pinned: HashSet<Uuid>,
    current: Option<Uuid>,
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

    pub fn pin(&mut self, id: Uuid) {
        self.pinned.insert(id);
    }

    pub fn is_pinned(&self, id: Uuid) -> bool {
        self.pinned.contains(&id)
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
        if let Some(at) = request_position(messages) {
            self.current = Some(messages[at].id());
            self.pin(messages[at].id());
        }
        self.stretches = agent.storage.conversation_stretches(thread_id).await?;
        if self.stretches.is_empty() {
            return Ok(());
        }
        let covered: HashSet<_> = self
            .stretches
            .iter()
            .flat_map(|s| s.covered.iter().copied())
            .collect();
        let mut kept = Vec::new();
        restate(agent, messages, self.current);
        for range in rounds(messages) {
            let first = &messages[range.start];
            if first.role() == Role::System
                || self.pinned.contains(&first.id())
                || !covered.contains(&first.id())
            {
                kept.extend_from_slice(&messages[range]);
            }
        }
        self.readable_thread = readable(agent, thread_id);
        self.place_opening(&mut kept);
        if let Some(dispatcher) = &agent.tool_dispatcher {
            dispatcher.conversation_compacted(&kept);
        }
        *messages = kept;
        Ok(())
    }

    /// An account write can fail after the new summary was committed.
    /// Continue from the last complete account and just the uncovered
    /// summaries until synthesis succeeds. Never restart the stretch.
    fn place_opening(&mut self, messages: &mut Vec<ChatMessage>) {
        if let Some(id) = self.opening.take() {
            messages.retain(|m| m.id() != id);
        }
        let first = self
            .stretches
            .iter()
            .rposition(|s| s.account.is_some())
            .unwrap_or(0);
        let temporary = self
            .temporary_account
            .as_ref()
            .map_or(self.temporary.as_slice(), std::slice::from_ref);
        let body = self.stretches[first..]
            .iter()
            .map(|s| s.account.as_ref().unwrap_or(&s.summary))
            .chain(temporary)
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join("\n\n");
        self.insert_opening(messages, body);
    }

    fn insert_opening(&mut self, messages: &mut Vec<ChatMessage>, body: String) {
        // Notes on history the thread does not hold can't be looked up.
        let readable = self.readable_thread.filter(|_| !self.stretches.is_empty());
        let frame = SuccessionElement::new(body, 0, messages.len())
            .with_readable_thread(readable)
            .render();
        let opening = ChatMessage::new(Role::System, frame);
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
        let before = count(request).await?;
        if matches!(
            config.compaction_threshold,
            CompactionThreshold::MessageCount(0)
        ) {
            return Err(AgentError::CompactionFailed(
                "No room was allowed for the current request.".into(),
            ));
        }
        let by_messages = matches!(config.compaction_threshold,CompactionThreshold::MessageCount(max) if request.messages.len()>max as usize);
        let due = refused || by_messages || before.tokens > limit;
        let pending = !self.tried_account
            && self.stretches.last().is_some_and(|s| {
                s.sequence > 1 && s.account.is_none() && s.turn_id != execution.turn_id
            });
        if !due && !pending {
            return Ok(());
        }
        self.readable_thread = readable(agent, execution.thread_id);
        let started = std::time::Instant::now();
        let original = request.messages.clone();
        let mut cut = Cut::default();
        if due {
            restate(agent, &mut request.messages, self.current);
            cut = self.cut(&request.messages, execution, agent).await?;
            if cut.source.is_empty()
                && !pending
                && (self.opening.is_none() || (!refused && !exceeds_window(before.tokens)))
            {
                request.messages = original;
                return if refused || exceeds_window(before.tokens) {
                    Err(AgentError::ContextTooLong)
                } else {
                    Ok(())
                };
            }
        }
        let reason = if refused {
            "The provider refused the request because it was too long."
        } else if by_messages {
            "The conversation passed its message threshold."
        } else {
            "The request reached its token threshold."
        };
        let focus = self.focus.clone();
        let mut writer =
            writing::Writer::new(agent, request.model.as_deref(), focus.as_deref()).await?;
        let mut failure = None;
        let mut removed = 0;
        let temporary = cut.covered.is_empty();
        if !cut.source.is_empty() {
            match writer.stretch(&cut.source, &cut.carried).await {
                Ok(summary) => {
                    if temporary {
                        self.temporary.push(summary);
                        self.temporary_account = None;
                    } else {
                        let stretch = ConversationStretch {
                            thread_id: execution.thread_id,
                            sequence: self.stretches.len() + 1,
                            turn_id: execution.turn_id,
                            round,
                            covered: cut.covered,
                            summary,
                            account: None,
                            reason: reason.into(),
                        };
                        agent.storage.save_stretch(stretch.clone()).await?;
                        self.stretches.push(stretch);
                    }
                    removed = cut.source.len();
                    request.messages = cut.kept;
                }
                Err(AgentError::CompactionFailed(reason)) => {
                    failure = Some(reason);
                    // Preserve the explicit message cap for embedders whose
                    // writer is unavailable, without discarding live rounds.
                    if matches!(config.compaction_threshold, CompactionThreshold::MessageCount(n) if cut.kept.len()>= n as usize)
                        && round == 1
                        && !refused
                        && self.stretches.is_empty()
                    {
                        request.messages = cut.kept;
                        removed = cut.source.len();
                    } else {
                        request.messages = original;
                    }
                }
                Err(error) => return Err(error),
            }
        } else {
            request.messages = original;
        }
        let updated = removed > 0 && failure.is_none();
        let mut synthesised = false;
        if updated && temporary && self.temporary.len() > 1 {
            match writer.account(self.temporary.iter()).await {
                Ok(text) => self.temporary_account = Some(text),
                Err(AgentError::CompactionFailed(reason)) => failure = Some(reason),
                Err(error) => return Err(error),
            }
        }
        if ((updated && !temporary) || pending) && self.stretches.len() > 1 {
            self.tried_account = true;
            match writer
                .account(self.stretches.iter().map(|s| &s.summary))
                .await
            {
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
        if updated || synthesised {
            self.place_opening(&mut request.messages);
        } else if !pending && failure.is_none() && self.opening.is_some() {
            // A smaller model may not fit even the previous opening.
            // Fit a local version from the originals, leaving the saved
            // summary and account available in full.
            let originals = self
                .stretches
                .iter()
                .map(|s| &s.summary)
                .chain(&self.temporary);
            match writer.account(originals).await {
                Ok(text) => {
                    request.messages.retain(|m| Some(m.id()) != self.opening);
                    self.insert_opening(&mut request.messages, text);
                    synthesised = true;
                }
                Err(AgentError::CompactionFailed(reason)) => failure = Some(reason),
                Err(error) => return Err(error),
            }
        }
        let after = count(request).await?;
        if removed > 0
            && let Some(dispatcher) = &agent.tool_dispatcher
        {
            dispatcher.conversation_compacted(&request.messages);
        }
        let _ = events.send(AgentEvent::CompactionApplied {
            turn_id: execution.turn_id,
            record: CompactionRecord {
                element: "history".into(),
                requested_strategy: succession::THRESHOLD_STRATEGY.into(),
                actual_strategy: if updated || synthesised {
                    succession::THRESHOLD_STRATEGY
                } else if removed > 0 {
                    "truncation"
                } else {
                    "none"
                }
                .into(),
                messages_removed: removed,
                tokens_before: before.tokens as usize,
                tokens_after: after.tokens as usize,
                source_message_range: None,
                budget: Some(limit as usize),
                failure_reason: failure.clone(),
                focus: self.focus.clone(),
                diagnosis: None,
                calls: writer.calls,
                duration_ms: Some(succession::elapsed_ms(started)),
            },
        });
        if before.confirmed && before.tokens > limit && !after.confirmed {
            return Err(AgentError::CompactionFailed("The model reported too many tokens and could not confirm the shortened request fits.".into()));
        }
        if exceeds_window(after.tokens) || (refused && removed == 0 && !synthesised) {
            return Err(failure.map_or(AgentError::ContextTooLong, AgentError::CompactionFailed));
        }
        Ok(())
    }

    async fn cut(
        &self,
        messages: &[ChatMessage],
        execution: &TurnExecutionContext,
        agent: &Agent,
    ) -> Result<Cut, AgentError> {
        let mut cut = Cut::default();
        let mut pinned = self.pinned.clone();
        if let Some(at) = request_position(messages) {
            pinned.insert(messages[at].id());
        }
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
        // A post that joined an earlier turn has no row of its own, and is
        // rebuilt from its receipt under the same id each time.
        let turns = agent
            .storage
            .list_turn_ids_in_written_order(execution.thread_id)
            .await?;
        for receipt in agent.storage.steering_receipts(&turns).await? {
            stored.insert(receipt.offer.origin.message_id());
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
        for range in groups {
            let first = &messages[range.start];
            if Some(first.id()) == self.opening {
                continue;
            }
            let group = &messages[range.clone()];
            if first.role() == Role::System
                || pinned.contains(&first.id())
                || (range.start >= last_request
                    && (Some(range.start) == latest || first.role() == Role::User))
            {
                cut.kept.extend_from_slice(group);
                if first.role() == Role::System || pinned.contains(&first.id()) {
                    cut.carried.extend_from_slice(group);
                }
            } else {
                if stored.contains(&first.id())
                    || (group.last().is_some_and(ChatMessage::carries_tool_result)
                        && agent.storage.get_tool_call(first.id()).await?.is_some())
                {
                    cut.covered.push(first.id());
                }
                cut.source.extend_from_slice(group);
            }
        }
        Ok(cut)
    }
}

#[derive(Default)]
struct Cut {
    covered: Vec<Uuid>,
    source: Vec<ChatMessage>,
    kept: Vec<ChatMessage>,
    carried: Vec<ChatMessage>,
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
