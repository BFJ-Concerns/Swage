//! An agent standing in for the person in a session that is not its own.
//!
//! Some of what a person does by hand carries their authority into a
//! session, or into a workflow run a session started. A message they send
//! starts a turn that runs with that session's agent and grants, and an
//! answer they give to a question a run is waiting on decides what the run's
//! workers do next. An agent can do these things in their place, and what it
//! does then runs on the other session's authority and not on its own. So
//! every such act is held to three things, each kept in one place:
//!
//! - **The person asked first.** The resource's kind is listed in
//!   `swage_tool::configuration::STAND_INS`, and every operation of it that
//!   changes something is in its `admits` ([`crate::tool::resource`]), so
//!   each one waits for the person's yes.
//! - **Never the agent's own work.** The route's handler refuses an agent
//!   whose session shares a lineage with the session acted on
//!   ([`refuse_sending_to_own_work`]): the agent's own session, one that started it,
//!   one it started or opened, or one started by the same work. A workflow
//!   run is the work of the session that dispatched it, of whatever started
//!   the turn it was dispatched in, and of its own workers
//!   ([`refuse_own_run`]). A conversation the agent opened is not ruled out
//!   by its opening: it was opened to be sent to.
//! - **Recorded as the agent's.** The handler records the act against the
//!   thing acted on, naming the agent and the session it called from
//!   ([`record`]), so that nothing done this way reads afterwards as the
//!   person's.
//!
//! The catalogue's tests hold a resource to the first. The last two are
//! the handler's, since the person's client and the agent's tool reach the
//! same one:
//!
//! ```rust,ignore
//! pub async fn answer_workflow_question(
//!     State(state): State<AppState>,
//!     caller: RouteCaller,
//!     Path(run_id): Path<Uuid>,
//!     Json(request): Json<Answer>,
//! ) -> Result<Json<Answered>, ApiError> {
//!     let run = /* read what is to be acted on */;
//!     stand_in::refuse_own_run(&state, &caller, &run).await?;
//!     stand_in::to_its_end(async move {
//!         /* act, as for the person */
//!         stand_in::record(&state, &caller, Act { /* what was done */ }).await?;
//!         Ok(Json(response))
//!     })
//!     .await
//! }
//! ```
//!
//! # Adding one
//!
//! A resource of this kind is a resource like any other
//! ([`crate::tool::resource`]), with these besides: its kind joins
//! `STAND_INS`; every changing operation is named in its `admits`; and each
//! changing route's handler takes [`RouteCaller`], refuses the agent's own
//! work before it acts, and acts and records the act inside [`to_its_end`].
//! `conversation_turn` is the one to copy, and `workflow_question` where what
//! is acted on is a run. An act
//! that itself goes on to do more, as a reply control does, is recorded
//! before it begins.

use serde_json::json;
use swage_storage::WorkflowRunRecord;
use uuid::Uuid;

use crate::{
    config_change::RouteCaller, error::ApiError, session_lineage::Openers, state::AppState,
    work_behind,
};

/// Refuse an agent a message to a session of its own work, or a control run
/// on a reply there. A conversation the agent opened is not refused: it was
/// opened empty, to be sent to, and what the agent sends there is recorded
/// as its own.
pub(crate) async fn refuse_sending_to_own_work(
    state: &AppState,
    caller: &RouteCaller,
    session_id: Uuid,
) -> Result<(), ApiError> {
    let Some(own) = caller.session_id() else {
        return Ok(());
    };
    // A session that is not stored is the handler's to answer for.
    let stored = state
        .storage
        .get_session(session_id)
        .await
        .map_err(storage)?
        .is_some();
    let own_work = stored
        && crate::session_lineage::share_lineage(state, own, session_id, Openers::Apart).await?;
    if own_work {
        return Err(not_for_own_work());
    }
    Ok(())
}

/// Refuse an agent an act on `run` where the run is its own work: its chain
/// was dispatched in work the agent's own is part of, or the agent works in
/// it. The person is never refused.
///
/// Both sides are the whole of the work, as [`crate::work_behind`] has it:
/// the run's as it was kept when the run was dispatched, so nothing deleted
/// since changes the answer, and the agent's as it stands. Each counts what
/// started the turn at work as well as the session, so a run made on an
/// agent's message, reply control or schedule in another conversation is
/// that agent's.
///
/// A run nothing dispatched is one the person started, and is the work of
/// its workers alone. An agent is refused a run whose chain is no longer
/// stored, or that a session dispatched and nothing was kept with, since
/// nothing shows whose work it was.
pub(crate) async fn refuse_own_run(
    state: &AppState,
    caller: &RouteCaller,
    run: &WorkflowRunRecord,
) -> Result<(), ApiError> {
    if caller.agent().is_none() {
        return Ok(());
    }
    let origin = crate::workflow::originating_run(state, run)
        .await
        .map_err(storage)?
        .ok_or_else(not_for_own_work)?;
    let own = work_behind::of_caller(state, caller).await?;
    let runs = work_behind::of_run(state, &origin).await?;
    if own.runs.contains(&origin.id) || own.meets(&runs) {
        return Err(not_for_own_work());
    }
    Ok(())
}

