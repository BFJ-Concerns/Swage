use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::StatusCode;
use swage_storage::{
    ScheduleCreator, ScheduleRunState, ScriptFollowUp, SessionPolicy, SessionStore, Storage,
    TopicStore,
};
use tokio::sync::Notify;
use wire::RunDeliveryStatus::{Failed, Sent, Uncertain, Waiting};

use super::super::script::tests::{Fixture, fixture, reader, request, to_address};
use super::*;
use crate::channel_gateway::DeliveryRoutingRequest;
use crate::config_change::{AgentCaller, RouteCaller};
use crate::schedule::{send_run_again, wire};
use crate::telegram::{TelegramClient, TelegramClientConfig};

/// What a destination does with one request.
#[derive(Clone, Copy)]
enum Answer {
    Status(u16),
    /// Take the message and say nothing until released.
    Hold,
}
use Answer::{Hold, Status};

/// The bot of every token a [`Destination`] is asked about.
const BOT: i64 = 7;

/// A web address, or a Telegram, that answers each request as told and then
/// takes everything.
struct Destination {
    url: String,
    received: Arc<Mutex<Vec<String>>>,
    /// What a Telegram answers when asked which bot a token is for.
    identity: Arc<Mutex<StatusCode>>,
    holding: Arc<Notify>,
    release: Arc<Notify>,
}

impl Destination {
    async fn new(answers: impl IntoIterator<Item = Answer>) -> Self {
        let answers = Arc::new(Mutex::new(answers.into_iter().collect::<VecDeque<_>>()));
        let received = Arc::new(Mutex::new(Vec::new()));
        let identity = Arc::new(Mutex::new(StatusCode::OK));
        let (holding, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let bot = serde_json::json!({ "ok": true, "result": { "id": BOT } });
        let get_me = axum::routing::post({
            let identity = identity.clone();
            move || async move { (*identity.lock().unwrap(), axum::Json(bot)) }
        });
        let next_message_id = Arc::new(std::sync::atomic::AtomicI64::new(1));
        let app = axum::Router::new()
            .route("/{token}/getMe", get_me)
            .fallback({
                let (received, holding, release, next_message_id) = (
                    received.clone(),
                    holding.clone(),
                    release.clone(),
                    next_message_id.clone(),
                );
                move |axum::Json(body): axum::Json<serde_json::Value>| {
                    let answer = answers.lock().unwrap().pop_front();
                    let text = body.get("text").or(body.get("content")).unwrap();
                    received
                        .lock()
                        .unwrap()
                        .push(text.as_str().unwrap().trim_end().to_owned());
                    let id = next_message_id.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    async move {
                        let status = match answer {
                            Some(Status(code)) => StatusCode::from_u16(code).unwrap(),
                            Some(Hold) => {
                                holding.notify_one();
                                release.notified().await;
                                StatusCode::OK
                            }
                            None => StatusCode::OK,
                        };
                        if status.is_success() {
                            (
                                status,
                                axum::Json(serde_json::json!({
                                    "ok": true,
                                    "result": { "message_id": id }
                                })),
                            )
                        } else {
                            (status, axum::Json(serde_json::json!({ "ok": false })))
                        }
                    }
                }
            });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            url,
            received,
            identity,
            holding,
            release,
        }
    }

    fn received(&self) -> Vec<String> {
        self.received.lock().unwrap().clone()
    }

    async fn is_holding(&self) {
        tokio::time::timeout(Duration::from_secs(20), self.holding.notified())
            .await
            .expect("the message goes out");
    }
}

fn to(destinations: &[&Destination]) -> DeliveryRoutingRequest {
    let mut routing = DeliveryRoutingRequest {
        store_local_output: false,
        ..DeliveryRoutingRequest::local_only()
    };
    for destination in destinations {
        routing
            .explicit_targets
            .extend(to_address(destination.url.clone()).explicit_targets);
    }
    routing
}

async fn schedule(state: &AppState, command: &str, routing: DeliveryRoutingRequest) -> Uuid {
    let request = wire::CreateScheduleRequest {
        routing: Some(routing),
        ..request(command, ScriptFollowUp::DeliverOutput)
    };
    crate::schedule::create_schedule(state, request, ScheduleCreator::User)
        .await
        .unwrap()
        .id
}

async fn latest_run(state: &AppState, schedule: Uuid) -> wire::ScheduleRun {
    let listed = crate::schedule::list_schedule_runs(state, schedule).await;
    listed.unwrap().runs.pop().unwrap()
}

fn statuses(run: &wire::ScheduleRun) -> Vec<wire::RunDeliveryStatus> {
    run.deliveries.iter().map(|one| one.status).collect()
}

/// The gateway as it is after being started again on the same store.
async fn restarted(fixture: &Fixture) -> AppState {
    crate::shutdown::recover_orphaned_background_runs(fixture.storage.as_ref())
        .await
        .unwrap();
    AppState::for_test(
        Arc::clone(&fixture.storage) as Arc<dyn Storage>,
        Arc::clone(&fixture.storage) as Arc<dyn TopicStore>,
        Arc::new(crate::test_support::MockProvider::new(vec![])),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    )
}

fn an_agent() -> RouteCaller {
    RouteCaller::from(AgentCaller {
        tool: "schedule",
        session_id: Uuid::new_v4(),
        agent_id: "gateway".into(),
        turn_id: None,
        access: None,
        reply_control: None,
    })
}

async fn has_stopped_sending(state: &AppState, run: Uuid) {
    let settled = async {
        while is_sending(state, run) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(20), settled)
        .await
        .unwrap();
}

/// Three messages' worth, of characters that take several bytes.
fn long_output() -> [String; 3] {
    ["é".repeat(4096), "ü".repeat(4096), "end".into()]
}

