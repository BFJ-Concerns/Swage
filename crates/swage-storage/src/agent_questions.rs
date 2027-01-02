//! A question belongs to one turn, that of the agent which last changed it.
//! All edits in a call are applied together.
//! The person answers a specific version, even when the latest has changed.
//! A decision about access has no representation here.

use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use swage_core::StorageError;
use swage_protocol::client::agent_question::{
    AgentQuestion, PersonAnswer, QuestionProgress, QuestionWording, RespondToQuestion,
    SuggestedAnswer,
};
use uuid::Uuid;

use crate::TurnState;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    pub view: AgentQuestion,
    /// What an agent calls the question by, counted within the session.
    pub number: u32,
    earlier: Vec<QuestionWording>,
    paused_ms: Option<i64>,
    /// While it waits, whether the call that made it wait stays for the
    /// answer. A wait no call stays for belongs to the conversation.
    held: bool,
    /// When the agent was shown it as it finished.
    pub reviewed_at: Option<DateTime<Utc>>,
    /// Whether the agent took the work up again after it was shown it.
    worked_on: bool,
    withdrawn: bool,
    /// When Swage closed it. Nothing tells a chat that was shown it.
    pub closed_at: Option<DateTime<Utc>>,
    /// The chat whose reply closed it.
    pub answered_from: Option<crate::PendingChannelOrigin>,
    /// What the answer is delivered as, and the turn that took it while
    /// still at work. That turn's own reply is what came of the answer.
    pub answered_as: Option<Uuid>,
    pub heard_in: Option<Uuid>,
    /// Unsent notifications. Their ids are also the idempotency keys when
    /// queueing work. A timeout and a later answer are separate arrivals.
    pub arrivals: Vec<Notice>,
    pub route: QuestionRoute,
    pub chats: Vec<ChatCopy>,
}

/// A run may be pruned while its question is still waiting.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionRoute {
    pub schedules: Vec<crate::ResumedScheduleRouting>,
    pub links: Vec<QuestionLink>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionLink {
    pub chat: crate::model::PendingChannelOrigin,
    /// Only a chat linked to the asking conversation depends on that
    /// conversation. A reporting chat may lose and reopen its own.
    pub asking_session: Option<Uuid>,
    pub linked_at: DateTime<Utc>,
    pub topic_id: Uuid,
    pub agent_id: String,
}

