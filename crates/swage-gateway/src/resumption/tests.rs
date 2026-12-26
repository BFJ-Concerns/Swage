//! Where work taken up again goes on, and where its reply is sent.

use std::sync::Arc;

use serde_json::json;
use swage_core::{FinishReason, StreamChunk};
use swage_storage::fixtures::{FIXTURE_AGENT_ID, new_session};
use swage_storage::model::{
    NewChannelInboundMessage, NewSchedule, NewScheduleRun, NewTurn, ScheduleRunUpdate,
};
use swage_storage::{
    NewSession, ScheduleCreator, ScheduleKind, ScheduleRunTrigger, ScheduleStatus, SessionPolicy,
    SqliteStorage, TurnState,
};
use tokio_util::sync::CancellationToken;

use super::*;
use crate::test_support::{MockProvider, make_state_with_session, observe_until};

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
    let asked_in = observe_until(async || replied(&state, session_id).await.pop())
        .await
        .expect("the chat has its reply");

    take_up(
        &state,
        session_id,
        Some(asked_in),
        &[],
        "The login is there.",
    )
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
    let targets = reply_targets(&state, session_id, Some(&next), &[])
        .await
        .unwrap();
    assert_eq!(targets.len(), 1, "{targets:?}");

    // A chat the person has unlinked since hears no more.
    state
        .storage
        .delete_channel_link("dev_dm", "bot", "chat")
        .await
        .unwrap();
    let first = state.storage.get_turn(asked_in).await.unwrap().unwrap();
    let targets = reply_targets(&state, session_id, Some(&first), &[])
        .await
        .unwrap();
    assert!(targets.is_empty(), "{targets:?}");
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

#[tokio::test(flavor = "multi_thread")]
async fn a_schedules_work_goes_on_unattended_and_replies_where_the_schedule_sends() {
    let (state, beside) = make_state_with_session(Vec::new()).await;
    let schedule = state
        .storage
        .create_schedule(NewSchedule {
            id: Uuid::new_v4(),
            message: "check the mail".into(),
            status: ScheduleStatus::Active,
            kind: ScheduleKind::Interval,
            expression: "3600".into(),
            session_policy: SessionPolicy::Fresh {
                topic_id: None,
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
        })
        .await
        .unwrap();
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
    take_up(
        &state,
        session_id,
        Some(turn.id),
        &[],
        "The login is there.",
    )
    .await
    .unwrap();
    let queued = state
        .storage
        .list_queued_turn_inputs(session_id)
        .await
        .unwrap();
    assert!(!queued[0].attended);
    assert_eq!(queued[0].delivery_targets.len(), 1);
    assert_eq!(queued[0].delivery_targets[0]["conversation"], "reports");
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
        .unwrap();
    assert_eq!(thread.id, handed_on_in.thread_id);
    assert_eq!(turn.map(|turn| turn.id), Some(handed_on_in.id));
}
