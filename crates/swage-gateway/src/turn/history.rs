use super::{
    AppState, BTreeMap, ChatMessage, GatewayError, HashMap, HashSet, Role, ToolCall,
    ToolCallRecord, ToolResult, Uuid, opening::StandingOpening,
    provider_record::known_secret_values,
};
use crate::service::steering;
use std::collections::VecDeque;
use swage_core::secret_masking::{REDACTED_SECRET, mask_json_strings, mask_record_text};
use swage_core::{NativeReasoning, build_tool_round_messages_with_reasoning};

#[cfg(test)]
mod branch_tests;
#[cfg(test)]
mod reasoning_tests;
#[cfg(test)]
mod steering_tests;

#[cfg(test)]
pub(super) async fn rebuild_thread_history_messages(
    storage: &dyn swage_storage::store::Storage,
    thread_id: Uuid,
) -> Result<Vec<ChatMessage>, GatewayError> {
    rebuild_thread_history(
        storage,
        thread_id,
        None,
        Some(&[]),
        &swage_core::DeliveredMaterialFrame::authored(),
        None,
    )
    .await
    .map(|history| history.messages)
}

#[cfg(test)]
pub(super) async fn rebuild_thread_history_messages_with_secrets(
    storage: &dyn swage_storage::store::Storage,
    thread_id: Uuid,
    secret_values: &[String],
) -> Result<Vec<ChatMessage>, GatewayError> {
    rebuild_thread_history(
        storage,
        thread_id,
        None,
        Some(secret_values),
        &swage_core::DeliveredMaterialFrame::authored(),
        None,
    )
    .await
    .map(|history| history.messages)
}

/// The conversation so far, for the turn about to be sent.
pub(super) struct RebuiltHistory {
    /// As a turn that opens afresh sends it.
    pub messages: Vec<ChatMessage>,
    /// As a turn that keeps the standing opening sends it: with what the
    /// turns since told of it, and the instructions of the skills loaded in
    /// them whole, since neither is in that opening. `None` where there is
    /// nothing of the kind.
    pub under_opening: Option<Vec<ChatMessage>>,
    /// Where in `under_opening` each of the standing opening's notes stands.
    pub told_at: Vec<usize>,
    /// The message a change this turn tells goes on, by its place in either.
    pub tell_on: Option<usize>,
    /// Input row by turn, including a fallback that reused an earlier input.
    pub inputs: HashMap<Uuid, usize>,
}

impl RebuiltHistory {
    /// Keep both openings in step, including when a retry has no message
    /// of its own. The task, attachments and time stay on the same row.
    pub(super) fn prefix_request(&mut self, index: usize, prefix: &str) {
        for messages in std::iter::once(&mut self.messages).chain(self.under_opening.as_mut()) {
            let mut message = messages[index].as_ref().clone();
            message.content.insert(
                0,
                swage_core::ContentPart::Text {
                    text: prefix.to_owned(),
                },
            );
            messages[index] = message.into();
        }
    }

    /// Each form with [`keep_reasoning_sent_back`] applied, which leaves
    /// every message in its place.
    pub(super) fn keep_reasoning_sent_back(
        self,
        config: &swage_config::ResolvedConfig,
        reach: swage_core::ReasoningReplay,
    ) -> Self {
        Self {
            messages: keep_reasoning_sent_back(self.messages, config, reach),
            under_opening: self
                .under_opening
                .map(|messages| keep_reasoning_sent_back(messages, config, reach)),
            told_at: self.told_at,
            tell_on: self.tell_on,
            inputs: self.inputs,
        }
    }
}

/// [`rebuild_thread_history_messages_with_retrieval`] for the turn `turn_id`,
/// under the opening the thread stands on.
pub(super) async fn rebuild_history_under_opening(
    state: &AppState,
    thread_id: Uuid,
    retrieval: swage_core::ReplayRetrieval,
    frame: &swage_core::DeliveredMaterialFrame,
    turn_id: Uuid,
    standing: Option<&StandingOpening>,
) -> Result<RebuiltHistory, GatewayError> {
    let secret_values = replay_secret_values(state, thread_id).await;
    rebuild_thread_history(
        state.storage.as_ref(),
        thread_id,
        Some(retrieval),
        secret_values.as_deref(),
        frame,
        Some((turn_id, standing)),
    )
    .await
}

/// The registered values masked in what is replayed; `None` where they could
/// not be read, and nothing that might hold one is replayed.
async fn replay_secret_values(state: &AppState, thread_id: Uuid) -> Option<Vec<String>> {
    match known_secret_values(state).await {
        Ok(values) => Some(values),
        Err(_) => {
            tracing::warn!(%thread_id, "omitting replayed arguments and results because secret redaction is unavailable");
            None
        }
    }
}

pub(super) async fn rebuild_thread_history_messages_with_retrieval(
    state: &AppState,
    thread_id: Uuid,
    retrieval: swage_core::ReplayRetrieval,
    frame: &swage_core::DeliveredMaterialFrame,
) -> Result<Vec<ChatMessage>, GatewayError> {
    let secret_values = replay_secret_values(state, thread_id).await;
    rebuild_thread_history(
        state.storage.as_ref(),
        thread_id,
        Some(retrieval),
        secret_values.as_deref(),
        frame,
        None,
    )
    .await
    .map(|history| history.messages)
}

