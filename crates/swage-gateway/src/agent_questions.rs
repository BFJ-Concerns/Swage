//! The conversation side of an agent asking for information. A live call
//! receives the answers it waited for directly. Everything else is delivered
//! through the same durable queue as a steer or a resumed permission request.

pub(crate) mod chats;
pub(crate) mod words;

use std::sync::Arc;

use async_trait::async_trait;
use swage_agent::{
    AgentError,
    context::TurnExecutionContext,
    continuation::{CompletedReply, Continuation, ContinueTurn, ReplyText},
};
use swage_core::{GatewayError, StorageError};
use swage_protocol::client::agent_question::{AgentQuestion, QuestionProgress};
use swage_storage::{
    MessageOrigin, SessionOrigin, Storage, ThreadStore,
    agent_questions::{Change, Edit, Notice, Record, Refused, Scope},
};
use uuid::Uuid;

use crate::{
    resumption, service::announce_session_updated, state::AppState, websocket::ServerEvent,
};

/// The tool supplies edits only. The timeout and whether anyone can wait
/// inside the call come from Swage.
pub async fn ask(
    state: &AppState,
    execution: &TurnExecutionContext,
    edits: Vec<Edit>,
) -> Result<Result<Vec<AgentQuestion>, Refused>, GatewayError> {
    let storage = state.storage.as_ref();
    let Some(session) = storage.get_session(execution.session_id).await? else {
        return Ok(Err(Refused::Closed));
    };
    if !matches!(
        session.origin,
        SessionOrigin::Direct | SessionOrigin::ScheduleRun { .. }
    ) || ThreadStore::get(storage, execution.thread_id)
        .await?
        .is_none_or(|thread| thread.session_id != execution.session_id)
    {
        return Ok(Err(Refused::Invalid));
    }
    let Some(turn) = storage.get_turn(execution.turn_id).await? else {
        return Ok(Err(Refused::Closed));
    };
    if turn.thread_id != execution.thread_id
        || state
            .turn_ownership
            .session(session.id)
            .is_stopping(turn.id)
            .await
    {
        return Ok(Err(Refused::Closed));
    }
    let minutes = state.active_config().runtime.hitl.question_minutes;
    let mut signals = state.broadcast.subscribe();
    let rows = match storage
        .change_agent_questions(turn.id, Change::Edit { edits, minutes })
        .await?
    {
        Ok(rows) => rows,
        Err(reason) => return Ok(Err(reason)),
    };
    let mut result = Vec::new();
    let mut held = Vec::new();
    for row in rows {
        publish(state, &row).await?;
        if row.open() {
            chats::tell_of(state, &row.view);
        }
        if turn.attribution.attended && row.holds_call() {
            held.push(result.len());
        }
        result.push(row.view);
    }
    while !held.is_empty() {
        tokio::select! {
            () = state.shutdown_signal.cancelled() => break,
            signal = signals.recv() => match signal {
                Ok(ServerEvent::SessionUpdated {session_id}) if session_id == session.id => {}
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                Ok(_) => continue,
            }
        }
        let now = storage.agent_questions(Scope::Turn(turn.id)).await?;
        for &index in &held {
            let view = &mut result[index];
            let Some(row) = now.iter().find(|q| q.view.id == view.id) else {
                return Ok(Err(Refused::Closed));
            };
            *view = row.view.clone();
            for notice in row.arrivals.iter().filter(|n| n.waiting) {
                *view = snapshot(row, notice)?;
                sent(storage, row, notice).await?;
            }
        }
        held.retain(|&index| result[index].waiting);
    }
    Ok(Ok(result))
}

async fn sent(storage: &dyn Storage, row: &Record, notice: &Notice) -> Result<(), StorageError> {
    let _settled = storage
        .change_agent_questions(
            row.view.turn_id,
            Change::Sent {
                id: row.view.id,
                notice: notice.id,
            },
        )
        .await?;
    Ok(())
}

pub(crate) async fn release(state: &AppState, turn: Uuid) -> Result<(), GatewayError> {
    if let Ok(rows) = state
        .storage
        .change_agent_questions(turn, Change::Release)
        .await?
        && let Some(row) = rows.first()
    {
        announce_session_updated(&state.broadcast, row.view.session_id);
    }
    Ok(())
}

/// Until the caller renders the answer, keep only the submitted data and
/// the matching wording. A timer never borrows a later answer.
fn snapshot(row: &Record, notice: &Notice) -> Result<AgentQuestion, GatewayError> {
    let mut view = row.view.clone();
    if notice.answer.is_none() {
        view.progress = QuestionProgress::Unanswered;
        view.wording = row
            .wording_at(notice.revision)
            .ok_or_else(|| GatewayError::RuntimeError("Missing question wording".into()))?
            .clone();
        view.revision = notice.revision;
    }
    Ok(view)
}

