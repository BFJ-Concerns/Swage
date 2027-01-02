//! What a turn's requests open with, ahead of the conversation.
//!
//! A provider serves a request from its prompt cache as far as the request
//! repeats the one before it, reading the tools' definitions first, then the
//! system text, then the messages. So a conversation goes on opening as its
//! first turn did, and what has changed since is told once, on the message
//! of the turn that finds it, where later requests repeat it
//! (`swage_context::opening`).
//!
//! What was edited or added is told so. What a person has taken away is not:
//! a note asking the model to set a text aside sends the text again. So a
//! conversation opens afresh, once, where a folder or a reference its opening
//! or a note since drew on is no longer the agent's ([`lent`]), and where
//! either holds a value that is now stored as a secret.
//!
//! A program that keeps the conversation itself goes on in it only while the
//! records here say everything it was sent ahead of what was said, since
//! nothing else would tell that a part of it has to go. It is given its
//! instructions and tools anew at every turn, so it goes on through most
//! openings made afresh, as a new version of Swage makes one by altering a
//! tool. Such an opening keeps what the program still holds of the ones
//! before it, and tells it what no longer holds of anything it was told
//! ([`Outlasted`]).
//!
//! Three more things open a conversation afresh, each where nothing would
//! have been served anyway or no other place will do: another model
//! answering, a tool added or altered, since a model can be offered a tool
//! only in the list ahead of everything, and a summary taking the place of
//! the earlier conversation, which takes with it what was told there. A tool
//! withdrawn stays in the list and is refused if called.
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
use swage_context::materials::MaterialsElement;
use swage_context::opening::{
    KeptElement, OpeningChange, TOOLS, Told, change_note, changes, noted, restated,
};
use swage_context::report::{AssemblyOutput, AssemblyReport};
use swage_context::skills::{SKILLS_ELEMENT, activation_result_in, part_text_in, skill_label};
use swage_core::secret_masking::mask_record_text;
use swage_core::{ChatMessage, ContentPart, ToolReplayPart};
use swage_protocol::client::context::{OpeningAccount, OpeningReason};
use swage_storage::TurnOpeningRecord;
use uuid::Uuid;

use super::TrustedWorkspacePolicy;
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
    /// Whether what was sent held a value then stored as a secret. The record
    /// masks it, so nothing else in it says so.
    held_a_secret: bool,
    /// What was sent under the openings before this one that a program goes
    /// on holding in a conversation of its own.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    still_held: Vec<String>,
    /// The parts, by element and key, that such a program was told of there
    /// in the conversation itself, where only another note puts them right.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    told_before: BTreeSet<(String, String)>,
}

/// The opening a conversation stands on, with what its turns have told since.
pub(super) struct StandingOpening {
    /// The turn that first sent it.
    pub opened_by: Uuid,
    opened_for: OpeningReason,
    sent: SentOpening,
    /// What the turns since told, in the order they did, and the opening turn
    /// itself where it told anything.
    pub notes: Vec<ToldNote>,
    /// What the opening and the notes drew on of the person's ([`lent`]).
    lent: BTreeSet<String>,
}

/// What a turn told the model had changed.
pub(super) struct ToldNote {
    pub turn_id: Uuid,
    changes: Vec<OpeningChange>,
    /// The words it was told in.
    pub text: String,
}

/// The folders and references of the person's that a turn's instructions draw
/// on, the folders by path and the references by id. A folder that is not at
/// its path is still one the person gave.
pub(super) fn lent(
    folders: &TrustedWorkspacePolicy,
    references: Option<&MaterialsElement>,
) -> BTreeSet<String> {
    folders
        .active_workspace
        .iter()
        .chain(&folders.attachments)
        .filter(|folder| folder.is_trusted && folder.can_read)
        .map(|folder| &folder.path)
        .chain(folders.missing.iter().map(|folder| &folder.path))
        .map(|path| path.display().to_string())
        .chain(
            references
                .into_iter()
                .flat_map(MaterialsElement::ids)
                .map(str::to_owned),
        )
        .collect()
}