/// Keep every attempt in the transcript. In model history the newest
/// admitted retry replaces earlier unanswered inputs in its own chain.
/// A partial reply or a tool round still needs the request it answered.
async fn omit_retried_inputs(
    storage: &dyn swage_storage::Storage,
    turns: &[swage_storage::Turn],
    messages: &mut Vec<swage_storage::Message>,
    sent_input: &HashSet<Uuid>,
    answered: &HashSet<Uuid>,
) -> Result<(), GatewayError> {
    let mut retried = HashSet::new();
    let mut omitted = HashSet::new();
    for turn in turns.iter().rev() {
        let original = super::original_request_id(turn);
        if retried.contains(&original)
            && turn.state == swage_storage::TurnState::Failed
            && !answered.contains(&turn.id)
            && storage.list_tool_calls_by_turn(turn.id).await?.is_empty()
        {
            omitted.insert(turn.id);
        }
        if turn
            .inbound_audit
            .as_ref()
            .is_some_and(|audit| audit.retry_of.is_some())
            && sent_input.contains(&turn.id)
        {
            retried.insert(original);
        }
    }
    if !omitted.is_empty() {
        messages.retain(|message| {
            message.role != Role::User
                || message.origin != swage_storage::MessageOrigin::User
                || message.delivered
                || !message.turn_id.is_some_and(|id| omitted.contains(&id))
        });
    }
    Ok(())
}

