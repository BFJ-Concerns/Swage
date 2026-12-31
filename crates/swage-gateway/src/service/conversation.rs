mod search;
pub(crate) mod steering;

pub(crate) use search::{matches_in_thread, result_from_match, text_from_match};

use std::{
    collections::{BTreeMap, HashMap},
    path::PathBuf,
    sync::Arc,
};
use swage_core::ScopeLocation;
use tokio::sync::broadcast;

use uuid::Uuid;

use serde_json::Value as JsonValue;
use swage_core::{GatewayError, Role, StorageError};
use swage_storage::{
    SessionActivity, SessionListing,
    model::{
        NewAuditEvent, NewSession, ProviderRoundText, SessionOrigin, ThreadBranch, ThreadSnapshot,
        ThreadState, TurnState,
    },
    store::{Storage, TopicStore},
};

pub use swage_protocol::client::conversation::{
    ConversationBranchListResponse, ConversationBranchResponse, ConversationDetail,
    ConversationResponse, ConversationSummary, ConversationThreadDetail,
    CreateConversationBranchRequest, CreateConversationRequest, MessagePart, MessageView,
    ToolCallView,
};
use swage_protocol::client::conversation::{InheritedModel, TurnState as WireTurnState};
use swage_protocol::client::permission::{PermissionChoice, PermissionPreset};

/// Facts of a thread that the wire leaves out and an agent's reading needs,
/// from the same snapshot as its messages.
#[derive(Clone, Default)]
pub(crate) struct MessageProvenance {
    /// Messages that were delivered to the conversation. The author alone
    /// does not say so, and a model must still be able to tell.
    delivered: std::collections::HashSet<Uuid>,
    /// The message that carries each recorded call.
    calls: HashMap<Uuid, Uuid>,
}

impl MessageProvenance {
    fn in_snapshot(messages: &[swage_storage::Message], accounts: &TurnAccounts) -> Self {
        Self {
            delivered: messages
                .iter()
                .filter(|m| m.delivered)
                .map(|m| m.id)
                .collect(),
            calls: accounts
                .tool_calls_by_message
                .iter()
                .flat_map(|(message, calls)| calls.iter().map(|call| (call.id, *message)))
                .collect(),
        }
    }

    pub fn is_delivered(&self, id: Uuid) -> bool {
        self.delivered.contains(&id)
    }

    /// The message that holds a record, which is a message or a call.
    pub fn holding(&self, record: Uuid) -> Uuid {
        self.calls.get(&record).copied().unwrap_or(record)
    }
}

/// Which result a search hit belongs to. A provider can reuse a call
/// id in different rounds on one message.
#[derive(Clone, Default)]
pub(crate) struct SearchHits(pub Vec<SearchHit>);

#[derive(Clone)]
pub(crate) struct SearchHit {
    pub number: Option<usize>,
    pub delivered: bool,
}

/// How much of the branch-point message a branch listing shows.
const BRANCH_PREVIEW_CHARS: usize = 80;

/// The built-in agent a session runs under when no definition is selected.
/// It needs no agent-definition row, so selector validation always admits it.
#[cfg(test)]
const DEFAULT_AGENT_ID: &str = super::BUILTIN_ASSISTANT_ID;

/// Conversation reads and live announcements use the same wire projection.
/// A transcript-only row keeps its recorded role and author. Replay eligibility
/// belongs to the model history rebuild and stays off the wire.
/// Attachments are parsed against the wire contract. The caller resolves the
/// turn state and tool calls.
pub(crate) fn message_view(
    message: swage_storage::model::Message,
    turn_state: Option<WireTurnState>,
    tool_calls: Vec<ToolCallView>,
) -> Result<MessageView, GatewayError> {
    let parts = parts_in_no_recorded_order(message.role, &message.content, tool_calls);
    message_view_of_parts(message, turn_state, parts)
}

fn message_view_of_parts(
    message: swage_storage::model::Message,
    turn_state: Option<WireTurnState>,
    parts: Vec<MessagePart>,
) -> Result<MessageView, GatewayError> {
    Ok(MessageView {
        context_turn_id: message.turn_id,
        steer_turn_id: None,
        workflow_run_id: message.workflow_run_id,
        id: message.id,
        position: message.position,
        client_id: message.client_id,
        thread_id: message.thread_id,
        turn_id: message.turn_id,
        role: message.role.to_string(),
        origin: message.origin,
        content: message.content,
        submitted_content: None,
        steering_sent_to: None,
        attachments: crate::turn::message_attachments(&message.attachments)?,
        timestamp: message.created_at,
        turn_state,
        parts,
        failure_message: None,
        provider_failure: None,
        refused_because: None,
        step_failure_notices: Vec::new(),
    })
}

/// The parts of a message whose record does not say where its text fell
/// among its calls: a reply's calls and then its whole text, and any other
/// message's text and then the calls it carries, as that message was written
/// before them.
fn parts_in_no_recorded_order(
    role: Role,
    content: &str,
    tool_calls: Vec<ToolCallView>,
) -> Vec<MessagePart> {
    let text = (!content.is_empty()).then(|| MessagePart::Text {
        text: content.to_owned(),
    });
    let calls = tool_calls.into_iter().map(|call| MessagePart::ToolCall {
        call: Box::new(call),
    });
    if role == Role::Assistant {
        calls.chain(text).collect()
    } else {
        text.into_iter().chain(calls).collect()
    }
}

/// A tool call as it is placed on a message, with the provider round it
/// belongs to: its own, or for a call another call made, the round of the
/// outermost call it was made under.
#[derive(Clone)]
struct PlacedCall {
    id: Uuid,
    round: i32,
    view: ToolCallView,
}

/// Walk the recorded passages and calls together, splitting the reply at
/// each reasoning passage and tool boundary. Only the final reply supplies
/// answer text. A rewrite or an unknown boundary makes the text's place
/// uncertain ([`parts_with_the_text_last`]).
fn parts_in_recorded_order(
    content: &str,
    calls: &[PlacedCall],
    round_text: &BTreeMap<i32, ProviderRoundText>,
) -> Option<Vec<MessagePart>> {
    let mut parts = Vec::new();
    let mut read = 0;
    let mut written = 0;
    let mut calls = calls.iter().peekable();
    let mut passage = |parts: &mut Vec<MessagePart>, end: usize| -> Option<()> {
        let text = content.get(written..end)?;
        if !text.is_empty() {
            parts.push(MessagePart::Text {
                text: text.to_owned(),
            });
        }
        written = end;
        Some(())
    };
    for (&round, kept) in round_text {
        let emitted = kept.emitted_text.as_deref()?;
        if !content[read..].starts_with(emitted) {
            return None;
        }
        for reasoning in kept.reasoning.iter().flatten() {
            if reasoning.after_bytes > emitted.len() {
                return None;
            }
            passage(&mut parts, read + reasoning.after_bytes)?;
            parts.push(MessagePart::Reasoning {
                text: reasoning.text.clone(),
            });
        }
        read += emitted.len();
        while let Some(call) = calls.next_if(|call| call.round == round) {
            passage(&mut parts, read)?;
            parts.push(MessagePart::ToolCall {
                call: Box::new(call.view.clone()),
            });
        }
    }
    if calls.next().is_some() {
        return None;
    }
    passage(&mut parts, content.len())?;
    Some(parts)
}

/// What a turn thought and the calls it made, in the order of its rounds, and
/// then `content`: for a reply whose text cannot be placed among them, as
/// one that a hook rewrote or that answered an output schema at a later
/// attempt.
fn parts_with_the_text_last(
    content: &str,
    calls: &[PlacedCall],
    round_text: &BTreeMap<i32, ProviderRoundText>,
) -> Vec<MessagePart> {
    let mut parts: Vec<(i32, MessagePart)> = round_text
        .iter()
        .flat_map(|(&round, kept)| {
            kept.reasoning.iter().flatten().map(move |passage| {
                (
                    round,
                    MessagePart::Reasoning {
                        text: passage.text.clone(),
                    },
                )
            })
        })
        .chain(calls.iter().map(|call| {
            (
                call.round,
                MessagePart::ToolCall {
                    call: Box::new(call.view.clone()),
                },
            )
        }))
        .collect();
    parts.sort_by_key(|(round, _)| *round);
    let text = (!content.is_empty()).then(|| MessagePart::Text {
        text: content.to_owned(),
    });
    parts
        .into_iter()
        .map(|(_, part)| part)
        .chain(text)
        .collect()
}

/// A native replay record can supply readable reasoning for a round whose
/// delivery record has no separate passages. Its position within the round
/// is unknown, so show it before the round's answer.
async fn recorded_rounds(
    storage: &dyn Storage,
    turn_id: Uuid,
) -> Result<BTreeMap<i32, ProviderRoundText>, GatewayError> {
    let mut rounds: BTreeMap<_, _> = storage
        .list_provider_round_text(turn_id)
        .await?
        .into_iter()
        .filter_map(|kept| Some((i32::try_from(kept.round).ok()?, kept)))
        .collect();
    let missing: std::collections::HashSet<_> = rounds
        .iter()
        .filter_map(|(&round, kept)| kept.reasoning.is_none().then_some(round))
        .collect();
    if !missing.is_empty() {
        for record in storage.list_provider_round_reasoning(turn_id).await? {
            let Ok(round) = i32::try_from(record.round) else {
                continue;
            };
            let Some(kept) = rounds.get_mut(&round).filter(|_| missing.contains(&round)) else {
                continue;
            };
            let text = swage_provider::recorded_reasoning(&record.reasoning);
            if !text.is_empty() {
                kept.reasoning.get_or_insert_default().push(
                    swage_storage::model::ReasoningPassage {
                        after_bytes: 0,
                        text,
                    },
                );
            }
        }
    }
    Ok(rounds)
}

/// Project a recorded row with the same turn account the conversation loads.
/// Live announcements include its failure explanation and any owned tool calls.
pub(crate) async fn recorded_message_view(
    storage: &dyn Storage,
    message: swage_storage::model::Message,
) -> Result<MessageView, GatewayError> {
    let Some(turn_id) = message.turn_id else {
        return message_view(message, None, Vec::new());
    };
    let turns = storage.get_turn(turn_id).await?;
    let mut messages = storage.list_messages_by_thread(message.thread_id).await?;
    messages.retain(|row| row.turn_id == Some(turn_id));
    TurnAccounts::load(storage, turns, &mut messages)
        .await?
        .view(message)
}

/// Project the rows of a settled turn together so its live ending and a
/// conversation read place the explanation and tool calls on the same rows.
pub(crate) async fn recorded_turn_message_views(
    storage: &dyn Storage,
    turn: swage_storage::Turn,
    mut messages: Vec<swage_storage::Message>,
) -> Result<Vec<MessageView>, GatewayError> {
    let accounts = TurnAccounts::load(storage, std::iter::once(turn), &mut messages).await?;
    messages
        .into_iter()
        .map(|message| accounts.view(message))
        .collect()
}

/// Work the agent did before taking another input goes under the preceding
/// request, as it does when a turn ends without a reply.
fn before_steer(
    boundaries: &[(steering::Place, Uuid)],
    round: i32,
    call: Option<i32>,
) -> Option<Uuid> {
    boundaries
        .iter()
        .find(|(place, _)| place.follows(round, call))
        .map(|(_, owner)| *owner)
}

/// Place each remaining call on the first reply written after it started. The final
/// reply also carries any calls after it, and a replyless turn puts its
/// calls on its last message. Keep descendants beside the enclosing call.
///
/// Replies record no provider round, so the order in which a call and a
/// reply were written is the one recorded order between them. A call id can
/// recur within a turn; each record is placed on its own, and a nested call
/// goes with the call it was made under
/// ([`swage_storage::model::enclosing_call`]).
fn place_tool_calls(
    records: Vec<swage_storage::model::ToolCallRecord>,
    replies: &[&swage_storage::Message],
    last_message: Uuid,
    boundaries: &[(steering::Place, Uuid)],
    tool_calls_by_message: &mut HashMap<Uuid, Vec<PlacedCall>>,
) {
    let placed: Vec<Uuid> = records
        .iter()
        .map(|call| {
            if let Some(owner) = before_steer(boundaries, call.provider_round, Some(call.position))
            {
                return owner;
            }
            replies
                .iter()
                .find(|reply| reply.created_at >= call.created_at)
                .or_else(|| replies.last())
                .map_or(last_message, |reply| reply.id)
        })
        .collect();
    let roots: Vec<usize> = (0..records.len())
        .map(|index| swage_storage::model::outermost_call(&records, index))
        .collect();
    // Each call is followed by the calls nested under it, so a reader that
    // hangs a sub-call on the nearest earlier call of its parent's id finds
    // the call that made it, whatever ids repeat and whatever round the
    // nested call was recorded under.
    let rounds: Vec<i32> = records.iter().map(|call| call.provider_round).collect();
    let mut records: Vec<Option<_>> = records.into_iter().map(Some).collect();
    for root in (0..records.len()).filter(|index| roots[*index] == *index) {
        let owner = placed[root];
        let enclosed = std::iter::once(root)
            .chain((0..records.len()).filter(|index| *index != root && roots[*index] == root));
        for index in enclosed.collect::<Vec<_>>() {
            if let Some(call) = records[index].take() {
                tool_calls_by_message
                    .entry(owner)
                    .or_default()
                    .push(PlacedCall {
                        id: call.id,
                        round: rounds[root],
                        view: tool_call_record_to_view(call),
                    });
            }
        }
    }
    // A persisted cycle has no root to follow; its calls keep their place.
    for (index, call) in records.into_iter().enumerate() {
        if let Some(call) = call {
            tool_calls_by_message
                .entry(placed[roots[index]])
                .or_default()
                .push(PlacedCall {
                    id: call.id,
                    round: rounds[index],
                    view: tool_call_record_to_view(call),
                });
        }
    }
}

