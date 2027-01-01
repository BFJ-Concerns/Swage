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
        schedule_routing: None,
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
    let targets = crate::channel_gateway::reply_targets(state, conversation, queued.into())
        .await
        .unwrap();
    targets
        .replied
        .into_iter()
        .chain(targets.output.into_iter().map(|(_, target)| target))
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
                    ..Default::default()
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
            schedule_routing: Vec::new(),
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

/// A helper's result starts its conversation again as the turn that sent it
/// would have gone on: as held as that was, attended only if that was, and
/// not at all where that was stopped.
#[tokio::test(flavor = "multi_thread")]
async fn a_helpers_result_goes_on_as_the_turn_that_sent_it_would_have() {
    let (state, beside) = crate::test_support::sqlite_state_with_session().await;
    let conversation = opened_as(&state, beside, SessionOrigin::Direct).await;
    let thread =
        crate::thread_selection::resolve_thread_for_session(&*state.storage, conversation, None)
            .await
            .unwrap();
    let limits = Limits::of(swage_tool::run_access::RunAccess::default()).stored();
    for (limits, attended) in [(limits, false), (None, true)] {
        let sent_by = state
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
                    attended,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let next = with_helper_result(&state, conversation, sent_by.id, "It fits.".into())
            .await
            .unwrap()
            .expect("the work goes on");
        assert_eq!(next.limits_handed_on, limits);
        assert_eq!(next.attended, attended);
        assert_eq!(next.thread_id, thread.id);
        assert_eq!(next.origin, MessageOrigin::Delegation);

        stopped_by_the_person(&state, sent_by.id).await;
        assert!(
            with_helper_result(&state, conversation, sent_by.id, "It fits.".into())
                .await
                .unwrap()
                .is_none()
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
        check_mixed_batch(Some(refused)).await;
    }
}

/// What the person allowed a schedule is for its own work. A turn that took
/// up a message of the person's beside the schedule's has none of it, and
/// neither has what goes on from that turn once they answer.
#[tokio::test(flavor = "multi_thread")]
async fn a_turn_shared_with_a_schedule_goes_on_without_what_the_schedule_was_allowed() {
    check_mixed_batch(None).await;
}

/// A schedule's brief and a person's message share a turn that asks for a
/// login, and `refused` is the one admission keeps out of it, where it does.
async fn check_mixed_batch(refused: Option<MessageOrigin>) {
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
    let (kept_out, admitted) = match refused {
        Some(MessageOrigin::Schedule) => (Some(&batch.messages[0]), &batch.messages[1..]),
        Some(_) => (Some(&batch.messages[1]), &batch.messages[..1]),
        None => (None, &batch.messages[..]),
    };
    if let Some(kept_out) = kept_out {
        state
            .storage
            .refuse_queued_message(
                kept_out.id,
                swage_storage::QueuedMessageRefusal::Kept,
                "blocked",
            )
            .await
            .unwrap();
    }
    let admitted = admitted
        .iter()
        .map(|message| (message.id, "mail".into()))
        .collect();
    state
        .storage
        .settle_queued_input(
            batch.turn.id,
            swage_storage::QueuedInputAdmission::Admitted(admitted),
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
    let of_the_schedule = refused == Some(MessageOrigin::User);
    assert_eq!(
        schedules.len(),
        usize::from(refused != Some(MessageOrigin::Schedule))
    );
    crate::login::request::decline(&state, request)
        .await
        .unwrap();
    let queued = waiting(&state, conversation).await;
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].attended, !of_the_schedule);
    let targets = sent_to(&state, queued[0].session_id, &queued[0]).await;
    assert_eq!(targets.len(), schedules.len(), "{targets:?}");

    state
        .storage
        .update_turn_state(batch.turn.id, TurnState::Completed)
        .await
        .unwrap();
    let going_on = taken(&state, conversation).await;
    let has_what_was_allowed = crate::work_behind::schedule_of_turn(&state, going_on.turn.id, None)
        .await
        .unwrap();
    assert_eq!(
        has_what_was_allowed,
        of_the_schedule.then_some(schedule.id),
        "refused {refused:?}"
    );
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
    let named = |conversation: &str| swage_protocol::client::delivery::DeliveryTarget::Channel {
        integration: swage_protocol::client::delivery::ExternalChannelIntegration::DevDm,
        account: "bot".into(),
        conversation: conversation.into(),
    };
    let stored = crate::channel_gateway::stored_destinations(&[ReplyDestination::Chat(
        crate::channel_gateway::ReplyChat {
            chat,
            linked: true,
            routing: swage_protocol::client::delivery::DeliveryRoutingRequest {
                explicit_targets: vec![named("reports")],
                home_target: Some(named("home")),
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
    let mut all = sent_to(&state, conversation, answer.clone()).await;
    all.sort();
    assert_eq!(all, ["chat", "home", "reports"]);
    state
        .storage
        .delete_channel_link("dev_dm", "bot", "chat")
        .await
        .unwrap();
    let mut left = sent_to(&state, conversation, answer).await;
    left.sort();
    assert_eq!(left, ["home", "reports"]);
}

/// A workflow run that `conversation` started, waiting for something, and the
/// turn of a worker of it that is over.
async fn worker_of_a_run(state: &AppState, conversation: Uuid) -> (Uuid, Uuid, Uuid) {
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
        .unwrap()
        .id;
    state
        .storage
        .update_workflow_run_state(run, "parked", None, None, None)
        .await
        .unwrap();
    let worker = opened_as(
        state,
        conversation,
        SessionOrigin::WorkflowWorker { run_id: run },
    )
    .await;
    let asked = turn_in(state, worker, None).await.id;
    (run, worker, asked)
}

async fn stopped_by_the_person(state: &AppState, turn: Uuid) {
    state
        .storage
        .record_turn_questions_stopped(turn, crate::turn::STOPPED_BY_PERSON)
        .await
        .unwrap();
    stop_what_follows(state, turn, None).await;
}

/// Take what waits for `conversation` as its next turn, and admit it.
async fn taken(state: &AppState, conversation: Uuid) -> swage_storage::DrainedTurnQueue {
    let batch = state
        .storage
        .drain_queued_turn_inputs(conversation, FIXTURE_AGENT_ID)
        .await
        .unwrap()
        .expect("something waits");
    let admitted = batch
        .messages
        .iter()
        .map(|message| (message.id, message.content.clone()))
        .collect();
    state
        .storage
        .settle_queued_input(
            batch.turn.id,
            swage_storage::QueuedInputAdmission::Admitted(admitted),
        )
        .await
        .unwrap();
    batch
}

/// The guide says of a workflow that Stop ends the reply and leaves the run
/// going.
#[tokio::test(flavor = "multi_thread")]
async fn a_workflow_left_running_by_a_stopped_reply_still_hears_of_its_login() {
    for stopped_first in [true, false] {
        let (state, beside) = crate::test_support::sqlite_state_with_session().await;
        let conversation = opened_as(&state, beside, SessionOrigin::Direct).await;
        let reply = turn_in(&state, conversation, None).await;
        let (_, worker, asked) = worker_of_a_run(&state, conversation).await;
        let request = ask_in(&state, worker, asked).await;
        hold(&state, conversation).await;
        if stopped_first {
            stopped_by_the_person(&state, reply.id).await;
        }
        crate::login::request::decline(&state, request)
            .await
            .unwrap();
        if !stopped_first {
            stopped_by_the_person(&state, reply.id).await;
        }
        let queued = waiting(&state, conversation).await;
        assert_eq!(queued.len(), 1, "stopped first: {stopped_first}");
        assert_eq!(queued[0].thread_id, reply.thread_id);
    }
}

/// An agent that stops the workflow it took over, itself or through a helper,
/// goes on with the job, and what it then asks for is its own.
#[tokio::test(flavor = "multi_thread")]
async fn an_agent_that_stops_the_workflow_it_took_over_is_answered_after_it() {
    for through_a_helper in [false, true] {
        let (state, beside) = crate::test_support::sqlite_state_with_session().await;
        let conversation = opened_as(&state, beside, SessionOrigin::Direct).await;
        turn_in(&state, conversation, None).await;
        let (run, worker, asked) = worker_of_a_run(&state, conversation).await;
        let request = ask_in(&state, worker, asked).await;
        hold(&state, conversation).await;
        crate::login::request::decline(&state, request)
            .await
            .unwrap();
        let took_over = taken(&state, conversation).await.turn.id;
        state.vacate_session(conversation).await;
        let claim = state
            .turn_ownership
            .session(conversation)
            .claim()
            .await
            .unwrap();
        let token = CancellationToken::new();
        let running = claim.start(took_over, token.clone());

        let stopped_by = if through_a_helper {
            opened_as(
                &state,
                conversation,
                SessionOrigin::Delegation {
                    parent_session_id: conversation,
                },
            )
            .await
        } else {
            conversation
        };
        crate::workflow::cancel_workflow_run(
            &state,
            run,
            swage_protocol::client::workflow::WorkflowRunCancellation {
                source: "agent request".into(),
                session_id: Some(stopped_by),
                actor: Some(FIXTURE_AGENT_ID.into()),
                requested_at: chrono::Utc::now(),
            },
        )
        .await
        .map_err(|_| "the run was not stopped")
        .unwrap();
        assert!(!token.is_cancelled(), "helper: {through_a_helper}");

        let own = ask_in(&state, conversation, took_over).await;
        crate::login::request::decline(&state, own).await.unwrap();
        let queued = waiting(&state, conversation).await;
        assert_eq!(queued.len(), 1, "helper: {through_a_helper}");

        // A Stop of the turn itself still ends what it asked for.
        stopped_by_the_person(&state, took_over).await;
        assert!(waiting(&state, conversation).await.is_empty());
        running.release(TurnState::Cancelled).await;
    }
}

/// A person's Stop of a conversation leaves the messages behind it waiting,
/// whatever its agent had stopped before.
#[tokio::test(flavor = "multi_thread")]
async fn a_persons_stop_leaves_the_queue_standing_after_the_agent_stopped_its_workflow() {
    let storage = Arc::new(SqliteStorage::in_memory().unwrap());
    let state = AppState::for_test(
        storage.clone(),
        storage.clone(),
        Arc::new(crate::test_support::PendingProvider),
        Default::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let topic = state.topic_store.general_scope().await.unwrap();
    let beside = state
        .storage
        .create_session(new_session(topic.id))
        .await
        .unwrap()
        .id;
    let conversation = opened_as(&state, beside, SessionOrigin::Direct).await;
    turn_in(&state, conversation, None).await;
    let (run, worker, asked) = worker_of_a_run(&state, conversation).await;
    let request = ask_in(&state, worker, asked).await;
    hold(&state, conversation).await;
    crate::login::request::decline(&state, request)
        .await
        .unwrap();
    state.vacate_session(conversation).await;
    let draining = {
        let state = state.clone();
        tokio::spawn(async move { crate::turn_queue::drain_queue(&state, conversation).await })
    };
    observe_until(async || {
        let running = state.turn_ownership.session(conversation).holder().await?;
        let turn = state.storage.get_turn(running).await.unwrap()?;
        (turn.state == TurnState::Processing).then_some(())
    })
    .await
    .expect("the agent goes on from the answer");
    crate::workflow::cancel_workflow_run(
        &state,
        run,
        swage_protocol::client::workflow::WorkflowRunCancellation {
            source: "agent request".into(),
            session_id: Some(conversation),
            actor: Some(FIXTURE_AGENT_ID.into()),
            requested_at: chrono::Utc::now(),
        },
    )
    .await
    .map_err(|_| "the run was not stopped")
    .unwrap();
    let thread = state.storage.list_by_session(conversation).await.unwrap()[0].id;
    state
        .storage
        .enqueue_turn_input(NewQueuedTurnInput {
            limits_handed_on: None,
            session_id: conversation,
            thread_id: thread,
            origin: MessageOrigin::User,
            content: "and then this".into(),
            attended: true,
            turn_options: None,
            delivery_targets: Vec::new(),
            own_turn: false,
            client_id: None,
            requested_model: None,
            skill_names: Vec::new(),
            attachments: Vec::new(),
            schedule_run_id: None,
            channel_message_ids: Vec::new(),
        })
        .await
        .unwrap();
    crate::turn::stop_turn(
        &state,
        conversation,
        None,
        crate::turn::STOPPED_BY_PERSON.into(),
    )
    .await;
    let _ = tokio::time::timeout(crate::test_support::HANG_BOUND, draining)
        .await
        .expect("the stopped turn ends");
    // A queue set going by mistake is taken from at once.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(waiting(&state, conversation).await.len(), 1);
}

/// The chat whose message `turn`'s work began with, answered after a restart
/// had the message carried on by another turn.
#[tokio::test(flavor = "multi_thread")]
async fn an_answer_after_a_restart_reaches_the_chat_that_asked() {
    let (state, beside) = crate::test_support::sqlite_state_with_session().await;
    let conversation = opened_as(&state, beside, SessionOrigin::Direct).await;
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
                ..Default::default()
            }],
            "dev_dm",
            "bot",
            "cursor",
        )
        .await
        .unwrap();
    let message = state.storage.list_pending_channel_messages().await.unwrap()[0].id;
    let thread = state.storage.list_by_session(conversation).await.unwrap()[0].id;
    let input = |channel_message_ids| NewQueuedTurnInput {
        limits_handed_on: None,
        session_id: conversation,
        thread_id: thread,
        origin: MessageOrigin::User,
        content: "check my mail".into(),
        attended: true,
        turn_options: None,
        delivery_targets: Vec::new(),
        own_turn: false,
        client_id: None,
        requested_model: None,
        skill_names: Vec::new(),
        attachments: Vec::new(),
        schedule_run_id: None,
        channel_message_ids,
    };
    hold(&state, conversation).await;
    state
        .storage
        .enqueue_turn_input(input(vec![message]))
        .await
        .unwrap();
    let asked_in = taken(&state, conversation).await.turn.id;
    let request = ask_in(&state, conversation, asked_in).await;
    state
        .storage
        .update_turn_state(asked_in, TurnState::Delegating)
        .await
        .unwrap();
    state
        .storage
        .enqueue_delegation_continuation(
            asked_in,
            "the gateway restarted",
            NewQueuedTurnInput {
                origin: MessageOrigin::Delegation,
                ..input(vec![message])
            },
        )
        .await
        .unwrap();
    let carried_on_in = taken(&state, conversation).await.turn.id;
    assert_ne!(carried_on_in, asked_in);
    crate::login::request::decline(&state, request)
        .await
        .unwrap();
    let queued = waiting(&state, conversation).await;
    assert_eq!(queued.len(), 1);
    assert_eq!(sent_to(&state, conversation, &queued[0]).await, ["chat"]);
}

/// A message of its own turn that was stopped as it began waits again under
/// the same id, and the Stop was of the earlier attempt.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_run_again_after_a_stop_is_answered() {
    let (state, beside) = crate::test_support::sqlite_state_with_session().await;
    let conversation = opened_as(&state, beside, SessionOrigin::Direct).await;
    let thread = state.storage.list_by_session(conversation).await.unwrap()[0].id;
    hold(&state, conversation).await;
    let message = state
        .storage
        .enqueue_turn_input(NewQueuedTurnInput {
            limits_handed_on: None,
            session_id: conversation,
            thread_id: thread,
            origin: MessageOrigin::User,
            content: "check my mail".into(),
            attended: true,
            turn_options: None,
            delivery_targets: Vec::new(),
            own_turn: true,
            client_id: None,
            requested_model: None,
            skill_names: Vec::new(),
            attachments: Vec::new(),
            schedule_run_id: None,
            channel_message_ids: Vec::new(),
        })
        .await
        .unwrap();
    let begun = state
        .storage
        .drain_queued_turn_inputs(conversation, FIXTURE_AGENT_ID)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(begun.turn.id, message.id);
    stopped_by_the_person(&state, begun.turn.id).await;
    state
        .storage
        .restore_unadmitted_queue(begun.turn.id)
        .await
        .unwrap()
        .expect("the message waits again");
    assert!(
        state
            .storage
            .drain_queued_turn_inputs(conversation, FIXTURE_AGENT_ID)
            .await
            .unwrap()
            .is_none(),
        "a restored message waits for the person's next one after a Stop"
    );
    state
        .storage
        .enqueue_turn_input(NewQueuedTurnInput {
            limits_handed_on: None,
            session_id: conversation,
            thread_id: thread,
            origin: MessageOrigin::User,
            content: "go on".into(),
            attended: true,
            turn_options: None,
            delivery_targets: Vec::new(),
            own_turn: false,
            client_id: None,
            requested_model: None,
            skill_names: Vec::new(),
            attachments: Vec::new(),
            schedule_run_id: None,
            channel_message_ids: Vec::new(),
        })
        .await
        .unwrap();
    let again = taken(&state, conversation).await.turn.id;
    assert_eq!(again, message.id);
    let request = ask_in(&state, conversation, again).await;
    crate::login::request::decline(&state, request)
        .await
        .unwrap();
    assert_eq!(
        waiting(&state, conversation)
            .await
            .into_iter()
            .filter(|item| item.turn_options.is_some())
            .count(),
        1
    );

    // A Stop of this attempt counts.
    stopped_by_the_person(&state, again).await;
    assert!(
        waiting(&state, conversation)
            .await
            .into_iter()
            .all(|item| item.turn_options.is_none())
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn resumed_schedule_work_after_login_or_approval_never_sends_to_destinations_added_during_the_wait()
 {
    use crate::channel_gateway::{DeliveryRoutingRequest, DeliveryTarget};
    use swage_protocol::client::question::QuestionOwner;
    use swage_storage::NewApprovalRequest;

    let (state, beside) = crate::test_support::sqlite_state_with_session().await;
    let conversation = opened_as(&state, beside, SessionOrigin::Direct).await;
    let thread = state.storage.list_by_session(conversation).await.unwrap()[0].id;
    let target_a = DeliveryTarget::Webhook {
        url: "http://127.0.0.1:9001/a".into(),
    };
    let target_b = DeliveryTarget::Webhook {
        url: "http://127.0.0.1:9002/b".into(),
    };
    let routing_of = |targets: Vec<DeliveryTarget>| {
        serde_json::to_value(DeliveryRoutingRequest {
            deliver_to_origin: false,
            home_target: None,
            explicit_targets: targets,
            store_local_output: false,
        })
        .unwrap()
    };
    let schedule = state
        .storage
        .create_schedule(NewSchedule {
            id: Uuid::new_v4(),
            message: "report status".into(),
            status: ScheduleStatus::Active,
            kind: ScheduleKind::Interval,
            expression: "3600".into(),
            session_policy: SessionPolicy::Continuation {
                session_id: conversation,
            },
            creator: ScheduleCreator::User,
            delivery_routing: routing_of(vec![target_a.clone()]),
            gate: None,
            script: None,
            next_run_at: None,
            last_run_at: None,
            limits_handed_on: None,
        })
        .await
        .unwrap();
    let run = state
        .storage
        .create_schedule_run(NewScheduleRun::pending(
            schedule.id,
            ScheduleRunTrigger::Manual,
            None,
        ))
        .await
        .unwrap();
    let turn = state
        .storage
        .create_turn(NewTurn {
            thread_id: thread,
            agent_id: FIXTURE_AGENT_ID.into(),
            state: TurnState::Completed,
            user_input: Some("report status".into()),
            parent_turn_id: None,
        })
        .await
        .unwrap();
    state
        .storage
        .update_schedule_run(
            run.id,
            swage_storage::ScheduleRunUpdate {
                session_id: Some(conversation),
                turn_id: Some(turn.id),
                state: Some(swage_storage::ScheduleRunState::Running),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    // 1. Login request path: capture authorised routing A, edit schedule to B,
    //    then settle the login. B must never receive the resumed answer, and A
    //    must be withheld once removed.
    hold(&state, conversation).await;
    let request = ask_in(&state, conversation, turn.id).await;
    state
        .storage
        .update_schedule(
            schedule.id,
            swage_storage::UpdateSchedule {
                delivery_routing: Some(routing_of(vec![target_b.clone()])),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    crate::login::request::decline(&state, request)
        .await
        .unwrap();
    let queued = waiting(&state, conversation).await;
    assert_eq!(queued.len(), 1);
    let resolved_b_only =
        crate::channel_gateway::reply_targets(&state, conversation, (&queued[0]).into())
            .await
            .unwrap();
    assert!(
        resolved_b_only.output.is_empty(),
        "neither added B nor withdrawn A may receive the resumed answer: {:?}",
        resolved_b_only.output
    );
    assert!(
        resolved_b_only
            .withheld_output
            .iter()
            .any(|note| note.contains("removed from the schedule")),
        "withdrawn destination must be surfaced: {:?}",
        resolved_b_only.withheld_output
    );

    // If A is restored alongside added B, ONLY A is eligible — never B.
    state
        .storage
        .update_schedule(
            schedule.id,
            swage_storage::UpdateSchedule {
                delivery_routing: Some(routing_of(vec![target_a.clone(), target_b.clone()])),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let resolved_a_and_b =
        crate::channel_gateway::reply_targets(&state, conversation, (&queued[0]).into())
            .await
            .unwrap();
    assert_eq!(
        resolved_a_and_b.output,
        vec![(schedule.id, target_a.clone())]
    );
    assert!(resolved_a_and_b.withheld_output.is_empty());

    // 2. Sibling approval-question path: stamp routing snapshot on an approval
    //    context, edit schedule to A+B, and verify approval resumption never
    //    routes to B.
    let mut context = swage_storage::model::with_schedule_work(None, &schedule);
    context = swage_storage::model::with_schedule_routing(
        context,
        &[swage_storage::ResumedScheduleRouting {
            schedule_id: schedule.id,
            delivery_routing: Some(routing_of(vec![target_a.clone()])),
        }],
    );
    let approval = state
        .storage
        .create_approval(NewApprovalRequest {
            owner: QuestionOwner::Session(conversation),
            agent_id: FIXTURE_AGENT_ID.into(),
            subject: swage_protocol::client::question::QuestionSubject::Site {
                host: "example.org".into(),
            },
            offered: Vec::new(),
            alternatives: Vec::new(),
            tool_name: Some("http".into()),
            tool_arguments: None,
            hook_name: None,
            prompt: "Allow example.org?".into(),
            context,
            timeout_at: None,
            timeout_policy: Default::default(),
            place: Some(swage_protocol::client::question::QuestionPlace {
                session_id: conversation,
                turn_id: Some(turn.id),
                schedule_id: Some(schedule.id),
                agent_id: Some(FIXTURE_AGENT_ID.into()),
                topic_id: None,
                task_id: None,
            }),
        })
        .await
        .unwrap();
    let saved_routing =
        swage_storage::model::schedule_routing_of_context(approval.context.as_ref());
    assert!(saved_routing.is_some());
    state
        .storage
        .update_schedule(
            schedule.id,
            swage_storage::UpdateSchedule {
                delivery_routing: Some(routing_of(vec![target_a.clone(), target_b.clone()])),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    crate::resumption::take_up(
        &state,
        conversation,
        crate::resumption::Answered {
            kind: "approval",
            id: approval.id,
            asked_in: Some(turn.id),
            schedules: &[schedule.id],
            schedule_routing: saved_routing.as_deref(),
            asked_at: Vec::new(),
            word: "Allowed.",
        },
    )
    .await
    .unwrap();
    let queued_after = waiting(&state, conversation).await;
    assert_eq!(queued_after.len(), 2);
    let approval_targets =
        crate::channel_gateway::reply_targets(&state, conversation, (&queued_after[1]).into())
            .await
            .unwrap();
    assert_eq!(approval_targets.output, vec![(schedule.id, target_a)]);
}

#[tokio::test(flavor = "multi_thread")]
async fn pre_upgrade_continuation_leaving_a_waiting_approval_never_sends_to_a_newly_added_destination()
 {
    use crate::channel_gateway::{DeliveryRoutingRequest, DeliveryTarget};
    use swage_protocol::client::approval::{ApprovalDecision, ApprovalDecisionValue};
    use swage_protocol::client::question::QuestionSubject;
    use swage_tool::question::ToolQuestion;

    let (state, beside) = crate::test_support::sqlite_state_with_session().await;
    let conversation = opened_as(&state, beside, SessionOrigin::Direct).await;
    let thread = state.storage.list_by_session(conversation).await.unwrap()[0].id;
    let target_a = DeliveryTarget::Webhook {
        url: "http://127.0.0.1:9011/a".into(),
    };
    let target_b = DeliveryTarget::Webhook {
        url: "http://127.0.0.1:9012/b".into(),
    };
    let routing_of = |targets: Vec<DeliveryTarget>| {
        serde_json::to_value(DeliveryRoutingRequest {
            deliver_to_origin: false,
            home_target: None,
            explicit_targets: targets,
            store_local_output: false,
        })
        .unwrap()
    };
    let schedule = state
        .storage
        .create_schedule(NewSchedule {
            id: Uuid::new_v4(),
            message: "check inbox".into(),
            status: ScheduleStatus::Active,
            kind: ScheduleKind::Interval,
            expression: "3600".into(),
            session_policy: SessionPolicy::Continuation {
                session_id: conversation,
            },
            creator: ScheduleCreator::User,
            delivery_routing: routing_of(vec![target_a.clone()]),
            gate: None,
            script: None,
            next_run_at: None,
            last_run_at: None,
            limits_handed_on: None,
        })
        .await
        .unwrap();

    // 1. Simulate a 0.5.0 scheduled login continuation queued before upgrade:
    //    it carries resume_schedules with no routing snapshot and no schedule_run_id,
    //    and the schedule has since been edited from A to B.
    state
        .storage
        .enqueue_turn_input(NewQueuedTurnInput {
            session_id: conversation,
            thread_id: thread,
            origin: MessageOrigin::Platform,
            content: "The login is stored.".into(),
            attended: false,
            turn_options: Some(QueuedTurnOptions {
                resume_schedules: vec![schedule.id],
                resume_schedule_routing: Vec::new(),
                ..Default::default()
            }),
            delivery_targets: Vec::new(),
            own_turn: false,
            client_id: None,
            requested_model: None,
            skill_names: Vec::new(),
            attachments: Vec::new(),
            schedule_run_id: None,
            channel_message_ids: Vec::new(),
            limits_handed_on: None,
        })
        .await
        .unwrap();
    state
        .storage
        .update_schedule(
            schedule.id,
            swage_storage::UpdateSchedule {
                delivery_routing: Some(routing_of(vec![target_b.clone()])),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let drained = state
        .storage
        .drain_queued_turn_inputs(conversation, FIXTURE_AGENT_ID)
        .await
        .unwrap()
        .unwrap();
    state
        .storage
        .settle_queued_input(
            drained.turn.id,
            swage_storage::QueuedInputAdmission::Admitted(vec![(
                drained.messages[0].id,
                "The login is stored.".into(),
            )]),
        )
        .await
        .unwrap();

    // Call the real `question::waiting::leave` and `decide_discarding` paths.
    let left = crate::question::waiting::leave(
        &state,
        conversation,
        FIXTURE_AGENT_ID,
        Some(drained.turn.id),
        ToolQuestion {
            subject: QuestionSubject::Site {
                host: "api.example.org".into(),
            },
            tool_name: "http".into(),
            arguments: json!({"url": "https://api.example.org"}),
            prompt: "Allow api.example.org?".into(),
            context: None,
            timeout_secs: None,
            timeout_policy: None,
            hook_name: None,
            under_way: None,
            gone: None,
        },
    )
    .await
    .unwrap();
    assert!(matches!(left, swage_tool::question::QuestionError::Waiting));
    let pending = state.storage.list_all_pending().await.unwrap();
    assert_eq!(pending.len(), 1);
    assert!(
        swage_storage::model::schedule_routing_of_context(pending[0].context.as_ref()).is_none(),
        "leave must never stamp the edited live schedule B onto a pre-upgrade continuation"
    );

    hold(&state, conversation).await;
    crate::question::waiting::decide_discarding(
        &state,
        &pending[0],
        ApprovalDecision {
            decision: ApprovalDecisionValue::Approved,
            scope: pending[0].offered[0],
            alternative: None,
            reason: None,
        },
        false,
        None,
    )
    .await
    .unwrap();
    let queued = waiting(&state, conversation).await;
    assert_eq!(queued.len(), 1);
    let targets = crate::channel_gateway::reply_targets(&state, conversation, (&queued[0]).into())
        .await
        .unwrap();
    assert!(
        targets.output.is_empty(),
        "pre-upgrade continuation resumed after approval must never send to B: {:?}",
        targets.output
    );
    assert!(
        targets
            .withheld_output
            .iter()
            .any(|note| note.contains("before Swage recorded its authorised destinations")),
        "missing routing snapshot must be explained: {:?}",
        targets.withheld_output
    );
}
