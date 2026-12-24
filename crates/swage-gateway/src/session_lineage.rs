//! A session's lineage: the sessions whose work started it.
//!
//! A session a person opened has no lineage beyond itself. Any other was
//! started by work in another session: a turn that delegated to it, a
//! workflow run a turn dispatched, a schedule an agent created, the
//! conversation a memory curator attends, an agent that opened a
//! conversation. That session is the one above it, and the sessions
//! above that, in order, complete its lineage ([`lineage`]).
//!
//! A conversation an agent opened is the person's to read and carry on like
//! any other, and its origin is `Direct`. The work it was opened in is kept
//! with it ([`crate::work_behind`]) and counts in its lineage, except for a
//! rule about sending to a conversation ([`Openers::Apart`]): an agent opens
//! one in order to send to it.
//!
//! Two sessions that share any session in their lineages are parts of one
//! piece of work ([`share_lineage`]): one started the other, or something
//! above both started each. A rule that must tell an agent's own work from
//! a stranger's asks that, and never compares two session ids alone, since
//! a parent can hand its work to a child and a child can reach a sibling
//! through the parent they share.
//!
//! What started a session is settled as it is opened, and any session above
//! it may be deleted while it goes on. So a session that work opens keeps
//! its lineage with it from then ([`STARTED_IN`]), and is read from that: no
//! deletion shortens a lineage. A session opened by 0.1.0 or earlier keeps none, and
//! its lineage is followed through the sessions still stored.
//!
//! A rule that outlasts the moment it is applied keeps a lineage, since the
//! sessions it would be read from again may be gone by then
//! ([`whole_lineage`]): an answer an agent gives is remembered with that
//! agent's lineage, and applies to no question whose asking session shares
//! it (`RememberedAnswer::leaves_out`).

use serde::{Deserialize, Serialize};
use swage_core::GatewayError;
use swage_storage::{Session, SessionOrigin};
use uuid::Uuid;

use crate::state::AppState;

/// The session metadata key of the lineage above a session that other work
/// opened, as it stood then. Absent from one a person opened, and from one
/// an agent opened for the person, whose opener is kept with the work it was
/// opened in ([`crate::work_behind::METADATA_KEY`]).
pub(crate) const STARTED_IN: &str = "started_in";

/// The lineage above a session, as it keeps it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct StartedIn {
    /// The sessions above it, nearest first.
    sessions: Vec<Uuid>,
    /// Those that are above it only as the work a conversation was opened in
    /// ([`Openers`]).
    openers: Vec<Uuid>,
    /// Whether the lineage was followed to a session nothing started.
    whole: bool,
    /// What a person finds the session under. `None` only where the rest of
    /// the record could not be read either.
    root: Option<Root>,
}

impl StartedIn {
    /// As it stands above whatever `parent` is about to start.
    pub(crate) async fn beneath(state: &AppState, parent: Uuid) -> Result<Self, GatewayError> {
        let started_by = lineage(state, parent, Openers::Apart).await?;
        let mut all = lineage(state, parent, Openers::Counted).await?;
        all.sessions
            .retain(|session| !started_by.sessions.contains(session));
        let root = match state.storage.get_session(parent).await? {
            Some(parent) => Some(root_of(state, &parent).await?),
            None => None,
        };
        Ok(Self {
            sessions: started_by.sessions,
            openers: all.sessions,
            whole: started_by.whole && all.whole,
            root,
        })
    }

    fn of(session: &Session) -> Option<Self> {
        Self::read(session.metadata.as_ref()?)
    }

    /// The lineage kept under [`STARTED_IN`] in `metadata`.
    pub(crate) fn read(metadata: &serde_json::Value) -> Option<Self> {
        let kept = metadata.get(STARTED_IN)?;
        // A record that cannot be read names nobody, and is no evidence of
        // a stranger.
        Some(serde_json::from_value(kept.clone()).unwrap_or(Self {
            sessions: Vec::new(),
            openers: Vec::new(),
            whole: false,
            root: None,
        }))
    }

    /// The lineage of `sessions` with this above them.
    fn above(self, mut sessions: Vec<Uuid>, openers: Openers) -> Lineage {
        extend(&mut sessions, self.sessions);
        if openers == Openers::Counted {
            extend(&mut sessions, self.openers);
        }
        Lineage {
            sessions,
            whole: self.whole,
        }
    }
}

/// Keep with a session about to be opened by the work of `parent`, in its
/// `metadata`, the lineage above it and the work behind it
/// ([`crate::work_behind`]).
pub(crate) async fn keep_what_opens(
    state: &AppState,
    parent: Uuid,
    work: &crate::work_behind::Behind,
    metadata: &mut serde_json::Value,
) -> Result<(), GatewayError> {
    metadata[STARTED_IN] = serde_json::json!(StartedIn::beneath(state, parent).await?);
    metadata[crate::work_behind::METADATA_KEY] = serde_json::json!(work);
    Ok(())
}

