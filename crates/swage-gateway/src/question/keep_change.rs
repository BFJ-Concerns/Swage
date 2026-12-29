//! A change to the way the person reaches Swage, kept only if they say so.
//!
//! An agent may change which model answers and which voice speaks, and what
//! either depends on: the address and key of the model's provider, the
//! provider's own model behind its name, and whether it is offered at all.
//! Any of these can leave the person with nothing they can use, and somebody
//! who has no other way to a computer cannot then put it back. So such a
//! change takes effect, and the person is asked whether to keep it. Where
//! they say no, or say nothing for [`KEPT_FOR`], it is undone and they are
//! told.
//!
//! One rule says what is undone: **an undo puts back each value that nobody
//! has set since the agent did, and it is over for a value as soon as that
//! value is put back, kept, or set again.** The store holds it, as a row for
//! each value ([`Way`]) an agent changed that nobody has settled
//! ([`UnsettledChange`]): what it was before the first such change, what the
//! agent made it, and which question asks about it. So:
//!
//! - an agent's save keeps what a value's row says it was, or takes what
//!   stood just before it, and the rows it touches belong to its question;
//! - anybody else setting the value takes the row away, also where they pick
//!   what the agent had picked;
//! - a yes takes the question's rows away in the write that stores it;
//! - a no, or time up, puts the question's rows back and takes them away
//!   ([`undo`]), and only then is the person told, which can be tried again
//!   by itself. A value that cannot go back holds up no other, and there is
//!   no later try;
//! - a value that is no longer as the agent made it is left alone.
//!
//! Every save that can set one of these values goes through [`Save`], and
//! every row is put back, under the settings writer lock
//! (`AppState::config_updates`). An answer is not, so each change of the rows
//! is made against the rows as they were read ([`commit`]).
//!
//! A save by an agent writes its rows before it writes anything else, marked
//! as being saved. One still marked once the lock is free was left by a
//! gateway that stopped before it could ask, and like a row whose question
//! went with its conversation it is put back with no question
//! ([`undo_unasked`]).
//!
//! The person is asked in the conversation the agent works in or, where it
//! changed the model of a linked chat, in that chat. Another conversation is
//! not asked about: the person still has the one they are in. A question
//! already open about its model is kept to what is now to be answered.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use chrono::Duration;
use futures::future::BoxFuture;
use serde_json::{Value, json};
use swage_config::ResolvedConfig;
use swage_core::GatewayError;
use swage_protocol::client::question::{QuestionOwner, QuestionSubject};
use swage_storage::model::{UnsettledChange, UnsettledChangesEdit};
use swage_storage::{ApprovalRequest, ApprovalState, NewApprovalRequest};
use uuid::Uuid;

use super::{turn_question_place, waiting, wording};
use crate::config_change::{AgentCaller, ConfigChangeCaller};
use crate::conversation_model::{Answering, WentBack};
use crate::state::AppState;

mod ways;

pub(crate) use ways::{Way, named_in, named_on_a_page};

/// How long the person has to say that a change stays.
pub(crate) const KEPT_FOR: Duration = Duration::minutes(10);

/// The settings writer lock, held over several saves.
pub(crate) type Writer = Arc<tokio::sync::OwnedMutexGuard<()>>;

pub(crate) async fn writer(state: &AppState) -> Writer {
    Arc::new(state.config_updates.clone().lock_owned().await)
}

/// A value that was changed, from what and to what.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Change {
    pub(crate) way: Way,
    pub(crate) was: Value,
    pub(crate) made: Value,
}

impl Change {
    fn of(row: &UnsettledChange) -> Option<Self> {
        Some(Self {
            way: Way::read(&row.value)?,
            was: row.was.clone(),
            made: row.made.clone(),
        })
    }
}

/// What a save of the settings is, to the values nobody has settled.
#[derive(Clone, Copy)]
pub(crate) enum SaveKind<'a> {
    /// Somebody's edit, with what the person named in it, whatever that held
    /// before: values, and settings that hold an address, which is called
    /// wherever it leads once it is theirs
    /// ([`swage_config::agent_set_endpoints`]).
    Edit {
        names: &'a BTreeSet<Way>,
        adopting: &'a [String],
    },
    /// Swage keeping up with what a provider lists or a model answers, which
    /// is nobody's choice.
    Following,
    /// Values going back, whose rows are taken away once they have. Each
    /// address setting in `agents_addresses` goes back to an agent's.
    PuttingBack { agents_addresses: &'a [String] },
}

/// The default model before an agent changed it, whether Swage had chosen it,
/// and the default provider beside it.
pub(crate) struct EarlierDefault {
    pub(crate) model: String,
    pub(crate) automatic: bool,
    pub(crate) provider: String,
}