/// The opening the conversation stands on; `None` where it has none yet, or
/// its record cannot be read, and the turn opens afresh.
pub(super) async fn standing_opening(
    state: &AppState,
    thread_id: Uuid,
) -> Result<Option<StandingOpening>, swage_core::StorageError> {
    let records = state.storage.standing_turn_openings(thread_id).await?;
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
    let mut notes = Vec::new();
    let mut lent = BTreeSet::new();
    for record in records {
        lent.extend(record.lent);
        let Some(text) = record.told_text else {
            continue;
        };
        match serde_json::from_value(record.changes) {
            Ok(changes) => notes.push(ToldNote {
                turn_id: record.turn_id,
                changes,
                text,
            }),
            Err(error) => {
                tracing::warn!(%error, turn_id = %record.turn_id, "what a turn told of its opening could not be read back; the conversation opens afresh");
                return Ok(None);
            }
        }
    }
    Ok(Some(StandingOpening {
        opened_by,
        opened_for,
        sent,
        notes,
        lent,
    }))
}

/// What a turn brings to its opening.
pub(super) struct OpeningTurn<'a> {
    pub thread_id: Uuid,
    pub turn_id: Uuid,
    pub policy: OpeningPolicy,
    pub config: &'a swage_config::ResolvedConfig,
    pub variables: &'a BTreeMap<String, String>,
    /// What offers the turn its tools; `None` for a turn that has none.
    pub dispatcher: Option<&'a crate::tool::ToolDispatcher>,
    /// What the turn's instructions draw on of the person's ([`lent`]).
    pub lent: BTreeSet<String>,
}

/// The changes a turn tells the model of, and the words it does so in.
type Telling = (Vec<OpeningChange>, String);

/// What a turn tells as it opens afresh, and what it assembles.
type AfreshAgain = (Option<Telling>, Vec<Box<dyn ContextElement>>);

/// What a turn sends ahead of its conversation, and the conversation.
pub(super) struct SettledOpening {
    thread_id: Uuid,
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
    tells: Option<Telling>,
    /// What it tells instead should it come to open afresh. `successor`
    /// carries it.
    tells_afresh: Option<Telling>,
    lent: BTreeSet<String>,
    /// The turn's opening were it to open afresh, with the definitions of
    /// its tools.
    afresh: Option<(SentOpening, Vec<(String, serde_json::Value)>)>,
    /// What a program that keeps the conversation holds of what was sent
    /// before, where it goes on in it should the turn open afresh.
    outlasted: Option<Outlasted>,
    /// The turn opened afresh for a program that begins another conversation
    /// after all, where that differs.
    begins_again: Option<AfreshAgain>,
    /// What the opening stands on, where an earlier turn first sent it.
    rests_on: Option<RestsOn>,
}

/// What a program goes on holding once another opening takes the place of the
/// one a conversation stood on.
struct Outlasted {
    /// The elements that opening sent.
    elements: Vec<KeptElement>,
    /// The notes told since, and what was held before.
    texts: Vec<String>,
    /// The parts it has been told of in the conversation itself.
    told_of: BTreeSet<(String, String)>,
    /// Those of them that the new opening says otherwise than it was last
    /// told, which it has to be told.
    changed: Vec<OpeningChange>,
}

impl Outlasted {
    /// Whether a program can go on where the assembly leaves out the elements
    /// `left_out`: a part of one that it was told of would still stand.
    fn goes_with(&self, left_out: &BTreeSet<String>) -> bool {
        !self
            .told_of
            .iter()
            .any(|(element, _)| left_out.contains(element))
    }

