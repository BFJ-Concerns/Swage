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
//! the question for the work to use once ([`use_answer`]).
//!
//! What follows from the answer is done apart from storing it ([`follow_up`]):
//! a yes starts the work again with a message in the conversation, which says
//! what was allowed and which call to repeat, and a no is told there and
//! starts nothing. Storing an answer leaves that due, so it is done once,
//! whoever settled the question and wherever the gateway stopped.
//!
//! A question refused, or ended with no answer, can be allowed later: that is
//! the same yes, given while nothing waits.

use std::time::Duration;

use futures::future::BoxFuture;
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
    if let Some((_, thread)) = asked_by(state, conversation, question).await?
        && thread.state != ThreadState::Abandoned
    {
        return Ok(thread);
    }
    crate::thread_selection::resolve_thread_for_session(storage, conversation, None).await
}

/// The turn of `conversation` that the work `question` came from is part of,
/// and its thread. `None` where the question names no turn, or a turn on the
/// way up to it is gone.
async fn asked_by(
    state: &AppState,
    conversation: Uuid,
    question: &ApprovalRequest,
) -> Result<Option<(Uuid, Thread)>, GatewayError> {
    let storage = state.storage.as_ref();
    let threads = storage.list_by_session(conversation).await?;
    let mut asking = question.place.as_ref().and_then(|place| place.turn_id);
    while let Some(turn_id) = asking {
        let Some(turn) = storage.get_turn(turn_id).await? else {
            return Ok(None);
        };
        if let Some(thread) = threads.iter().find(|thread| thread.id == turn.thread_id) {
            return Ok(Some((turn_id, thread.clone())));
        }
        asking = turn.parent_turn_id;
    }
    Ok(None)
}

/// Leave `question`, asked by `agent_id` in `turn_id`, at work in
/// `session_id`, with the person, and say how it stands with them.
///
/// A schedule is asked about once: a run that needs what an earlier one asked
/// for finds that question still open, or already refused, and puts no other.
/// A tool refused to a schedule by name is refused to it whatever the action.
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
        together @ QuestionSubject::ScheduleNeeds { .. } => {
            let refused = asked.state == ApprovalState::Rejected;
            together.allows().iter().any(|part| {
                part.covers(&question.subject) || refused && takes_in(part, &question.subject)
            })
        }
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
            hook_name: question.hook_name,
            prompt: question.prompt,
            context: question.context,
            timeout_at: question
                .timeout_secs
                .and_then(|after| chrono::Duration::try_seconds(after.try_into().ok()?))
                .and_then(|after| chrono::Utc::now().checked_add_signed(after)),
            timeout_policy: question.timeout_policy.unwrap_or_default(),
            place: Some(place),
        })
        .await?;
    put(state, &left).await;
    Ok(QuestionError::Waiting)
}

/// Whether `asked` is about an action of the tool `named` names whole. A yes
/// to the tool leaves its actions to be asked about, and a no covers them.
fn takes_in(named: &QuestionSubject, asked: &QuestionSubject) -> bool {
    matches!(
        (named, asked),
        (
            QuestionSubject::ToolCall { tool: named, action: None },
            QuestionSubject::ToolCall { tool: asked, .. },
        ) if named == asked
    )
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

/// The sessions whose questions are those of the work in `session_id`: its
/// own, and the conversation's it was handed on from.
async fn asked_from(state: &AppState, session_id: Uuid) -> Result<Vec<Uuid>, GatewayError> {
    let mut sessions = vec![session_id];
    let conversation = conversation_of(state, session_id).await?;
    if conversation != session_id {
        sessions.push(conversation);
    }
    Ok(sessions)
}

/// Use, once, a yes the person gave to `asked` in this work's conversation
/// while nothing was waiting on it, and return the question it was given to.
pub(crate) async fn use_answer(
    state: &AppState,
    session_id: Uuid,
    turn_id: Option<Uuid>,
    asked: &QuestionSubject,
    call: Option<(String, serde_json::Value)>,
) -> Result<Option<Uuid>, GatewayError> {
    let sessions = asked_from(state, session_id).await?;
    Ok(state
        .storage
        .use_answer(sessions, turn_id, asked.clone(), call)
        .await?
        .map(|answered| answered.id))
}

/// Whether the person has `asked`, raised by `call` in this work's
/// conversation, before them with nothing waiting on it.
pub(crate) async fn is_open(
    state: &AppState,
    session_id: Uuid,
    asked: &QuestionSubject,
    call: Option<&(String, serde_json::Value)>,
) -> Result<bool, GatewayError> {
    for session_id in asked_from(state, session_id).await? {
        let pending = state.storage.list_pending_by_session(session_id).await?;
        let pending = deadline::pending_questions(state, pending)
            .await
            .map_err(|error| GatewayError::RuntimeError(error.to_string()))?;
        if pending.iter().any(|question| {
            matches!(question.owner, QuestionOwner::Session(_))
                && question.subject == *asked
                && question.allows_once(asked, call)
        }) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether a question already settled may still be allowed.
pub(crate) fn allowable_after_all(question: &ApprovalRequest) -> bool {
    matches!(
        question.state,
        ApprovalState::Rejected | ApprovalState::Expired
    ) && !question.offered.is_empty()
        && (question.hook_name.is_none() || question.owner.turn_id().is_none())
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
                scope: decision.scope,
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
                .allow_after_all(question.id, conversation, decision.scope, remember)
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
    follow_up(state, question.id).await;
    Ok(())
}

/// How long to wait before each further try at what follows from an answer.
const TRIED_AGAIN_AFTER: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(5),
    Duration::from_secs(30),
];

/// Do what follows from the settled question `id`, unless it has been done.
/// The answer itself stands: where what follows cannot be done now it is
/// tried again, and where it never can be, a change that then stays is said
/// to stay, and anything else is tried as the gateway next starts.
pub(crate) fn follow_up(state: &AppState, id: Uuid) -> BoxFuture<'_, ()> {
    // Boxed, since undoing a change may itself settle questions.
    Box::pin(async move {
        let Err(error) = follow(state, id).await else {
            return;
        };
        tracing::warn!(approval_id = %id, %error, "could not do what an answer calls for; trying again");
        let state = state.clone();
        tokio::spawn(async move {
            let mut last = error;
            for wait in TRIED_AGAIN_AFTER {
                tokio::select! {
                    () = state.shutdown_signal.cancelled() => return,
                    () = tokio::time::sleep(wait) => {}
                }
                match follow(&state, id).await {
                    Ok(()) => return,
                    Err(error) => last = error,
                }
            }
            tracing::error!(approval_id = %id, error = %last, "what an answer calls for was not done");
            if let Err(error) = super::keep_change::could_not_undo(&state, id, &last).await {
                tracing::error!(approval_id = %id, %error, "could not say that a change stays");
            }
        });
    })
}

/// A settled question whose answer is being followed, for as long as this
/// lives. An answer can be given while the timers find its question settled.
struct Following<'a> {
    state: &'a AppState,
    id: Uuid,
}