fn storage(error: swage_core::StorageError) -> ApiError {
    ApiError::internal(error.to_string())
}

/// The refusal an agent reads when it reaches for its own work, or for
/// more than the one session where that would cover its own work.
pub(crate) fn not_for_own_work() -> ApiError {
    ApiError::conflict(
        "This belongs to your own work: the conversation you are running in, one that started \
         it, one it started or opened, or a workflow run any of them started. You can act in \
         the person's place only in work that is not yours, so leave this for the person and \
         tell them it is waiting."
            .into(),
    )
}

/// Carry an act and its record through together, whether or not the caller
/// is still waiting: an agent stopped part-way through its call leaves no
/// act without the record that it was an agent's.
pub(crate) async fn to_its_end<T: Send + 'static>(
    act: impl Future<Output = Result<T, ApiError>> + Send + 'static,
) -> Result<T, ApiError> {
    tokio::spawn(Box::pin(act))
        .await
        .map_err(|error| ApiError::internal(error.to_string()))?
}

/// One thing an agent did in the person's place.
pub(crate) struct Act<'a> {
    /// The conversation it was done to, which the record is found from: the
    /// one that asked, or that started the run acted on.
    pub session_id: Option<Uuid>,
    /// Whether what was done outlasts that conversation, as an answer to a
    /// workflow run does, or one remembered beyond its session. The record
    /// is then filed under no session, since deleting a session deletes what
    /// is filed under it.
    pub outlasts_session: bool,
    /// What was acted on, by the kind and id its other audit events carry
    /// (`approval` and the question's id, `turn` and the turn's,
    /// `workflow_run` and the run's), so that this event reads beside them.
    pub entity_kind: &'a str,
    pub entity_id: String,
    /// The operation, by its route's `operation_id`.
    pub action: &'a str,
    /// One line a person reads in the record.
    pub summary: String,
    /// What was done, as the record keeps it: the answer and its scope, the
    /// message sent.
    pub detail: serde_json::Value,
}

/// Record an act as the agent's. A person's own act keeps the record it
/// always had, and nothing is added to it here.
///
/// The event is kept against the thing acted on for as long as what was done
/// is, in the audit trail of the session acted in where that is as long, and
/// names the agent, the session and turn it called from and
/// the tool it called. Like a configuration change's record
/// ([`crate::config_change`]), it is part of the act: one that cannot be
/// recorded is answered as the error it is, naming the act as done.
pub(crate) async fn record(
    state: &AppState,
    caller: &RouteCaller,
    act: Act<'_>,
) -> Result<(), ApiError> {
    let Some(agent) = caller.agent() else {
        return Ok(());
    };
    let summary = act.summary.clone();
    let mut metadata = json!({
        "action": act.action,
        "source": agent.tool,
        "detail": act.detail,
    });
    agent.acting().name_in(&mut metadata);
    if let Some(session_id) = act.session_id {
        swage_storage::name_acted_on(session_id, &mut metadata);
    }
    state
        .storage
        .create_audit_event(swage_storage::NewAuditEvent {
            id: Uuid::new_v4().to_string(),
            session_id: act.session_id.filter(|_| !act.outlasts_session),
            entity_kind: act.entity_kind.to_owned(),
            entity_id: act.entity_id,
            event_kind: EVENT_KIND.to_owned(),
            summary: act.summary,
            metadata,
        })
        .await
        .map(|_| ())
        .map_err(|error| {
            ApiError::internal(format!(
                "'{summary}' was done but recording it failed ({error}); the record does not \
                 show that an agent did this"
            ))
        })
}