    /// What of it the opening `sent` does not say itself.
    fn beside(self, sent: &SentOpening) -> Vec<String> {
        let says = |text: &String| {
            sent.elements
                .iter()
                .filter(|element| !sent.left_out.contains(&element.name))
                .any(|element| element_texts(element).any(|said| said == text))
        };
        let mut held: Vec<String> = self
            .elements
            .iter()
            .flat_map(element_texts)
            .filter(|text| !says(text))
            .cloned()
            .collect();
        for text in self.texts {
            if !held.contains(&text) {
                held.push(text);
            }
        }
        held
    }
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
struct StandingNote {
    now: Option<String>,
    /// The notes it takes the place of.
    told: Vec<String>,
}

impl StandingChanges for StandingNote {
    fn restate(&self, messages: &mut [ChatMessage], on: usize) {
        restated(messages, on, &self.told, self.now.as_deref());
    }
}

fn holds_a_secret(text: &str, values: &[String]) -> bool {
    mask_record_text(&mut text.to_owned(), values)
}

fn element_texts(element: &KeptElement) -> impl Iterator<Item = &String> {
    element
        .parts
        .iter()
        .map(|part| &part.text)
        .chain(&element.unfilled)
}

fn element_holds_a_secret(element: &KeptElement, values: &[String]) -> bool {
    element_texts(element).any(|text| holds_a_secret(text, values))
}

/// The skills a call loaded in `history` that the turn, which would say
/// `now`, no longer has. Their instructions, or how those begin, still stand
/// in the calls' results.
fn withdrawn_skills(history: &[ChatMessage], now: &[KeptElement]) -> Vec<OpeningChange> {
    let mut calls: Vec<(&str, Option<&str>)> = Vec::new();
    let mut loaded = BTreeSet::new();
    for part in history
        .iter()
        .filter_map(ChatMessage::tool_replay)
        .flatten()
    {
        match part {
            ToolReplayPart::Text { .. } => {}
            ToolReplayPart::ToolCall {
                name,
                call_id,
                arguments,
                ..
            } => {
                // A page answers a call too, but loads no skill.
                let skill = arguments["name"].as_str().filter(|skill| {
                    name == crate::tool::skill_activate::SKILL_ACTIVATE_TOOL && !skill.is_empty()
                });
                calls.push((call_id, skill));
            }
            ToolReplayPart::ToolResult {
                call_id, is_error, ..
            } => {
                // Calls can share an id, so each result answers the earliest
                // call of its id that has none yet.
                if let Some(at) = calls.iter().position(|(id, _)| id == call_id) {
                    let (_, skill) = calls.remove(at);
                    if !is_error && let Some(skill) = skill {
                        loaded.insert(skill);
                    }
                }
            }
        }
    }
    let has = |skill: &str| {
        now.iter()
            .filter(|element| element.name == SKILLS_ELEMENT)
            .any(|element| element.parts.iter().any(|part| part.key == skill))
    };
    loaded
        .into_iter()
        .filter(|skill| !has(skill))
        .map(|skill| OpeningChange {
            element: SKILLS_ELEMENT.into(),
            key: skill.to_owned(),
            label: skill_label(skill),
            text: None,
            earlier: None,
        })
        .collect()
}

impl SentOpening {
    /// Whether the model was sent under this opening what `other` would have
    /// it sent.
    fn says_the_same_as(&self, other: &Self) -> bool {
        let sent = |elements: &[KeptElement]| -> Vec<KeptElement> {
            let sent = elements.iter();
            sent.filter(|element| !self.left_out.contains(&element.name))
                .cloned()
                .collect()
        };
        self.model == other.model
            && self.tools == other.tools
            && sent(&self.elements) == sent(&other.elements)
    }
}

fn opening_model(config: &swage_config::ResolvedConfig) -> [String; 2] {
    config
        .models
        .default_model()
        .map(|model| [model.provider_id.clone(), model.model_id.clone()])
        .unwrap_or_default()
}

impl StandingOpening {
    pub(super) fn for_model(&self, config: &swage_config::ResolvedConfig) -> bool {
        self.sent.model == opening_model(config)
    }

    /// Reuse the selection, never its authority. A tool that arrives later
    /// can be found without inserting its schema ahead of the conversation.
    pub(super) fn sent_tool_names(&self) -> BTreeSet<String> {
        self.sent.tools.keys().cloned().collect()
    }

    /// Whether what going on from here would send again holds one of the
    /// `values` stored as secrets.
    fn holds_a_secret(&self, values: &[String]) -> bool {
        self.sent.held_a_secret
            || self
                .sent
                .still_held
                .iter()
                .any(|text| holds_a_secret(text, values))
            || self
                .notes
                .iter()
                .any(|note| holds_a_secret(&note.text, values))
            || self
                .sent
                .elements
                .iter()
                .filter(|element| !self.sent.left_out.contains(&element.name))
                .any(|element| element_holds_a_secret(element, values))
    }