/// Who sets a value.
enum By {
    /// An agent whose changes the person is asked about, in `conversation`.
    Agent {
        agent: AgentCaller,
        conversation: Uuid,
        turn_id: Option<Uuid>,
    },
    /// The person, or an agent where they have switched questions off.
    Somebody {
        names: BTreeSet<Way>,
    },
    Swage,
    Undo,
}

/// One save, from before its first write until the values it changed are
/// asked about or settled. It is made and finished under the settings writer
/// lock.
pub(crate) struct Save {
    by: By,
    /// The values it is looked at for.
    watched: BTreeSet<Way>,
    /// The rows as it began.
    rows: Vec<UnsettledChange>,
    changed: Vec<Change>,
}

impl Save {
    /// A save of the settings, which stand as `config`.
    pub(crate) async fn of_settings(
        state: &AppState,
        config: &ResolvedConfig,
        caller: &ConfigChangeCaller<'_>,
        kind: SaveKind<'_>,
    ) -> Result<Self, GatewayError> {
        let rows = state.storage.unsettled_changes().await?;
        let recorded: Vec<_> = rows.iter().filter_map(Change::of).collect();
        let mut watched: BTreeSet<_> = recorded.iter().map(|change| change.way.clone()).collect();
        let by = match (kind, caller.agent) {
            (SaveKind::PuttingBack { .. }, _) => By::Undo,
            (SaveKind::Following, _) => By::Swage,
            (SaveKind::Edit { names, .. }, None) => By::Somebody {
                names: names.clone(),
            },
            (SaveKind::Edit { .. }, Some(agent)) => {
                let conversation =
                    crate::resumption::conversation_of(state, agent.session_id).await?;
                if super::switched_off_in(state, conversation).await? {
                    By::Somebody {
                        names: BTreeSet::new(),
                    }
                } else {
                    let chosen_there = state
                        .storage
                        .get_session(conversation)
                        .await?
                        .and_then(|session| session.selected_model_id);
                    watched.insert(Way::DefaultModel);
                    watched.extend(ways::voice(config));
                    watched.extend(answered_through(config, chosen_there, &recorded));
                    By::Agent {
                        agent: agent.clone(),
                        conversation,
                        turn_id: agent.turn_id,
                    }
                }
            }
        };
        Ok(Self {
            by,
            watched,
            rows,
            changed: Vec::new(),
        })
    }

    /// Whether an agent's new key for the provider `id` is kept apart from
    /// the one it replaces, so that the earlier one can go back.
    pub(crate) fn keeps_the_key_of(&self, id: &str) -> bool {
        matches!(self.by, By::Agent { .. }) && self.watched.contains(&Way::Provider(id.to_owned()))
    }

    /// The default model an agent's unsettled change goes back to.
    pub(crate) fn default_before(&self) -> Option<EarlierDefault> {
        let By::Agent { .. } = self.by else {
            return None;
        };
        let was = self.before(&Way::DefaultModel)?.was;
        Some(EarlierDefault {
            model: was["model"].as_str()?.to_owned(),
            automatic: was["automatic"] == true,
            provider: was["provider"].as_str()?.to_owned(),
        })
    }

    /// The unsettled change of `way`.
    fn before(&self, way: &Way) -> Option<Change> {
        let value = way.stored();
        self.rows
            .iter()
            .find(|row| row.value == value && !row.being_saved)
            .and_then(Change::of)
    }

    /// Take note of what the save makes of the settings, before it writes
    /// anything.
    pub(crate) async fn begin(
        &mut self,
        state: &AppState,
        before: &ResolvedConfig,
        after: &ResolvedConfig,
    ) -> Result<(), GatewayError> {
        let changed = self
            .watched
            .iter()
            .filter(|way| !matches!(way, Way::ConversationModel(_)))
            .map(|way| Change {
                way: way.clone(),
                was: way.standing_in(before),
                made: way.standing_in(after),
            })
            .filter(|change| !change.way.same(&change.was, &change.made))
            .collect();
        self.begin_with(state, changed).await
    }

    async fn begin_with(
        &mut self,
        state: &AppState,
        changed: Vec<Change>,
    ) -> Result<(), GatewayError> {
        self.changed = changed;
        let By::Agent { conversation, .. } = self.by else {
            return Ok(());
        };
        // Whose choice a default is changes nothing about what answers, and
        // is part of a change only where one is unsettled.
        let rows = &self.rows;
        self.changed.retain(|change| {
            let value = change.way.stored();
            !change.way.answers_alike(&change.was, &change.made)
                || rows.iter().any(|row| row.value == value)
        });
        if self.changed.is_empty() {
            return Ok(());
        }
        commit_when_current(state, |read| {
            let mut now = read.to_vec();
            for change in &self.changed {
                let value = change.way.stored();
                let mut was = change.was.clone();
                // Left by a save whose question could be neither put nor
                // undone, and changed again since.
                now.retain(|row| {
                    let left = row.being_saved && row.value == value;
                    if left && change.way.same(&row.made, &was) {
                        was = row.was.clone();
                    }
                    !left
                });
                now.push(UnsettledChange {
                    value,
                    being_saved: true,
                    was,
                    made: change.made.clone(),
                    asked_in: conversation,
                    question_id: None,
                });
            }
            Edit::of(now)
        })
        .await
        .map(drop)
    }

