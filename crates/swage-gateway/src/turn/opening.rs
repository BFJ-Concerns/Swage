//! What a turn's requests open with, ahead of the conversation.
//!
//! A provider serves a request from its prompt cache as far as the request
//! repeats the one before it, reading the tools' definitions first, then the
//! system text, then the messages. So a conversation goes on opening as its
//! first turn did, and what has changed since is told once, on the message
//! of the turn that finds it, where later requests repeat it
//! (`swage_context::opening`).
//!
//! Three things open a conversation afresh, each where nothing would have
//! been served anyway or no other place will do: another model answering, a
//! tool added or altered, since a model can be offered a tool only in the
//! list ahead of everything, and a summary taking the place of the earlier
//! conversation, which takes with it what was told there. A tool withdrawn
//! stays in the list and is refused if called.
//!
//! The operator's memory is read afresh for each turn, and so is the text of
//! any element that says it is built for the turn
//! (`ContextElement::opening_text`).
//!
//! The ordinary turn and the delegated turn both settle their opening here.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use swage_agent::compaction::StandingChanges;
use swage_context::element::ContextElement;
use swage_context::history::HistoryElement;
use swage_context::opening::{
    KeptElement, OpeningChange, TOOLS, Told, change_note, changes, noted, restated,
};
use swage_context::report::{AssemblyOutput, AssemblyReport};
use swage_context::skills::{SKILLS_ELEMENT, activation_result_in, part_text_in};
use swage_core::secret_masking::{REDACTED_SECRET, mask_record_text};
use swage_core::{ChatMessage, ContentPart, ToolReplayPart};
use swage_protocol::client::context::{OpeningAccount, OpeningReason};
use swage_storage::TurnOpeningRecord;
use uuid::Uuid;

use super::context_selection::TurnAssembler;
use super::history::RebuiltHistory;
use crate::experimentation::LOCATION_CONTEXT_OPENING;
use crate::state::AppState;

/// How a conversation's opening is made, the authored default first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum OpeningPolicy {
    KeptAsFirstSent,
    BuiltEachTurn,
}

pub(super) async fn select_policy(
    state: &AppState,
    config: &swage_config::model::ExperimentationConfig,
    session_id: Uuid,
    turn_id: Uuid,
) -> Result<OpeningPolicy, crate::experimentation::VariantSelectionError> {
    crate::experimentation::select_session_value(
        state,
        config,
        LOCATION_CONTEXT_OPENING,
        crate::experimentation::only_once_configured(
            config,
            LOCATION_CONTEXT_OPENING,
            &[
                ("kept-as-first-sent", OpeningPolicy::KeptAsFirstSent),
                ("built-each-turn", OpeningPolicy::BuiltEachTurn),
            ],
        ),
        session_id,
        Some(turn_id),
    )
    .await
}

/// An opening as it was sent, as its turn's record holds it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct SentOpening {
    /// Whose prompt cache holds it: the provider's id and its model's.
    model: [String; 2],
    elements: Vec<KeptElement>,
    /// Which of the elements the turn's assembly left out. The model was sent
    /// nothing of one, so a later turn gives its assembly the element as it
    /// is then, and tells of no change to it.
    left_out: BTreeSet<String>,
    /// The digest of each tool's definition, by the tool's name.
    tools: BTreeMap<String, String>,
}

/// The opening a conversation stands on, with what its turns have told since.
pub(super) struct StandingOpening {
    /// The turn that first sent it.
    pub opened_by: Uuid,
    opened_for: OpeningReason,
    sent: SentOpening,
    told: Vec<OpeningChange>,
    /// What each turn since told, in its words.
    pub notes: Vec<(Uuid, String)>,
}

