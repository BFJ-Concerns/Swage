//! Where a person sees a change to what they have allowed.

use swage_core::GatewayError;
use swage_protocol::client::schedule::SessionPolicy;
use swage_storage::{AuditEventFilter, MessageOrigin, NewAuditEvent, Schedule};
use uuid::Uuid;

use crate::session_lineage::Root;
use crate::state::AppState;

/// The audit event that names, against a schedule, the conversation opened to
/// tell the person about it. Filed under that conversation, so it goes when
/// the conversation is deleted.
const TOLD_IN: &str = "schedule_told_in";

/// A run's transcript is not a conversation the person follows. Use the
/// conversation making the change, the one the schedule continues or the
/// one that set it going. A standalone schedule can have none of these, and
/// has one opened for it the first time, which every later notice about it
/// uses. With no `schedule` named, the one whose run `session_id` is stands.
pub(crate) async fn conversation(
    state: &AppState,
    session_id: Option<Uuid>,
    schedule: Option<&Schedule>,
) -> Result<Uuid, GatewayError> {
    async fn visible(state: &AppState, id: Uuid) -> Result<bool, GatewayError> {
        // A schedule can name a session that has no thread to read.
        let Some(session) = state.storage.get_session(id).await? else {
            return Ok(false);
        };
        Ok(session.archived_at.is_none()
            && crate::turn::is_person_conversation(&session.origin)
            && !state.storage.list_by_session(id).await?.is_empty())
    }
    let mut found_under = None;
    if let Some(id) = session_id {
        let id = crate::resumption::conversation_of(state, id).await?;
        if visible(state, id).await? {
            return Ok(id);
        }
        if let Some(lineage) = crate::session_lineage::whole_lineage(state, id).await? {
            for ancestor in lineage.into_iter().skip(1) {
                if visible(state, ancestor).await? {
                    return Ok(ancestor);
                }
            }
        }
        if schedule.is_none()
            && let Some(session) = state.storage.get_session(id).await?
            && let Root::Schedule(run_of) =
                Box::pin(crate::session_lineage::root_of(state, &session)).await?
        {
            found_under = state.storage.get_schedule(run_of).await?;
        }
    }
    let schedule = schedule.or(found_under.as_ref());
    if let Some(schedule) = schedule {
        if let SessionPolicy::Continuation { session_id } = schedule.session_policy
            && visible(state, session_id).await?
        {
            return Ok(session_id);
        }
        for id in crate::work_behind::of_schedule(state, schedule)
            .await?
            .sessions
        {
            if visible(state, id).await? {
                return Ok(id);
            }
        }
    }
    // No conversation survived, or none was ever the schedule's. Give the
    // notice a visible home. Boxed, since the turns that come through here
    // seldom need it and would all carry its size.
    Box::pin(told_apart(state, schedule)).await
}

/// The conversation kept for notices about `schedule`, opened where it has
/// none, or a new one where there is no schedule to keep it for.
async fn told_apart(state: &AppState, schedule: Option<&Schedule>) -> Result<Uuid, GatewayError> {
    if let Some(schedule) = schedule
        && let Some(id) = told_in(state, schedule.id).await?
    {
        return Ok(id);
    }
    let service =
        crate::service::ConversationService::new(state.storage.clone(), state.topic_store.clone())
            .with_config(state.active_config(), state.config_root.clone())
            .with_broadcast(state.broadcast.clone());
    let opened = service.create_conversation().await?.id;
    if let Some(schedule) = schedule {
        state
            .storage
            .create_audit_event(NewAuditEvent {
                id: Uuid::new_v4().to_string(),
                session_id: Some(opened),
                entity_kind: "schedule".into(),
                entity_id: schedule.id.to_string(),
                event_kind: TOLD_IN.into(),
                summary: "Opened a conversation for notices about a schedule".into(),
                metadata: serde_json::json!({}),
            })
            .await?;
    }
    Ok(opened)
}

/// The conversation opened earlier for notices about the schedule, back in
/// the recent list where it had been archived, or `None` where there is none
/// or the person has deleted it.
async fn told_in(state: &AppState, schedule_id: Uuid) -> Result<Option<Uuid>, GatewayError> {
    let opened = state
        .storage
        .list_audit_events_filtered(AuditEventFilter {
            entity_kind: Some("schedule".into()),
            entity_id: Some(schedule_id.to_string()),
            event_kind: Some(TOLD_IN.into()),
            limit: usize::MAX,
            ..Default::default()
        })
        .await?;
    for id in opened.into_iter().filter_map(|event| event.session_id) {
        if state.storage.get_session(id).await?.is_some() {
            state.storage.unarchive_session(id).await?;
            return Ok(Some(id));
        }
    }
    Ok(None)
}

/// Every existing conversation where questions for `schedule_id` may sit
/// (continuation conversation, maker conversations from `work_behind`, and
/// any dedicated notice conversation opened for it). Read-only: creates and
/// unarchives nothing.
pub(crate) async fn conversations_for_schedule(
    state: &AppState,
    schedule_id: Uuid,
) -> Result<Vec<Uuid>, GatewayError> {
    let mut conversations = Vec::new();
    let mut push_unique = |id: Uuid| {
        if !conversations.contains(&id) {
            conversations.push(id);
        }
    };
    if let Some(schedule) = state.storage.get_schedule(schedule_id).await? {
        if let SessionPolicy::Continuation { session_id } = schedule.session_policy {
            push_unique(session_id);
        }
        for id in crate::work_behind::of_schedule(state, &schedule)
            .await?
            .sessions
        {
            push_unique(id);
        }
    }
    let opened = state
        .storage
        .list_audit_events_filtered(AuditEventFilter {
            entity_kind: Some("schedule".into()),
            entity_id: Some(schedule_id.to_string()),
            event_kind: Some(TOLD_IN.into()),
            limit: usize::MAX,
            ..Default::default()
        })
        .await?;
    for id in opened.into_iter().filter_map(|event| event.session_id) {
        push_unique(id);
    }
    Ok(conversations)
}

pub(crate) async fn tell(
    state: &AppState,
    conversation: Uuid,
    mut content: String,
) -> Result<(), GatewayError> {
    let root = crate::thread_selection::resolve_thread_for_session(
        state.storage.as_ref(),
        conversation,
        None,
    )
    .await?;
    let thread_id =
        crate::thread_selection::most_recent_thread(state.storage.as_ref(), &root).await?;
    crate::answer_masking::mask_answer_text(state.storage.as_ref(), &mut content).await;
    let message = crate::service::append_platform_message(
        state,
        crate::service::PlatformMessage {
            session_id: conversation,
            thread_id,
            turn_id: None,
            agent_id: root.agent_id,
            origin: MessageOrigin::Platform,
            content,
        },
    )
    .await?;
    crate::service::announce_session_updated(&state.broadcast, conversation);
    super::chats::say(state, conversation, &message.content).await;
    Ok(())
}