async fn with_telegram(fixture: &mut Fixture, telegram: &Destination) -> (Uuid, [String; 3]) {
    let config = TelegramClientConfig {
        base_url: telegram.url.clone(),
        token: "test-token".into(),
        request_timeout: Duration::from_secs(5),
    };
    fixture.state.telegram = Some(Arc::new(TelegramClient::new(config).unwrap()));
    let parts = long_output();
    let file = fixture._dir.path().join("report");
    std::fs::write(&file, parts.concat()).unwrap();
    let mut routing = to(&[]);
    routing.explicit_targets = vec![DeliveryTarget::Channel {
        integration: swage_protocol::client::delivery::ExternalChannelIntegration::Telegram,
        account: BOT.to_string(),
        conversation: "42".into(),
    }];
    let command = format!("cat '{}'", file.display());
    (schedule(&fixture.state, &command, routing).await, parts)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_long_message_goes_on_from_the_part_that_was_refused() {
    let mut fixture = fixture(0, |_| {}).await;
    let telegram = Destination::new([Status(200), Status(429), Status(429)]).await;
    let (id, [one, two, three]) = with_telegram(&mut fixture, &telegram).await;

    let run = fixture.run(id).await;
    assert_eq!(statuses(&run), [Failed]);
    assert!(run.deliveries[0].partly_received);
    let words = run.error_message.unwrap();
    assert!(
        words.contains("The first part of the message arrived"),
        "{words}"
    );

    let again = async || {
        send_run_again(
            &fixture.state,
            id,
            run.id,
            Default::default(),
            RouteCaller::PERSON,
        )
        .await
    };
    again().await.unwrap_err();
    let done = again().await.unwrap();
    assert_eq!(done.state, ScheduleRunState::Completed);
    assert!(!done.deliveries[0].partly_received);
    assert_eq!(
        telegram.received(),
        [&one, &two, &two, &two, &three].map(String::clone)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_part_with_no_answer_is_uncertain_and_the_parts_before_it_are_not_sent_again() {
    let mut fixture = fixture(0, |_| {}).await;
    let telegram = Destination::new([Status(200), Status(504)]).await;
    let (id, [one, two, three]) = with_telegram(&mut fixture, &telegram).await;

    let run = fixture.run(id).await;
    assert_eq!(statuses(&run), [Uncertain]);
    assert!(run.deliveries[0].partly_received);
    send_run_again(
        &fixture.state,
        id,
        run.id,
        Default::default(),
        RouteCaller::PERSON,
    )
    .await
    .unwrap();
    assert_eq!(
        telegram.received(),
        [&one, &two, &two, &three].map(String::clone)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_message_kept_back_until_telegram_names_the_bot_is_known_not_to_have_gone() {
    let mut fixture = fixture(0, |_| {}).await;
    let telegram = Destination::new([]).await;
    *telegram.identity.lock().unwrap() = StatusCode::GATEWAY_TIMEOUT;
    let (id, parts) = with_telegram(&mut fixture, &telegram).await;

    let run = fixture.run(id).await;
    assert_eq!(statuses(&run), [Failed]);
    assert!(telegram.received().is_empty());

    *telegram.identity.lock().unwrap() = StatusCode::OK;
    send_run_again(
        &fixture.state,
        id,
        run.id,
        Default::default(),
        RouteCaller::PERSON,
    )
    .await
    .unwrap();
    assert_eq!(telegram.received(), parts);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_gateway_stopped_while_sending_keeps_the_output_and_what_each_destination_has() {
    let fixture = fixture(0, |_| {}).await;
    let [first, slow, last] = [
        Destination::new([]).await,
        Destination::new([Hold]).await,
        Destination::new([]).await,
    ];
    let id = schedule(&fixture.state, "echo report", to(&[&first, &slow, &last])).await;
    let firing = tokio::spawn({
        let state = fixture.state.clone();
        async move { crate::schedule::trigger_schedule(&state, id).await }
    });
    slow.is_holding().await;
    // One whose turn is still coming is no trouble to tell of.
    let sending = crate::schedule::get_schedule_wire(&fixture.state, id)
        .await
        .unwrap();
    assert!(sending.undelivered.is_none());

    let state = restarted(&fixture).await;
    let run = latest_run(&state, id).await;
    assert_eq!(run.state, ScheduleRunState::Failed);
    assert_eq!(run.output_text.as_deref().map(str::trim), Some("report"));
    assert_eq!(statuses(&run), [Sent, Uncertain, Waiting]);
    let words = run.error_message.unwrap();
    assert!(words.contains("Swage stopped"), "{words}");
    assert!(
        words.contains("It may have arrived") && words.contains("Nothing has been sent there yet"),
        "{words}"
    );
    let listed = crate::schedule::get_schedule_wire(&state, id)
        .await
        .unwrap();
    assert_eq!(listed.undelivered.unwrap().deliveries.len(), 2);

    // What was never sent goes first. Only asking again, with nothing else
    // left, repeats the message that may have arrived.
    let again =
        async || send_run_again(&state, id, run.id, Default::default(), RouteCaller::PERSON).await;
    let left = again().await.unwrap_err().to_string();
    assert!(left.contains("It may have arrived"), "{left}");
    assert_eq!(slow.received().len(), 1);
    assert_eq!(last.received(), ["report"]);
    let done = again().await.unwrap();
    assert_eq!(statuses(&done), [Sent, Sent, Sent]);
    assert_eq!(done.state, ScheduleRunState::Completed);
    assert_eq!(slow.received(), ["report", "report"]);
    assert_eq!(first.received(), ["report"]);
    assert_eq!(last.received(), ["report"]);
    assert!(
        again()
            .await
            .unwrap_err()
            .to_string()
            .contains("nothing was sent again")
    );
    firing.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_message_that_may_have_arrived_waits_while_another_destination_refuses() {
    let fixture = fixture(0, |_| {}).await;
    let state = &fixture.state;
    let unsure = Destination::new([Status(504)]).await;
    let refuses = Destination::new([Status(503), Status(503)]).await;
    let id = schedule(state, "echo report", to(&[&unsure, &refuses])).await;
    let run = fixture.run(id).await;
    let again =
        async || send_run_again(state, id, run.id, Default::default(), RouteCaller::PERSON).await;

    again().await.unwrap_err();
    assert_eq!(statuses(&latest_run(state, id).await), [Uncertain, Failed]);
    again().await.unwrap_err();
    assert_eq!(statuses(&latest_run(state, id).await), [Uncertain, Sent]);
    assert_eq!(unsure.received().len(), 1);
    again().await.unwrap();
    assert_eq!(unsure.received().len(), 2);
    assert_eq!(refuses.received().len(), 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn word_of_a_failure_that_may_have_arrived_is_not_sent_by_the_next_run() {
    // Said by whoever answers, and left behind by a stopped gateway.
    for answer in [Status(504), Hold] {
        let fixture = fixture(0, |_| {}).await;
        let destination = Destination::new([answer]).await;
        let id = schedule(&fixture.state, "exit 4", to(&[&destination])).await;
        let state = if matches!(answer, Hold) {
            let state = fixture.state.clone();
            tokio::spawn(async move { crate::schedule::trigger_schedule(&state, id).await });
            destination.is_holding().await;
            restarted(&fixture).await
        } else {
            assert_eq!(statuses(&fixture.run(id).await), [Uncertain]);
            fixture.state.clone()
        };
        assert_eq!(statuses(&latest_run(&state, id).await), [Uncertain]);
        let trouble = swage_storage::ScheduleTrouble::ScriptFailed;
        assert!(
            state
                .storage
                .schedule_trouble_told(id, trouble)
                .await
                .unwrap()
        );
        assert_eq!(destination.received().len(), 1);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn only_an_address_that_could_not_have_the_message_is_said_not_to() {
    let fixture = fixture(0, |_| {}).await;
    let closing = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hangs_up = format!("http://{}/private-key", closing.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = closing.accept().await {
            use tokio::io::AsyncReadExt as _;
            let _ = stream.read(&mut [0; 64]).await;
        }
    });
    let gone = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let nobody = format!("http://{}", gone.local_addr().unwrap());
    drop(gone);
    let refuses = Destination::new([Status(503)]).await;
    let waits = Destination::new([Status(504)]).await;
    let mut routing = to(&[&refuses, &waits]);
    for url in [hangs_up, nobody] {
        routing
            .explicit_targets
            .extend(to_address(url).explicit_targets);
    }
    let run = fixture
        .run(schedule(&fixture.state, "echo report", routing).await)
        .await;
    assert_eq!(statuses(&run), [Failed, Uncertain, Uncertain, Failed]);
    let words = run.error_message.unwrap();
    assert!(words.contains("gave no answer"), "{words}");
    assert!(!words.contains("private-key"), "{words}");
}

#[tokio::test(flavor = "multi_thread")]
async fn stopping_the_agent_that_sends_again_begins_no_further_destination() {
    let fixture = fixture(0, |_| {}).await;
    let state = &fixture.state;
    let first = Destination::new([Status(503), Hold]).await;
    let second = Destination::new([Status(503)]).await;
    let id = schedule(state, "echo report", to(&[&first, &second])).await;
    let run = fixture.run(id).await;
    let call = tokio::spawn({
        let state = state.clone();
        async move { send_run_again(&state, id, run.id, Default::default(), an_agent()).await }
    });
    first.is_holding().await;
    call.abort();
    assert!(call.await.unwrap_err().is_cancelled());
    first.release.notify_one();

    has_stopped_sending(state, run.id).await;
    let stopped = latest_run(state, id).await;
    assert_eq!(statuses(&stopped), [Sent, Failed]);
    assert_eq!(second.received().len(), 1);
    send_run_again(state, id, run.id, Default::default(), RouteCaller::PERSON)
        .await
        .unwrap();
    assert_eq!(first.received().len(), 2);
    assert_eq!(second.received().len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_answer_about_a_run_says_what_it_sent_and_whether_its_session_is_there() {
    let fixture = fixture(1, |_| {}).await;
    let state = &fixture.state;
    let destination = Destination::new([Status(503), Status(503)]).await;
    let scripted = schedule(state, "echo report", to(&[&destination])).await;
    let run = crate::schedule::fire_now(state, scripted, RouteCaller::PERSON)
        .await
        .unwrap()
        .begun_within(state, Duration::from_secs(20))
        .await
        .unwrap();
    assert_eq!(run.state, ScheduleRunState::Failed);
    assert_eq!(statuses(&run), [Failed]);

    let mut with_agent = request("true", ScriptFollowUp::WakeAgent);
    with_agent.script = None;
    with_agent.routing = Some(to(&[&destination]));
    let id = crate::schedule::create_schedule(state, with_agent, ScheduleCreator::User)
        .await
        .unwrap()
        .id;
    let run = fixture.run(id).await;
    assert_eq!(statuses(&run), [Failed]);
    assert!(!run.session_deleted);
    fixture
        .storage
        .delete_session(run.session_id.unwrap())
        .await
        .unwrap();
    let sent = send_run_again(state, id, run.id, Default::default(), RouteCaller::PERSON)
        .await
        .unwrap();
    assert_eq!(statuses(&sent), [Sent]);
    assert!(sent.session_deleted);
}

#[tokio::test(flavor = "multi_thread")]
async fn each_deletion_of_an_agent_is_told_of_though_no_run_saw_it_restored() {
    let fixture = fixture(0, |_| {}).await;
    let state = &fixture.state;
    let restore = async || {
        crate::service::upsert_agent_definition(state, reader(), "test", None)
            .await
            .unwrap()
    };
    let delete = async || {
        crate::service::delete_agent_definition(state, "reader", None, "test", None)
            .await
            .unwrap()
    };
    restore().await;
    let mut as_reader = request("true", ScriptFollowUp::DeliverOutput);
    as_reader.session = SessionPolicy::Fresh {
        topic_id: None,
        agent_id: "reader".into(),
    };
    let id = crate::schedule::create_schedule(state, as_reader, ScheduleCreator::User)
        .await
        .unwrap()
        .id;
    delete().await;
    assert_eq!(fixture.run(id).await.deliveries.len(), 1);
    assert_eq!(fixture.run(id).await.deliveries.len(), 0);
    restore().await;
    delete().await;
    assert_eq!(fixture.run(id).await.deliveries.len(), 1);
    assert_eq!(fixture.run(id).await.deliveries.len(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn deleting_a_runs_conversation_lets_the_message_under_way_finish_and_sends_no_other() {
    for (addresses, state_of_run, sent) in [
        (2, ScheduleRunState::Failed, vec![Sent, Waiting]),
        // Everybody has the output, so the run did all it was to do.
        (1, ScheduleRunState::Completed, vec![Sent]),
    ] {
        let fixture = fixture(1, |_| {}).await;
        let state = &fixture.state;
        let first = Destination::new([Hold]).await;
        let second = Destination::new([]).await;
        let mut request = request("true", ScriptFollowUp::WakeAgent);
        request.script = None;
        request.routing = Some(to(&[&first, &second][..addresses]));
        let id = crate::schedule::create_schedule(state, request, ScheduleCreator::User)
            .await
            .unwrap()
            .id;
        let firing = tokio::spawn({
            let state = state.clone();
            async move { crate::schedule::trigger_schedule(&state, id).await }
        });
        first.is_holding().await;
        let sending = latest_run(state, id).await;
        let firing_run = sending.id;
        let session = sending.session_id.unwrap();
        assert!(fixture.storage.delete_session(session).await.unwrap());
        first.release.notify_one();
        firing.await.unwrap().unwrap();

        assert_eq!(second.received().len(), 0);
        let log = state.storage.list_delivery_records().await.unwrap();
        assert!(log.iter().any(|entry| entry.run_id == Some(firing_run)
            && entry.status == "sent"
            && entry.session_id.is_none()));
        let run = latest_run(state, id).await;
        assert_eq!(statuses(&run), sent);
        let recorded = state.storage.get_schedule_run(run.id).await.unwrap();
        assert_eq!(recorded.unwrap().state, state_of_run);
        if addresses == 2 {
            let reason = run.error_message.as_deref().unwrap();
            assert!(
                reason.contains("deleted") && reason.contains("Nothing has been sent"),
                "{reason}"
            );
            let done = send_run_again(state, id, run.id, Default::default(), RouteCaller::PERSON)
                .await
                .unwrap();
            assert_eq!(done.state, ScheduleRunState::Completed);
            assert_eq!(first.received().len(), 1);
            assert_eq!(second.received().len(), 1);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_shutdown_begins_no_further_part_and_keeps_those_that_arrived() {
    let mut fixture = fixture(0, |_| {}).await;
    let telegram = Destination::new([Hold]).await;
    let (id, [one, two, three]) = with_telegram(&mut fixture, &telegram).await;
    let firing = tokio::spawn({
        let state = fixture.state.clone();
        async move { crate::schedule::trigger_schedule(&state, id).await }
    });
    telegram.is_holding().await;
    let stopping = tokio::spawn({
        let state = fixture.state.clone();
        async move {
            crate::shutdown::shutdown_active_turns(&state).await;
            state.drain_sends().await;
        }
    });
    let started = async {
        while !fixture
            .state
            .turn_shutdown_started
            .load(std::sync::atomic::Ordering::Acquire)
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(20), started)
        .await
        .unwrap();
    telegram.release.notify_one();
    // Shutdown goes on only once the answer to the part under way is kept.
    stopping.await.unwrap();
    firing.await.unwrap().unwrap();
    assert_eq!(telegram.received(), std::slice::from_ref(&one));

    let mut state = restarted(&fixture).await;
    state.telegram = fixture.state.telegram.clone();
    let run = latest_run(&state, id).await;
    assert_eq!(statuses(&run), [Waiting]);
    assert!(run.deliveries[0].partly_received);
    let words = run.error_message.unwrap();
    assert!(
        words.contains("The first part of the message arrived")
            && !words.contains("Nothing has been sent"),
        "{words}"
    );
    let done = send_run_again(&state, id, run.id, Default::default(), RouteCaller::PERSON)
        .await
        .unwrap();
    assert_eq!(done.state, ScheduleRunState::Completed);
    assert_eq!(telegram.received(), [one, two, three]);
}

#[tokio::test(flavor = "multi_thread")]
async fn stopping_the_agent_that_sends_again_begins_no_further_part() {
    let mut fixture = fixture(0, |_| {}).await;
    let telegram = Destination::new([Status(429), Hold]).await;
    let (id, [one, two, three]) = with_telegram(&mut fixture, &telegram).await;
    let state = &fixture.state;
    let run = fixture.run(id).await;
    let call = tokio::spawn({
        let state = state.clone();
        async move { send_run_again(&state, id, run.id, Default::default(), an_agent()).await }
    });
    telegram.is_holding().await;
    call.abort();
    assert!(call.await.unwrap_err().is_cancelled());
    telegram.release.notify_one();
    has_stopped_sending(state, run.id).await;

    let stopped = latest_run(state, id).await;
    assert_eq!(statuses(&stopped), [Waiting]);
    assert!(stopped.deliveries[0].partly_received);
    send_run_again(state, id, run.id, Default::default(), RouteCaller::PERSON)
        .await
        .unwrap();
    assert_eq!(
        telegram.received(),
        [&one, &one, &two, &three].map(String::clone)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn one_destination_can_be_sent_to_while_another_keeps_refusing() {
    let fixture = fixture(0, |_| {}).await;
    let state = &fixture.state;
    let has_it = Destination::new([]).await;
    let unsure = Destination::new([Status(504)]).await;
    let refuses = Destination::new([Status(503)]).await;
    let id = schedule(state, "echo report", to(&[&has_it, &unsure, &refuses])).await;
    let run = fixture.run(id).await;
    let next = |run: &wire::ScheduleRun| -> Vec<bool> {
        run.deliveries.iter().map(|one| one.next_to_send).collect()
    };
    assert_eq!(statuses(&run), [Sent, Uncertain, Failed]);
    assert_eq!(next(&run), [false, false, true]);

    let to_one = async |position| {
        send_run_again(
            state,
            id,
            run.id,
            wire::SendRunAgainRequest {
                destination: Some(position),
                ..Default::default()
            },
            RouteCaller::PERSON,
        )
        .await
    };
    for (position, why) in [(0, "lacks nothing"), (3, "no destination 3")] {
        let refused = to_one(position).await.unwrap_err().to_string();
        assert!(refused.contains(why), "{refused}");
    }
    // The one asked for has it now, whatever another still lacks.
    let sent = to_one(1).await.unwrap();
    assert_eq!(statuses(&sent), [Sent, Sent, Failed]);
    assert_eq!(sent.state, ScheduleRunState::Failed);
    assert_eq!(next(&sent), [false, false, true]);
    assert_eq!(
        [&has_it, &unsure, &refuses].map(|one| one.received().len()),
        [1, 2, 1]
    );
    let done = to_one(2).await.unwrap();
    assert_eq!(done.state, ScheduleRunState::Completed);
    assert_eq!(next(&done), [false, false, false]);
}

async fn retry_from_page(
    state: &AppState,
    run: &wire::ScheduleRun,
    page: &serde_json::Value,
) -> Result<crate::error::Json<wire::ScheduleRun>, crate::error::ApiError> {
    use crate::error::{Json, Path};
    use crate::handlers::schedules::send_schedule_run_again;
    use axum::extract::State;

    send_schedule_run_again(
        State(state.clone()),
        RouteCaller::PERSON,
        Path((run.schedule_id, run.id)),
        Some(Json(serde_json::from_value(page.clone()).unwrap())),
    )
    .await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_retry_from_an_open_page_cannot_move_on_to_an_uncertain_address() {
    let fixture = fixture(0, |_| {}).await;
    let state = &fixture.state;
    let unsure = Destination::new([Status(504)]).await;
    let refuses = Destination::new([Status(503)]).await;
    let id = schedule(state, "echo report", to(&[&unsure, &refuses])).await;
    let run = fixture.run(id).await;
    let page = serde_json::json!({"expected": [{"position": 1, "at": run.deliveries[1].at}]});
    let retry = async || retry_from_page(state, &run, &page).await;
    // Two pages saw the same choice. The first clears the refusal.
    assert!(retry().await.is_err());
    assert_eq!(statuses(&latest_run(state, id).await), [Uncertain, Sent]);
    let stale = retry().await;
    assert_eq!(unsure.received().len(), 1);
    assert_eq!(refuses.received().len(), 2);
    assert!(stale.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_page_that_read_while_sending_is_told_when_it_can_retry() {
    use swage_protocol::client::websocket::ServerEvent;

    let fixture = fixture(0, |_| {}).await;
    let state = &fixture.state;
    for only_second in [false, true] {
        let refuses = Destination::new([Status(503), Status(429)]).await;
        let slow = Destination::new([Status(503), Hold]).await;
        let id = schedule(state, "echo report", to(&[&refuses, &slow])).await;
        let run = fixture.run(id).await;
        let second = serde_json::json!({"position": 1, "at": run.deliveries[1].at});
        let page = if only_second {
            serde_json::json!({"destination": 1, "expected": [second]})
        } else {
            serde_json::json!({"expected": [{"position": 0, "at": run.deliveries[0].at}, second]})
        };

        let other_page = async {
            slow.is_holding().await;
            // The first address still needs the message, but a second
            // retry must wait for the answer from the other address.
            let during = latest_run(state, id).await;
            assert_eq!(
                statuses(&during),
                [Failed, wire::RunDeliveryStatus::Sending]
            );
            assert!(!during.deliveries.iter().any(|one| one.next_to_send));
            let mut events = state.broadcast.subscribe();
            slow.release.notify_one();

            // Like the page, read again only when the gateway tells us to.
            loop {
                if matches!(events.recv().await.unwrap(), ServerEvent::SchedulesChanged) {
                    let refreshed = latest_run(state, id).await;
                    if refreshed.deliveries[0].next_to_send {
                        assert_eq!(statuses(&refreshed), [Failed, Sent]);
                        assert!(!refreshed.deliveries[1].next_to_send);
                        break;
                    }
                }
            }
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(20), async {
            tokio::join!(retry_from_page(state, &run, &page), other_page)
        })
        .await
        .expect("the other page learns when it can retry the refusal");
        assert_eq!(result.is_ok(), only_second);
        assert_eq!(refuses.received().len(), if only_second { 1 } else { 2 });
        assert_eq!(slow.received().len(), 2);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refusal_that_became_uncertain_needs_another_look_even_at_the_same_address() {
    let fixture = fixture(0, |_| {}).await;
    let state = &fixture.state;
    let address = Destination::new([Status(503), Status(504)]).await;
    let id = schedule(state, "echo report", to(&[&address])).await;
    let run = fixture.run(id).await;
    let page = serde_json::json!({"destination": 0, "expected": [{"position": 0, "at": run.deliveries[0].at}]});
    let retry = async || retry_from_page(state, &run, &page).await;
    assert!(retry().await.is_err());
    assert_eq!(statuses(&latest_run(state, id).await), [Uncertain]);
    assert!(retry().await.is_err());
    assert_eq!(address.received().len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_retry_cannot_rule_out_an_earlier_delivery() {
    let fixture = fixture(0, |_| {}).await;
    let destination = Destination::new([Status(504), Status(403)]).await;
    let state = &fixture.state;
    let id = schedule(state, "echo report", to(&[&destination])).await;
    let run = fixture.run(id).await;
    assert_eq!(statuses(&run), [Uncertain]);
    let error = send_run_again(state, id, run.id, Default::default(), RouteCaller::PERSON)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("may have arrived"));
    assert_eq!(statuses(&latest_run(state, id).await), [Uncertain]);
    assert_eq!(destination.received(), ["report", "report"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_retry_masks_a_secret_registered_since_the_first_request() {
    let fixture = fixture(0, |_| {}).await;
    let destination = Destination::new([Status(403)]).await;
    let state = &fixture.state;
    let id = schedule(state, "echo report swordfish-4711", to(&[&destination])).await;
    let run = fixture.run(id).await;
    assert_eq!(destination.received(), ["report swordfish-4711"]);
    state
        .storage
        .registered_secret_values()
        .replace(vec!["swordfish-4711".into()]);
    send_run_again(state, id, run.id, Default::default(), RouteCaller::PERSON)
        .await
        .unwrap();
    let received = destination.received();
    assert_eq!(received.len(), 2);
    assert!(received[1].starts_with("report"));
    assert!(!received[1].contains("swordfish-4711"));
}

#[tokio::test(flavor = "multi_thread")]
async fn stopping_while_recording_a_send_leaves_the_destination_waiting() {
    use std::sync::atomic::Ordering;

    let fixture = fixture(0, |_| {}).await;
    let destination = Destination::new([Status(403)]).await;
    let state = &fixture.state;
    let id = schedule(state, "echo report", to(&[&destination])).await;
    let run = fixture.run(id).await;
    let deliveries = state.storage.list_run_deliveries(run.id).await.unwrap();
    let stop = CancellationToken::new();
    // Hold the same connection the sender needs to record its attempt.
    let sending = send(state, id, deliveries, Some(problem), Until::Stopped(&stop));
    tokio::pin!(sending);
    fixture
        .storage
        .with_conn(|_| {
            use futures::FutureExt;
            assert!(sending.as_mut().now_or_never().is_none());
            state.turn_shutdown_started.store(true, Ordering::Release);
            Ok(())
        })
        .await
        .unwrap();
    sending.await;
    assert_eq!(destination.received(), ["report"]);
    assert_eq!(statuses(&latest_run(state, id).await), [Failed]);
}

#[tokio::test(flavor = "multi_thread")]
async fn deleting_a_schedule_does_not_turn_its_uncertain_delivery_into_a_chat_reply() {
    let mut fixture = fixture(0, |_| {}).await;
    let telegram = Destination::new([Status(504)]).await;
    let (id, _) = with_telegram(&mut fixture, &telegram).await;
    assert_eq!(statuses(&fixture.run(id).await), [Uncertain]);
    assert!(fixture.state.storage.delete_schedule(id).await.unwrap());
    let statuses = crate::channel_gateway::list_channel_statuses(&fixture.state)
        .await
        .unwrap();
    assert!(
        statuses
            .channels
            .iter()
            .all(|channel| channel.uncertain_replies.is_none())
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cut_short_answer_is_kept_but_only_the_failure_notice_goes_out() {
    use swage_core::{FinishReason, StreamChunk};
    for queued in [false, true] {
        let fixture = fixture(0, |_| {}).await;
        let (state, session_id) = crate::test_support::make_state_with_storage_and_root(
            vec![
                StreamChunk::Delta {
                    content: "unfinished report".into(),
                },
                StreamChunk::Done {
                    finish_reason: Some(FinishReason::Length),
                },
            ],
            fixture.storage.clone(),
            None,
        )
        .await;
        let destination = Destination::new([Status(503)]).await;
        let mut requested = request("true", ScriptFollowUp::WakeAgent);
        requested.script = None;
        requested.session = SessionPolicy::Continuation { session_id };
        requested.routing = Some(to(&[&destination]));
        let id = crate::schedule::create_schedule(&state, requested, ScheduleCreator::User)
            .await
            .unwrap()
            .id;
        if queued {
            state
                .occupy_session(session_id, CancellationToken::new())
                .await;
        }
        let first = crate::schedule::trigger_schedule(&state, id)
            .await
            .unwrap()
            .run;
        if queued {
            assert_eq!(first.state, ScheduleRunState::Pending);
            state.vacate_session(session_id).await;
            let _ = crate::turn_queue::drain_queue(&state, session_id).await;
        }
        let run = latest_run(&state, id).await;
        assert_eq!(run.state, ScheduleRunState::Failed);
        assert_eq!(run.output_text.as_deref(), Some("unfinished report"));
        assert_eq!(statuses(&run), [Failed]);
        let notice = destination.received();
        assert_eq!(notice.len(), 1);
        assert!(!notice[0].contains("unfinished report"));
        assert!(notice[0].contains("cut short"));
        let sent = send_run_again(&state, id, run.id, Default::default(), RouteCaller::PERSON)
            .await
            .unwrap();
        assert_eq!(statuses(&sent), [Sent]);
        assert_eq!(sent.state, ScheduleRunState::Failed);
        assert_eq!(sent.error_message, run.error_message);
        assert_eq!(
            destination.received(),
            [notice[0].clone(), notice[0].clone()]
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_telegram_retry_masks_a_new_secret_across_parts_and_keeps_the_new_boundary() {
    let mut fixture = fixture(0, |_| {}).await;
    let telegram = Destination::new([Status(403), Status(200), Status(403)]).await;
    let (id, _) = with_telegram(&mut fixture, &telegram).await;
    let report = format!("{}swordfish-4711{}", "x".repeat(4090), "ü".repeat(80));
    std::fs::write(fixture._dir.path().join("report"), &report).unwrap();
    let run = fixture.run(id).await;
    assert_eq!(statuses(&run), [Failed]);

    let state = &fixture.state;
    state
        .storage
        .registered_secret_values()
        .replace(vec!["swordfish-4711".into()]);
    let again =
        async || send_run_again(state, id, run.id, Default::default(), RouteCaller::PERSON).await;
    assert!(again().await.is_err());
    let done = again().await.unwrap();
    assert_eq!(statuses(&done), [Sent]);
    let received = telegram.received();
    assert_eq!(received.len(), 4);
    assert_eq!(received[2], received[3]);
    let delivered = [&received[1][..], &received[3][..]].concat();
    assert!(delivered.starts_with(&"x".repeat(4090)));
    assert!(delivered.ends_with(&"ü".repeat(80)));
    assert!(!delivered.contains("swordfish"));
    assert!(!delivered.contains("4711"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_secret_across_a_receipt_never_starts_the_message_over() {
    let mut fixture = fixture(0, |_| {}).await;
    let telegram = Destination::new([Status(200), Status(504)]).await;
    let (id, _) = with_telegram(&mut fixture, &telegram).await;
    let report = format!("{}swordfish-4711 and more", "x".repeat(4090));
    std::fs::write(fixture._dir.path().join("report"), &report).unwrap();
    let run = fixture.run(id).await;
    assert_eq!(statuses(&run), [Uncertain]);
    let state = &fixture.state;
    state
        .storage
        .registered_secret_values()
        .replace(vec!["swordfish-4711".into()]);
    let error = send_run_again(state, id, run.id, Default::default(), RouteCaller::PERSON)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("secret"));
    assert_eq!(telegram.received().len(), 2);
    let after = latest_run(state, id).await;
    assert_eq!(statuses(&after), [Uncertain]);
    assert!(after.deliveries[0].partly_received);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_queued_report_never_goes_to_a_destination_added_after_start_and_respects_withdrawals() {
    use swage_core::{FinishReason, StreamChunk};
    use swage_storage::ScheduleStore;

    let dir = tempfile::tempdir().unwrap();
    let store_path = dir.path().join("swage.db");
    let storage = Arc::new(swage_storage::SqliteStorage::open(&store_path).unwrap());
    let (state, session_id) = crate::test_support::make_state_with_storage_and_root(
        vec![
            StreamChunk::Delta {
                content: "Report for A".into(),
            },
            StreamChunk::Done {
                finish_reason: Some(FinishReason::Stop),
            },
        ],
        storage.clone(),
        None,
    )
    .await;

    let first = Destination::new([]).await;
    let second = Destination::new([]).await;
    let mut create = request("true", ScriptFollowUp::WakeAgent);
    create.message = "Prepare report A".into();
    create.script = None;
    create.session = SessionPolicy::Continuation { session_id };
    create.routing = Some(to(&[&first]));
    let id = crate::schedule::create_schedule(&state, create, ScheduleCreator::User)
        .await
        .unwrap()
        .id;

    // 1. Replace A with B while the run is queued behind a busy conversation,
    //    then restart the store before draining.
    state
        .occupy_session(session_id, CancellationToken::new())
        .await;
    let queued = crate::schedule::trigger_schedule(&state, id)
        .await
        .unwrap()
        .run;
    assert_eq!(queued.state, ScheduleRunState::Pending);

    crate::schedule::update_schedule(
        &state,
        id,
        wire::UpdateScheduleRequest {
            message: Some("Prepare unrelated report B".into()),
            routing: Some(to(&[&second])),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    // Reopen the SQLite store to prove the run's authorised destinations and
    // instructions survive a restart while queued.
    drop(state);
    drop(storage);
    let reopened = Arc::new(swage_storage::SqliteStorage::open(&store_path).unwrap());
    let (restarted_state, _) = crate::test_support::make_state_with_storage_and_root(
        vec![
            StreamChunk::Delta {
                content: "Report for A".into(),
            },
            StreamChunk::Done {
                finish_reason: Some(FinishReason::Stop),
            },
        ],
        reopened.clone(),
        None,
    )
    .await;
    assert_eq!(
        reopened
            .recover_incomplete_schedule_runs(crate::shutdown::SCHEDULE_INTERRUPTION_REASON)
            .await
            .unwrap(),
        0,
        "a queued run still in turn_queue is left to its drain"
    );

    let _ = crate::turn_queue::drain_queue(&restarted_state, session_id).await;

    assert!(
        second.received().is_empty(),
        "an address added after authorisation must never receive an older run"
    );
    assert!(
        first.received().is_empty(),
        "a withdrawn destination must not receive the output automatically"
    );
    let settled = latest_run(&restarted_state, id).await;
    assert_eq!(settled.state, ScheduleRunState::Failed);
    assert_eq!(settled.output_text.as_deref(), Some("Report for A"));
    assert_eq!(statuses(&settled), [Failed]);
    let problem = settled.deliveries[0].problem.as_deref().unwrap_or_default();
    assert!(
        problem.contains("removed from the schedule"),
        "withheld delivery must explain why it needs a new decision: {problem}"
    );
    let recorded = reopened
        .get_schedule_run(settled.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(recorded.instructions.as_deref(), Some("Prepare report A"));

    // An explicit Send again delivers only to the run's original destination A.
    let resent = send_run_again(
        &restarted_state,
        id,
        settled.id,
        Default::default(),
        RouteCaller::PERSON,
    )
    .await
    .unwrap();
    assert_eq!(resent.state, ScheduleRunState::Completed);
    assert_eq!(first.received(), ["Report for A"]);
    assert!(second.received().is_empty());

    // 2. Keep B and add a third destination C while a second run is queued:
    //    B still receives the report, while newly added C receives nothing.
    let third = Destination::new([]).await;
    let (state2, _) = crate::test_support::make_state_with_storage_and_root(
        vec![
            StreamChunk::Delta {
                content: "Report for B".into(),
            },
            StreamChunk::Done {
                finish_reason: Some(FinishReason::Stop),
            },
        ],
        reopened.clone(),
        None,
    )
    .await;
    state2
        .occupy_session(session_id, CancellationToken::new())
        .await;
    let queued2 = crate::schedule::trigger_schedule(&state2, id)
        .await
        .unwrap()
        .run;
    assert_eq!(queued2.state, ScheduleRunState::Pending);

    crate::schedule::update_schedule(
        &state2,
        id,
        wire::UpdateScheduleRequest {
            routing: Some(to(&[&second, &third])),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    state2.vacate_session(session_id).await;
    let _ = crate::turn_queue::drain_queue(&state2, session_id).await;

    assert_eq!(second.received(), ["Report for B"]);
    assert!(
        third.received().is_empty(),
        "an address added beside an existing destination must not receive an older run"
    );
    let settled2 = latest_run(&state2, id).await;
    assert_eq!(settled2.state, ScheduleRunState::Completed);
    assert_eq!(statuses(&settled2), [Sent]);
}

#[tokio::test(flavor = "multi_thread")]
async fn repeated_agent_failures_tell_destinations_once_until_a_run_works_and_stops_stay_quiet() {
    use swage_core::{FinishReason, StreamChunk};

    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    let rounds = vec![
        vec![StreamChunk::Error {
            message: "provider down 1".into(),
        }],
        vec![StreamChunk::Error {
            message: "provider down 2".into(),
        }],
        vec![StreamChunk::Error {
            message: "provider down 3".into(),
        }],
        vec![
            StreamChunk::Delta {
                content: "Back to normal".into(),
            },
            StreamChunk::Done {
                finish_reason: Some(FinishReason::Stop),
            },
        ],
        vec![StreamChunk::Error {
            message: "provider down again".into(),
        }],
    ];
    let provider = Arc::new(crate::test_support::MultiRoundMockProvider::new(rounds));
    let state = AppState::for_test(
        storage.clone(),
        storage.clone(),
        provider,
        Default::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let destination = Destination::new([]).await;
    let mut create = request("true", ScriptFollowUp::WakeAgent);
    create.script = None;
    create.routing = Some(to(&[&destination]));
    let id = crate::schedule::create_schedule(&state, create, ScheduleCreator::User)
        .await
        .unwrap()
        .id;

    // 1. First agent failure notifies the destination.
    let first = crate::schedule::trigger_schedule(&state, id)
        .await
        .unwrap()
        .run;
    assert_eq!(first.state, ScheduleRunState::Failed);
    assert_eq!(destination.received().len(), 1);
    assert!(destination.received()[0].contains("will not be sent another message"));

    // 2. Second consecutive failure stays quiet.
    let second = crate::schedule::trigger_schedule(&state, id)
        .await
        .unwrap()
        .run;
    assert_eq!(second.state, ScheduleRunState::Failed);
    assert!(second.deliveries.is_empty());
    assert_eq!(destination.received().len(), 1);

    // 3. A run stopped by the person sends no notice and does not clear the
    //    ongoing failure row.
    let stopping_provider = Arc::new(crate::test_support::EmptyPendingProvider {
        stream_polled: Arc::new(tokio::sync::Notify::new()),
    });
    let polled = Arc::clone(&stopping_provider.stream_polled);
    let stopping_state = AppState::for_test(
        storage.clone(),
        storage.clone(),
        stopping_provider,
        Default::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let firing = tokio::spawn({
        let stopping_state = stopping_state.clone();
        async move { crate::schedule::trigger_schedule(&stopping_state, id).await }
    });
    polled.notified().await;
    let running = latest_run(&stopping_state, id).await;
    crate::turn::cancel_turn(&stopping_state, running.session_id.unwrap())
        .await
        .unwrap();
    let cancelled = firing.await.unwrap().unwrap().run;
    assert_eq!(cancelled.state, ScheduleRunState::Failed);
    assert!(cancelled.deliveries.is_empty());
    assert_eq!(destination.received().len(), 1);

    // 4. Another failure after the stop is still suppressed.
    let third = crate::schedule::trigger_schedule(&state, id)
        .await
        .unwrap()
        .run;
    assert_eq!(third.state, ScheduleRunState::Failed);
    assert!(third.deliveries.is_empty());
    assert_eq!(destination.received().len(), 1);

    // 5. A working run sends its output and clears the failure suppression.
    let worked = crate::schedule::trigger_schedule(&state, id)
        .await
        .unwrap()
        .run;
    assert_eq!(worked.state, ScheduleRunState::Completed);
    assert_eq!(destination.received().len(), 2);
    assert_eq!(destination.received()[1], "Back to normal");

    // 6. A new failure after the working run notifies again.
    let fourth = crate::schedule::trigger_schedule(&state, id)
        .await
        .unwrap()
        .run;
    assert_eq!(fourth.state, ScheduleRunState::Failed);
    assert_eq!(destination.received().len(), 3);
    assert!(destination.received()[2].contains("turn failed"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_run_without_snapshotted_routing_never_sends_to_a_destination_added_before_upgrade() {
    use swage_core::{FinishReason, StreamChunk};
    use swage_storage::{DeliveryStore, NewTurn, ScheduleStore, TurnState, TurnStore};
    use swage_tool::admission::Admission;

    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("swage.db");
    let storage = Arc::new(swage_storage::SqliteStorage::open(&db_path).unwrap());
    let state = AppState::for_test(
        storage.clone(),
        storage.clone(),
        Arc::new(crate::test_support::MultiRoundMockProvider::new(vec![
            vec![
                StreamChunk::Delta {
                    content: "Pre-upgrade report".into(),
                },
                StreamChunk::Done {
                    finish_reason: Some(FinishReason::Stop),
                },
            ],
        ])),
        Default::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let destination_b = Destination::new([]).await;
    let topic = storage.general_scope().await.unwrap();
    let session = storage
        .create_session(swage_storage::fixtures::new_session(topic.id))
        .await
        .unwrap();
    let thread = swage_storage::ThreadStore::create(
        storage.as_ref(),
        swage_storage::model::NewThread {
            session_id: session.id,
            agent_id: session.agent_id.clone(),
        },
    )
    .await
    .unwrap();
    let mut create = request("true", ScriptFollowUp::WakeAgent);
    create.script = None;
    create.message = "Edited instructions for B".into();
    create.session = wire::SessionPolicy::Continuation {
        session_id: session.id,
    };
    create.routing = Some(to(&[&destination_b]));
    let schedule = crate::schedule::create_schedule(&state, create, ScheduleCreator::User)
        .await
        .unwrap();

    // Simulate a run carried forward from 0.5.0 whose instructions and
    // delivery_json columns are NULL while the schedule already points to B.
    let run = storage
        .create_schedule_run(swage_storage::NewScheduleRun::pending(
            schedule.id,
            swage_storage::ScheduleRunTrigger::Manual,
            None,
        ))
        .await
        .unwrap();
    storage
        .update_schedule_run(
            run.id,
            swage_storage::ScheduleRunUpdate {
                session_id: Some(session.id),
                state: Some(ScheduleRunState::Running),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let raw = rusqlite::Connection::open(&db_path).unwrap();
    raw.execute(
        "UPDATE schedule_runs SET instructions = NULL, delivery_json = NULL WHERE id = ?1",
        [run.id.to_string()],
    )
    .unwrap();
    drop(raw);

    let mut completed_turn = storage
        .create_turn(NewTurn {
            thread_id: thread.id,
            agent_id: session.agent_id.clone(),
            state: TurnState::Completed,
            user_input: Some("Old brief for A".into()),
            parent_turn_id: None,
        })
        .await
        .unwrap();
    completed_turn.assistant_response = Some("Pre-upgrade report".into());

    crate::schedule::settle_queued_run(&state, run.id, &completed_turn)
        .await
        .unwrap();

    assert!(
        destination_b.received().is_empty(),
        "destination B added before upgrade must never receive a pre-upgrade run's report"
    );
    let settled = storage.get_schedule_run(run.id).await.unwrap().unwrap();
    assert_eq!(settled.state, ScheduleRunState::Failed);
    assert_eq!(settled.output_text.as_deref(), Some("Pre-upgrade report"));
    let reason = settled
        .error_message
        .as_deref()
        .expect("run should explain why nothing was sent");
    assert!(
        reason.contains("before Swage recorded its authorised destinations"),
        "{reason}"
    );

    // Asking to send a pre-upgrade run again must never display the edited
    // schedule instructions as if they were the run's own instructions.
    let retry_run = storage
        .create_schedule_run(swage_storage::NewScheduleRun::pending(
            schedule.id,
            swage_storage::ScheduleRunTrigger::Manual,
            None,
        ))
        .await
        .unwrap();
    storage
        .begin_schedule_deliveries(NewScheduleDeliveries {
            run_id: retry_run.id,
            session_id: Some(session.id),
            turn_id: None,
            targets: vec![
                serde_json::to_value(DeliveryTarget::Webhook {
                    url: destination_b.url.clone(),
                })
                .unwrap(),
            ],
            withdrawn: vec![(0, WITHDRAWN_DESTINATION_REASON.into())],
            content: "Old output from 0.5.0".into(),
            is_output: true,
        })
        .await
        .unwrap();
    storage
        .update_schedule_run(
            retry_run.id,
            swage_storage::ScheduleRunUpdate {
                state: Some(ScheduleRunState::Failed),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let raw = rusqlite::Connection::open(&db_path).unwrap();
    raw.execute(
        "UPDATE schedule_runs SET instructions = NULL, delivery_json = NULL WHERE id = ?1",
        [retry_run.id.to_string()],
    )
    .unwrap();
    drop(raw);

    let mut reg = swage_tool::registry::ToolRegistry::new();
    reg.register_builtin(Arc::new(crate::tool::schedule::ScheduleTool))
        .unwrap();
    let dispatcher = crate::tool::ToolDispatcher::new(
        Arc::new(reg),
        swage_tool::permission::PermissionConfig {
            allow: vec!["*".into()],
            require_approval: vec![swage_tool::permission::RequireApprovalEntry {
                tool_name: "schedule".into(),
                ..Default::default()
            }],
            ..Default::default()
        },
        Arc::new(swage_tool::rate_limit::RateLimiter::new()),
        swage_tool::rate_limit::RateLimitConfig::default(),
        Arc::new(swage_safety::LeakDetector::default()),
        false,
    );
    let params = serde_json::json!({
        "action": "send_again",
        "schedule_id": schedule.id.to_string(),
        "run_id": retry_run.id.to_string(),
    });
    let base = swage_tool::context::MockToolContext {
        agent_id: session.agent_id.clone(),
        session_id: session.id.to_string(),
        working_directory: std::env::temp_dir(),
        allowed_paths: vec![],
        user_info: None,
        call_id: None,
        turn_id: None,
    };
    let (events, _) = tokio::sync::mpsc::unbounded_channel();
    let ctx = crate::tool_executor::GatewayToolContext::new(
        &base,
        events,
        Arc::clone(&storage) as Arc<dyn Storage>,
    )
    .with_app_state(Some(state.clone()))
    .of_turn(crate::turn::TurnAccess::for_tests(
        &state,
        session.id,
        state.active_config().permission_choice(),
    ))
    .with_call_admission(Admission::default());
    let paused = dispatcher
        .dispatch("schedule", params.clone(), &ctx, &session.agent_id)
        .await
        .unwrap_err();
    let swage_core::ToolError::RequiresApproval { call } = paused else {
        panic!("expected RequiresApproval for send_again");
    };
    let asked = dispatcher
        .approval_prompt("schedule", None, &params, &ctx)
        .await;
    let worded = crate::question::wording::in_words_for_schedule(
        &state,
        session.id,
        &session.agent_id,
        None,
        &call.subject,
        Some(&("schedule".into(), params)),
        asked,
    )
    .await;
    assert!(
        worded.contains("Old output from 0.5.0")
            && worded.contains("Not recorded for this run")
            && !worded.contains("Edited instructions for B"),
        "pre-upgrade send_again must not substitute edited schedule instructions: {worded}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_destination_withdrawn_while_an_earlier_destination_is_receiving_is_not_sent_automatically()
 {
    let fixture = fixture(0, |_| {}).await;
    let first = Destination::new([Hold]).await;
    let second = Destination::new([]).await;
    let id = schedule(&fixture.state, "echo report", to(&[&first, &second])).await;

    let running = tokio::spawn({
        let state = fixture.state.clone();
        async move { crate::schedule::trigger_schedule(&state, id).await }
    });
    first.is_holding().await;

    // Remove the second destination while the first request is still open.
    crate::schedule::update_schedule(
        &fixture.state,
        id,
        wire::UpdateScheduleRequest {
            routing: Some(to(&[&first])),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    first.release.notify_one();

    let settled = running.await.unwrap().unwrap().run;
    assert_eq!(first.received(), ["report"]);
    assert!(
        second.received().is_empty(),
        "a destination removed while an earlier one was receiving must not be sent automatically"
    );
    assert_eq!(settled.state, ScheduleRunState::Failed);
    assert_eq!(settled.deliveries.len(), 2);
    assert_eq!(settled.deliveries[0].status, Sent);
    assert_eq!(settled.deliveries[1].status, Failed);
    assert!(settled.deliveries[1].next_to_send);
    let problem = settled.deliveries[1]
        .problem
        .as_deref()
        .expect("withdrawn destination must explain why it was held back");
    assert!(problem.contains("removed from the schedule"), "{problem}");

    // Explicitly asking to send again still delivers to the withdrawn target.
    let retried = send_run_again(
        &fixture.state,
        id,
        settled.id,
        wire::SendRunAgainRequest {
            destination: Some(1),
            ..Default::default()
        },
        RouteCaller::PERSON,
    )
    .await
    .unwrap();
    assert_eq!(second.received(), ["report"]);
    assert_eq!(retried.state, ScheduleRunState::Completed);
}

#[tokio::test(flavor = "multi_thread")]
async fn two_schedules_waiting_behind_a_busy_conversation_run_in_separate_turns_and_do_not_cross_deliver()
 {
    use swage_core::{FinishReason, StreamChunk};

    let fixture = fixture(0, |_| {}).await;
    let (provider, captured) = crate::test_support::CapturingMultiRoundProvider::new(vec![
        vec![
            StreamChunk::Delta {
                content: "Report for A".into(),
            },
            StreamChunk::Done {
                finish_reason: Some(FinishReason::Stop),
            },
        ],
        vec![
            StreamChunk::Delta {
                content: "Report for B".into(),
            },
            StreamChunk::Done {
                finish_reason: Some(FinishReason::Stop),
            },
        ],
    ]);
    let (state, session_id) = crate::test_support::make_state_with_provider_and_root(
        Arc::new(provider),
        fixture.storage.clone(),
        None,
    )
    .await;

    let recipient_a = Destination::new([]).await;
    let recipient_b = Destination::new([]).await;

    let mut create_a = request("true", ScriptFollowUp::WakeAgent);
    create_a.message = "Prepare report A".into();
    create_a.script = None;
    create_a.session = SessionPolicy::Continuation { session_id };
    create_a.routing = Some(to(&[&recipient_a]));
    let id_a = crate::schedule::create_schedule(&state, create_a, ScheduleCreator::User)
        .await
        .unwrap()
        .id;

    let mut create_b = request("true", ScriptFollowUp::WakeAgent);
    create_b.message = "Prepare report B".into();
    create_b.script = None;
    create_b.session = SessionPolicy::Continuation { session_id };
    create_b.routing = Some(to(&[&recipient_b]));
    let id_b = crate::schedule::create_schedule(&state, create_b, ScheduleCreator::User)
        .await
        .unwrap()
        .id;

    // Hold the session busy and fire both schedules so both wait in turn_queue.
    state
        .occupy_session(session_id, tokio_util::sync::CancellationToken::new())
        .await;
    let queued_a = crate::schedule::trigger_schedule(&state, id_a)
        .await
        .unwrap()
        .run;
    let queued_b = crate::schedule::trigger_schedule(&state, id_b)
        .await
        .unwrap()
        .run;
    assert_eq!(queued_a.state, ScheduleRunState::Pending);
    assert_eq!(queued_b.state, ScheduleRunState::Pending);

    // Withdraw A's recipient before the conversation frees up.
    crate::schedule::update_schedule(
        &state,
        id_a,
        wire::UpdateScheduleRequest {
            routing: Some(DeliveryRoutingRequest {
                deliver_to_origin: false,
                home_target: None,
                explicit_targets: Vec::new(),
                store_local_output: true,
            }),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    state.vacate_session(session_id).await;
    let _ = crate::turn_queue::drain_queue(&state, session_id).await;

    // Wait for both runs to settle (Turn 1 hands off to Turn 2 via spawn_drain_after).
    let settled_b = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let run = latest_run(&state, id_b).await;
            if !matches!(
                run.state,
                ScheduleRunState::Pending | ScheduleRunState::Running
            ) {
                return run;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("second queued schedule run should settle on its own turn");
    let settled_a = latest_run(&state, id_a).await;

    assert_ne!(
        settled_a.turn_id, settled_b.turn_id,
        "each queued schedule run must execute in its own turn"
    );
    assert!(
        recipient_a.received().is_empty(),
        "withdrawn recipient A must receive nothing"
    );
    assert_eq!(
        recipient_b.received(),
        ["Report for B"],
        "recipient B must receive only B's report and never A's"
    );
    assert_eq!(settled_a.state, ScheduleRunState::Failed);
    assert_eq!(settled_b.state, ScheduleRunState::Completed);

    let requests = captured.lock().unwrap();
    assert_eq!(requests.len(), 2, "expected two separate provider rounds");
    let first_prompt = requests[0]
        .messages
        .iter()
        .map(|m| m.text_content())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(first_prompt.contains("Prepare report A"), "{first_prompt}");
    assert!(
        !first_prompt.contains("Prepare report B"),
        "first turn must not combine B's brief into A's turn: {first_prompt}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_telegram_destination_withdrawn_while_get_me_is_in_flight_is_not_sent() {
    let sent = Arc::new(Mutex::new(Vec::<String>::new()));
    let holding = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let app = axum::Router::new()
        .route(
            "/{token}/getMe",
            axum::routing::post({
                let (holding, release) = (Arc::clone(&holding), Arc::clone(&release));
                move || {
                    let (holding, release) = (Arc::clone(&holding), Arc::clone(&release));
                    async move {
                        holding.notify_one();
                        release.notified().await;
                        axum::Json(serde_json::json!({ "ok": true, "result": { "id": BOT } }))
                    }
                }
            }),
        )
        .route(
            "/{token}/sendMessage",
            axum::routing::post({
                let sent = Arc::clone(&sent);
                move |axum::Json(body): axum::Json<serde_json::Value>| {
                    let sent = Arc::clone(&sent);
                    async move {
                        sent.lock()
                            .unwrap()
                            .push(body["text"].as_str().unwrap_or_default().to_owned());
                        axum::Json(serde_json::json!({
                            "ok": true,
                            "result": { "message_id": 1 }
                        }))
                    }
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let mut fixture = fixture(0, |_| {}).await;
    fixture.state.telegram = Some(Arc::new(
        TelegramClient::new(TelegramClientConfig {
            base_url: url,
            token: "fresh-token".into(),
            request_timeout: Duration::from_secs(5),
        })
        .unwrap(),
    ));
    let mut routing = to(&[]);
    routing.explicit_targets = vec![DeliveryTarget::Channel {
        integration: swage_protocol::client::delivery::ExternalChannelIntegration::Telegram,
        account: BOT.to_string(),
        conversation: "42".into(),
    }];
    let id = schedule(&fixture.state, "echo report", routing).await;

    let running = tokio::spawn({
        let state = fixture.state.clone();
        async move { crate::schedule::trigger_schedule(&state, id).await }
    });
    tokio::time::timeout(Duration::from_secs(10), holding.notified())
        .await
        .expect("getMe should be in flight");

    // Withdraw the Telegram chat while getMe is still waiting.
    crate::schedule::update_schedule(
        &fixture.state,
        id,
        wire::UpdateScheduleRequest {
            routing: Some(DeliveryRoutingRequest {
                deliver_to_origin: false,
                home_target: None,
                explicit_targets: Vec::new(),
                store_local_output: true,
            }),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    release.notify_one();

    let settled = running.await.unwrap().unwrap().run;
    assert!(
        sent.lock().unwrap().is_empty(),
        "withdrawn Telegram chat must not receive sendMessage after getMe returns"
    );
    assert_eq!(settled.state, ScheduleRunState::Failed);
    assert_eq!(settled.deliveries.len(), 1);
    assert_eq!(settled.deliveries[0].status, Failed);
    let problem = settled.deliveries[0]
        .problem
        .as_deref()
        .expect("withdrawn destination must explain why it was held back");
    assert!(problem.contains("removed from the schedule"), "{problem}");
}
