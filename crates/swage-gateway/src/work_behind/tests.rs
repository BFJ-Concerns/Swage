//! Whose work a run is, with what led to it changed or deleted before it is
//! asked about.

mod schedule_answers;

use std::sync::Arc;

use swage_core::StreamChunk;
use swage_protocol::client::schedule::{
    CreateScheduleRequest, ScheduleSpec, SessionPolicy, UpdateScheduleRequest,
};
use swage_storage::{
    NewSession, NewThread, NewTurn, NewWorkflowRun, SqliteStorage, Storage, TopicStore, Turn,
    TurnState,
};

use super::*;
use crate::config_change::AgentCaller;
use crate::stand_in::{refuse_own_run, refuse_sending_to_own_work};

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
            Arc::new(crate::test_support::MockProvider::new(vec![
                StreamChunk::Delta {
                    content: "Done.".into(),
                },
                StreamChunk::Done {
                    finish_reason: None,
                },
            ])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
        );
        Self { state, topic }
    }

    async fn open(&self, origin: SessionOrigin) -> Uuid {
        let session = self
            .state
            .storage
            .create_session(NewSession {
                origin,
                ..swage_storage::fixtures::new_session(self.topic)
            })
            .await
            .expect("a session");
        self.state
            .storage
            .create(NewThread {
                session_id: session.id,
                agent_id: "gateway".into(),
            })
            .await
            .expect("its thread");
        session.id
    }

    async fn conversation(&self) -> Uuid {
        self.open(SessionOrigin::Direct).await
    }

    async fn delete(&self, session_id: Uuid) {
        assert!(
            self.state
                .storage
                .delete_session(session_id)
                .await
                .expect("deleted")
        );
    }

    async fn turn_begins(&self, session_id: Uuid) -> Uuid {
        let thread = self
            .state
            .storage
            .create(NewThread {
                session_id,
                agent_id: "gateway".into(),
            })
            .await
            .expect("a thread");
        self.state
            .storage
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

    /// A turn of `session_id` started by a message from an agent in
    /// `sender`, kept with it as sending one does.
    async fn message_begins_turn(&self, sender: Uuid, session_id: Uuid) -> Uuid {
        let turn = self.turn_begins(session_id).await;
        let behind = of_session(&self.state, sender).await.expect("its work");
        keep(&self.state, Some(session_id), TURN, turn, &behind)
            .await
            .expect("kept");
        turn
    }

    async fn run_from(&self, dispatching_session_id: Option<Uuid>) -> WorkflowRunRecord {
        let run = self
            .state
            .storage
            .create_workflow_run(NewWorkflowRun {
                dispatching_session_id,
                ..swage_storage::fixtures::new_workflow_run(self.topic)
            })
            .await
            .expect("a run");
        keep_as_dispatched(&self.state, &run).await;
        run
    }

    async fn refuses(&self, agent: Uuid, run: &WorkflowRunRecord) -> bool {
        refuse_own_run(&self.state, &agent_in(agent), run)
            .await
            .is_err()
    }

    /// The person's schedule, or an agent's, continuing `session_id`.
    async fn schedule(&self, session: SessionPolicy, author: Option<Uuid>) -> Uuid {
        self.schedule_asked_for(session, author.map(AskedIn::session))
            .await
    }

    async fn schedule_asked_for(&self, session: SessionPolicy, author: Option<AskedIn>) -> Uuid {
        crate::schedule::create_schedule_change(
            &self.state,
            CreateScheduleRequest {
                message: "Build it".into(),
                spec: ScheduleSpec::Interval {
                    every: "every 1 hour".into(),
                    times: None,
                },
                session,
                routing: None,
                gate: None,
                script: None,
            },
            match author {
                Some(_) => ScheduleCreator::Agent {
                    agent_id: "gateway".into(),
                },
                None => ScheduleCreator::User,
            },
            "schedule",
            author,
            crate::turn::Limits::NONE,
        )
        .await
        .map_err(GatewayError::from)
        .expect("a schedule")
        .id
    }

    async fn delete_schedule(&self, id: Uuid) {
        assert!(
            crate::schedule::delete_schedule(&self.state, id)
                .await
                .expect("the schedule is deleted")
        );
    }

    async fn turns(&self, session_id: Uuid) -> Vec<Turn> {
        let mut turns = Vec::new();
        for thread in self
            .state
            .storage
            .list_by_session(session_id)
            .await
            .unwrap()
        {
            turns.extend(
                self.state
                    .storage
                    .list_turns_by_thread(thread.id)
                    .await
                    .unwrap(),
            );
        }
        turns
    }

    /// Whether `agent` is behind what the only turn of `session_id` did.
    async fn led_to_the_turn_of(&self, agent: Uuid, session_id: Uuid) -> bool {
        let turns = self.turns(session_id).await;
        let [turn] = turns.as_slice() else {
            panic!("one turn ran: {turns:?}");
        };
        of_running(&self.state, session_id, &[turn.created_at], None)
            .await
            .unwrap()
            .sessions
            .contains(&agent)
    }
}

