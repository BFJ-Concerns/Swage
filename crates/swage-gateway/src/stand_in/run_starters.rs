//! The sessions whose work started a workflow run.
//!
//! A run records the session that dispatched it, whose lineage
//! ([`crate::session_lineage`]) says what started that session. The turn
//! that dispatched it may be another agent's work besides: a message that
//! agent sent into the conversation, a reply control it ran there, or a
//! schedule it made that continues the conversation. A session runs one
//! turn at a time, so a run made while such a turn was running is one that
//! turn's work made, and the session that started the turn is behind the
//! run too.

use chrono::{DateTime, Utc};
use swage_protocol::client::schedule::SessionPolicy;
use swage_storage::{AuditEventFilter, SessionOrigin, WorkflowRunRecord};
use uuid::Uuid;

use super::{EVENT_KIND, not_for_own_work, storage};
use crate::{error::ApiError, session_lineage, state::AppState};

/// How many sessions a run is followed back through. Work passed between
/// more is not followed to its start, and an agent is refused its run.
const MAX_STARTERS: usize = 64;

/// The sessions behind `run`, which `dispatching` dispatched: that session,
/// each session above it, each that started the turn one of them was
/// working in when it made the next, and so on from those.
pub(super) async fn run_starters(
    state: &AppState,
    run: &WorkflowRunRecord,
    dispatching: Uuid,
) -> Result<Vec<Uuid>, ApiError> {
    // Each session with the moments its work is known to have led to the
    // run: when it made what is below it, and when that made the run.
    let mut to_follow = vec![(dispatching, vec![run.created_at])];
    let mut followed = Vec::new();
    while let Some(step) = to_follow.pop() {
        if followed.contains(&step) {
            continue;
        }
        if followed.len() == MAX_STARTERS {
            return Err(not_for_own_work());
        }
        followed.push(step.clone());
        let (session_id, mut moments) = step;
        for (starter, at) in turn_starters(state, session_id, &moments).await? {
            to_follow.push((starter, vec![at]));
        }
        let Some(session) = state
            .storage
            .get_session(session_id)
            .await
            .map_err(storage)?
        else {
            continue;
        };
        moments.push(session.created_at);
        if let SessionOrigin::WorkflowWorker { run_id } = session.origin
            && let Some(worked_in) = state
                .storage
                .get_workflow_run(run_id)
                .await
                .map_err(storage)?
            && let Some(origin) = crate::workflow::originating_run(state, &worked_in)
                .await
                .map_err(storage)?
        {
            moments.push(origin.created_at);
        }
        if let Some(parent) = session_lineage::session_above(state, &session).await? {
            to_follow.push((parent, moments));
        }
    }
    let mut sessions: Vec<Uuid> = followed.into_iter().map(|(session, _)| session).collect();
    sessions.sort_unstable();
    sessions.dedup();
    Ok(sessions)
}

/// The sessions whose work started a turn of `session_id` that was running
/// at one of `moments`, each with when it did.
async fn turn_starters(
    state: &AppState,
    session_id: Uuid,
    moments: &[DateTime<Utc>],
) -> Result<Vec<(Uuid, DateTime<Utc>)>, ApiError> {
    let mut starters = Vec::new();
    let acts = state
        .storage
        .list_audit_events_filtered(AuditEventFilter {
            session_id: Some(session_id),
            event_kind: Some(EVENT_KIND.into()),
            limit: usize::MAX,
            ..Default::default()
        })
        .await
        .map_err(storage)?;
    for act in acts {
        let turn = match act.entity_kind.as_str() {
            "turn" => Some(act.entity_id.as_str()),
            _ => act.metadata["detail"]["started_turn_id"].as_str(),
        };
        let ids = turn
            .and_then(|turn| turn.parse().ok())
            .zip(super::acting_session(&act));
        if let Some((turn, starter)) = ids
            && running_at(state, turn, moments).await?
        {
            starters.push((starter, act.created_at));
        }
    }
    for schedule in state.storage.list_schedules().await.map_err(storage)? {
        if !matches!(schedule.session_policy, SessionPolicy::Continuation { session_id: continued } if continued == session_id)
        {
            continue;
        }
        let made_by = SessionOrigin::ScheduleRun {
            schedule_id: schedule.id,
        };
        let Some(creator) = session_lineage::parent_session(state, &made_by).await? else {
            continue;
        };
        for run in state
            .storage
            .list_schedule_runs(schedule.id)
            .await
            .map_err(storage)?
        {
            if let Some(turn) = run.turn_id
                && running_at(state, turn, moments).await?
            {
                starters.push((creator, schedule.created_at));
                break;
            }
        }
    }
    Ok(starters)
}