/// The opening the conversation stands on; `None` where it has none yet, or
/// its record cannot be read, and the turn opens afresh.
pub(super) async fn standing_opening(
    state: &AppState,
    thread_id: Uuid,
) -> Result<Option<StandingOpening>, swage_core::StorageError> {
    let mut records = state.storage.standing_turn_openings(thread_id).await?;
    if records.is_empty() {
        return Ok(None);
    }
    let read = |record: &TurnOpeningRecord| -> Option<(SentOpening, OpeningReason)> {
        let sent = serde_json::from_value(record.opening.clone()?).ok()?;
        let reason = serde_json::from_value(record.opened_for.clone()?.into()).ok()?;
        Some((sent, reason))
    };
    let opened_by = records[0].turn_id;
    let Some((sent, opened_for)) = read(&records[0]) else {
        tracing::warn!(%thread_id, turn_id = %opened_by, "the conversation's opening could not be read back; it opens afresh");
        return Ok(None);
    };
    let mut told = Vec::new();
    let mut notes = Vec::new();
    for record in &mut records {
        match serde_json::from_value::<Vec<OpeningChange>>(record.changes.take()) {
            Ok(changes) => told.extend(changes),
            Err(error) => {
                tracing::warn!(%error, turn_id = %record.turn_id, "what a turn told of its opening could not be read back; the conversation opens afresh");
                return Ok(None);
            }
        }
        if let Some(text) = record.told_text.take() {
            notes.push((record.turn_id, text));
        }
    }
    Ok(Some(StandingOpening {
        opened_by,
        opened_for,
        sent,
        told,
        notes,
    }))
}

/// What a turn brings to its opening.
pub(super) struct OpeningTurn<'a> {
    pub turn_id: Uuid,
    pub policy: OpeningPolicy,
    pub config: &'a swage_config::ResolvedConfig,
    pub variables: &'a BTreeMap<String, String>,
    /// What offers the turn its tools; `None` for a turn that has none.
    pub dispatcher: Option<&'a crate::tool::ToolDispatcher>,
}

/// What a turn sends ahead of its conversation, and the conversation.
pub(super) struct SettledOpening {
    turn_id: Uuid,
    /// What the turn assembles.
    pub elements: Vec<Box<dyn ContextElement>>,
    /// What a successor is made from, should a summary take the place of the
    /// earlier conversation.
    pub successor: Vec<Box<dyn ContextElement>>,
    /// The definitions to send where they are not the offered tools' own.
    pub definitions: Option<Vec<serde_json::Value>>,
    account: Option<OpeningAccount>,
    /// What the turn tells, and the words it does so in.
    tells: Option<(Vec<OpeningChange>, String)>,
    /// The turn's opening were it to open afresh, with the definitions of
    /// its tools.
    afresh: Option<(SentOpening, Vec<(String, serde_json::Value)>)>,
    /// What the opening stands on, where an earlier turn first sent it.
    rests_on: Option<RestsOn>,
}

/// What must reach the model for the opening an earlier turn sent, with what
/// was told since, to say what holds now.
struct RestsOn {
    /// The elements of the opening, by whether its assembly left them out.
    left_out: BTreeMap<String, bool>,
    /// The notes that told of changes.
    notes: Vec<String>,
    /// The skills whose instructions are the result of a call.
    skill_results: Vec<OpeningChange>,
    /// What to tell in place of all of these, should the runtime cut the
    /// conversation that carries them.
    standing_note: StandingNote,
    /// Whether an element was told of that the opening did not have, so that
    /// the assembly has had no chance to leave it out.
    told_of_another_element: bool,
    /// Whether what the turn would open with afresh is what it sends.
    as_it_stands: bool,
}

/// All that differs from the opening a conversation stands on, in the words
/// that tell of it; `None` where nothing does any more.
struct StandingNote(Option<String>);

impl StandingChanges for StandingNote {
    fn restate(&self, messages: &mut [ChatMessage], on: usize) {
        restated(messages, on, self.0.as_deref());
    }
}

/// Each part of `elements` with every registered secret masked, as a record
/// of it holds it.
fn masked(elements: &[KeptElement], values: &[String]) -> Vec<KeptElement> {
    let mut masked = elements.to_vec();
    for element in &mut masked {
        let parts = element.parts.iter_mut().map(|part| &mut part.text);
        for text in parts.chain(&mut element.unfilled) {
            mask_record_text(text, values);
        }
    }
    masked
}

/// The text of one of an element's parts, or with no `key` the whole as its
/// author wrote it.
fn text_of<'a>(elements: &'a [KeptElement], element: &str, key: Option<&str>) -> Option<&'a str> {
    let kept = elements.iter().find(|kept| kept.name == element)?;
    match key {
        Some(key) => {
            let part = kept.parts.iter().find(|part| part.key == key)?;
            Some(&part.text)
        }
        None => kept.unfilled.as_deref(),
    }
}