struct TurnFailure {
    message: String,
    provider: Option<swage_protocol::client::conversation::ProviderFailure>,
}

/// The state and notices for each turn, the text each of its tool rounds
/// settled on, and the tool calls and submitted content each message carries.
#[derive(Default)]
struct TurnAccounts {
    inherited_context: HashMap<Uuid, Option<Uuid>>,
    steering_targets: HashMap<Uuid, Uuid>,
    state: HashMap<Uuid, TurnState>,
    tool_calls_by_message: HashMap<Uuid, Vec<PlacedCall>>,
    loaded_skills: HashMap<Uuid, Vec<String>>,
    rounds_by_message: HashMap<Uuid, BTreeMap<i32, ProviderRoundText>>,
    failures: HashMap<Uuid, TurnFailure>,
    step_failure_notices: HashMap<Uuid, Vec<String>>,
    last_reply: HashMap<Uuid, Uuid>,
    submitted_content: HashMap<Uuid, String>,
    steering_sent_to: HashMap<Uuid, String>,
    /// Each turn's last message: it carries the failure explanation and,
    /// for a turn that ended without a reply, the tool calls an assistant
    /// message would otherwise carry — so the account is not lost with the
    /// reply that never came.
    last_message: HashMap<Uuid, Uuid>,
}

impl TurnAccounts {
    async fn load(
        storage: &dyn swage_storage::Storage,
        turns: impl IntoIterator<Item = swage_storage::model::Turn>,
        messages: &mut [swage_storage::model::Message],
    ) -> Result<Self, GatewayError> {
        let places = steering::places(storage, messages).await?;
        // A steered message keeps its submission time. The store gives it
        // its position by receipt order, even when confirmed after the reply.
        if !places.is_empty() {
            messages.sort_by_key(|message| message.position);
        }
        let mut boundaries = HashMap::<Uuid, Vec<_>>::new();
        let mut previous_input = HashMap::new();
        let requests: Vec<_> = messages
            .iter()
            .filter(|row| {
                row.role == Role::User && row.origin == swage_storage::MessageOrigin::User
            })
            .map(|row| row.id)
            .collect();
        let mut accounts = Self {
            steering_targets: storage.queued_steering_targets(&requests).await?,
            ..Self::default()
        };
        let mut submitted_inputs = HashMap::new();
        let mut replies = HashMap::<Uuid, Vec<_>>::new();
        for message in messages.iter() {
            if let Some(turn_id) = message.turn_id {
                if message.role == Role::User && !message.delivered {
                    if places.contains_key(&message.id) {
                        accounts.steering_targets.insert(message.id, turn_id);
                    }
                    let previous = previous_input.insert(turn_id, message.id);
                    if let Some((place, sent_to)) = places.get(&message.id) {
                        if let Some(owner) = previous {
                            boundaries.entry(turn_id).or_default().push((*place, owner));
                        }
                        if let Some(program) = sent_to {
                            accounts
                                .steering_sent_to
                                .insert(message.id, program.clone());
                        }
                    }
                }
                accounts.last_message.insert(turn_id, message.id);
                if message.role == Role::Assistant {
                    accounts.last_reply.insert(turn_id, message.id);
                    replies.entry(turn_id).or_default().push(message);
                }
            }
        }
        let turns: Vec<_> = turns.into_iter().collect();
        let ids: Vec<_> = turns.iter().map(|turn| turn.id).collect();
        let mut loaded = storage.loaded_skills(&ids).await?;
        let sources: Vec<_> = turns
            .iter()
            .filter_map(|turn| turn.branch_source_turn_id)
            .collect();
        if !sources.is_empty() {
            let recorded = storage.turns_with_snapshots(&sources).await?;
            for turn in &turns {
                if let Some(source) = turn.branch_source_turn_id {
                    accounts
                        .inherited_context
                        .insert(turn.id, recorded.contains(&source).then_some(source));
                }
            }
        }
        for turn in turns {
            tokio::task::consume_budget().await;
            let turn_id = turn.id;
            if let Some(&last_message) = accounts.last_message.get(&turn_id) {
                let boundaries = boundaries.get(&turn_id).map_or(&[][..], Vec::as_slice);
                if let Some(names) = loaded.remove(&turn_id)
                    && !names.is_empty()
                {
                    let owner = boundaries
                        .first()
                        .map(|(_, owner)| *owner)
                        .or_else(|| {
                            replies
                                .get(&turn_id)
                                .and_then(|rows| rows.first())
                                .map(|reply| reply.id)
                        })
                        .unwrap_or(last_message);
                    accounts.loaded_skills.insert(owner, names);
                }
                let records = storage.list_tool_calls_by_turn(turn_id).await?;
                let mut rounds = recorded_rounds(storage, turn_id).await?;
                if !rounds.is_empty() {
                    // Keep the whole text on its authored reply. The earlier
                    // passages still count towards offsets within that text.
                    for (&round, kept) in &mut rounds {
                        if let Some(owner) = before_steer(boundaries, round, None)
                            && let Some(reasoning) = kept.reasoning.take()
                            && !reasoning.is_empty()
                        {
                            accounts.rounds_by_message.entry(owner).or_default().insert(
                                round,
                                ProviderRoundText {
                                    round: kept.round,
                                    text: String::new(),
                                    emitted_text: Some(String::new()),
                                    reasoning: Some(reasoning),
                                },
                            );
                        }
                    }
                    let owner = accounts
                        .last_reply
                        .get(&turn_id)
                        .copied()
                        .unwrap_or(last_message);
                    accounts.rounds_by_message.insert(owner, rounds);
                }
                place_tool_calls(
                    records,
                    replies.get(&turn_id).map_or(&[], Vec::as_slice),
                    last_message,
                    boundaries,
                    &mut accounts.tool_calls_by_message,
                );
            }
            if let Some(message) = turn.failure_message {
                accounts.failures.insert(
                    turn_id,
                    TurnFailure {
                        message,
                        provider: turn.provider_failure,
                    },
                );
            }
            if !turn.step_failure_notices.is_empty() {
                accounts
                    .step_failure_notices
                    .insert(turn_id, turn.step_failure_notices);
            }
            if let Some(audit) = turn.inbound_audit {
                submitted_inputs.insert(turn_id, audit.submitted_inputs.into_iter());
            }
            accounts.state.insert(turn_id, turn.state);
        }
        for message in messages {
            let Some(turn_id) = message.turn_id else {
                continue;
            };
            if message.role == Role::User
                && message.origin == swage_storage::MessageOrigin::User
                && !places.contains_key(&message.id)
                && let Some(text) = submitted_inputs
                    .get_mut(&turn_id)
                    .and_then(|inputs| inputs.next())
                    .flatten()
            {
                accounts.submitted_content.insert(message.id, text);
            }
        }
        Ok(accounts)
    }

    fn view(&self, message: swage_storage::model::Message) -> Result<MessageView, GatewayError> {
        let turn_id = message.turn_id;
        let turn_state = turn_id
            .and_then(|turn_id| self.state.get(&turn_id))
            .and_then(turn_state_to_wire);
        let is_last =
            turn_id.is_some_and(|turn_id| self.last_message.get(&turn_id) == Some(&message.id));
        let calls = self
            .tool_calls_by_message
            .get(&message.id)
            .map_or(&[][..], Vec::as_slice);
        let rounds = self.rounds_by_message.get(&message.id);
        // On a request, show the work that followed it after the person's
        // text. A reply carries its own text among the calls.
        let answers = message.role == Role::Assistant;
        let reply = if answers {
            message.content.as_str()
        } else {
            ""
        };
        let turn_output = match rounds {
            Some(rounds) => parts_in_recorded_order(reply, calls, rounds)
                .unwrap_or_else(|| parts_with_the_text_last(reply, calls, rounds)),
            None => parts_in_no_recorded_order(
                Role::Assistant,
                reply,
                calls.iter().map(|call| call.view.clone()).collect(),
            ),
        };
        let prompt = (!answers && !message.content.is_empty()).then(|| MessagePart::Text {
            text: message.content.clone(),
        });
        let mut parts: Vec<_> = prompt.into_iter().chain(turn_output).collect();
        if let Some(names) = self.loaded_skills.get(&message.id) {
            let index = usize::from(message.role != Role::Assistant && !message.content.is_empty());
            parts.insert(
                index,
                MessagePart::SkillsLoaded {
                    names: names.clone(),
                },
            );
        }
        let mut view = message_view_of_parts(message, turn_state, parts)?;
        if let Some(context) = turn_id.and_then(|id| self.inherited_context.get(&id)) {
            view.context_turn_id = *context;
        }
        view.steering_sent_to = self.steering_sent_to.get(&view.id).cloned();
        if let Some(failure) = turn_id
            .filter(|_| is_last)
            .and_then(|id| self.failures.get(&id))
        {
            view.failure_message = Some(failure.message.clone());
            view.provider_failure.clone_from(&failure.provider);
            view.refused_because =
                crate::turn::inbound_refusal_reason(&failure.message).map(str::to_owned);
        }
        if let Some(turn_id) = turn_id
            && self
                .last_reply
                .get(&turn_id)
                .or_else(|| self.last_message.get(&turn_id))
                == Some(&view.id)
            && let Some(notices) = self.step_failure_notices.get(&turn_id)
        {
            view.step_failure_notices.clone_from(notices);
        }
        view.steer_turn_id = self.steering_targets.get(&view.id).copied();
        view.submitted_content = self.submitted_content.get(&view.id).cloned();
        Ok(view)
    }
}

pub(crate) fn turn_state_to_wire(state: &TurnState) -> Option<WireTurnState> {
    Some(match state {
        TurnState::Pending => WireTurnState::Pending,
        TurnState::Processing => WireTurnState::Processing,
        TurnState::Completed => WireTurnState::Completed,
        TurnState::Refused => WireTurnState::Refused,
        TurnState::Incomplete => WireTurnState::Incomplete,
        TurnState::Failed => WireTurnState::Failed,
        TurnState::Interrupted => WireTurnState::Interrupted,
        TurnState::Cancelled => WireTurnState::Cancelled,
        TurnState::AwaitingApproval => WireTurnState::AwaitingApproval,
        TurnState::Delegating => WireTurnState::Delegating,
        TurnState::BranchPrefix => return None,
    })
}
/// Mediates between HTTP handlers and storage.
///
/// Translates domain errors into `GatewayError` variants and maps storage
/// rows to API-facing response types.
#[derive(Clone)]
pub struct ConversationService {
    pub(crate) storage: Arc<dyn Storage>,
    pub(crate) topic_store: Arc<dyn TopicStore>,
    config: Option<(swage_config::ResolvedConfig, PathBuf)>,
    broadcast: broadcast::Sender<swage_protocol::client::websocket::ServerEvent>,
    /// Which turn holds each conversation, where this service runs in the
    /// gateway beside its turns.
    turns: Option<Arc<crate::turn::ownership::TurnOwnership>>,
    /// The work the conversations this service creates are opened in:
    /// nothing where the person opens them.
    opened_in: crate::work_behind::Behind,
    /// How freely the conversations this service creates may start at most:
    /// as the work that opens them runs.
    held_to: Option<PermissionChoice>,
    /// The agent making or setting aside a branch through this service,
    /// where it is not the person.
    made_by: Option<swage_storage::ActingAgent>,
}

impl ConversationService {
    pub fn new(storage: Arc<dyn Storage>, topic_store: Arc<dyn TopicStore>) -> Self {
        let (broadcast, _) = broadcast::channel(16);
        Self {
            storage,
            topic_store,
            config: None,
            broadcast,
            turns: None,
            opened_in: crate::work_behind::Behind::NOTHING,
            held_to: None,
            made_by: None,
        }
    }

