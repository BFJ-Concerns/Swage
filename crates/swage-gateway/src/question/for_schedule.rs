//! What the runs of a schedule are allowed.
//!
//! A schedule is asked about once, as it is made ([`ask`]): the agent that
//! makes it names what its runs will use, and what of that waits for a yes is
//! put to the person as one question. The yes is remembered for the schedule
//! (`RememberedFor::Schedule`), so it belongs to the schedule and not to the
//! words it was made with: a schedule whose instructions change keeps it, and
//! the person is told so ([`say_kept`]). A run that comes upon something
//! nobody named asks for it then, and that answer is the schedule's too
//! (`super::waiting::leave`).

use serde_json::Value;
use swage_core::GatewayError;
use swage_protocol::client::question::{
    QuestionOwner, QuestionPlace, QuestionSubject, RememberedFor,
};
use swage_protocol::client::resource::{Resource, Standing};
use swage_protocol::client::schedule::SessionPolicy;
use swage_storage::{MessageOrigin, NewApprovalRequest, Schedule};
use swage_tool::run_access::RunAccess;
use uuid::Uuid;

use super::{waiting, wording};
use crate::state::AppState;

/// What the person has allowed every run of the schedule, oldest first.
pub(crate) async fn allowed(
    state: &AppState,
    schedule_id: Uuid,
) -> Result<Vec<QuestionSubject>, GatewayError> {
    Ok(state
        .storage
        .every_remembered_answer()
        .await?
        .into_iter()
        .filter(|stored| stored.answer.remembered_for == RememberedFor::Schedule { schedule_id })
        .map(|stored| stored.answer.subject)
        .collect())
}

/// Ask the person, once and for every run of `schedule`, for what of `needs`
/// waits for their yes, and return what was asked for. `call` is the call of
/// `agent_id` in `session_id` that named it, made in `turn_id`.
pub(crate) async fn ask(
    state: &AppState,
    session_id: Uuid,
    agent_id: &str,
    turn_id: Option<Uuid>,
    schedule: &Schedule,
    needs: &[Resource],
    call: (String, Value),
) -> Result<Vec<Resource>, GatewayError> {
    let (place, access) = runs_as(state, session_id, schedule).await?;
    let remembered = state.storage.remembered_answers(place.clone()).await?;
    let mut waits: Vec<Resource> = Vec::new();
    for named in needs {
        let needed = crate::turn::access::placed(named);
        let subject = QuestionSubject::for_resource(&needed);
        if access.standing(&needed) == Standing::MustAsk
            && !remembered
                .iter()
                .any(|stored| stored.answer.subject.covers(&subject))
            && !waits.contains(&needed)
        {
            waits.push(needed);
        }
    }
    if waits.is_empty() {
        return Ok(waits);
    }
    let conversation = waiting::conversation_of(state, session_id).await?;
    let subject = QuestionSubject::ScheduleNeeds {
        schedule_id: schedule.id,
        needs: waits.clone(),
    };
    let question = state
        .storage
        .create_approval(NewApprovalRequest {
            owner: QuestionOwner::Session(conversation),
            agent_id: agent_id.to_owned(),
            offered: subject.offered_scopes(&place),
            prompt: wording::schedule_needs(&schedule.message, &waits),
            subject,
            tool_name: Some(call.0),
            tool_arguments: Some(call.1),
            hook_name: None,
            context: None,
            timeout_at: None,
            timeout_policy: Default::default(),
            place: Some(QuestionPlace { turn_id, ..place }),
        })
        .await?;
    waiting::put(state, &question).await;
    Ok(waits)
}

/// Where the schedule's runs will ask, and what they will stand towards
/// things as: what their scope starts a session with, and no freer than the
/// conversation of `session_id`, which makes the schedule.
async fn runs_as(
    state: &AppState,
    session_id: Uuid,
    schedule: &Schedule,
) -> Result<(QuestionPlace, RunAccess), GatewayError> {
    let maker = state
        .storage
        .get_session(session_id)
        .await?
        .ok_or(GatewayError::ConversationNotFound { id: session_id })?;
    let (topic_id, agent_id, continued) = match &schedule.session_policy {
        SessionPolicy::Fresh { topic_id, agent_id } => {
            let topic_id = match topic_id {
                Some(id) => *id,
                None => state.topic_store.general_scope().await?.id,
            };
            (topic_id, agent_id.clone(), None)
        }
        SessionPolicy::Continuation { session_id } => {
            let session = state
                .storage
                .get_session(*session_id)
                .await?
                .ok_or(GatewayError::ConversationNotFound { id: *session_id })?;
            (session.topic_id, session.agent_id.clone(), Some(session))
        }
    };
    let topic = state
        .topic_store
        .get(topic_id)
        .await?
        .ok_or(GatewayError::TopicNotFound { id: topic_id })?;
    let config = crate::turn::load_session_config(state, &topic.location(), &agent_id)?;
    let theirs = match &continued {
        Some(session) => crate::permission_preset::session_preset(state, session).await?,
        None => config.permission_preset,
    };
    let makers = crate::permission_preset::session_preset(state, &maker).await?;
    let preset = if makers.is_narrower_than(theirs) {
        makers
    } else {
        theirs
    };
    let place = QuestionPlace {
        // A run opens a session of its own; until there is one, the question
        // is the maker's.
        session_id: continued.map_or(session_id, |session| session.id),
        topic_id: (!topic.is_general).then_some(topic.id),
        schedule_id: Some(schedule.id),
        task_id: None,
        agent_id: Some(agent_id),
        turn_id: None,
    };
    let access = RunAccess {
        preset,
        asks: crate::turn::access::waits_for_a_yes(state, &config),
        ..RunAccess::default()
    };
    Ok((place, access))
}

/// Tell the person, in the conversation of `session_id` that changed them,
/// that `schedule` has new instructions and keeps what they allowed it.
/// Nothing is said of a schedule that was allowed nothing.
pub(crate) async fn say_kept(
    state: &AppState,
    session_id: Uuid,
    schedule: &Schedule,
) -> Result<(), GatewayError> {
    let allowed = allowed(state, schedule.id).await?;
    if allowed.is_empty() {
        return Ok(());
    }
    let conversation = waiting::conversation_of(state, session_id).await?;
    let Some(session) = state.storage.get_session(conversation).await? else {
        return Ok(());
    };
    let thread = crate::thread_selection::resolve_thread_for_session(
        state.storage.as_ref(),
        conversation,
        None,
    )
    .await?;
    let content = wording::schedule_keeps(&schedule.message, &allowed);
    super::chats::say(state, conversation, &content).await;
    crate::service::append_platform_message(
        state,
        crate::service::PlatformMessage {
            session_id: conversation,
            thread_id: thread.id,
            turn_id: None,
            agent_id: session.agent_id,
            origin: MessageOrigin::Platform,
            content,
        },
    )
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests;