impl QuestionLink {
    pub fn matches(&self, link: &crate::model::ChannelLink) -> bool {
        self.linked_at == link.linked_at
            && self.topic_id == link.topic_id
            && self.agent_id == link.agent_id
            && self
                .asking_session
                .is_none_or(|id| link.session_id == Some(id))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatCopy {
    pub chat: crate::model::PendingChannelOrigin,
    pub revision: u32,
    /// The person can have read some of it from here on.
    pub started_at: DateTime<Utc>,
    pub delivered_at: Option<DateTime<Utc>>,
    pub message_ids: Vec<i64>,
    /// A send may have reached Telegram before the gateway stopped.
    pub pending: Option<PendingPart>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingPart {
    pub digest: Vec<u8>,
    pub last: bool,
    pub started_at: DateTime<Utc>,
}

impl ChatCopy {
    /// Whether any of it may have gone out.
    pub fn begun(&self) -> bool {
        self.delivered_at.is_some() || self.pending.is_some() || !self.message_ids.is_empty()
    }
}

/// What is kept of a question whose conversation is gone: that this chat was
/// shown it, and when it closed. None of its words.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemovedCopy {
    pub copy: ChatCopy,
    pub closed_at: DateTime<Utc>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Notice {
    pub id: Uuid,
    pub revision: u32,
    pub answer: Option<PersonAnswer>,
    /// A code can confirm receipt in this chat without identifying
    /// which of several copies of the same wording the person saw.
    pub answered_from: Option<crate::PendingChannelOrigin>,
    pub waiting: bool,
    /// The waiting call that returned this. The person's answer has reached
    /// the agent only once that call's result is on record.
    pub taken_by: Option<Uuid>,
}

#[derive(Clone, Debug)]
pub enum Edit {
    Ask {
        wording: QuestionWording,
        wait: bool,
    },
    /// What is left out stays as it is.
    Revise {
        number: u32,
        question: Option<String>,
        suggestions: Option<Vec<SuggestedAnswer>>,
        multiple: Option<bool>,
        wait: Option<bool>,
    },
    Withdraw {
        number: u32,
    },
}

#[derive(Clone, Debug)]
pub enum Change {
    Edit {
        turn: Uuid,
        /// Whether the call stays for the answers it waits for.
        hold: bool,
        edits: Vec<Edit>,
        route: QuestionRoute,
        minutes: Option<u32>,
    },
    Respond {
        id: Uuid,
        response: RespondToQuestion,
        source: Option<crate::model::ChatAnswerSource>,
    },
    Chat {
        id: Uuid,
        copy: ChatCopy,
    },
    Sending {
        id: Uuid,
        copy: usize,
        part: PendingPart,
    },
    Received {
        id: Uuid,
        copy: usize,
        /// A native reply can supply a lost receipt for the pending part.
        receipt: Option<(Vec<u8>, i64)>,
    },
    /// The chat took none of this copy.
    NotSent {
        id: Uuid,
        copy: usize,
    },
    /// Keep that the agent is shown its optional questions as it finishes.
    Review {
        turn: Uuid,
    },
    /// The turn's reply no longer ends it: the work goes on.
    WorkGoesOn {
        turn: Uuid,
    },
    /// The call that stayed for these has gone. What it waited for reaches
    /// the agent some other way.
    Abandon {
        turn: Uuid,
        questions: Vec<Uuid>,
    },
    /// The queue has the notice.
    Queued {
        id: Uuid,
        notice: Uuid,
    },
    /// The waiting call recorded as `call` returns the notice.
    Taken {
        id: Uuid,
        notice: Uuid,
        call: Uuid,
    },
}

/// Whose turn a change is made in.
#[derive(Clone, Copy, Debug)]
pub enum ChangedIn {
    Turn(Uuid),
    /// The turn the question belongs to now.
    TurnOf(Uuid),
}

#[derive(Clone, Debug)]
pub enum Scope {
    Open,
    Session(Uuid),
    Thread(Uuid),
    Turn(Uuid),
    One(Uuid),
    PendingDelivery,
    Chat(crate::model::PendingChannelOrigin),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refused {
    Closed,
    Invalid,
    UnknownVersion,
    /// One of an agent's edits, by its place in the call, counted from zero.
    Edit {
        at: usize,
        fault: EditFault,
    },
}

/// How a turn ended, for the questions it asked. A turn can read as completed
/// or interrupted though its work was ended: a Stop was accepted as it came
/// to its end, or a wait for the person's permission ran out. Only the gateway
/// stopping leaves the work to go on.
pub fn ending(state: TurnState, reason: Option<&str>, stopped: bool) -> TurnState {
    let ended = state == TurnState::Interrupted
        && reason.is_some_and(|reason| {
            ![
                crate::model::TURN_SHUTDOWN_REASON,
                crate::model::TURN_RECOVERY_REASON,
            ]
            .contains(&reason)
        });
    if stopped || ended {
        TurnState::Cancelled
    } else {
        state
    }
}

/// What became of the call that took a notice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TakingCall {
    Running,
    /// Its result is on record, so the agent has what it took.
    Returned,
    /// It ended without one.
    Lost,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditFault {
    NoText,
    /// A suggestion without its label or explanation, counted from zero.
    Incomplete(usize),
    LabelsAlike(String),
    NamedTwice,
    Unknown,
    Answered,
    Withdrawn,
    Closed,
    /// Closed, after the person's time limit on it had passed.
    RanOut,
    CannotWaitAgain,
}

pub type Changed = Result<Vec<Record>, Refused>;

#[async_trait]
pub trait AgentQuestionStore: Send + Sync {
    /// Read at the same deadline boundary as a write.
    async fn agent_questions(&self, scope: Scope) -> Result<Vec<Record>, StorageError>;
    async fn change_agent_questions(&self, change: Change) -> Result<Changed, StorageError>;
    /// The copies `chat` was sent of questions that no longer exist, apart
    /// from those it answered.
    async fn removed_question_copies(
        &self,
        chat: &crate::model::PendingChannelOrigin,
    ) -> Result<Vec<RemovedCopy>, StorageError>;
}

pub struct AskingTurn {
    pub session_id: Uuid,
    pub thread_id: Uuid,
    pub turn_id: Uuid,
    pub agent_id: String,
    pub state: TurnState,
    /// The session's next question gets this number.
    pub next_number: u32,
}

fn check(wording: &QuestionWording) -> Result<(), EditFault> {
    if wording.question.trim().is_empty() {
        return Err(EditFault::NoText);
    }
    for (index, item) in wording.suggestions.iter().enumerate() {
        let label = item.label.trim();
        if label.is_empty() || item.explanation.trim().is_empty() {
            return Err(EditFault::Incomplete(index));
        }
        if wording.suggestions[..index]
            .iter()
            .any(|other| other.label.trim() == label)
        {
            return Err(EditFault::LabelsAlike(label.to_owned()));
        }
    }
    Ok(())
}

impl Record {
    pub fn open(&self) -> bool {
        self.view.progress == QuestionProgress::Open
    }

    pub fn answered(&self) -> bool {
        matches!(self.view.progress, QuestionProgress::Answered { .. })
    }

    /// Whether the agent took it back.
    pub fn withdrawn(&self) -> bool {
        self.withdrawn
    }

    /// Whether the agent is still to be shown it as it finishes.
    pub fn to_review(&self) -> bool {
        self.open() && self.reviewed_at.is_none() && !self.view.waiting && !self.view.timed_out
    }

    pub fn holds_call(&self) -> bool {
        self.view.waiting && self.held
    }

    /// When the agent was shown it, while the reply it had given then still
    /// ends its turn.
    pub fn settling_since(&self) -> Option<DateTime<Utc>> {
        self.reviewed_at.filter(|_| !self.worked_on)
    }

    pub fn wording_at(&self, revision: u32) -> Option<&QuestionWording> {
        if revision == self.view.revision {
            Some(&self.view.wording)
        } else {
            self.earlier.get(revision.checked_sub(1)? as usize)
        }
    }

    /// Whether `chat` has the whole of the question as it now reads. A send
    /// that stopped part-way, or never began, leaves it owing.
    pub fn whole_in(&self, chat: &crate::model::PendingChannelOrigin) -> bool {
        self.chats
            .iter()
            .rfind(|copy| copy.chat == *chat && copy.revision == self.view.revision)
            .is_some_and(|copy| copy.delivered_at.is_some())
    }

    fn leave_wait(&mut self) {
        self.view.waiting = false;
        self.view.deadline = None;
        self.paused_ms = None;
    }

    fn close(&mut self, progress: QuestionProgress, now: DateTime<Utc>) {
        self.leave_wait();
        self.closed_at = Some(now);
        self.view.drafting = false;
        self.view.progress = progress;
    }

    fn wait(&mut self, wait: bool, hold: bool, minutes: Option<u32>, now: DateTime<Utc>) {
        if !wait {
            self.leave_wait();
            return;
        }
        // One that waited already, as an earlier turn can leave it, waits as
        // this call can, with its time running on.
        self.held = hold;
        if self.view.waiting {
            return;
        }
        self.view.waiting = true;
        if let Some(minutes) = minutes {
            let duration = Duration::minutes(i64::from(minutes));
            if self.view.drafting {
                self.paused_ms = Some(duration.num_milliseconds());
            } else {
                self.view.deadline = Some(now + duration);
            }
        }
    }

    /// Go on without the answer a call stays for. The message can change what
    /// the agent decided when it was shown this, so it is shown again.
    pub fn let_go(&mut self) {
        self.leave_wait();
        self.reviewed_at = None;
        self.worked_on = false;
    }

    /// A shutdown interrupts the turn but leaves a waiting question with
    /// its conversation. A Stop, failure or limit takes all questions back.
    /// `state` is the turn's [`ending`]. Settle the calls that took notices
    /// first ([`Self::account_for_taken`]).
    pub fn refresh(&mut self, state: &TurnState, now: DateTime<Utc>) -> bool {
        let finished = matches!(state, TurnState::Completed | TurnState::Interrupted);
        if state.is_terminal() && !finished {
            let changed = self.open() || !self.arrivals.is_empty();
            if self.open() {
                self.close(QuestionProgress::Unanswered, now);
            }
            if self.arrivals.iter().any(|notice| notice.answer.is_some()) {
                self.heard_in = Some(self.view.turn_id);
            }
            self.arrivals.clear();
            return changed;
        }
        if !self.open() {
            return false;
        }
        let expired = self.view.deadline.is_some_and(|at| now >= at);
        if expired {
            let waiting = self.holds_call();
            self.leave_wait();
            self.view.timed_out = true;
            self.arrivals.push(Notice {
                id: Uuid::new_v4(),
                revision: self.view.revision,
                answer: None,
                answered_from: None,
                waiting,
                taken_by: None,
            });
        }
        if finished && !self.view.waiting && !self.view.drafting {
            self.close(QuestionProgress::Unanswered, now);
            return true;
        }
        expired
    }

    fn respond(
        &mut self,
        response: RespondToQuestion,
        answered_from: Option<crate::PendingChannelOrigin>,
        now: DateTime<Utc>,
    ) -> Result<(), Refused> {
        let revision = match response {
            RespondToQuestion::Begin { revision }
            | RespondToQuestion::Discard { revision }
            | RespondToQuestion::Send { revision, .. } => revision,
        };
        let wording = self.wording_at(revision).ok_or(Refused::UnknownVersion)?;
        match response {
            RespondToQuestion::Begin { .. } => {
                self.view.drafting = true;
                if let Some(deadline) = self.view.deadline.take() {
                    self.paused_ms = Some((deadline - now).num_milliseconds().max(1));
                }
            }
            RespondToQuestion::Discard { .. } => {
                self.view.drafting = false;
                if let Some(ms) = self.paused_ms.take() {
                    self.view.deadline = Some(now + Duration::milliseconds(ms));
                }
            }
            RespondToQuestion::Send { answer, .. } => {
                match &answer {
                    PersonAnswer::Text { text } if text.trim().is_empty() => {
                        return Err(Refused::Invalid);
                    }
                    PersonAnswer::Choices { indices }
                        if indices.is_empty()
                            || (!wording.multiple && indices.len() > 1)
                            || indices.iter().enumerate().any(|(i, value)| {
                                *value as usize >= wording.suggestions.len()
                                    || indices[..i].contains(value)
                            }) =>
                    {
                        return Err(Refused::Invalid);
                    }
                    _ => {}
                }
                let waiting = self.holds_call();
                let progress = QuestionProgress::Answered {
                    revision,
                    wording: wording.clone(),
                    answer: answer.clone(),
                    answered_at: now,
                };
                self.close(progress, now);
                self.answered_from.clone_from(&answered_from);
                // Word that the time ran out is no longer true, unless a call
                // has it already.
                self.arrivals
                    .retain(|notice| notice.answer.is_some() || notice.taken_by.is_some());
                let id = Uuid::new_v4();
                self.answered_as = Some(id);
                self.arrivals.push(Notice {
                    id,
                    revision,
                    answer: Some(answer),
                    answered_from,
                    waiting,
                    taken_by: None,
                });
            }
        }
        Ok(())
    }

    /// Settle the notices that calls of the turn had taken. One whose call
    /// returned reached the agent, and one whose call was lost is owed again,
    /// whether the turn goes on or is `over`.
    pub fn account_for_taken<E>(
        &mut self,
        over: bool,
        mut became: impl FnMut(Uuid) -> Result<TakingCall, E>,
    ) -> Result<bool, E> {
        let mut settled = false;
        let mut kept = Vec::new();
        for mut notice in std::mem::take(&mut self.arrivals) {
            if let Some(call) = notice.taken_by {
                match became(call)? {
                    TakingCall::Running if !over => {}
                    TakingCall::Returned => {
                        settled = true;
                        if notice.answer.is_some() {
                            self.heard_in = Some(self.view.turn_id);
                        }
                        continue;
                    }
                    TakingCall::Running | TakingCall::Lost => {
                        settled = true;
                        notice.taken_by = None;
                        notice.waiting = false;
                    }
                }
            }
            kept.push(notice);
        }
        self.arrivals = kept;
        Ok(settled)
    }
}

impl AskingTurn {
    /// `rows` are the questions of the turn's thread, and the caller commits
    /// the changed records only on success.
    pub fn apply(&self, rows: &[Record], change: Change, now: DateTime<Utc>) -> Changed {
        let find = |id| rows.iter().find(|q| q.view.id == id);
        let open = |id| {
            find(id)
                .filter(|q| q.open())
                .cloned()
                .ok_or(Refused::Closed)
        };
        let mut changed = Vec::new();
        match change {
            Change::Edit {
                hold,
                edits,
                route,
                minutes,
                ..
            } => {
                if self.state.is_terminal() {
                    return Err(Refused::Closed);
                }
                if edits.is_empty() || minutes == Some(0) {
                    return Err(Refused::Invalid);
                }
                let mut next_number = self.next_number;
                for (at, edit) in edits.into_iter().enumerate() {
                    let mut row = self
                        .edited(rows, &changed, edit, next_number, hold, minutes, now)
                        .map_err(|fault| Refused::Edit { at, fault })?;
                    if row.number == next_number {
                        row.route.clone_from(&route);
                        next_number += 1;
                    }
                    changed.push(row);
                }
            }
            Change::Respond {
                id,
                response,
                source,
            } => {
                let mut row = open(id)?;
                row.respond(response, source.map(|s| s.chat), now)?;
                row.refresh(&self.state, now);
                changed.push(row);
            }
            Change::WorkGoesOn { .. } => {
                let shown = rows
                    .iter()
                    .filter(|q| q.view.turn_id == self.turn_id && q.settling_since().is_some());
                changed.extend(shown.cloned().map(|mut row| {
                    row.worked_on = true;
                    row
                }));
            }
            Change::Review { .. } => {
                if self.state.is_terminal() {
                    return Err(Refused::Closed);
                }
                let own = rows
                    .iter()
                    .filter(|q| q.view.turn_id == self.turn_id && q.to_review());
                changed.extend(own.cloned().map(|mut row| {
                    row.reviewed_at = Some(now);
                    row
                }));
            }
            Change::Abandon { questions, .. } => {
                for row in rows.iter().filter(|q| questions.contains(&q.view.id)) {
                    let mut row = row.clone();
                    // What an ended turn left waiting waits on for the
                    // conversation.
                    if row.holds_call() && !self.state.is_terminal() {
                        row.let_go();
                    }
                    for notice in &mut row.arrivals {
                        notice.waiting &= notice.taken_by.is_some();
                    }
                    changed.push(row);
                }
            }
            Change::Chat { id, copy } => {
                let mut row = open(id)?;
                if row.view.revision != copy.revision {
                    return Err(Refused::UnknownVersion);
                }
                // Never reuse a place, even for two sends of the same wording.
                row.chats.push(copy);
                changed.push(row);
            }
            Change::Sending { id, copy, part } => {
                let mut row = open(id)?;
                let chat = row.chats.get_mut(copy).ok_or(Refused::Invalid)?;
                if chat.revision != row.view.revision
                    || chat.pending.is_some()
                    || chat.delivered_at.is_some()
                {
                    return Err(Refused::Invalid);
                }
                chat.pending = Some(part);
                changed.push(row);
            }
            Change::Received { id, copy, receipt } => {
                // Even after closure, a late reply must be recognised.
                let mut row = find(id).cloned().ok_or(Refused::Closed)?;
                let chat = row.chats.get_mut(copy).ok_or(Refused::Invalid)?;
                if let Some((digest, message)) = receipt {
                    if chat.message_ids.contains(&message) {
                        return Ok(Vec::new());
                    }
                    let part = chat
                        .pending
                        .take()
                        .filter(|p| p.digest == digest)
                        .ok_or(Refused::Invalid)?;
                    chat.message_ids.push(message);
                    if part.last {
                        chat.delivered_at = Some(part.started_at);
                    }
                } else {
                    chat.delivered_at = Some(now);
                }
                changed.push(row);
            }
            Change::NotSent { id, copy } => {
                let mut row = find(id).cloned().ok_or(Refused::Closed)?;
                let chat = row.chats.get_mut(copy).ok_or(Refused::Invalid)?;
                if chat.message_ids.is_empty() {
                    chat.pending = None;
                }
                changed.push(row);
            }
            Change::Queued { id, notice } => {
                let mut row = find(id).cloned().ok_or(Refused::Closed)?;
                row.arrivals.retain(|item| item.id != notice);
                changed.push(row);
            }
            Change::Taken { id, notice, call } => {
                let mut row = find(id).cloned().ok_or(Refused::Closed)?;
                for item in row.arrivals.iter_mut().filter(|item| item.id == notice) {
                    item.taken_by = Some(call);
                }
                changed.push(row);
            }
        }
        Ok(changed)
    }

    fn edited(
        &self,
        rows: &[Record],
        changed: &[Record],
        edit: Edit,
        next_number: u32,
        hold: bool,
        minutes: Option<u32>,
        now: DateTime<Utc>,
    ) -> Result<Record, EditFault> {
        let open = |number| {
            if changed.iter().any(|row| row.number == number) {
                return Err(EditFault::NamedTwice);
            }
            let row = rows
                .iter()
                .find(|row| row.number == number)
                .ok_or(EditFault::Unknown)?;
            match row.view.progress {
                QuestionProgress::Open => Ok(row.clone()),
                QuestionProgress::Answered { .. } => Err(EditFault::Answered),
                QuestionProgress::Unanswered if row.withdrawn => Err(EditFault::Withdrawn),
                QuestionProgress::Unanswered if row.view.timed_out => Err(EditFault::RanOut),
                QuestionProgress::Unanswered => Err(EditFault::Closed),
            }
        };
        match edit {
            Edit::Ask { wording, wait } => {
                check(&wording)?;
                let mut row = Record {
                    view: AgentQuestion {
                        id: Uuid::new_v4(),
                        session_id: self.session_id,
                        thread_id: self.thread_id,
                        turn_id: self.turn_id,
                        agent_id: self.agent_id.clone(),
                        asked_at: now,
                        revision: 1,
                        wording,
                        waiting: false,
                        drafting: false,
                        deadline: None,
                        timed_out: false,
                        progress: QuestionProgress::Open,
                    },
                    number: next_number,
                    earlier: Vec::new(),
                    route: QuestionRoute::default(),
                    chats: Vec::new(),
                    paused_ms: None,
                    held: false,
                    reviewed_at: None,
                    worked_on: false,
                    withdrawn: false,
                    closed_at: None,
                    answered_from: None,
                    answered_as: None,
                    heard_in: None,
                    arrivals: Vec::new(),
                };
                row.wait(wait, hold, minutes, now);
                Ok(row)
            }
            Edit::Revise {
                number,
                question,
                suggestions,
                multiple,
                wait,
            } => {
                let mut row = open(number)?;
                let current = row.view.wording.clone();
                let wording = QuestionWording {
                    question: question.unwrap_or(current.question),
                    suggestions: suggestions.unwrap_or(current.suggestions),
                    multiple: multiple.unwrap_or(current.multiple),
                };
                check(&wording)?;
                if row.view.timed_out && wait == Some(true) {
                    return Err(EditFault::CannotWaitAgain);
                }
                // A question an earlier turn left with the conversation goes
                // on as this turn's, which its answer then reaches.
                if row.view.turn_id != self.turn_id {
                    row.view.turn_id = self.turn_id;
                    row.view.agent_id.clone_from(&self.agent_id);
                    row.reviewed_at = None;
                    row.worked_on = false;
                }
                if row.view.wording != wording {
                    row.earlier
                        .push(std::mem::replace(&mut row.view.wording, wording));
                    row.view.revision += 1;
                }
                row.wait(wait.unwrap_or(row.view.waiting), hold, minutes, now);
                Ok(row)
            }
            Edit::Withdraw { number } => {
                let mut row = open(number)?;
                row.close(QuestionProgress::Unanswered, now);
                row.withdrawn = true;
                Ok(row)
            }
        }
    }
}

impl Change {
    pub fn made_in(&self) -> ChangedIn {
        match self {
            Self::Edit { turn, .. }
            | Self::Review { turn }
            | Self::WorkGoesOn { turn }
            | Self::Abandon { turn, .. } => ChangedIn::Turn(*turn),
            Self::Respond { id, .. }
            | Self::Chat { id, .. }
            | Self::Sending { id, .. }
            | Self::Received { id, .. }
            | Self::NotSent { id, .. }
            | Self::Queued { id, .. }
            | Self::Taken { id, .. } => ChangedIn::TurnOf(*id),
        }
    }

    pub fn mask(&mut self, mut mask: impl FnMut(&mut String)) {
        match self {
            Self::Edit { edits, .. } => {
                for edit in edits {
                    let (question, suggestions) = match edit {
                        Edit::Ask { wording, .. } => {
                            (Some(&mut wording.question), Some(&mut wording.suggestions))
                        }
                        Edit::Revise {
                            question,
                            suggestions,
                            ..
                        } => (question.as_mut(), suggestions.as_mut()),
                        Edit::Withdraw { .. } => (None, None),
                    };
                    if let Some(question) = question {
                        mask(question);
                    }
                    for suggestion in suggestions.into_iter().flatten() {
                        mask(&mut suggestion.label);
                        mask(&mut suggestion.explanation);
                    }
                }
            }
            Self::Respond {
                response:
                    RespondToQuestion::Send {
                        answer: PersonAnswer::Text { text },
                        ..
                    },
                ..
            } => mask(text),
            _ => {}
        }
    }
}