impl StandingOpening {
    /// Put back what the record masks, from what the turn says now. `false`
    /// where a masked part has changed since, so the bytes the model was sent
    /// are held nowhere.
    fn unmask(&mut self, now: &[KeptElement], values: &[String]) -> bool {
        let masked_now = masked(now, values);
        let restore = |element: &str, key: Option<&str>, text: &mut String| {
            if !text.contains(REDACTED_SECRET) {
                return true;
            }
            let same = text_of(&masked_now, element, key)
                .is_some_and(|now| now.trim_end() == text.trim_end());
            if same && let Some(now) = text_of(now, element, key) {
                *text = now.to_owned();
            }
            same
        };
        let mut whole = true;
        let left_out = &self.sent.left_out;
        for element in &mut self.sent.elements {
            if left_out.contains(&element.name) {
                continue;
            }
            let name = element.name.clone();
            for part in &mut element.parts {
                whole &= restore(&name, Some(&part.key), &mut part.text);
            }
            if let Some(text) = &mut element.unfilled {
                whole &= restore(&name, None, text);
            }
        }
        // A change that was told stands in the conversation masked or not, so
        // one that cannot be put back is only told again.
        for change in &mut self.told {
            if let Some(text) = &mut change.text {
                restore(&change.element, Some(&change.key), text);
            }
        }
        whole
    }

    /// Those of `elements` the opening's assembly did not leave out.
    fn not_left_out(&self, elements: &[KeptElement]) -> Vec<KeptElement> {
        elements
            .iter()
            .filter(|element| !self.sent.left_out.contains(&element.name))
            .cloned()
            .collect()
    }

    /// All that differs from the opening where the turn says `now` and offers
    /// `tools`, as one note; whatever the conversation told on the way to it.
    fn restated(
        &self,
        now: &[KeptElement],
        tools: &BTreeMap<String, (String, serde_json::Value)>,
    ) -> StandingNote {
        let opening = Told::by_opening(&self.not_left_out(&self.sent.elements));
        let mut changed = changes(&opening, &self.not_left_out(now));
        let withdrawn = self
            .sent
            .tools
            .keys()
            .filter(|name| !tools.contains_key(*name));
        changed.extend(withdrawn.map(|name| tool_change(name, false)));
        StandingNote(change_note(&changed))
    }

    /// What the model has been told, the skills loaded in the conversation
    /// included: their instructions were a call's result.
    fn known(&self, history: &[ChatMessage]) -> Told {
        let mut told = Told::by_opening(&self.not_left_out(&self.sent.elements));
        for change in &self.told {
            told.change(change.clone());
        }
        for result in history
            .iter()
            .filter_map(ChatMessage::tool_replay)
            .flatten()
            .filter_map(|part| match part {
                ToolReplayPart::ToolResult { content, .. } => activation_result_in(content),
                _ => None,
            })
        {
            let name = result["name"].as_str().unwrap_or_default();
            // Nothing is told of a part the assembly leaves out, so a skill
            // loaded beside it is not one that has gone.
            if !self.sent.left_out.contains(SKILLS_ELEMENT)
                && told.part(SKILLS_ELEMENT, name).is_none()
            {
                told.change(OpeningChange {
                    element: SKILLS_ELEMENT.into(),
                    key: name.to_owned(),
                    label: format!("The skill {name}"),
                    text: Some(String::new()),
                    earlier: None,
                });
            }
        }
        told
    }
}

/// The definitions this opening sends where the turn offers `now`, and the
/// tools whose standing has changed since the model was last told. `None`
/// where a tool was added or altered, or a withdrawn one's definition is no
/// longer held.
async fn tools_as_sent(
    state: &AppState,
    standing: &StandingOpening,
    told: &Told,
    now: &BTreeMap<String, (String, serde_json::Value)>,
) -> Result<Option<(Vec<serde_json::Value>, Vec<OpeningChange>)>, swage_core::StorageError> {
    let sent = &standing.sent.tools;
    if now
        .iter()
        .any(|(name, (digest, _))| sent.get(name) != Some(digest))
    {
        return Ok(None);
    }
    let withdrawn: Vec<String> = sent
        .iter()
        .filter(|(name, _)| !now.contains_key(*name))
        .map(|(_, digest)| digest.clone())
        .collect();
    let mut held = HashMap::new();
    if !withdrawn.is_empty() {
        held = state.storage.sent_tool_definitions(&withdrawn).await?;
        held.retain(|digest, definition| definition_digest(definition) == *digest);
        if held.len() < withdrawn.iter().collect::<BTreeSet<_>>().len() {
            return Ok(None);
        }
    }
    let mut definitions = Vec::new();
    let mut changes = Vec::new();
    for (name, digest) in sent {
        let offered = now.get(name).map(|(_, definition)| definition);
        let was_offered = told.part(TOOLS, name) != Some(None);
        if offered.is_some() != was_offered {
            changes.push(tool_change(name, offered.is_some()));
        }
        definitions.extend(offered.or_else(|| held.get(digest)).cloned());
    }
    Ok(Some((definitions, changes)))
}

