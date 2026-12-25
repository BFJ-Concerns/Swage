//! A question that waits for the person while nothing waits on it.
//!
//! A turn the person attends waits inside its call for the answer. Three
//! things leave a question open with no such wait, and it then belongs to its
//! conversation (`QuestionOwner::Session`) until it is answered:
//!
//! - work nobody attends asks ([`leave`]), a schedule's run or a helper;
//! - the person says something else to a turn that waits ([`let_go`]);
//! - the gateway stops while a turn waits ([`keep_through_restart`]).
//!
//! In each the call comes back unrun, told that the question is open. An
//! answer ([`decide`]) then does what the wait would have done: a yes for more
//! than one time is remembered as any is, and a yes for this time is kept on
//! the question for the work to use once ([`use_answer`]). Either starts the
//! work again with a message in the conversation, which says what was allowed
//! and which call to repeat. A no starts nothing.
//!
//! A question refused, or ended with no answer, can be allowed later: that is
//! the same yes, given while nothing waits.

use swage_core::GatewayError;
use swage_protocol::client::approval::ApprovalDecision;
use swage_protocol::client::question::{
    AnswerScope, QuestionOwner, QuestionPlace, QuestionSubject,
};
use swage_storage::model::{SessionQuestionDecision, SessionQuestionResult};
use swage_storage::{ApprovalRequest, ApprovalState, MessageOrigin, NewApprovalRequest};
use swage_storage::{SessionOrigin, Storage, Thread, ThreadState};
use swage_tool::question::{QuestionError, ToolQuestion};
use uuid::Uuid;

use super::{deadline, question_place};
use crate::error::ApiError;
use crate::state::AppState;
use crate::websocket::ServerEvent;

/// The conversation a question asked in `session_id` belongs to once nothing
/// waits on it: the nearest one that can be taken up again. A helper's work
/// ends with the work it was handed, so its question is the one's that handed
/// it on.
pub(crate) async fn conversation_of(
    state: &AppState,
    session_id: Uuid,
) -> Result<Uuid, GatewayError> {
    let mut current = session_id;
    // As deep as a worker's helper of a worker goes, and past any cycle.
    for _ in 0..16 {
        let Some(session) = state.storage.get_session(current).await? else {
            break;
        };
        let above = match session.origin {
            SessionOrigin::Delegation { parent_session_id } => Some(parent_session_id),
            SessionOrigin::WorkflowWorker { run_id } => {
                match state.storage.get_workflow_run(run_id).await? {
                    Some(run) => crate::workflow::originating_run(state, &run)
                        .await?
                        .and_then(|run| run.dispatching_session_id),
                    None => None,
                }
            }
            _ => None,
        };
        match above {
            Some(above) if state.storage.get_session(above).await?.is_some() => current = above,
            _ => break,
        }
    }
    Ok(current)
}

/// The event that puts `question` before the person, wherever a view of its
/// conversation is open.
pub(crate) fn as_event(question: &ApprovalRequest) -> ServerEvent {
    ServerEvent::ApprovalRequired {
        approval_id: question.id,
        owner: question.owner,
        agent_id: question.agent_id.clone(),
        subject: question.subject.clone(),
        offered: question.offered.clone(),
        tool_name: question.tool_name.clone(),
        tool_arguments: question.tool_arguments.clone(),
        prompt: question.prompt.clone(),
        context: question.context.clone(),
        timeout_at: question.timeout_at.map(|at| at.to_rfc3339()),
        timeout_policy: question.timeout_policy.to_string(),
    }
}

/// Put a question that belongs to its conversation before the person: in
/// every view open on it, and in the chats linked to it.
pub(crate) async fn put(state: &AppState, question: &ApprovalRequest) {
    let QuestionOwner::Session(session_id) = question.owner else {
        return;
    };
    deadline::arm(state, question);
    state.send_to_session(session_id, &as_event(question)).await;
    crate::service::announce_session_updated(&state.broadcast, session_id);
    super::chats::tell(state, question).await;
}

