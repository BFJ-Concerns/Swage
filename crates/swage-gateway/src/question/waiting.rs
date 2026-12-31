//! A question that waits for the person while nothing waits on it.
//!
//! A turn the person attends waits inside its call for the answer. Three
//! things leave a question open with no such wait, and it then belongs to its
//! conversation (`QuestionOwner::Session`) until it is answered:
//!
//! - work nobody attends asks ([`leave`]), a schedule's run or a helper;
//! - the person says something else to a turn that waits ([`person_wrote`]);
//! - the gateway stops while a turn waits ([`keep_through_restart`]).
//!
//! In each the call comes back unrun, told that the question is open. An
//! answer ([`decide`]) then does what the wait would have done: a yes for more
//! than one time is remembered as any is, and a yes for this time is kept on
//! the question for the resumed turn or a matching call ([`use_answer`]).
//!
//! What follows from the answer is done apart from storing it ([`follow_up`]):
//! a yes starts the work again with a message in the conversation, which says
//! what was allowed and which call to repeat, and a no is told there and
//! starts nothing. Storing an answer leaves that due, so it is done once,
//! whoever settled the question and wherever the gateway stopped. How the work
//! goes on is `crate::resumption`'s, as it is for whatever else work leaves
//! with the person.
//!
//! A question refused, or ended with no answer, can be allowed later: that is
//! the same yes, given while nothing waits.

use std::time::Duration;

use futures::future::BoxFuture;
use swage_core::GatewayError;
use swage_protocol::client::approval::ApprovalDecision;
use swage_protocol::client::question::{
    AlsoOpens, AnswerScope, QuestionOwner, QuestionPlace, QuestionSubject,
};
use swage_storage::model::{SessionQuestionDecision, SessionQuestionResult};
use swage_storage::{ApprovalRequest, ApprovalState, MessageOrigin, NewApprovalRequest};
use swage_storage::{PendingChannelOrigin, Storage};
use swage_tool::question::{QuestionError, TakenYes, ToolQuestion};
use uuid::Uuid;

use super::deadline;
use crate::error::ApiError;
use crate::resumption::conversation_of;
use crate::state::AppState;
use crate::websocket::ServerEvent;

