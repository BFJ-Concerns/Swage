//! Where a person sees a change to what they have allowed.

use swage_core::GatewayError;
use swage_protocol::client::schedule::SessionPolicy;
use swage_storage::{MessageOrigin, Schedule};
use uuid::Uuid;

use crate::state::AppState;

/// A run's transcript is not a conversation the person follows. Use the
/// conversation making the change, the one the schedule continues or the
/// one that set it going. A standalone schedule can have none of these.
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
    }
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
    // No conversation survived, or the person created a standalone
    // schedule on the Schedules page. Give the notice a visible home.
    let service =
        crate::service::ConversationService::new(state.storage.clone(), state.topic_store.clone())
            .with_config(state.active_config(), state.config_root.clone())
            .with_broadcast(state.broadcast.clone());
    Ok(service.create_conversation().await?.id)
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