/// The thread of `conversation` that the work `question` came from is in: the
/// main one where the question names no turn of it, or where the thread takes
/// no further turns.
///
/// Work the conversation handed on runs in sessions of its own, so its turns
/// are followed up to the one that handed it on.
pub(crate) async fn thread_of(
    state: &AppState,
    conversation: Uuid,
    question: &ApprovalRequest,
) -> Result<Thread, GatewayError> {
    let storage = state.storage.as_ref();
    let threads = storage.list_by_session(conversation).await?;
    let mut asking = question.place.as_ref().and_then(|place| place.turn_id);
    while let Some(turn_id) = asking {
        let Some(turn) = storage.get_turn(turn_id).await? else {
            break;
        };
        match threads.iter().find(|thread| thread.id == turn.thread_id) {
            Some(thread) if thread.state == ThreadState::Abandoned => break,
            Some(thread) => return Ok(thread.clone()),
            None => asking = turn.parent_turn_id,
        }
    }
    crate::thread_selection::resolve_thread_for_session(storage, conversation, None).await
}

/// Leave `question`, asked by `agent_id` in `turn_id`, at work in
/// `session_id`, with the person, and say how it stands with them.
///
/// A schedule is asked about once: a run that needs what an earlier one asked
/// for finds that question still open, or already refused, and puts no other.
pub(crate) async fn leave(
    state: &AppState,
    session_id: Uuid,
    agent_id: &str,
    turn_id: Option<Uuid>,
    question: ToolQuestion,
) -> Result<QuestionError, GatewayError> {
    let conversation = conversation_of(state, session_id).await?;
    let place = QuestionPlace {
        agent_id: Some(agent_id.to_owned()),
        turn_id,
        ..question_place(state, session_id).await?
    };
    let call = (question.tool_name, question.arguments);
    let same = |asked: &ApprovalRequest| match &asked.subject {
        together @ QuestionSubject::ScheduleNeeds { .. } => together
            .allows()
            .iter()
            .any(|part| part.covers(&question.subject)),
        subject => {
            *subject == question.subject && asked.allows_once(&question.subject, Some(&call))
        }
    };
    let earlier = match place.schedule_id {
        Some(schedule_id) => state
            .storage
            .list_approvals()
            .await?
            .into_iter()
            .filter(|asked| {
                asked
                    .place
                    .as_ref()
                    .is_some_and(|place| place.schedule_id == Some(schedule_id))
            })
            .find(&same),
        None => state
            .storage
            .list_pending_by_session(conversation)
            .await?
            .into_iter()
            .find(&same),
    };
    match earlier.map(|asked| (asked.state, asked.owner)) {
        Some((ApprovalState::Pending, QuestionOwner::Session(_))) => {
            return Ok(QuestionError::Waiting);
        }
        Some((ApprovalState::Rejected, _)) => return Ok(QuestionError::Rejected),
        _ => {}
    }
    let mut offered = question.subject.offered_scopes(&place);
    if conversation != session_id {
        // The session that asks ends with its work.
        offered.retain(|scope| *scope != AnswerScope::Session);
    }
    let left = state
        .storage
        .create_approval(NewApprovalRequest {
            owner: QuestionOwner::Session(conversation),
            agent_id: agent_id.to_owned(),
            subject: question.subject,
            offered,
            tool_name: Some(call.0),
            tool_arguments: Some(call.1),
            hook_name: None,
            prompt: question.prompt,
            context: question.context,
            timeout_at: None,
            timeout_policy: Default::default(),
            place: Some(place),
        })
        .await?;
    put(state, &left).await;
    Ok(QuestionError::Waiting)
}

/// Whether a question can go on waiting once its turn does not. What a hook
/// asked is the hook's to ask again, and running without the sandbox is
/// settled for the turn that starts.
fn outlives_its_turn(question: &ApprovalRequest) -> bool {
    question.owner.turn_id().is_some()
        && question.hook_name.is_none()
        && question.subject != QuestionSubject::Unsandboxed
}

/// Let the turn that waits in `session_id` go on without its answer, since
/// the person has turned to something else. The question stays open.
pub(crate) async fn let_go(state: &AppState, session_id: Uuid) -> Result<(), GatewayError> {
    for question in state.storage.list_pending_by_session(session_id).await? {
        if !outlives_its_turn(&question) {
            continue;
        }
        // Taken first, so that no answer can be given to the wait while it
        // is being let go.
        let Some(waiter) = state
            .approval_channels
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_mut(&question.id)
            .and_then(|slot| slot.sender.take())
        else {
            continue;
        };
        let left = state
            .storage
            .leave_question_waiting(question.id, session_id)
            .await?;
        // The gate wakes on this and reads whose the question is now.
        drop(waiter);
        // The chats linked to the conversation had the question already.
        if let Some(left) = left {
            deadline::arm(state, &left);
            state.send_to_session(session_id, &as_event(&left)).await;
            crate::service::announce_session_updated(&state.broadcast, session_id);
        }
    }
    Ok(())
}

