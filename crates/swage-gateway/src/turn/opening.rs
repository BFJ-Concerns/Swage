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
use swage_context::element::ContextElement;
use swage_context::history::HistoryElement;
use swage_context::opening::{
    KeptElement, OpeningChange, TOOLS, Told, change_note, changes, noted,
};
use swage_context::skills::{SKILLS_ELEMENT, activation_result_in};
use swage_core::secret_masking::{REDACTED_SECRET, mask_record_text};
use swage_core::{ChatMessage, ToolReplayPart};
use swage_protocol::client::context::{OpeningAccount, OpeningReason};
use swage_storage::TurnOpeningRecord;
use uuid::Uuid;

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
    /// What to record of the turn, where it did anything to record.
    record: Option<(TurnOpeningRecord, Vec<(String, serde_json::Value)>)>,
    /// The turn's opening were it to open afresh, where that differs from
    /// what it sends.
    afresh: Option<(SentOpening, Vec<(String, serde_json::Value)>)>,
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
        for element in &mut self.sent.elements {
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

    /// What the model has been told, the skills loaded in the conversation
    /// included: their instructions were a call's result.
    fn known(&self, history: &[ChatMessage]) -> Told {
        let mut told = Told::by_opening(&self.sent.elements);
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
            if told.part(SKILLS_ELEMENT, name).is_none() {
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
            changes.push(OpeningChange {
                element: TOOLS.into(),
                key: name.clone(),
                label: name.clone(),
                text: offered.map(|_| String::new()),
                earlier: None,
            });
        }
        definitions.extend(offered.or_else(|| held.get(digest)).cloned());
    }
    Ok(Some((definitions, changes)))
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
            record: None,
            afresh: None,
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
                        let mut changed = changes(&told, &now);
                        // A skill loaded in the conversation is told again
                        // only where its call's answer is not what it says.
                        changed.retain(|change| {
                            change.element != SKILLS_ELEMENT
                                || standing.told.iter().any(|told| {
                                    told.element == change.element && told.key == change.key
                                })
                                || !carried(change, sent_history)
                        });
                        changed.extend(tool_changes);
                        if changed.is_empty() || tell_on.is_some() {
                            Ok((standing, definitions, changed))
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
    let afresh_record = (afresh.clone(), all_definitions());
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
            record: Some((opened(turn.turn_id, reason, &afresh), all_definitions())),
            afresh: Some(afresh_record),
        }),
        Ok((standing, definitions, changed)) => {
            let mut conversation = under_opening.unwrap_or(messages);
            let note = change_note(&changed);
            if let (Some(note), Some(index)) = (&note, tell_on) {
                conversation[index] = noted(conversation[index].clone(), note);
            }
            let withdrawn = definitions.len() > tools.len();
            let as_it_stands =
                standing.sent == afresh && standing.told.is_empty() && changed.is_empty();
            Ok(SettledOpening {
                turn_id: turn.turn_id,
                elements: with_history(&standing.sent.elements, &elements, conversation),
                successor,
                definitions: withdrawn.then_some(definitions),
                account: Some(OpeningAccount {
                    first_sent_by: standing.opened_by,
                    opened_for: standing.opened_for,
                    told: changed.iter().map(|change| change.label.clone()).collect(),
                }),
                record: note.map(|note| {
                    (
                        TurnOpeningRecord {
                            turn_id: turn.turn_id,
                            opening: None,
                            opened_for: None,
                            changes: serde_json::to_value(&changed).expect("a change is JSON"),
                            told_text: Some(note),
                        },
                        Vec::new(),
                    )
                }),
                afresh: (!as_it_stands).then_some(afresh_record),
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
                .is_some_and(|result| {
                    result["name"].as_str() == Some(change.key.as_str())
                        && result["instructions"]
                            .as_str()
                            .is_some_and(|instructions| text.ends_with(instructions.trim_end()))
                }),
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
}

impl SettledOpening {
    /// Record what the turn is about to open with or tell, before it is
    /// sent. Where a summary took the place of the earlier conversation
    /// (`succeeded`) the turn runs on `successor`, so it opens afresh.
    pub(super) async fn record(
        self,
        state: &AppState,
        succeeded: bool,
    ) -> Result<SentTurnOpening, swage_core::StorageError> {
        let Self {
            turn_id,
            definitions,
            mut account,
            mut record,
            afresh,
            ..
        } = self;
        let mut definitions = definitions;
        if succeeded
            && let Some(afresh) = afresh
            && let Some(standing) = &mut account
            // One that opened afresh already sends the successor's opening.
            && standing.first_sent_by != turn_id
        {
            let (sent, sent_definitions) = afresh;
            definitions = None;
            *standing = OpeningAccount {
                first_sent_by: turn_id,
                opened_for: OpeningReason::Compaction,
                told: Vec::new(),
            };
            record = Some((
                opened(turn_id, OpeningReason::Compaction, &sent),
                sent_definitions,
            ));
        }
        if let Some((record, sent_definitions)) = record {
            state
                .storage
                .record_turn_opening(record, sent_definitions)
                .await?;
        }
        Ok(SentTurnOpening {
            definitions,
            account,
        })
    }
}

#[cfg(test)]
mod tests;