/// That the tool `name` can be called again, or no longer.
fn tool_change(name: &str, offered: bool) -> OpeningChange {
    OpeningChange {
        element: TOOLS.into(),
        key: name.to_owned(),
        label: name.to_owned(),
        text: offered.then(String::new),
        earlier: None,
    }
}

/// Each tool the turn offers, by name, with its definition and that one's
/// digest, for a request that also lists the tools `also_listed` names.
fn offered_tools(
    turn: &OpeningTurn<'_>,
    also_listed: impl Fn(&str) -> bool,
) -> BTreeMap<String, (String, serde_json::Value)> {
    turn.dispatcher
        .map(|dispatcher| dispatcher.definitions_beside(also_listed))
        .unwrap_or_default()
        .into_iter()
        .map(|definition| {
            let name = definition["name"].as_str().unwrap_or_default().to_owned();
            (name, (definition_digest(&definition), definition))
        })
        .collect()
}

fn definition_digest(definition: &serde_json::Value) -> String {
    swage_core::replay_digest(&definition.to_string())
}

/// Settle what the turn opens with: what the conversation stands on, with
/// the changes since told on the turn's message, or `elements` afresh.
/// `elements` are the turn's own, without its conversation.
pub(super) async fn settle(
    state: &AppState,
    turn: OpeningTurn<'_>,
    standing: Option<StandingOpening>,
    elements: Vec<Arc<dyn ContextElement>>,
    history: RebuiltHistory,
) -> Result<SettledOpening, swage_core::StorageError> {
    let RebuiltHistory {
        messages,
        under_opening,
        tell_on,
    } = history;
    if turn.policy == OpeningPolicy::BuiltEachTurn {
        return Ok(SettledOpening {
            turn_id: turn.turn_id,
            elements: with_history(&[], &elements, messages.clone()),
            successor: with_history(&[], &elements, messages),
            definitions: None,
            account: None,
            tells: None,
            afresh: None,
            rests_on: None,
        });
    }

    let now: Vec<KeptElement> = elements
        .iter()
        .filter_map(|element| KeptElement::of(element.as_ref(), turn.variables))
        .collect();
    let elements: Vec<Arc<dyn ContextElement>> = elements
        .into_iter()
        .filter(|element| KeptElement::of(element.as_ref(), turn.variables).is_none())
        .collect();
    let tools = offered_tools(&turn, |_| false);
    let afresh = SentOpening {
        model: turn
            .config
            .models
            .default_model()
            .map(|model| [model.provider_id.clone(), model.model_id.clone()])
            .unwrap_or_default(),
        elements: now.clone(),
        left_out: BTreeSet::new(),
        tools: tools
            .iter()
            .map(|(name, (digest, _))| (name.clone(), digest.clone()))
            .collect(),
    };
    let all_definitions = || tools.values().cloned().collect::<Vec<_>>();

    let kept = match standing {
        None => Err(OpeningReason::First),
        Some(standing) if standing.sent.model != afresh.model => Err(OpeningReason::Model),
        Some(mut standing) => {
            let values = super::provider_record::known_secret_values(state)
                .await
                .unwrap_or_default();
            let sent_history = under_opening.as_deref().unwrap_or(&messages);
            if standing.unmask(&now, &values) {
                let told = standing.known(sent_history);
                let beside = offered_tools(&turn, |name| standing.sent.tools.contains_key(name));
                match tools_as_sent(state, &standing, &told, &beside).await? {
                    Some((definitions, tool_changes)) => {
                        let carried_now = standing.not_left_out(&now);
                        // A skill loaded in the conversation is told again
                        // only where its call's answer is not what it says.
                        let (skill_results, mut changed): (Vec<_>, Vec<_>) =
                            changes(&told, &carried_now)
                                .into_iter()
                                .partition(|change| {
                                    change.element == SKILLS_ELEMENT
                                        && !standing.told.iter().any(|told| {
                                            told.element == change.element && told.key == change.key
                                        })
                                        && carried(change, sent_history)
                                });
                        changed.extend(tool_changes);
                        if changed.is_empty() || tell_on.is_some() {
                            Ok((standing, definitions, changed, skill_results))
                        } else {
                            Err(OpeningReason::Unrecoverable)
                        }
                    }
                    None => Err(OpeningReason::Tools),
                }
            } else {
                Err(OpeningReason::Unrecoverable)
            }
        }
    };

    let successor = with_history(&now, &elements, messages.clone());
    let afresh_record = Some((afresh.clone(), all_definitions()));
    match kept {
        Err(reason) => Ok(SettledOpening {
            turn_id: turn.turn_id,
            elements: with_history(&now, &elements, messages),
            successor,
            definitions: None,
            account: Some(OpeningAccount {
                first_sent_by: turn.turn_id,
                opened_for: reason,
                told: Vec::new(),
            }),
            tells: None,
            afresh: afresh_record,
            rests_on: None,
        }),
        Ok((standing, definitions, changed, skill_results)) => {
            let mut conversation = under_opening.unwrap_or(messages);
            let note = change_note(&changed);
            if let (Some(note), Some(index)) = (&note, tell_on) {
                conversation[index] = noted(conversation[index].clone(), note);
            }
            let withdrawn = definitions.len() > tools.len();
            let standing_note = standing.restated(&now, &tools);
            let StandingOpening {
                opened_by,
                opened_for,
                sent,
                told,
                notes,
            } = standing;
            let rests_on = RestsOn {
                as_it_stands: sent == afresh && told.is_empty() && changed.is_empty(),
                told_of_another_element: told.iter().chain(&changed).any(|change| {
                    change.element != TOOLS
                        && !sent.elements.iter().any(|sent| sent.name == change.element)
                }),
                notes: notes
                    .into_iter()
                    .map(|(_, note)| note)
                    .chain(note.clone())
                    .collect(),
                skill_results,
                standing_note,
                left_out: sent
                    .elements
                    .iter()
                    .map(|element| (element.name.clone(), sent.left_out.contains(&element.name)))
                    .collect(),
            };
            let given: Vec<KeptElement> = sent
                .elements
                .into_iter()
                .filter_map(|element| match sent.left_out.contains(&element.name) {
                    true => now.iter().find(|now| now.name == element.name).cloned(),
                    false => Some(element),
                })
                .collect();
            Ok(SettledOpening {
                turn_id: turn.turn_id,
                elements: with_history(&given, &elements, conversation),
                successor,
                definitions: withdrawn.then_some(definitions),
                account: Some(OpeningAccount {
                    first_sent_by: opened_by,
                    opened_for,
                    told: changed.iter().map(|change| change.label.clone()).collect(),
                }),
                tells: note.map(|note| (changed, note)),
                afresh: afresh_record,
                rests_on: Some(rests_on),
            })
        }
    }
}