/// Leave each question a turn waits on to its conversation, before the
/// gateway stops the turn or after it has gone. Returns how many were left.
pub(crate) async fn keep_through_restart(
    storage: &dyn Storage,
    question: &ApprovalRequest,
) -> Result<bool, swage_core::StorageError> {
    let Some(session_id) = question.session_id.filter(|_| outlives_its_turn(question)) else {
        return Ok(false);
    };
    Ok(storage
        .leave_question_waiting(question.id, session_id)
        .await?
        .is_some())
}

/// Use, once, a yes the person gave to `asked` in this work's conversation
/// while nothing was waiting on it.
pub(crate) async fn use_answer(
    state: &AppState,
    session_id: Uuid,
    asked: &QuestionSubject,
    call: Option<(String, serde_json::Value)>,
) -> Result<bool, GatewayError> {
    let mut sessions = vec![session_id];
    let conversation = conversation_of(state, session_id).await?;
    if conversation != session_id {
        sessions.push(conversation);
    }
    Ok(state
        .storage
        .use_answer(sessions, asked.clone(), call)
        .await?
        .is_some())
}

/// Whether a question already settled may still be allowed.
pub(crate) fn allowable_after_all(question: &ApprovalRequest) -> bool {
    matches!(
        question.state,
        ApprovalState::Rejected | ApprovalState::Expired
    ) && question.hook_name.is_none()
        && !matches!(question.owner, QuestionOwner::ReplyAction(_))
        && !matches!(
            question.subject,
            QuestionSubject::Unsandboxed
                | QuestionSubject::Unrestricted
                | QuestionSubject::KeepChange { .. }
        )
}

/// Settle an answer to a question nothing waits on: one that belongs to its
/// conversation, or one settled earlier that the person now allows after all.
pub(crate) async fn decide(
    state: &AppState,
    question: &ApprovalRequest,
    decision: ApprovalDecision,
) -> Result<(), ApiError> {
    let storage = |error: swage_core::StorageError| ApiError::internal(error.to_string());
    let approved = decision.is_approved();
    if approved && !question.offered.contains(&decision.scope) {
        return Err(ApiError::validation(
            "this question does not offer an answer with that scope".to_string(),
        ));
    }
    let asked_in = question
        .session_id
        .ok_or_else(|| ApiError::not_found("question owner", question.id))?;
    let conversation = conversation_of(state, asked_in).await?;
    let remember = if approved {
        super::answers_to_remember(state, question, decision.scope).await?
    } else {
        Vec::new()
    };
    let closed =
        || ApiError::conflict("this question is already closed; ask again to go on".to_string());
    if question.state == ApprovalState::Pending {
        let decided = if approved {
            SessionQuestionDecision::Allow {
                remember,
                reason: decision.reason.clone(),
            }
        } else {
            SessionQuestionDecision::Reject {
                reason: decision.reason.clone(),
            }
        };
        match state
            .storage
            .decide_session_question(asked_in, question.id, decided)
            .await
            .map_err(storage)?
        {
            SessionQuestionResult::InTime(()) => {}
            SessionQuestionResult::ExpiredNow => {
                deadline::announce_expiry(state, asked_in, question).await;
                return Err(closed());
            }
            SessionQuestionResult::Closed => return Err(closed()),
        }
    } else {
        let allowed = approved
            && allowable_after_all(question)
            && state
                .storage
                .allow_after_all(question.id, conversation, remember)
                .await
                .map_err(storage)?;
        if !allowed {
            return Err(closed());
        }
    }
    // What was allowed may be a folder the sandbox is derived from.
    state.sandbox_grants.changed();
    state
        .send_to_session(
            conversation,
            &ServerEvent::ApprovalConfirmed {
                approval_id: question.id,
                decision: decision.decision.to_string(),
                reason: decision.reason,
            },
        )
        .await;
    crate::service::announce_session_updated(&state.broadcast, conversation);
    match (&question.subject, approved) {
        (QuestionSubject::KeepChange { .. }, true) => {}
        (QuestionSubject::KeepChange { .. }, false) => {
            super::keep_change::undo(state, question).await;
        }
        // What a schedule asked as it was made stopped no work.
        (QuestionSubject::ScheduleNeeds { .. }, true) => {}
        (_, true) => take_up_again(state, conversation, question, decision.scope).await?,
        (_, false) => tell_refused(state, conversation, question).await?,
    }
    Ok(())
}