    /// Keep the work of the agent opening it with each conversation created
    /// ([`crate::work_behind`]).
    pub(crate) fn opened_in(mut self, work: crate::work_behind::Behind) -> Self {
        self.opened_in = work;
        self
    }

    /// Start each conversation created no freer than `limit`, that of the
    /// work that opens it ([`crate::permission_preset::limit_of`]).
    pub(crate) fn held_to(mut self, limit: Option<PermissionChoice>) -> Self {
        self.held_to = limit;
        self
    }

    /// Name the agent this service acts for in the record of each branch it
    /// makes or sets aside.
    pub(crate) fn made_by(mut self, agent: Option<swage_storage::ActingAgent>) -> Self {
        self.made_by = agent;
        self
    }

    pub(crate) fn with_turn_ownership(
        mut self,
        turns: Arc<crate::turn::ownership::TurnOwnership>,
    ) -> Self {
        self.turns = Some(turns);
        self
    }

    pub fn with_broadcast(
        mut self,
        broadcast: broadcast::Sender<swage_protocol::client::websocket::ServerEvent>,
    ) -> Self {
        self.broadcast = broadcast;
        self
    }

    pub fn with_config(
        mut self,
        config: swage_config::ResolvedConfig,
        config_root: PathBuf,
    ) -> Self {
        self.config = Some((config, config_root));
        self
    }

    async fn resolved_config(
        &self,
        topic_id: Uuid,
        scope: &ScopeLocation,
        agent_id: &str,
    ) -> Result<Option<swage_config::ResolvedConfig>, GatewayError> {
        let Some((active_config, config_root)) = &self.config else {
            return Ok(None);
        };
        let config = crate::turn::load_session_config_from_root(
            config_root,
            active_config.clone(),
            scope,
            agent_id,
        )?;
        let config = match crate::service::resolve_effective_agent_definition(
            self.storage.as_ref(),
            agent_id,
            topic_id,
        )
        .await?
        {
            Some(definition) => {
                // Read for its model and preset, not for what its tools come to.
                crate::turn::apply_agent_definition(
                    config,
                    &definition.definition,
                    active_config,
                    &Default::default(),
                )
            }
            None => config,
        };
        Ok(Some(config))
    }

    /// How `session` runs, keeping its scope's default where it has none yet.
    async fn session_permission_choice(
        &self,
        session: &swage_storage::model::Session,
    ) -> Result<PermissionChoice, GatewayError> {
        if let Some(choice) = session.permission_choice() {
            return Ok(choice);
        }
        let topic =
            self.topic_store
                .get(session.topic_id)
                .await?
                .ok_or(GatewayError::TopicNotFound {
                    id: session.topic_id,
                })?;
        let default = self
            .resolved_config(session.topic_id, &topic.location(), &session.agent_id)
            .await?
            .map(|config| config.permission_choice())
            .unwrap_or_default();
        crate::permission_preset::settle(self.storage.as_ref(), session, default).await
    }

    fn resolve_model_choice(
        config: Option<&swage_config::ResolvedConfig>,
        choice: Option<String>,
    ) -> Result<Option<String>, GatewayError> {
        match (config, choice) {
            (Some(config), Some(choice)) => {
                crate::turn::resolve_requested_turn_model(config, &choice).map(Some)
            }
            (_, choice) => Ok(choice),
        }
    }

    /// What a new conversation keeps in its metadata: the effort chosen for
    /// it, and the work an agent opened it in.
    fn created_metadata(
        &self,
        effort: Option<swage_protocol::client::settings::Effort>,
    ) -> Option<JsonValue> {
        let mut metadata = serde_json::Map::new();
        if let Some(effort) = effort {
            metadata.insert(
                crate::conversation_effort::EFFORT_METADATA_KEY.into(),
                serde_json::json!(effort),
            );
        }
        if self.opened_in != crate::work_behind::Behind::NOTHING {
            metadata.insert(
                crate::work_behind::METADATA_KEY.into(),
                serde_json::json!(self.opened_in),
            );
        }
        (!metadata.is_empty()).then_some(JsonValue::Object(metadata))
    }

    /// Create a new conversation without a topic, in the general scope.
    ///
    /// Also creates a default thread for the session so that process_turn has
    /// a thread_id to attach turns and messages to.
    pub async fn create_conversation(&self) -> Result<ConversationResponse, GatewayError> {
        self.create_conversation_from_request(CreateConversationRequest::default())
            .await
    }

    pub async fn create_conversation_with_model(
        &self,
        selected_model_id: Option<String>,
    ) -> Result<ConversationResponse, GatewayError> {
        self.create_conversation_from_request(CreateConversationRequest {
            selected_model_id,
            ..Default::default()
        })
        .await
    }

    /// What a new conversation starts under: what was `chosen` for it, a
    /// preset and whether changes wait, over its scope's `default`. A preset
    /// a switch would ask the person to confirm, and that they have not,
    /// leaves it under the default.
    fn starts_under(
        default: PermissionChoice,
        chosen: (Option<PermissionPreset>, Option<bool>),
        confirmed: bool,
    ) -> PermissionChoice {
        let mut starts = match chosen.0 {
            Some(preset) if confirmed || !default.preset.needs_switch_confirmation(preset) => {
                preset.into()
            }
            _ => default,
        };
        if let Some(ask_before_changes) = chosen.1 {
            starts.ask_before_changes = ask_before_changes;
        }
        starts
    }

    pub async fn create_conversation_from_request(
        &self,
        request: CreateConversationRequest,
    ) -> Result<ConversationResponse, GatewayError> {
        let topic = self.topic_store.general_scope().await?;
        let agent_id = self.validated_agent_id(topic.id, request.agent_id).await?;
        let selected_model_id = normalise_selected_model_id(request.selected_model_id);
        let config = self
            .resolved_config(topic.id, &topic.location(), &agent_id)
            .await?;
        let selected_model_id = Self::resolve_model_choice(config.as_ref(), selected_model_id)?;
        // Only an effort the person chose is kept with the conversation; a
        // model's default effort is read from whichever model serves each
        // turn, so replacing the model never keeps the old one's default.
        let effort = request.effort;
        let active_workspace_attachment_id = self.default_workspace_for_topic(topic.id).await?;
        let session = self
            .storage
            .create_conversation_session(
                NewSession {
                    topic_id: topic.id,
                    agent_id,
                    origin: swage_storage::SessionOrigin::Direct,
                    metadata: self.created_metadata(effort),
                    active_workspace_attachment_id,
                },
                selected_model_id,
            )
            .await?;
        let default = config
            .map(|config| config.permission_choice())
            .unwrap_or_default();
        let starts_under = Self::starts_under(
            default,
            (request.permission_preset, request.ask_before_changes),
            request.permission_preset_confirmed,
        );
        let permission = self
            .finish_created_conversation(&session, starts_under, true)
            .await?;
        super::announce_session_updated(&self.broadcast, session.id);

        Ok(ConversationResponse {
            id: session.id,
            topic_id: topic.client_topic_id(),
            agent_id: session.agent_id.clone(),
            agent_display_name: crate::workflow::session_agent_display_name(
                self.storage.as_ref(),
                &session.agent_id,
                session.topic_id,
            )
            .await?,
            effort: crate::conversation_effort::chosen_effort(&session),
            selected_model_id: session.selected_model_id,
            permission_preset: permission.preset,
            ask_before_changes: permission.ask_before_changes,
            created_at: session.created_at,
            last_activity: session.updated_at,
        })
    }

    /// Resolve a client-supplied agent selector to the agent id a new session
    /// runs under.
    ///
    /// An absent selector means the default agent. A named selector must be
    /// the default agent or an agent definition visible to the topic
    /// (topic-scoped shadowing global) — anything else is a validation error,
    /// never a session that silently runs under configuration the client did
    /// not choose. Trust-carrying paths that name their agent directly
    /// (schedule runs) use `create_session_in_topic_for_agent` and are not
    /// validated here.
    async fn validated_agent_id(
        &self,
        topic_id: Uuid,
        requested: Option<String>,
    ) -> Result<String, GatewayError> {
        let topic = self
            .topic_store
            .get(topic_id)
            .await?
            .ok_or(GatewayError::TopicNotFound { id: topic_id })?;
        let default = if let Some((config, root)) = &self.config {
            super::default_agent::configured(root, config, &topic, self.storage.as_ref())
                .await?
                .effective
        } else {
            super::BUILTIN_ASSISTANT_ID.into()
        };
        let agent_id = match requested {
            None => default,
            Some(agent) => {
                super::agent_selector(
                    self.storage.as_ref(),
                    topic_id,
                    agent.trim(),
                    Some(&default),
                )
                .await?
            }
        };
        if agent_id.is_empty() {
            return Err(GatewayError::ValidationError(
                "agent_id must not be empty".to_string(),
            ));
        }
        crate::service::admit_named_agent(self.storage.as_ref(), &agent_id, topic_id).await?;
        Ok(agent_id)
    }

    /// List the conversations of the general scope, newest visible activity first.
    pub async fn list_conversations(&self) -> Result<Vec<ConversationSummary>, GatewayError> {
        let topic = self.topic_store.general_scope().await?;
        self.list_conversation_summaries(topic.id).await
    }

    /// A helper can keep a model its own agent does not offer. Return only
    /// what the composer needs, leaving the provider and its settings here.
    async fn inherited_model(&self, session: &swage_storage::Session) -> Option<InheritedModel> {
        use crate::turn::{
            ModelStanding, inherited_selection, own_provider_scope, selected_model_at,
        };

        let selection = inherited_selection(session)?;
        let (active, root) = self.config.as_ref()?;
        let scope = selection
            .provider_scope
            .clone()
            .unwrap_or_else(|| own_provider_scope(session));
        let key = &selection.model_key;
        let mut model = InheritedModel {
            key: key.clone(),
            name: key.clone(),
            effort_choices: Default::default(),
            unavailable_reason: None,
        };
        match selected_model_at(
            self.topic_store.as_ref(),
            root,
            active.clone(),
            &scope,
            selection,
        )
        .await
        {
            Ok(ModelStanding::Offered {
                entry, provider, ..
            }) => {
                model.name = entry.shown_name().unwrap_or(key).to_owned();
                if let Some(provider) = provider {
                    model.effort_choices = entry.effort_choices(&provider.protocol);
                }
            }
            Ok(other) => model.unavailable_reason = other.unavailable_reason().map(str::to_owned),
            // A broken source configuration must not hide the transcript or
            // prevent a person choosing a model from the helper's catalogue.
            Err(error) => {
                tracing::warn!(%error, session_id = %session.id, "could not read the helper's model");
                model.unavailable_reason =
                    Some("unavailable because its settings could not be read".into());
            }
        }
        Some(model)
    }

    /// Get a conversation with its full message history.
    pub async fn get_conversation(&self, id: Uuid) -> Result<ConversationDetail, GatewayError> {
        Ok(self.conversation_with_provenance(id).await?.0)
    }

    pub(crate) async fn conversation_with_provenance(
        &self,
        id: Uuid,
    ) -> Result<(ConversationDetail, MessageProvenance), GatewayError> {
        let session = self
            .storage
            .get_session(id)
            .await?
            .ok_or(GatewayError::ConversationNotFound { id })?;

        // The detail is the root thread's view: a branch carries copies of
        // these messages up to its branch point and diverges after it, so
        // its messages are read from the thread route, never merged here.
        let root_thread =
            crate::thread_selection::resolve_thread_for_session(self.storage.as_ref(), id, None)
                .await?;

        let ThreadSnapshot {
            messages: mut all_messages,
            turns,
            queued: waiting,
        } = self
            .storage
            .thread_snapshot(session.id, root_thread.id)
            .await?;

        all_messages.sort_by(|a, b| {
            a.created_at
                .cmp(&b.created_at)
                .then(a.position.cmp(&b.position))
        });

        let accounts = TurnAccounts::load(self.storage.as_ref(), turns, &mut all_messages).await?;
        let provenance = MessageProvenance::in_snapshot(&all_messages, &accounts);
        let message_views = all_messages
            .into_iter()
            .map(|message| accounts.view(message))
            .collect::<Result<Vec<_>, _>>()?;

        let topic =
            self.topic_store
                .get(session.topic_id)
                .await?
                .ok_or(GatewayError::TopicNotFound {
                    id: session.topic_id,
                })?;
        let queued = waiting
            .iter()
            .map(crate::turn_queue::queued_message_view)
            .collect::<Result<Vec<_>, _>>()?;
        let permission = self.session_permission_choice(&session).await?;
        let effort = crate::conversation_effort::chosen_effort(&session);
        let detail = ConversationDetail {
            compactions: Vec::new(),
            queued,
            id: session.id,
            topic_id: topic.client_topic_id(),
            agent_id: session.agent_id.clone(),
            agent_display_name: crate::workflow::session_agent_display_name(
                self.storage.as_ref(),
                &session.agent_id,
                session.topic_id,
            )
            .await?,
            inherited_model: self.inherited_model(&session).await,
            selected_model_id: session.selected_model_id,
            unmatched_model_choice: session.unmatched_model_choice,
            permission_preset: permission.preset,
            ask_before_changes: permission.ask_before_changes,
            effort,
            created_at: session.created_at,
            last_activity: session.updated_at,
            most_recent_thread_id: crate::thread_selection::most_recent_thread(
                self.storage.as_ref(),
                &root_thread,
            )
            .await?,
            root_thread_id: root_thread.id,
            messages: message_views,
            // What the gateway's sockets know, which its route adds.
            arriving: Vec::new(),
            view: None,
        };
        Ok((detail, provenance))
    }

