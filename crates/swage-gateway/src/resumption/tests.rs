//! Where work taken up again goes on, and where its reply is sent.

use std::sync::Arc;

use serde_json::json;
use swage_core::{FinishReason, StreamChunk};
use swage_storage::fixtures::{FIXTURE_AGENT_ID, new_session};
use swage_storage::model::{
    NewChannelInboundMessage, NewSchedule, NewScheduleRun, NewTurn, ScheduleRunUpdate,
};
use swage_storage::turn_input_account::QueuedInputSource;
use swage_storage::{
    NewSession, ScheduleCreator, ScheduleKind, ScheduleRunTrigger, ScheduleStatus, SessionPolicy,
    SqliteStorage, TurnState,
};
use tokio_util::sync::CancellationToken;

use super::*;
use crate::test_support::{MockProvider, make_state_with_session, observe_until};

/// The word that the login the turn `asked_in` asked for is there.
fn login_there(id: Uuid, asked_in: Uuid) -> Answered<'static> {
    Answered {
        kind: "login_request",
        id,
        asked_in: Some(asked_in),
        schedules: &[],
        asked_at: Vec::new(),
        word: "The login is there.",
    }
}

/// The word that a login is there, sent to `delivery_targets`.
fn answer_to(attended: bool, delivery_targets: Vec<serde_json::Value>) -> QueuedInputSource {
    QueuedInputSource {
        queued_id: Uuid::new_v4(),
        client_id: None,
        origin: MessageOrigin::Platform,
        attended,
        delivery_targets,
        channel_message_ids: Vec::new(),
        schedule_run_id: None,
        queue: None,
        skill_names: Vec::new(),
    }
}

/// The conversations the reply to `queued` goes to now.
async fn sent_to(
    state: &AppState,
    conversation: Uuid,
    queued: impl Into<QueuedInputSource>,
) -> Vec<String> {
    crate::channel_gateway::reply_targets(state, conversation, Uuid::new_v4(), queued.into())
        .await
        .unwrap()
        .into_iter()
        .map(|target| match target {
            swage_protocol::client::delivery::DeliveryTarget::Channel { conversation, .. } => {
                conversation
            }
            other => format!("{other:?}"),
        })
        .collect()
}

/// Where the reply goes once work that `turn` asked for something is taken up
/// again.
async fn goes_to(state: &AppState, conversation: Uuid, turn: &Turn) -> Vec<String> {
    let (attended, delivery_targets) = asked_from(state, turn).await.unwrap();
    sent_to(state, conversation, answer_to(attended, delivery_targets)).await
}