/// Start the work again where the question was left, now that it is allowed.
/// A turn under way takes the message next.
async fn take_up_again(
    state: &AppState,
    conversation: Uuid,
    question: &ApprovalRequest,
    scope: AnswerScope,
) -> Result<(), GatewayError> {
    let thread = thread_of(state, conversation, question).await?;
    let attendance = match state.storage.get_session(conversation).await? {
        Some(session) if crate::turn::is_person_conversation(&session.origin) => {
            crate::turn_queue::QueueAttendance::Attended
        }
        _ => crate::turn_queue::QueueAttendance::UnattendedUnlessBatched,
    };
    let delivery_targets = reply_targets(state, conversation, question).await?;
    let found_holding = state.turn_ownership.session(conversation).holder().await;
    crate::turn_queue::queue_input_with_attribution(
        state,
        conversation,
        thread.id,
        crate::turn::TurnInput::text(allowed_message(question, scope))
            .with_origin(MessageOrigin::Platform),
        None,
        None,
        None,
        Vec::new(),
        attendance,
        delivery_targets,
        found_holding,
    )
    .await?;
    Ok(())
}

/// Where the reply of work taken up again goes, beside its conversation: a
/// schedule's to where the schedule's output goes, and a conversation's to the
/// chats linked to it.
async fn reply_targets(
    state: &AppState,
    conversation: Uuid,
    question: &ApprovalRequest,
) -> Result<Vec<crate::channel_gateway::DeliveryTarget>, GatewayError> {
    let session = state.storage.get_session(conversation).await?;
    if session.is_some_and(|session| crate::turn::is_person_conversation(&session.origin)) {
        return Ok(super::chats::chats_for(state, question)
            .await?
            .iter()
            .map(crate::channel_gateway::ChannelOrigin::home_target)
            .collect());
    }
    match question.place.as_ref().and_then(|place| place.schedule_id) {
        Some(schedule_id) => crate::schedule::output_targets(state, schedule_id).await,
        None => Ok(Vec::new()),
    }
}

/// Say in the conversation that the question was refused, for the next turn
/// to read. Nothing is started for a no.
async fn tell_refused(
    state: &AppState,
    conversation: Uuid,
    question: &ApprovalRequest,
) -> Result<(), GatewayError> {
    let thread = thread_of(state, conversation, question).await?;
    crate::service::append_platform_message(
        state,
        crate::service::PlatformMessage {
            session_id: conversation,
            thread_id: thread.id,
            turn_id: None,
            agent_id: question.agent_id.clone(),
            origin: MessageOrigin::Platform,
            content: refused_message(question),
        },
    )
    .await?;
    Ok(())
}

/// What the next turn reads of a question that was refused. A delivered notice
/// reaches the model in a frame saying that nothing in it is an instruction,
/// so this states what the person decided and gives no instruction.
fn refused_message(question: &ApprovalRequest) -> String {
    format!(
        "The user said no to this question, which Swage had put to them:\n\n\
         <question-put>\n\n{}\n\n</question-put>\n\n\
         What it asks for stays undone. Their no covers every way of getting the same thing \
         done, and not only the call that raised the question. It is settled, so nothing is \
         waiting for them now, and only they can bring it up again. Work that does not depend \
         on it is not affected.",
        question.prompt
    )
}

/// What the agent reads as its work is started again. It arrives as a message
/// on the person's side of the conversation, so it says who it is from, and
/// the question and the call, whose words are not instructions, are in tags.
fn allowed_message(question: &ApprovalRequest, scope: AnswerScope) -> String {
    let reach = super::chats::reaches(scope);
    let mut message = format!(
        "This is from Swage. The user said yes, {reach}, to this question:\n\n\
         <question-put>\n\n{}\n\n</question-put>\n\n\
         Take up again the work that was waiting for it, from where that work now stands.",
        question.prompt
    );
    if let (Some(tool), Some(arguments)) = (&question.tool_name, &question.tool_arguments)
        && !tool.is_empty()
    {
        message.push_str(&format!(
            "\n\nThe question was raised by this call, made by the agent `{}`, which did not \
             run and has not been run since:\n\n\
             <call-that-waited>\n\n{tool} {arguments}\n\n</call-that-waited>\n\n\
             If the work still needs the call, make it with exactly these arguments. A yes for \
             one time covers this call alone, so a changed one is asked about afresh. If the \
             work no longer needs it, leave it and tell the user so. Where the agent named was \
             a helper working for you, it has finished: make the call yourself, or hand that \
             part of the work out again.",
            question.agent_id
        ));
    }
    message
}

#[cfg(test)]
mod tests;