async fn running_at(
    state: &AppState,
    turn_id: Uuid,
    moments: &[DateTime<Utc>],
) -> Result<bool, ApiError> {
    let turn = state.storage.get_turn(turn_id).await.map_err(storage)?;
    Ok(turn.is_some_and(|turn| {
        moments.iter().any(|moment| {
            turn.created_at <= *moment && turn.completed_at.is_none_or(|ended| *moment <= ended)
        })
    }))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::json;
    use swage_protocol::client::schedule::ScheduleCreator;
    use swage_storage::{
        NewSchedule, NewScheduleRun, NewThread, NewTurn, NewWorkflowRun, ScheduleKind,
        ScheduleRunTrigger, ScheduleRunUpdate, ScheduleStatus, SqliteStorage, Storage, TopicStore,
        TurnState,
    };

    use super::super::{Act, record, refuse_own_run};
    use super::*;
    use crate::config_change::{AgentCaller, RouteCaller};

    struct Installation {
        state: AppState,
        topic: Uuid,
    }

    impl Installation {
        async fn new() -> Self {
            let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
            let topic = storage.general_scope().await.expect("general scope").id;
            let state = AppState::for_test(
                Arc::clone(&storage) as Arc<dyn Storage>,
                storage as Arc<dyn TopicStore>,
                Arc::new(crate::test_support::MockProvider::new(vec![])),
                swage_config::ResolvedConfig::default(),
                crate::tool::ToolDispatcher::allow_all(vec![]),
                None,
            );
            Self { state, topic }
        }

        async fn conversation(&self) -> Uuid {
            self.state
                .storage
                .create_session(swage_storage::fixtures::new_session(self.topic))
                .await
                .expect("a conversation")
                .id
        }

        async fn child_of(&self, parent_session_id: Uuid) -> Uuid {
            self.state
                .storage
                .create_session(swage_storage::NewSession {
                    origin: SessionOrigin::Delegation { parent_session_id },
                    ..swage_storage::fixtures::new_session(self.topic)
                })
                .await
                .expect("a delegated session")
                .id
        }

        async fn turn_begins(&self, session_id: Uuid) -> Uuid {
            let storage = &self.state.storage;
            let thread = storage
                .create(NewThread {
                    session_id,
                    agent_id: "gateway".into(),
                })
                .await
                .expect("a thread");
            storage
                .create_turn(NewTurn {
                    thread_id: thread.id,
                    agent_id: "gateway".into(),
                    state: TurnState::Processing,
                    user_input: None,
                    parent_turn_id: None,
                })
                .await
                .expect("a turn")
                .id
        }

        async fn turn_ends(&self, turn: Uuid) {
            self.state
                .storage
                .update_turn_state(turn, TurnState::Completed)
                .await
                .expect("the turn ends");
        }

        /// A turn of `session_id` that a message from `sender` starts.
        async fn message_begins_turn(&self, sender: Uuid, session_id: Uuid) -> Uuid {
            let turn = self.turn_begins(session_id).await;
            self.stood_in(sender, session_id, "turn", turn, json!({}))
                .await;
            turn
        }

        async fn stood_in(
            &self,
            agent: Uuid,
            session_id: Uuid,
            entity_kind: &str,
            entity_id: Uuid,
            detail: serde_json::Value,
        ) {
            let act = Act {
                session_id: Some(session_id),
                entity_kind,
                entity_id: entity_id.to_string(),
                action: "submit_turn",
                summary: "an agent stood in".into(),
                detail,
            };
            record(&self.state, &agent_in(agent), act)
                .await
                .expect("the act is recorded");
        }

        async fn run_from(&self, session_id: Uuid) -> WorkflowRunRecord {
            self.state
                .storage
                .create_workflow_run(NewWorkflowRun {
                    dispatching_session_id: Some(session_id),
                    ..swage_storage::fixtures::new_workflow_run(self.topic)
                })
                .await
                .expect("a run")
        }

        async fn refuses(&self, agent: Uuid, run: &WorkflowRunRecord) -> bool {
            refuse_own_run(&self.state, &agent_in(agent), run)
                .await
                .is_err()
        }
    }

    fn agent_in(session_id: Uuid) -> RouteCaller {
        AgentCaller {
            tool: "workflow_question",
            session_id,
            agent_id: "reviewer".into(),
        }
        .into()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_run_made_in_a_turn_an_agents_message_started_is_that_agents() {
        let on = Installation::new().await;
        let (agent, other, stranger) = (
            on.conversation().await,
            on.conversation().await,
            on.conversation().await,
        );

        let the_persons = on.turn_begins(other).await;
        let before = on.run_from(other).await;
        on.turn_ends(the_persons).await;
        let sent = on.message_begins_turn(agent, other).await;
        let during = on.run_from(other).await;
        let delegated = on.run_from(on.child_of(other).await).await;
        on.turn_ends(sent).await;
        let after = on.run_from(other).await;

        for run in [&during, &delegated] {
            assert!(on.refuses(agent, run).await);
            assert!(on.refuses(on.child_of(agent).await, run).await);
            assert!(!on.refuses(stranger, run).await);
        }
        for run in [&before, &after] {
            assert!(!on.refuses(agent, run).await);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_run_is_followed_back_through_one_message_after_another() {
        let on = Installation::new().await;
        let (agent, relay, other) = (
            on.conversation().await,
            on.conversation().await,
            on.conversation().await,
        );
        on.message_begins_turn(agent, relay).await;
        on.message_begins_turn(relay, other).await;
        let run = on.run_from(other).await;

        assert!(on.refuses(relay, &run).await);
        assert!(on.refuses(agent, &run).await);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_run_made_in_a_reply_an_agents_control_started_is_that_agents() {
        let on = Installation::new().await;
        let (agent, other) = (on.conversation().await, on.conversation().await);
        let reply = on.turn_begins(other).await;
        on.stood_in(
            agent,
            other,
            "message",
            Uuid::new_v4(),
            json!({ "started_turn_id": reply }),
        )
        .await;

        assert!(on.refuses(agent, &on.run_from(other).await).await);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_run_made_in_a_turn_an_agents_schedule_started_is_that_agents() {
        let on = Installation::new().await;
        let (agent, other, stranger) = (
            on.conversation().await,
            on.conversation().await,
            on.conversation().await,
        );
        let storage = &on.state.storage;
        let schedule = storage
            .create_schedule(NewSchedule {
                id: Uuid::new_v4(),
                message: "Build it".into(),
                status: ScheduleStatus::Active,
                kind: ScheduleKind::Cron,
                expression: "0 9 * * *".into(),
                session_policy: SessionPolicy::Continuation { session_id: other },
                creator: ScheduleCreator::User,
                delivery_routing: json!({}),
                gate: None,
                next_run_at: None,
                last_run_at: None,
            })
            .await
            .expect("a schedule");
        crate::config_change::record_config_change(
            &on.state,
            crate::config_change::ConfigChange {
                entity_kind: "schedule",
                entity_id: &schedule.id.to_string(),
                action: "create_schedule",
                source: "schedule",
                session_id: Some(agent),
                summary: "an agent made a schedule",
                prior_state: None,
                new_state: None,
            },
        )
        .await
        .expect("its creation is recorded");
        let turn = on.turn_begins(other).await;
        let fired = storage
            .create_schedule_run(NewScheduleRun::pending(
                schedule.id,
                ScheduleRunTrigger::Tick,
                None,
            ))
            .await
            .expect("the schedule fires");
        storage
            .update_schedule_run(
                fired.id,
                ScheduleRunUpdate {
                    turn_id: Some(turn),
                    ..Default::default()
                },
            )
            .await
            .expect("its turn is recorded");
        let run = on.run_from(other).await;

        assert!(on.refuses(agent, &run).await);
        assert!(!on.refuses(stranger, &run).await);
    }
}
