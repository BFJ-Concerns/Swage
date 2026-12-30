//! One place that decides whether an answer still fits a question, how a
//! schedule edit affects open questions and unused one-time answers, and
//! which other open questions a newly remembered answer settles.

use swage_core::GatewayError;
use swage_protocol::client::question::{
    AlsoOpens, AnswerScope, AskingWork, QuestionOwner, QuestionPlace, QuestionSubject,
    RememberedAnswer, RememberedFor,
};
use swage_storage::model::{SessionQuestionDecision, SessionQuestionResult};
use swage_storage::{ApprovalRequest, ApprovalState, NewApprovalRequest, Schedule};
use swage_tool::run_access::RunAccess;
use uuid::Uuid;

use super::{deadline, for_schedule, waiting, wording};
use crate::state::AppState;
use crate::websocket::ServerEvent;

/// Why a question about a schedule ended without an answer because the
/// schedule changed before it was answered.
pub(super) const SCHEDULE_CHANGED: &str = "the schedule was changed before an answer";

/// Whether `subject` asks about a change to what holds an agent (each change
/// needs its own question and never becomes a standing schedule grant).
pub(crate) fn is_limits_change(subject: &QuestionSubject) -> bool {
    matches!(
        subject,
        QuestionSubject::Resource { resource } if resource.is_the_limits()
    )
}

/// The schedule whose work `question` depends on, if any.
pub(crate) fn schedule_id_of(question: &ApprovalRequest) -> Option<Uuid> {
    match &question.subject {
        QuestionSubject::ScheduleNeeds { schedule_id, .. } => Some(*schedule_id),
        QuestionSubject::ToolCall { .. }
        | QuestionSubject::ToolVersion { .. }
        | QuestionSubject::Skill { .. }
        | QuestionSubject::Location { .. }
        | QuestionSubject::Site { .. }
        | QuestionSubject::Secret { .. }
        | QuestionSubject::Resource { .. } => {
            question.place.as_ref().and_then(|place| place.schedule_id)
        }
        QuestionSubject::SignIn { .. }
        | QuestionSubject::Unsandboxed
        | QuestionSubject::Unrestricted
        | QuestionSubject::KeepChange { .. } => None,
    }
}

/// Only the answer that started this turn may open a place to it. The
/// platform queues the answer under the question id. Admission, unlike
/// the thread history, tells us which input actually started this work.
pub(crate) async fn for_resumed_turn(
    state: &AppState,
    session_id: Uuid,
    turn_id: Uuid,
    sources: &[swage_storage::turn_input_account::QueuedInputSource],
) -> Result<Option<swage_protocol::client::resource::Resource>, GatewayError> {
    let [source] = sources else {
        return Ok(None);
    };
    if source.origin != swage_storage::MessageOrigin::Platform {
        return Ok(None);
    }
    Ok(state
        .storage
        .use_answer_for_resumption(source.queued_id, session_id, turn_id)
        .await?)
}

/// Whether `question` still describes `schedule`'s current work.
pub(crate) fn schedule_work_matches(question: &ApprovalRequest, schedule: &Schedule) -> bool {
    let recorded = question
        .context
        .as_ref()
        .and_then(|context| context.get(swage_storage::model::SCHEDULE_WORK_KEY));
    recorded == Some(&swage_storage::model::schedule_work_digest(schedule))
}

/// The run-access view for `schedule`'s runs, used to honour separate
/// restrictions on folders, sites, and services when checking coverage.
pub(crate) async fn run_access_for_schedule(
    state: &AppState,
    schedule: &Schedule,
) -> Result<RunAccess, GatewayError> {
    Ok(crate::schedule::access_of_runs(state, schedule)
        .await?
        .now()
        .await)
}

/// The run-access view for the place where `question` was asked.
async fn run_access_for_question(
    state: &AppState,
    question: &ApprovalRequest,
) -> Result<Option<RunAccess>, GatewayError> {
    if let Some(schedule_id) = schedule_id_of(question)
        && let Some(schedule) = state.storage.get_schedule(schedule_id).await?
    {
        return Ok(Some(run_access_for_schedule(state, &schedule).await?));
    }
    let session_id = question
        .place
        .as_ref()
        .map(|place| place.session_id)
        .filter(|id| !id.is_nil())
        .or(question.session_id);
    let Some(session_id) = session_id else {
        return Ok(None);
    };
    let Some(session) = state.storage.get_session(session_id).await? else {
        return Ok(None);
    };
    let Some(topic) = state.topic_store.get(session.topic_id).await? else {
        return Ok(None);
    };
    let config = crate::turn::load_session_config(state, &topic.location(), &session.agent_id)?;
    let place = match &question.place {
        Some(place) => place.clone(),
        None => super::session_question_place(&session, &topic, None),
    };
    let access = crate::turn::access::TurnAccess::before_it_begins(
        state,
        config,
        session.agent_id.clone(),
        (topic.id, Some(&session)),
        place,
        None,
    );
    Ok(Some(access.now().await))
}