    /// Forget the save, which changed nothing.
    pub(crate) async fn abandon(&self, state: &AppState) {
        if self.changed.is_empty() || !matches!(self.by, By::Agent { .. }) {
            return;
        }
        let forgotten = commit_when_current(state, |read| {
            let mut now = read.to_vec();
            now.retain(|row| {
                !row.being_saved
                    || !self
                        .changed
                        .iter()
                        .any(|change| change.way.stored() == row.value)
            });
            Edit::of(now)
        });
        // Left behind, it says nothing: the value is not as the save would
        // have made it.
        if let Err(error) = forgotten.await {
            tracing::warn!(%error, "could not forget a change that was not saved");
        }
    }

    /// Ask about what the save changed, or settle what it set. The lock is
    /// let go before anybody is told.
    pub(crate) async fn finish(self, state: &AppState, writer: Writer) -> Result<(), GatewayError> {
        match self.by {
            By::Agent {
                agent,
                conversation,
                turn_id,
            } => {
                if self.changed.is_empty() {
                    return Ok(());
                }
                ask(state, &agent, conversation, turn_id, self.changed, writer).await
            }
            By::Somebody { mut names } => {
                names.extend(self.changed.into_iter().map(|change| change.way));
                set_by_somebody(state, &names).await
            }
            By::Swage => {
                if self.changed.is_empty() {
                    return Ok(());
                }
                let notices = commit_when_current(state, |read| {
                    let mut now = read.to_vec();
                    for change in &self.changed {
                        let value = change.way.stored();
                        for row in now.iter_mut().filter(|row| row.value == value) {
                            if change.way.same(&row.made, &change.was) {
                                row.made = change.made.clone();
                            }
                        }
                    }
                    Edit::of(now)
                })
                .await?;
                notices.send_apart(state);
                Ok(())
            }
            By::Undo => Ok(()),
        }
    }
}

/// A choice of the model of one conversation, as it is made.
pub(crate) struct ModelChoice(Save);

impl ModelChoice {
    /// A choice an agent or the person makes at a route. An agent's is asked
    /// about in its own conversation, in a linked chat, and where a question
    /// about that conversation's model is open already.
    pub(crate) async fn by(
        state: &AppState,
        session_id: Uuid,
        agent: Option<&AgentCaller>,
    ) -> Result<Self, GatewayError> {
        let rows = state.storage.unsettled_changes().await?;
        let way = Way::ConversationModel(session_id);
        let value = way.stored();
        let mut by = By::Somebody {
            names: BTreeSet::from([way.clone()]),
        };
        if let Some(agent) = agent {
            let own = crate::resumption::conversation_of(state, agent.session_id).await?;
            let asked = own == session_id
                || rows.iter().any(|row| row.value == value)
                || super::chats::talks_to(state, session_id).await?;
            if asked && !super::switched_off_in(state, session_id).await? {
                by = By::Agent {
                    agent: agent.clone(),
                    conversation: session_id,
                    turn_id: agent.turn_id.filter(|_| own == session_id),
                };
            }
        }
        Ok(Self(Save {
            by,
            watched: BTreeSet::from([way]),
            rows,
            changed: Vec::new(),
        }))
    }

    /// What answered before an agent's changes nobody has settled, and what
    /// they made of it.
    pub(crate) fn unsettled(&self, session_id: Uuid) -> Option<(Answering, Answering)> {
        let By::Agent { .. } = self.0.by else {
            return None;
        };
        let change = self.0.before(&Way::ConversationModel(session_id))?;
        Some((
            serde_json::from_value(change.was).ok()?,
            serde_json::from_value(change.made).ok()?,
        ))
    }

    pub(crate) async fn begin(
        &mut self,
        state: &AppState,
        session_id: Uuid,
        before: &Answering,
        after: &Answering,
    ) -> Result<(), GatewayError> {
        let change = Change {
            way: Way::ConversationModel(session_id),
            was: json!(before),
            made: json!(after),
        };
        let changed = (before != after).then_some(change);
        self.0
            .begin_with(state, changed.into_iter().collect())
            .await
    }

    pub(crate) async fn abandon(&self, state: &AppState) {
        self.0.abandon(state).await;
    }

    pub(crate) async fn finish(self, state: &AppState, writer: Writer) -> Result<(), GatewayError> {
        self.0.finish(state, writer).await
    }
}