    /// What a program that goes on in its own conversation holds of this
    /// opening, where the turn opens afresh, saying `now` and offering
    /// `tools`. The new instructions and tools take the place of the ones it
    /// had, but not of what the conversation told it since.
    fn outlasted(
        &self,
        history: &[ChatMessage],
        told_at: &[usize],
        now: &[KeptElement],
        tools: &BTreeMap<String, (String, serde_json::Value)>,
    ) -> Outlasted {
        let (told, by_result) = self.known(history, told_at);
        let mut told_of = self.sent.told_before.clone();
        told_of.extend(
            self.notes
                .iter()
                .flat_map(|note| &note.changes)
                .map(|change| (change.element.clone(), change.key.clone())),
        );
        told_of.extend(
            by_result
                .iter()
                .map(|skill| (SKILLS_ELEMENT.to_owned(), skill.clone())),
        );
        let mut changed = self.changed_since(&told, &by_result, now);
        changed.retain(|change| told_of.contains(&(change.element.clone(), change.key.clone())));
        // One withdrawn is not on the new list, which says enough.
        let given_back = tools.keys().filter(|name| {
            told_of.contains(&(TOOLS.to_owned(), (*name).clone()))
                && (told.part(TOOLS, name) == Some(None) || !self.sent.tools.contains_key(*name))
        });
        changed.extend(given_back.map(|name| tool_change(name, true)));
        let notes = self.notes.iter().map(|note| &note.text);
        Outlasted {
            elements: self.not_left_out(&self.sent.elements),
            texts: self.sent.still_held.iter().chain(notes).cloned().collect(),
            told_of,
            changed,
        }
    }