/// Result of checking whether a schedule-bound question still matches its
/// schedule's current work before accepting an allowing answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ScheduleCurrency {
    /// Still matches (or not bound to a schedule).
    Current,
    /// Pending run question was stale and has been closed with no replacement
    /// card; the next run will ask for what it actually needs.
    StaleWithdrawn,
    /// Stale question was replaced with a fresh question showing the
    /// schedule's current work.
    StaleReasked,
    /// Stale question cannot be reopened (schedule deleted or limits change).
    StaleRefused,
}

/// Check whether `question` still matches its schedule's current work before
/// allowing it.
///
/// - A stale pending `ScheduleNeeds` is replaced with a fresh `ScheduleNeeds`
///   showing the current work.
/// - A stale pending run question is withdrawn with no replacement card so the
///   next run asks for what it needs.
/// - Reopening a stale refused/expired schedule question (`allow_after_all`)
///   refuses limit changes outright (each needs its own question), refreshes
///   `ScheduleNeeds`, and re-asks any other subject (`ToolCall` with action,
///   `ToolVersion`, `Skill`, `Secret`, `Location`, `Site`, `Resource`) with
///   its exact subject and the schedule's current work.
pub(crate) async fn check_schedule_currency(
    state: &AppState,
    conversation: Uuid,
    question: &ApprovalRequest,
    allow_after_all: bool,
) -> Result<ScheduleCurrency, GatewayError> {
    let Some(schedule_id) = schedule_id_of(question) else {
        return Ok(ScheduleCurrency::Current);
    };
    let Some(schedule) = state.storage.get_schedule(schedule_id).await? else {
        if question.state == ApprovalState::Pending
            && let Some(asked_in) = question.session_id
            && state
                .storage
                .withdraw_session_question(asked_in, question.id, SCHEDULE_CHANGED)
                .await?
        {
            deadline::announce_closed(state, asked_in, question).await;
        }
        return Ok(ScheduleCurrency::StaleRefused);
    };
    if schedule_work_matches(question, &schedule) {
        return Ok(ScheduleCurrency::Current);
    }

    if question.state == ApprovalState::Pending {
        if matches!(question.subject, QuestionSubject::ScheduleNeeds { .. }) {
            Box::pin(for_schedule::ask_as_it_now_is(state, &schedule)).await?;
            return Ok(ScheduleCurrency::StaleReasked);
        }
        if let Some(asked_in) = question.session_id
            && state
                .storage
                .withdraw_session_question(asked_in, question.id, SCHEDULE_CHANGED)
                .await?
        {
            deadline::announce_closed(state, asked_in, question).await;
        }
        return Ok(ScheduleCurrency::StaleWithdrawn);
    }

    if !allow_after_all {
        return Ok(ScheduleCurrency::StaleRefused);
    }

    // Reopening a refused or expired schedule question after an edit.
    if is_limits_change(&question.subject) {
        return Ok(ScheduleCurrency::StaleRefused);
    }
    match &question.subject {
        QuestionSubject::ScheduleNeeds { needs, .. } => {
            if needs.is_empty() {
                return Ok(ScheduleCurrency::StaleRefused);
            }
            let target_conversation =
                super::notice::conversation(state, Some(conversation), Some(&schedule)).await?;
            Box::pin(for_schedule::reask_schedule_needs(
                state,
                target_conversation,
                &schedule,
                question,
                needs,
            ))
            .await?;
            Ok(ScheduleCurrency::StaleReasked)
        }
        subject => {
            let reviewed_note =
                swage_protocol::client::question::reviewed_version_note(question.context.as_ref());
            if matches!(subject, QuestionSubject::ToolVersion { .. }) && reviewed_note.is_none() {
                // Without the inspected description of the target work (e.g.
                // inherited script or named workflow source), reopening a
                // ToolVersion question would ask for a blind yes.
                return Ok(ScheduleCurrency::StaleRefused);
            }
            let target_conversation =
                super::notice::conversation(state, Some(conversation), Some(&schedule)).await?;
            let place = question.place.clone().unwrap_or_default();
            let mut offered = subject.offered_scopes(&place);
            if place.session_id != target_conversation {
                offered.retain(|scope| *scope != AnswerScope::Session);
            }
            if subject.is_about_the_call() && question.tool_name.is_none() {
                offered.retain(|scope| !scope.is_once());
            }
            let also_opens = AlsoOpens::told_in(question.context.as_ref());
            let mut context = swage_storage::model::with_schedule_work(None, &schedule);
            if !also_opens.is_empty()
                && let Some(map) = context.as_mut().and_then(serde_json::Value::as_object_mut)
            {
                map.insert(
                    "also_opens".into(),
                    serde_json::to_value(&also_opens).unwrap_or_default(),
                );
            }
            if let Some(note) = reviewed_note {
                context =
                    swage_protocol::client::question::keep_reviewed_version_note(note, context);
            }
            let stored_call = question
                .tool_name
                .clone()
                .zip(question.tool_arguments.clone());
            let Some(reopened_words) = Box::pin(wording::reopened_schedule_question(
                state,
                target_conversation,
                &question.agent_id,
                &schedule,
                subject,
                stored_call.as_ref(),
                reviewed_note,
            ))
            .await
            else {
                return Ok(ScheduleCurrency::StaleRefused);
            };
            let prompt = AlsoOpens::said_with(&also_opens, reopened_words);
            let Some(reopened) = state
                .storage
                .reopen_approval_carrying_digest(
                    NewApprovalRequest {
                        owner: QuestionOwner::Session(target_conversation),
                        agent_id: question.agent_id.clone(),
                        subject: subject.clone(),
                        offered,
                        alternatives: question.alternatives.clone(),
                        tool_name: question.tool_name.clone(),
                        tool_arguments: question.tool_arguments.clone(),
                        hook_name: question.hook_name.clone(),
                        prompt,
                        context,
                        timeout_at: None,
                        timeout_policy: Default::default(),
                        place: Some(place),
                    },
                    question.id,
                )
                .await?
            else {
                return Ok(ScheduleCurrency::StaleRefused);
            };
            waiting::put(state, &reopened).await;
            Ok(ScheduleCurrency::StaleReasked)
        }
    }
}