/// What answering depends on: the models that answer, by default and in the
/// agent's conversation (`chosen_there`), and those an unsettled change goes
/// back to, each with its provider.
fn answered_through(
    config: &ResolvedConfig,
    chosen_there: Option<String>,
    unsettled: &[Change],
) -> BTreeSet<Way> {
    let gone_back_to = unsettled.iter().filter_map(|change| match change.way {
        Way::DefaultModel | Way::ConversationModel(_) => Some(&change.was["model"]),
        _ => None,
    });
    let models = [Some(config.models.default.clone()), chosen_there]
        .into_iter()
        .flatten()
        .chain(gone_back_to.filter_map(|model| model.as_str().map(str::to_owned)));
    let mut through: BTreeSet<_> = models
        .flat_map(|model| ways::behind(config, &model))
        .collect();
    through.extend(unsettled.iter().filter_map(|change| {
        match change.way {
            Way::ModelBehind(_) | Way::ModelOffered(_) => change.was["provider_id"]
                .as_str()
                .map(|id| Way::Provider(id.to_owned())),
            _ => None,
        }
    }));
    through
}

/// What a change of the rows makes of them, and of the questions besides
/// those that then ask about less.
#[derive(Default)]
struct Edit {
    now: Vec<UnsettledChange>,
    ask: Option<(Uuid, NewApprovalRequest)>,
    outcome: Option<(Uuid, String)>,
}

impl Edit {
    fn of(now: Vec<UnsettledChange>) -> Self {
        Self {
            now,
            ..Self::default()
        }
    }
}

/// What a change of the rows leaves to be shown: a question put, questions
/// that now say something else, and questions closed.
#[must_use]
#[derive(Default)]
struct Notices {
    put: Option<ApprovalRequest>,
    reworded: Vec<ApprovalRequest>,
    closed: Vec<ApprovalRequest>,
}

impl Notices {
    async fn send(self, state: &AppState) {
        for question in &self.closed {
            if let QuestionOwner::Session(asked_in) = question.owner {
                super::deadline::announce_closed(state, asked_in, question).await;
            }
        }
        for question in self.reworded.iter().chain(&self.put) {
            waiting::put(state, question).await;
        }
    }

    /// Send them while the caller goes on, which may hold the writer lock.
    fn send_apart(self, state: &AppState) {
        if self.put.is_none() && self.reworded.is_empty() && self.closed.is_empty() {
            return;
        }
        let state = state.clone();
        tokio::spawn(async move { self.send(&state).await });
    }
}

/// Change the rows from `read`, as they were read, in one write with the
/// questions about them: one with nothing left to ask is closed, and one that
/// asks about less than it did, or about something else, says so. `None`
/// changes nothing, since the rows are no longer as they were read.
async fn commit(
    state: &AppState,
    read: Vec<UnsettledChange>,
    edit: Edit,
) -> Result<Option<Notices>, GatewayError> {
    if read == edit.now && edit.ask.is_none() && edit.outcome.is_none() {
        return Ok(Some(Notices::default()));
    }
    let rows_of = |rows: &[UnsettledChange], id: Uuid| -> Vec<Change> {
        rows.iter()
            .filter(|row| row.question_id == Some(id))
            .filter_map(Change::of)
            .collect()
    };
    let mut notices = Notices::default();
    let mut reworded = Vec::new();
    let questions: BTreeSet<_> = read.iter().filter_map(|row| row.question_id).collect();
    for id in questions {
        let left = rows_of(&edit.now, id);
        if left == rows_of(&read, id) {
            continue;
        }
        let Some(question) = state.storage.get_approval(id).await? else {
            continue;
        };
        if question.state != ApprovalState::Pending {
            continue;
        }
        if left.is_empty() {
            notices.closed.push(question);
            continue;
        }
        let subject = QuestionSubject::KeepChange {
            change: wording::change_words(&left),
        };
        let minutes = question
            .timeout_at
            .map_or(KEPT_FOR, |at| at - chrono::Utc::now())
            .num_minutes()
            .max(0)
            + 1;
        let prompt = wording::keep_change(&left, minutes.min(KEPT_FOR.num_minutes()));
        reworded.push((id, subject, prompt));
    }
    let shown: Vec<_> = reworded.iter().map(|(id, ..)| *id).collect();
    let asked = edit.ask.as_ref().map(|(id, _)| *id);
    let mut now = edit.now;
    now.sort_by(|one, other| (&one.value, one.being_saved).cmp(&(&other.value, other.being_saved)));
    let written = state
        .storage
        .replace_unsettled_changes(
            read,
            UnsettledChangesEdit {
                now,
                ask: edit.ask,
                reworded,
                closed: notices
                    .closed
                    .iter()
                    .filter_map(|question| Some((question.session_id?, question.id)))
                    .collect(),
                outcome: edit.outcome,
            },
        )
        .await?;
    if !written {
        return Ok(None);
    }
    for id in shown {
        notices.reworded.extend(
            state
                .storage
                .get_approval(id)
                .await?
                .filter(|question| question.state == ApprovalState::Pending),
        );
    }
    if let Some(id) = asked {
        notices.put = state.storage.get_approval(id).await?;
    }
    Ok(Some(notices))
}