/// The audit event that says an agent, and not the person, did something
/// a person does.
pub(crate) const EVENT_KIND: &str = "agent_stood_in";

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use swage_storage::{
        AuditStore, NewSession, NewWorkflowRun, SessionOrigin, SessionStore, SqliteStorage,
        TopicStore, WorkflowStore,
    };

    use super::*;
    use crate::config_change::AgentCaller;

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

    fn agent_in(session_id: Uuid) -> RouteCaller {
        AgentCaller {
            tool: "pending_question",
            session_id,
            agent_id: "reviewer".into(),
            turn_id: None,
            access: None,
            reply_control: None,
        }
        .into()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_agent_is_refused_its_own_work_and_the_person_is_refused_nothing() {
        let (state, storage, topic) = state().await;
        let own = open(&storage, topic, SessionOrigin::Direct).await;
        let child = open(
            &storage,
            topic,
            SessionOrigin::Delegation {
                parent_session_id: own,
            },
        )
        .await;
        let stranger = open(&storage, topic, SessionOrigin::Direct).await;
        let agent = agent_in(own);
        let person = RouteCaller::default();

        for session in [own, child] {
            assert!(
                refuse_sending_to_own_work(&state, &agent, session)
                    .await
                    .is_err()
            );
            assert!(
                refuse_sending_to_own_work(&state, &person, session)
                    .await
                    .is_ok()
            );
        }
        assert!(
            refuse_sending_to_own_work(&state, &agent, stranger)
                .await
                .is_ok()
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_run_is_the_work_of_the_session_that_dispatched_it_and_of_its_workers() {
        let (state, storage, topic) = state().await;
        let run = async |dispatching: Option<Uuid>, parent: Option<Uuid>| {
            let run = storage
                .create_workflow_run(NewWorkflowRun {
                    dispatching_session_id: dispatching,
                    parent_run_id: parent,
                    parent_seq: parent.map(|_| 1),
                    ..swage_storage::fixtures::new_workflow_run(topic)
                })
                .await
                .expect("run");
            work_behind::keep_as_dispatched(&state, &run).await;
            run
        };
        let conversation = open(&storage, topic, SessionOrigin::Direct).await;
        let stranger = open(&storage, topic, SessionOrigin::Direct).await;
        let dispatched = run(Some(conversation), None).await;
        let composed = run(None, Some(dispatched.id)).await;
        let the_persons = run(None, None).await;
        let composed_of_the_persons = run(None, Some(the_persons.id)).await;
        let worker = open(
            &storage,
            topic,
            SessionOrigin::WorkflowWorker {
                run_id: composed_of_the_persons.id,
            },
        )
        .await;
        let helper = open(
            &storage,
            topic,
            SessionOrigin::Delegation {
                parent_session_id: worker,
            },
        )
        .await;
        let gone = run(Some(Uuid::new_v4()), None).await;

        let refused = async |session: Uuid, run: &WorkflowRunRecord| {
            refuse_own_run(&state, &agent_in(session), run)
                .await
                .is_err()
        };
        for run in [&dispatched, &composed] {
            assert!(refused(conversation, run).await);
            assert!(!refused(stranger, run).await);
        }
        for run in [&the_persons, &composed_of_the_persons] {
            assert!(refused(worker, run).await);
            assert!(refused(helper, run).await);
            assert!(!refused(stranger, run).await);
        }
        assert!(refused(stranger, &gone).await);
        for run in [&dispatched, &the_persons, &gone] {
            assert!(
                refuse_own_run(&state, &RouteCaller::default(), run)
                    .await
                    .is_ok()
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_agents_act_is_recorded_as_its_own_and_a_persons_adds_no_record() {
        let (state, storage, topic) = state().await;
        let own = open(&storage, topic, SessionOrigin::Direct).await;
        let stranger = open(&storage, topic, SessionOrigin::Direct).await;
        let act = || Act {
            session_id: Some(stranger),
            outlasts_session: false,
            entity_kind: "approval",
            entity_id: "question-1".into(),
            action: "answer_pending_question",
            summary: "reviewer allowed a question once".into(),
            detail: json!({"decision": "approved", "scope": "once"}),
        };

        record(&state, &RouteCaller::default(), act())
            .await
            .unwrap();
        record(&state, &agent_in(own), act()).await.unwrap();

        let events: Vec<_> = storage
            .list_audit_events_by_session(stranger)
            .await
            .unwrap()
            .into_iter()
            .filter(|event| event.event_kind == EVENT_KIND)
            .collect();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].entity_id, "question-1");
        assert_eq!(events[0].metadata["agent_id"], "reviewer");
        assert_eq!(events[0].metadata["agent_session_id"], json!(own));
        assert_eq!(events[0].metadata["source"], "pending_question");
    }
}