/// How far a session's origin is followed to its [`Root`]. A worker's
/// delegated child of a worker is three hops; anything deeper is a cycle in
/// the recorded origins, not a lineage.
const MAX_ORIGIN_HOPS: usize = 16;

/// What a person finds a session under: the conversation, schedule or
/// operator-started workflow run its origin leads to.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Root {
    Conversation(Uuid),
    Schedule(Uuid),
    WorkflowRun(Uuid),
}

/// The root of `session`, as it was kept when the session or the run it
/// works for was started, so that no deletion moves a session. Where none
/// was kept it is followed through what is still stored, to the last session
/// named.
///
/// It ends where a person looks for the session, and a lineage where the
/// work began: a schedule's run is found under the schedule, though the
/// schedule may be an agent's work, and a conversation an agent opened is
/// its own.
pub(crate) async fn root_of(state: &AppState, session: &Session) -> Result<Root, GatewayError> {
    let mut current = session.clone();
    for _ in 0..MAX_ORIGIN_HOPS {
        if let Some(root) = StartedIn::of(&current).and_then(|kept| kept.root) {
            return Ok(root);
        }
        let above = match current.origin {
            // A curator session files under the conversation it curated; one
            // that curated nothing in particular (an instruction from
            // Settings) is its own root.
            SessionOrigin::Direct
            | SessionOrigin::MemoryCuration {
                attended_session_id: None,
            } => return Ok(Root::Conversation(current.id)),
            SessionOrigin::ScheduleRun { schedule_id } => return Ok(Root::Schedule(schedule_id)),
            SessionOrigin::Delegation { parent_session_id } => parent_session_id,
            SessionOrigin::MemoryCuration {
                attended_session_id: Some(attended),
            } => attended,
            SessionOrigin::WorkflowWorker { mut run_id } => {
                let mut dispatching = None;
                for _ in 0..MAX_ORIGIN_HOPS {
                    let Some(run) = state.storage.get_workflow_run(run_id).await? else {
                        break;
                    };
                    match run.parent_run_id {
                        Some(parent_run_id) => run_id = parent_run_id,
                        None => {
                            dispatching = run.dispatching_session_id;
                            break;
                        }
                    }
                }
                let Some(dispatching) = dispatching else {
                    return Ok(Root::WorkflowRun(run_id));
                };
                if let Some(root) = crate::work_behind::run_started_in(state, run_id)
                    .await?
                    .and_then(|kept| kept.root)
                {
                    return Ok(root);
                }
                dispatching
            }
        };
        match state.storage.get_session(above).await? {
            Some(session) => current = session,
            None => return Ok(Root::Conversation(above)),
        }
    }
    let session_id = session.id;
    tracing::warn!(%session_id, "session origin chain exceeded {MAX_ORIGIN_HOPS} hops; treating as its own root");
    Ok(Root::Conversation(session_id))
}

/// How many parents a lineage is followed through. Delegation is bounded
/// far below this, so a longer chain is a fault in the stored origins and
/// not a deep one.
const MAX_LINEAGE_HOPS: usize = 16;

/// Whether the agent that opened a conversation is above it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Openers {
    Counted,
    Apart,
}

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
    /// not where the chain outran [`MAX_LINEAGE_HOPS`], or came to a
    /// session that is no longer stored.
    whole: bool,
}

/// `session_id` and each session above it, nearest first. What is kept with
/// a session as it is opened names the rest of the chain whatever has been
/// deleted since, and so does what is kept with the run a worker's session
/// serves. Where neither is kept, a parent that is no longer stored is the
/// last one named, since nothing above it can be read.
async fn lineage(
    state: &AppState,
    session_id: Uuid,
    openers: Openers,
) -> Result<Lineage, GatewayError> {
    // Boxed, since every tool call that may ask a question holds this walk.
    Box::pin(follow(state, session_id, openers)).await
}