/// [`commit`] what `edit` makes of the rows, again for as long as an answer
/// has changed them meanwhile.
async fn commit_when_current(
    state: &AppState,
    edit: impl Fn(&[UnsettledChange]) -> Edit,
) -> Result<Notices, GatewayError> {
    loop {
        let read = state.storage.unsettled_changes().await?;
        let edit = edit(&read);
        if let Some(notices) = commit(state, read, edit).await? {
            return Ok(notices);
        }
    }
}

/// `named` were set by somebody who is not asked about it, so nothing of them
/// goes back any more.
async fn set_by_somebody(state: &AppState, named: &BTreeSet<Way>) -> Result<(), GatewayError> {
    let named: BTreeSet<_> = named.iter().map(Way::stored).collect();
    let notices = commit_when_current(state, |read| {
        let mut now = read.to_vec();
        now.retain(|row| !named.contains(&row.value));
        Edit::of(now)
    })
    .await
    .map_err(|error| {
        GatewayError::RuntimeError(format!(
            "Your choice was saved, but a question about an agent's earlier change could not be \
             closed: {error}. Answer it with “keep it” so that your choice stays."
        ))
    })?;
    notices.send_apart(state);
    Ok(())
}

/// The person chose the model of a conversation with a message they sent.
pub(crate) async fn chosen_with_a_message(
    state: &AppState,
    session_id: Uuid,
) -> Result<(), GatewayError> {
    set_by_somebody(state, &BTreeSet::from([Way::ConversationModel(session_id)])).await
}

/// Ask whether to keep `changed`, which was just saved. Where the question
/// cannot be put, the change is undone there and then.
async fn ask(
    state: &AppState,
    agent: &AgentCaller,
    conversation: Uuid,
    turn_id: Option<Uuid>,
    changed: Vec<Change>,
    writer: Writer,
) -> Result<(), GatewayError> {
    let error = match put_question(state, agent, conversation, turn_id, &changed).await {
        Ok(notices) => {
            drop(writer);
            notices.send(state).await;
            return Ok(());
        }
        Err(error) => error,
    };
    let undone = undo_unasked(state, &writer).await;
    drop(writer);
    let why = match undone {
        Ok(undone) => {
            let stayed: Vec<_> = undone
                .iter()
                .flat_map(|(_, put_back)| &put_back.stayed)
                .map(wording::stays)
                .collect();
            for (asked_in, put_back) in &undone {
                if !put_back.stayed.is_empty() {
                    tell_of_unasked(state, *asked_in, put_back).await;
                }
            }
            if stayed.is_empty() {
                "so the change was undone".to_owned()
            } else {
                format!("and the change could not be undone: {}", stayed.join(" "))
            }
        }
        Err(error) => {
            format!(
                "and the change could not be undone, which is tried as Swage next starts: {error}"
            )
        }
    };
    Err(GatewayError::RuntimeError(format!(
        "The person could not be asked whether to keep this ({error}), {why}"
    )))
}

/// Make the rows of `changed` those of one new question. A value that is
/// again what it was before the first change of it is settled, and where
/// every one is, nothing is asked.
async fn put_question(
    state: &AppState,
    agent: &AgentCaller,
    conversation: Uuid,
    turn_id: Option<Uuid>,
    changed: &[Change],
) -> Result<Notices, GatewayError> {
    let place = turn_question_place(state, conversation, turn_id).await?;
    let question = Uuid::new_v4();
    commit_when_current(state, |read| {
        let mut now = read.to_vec();
        for change in changed {
            let value = change.way.stored();
            // Take what the unsettled changes before this one go back to, where
            // it was made to what they left. Without any, take what the save
            // noted as it began.
            let before = |saving: bool| {
                read.iter()
                    .find(|row| row.value == value && row.being_saved == saving)
            };
            let was = before(false)
                .filter(|row| change.way.same(&row.made, &change.was))
                .or_else(|| before(true))
                .map_or(&change.was, |row| &row.was);
            now.retain(|row| row.value != value);
            if !change.way.answers_alike(was, &change.made) {
                now.push(UnsettledChange {
                    value,
                    being_saved: false,
                    was: was.clone(),
                    made: change.made.clone(),
                    asked_in: conversation,
                    question_id: Some(question),
                });
            }
        }
        let asked: Vec<_> = now
            .iter()
            .filter(|row| row.question_id == Some(question))
            .filter_map(Change::of)
            .collect();
        let ask = (!asked.is_empty()).then(|| {
            let subject = QuestionSubject::KeepChange {
                change: wording::change_words(&asked),
            };
            NewApprovalRequest {
                alternatives: Vec::new(),
                owner: QuestionOwner::Session(conversation),
                agent_id: agent.agent_id.to_string(),
                offered: subject.offered_scopes(&place),
                prompt: wording::keep_change(&asked, KEPT_FOR.num_minutes()),
                subject,
                tool_name: None,
                tool_arguments: None,
                hook_name: None,
                context: None,
                timeout_at: Some(chrono::Utc::now() + KEPT_FOR),
                timeout_policy: Default::default(),
                place: Some(place.clone()),
            }
        });
        Edit {
            now,
            ask: ask.map(|ask| (question, ask)),
            outcome: None,
        }
    })
    .await
}