async fn rebuild_thread_history(
    storage: &dyn swage_storage::store::Storage,
    thread_id: Uuid,
    retrieval: Option<swage_core::ReplayRetrieval>,
    secret_values: Option<&[String]>,
    frame: &swage_core::DeliveredMaterialFrame,
    for_turn: Option<(Uuid, Option<&StandingOpening>)>,
) -> Result<RebuiltHistory, GatewayError> {
    let mut stored_history = storage.list_messages_by_thread(thread_id).await?;
    stored_history.retain(|message| message.history == swage_storage::MessageHistory::Replay);
    // A steer belongs to the request that took it. Keep it out of the
    // opening inputs (including retry selection and turn-time stamping).
    let places = steering::places(storage, &stored_history).await?;
    let mut replay = TurnReplay {
        storage,
        retrieval,
        secret_values,
        frame,
        steers: HashMap::new(),
        turns_with_rounds: HashSet::new(),
    };
    for message in stored_history.extract_if(.., |message| places.contains_key(&message.id)) {
        let turn_id = message.turn_id.expect("receipt matched by turn");
        let attachments = super::message_attachments(&message.attachments)?;
        let content = if message.delivered {
            frame.wrap(&message.content)
        } else {
            message.content
        };
        let input = ChatMessage::recorded_parts(
            message.id,
            message.created_at,
            message.role,
            super::content_parts(content, &attachments),
        )
        .with_delivered(message.delivered);
        replay
            .steers
            .entry(turn_id)
            .or_default()
            .push((places[&message.id].0, input));
    }
    for inputs in replay.steers.values_mut() {
        inputs.sort_by_key(|(place, _)| *place);
    }
    // Each opening message a turn was sent carries the time the turn began, the
    // current turn's included, as it did on the turn's own requests: every
    // one of them, so that whichever a compaction or a cut keeps still says
    // it. A platform notice carries none, since no turn opened with it: one
    // left in place of a vetoed message stands for a turn that never ran. A
    // brief the platform composed as a turn's input, as the memory curator's
    // is, was sent like any other input and carries its turn's time.
    // Where a turn stands among the others is the order they were written
    // in, which a clock that stepped back between two of them leaves true.
    let written: HashMap<Uuid, usize> = storage
        .list_turn_ids_in_written_order(thread_id)
        .await?
        .into_iter()
        .enumerate()
        .map(|(order, turn_id)| (turn_id, order))
        .collect();
    let mut turns = storage.list_turns_by_thread(thread_id).await?;
    turns.sort_by_key(|turn| written.get(&turn.id).copied().unwrap_or(usize::MAX));
    let turn_began: HashMap<Uuid, chrono::DateTime<chrono::Utc>> = turns
        .iter()
        .map(|turn| (turn.id, turn.created_at))
        .collect();
    let turn_position: HashMap<Uuid, usize> = turns
        .iter()
        .enumerate()
        .map(|(position, turn)| (turn.id, position))
        .collect();
    // A turn sent no input of its own where it retries an earlier attempt's
    // input, as a workflow call's fallback model does, but also where it was
    // refused or failed before its input was recorded. Material delivered
    // to a turn is its input where the turn was started with it, as one that
    // a helper's result starts is; a result delivered as a retry began leaves
    // it a retry.
    let started_with: HashMap<Uuid, &str> = turns
        .iter()
        .filter_map(|turn| Some((turn.id, turn.user_input.as_deref()?)))
        .collect();
    let turns_sent_input: HashSet<Uuid> = stored_history
        .iter()
        .filter(|message| message.role == Role::User)
        .filter_map(|message| {
            let turn = message.turn_id?;
            let sent = !message.delivered
                || started_with
                    .get(&turn)
                    .is_some_and(|input| input.contains(&message.content));
            sent.then_some(turn)
        })
        .collect();
    // A turn that left no row at all, as a retry stopped before it answered
    // does, still replays the rounds it ran, where it stands among the
    // turns: before the rows of the first turn written after it. One still
    // running is the turn being sent, which stands after every row.
    let turns_with_rows: HashSet<Uuid> = stored_history
        .iter()
        .filter_map(|message| message.turn_id)
        .collect();
    let (rowless_ended, rowless_running): (Vec<_>, Vec<_>) = turns
        .iter()
        .enumerate()
        .filter(|(_, turn)| !turns_with_rows.contains(&turn.id))
        .map(|(position, turn): (usize, &swage_storage::model::Turn)| (position, turn.id))
        .partition(|&(position, _)| turns[position].state.is_terminal());
    let mut rowless_turns = rowless_ended.into_iter().peekable();
    // Where each message from the person sits in the rebuild, and where
    // each turn's own part of it begins.
    let mut person_messages: Vec<usize> = Vec::new();
    // The first message each turn was sent, which a change it told goes on.
    let mut first_sent: HashMap<Uuid, usize> = HashMap::new();
    let mut turn_starts: HashMap<Uuid, usize> = HashMap::new();
    let mut rebuilt = Vec::new();
    let mut replay_inserted_for_turn = HashSet::new();

    // A turn's durable tool rounds replay before its assistant message. A turn
    // that never reached one — interrupted mid-tool — still replays its
    // rounds after its last user message, so a resumed
    // continuation sees the calls that already ran (and those cut off) instead
    // of selecting them again.
    let turns_with_assistant_message: HashSet<Uuid> = stored_history
        .iter()
        .filter(|message| message.role == Role::Assistant)
        .filter_map(|message| message.turn_id)
        .collect();

    let mut answered = turns_with_assistant_message.clone();
    answered.extend(replay.steers.keys().copied());
    omit_retried_inputs(
        storage,
        &turns,
        &mut stored_history,
        &turns_sent_input,
        &answered,
    )
    .await?;

    let mut replay_anchor = HashMap::new();
    for (index, message) in stored_history.iter().enumerate() {
        if let Some(turn_id) = message.turn_id {
            replay_anchor.insert(turn_id, index);
        }
    }
    for (index, message) in stored_history.iter().enumerate() {
        if message.role == Role::User
            && let Some(turn_id) = message.turn_id
        {
            replay_anchor.insert(turn_id, index);
        }
    }

    for (index, message) in stored_history.into_iter().enumerate() {
        if let Some(position) = message.turn_id.and_then(|id| turn_position.get(&id)) {
            while let Some((_, turn_id)) = rowless_turns.next_if(|(before, _)| before < position) {
                turn_starts.insert(turn_id, rebuilt.len());
                rebuilt.extend(replay.rounds(turn_id, None).await?);
            }
        }
        if let Some(turn_id) = message.turn_id {
            turn_starts.entry(turn_id).or_insert(rebuilt.len());
        }
        let replay_turn = message.turn_id.filter(|turn_id| {
            !replay_inserted_for_turn.contains(turn_id)
                && (message.role == Role::Assistant
                    || (!turns_with_assistant_message.contains(turn_id)
                        && replay_anchor.get(turn_id) == Some(&index)))
        });
        let replay_before = replay_turn.filter(|_| message.role == Role::Assistant);
        let replay_after = replay_turn.filter(|_| message.role != Role::Assistant);

        let mut message = message;
        let mut reply_reasoning = Vec::new();
        if let Some(turn_id) = replay_before {
            replay_inserted_for_turn.insert(turn_id);
            let had_text = !message.content.is_empty();
            rebuilt.extend(
                replay
                    .rounds(turn_id, Some((&mut message.content, &mut reply_reasoning)))
                    .await?,
            );
            // Stop can leave a partial reply containing only the text
            // already returned to the rounds before a steer.
            if had_text
                && message.content.is_empty()
                && reply_reasoning.is_empty()
                && message.attachments.is_empty()
            {
                continue;
            }
        }

        match message.role {
            Role::Tool => {
                if let Some(call_id) = message.tool_call_id {
                    rebuilt.push(
                        ChatMessage::tool_result(call_id, message.content)
                            .with_record_id(message.id),
                    );
                }
            }
            role => {
                let attachments = super::message_attachments(&message.attachments)?;
                // A delivered row rides the user role because providers
                // accept no other role for it: a system row is hoisted into
                // the system prompt or ranked above the user, and a tool row
                // is dropped unless it answers a recorded call. The frame
                // carries what the role cannot.
                let text = if message.delivered {
                    match message.workflow_run_id.map(|id| id.to_string()) {
                        // A person is told of a run by what it is about and
                        // follows a link to it; an agent reaches it by its id.
                        Some(run) if !message.content.contains(&run) => {
                            frame.wrap(&format!("{}\n\nRun id: {run}", message.content))
                        }
                        _ => frame.wrap(&message.content),
                    }
                } else {
                    message.content
                };
                let mut rebuilt_message = ChatMessage::recorded_parts(
                    message.id,
                    message.created_at,
                    role,
                    super::content_parts(text, &attachments),
                )
                .with_reasoning(reply_reasoning)
                .with_delivered(message.delivered);
                if role == Role::User
                    && !(message.delivered
                        && message.origin == swage_storage::MessageOrigin::Platform)
                    && let Some(turn_id) = message.turn_id
                    && let Some(&began) = turn_began.get(&turn_id)
                {
                    rebuilt_message = swage_context::turn_time::stamped(rebuilt_message, began);
                    first_sent.entry(turn_id).or_insert(rebuilt.len());
                }
                if rebuilt_message.is_from_person() {
                    person_messages.push(rebuilt.len());
                }
                rebuilt.push(rebuilt_message);
            }
        }

        if let Some(turn_id) = replay_after {
            replay_inserted_for_turn.insert(turn_id);
            rebuilt.extend(replay.rounds(turn_id, None).await?);
        }
    }

    for turn_id in rowless_turns
        .map(|(_, turn_id)| turn_id)
        .chain(rowless_running.into_iter().map(|(_, turn_id)| turn_id))
    {
        turn_starts.insert(turn_id, rebuilt.len());
        rebuilt.extend(replay.rounds(turn_id, None).await?);
    }

    // A retry's request opens with the person's latest message before the
    // retry's own part of the conversation, so that message carries the
    // retry's time in place of the attempt's, and keeps it once later turns
    // follow: the history sent after the retry says what the retry was
    // sent. A retry is one that sent no input of its own and is still
    // running, as the turn now being sent is, or ran: it answered or ran a
    // tool round. Where the retry stands is read from the order its rows
    // were written in, not from its clock, and a later retry of the same
    // message dates it last.
    let mut retries: Vec<_> = turns
        .iter()
        .filter(|turn| {
            !turns_sent_input.contains(&turn.id)
                && (!turn.state.is_terminal()
                    || turns_with_assistant_message.contains(&turn.id)
                    || replay.turns_with_rounds.contains(&turn.id))
        })
        .map(|turn| {
            let start = turn_starts.get(&turn.id).copied().unwrap_or(rebuilt.len());
            (start, turn.created_at, turn.id)
        })
        .collect();
    retries.sort_by_key(|(start, _, _)| *start);
    let mut reused_inputs = Vec::new();
    for (start, began, turn_id) in retries {
        if let Some(&index) = person_messages.iter().rev().find(|&&index| index < start) {
            reused_inputs.push((turn_id, index));
            rebuilt[index] = swage_context::turn_time::restamped(rebuilt[index].clone(), began);
        }
    }

    // A change is told on the first message its turn was sent. A turn that
    // sent none of its own was sent the person's last message before it, and
    // one whose input a later retry replaced is spoken for by that retry.
    let tell_on = |turn_id: Uuid| {
        let before = |start: usize| {
            person_messages
                .iter()
                .rev()
                .find(|&&index| index < start)
                .copied()
        };
        let position = turn_position.get(&turn_id).copied();
        first_sent
            .get(&turn_id)
            .copied()
            .or_else(|| {
                let start = turn_starts.get(&turn_id).copied();
                start.and_then(before)
            })
            .or_else(|| {
                first_sent
                    .iter()
                    .filter(|(other, _)| turn_position.get(other).copied() > position)
                    .map(|(_, &index)| index)
                    .min()
            })
            .or_else(|| before(rebuilt.len()))
    };
    let mut under_opening = None;
    let mut told_at = Vec::new();
    if let Some((_, Some(standing))) = for_turn {
        let opened_at = turn_position.get(&standing.opened_by).copied();
        let mut messages = rebuilt.clone();
        let mut differs = carry_skills_whole(
            storage,
            &mut messages,
            turns
                .iter()
                .enumerate()
                .filter(|(position, _)| Some(*position) >= opened_at)
                .map(|(_, turn)| turn.id),
            &turn_starts,
            secret_values,
        )
        .await?;
        for note in &standing.notes {
            let index = tell_on(note.turn_id);
            if let Some(index) = index {
                messages[index] =
                    swage_context::opening::noted(messages[index].clone(), &note.text);
                differs = true;
            }
            told_at.push(index.unwrap_or_default());
        }
        under_opening = differs.then_some(messages);
    }
    let tell_on = for_turn.and_then(|(turn_id, _)| tell_on(turn_id));
    for (turn, index) in reused_inputs {
        first_sent.entry(turn).or_insert(index);
    }
    Ok(RebuiltHistory {
        messages: rebuilt,
        under_opening,
        told_at,
        tell_on,
        inputs: first_sent,
    })
}

