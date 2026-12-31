use super::*;
use crate::{
    config_change::RouteCaller,
    error::{Json, Path},
    handlers::agent_questions::respond,
    question::fixture::{Fixture, started},
};
use axum::extract::State;
use swage_agent::context::TurnExecutionContext;
use swage_protocol::client::agent_question::{
    PersonAnswer, QuestionProgress, QuestionWording, RespondToQuestion,
};
use swage_storage::{
    NewToolCall, ToolCallStore, TurnState, TurnStore,
    agent_questions::AgentQuestionStore,
    model::{NewTurn, TurnAttribution},
};

async fn running(gateway: &Fixture, attended: bool) -> TurnExecutionContext {
    let thread = crate::thread_selection::resolve_thread_for_session(
        gateway.state.storage.as_ref(),
        gateway.session_id,
        None,
    )
    .await
    .unwrap();
    let turn = gateway
        .storage
        .create_attributed_turn(
            NewTurn {
                thread_id: thread.id,
                agent_id: gateway.agent_id.clone(),
                state: TurnState::Processing,
                user_input: Some("Pick a place".into()),
                parent_turn_id: None,
            },
            TurnAttribution {
                attended,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    TurnExecutionContext {
        session_id: gateway.session_id,
        thread_id: thread.id,
        turn_id: turn.id,
        topic_id: None,
    }
}

/// The questions as a call that is no tool's leaves them.
async fn ask(gateway: &Fixture, run: &TurnExecutionContext, edits: Vec<Edit>) -> Vec<Record> {
    super::ask(&gateway.state, run.turn_id, None, edits)
        .await
        .unwrap()
        .unwrap_or_else(|why| panic!("refused: {why:?}"))
        .into_iter()
        .map(|settled| settled.row)
        .collect()
}

fn question(wait: bool) -> Edit {
    Edit::Ask {
        wording: QuestionWording {
            question: "Is Bath close enough?".into(),
            suggestions: vec![],
            multiple: false,
        },
        wait,
    }
}

fn answer() -> RespondToQuestion {
    RespondToQuestion::Send {
        revision: 1,
        answer: PersonAnswer::Text { text: "yes".into() },
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_real_wait_ignores_the_approval_timer_and_only_a_person_can_answer() {
    let gateway = started().await;
    let run = running(&gateway, true).await;
    let permit = gateway
        .ask_for_administrator(gateway.session_id, "Run a command?".into())
        .await;
    let owner = gateway
        .state
        .turn_ownership
        .session(gateway.session_id)
        .claim()
        .await
        .unwrap()
        .start(run.turn_id, Default::default());
    gateway
        .state
        .runtime_config
        .write()
        .unwrap()
        .runtime
        .hitl
        .timeout = Some(1);
    let state = gateway.state.clone();
    let call = tokio::spawn(async move {
        super::ask(&state, run.turn_id, None, vec![question(true)])
            .await
            .unwrap()
            .unwrap_or_else(|why| panic!("refused: {why:?}"))
    });
    assert!(
        gateway
            .comes_to(|| async {
                !gateway
                    .storage
                    .agent_questions(Scope::Open)
                    .await
                    .unwrap()
                    .is_empty()
            })
            .await
    );
    let q = gateway
        .storage
        .agent_questions(Scope::Open)
        .await
        .unwrap()
        .remove(0)
        .view;
    assert!(q.waiting && q.deadline.is_none());
    assert!(
        respond(
            State(gateway.state.clone()),
            gateway.agent("tool"),
            Path(q.id),
            Json(answer())
        )
        .await
        .is_err()
    );
    assert!(!call.is_finished());
    let Json(given) = respond(
        State(gateway.state.clone()),
        RouteCaller::PERSON,
        Path(q.id),
        Json(answer()),
    )
    .await
    .unwrap();
    let settled = tokio::time::timeout(std::time::Duration::from_secs(5), call)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(settled[0].row.view, given);
    assert!(matches!(
        settled[0].told().outcome,
        words::Outcome::Answered { answer: PersonAnswer::Text { text }, seen: None } if text == "yes"
    ));
    assert_eq!(gateway.waiting().await[0].id, permit.id);
    assert!(
        gateway
            .storage
            .agent_questions(Scope::PendingDelivery)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        gateway
            .state
            .storage
            .list_queued_turn_inputs(run.session_id)
            .await
            .unwrap()
            .is_empty()
    );
    owner.release(TurnState::Completed).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reply_during_review_is_offered_to_the_right_turn_once() {
    let gateway = started().await;
    let run = running(&gateway, true).await;
    let owner = gateway
        .state
        .turn_ownership
        .session(gateway.session_id)
        .claim()
        .await
        .unwrap()
        .start(run.turn_id, Default::default());
    let asked = ask(&gateway, &run, vec![question(false), question(false)]).await;
    let review = Review {
        storage: gateway.state.storage.clone(),
    };
    let reply = |closing_account_due| CompletedReply {
        execution: &run,
        round: 2,
        text: "",
        accumulated: "",
        closing_account_due,
        closing_account_requested: !closing_account_due,
    };
    assert!(review.after_reply(reply(true)).await.unwrap().is_none());
    let reviewed = review.after_reply(reply(false)).await.unwrap().unwrap();
    assert!(reviewed.text != ReplyText::Stream);
    for row in &asked {
        assert!(reviewed.prompt.contains(&id_of(row)));
    }
    let id = asked[1].view.id;
    let send = || {
        respond(
            State(gateway.state.clone()),
            RouteCaller::PERSON,
            Path(id),
            Json(answer()),
        )
    };
    send().await.unwrap();
    assert!(send().await.is_err());
    assert!(review.after_reply(reply(false)).await.unwrap().is_none());
    let steers = gateway
        .state
        .storage
        .pending_steers(run.session_id, run.thread_id, run.turn_id)
        .await
        .unwrap();
    assert_eq!(steers.len(), 1);
    assert!(steers[0].content.contains(&id_of(&asked[1])) && steers[0].content.contains("yes"));
    owner.release(TurnState::Completed).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn unattended_work_leaves_a_wait_for_the_conversation() {
    let gateway = started().await;
    let run = running(&gateway, false).await;
    use crate::settings::{ChangeMadeBy, apply_settings_change};
    let timer = |minutes| {
        serde_json::json!({"hitl":{"question_minutes":minutes}})
            .as_object()
            .unwrap()
            .clone()
    };
    let caller = RouteCaller::PERSON;
    assert!(
        apply_settings_change(
            &gateway.state,
            caller.config_change(),
            ChangeMadeBy::Person,
            timer(0)
        )
        .await
        .is_err()
    );
    apply_settings_change(
        &gateway.state,
        caller.config_change(),
        ChangeMadeBy::Person,
        timer(5),
    )
    .await
    .unwrap();
    let agent = gateway.agent("change_settings");
    assert!(
        apply_settings_change(
            &gateway.state,
            agent.config_change(),
            ChangeMadeBy::Agent,
            timer(2)
        )
        .await
        .is_err()
    );
    let rows = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        ask(&gateway, &run, vec![question(true)]),
    )
    .await
    .unwrap();
    assert_eq!(
        rows[0].view.deadline.unwrap() - rows[0].view.asked_at,
        chrono::Duration::minutes(5)
    );
    gateway
        .storage
        .update_turn_state(run.turn_id, TurnState::Completed)
        .await
        .unwrap();
    assert_eq!(
        gateway.storage.agent_questions(Scope::Open).await.unwrap(),
        rows
    );
    gateway.state.shutdown_signal.cancel();
}

/// The answer comes after the person has added a place to the schedule. What
/// the run goes on to say reaches only the place it was begun for.
#[tokio::test(flavor = "multi_thread")]
async fn a_late_answer_to_a_schedules_run_replies_only_where_the_run_was_to_report() {
    use crate::channel_gateway::DeliveryTarget;
    use swage_storage::model::{
        NewSchedule, NewScheduleRun, ScheduleCreator, ScheduleKind, ScheduleRunTrigger,
        ScheduleRunUpdate, ScheduleStatus, SessionPolicy, UpdateSchedule,
    };

    let gateway = started().await;
    let run = running(&gateway, false).await;
    let hook = |name: &str| DeliveryTarget::Webhook {
        url: format!("http://127.0.0.1:9001/{name}"),
    };
    let reports_to = |targets: &[DeliveryTarget]| serde_json::json!({ "deliver_to_origin": false, "explicit_targets": targets });
    let schedule = gateway
        .state
        .storage
        .create_schedule(NewSchedule {
            id: Uuid::new_v4(),
            message: "find a place".into(),
            status: ScheduleStatus::Active,
            kind: ScheduleKind::Interval,
            expression: "3600".into(),
            session_policy: SessionPolicy::Continuation {
                session_id: run.session_id,
            },
            creator: ScheduleCreator::User,
            delivery_routing: reports_to(&[hook("first")]),
            gate: None,
            script: None,
            next_run_at: None,
            last_run_at: None,
            limits_handed_on: None,
        })
        .await
        .unwrap();
    let fired = gateway
        .state
        .storage
        .create_schedule_run(NewScheduleRun::pending(
            schedule.id,
            ScheduleRunTrigger::Manual,
            None,
        ))
        .await
        .unwrap();
    gateway
        .state
        .storage
        .update_schedule_run(
            fired.id,
            ScheduleRunUpdate {
                turn_id: Some(run.turn_id),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    let asked = ask(&gateway, &run, vec![question(true)]).await;
    gateway
        .storage
        .update_turn_state(run.turn_id, TurnState::Completed)
        .await
        .unwrap();
    gateway
        .state
        .storage
        .update_schedule(
            schedule.id,
            UpdateSchedule {
                delivery_routing: Some(reports_to(&[hook("first"), hook("added")])),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    // Other work holds the conversation, so the answer stays where it can be
    // looked at.
    gateway
        .state
        .occupy_session(run.session_id, tokio_util::sync::CancellationToken::new())
        .await;
    let _given = respond(
        State(gateway.state.clone()),
        RouteCaller::PERSON,
        Path(asked[0].view.id),
        Json(answer()),
    )
    .await
    .unwrap();

    let queued = gateway
        .state
        .storage
        .list_queued_turn_inputs(run.session_id)
        .await
        .unwrap();
    assert_eq!(queued.len(), 1);
    let replies =
        crate::channel_gateway::reply_targets(&gateway.state, run.session_id, (&queued[0]).into())
            .await
            .unwrap();
    assert_eq!(replies.output, vec![(schedule.id, hook("first"))]);
    gateway.state.shutdown_signal.cancel();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_chat_reply_uses_the_copy_the_person_received_and_cannot_give_permission() {
    use crate::channel_gateway::{DevDmInboundRequest, handle_dev_dm_inbound};
    use swage_protocol::client::agent_question::SuggestedAnswer;
    use swage_storage::{NewChannelLink, TopicStore, store::ChannelLinkStore};

    let gateway = started().await;
    let run = running(&gateway, true).await;
    let owner = gateway
        .state
        .turn_ownership
        .session(run.session_id)
        .claim()
        .await
        .unwrap()
        .start(run.turn_id, Default::default());
    let general = gateway.storage.general_scope().await.unwrap();
    gateway
        .storage
        .upsert_channel_link(NewChannelLink {
            integration: "dev_dm".into(),
            account: "local".into(),
            conversation: "home".into(),
            topic_id: general.id,
            agent_id: gateway.agent_id.clone(),
            session_id: Some(run.session_id),
            home_target: None,
        })
        .await
        .unwrap();
    let permit = gateway
        .ask_for_administrator(run.session_id, "Use administrator rights?".into())
        .await;
    let send = |text: String| {
        handle_dev_dm_inbound(
            &gateway.state,
            DevDmInboundRequest {
                account: "local".into(),
                user_id: "home".into(),
                text,
                routing: Default::default(),
            },
        )
    };
    let wording = QuestionWording {
        question: "Where should we stay?".into(),
        multiple: false,
        suggestions: vec![
            SuggestedAnswer {
                label: "Bath".into(),
                explanation: "Nearby".into(),
            },
            SuggestedAnswer {
                label: "York".into(),
                explanation: "Direct train".into(),
            },
        ],
    };
    let asked = ask(
        &gateway,
        &run,
        vec![Edit::Ask {
            wording: wording.clone(),
            wait: false,
        }],
    )
    .await
    .remove(0);
    let first = &asked.view;
    assert!(
        gateway
            .comes_to(|| async {
                gateway
                    .storage
                    .agent_questions(Scope::One(first.id))
                    .await
                    .unwrap()[0]
                    .chats
                    .iter()
                    .any(|copy| copy.delivered_at.is_some())
            })
            .await
    );
    let deliveries = gateway.state.storage.list_delivery_records().await.unwrap();
    let message = &deliveries
        .iter()
        .find(|d| d.content.contains("York"))
        .unwrap()
        .content;
    let code = message
        .split_whitespace()
        .find(|w| w.starts_with("#q"))
        .unwrap();
    send("yes".into()).await.unwrap();
    assert_eq!(gateway.waiting().await[0].id, permit.id);
    assert!(
        crate::question::in_words::answer(
            &gateway.state,
            run.session_id,
            Some(run.thread_id),
            "yes",
            Some(permit.id)
        )
        .await
        .is_err()
    );
    ask(
        &gateway,
        &run,
        vec![Edit::Revise {
            number: asked.number,
            question: Some("Which month?".into()),
            suggestions: Some(vec![]),
            multiple: None,
            wait: None,
        }],
    )
    .await;
    send(format!("{code} 2")).await.unwrap();
    send(format!("{code} yes")).await.unwrap();
    let result = gateway
        .storage
        .agent_questions(Scope::One(first.id))
        .await
        .unwrap()
        .remove(0);
    assert!(
        matches!(result.view.progress,QuestionProgress::Answered {revision:1,wording:shown,answer:PersonAnswer::Choices {indices},..} if shown == wording && indices == [1])
    );
    assert_eq!(gateway.waiting().await[0].id, permit.id);
    assert_eq!(
        gateway
            .state
            .storage
            .pending_steers(run.session_id, run.thread_id, run.turn_id)
            .await
            .unwrap()
            .len(),
        1
    );
    owner.release(TurnState::Completed).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_promotion_at_the_end_waits_outside_the_call_and_resumes_once() {
    let gateway = started().await;
    let run = running(&gateway, true).await;
    let first = ask(&gateway, &run, vec![question(false), question(false)]).await;
    let review = Review {
        storage: gateway.state.storage.clone(),
    };
    assert!(
        review
            .after_reply(CompletedReply {
                execution: &run,
                round: 2,
                text: "",
                accumulated: "",
                closing_account_due: false,
                closing_account_requested: false
            })
            .await
            .unwrap()
            .is_some()
    );
    let id = first[0].view.id;
    let edited = Edit::Revise {
        number: first[0].number,
        question: Some("Is York close enough?".into()),
        suggestions: None,
        multiple: None,
        wait: Some(true),
    };
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        ask(&gateway, &run, vec![edited]),
    )
    .await
    .unwrap();
    assert!(result[0].view.waiting);
    gateway
        .storage
        .update_turn_state(run.turn_id, TurnState::Completed)
        .await
        .unwrap();
    assert_eq!(
        gateway
            .storage
            .agent_questions(Scope::Open)
            .await
            .unwrap()
            .len(),
        1
    );
    let send = || {
        respond(
            State(gateway.state.clone()),
            RouteCaller::PERSON,
            Path(id),
            Json(RespondToQuestion::Send {
                revision: 2,
                answer: PersonAnswer::Text {
                    text: "the nearest station".into(),
                },
            }),
        )
    };
    send().await.unwrap();
    assert!(send().await.is_err());
    gateway.started_again().await;
    assert!(
        gateway
            .comes_to(|| async { gateway.work_told("the nearest station").await == 1 })
            .await
    );
}

/// Swage stops after a waiting call has taken its answer. The agent has read
/// it only where the call's result is on record; otherwise the answer reaches
/// it when Swage starts again, and either way it does so once.
#[tokio::test(flavor = "multi_thread")]
async fn an_answer_taken_as_swage_stops_is_neither_lost_nor_given_twice() {
    for on_record in [false, true] {
        let gateway = started().await;
        let run = running(&gateway, true).await;
        let owner = gateway
            .state
            .turn_ownership
            .session(gateway.session_id)
            .claim()
            .await
            .unwrap()
            .start(run.turn_id, Default::default());
        let call = gateway
            .storage
            .create_tool_call(NewToolCall {
                execution: None,
                turn_id: run.turn_id,
                agent_id: gateway.agent_id.clone(),
                call_id: "call-1".into(),
                tool: words::TOOL.into(),
                arguments: "{}".into(),
                result: None,
                model_result: None,
                status: None,
                duration_ms: None,
                truncated: false,
                total_bytes: None,
                provider_round: 1,
                display_summary: None,
                position: 0,
                parent_call_id: None,
            })
            .await
            .unwrap()
            .id;
        let state = gateway.state.clone();
        let turn = run.turn_id;
        let asking = tokio::spawn(async move {
            super::ask(&state, turn, Some(call), vec![question(true)])
                .await
                .unwrap()
                .unwrap_or_else(|why| panic!("refused: {why:?}"))
        });
        let open = || async { gateway.storage.agent_questions(Scope::Open).await.unwrap() };
        assert!(
            gateway
                .comes_to(|| async { !open().await.is_empty() })
                .await
        );
        let id = open().await[0].view.id;
        let _answered = respond(
            State(gateway.state.clone()),
            RouteCaller::PERSON,
            Path(id),
            Json(RespondToQuestion::Send {
                revision: 1,
                answer: PersonAnswer::Text {
                    text: "the nearest station".into(),
                },
            }),
        )
        .await
        .unwrap();
        asking.await.unwrap();
        if on_record {
            gateway
                .storage
                .update_tool_call_result(call, "it", "it", "success", 1, false, None, None, None)
                .await
                .unwrap();
        }
        gateway
            .storage
            .update_turn_state(run.turn_id, TurnState::Interrupted)
            .await
            .unwrap();
        owner.release(TurnState::Interrupted).await;
        let given = || gateway.work_told("the nearest station");
        assert_eq!(given().await, 0);
        for _ in 0..2 {
            gateway.started_again().await;
            if on_record {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                assert_eq!(given().await, 0);
            } else {
                assert!(gateway.comes_to(|| async { given().await == 1 }).await);
            }
        }
    }
}
