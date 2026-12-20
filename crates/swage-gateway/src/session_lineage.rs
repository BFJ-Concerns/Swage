//! A session's lineage: the sessions whose work started it.
//!
//! A session a person opened has no lineage beyond itself. Any other was
//! started by work in another session: a turn that delegated to it, a
//! workflow run a turn dispatched, a schedule an agent created, the
//! conversation a memory curator attends. That session is its parent
//! ([`parent_session`]), and the parents above it, in order, are its
//! lineage ([`lineage`]).
//!
//! Two sessions that share any session in their lineages are parts of one
//! piece of work ([`share_lineage`]): one started the other, or something
//! above both started each. A rule that must tell an agent's own work from
//! a stranger's asks that, and never compares two session ids alone, since
//! a parent can hand its work to a child and a child can reach a sibling
//! through the parent they share.
//!
//! A rule that outlasts the moment it is applied keeps a lineage, since the
//! sessions it would be read from again may be gone by then
//! ([`whole_lineage`]): an answer an agent gives is remembered with that
//! agent's lineage, and applies to no question whose asking session shares
//! it (`RememberedAnswer::leaves_out`).

use swage_core::GatewayError;
use swage_storage::SessionOrigin;
use uuid::Uuid;

use crate::state::AppState;

/// How many parents a lineage is followed through. Delegation is bounded
/// far below this, so a longer chain is a fault in the stored origins and
/// not a deep one.
const MAX_LINEAGE_HOPS: usize = 16;

/// The session whose work started a session of this origin, where a
/// session's did.
pub(crate) async fn parent_session(
    state: &AppState,
    origin: &SessionOrigin,
) -> Result<Option<Uuid>, GatewayError> {
    match origin {
        SessionOrigin::Delegation { parent_session_id } => Ok(Some(*parent_session_id)),
        SessionOrigin::WorkflowWorker { run_id } => {
            match state.storage.get_workflow_run(*run_id).await? {
                Some(run) => crate::workflow::dispatching_session(state, &run)
                    .await
                    .map_err(Into::into),
                None => Ok(None),
            }
        }
        SessionOrigin::ScheduleRun { schedule_id } => {
            // Creation provenance lives in the unified audit trail. Schedules
            // made by a person have no spawning session.
            let events = state
                .storage
                .list_audit_events_filtered(swage_storage::AuditEventFilter {
                    entity_kind: Some("schedule".into()),
                    entity_id: Some(schedule_id.to_string()),
                    event_kind: Some("configuration_change".into()),
                    limit: usize::MAX,
                    ..Default::default()
                })
                .await?;
            Ok(events
                .into_iter()
                .find(|event| {
                    event
                        .metadata
                        .get("action")
                        .and_then(serde_json::Value::as_str)
                        == Some("create_schedule")
                })
                .and_then(|event| event.session_id))
        }
        SessionOrigin::MemoryCuration {
            attended_session_id,
        } => Ok(*attended_session_id),
        SessionOrigin::Direct => Ok(None),
    }
}

/// A session with the sessions above it, nearest first.
struct Lineage {
    sessions: Vec<Uuid>,
    /// Whether the chain was followed to a session nothing started. It is
    /// not where the chain outran [`MAX_LINEAGE_HOPS`].
    whole: bool,
}

/// `session_id` and each session above it, nearest first. A parent that is
/// no longer stored is the last one named: nothing above it can be read.
async fn lineage(state: &AppState, session_id: Uuid) -> Result<Lineage, GatewayError> {
    let mut sessions = vec![session_id];
    let mut current = session_id;
    for _ in 0..MAX_LINEAGE_HOPS {
        let Some(session) = state.storage.get_session(current).await? else {
            return Ok(Lineage {
                sessions,
                whole: true,
            });
        };
        match parent_session(state, &session.origin).await? {
            // A stored cycle ends where it closes.
            Some(parent) if !sessions.contains(&parent) => {
                sessions.push(parent);
                current = parent;
            }
            _ => {
                return Ok(Lineage {
                    sessions,
                    whole: true,
                });
            }
        }
    }
    Ok(Lineage {
        sessions,
        whole: false,
    })
}

/// `session_id` and each session above it, nearest first, where the chain
/// was followed to a session nothing started; `None` where it was not, and
/// the lineage names only part of the work.
///
/// A caller that keeps a lineage, or weighs one against a kept one, treats
/// `None` as [`share_lineage`] treats a chain too long to read: as no
/// evidence of a stranger.
pub(crate) async fn whole_lineage(
    state: &AppState,
    session_id: Uuid,
) -> Result<Option<Vec<Uuid>>, GatewayError> {
    let lineage = lineage(state, session_id).await?;
    Ok(lineage.whole.then_some(lineage.sessions))
}