/// Put back whole, in `messages`, the instructions each skill loaded in one
/// of `turns` was answered with; whether there were any.
async fn carry_skills_whole(
    storage: &dyn swage_storage::store::Storage,
    messages: &mut [ChatMessage],
    turns: impl Iterator<Item = Uuid>,
    turn_starts: &HashMap<Uuid, usize>,
    secret_values: Option<&[String]>,
) -> Result<bool, GatewayError> {
    // Each call a message makes, by its id, with whether it loads a skill.
    let calls_in = |message: &ChatMessage| -> Vec<(String, bool)> {
        message
            .tool_replay()
            .into_iter()
            .flatten()
            .filter_map(|part| match part {
                swage_core::ToolReplayPart::ToolCall { name, call_id, .. } => Some((
                    call_id.clone(),
                    name == crate::tool::skill_activate::SKILL_ACTIVATE_TOOL,
                )),
                _ => None,
            })
            .collect()
    };
    let loads_a_skill = |message: &ChatMessage| calls_in(message).iter().any(|(_, loads)| *loads);
    let Some(secret_values) = secret_values.filter(|_| messages.iter().any(loads_a_skill)) else {
        return Ok(false);
    };
    let mut carried = false;
    for turn_id in turns {
        let Some(&start) = turn_starts.get(&turn_id) else {
            continue;
        };
        let end = turn_starts
            .values()
            .copied()
            .filter(|&other| other > start)
            .min()
            .unwrap_or(messages.len());
        if !messages[start..end].iter().any(loads_a_skill) {
            continue;
        }
        // Several calls of a turn can share an id, within a round or across
        // rounds, so each id's calls and results are paired in order.
        let mut whole: HashMap<String, VecDeque<Option<String>>> = HashMap::new();
        for record in storage
            .list_tool_calls_by_turn(turn_id)
            .await?
            .iter()
            .filter(|record| record.tool == crate::tool::skill_activate::SKILL_ACTIVATE_TOOL)
        {
            let mut result = crate::tool::tool_result_read::whole_model_result(record);
            if let Some(result) = &mut result {
                mask_record_text(result, secret_values);
            }
            whole
                .entry(record.call_id.clone())
                .or_default()
                .push_back(result);
        }
        let mut loads: HashMap<String, VecDeque<bool>> = HashMap::new();
        for message in &mut messages[start..end] {
            let calls = calls_in(message);
            if !calls.is_empty() {
                loads.clear();
            }
            for (call_id, loads_a_skill) in calls {
                loads.entry(call_id).or_default().push_back(loads_a_skill);
            }
            *message = message.clone().with_result_contents(|call_id| {
                if !loads.get_mut(call_id)?.pop_front()? {
                    return None;
                }
                let result = whole.get_mut(call_id)?.pop_front()??;
                carried = true;
                Some(result)
            });
        }
    }
    Ok(carried)
}