/// Reconcile every open question and unused one-time answer for `schedule`
/// after its definition changed:
///
/// - Any pending `ScheduleNeeds` with stale work is replaced with a fresh
///   question showing the current work.
/// - Any pending run question with stale work is withdrawn with no
///   replacement card so the next run asks for what it needs.
/// - Any unused approved one-time answer with stale work is ended so it
///   cannot pass to the schedule's new work.
pub(crate) async fn on_schedule_changed(
    state: &AppState,
    schedule: &Schedule,
) -> Result<(), GatewayError> {
    // 1. Refresh pending `ScheduleNeeds` (if any) with the schedule's present work.
    Box::pin(for_schedule::ask_as_it_now_is(state, schedule)).await?;

    // 2. Withdraw stale pending run questions for this schedule.
    for question in state.storage.list_all_pending().await? {
        if matches!(
            question.subject,
            QuestionSubject::ScheduleNeeds { .. } | QuestionSubject::KeepChange { .. }
        ) {
            continue;
        }
        if schedule_id_of(&question) != Some(schedule.id) {
            continue;
        }
        if schedule_work_matches(&question, schedule) {
            continue;
        }
        if let QuestionOwner::Session(asked_in) = question.owner
            && state
                .storage
                .withdraw_session_question(asked_in, question.id, SCHEDULE_CHANGED)
                .await?
        {
            deadline::announce_closed(state, asked_in, &question).await;
        }
    }

    // 3. End any unused approved one-time answers belonging to this schedule
    //    whose work digest no longer matches.
    let mut stale_once = Vec::new();
    for answer in state.storage.answers_not_ended().await? {
        if schedule_id_of(&answer) == Some(schedule.id) && !schedule_work_matches(&answer, schedule)
        {
            stale_once.push(answer.id);
        }
    }
    if !stale_once.is_empty() {
        state.storage.end_answers(stale_once).await?;
    }
    Ok(())
}