/// Undo what `question` asked about, since the person did not say to keep it,
/// and tell them. What came of it is kept with the question as its rows go,
/// so telling them can be tried again and undoing it never is.
pub(crate) async fn undo(
    state: &AppState,
    question: &ApprovalRequest,
) -> Result<Option<bool>, GatewayError> {
    let Some(asked_in) = question.session_id else {
        return Ok(None);
    };
    let kept = question
        .context
        .as_ref()
        .and_then(|context| context["outcome"].as_str());
    let (outcome, undone) = match kept {
        Some(outcome) => (Some(outcome.to_owned()), None),
        None => Box::pin(put_back_refused(state, question)).await?,
    };
    // Where somebody has set it since, theirs stands and nothing is said.
    if let Some(outcome) = outcome {
        waiting::say_once(state, asked_in, question, &outcome).await?;
        super::chats::say(state, asked_in, &outcome).await;
    }
    Ok(undone)
}

async fn put_back_refused(
    state: &AppState,
    question: &ApprovalRequest,
) -> Result<(Option<String>, Option<bool>), GatewayError> {
    let writer = writer(state).await;
    // Nobody can keep what this question asked about any more. What has to go
    // back with it is taken from its own question first, so that a yes given
    // there meanwhile stands.
    let taken = commit_when_current(state, |read| {
        let config = state.active_config();
        let needed = needed_to_go_back(read, question.id, &config);
        let mut now = read.to_vec();
        for row in now.iter_mut().filter(|row| !row.being_saved) {
            if needed.contains(&row.value) {
                row.question_id = Some(question.id);
            }
        }
        Edit::of(now)
    })
    .await?;
    let refused: Vec<_> = state
        .storage
        .unsettled_changes()
        .await?
        .iter()
        .filter(|row| row.question_id == Some(question.id))
        .filter_map(Change::of)
        .collect();
    if refused.is_empty() {
        return Ok((None, Some(false)));
    }
    let mut put_back = Box::pin(put_back(state, &writer, refused)).await;
    put_back.back.append(&mut put_back.already);
    let outcome = wording::not_kept(&put_back);
    let settled = commit_when_current(state, |read| {
        let mut now = read.to_vec();
        now.retain(|row| row.question_id != Some(question.id));
        Edit {
            now,
            ask: None,
            outcome: outcome.clone().map(|outcome| (question.id, outcome)),
        }
    })
    .await?;
    drop(writer);
    taken.send_apart(state);
    settled.send_apart(state);
    let undone = put_back
        .stayed
        .is_empty()
        .then_some(!put_back.back.is_empty());
    Ok((outcome, undone))
}

/// The rows of other questions that have to go back for those of `question`
/// to: an agent took the model they go back to, or its provider, away since.
fn needed_to_go_back(
    rows: &[UnsettledChange],
    question: Uuid,
    config: &ResolvedConfig,
) -> BTreeSet<String> {
    let unsettled: BTreeMap<_, _> = rows
        .iter()
        .filter(|row| !row.being_saved)
        .filter_map(Change::of)
        .map(|change| (change.way.clone(), change))
        .collect();
    let mut models = BTreeSet::new();
    let mut providers = BTreeSet::new();
    for change in rows
        .iter()
        .filter(|row| row.question_id == Some(question))
        .filter_map(Change::of)
    {
        match change.way {
            Way::DefaultModel => models.extend(change.was["model"].as_str().map(str::to_owned)),
            Way::ConversationModel(_) if change.was["follows_default"] != true => {
                models.extend(change.was["model"].as_str().map(str::to_owned));
            }
            Way::ModelOffered(key) => {
                models.insert(key);
            }
            Way::ModelBehind(_) => {
                providers.extend(change.was["provider_id"].as_str().map(str::to_owned));
            }
            _ => {}
        }
    }
    let mut needed = BTreeSet::new();
    for model in models {
        if ways::is_offered(config, &model) {
            continue;
        }
        for way in [Way::ModelOffered(model.clone()), Way::ModelBehind(model)] {
            if let Some(change) = unsettled.get(&way) {
                providers.extend(change.was["provider_id"].as_str().map(str::to_owned));
                needed.insert(way);
            }
        }
    }
    needed.extend(
        providers
            .into_iter()
            .filter(|id| !config.providers.entries.contains_key(id))
            .map(Way::Provider)
            .filter(|way| unsettled.contains_key(way)),
    );
    needed.iter().map(Way::stored).collect()
}