/// The turns whose replies the chat was sent, in order.
async fn replied(state: &AppState, session_id: Uuid) -> Vec<Uuid> {
    state
        .storage
        .list_delivery_records_by_session(session_id)
        .await
        .unwrap()
        .into_iter()
        .filter(|record| record.target["conversation"] == "chat")
        .filter_map(|record| record.turn_id)
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn the_next_reply_goes_to_the_chat_the_asking_turn_answered() {
    for immediate in [false, true] {
        check_chat_resumption(immediate).await;
    }
}

async fn check_chat_resumption(immediate: bool) {
    let storage = Arc::new(SqliteStorage::in_memory().unwrap());
    let state = AppState::for_test(
        storage.clone(),
        storage,
        Arc::new(MockProvider::new(vec![
            StreamChunk::Delta {
                content: "Done.".into(),
            },
            StreamChunk::Done {
                finish_reason: Some(FinishReason::Stop),
            },
        ])),
        Default::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let session_id = crate::onboarding::create_channel_link(
        &state,
        crate::onboarding::CreateChannelLinkRequest {
            integration: "dev_dm".into(),
            account: "bot".into(),
            conversation: "chat".into(),
            topic_id: None,
            agent_id: None,
            home_target: None,
        },
    )
    .await
    .unwrap()
    .session_id
    .unwrap();
    if immediate {
        crate::channel_gateway::handle_dev_dm_inbound(
            &state,
            crate::channel_gateway::DevDmInboundRequest {
                account: "bot".into(),
                user_id: "chat".into(),
                text: "check my mail".into(),
                routing: Default::default(),
            },
        )
        .await
        .unwrap();
    } else {
        state
            .storage
            .ingest_channel_inbound(
                vec![NewChannelInboundMessage {
                    integration: "dev_dm".into(),
                    account: "bot".into(),
                    conversation: "chat".into(),
                    external_id: "one".into(),
                    sender: "person".into(),
                    content: "check my mail".into(),
                }],
                "dev_dm",
                "bot",
                "cursor",
            )
            .await
            .unwrap();
        crate::channel_gateway::drain_channel_queue_checked(&state)
            .await
            .unwrap();
    }
    let asked_in = observe_until(async || replied(&state, session_id).await.pop())
        .await
        .expect("the chat has its reply");

    take_up(&state, session_id, login_there(Uuid::new_v4(), asked_in))
        .await
        .unwrap();
    let replies = observe_until(async || {
        let replies = replied(&state, session_id).await;
        (replies.len() == 2).then_some(replies)
    })
    .await
    .expect("the chat has the reply that follows");
    // That turn's reply went to the chat too, so what it asks for does the
    // same.
    let next = state.storage.get_turn(replies[1]).await.unwrap().unwrap();
    assert_eq!(next.user_input.as_deref(), Some("The login is there."));
    let targets = goes_to(&state, session_id, &next).await;
    assert_eq!(targets.len(), 1, "{targets:?}");

    // A chat the person has unlinked since hears no more.
    state
        .storage
        .delete_channel_link("dev_dm", "bot", "chat")
        .await
        .unwrap();
    let first = state.storage.get_turn(asked_in).await.unwrap().unwrap();
    let targets = goes_to(&state, session_id, &first).await;
    assert!(targets.is_empty(), "{targets:?}");
    assert!(goes_to(&state, session_id, &next).await.is_empty());
}

async fn turn_in(state: &AppState, session_id: Uuid, parent_turn_id: Option<Uuid>) -> Turn {
    let thread =
        crate::thread_selection::resolve_thread_for_session(&*state.storage, session_id, None)
            .await
            .unwrap();
    state
        .storage
        .create_turn(NewTurn {
            thread_id: thread.id,
            agent_id: FIXTURE_AGENT_ID.into(),
            state: TurnState::Completed,
            user_input: Some("work".into()),
            parent_turn_id,
        })
        .await
        .unwrap()
}

async fn opened_as(state: &AppState, beside: Uuid, origin: SessionOrigin) -> Uuid {
    let topic_id = state
        .storage
        .get_session(beside)
        .await
        .unwrap()
        .unwrap()
        .topic_id;
    let session = state
        .storage
        .create_session(NewSession {
            origin,
            ..new_session(topic_id)
        })
        .await
        .unwrap();
    state
        .storage
        .create(swage_storage::model::NewThread {
            session_id: session.id,
            agent_id: FIXTURE_AGENT_ID.into(),
        })
        .await
        .unwrap();
    session.id
}

async fn reporting_schedule(state: &AppState) -> swage_storage::Schedule {
    let topic = state.topic_store.general_scope().await.unwrap();
    state
        .storage
        .create_schedule(NewSchedule {
            id: Uuid::new_v4(),
            message: "check the mail".into(),
            status: ScheduleStatus::Active,
            kind: ScheduleKind::Interval,
            expression: "3600".into(),
            session_policy: SessionPolicy::Fresh {
                topic_id: Some(topic.id),
                agent_id: FIXTURE_AGENT_ID.into(),
            },
            creator: ScheduleCreator::User,
            delivery_routing: json!({
                "deliver_to_origin": false,
                "explicit_targets": [{
                    "kind": "channel", "integration": "dev_dm", "account": "bot",
                    "conversation": "reports",
                }],
            }),
            gate: None,
            script: None,
            next_run_at: None,
            last_run_at: None,
            limits_handed_on: None,
        })
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_schedules_work_goes_on_unattended_and_replies_where_the_schedule_sends() {
    let (state, beside) = make_state_with_session(Vec::new()).await;
    let schedule = reporting_schedule(&state).await;
    let session_id = opened_as(
        &state,
        beside,
        SessionOrigin::ScheduleRun {
            schedule_id: schedule.id,
        },
    )
    .await;
    let turn = turn_in(&state, session_id, None).await;
    let run = state
        .storage
        .create_schedule_run(NewScheduleRun::pending(
            schedule.id,
            ScheduleRunTrigger::Manual,
            None,
        ))
        .await
        .unwrap();
    state
        .storage
        .update_schedule_run(
            run.id,
            ScheduleRunUpdate {
                turn_id: Some(turn.id),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    state
        .occupy_session(session_id, CancellationToken::new())
        .await;
    take_up(&state, session_id, login_there(Uuid::new_v4(), turn.id))
        .await
        .unwrap();
    let queued = state
        .storage
        .list_queued_turn_inputs(session_id)
        .await
        .unwrap();
    assert!(!queued[0].attended);
    assert_eq!(
        sent_to(&state, queued[0].session_id, &queued[0]).await,
        ["reports"]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_helpers_work_is_taken_up_by_the_conversation_that_handed_it_on() {
    let (state, conversation) = make_state_with_session(Vec::new()).await;
    let helper = opened_as(
        &state,
        conversation,
        SessionOrigin::Delegation {
            parent_session_id: conversation,
        },
    )
    .await;
    assert_eq!(conversation_of(&state, helper).await.unwrap(), conversation);
    let handed_on_in = turn_in(&state, conversation, None).await;
    let asked_in = turn_in(&state, helper, Some(handed_on_in.id)).await;
    let AskingPlace { thread, turn, .. } = asking_place(&state, conversation, Some(asked_in.id))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(thread.id, handed_on_in.thread_id);
    assert_eq!(turn.map(|turn| turn.id), Some(handed_on_in.id));
}

async fn hold(state: &AppState, conversation: Uuid) {
    state
        .occupy_session(conversation, CancellationToken::new())
        .await;
}

async fn waiting(state: &AppState, conversation: Uuid) -> Vec<swage_storage::QueuedTurnInput> {
    state
        .storage
        .list_queued_turn_inputs(conversation)
        .await
        .unwrap()
}

async fn ask_in(state: &AppState, session_id: Uuid, turn_id: Uuid) -> Uuid {
    crate::login::request::ask(
        state,
        swage_storage::NewLoginRequest {
            session_id,
            turn_id: Some(turn_id),
            agent_id: FIXTURE_AGENT_ID.into(),
            name: "mail".into(),
            purpose: "checking the inbox".into(),
            material_kind: "password".into(),
            username: None,
            site: None,
            schedule_ids: Vec::new(),
        },
    )
    .await
    .unwrap()
    .id
}

/// Work another agent sent to the conversation goes on, once a login is there,
/// as held as it was.
#[tokio::test(flavor = "multi_thread")]
async fn an_answer_goes_on_within_the_limits_the_asking_work_came_with() {
    let (state, beside) = crate::test_support::sqlite_state_with_session().await;
    let limits = Limits::of(swage_tool::run_access::RunAccess::default()).stored();
    for limits in [limits, None] {
        let conversation = opened_as(&state, beside, SessionOrigin::Direct).await;
        let thread = crate::thread_selection::resolve_thread_for_session(
            &*state.storage,
            conversation,
            None,
        )
        .await
        .unwrap();
        let asking = state
            .storage
            .create_attributed_turn(
                NewTurn {
                    thread_id: thread.id,
                    agent_id: FIXTURE_AGENT_ID.into(),
                    state: TurnState::Completed,
                    user_input: Some("work".into()),
                    parent_turn_id: None,
                },
                swage_storage::model::TurnAttribution {
                    limits_handed_on: limits.clone(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let id = ask_in(&state, conversation, asking.id).await;
        hold(&state, conversation).await;
        crate::login::request::decline(&state, id).await.unwrap();
        assert_eq!(
            waiting(&state, conversation).await[0].limits_handed_on,
            limits
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn declining_after_a_helpers_deletion_starts_nothing() {
    let (state, beside) = crate::test_support::sqlite_state_with_session().await;
    let conversation = opened_as(&state, beside, SessionOrigin::Direct).await;
    let parent = turn_in(&state, conversation, None).await;
    let helper = opened_as(
        &state,
        conversation,
        SessionOrigin::Delegation {
            parent_session_id: conversation,
        },
    )
    .await;
    let asked = turn_in(&state, helper, Some(parent.id)).await;
    let id = ask_in(&state, helper, asked.id).await;
    hold(&state, conversation).await;
    state.storage.delete_session(helper).await.unwrap();
    crate::login::request::decline(&state, id).await.unwrap();
    assert!(waiting(&state, conversation).await.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_workflow_stop_counts_before_the_answer_while_it_waits_and_at_admission() {
    for stop_at in ["before", "queued", "admission"] {
        let (state, beside) = crate::test_support::sqlite_state_with_session().await;
        let conversation = opened_as(&state, beside, SessionOrigin::Direct).await;
        turn_in(&state, conversation, None).await;
        let topic = state
            .storage
            .get_session(conversation)
            .await
            .unwrap()
            .unwrap()
            .topic_id;
        let run = state
            .storage
            .create_workflow_run(swage_storage::NewWorkflowRun {
                dispatching_session_id: Some(conversation),
                ..swage_storage::fixtures::new_workflow_run(topic)
            })
            .await
            .unwrap();
        let worker = opened_as(
            &state,
            beside,
            SessionOrigin::WorkflowWorker { run_id: run.id },
        )
        .await;
        let asked = turn_in(&state, worker, None).await;
        let request = ask_in(&state, worker, asked.id).await;
        hold(&state, conversation).await;
        let stop = async || {
            state
                .storage
                .update_workflow_run_state(run.id, "cancelled", None, None, None)
                .await
                .unwrap();
        };
        if stop_at == "before" {
            stop().await;
        }
        crate::login::request::decline(&state, request)
            .await
            .unwrap();
        let queued = waiting(&state, conversation).await;
        assert_eq!(queued.len(), usize::from(stop_at != "before"));
        if stop_at == "queued" {
            stop().await;
        }
        let drained = state
            .storage
            .drain_queued_turn_inputs(conversation, FIXTURE_AGENT_ID)
            .await
            .unwrap();
        if stop_at == "admission" {
            let batch = drained.unwrap();
            stop().await;
            let message = &batch.messages[0];
            let admission = swage_storage::QueuedInputAdmission::Admitted(vec![(
                message.id,
                message.content.clone(),
            )]);
            assert!(
                state
                    .storage
                    .settle_queued_input(batch.turn.id, admission)
                    .await
                    .is_err()
            );
            let admitted = state
                .storage
                .admitted_queued_sources(batch.turn.id)
                .await
                .unwrap()
                .unwrap();
            assert!(admitted.is_empty());
        } else {
            assert!(drained.is_none());
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn retrying_an_answer_after_consumption_does_not_queue_it_again() {
    let (state, beside) = crate::test_support::sqlite_state_with_session().await;
    let conversation = opened_as(&state, beside, SessionOrigin::Direct).await;
    let asking = turn_in(&state, conversation, None).await;
    hold(&state, conversation).await;
    let id = Uuid::new_v4();
    let retry = async || {
        take_up(&state, conversation, login_there(id, asking.id))
            .await
            .unwrap();
    };
    retry().await;
    retry().await;
    let batch = state
        .storage
        .drain_queued_turn_inputs(conversation, FIXTURE_AGENT_ID)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(batch.inputs.len(), 1);
    assert_eq!(batch.inputs[0].id, id);
    state
        .storage
        .update_turn_state(batch.turn.id, TurnState::Completed)
        .await
        .unwrap();
    retry().await;
    assert!(waiting(&state, conversation).await.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn what_admission_refused_has_no_part_in_the_login_answer() {
    for refused in [MessageOrigin::Schedule, MessageOrigin::User] {
        check_mixed_batch(refused).await;
    }
}

/// A schedule's brief and a person's message share a turn that asks for a
/// login, and `refused` is the one admission keeps out of it.
async fn check_mixed_batch(refused: MessageOrigin) {
    let (state, beside) = crate::test_support::sqlite_state_with_session().await;
    let conversation = opened_as(&state, beside, SessionOrigin::Direct).await;
    let thread = state.storage.list_by_session(conversation).await.unwrap()[0].id;
    let schedule = reporting_schedule(&state).await;
    let run = state
        .storage
        .create_schedule_run(NewScheduleRun::pending(
            schedule.id,
            ScheduleRunTrigger::Manual,
            None,
        ))
        .await
        .unwrap();
    hold(&state, conversation).await;
    for (origin, firing) in [
        (MessageOrigin::Schedule, Some(run.id)),
        (MessageOrigin::User, None),
    ] {
        crate::turn_queue::queue_input_with_attribution(
            &state,
            conversation,
            thread,
            crate::turn::TurnInput::text("mail").with_origin(origin),
            None,
            None,
            firing,
            Vec::new(),
            if firing.is_some() {
                crate::turn_queue::QueueAttendance::UnattendedUnlessBatched
            } else {
                crate::turn_queue::QueueAttendance::Attended
            },
            Vec::new(),
            None,
            crate::turn::Limits::NONE,
        )
        .await
        .unwrap();
    }
    let batch = state
        .storage
        .drain_queued_turn_inputs(conversation, FIXTURE_AGENT_ID)
        .await
        .unwrap()
        .unwrap();
    assert!(batch.turn.attribution.attended);
    let (kept_out, admitted) = if refused == MessageOrigin::Schedule {
        (&batch.messages[0], &batch.messages[1])
    } else {
        (&batch.messages[1], &batch.messages[0])
    };
    state
        .storage
        .refuse_queued_message(
            kept_out.id,
            swage_storage::QueuedMessageRefusal::Kept,
            "blocked",
        )
        .await
        .unwrap();
    state
        .storage
        .settle_queued_input(
            batch.turn.id,
            swage_storage::QueuedInputAdmission::Admitted(vec![(admitted.id, "mail".into())]),
        )
        .await
        .unwrap();
    // The schedule still names the batch until its turn finishes.
    let runs = state
        .storage
        .schedule_runs_of_turn(batch.turn.id)
        .await
        .unwrap();
    assert_eq!(runs.len(), 1);
    let request = ask_in(&state, conversation, batch.turn.id).await;
    let schedules = state
        .storage
        .login_request_schedules(request)
        .await
        .unwrap();
    let of_the_schedule = refused == MessageOrigin::User;
    assert_eq!(schedules.len(), usize::from(of_the_schedule));
    crate::login::request::decline(&state, request)
        .await
        .unwrap();
    let queued = waiting(&state, conversation).await;
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].attended, !of_the_schedule);
    let targets = sent_to(&state, queued[0].session_id, &queued[0]).await;
    assert_eq!(targets.len(), usize::from(of_the_schedule), "{targets:?}");
}

/// A Stop that was accepted counts even where the turn's last write put it
/// down as finished.
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_accepted_as_the_turn_finished_leaves_its_login_answer_unqueued() {
    let (state, beside) = crate::test_support::sqlite_state_with_session().await;
    let conversation = opened_as(&state, beside, SessionOrigin::Direct).await;
    let asked = turn_in(&state, conversation, None).await;
    let request = ask_in(&state, conversation, asked.id).await;
    state
        .storage
        .record_turn_questions_stopped(asked.id, crate::turn::STOPPED_BY_PERSON)
        .await
        .unwrap();
    hold(&state, conversation).await;
    crate::login::request::decline(&state, request)
        .await
        .unwrap();
    assert!(waiting(&state, conversation).await.is_empty());
}

/// Work that asked for a login, was answered, and asked for another: a Stop of
/// the first turn, or of the workflow behind it, reaches the second answer.
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_reaches_the_answer_to_a_second_question() {
    let (state, beside) = crate::test_support::sqlite_state_with_session().await;
    let conversation = opened_as(&state, beside, SessionOrigin::Direct).await;
    let first = turn_in(&state, conversation, None).await;
    let request = ask_in(&state, conversation, first.id).await;
    hold(&state, conversation).await;
    crate::login::request::decline(&state, request)
        .await
        .unwrap();
    let batch = state
        .storage
        .drain_queued_turn_inputs(conversation, FIXTURE_AGENT_ID)
        .await
        .unwrap()
        .unwrap();
    let message = &batch.messages[0];
    state
        .storage
        .settle_queued_input(
            batch.turn.id,
            swage_storage::QueuedInputAdmission::Admitted(vec![(
                message.id,
                message.content.clone(),
            )]),
        )
        .await
        .unwrap();
    let second = ask_in(&state, conversation, batch.turn.id).await;
    state
        .storage
        .update_turn_state(batch.turn.id, TurnState::Completed)
        .await
        .unwrap();
    crate::login::request::decline(&state, second)
        .await
        .unwrap();
    let queued = waiting(&state, conversation).await;
    assert_eq!(queued.len(), 1);
    let options = queued[0].turn_options.clone().unwrap();
    assert!(options.goes_on_from(first.id) && options.goes_on_from(batch.turn.id));

    let (events, mut listened) = tokio::sync::mpsc::unbounded_channel();
    state.listen_to_session(conversation, events).await;
    state
        .storage
        .record_turn_questions_stopped(first.id, crate::turn::STOPPED_BY_PERSON)
        .await
        .unwrap();
    stop_what_follows(&state, first.id, None).await;
    assert!(waiting(&state, conversation).await.is_empty());
    let removed = std::iter::from_fn(|| listened.try_recv().ok())
        .find_map(|event| match event {
            crate::websocket::ServerEvent::MessagesRemoved { message_ids, .. } => Some(message_ids),
            _ => None,
        })
        .expect("an open view is told the answer has gone");
    assert_eq!(removed, [queued[0].id]);
}

/// A turn already running on an answer stops with the work it goes on from,
/// unless its own agent is the one that stopped that work.
#[tokio::test(flavor = "multi_thread")]
async fn stopping_the_work_stops_a_turn_running_on_its_answer() {
    for by_its_own_agent in [false, true] {
        let (state, beside) = crate::test_support::sqlite_state_with_session().await;
        let conversation = opened_as(&state, beside, SessionOrigin::Direct).await;
        let asked = turn_in(&state, conversation, None).await;
        let request = ask_in(&state, conversation, asked.id).await;
        hold(&state, conversation).await;
        crate::login::request::decline(&state, request)
            .await
            .unwrap();
        let batch = state
            .storage
            .drain_queued_turn_inputs(conversation, FIXTURE_AGENT_ID)
            .await
            .unwrap()
            .unwrap();
        state.vacate_session(conversation).await;
        let claim = state
            .turn_ownership
            .session(conversation)
            .claim()
            .await
            .unwrap();
        let token = CancellationToken::new();
        let running = claim.start(batch.turn.id, token.clone());
        stop_what_follows(&state, Uuid::new_v4(), None).await;
        assert!(!token.is_cancelled(), "other work was stopped");
        let asked_by = by_its_own_agent.then_some(conversation);
        stop_what_follows(&state, asked.id, asked_by).await;
        assert_eq!(token.is_cancelled(), !by_its_own_agent);
        running.release(TurnState::Cancelled).await;
    }
}

/// A Stop of the work that lands while the answer's turn is being admitted
/// ends that turn as cancelled, and the answer isn't put back to wait.
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_during_admission_ends_the_answers_turn_as_cancelled() {
    use swage_storage::store::{SessionStore, TopicStore};

    let storage = Arc::new(SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    let beside = storage
        .create_session(new_session(topic.id))
        .await
        .unwrap()
        .id;
    let state = AppState::for_test(
        storage.clone(),
        storage.clone(),
        Arc::new(MockProvider::new(vec![StreamChunk::Done {
            finish_reason: Some(FinishReason::Stop),
        }])),
        Default::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let conversation = opened_as(&state, beside, SessionOrigin::Direct).await;
    let asked = turn_in(&state, conversation, None).await;
    let request = ask_in(&state, conversation, asked.id).await;
    hold(&state, conversation).await;
    crate::login::request::decline(&state, request)
        .await
        .unwrap();
    // The Stop is written as the answer is taken from its queue.
    storage
        .with_conn(|conn| {
            conn.execute_batch(&format!(
                "CREATE TRIGGER stop_as_taken AFTER INSERT ON turn_input_accounts BEGIN
                   UPDATE turns SET state = 'cancelled' WHERE id = '{}';
                 END;",
                asked.id
            ))
        })
        .await
        .unwrap();
    state.vacate_session(conversation).await;
    let taken = observe_until(async || {
        let _ = crate::turn_queue::drain_queue(&state, conversation).await;
        let threads = state.storage.list_by_session(conversation).await.unwrap();
        let turns = state
            .storage
            .list_turns_by_thread(threads[0].id)
            .await
            .unwrap();
        turns
            .into_iter()
            .find(|turn| turn.id != asked.id && turn.state.is_terminal())
    })
    .await
    .expect("the answer's turn ends");
    assert_eq!(taken.state, TurnState::Cancelled);
    assert!(waiting(&state, conversation).await.is_empty());
}

/// What a message named for its reply is kept while the work waits, and
/// unlinking the chat takes away the chat alone.
#[tokio::test(flavor = "multi_thread")]
async fn a_named_destination_outlives_the_chats_link() {
    let (state, beside) = crate::test_support::sqlite_state_with_session().await;
    let conversation = opened_as(&state, beside, SessionOrigin::Direct).await;
    let chat = swage_storage::PendingChannelOrigin {
        integration: "dev_dm".into(),
        account: "bot".into(),
        conversation: "chat".into(),
    };
    let named = swage_protocol::client::delivery::DeliveryTarget::Channel {
        integration: swage_protocol::client::delivery::ExternalChannelIntegration::DevDm,
        account: "bot".into(),
        conversation: "reports".into(),
    };
    let stored = crate::channel_gateway::stored_destinations(&[ReplyDestination::Chat(
        crate::channel_gateway::ReplyChat {
            chat,
            linked: true,
            routing: swage_protocol::client::delivery::DeliveryRoutingRequest {
                explicit_targets: vec![named],
                ..Default::default()
            },
        },
    )])
    .unwrap();
    let session = state
        .storage
        .get_session(conversation)
        .await
        .unwrap()
        .unwrap();
    state
        .storage
        .upsert_channel_link(swage_storage::NewChannelLink {
            integration: "dev_dm".into(),
            account: "bot".into(),
            conversation: "chat".into(),
            topic_id: session.topic_id,
            agent_id: session.agent_id,
            session_id: Some(conversation),
            home_target: None,
        })
        .await
        .unwrap();
    let answer = answer_to(true, stored);
    let mut both = sent_to(&state, conversation, answer.clone()).await;
    both.sort();
    assert_eq!(both, ["chat", "reports"]);
    state
        .storage
        .delete_channel_link("dev_dm", "bot", "chat")
        .await
        .unwrap();
    assert_eq!(sent_to(&state, conversation, answer).await, ["reports"]);
}