    /// List sessions belonging to a specific topic.
    ///
    /// Returns `TopicNotFound` if no topic with the given ID exists.
    pub async fn list_sessions_by_topic(
        &self,
        topic_id: Uuid,
    ) -> Result<Vec<ConversationSummary>, GatewayError> {
        // Verify the topic exists before listing — gives a clean 404 rather
        // than silently returning an empty list for a non-existent topic.
        self.topic_store
            .get(topic_id)
            .await?
            .ok_or(GatewayError::TopicNotFound { id: topic_id })?;

        self.list_conversation_summaries(topic_id).await
    }

    /// Create a new session in the specified topic.
    ///
    /// Returns `TopicNotFound` if no topic with the given ID exists.
    pub async fn create_session_in_topic(
        &self,
        topic_id: Uuid,
    ) -> Result<ConversationResponse, GatewayError> {
        self.create_session_in_topic_with_model(topic_id, None)
            .await
    }

    pub async fn create_session_in_topic_with_model(
        &self,
        topic_id: Uuid,
        selected_model_id: Option<String>,
    ) -> Result<ConversationResponse, GatewayError> {
        self.create_session_in_topic_from_request(
            topic_id,
            CreateConversationRequest {
                selected_model_id,
                ..Default::default()
            },
        )
        .await
    }

    /// Create a session in a topic from a client request, resolving and
    /// validating its agent selector.
    ///
    /// The topic is checked first so a missing topic reports 404 rather than
    /// an unknown-agent validation error against a topic that does not exist.
    pub async fn create_session_in_topic_from_request(
        &self,
        topic_id: Uuid,
        request: CreateConversationRequest,
    ) -> Result<ConversationResponse, GatewayError> {
        let agent_id = self
            .validated_agent_id(topic_id, request.agent_id.clone())
            .await?;
        self.create_session_for_agent_from_request(
            topic_id,
            &agent_id,
            SessionOrigin::Direct,
            request,
        )
        .await
    }

    /// Create a new session in the specified topic, owned by a specific agent.
    ///
    /// The general session-creation path: interactive conversations use the
    /// default `"gateway"` agent via the wrappers above, while fresh-policy
    /// schedule runs create sessions for their schedule's target agent and
    /// record the schedule as the session's origin.
    pub async fn create_session_in_topic_for_agent(
        &self,
        topic_id: Uuid,
        agent_id: &str,
        origin: SessionOrigin,
        selected_model_id: Option<String>,
    ) -> Result<ConversationResponse, GatewayError> {
        self.create_session_for_agent_from_request(
            topic_id,
            agent_id,
            origin,
            CreateConversationRequest {
                selected_model_id,
                ..Default::default()
            },
        )
        .await
    }

    /// Create a session run by `agent_id`, already admitted, with what
    /// `request` says of everything but its agent.
    async fn create_session_for_agent_from_request(
        &self,
        topic_id: Uuid,
        agent_id: &str,
        origin: SessionOrigin,
        request: CreateConversationRequest,
    ) -> Result<ConversationResponse, GatewayError> {
        let person_opened = matches!(origin, SessionOrigin::Direct);
        // Verify the topic exists — return 404 rather than a FK constraint error.
        let topic = self
            .topic_store
            .get(topic_id)
            .await?
            .ok_or(GatewayError::TopicNotFound { id: topic_id })?;
        let config = self
            .resolved_config(topic_id, &topic.location(), agent_id)
            .await?;
        let selected_model_id = Self::resolve_model_choice(
            config.as_ref(),
            normalise_selected_model_id(request.selected_model_id),
        )?;
        let active_workspace_attachment_id = self.default_workspace_for_topic(topic_id).await?;

        let session = self
            .storage
            .create_conversation_session(
                NewSession {
                    topic_id,
                    agent_id: agent_id.to_string(),
                    origin,
                    metadata: self.created_metadata(request.effort),
                    active_workspace_attachment_id,
                },
                selected_model_id,
            )
            .await?;
        let default = config
            .map(|config| config.permission_choice())
            .unwrap_or_default();
        let starts_under = Self::starts_under(
            default,
            (request.permission_preset, request.ask_before_changes),
            request.permission_preset_confirmed,
        );
        let permission = self
            .finish_created_conversation(&session, starts_under, person_opened)
            .await?;
        super::announce_session_updated(&self.broadcast, session.id);

        Ok(ConversationResponse {
            id: session.id,
            topic_id: topic.client_topic_id(),
            agent_id: session.agent_id.clone(),
            agent_display_name: crate::workflow::session_agent_display_name(
                self.storage.as_ref(),
                &session.agent_id,
                session.topic_id,
            )
            .await?,
            effort: crate::conversation_effort::chosen_effort(&session),
            selected_model_id: session.selected_model_id,
            permission_preset: permission.preset,
            ask_before_changes: permission.ask_before_changes,
            created_at: session.created_at,
            last_activity: session.updated_at,
        })
    }

    /// Delete a conversation and all its turns and messages (cascade).
    pub async fn delete_conversation(&self, id: Uuid) -> Result<(), GatewayError> {
        // Verify it exists before attempting deletion so callers get a clear 404.
        self.storage
            .get_session(id)
            .await?
            .ok_or(GatewayError::ConversationNotFound { id })?;

        if self.storage.delete_session(id).await? {
            super::announce_session_updated(&self.broadcast, id);
        }
        Ok(())
    }

    /// Create a branch thread from a message within an existing conversation.
    pub async fn create_branch(
        &self,
        session_id: Uuid,
        req: CreateConversationBranchRequest,
    ) -> Result<ConversationBranchResponse, GatewayError> {
        self.storage
            .get_session(session_id)
            .await?
            .ok_or(GatewayError::ConversationNotFound { id: session_id })?;

        let thread = self.storage.get(req.thread_id).await?.ok_or_else(|| {
            GatewayError::Storage(StorageError::NotFound {
                entity: "thread".into(),
                id: req.thread_id.to_string(),
            })
        })?;
        if thread.session_id != session_id {
            return Err(GatewayError::ValidationError(
                "thread does not belong to this conversation".into(),
            ));
        }

        // A turn holding the conversation may have recorded its ending
        // without yet recording why; the branch takes it as unfinished
        // rather than as an ending with no cause.
        let unsettled_turn = match &self.turns {
            Some(turns) => turns.session(session_id).held_turn().await,
            None => None,
        };
        let branch = self
            .storage
            .create_branch_beside(
                req.thread_id,
                req.from_message_id,
                req.before.unwrap_or(false),
                unsettled_turn,
                self.made_by.clone(),
            )
            .await?;
        // An open view of the conversation lists its branches, whoever made
        // this one.
        super::announce_session_updated(&self.broadcast, session_id);

        // The branch is made, with its lineage in the audit trail: a read
        // that fails now still answers, so a retry never makes a second.
        match self.branch_response(branch.clone()).await {
            Ok(response) => Ok(response),
            Err(error) => {
                tracing::warn!(%error, child_thread_id = %branch.child_thread_id,
                    "a made branch could not be read back; answering with what was made");
                Ok(ConversationBranchResponse {
                    child_thread_id: branch.child_thread_id,
                    parent_thread_id: branch.parent_thread_id,
                    branched_from_message_id: branch.branched_from_message_id,
                    branched_from_preview: None,
                    state: swage_storage::ThreadState::Idle.to_string(),
                    created_at: branch.created_at,
                })
            }
        }
    }

    /// List branches created within a conversation, each with its thread's
    /// state and the opening of the message it was taken from.
    pub async fn list_branches(
        &self,
        session_id: Uuid,
    ) -> Result<ConversationBranchListResponse, GatewayError> {
        self.storage
            .get_session(session_id)
            .await?
            .ok_or(GatewayError::ConversationNotFound { id: session_id })?;

        let registry = self.storage.registered_secret_values();
        let rows = self.storage.list_branches_by_session(session_id).await?;
        loop {
            let secrets = registry.current();
            let mut branches = Vec::with_capacity(rows.len());
            for branch in &rows {
                branches.push(self.branch_response(branch.clone()).await?);
            }
            // An earlier preview may already have cut through a new value.
            if registry.current() == secrets {
                return Ok(ConversationBranchListResponse { branches });
            }
        }
    }

    /// Abandon a branch: the thread keeps its history and lineage and takes
    /// no further turns. The root thread is the conversation itself and is
    /// never abandoned this way; a thread mid-turn is cancelled first.
    pub async fn abandon_thread(
        &self,
        thread_id: Uuid,
    ) -> Result<ConversationThreadDetail, GatewayError> {
        let thread = self.storage.get(thread_id).await?.ok_or_else(|| {
            GatewayError::Storage(StorageError::NotFound {
                entity: "thread".into(),
                id: thread_id.to_string(),
            })
        })?;
        let branch = self.storage.get_branch(thread.id).await?.ok_or_else(|| {
            GatewayError::ValidationError(format!(
                "thread {thread_id} is the conversation's root thread, not a branch"
            ))
        })?;

        self.storage
            .update_state(thread.id, ThreadState::Abandoned)
            .await?;
        // An open view of the conversation shows the branch closed, whoever
        // closed it.
        super::announce_session_updated(&self.broadcast, thread.session_id);
        let mut metadata = serde_json::json!({
            "child_thread_id": branch.child_thread_id,
            "parent_thread_id": branch.parent_thread_id,
            "branched_from_message_id": branch.branched_from_message_id,
        });
        if let Some(agent) = &self.made_by {
            agent.name_in(&mut metadata);
        }
        self.storage
            .create_audit_event(NewAuditEvent {
                id: Uuid::new_v4().to_string(),
                session_id: Some(thread.session_id),
                entity_kind: "thread".to_owned(),
                entity_id: thread.id.to_string(),
                event_kind: "thread_abandoned".to_owned(),
                summary: format!(
                    "Abandoned branch thread {} (branched from thread {} at message {})",
                    thread.id, branch.parent_thread_id, branch.branched_from_message_id
                ),
                metadata,
            })
            .await?;

        self.get_thread_detail(thread.id).await
    }

    /// Project a lineage row with what a person needs to recognise it: the
    /// branch thread's state and the opening of the branch-point message.
    async fn branch_response(
        &self,
        branch: ThreadBranch,
    ) -> Result<ConversationBranchResponse, GatewayError> {
        let state = self
            .storage
            .get(branch.child_thread_id)
            .await?
            .map(|thread| thread.state.to_string())
            .ok_or_else(|| {
                GatewayError::Storage(StorageError::NotFound {
                    entity: "thread".into(),
                    id: branch.child_thread_id.to_string(),
                })
            })?;
        let branched_from_preview = self
            .storage
            .get_message(branch.branched_from_message_id)
            .await?
            .map(|message| {
                self.storage
                    .registered_secret_values()
                    .with_current(|secrets| message_preview(message.content, secrets))
            });
        Ok(ConversationBranchResponse {
            child_thread_id: branch.child_thread_id,
            parent_thread_id: branch.parent_thread_id,
            branched_from_message_id: branch.branched_from_message_id,
            branched_from_preview,
            state,
            created_at: branch.created_at,
        })
    }

    /// Fetch a single thread with its copied history and branch metadata.
    pub async fn get_thread_detail(
        &self,
        thread_id: Uuid,
    ) -> Result<ConversationThreadDetail, GatewayError> {
        Ok(self.thread_with_provenance(thread_id).await?.0)
    }