fn agent_in(session_id: Uuid) -> RouteCaller {
    AgentCaller {
        tool: "workflow_question",
        session_id,
        agent_id: "reviewer".into(),
        turn_id: None,
        access: None,
        reply_control: None,
    }
    .into()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_run_made_in_a_turn_an_agents_message_started_is_that_agents() {
    let on = Installation::new().await;
    let agent = on.conversation().await;
    let other = on.conversation().await;
    let stranger = on.conversation().await;
    let child = |parent_session_id| on.open(SessionOrigin::Delegation { parent_session_id });

    let the_persons = on.turn_begins(other).await;
    let before = on.run_from(Some(other)).await;
    on.turn_ends(the_persons).await;
    let sent = on.message_begins_turn(agent, other).await;
    let during = on.run_from(Some(other)).await;
    let delegated = on.run_from(Some(child(other).await)).await;
    on.turn_ends(sent).await;
    let after = on.run_from(Some(other)).await;

    for run in [&during, &delegated] {
        assert!(on.refuses(agent, run).await);
        assert!(on.refuses(child(agent).await, run).await);
        assert!(!on.refuses(stranger, run).await);
    }
    for run in [&before, &after] {
        assert!(!on.refuses(agent, run).await);
    }
}

/// Neither the conversation a message was passed on through nor its turn is
/// needed to say whose the run is.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_stays_an_agents_once_the_conversation_that_passed_it_on_is_deleted() {
    let on = Installation::new().await;
    let agent = on.conversation().await;
    let relay = on.conversation().await;
    let other = on.conversation().await;
    let stranger = on.conversation().await;
    on.message_begins_turn(agent, relay).await;
    on.message_begins_turn(relay, other).await;
    let before = on.run_from(Some(other)).await;
    assert!(on.refuses(relay, &before).await);
    on.delete(relay).await;
    let after = on.run_from(Some(other)).await;

    for run in [&before, &after] {
        assert!(on.refuses(agent, run).await);
        assert!(!on.refuses(stranger, run).await);
    }
}

/// An agent cannot have its own run answered by sending the request to
/// another conversation.
#[tokio::test(flavor = "multi_thread")]
async fn an_agent_acting_on_anothers_message_is_refused_the_senders_run() {
    let on = Installation::new().await;
    let agent = on.conversation().await;
    let other = on.conversation().await;
    let run = on.run_from(Some(agent)).await;
    assert!(!on.refuses(other, &run).await);

    let sent = on.message_begins_turn(agent, other).await;
    assert!(on.refuses(other, &run).await);
    on.turn_ends(sent).await;
    assert!(!on.refuses(other, &run).await);
}