impl<'a> Following<'a> {
    fn start(state: &'a AppState, id: Uuid) -> Option<Self> {
        state
            .questions_being_followed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id)
            .then(|| Self { state, id })
    }
}

impl Drop for Following<'_> {
    fn drop(&mut self) {
        self.state
            .questions_being_followed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.id);
    }
}

async fn follow(state: &AppState, id: Uuid) -> Result<(), GatewayError> {
    let Some(_following) = Following::start(state, id) else {
        return Ok(());
    };
    let due = state.storage.questions_to_follow_up().await?;
    let Some(question) = due.into_iter().find(|question| question.id == id) else {
        return Ok(());
    };
    if let Some(asked_in) = question.session_id {
        let conversation = conversation_of(state, asked_in).await?;
        match (&question.subject, question.state.clone()) {
            (QuestionSubject::KeepChange { .. }, ApprovalState::Approved)
            // What a schedule asked as it was made stopped no work.
            | (QuestionSubject::ScheduleNeeds { .. }, ApprovalState::Approved)
            | (QuestionSubject::Unrestricted, _) => {}
            (QuestionSubject::KeepChange { .. }, _) => {
                super::keep_change::undo(state, &question).await?;
            }
            (_, ApprovalState::Approved) => take_up_again(state, conversation, &question).await?,
            (_, ApprovalState::Rejected) => tell_refused(state, conversation, &question).await?,
            // Nobody has decided anything, and the work went on without it.
            (_, ApprovalState::Expired | ApprovalState::Pending) => {}
        }
    }
    state.storage.followed_up(id).await?;
    Ok(())
}

/// Whether the work has been handed `content` since `question` was settled:
/// said in its thread, or waiting for the thread's next turn. A gateway may
/// stop between saying it and noting that it was said.
async fn told_already(
    state: &AppState,
    conversation: Uuid,
    thread: &Thread,
    question: &ApprovalRequest,
    content: &str,
) -> Result<bool, GatewayError> {
    let waiting = state.storage.list_queued_turn_inputs(conversation).await?;
    if waiting
        .iter()
        .any(|input| input.thread_id == thread.id && input.content == content)
    {
        return Ok(true);
    }
    let said = state.storage.list_messages_by_thread(thread.id).await?;
    Ok(said.iter().any(|message| {
        question
            .decided_at
            .is_none_or(|settled| message.created_at >= settled)
            && message.content == content
    }))
}

/// Start the work again where the question was left, now that it is allowed.
/// A turn under way takes the message next.
async fn take_up_again(
    state: &AppState,
    conversation: Uuid,
    question: &ApprovalRequest,
) -> Result<(), GatewayError> {
    let thread = thread_of(state, conversation, question).await?;
    let message = allowed_message(question, question.allowed_for.unwrap_or_default());
    if told_already(state, conversation, &thread, question, &message).await? {
        return Ok(());
    }
    let attendance = match state.storage.get_session(conversation).await? {
        Some(session) if crate::turn::is_person_conversation(&session.origin) => {
            crate::turn_queue::QueueAttendance::Attended
        }
        _ => crate::turn_queue::QueueAttendance::UnattendedUnlessBatched,
    };
    let delivery_targets = reply_targets(state, conversation, question).await?;
    // A yes to one question frees the work from nothing else that held it.
    let behind = match asked_by(state, conversation, question).await? {
        Some((turn_id, _)) => crate::work_behind::of_turn(state, turn_id).await?,
        None => crate::work_behind::Behind::NOTHING,
    };
    let found_holding = state.turn_ownership.session(conversation).holder().await;
    crate::turn_queue::queue_input_with_attribution(
        state,
        conversation,
        thread.id,
        crate::turn::TurnInput::text(message).with_origin(MessageOrigin::Platform),
        None,
        None,
        None,
        Vec::new(),
        attendance,
        delivery_targets,
        found_holding,
        &behind,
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
    let content = refused_message(question);
    if told_already(state, conversation, &thread, question, &content).await? {
        return Ok(());
    }
    crate::service::append_platform_message(
        state,
        crate::service::PlatformMessage {
            session_id: conversation,
            thread_id: thread.id,
            turn_id: None,
            agent_id: question.agent_id.clone(),
            origin: MessageOrigin::Platform,
            content,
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