/// `kept`, then those of `others` not among them, then the conversation.
fn with_history(
    kept: &[KeptElement],
    others: &[Arc<dyn ContextElement>],
    history: Vec<ChatMessage>,
) -> Vec<Box<dyn ContextElement>> {
    let mut elements: Vec<Box<dyn ContextElement>> = Vec::new();
    for element in kept {
        elements.push(Box::new(element.clone()));
    }
    for element in others {
        if !kept.iter().any(|kept| kept.name == element.name()) {
            elements.push(Box::new(Arc::clone(element)));
        }
    }
    elements.push(Box::new(HistoryElement::new(history)));
    elements
}

/// Whether a call's result in `history` holds the instructions `change`
/// would tell.
fn carried(change: &OpeningChange, history: &[ChatMessage]) -> bool {
    let Some(text) = &change.text else {
        return false;
    };
    history
        .iter()
        .filter_map(ChatMessage::tool_replay)
        .flatten()
        .any(|part| match part {
            ToolReplayPart::ToolResult { content, .. } => activation_result_in(content)
                .filter(|result| result["name"].as_str() == Some(change.key.as_str()))
                .and_then(|result| part_text_in(&result))
                .is_some_and(|given| given.trim_end() == text.trim_end()),
            _ => false,
        })
}

fn opened(turn_id: Uuid, reason: OpeningReason, sent: &SentOpening) -> TurnOpeningRecord {
    TurnOpeningRecord {
        turn_id,
        opening: Some(serde_json::to_value(sent).expect("an opening is JSON")),
        opened_for: serde_json::to_value(reason)
            .ok()
            .and_then(|reason| reason.as_str().map(str::to_owned)),
        changes: serde_json::json!([]),
        told_text: None,
    }
}