    pub(crate) async fn thread_with_provenance(
        &self,
        thread_id: Uuid,
    ) -> Result<(ConversationThreadDetail, MessageProvenance), GatewayError> {
        let thread = self.storage.get(thread_id).await?.ok_or_else(|| {
            GatewayError::Storage(StorageError::NotFound {
                entity: "thread".into(),
                id: thread_id.to_string(),
            })
        })?;

        let ThreadSnapshot {
            mut messages,
            turns,
            queued: waiting,
        } = self
            .storage
            .thread_snapshot(thread.session_id, thread.id)
            .await?;
        let accounts = TurnAccounts::load(self.storage.as_ref(), turns, &mut messages).await?;
        let provenance = MessageProvenance::in_snapshot(&messages, &accounts);
        let mut views = Vec::with_capacity(messages.len());
        for message in messages {
            tokio::task::consume_budget().await;
            views.push(accounts.view(message)?);
        }
        let branch = match self.storage.get_branch(thread.id).await? {
            Some(branch) => Some(self.branch_response(branch).await?),
            None => None,
        };

        let detail = ConversationThreadDetail {
            compactions: Vec::new(),
            queued: waiting
                .iter()
                .map(crate::turn_queue::queued_message_view)
                .collect::<Result<_, _>>()?,
            id: thread.id,
            session_id: thread.session_id,
            agent_id: thread.agent_id,
            state: thread.state.to_string(),
            messages: views,
            branch,
        };
        Ok((detail, provenance))
    }

    // ---------------------------------------------------------------------------
    // Private helpers
    // ---------------------------------------------------------------------------

    async fn list_conversation_summaries(
        &self,
        topic_id: Uuid,
    ) -> Result<Vec<ConversationSummary>, GatewayError> {
        let mut activities = self
            .storage
            .list_recent_sessions(SessionListing {
                topic_id: Some(topic_id),
                include_archived: true,
                ..SessionListing::default()
            })
            .await?;
        activities.sort_by_key(|activity| std::cmp::Reverse(activity.last_activity));
        let mut names = crate::workflow::ListedNames::over(self.storage.as_ref());
        let mut summaries = Vec::with_capacity(activities.len());
        for activity in activities {
            let agent_display_name = names.agent(&activity.session.agent_id, topic_id).await?;
            let workflow_worker = names.worker_of(&activity).await?;
            summaries.push(conversation_summary(
                activity,
                agent_display_name,
                workflow_worker,
            ));
        }
        Ok(summaries)
    }

    /// A new session opens with its topic's default surfaces; the rule is
    /// the surface module's, shared with every other add.
    /// Settle a conversation the store has just created: its permission
    /// preset and, when `open_surfaces`, its scope's default surfaces. A
    /// step that fails removes the conversation again, so a caller that
    /// retries its request makes one conversation, not two.
    async fn finish_created_conversation(
        &self,
        session: &swage_storage::model::Session,
        starts_under: PermissionChoice,
        open_surfaces: bool,
    ) -> Result<PermissionChoice, GatewayError> {
        let starts_under = self
            .held_to
            .map_or(starts_under, |limit| starts_under.narrower(limit));
        let finished = async {
            let permission =
                crate::permission_preset::settle(self.storage.as_ref(), session, starts_under)
                    .await?;
            if open_surfaces {
                self.open_default_surfaces(session.id).await?;
            }
            Ok(permission)
        }
        .await;
        if let Err(error) = &finished
            && let Err(removal) = self.storage.delete_session(session.id).await
        {
            tracing::error!(
                session_id = %session.id,
                %error,
                %removal,
                "a conversation whose creation failed could not be removed"
            );
        }
        finished
    }

    async fn open_default_surfaces(&self, session_id: Uuid) -> Result<(), GatewayError> {
        crate::surface::open_default_surfaces(self.storage.as_ref(), &self.broadcast, session_id)
            .await
    }

    async fn default_workspace_for_topic(
        &self,
        topic_id: Uuid,
    ) -> Result<Option<Uuid>, GatewayError> {
        Ok(self
            .storage
            .list_workspace_attachments_by_topic(topic_id)
            .await?
            .into_iter()
            .find(|workspace| workspace.is_default)
            .map(|workspace| workspace.id))
    }
}

fn conversation_summary(
    activity: SessionActivity,
    agent_display_name: String,
    workflow_worker: Option<swage_protocol::client::conversation::SessionWorkflowWorker>,
) -> ConversationSummary {
    let session = activity.session;
    ConversationSummary {
        id: session.id,
        agent_id: session.agent_id,
        agent_display_name,
        workflow_worker,
        selected_model_id: session.selected_model_id,
        unmatched_model_choice: session.unmatched_model_choice,
        created_at: session.created_at,
        last_activity: activity.last_activity,
        message_preview: activity.latest_message,
        opening_message: activity.opening_message,
        has_interrupted_turn: activity.has_interrupted_turn,
        latest_turn_state: activity
            .latest_turn
            .as_ref()
            .and_then(|turn| turn_state_to_wire(&turn.state)),
    }
}

fn tool_call_record_to_view(record: swage_storage::model::ToolCallRecord) -> ToolCallView {
    let model_replay_truncated = if crate::tool::tool_result_read::recovered_model_result(&record)
        .is_some()
    {
        Some(false)
    } else {
        record
            .model_result
            .as_deref()
            .and_then(|result| serde_json::from_str::<swage_core::CompactToolReplay>(result).ok())
            .map(|replay| replay.truncated)
    };
    let arguments =
        serde_json::from_str(&record.arguments).unwrap_or(JsonValue::String(record.arguments));
    let result = record
        .result
        .map(|text| serde_json::from_str(&text).unwrap_or(JsonValue::String(text)));

    ToolCallView {
        admitted_as: record.admitted_as,
        execution: record.execution,
        call_id: record.call_id,
        tool: record.tool,
        arguments,
        result,
        status: record.status,
        duration_ms: record.duration_ms.map(|ms| ms.max(0) as u64),
        model_replay_truncated,
        truncated: record.truncated,
        total_bytes: record.total_bytes.map(|bytes| bytes.max(0) as u64),
        parent_call_id: record.parent_call_id,
        summary: record.display_summary,
    }
}

/// The opening of a message, on one line, for telling branches apart.
fn message_preview(mut content: String, secrets: &[String]) -> String {
    swage_core::secret_masking::mask_record_text(&mut content, secrets);
    let single_line = content.split_whitespace().collect::<Vec<_>>().join(" ");
    if single_line.chars().count() <= BRANCH_PREVIEW_CHARS {
        return single_line;
    }
    let mut preview = single_line
        .chars()
        .take(BRANCH_PREVIEW_CHARS)
        .collect::<String>();
    preview.push('…');
    preview
}