async fn deliver(state: &AppState, row: &Record) -> Result<(), GatewayError> {
    let view = &row.view;
    for notice in &row.arrivals {
        if notice.waiting
            && state.turn_ownership.session(view.session_id).holder().await == Some(view.turn_id)
            && state
                .storage
                .get_turn(view.turn_id)
                .await?
                .is_some_and(|t| t.attribution.attended && !t.state.is_terminal())
        {
            continue;
        }
        // Publishing wakes the call before delivery runs. It may have
        // taken this very answer and released its turn in the meantime.
        if notice.waiting
            && !state
                .storage
                .agent_questions(Scope::One(view.id))
                .await?
                .iter()
                .any(|current| current.arrivals.iter().any(|n| n.id == notice.id))
        {
            continue;
        }
        // Keep the submitted data paired with the copy it belongs to.
        // In particular a later revision must not relabel a choice.
        let wording = row
            .wording_at(notice.revision)
            .ok_or_else(|| GatewayError::RuntimeError("Missing question wording".into()))?;
        let word = serde_json::json!({
            "question_id": view.id, "revision": notice.revision, "wording": wording,
            "answer": notice.answer, "timed_out": notice.answer.is_none()
        })
        .to_string();
        let answer = resumption::Answered {
            kind: "agent_question",
            id: notice.id,
            asked_in: Some(view.turn_id),
            schedules: &[],
            asked_at: row
                .chats
                .iter()
                .filter(|copy| copy.revision == notice.revision && copy.delivered_at.is_some())
                .map(|copy| copy.chat.clone())
                .collect(),
            word: &word,
        };
        if notice.answer.is_some() {
            resumption::queue_answer(state, view.session_id, answer, MessageOrigin::User).await?;
        } else {
            resumption::take_up(state, view.session_id, answer).await?;
        }
        sent(state.storage.as_ref(), row, notice).await?;
    }
    Ok(())
}

pub(crate) async fn publish(state: &AppState, row: &Record) -> Result<(), GatewayError> {
    announce_session_updated(&state.broadcast, row.view.session_id);
    arm(state, &row.view);
    deliver(state, row).await
}

fn arm(state: &AppState, view: &AgentQuestion) {
    let Some(deadline) = view.deadline else {
        return;
    };
    let state = state.clone();
    let (id, session) = (view.id, view.session_id);
    let mut signals = state.broadcast.subscribe();
    tokio::spawn(async move {
        loop {
            let delay = (deadline - chrono::Utc::now()).to_std().unwrap_or_default();
            tokio::select! {
                () = state.shutdown_signal.cancelled() => return,
                () = tokio::time::sleep(delay) => {}
                signal = signals.recv() => match signal {
                    Ok(ServerEvent::SessionUpdated {session_id}) if session_id == session => {}
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                    Ok(_) => continue,
                }
            }
            match state.storage.agent_questions(Scope::One(id)).await {
                Ok(mut records) => {
                    let Some(row) = records.pop() else {
                        return;
                    };
                    if row.view.deadline == Some(deadline) {
                        continue;
                    }
                    if row.view.timed_out {
                        announce_session_updated(&state.broadcast, session);
                        if let Err(error) = deliver(&state, &row).await {
                            tracing::warn!(%id,%error,"could not deliver question timeout");
                        }
                    }
                }
                Err(error) => tracing::warn!(%id,%error,"could not check question timeout"),
            }
            return;
        }
    });
}

pub(crate) async fn restore(state: &AppState) -> Result<(), StorageError> {
    for row in state.storage.agent_questions(Scope::Open).await? {
        arm(state, &row.view);
    }
    let due = state
        .storage
        .agent_questions(Scope::PendingDelivery)
        .await?;
    let state = state.clone();
    tokio::spawn(async move {
        for row in due {
            if let Err(error) = deliver(&state, &row).await {
                tracing::warn!(id = %row.view.id,%error,"could not resume after a question");
            }
        }
    });
    Ok(())
}

/// The final review is supplied by the caller, separate from deciding
/// which questions are owed one. Give an empty tool ending its closing
/// account first. A silent review itself never needs a closing account.
pub struct Review {
    pub storage: Arc<dyn Storage>,
    pub render: fn(&[AgentQuestion]) -> String,
}

#[async_trait]
impl ContinueTurn for Review {
    async fn after_reply(
        &self,
        reply: CompletedReply<'_>,
    ) -> Result<Option<Continuation>, AgentError> {
        if reply.closing_account_due {
            return Ok(None);
        }
        let rows = self
            .storage
            .change_agent_questions(reply.execution.turn_id, Change::Review)
            .await?;
        let Ok(rows) = rows else {
            return Ok(None);
        };
        if rows.is_empty() {
            return Ok(None);
        }
        let questions: Vec<_> = rows.into_iter().map(|row| row.view).collect();
        Ok(Some(Continuation {
            prompt: (self.render)(&questions),
            text: ReplyText::OnlyWithCalls,
        }))
    }
}

#[cfg(test)]
mod tests;