/// Whether two sessions are parts of one piece of work: the same session,
/// one above the other, or two with a session above both.
///
/// A lineage that could not be followed to its end is taken to be shared
/// with any other. The callers are rules that refuse an agent its own
/// work, and a chain too long to read is not evidence of a stranger.
pub(crate) async fn share_lineage(
    state: &AppState,
    one: Uuid,
    other: Uuid,
) -> Result<bool, GatewayError> {
    if one == other {
        return Ok(true);
    }
    let one = lineage(state, one).await?;
    let other = lineage(state, other).await?;
    Ok(!one.whole
        || !other.whole
        || one
            .sessions
            .iter()
            .any(|session| other.sessions.contains(session)))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use swage_storage::{
        NewSession, NewWorkflowRun, SessionStore, SqliteStorage, TopicStore, WorkflowStore,
    };

    use super::*;

    async fn state() -> (AppState, Arc<SqliteStorage>, Uuid) {
        let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
        let state = AppState::for_test(
            Arc::clone(&storage) as Arc<dyn swage_storage::Storage>,
            Arc::clone(&storage) as Arc<dyn TopicStore>,
            Arc::new(crate::test_support::MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
        );
        let topic = storage.general_scope().await.expect("general scope").id;
        (state, storage, topic)
    }

    async fn open(storage: &SqliteStorage, topic_id: Uuid, origin: SessionOrigin) -> Uuid {
        storage
            .create_session(NewSession {
                origin,
                ..swage_storage::fixtures::new_session(topic_id)
            })
            .await
            .expect("session")
            .id
    }

    async fn delegated(storage: &SqliteStorage, topic_id: Uuid, parent: Uuid) -> Uuid {
        open(
            storage,
            topic_id,
            SessionOrigin::Delegation {
                parent_session_id: parent,
            },
        )
        .await
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_session_shares_its_lineage_with_itself_and_with_those_above_and_below_it() {
        let (state, storage, topic) = state().await;
        let conversation = open(&storage, topic, SessionOrigin::Direct).await;
        let child = delegated(&storage, topic, conversation).await;
        let grandchild = delegated(&storage, topic, child).await;

        for (one, other) in [
            (conversation, conversation),
            (conversation, child),
            (child, conversation),
            (conversation, grandchild),
            (grandchild, conversation),
        ] {
            assert!(share_lineage(&state, one, other).await.unwrap());
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn two_children_of_one_session_share_its_lineage() {
        let (state, storage, topic) = state().await;
        let conversation = open(&storage, topic, SessionOrigin::Direct).await;
        let one = delegated(&storage, topic, conversation).await;
        let other = delegated(&storage, topic, conversation).await;

        assert!(share_lineage(&state, one, other).await.unwrap());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_worker_shares_the_lineage_of_the_session_that_dispatched_its_run() {
        let (state, storage, topic) = state().await;
        let conversation = open(&storage, topic, SessionOrigin::Direct).await;
        let run = storage
            .create_workflow_run(NewWorkflowRun {
                dispatching_session_id: Some(conversation),
                inline_workflow_name: Some("build-verify".to_string()),
                source: Some("return null;".to_string()),
                source_hash: "hash".to_string(),
                budget: serde_json::Value::Null,
                ..swage_storage::fixtures::new_workflow_run(topic)
            })
            .await
            .expect("run")
            .id;
        let worker = open(
            &storage,
            topic,
            SessionOrigin::WorkflowWorker { run_id: run },
        )
        .await;

        assert!(share_lineage(&state, conversation, worker).await.unwrap());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn conversations_a_person_opened_share_no_lineage_and_nor_does_what_each_started() {
        let (state, storage, topic) = state().await;
        let one = open(&storage, topic, SessionOrigin::Direct).await;
        let other = open(&storage, topic, SessionOrigin::Direct).await;
        let child_of_other = delegated(&storage, topic, other).await;

        assert!(!share_lineage(&state, one, other).await.unwrap());
        assert!(!share_lineage(&state, one, child_of_other).await.unwrap());
        assert!(!share_lineage(&state, child_of_other, one).await.unwrap());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_whole_lineage_names_the_session_and_those_above_it_nearest_first() {
        let (state, storage, topic) = state().await;
        let conversation = open(&storage, topic, SessionOrigin::Direct).await;
        let child = delegated(&storage, topic, conversation).await;
        let grandchild = delegated(&storage, topic, child).await;

        assert_eq!(
            whole_lineage(&state, grandchild).await.unwrap(),
            Some(vec![grandchild, child, conversation])
        );
        assert_eq!(
            whole_lineage(&state, conversation).await.unwrap(),
            Some(vec![conversation])
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_lineage_too_long_to_follow_is_taken_as_shared() {
        let (state, storage, topic) = state().await;
        let stranger = open(&storage, topic, SessionOrigin::Direct).await;
        let mut deepest = open(&storage, topic, SessionOrigin::Direct).await;
        for _ in 0..=MAX_LINEAGE_HOPS {
            deepest = delegated(&storage, topic, deepest).await;
        }

        assert!(share_lineage(&state, stranger, deepest).await.unwrap());
        assert_eq!(whole_lineage(&state, deepest).await.unwrap(), None);
    }
}