/// What came of putting values back.
#[derive(Debug, Default)]
pub(crate) struct PutBack {
    /// Each that went back, with what now stands as what it was made.
    pub(crate) back: Vec<Change>,
    /// Each that stood as it was already: put back by a gateway that stopped
    /// before it could say so, or never saved.
    pub(crate) already: Vec<Change>,
    /// Each that stays as the agent made it, and why.
    pub(crate) stayed: Vec<(Change, String)>,
}

/// Put each of `changes` back that is still as the agent made it, together
/// where that can be saved and else each by itself.
async fn put_back(state: &AppState, writer: &Writer, changes: Vec<Change>) -> PutBack {
    let mut done = PutBack::default();
    let (conversations, settings): (Vec<_>, Vec<_>) = changes
        .into_iter()
        .partition(|change| matches!(change.way, Way::ConversationModel(_)));

    let stands = |change: &Change| {
        let now = change.way.standing_in(&state.active_config());
        change.way.same(&now, &change.made)
    };
    let (left, others): (Vec<_>, Vec<_>) = settings.into_iter().partition(stands);
    let config = state.active_config();
    done.already.extend(others.into_iter().filter_map(|change| {
        let made = change.way.standing_in(&config);
        change
            .way
            .same(&made, &change.was)
            .then_some(Change { made, ..change })
    }));

    let mut tries: Vec<Vec<&Change>> = vec![left.iter().collect()];
    // A model goes back to a provider that is there, and a default to a model
    // that is offered.
    let mut apart: BTreeMap<(u8, String), Vec<&Change>> = BTreeMap::new();
    for change in &left {
        let place = match &change.way {
            Way::Provider(id) => (0, id.clone()),
            Way::ModelBehind(key) | Way::ModelOffered(key) => (1, key.clone()),
            Way::DefaultModel | Way::ConversationModel(_) => (2, String::new()),
            Way::Voice(field) => (3, field.clone()),
        };
        apart.entry(place).or_default().push(change);
    }
    if apart.len() > 1 {
        tries.extend(apart.into_values());
    }
    let mut refused: BTreeMap<Way, String> = BTreeMap::new();
    for values in tries {
        let values: Vec<_> = values.into_iter().filter(|change| stands(change)).collect();
        if values.is_empty() {
            continue;
        }
        let (change, agents_addresses) = ways::going_back(&values, &state.active_config());
        // Judged by what then stands: a save can fail in what follows it.
        if let Err(error) =
            crate::settings::put_settings_back(state, Arc::clone(writer), change, &agents_addresses)
                .await
        {
            tracing::warn!(error = error.message(), "a change could not be put back");
            for value in values {
                refused.insert(value.way.clone(), error.message().to_owned());
            }
        }
    }
    let config = state.active_config();
    for change in left {
        let now = change.way.standing_in(&config);
        if change.way.same(&now, &change.made) {
            let why = why_not(&config, &change, refused.remove(&change.way));
            done.stayed.push((change, why));
        } else {
            done.back.push(Change {
                made: now,
                ..change
            });
        }
    }

    for change in conversations {
        match conversation_back(state, writer, &change).await {
            Ok(WentBack::Now(now)) => done.back.push(Change {
                made: json!(now),
                ..change
            }),
            Ok(WentBack::Already(now)) => done.already.push(Change {
                made: json!(now),
                ..change
            }),
            Ok(WentBack::Not) => {}
            Err(error) => {
                let why = why_not(&state.active_config(), &change, Some(error.to_string()));
                done.stayed.push((change, why));
            }
        }
    }
    done
}

/// Put a conversation's model back, where the conversation is still there.
async fn conversation_back(
    state: &AppState,
    writer: &Writer,
    change: &Change,
) -> Result<WentBack, GatewayError> {
    let Way::ConversationModel(session_id) = change.way else {
        return Ok(WentBack::Not);
    };
    if state.storage.get_session(session_id).await?.is_none() {
        return Ok(WentBack::Not);
    }
    let read = |answering: &Value| serde_json::from_value::<Answering>(answering.clone());
    let (Ok(before), Ok(after)) = (read(&change.was), read(&change.made)) else {
        return Ok(WentBack::Not);
    };
    crate::conversation_model::put_back(state, writer, session_id, &before, &after).await
}