/// What a settled opening leaves the turn once its context is assembled.
pub(super) struct SentTurnOpening {
    /// The definitions to send where they are not the offered tools' own.
    pub definitions: Option<Vec<serde_json::Value>>,
    pub account: Option<OpeningAccount>,
    /// What the runtime restates should it compact the conversation, where
    /// the turn opens as an earlier one did.
    pub standing_changes: Option<Arc<dyn StandingChanges>>,
}

impl SettledOpening {
    /// Assemble the turn. Where what an earlier turn's opening rests on does
    /// not reach the model, the turn opens afresh.
    pub(super) async fn assemble(
        &mut self,
        program: &mut dyn TurnAssembler,
    ) -> Result<AssemblyOutput, String> {
        let output = program.assemble(&self.elements).await?;
        let reason = self
            .rests_on
            .as_ref()
            .and_then(|rests_on| rests_on.missing_from(&output, program.carries_every_element()));
        let Some(reason) = reason else {
            return Ok(output);
        };
        self.open_afresh(reason);
        program.assemble(&self.successor).await
    }

    fn open_afresh(&mut self, reason: OpeningReason) {
        self.definitions = None;
        self.tells = None;
        self.rests_on = None;
        self.account = Some(OpeningAccount {
            first_sent_by: self.turn_id,
            opened_for: reason,
            told: Vec::new(),
        });
    }

    /// Record what the turn is about to open with or tell, before it is
    /// sent, as `report` accounts for it. Where a summary took the place of
    /// the earlier conversation (`succeeded`) the turn runs on `successor`,
    /// so it opens afresh.
    pub(super) async fn record(
        mut self,
        state: &AppState,
        succeeded: bool,
        report: &AssemblyReport,
    ) -> Result<SentTurnOpening, swage_core::StorageError> {
        if succeeded
            && let Some(rests_on) = &self.rests_on
            && !rests_on.as_it_stands
        {
            self.open_afresh(OpeningReason::Compaction);
        }
        let opened_for = self
            .account
            .as_ref()
            .filter(|account| account.first_sent_by == self.turn_id)
            .map(|account| account.opened_for);
        if let Some(reason) = opened_for
            && let Some((mut sent, definitions)) = self.afresh
        {
            sent.left_out = sent
                .elements
                .iter()
                .map(|element| element.name.clone())
                .filter(|name| is_left_out(name, report))
                .collect();
            state
                .storage
                .record_turn_opening(opened(self.turn_id, reason, &sent), definitions)
                .await?;
        } else if let Some((changes, note)) = self.tells {
            let record = TurnOpeningRecord {
                turn_id: self.turn_id,
                opening: None,
                opened_for: None,
                changes: serde_json::to_value(&changes).expect("a change is JSON"),
                told_text: Some(note),
            };
            state
                .storage
                .record_turn_opening(record, Vec::new())
                .await?;
        }
        Ok(SentTurnOpening {
            definitions: self.definitions,
            account: self.account,
            standing_changes: self
                .rests_on
                .filter(|_| !succeeded)
                .map(|rests_on| Arc::new(rests_on.standing_note) as Arc<dyn StandingChanges>),
        })
    }
}

/// Whether the assembly `report` accounts for left the element out.
fn is_left_out(name: &str, report: &AssemblyReport) -> bool {
    report
        .declared_omissions
        .iter()
        .any(|omission| omission.element == name)
        || !report.elements.iter().any(|element| element.name == name)
}

impl RestsOn {
    /// Why the turn cannot go on opening as an earlier one did, where
    /// `output` does not carry what that needs.
    fn missing_from(
        &self,
        output: &AssemblyOutput,
        carries_every_element: bool,
    ) -> Option<OpeningReason> {
        if self.told_of_another_element && !carries_every_element
            || self.left_out.iter().any(|(name, &left_out)| {
                !left_out && is_left_out(name, &output.report)
                    || left_out
                        && output
                            .report
                            .elements
                            .iter()
                            .any(|element| element.name == *name)
            })
        {
            return Some(OpeningReason::Assembly);
        }
        let holds = |note: &String| {
            output.messages.iter().any(|message| {
                message.content().iter().any(
                    |part| matches!(part, ContentPart::Text { text } if text.contains(note.as_str())),
                )
            })
        };
        let reaches_the_model = self.notes.iter().all(holds)
            && self
                .skill_results
                .iter()
                .all(|skill| carried(skill, &output.messages));
        (!reaches_the_model).then_some(OpeningReason::Compaction)
    }
}

#[cfg(test)]
mod tests;
