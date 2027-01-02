use super::*;
use crate::{
    channel_gateway::DeliveryTarget,
    config_change::RouteCaller,
    error::{Json, Path},
    handlers::agent_questions::respond,
    question::fixture::{Fixture, running, started},
};
use axum::extract::State;
use swage_protocol::client::agent_question::{
    PersonAnswer, QuestionProgress, QuestionWording, RespondToQuestion,
};
use swage_storage::{
    NewToolCall, ToolCallStore, TurnState, TurnStore,
    agent_questions::AgentQuestionStore,
    model::{
        NewSchedule, NewScheduleRun, ScheduleCreator, ScheduleKind, ScheduleRunTrigger,
        ScheduleRunUpdate, ScheduleStatus, SessionPolicy, UpdateSchedule,
    },
};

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
        state: gateway.state.clone(),
        experimentation: Default::default(),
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

fn reports_to(targets: &[DeliveryTarget]) -> serde_json::Value {
    serde_json::json!({ "deliver_to_origin": false, "explicit_targets": targets })
}

pub(crate) async fn scheduled_run(
    gateway: &mut Fixture,
    policy: SessionPolicy,
    targets: &[DeliveryTarget],
) -> (Uuid, TurnExecutionContext) {
    use swage_storage::{SessionOrigin, SessionStore, TopicStore};

    let fresh = matches!(policy, SessionPolicy::Fresh { .. });
    let schedule = gateway
        .state
        .storage
        .create_schedule(NewSchedule {
            id: Uuid::new_v4(),
            message: "find a place".into(),
            status: ScheduleStatus::Active,
            kind: ScheduleKind::Interval,
            expression: "3600".into(),
            session_policy: policy,
            creator: ScheduleCreator::User,
            delivery_routing: reports_to(targets),
            gate: None,
            script: None,
            next_run_at: None,
            last_run_at: None,
            limits_handed_on: None,
        })
        .await
        .unwrap();
    if fresh {
        let general = gateway.storage.general_scope().await.unwrap();
        let session = gateway
            .storage
            .create_session(swage_storage::NewSession {
                origin: SessionOrigin::ScheduleRun {
                    schedule_id: schedule.id,
                },
                ..swage_storage::fixtures::new_session(general.id)
            })
            .await
            .unwrap();
        ThreadStore::create(
            gateway.storage.as_ref(),
            swage_storage::model::NewThread {
                session_id: session.id,
                agent_id: session.agent_id,
            },
        )
        .await
        .unwrap();
        gateway.session_id = session.id;
    }
    let run = running(gateway, false).await;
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
                session_id: Some(run.session_id),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    (schedule.id, run)
}

/// The answer comes after the person has added a place to the schedule. What
/// the run goes on to say reaches only the place it was begun for.
#[tokio::test(flavor = "multi_thread")]
async fn a_late_answer_to_a_schedules_run_replies_only_where_the_run_was_to_report() {
    let mut gateway = started().await;
    let policy = SessionPolicy::Continuation {
        session_id: gateway.session_id,
    };
    let hook = |name: &str| DeliveryTarget::Webhook {
        url: format!("http://127.0.0.1:9001/{name}"),
    };
    let (schedule, run) = scheduled_run(&mut gateway, policy, &[hook("first")]).await;
    let asked = ask(&gateway, &run, vec![question(true)]).await;
    gateway
        .storage
        .update_turn_state(run.turn_id, TurnState::Completed)
        .await
        .unwrap();
    change_destinations(&gateway, schedule, &[hook("first"), hook("added")]).await;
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
    assert_eq!(replies.output, vec![(schedule, hook("first"))]);
    gateway.state.shutdown_signal.cancel();
}

async fn link(gateway: &Fixture, chat: &str, session_id: Uuid) -> DeliveryTarget {
    link_with_home(gateway, chat, session_id, None).await
}

