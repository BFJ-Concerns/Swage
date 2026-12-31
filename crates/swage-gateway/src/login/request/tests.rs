//! A login asked for in a conversation, entered in a box of its own and heard
//! of by the agent, whose words never have its value.

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

use super::*;
use crate::test_support::make_state_with_session;
use swage_storage::MessageOrigin;
use swage_storage::fixtures::FIXTURE_AGENT_ID as ASKER;

const VALUE: &str = "a-stored-password-51c2";

fn mail(session_id: Uuid) -> NewLoginRequest {
    NewLoginRequest {
        session_id,
        turn_id: None,
        agent_id: ASKER.into(),
        name: "mail".into(),
        purpose: "fetching your mail".into(),
        material_kind: "password".into(),
        username: Some("ada@example.org".into()),
        site: None,
        schedule_ids: Vec::new(),
        schedule_routing: Vec::new(),
    }
}

async fn call(state: &AppState, method: &str, uri: &str, body: Value) -> (StatusCode, Value) {
    let request = Request::builder().method(method).uri(uri);
    let request = if body.is_null() {
        request.body(Body::empty())
    } else {
        request
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
    };
    let response = crate::server::build_router(state.clone())
        .oneshot(request.unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// What the conversation is told, in order. Its session is held by a turn, so
/// what it is told waits.
async fn told(state: &AppState, session_id: Uuid) -> Vec<String> {
    state
        .storage
        .list_queued_turn_inputs(session_id)
        .await
        .unwrap()
        .into_iter()
        .map(|queued| {
            assert_eq!(queued.origin, MessageOrigin::Platform);
            queued.content
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_login_entered_for_a_request_is_kept_for_its_agent_and_the_conversation_is_told() {
    let _env = crate::secret::tests::with_secret_env().await;
    let (state, session_id) = make_state_with_session(Vec::new()).await;
    state
        .occupy_session(session_id, CancellationToken::new())
        .await;
    let request = ask(&state, mail(session_id)).await.unwrap();
    let again = ask(&state, mail(session_id)).await.unwrap();
    assert_eq!(again.id, request.id, "asked twice, it is one request");

    let uri = format!("/api/login-requests?session_id={session_id}");
    let (status, listed) = call(&state, "GET", &uri, Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(listed["requests"][0]["purpose"], "fetching your mail");

    // The person gives it another name and keeps it from other agents.
    let entered = json!({
        "name": "work mail",
        "value": VALUE,
        "material_kind": "password",
        "details": { "agents": ["diary"], "username": "ada@example.org" },
    });
    let uri = format!("/api/login-requests/{}/store", request.id);
    let (status, settled) = call(&state, "POST", &uri, entered.clone()).await;
    assert_eq!(status, StatusCode::OK, "{settled}");
    assert_eq!(settled["state"], "stored");
    assert!(!settled.to_string().contains(VALUE));

    let logins = state.secret_manager.usable_logins().await.unwrap();
    assert_eq!(logins.len(), 1);
    assert_eq!(logins[0].name, "work mail");
    assert_eq!(
        logins[0].details.agents.as_deref(),
        Some(&["diary".to_owned(), ASKER.to_owned()][..]),
        "the agent that asked may use it"
    );
    let heard = told(&state, session_id).await;
    assert_eq!(heard.len(), 1, "{heard:?}");
    assert!(heard[0].contains("login:work mail"), "{heard:?}");
    assert!(!heard[0].contains(VALUE));

    let (status, refused) = call(&state, "POST", &uri, entered).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
    assert_eq!(state.secret_manager.usable_logins().await.unwrap().len(), 1);
    let events = state.storage.list_audit_events().await.unwrap();
    assert!(!serde_json::to_string(&events).unwrap().contains(VALUE));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_can_be_declined_and_is_met_by_a_login_stored_in_settings() {
    let _env = crate::secret::tests::with_secret_env().await;
    let (state, session_id) = make_state_with_session(Vec::new()).await;
    state
        .occupy_session(session_id, CancellationToken::new())
        .await;
    let mut bank = mail(session_id);
    bank.name = "bank".into();
    let bank = ask(&state, bank).await.unwrap();
    ask(&state, mail(session_id)).await.unwrap();

    let uri = format!("/api/login-requests/{}/decline", bank.id);
    let (status, declined) = call(&state, "POST", &uri, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{declined}");
    assert_eq!(declined["state"], "declined");

    let created = json!({
        "name": "Mail",
        "material_kind": "password",
        "owner_kind": "operator",
        "backend_kind": "managed",
        "scope_kind": "global",
        "scope_id": null,
        "value": VALUE,
        "external_reference": null,
    });
    let (status, created) = call(&state, "POST", "/api/secrets", created).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert!(
        state
            .storage
            .waiting_login_requests(None)
            .await
            .unwrap()
            .is_empty()
    );
    let heard = told(&state, session_id).await;
    assert_eq!(heard.len(), 2, "{heard:?}");
    assert!(heard[0].contains("chose not to give you"), "{heard:?}");
    assert!(heard[1].contains("login:Mail"), "{heard:?}");

    // What is stored is not asked for again.
    let refused = ask(&state, mail(session_id)).await.unwrap_err();
    let refused = refused.to_string();
    assert!(refused.contains("already stored"), "{refused}");
}

async fn stored(state: &AppState, name: &str, details: Value) -> Value {
    let request = json!({
        "name": name,
        "material_kind": "password",
        "owner_kind": "operator",
        "backend_kind": "managed",
        "scope_kind": "global",
        "scope_id": null,
        "value": VALUE,
        "external_reference": null,
        "details": details,
    });
    let (status, created) = call(state, "POST", "/api/secrets", request).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    created
}

async fn waiting_with(state: &AppState) -> Value {
    let (status, listed) = call(state, "GET", "/api/login-requests", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    listed["requests"].clone()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_login_that_leaves_the_asking_agent_out_settles_nothing_until_the_person_lets_it_in() {
    let _env = crate::secret::tests::with_secret_env().await;
    let (state, session_id) = make_state_with_session(Vec::new()).await;
    state
        .occupy_session(session_id, CancellationToken::new())
        .await;
    let first = ask(&state, mail(session_id)).await.unwrap();
    // The person stores one of that name for another agent alone, in Settings.
    let login = stored(&state, "Mail", json!({ "agents": ["diary"] })).await;
    let waiting = waiting_with(&state).await;
    assert_eq!(waiting[0]["id"], first.id.to_string());
    assert_eq!(waiting[0]["already_stored"]["id"], login["id"]);
    assert!(told(&state, session_id).await.is_empty());

    // Asked again, the agent learns no more than it did the first time.
    assert_eq!(ask(&state, mail(session_id)).await.unwrap().id, first.id);

    let uri = format!("/api/login-requests/{}/allow", first.id);
    let other = json!({ "secret_id": Uuid::new_v4() });
    let (status, refused) = call(&state, "POST", &uri, other).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");

    let shown = json!({ "secret_id": login["id"] });
    let (status, settled) = call(&state, "POST", &uri, shown).await;
    assert_eq!(status, StatusCode::OK, "{settled}");
    assert_eq!(settled["state"], "stored");
    assert_eq!(settled["secret_id"], login["id"]);
    let kept = state.secret_manager.usable_logins().await.unwrap();
    assert_eq!(kept.len(), 1, "no second login was made");
    assert_eq!(
        kept[0].details.agents.as_deref(),
        Some(&["diary".to_owned(), ASKER.to_owned()][..])
    );
    let heard = told(&state, session_id).await;
    assert_eq!(heard.len(), 1, "{heard:?}");
    assert!(heard[0].contains("login:Mail"), "{heard:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_is_met_when_a_login_is_opened_to_its_agent_or_restored() {
    let _env = crate::secret::tests::with_secret_env().await;
    let (state, session_id) = make_state_with_session(Vec::new()).await;
    state
        .occupy_session(session_id, CancellationToken::new())
        .await;
    let login = stored(&state, "mail", json!({ "agents": [] })).await;
    ask(&state, mail(session_id)).await.unwrap();
    let uri = format!("/api/secrets/{}/details", login["id"].as_str().unwrap());
    let open = json!({ "name": "mail", "details": { "agents": null } });
    let (status, changed) = call(&state, "PUT", &uri, open).await;
    assert_eq!(status, StatusCode::OK, "{changed}");
    assert_eq!(told(&state, session_id).await.len(), 1);

    let bank = stored(&state, "bank", json!({ "agents": ["diary"] })).await;
    let mut wanted = mail(session_id);
    wanted.name = "bank".into();
    ask(&state, wanted.clone()).await.unwrap();
    let uri = format!("/api/secrets/{}", bank["id"].as_str().unwrap());
    for (method, uri, body) in [
        ("POST", format!("{uri}/revoke"), Value::Null),
        (
            "PUT",
            format!("{uri}/details"),
            json!({ "name": "bank", "details": {} }),
        ),
    ] {
        let (status, changed) = call(&state, method, &uri, body).await;
        assert_eq!(status, StatusCode::OK, "{changed}");
        assert_eq!(told(&state, session_id).await.len(), 1, "still revoked");
    }
    // An agent that asks for a login that is stored and revoked is told so.
    wanted.agent_id = "diary".into();
    let refused = ask(&state, wanted).await.unwrap_err().to_string();
    assert!(refused.contains("cannot be used"), "{refused}");
    let (status, restored) = call(&state, "POST", &format!("{uri}/restore"), Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{restored}");
    assert_eq!(told(&state, session_id).await.len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn what_a_helper_asks_for_is_heard_of_by_the_conversation_that_set_it_to_work() {
    let _env = crate::secret::tests::with_secret_env().await;
    let (state, session_id) = make_state_with_session(Vec::new()).await;
    state
        .occupy_session(session_id, CancellationToken::new())
        .await;
    let topic_id = state
        .storage
        .get_session(session_id)
        .await
        .unwrap()
        .unwrap()
        .topic_id;
    let mut helper = swage_storage::fixtures::new_session(topic_id);
    helper.agent_id = "post".into();
    helper.origin = swage_storage::SessionOrigin::Delegation {
        parent_session_id: session_id,
    };
    let helper = state.storage.create_session(helper).await.unwrap();
    let own = ask(&state, mail(session_id)).await.unwrap();
    let mut wanted = mail(helper.id);
    wanted.agent_id = "post".into();
    let request = ask(&state, wanted).await.unwrap();
    assert_eq!(request.session_id, session_id, "where the person looks");
    assert_ne!(request.id, own.id, "each agent's request is its own");

    let uri = format!("/api/login-requests/{}/decline", request.id);
    let (status, declined) = call(&state, "POST", &uri, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{declined}");
    let heard = told(&state, session_id).await;
    assert_eq!(heard.len(), 1, "{heard:?}");
    assert!(heard[0].contains("the agent `post`"), "{heard:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_login_entered_for_one_conversation_answers_every_other_that_waits_for_it() {
    let _env = crate::secret::tests::with_secret_env().await;
    let (state, session_id) = make_state_with_session(Vec::new()).await;
    let topic_id = state
        .storage
        .get_session(session_id)
        .await
        .unwrap()
        .unwrap()
        .topic_id;
    let other = state
        .storage
        .create_session(swage_storage::fixtures::new_session(topic_id))
        .await
        .unwrap();
    for session_id in [session_id, other.id] {
        state
            .occupy_session(session_id, CancellationToken::new())
            .await;
    }
    let request = ask(&state, mail(session_id)).await.unwrap();
    ask(&state, mail(other.id)).await.unwrap();

    let entered = json!({ "name": "mail", "value": VALUE, "material_kind": "password" });
    let uri = format!("/api/login-requests/{}/store", request.id);
    let (status, settled) = call(&state, "POST", &uri, entered).await;
    assert_eq!(status, StatusCode::OK, "{settled}");
    let waiting = state.storage.waiting_login_requests(None).await.unwrap();
    assert!(waiting.is_empty(), "{waiting:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_credential_swage_presents_itself_is_not_asked_for() {
    let (state, session_id) = make_state_with_session(Vec::new()).await;
    for (kind, site) in [
        ("provider_key", None),
        ("password", Some("https://example.org/login")),
    ] {
        let mut wanted = mail(session_id);
        wanted.material_kind = kind.into();
        wanted.site = site.map(str::to_owned);
        assert!(ask(&state, wanted).await.is_err(), "{kind} {site:?}");
    }
    assert!(
        state
            .storage
            .waiting_login_requests(None)
            .await
            .unwrap()
            .is_empty()
    );
}

/// The turn of `session_id` that `state` is told asked for a login.
async fn asking_turn(
    state: &AppState,
    session_id: Uuid,
    turn_state: swage_storage::TurnState,
    attended: bool,
) -> Uuid {
    let thread =
        crate::thread_selection::resolve_thread_for_session(&*state.storage, session_id, None)
            .await
            .unwrap();
    state
        .storage
        .create_attributed_turn(
            swage_storage::model::NewTurn {
                thread_id: thread.id,
                agent_id: ASKER.into(),
                state: turn_state,
                user_input: Some("fetch my mail".into()),
                parent_turn_id: None,
            },
            swage_storage::model::TurnAttribution {
                attended,
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .id
}

/// A session beside `beside`, opened by `origin`, with a thread of its own.
async fn opened_by(state: &AppState, beside: Uuid, origin: swage_storage::SessionOrigin) -> Uuid {
    let topic_id = topic_of(state, beside).await;
    let mut session = swage_storage::fixtures::new_session(topic_id);
    session.origin = origin;
    let session = state.storage.create_session(session).await.unwrap();
    state
        .storage
        .create(swage_storage::model::NewThread {
            session_id: session.id,
            agent_id: ASKER.into(),
        })
        .await
        .unwrap();
    session.id
}

/// A conversation that has begun, in a store that keeps to its own rules.
async fn conversation() -> (AppState, Uuid) {
    let (state, beside) = crate::test_support::sqlite_state_with_session().await;
    let session_id = opened_by(&state, beside, swage_storage::SessionOrigin::Direct).await;
    (state, session_id)
}

async fn topic_of(state: &AppState, session_id: Uuid) -> Uuid {
    let session = state.storage.get_session(session_id).await.unwrap();
    session.unwrap().topic_id
}

/// A schedule that sends what its runs reply to the chat `reports`, and the
/// run of it that `turn_id` is.
async fn scheduled(state: &AppState, turn_id: Uuid) -> Uuid {
    use swage_storage::model::{NewSchedule, NewScheduleRun, ScheduleRunUpdate};
    let topic = state.topic_store.general_scope().await.unwrap();
    let schedule = state
        .storage
        .create_schedule(NewSchedule {
            id: Uuid::new_v4(),
            message: "check the mail".into(),
            status: swage_storage::ScheduleStatus::Active,
            kind: swage_storage::ScheduleKind::Interval,
            expression: "3600".into(),
            terms: Default::default(),
            session_policy: swage_storage::SessionPolicy::Fresh {
                topic_id: Some(topic.id),
                agent_id: ASKER.into(),
            },
            creator: swage_storage::ScheduleCreator::User,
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
        .unwrap();
    let run = state
        .storage
        .create_schedule_run(NewScheduleRun::pending(
            schedule.id,
            swage_storage::ScheduleRunTrigger::Tick,
            None,
        ))
        .await
        .unwrap();
    state
        .storage
        .update_schedule_run(
            run.id,
            ScheduleRunUpdate {
                turn_id: Some(turn_id),
                state: Some(swage_storage::ScheduleRunState::Completed),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    schedule.id
}

/// Ask for a login in `turn_id` of `session_id` and decline to give it.
async fn asked_and_declined(
    state: &AppState,
    session_id: Uuid,
    turn_id: Uuid,
    meanwhile: impl AsyncFnOnce(),
) {
    let mut wanted = mail(session_id);
    wanted.turn_id = Some(turn_id);
    let request = ask(state, wanted).await.unwrap();
    meanwhile().await;
    decline(state, request.id).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_turn_the_person_stopped_is_not_started_again_by_their_answer() {
    let (state, session_id) = make_state_with_session(Vec::new()).await;
    state
        .occupy_session(session_id, CancellationToken::new())
        .await;
    let stopped = swage_storage::TurnState::Cancelled;
    let turn_id = asking_turn(&state, session_id, stopped, true).await;
    asked_and_declined(&state, session_id, turn_id, async || ()).await;
    let heard = told(&state, session_id).await;
    assert!(heard.is_empty(), "{heard:?}");
    let waiting = state.storage.waiting_login_requests(None).await.unwrap();
    assert!(waiting.is_empty(), "the request is settled all the same");
}

/// Two of a conversation's helpers can want one login at the same moment, and
/// the person may be adding it in Settings just then.
#[tokio::test(flavor = "multi_thread")]
async fn a_login_asked_for_twice_at_once_is_asked_and_answered_once() {
    let _env = crate::secret::tests::with_secret_env().await;
    for _ in 0..20 {
        let (state, session_id) = conversation().await;
        state
            .occupy_session(session_id, CancellationToken::new())
            .await;
        let asking = || {
            let state = state.clone();
            tokio::spawn(async move { ask(&state, mail(session_id)).await })
        };
        let (first, second) = tokio::join!(asking(), asking());
        let (first, second) = (first.unwrap().unwrap(), second.unwrap().unwrap());
        assert_eq!(first.id, second.id);
        let waiting = state.storage.waiting_login_requests(None).await.unwrap();
        assert_eq!(waiting.len(), 1);
        decline(&state, first.id).await.unwrap();
        assert_eq!(told(&state, session_id).await.len(), 1);

        // One that is added as it is asked for is either refused as stored
        // already, or asked for and answered by it.
        let adding = tokio::spawn({
            let state = state.clone();
            async move { stored(&state, "mail", json!({})).await }
        });
        let (asked, added) = tokio::join!(asking(), adding);
        added.unwrap();
        let waiting = state.storage.waiting_login_requests(None).await.unwrap();
        assert!(waiting.is_empty(), "{waiting:?}");
        let heard = told(&state, session_id).await.len();
        assert_eq!(heard, 1 + usize::from(asked.unwrap().is_ok()));
    }
}

/// A schedule can go on in a conversation a person opened.
#[tokio::test(flavor = "multi_thread")]
async fn work_that_nobody_attended_goes_on_with_nobody_there() {
    let (state, session_id) = make_state_with_session(Vec::new()).await;
    state
        .occupy_session(session_id, CancellationToken::new())
        .await;
    for attended in [false, true] {
        let ended = swage_storage::TurnState::Completed;
        let turn_id = asking_turn(&state, session_id, ended, attended).await;
        asked_and_declined(&state, session_id, turn_id, async || ()).await;
        let queued = state
            .storage
            .list_queued_turn_inputs(session_id)
            .await
            .unwrap();
        assert_eq!(queued.last().unwrap().attended, attended);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_reply_goes_where_the_schedule_sends_when_its_workflow_asked_or_its_history_is_gone() {
    let (state, beside) = crate::test_support::sqlite_state_with_session().await;
    for through_a_workflow in [false, true] {
        let origin = swage_storage::SessionOrigin::ScheduleRun {
            schedule_id: Uuid::new_v4(),
        };
        let session_id = opened_by(&state, beside, origin).await;
        state
            .occupy_session(session_id, CancellationToken::new())
            .await;
        let ended = swage_storage::TurnState::Completed;
        let turn_id = asking_turn(&state, session_id, ended.clone(), false).await;
        scheduled(&state, turn_id).await;
        if through_a_workflow {
            let run = state
                .storage
                .create_workflow_run(swage_storage::NewWorkflowRun {
                    dispatching_session_id: Some(session_id),
                    ..swage_storage::fixtures::new_workflow_run(topic_of(&state, beside).await)
                })
                .await
                .unwrap();
            // A turn begun since had no part in it.
            asking_turn(&state, session_id, ended.clone(), false).await;
            let origin = swage_storage::SessionOrigin::WorkflowWorker { run_id: run.id };
            let worker = opened_by(&state, beside, origin).await;
            let asked_in = asking_turn(&state, worker, ended, false).await;
            asked_and_declined(&state, worker, asked_in, async || ()).await;
        } else {
            asked_and_declined(&state, session_id, turn_id, async || {
                let forgotten = state
                    .storage
                    .prune_schedule_runs(chrono::Utc::now(), std::time::Duration::ZERO, 0)
                    .await
                    .unwrap();
                assert_eq!(forgotten, 1);
            })
            .await;
        }
        let queued = state
            .storage
            .list_queued_turn_inputs(session_id)
            .await
            .unwrap();
        assert_eq!(queued.len(), 1);
        assert!(!queued[0].attended);
        let targets =
            crate::channel_gateway::reply_targets(&state, session_id, (&queued[0]).into())
                .await
                .unwrap()
                .output;
        assert_eq!(targets.len(), 1, "workflow: {through_a_workflow}");
        assert_eq!(
            serde_json::to_value(&targets[0].1).unwrap()["conversation"],
            "reports"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn asking_again_after_stop_gets_an_answer_in_the_new_turn() {
    let _env = crate::secret::tests::with_secret_env().await;
    let (state, session_id) = conversation().await;
    state
        .occupy_session(session_id, CancellationToken::new())
        .await;
    let mut wanted = mail(session_id);
    wanted.turn_id = Some(
        asking_turn(
            &state,
            session_id,
            swage_storage::TurnState::Cancelled,
            true,
        )
        .await,
    );
    let first = ask(&state, wanted.clone()).await.unwrap();
    wanted.turn_id = Some(
        asking_turn(
            &state,
            session_id,
            swage_storage::TurnState::Completed,
            true,
        )
        .await,
    );
    wanted.username = None;
    let next = ask(&state, wanted).await.unwrap();
    assert_ne!(next.id, first.id);
    assert_eq!(next.username, first.username, "left out, it stays");
    let boxes = waiting_with(&state).await;
    assert_eq!(boxes.as_array().unwrap().len(), 1);
    assert_eq!(boxes[0]["id"], next.id.to_string());
    let uri = format!("/api/login-requests/{}/store", next.id);
    let (status, settled) = call(
        &state,
        "POST",
        &uri,
        json!({
            "name": "mail", "value": VALUE, "material_kind": "password",
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{settled}");
    let heard = told(&state, session_id).await;
    assert_eq!(heard.len(), 1, "{heard:?}");
    assert!(heard[0].contains("login:mail"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_cannot_be_answered_with_swages_own_key() {
    let (state, session_id) = make_state_with_session(Vec::new()).await;
    let request = ask(&state, mail(session_id)).await.unwrap();
    let uri = format!("/api/login-requests/{}/store", request.id);
    let (status, _) = call(
        &state,
        "POST",
        &uri,
        json!({
            "name": "mail", "value": VALUE, "material_kind": " provider_key ",
        }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(state.storage.list_secrets().await.unwrap().is_empty());
    assert_eq!(waiting_with(&state).await[0]["id"], request.id.to_string());
}

#[tokio::test(flavor = "multi_thread")]
async fn simultaneous_grants_survive_each_other_and_an_older_edit() {
    let _env = crate::secret::tests::with_secret_env().await;
    let (state, session_id) = conversation().await;
    state
        .occupy_session(session_id, CancellationToken::new())
        .await;
    let login = stored(&state, "mail", json!({ "agents": [] })).await;
    let first = ask(&state, mail(session_id)).await.unwrap();
    let mut other = mail(session_id);
    other.agent_id = "diary".into();
    let second = ask(&state, other).await.unwrap();
    let grant = async |id: Uuid| {
        let uri = format!("/api/login-requests/{id}/allow");
        let (status, response) =
            call(&state, "POST", &uri, json!({ "secret_id": login["id"] })).await;
        assert_eq!(status, StatusCode::OK, "{response}");
    };
    tokio::join!(grant(first.id), grant(second.id));

    let saved = Request::builder()
        .method("PUT")
        .uri(format!(
            "/api/secrets/{}/details",
            login["id"].as_str().unwrap()
        ))
        .header("content-type", "application/json")
        .header(
            "X-Swage-Secret-Version",
            login["updated_at"].as_str().unwrap(),
        )
        .body(Body::from(
            json!({"name": "work", "details": {"agents": []}}).to_string(),
        ))
        .unwrap();
    let response = crate::server::build_router(state.clone())
        .oneshot(saved)
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let logins = state.storage.list_secrets().await.unwrap();
    assert_eq!(logins[0].name, "mail");
    let agents = logins[0].details.agents.as_ref().unwrap();
    assert!(agents.iter().any(|agent| agent == ASKER));
    assert!(agents.iter().any(|agent| agent == "diary"));
    assert_eq!(told(&state, session_id).await.len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_grant_prepared_before_a_refusal_gives_nothing() {
    let _env = crate::secret::tests::with_secret_env().await;
    let (state, session_id) = conversation().await;
    state
        .occupy_session(session_id, CancellationToken::new())
        .await;
    let login = stored(&state, "mail", json!({ "agents": [] })).await;
    let request = ask(&state, mail(session_id)).await.unwrap();
    let uri = format!("/api/login-requests/{}/decline", request.id);
    let (status, _) = call(&state, "POST", &uri, Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    let id = login["id"].as_str().unwrap().parse().unwrap();
    assert!(
        state
            .secret_manager
            .grant_for_request(&request, id)
            .await
            .unwrap()
            .is_none()
    );
    let login = state.storage.get_secret(id).await.unwrap().unwrap();
    assert!(!admits(&login, ASKER));
    assert_eq!(told(&state, session_id).await.len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_answer_survives_a_failed_queue_write_and_is_delivered_once() {
    use std::sync::Arc;
    use swage_storage::{SessionStore, TopicStore};
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    let beside = storage
        .create_session(swage_storage::fixtures::new_session(topic.id))
        .await
        .unwrap()
        .id;
    let state = AppState::for_test(
        storage.clone(),
        storage.clone(),
        Arc::new(crate::test_support::MockProvider::new(vec![])),
        Default::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let session_id = opened_by(&state, beside, swage_storage::SessionOrigin::Direct).await;
    state
        .occupy_session(session_id, CancellationToken::new())
        .await;
    let request = ask(&state, mail(session_id)).await.unwrap();
    storage
        .with_conn(|conn| {
            conn.execute_batch(
                "CREATE TEMP TRIGGER refuse_queue BEFORE INSERT ON turn_queue
         BEGIN SELECT RAISE(ABORT, 'queue unavailable'); END;",
            )
        })
        .await
        .unwrap();
    let uri = format!("/api/login-requests/{}/decline", request.id);
    let (status, _) = call(&state, "POST", &uri, Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        state.storage.pending_login_answers().await.unwrap().len(),
        1
    );
    assert!(told(&state, session_id).await.is_empty());
    storage
        .with_conn(|conn| conn.execute_batch("DROP TRIGGER refuse_queue"))
        .await
        .unwrap();
    let (a, b) = tokio::join!(recover(&state), recover(&state));
    a.unwrap();
    b.unwrap();
    recover(&state).await.unwrap();
    assert!(
        state
            .storage
            .pending_login_answers()
            .await
            .unwrap()
            .is_empty()
    );
    let heard = told(&state, session_id).await;
    assert_eq!(heard.len(), 1, "{heard:?}");
    assert!(heard[0].contains("chose not to give you"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refusal_during_an_unlock_leaves_no_login_or_grant() {
    let (state, session_id) = conversation().await;
    state
        .occupy_session(session_id, CancellationToken::new())
        .await;
    let root = tempfile::tempdir().unwrap();
    let at = root.path().display();
    state.runtime_config.write().unwrap().runtime.logins =
        swage_protocol::client::runtime_settings::LoginsConfig {
            save_command: format!(
                "cat > '{at}/saved' && until [ -e '{at}/go' ]; do sleep 0.01; done"
            ),
            read_command: format!("[ ! -e '{at}/saved' ] || cat '{at}/saved'"),
            remove_command: format!("rm '{at}/saved'"),
        };

    let request = ask(&state, mail(session_id)).await.unwrap();
    let store = format!("/api/login-requests/{}/store", request.id);
    let entered = json!({ "name": "mail", "value": VALUE, "material_kind": "password" });
    let refuse = async {
        crate::test_support::observe_until(async || {
            root.path().join("saved").exists().then_some(())
        })
        .await
        .expect("the store was asked");
        let uri = format!("/api/login-requests/{}/decline", request.id);
        let (status, _) = call(&state, "POST", &uri, Value::Null).await;
        assert_eq!(status, StatusCode::OK);
        std::fs::write(root.path().join("go"), "").unwrap();
    };
    let ((status, _), ()) = tokio::join!(call(&state, "POST", &store, entered), refuse);
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(!root.path().join("saved").exists());
    assert!(state.storage.list_secrets().await.unwrap().is_empty());
    assert!(
        state
            .storage
            .password_store_notices()
            .await
            .unwrap()
            .is_empty()
    );
    let heard = told(&state, session_id).await;
    assert_eq!(heard.len(), 1);
    assert!(heard[0].contains("chose not to give you"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_login_becomes_visible_with_its_answer_even_if_the_caller_goes_away() {
    let _env = crate::secret::tests::with_secret_env().await;
    let (state, session_id) = conversation().await;
    state
        .occupy_session(session_id, CancellationToken::new())
        .await;
    let request = ask(&state, mail(session_id)).await.unwrap();
    let login = state
        .secret_manager
        .create_for_request(
            request.id,
            CreateSecretRequest {
                name: "mail".into(),
                material_kind: "password".into(),
                owner_kind: PERSON_OWNER.into(),
                backend_kind: MANAGED_BACKEND.into(),
                scope_kind: GLOBAL_SCOPE.into(),
                scope_id: None,
                metadata: None,
                value: Some(VALUE.into()),
                external_reference: None,
                details: Default::default(),
            },
        )
        .await
        .unwrap();

    // A save in another window scans for matching requests before the
    // answering route has told the conversation anything.
    stored(&state, "other", json!({})).await;
    assert!(told(&state, session_id).await.is_empty());
    let saved = state
        .storage
        .get_login_request(request.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(saved.secret_id, Some(login.id));
    recover(&state).await.unwrap();
    assert_eq!(
        state
            .secret_manager
            .resolve(&login.reference)
            .await
            .unwrap()
            .value,
        VALUE
    );
    assert_eq!(told(&state, session_id).await.len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_separate_addition_cannot_answer_a_request_that_just_arrived() {
    let (state, session_id) = make_state_with_session(vec![]).await;
    let waiting = ask(&state, mail(session_id)).await.unwrap();
    let request = Request::post("/api/secrets")
        .header("content-type", "application/json")
        .header("x-swage-separate-login", "1")
        .body(Body::from(
            json!({
                "name": "MAIL", "material_kind": "password", "owner_kind": "operator",
                "backend_kind": "managed", "scope_kind": "global", "value": VALUE
            })
            .to_string(),
        ))
        .unwrap();
    let response = crate::server::build_router(state.clone())
        .oneshot(request)
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert!(state.storage.list_secrets().await.unwrap().is_empty());
    assert_eq!(
        state.storage.waiting_login_requests(None).await.unwrap(),
        [waiting]
    );
}

/// A request still waiting when a later turn asks for the same login is that
/// turn's from then on: its Stop ends it, and its chat hears of the answer.
#[tokio::test(flavor = "multi_thread")]
async fn asking_again_from_a_later_turn_makes_the_request_that_turns() {
    use swage_storage::TurnState::Completed;
    let to = |chat: &str| swage_protocol::client::delivery::DeliveryTarget::Channel {
        integration: swage_protocol::client::delivery::ExternalChannelIntegration::DevDm,
        account: "bot".into(),
        conversation: chat.into(),
    };
    for (stopped, answered) in [(None, true), (Some(0), true), (Some(1), false)] {
        let (state, session_id) = conversation().await;
        state
            .occupy_session(session_id, CancellationToken::new())
            .await;
        let thread =
            crate::thread_selection::resolve_thread_for_session(&*state.storage, session_id, None)
                .await
                .unwrap();
        let mut turns = Vec::new();
        let mut requests = Vec::new();
        for chat in ["first", "second"] {
            let turn = state
                .storage
                .create_attributed_turn(
                    swage_storage::model::NewTurn {
                        thread_id: thread.id,
                        agent_id: ASKER.into(),
                        state: Completed,
                        user_input: Some("fetch my mail".into()),
                        parent_turn_id: None,
                    },
                    swage_storage::model::TurnAttribution {
                        attended: true,
                        delivery_targets: crate::channel_gateway::stored_destinations(&[
                            crate::channel_gateway::ReplyDestination::Named(to(chat)),
                        ])
                        .unwrap(),
                        ..Default::default()
                    },
                )
                .await
                .unwrap()
                .id;
            if chat == "first" {
                scheduled(&state, turn).await;
            }
            let mut wanted = mail(session_id);
            wanted.turn_id = Some(turn);
            requests.push(ask(&state, wanted).await.unwrap().id);
            turns.push(turn);
        }
        assert_eq!(requests[0], requests[1], "the person has one box");
        if let Some(stopped) = stopped {
            state
                .storage
                .record_turn_questions_stopped(turns[stopped], crate::turn::STOPPED_BY_PERSON)
                .await
                .unwrap();
        }
        decline(&state, requests[0]).await.unwrap();
        let queued = state
            .storage
            .list_queued_turn_inputs(session_id)
            .await
            .unwrap();
        assert_eq!(queued.len(), usize::from(answered), "stopped: {stopped:?}");
        for input in queued {
            let targets =
                crate::channel_gateway::reply_targets(&state, session_id, (&input).into())
                    .await
                    .unwrap();
            assert_eq!(targets.replied, [to("second")]);
            assert!(targets.output.is_empty(), "{:?}", targets.output);
        }
    }
}

/// The agent is not told of a login that leaves it out, however that login
/// stands, and the person is asked.
#[tokio::test(flavor = "multi_thread")]
async fn a_login_that_leaves_the_agent_out_is_not_told_of_once_it_cannot_be_used() {
    let _env = crate::secret::tests::with_secret_env().await;
    let (state, session_id) = conversation().await;
    let bank = stored(&state, "mail", json!({ "agents": ["diary"] })).await;
    state
        .secret_manager
        .revoke_secret(bank["id"].as_str().unwrap().parse().unwrap())
        .await
        .unwrap();
    let request = ask(&state, mail(session_id)).await.unwrap();
    assert_eq!(request.state, swage_storage::LoginRequestState::Waiting);
    // The agent it was given to is told what became of it.
    let mut diary = mail(session_id);
    diary.agent_id = "diary".into();
    let refused = ask(&state, diary).await.unwrap_err();
    assert!(refused.to_string().contains("cannot be used"), "{refused}");
}

/// What the person made is theirs to see even where the other requests it
/// meets cannot be settled just then.
#[tokio::test(flavor = "multi_thread")]
async fn a_saved_login_is_answered_as_saved_where_settling_other_requests_fails() {
    use swage_storage::store::{SessionStore, TopicStore};
    let _env = crate::secret::tests::with_secret_env().await;
    let storage = std::sync::Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    let session_id = storage
        .create_session(swage_storage::fixtures::new_session(topic.id))
        .await
        .unwrap()
        .id;
    let state = AppState::for_test(
        storage.clone(),
        storage.clone(),
        std::sync::Arc::new(crate::test_support::MockProvider::new(Vec::new())),
        Default::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let mut bank = mail(session_id);
    bank.name = "bank".into();
    let bank = ask(&state, bank).await.unwrap();
    ask(&state, mail(session_id)).await.unwrap();
    // The other request, for "mail", cannot be settled.
    storage
        .with_conn(|conn| {
            conn.execute_batch(
                "CREATE TRIGGER unsettled BEFORE UPDATE OF state ON login_requests
                 WHEN OLD.name = 'mail' BEGIN SELECT RAISE(ABORT, 'no'); END;",
            )
        })
        .await
        .unwrap();
    let (status, made) = call(
        &state,
        "POST",
        "/api/secrets/generate",
        json!({
            "name": "mail", "material_kind": "password", "owner_kind": "operator",
            "scope_kind": "global", "scope_id": null, "metadata": null,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{made}");
    assert!(made["revealed_value"].is_string(), "{made}");
    let (status, settled) = call(
        &state,
        "POST",
        &format!("/api/login-requests/{}/store", bank.id),
        json!({ "name": "bank", "value": VALUE, "material_kind": "password" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{settled}");
    assert_eq!(settled["state"], "stored");
}

/// A login of the name asked for, entered in Settings and not in the box.
async fn entered_in_settings(
    state: &AppState,
    name: &str,
    kind: &str,
    site: Option<&str>,
) -> Value {
    let request = json!({
        "name": name,
        "material_kind": kind,
        "owner_kind": "operator",
        "backend_kind": "managed",
        "scope_kind": if site.is_some() { "site" } else { "global" },
        "scope_id": site,
        "value": VALUE,
    });
    let (status, created) = call(state, "POST", "/api/secrets", request).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    created
}

#[tokio::test(flavor = "multi_thread")]
async fn a_login_that_would_be_refused_where_it_is_needed_settles_no_request() {
    let _env = crate::secret::tests::with_secret_env().await;
    const HERE: &str = "https://mail.example.org";
    const ELSEWHERE: &str = "https://example.com";
    for (site, kind, stored_for) in [
        (Some(HERE), "password", Some(ELSEWHERE)),
        (None, "password", Some(ELSEWHERE)),
        (Some(HERE), "totp_secret", None),
    ] {
        let (state, session_id) = make_state_with_session(Vec::new()).await;
        state
            .occupy_session(session_id, CancellationToken::new())
            .await;
        let mut wanted = mail(session_id);
        wanted.site = site.map(str::to_owned);
        wanted.material_kind = kind.into();
        let request = ask(&state, wanted.clone()).await.unwrap();
        let other = entered_in_settings(&state, "mail", "password", stored_for).await;

        let waiting = waiting_with(&state).await;
        assert_eq!(waiting[0]["id"], request.id.to_string(), "{waiting}");
        assert_eq!(waiting[0]["already_stored"]["id"], other["id"]);
        assert_eq!(waiting[0]["already_stored_fits"], false);
        assert!(told(&state, session_id).await.is_empty());
        assert_eq!(ask(&state, wanted).await.unwrap().id, request.id);
        let uri = format!("/api/login-requests/{}/allow", request.id);
        let shown = json!({ "secret_id": other["id"] });
        let (status, refused) = call(&state, "POST", &uri, shown).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");

        // The one the person enters for it goes by a name of its own.
        let entered = json!({
            "name": "the other mail",
            "value": if kind == "password" { VALUE } else { "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ" }, // gitleaks:allow
            "material_kind": kind,
            "site": site,
        });
        let uri = format!("/api/login-requests/{}/store", request.id);
        let (status, settled) = call(&state, "POST", &uri, entered).await;
        assert_eq!(status, StatusCode::OK, "{settled}");
        let heard = told(&state, session_id).await;
        assert_eq!(heard.len(), 1, "{heard:?}");
        assert!(heard[0].contains("login:the other mail"), "{heard:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_login_for_any_website_or_the_one_asked_for_settles_a_request() {
    let _env = crate::secret::tests::with_secret_env().await;
    const SITE: &str = "https://mail.example.org";
    for stored_for in [None, Some(SITE)] {
        let (state, session_id) = make_state_with_session(Vec::new()).await;
        state
            .occupy_session(session_id, CancellationToken::new())
            .await;
        let mut wanted = mail(session_id);
        wanted.site = Some(SITE.into());
        ask(&state, wanted).await.unwrap();
        entered_in_settings(&state, "Mail", "password", stored_for).await;
        let heard = told(&state, session_id).await;
        assert_eq!(heard.len(), 1, "{heard:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_that_puts_its_request_right_has_the_person_asked_for_what_it_now_wants() {
    let _env = crate::secret::tests::with_secret_env().await;
    let (state, session_id) = make_state_with_session(Vec::new()).await;
    let mut wanted = mail(session_id);
    let mut asked = ask(&state, wanted.clone()).await.unwrap();
    for (kind, username, site) in [
        (
            "password",
            Some("ada@example.org"),
            Some("https://mail.example.org"),
        ),
        (
            "token",
            Some("ada@example.org"),
            Some("https://mail.example.org"),
        ),
        (
            "token",
            Some("grace@example.org"),
            Some("https://mail.example.org"),
        ),
    ] {
        wanted.material_kind = kind.into();
        wanted.username = username.map(str::to_owned);
        wanted.site = site.map(str::to_owned);
        let right = ask(&state, wanted.clone()).await.unwrap();
        let waiting = waiting_with(&state).await;
        assert_eq!(waiting.as_array().unwrap().len(), 1, "one box: {waiting}");
        assert_eq!(waiting[0]["id"], right.id.to_string());
        assert_eq!(waiting[0]["material_kind"], kind);
        assert_eq!(waiting[0]["username"], json!(username));
        assert_eq!(waiting[0]["site"], json!(site));

        // What was typed for the first asking answers it, and not this one.
        let entered = json!({ "name": "mail", "value": VALUE, "material_kind": "password" });
        let uri = format!("/api/login-requests/{}/store", asked.id);
        let (status, refused) = call(&state, "POST", &uri, entered).await;
        assert!(!status.is_success(), "{refused}");
        asked = right;
    }
    // Saying less than before puts nothing right.
    wanted.username = None;
    let again = ask(&state, wanted).await.unwrap();
    assert_eq!(again.id, asked.id);
    assert_eq!(again.username.as_deref(), Some("grace@example.org"));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_is_told_what_its_login_of_the_name_is_kept_for() {
    let _env = crate::secret::tests::with_secret_env().await;
    let (state, session_id) = make_state_with_session(Vec::new()).await;
    entered_in_settings(&state, "mail", "password", Some("https://example.com")).await;
    let refused = ask(&state, mail(session_id)).await.unwrap_err().to_string();
    assert!(refused.contains("https://example.com"), "{refused}");
    assert!(waiting_with(&state).await.as_array().unwrap().is_empty());
}

/// A page with a login form open learns that the list has changed, whatever
/// changed it.
#[tokio::test(flavor = "multi_thread")]
async fn every_change_to_the_logins_is_announced() {
    let _env = crate::secret::tests::with_secret_env().await;
    let (state, session_id) = make_state_with_session(Vec::new()).await;
    let mut events = state.broadcast.subscribe();
    let mut announced = || {
        let mut heard = false;
        while let Ok(event) = events.try_recv() {
            heard |= serde_json::to_value(&event).unwrap()["type"] == "logins_changed";
        }
        heard
    };
    let login = entered_in_settings(&state, "bank", "password", None).await;
    assert!(announced(), "stored");
    let uri = format!("/api/secrets/{}", login["id"].as_str().unwrap());
    for (method, at, body) in [
        (
            "PUT",
            "/details",
            json!({ "name": "savings", "details": {} }),
        ),
        ("POST", "/rotate", json!({ "value": "another-value" })),
        ("POST", "/revoke", Value::Null),
        ("POST", "/restore", Value::Null),
        ("DELETE", "", Value::Null),
    ] {
        let (status, answer) = call(&state, method, &format!("{uri}{at}"), body).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        assert!(announced(), "{method} {at}");
    }
    let request = ask(&state, mail(session_id)).await.unwrap();
    let entered = json!({ "name": "mail", "value": VALUE, "material_kind": "password" });
    let uri = format!("/api/login-requests/{}/store", request.id);
    let (status, settled) = call(&state, "POST", &uri, entered).await;
    assert_eq!(status, StatusCode::OK, "{settled}");
    assert!(announced(), "entered for a request");
}