fn normalise_selected_model_id(selected_model_id: Option<String>) -> Option<String> {
    selected_model_id
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

#[cfg(test)]
mod message_part_tests {
    use super::*;

    fn call(call_id: &str) -> ToolCallView {
        serde_json::from_value(serde_json::json!({
            "call_id": call_id,
            "tool": "file_list",
            "arguments": {},
            "truncated": false
        }))
        .expect("a call view parses")
    }

    fn drawn(parts: &[MessagePart]) -> Vec<&str> {
        parts
            .iter()
            .map(|part| match part {
                MessagePart::Text { text } | MessagePart::Reasoning { text } => text.as_str(),
                MessagePart::SkillsLoaded { .. } => "skills",
                MessagePart::ToolCall { call } => call.call_id.as_str(),
            })
            .collect()
    }

    #[test]
    fn a_reply_with_no_recorded_order_carries_its_calls_and_then_its_text() {
        let parts = parts_in_no_recorded_order(
            Role::Assistant,
            "All three passages.",
            vec![call("call-1"), call("call-2")],
        );

        assert_eq!(drawn(&parts), ["call-1", "call-2", "All three passages."]);
    }

    #[test]
    fn a_request_carries_its_text_before_the_calls_of_its_replyless_turn() {
        let parts = parts_in_no_recorded_order(Role::User, "List the files.", vec![call("call-1")]);

        assert_eq!(drawn(&parts), ["List the files.", "call-1"]);
    }

    fn placed(round: i32, call_id: &str) -> PlacedCall {
        PlacedCall {
            id: Uuid::new_v4(),
            round,
            view: call(call_id),
        }
    }

    fn rounds(texts: &[(i32, &str)]) -> BTreeMap<i32, ProviderRoundText> {
        rounds_sent_from(i32::MIN, texts)
    }

    /// The text each round settled on, where views were sent none of the
    /// reply's text until round `first_sent`.
    fn rounds_sent_from(
        first_sent: i32,
        texts: &[(i32, &str)],
    ) -> BTreeMap<i32, ProviderRoundText> {
        let mut withheld = String::new();
        texts
            .iter()
            .map(|(round, text)| {
                let emitted = if *round < first_sent {
                    withheld.push_str(text);
                    String::new()
                } else {
                    let mut out = std::mem::take(&mut withheld);
                    out.push_str(text);
                    out
                };
                (
                    *round,
                    ProviderRoundText {
                        round: i64::from(*round),
                        text: (*text).to_owned(),
                        emitted_text: Some(emitted),
                        reasoning: None,
                    },
                )
            })
            .collect()
    }

    #[test]
    fn reasoning_keeps_its_place_within_text_and_between_calls() {
        use swage_storage::model::ReasoningPassage;
        let mut kept = rounds(&[(1, "Café. "), (2, "Done.")]);
        kept.get_mut(&1).unwrap().reasoning = Some(vec![ReasoningPassage {
            after_bytes: "Café".len(),
            text: "Check.".into(),
        }]);
        kept.get_mut(&2).unwrap().reasoning = Some(vec![ReasoningPassage {
            after_bytes: 0,
            text: "Compare.".into(),
        }]);
        let parts = parts_in_recorded_order("Café. Done.", &[placed(1, "call")], &kept).unwrap();
        assert_eq!(
            drawn(&parts),
            ["Café", "Check.", ". ", "call", "Compare.", "Done."]
        );
        assert!(matches!(&parts[1], MessagePart::Reasoning { .. }));
        assert!(matches!(&parts[4], MessagePart::Reasoning { .. }));
        kept.get_mut(&1).unwrap().reasoning.as_mut().unwrap()[0].after_bytes = 4;
        assert!(parts_in_recorded_order("Café. Done.", &[placed(1, "call")], &kept).is_none());
    }

    #[test]
    fn a_reply_carries_each_round_s_text_before_that_round_s_calls() {
        let parts = parts_in_recorded_order(
            "First passage. Second passage. Third passage.",
            &[
                placed(0, "call-1"),
                placed(1, "call-2"),
                placed(1, "call-3"),
            ],
            &rounds(&[(0, "First passage. "), (1, "Second passage. ")]),
        )
        .expect("the record holds the order");

        assert_eq!(
            drawn(&parts),
            [
                "First passage. ",
                "call-1",
                "Second passage. ",
                "call-2",
                "call-3",
                "Third passage."
            ]
        );
    }

    #[test]
    fn a_round_that_called_without_writing_adds_no_text_part() {
        let parts = parts_in_recorded_order(
            "Said after both calls.",
            &[placed(0, "call-1"), placed(1, "call-2")],
            &rounds(&[(0, ""), (1, "")]),
        )
        .expect("the record holds the order");

        assert_eq!(
            drawn(&parts),
            ["call-1", "call-2", "Said after both calls."]
        );
    }

    #[test]
    fn a_reply_that_ended_on_a_call_carries_no_text_after_it() {
        let parts = parts_in_recorded_order(
            "Said before the call. ",
            &[placed(0, "call-1")],
            &rounds(&[(0, "Said before the call. ")]),
        )
        .expect("the record holds the order");

        assert_eq!(drawn(&parts), ["Said before the call. ", "call-1"]);
    }

    #[test]
    fn text_kept_from_views_comes_with_the_round_that_sent_it() {
        let parts = parts_in_recorded_order(
            "First passage. Second passage. Third passage.",
            &[placed(0, "call-1"), placed(1, "call-2")],
            &rounds_sent_from(1, &[(0, "First passage. "), (1, "Second passage. ")]),
        )
        .expect("the record holds the order");

        assert_eq!(
            drawn(&parts),
            [
                "call-1",
                "First passage. Second passage. ",
                "call-2",
                "Third passage."
            ]
        );
    }

    #[test]
    fn a_round_that_called_before_any_text_was_sent_keeps_the_order_of_the_rest() {
        let parts = parts_in_recorded_order(
            "Second passage. Third passage.",
            &[placed(0, "call-1"), placed(1, "call-2")],
            &rounds_sent_from(1, &[(0, ""), (1, "Second passage. ")]),
        )
        .expect("the record holds the order");

        assert_eq!(
            drawn(&parts),
            ["call-1", "Second passage. ", "call-2", "Third passage."]
        );
    }

    #[test]
    fn text_kept_from_views_until_the_reply_ended_comes_after_every_call() {
        let parts = parts_in_recorded_order(
            "First passage. Second passage. Third passage.",
            &[placed(0, "call-1"), placed(1, "call-2")],
            &rounds_sent_from(2, &[(0, "First passage. "), (1, "Second passage. ")]),
        )
        .expect("the record holds the order");

        assert_eq!(
            drawn(&parts),
            [
                "call-1",
                "call-2",
                "First passage. Second passage. Third passage."
            ]
        );
    }

    #[test]
    fn a_reply_holds_no_order_where_a_round_s_text_was_not_kept() {
        let order = parts_in_recorded_order(
            "First passage. Second passage.",
            &[placed(0, "call-1"), placed(1, "call-2")],
            &rounds(&[(0, "First passage. ")]),
        );

        assert!(order.is_none());
    }

    #[test]
    fn a_reply_rewritten_after_its_rounds_holds_no_order() {
        let order = parts_in_recorded_order(
            "A reply a later step wrote afresh.",
            &[placed(0, "call-1")],
            &rounds(&[(0, "First passage. ")]),
        );

        assert!(order.is_none());
    }

    /// A hook or an output schema settled the reply on words the rounds did
    /// not write: what the turn thought and did keeps its order, and the
    /// reply follows it.
    #[test]
    fn a_reply_no_round_wrote_follows_the_reasoning_and_calls_in_their_order() {
        use swage_storage::model::ReasoningPassage;
        let mut kept = rounds(&[(0, "First passage. "), (1, "Second passage. ")]);
        for (round, text) in [(0, "Check."), (1, "Compare.")] {
            kept.get_mut(&round).unwrap().reasoning = Some(vec![ReasoningPassage {
                after_bytes: 0,
                text: text.into(),
            }]);
        }
        let calls = [placed(0, "call-1"), placed(1, "call-2")];
        let parts = parts_with_the_text_last("A reply written afresh.", &calls, &kept);

        assert_eq!(
            drawn(&parts),
            [
                "Check.",
                "call-1",
                "Compare.",
                "call-2",
                "A reply written afresh."
            ]
        );
    }

    #[test]
    fn a_message_without_text_carries_no_text_part() {
        let parts = parts_in_no_recorded_order(Role::Assistant, "", vec![call("call-1")]);

        assert_eq!(drawn(&parts), ["call-1"]);
    }

    #[test]
    fn a_stream_masker_held_suffix_stays_after_its_tool_call() {
        let mut map = BTreeMap::new();
        map.insert(
            0,
            ProviderRoundText {
                round: 0,
                text: "Look h".into(),
                emitted_text: Some("Look ".into()),
                reasoning: None,
            },
        );
        let parts = parts_in_recorded_order("Look here.", &[placed(0, "call-1")], &map)
            .expect("the record holds the order");

        assert_eq!(drawn(&parts), ["Look ", "call-1", "here."]);
    }

    #[test]
    fn a_carried_round_with_unknown_delivery_order_falls_back() {
        let mut map = BTreeMap::new();
        map.insert(
            0,
            ProviderRoundText {
                round: 0,
                text: "First passage. ".into(),
                emitted_text: None,
                reasoning: None,
            },
        );
        let order = parts_in_recorded_order(
            "First passage. Second passage.",
            &[placed(0, "call-1")],
            &map,
        );

        assert!(order.is_none());
    }

    #[test]
    fn a_whitespace_only_intermediate_round_preserves_order() {
        let mut map = BTreeMap::new();
        map.insert(
            0,
            ProviderRoundText {
                round: 0,
                text: "Checking.".into(),
                emitted_text: Some("Checking.".into()),
                reasoning: None,
            },
        );
        // Round 1 wrote only "\n" with no tool calls (e.g., before closing_account_due),
        // so round 2's emitted_text includes that "\n".
        map.insert(
            2,
            ProviderRoundText {
                round: 2,
                text: "Verifying.".into(),
                emitted_text: Some("\nVerifying.".into()),
                reasoning: None,
            },
        );
        let parts = parts_in_recorded_order(
            "Checking.\nVerifying.Done.",
            &[placed(0, "call-1"), placed(2, "call-2")],
            &map,
        )
        .expect("the record holds the order");

        assert_eq!(
            drawn(&parts),
            ["Checking.", "call-1", "\nVerifying.", "call-2", "Done."]
        );
    }
}

#[cfg(test)]
mod branch_tests {
    use std::sync::Arc;

    use swage_core::Role;
    use swage_storage::model::NewMessage;
    use swage_storage::sqlite::SqliteStorage;
    use swage_storage::store::{AuditStore, MessageStore, Storage, ThreadStore, TopicStore};
    use uuid::Uuid;

    use super::*;

    async fn service_with_conversation() -> (ConversationService, Arc<SqliteStorage>, Uuid) {
        let storage = Arc::new(SqliteStorage::in_memory().expect("sqlite"));
        let service = ConversationService::new(
            Arc::clone(&storage) as Arc<dyn Storage>,
            Arc::clone(&storage) as Arc<dyn TopicStore>,
        );
        let conversation = service.create_conversation().await.expect("conversation");
        (service, storage, conversation.id)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn new_sessions_start_under_their_topic_or_install_preset() {
        use swage_protocol::client::permission::PermissionPreset;
        use swage_storage::model::NewTopic;

        let storage = Arc::new(SqliteStorage::in_memory().expect("sqlite"));
        let root = tempfile::tempdir().expect("configuration root");
        let topic = TopicStore::create(
            storage.as_ref(),
            NewTopic {
                name: "Work".into(),
                slug: "work".parse().unwrap(),
            },
        )
        .await
        .unwrap();
        let topic_dir = topic.location().data_dir(root.path());
        std::fs::create_dir_all(&topic_dir).unwrap();
        std::fs::write(
            topic_dir.join("config.toml"),
            "permission_preset = \"read_only\"",
        )
        .unwrap();
        let service = ConversationService::new(storage.clone(), storage.clone())
            .with_config(swage_config::ResolvedConfig::default(), root.path().into());
        let general = service.create_conversation().await.unwrap();
        let scoped = service
            .create_session_in_topic_from_request(topic.id, CreateConversationRequest::default())
            .await
            .unwrap();
        assert_eq!(general.permission_preset, PermissionPreset::Workspace);
        assert!(!general.ask_before_changes);
        // What releases to 0.3.0 wrote for a session that reads without acting.
        assert_eq!(scoped.permission_preset, PermissionPreset::Workspace);
        assert!(scoped.ask_before_changes);
        assert!(
            service
                .get_conversation(scoped.id)
                .await
                .unwrap()
                .ask_before_changes
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn creation_keeps_only_an_explicit_model_as_its_canonical_key() {
        let storage = Arc::new(SqliteStorage::in_memory().expect("sqlite"));
        let root = tempfile::tempdir().expect("configuration root");
        let mut config = swage_config::ResolvedConfig::default();
        config.models.default = "house".into();
        config.models.entries.insert(
            "house".into(),
            swage_config::ModelEndpointConfig {
                model_id: "house-wire".into(),
                aliases: vec!["friendly".into(), "friendly".into()],
                ..Default::default()
            },
        );
        let service = ConversationService::new(storage.clone(), storage.clone())
            .with_config(config, root.path().into());
        let general = service.create_conversation().await.unwrap();
        assert_eq!(general.selected_model_id, None);
        let chosen = service
            .create_conversation_with_model(Some("friendly".into()))
            .await
            .unwrap();
        assert_eq!(chosen.selected_model_id.as_deref(), Some("house"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_agent_preset_refuses_creation_without_leaving_a_session() {
        use swage_storage::SessionStore;

        let storage = Arc::new(SqliteStorage::in_memory().expect("sqlite"));
        let root = tempfile::tempdir().expect("configuration root");
        let agent = ScopeLocation::General.agent_dir(root.path(), DEFAULT_AGENT_ID);
        std::fs::create_dir_all(&agent).unwrap();
        std::fs::write(
            agent.join("config.toml"),
            "permission_preset = \"unrestricted\"",
        )
        .unwrap();
        let service = ConversationService::new(storage.clone(), storage.clone())
            .with_config(swage_config::ResolvedConfig::default(), root.path().into());
        let result = service.create_conversation().await;
        assert!(matches!(result, Err(GatewayError::ConfigError(_))));
        let general = storage.general_scope().await.unwrap();
        assert!(storage.list_by_topic(general.id).await.unwrap().is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn invalid_configuration_refuses_creation_without_leaving_a_session() {
        use swage_storage::SessionStore;

        let storage = Arc::new(SqliteStorage::in_memory().expect("sqlite"));
        let root = tempfile::tempdir().expect("configuration root");
        let agent = ScopeLocation::General.agent_dir(root.path(), DEFAULT_AGENT_ID);
        std::fs::create_dir_all(&agent).unwrap();
        std::fs::write(agent.join("config.toml"), "[unclosed").unwrap();
        let service = ConversationService::new(storage.clone(), storage.clone())
            .with_config(swage_config::ResolvedConfig::default(), root.path().into());
        let result = service
            .create_conversation_from_request(CreateConversationRequest {
                selected_model_id: Some("a-model".into()),
                effort: Some(swage_protocol::client::settings::Effort::Low),
                ..Default::default()
            })
            .await;
        assert!(matches!(result, Err(GatewayError::ConfigError(_))));
        let general = storage.general_scope().await.unwrap();
        assert!(storage.list_by_topic(general.id).await.unwrap().is_empty());
    }

    async fn say(
        storage: &SqliteStorage,
        thread_id: Uuid,
        role: Role,
        content: &str,
        position: i32,
    ) -> Uuid {
        storage
            .create_message(NewMessage {
                origin: swage_storage::MessageOrigin::User,
                ..swage_storage::fixtures::new_message(thread_id, role, content, position)
            })
            .await
            .expect("message")
            .id
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_branch_links_inherited_replies_to_recorded_context_only() {
        use swage_storage::{ContextSnapshotStore, NewTurn, TurnStore};

        let (service, storage, session) = service_with_conversation().await;
        let mut thread = service
            .get_conversation(session)
            .await
            .unwrap()
            .root_thread_id;
        let mut sources = Vec::new();
        for position in 0..2 {
            let turn = storage
                .create_turn(NewTurn {
                    thread_id: thread,
                    agent_id: "gateway".into(),
                    state: TurnState::Completed,
                    user_input: None,
                    parent_turn_id: None,
                })
                .await
                .unwrap();
            let reply = storage
                .create_message(NewMessage {
                    turn_id: Some(turn.id),
                    ..swage_storage::fixtures::new_message(
                        thread,
                        Role::Assistant,
                        "Done",
                        position,
                    )
                })
                .await
                .unwrap();
            sources.push((turn.id, reply.id));
        }
        let original = sources[0].0;
        storage
            .store_snapshot(original, r#"{"total_tokens":42}"#)
            .await
            .unwrap();
        let mut anchor = sources[1].1;
        for _ in 0..2 {
            thread = storage
                .create_branch(thread, anchor, false)
                .await
                .unwrap()
                .child_thread_id;
            let detail = service.get_thread_detail(thread).await.unwrap();
            let [recorded, missing] = detail.messages.as_slice() else {
                panic!("both replies should be visible");
            };
            assert_ne!(recorded.turn_id, Some(original));
            assert_eq!(recorded.context_turn_id, Some(original));
            assert!(missing.turn_id.is_some());
            assert_eq!(missing.context_turn_id, None);
            anchor = missing.id;
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_branch_beside_a_turn_still_recording_its_ending_takes_no_ending() {
        use swage_storage::model::NewTurn;
        use swage_storage::store::TurnStore;

        let (service, storage, session_id) = service_with_conversation().await;
        let root = service.get_conversation(session_id).await.expect("detail");
        let turn = storage
            .create_turn(NewTurn {
                thread_id: root.root_thread_id,
                agent_id: "gateway".into(),
                state: TurnState::Processing,
                user_input: Some("ask".into()),
                parent_turn_id: None,
            })
            .await
            .unwrap();
        let reply = storage
            .create_message(NewMessage {
                thread_id: root.root_thread_id,
                attachments: Vec::new(),
                turn_id: Some(turn.id),
                role: Role::Assistant,
                origin: swage_storage::MessageOrigin::Assistant,
                delivered: false,
                content: "partial".into(),
                position: 0,
                agent_id: "gateway".into(),
            })
            .await
            .unwrap()
            .id;
        storage.update_response(turn.id, "partial").await.unwrap();
        // The provider refused: the turn is ended, and its owner still holds
        // the conversation while the refusal's notice is to be written.
        storage
            .update_turn_state(turn.id, TurnState::Refused)
            .await
            .unwrap();
        let turns = Arc::new(crate::turn::ownership::TurnOwnership::default());
        let owner = turns
            .session(session_id)
            .claim()
            .await
            .unwrap()
            .start(turn.id, tokio_util::sync::CancellationToken::new());
        async fn copied_state(
            service: &ConversationService,
            storage: &SqliteStorage,
            session_id: Uuid,
            thread_id: Uuid,
            reply: Uuid,
        ) -> TurnState {
            let branch = service
                .create_branch(
                    session_id,
                    CreateConversationBranchRequest {
                        thread_id,
                        from_message_id: reply,
                        before: None,
                    },
                )
                .await
                .expect("branch");
            storage
                .list_turns_by_thread(branch.child_thread_id)
                .await
                .unwrap()
                .pop()
                .unwrap()
                .state
        }

        let service = service.with_turn_ownership(Arc::clone(&turns));
        let thread_id = root.root_thread_id;
        assert_eq!(
            copied_state(&service, &storage, session_id, thread_id, reply).await,
            TurnState::BranchPrefix
        );
        let _ = owner.release(TurnState::Refused).await;
        assert_eq!(
            copied_state(&service, &storage, session_id, thread_id, reply).await,
            TurnState::Refused
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_view_carries_each_message_s_recorded_origin() {
        // Both projections — the conversation and a thread's detail — map
        // through one view, so the origin a client labels by is the recorded
        // one on either route.
        let (service, storage, session_id) = service_with_conversation().await;
        let root = service.get_conversation(session_id).await.expect("detail");
        say(&storage, root.root_thread_id, Role::User, "typed", 0).await;
        storage
            .create_message(NewMessage {
                origin: swage_storage::MessageOrigin::Schedule,
                ..swage_storage::fixtures::new_message(
                    root.root_thread_id,
                    Role::User,
                    "a brief",
                    1,
                )
            })
            .await
            .expect("brief");

        let detail = service.get_conversation(session_id).await.expect("detail");
        let origins: Vec<_> = detail
            .messages
            .iter()
            .map(|message| (message.role.as_str(), message.origin))
            .collect();
        assert_eq!(
            origins,
            vec![
                ("user", swage_storage::MessageOrigin::User),
                ("user", swage_storage::MessageOrigin::Schedule),
            ]
        );

        let thread = service
            .get_thread_detail(root.root_thread_id)
            .await
            .expect("thread detail");
        assert_eq!(
            thread.messages[1].origin,
            swage_storage::MessageOrigin::Schedule
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn each_call_appears_on_one_reply_of_a_multi_reply_turn() {
        use swage_storage::model::{NewToolCall, NewTurn};
        use swage_storage::store::{ToolCallStore, TurnStore};

        let (service, storage, session_id) = service_with_conversation().await;
        let root = service
            .get_conversation(session_id)
            .await
            .unwrap()
            .root_thread_id;
        let turn = storage
            .create_turn(NewTurn {
                thread_id: root,
                agent_id: "gateway".into(),
                state: TurnState::Processing,
                user_input: Some("investigate".into()),
                parent_turn_id: None,
            })
            .await
            .unwrap();
        let call = |id: &str, parent: Option<&str>, position| NewToolCall {
            turn_id: turn.id,
            agent_id: "gateway".into(),
            call_id: id.into(),
            tool: "lookup".into(),
            arguments: "{}".into(),
            result: None,
            model_result: None,
            execution: None,
            status: None,
            duration_ms: None,
            truncated: false,
            total_bytes: None,
            provider_round: 0,
            position,
            parent_call_id: parent.map(str::to_owned),
            display_summary: None,
        };
        let reply = |text: &str, position| NewMessage {
            thread_id: root,
            attachments: vec![],
            turn_id: Some(turn.id),
            role: Role::Assistant,
            origin: swage_storage::MessageOrigin::Assistant,
            delivered: false,
            content: text.into(),
            position,
            agent_id: "gateway".into(),
        };

        storage
            .create_tool_call(call("first", None, 0))
            .await
            .unwrap();
        // Nested calls inherit their parent's message, even if the nested
        // row arrived before the enclosing call's row.
        storage
            .create_tool_call(call("nested", Some("second"), 2))
            .await
            .unwrap();
        storage
            .create_message(reply("first reply", 0))
            .await
            .unwrap();
        storage
            .create_tool_call(call("second", None, 1))
            .await
            .unwrap();
        storage
            .create_message(reply("second reply", 1))
            .await
            .unwrap();
        storage
            .update_turn_state(turn.id, TurnState::Completed)
            .await
            .unwrap();

        let detail = service.get_conversation(session_id).await.unwrap();
        let calls = |message: &MessageView| {
            message
                .tool_calls()
                .map(|call| call.call_id.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(detail.messages.len(), 2);
        assert_eq!(calls(&detail.messages[0]), ["first"]);
        assert_eq!(calls(&detail.messages[1]), ["second", "nested"]);
        let recorded = recorded_turn_message_views(
            storage.as_ref(),
            storage.get_turn(turn.id).await.unwrap().unwrap(),
            storage.list_messages_by_thread(root).await.unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(calls(&recorded[0]), ["first"]);
        assert_eq!(calls(&recorded[1]), ["second", "nested"]);
    }

    /// The parts of a recorded reply of three passages around two rounds of
    /// calls, text by its words and calls by their ids, where views were or
    /// were not sent each round's text while the round ran.
    async fn parts_of_a_reply_with_calls_between_its_passages(text_withheld: bool) -> Vec<String> {
        use swage_storage::model::{NewToolCall, NewTurn};
        use swage_storage::store::{ProviderRoundStore, ToolCallStore, TurnStore};

        let (service, storage, session_id) = service_with_conversation().await;
        let root = service
            .get_conversation(session_id)
            .await
            .unwrap()
            .root_thread_id;
        let turn = storage
            .create_turn(NewTurn {
                thread_id: root,
                agent_id: "gateway".into(),
                state: TurnState::Processing,
                user_input: Some("look around".into()),
                parent_turn_id: None,
            })
            .await
            .unwrap();
        let call = |id: &str, parent: Option<&str>, provider_round, position| NewToolCall {
            turn_id: turn.id,
            agent_id: "gateway".into(),
            call_id: id.into(),
            tool: "file_list".into(),
            arguments: "{}".into(),
            result: None,
            model_result: None,
            execution: None,
            status: None,
            duration_ms: None,
            truncated: false,
            total_bytes: None,
            provider_round,
            position,
            parent_call_id: parent.map(str::to_owned),
            display_summary: None,
        };
        let message = |role, text: &str, position| NewMessage {
            thread_id: root,
            attachments: vec![],
            turn_id: Some(turn.id),
            role,
            origin: if role == Role::Assistant {
                swage_storage::MessageOrigin::Assistant
            } else {
                swage_storage::MessageOrigin::User
            },
            delivered: false,
            content: text.into(),
            position,
            agent_id: "gateway".into(),
        };
        storage
            .create_message(message(Role::User, "look around", 0))
            .await
            .unwrap();
        for (round, text) in [(0, "First passage. "), (1, "Second passage. ")] {
            let emitted = if text_withheld { "" } else { text };
            storage
                .record_provider_round_reply(
                    turn.id,
                    round,
                    text.into(),
                    Some(emitted.into()),
                    Vec::new(),
                    Vec::new(),
                )
                .await
                .unwrap();
        }
        for new_call in [
            call("first", None, 0, 0),
            call("second", None, 1, 1),
            call("made-by-second", Some("second"), 0, 0),
            call("third", None, 1, 2),
        ] {
            storage.create_tool_call(new_call).await.unwrap();
        }
        storage
            .create_message(message(
                Role::Assistant,
                "First passage. Second passage. Third passage.",
                1,
            ))
            .await
            .unwrap();
        storage
            .update_turn_state(turn.id, TurnState::Completed)
            .await
            .unwrap();

        let detail = service.get_conversation(session_id).await.unwrap();

        let reply = &detail.messages[1];
        assert_eq!(
            reply.content,
            "First passage. Second passage. Third passage."
        );
        reply
            .parts
            .iter()
            .map(|part| match part {
                MessagePart::Text { text } | MessagePart::Reasoning { text } => text.clone(),
                MessagePart::SkillsLoaded { names } => names.join(", "),
                MessagePart::ToolCall { call } => call.call_id.clone(),
            })
            .collect()
    }

    /// A reply read from the record carries its text and its calls in the
    /// order a view saw them arrive: each round's text, that round's calls
    /// with the calls they made, and the text written after the last.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_recorded_reply_carries_its_passages_and_calls_in_the_order_they_happened() {
        assert_eq!(
            parts_of_a_reply_with_calls_between_its_passages(false).await,
            [
                "First passage. ",
                "first",
                "Second passage. ",
                "second",
                "made-by-second",
                "third",
                "Third passage."
            ]
        );
    }

    /// A reply whose text views were sent only when its turn ended was drawn
    /// as its calls and then its text, and is read from the record the same
    /// way, though the record holds the text each round settled on.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_reply_whose_text_was_withheld_carries_its_calls_before_its_text() {
        assert_eq!(
            parts_of_a_reply_with_calls_between_its_passages(true).await,
            [
                "first",
                "second",
                "made-by-second",
                "third",
                "First passage. Second passage. Third passage."
            ]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_unanswered_turn_projects_persisted_reasoning_onto_its_request() {
        use swage_storage::model::{NewToolCall, NewTurn, ReasoningPassage};
        use swage_storage::store::{ProviderRoundStore, ToolCallStore, TurnStore};

        let (service, storage, session_id) = service_with_conversation().await;
        let root = service
            .get_conversation(session_id)
            .await
            .unwrap()
            .root_thread_id;
        let turn = storage
            .create_turn(NewTurn {
                thread_id: root,
                agent_id: "gateway".into(),
                state: TurnState::Processing,
                user_input: Some("Explain this".into()),
                parent_turn_id: None,
            })
            .await
            .unwrap();
        storage
            .create_message(NewMessage {
                thread_id: root,
                attachments: vec![],
                turn_id: Some(turn.id),
                role: Role::User,
                origin: swage_storage::MessageOrigin::User,
                delivered: false,
                content: "Explain this".into(),
                position: 0,
                agent_id: "gateway".into(),
            })
            .await
            .unwrap();
        storage
            .record_provider_round_reply(
                turn.id,
                0,
                String::new(),
                Some(String::new()),
                vec![ReasoningPassage {
                    after_bytes: 0,
                    text: "Checking the logs.".into(),
                }],
                Vec::new(),
            )
            .await
            .unwrap();
        storage
            .create_tool_call(NewToolCall {
                turn_id: turn.id,
                agent_id: "gateway".into(),
                call_id: "call-1".into(),
                tool: "shell".into(),
                arguments: r#"{"cmd":"ls"}"#.into(),
                result: None,
                model_result: None,
                execution: None,
                status: Some("cancelled".into()),
                duration_ms: Some(100),
                truncated: false,
                total_bytes: None,
                provider_round: 0,
                position: 0,
                parent_call_id: None,
                display_summary: None,
            })
            .await
            .unwrap();
        storage
            .record_provider_round_reply(
                turn.id,
                1,
                String::new(),
                Some(String::new()),
                vec![ReasoningPassage {
                    after_bytes: 0,
                    text: "Still thinking.".into(),
                }],
                Vec::new(),
            )
            .await
            .unwrap();
        storage
            .update_turn_state(turn.id, TurnState::Cancelled)
            .await
            .unwrap();

        let detail = service.get_conversation(session_id).await.unwrap();
        assert_eq!(detail.messages.len(), 1);
        let request = &detail.messages[0];
        assert_eq!(request.content, "Explain this");
        assert!(matches!(
            request.parts.as_slice(),
            [
                MessagePart::Text { text: prompt },
                MessagePart::Reasoning { text: first },
                MessagePart::ToolCall { call },
                MessagePart::Reasoning { text: second },
            ] if prompt == "Explain this"
                && first == "Checking the logs."
                && call.call_id == "call-1"
                && second == "Still thinking."
        ));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn calls_are_placed_by_when_they_started_whatever_their_ids() {
        use swage_storage::model::{NewToolCall, NewTurn};
        use swage_storage::store::{ToolCallStore, TurnStore};

        let (service, storage, session_id) = service_with_conversation().await;
        let root = service
            .get_conversation(session_id)
            .await
            .unwrap()
            .root_thread_id;
        let new_turn = || NewTurn {
            thread_id: root,
            agent_id: "gateway".into(),
            state: TurnState::Processing,
            user_input: Some("investigate".into()),
            parent_turn_id: None,
        };
        // Calls are recorded by provider round and position; a nested call is
        // recorded under round 0 by its own counter, whatever round its
        // parent ran in.
        let call = |turn_id, id: &str, parent: Option<&str>, n: i32, provider_round| NewToolCall {
            turn_id,
            agent_id: "gateway".into(),
            call_id: id.into(),
            tool: "lookup".into(),
            arguments: format!("{{\"n\":{n}}}"),
            result: None,
            model_result: None,
            execution: None,
            status: None,
            duration_ms: None,
            truncated: false,
            total_bytes: None,
            provider_round,
            position: if parent.is_some() { 0 } else { n },
            parent_call_id: parent.map(str::to_owned),
            display_summary: None,
        };
        let message = |turn_id, role, text: &str, position| NewMessage {
            thread_id: root,
            attachments: vec![],
            turn_id: Some(turn_id),
            role,
            origin: if role == Role::Assistant {
                swage_storage::MessageOrigin::Assistant
            } else {
                swage_storage::MessageOrigin::User
            },
            delivered: false,
            content: text.into(),
            position,
            agent_id: "gateway".into(),
        };

        // A turn that reuses a call id across two replies, nests a call
        // under the later one, and starts a call after its last reply.
        let turn = storage.create_turn(new_turn()).await.unwrap();
        storage
            .create_message(message(turn.id, Role::User, "investigate", 0))
            .await
            .unwrap();
        storage
            .create_tool_call(call(turn.id, "same", None, 0, 0))
            .await
            .unwrap();
        storage
            .create_message(message(turn.id, Role::Assistant, "first reply", 1))
            .await
            .unwrap();
        storage
            .create_tool_call(call(turn.id, "same", None, 1, 1))
            .await
            .unwrap();
        storage
            .create_tool_call(call(turn.id, "nested", Some("same"), 2, 0))
            .await
            .unwrap();
        storage
            .create_message(message(turn.id, Role::Assistant, "second reply", 2))
            .await
            .unwrap();
        storage
            .create_tool_call(call(turn.id, "late", None, 3, 2))
            .await
            .unwrap();
        storage
            .update_turn_state(turn.id, TurnState::Cancelled)
            .await
            .unwrap();
        // A turn that ended with no reply.
        let replyless = storage.create_turn(new_turn()).await.unwrap();
        storage
            .create_message(message(replyless.id, Role::User, "again", 3))
            .await
            .unwrap();
        storage
            .create_tool_call(call(replyless.id, "orphan", None, 0, 0))
            .await
            .unwrap();
        storage
            .update_turn_state(replyless.id, TurnState::Failed)
            .await
            .unwrap();

        let detail = service.get_conversation(session_id).await.unwrap();
        let calls = |message: &MessageView| {
            message
                .tool_calls()
                .map(|call| (call.call_id.clone(), call.arguments.to_string()))
                .collect::<Vec<_>>()
        };
        let placed = |id: &str, n: i32| (id.to_owned(), format!("{{\"n\":{n}}}"));
        assert_eq!(detail.messages.len(), 4);
        assert!(calls(&detail.messages[0]).is_empty());
        assert_eq!(calls(&detail.messages[1]), [placed("same", 0)]);
        assert_eq!(
            calls(&detail.messages[2]),
            [placed("same", 1), placed("nested", 2), placed("late", 3)]
        );
        assert_eq!(calls(&detail.messages[3]), [placed("orphan", 0)]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_branch_carries_its_lineage_state_and_preview_and_lands_in_the_audit_trail() {
        let (service, storage, session_id) = service_with_conversation().await;
        let root = service.get_conversation(session_id).await.expect("detail");
        let first = say(
            &storage,
            root.root_thread_id,
            Role::User,
            "  What about\nthe other  approach?",
            0,
        )
        .await;
        say(
            &storage,
            root.root_thread_id,
            Role::Assistant,
            "It also works.",
            1,
        )
        .await;

        let branch = service
            .create_branch(
                session_id,
                CreateConversationBranchRequest {
                    thread_id: root.root_thread_id,
                    from_message_id: first,
                    before: None,
                },
            )
            .await
            .expect("branch");
        assert_eq!(branch.parent_thread_id, root.root_thread_id);
        assert_eq!(branch.branched_from_message_id, first);
        assert_eq!(branch.state, "idle");
        assert_eq!(
            branch.branched_from_preview.as_deref(),
            Some("What about the other approach?")
        );

        let listed = service.list_branches(session_id).await.expect("list");
        assert_eq!(listed.branches.len(), 1);
        assert_eq!(listed.branches[0].child_thread_id, branch.child_thread_id);

        // The branch carries the ancestor message; the root view is untouched.
        let thread = service
            .get_thread_detail(branch.child_thread_id)
            .await
            .expect("thread");
        assert_eq!(thread.messages.len(), 1);
        assert_eq!(
            thread.messages[0].content,
            "  What about\nthe other  approach?"
        );
        assert_eq!(
            thread
                .branch
                .as_ref()
                .map(|lineage| lineage.parent_thread_id),
            Some(root.root_thread_id)
        );
        let root_again = service.get_conversation(session_id).await.expect("detail");
        assert_eq!(root_again.messages.len(), 2);
        assert!(
            root_again
                .messages
                .iter()
                .all(|message| message.thread_id == root.root_thread_id)
        );
        assert_eq!(root_again.messages[0].id, first);

        let events = storage
            .list_audit_events_by_session(session_id)
            .await
            .expect("audit");
        let branched = events
            .iter()
            .find(|event| event.event_kind == "thread_branched")
            .expect("thread_branched event");
        assert_eq!(branched.entity_id, branch.child_thread_id.to_string());
        assert_eq!(
            branched.metadata["parent_thread_id"],
            serde_json::json!(root.root_thread_id)
        );
        assert_eq!(
            branched.metadata["branched_from_message_id"],
            serde_json::json!(first)
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn abandoning_a_branch_is_terminal_recorded_and_refused_for_the_root() {
        let (service, storage, session_id) = service_with_conversation().await;
        let root = service.get_conversation(session_id).await.expect("detail");
        let first = say(&storage, root.root_thread_id, Role::User, "hello", 0).await;
        let branch = service
            .create_branch(
                session_id,
                CreateConversationBranchRequest {
                    thread_id: root.root_thread_id,
                    from_message_id: first,
                    before: None,
                },
            )
            .await
            .expect("branch");

        let abandoned = service
            .abandon_thread(branch.child_thread_id)
            .await
            .expect("abandon");
        assert_eq!(abandoned.state, "abandoned");
        assert_eq!(
            abandoned
                .branch
                .as_ref()
                .map(|lineage| lineage.state.as_str()),
            Some("abandoned")
        );
        let listed = service.list_branches(session_id).await.expect("list");
        assert_eq!(listed.branches[0].state, "abandoned");
        assert_eq!(
            ThreadStore::get(storage.as_ref(), branch.child_thread_id)
                .await
                .expect("thread")
                .expect("exists")
                .state,
            ThreadState::Abandoned
        );

        let events = storage
            .list_audit_events_by_session(session_id)
            .await
            .expect("audit");
        assert!(
            events
                .iter()
                .any(|event| event.event_kind == "thread_abandoned"
                    && event.entity_id == branch.child_thread_id.to_string())
        );

        // Abandoning again is a conflict (terminal state), and the root is
        // not a branch at all.
        assert!(matches!(
            service.abandon_thread(branch.child_thread_id).await,
            Err(GatewayError::Storage(StorageError::ConstraintViolation(_)))
        ));
        assert!(matches!(
            service.abandon_thread(root.root_thread_id).await,
            Err(GatewayError::ValidationError(_))
        ));

        // An abandoned branch takes no further turns.
        let refused = crate::thread_selection::resolve_thread_for_session(
            storage.as_ref(),
            session_id,
            Some(branch.child_thread_id),
        )
        .await;
        assert!(
            matches!(refused, Err(GatewayError::ValidationError(message)) if message.contains("abandoned"))
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn branch_previews_mask_before_flattening_or_cutting_the_message() {
        let (service, storage, session) = service_with_conversation().await;
        let root = service
            .get_conversation(session)
            .await
            .unwrap()
            .root_thread_id;
        let text = format!("Public hidden\nphrase {} private-ending", "x".repeat(44));
        let first = say(&storage, root, Role::User, &text, 0).await;
        let child = branch_at(&service, session, first).await;
        service
            .storage
            .registered_secret_values()
            .replace(vec!["hidden\nphrase".into(), "private-ending".into()]);
        let list = service.list_branches(session).await.unwrap();
        let thread = service.get_thread_detail(child).await.unwrap();
        for branch in [&list.branches[0], thread.branch.as_ref().unwrap()] {
            let preview = branch.branched_from_preview.as_deref().unwrap();
            assert!(preview.starts_with("Public "));
            assert!(!preview.contains("hidden") && !preview.contains("priv"));
        }
    }

    async fn branch_at(service: &ConversationService, session_id: Uuid, message: Uuid) -> Uuid {
        let root = service.get_conversation(session_id).await.expect("detail");
        service
            .create_branch(
                session_id,
                CreateConversationBranchRequest {
                    thread_id: root.root_thread_id,
                    from_message_id: message,
                    before: None,
                },
            )
            .await
            .expect("branch")
            .child_thread_id
    }

    async fn most_recent(service: &ConversationService, session_id: Uuid) -> Uuid {
        service
            .get_conversation(session_id)
            .await
            .expect("detail")
            .most_recent_thread_id
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_conversation_names_the_thread_something_last_happened_on() {
        let (service, storage, session_id) = service_with_conversation().await;
        let root = service
            .get_conversation(session_id)
            .await
            .expect("detail")
            .root_thread_id;
        assert_eq!(most_recent(&service, session_id).await, root);

        let first = say(&storage, root, Role::User, "one way", 0).await;
        say(&storage, root, Role::Assistant, "done that way", 1).await;
        assert_eq!(most_recent(&service, session_id).await, root);

        // A branch carries copies of older messages, and is the newest
        // thing in the conversation from the moment it is made.
        let branch = branch_at(&service, session_id, first).await;
        assert_eq!(most_recent(&service, session_id).await, branch);

        say(&storage, root, Role::User, "back on the first line", 2).await;
        assert_eq!(most_recent(&service, session_id).await, root);

        say(&storage, branch, Role::User, "another way", 1).await;
        assert_eq!(most_recent(&service, session_id).await, branch);

        // The detail's messages stay the root's, whichever thread it names.
        let detail = service.get_conversation(session_id).await.expect("detail");
        assert!(
            detail
                .messages
                .iter()
                .all(|message| message.thread_id == root)
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_turn_started_or_ended_on_a_thread_is_activity_there() {
        use swage_storage::model::NewTurn;
        use swage_storage::store::TurnStore;

        let (service, storage, session_id) = service_with_conversation().await;
        let root = service
            .get_conversation(session_id)
            .await
            .expect("detail")
            .root_thread_id;
        let first = say(&storage, root, Role::User, "ask", 0).await;
        let older = branch_at(&service, session_id, first).await;
        let newer = branch_at(&service, session_id, first).await;
        assert_eq!(most_recent(&service, session_id).await, newer);

        let turn = storage
            .create_turn(NewTurn {
                thread_id: older,
                agent_id: "gateway".into(),
                state: TurnState::Processing,
                user_input: Some("ask again".into()),
                parent_turn_id: None,
            })
            .await
            .unwrap();
        assert_eq!(most_recent(&service, session_id).await, older);

        say(&storage, newer, Role::User, "meanwhile", 1).await;
        assert_eq!(most_recent(&service, session_id).await, newer);

        storage
            .update_turn_state(turn.id, TurnState::Completed)
            .await
            .unwrap();
        assert_eq!(most_recent(&service, session_id).await, older);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_branch_set_aside_is_never_the_thread_a_conversation_opens_on() {
        let (service, storage, session_id) = service_with_conversation().await;
        let root = service
            .get_conversation(session_id)
            .await
            .expect("detail")
            .root_thread_id;
        let first = say(&storage, root, Role::User, "ask", 0).await;
        let kept = branch_at(&service, session_id, first).await;
        let set_aside = branch_at(&service, session_id, first).await;
        say(&storage, set_aside, Role::User, "a dead end", 1).await;
        assert_eq!(most_recent(&service, session_id).await, set_aside);

        service.abandon_thread(set_aside).await.expect("abandon");
        // The newest of what is left, which here is the other branch.
        assert_eq!(most_recent(&service, session_id).await, kept);

        service.abandon_thread(kept).await.expect("abandon");
        assert_eq!(most_recent(&service, session_id).await, root);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_send_that_names_no_thread_goes_to_the_root_whatever_is_newest() {
        let (service, storage, session_id) = service_with_conversation().await;
        let root = service
            .get_conversation(session_id)
            .await
            .expect("detail")
            .root_thread_id;
        let first = say(&storage, root, Role::User, "ask", 0).await;
        let branch = branch_at(&service, session_id, first).await;
        say(&storage, branch, Role::User, "tried here", 1).await;
        assert_eq!(most_recent(&service, session_id).await, branch);

        let target =
            crate::thread_selection::resolve_thread_for_session(storage.as_ref(), session_id, None)
                .await
                .expect("thread");
        assert_eq!(target.id, root);
    }
}
