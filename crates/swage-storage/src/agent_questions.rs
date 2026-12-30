//! A question belongs to one turn. All edits in a call are applied together.
//! The person answers a specific version, even when the latest has changed.
//! A decision about access has no representation here.

use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use swage_core::StorageError;
use swage_protocol::client::agent_question::{
    AgentQuestion, PersonAnswer, QuestionProgress, QuestionWording, RespondToQuestion,
};
use uuid::Uuid;

use crate::TurnState;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    pub view: AgentQuestion,
    earlier: Vec<QuestionWording>,
    paused_ms: Option<i64>,
    reviewed: bool,
    /// Unsent notifications. Their ids are also the idempotency keys when
    /// queueing work. A timeout and a later answer are separate arrivals.
    pub arrivals: Vec<Notice>,
    pub chats: Vec<ChatCopy>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatCopy {
    pub chat: crate::model::PendingChannelOrigin,
    pub revision: u32,
    pub delivered_at: Option<DateTime<Utc>>,
    pub message_ids: Vec<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Notice {
    pub id: Uuid,
    pub revision: u32,
    pub answer: Option<PersonAnswer>,
    pub waiting: bool,
}

#[derive(Clone, Debug)]
pub enum Edit {
    Ask {
        wording: QuestionWording,
        wait: bool,
    },
    Revise {
        id: Uuid,
        wording: Option<QuestionWording>,
        wait: bool,
    },
    Withdraw {
        id: Uuid,
    },
}

#[derive(Clone, Debug)]
pub enum Change {
    Edit {
        edits: Vec<Edit>,
        minutes: Option<u32>,
    },
    Respond {
        id: Uuid,
        response: RespondToQuestion,
    },
    Chat {
        id: Uuid,
        copy: ChatCopy,
    },
    /// Reserve the optional questions to be returned at the end of work.
    Review,
    /// The person has sent an unrelated message.
    Release,
    Sent {
        id: Uuid,
        notice: Uuid,
    },
}

#[derive(Clone, Copy, Debug)]
pub enum Scope {
    Open,
    Thread(Uuid),
    Turn(Uuid),
    One(Uuid),
    PendingDelivery,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused {
    Closed,
    Invalid,
    UnknownVersion,
}

pub type Changed = Result<Vec<Record>, Refused>;

#[async_trait]
pub trait AgentQuestionStore: Send + Sync {
    /// Read at the same deadline boundary as a write.
    async fn agent_questions(&self, scope: Scope) -> Result<Vec<Record>, StorageError>;
    async fn change_agent_questions(
        &self,
        turn: Uuid,
        change: Change,
    ) -> Result<Changed, StorageError>;
}

pub struct AskingTurn {
    pub session_id: Uuid,
    pub thread_id: Uuid,
    pub turn_id: Uuid,
    pub agent_id: String,
    pub state: TurnState,
}

fn valid(wording: &QuestionWording) -> bool {
    !wording.question.trim().is_empty()
        && wording.suggestions.iter().enumerate().all(|(index, item)| {
            !item.label.trim().is_empty()
                && !item.explanation.trim().is_empty()
                && !wording.suggestions[..index]
                    .iter()
                    .any(|other| other.label.trim() == item.label.trim())
        })
}

impl Record {
    pub fn open(&self) -> bool {
        self.view.progress == QuestionProgress::Open
    }

    /// A wait chosen at the end of work belongs to the conversation.
    /// The current call can finish and an answer resumes the agent.
    pub fn holds_call(&self) -> bool {
        self.view.waiting && !self.reviewed
    }

    pub fn wording_at(&self, revision: u32) -> Option<&QuestionWording> {
        if revision == self.view.revision {
            Some(&self.view.wording)
        } else {
            self.earlier.get(revision.checked_sub(1)? as usize)
        }
    }

    fn leave_wait(&mut self) {
        self.view.waiting = false;
        self.view.deadline = None;
        self.paused_ms = None;
    }

    fn close(&mut self, progress: QuestionProgress) {
        self.leave_wait();
        self.view.drafting = false;
        self.view.progress = progress;
    }

    fn wait(&mut self, wait: bool, minutes: Option<u32>, now: DateTime<Utc>) {
        if self.view.waiting == wait {
            return;
        }
        if !wait {
            self.leave_wait();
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

    /// A shutdown interrupts the turn but leaves a waiting question with
    /// its conversation. A Stop, failure or limit takes all questions back.
    pub fn refresh(&mut self, state: &TurnState, now: DateTime<Utc>) -> bool {
        let finished = matches!(state, TurnState::Completed | TurnState::Interrupted);
        if state.is_terminal() && !finished {
            let changed = self.open() || !self.arrivals.is_empty();
            if self.open() {
                self.close(QuestionProgress::Unanswered);
            }
            self.arrivals.clear();
            return changed;
        }
        if !self.open() {
            return false;
        }
        let expired = self.view.deadline.is_some_and(|at| now >= at);
        if expired {
            self.leave_wait();
            self.view.timed_out = true;
            self.arrivals.push(Notice {
                id: Uuid::new_v4(),
                revision: self.view.revision,
                answer: None,
                waiting: !self.reviewed,
            });
        }
        if finished && !self.view.waiting && !self.view.drafting {
            self.close(QuestionProgress::Unanswered);
            return true;
        }
        expired
    }

    fn respond(&mut self, response: RespondToQuestion, now: DateTime<Utc>) -> Result<(), Refused> {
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
                self.close(QuestionProgress::Answered {
                    revision,
                    wording: wording.clone(),
                    answer: answer.clone(),
                    answered_at: now,
                });
                self.arrivals.push(Notice {
                    id: Uuid::new_v4(),
                    revision,
                    answer: Some(answer),
                    waiting,
                });
            }
        }
        Ok(())
    }
}

impl AskingTurn {
    /// The caller commits the changed records only on success.
    pub fn apply(&self, rows: &[Record], change: Change, now: DateTime<Utc>) -> Changed {
        let find = |id| {
            rows.iter()
                .find(|q| q.view.id == id && q.view.turn_id == self.turn_id)
        };
        let open = |id| {
            find(id)
                .filter(|q| q.open())
                .cloned()
                .ok_or(Refused::Closed)
        };
        let mut changed = Vec::new();
        match change {
            Change::Edit { edits, minutes } => {
                if self.state.is_terminal() {
                    return Err(Refused::Closed);
                }
                if edits.is_empty() || minutes == Some(0) {
                    return Err(Refused::Invalid);
                }
                for edit in edits {
                    let row = match edit {
                        Edit::Ask { wording, wait } => {
                            if !valid(&wording) {
                                return Err(Refused::Invalid);
                            }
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
                                earlier: Vec::new(),
                                chats: Vec::new(),
                                paused_ms: None,
                                reviewed: false,
                                arrivals: Vec::new(),
                            };
                            row.wait(wait, minutes, now);
                            row
                        }
                        Edit::Revise { id, wording, wait } => {
                            let mut row = open(id)?;
                            if let Some(wording) = wording {
                                if !valid(&wording) {
                                    return Err(Refused::Invalid);
                                }
                                if row.view.wording != wording {
                                    row.earlier
                                        .push(std::mem::replace(&mut row.view.wording, wording));
                                    row.view.revision += 1;
                                }
                            }
                            if row.view.timed_out && wait {
                                return Err(Refused::Closed);
                            }
                            row.wait(wait, minutes, now);
                            row
                        }
                        Edit::Withdraw { id } => {
                            let mut row = open(id)?;
                            row.close(QuestionProgress::Unanswered);
                            row
                        }
                    };
                    if changed
                        .iter()
                        .any(|old: &Record| old.view.id == row.view.id)
                    {
                        return Err(Refused::Invalid);
                    }
                    changed.push(row);
                }
            }
            Change::Respond { id, response } => {
                let mut row = open(id)?;
                row.respond(response, now)?;
                row.refresh(&self.state, now);
                changed.push(row);
            }
            Change::Review | Change::Release => {
                if self.state.is_terminal() {
                    return Err(Refused::Closed);
                }
                for mut row in rows.iter().filter(|q| q.open()).cloned() {
                    if matches!(change, Change::Review) {
                        if row.reviewed || row.view.waiting || row.view.timed_out {
                            continue;
                        }
                        row.reviewed = true;
                    } else {
                        if !row.view.waiting {
                            continue;
                        }
                        row.leave_wait();
                    }
                    changed.push(row);
                }
            }
            Change::Chat { id, copy } => {
                let mut row = open(id)?;
                if copy.delivered_at.is_none() && row.view.revision != copy.revision {
                    return Err(Refused::UnknownVersion);
                }
                row.chats
                    .retain(|prior| prior.chat != copy.chat || prior.revision != copy.revision);
                row.chats.push(copy);
                changed.push(row);
            }
            Change::Sent { id, notice } => {
                let mut row = find(id).cloned().ok_or(Refused::Closed)?;
                row.arrivals.retain(|item| item.id != notice);
                changed.push(row);
            }
        }
        Ok(changed)
    }
}

impl Change {
    pub fn mask(&mut self, mut mask: impl FnMut(&mut String)) {
        match self {
            Self::Edit { edits, .. } => {
                for edit in edits {
                    if let Edit::Ask { wording, .. }
                    | Edit::Revise {
                        wording: Some(wording),
                        ..
                    } = edit
                    {
                        mask(&mut wording.question);
                        for suggestion in &mut wording.suggestions {
                            mask(&mut suggestion.label);
                            mask(&mut suggestion.explanation);
                        }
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