/// How an answer remembered at `remembered_for` maps back to an `AnswerScope`
/// label for reporting how a sibling question was settled.
fn scope_of(remembered_for: &RememberedFor) -> AnswerScope {
    match remembered_for {
        RememberedFor::Session { .. } => AnswerScope::Session,
        RememberedFor::Topic { .. } => AnswerScope::Topic,
        RememberedFor::Schedule { .. } => AnswerScope::Schedule,
        RememberedFor::Task { .. } => AnswerScope::Task,
        RememberedFor::Agent { .. } => AnswerScope::Agent,
        RememberedFor::Everywhere => AnswerScope::Everywhere,
    }
}

/// Settle every other pending question covered by `remembered`, starting the
/// work each was holding up.
pub(crate) async fn settle_covered_open_questions(
    state: &AppState,
    source_approval_id: Option<Uuid>,
    remembered: &[RememberedAnswer],
) {
    if remembered.is_empty() {
        return;
    }
    let pending = match state.storage.list_all_pending().await {
        Ok(pending) => pending,
        Err(error) => {
            tracing::warn!(%error, "could not list pending questions to settle covered siblings");
            return;
        }
    };
    let all_remembered = match state.storage.every_remembered_answer().await {
        Ok(all) => all,
        Err(error) => {
            tracing::warn!(%error, "could not read remembered answers to settle covered siblings");
            return;
        }
    };

    for sibling in pending {
        if Some(sibling.id) == source_approval_id {
            continue;
        }
        if !can_be_settled_by_remembered(&sibling) {
            continue;
        }
        // Schedule-bound sibling must still match its schedule's current work.
        if let Some(schedule_id) = schedule_id_of(&sibling) {
            match state.storage.get_schedule(schedule_id).await {
                Ok(Some(schedule)) if schedule_work_matches(&sibling, &schedule) => {}
                _ => continue,
            }
        }
        let Some(place) = place_of_question(state, &sibling).await else {
            continue;
        };
        let lineage = if !place.session_id.is_nil()
            && all_remembered
                .iter()
                .any(|stored| !stored.answer.leaves_out.is_empty())
        {
            crate::session_lineage::whole_lineage(state, place.session_id)
                .await
                .ok()
                .flatten()
        } else {
            None
        };
        let work = lineage
            .as_deref()
            .map_or(AskingWork::Unread, AskingWork::Lineage);
        let run_access = match Box::pin(run_access_for_question(state, &sibling)).await {
            Ok(access) => access,
            Err(error) => {
                tracing::warn!(approval_id = %sibling.id, %error, "could not read access rules for sibling question");
                continue;
            }
        };

        let covering_scope = match &sibling.subject {
            QuestionSubject::ScheduleNeeds { .. } => {
                let parts = sibling.subject.allows();
                // Require at least one newly remembered answer to cover a part,
                // and every part to be covered by some standing remembered answer.
                let touched = parts.iter().any(|part| {
                    remembered
                        .iter()
                        .any(|ans| answer_covers(ans, &place, work, run_access.as_ref(), part))
                });
                if !touched {
                    continue;
                }
                let all_covered = parts.iter().all(|part| {
                    all_remembered.iter().any(|stored| {
                        answer_covers(&stored.answer, &place, work, run_access.as_ref(), part)
                    })
                });
                if !all_covered {
                    continue;
                }
                AnswerScope::Schedule
            }
            subject => {
                let Some(matched) = remembered
                    .iter()
                    .find(|ans| answer_covers(ans, &place, work, run_access.as_ref(), subject))
                else {
                    continue;
                };
                scope_of(&matched.remembered_for)
            }
        };

        Box::pin(settle_one_covered_sibling(state, &sibling, covering_scope)).await;
    }
}

fn can_be_settled_by_remembered(question: &ApprovalRequest) -> bool {
    if question.state != ApprovalState::Pending || question.offered.is_empty() {
        return false;
    }
    if is_limits_change(&question.subject) {
        return false;
    }
    if matches!(
        question.subject,
        QuestionSubject::SignIn { .. }
            | QuestionSubject::Unsandboxed
            | QuestionSubject::Unrestricted
            | QuestionSubject::KeepChange { .. }
    ) {
        return false;
    }
    // Questions that explicitly offer only Once (such as asks_each_time tools
    // or masked-secret tool actions) are never settled by a remembered answer.
    if question.offered.iter().all(AnswerScope::is_once) {
        return false;
    }
    // If a question says a yes also opens extra items beside its subject, a
    // remembered answer for the subject alone cannot silently open them.
    if !AlsoOpens::told_in(question.context.as_ref()).is_empty() {
        return false;
    }
    true
}