/// The rounds of a turn, whether followed by a reply or cut off before
/// one was written. A request can have taken input even without any calls.
struct TurnReplay<'a> {
    storage: &'a dyn swage_storage::Storage,
    retrieval: Option<swage_core::ReplayRetrieval>,
    secret_values: Option<&'a [String]>,
    frame: &'a swage_core::DeliveredMaterialFrame,
    steers: HashMap<Uuid, Vec<(steering::Place, ChatMessage)>>,
    turns_with_rounds: HashSet<Uuid>,
}

impl TurnReplay<'_> {
    async fn rounds(
        &mut self,
        turn_id: Uuid,
        reply: Option<(&mut String, &mut Vec<NativeReasoning>)>,
    ) -> Result<Vec<ChatMessage>, GatewayError> {
        let calls = self.storage.list_tool_calls_by_turn(turn_id).await?;
        let steers = self.steers.remove(&turn_id).unwrap_or_default();
        if !calls.is_empty() || !steers.is_empty() {
            self.turns_with_rounds.insert(turn_id);
        } else if reply.is_none() {
            return Ok(Vec::new());
        }
        let reasoning = load_turn_reasoning(self.storage, turn_id, &calls).await?;
        let reply = reply.map(|(text, kept)| {
            *kept = reasoning.reply;
            text
        });
        Ok(compact_tool_replay_messages_with_retrieval(
            &calls,
            self.retrieval,
            self.secret_values,
            self.frame,
            steers,
            RoundReplies {
                reasoning: &reasoning.rounds,
                text: &reasoning.round_text,
                reply,
            },
        )?)
    }
}

#[cfg(test)]
pub(super) fn compact_tool_replay_messages(
    records: &[ToolCallRecord],
) -> Result<Vec<ChatMessage>, swage_core::StorageError> {
    compact_tool_replay_messages_with_retrieval(
        records,
        None,
        Some(&[]),
        &swage_core::DeliveredMaterialFrame::authored(),
        Vec::new(),
        RoundReplies {
            reasoning: &BTreeMap::new(),
            text: &BTreeMap::new(),
            reply: None,
        },
    )
}

/// `messages`, an earlier conversation, keeping only the reasoning a turn
/// `config` runs sends back from it: what the turn's model produced on its
/// provider, in that provider's form, where the turn sends its model's
/// reasoning on every request (`reach`). The context is measured with what
/// the turn's requests will carry, and no other model's reasoning.
pub(crate) fn keep_reasoning_sent_back(
    messages: Vec<ChatMessage>,
    config: &swage_config::ResolvedConfig,
    reach: swage_core::ReasoningReplay,
) -> Vec<ChatMessage> {
    let sent = config.models.default_model().and_then(|model| {
        let provider = config.providers.entries.get(&model.provider_id)?;
        let format = reasoning_format(&model.served_over(&provider.protocol))?;
        (reach == swage_core::ReasoningReplay::EveryRequest).then_some((model, format))
    });
    messages
        .into_iter()
        .map(|message| {
            if message.reasoning().is_empty() {
                return message;
            }
            let kept = sent.map_or_else(Vec::new, |(model, format)| {
                message
                    .reasoning()
                    .iter()
                    .filter(|kept| {
                        kept.format == format
                            && kept.provider == model.provider_id
                            && kept.model == model.model_id
                    })
                    .cloned()
                    .collect()
            });
            message.with_reasoning(kept)
        })
        .collect()
}

/// The form a provider speaking `protocol` returns reasoning in, and takes
/// it back in; none for a protocol whose form Swage does not keep.
fn reasoning_format(
    protocol: &swage_config::Protocol,
) -> Option<swage_core::NativeReasoningFormat> {
    use swage_config::Protocol;
    use swage_core::NativeReasoningFormat;
    match protocol {
        Protocol::Anthropic => Some(NativeReasoningFormat::AnthropicMessages),
        Protocol::OpenAiResponses => Some(NativeReasoningFormat::OpenaiResponses),
        Protocol::OpenAi | Protocol::OpenRouter => Some(NativeReasoningFormat::ChatCompletions),
        Protocol::Google => Some(NativeReasoningFormat::GoogleGenerateContent),
        Protocol::Codex
        | Protocol::Antigravity
        | Protocol::ClaudeSubscription
        | Protocol::Plugin => None,
    }
}

/// What a turn's provider rounds returned of their reasoning, as history
/// sends it back: by tool round, and for the reply the turn ended on; and
/// the text each round that kept reasoning or called tools settled on.
#[derive(Default)]
struct TurnReasoning {
    rounds: BTreeMap<i32, Vec<NativeReasoning>>,
    reply: Vec<NativeReasoning>,
    round_text: BTreeMap<i32, String>,
}