async fn follow(
    state: &AppState,
    session_id: Uuid,
    openers: Openers,
) -> Result<Lineage, GatewayError> {
    let mut sessions = vec![session_id];
    let mut current = session_id;
    // The run whose dispatching session is `current`.
    let mut dispatched = None;
    for _ in 0..MAX_LINEAGE_HOPS {
        let Some(session) = state.storage.get_session(current).await? else {
            let kept = match dispatched.take() {
                Some(run_id) => crate::work_behind::run_started_in(state, run_id).await?,
                None => None,
            };
            return Ok(match kept {
                Some(kept) => kept.above(sessions, openers),
                None => Lineage {
                    sessions,
                    whole: false,
                },
            });
        };
        if let Some(kept) = StartedIn::of(&session) {
            return Ok(kept.above(sessions, openers));
        }
        let kept = match &session.origin {
            SessionOrigin::Direct if openers == Openers::Counted => {
                crate::work_behind::opened_in(&session)
            }
            SessionOrigin::ScheduleRun { .. } => {
                crate::work_behind::of_scheduled_session(state, current).await?
            }
            _ => None,
        };
        if let Some(kept) = kept {
            extend(&mut sessions, kept.sessions);
            return Ok(Lineage {
                sessions,
                whole: kept.whole,
            });
        }
        if let SessionOrigin::WorkflowWorker { run_id } = session.origin
            && let Some(run) = state.storage.get_workflow_run(run_id).await?
        {
            dispatched = crate::workflow::originating_run(state, &run)
                .await?
                .map(|run| run.id);
        }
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

/// Add the sessions of `more` that `sessions` does not name.
fn extend(sessions: &mut Vec<Uuid>, more: Vec<Uuid>) {
    for session in more {
        if !sessions.contains(&session) {
            sessions.push(session);
        }
    }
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
    let lineage = lineage(state, session_id, Openers::Counted).await?;
    Ok(lineage.whole.then_some(lineage.sessions))
}

/// Whether two sessions are parts of one piece of work: the same session,
/// one above the other, or two with a session above both.
///
/// A lineage that could not be followed to its end is taken to be shared
/// with any other. The callers are rules that refuse an agent its own
/// work, and a chain that is too long, or whose sessions are gone, is not
/// evidence of a stranger.
pub(crate) async fn share_lineage(
    state: &AppState,
    one: Uuid,
    other: Uuid,
    openers: Openers,
) -> Result<bool, GatewayError> {
    if one == other {
        return Ok(true);
    }
    let one = lineage(state, one, openers).await?;
    let other = lineage(state, other, openers).await?;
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
            assert!(
                share_lineage(&state, one, other, Openers::Counted)
                    .await
                    .unwrap()
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn two_children_of_one_session_share_its_lineage() {
        let (state, storage, topic) = state().await;
        let conversation = open(&storage, topic, SessionOrigin::Direct).await;
        let one = delegated(&storage, topic, conversation).await;
        let other = delegated(&storage, topic, conversation).await;

        assert!(
            share_lineage(&state, one, other, Openers::Counted)
                .await
                .unwrap()
        );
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

        assert!(
            share_lineage(&state, conversation, worker, Openers::Counted)
                .await
                .unwrap()
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn conversations_a_person_opened_share_no_lineage_and_nor_does_what_each_started() {
        let (state, storage, topic) = state().await;
        let one = open(&storage, topic, SessionOrigin::Direct).await;
        let other = open(&storage, topic, SessionOrigin::Direct).await;
        let child_of_other = delegated(&storage, topic, other).await;

        assert!(
            !share_lineage(&state, one, other, Openers::Counted)
                .await
                .unwrap()
        );
        assert!(
            !share_lineage(&state, one, child_of_other, Openers::Counted)
                .await
                .unwrap()
        );
        assert!(
            !share_lineage(&state, child_of_other, one, Openers::Counted)
                .await
                .unwrap()
        );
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

    /// A conversation an agent opened is that agent's work and its chain
    /// goes on above the agent, but sending to it is no reach into its own.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_conversation_an_agent_opened_has_its_opener_above_it() {
        let (state, storage, topic) = state().await;
        let conversation = open(&storage, topic, SessionOrigin::Direct).await;
        let agent = delegated(&storage, topic, conversation).await;
        let opened = storage
            .create_session(NewSession {
                metadata: Some(serde_json::json!({
                    crate::work_behind::METADATA_KEY: {
                        "sessions": [agent, conversation], "runs": [], "whole": true,
                    }
                })),
                ..swage_storage::fixtures::new_session(topic)
            })
            .await
            .expect("session")
            .id;
        let child = delegated(&storage, topic, opened).await;

        assert_eq!(
            whole_lineage(&state, child).await.unwrap(),
            Some(vec![child, opened, agent, conversation])
        );
        for own in [agent, conversation] {
            for other in [opened, child] {
                assert!(
                    share_lineage(&state, own, other, Openers::Counted)
                        .await
                        .unwrap()
                );
                assert!(
                    !share_lineage(&state, own, other, Openers::Apart)
                        .await
                        .unwrap()
                );
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_lineage_too_long_to_follow_is_taken_as_shared() {
        let (state, storage, topic) = state().await;
        let stranger = open(&storage, topic, SessionOrigin::Direct).await;
        let mut deepest = open(&storage, topic, SessionOrigin::Direct).await;
        for _ in 0..=MAX_LINEAGE_HOPS {
            deepest = delegated(&storage, topic, deepest).await;
        }

        assert!(
            share_lineage(&state, stranger, deepest, Openers::Counted)
                .await
                .unwrap()
        );
        assert_eq!(whole_lineage(&state, deepest).await.unwrap(), None);
    }

    /// Open a session beneath `parent` as delegating to it does.
    async fn started_by(state: &AppState, topic_id: Uuid, parent: Uuid) -> Uuid {
        let work = crate::work_behind::of_session(state, parent).await.unwrap();
        let mut metadata = serde_json::json!({});
        keep_what_opens(state, parent, &work, &mut metadata)
            .await
            .unwrap();
        state
            .storage
            .create_session(NewSession {
                origin: SessionOrigin::Delegation {
                    parent_session_id: parent,
                },
                metadata: Some(metadata),
                ..swage_storage::fixtures::new_session(topic_id)
            })
            .await
            .unwrap()
            .id
    }

    /// Whichever sessions between are deleted, those left know each other
    /// for the same work and a stranger for a stranger, both ways round.
    #[tokio::test(flavor = "multi_thread")]
    async fn deleting_the_sessions_between_leaves_a_lineage_whole() {
        let (state, storage, topic) = state().await;
        let stranger = open(&storage, topic, SessionOrigin::Direct).await;
        let conversation = open(&storage, topic, SessionOrigin::Direct).await;
        let child = started_by(&state, topic, conversation).await;
        let sibling = started_by(&state, topic, conversation).await;
        let grandchild = started_by(&state, topic, child).await;
        let deepest = started_by(&state, topic, grandchild).await;
        let left = [sibling, deepest];

        for deleted in [grandchild, child, conversation] {
            storage.delete_session(deleted).await.unwrap();
            assert_eq!(
                whole_lineage(&state, deepest).await.unwrap(),
                Some(vec![deepest, grandchild, child, conversation])
            );
            for openers in [Openers::Counted, Openers::Apart] {
                for (one, other) in [(left[0], left[1]), (left[1], left[0])] {
                    assert!(share_lineage(&state, one, other, openers).await.unwrap());
                }
                for own in left {
                    assert!(
                        !share_lineage(&state, own, stranger, openers).await.unwrap()
                            && !share_lineage(&state, stranger, own, openers).await.unwrap()
                    );
                }
            }
        }
    }

    /// What opened a conversation stays its opener, and no more than that,
    /// for the sessions opened beneath it once it is deleted.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_opener_is_kept_apart_once_the_conversation_it_opened_is_deleted() {
        let (state, storage, topic) = state().await;
        let agent = open(&storage, topic, SessionOrigin::Direct).await;
        let work = crate::work_behind::of_session(&state, agent).await.unwrap();
        let opened = storage
            .create_session(NewSession {
                metadata: Some(serde_json::json!({ crate::work_behind::METADATA_KEY: work })),
                ..swage_storage::fixtures::new_session(topic)
            })
            .await
            .unwrap()
            .id;
        let child = started_by(&state, topic, opened).await;
        storage.delete_session(opened).await.unwrap();

        for (openers, shared) in [(Openers::Counted, true), (Openers::Apart, false)] {
            assert_eq!(
                share_lineage(&state, agent, child, openers).await.unwrap(),
                shared
            );
        }
    }

    /// A worker is known by the record kept with its run once the
    /// conversation that dispatched it is deleted.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_worker_keeps_its_lineage_once_the_dispatching_conversation_is_deleted() {
        let (state, storage, topic) = state().await;
        let stranger = open(&storage, topic, SessionOrigin::Direct).await;
        let conversation = open(&storage, topic, SessionOrigin::Direct).await;
        let child = started_by(&state, topic, conversation).await;
        let run = storage
            .create_workflow_run(NewWorkflowRun {
                dispatching_session_id: Some(child),
                ..swage_storage::fixtures::new_workflow_run(topic)
            })
            .await
            .unwrap();
        crate::work_behind::keep_as_dispatched(&state, &run).await;
        let worker = open(
            &storage,
            topic,
            SessionOrigin::WorkflowWorker { run_id: run.id },
        )
        .await;
        storage.delete_session(child).await.unwrap();

        assert_eq!(
            whole_lineage(&state, worker).await.unwrap(),
            Some(vec![worker, child, conversation])
        );
        assert!(
            !share_lineage(&state, stranger, worker, Openers::Counted)
                .await
                .unwrap()
        );
    }
}