fn answer_covers(
    answer: &RememberedAnswer,
    place: &QuestionPlace,
    work: AskingWork<'_>,
    run_access: Option<&RunAccess>,
    asked: &QuestionSubject,
) -> bool {
    if !answer.applies(place, work) {
        return false;
    }
    match run_access {
        Some(access) => access.subject_covers(&answer.subject, asked),
        None => !is_limits_change(&answer.subject) && answer.subject.covers(asked),
    }
}

async fn place_of_question(state: &AppState, question: &ApprovalRequest) -> Option<QuestionPlace> {
    if let Some(place) = &question.place {
        return Some(place.clone());
    }
    let session_id = question.session_id?;
    super::question_place(state, session_id).await.ok()
}

async fn settle_one_covered_sibling(
    state: &AppState,
    sibling: &ApprovalRequest,
    scope: AnswerScope,
) {
    let reason = Some("covered by a remembered answer".to_owned());
    match sibling.owner {
        QuestionOwner::Session(asked_in) => {
            match state
                .storage
                .decide_session_question(
                    asked_in,
                    sibling.id,
                    SessionQuestionDecision::AllowCovered {
                        scope,
                        reason: reason.clone(),
                    },
                )
                .await
            {
                Ok(SessionQuestionResult::InTime(())) => {}
                Ok(SessionQuestionResult::ExpiredNow) => {
                    deadline::announce_expiry(state, asked_in, sibling).await;
                    return;
                }
                Ok(SessionQuestionResult::Closed) => return,
                Err(error) => {
                    tracing::warn!(approval_id = %sibling.id, %error, "could not settle covered sibling question");
                    return;
                }
            }
            state.sandbox_grants.changed();
            let conversation = crate::resumption::conversation_of(state, asked_in)
                .await
                .unwrap_or(asked_in);
            state
                .send_to_session(
                    conversation,
                    &ServerEvent::ApprovalConfirmed {
                        approval_id: sibling.id,
                        decision: "approved".to_owned(),
                        reason,
                    },
                )
                .await;
            crate::service::announce_session_updated(&state.broadcast, conversation);
            if asked_in != conversation {
                crate::service::announce_session_updated(&state.broadcast, asked_in);
            }
            if let Some(helper_session) = sibling
                .place
                .as_ref()
                .map(|place| place.session_id)
                .filter(|id| !id.is_nil() && *id != conversation && *id != asked_in)
            {
                crate::service::announce_session_updated(&state.broadcast, helper_session);
            }
            Box::pin(waiting::follow_up(state, sibling.id)).await;
        }
        QuestionOwner::Turn(_) | QuestionOwner::ReplyAction(_) => {
            if let Err(error) = Box::pin(crate::approval_scope::settle_covered_waiter(
                state, sibling, scope,
            ))
            .await
            {
                tracing::debug!(approval_id = %sibling.id, %error, "covered waiting question could not be woken");
            }
        }
    }
}

/// Reconcile schedule-bound questions and already-covered open questions at
/// gateway startup, closing any window left by a shutdown between a schedule
/// edit or remembered-answer save and its post-commit notifications.
pub(crate) async fn reconcile_on_startup(state: &AppState) {
    // 1. Reconcile any schedule whose open questions or unused one-time
    //    answers are stale relative to its stored definition.
    let mut schedules_to_check = std::collections::BTreeSet::new();
    if let Ok(pending) = state.storage.list_all_pending().await {
        for question in pending {
            if let Some(id) = schedule_id_of(&question) {
                schedules_to_check.insert(id);
            }
        }
    }
    if let Ok(unused) = state.storage.answers_not_ended().await {
        for answer in unused {
            if let Some(id) = schedule_id_of(&answer) {
                schedules_to_check.insert(id);
            }
        }
    }
    for schedule_id in schedules_to_check {
        if let Ok(Some(schedule)) = state.storage.get_schedule(schedule_id).await
            && let Err(error) = Box::pin(on_schedule_changed(state, &schedule)).await
        {
            tracing::warn!(%schedule_id, %error, "could not reconcile schedule questions on startup");
        }
    }

    // 2. Settle any open session-owned questions already covered by a stored
    //    remembered answer.
    if let Ok(stored) = state.storage.every_remembered_answer().await {
        let answers: Vec<RememberedAnswer> = stored.into_iter().map(|entry| entry.answer).collect();
        Box::pin(settle_covered_open_questions(state, None, &answers)).await;
    }
}

#[cfg(test)]
mod tests;
