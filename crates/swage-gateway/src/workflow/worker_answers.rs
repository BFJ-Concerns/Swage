//! A question left by a worker belongs to its call. The asking turn and
//! its answers are both durable, so replay can wait on the same questions
//! without sending the original task again.

use swage_protocol::client::question::{QuestionOwner, QuestionSubject};
use swage_storage::{ApprovalRequest, ApprovalState, Storage, WorkflowJournalRecord};
use swage_workflow::{AgentSessionRef, WorkflowHostError};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::agent_call::WorkerPlace;
use super::journal::recorded_dispatch_attempts;
use crate::question::waiting;
use crate::state::AppState;
use crate::websocket::ServerEvent;

pub(crate) fn asks_for_work(question: &ApprovalRequest) -> bool {
    matches!(question.owner, QuestionOwner::Session(_))
        && waiting::asked_in(question).is_some()
        && !matches!(
            question.subject,
            QuestionSubject::KeepChange { .. }
                | QuestionSubject::ScheduleNeeds { .. }
                | QuestionSubject::Unrestricted
        )
}

async fn questions(
    storage: &dyn Storage,
    session: Uuid,
    turn: Uuid,
) -> Result<Vec<ApprovalRequest>, String> {
    let mut questions = storage
        .list_session_approvals(session)
        .await
        .map_err(|error| error.to_string())?;
    questions.retain(|q| asks_for_work(q) && waiting::asked_in(q) == Some(turn));
    questions.reverse();
    Ok(questions)
}

pub(super) async fn pending(
    storage: &dyn Storage,
    session: Uuid,
    turn: Uuid,
) -> Result<bool, String> {
    Ok(questions(storage, session, turn)
        .await?
        .iter()
        .any(|q| q.state == ApprovalState::Pending))
}

pub(super) struct Answer {
    pub session: AgentSessionRef,
    pub message: String,
}

pub(super) async fn on_replay(
    state: &AppState,
    entry: &WorkflowJournalRecord,
    stop: &CancellationToken,
    place: Option<&mut WorkerPlace>,
) -> Result<Option<Answer>, WorkflowHostError> {
    let Some(last) = recorded_dispatch_attempts(entry)?.and_then(|mut attempts| attempts.pop())
    else {
        return Ok(None);
    };
    let (Some(session), Some(thread), Some(turn)) = (last.session_id, last.thread_id, last.turn_id)
    else {
        return Ok(None);
    };
    after_turn(state, entry.run_id, session, thread, turn, stop, place).await
}

pub(super) async fn after_turn(
    state: &AppState,
    run_id: Uuid,
    session_id: Uuid,
    thread_id: Uuid,
    turn: Uuid,
    stop: &CancellationToken,
    place: Option<&mut WorkerPlace>,
) -> Result<Option<Answer>, WorkflowHostError> {
    let mut asked = questions(state.storage.as_ref(), session_id, turn).await?;
    if asked.is_empty() {
        return Ok(None);
    }
    let mut waiting = place.filter(|_| asked.iter().any(|q| q.state == ApprovalState::Pending));
    if let Some(place) = &mut waiting {
        place.release();
    }
    let _ = state
        .broadcast
        .send(ServerEvent::WorkflowRunUpdated { run_id });
    // Read only the questions this turn left. A quick answer may already
    // be there when the worker finishes its last provider round.
    for question in &mut asked {
        while question.state == ApprovalState::Pending {
            tokio::select! {
                () = stop.cancelled() => return Err("WorkflowCancelledError".into()),
                () = tokio::time::sleep(std::time::Duration::from_millis(250)) => {}
            }
            *question = state
                .storage
                .get_approval(question.id)
                .await
                .map_err(|error| error.to_string())?
                .ok_or_else(|| {
                    "AgentCallError: the worker's question is no longer available".to_owned()
                })?;
        }
    }
    let _ = state
        .broadcast
        .send(ServerEvent::WorkflowRunUpdated { run_id });
    let message = asked
        .iter()
        .map(|q| match q.state {
            ApprovalState::Approved => Ok(waiting::allowed_message(
                q,
                q.allowed_for.unwrap_or_default(),
            )),
            ApprovalState::Rejected => Ok(waiting::refused_message(q)),
            _ => Err("AgentCallError: a worker's question closed without an answer"),
        })
        .collect::<Result<Vec<_>, _>>()
        .map_err(str::to_owned)?
        .join("\n\n");
    if let Some(place) = waiting {
        place.acquire(stop).await?;
    }
    Ok(Some(Answer {
        session: AgentSessionRef {
            session_id,
            thread_id,
        },
        message,
    }))
}