async fn load_turn_reasoning(
    storage: &dyn swage_storage::store::Storage,
    turn_id: Uuid,
    calls: &[ToolCallRecord],
) -> Result<TurnReasoning, GatewayError> {
    let kept = storage.list_provider_round_reasoning(turn_id).await?;
    let mut reasoning = TurnReasoning::default();
    // Each round's text goes back in its round, as the turn's own requests
    // sent it, whether or not the round kept reasoning.
    for kept in storage.list_provider_round_text(turn_id).await? {
        if let Ok(round) = i32::try_from(kept.round) {
            reasoning.round_text.insert(round, kept.text);
        }
    }
    let tool_rounds: HashSet<i32> = calls.iter().map(|record| record.provider_round).collect();
    for kept in kept {
        let Ok(round) = i32::try_from(kept.round) else {
            continue;
        };
        reasoning
            .rounds
            .entry(round)
            .or_default()
            .push(kept.reasoning);
    }
    // The reply is the turn's last round when that round called no tools; a
    // turn that ended on a tool round has no reply reasoning.
    if let Some((&last, _)) = reasoning.rounds.last_key_value()
        && !tool_rounds.contains(&last)
    {
        reasoning.reply = reasoning.rounds.remove(&last).unwrap_or_default();
    }
    Ok(reasoning)
}

/// What a turn's tool rounds returned besides their calls, for rebuilding
/// them: each round's kept reasoning, the text each round settled on, and
/// the turn's reply, which holds that text too.
struct RoundReplies<'a> {
    reasoning: &'a BTreeMap<i32, Vec<NativeReasoning>>,
    text: &'a BTreeMap<i32, String>,
    reply: Option<&'a mut String>,
}

impl RoundReplies<'_> {
    /// The text each of `rounds` goes back with, each told whether it made
    /// calls. The agent's reply holds every round's text in order, a gap after
    /// one that made none, so where each round's text is known and the reply
    /// opens with them, each round takes its own back from the reply's front,
    /// beside the reasoning that came with it, and the reply keeps the rest.
    /// Otherwise every round goes back without text and the
    /// reply whole, as a reply rewritten after its rounds, or a round whose
    /// text was not kept, leaves no way to tell the rounds' text apart.
    fn round_text(&mut self, rounds: BTreeMap<i32, bool>, steered: bool) -> BTreeMap<i32, String> {
        let Some(known) = rounds
            .keys()
            .map(|round| Some((*round, self.text.get(round)?.clone())))
            .collect::<Option<BTreeMap<_, _>>>()
        else {
            return BTreeMap::new();
        };
        let Some(reply) = self.reply.as_deref_mut() else {
            return known;
        };
        let rest = known
            .iter()
            .try_fold(reply.as_str(), |rest, (round, text)| {
                let rest = rest.strip_prefix(text.as_str())?;
                Some(if rounds[round] {
                    rest
                } else {
                    rest.strip_prefix("\n\n").unwrap_or(rest)
                })
            });
        match rest {
            Some(rest) if steered || !rest.is_empty() => {
                *reply = rest.to_owned();
                known
            }
            _ => BTreeMap::new(),
        }
    }
}