/// Why `change` stays, as the person reads it.
fn why_not(config: &ResolvedConfig, change: &Change, refused: Option<String>) -> String {
    let model = change.was["model"].as_str().unwrap_or_default();
    if matches!(change.way, Way::DefaultModel | Way::ConversationModel(_))
        && !model.is_empty()
        && config.models.lookup(model).ok().flatten().is_none()
    {
        return wording::no_longer_offered(model);
    }
    refused.unwrap_or_default()
}

/// Put back each value whose change nobody can answer for: its question went
/// with its conversation, or was never put. Returns what came of it, with the
/// conversation each would have been asked about in.
fn undo_unasked<'a>(
    state: &'a AppState,
    writer: &'a Writer,
) -> BoxFuture<'a, Result<Vec<(Uuid, PutBack)>, GatewayError>> {
    // Boxed, since putting settings back is a save, and a save may come here.
    Box::pin(async move {
        // What was being saved goes back to what stood before that save. The
        // changes before it still have their question.
        let mut undone = undo_rows(state, writer, |row| row.being_saved).await?;
        let mut answerable: BTreeSet<_> = state
            .storage
            .questions_to_follow_up()
            .await?
            .into_iter()
            .map(|question| question.id)
            .collect();
        for row in state.storage.unsettled_changes().await? {
            if let Some(id) = row.question_id
                && state
                    .storage
                    .get_approval(id)
                    .await?
                    .is_some_and(|question| question.state == ApprovalState::Pending)
            {
                answerable.insert(id);
            }
        }
        undone.extend(
            undo_rows(state, writer, |row| {
                !row.question_id.is_some_and(|id| answerable.contains(&id))
            })
            .await?,
        );
        Ok(undone)
    })
}

/// Put back the rows `chosen` picks out, and take them away.
async fn undo_rows(
    state: &AppState,
    writer: &Writer,
    chosen: impl Fn(&UnsettledChange) -> bool,
) -> Result<Vec<(Uuid, PutBack)>, GatewayError> {
    let mut asked_in: BTreeMap<Uuid, Vec<Change>> = BTreeMap::new();
    let rows = state.storage.unsettled_changes().await?;
    let chosen: Vec<_> = rows.into_iter().filter(|row| chosen(row)).collect();
    for row in &chosen {
        asked_in
            .entry(row.asked_in)
            .or_default()
            .extend(Change::of(row));
    }
    let mut undone = Vec::new();
    for (conversation, changes) in asked_in {
        undone.push((
            conversation,
            Box::pin(put_back(state, writer, changes)).await,
        ));
    }
    if !chosen.is_empty() {
        commit_when_current(state, |read| {
            let mut now = read.to_vec();
            now.retain(|row| !chosen.contains(row));
            Edit::of(now)
        })
        .await?
        .send_apart(state);
    }
    Ok(undone)
}

/// Undo each change that nobody can answer for: those left by a gateway that
/// stopped before it could ask, as this one starts, and those whose
/// conversation has been deleted. Whoever is still there is told in the
/// conversation. Returns what stays of the changes whose conversation is
/// gone, a sentence each.
pub(crate) async fn undo_what_nobody_can_answer(state: &AppState) -> Vec<String> {
    let writer = writer(state).await;
    let undone = undo_unasked(state, &writer).await;
    drop(writer);
    let undone = match undone {
        Ok(undone) => undone,
        Err(error) => {
            tracing::error!(%error, "changes nobody can answer for were not all undone; this is tried as Swage next starts");
            return Vec::new();
        }
    };
    let mut stayed = Vec::new();
    for (asked_in, put_back) in undone {
        if matches!(state.storage.get_session(asked_in).await, Ok(None)) {
            stayed.extend(put_back.stayed.iter().map(wording::stays));
        } else {
            tell_of_unasked(state, asked_in, &put_back).await;
        }
    }
    stayed
}

/// Say in `asked_in` what became of a change the person was never asked
/// about. That it was undone holds whether or not anybody hears it.
async fn tell_of_unasked(state: &AppState, asked_in: Uuid, put_back: &PutBack) {
    let Some(content) = wording::never_asked(put_back) else {
        return;
    };
    let told = async {
        let session = state
            .storage
            .get_session(asked_in)
            .await?
            .ok_or(GatewayError::ConversationNotFound { id: asked_in })?;
        let thread = crate::resumption::thread_of(state, asked_in, None).await?;
        crate::service::append_platform_message(
            state,
            crate::service::PlatformMessage {
                session_id: asked_in,
                thread_id: thread.id,
                turn_id: None,
                agent_id: session.agent_id,
                origin: swage_storage::MessageOrigin::Platform,
                content: content.clone(),
            },
        )
        .await?;
        super::chats::say(state, asked_in, &content).await;
        Ok::<_, GatewayError>(())
    };
    if let Err(error) = told.await {
        tracing::warn!(session_id = %asked_in, %error, "could not say in the conversation what became of a change");
    }
}

#[cfg(test)]
mod tests;