/// The event that puts `question` before the person, wherever a view of its
/// conversation is open.
pub(crate) fn as_event(question: &ApprovalRequest) -> ServerEvent {
    ServerEvent::ApprovalRequired {
        approval_id: question.id,
        once_duration: question.once_duration(),
        owner: question.owner,
        agent_id: question.agent_id.clone(),
        subject: question.subject.clone(),
        alternatives: question.alternatives.clone(),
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

/// The turn `question` was asked in, where it is known.
pub(crate) fn asked_in(question: &ApprovalRequest) -> Option<Uuid> {
    question.place.as_ref().and_then(|place| place.turn_id)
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
    // It needs the person at the agent's page while the agent waits.
    if matches!(question.subject, QuestionSubject::SignIn { .. }) {
        return Ok(QuestionError::Unavailable);
    }
    let conversation = conversation_of(state, session_id).await?;
    let place = QuestionPlace {
        agent_id: Some(agent_id.to_owned()),
        ..super::turn_question_place(state, session_id, turn_id).await?
    };
    let call = (question.tool_name, question.arguments);
    let also_opens = AlsoOpens::told_in(question.context.as_ref());
    let worker = is_worker(state, session_id).await?;
    let earlier = match place.schedule_id {
        Some(schedule_id) if !super::validity::is_limits_change(&question.subject) => {
            let schedule_access = match state.storage.get_schedule(schedule_id).await? {
                Some(schedule) => Some(
                    Box::pin(super::validity::run_access_for_schedule(state, &schedule)).await?,
                ),
                None => None,
            };
            let covers = |grant: &QuestionSubject, asked: &QuestionSubject| match &schedule_access {
                Some(access) => access.subject_covers(grant, asked),
                None => !super::validity::is_limits_change(grant) && grant.covers(asked),
            };
            state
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
                .find(|asked| {
                    let refused = asked.state == ApprovalState::Rejected;
                    let pending = asked.state == ApprovalState::Pending
                        && matches!(asked.owner, QuestionOwner::Session(_));
                    if worker && pending && asked_in(asked) != turn_id {
                        return false;
                    }
                    if !refused && !pending {
                        return false;
                    }
                    match &asked.subject {
                        together @ QuestionSubject::ScheduleNeeds { .. } => {
                            together.allows().iter().any(|part| {
                                covers(part, &question.subject)
                                    || (refused && takes_in(part, &question.subject))
                            })
                        }
                        subject => {
                            let matches_subject = covers(subject, &question.subject)
                                || (refused && takes_in(subject, &question.subject));
                            if !matches_subject {
                                return false;
                            }
                            refused || {
                                let told = AlsoOpens::told_in(asked.context.as_ref());
                                also_opens
                                    .iter()
                                    .all(|needed| told.iter().any(|opens| opens.allows(needed)))
                            }
                        }
                    }
                })
        }
        Some(_) => None,
        None => {
            let expected_change_digest =
                swage_protocol::client::question::reviewed_change_digest(question.context.as_ref());
            state
                .storage
                .list_pending_by_session(conversation)
                .await?
                .into_iter()
                .find(|asked| {
                    (!worker || asked_in(asked) == turn_id)
                        && asked.subject == question.subject
                        && asked.allows_once(
                            &question.subject,
                            Some(&call),
                            &also_opens,
                            None,
                            expected_change_digest,
                        )
                })
        }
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
    let mut context = question.context;
    // Preserve the `schedule_work` digest already stamped from the reading
    // that composed `question.prompt`; only read the schedule here if no
    // digest was stamped yet (for example on a hook-worded question).
    let already_stamped = context
        .as_ref()
        .and_then(|value| value.get(swage_storage::model::SCHEDULE_WORK_KEY))
        .is_some();
    if !already_stamped
        && let Some(schedule_id) = place.schedule_id
        && let Some(schedule) = state.storage.get_schedule(schedule_id).await?
    {
        context = swage_storage::model::with_schedule_work(context, &schedule);
    }
    let routing = crate::resumption::schedule_routing_of(state, conversation, turn_id).await?;
    context = swage_storage::model::with_schedule_routing(context, &routing);
    let left = state
        .storage
        .create_approval(NewApprovalRequest {
            alternatives: question.subject.alternatives(),
            owner: QuestionOwner::Session(conversation),
            agent_id: agent_id.to_owned(),
            subject: question.subject,
            offered,
            tool_name: Some(call.0),
            tool_arguments: Some(call.1),
            hook_name: question.hook_name,
            prompt: question.prompt,
            context,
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
            QuestionSubject::ToolCall { tool: asked, .. } | QuestionSubject::ToolVersion { tool: asked, .. },
        ) if named == asked
    )
}

/// Whether a question can go on waiting once its turn does not. What a hook
/// asked is the hook's to ask again, running without the sandbox is settled
/// for the turn that starts, and a page to be used is the turn's own.
fn outlives_its_turn(question: &ApprovalRequest) -> bool {
    question.owner.turn_id().is_some()
        && question.hook_name.is_none()
        && !matches!(
            question.subject,
            QuestionSubject::Unsandboxed | QuestionSubject::SignIn { .. }
        )
}

/// The person has sent `thread_id` a message, which waits behind
/// `holding_turn_id`: that turn goes on without the answers it waited for.
pub(crate) async fn person_wrote(
    state: &AppState,
    session_id: Uuid,
    thread_id: Uuid,
    holding_turn_id: Uuid,
) -> Result<(), GatewayError> {
    crate::agent_questions::release(state, holding_turn_id, thread_id).await?;
    let_go(state, session_id, holding_turn_id).await
}

/// Let the turn `holding_turn_id` that waits in `session_id` go on without its
/// answer, since the person has turned to something else. Questions that
/// outlive their turn stay open in the conversation; turn-only questions
/// (unsandboxed or sign-in) are closed so the turn resumes without holding the
/// new message behind them.
///
/// Only questions belonging to `holding_turn_id` are released — a later turn's
/// question is never released by a queued message that arrived when no turn or
/// an earlier turn held the session.
pub(crate) async fn let_go(
    state: &AppState,
    session_id: Uuid,
    holding_turn_id: Uuid,
) -> Result<(), GatewayError> {
    for question in state.storage.list_pending_by_session(session_id).await? {
        let Some(turn_id) = question.owner.turn_id() else {
            continue;
        };
        if holding_turn_id != turn_id {
            continue;
        }
        // Real unsandboxed requests carry `hook_name: Some("sandbox_degradation")`
        // and must still be released when the person sends another message.
        if question.hook_name.is_some() && !matches!(question.subject, QuestionSubject::Unsandboxed)
        {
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
        if outlives_its_turn(&question) {
            let left = match state
                .storage
                .leave_question_waiting(question.id, session_id)
                .await
            {
                Ok(left) => left,
                Err(error) => {
                    // Put the waiter back so a failed transfer never drops the
                    // channel and reads as a timeout.
                    crate::approval_scope::restore_approval_waiter(state, &question, waiter);
                    return Err(error.into());
                }
            };
            let Some(left) = left else {
                crate::approval_scope::restore_approval_waiter(state, &question, waiter);
                continue;
            };
            // The gate wakes on this and reads whose the question is now.
            drop(waiter);
            // The chats linked to the conversation had the question already.
            deadline::arm(state, &left);
            state.send_to_session(session_id, &as_event(&left)).await;
            crate::service::announce_session_updated(&state.broadcast, session_id);
        } else {
            // Unsandboxed and sign-in questions cannot outlive their turn.
            // Close the question with a distinct reason so the gate resumes the
            // turn without the answer rather than holding the person's message.
            let closed = match state
                .storage
                .update_approval_state(
                    question.id,
                    ApprovalState::Expired,
                    Some(swage_agent::approval::SUPERSEDED_BY_MESSAGE),
                )
                .await
            {
                Ok(closed) => closed,
                Err(error) => {
                    crate::approval_scope::restore_approval_waiter(state, &question, waiter);
                    return Err(error.into());
                }
            };
            if !closed {
                crate::approval_scope::restore_approval_waiter(state, &question, waiter);
                continue;
            }
            drop(waiter);
            state
                .send_to_session(
                    session_id,
                    &ServerEvent::ApprovalExpired {
                        approval_id: question.id,
                        timeout_policy: question.timeout_policy.to_string(),
                    },
                )
                .await;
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
/// own, the conversation it was handed on from, and (for a schedule run) the
/// schedule's maker and notice conversations where reopened or left-waiting
/// questions for that schedule sit.
async fn asked_from(
    state: &AppState,
    session_id: Uuid,
    schedule_id: Option<Uuid>,
) -> Result<Vec<Uuid>, GatewayError> {
    let mut sessions = vec![session_id];
    let conversation = conversation_of(state, session_id).await?;
    if !sessions.contains(&conversation) {
        sessions.push(conversation);
    }
    let effective_schedule_id = match schedule_id {
        Some(id) => Some(id),
        None => match state.storage.get_session(session_id).await? {
            Some(session) => match session.origin {
                swage_storage::SessionOrigin::ScheduleRun { schedule_id } => Some(schedule_id),
                _ => None,
            },
            None => None,
        },
    };
    if let Some(schedule_id) = effective_schedule_id {
        for notice_conv in super::notice::conversations_for_schedule(state, schedule_id).await? {
            if !sessions.contains(&notice_conv) {
                sessions.push(notice_conv);
            }
        }
    }
    Ok(sessions)
}

/// Use, once, a yes the person gave to `asked` in this work's conversation
/// while nothing was waiting on it. A login marked to wait since the yes has
/// ended it (`times_marked`), so the marks are read before it is taken. The
/// question it was given to said that it opens all of `also_opens`.
pub(crate) async fn use_answer(
    state: &AppState,
    session_id: Uuid,
    turn_id: Option<Uuid>,
    schedule_id: Option<Uuid>,
    asked: &QuestionSubject,
    call: Option<(String, serde_json::Value)>,
    also_opens: &[AlsoOpens],
) -> Result<Option<TakenYes>, GatewayError> {
    use_answer_for_change(
        state,
        session_id,
        turn_id,
        schedule_id,
        asked,
        call,
        also_opens,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn use_answer_for_change(
    state: &AppState,
    session_id: Uuid,
    turn_id: Option<Uuid>,
    schedule_id: Option<Uuid>,
    asked: &QuestionSubject,
    call: Option<(String, serde_json::Value)>,
    also_opens: &[AlsoOpens],
    expected_change_digest: Option<&str>,
) -> Result<Option<TakenYes>, GatewayError> {
    let sessions = asked_from(state, session_id, schedule_id).await?;
    let login_marks = super::login_marks(state, asked).await?;
    Ok(state
        .storage
        .use_answer_for_change(
            sessions,
            turn_id,
            schedule_id,
            asked.clone(),
            call,
            also_opens.to_vec(),
            expected_change_digest.map(str::to_owned),
        )
        .await?
        .map(|answered| TakenYes {
            id: answered.id,
            login_marks,
        }))
}

/// Whether the person has `asked`, raised by `call` in this work's
/// conversation, before them with nothing waiting on it.
pub(crate) async fn is_open(
    state: &AppState,
    session_id: Uuid,
    schedule_id: Option<Uuid>,
    asked: &QuestionSubject,
    call: Option<&(String, serde_json::Value)>,
    expected_change_digest: Option<&str>,
) -> Result<bool, GatewayError> {
    let worker = is_worker(state, session_id).await?.then_some(session_id);
    for session_id in asked_from(state, session_id, schedule_id).await? {
        let pending = state.storage.list_pending_by_session(session_id).await?;
        let pending = deadline::pending_questions(state, pending)
            .await
            .map_err(|error| GatewayError::RuntimeError(error.to_string()))?;
        if pending.iter().any(|question| {
            matches!(question.owner, QuestionOwner::Session(_))
                && worker.is_none_or(|id| {
                    question
                        .place
                        .as_ref()
                        .is_some_and(|place| place.session_id == id)
                })
                && question.subject == *asked
                && question.allows_once(asked, call, &[], schedule_id, expected_change_digest)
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
                | QuestionSubject::SignIn { .. }
                | QuestionSubject::Unrestricted
                | QuestionSubject::KeepChange { .. }
        )
}

/// Settle an answer to a question nothing waits on: one that belongs to its
/// conversation, or one settled earlier that the person explicitly reopens
/// (`allow_after_all`).
///
/// For a refused `KeepChange` question, returns `Some(true)` if the change
/// went back or `Some(false)` if the person's later choice stayed in place.
/// What follows from an answer that was stored is done though its caller goes.
pub(crate) async fn decide_discarding(
    state: &AppState,
    question: &ApprovalRequest,
    decision: ApprovalDecision,
    allow_after_all: bool,
    answer_source: Option<swage_storage::model::ChatAnswerSource>,
) -> Result<Option<bool>, ApiError> {
    let (state, question) = (state.clone(), question.clone());
    tokio::spawn(async move {
        decide_and_follow(&state, &question, decision, allow_after_all, answer_source).await
    })
    .await
    .map_err(|error| ApiError::internal(format!("The answer was not finished: {error}")))?
}

async fn decide_and_follow(
    state: &AppState,
    question: &ApprovalRequest,
    decision: ApprovalDecision,
    allow_after_all: bool,
    answer_source: Option<swage_storage::model::ChatAnswerSource>,
) -> Result<Option<bool>, ApiError> {
    let storage = |error: swage_core::StorageError| ApiError::internal(error.to_string());
    let approved = decision.is_approved();
    let selected = crate::question::offered_subject(question, &decision)?;
    let asked_in = question
        .session_id
        .ok_or_else(|| ApiError::not_found("question owner", question.id))?;
    let conversation = conversation_of(state, asked_in).await?;
    let schedule_changed = |currency: super::validity::ScheduleCurrency| {
        let message = match currency {
            super::validity::ScheduleCurrency::StaleWithdrawn => {
                "This schedule changed, so this older question is closed and nothing was allowed. \
                 The next run will ask for what it needs."
            }
            super::validity::ScheduleCurrency::StaleReasked => {
                "This schedule changed. Nothing was allowed. Review the new question in the \
                 conversation that asked."
            }
            super::validity::ScheduleCurrency::StaleRefused
            | super::validity::ScheduleCurrency::Current => {
                "This schedule changed. Nothing was allowed."
            }
        };
        ApiError::conflict(message.into())
    };
    if approved {
        let currency = super::validity::check_schedule_currency(
            state,
            conversation,
            question,
            allow_after_all,
        )
        .await?;
        if currency != super::validity::ScheduleCurrency::Current {
            return Err(schedule_changed(currency));
        }
        super::login_at_answer(state, &question.subject).await?;
    }
    let remember = if approved {
        super::answers_to_remember(state, question, selected, decision.scope).await?
    } else {
        Vec::new()
    };
    let remembered_for_siblings = remember.clone();
    let closed =
        || ApiError::conflict("this question is already closed; ask again to go on".to_string());
    if question.state == ApprovalState::Pending {
        let decided = if approved {
            SessionQuestionDecision::Allow {
                alternative: decision.alternative,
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
            .decide_session_question_discarding(asked_in, question.id, decided, answer_source)
            .await
            .map_err(storage)?
        {
            SessionQuestionResult::InTime(()) => {}
            SessionQuestionResult::ExpiredNow => {
                deadline::announce_expiry(state, asked_in, question).await;
                return Err(closed());
            }
            SessionQuestionResult::Closed => {
                // The schedule may have changed between `check_schedule_currency`
                // and the atomic transaction check in storage.
                if approved {
                    let currency = super::validity::check_schedule_currency(
                        state,
                        conversation,
                        question,
                        allow_after_all,
                    )
                    .await?;
                    if currency != super::validity::ScheduleCurrency::Current {
                        return Err(schedule_changed(currency));
                    }
                }
                return Err(closed());
            }
        }
    } else {
        let allowed = allow_after_all
            && approved
            && allowable_after_all(question)
            && state
                .storage
                .allow_after_all(
                    question.id,
                    conversation,
                    decision.scope,
                    decision.alternative,
                    remember,
                )
                .await
                .map_err(storage)?;
        if !allowed {
            if allow_after_all && approved {
                let currency = super::validity::check_schedule_currency(
                    state,
                    conversation,
                    question,
                    allow_after_all,
                )
                .await?;
                if currency != super::validity::ScheduleCurrency::Current {
                    return Err(schedule_changed(currency));
                }
            }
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
    if asked_in != conversation {
        crate::service::announce_session_updated(&state.broadcast, asked_in);
    }
    if let Some(helper_session) = question
        .place
        .as_ref()
        .map(|place| place.session_id)
        .filter(|id| !id.is_nil() && *id != conversation && *id != asked_in)
    {
        crate::service::announce_session_updated(&state.broadcast, helper_session);
    }
    let keep_change_undone = follow_up_with_outcome(state, question.id).await;
    if approved && !remembered_for_siblings.is_empty() {
        Box::pin(super::validity::settle_covered_open_questions(
            state,
            Some(question.id),
            &remembered_for_siblings,
        ))
        .await;
    }
    Ok(keep_change_undone)
}

/// How long to wait before each further try at what follows from an answer.
const TRIED_AGAIN_AFTER: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(5),
    Duration::from_secs(30),
];

/// Do what follows from the settled question `id`, unless it has been done.
/// The answer itself stands: where what follows cannot be done now it is
/// tried again, and again as the gateway next starts. It goes on where its
/// caller does not, such as a page that is closed.
pub(crate) fn follow_up(state: &AppState, id: Uuid) -> BoxFuture<'_, ()> {
    Box::pin(async move {
        let _ = follow_up_with_outcome(state, id).await;
    })
}

fn follow_up_with_outcome(state: &AppState, id: Uuid) -> BoxFuture<'_, Option<bool>> {
    // Boxed, since undoing a change may itself settle questions.
    let state = state.clone();
    Box::pin(async move {
        let followed = tokio::spawn({
            let state = state.clone();
            async move { follow(&state, id).await }
        });
        let error = match followed.await {
            Ok(Ok(outcome)) => return outcome,
            Ok(Err(error)) => error,
            Err(error) => GatewayError::RuntimeError(error.to_string()),
        };
        tracing::warn!(approval_id = %id, %error, "could not do what an answer calls for; trying again");
        tokio::spawn(async move {
            let mut last = error;
            for wait in TRIED_AGAIN_AFTER {
                tokio::select! {
                    () = state.shutdown_signal.cancelled() => return,
                    () = tokio::time::sleep(wait) => {}
                }
                match follow(&state, id).await {
                    Ok(_) => return,
                    Err(error) => last = error,
                }
            }
            tracing::error!(approval_id = %id, error = %last, "what an answer calls for was not done");
        });
        None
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

async fn follow(state: &AppState, id: Uuid) -> Result<Option<bool>, GatewayError> {
    let mut undone = None;
    while let Some(following) = Following::start(state, id) {
        if let Some(question) = due(state, id).await? {
            let final_answer = !allowable_after_all(&question);
            undone = follow_from(state, question).await?;
            if final_answer {
                break;
            }
        }
        // A yes may have arrived after the last read or acknowledgement,
        // while a second caller still saw us following this question. Once
        // we let go, a later caller can take it up itself.
        drop(following);
        if due(state, id).await?.is_none() {
            break;
        }
    }
    Ok(undone)
}

async fn due(state: &AppState, id: Uuid) -> Result<Option<ApprovalRequest>, GatewayError> {
    let due = state.storage.questions_to_follow_up().await?;
    Ok(due.into_iter().find(|question| question.id == id))
}

/// Allow after all can replace a refusal or expiry during its follow-up.
/// The new approval must reach the work even if its own caller has gone.
async fn follow_from(
    state: &AppState,
    mut question: ApprovalRequest,
) -> Result<Option<bool>, GatewayError> {
    let id = question.id;
    loop {
        let undone = follow_decision(state, &question).await?;
        if state.storage.followed_up(id, question.state).await? {
            return Ok(undone);
        }
        let Some(next) = due(state, id).await? else {
            return Ok(undone);
        };
        question = next;
    }
}

async fn is_worker(state: &AppState, session_id: Uuid) -> Result<bool, GatewayError> {
    Ok(state
        .storage
        .get_session(session_id)
        .await?
        .is_some_and(|session| {
            matches!(
                session.origin,
                swage_storage::SessionOrigin::WorkflowWorker { .. }
            )
        }))
}

async fn follow_decision(
    state: &AppState,
    question: &ApprovalRequest,
) -> Result<Option<bool>, GatewayError> {
    // The script still owns the worker. Its next turn carries the
    // decision, even after a restart. A separate queued turn would race it.
    if crate::workflow::worker_asks_for_work(question)
        && let Some(place) = &question.place
        && is_worker(state, place.session_id).await?
    {
        return Ok(None);
    }
    if let Some(asked_in) = question.session_id {
        let conversation = conversation_of(state, asked_in).await?;
        match (&question.subject, question.state.clone()) {
            (QuestionSubject::KeepChange { .. }, ApprovalState::Approved)
            // What a schedule asked as it was made stopped no work.
            | (QuestionSubject::ScheduleNeeds { .. }, ApprovalState::Approved)
            | (QuestionSubject::Unrestricted, _) => {}
            (QuestionSubject::KeepChange { .. }, _) => {
                return super::keep_change::undo(state, question).await;
            }
            (_, ApprovalState::Approved) => {
                if belongs_to_conversation(state, conversation, question).await? {
                    take_up_again(state, conversation, question).await?;
                }
            }
            (_, ApprovalState::Rejected) => tell_refused(state, conversation, question).await?,
            // Nobody has decided anything, and the work went on without it.
            (_, ApprovalState::Expired | ApprovalState::Pending) => {}
        }
    }
    Ok(None)
}

/// Whether an approved waiting question actually belongs to work in
/// `conversation` that should resume there. A schedule question reopened in a
/// notice or maker conversation has no asking turn there (its next run takes
/// up the permission), and a question whose `place.session_id` belongs to
/// another conversation must never resume this one.
async fn belongs_to_conversation(
    state: &AppState,
    conversation: Uuid,
    question: &ApprovalRequest,
) -> Result<bool, GatewayError> {
    if asked_in(question).is_some() {
        return Ok(true);
    }
    if let Some(place) = &question.place {
        if let Some(schedule_id) = place.schedule_id {
            let is_schedule_run_session = state
                .storage
                .get_session(conversation)
                .await?
                .is_some_and(|session| {
                    session.origin == swage_storage::SessionOrigin::ScheduleRun { schedule_id }
                });
            if !is_schedule_run_session {
                return Ok(false);
            }
        }
        if !place.session_id.is_nil() {
            let origin_conversation = conversation_of(state, place.session_id).await?;
            if origin_conversation != conversation {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

/// Start the work again where the question was left, now that it is allowed.
/// A turn under way takes the message next.
async fn take_up_again(
    state: &AppState,
    conversation: Uuid,
    question: &ApprovalRequest,
) -> Result<(), GatewayError> {
    let schedule = question.place.as_ref().and_then(|place| place.schedule_id);
    let schedule_routing =
        swage_storage::model::schedule_routing_of_context(question.context.as_ref());
    let asked_at = super::chats::chats_for(state, question)
        .await?
        .into_iter()
        .map(|chat| PendingChannelOrigin {
            integration: chat.integration.as_metadata_value().to_owned(),
            account: chat.account,
            conversation: chat.conversation,
        })
        .collect();
    crate::resumption::take_up(
        state,
        conversation,
        crate::resumption::Answered {
            kind: "approval",
            id: question.id,
            asked_in: asked_in(question),
            schedules: schedule.as_slice(),
            schedule_routing: schedule_routing.as_deref(),
            asked_at,
            word: &allowed_message(question, question.allowed_for.unwrap_or_default()),
            shown: None,
        },
    )
    .await
}

/// Say in the conversation that the question was refused, for the next turn
/// to read. Nothing is started for a no.
async fn tell_refused(
    state: &AppState,
    conversation: Uuid,
    question: &ApprovalRequest,
) -> Result<(), GatewayError> {
    say_once(state, conversation, question, &refused_message(question)).await
}

/// Say `content`, which follows from the answer to `question`, in the
/// conversation that asked, unless it has been said there already.
pub(super) async fn say_once(
    state: &AppState,
    conversation: Uuid,
    question: &ApprovalRequest,
    content: &str,
) -> Result<(), GatewayError> {
    let thread = crate::resumption::thread_of(state, conversation, asked_in(question)).await?;
    // A gateway may stop between saying it and noting that it was said.
    let said = state.storage.list_messages_by_thread(thread.id).await?;
    if said.iter().any(|message| {
        question
            .decided_at
            .is_none_or(|settled| message.created_at >= settled)
            && message.content == content
    }) {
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
            content: content.to_owned(),
        },
    )
    .await?;
    Ok(())
}

/// What the next turn reads of a question that was refused. A delivered notice
/// reaches the model in a frame saying that nothing in it is an instruction,
/// so this states what the person decided and gives no instruction.
pub(crate) fn refused_message(question: &ApprovalRequest) -> String {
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
pub(crate) fn allowed_message(question: &ApprovalRequest, scope: AnswerScope) -> String {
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
        let coverage = if question.resumed_resource().is_some() {
            "This permission covers what the question names throughout this turn, whichever call uses it."
        } else {
            "A yes for one time covers this call alone, so a changed one is asked about afresh."
        };
        message.push_str(&format!(
            "\n\nThe question was raised by this call, made by the agent `{}`, which did not \
             run and has not been run since:\n\n\
             <call-that-waited>\n\n{tool} {arguments}\n\n</call-that-waited>\n\n\
             If the work still needs the call, make it with exactly these arguments. {coverage} If the \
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