fn compact_tool_replay_messages_with_retrieval(
    records: &[ToolCallRecord],
    retrieval: Option<swage_core::ReplayRetrieval>,
    secret_values: Option<&[String]>,
    frame: &swage_core::DeliveredMaterialFrame,
    steers: Vec<(steering::Place, ChatMessage)>,
    mut replies: RoundReplies<'_>,
) -> Result<Vec<ChatMessage>, swage_core::StorageError> {
    // A normal request takes its inputs before every call of the round.
    // A hosted program can make another request between complete calls.
    // Group by the outer call so its descendants never straddle an input.
    let mut records_by_round = BTreeMap::<_, Vec<_>>::new();

    for (index, record) in records.iter().enumerate().filter(|(_, record)| {
        (record.model_result.is_some() || (record.result.is_none() && record.status.is_none()))
            && !record.tool.trim().is_empty()
    }) {
        // A nested call goes back in the round of the call it was made
        // under, which a reused call id alone does not identify.
        if let Some(parent_call_id) = record.parent_call_id.as_deref()
            && swage_storage::model::enclosing_call(records, index).is_none()
        {
            return Err(swage_core::StorageError::Corruption {
                message: format!(
                    "tool call '{}' references missing parent call '{parent_call_id}'",
                    record.call_id
                ),
            });
        }
        let root = &records[swage_storage::model::outermost_call(records, index)];
        let preceding = steers
            .partition_point(|(place, _)| !place.follows(root.provider_round, Some(root.position)));
        records_by_round
            .entry((root.provider_round, preceding))
            .or_default()
            .push((swage_storage::model::call_order(records, index), record));
    }

    let mut rounds: BTreeMap<i32, bool> = records_by_round
        .keys()
        .map(|&(round, _)| (round, true))
        .collect();
    // A reply that the agent went on from, as it does once a helper it waited
    // for has answered, stands before what it was given next.
    for (&round, text) in replies.text {
        let given_next = steers.partition_point(|(place, _)| !place.follows(round, None));
        if !text.is_empty() && given_next < steers.len() && !rounds.contains_key(&round) {
            rounds.insert(round, false);
            records_by_round.insert((round, given_next), Vec::new());
        }
    }
    let mut round_text = replies.round_text(rounds, !steers.is_empty());
    let mut replay_messages = Vec::new();
    let mut inputs = steers.into_iter().map(|(_, message)| message);
    let mut sent = 0;
    let mut previous = None;
    for ((round, preceding), mut round_records) in records_by_round {
        replay_messages.extend(inputs.by_ref().take(preceding - sent));
        sent = preceding;
        if round_records.is_empty() {
            if let Some(text) = round_text.remove(&round) {
                replay_messages.push(ChatMessage::new(Role::Assistant, text));
            }
            continue;
        }
        // A nested call goes after the call that made it.
        round_records.sort_by(|(left, _), (right, _)| left.cmp(right));
        let mut tool_calls = Vec::new();
        let mut tool_results = Vec::new();
        let mut result_images = Vec::new();

        let round_id = round_records[0].1.id;
        for (_, record) in round_records {
            // The images the result named travel by reference; the turn
            // decides which are read again and sent (`carry_recent_result_images`).
            // A result that cannot be replayed safely carries none of its
            // images, and an image whose path now holds a registered secret
            // is left out rather than named.
            let replayed = replay_result(record, secret_values);
            let images = replayable_images(record, &replayed, secret_values);
            let model_result =
                with_image_paths(model_facing_replay(replayed, retrieval, frame), &images);
            tool_calls.push(ToolCall {
                call_id: record.call_id.clone(),
                name: record.tool.clone(),
                arguments: match secret_values {
                    Some(values) => replay_arguments(record, values),
                    None => serde_json::json!({}),
                },
            });
            tool_results.push(ToolResult {
                call_id: record.call_id.clone(),
                content: model_result,
                is_error: record.status.as_deref() != Some("success"),
            });
            // By the result's place: calls of a round can share an id.
            if !images.is_empty() {
                result_images.push((tool_results.len() - 1, images));
            }
        }

        if !tool_calls.is_empty() {
            let mut round_messages = build_tool_round_messages_with_reasoning(
                &tool_calls,
                &tool_results,
                &round_text.remove(&round).unwrap_or_default(),
                if previous == Some(round) {
                    &[]
                } else {
                    replies.reasoning.get(&round).map_or(&[], Vec::as_slice)
                },
            );
            if let Some(results) = round_messages.last_mut() {
                for (position, images) in result_images {
                    *results = results.clone().with_images_at_result(position, images);
                }
            }
            round_messages[0] = round_messages[0].clone().with_record_id(round_id);
            replay_messages.extend(round_messages);
            previous = Some(round);
        }
    }
    replay_messages.extend(inputs);
    Ok(replay_messages)
}

/// `text` naming where each of `images` is saved: a path the stored
/// preview left out is named on a line before it, as the account a replay
/// may open with, so the result still says where each image can be read
/// when the image itself is not sent.
fn with_image_paths(text: String, images: &[swage_core::ToolResultImage]) -> String {
    let missing: Vec<&str> = images
        .iter()
        .map(|image| image.path.as_str())
        .filter(|path| !names_path(&text, path))
        .collect();
    if missing.is_empty() {
        return text;
    }
    format!("Images this result saved: {}\n{text}", missing.join(", "))
}

/// Whether `text` names `path` as a whole JSON string, quoted plainly or,
/// inside a replay envelope's preview, with escaped quotes. A path that
/// appears only within a longer string, such as `shot.png.backup`,
/// `/cache/out/shot.png` or `shot.png (copy)`, is not named, so it is
/// named again rather than left out.
fn names_path(text: &str, path: &str) -> bool {
    text.match_indices(path).any(|(at, _)| {
        let before = &text[..at];
        let after = &text[at + path.len()..];
        if before.ends_with("\\\"") {
            after.starts_with("\\\"")
        } else {
            before.ends_with('"') && after.starts_with('"')
        }
    })
}

/// The images a stored call's replay may carry: none where the result is
/// withheld as [`REDACTED_SECRET`], and never one whose path now holds a
/// registered secret.
fn replayable_images(
    record: &ToolCallRecord,
    replayed: &str,
    secret_values: Option<&[String]>,
) -> Vec<swage_core::ToolResultImage> {
    if replayed == REDACTED_SECRET {
        return Vec::new();
    }
    record_result_images(record)
        .into_iter()
        .filter(|image| {
            let mut path = image.path.clone();
            !secret_values.is_some_and(|values| mask_record_text(&mut path, values))
        })
        .collect()
}

/// The images a stored call's result names, as its turn took them.
fn record_result_images(record: &ToolCallRecord) -> Vec<swage_core::ToolResultImage> {
    record
        .result
        .as_deref()
        .and_then(|result| serde_json::from_str::<serde_json::Value>(result).ok())
        .map(|result| swage_tool::result_images::recorded_result_images(&result))
        .unwrap_or_default()
}

/// A stored replay as the model reads it: an elided envelope gains the note
/// on how to read the rest, and a delivered result's envelope is framed whole
/// — never its shortened preview, which would lose the frame's close. An
/// approval account before the envelope stays outside the frame, as it is on
/// the immediate result.
fn model_facing_replay(
    stored: String,
    retrieval: Option<swage_core::ReplayRetrieval>,
    frame: &swage_core::DeliveredMaterialFrame,
) -> String {
    let (account, envelope) = match stored.rsplit_once('\n') {
        Some((account, envelope)) => (Some(account), envelope),
        None => (None, stored.as_str()),
    };
    let Ok(mut replay) = serde_json::from_str::<swage_core::CompactToolReplay>(envelope) else {
        return stored;
    };
    if let Some(retrieval) = retrieval {
        replay = replay.with_elision_note(retrieval);
    } else if !replay.delivered {
        return stored;
    }
    let envelope = replay.for_model(frame);
    match account {
        Some(account) => format!("{account}\n{envelope}"),
        None => envelope,
    }
}