    /// What `now` says otherwise than the model was `told`, where the skills
    /// `by_result` names were last told of by a call's result.
    fn changed_since(
        &self,
        told: &Told,
        by_result: &BTreeSet<String>,
        now: &[KeptElement],
    ) -> Vec<OpeningChange> {
        let mut changed = changes(told, &self.not_left_out(now));
        // A call's result gives a skill's text without the line it opens with
        // elsewhere.
        for change in &mut changed {
            if change.element == SKILLS_ELEMENT && by_result.contains(&change.key) {
                change.earlier = None;
            }
        }
        changed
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
    /// `tools`, as one note; whatever the conversation in `history` told on
    /// the way to it, and in place of that and of `telling`.
    fn restated(
        &self,
        history: &[ChatMessage],
        now: &[KeptElement],
        tools: &BTreeMap<String, (String, serde_json::Value)>,
        telling: Option<&str>,
    ) -> StandingNote {
        let opening = Told::by_opening(&self.not_left_out(&self.sent.elements));
        let mut changed = changes(&opening, &self.not_left_out(now));
        for skill in withdrawn_skills(history, now) {
            if !changed
                .iter()
                .any(|change| change.element == skill.element && change.key == skill.key)
            {
                changed.push(skill);
            }
        }
        let withdrawn = self
            .sent
            .tools
            .keys()
            .filter(|name| !tools.contains_key(*name));
        changed.extend(withdrawn.map(|name| tool_change(name, false)));
        StandingNote {
            now: change_note(&changed),
            told: self
                .notes
                .iter()
                .map(|note| note.text.as_str())
                .chain(telling)
                .map(str::to_owned)
                .collect(),
        }
    }

    /// What the model has been told, and which skills it was last told of by
    /// the result of a call that loaded one. `told_at` is where in `history`
    /// each of the notes stands, so that a skill switched off, loaded again
    /// and switched off again is known as it was last told.
    fn known(&self, history: &[ChatMessage], told_at: &[usize]) -> (Told, BTreeSet<String>) {
        let mut told = Told::by_opening(&self.not_left_out(&self.sent.elements));
        let mut by_result = BTreeSet::new();
        for (index, message) in history.iter().enumerate() {
            for (note, _) in self
                .notes
                .iter()
                .zip(told_at)
                .filter(|(_, at)| **at == index)
            {
                for change in &note.changes {
                    if change.element == SKILLS_ELEMENT {
                        by_result.remove(&change.key);
                    }
                    told.change(change.clone());
                }
            }
            // Nothing is told of a part the assembly leaves out, so a skill
            // loaded beside it is not one that has gone.
            if self.sent.left_out.contains(SKILLS_ELEMENT) {
                continue;
            }
            for part in message.tool_replay().into_iter().flatten() {
                let ToolReplayPart::ToolResult { content, .. } = part else {
                    continue;
                };
                let Some(result) = activation_result_in(content) else {
                    continue;
                };
                let name = result["name"].as_str().unwrap_or_default();
                by_result.insert(name.to_owned());
                told.change(OpeningChange {
                    element: SKILLS_ELEMENT.into(),
                    key: name.to_owned(),
                    label: skill_label(name),
                    text: Some(part_text_in(&result).unwrap_or_default()),
                    earlier: None,
                });
            }
        }
        (told, by_result)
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
        told_at,
        tell_on,
        ..
    } = history;
    if turn.policy == OpeningPolicy::BuiltEachTurn {
        return Ok(SettledOpening {
            thread_id: turn.thread_id,
            turn_id: turn.turn_id,
            elements: with_history(&[], &elements, messages.clone()),
            successor: with_history(&[], &elements, messages),
            definitions: None,
            account: None,
            tells: None,
            tells_afresh: None,
            lent: turn.lent,
            afresh: None,
            outlasted: None,
            begins_again: None,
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
        model: opening_model(turn.config),
        elements: now.clone(),
        left_out: BTreeSet::new(),
        tools: tools
            .iter()
            .map(|(name, (digest, _))| (name.clone(), digest.clone()))
            .collect(),
        held_a_secret: false,
        still_held: Vec::new(),
        told_before: BTreeSet::new(),
    };
    let all_definitions = || tools.values().cloned().collect::<Vec<_>>();

    let secrets = super::provider_record::known_secret_values(state).await;
    let outlasted = match &standing {
        Some(standing) if goes_on_in_a_program(state, &turn, standing).await? => {
            let sent_history = under_opening.as_deref().unwrap_or(&messages);
            Some(standing.outlasted(sent_history, &told_at, &now, &tools))
        }
        _ => None,
    };
    let kept = match (standing, &secrets) {
        (None, _) => Err(OpeningReason::First),
        // Whether it holds one cannot be told.
        (Some(_), Err(_)) => Err(OpeningReason::Unrecoverable),
        (Some(standing), Ok(values)) if standing.holds_a_secret(values) => {
            Err(OpeningReason::Secret)
        }
        (Some(standing), _) if !standing.lent.is_subset(&turn.lent) => {
            Err(OpeningReason::TakenAway)
        }
        (Some(standing), _) if standing.sent.model != afresh.model => Err(OpeningReason::Model),
        (Some(standing), Ok(values)) => {
            let sent_history = under_opening.as_deref().unwrap_or(&messages);
            let (told, by_result) = standing.known(sent_history, &told_at);
            let beside = offered_tools(&turn, |name| standing.sent.tools.contains_key(name));
            match tools_as_sent(state, &standing, &told, &beside).await? {
                None => Err(OpeningReason::Tools),
                Some((definitions, tool_changes)) => {
                    let mut changed = standing.changed_since(&told, &by_result, &now);
                    let skill_results: Vec<_> = standing
                        .not_left_out(&now)
                        .iter()
                        .filter(|element| element.name == SKILLS_ELEMENT)
                        .flat_map(|element| &element.parts)
                        .filter(|part| {
                            by_result.contains(&part.key)
                                && !changed.iter().any(|change| {
                                    change.element == SKILLS_ELEMENT && change.key == part.key
                                })
                        })
                        .map(|part| OpeningChange {
                            element: SKILLS_ELEMENT.into(),
                            key: part.key.clone(),
                            label: part.label.clone(),
                            text: Some(part.text.clone()),
                            earlier: None,
                        })
                        .collect();
                    changed.extend(tool_changes);
                    // Keeping a withdrawn tool can also restore text in
                    // another definition that a fresh opening would omit.
                    let restored_definition_holds_one = definitions.iter().any(|definition| {
                        let name = definition["name"].as_str().unwrap_or_default();
                        tools.get(name).is_none_or(|(_, fresh)| fresh != definition)
                            && holds_a_secret(&definition.to_string(), values)
                    });
                    let note = change_note(&changed);
                    if restored_definition_holds_one
                        || note
                            .as_deref()
                            .is_some_and(|note| holds_a_secret(note, values))
                    {
                        Err(OpeningReason::Secret)
                    } else if note.is_some() && tell_on.is_none() {
                        Err(OpeningReason::Unrecoverable)
                    } else {
                        Ok((standing, definitions, changed, note, skill_results))
                    }
                }
            }
        }
    };

    // A program that cannot be told what changed would go by what it was told
    // before.
    let outlasted = outlasted
        .filter(|_| {
            matches!(
                kept,
                Ok(_) | Err(OpeningReason::Model | OpeningReason::Tools)
            )
        })
        .filter(|outlasted| outlasted.changed.is_empty() || tell_on.is_some());
    // An opening made afresh leaves out a skill the conversation loaded and
    // the person has since switched off, but the calls that loaded it are
    // still there to follow, or in a summary of them.
    let told_afresh = |held: &[OpeningChange]| {
        let mut messages = messages.clone();
        let tells = tell_on.and_then(|index| {
            let mut changed = withdrawn_skills(&messages, &now);
            for change in held {
                if !changed
                    .iter()
                    .any(|told| told.element == change.element && told.key == change.key)
                {
                    changed.push(change.clone());
                }
            }
            let note = change_note(&changed)?;
            messages[index] = noted(messages[index].clone(), &note);
            Some((changed, note))
        });
        (tells, messages)
    };
    let held = outlasted
        .as_ref()
        .map_or(&[][..], |outlasted| &outlasted.changed);
    let begins_again = (!held.is_empty()).then(|| {
        let (tells, messages) = told_afresh(&[]);
        (tells, with_history(&now, &elements, messages))
    });
    let (tells_afresh, afresh_messages) = told_afresh(held);
    let successor = with_history(&now, &elements, afresh_messages.clone());
    let afresh_record = Some((afresh.clone(), all_definitions()));
    match kept {
        Err(reason) => Ok(SettledOpening {
            thread_id: turn.thread_id,
            turn_id: turn.turn_id,
            elements: with_history(&now, &elements, afresh_messages),
            successor,
            definitions: None,
            account: Some(OpeningAccount {
                first_sent_by: turn.turn_id,
                opened_for: reason,
                told: labels(tells_afresh.as_ref()),
            }),
            tells: tells_afresh,
            tells_afresh: None,
            lent: turn.lent,
            afresh: afresh_record,
            outlasted,
            begins_again,
            rests_on: None,
        }),
        Ok((standing, definitions, changed, note, skill_results)) => {
            let standing_note = standing.restated(
                under_opening.as_deref().unwrap_or(&messages),
                &now,
                &tools,
                note.as_deref(),
            );
            let mut conversation = under_opening.unwrap_or(messages);
            if let (Some(note), Some(index)) = (&note, tell_on) {
                conversation[index] = noted(conversation[index].clone(), note);
            }
            let withdrawn = definitions.len() > tools.len();
            let StandingOpening {
                opened_by,
                opened_for,
                sent,
                notes,
                ..
            } = standing;
            let rests_on = RestsOn {
                as_it_stands: sent.says_the_same_as(&afresh)
                    && notes.is_empty()
                    && changed.is_empty(),
                told_of_another_element: notes
                    .iter()
                    .flat_map(|note| &note.changes)
                    .chain(&changed)
                    .any(|change| {
                        change.element != TOOLS
                            && change.text.is_some()
                            && !sent.elements.iter().any(|sent| sent.name == change.element)
                    }),
                notes: notes
                    .into_iter()
                    .map(|note| note.text)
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
            let tells = note.map(|note| (changed, note));
            Ok(SettledOpening {
                thread_id: turn.thread_id,
                turn_id: turn.turn_id,
                elements: with_history(&given, &elements, conversation),
                successor,
                definitions: withdrawn.then_some(definitions),
                account: Some(OpeningAccount {
                    first_sent_by: opened_by,
                    opened_for,
                    told: labels(tells.as_ref()),
                }),
                tells,
                tells_afresh,
                lent: turn.lent,
                afresh: afresh_record,
                outlasted,
                begins_again,
                rests_on: Some(rests_on),
            })
        }
    }
}

/// What a note tells of, as the turn's report names it.
fn labels(told: Option<&Telling>) -> Vec<String> {
    told.into_iter()
        .flat_map(|(changes, _)| changes)
        .map(|change| change.label.clone())
        .collect()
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

/// What a settled opening leaves the turn once its context is assembled.
pub(super) struct SentTurnOpening {
    /// The definitions to send where they are not the offered tools' own.
    pub definitions: Option<Vec<serde_json::Value>>,
    pub account: Option<OpeningAccount>,
    /// What the runtime restates should it compact the conversation, where
    /// the turn opens as an earlier one did.
    pub standing_changes: Option<Arc<dyn StandingChanges>>,
    /// Whether the assembly left the conversation's history out, and with it
    /// any account of that history.
    pub history_left_out: bool,
}

impl SettledOpening {
    /// Assemble the turn. Where what an earlier turn's opening rests on does
    /// not reach the model, the turn opens afresh. Where it does and the
    /// assembly leaves out something a program was told of, the program
    /// begins another conversation, and is told nothing of what is left out.
    pub(super) async fn assemble(
        &mut self,
        program: &mut dyn TurnAssembler,
    ) -> Result<AssemblyOutput, String> {
        let mut output = program.assemble(&self.elements).await?;
        let reason = self
            .rests_on
            .as_ref()
            .and_then(|rests_on| rests_on.missing_from(&output, program.carries_every_element()));
        if let Some(reason) = reason {
            self.open_afresh(reason);
            output = program.assemble(&self.successor).await?;
        }
        if self.rests_on.is_none()
            && let (Some(outlasted), Some((afresh, _))) = (&self.outlasted, &self.afresh)
            && !outlasted.goes_with(&left_out(&afresh.elements, &output.report))
        {
            self.outlasted = None;
            if let Some((tells, elements)) = self.begins_again.take() {
                if let Some(account) = &mut self.account {
                    account.told = labels(tells.as_ref());
                }
                self.tells = tells;
                self.successor = elements;
                output = program.assemble(&self.successor).await?;
            }
        }
        Ok(output)
    }

    fn open_afresh(&mut self, reason: OpeningReason) {
        self.definitions = None;
        self.tells = self.tells_afresh.take();
        self.rests_on = None;
        self.account = Some(OpeningAccount {
            first_sent_by: self.turn_id,
            opened_for: reason,
            told: labels(self.tells.as_ref()),
        });
    }

    /// Leave out of what the turn tells a note that `messages`, which it is
    /// about to send, do not carry. A program that holds what the note was to
    /// correct is to start another conversation.
    fn keep_to_what_is_told(&mut self, messages: &[ChatMessage]) {
        if self
            .tells
            .as_ref()
            .is_none_or(|(_, note)| carries_note(messages, note))
        {
            return;
        }
        self.tells = None;
        if let Some(account) = &mut self.account {
            account.told.clear();
        }
        if self
            .outlasted
            .as_ref()
            .is_some_and(|outlasted| !outlasted.changed.is_empty())
        {
            self.outlasted = None;
        }
    }

    /// Record what the turn is about to open with or tell, before it is
    /// sent, as `sent` accounts for it. Where a summary took the place of
    /// the earlier conversation (`succeeded`) the turn runs on `successor`,
    /// so it opens afresh.
    pub(super) async fn record(
        mut self,
        state: &AppState,
        succeeded: bool,
        sent: (&AssemblyReport, &[ChatMessage]),
    ) -> Result<SentTurnOpening, swage_core::StorageError> {
        let (report, messages) = sent;
        if succeeded
            && let Some(rests_on) = &self.rests_on
            && !rests_on.as_it_stands
        {
            self.open_afresh(OpeningReason::Compaction);
            // The program goes by the summary too.
            self.outlasted = None;
        }
        self.keep_to_what_is_told(messages);
        let opened_for = self
            .account
            .as_ref()
            .filter(|account| account.first_sent_by == self.turn_id)
            .map(|account| account.opened_for);
        let mut record = TurnOpeningRecord {
            turn_id: self.turn_id,
            opening: None,
            opened_for: None,
            changes: serde_json::json!([]),
            told_text: None,
            lent: self.lent.into_iter().collect(),
        };
        let mut definitions = Vec::new();
        if let Some((changes, note)) = self.tells {
            record.changes = serde_json::to_value(&changes).expect("a change is JSON");
            record.told_text = Some(note);
        }
        if let Some(reason) = opened_for
            && let Some((mut sent, sent_definitions)) = self.afresh
        {
            sent.left_out = left_out(&sent.elements, report);
            match self
                .outlasted
                .filter(|outlasted| outlasted.goes_with(&sent.left_out))
            {
                Some(outlasted) => {
                    sent.told_before.clone_from(&outlasted.told_of);
                    sent.still_held = outlasted.beside(&sent);
                }
                // A program is to start another conversation, which holds
                // nothing of this one.
                None => {
                    state
                        .storage
                        .set_program_conversation(self.thread_id, None)
                        .await?;
                }
            }
            // One that cannot be checked is not gone on from.
            let secrets = super::provider_record::known_secret_values(state).await;
            sent.held_a_secret = secrets.map_or(true, |values| {
                sent.elements
                    .iter()
                    .filter(|element| !sent.left_out.contains(&element.name))
                    .any(|element| element_holds_a_secret(element, &values))
                    || sent
                        .still_held
                        .iter()
                        .any(|text| holds_a_secret(text, &values))
            });
            record.opening = Some(serde_json::to_value(&sent).expect("an opening is JSON"));
            record.opened_for = serde_json::to_value(reason)
                .ok()
                .and_then(|reason| reason.as_str().map(str::to_owned));
            definitions = sent_definitions;
        }
        if record.opening.is_some() || record.told_text.is_some() {
            state
                .storage
                .record_turn_opening(record, definitions)
                .await?;
        }
        Ok(SentTurnOpening {
            history_left_out: is_left_out(super::succession::HISTORY_ELEMENT, report),
            definitions: self.definitions,
            account: self.account,
            standing_changes: self
                .rests_on
                .filter(|_| !succeeded)
                .map(|rests_on| Arc::new(rests_on.standing_note) as Arc<dyn StandingChanges>),
        })
    }
}

/// Whether a program that keeps the conversation itself is there to go on in
/// it: the one the `standing` opening went to.
async fn goes_on_in_a_program(
    state: &AppState,
    turn: &OpeningTurn<'_>,
    standing: &StandingOpening,
) -> Result<bool, swage_core::StorageError> {
    let the_same = super::runtime_launch::installed_program(turn.config)
        .is_some_and(|(provider, ..)| provider == standing.sent.model[0]);
    Ok(the_same
        && state
            .storage
            .get_program_conversation(turn.thread_id)
            .await?
            .is_some())
}

/// Whether one of `messages` carries `note`.
fn carries_note(messages: &[ChatMessage], note: &str) -> bool {
    messages
        .iter()
        .flat_map(ChatMessage::content)
        .any(|part| matches!(part, ContentPart::Text { text } if text.contains(note)))
}

/// Whether the assembly `report` accounts for left the element out.
pub(super) fn is_left_out(name: &str, report: &AssemblyReport) -> bool {
    report
        .declared_omissions
        .iter()
        .any(|omission| omission.element == name)
        || !report.elements.iter().any(|element| element.name == name)
}

/// Those of `elements` the assembly `report` accounts for left out, by name.
fn left_out(elements: &[KeptElement], report: &AssemblyReport) -> BTreeSet<String> {
    let names = elements.iter().map(|element| &element.name);
    names
        .filter(|name| is_left_out(name, report))
        .cloned()
        .collect()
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
        let reaches_the_model = self
            .notes
            .iter()
            .all(|note| carries_note(&output.messages, note))
            && self
                .skill_results
                .iter()
                .all(|skill| carried(skill, &output.messages));
        (!reaches_the_model).then_some(OpeningReason::Compaction)
    }
}

#[cfg(test)]
mod tests;