async fn link_with_home(
    gateway: &Fixture,
    chat: &str,
    session_id: Uuid,
    home: Option<&DeliveryTarget>,
) -> DeliveryTarget {
    use swage_storage::{NewChannelLink, TopicStore, store::ChannelLinkStore};

    let general = gateway.storage.general_scope().await.unwrap();
    let linked = gateway
        .storage
        .upsert_channel_link(NewChannelLink {
            integration: "dev_dm".into(),
            account: "local".into(),
            conversation: chat.into(),
            topic_id: general.id,
            agent_id: gateway.agent_id.clone(),
            session_id: Some(session_id),
            home_target: home.map(|target| serde_json::json!(target)),
        })
        .await
        .unwrap();
    crate::channel_gateway::origin_of_link(&linked)
        .unwrap()
        .home_target()
}

pub(crate) async fn change_destinations(
    gateway: &Fixture,
    schedule: Uuid,
    targets: &[DeliveryTarget],
) {
    gateway
        .state
        .storage
        .update_schedule(
            schedule,
            UpdateSchedule {
                delivery_routing: Some(reports_to(targets)),
                ..Default::default()
            },
        )
        .await
        .unwrap();
}

async fn prune_run(gateway: &Fixture, turn: Uuid) {
    // The run can drop out of history while the question still waits.
    let fired = gateway
        .state
        .storage
        .schedule_runs_of_turn(turn)
        .await
        .unwrap()
        .remove(0);
    gateway
        .state
        .storage
        .update_schedule_run(
            fired.id,
            ScheduleRunUpdate {
                state: Some(swage_storage::ScheduleRunState::CompletedEmpty),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(
        gateway
            .state
            .storage
            .prune_schedule_runs(
                chrono::Utc::now() + chrono::Duration::days(1),
                std::time::Duration::ZERO,
                0
            )
            .await
            .unwrap(),
        1
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_expiry_found_at_startup_still_uses_the_pruned_runs_reporting_link() {
    use crate::channel_gateway::reply_targets;
    use swage_storage::TopicStore;
    let mut gateway = started().await;
    let reporting_session = gateway.session_id;
    let reports = link(&gateway, "reports", reporting_session).await;
    let policy = SessionPolicy::Fresh {
        topic_id: Some(gateway.storage.general_scope().await.unwrap().id),
        agent_id: gateway.agent_id.clone(),
    };
    let unlinked = DeliveryTarget::Channel {
        integration: crate::channel_gateway::ExternalChannelIntegration::DevDm,
        account: "local".into(),
        conversation: "newsletter".into(),
    };
    let (schedule, run) =
        scheduled_run(&mut gateway, policy, &[reports.clone(), unlinked.clone()]).await;
    let state = &gateway.state;
    ask(&gateway, &run, vec![question(true)]).await;
    state.drain_sends().await;
    state
        .storage
        .update_turn_state(run.turn_id, TurnState::Completed)
        .await
        .unwrap();
    prune_run(&gateway, run.turn_id).await;
    state
        .occupy_session(run.session_id, Default::default())
        .await;
    // Move the saved deadline into the past, as if the gateway were down
    // when the minute elapsed.
    gateway
        .storage
        .with_conn(|db| {
            db.execute(
                "UPDATE agent_questions SET record=json_set(record, '$.view.deadline', ?1)",
                [(chrono::Utc::now() - chrono::Duration::minutes(1)).to_rfc3339()],
            )
        })
        .await
        .unwrap();
    super::restore(state).await.unwrap();
    let queue = || state.storage.list_queued_turn_inputs(run.session_id);
    assert!(
        gateway
            .comes_to(|| async { !queue().await.unwrap().is_empty() })
            .await
    );
    let queued = queue().await.unwrap();
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].origin, MessageOrigin::Platform);
    let resolve = async || {
        reply_targets(state, run.session_id, (&queued[0]).into())
            .await
            .unwrap()
    };
    let destinations = resolve().await;
    assert_eq!(
        destinations.output,
        vec![(schedule, reports), (schedule, unlinked.clone())]
    );
    assert!(destinations.replied.is_empty());
    link(&gateway, "reports", run.session_id).await;
    let after_move = resolve().await;
    assert_eq!(after_move.output, vec![(schedule, unlinked)]);
    assert!(!after_move.withheld_output.is_empty());
}

async fn scheduled_question(fresh: bool) {
    use crate::channel_gateway::{DevDmInboundRequest, handle_dev_dm_inbound};
    use swage_storage::{SessionStore, TopicStore};

    let mut gateway = started().await;
    let general = gateway.storage.general_scope().await.unwrap();
    let other = gateway
        .storage
        .create_session(swage_storage::fixtures::new_session(general.id))
        .await
        .unwrap();
    let conversation = link(&gateway, "conversation", gateway.session_id).await;
    let removed = link(&gateway, "removed", other.id).await;
    let reports = link(&gateway, "reports", other.id).await;
    let policy = if fresh {
        SessionPolicy::Fresh {
            topic_id: Some(general.id),
            agent_id: gateway.agent_id.clone(),
        }
    } else {
        SessionPolicy::Continuation {
            session_id: gateway.session_id,
        }
    };
    let (schedule, run) = scheduled_run(&mut gateway, policy, &[removed, reports.clone()]).await;
    // One place was withdrawn and a new one added while the run was working.
    change_destinations(&gateway, schedule, &[reports.clone(), conversation.clone()]).await;

    let asked = ask(&gateway, &run, vec![question(true)]).await;
    assert!(
        gateway
            .comes_to(|| async {
                gateway
                    .storage
                    .agent_questions(Scope::One(asked[0].view.id))
                    .await
                    .unwrap()[0]
                    .chats
                    .iter()
                    .any(|copy| copy.delivered_at.is_some())
            })
            .await
    );
    let deliveries = gateway.state.storage.list_delivery_records().await.unwrap();
    assert_eq!(deliveries.len(), 1);
    assert_eq!(deliveries[0].target, serde_json::json!(reports));
    let code = deliveries[0]
        .content
        .split_whitespace()
        .find(|w| w.starts_with("#q"))
        .unwrap();
    gateway
        .storage
        .update_turn_state(run.turn_id, TurnState::Completed)
        .await
        .unwrap();
    gateway
        .state
        .occupy_session(run.session_id, Default::default())
        .await;
    let send = |name: &str| {
        handle_dev_dm_inbound(
            &gateway.state,
            DevDmInboundRequest {
                account: "local".into(),
                user_id: name.into(),
                text: if fresh {
                    format!("[{code}]: Bristol")
                } else {
                    format!("{code} Bristol")
                },
                routing: Default::default(),
            },
        )
    };
    send("conversation").await.unwrap();
    if !fresh {
        assert!(gateway.storage.delete_session(other.id).await.unwrap());
    }
    prune_run(&gateway, run.turn_id).await;
    super::restore(&gateway.state).await.unwrap();
    // A delivered copy alone cannot answer once its chat has been removed.
    change_destinations(&gateway, schedule, &[conversation]).await;
    send("reports").await.unwrap();
    assert_eq!(
        gateway
            .storage
            .agent_questions(Scope::Open)
            .await
            .unwrap()
            .len(),
        1
    );
    change_destinations(&gateway, schedule, std::slice::from_ref(&reports)).await;
    let reporting = send("reports").await.unwrap().session_id;
    assert_eq!(reporting == other.id, fresh);
    assert_ne!(reporting, run.session_id);
    let queued = gateway
        .state
        .storage
        .list_queued_turn_inputs(run.session_id)
        .await
        .unwrap();
    assert_eq!(queued.len(), 1);
    assert!(queued[0].content.contains("Bristol"));
    assert!(
        gateway
            .state
            .storage
            .list_queued_turn_inputs(reporting)
            .await
            .unwrap()
            .is_empty()
    );
    let replies =
        crate::channel_gateway::reply_targets(&gateway.state, run.session_id, (&queued[0]).into())
            .await
            .unwrap();
    assert_eq!(replies.output, vec![(schedule, reports)]);
    assert!(
        replies
            .replied
            .iter()
            .all(|target| !matches!(target, DeliveryTarget::Channel { .. }))
    );
    link(&gateway, "reports", run.session_id).await;
    let after_move =
        crate::channel_gateway::reply_targets(&gateway.state, run.session_id, (&queued[0]).into())
            .await
            .unwrap();
    assert!(after_move.output.is_empty());
    assert!(after_move.replied.is_empty());
    gateway.state.shutdown_signal.cancel();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_fresh_scheduled_question_can_be_answered_from_its_reporting_chat() {
    scheduled_question(true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_continuation_scheduled_question_goes_only_to_the_runs_reporting_chat() {
    scheduled_question(false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_chat_reply_uses_the_copy_the_person_received_and_cannot_give_permission() {
    use crate::channel_gateway::{DevDmInboundRequest, handle_dev_dm_inbound};
    use swage_protocol::client::agent_question::SuggestedAnswer;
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
    link(&gateway, "home", run.session_id).await;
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
        state: gateway.state.clone(),
        experimentation: Default::default(),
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
/// The record of a call of `turn` that asks, before it has a result.
async fn recorded_call(gateway: &Fixture, turn: Uuid) -> Uuid {
    let call = gateway.storage.create_tool_call(NewToolCall {
        execution: None,
        turn_id: turn,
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
    });
    call.await.unwrap().id
}

/// What the person's answers have waiting for the agent at work on `run`.
async fn steers(gateway: &Fixture, run: &TurnExecutionContext) -> Vec<String> {
    let storage = &gateway.state.storage;
    let steers = storage.pending_steers(run.session_id, run.thread_id, run.turn_id);
    let steers = steers.await.unwrap();
    steers.into_iter().map(|steer| steer.content).collect()
}

async fn reply_to(gateway: &Fixture, question: Uuid, text: &str) {
    let send = RespondToQuestion::Send {
        revision: 1,
        answer: PersonAnswer::Text { text: text.into() },
    };
    let _answered = respond(
        State(gateway.state.clone()),
        RouteCaller::PERSON,
        Path(question),
        Json(send),
    )
    .await
    .unwrap();
}

/// The time the person set for the open question has passed.
async fn time_passes(gateway: &Fixture) {
    gateway
        .storage
        .with_conn(|conn| {
            conn.execute(
                "UPDATE agent_questions
                 SET record = json_set(record, '$.view.deadline', '2020-01-01T00:00:00Z')",
                [],
            )
        })
        .await
        .unwrap();
}

/// The call that stays for two answers is taken back, or fails, once it has
/// the first. The agent never saw that call's result.
#[tokio::test(flavor = "multi_thread")]
async fn a_call_that_goes_away_with_one_of_two_answers_leaves_both_to_reach_the_agent() {
    for status in ["cancelled", "error"] {
        let gateway = started().await;
        let run = running(&gateway, true).await;
        let ownership = gateway.state.turn_ownership.session(gateway.session_id);
        let claim = ownership.claim().await.unwrap();
        let owner = claim.start(run.turn_id, Default::default());
        let call = recorded_call(&gateway, run.turn_id).await;
        let state = gateway.state.clone();
        let turn = run.turn_id;
        let asking = tokio::spawn(async move {
            let both = vec![question(true), question(true)];
            let _ = super::ask(&state, turn, Some(call), both).await;
        });
        let asked = || async { gateway.storage.agent_questions(Scope::Turn(turn)).await };
        assert!(
            gateway
                .comes_to(|| async { asked().await.unwrap().len() == 2 })
                .await
        );
        let rows = asked().await.unwrap();
        reply_to(&gateway, rows[0].view.id, "the nearest station").await;
        assert!(
            gateway
                .comes_to(|| async {
                    let rows = asked().await.unwrap();
                    rows[0].arrivals.iter().any(|it| it.taken_by.is_some())
                })
                .await
        );
        assert!(steers(&gateway, &run).await.is_empty());
        asking.abort();
        gateway
            .storage
            .update_tool_call_result(call, "", "", status, 1, false, None, None, None)
            .await
            .unwrap();
        let first = || async { steers(&gateway, &run).await.len() == 1 };
        assert!(gateway.comes_to(first).await);
        assert!(steers(&gateway, &run).await[0].contains("the nearest station"));
        // Nothing stays for the second any more, so its answer is a message.
        assert!(
            gateway
                .comes_to(|| async { !asked().await.unwrap()[1].view.waiting })
                .await
        );
        reply_to(&gateway, rows[1].view.id, "by train").await;
        let both = || async { steers(&gateway, &run).await.len() == 2 };
        assert!(gateway.comes_to(both).await);
        assert!(steers(&gateway, &run).await[1].contains("by train"));
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(steers(&gateway, &run).await.len(), 2);
        owner.release(TurnState::Completed).await;
    }
}

/// The question is closed once the answer is saved, so the person cannot send
/// it again. It reaches the agent without a restart all the same.
#[tokio::test(flavor = "multi_thread")]
async fn a_saved_answer_reaches_the_agent_after_a_store_failure_or_the_page_closing() {
    for page_closes in [false, true] {
        let gateway = started().await;
        let run = running(&gateway, false).await;
        let asked = ask(&gateway, &run, vec![question(true)]).await;
        gateway
            .storage
            .update_turn_state(run.turn_id, TurnState::Completed)
            .await
            .unwrap();
        gateway
            .state
            .occupy_session(run.session_id, Default::default())
            .await;
        let rename = async |from: &str, to: &str| {
            let sql = format!("ALTER TABLE {from} RENAME TO {to}");
            let renamed = gateway
                .storage
                .with_conn(move |conn| conn.execute(&sql, []));
            renamed.await.unwrap();
        };
        let id = asked[0].view.id;
        if page_closes {
            let mut request = Box::pin(respond(
                State(gateway.state.clone()),
                RouteCaller::PERSON,
                Path(id),
                Json(answer()),
            ));
            // The request is dropped at the first moment the answer is saved.
            loop {
                let _ = futures::poll!(&mut request);
                let rows = gateway.storage.agent_questions(Scope::One(id)).await;
                if !rows.unwrap()[0].open() {
                    break;
                }
            }
            drop(request);
        } else {
            rename("turn_queue", "out_of_reach").await;
            reply_to(&gateway, id, "yes").await;
            rename("out_of_reach", "turn_queue").await;
        }
        let queued = || async {
            let queued = gateway
                .state
                .storage
                .list_queued_turn_inputs(run.session_id);
            queued.await.unwrap()
        };
        assert!(
            gateway
                .comes_to(|| async { queued().await.len() == 1 })
                .await
        );
        assert!(queued().await[0].content.contains("yes"));
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(queued().await.len(), 1);
    }
}

/// The person's time limit passes while the agent is at work on something
/// else. As it comes to its end it hears once of each question that has no
/// answer by then, and no other turn starts to say so.
#[tokio::test(flavor = "multi_thread")]
async fn an_agent_at_work_accounts_for_a_time_limit_before_it_finishes() {
    for late_answer in [false, true] {
        let gateway = started().await;
        gateway
            .state
            .runtime_config
            .write()
            .unwrap()
            .runtime
            .hitl
            .question_minutes = Some(5);
        let run = running(&gateway, false).await;
        let ownership = gateway.state.turn_ownership.session(gateway.session_id);
        let claim = ownership.claim().await.unwrap();
        let owner = claim.start(run.turn_id, Default::default());
        let asked = ask(&gateway, &run, vec![question(true), question(true)]).await;
        time_passes(&gateway).await;
        crate::service::announce_session_updated(&gateway.state.broadcast, run.session_id);
        let id = asked[0].view.id;
        let passed = || async {
            let rows = gateway.storage.agent_questions(Scope::One(id)).await;
            rows.unwrap()[0].view.timed_out
        };
        assert!(gateway.comes_to(passed).await);
        if late_answer {
            reply_to(&gateway, id, "the nearest station").await;
            // Nobody attends this run, so an answer comes after it.
            let queued = gateway
                .state
                .storage
                .list_queued_turn_inputs(run.session_id);
            let [answer] = queued.await.unwrap().try_into().unwrap();
            assert!(answer.content.contains("the nearest station"));
        }
        let review = Review {
            state: gateway.state.clone(),
            experimentation: Default::default(),
        };
        let reply = || CompletedReply {
            execution: &run,
            round: 2,
            text: "",
            accumulated: "",
            closing_account_due: false,
            closing_account_requested: true,
        };
        let told = review.after_reply(reply()).await.unwrap().unwrap();
        for (question, answered) in asked.iter().zip([late_answer, false]) {
            let named = format!("{}:", super::id_of(question));
            assert_eq!(told.prompt.contains(&named), !answered);
        }
        assert!(told.text == ReplyText::Stream);
        assert!(review.after_reply(reply()).await.unwrap().is_none());
        gateway
            .storage
            .update_turn_state(run.turn_id, TurnState::Completed)
            .await
            .unwrap();
        super::deliver_owed(&gateway.state, run.turn_id).await;
        let queued = gateway
            .state
            .storage
            .list_queued_turn_inputs(run.session_id);
        assert_eq!(queued.await.unwrap().len(), usize::from(late_answer));
        owner.release(TurnState::Completed).await;
    }
}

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
        let call = recorded_call(&gateway, run.turn_id).await;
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

/// Answer the first question of `turn` in another window.
pub(crate) async fn answer_question(gateway: &Fixture, turn: Uuid, text: &str) {
    let rows = gateway.storage.agent_questions(Scope::Turn(turn)).await;
    let row = rows.unwrap().remove(0);
    let answer = RespondToQuestion::Send {
        revision: row.view.revision,
        answer: PersonAnswer::Text { text: text.into() },
    };
    let _answered = respond(
        State(gateway.state.clone()),
        RouteCaller::PERSON,
        Path(row.view.id),
        Json(answer),
    )
    .await
    .unwrap();
}

pub(crate) async fn answer_in_browser(
    gateway: &Fixture,
    run: &TurnExecutionContext,
) -> swage_storage::QueuedTurnInput {
    let state = &gateway.state;
    let asked = ask(gateway, run, vec![question(true)]).await;
    state.drain_sends().await;
    gateway
        .storage
        .update_turn_state(run.turn_id, TurnState::Completed)
        .await
        .unwrap();
    state
        .occupy_session(run.session_id, Default::default())
        .await;
    let _answered = respond(
        State(state.clone()),
        RouteCaller::PERSON,
        Path(asked[0].view.id),
        Json(answer()),
    )
    .await
    .unwrap();
    let queued = state
        .storage
        .list_queued_turn_inputs(run.session_id)
        .await
        .unwrap();
    assert_eq!(queued.len(), 1);
    queued.into_iter().next().unwrap()
}

/// Taking the queue entry records the outstanding reply, including for
/// a schedule with no direct chat message behind it.
pub(crate) async fn finish_answer(gateway: &Fixture, report: &str) {
    let state = &gateway.state;
    let store = state.storage.as_ref();
    let id = admit_answer(gateway).await;
    store.update_response(id, report).await.unwrap();
    store
        .update_turn_state(id, TurnState::Completed)
        .await
        .unwrap();
    let turn = store.get_turn(id).await.unwrap().unwrap();
    let accounts = store.turn_input_accounts(id).await.unwrap();
    Box::pin(crate::turn_queue::settle_inputs(
        state,
        gateway.session_id,
        &turn,
        accounts,
        None,
    ))
    .await
    .unwrap();
}

/// Shutdown ends the turn that took the answer up.
pub(crate) async fn shut_down_answer(gateway: &Fixture) {
    use swage_storage::model::TurnEnding;
    let ending = TurnEnding::ShutDown(crate::shutdown::TURN_SHUTDOWN_REASON.into());
    end_answer(gateway, ending).await;
}

/// The turn that took the answer up ends as `ending`, without a reply.
pub(crate) async fn end_answer(gateway: &Fixture, ending: swage_storage::model::TurnEnding) {
    let state = &gateway.state;
    let store = state.storage.as_ref();
    let id = admit_answer(gateway).await;
    let turn = store.get_turn(id).await.unwrap().unwrap();
    store
        .end_turn(turn.thread_id, id, None, Vec::new(), ending)
        .await
        .unwrap();
    let turn = store.get_turn(id).await.unwrap().unwrap();
    let accounts = store.turn_input_accounts(id).await.unwrap();
    Box::pin(crate::turn_queue::settle_inputs(
        state,
        gateway.session_id,
        &turn,
        accounts,
        None,
    ))
    .await
    .unwrap();
}

async fn admit_answer(gateway: &Fixture) -> Uuid {
    let store = gateway.state.storage.as_ref();
    let batch = store
        .drain_queued_turn_inputs(gateway.session_id, &gateway.agent_id)
        .await
        .unwrap()
        .unwrap();
    let admitted = batch
        .messages
        .into_iter()
        .map(|m| (m.id, m.content))
        .collect();
    let id = batch.turn.id;
    store
        .settle_queued_input(id, swage_storage::QueuedInputAdmission::Admitted(admitted))
        .await
        .unwrap();
    id
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_pause_keeps_the_original_reporting_links_after_history_is_cleared() {
    use crate::resumption::{Answered, schedule_routing_of, schedules_of, take_up};
    use swage_storage::TopicStore;

    for pause in ["approval", "login_request", "helper", "question"] {
        let mut gateway = started().await;
        let mut targets = Vec::new();
        for chat in ["kept", "removed", "moved"] {
            targets.push(link(&gateway, chat, gateway.session_id).await);
        }
        let policy = SessionPolicy::Fresh {
            topic_id: Some(gateway.storage.general_scope().await.unwrap().id),
            agent_id: gateway.agent_id.clone(),
        };
        let (_, run) = scheduled_run(&mut gateway, policy, &targets).await;
        let state = &gateway.state;
        answer_in_browser(&gateway, &run).await;
        prune_run(&gateway, run.turn_id).await;
        let turn = admit_answer(&gateway).await;
        let session = run.session_id;
        let move_chats = async || {
            assert!(
                state
                    .storage
                    .delete_channel_link("dev_dm", "local", "removed")
                    .await
                    .unwrap()
            );
            link(&gateway, "moved", session).await;
        };
        match pause {
            "helper" => {
                state
                    .storage
                    .update_turn_state(turn, TurnState::Delegating)
                    .await
                    .unwrap();
                Box::pin(crate::shutdown::recover_orphaned_turns_at_startup(state))
                    .await
                    .unwrap();
                move_chats().await;
            }
            "question" => {
                move_chats().await;
                let next = TurnExecutionContext {
                    turn_id: turn,
                    ..run
                };
                let asked = ask(&gateway, &next, vec![question(true)]).await;
                state.drain_sends().await;
                let sent = state.storage.list_delivery_records().await.unwrap();
                let recipients: Vec<_> = sent
                    .iter()
                    .filter(|r| r.turn_id == Some(turn))
                    .map(|r| &r.target)
                    .collect();
                assert_eq!(recipients, [&serde_json::json!(targets[0])]);
                state
                    .storage
                    .update_turn_state(turn, TurnState::Completed)
                    .await
                    .unwrap();
                let _given = respond(
                    State(state.clone()),
                    RouteCaller::PERSON,
                    Path(asked[0].view.id),
                    Json(answer()),
                )
                .await
                .unwrap();
            }
            kind => {
                let schedules = schedules_of(state, session, Some(turn)).await.unwrap();
                let routing = schedule_routing_of(state, session, Some(turn))
                    .await
                    .unwrap();
                state
                    .storage
                    .update_turn_state(turn, TurnState::Completed)
                    .await
                    .unwrap();
                take_up(
                    state,
                    session,
                    Answered {
                        kind,
                        id: Uuid::new_v4(),
                        asked_in: Some(turn),
                        schedules: &schedules,
                        schedule_routing: Some(&routing),
                        asked_at: Vec::new(),
                        answered_from: None,
                        word: "Done.",
                        shown: None,
                    },
                )
                .await
                .unwrap();
                move_chats().await;
            }
        }
        finish_answer(&gateway, "The final report").await;
        let sent = state.storage.list_delivery_records().await.unwrap();
        let reports: Vec<_> = sent
            .iter()
            .filter(|r| r.content == "The final report")
            .map(|r| &r.target)
            .collect();
        assert_eq!(reports, [&serde_json::json!(targets[0])], "{pause}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_browser_answer_cannot_send_a_prepared_reply_to_a_chat_unlinked_before_restart() {
    use crate::channel_gateway::{
        DeliveryRoutingRequest, ExternalChannelIntegration, OutstandingReplies, ReplyChat,
        ReplyDestination, reply_targets, stored_destinations,
    };
    use std::sync::atomic::Ordering;

    let gateway = started().await;
    let state = &gateway.state;
    let channel = |name: &str| DeliveryTarget::Channel {
        integration: ExternalChannelIntegration::DevDm,
        account: "local".into(),
        conversation: name.into(),
    };
    let desk = channel("desk");
    let chat = link_with_home(&gateway, "home", gateway.session_id, Some(&desk)).await;
    let named = [channel("archive"), channel("team"), channel("reports")];
    let copy = channel("copy");
    let office = link_with_home(&gateway, "office", gateway.session_id, Some(&copy)).await;
    let shared = channel("shared");
    for name in ["first", "second"] {
        link_with_home(&gateway, name, gateway.session_id, Some(&shared)).await;
    }
    let previous = channel("previous");
    let mobile = link_with_home(&gateway, "mobile", gateway.session_id, Some(&previous)).await;
    let destinations = stored_destinations(&[
        ReplyDestination::Named(named[0].clone()),
        ReplyDestination::Chat(ReplyChat {
            chat: swage_storage::PendingChannelOrigin {
                integration: "dev_dm".into(),
                account: "local".into(),
                conversation: "home".into(),
            },
            linked: true,
            routing: DeliveryRoutingRequest {
                home_target: Some(named[1].clone()),
                explicit_targets: vec![named[2].clone()],
                ..Default::default()
            },
        }),
    ])
    .unwrap();
    let run =
        crate::question::fixture::running_with_destinations(&gateway, false, destinations).await;
    let queued = answer_in_browser(&gateway, &run).await;
    let resolve = async || {
        reply_targets(state, run.session_id, (&queued).into())
            .await
            .unwrap()
    };
    let targets = resolve().await;
    assert!(targets.replied.contains(&chat));
    assert!(targets.replied.contains(&desk));
    assert!(named.iter().all(|target| targets.replied.contains(target)));
    state.turn_shutdown_started.store(true, Ordering::Release);
    finish_answer(&gateway, "Here is the itinerary").await;
    assert!(
        state
            .storage
            .pending_chat_deliveries()
            .await
            .unwrap()
            .iter()
            .any(|item| item.target.as_ref() == Some(&chat))
    );
    assert!(
        state
            .storage
            .delete_channel_link("dev_dm", "local", "home")
            .await
            .unwrap()
    );
    let unlinked = resolve().await.replied;
    assert!(!unlinked.contains(&chat));
    assert!(!unlinked.contains(&desk));
    assert!(named.iter().all(|target| unlinked.contains(target)));
    link_with_home(&gateway, "home", run.session_id, Some(&channel("other"))).await;
    assert_eq!(resolve().await.replied, unlinked);
    assert!(
        state
            .storage
            .delete_channel_link("dev_dm", "local", "first")
            .await
            .unwrap()
    );
    // Only the home address changes on this link.
    link_with_home(
        &gateway,
        "mobile",
        run.session_id,
        Some(&channel("replacement")),
    )
    .await;
    state.turn_shutdown_started.store(false, Ordering::Release);
    OutstandingReplies::read(state)
        .await
        .unwrap()
        .deliver(state)
        .await;
    let log = state.storage.list_delivery_records().await.unwrap();
    let status = |target: &DeliveryTarget| {
        log.iter()
            .find(|r| r.content == "Here is the itinerary" && r.target == serde_json::json!(target))
            .unwrap()
            .status
            .as_str()
    };
    assert_eq!(status(&chat), "failed");
    assert_eq!(status(&desk), "failed");
    assert_eq!(status(&previous), "failed");
    // The development channel records a no-op for authorised deliveries.
    assert_eq!(
        log.iter()
            .filter(|r| r.target == serde_json::json!(shared))
            .count(),
        1
    );
    for target in named.into_iter().chain([office, copy, mobile, shared]) {
        assert_eq!(status(&target), "not_sent", "{target:?}");
    }
    assert!(
        state
            .storage
            .pending_chat_deliveries()
            .await
            .unwrap()
            .is_empty()
    );
}