/// Each way an agent sets a schedule firing in another conversation, with
/// the schedule deleted once it has.
#[tokio::test(flavor = "multi_thread")]
async fn what_a_schedule_fired_stays_the_work_of_each_agent_that_set_it_going() {
    let on = Installation::new().await;
    let agent = on.conversation().await;
    let stranger = on.conversation().await;
    let state = &on.state;
    let continuing = |session_id| SessionPolicy::Continuation { session_id };

    let made = on.conversation().await;
    let schedule = on.schedule(continuing(made), Some(agent)).await;
    crate::schedule::trigger_schedule(state, schedule)
        .await
        .expect("fired");
    on.delete_schedule(schedule).await;

    let changed = on.conversation().await;
    let schedule = on.schedule(continuing(changed), None).await;
    crate::schedule::update_schedule_change(
        state,
        schedule,
        UpdateScheduleRequest {
            message: Some("Build something else".into()),
            ..Default::default()
        },
        "schedule",
        Some(AskedIn::session(agent)),
        crate::turn::Limits::NONE,
    )
    .await
    .map_err(GatewayError::from)
    .expect("changed");
    crate::schedule::trigger_schedule(state, schedule)
        .await
        .expect("fired");
    on.delete_schedule(schedule).await;

    let resumed = on.conversation().await;
    let schedule = on.schedule(continuing(resumed), None).await;
    crate::schedule::pause_schedule(state, schedule)
        .await
        .expect("paused");
    crate::schedule::resume_schedule_change(
        state,
        schedule,
        "schedule",
        Some(AskedIn::session(agent)),
        crate::turn::Limits::NONE,
    )
    .await
    .map_err(GatewayError::from)
    .expect("resumed");
    crate::schedule::trigger_schedule(state, schedule)
        .await
        .expect("fired");
    on.delete_schedule(schedule).await;

    let fired = on.conversation().await;
    let schedule = on.schedule(continuing(fired), None).await;
    crate::schedule::fire_now(state, schedule, agent_in(agent))
        .await
        .expect("fired")
        .begun(state)
        .await
        .expect("begun");
    on.delete_schedule(schedule).await;

    for session in [made, changed, resumed, fired] {
        assert!(on.led_to_the_turn_of(agent, session).await);
        assert!(!on.led_to_the_turn_of(stranger, session).await);
    }

    let the_persons = on.conversation().await;
    let schedule = on.schedule(continuing(the_persons), None).await;
    crate::schedule::trigger_schedule(state, schedule)
        .await
        .expect("fired");
    assert!(!on.led_to_the_turn_of(agent, the_persons).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn model_calls_follow_immediate_and_queued_continuations_without_sharing_the_host() {
    use swage_protocol::hosting::ModelCallQuery;

    let on = Installation::new().await;
    let creator = on.conversation().await;
    let runner = on.conversation().await;
    for queued in [false, true] {
        let host = on.conversation().await;
        let schedule = on
            .schedule(
                SessionPolicy::Continuation { session_id: host },
                Some(creator),
            )
            .await;
        if queued {
            on.state
                .occupy_session(host, tokio_util::sync::CancellationToken::new())
                .await;
        }
        crate::schedule::fire_now(&on.state, schedule, agent_in(runner))
            .await
            .unwrap()
            .begun(&on.state)
            .await
            .unwrap();
        if queued {
            on.state.vacate_session(host).await;
            crate::turn_queue::drain_queue(&on.state, host)
                .await
                .unwrap()
                .expect("queued brief ran");
        }
        let turn = on.turns(host).await[0].id;
        // The stand-in provider has no recorder. File two calls as the
        // recorder would, only one for the actual scheduled turn.
        for id in [turn, Uuid::new_v4()] {
            on.state
                .storage
                .record_model_call(
                    NewAuditEvent {
                        id: id.to_string(),
                        session_id: Some(host),
                        entity_kind: "completion".into(),
                        entity_id: id.to_string(),
                        event_kind: "completion".into(),
                        summary: "Reply".into(),
                        metadata: serde_json::json!({}),
                    },
                    swage_storage::NewModelCall {
                        turn_id: Some(id),
                        ..swage_storage::fixtures::new_model_call("test", "finished")
                    },
                    None,
                    vec![],
                )
                .await
                .unwrap();
        }
        for parent in [creator, runner] {
            let page = crate::model_calls::list(
                &on.state,
                ModelCallQuery {
                    session_id: Some(parent),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            let calls: Vec<_> = page
                .calls
                .iter()
                .filter(|call| call.session_id == Some(host))
                .map(|call| call.turn_id)
                .collect();
            assert_eq!(calls, [Some(turn)], "queued={queued}, parent={parent}");
            // The host is named as where the call is recorded.
            assert_eq!(page.sessions[0].id, parent);
            assert!(page.sessions[1..].iter().any(|session| session.id == host));
        }
    }
}

/// A firing that waits behind a running turn, and one that opens a session
/// of its own.
#[tokio::test(flavor = "multi_thread")]
async fn a_queued_firing_and_a_fresh_session_keep_whose_work_they_are() {
    let on = Installation::new().await;
    let agent = on.conversation().await;
    let stranger = on.conversation().await;
    let state = &on.state;

    let busy = on.conversation().await;
    state
        .occupy_session(busy, tokio_util::sync::CancellationToken::new())
        .await;
    let schedule = on
        .schedule(
            SessionPolicy::Continuation { session_id: busy },
            Some(agent),
        )
        .await;
    crate::schedule::trigger_schedule(state, schedule)
        .await
        .expect("queued");
    assert!(on.turns(busy).await.is_empty(), "the firing waits");
    state.vacate_session(busy).await;
    crate::turn_queue::drain_queue(state, busy)
        .await
        .expect("drained")
        .expect("the brief runs");
    on.delete_schedule(schedule).await;
    assert!(on.led_to_the_turn_of(agent, busy).await);

    let schedule = on
        .schedule(
            SessionPolicy::Fresh {
                topic_id: Some(on.topic),
                agent_id: "gateway".into(),
            },
            None,
        )
        .await;
    crate::schedule::update_schedule_change(
        state,
        schedule,
        UpdateScheduleRequest {
            message: Some("Build something else".into()),
            ..Default::default()
        },
        "schedule",
        Some(AskedIn::session(agent)),
        crate::turn::Limits::NONE,
    )
    .await
    .map_err(GatewayError::from)
    .expect("changed");
    let opened = crate::schedule::trigger_schedule(state, schedule)
        .await
        .expect("fired")
        .run
        .session_id
        .expect("a session of its own");
    on.delete_schedule(schedule).await;
    let run = on.run_from(Some(opened)).await;
    assert!(on.refuses(agent, &run).await);
    assert!(!on.refuses(stranger, &run).await);
    assert!(
        refuse_sending_to_own_work(state, &agent_in(agent), opened)
            .await
            .is_err()
    );
    assert!(
        refuse_sending_to_own_work(state, &agent_in(stranger), opened)
            .await
            .is_ok()
    );
}

/// A schedule carried from 0.0.8 has only the record of its changes, which
/// goes with the session that made them.
#[tokio::test(flavor = "multi_thread")]
async fn a_schedule_with_only_its_changes_recorded_is_read_from_them() {
    let on = Installation::new().await;
    let agent = on.conversation().await;
    let other = on.conversation().await;
    let made = on
        .state
        .storage
        .create_schedule(swage_storage::NewSchedule {
            id: Uuid::new_v4(),
            message: "Build it".into(),
            status: swage_storage::ScheduleStatus::Active,
            kind: swage_storage::ScheduleKind::Cron,
            expression: "0 9 * * *".into(),
            terms: Default::default(),
            session_policy: SessionPolicy::Continuation { session_id: other },
            creator: ScheduleCreator::Agent {
                agent_id: "gateway".into(),
            },
            delivery_routing: serde_json::json!({}),
            gate: None,
            script: None,
            next_run_at: None,
            last_run_at: None,
            limits_handed_on: None,
        })
        .await
        .expect("a schedule");
    crate::config_change::record_config_change(
        &on.state,
        crate::config_change::ConfigChange {
            entity_kind: "schedule",
            entity_id: &made.id.to_string(),
            action: "create_schedule",
            source: "schedule",
            session_id: Some(agent),
            summary: "an agent made a schedule",
            prior_state: None,
            new_state: None,
        },
    )
    .await
    .expect("recorded");

    let read = of_schedule(&on.state, &made).await.unwrap();
    assert_eq!((read.sessions, read.whole), (vec![agent], true));
    on.delete(agent).await;
    assert!(!of_schedule(&on.state, &made).await.unwrap().whole);
}

/// A worker of a run the person started opens a conversation and is
/// deleted: the run is still what the conversation came from.
#[tokio::test(flavor = "multi_thread")]
async fn a_conversation_a_deleted_worker_opened_is_refused_the_workers_run() {
    let on = Installation::new().await;
    let run = on.run_from(None).await;
    let worker = on
        .open(SessionOrigin::WorkflowWorker { run_id: run.id })
        .await;
    let work = of_session(&on.state, worker).await.unwrap();
    let opened = crate::service::ConversationService::new(
        on.state.storage.clone(),
        on.state.topic_store.clone(),
    )
    .opened_in(work)
    .create_conversation()
    .await
    .expect("opened")
    .id;
    on.delete(worker).await;

    assert!(on.refuses(opened, &run).await);
    assert!(!on.refuses(on.conversation().await, &run).await);
}

/// Work that cannot be followed to its start is refused to every agent and
/// to no person.
#[tokio::test(flavor = "multi_thread")]
async fn work_whose_beginning_is_gone_is_nobodys_to_answer_but_the_persons() {
    let on = Installation::new().await;
    let parent = on.conversation().await;
    let orphan = on
        .open(SessionOrigin::Delegation {
            parent_session_id: parent,
        })
        .await;
    on.delete(parent).await;
    let run = on.run_from(Some(orphan)).await;
    let stranger = on.conversation().await;
    let unrecorded = on
        .state
        .storage
        .create_workflow_run(NewWorkflowRun {
            dispatching_session_id: Some(on.conversation().await),
            ..swage_storage::fixtures::new_workflow_run(on.topic)
        })
        .await
        .expect("a run");

    for run in [&run, &unrecorded] {
        assert!(on.refuses(stranger, run).await);
        assert!(
            refuse_own_run(&on.state, &RouteCaller::default(), run)
                .await
                .is_ok()
        );
    }
    assert!(
        refuse_sending_to_own_work(&on.state, &agent_in(stranger), orphan)
            .await
            .is_err()
    );
}

/// A turn waiting on a delegated agent when the gateway stops goes on as a
/// new turn once it starts again, and is the same work.
#[tokio::test(flavor = "multi_thread")]
async fn a_turn_a_restart_continues_stays_the_work_of_the_agent_that_started_it() {
    let on = Installation::new().await;
    let state = &on.state;
    let agent = on.conversation().await;
    for (agents, session_id) in [
        (true, on.conversation().await),
        (false, on.conversation().await),
    ] {
        let parent = if agents {
            on.message_begins_turn(agent, session_id).await
        } else {
            on.turn_begins(session_id).await
        };
        state
            .storage
            .update_turn_state(parent, TurnState::Delegating)
            .await
            .expect("the turn waits");
        crate::shutdown::recover_orphaned_turns_at_startup(state)
            .await
            .expect("recovered");
        let continued = crate::turn_queue::drain_queue(state, session_id)
            .await
            .expect("drained")
            .expect("the turn goes on");
        assert_ne!(continued, parent);
        let behind = kept(state, TURN, continued).await.expect("read");
        assert_eq!(
            behind.is_some_and(|behind| behind.sessions.contains(&agent)),
            agents
        );
    }
}

/// A turn's last steps run after its reply is complete and before it hands
/// its session on: what they start is still its work, and what comes after
/// is not.
#[tokio::test(flavor = "multi_thread")]
async fn a_turn_that_has_replied_is_behind_what_it_does_until_it_hands_on() {
    let on = Installation::new().await;
    let agent = on.conversation().await;
    let other = on.conversation().await;
    let turn = on.message_begins_turn(agent, other).await;
    on.turn_ends(turn).await;
    let now = [Utc::now() + chrono::Duration::seconds(1)];
    let is_agents = async |held_by| {
        of_running(&on.state, other, &now, held_by)
            .await
            .expect("read")
            .sessions
            .contains(&agent)
    };
    assert!(is_agents(Some(turn)).await);
    assert!(!is_agents(None).await);
}

/// A run is weighed by what was kept with it, so once its conversation is
/// deleted it is still refused to the work it came from, and to nobody else.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_whose_conversation_is_deleted_is_a_strangers_to_answer() {
    let on = Installation::new().await;
    let agent = on.conversation().await;
    let passed_on = on.conversation().await;
    let stranger = on.conversation().await;
    on.message_begins_turn(agent, passed_on).await;
    let run = on.run_from(Some(passed_on)).await;
    on.delete(passed_on).await;

    assert!(on.refuses(agent, &run).await);
    assert!(!on.refuses(stranger, &run).await);
}

/// A reply control the gateway stopped under never recorded its ending. Once
/// it starts again the control is over: it is behind what the conversation
/// did while it ran, and nothing it does afterwards.
#[tokio::test(flavor = "multi_thread")]
async fn a_control_left_without_an_ending_ends_when_the_gateway_starts() {
    let on = Installation::new().await;
    let state = &on.state;
    let agent = on.conversation().await;
    let conversation = on.conversation().await;
    let invocation = Uuid::new_v4();
    let work = of_session(state, agent).await.unwrap();
    state
        .storage
        .create_audit_event(NewAuditEvent {
            id: Uuid::new_v4().to_string(),
            session_id: Some(conversation),
            entity_kind: "plugin".into(),
            entity_id: "notes".into(),
            event_kind: "plugin_reply_control_started".into(),
            summary: String::new(),
            metadata: serde_json::json!({"invocation_id": invocation, "control": "tidy"}),
        })
        .await
        .unwrap();
    keep(state, Some(conversation), REPLY_CONTROL, invocation, &work)
        .await
        .unwrap();
    let during = on.run_from(Some(conversation)).await;
    assert!(on.refuses(agent, &during).await);

    let ended = crate::plugin::reply_control::end_unfinished(state)
        .await
        .unwrap();
    assert_eq!(ended, 1);

    let after = on.run_from(Some(conversation)).await;
    assert!(!on.refuses(agent, &after).await);
    assert!(on.refuses(agent, &during).await);
    let account = state
        .storage
        .list_audit_events_by_session(conversation)
        .await
        .unwrap()
        .into_iter()
        .find(|event| event.id == invocation.to_string())
        .expect("the control's account");
    assert_eq!(account.metadata["outcome"], "interrupted");
    assert_eq!(
        crate::plugin::reply_control::end_unfinished(state)
            .await
            .unwrap(),
        0,
        "a control is ended once"
    );
}

/// Of several controls in several conversations, only those without an
/// ending are given one.
#[tokio::test(flavor = "multi_thread")]
async fn only_the_controls_without_an_ending_are_ended_when_the_gateway_starts() {
    let on = Installation::new().await;
    let state = &on.state;
    let agent = on.conversation().await;
    let work = of_session(state, agent).await.unwrap();
    let mut expected = Vec::new();
    for conversation in [on.conversation().await, on.conversation().await] {
        for finished in [true, false, true, false] {
            let invocation = Uuid::new_v4();
            let event = |id: Uuid, event_kind: &str, outcome: &str| NewAuditEvent {
                id: id.to_string(),
                session_id: Some(conversation),
                entity_kind: "plugin".into(),
                entity_id: "notes".into(),
                event_kind: event_kind.into(),
                summary: String::new(),
                metadata: serde_json::json!({
                    "invocation_id": invocation, "control": "tidy", "outcome": outcome,
                }),
            };
            let started = event(Uuid::new_v4(), "plugin_reply_control_started", "");
            state.storage.create_audit_event(started).await.unwrap();
            keep(state, Some(conversation), REPLY_CONTROL, invocation, &work)
                .await
                .unwrap();
            if finished {
                let ending = event(invocation, "plugin_reply_control_invoked", "completed");
                state.storage.create_audit_event(ending).await.unwrap();
            }
            let outcome = if finished { "completed" } else { "interrupted" };
            expected.push((conversation, invocation, outcome));
        }
    }

    let ended = crate::plugin::reply_control::end_unfinished(state)
        .await
        .unwrap();
    assert_eq!(ended, 4);
    for (conversation, invocation, outcome) in expected {
        let endings: Vec<_> = state
            .storage
            .list_audit_events_by_session(conversation)
            .await
            .unwrap()
            .into_iter()
            .filter(|event| event.id == invocation.to_string())
            .collect();
        assert_eq!(endings.len(), 1);
        assert_eq!(endings[0].metadata["outcome"], outcome);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wake_check_keeps_the_conversation_after_its_dispatcher_is_deleted() {
    use swage_provider::attribution::{MadeFor, ModelCallPurpose};
    let on = Installation::new().await;
    let parent = on.conversation().await;
    let child = on
        .open(SessionOrigin::Delegation {
            parent_session_id: parent,
        })
        .await;
    let run = on.run_from(Some(child)).await;
    on.delete(child).await;
    let purpose = ModelCallPurpose::WorkflowWakeCheck;
    let behind = of_workers_run(&on.state, run.id)
        .await
        .expect("retained ancestry");
    assert_eq!(
        crate::model_calls::outside_a_session_for_any(&on.state, purpose, &behind.sessions).await,
        MadeFor::outside_a_session(purpose, Some(parent))
    );
}

fn asking(session_id: Uuid, asker: Asker) -> AskedIn {
    AskedIn {
        session_id,
        asker: Some(asker),
    }
}

/// A conversation another's work opened, in which the person asks for
/// something of their own while a reply control a third's agent ran is
/// still going: the work of all three decides what may be done there, and
/// what the person asked for is charged to that conversation alone.
#[tokio::test(flavor = "multi_thread")]
async fn a_charge_follows_the_request_and_permission_the_whole_of_the_work() {
    let on = Installation::new().await;
    let state = &on.state;
    let [opener, presser, sender] = [
        on.conversation().await,
        on.conversation().await,
        on.conversation().await,
    ];
    let host = {
        let work = of_session(state, opener).await.unwrap();
        let session = state
            .storage
            .create_session(NewSession {
                metadata: Some(serde_json::json!({ METADATA_KEY: work })),
                ..swage_storage::fixtures::new_session(on.topic)
            })
            .await
            .unwrap();
        session.id
    };
    let control = Uuid::new_v4();
    let pressing = of_session(state, presser).await.unwrap();
    keep(state, Some(host), REPLY_CONTROL, control, &pressing)
        .await
        .unwrap();
    let the_persons = on.turn_begins(host).await;
    let whole = of_session(state, host).await.unwrap();
    for session in [host, opener, presser] {
        assert!(whole.sessions.contains(&session));
    }

    let requested = async |asker| {
        let asked = of_request(state, host, Some(asker)).await.unwrap();
        assert_eq!(
            Behind {
                requested_by: None,
                ..asked.clone()
            },
            whole,
            "what decides permissions is the same whoever asks"
        );
        asked.requested().to_vec()
    };
    assert_eq!(requested(Asker::Turn(the_persons)).await, [host]);
    assert_eq!(
        requested(Asker::ReplyControl(control)).await,
        [host, presser]
    );
    on.turn_ends(the_persons).await;

    let sent = on.message_begins_turn(sender, host).await;
    let asked = of_request(state, host, Some(Asker::Turn(sent)))
        .await
        .unwrap();
    assert_eq!(asked.requested(), [host, sender]);
    for session in [host, opener, presser, sender] {
        assert!(asked.sessions.contains(&session));
    }

    // Nothing says which of them an unnamed asker was, so it is all of them.
    let unnamed = of_request(state, host, None).await.unwrap();
    assert_eq!(unnamed.requested(), unnamed.sessions);

    // What was asked for is read back with the record of it.
    let turn = on.turn_begins(sender).await;
    keep(state, Some(sender), TURN, turn, &asked).await.unwrap();
    assert_eq!(kept(state, TURN, turn).await.unwrap().unwrap(), asked);
}

/// The calls a schedule makes in another conversation are listed with those
/// of the conversation whose request made it, and not with those of one that
/// only opened that conversation.
#[tokio::test(flavor = "multi_thread")]
async fn a_schedules_calls_elsewhere_are_listed_with_the_work_that_asked_for_them() {
    let on = Installation::new().await;
    let state = &on.state;
    let opener = on.conversation().await;
    let work = of_session(state, opener).await.unwrap();
    let opened = state
        .storage
        .create_session(NewSession {
            metadata: Some(serde_json::json!({ METADATA_KEY: work })),
            ..swage_storage::fixtures::new_session(on.topic)
        })
        .await
        .unwrap()
        .id;
    let host = on.conversation().await;
    let asking_turn = on.turn_begins(opened).await;
    let schedule = on
        .schedule_asked_for(
            SessionPolicy::Continuation { session_id: host },
            Some(asking(opened, Asker::Turn(asking_turn))),
        )
        .await;
    on.turn_ends(asking_turn).await;
    crate::schedule::trigger_schedule(state, schedule)
        .await
        .unwrap();
    let turn = on.turns(host).await[0].id;
    assert!(
        on.led_to_the_turn_of(opener, host).await,
        "the opener still restricts what the firing may do"
    );
    state
        .storage
        .record_model_call(
            NewAuditEvent {
                id: turn.to_string(),
                session_id: Some(host),
                entity_kind: "completion".into(),
                entity_id: turn.to_string(),
                event_kind: "completion".into(),
                summary: "Reply".into(),
                metadata: serde_json::json!({}),
            },
            swage_storage::NewModelCall {
                turn_id: Some(turn),
                ..swage_storage::fixtures::new_model_call("test", "finished")
            },
            None,
            vec![],
        )
        .await
        .unwrap();
    let listed = async |session_id| {
        crate::model_calls::list(
            state,
            swage_protocol::hosting::ModelCallQuery {
                session_id: Some(session_id),
                ..Default::default()
            },
        )
        .await
        .unwrap()
    };

    let page = listed(opened).await;
    assert_eq!(page.calls.len(), 1);
    assert_eq!(page.calls[0].session_id, Some(host));
    let owner = page
        .sessions
        .iter()
        .find(|session| session.id == host)
        .expect("the session the call is recorded under is named");
    assert_eq!(
        owner.origin,
        swage_protocol::client::conversation::SessionOrigin::Direct
    );
    assert!(listed(opener).await.calls.is_empty());
}

/// Poll `work` until it has waited `waits` times, then drop it: a caller
/// that goes away part way through. `None` where it had not finished.
async fn dropped_after<T>(waits: usize, work: impl Future<Output = T>) -> Option<T> {
    let mut work = Box::pin(work);
    let mut waited = 0;
    std::future::poll_fn(move |cx| match work.as_mut().poll(cx) {
        std::task::Poll::Ready(done) => std::task::Poll::Ready(Some(done)),
        std::task::Poll::Pending if waited == waits => std::task::Poll::Ready(None),
        std::task::Poll::Pending => {
            waited += 1;
            std::task::Poll::Pending
        }
    })
    .await
}

/// An agent whose change to a schedule is cut short is behind what the
/// schedule fires exactly where the change was made.
#[tokio::test(flavor = "multi_thread")]
async fn a_schedule_change_cut_short_leaves_its_agents_work_only_with_a_change_made() {
    let on = Installation::new().await;
    let state = &on.state;
    let mut finished = false;
    let mut both = [false; 2];
    for waits in 0..200 {
        let agent = on.conversation().await;
        let target = on.conversation().await;
        let schedule = on
            .schedule(SessionPolicy::Continuation { session_id: target }, None)
            .await;
        let change = crate::schedule::update_schedule_change(
            state,
            schedule,
            UpdateScheduleRequest {
                message: Some("Changed.".into()),
                ..Default::default()
            },
            "schedule",
            Some(AskedIn::session(agent)),
            crate::turn::Limits::NONE,
        );
        // Something else is always using the store, so that the change waits
        // its turn at each read and write of it.
        let busy = tokio::spawn({
            let state = on.state.clone();
            async move {
                loop {
                    let _ = state.storage.get_schedule(schedule).await;
                }
            }
        });
        finished = dropped_after(waits, change).await.is_some();
        busy.abort();
        let _ = busy.await;
        let stored = state.storage.get_schedule(schedule).await.unwrap().unwrap();
        let changed = stored.message == "Changed.";
        let kept = kept(state, "schedule", schedule).await.unwrap();
        assert_eq!(
            kept.is_some_and(|kept| kept.sessions.contains(&agent)),
            changed,
            "after {waits} waits"
        );
        both[usize::from(changed)] = true;
        if finished {
            break;
        }
    }
    assert!(finished && both == [true, true], "every wait is tried");
}
