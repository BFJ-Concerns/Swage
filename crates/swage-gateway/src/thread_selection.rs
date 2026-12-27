use std::collections::{HashMap, HashSet};

use uuid::Uuid;

use swage_core::GatewayError;
use swage_storage::{Thread, model::ThreadState, store::Storage};

/// Resolve the thread a session-scoped operation should target.
///
/// When `requested_thread_id` is present, it must belong to the session.
/// Otherwise the session's single root thread is resolved explicitly rather
/// than relying on creation-order accidents.
///
/// An operation that names no thread stays on the root however recently a
/// branch was used: a program, a channel or a schedule that sends without
/// one is carrying on the line it started, and cannot see that a person
/// has since tried something on a branch. Where a person *reads* a
/// conversation from is another question, answered by
/// [`most_recent_thread`].
pub(crate) async fn resolve_thread_for_session(
    storage: &dyn Storage,
    session_id: Uuid,
    requested_thread_id: Option<Uuid>,
) -> Result<Thread, GatewayError> {
    let threads = storage.list_by_session(session_id).await?;
    if threads.is_empty() {
        return Err(GatewayError::ConversationNotFound { id: session_id });
    }

    if let Some(thread_id) = requested_thread_id {
        let thread = threads
            .into_iter()
            .find(|thread| thread.id == thread_id)
            .ok_or_else(|| {
                GatewayError::ValidationError(format!(
                    "thread {thread_id} does not belong to conversation {session_id}"
                ))
            })?;
        if thread.state == ThreadState::Abandoned {
            return Err(GatewayError::ValidationError(format!(
                "thread {thread_id} is abandoned and takes no further turns"
            )));
        }
        return Ok(thread);
    }

    let child_thread_ids: HashSet<Uuid> = storage
        .list_branches_by_session(session_id)
        .await?
        .into_iter()
        .map(|branch| branch.child_thread_id)
        .collect();

    let mut root_threads = threads
        .into_iter()
        .filter(|thread| !child_thread_ids.contains(&thread.id));

    let root_thread = root_threads.next().ok_or_else(|| {
        GatewayError::ValidationError(format!("conversation {session_id} has no root thread"))
    })?;

    if root_threads.next().is_some() {
        return Err(GatewayError::ValidationError(format!(
            "conversation {session_id} has multiple root threads"
        )));
    }

    Ok(root_thread)
}

/// The thread a conversation is shown on when nothing names one: the thread
/// with the most recent activity among those not set aside, which is `root`
/// where nothing newer has happened on a branch.
///
/// An abandoned branch is never the one: the person set it aside, and it
/// takes no further messages. Two threads exactly as recent as each other
/// give the one made first, so the root before any branch.
pub(crate) async fn most_recent_thread(
    storage: &dyn Storage,
    root: &Thread,
) -> Result<Uuid, GatewayError> {
    let activity: HashMap<Uuid, _> = storage
        .latest_activity_by_session(root.session_id)
        .await?
        .into_iter()
        .collect();
    let mut chosen = (root.id, activity.get(&root.id).copied());
    for thread in storage.list_by_session(root.session_id).await? {
        if thread.id == root.id || thread.state == ThreadState::Abandoned {
            continue;
        }
        let latest = activity.get(&thread.id).copied();
        if latest > chosen.1 {
            chosen = (thread.id, latest);
        }
    }
    Ok(chosen.0)
}