fn replay_result(record: &ToolCallRecord, secret_values: Option<&[String]>) -> String {
    let Some(stored) = &record.model_result else {
        // A started row records the call but its outcome is unknown.
        return swage_core::compact_tool_result_for_model_with_reference(
            swage_storage::store::INTERRUPTED_TOOL_RESULT,
            true,
            swage_core::tool_result_reference(
                &record.turn_id.to_string(),
                &record.call_id,
                Some(record.id),
            ),
        );
    };
    let Some(secret_values) = secret_values else {
        return REDACTED_SECRET.into();
    };
    if let Some(mut result) = crate::tool::tool_result_read::recovered_model_result(record) {
        mask_record_text(&mut result, secret_values);
        return result;
    }
    if secret_values.is_empty() {
        return stored.clone();
    }

    // An approval account can precede the single-line replay envelope.
    let (account, envelope) = stored.rsplit_once('\n').unwrap_or(("", stored));
    let Ok(replay) = serde_json::from_str::<swage_core::CompactToolReplay>(envelope) else {
        let mut result = stored.clone();
        mask_record_text(&mut result, secret_values);
        return result;
    };
    let mut result = if replay.truncated {
        // The preview can end inside a secret. Check the complete
        // model-facing result before applying the preview limit again.
        let Some(full_result) = verified_full_result(record, &replay) else {
            tracing::warn!(
                turn_id = %record.turn_id,
                call_id = %record.call_id,
                "omitting replayed result because the full result could not be verified"
            );
            return REDACTED_SECRET.into();
        };
        full_result
    } else {
        replay.preview
    };
    let mut account = account.to_owned();
    let account_changed = mask_record_text(&mut account, secret_values);
    let result_changed = mask_record_text(&mut result, secret_values);
    if !account_changed && !result_changed {
        return stored.clone();
    }
    let envelope = if result_changed {
        let is_error = replay
            .is_error
            .unwrap_or(record.status.as_deref() != Some("success"));
        match (replay.delivered, replay.full_result_ref) {
            (true, reference) => {
                swage_core::compact_delivered_tool_result_for_model(&result, is_error, reference)
            }
            (false, Some(reference)) => swage_core::compact_tool_result_for_model_with_reference(
                &result, is_error, reference,
            ),
            (false, None) => swage_core::compact_tool_result_for_model(&result, is_error),
        }
    } else {
        envelope.to_owned()
    };
    if account.is_empty() {
        envelope
    } else {
        format!("{account}\n{envelope}")
    }
}

fn verified_full_result(
    record: &ToolCallRecord,
    replay: &swage_core::CompactToolReplay,
) -> Option<String> {
    let original = record.result.as_deref()?;
    let matches_replay = |text: &str| {
        text.len() == replay.bytes
            && text.starts_with(replay.preview.as_str())
            && swage_core::replay_digest(text) == replay.sha384
    };
    if matches_replay(original) {
        return Some(original.to_owned());
    }
    // The stored digest is of the model-facing result after pattern scanning.
    let scanned = crate::tool::redact_credential_patterns(original);
    matches_replay(&scanned).then_some(scanned)
}

/// A call's arguments as history replays them: decoded from the one form the
/// store keeps, masked against the values registered since they were
/// written, and with each long string value bounded. Masking comes first,
/// since a bound could leave the start of a value in place. Arguments that do
/// not decode replay as none, so the call's result still reaches the model.
fn replay_arguments(record: &ToolCallRecord, secret_values: &[String]) -> serde_json::Value {
    let Ok(mut arguments) = serde_json::from_str(&record.arguments) else {
        tracing::warn!(
            turn_id = %record.turn_id,
            call_id = %record.call_id,
            "replaying a call without its arguments because they could not be decoded"
        );
        return serde_json::json!({});
    };
    mask_json_strings(&mut arguments, secret_values);
    bounded_arguments(&arguments)
}

fn bounded_arguments(arguments: &serde_json::Value) -> serde_json::Value {
    serde_json::from_str(&swage_core::compact_tool_arguments_for_model(arguments))
        .expect("compacted tool arguments are valid JSON")
}

#[cfg(test)]
mod tests {
    use super::model_facing_replay;
    use swage_core::{CompactToolReplay, ReplayRetrieval};

    /// An approval's account of the call can precede the stored envelope;
    /// a shortened result says it is shortened all the same, and the account
    /// is kept ahead of it as it was.
    #[test]
    fn a_shortened_result_after_an_approval_account_carries_the_note() {
        let envelope = swage_core::compact_tool_result_for_model_with_reference(
            &"x".repeat(5_000),
            false,
            "tool_call:00000000-0000-0000-0000-000000000000:call-1:result",
        );
        let account = "The person approved this call.";
        let replayed = model_facing_replay(
            format!("{account}\n{envelope}"),
            Some(ReplayRetrieval::ByReference),
            &swage_core::DeliveredMaterialFrame::default(),
        );

        let (kept, noted) = replayed.rsplit_once('\n').expect("account and envelope");
        assert_eq!(kept, account);
        let noted: CompactToolReplay = serde_json::from_str(noted).unwrap();
        assert!(noted.truncated);
        assert!(
            noted
                .note
                .as_deref()
                .is_some_and(|note| note.contains("reference_read")),
            "the note names the tool that reads the rest"
        );
    }
}

#[cfg(test)]
mod rebuild_tests;
#[cfg(test)]
mod tool_replay_tests;
