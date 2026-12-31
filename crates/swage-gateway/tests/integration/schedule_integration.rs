//! End-to-end coverage for the unified schedule domain: every kind fires,
//! both session policies execute, the gate decides both ways, overlap is
//! skipped deliberately, deliveries are recorded, and restart recovery
//! repairs orphaned runs.

#![allow(clippy::unwrap_used)]

use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::{collections::VecDeque, sync::Mutex};

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use chrono::{Duration, Utc};
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

use futures::StreamExt as _;
use swage_core::{
    CompletionRequest, CompletionResponse, FinishReason, ProviderError, StreamChunk,
    ToolCompletionRequest, ToolCompletionResponse,
};
use tokio::sync::oneshot;

use crate::support::text_round;
use swage_gateway::{schedule, server::build_router, state::AppState};
use swage_protocol::client::delivery::{DeliveryRoutingRequest, DeliveryTarget};
use swage_protocol::client::schedule::{
    CreateScheduleRequest, GateConfig, GateVerdict, ScheduleCreator, ScheduleSpec, ScheduleStatus,
    SessionPolicy, SkipReason, UpdateScheduleRequest,
};
use swage_protocol::client::surface::CreateSurfaceRequest;
use swage_provider::LlmProvider;
use swage_storage::{
    NewScheduleRun, ScheduleRunState, ScheduleRunTrigger, ScheduleRunUpdate, SqliteStorage,
    TurnState,
};

/// Provider double serving both halves of the schedule domain: queued
/// stream rounds feed agent turns, queued completion replies feed the
/// gate. Completion requests are recorded so tests can assert what the
/// gate actually asked.
struct MockProvider {
    stream_rounds: Mutex<VecDeque<Vec<StreamChunk>>>,
    completion_replies: Mutex<VecDeque<String>>,
    completion_requests: Arc<Mutex<Vec<CompletionRequest>>>,
}

impl MockProvider {
    fn new(stream_rounds: Vec<Vec<StreamChunk>>) -> Self {
        Self {
            stream_rounds: Mutex::new(stream_rounds.into()),
            completion_replies: Mutex::new(VecDeque::new()),
            completion_requests: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn with_completions(mut self, replies: Vec<&str>) -> Self {
        self.completion_replies = Mutex::new(replies.into_iter().map(String::from).collect());
        self
    }

    fn completion_requests(&self) -> Arc<Mutex<Vec<CompletionRequest>>> {
        Arc::clone(&self.completion_requests)
    }
}

#[async_trait]
impl LlmProvider for MockProvider {
    fn model_id(&self) -> &str {
        "schedule-mock"
    }

    async fn complete(
        &self,
        request: CompletionRequest,
    ) -> Result<CompletionResponse, ProviderError> {
        self.completion_requests.lock().unwrap().push(request);
        let reply = self.completion_replies.lock().unwrap().pop_front().ok_or(
            ProviderError::InvalidRequest {
                message: "no completion reply queued".into(),
            },
        )?;
        Ok(CompletionResponse {
            content: reply,
            usage: Some(swage_core::TokenUsage::new(10, 10)),
            finish_reason: FinishReason::Stop,
            provider_stop_reason: None,
            cost: None,
            model: None,
            upstream: None,
        })
    }

    async fn complete_with_tools(
        &self,
        _request: ToolCompletionRequest,
    ) -> Result<ToolCompletionResponse, ProviderError> {
        unreachable!("schedule tests do not use tool completion")
    }

    fn stream(
        &self,
        _request: CompletionRequest,
    ) -> Pin<Box<dyn futures::Stream<Item = StreamChunk> + Send>> {
        let chunks = self
            .stream_rounds
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| {
                vec![StreamChunk::Done {
                    finish_reason: None,
                }]
            });
        Box::pin(futures::stream::iter(chunks))
    }
}

/// The gate model as it appears in the configured catalogue.
const GATE_MODEL: &str = "gate-small";

fn config_with_gate_model() -> swage_config::ResolvedConfig {
    let mut config = swage_config::ResolvedConfig::default();
    config.providers.entries.insert(
        "mock".into(),
        swage_config::ProviderEndpointConfig::default(),
    );
    config.models.entries.insert(
        GATE_MODEL.to_string(),
        swage_config::ModelEndpointConfig {
            provider_id: "mock".into(),
            model_id: "gate-small-model".into(),
            aliases: vec!["cheap".into()],
            context_window: None,
            generation_preset: None,
            default_effort: None,
            capabilities: Default::default(),
            listed: Default::default(),
            checked: Default::default(),
            missing_from_listing: false,
            offered: true,
            from_listing: false,
            served_api: None,
        },
    );
    config
}

fn test_state(db_path: &Path, provider: impl LlmProvider + 'static) -> AppState {
    test_state_with_config(db_path, provider, swage_config::ResolvedConfig::default())
}

fn test_state_with_config(
    db_path: &Path,
    provider: impl LlmProvider + 'static,
    config: swage_config::ResolvedConfig,
) -> AppState {
    let storage = Arc::new(SqliteStorage::open(db_path).unwrap());
    AppState::for_test(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(provider),
        config,
        swage_gateway::tool::ToolDispatcher::allow_all(vec![]),
        None,
    )
}

#[tokio::test]
async fn default_schedule_fixture_retains_its_memory_root_until_last_clone() {
    let database = tempfile::TempDir::new().unwrap();
    let state = test_state(
        &database.path().join("schedule.db"),
        MockProvider::new(vec![]),
    );
    let root = state.config_root.clone();
    let retained = state.clone();
    drop(state);
    let reference = swage_gateway::memory::MemoryReference::parse("general/isolation").unwrap();
    swage_gateway::memory::write_entry(
        &retained.config_root,
        &swage_core::ScopeLocation::General,
        &reference,
        "Schedule fixture memory",
        "retained by the schedule state",
    )
    .await
    .unwrap();
    assert!(root.join("general/memory/isolation.md").is_file());
    assert_ne!(root, swage_config::discovery::effective_root_path());
    drop(retained);
    assert!(!root.exists(), "last schedule state must release its root");
}

async fn json_response(response: axum::response::Response) -> Value {
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap()
    }
}

async fn request_json(
    router: &Router,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder().method(method).uri(uri);
    let body = match body {
        Some(value) => {
            builder = builder.header("content-type", "application/json");
            Body::from(value.to_string())
        }
        None => Body::empty(),
    };
    let response = router
        .clone()
        .oneshot(builder.body(body).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let body = json_response(response).await;
    (status, body)
}

async fn create_conversation(router: &Router) -> Uuid {
    let (status, body) = request_json(router, "POST", "/api/conversations", Some(json!({}))).await;
    assert_eq!(status, StatusCode::CREATED);
    body["id"].as_str().unwrap().parse().unwrap()
}

fn continuation(session_id: Uuid) -> SessionPolicy {
    SessionPolicy::Continuation { session_id }
}

/// Drive one tick to quiescence: `tick_once` now spawns each due run rather
/// than awaiting it, so a test that reads run rows must first await the
/// spawned handles. Returns how many runs the tick spawned.
async fn tick_to_completion(state: &AppState, now: chrono::DateTime<Utc>) -> usize {
    let handles = schedule::tick_once(state, now).await.unwrap();
    let spawned = handles.len();
    for handle in handles {
        handle.await.unwrap();
    }
    spawned
}

fn create_request(
    message: &str,
    spec: ScheduleSpec,
    session: SessionPolicy,
) -> CreateScheduleRequest {
    CreateScheduleRequest {
        message: message.into(),
        spec,
        session,
        routing: None,
        gate: None,
        script: None,
    }
}

// ---------------------------------------------------------------------------
// API lifecycle
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn fresh_schedule_without_a_topic_stores_general_scope_and_projects_no_topic() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(
        &dir.path().join("fresh-general.db"),
        MockProvider::new(vec![
            text_round("general outcome"),
            text_round("topic outcome"),
        ]),
    );
    let router = build_router(state.clone());
    let general = state.topic_store.general_scope().await.unwrap();
    let topic = state
        .topic_store
        .create(swage_storage::NewTopic {
            name: "Scheduled topic".into(),
            slug: "scheduled-topic".into(),
        })
        .await
        .unwrap();

    for (target, expected_scope, expected_topic) in [
        (None, general.id, None),
        (Some(topic.id), topic.id, Some(topic.id)),
    ] {
        let mut session = json!({ "policy": "fresh", "agent_id": "gateway" });
        if let Some(topic_id) = target {
            session["topic_id"] = json!(topic_id);
        }
        let (status, created) = request_json(
            &router,
            "POST",
            "/api/schedules",
            Some(json!({
                "message": "Check the queue.",
                "spec": { "kind": "interval", "every": "every 1 hours" },
                "session": session,
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        assert_eq!(
            created["session"].get("topic_id").cloned(),
            expected_topic.map(|id| json!(id)),
        );
        let id: Uuid = created["id"].as_str().unwrap().parse().unwrap();
        let stored = state.storage.get_schedule(id).await.unwrap().unwrap();
        assert_eq!(
            stored.session_policy,
            SessionPolicy::Fresh {
                topic_id: Some(expected_scope),
                agent_id: "gateway".into(),
            }
        );

        let run = schedule::trigger_schedule(&state, id).await.unwrap().run;
        let (status, detail) = request_json(
            &router,
            "GET",
            &format!("/api/operator/runs/schedule_run/{}", run.id),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{detail}");
        assert_eq!(detail["detail"]["session_policy"], created["session"]);
        assert_eq!(detail["run"]["topic_id"], json!(expected_topic));

        let (status, list) = request_json(&router, "GET", "/api/operator/runs", None).await;
        assert_eq!(status, StatusCode::OK, "{list}");
        let summary = list["runs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["id"] == json!(run.id))
            .unwrap();
        let mut detail_summary = detail["run"].clone();
        detail_summary["kind"] = detail["kind"].clone();
        assert_eq!(summary, &detail_summary);

        let session_id = run.session_id.expect("run records a session");
        let stored_session = state
            .storage
            .get_session(session_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored_session.topic_id, expected_scope);
        let (status, conversation) = request_json(
            &router,
            "GET",
            &format!("/api/conversations/{session_id}"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{conversation}");
        assert_eq!(
            conversation.get("topic_id").cloned(),
            expected_topic.map(|id| json!(id)),
        );
    }

    let (status, listed) = request_json(&router, "GET", "/api/schedules", None).await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    assert!(
        listed["schedules"]
            .as_array()
            .unwrap()
            .iter()
            .any(|schedule| { schedule["session"].get("topic_id").is_none() })
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn schedule_lifecycle_create_edit_pause_resume_trigger_delete() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(
        &dir.path().join("lifecycle.db"),
        MockProvider::new(vec![text_round("manual result")]),
    );
    let router = build_router(state.clone());
    let session_id = create_conversation(&router).await;

    // Create.
    let (status, created) = request_json(
        &router,
        "POST",
        "/api/schedules",
        Some(json!({
            "message": "initial",
            "spec": {"kind": "interval", "every": "every 1 hours"},
            "session": {"policy": "continuation", "session_id": session_id},
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(created["status"], "active");
    assert_eq!(created["spec"]["kind"], "interval");
    assert_eq!(created["session"]["policy"], "continuation");
    // Local-record routing is the default for origin-less schedules.
    assert_eq!(created["routing"]["store_local_output"], true);
    assert_eq!(created["routing"]["deliver_to_origin"], false);
    let schedule_id = created["id"].as_str().unwrap().to_string();

    // Invalid specs are rejected outright.
    let (status, _) = request_json(
        &router,
        "POST",
        "/api/schedules",
        Some(json!({
            "message": "bad",
            "spec": {"kind": "interval", "every": "whenever"},
            "session": {"policy": "continuation", "session_id": session_id},
        })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // Edit message and spec.
    let (status, updated) = request_json(
        &router,
        "PUT",
        &format!("/api/schedules/{schedule_id}"),
        Some(json!({
            "message": "edited",
            "spec": {"kind": "interval", "every": "every 2 hours"},
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(updated["message"], "edited");
    assert_eq!(updated["spec"]["every"], "every 2 hours");

    // Pause parks it; resume recomputes the next occurrence.
    let (status, paused) = request_json(
        &router,
        "POST",
        &format!("/api/schedules/{schedule_id}/pause"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(paused["status"], "paused");
    let (status, resumed) = request_json(
        &router,
        "POST",
        &format!("/api/schedules/{schedule_id}/resume"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(resumed["status"], "active");
    assert!(resumed["next_run_at"].is_string());

    // Manual trigger fires immediately and returns the run as recorded.
    let (status, triggered) = request_json(
        &router,
        "POST",
        &format!("/api/schedules/{schedule_id}/trigger"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(triggered["run"]["state"], "pending");
    assert_eq!(triggered["run"]["trigger"], "manual");
    let ended = settled_run(&router, &schedule_id, &triggered).await;
    assert_eq!(ended["state"], "completed");
    assert_eq!(ended["output_text"], "manual result");
    assert_eq!(
        ended["session_id"].as_str().unwrap(),
        session_id.to_string()
    );

    let (status, runs) = request_json(
        &router,
        "GET",
        &format!("/api/schedules/{schedule_id}/runs"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(runs["runs"].as_array().unwrap().len(), 1);

    // Delete removes the schedule and its history.
    let (status, _) = request_json(
        &router,
        "DELETE",
        &format!("/api/schedules/{schedule_id}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, listed) = request_json(&router, "GET", "/api/schedules", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(listed["schedules"].as_array().unwrap().len(), 0);

    // Every operator mutation leaves a configuration_change audit event
    // with operator provenance, each carrying the prior and new state.
    let configuration_events = state
        .storage
        .list_audit_events()
        .await
        .unwrap()
        .into_iter()
        .filter(|event| {
            event.entity_kind == "schedule"
                && event.entity_id == schedule_id
                && event.event_kind == "configuration_change"
        })
        .collect::<Vec<_>>();
    assert_eq!(configuration_events.len(), 5);
    let mut actions = configuration_events
        .iter()
        .map(|event| event.metadata["action"].as_str().unwrap().to_owned())
        .collect::<Vec<_>>();
    actions.sort();
    assert_eq!(
        actions,
        vec![
            "create_schedule",
            "delete_schedule",
            "pause_schedule",
            "resume_schedule",
            "update_schedule",
        ]
    );
    assert!(configuration_events.iter().all(|event| {
        event.metadata["source"] == "operator_http"
            && (!event.metadata["prior_state"].is_null() || !event.metadata["new_state"].is_null())
    }));
    let delete_event = configuration_events
        .iter()
        .find(|event| event.metadata["action"] == "delete_schedule")
        .unwrap();
    assert!(
        !delete_event.metadata["prior_state"].is_null()
            && delete_event.metadata["new_state"].is_null(),
        "the deletion records the state it removed"
    );
}

// ---------------------------------------------------------------------------
// Kinds firing on tick
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn each_schedule_kind_fires_on_tick_and_advances() {
    // Each kind gets its own state so tick timing is deterministic — a
    // shared clock would let a near cron boundary race the assertions.
    let specs = [
        (
            "one_shot",
            ScheduleSpec::OneShot {
                at: (Utc::now() - Duration::seconds(5)).to_rfc3339(),
                time_zone: None,
            },
        ),
        (
            "interval",
            ScheduleSpec::Interval {
                every: "every 5 seconds".into(),
                times: None,
            },
        ),
        (
            "cron",
            ScheduleSpec::Cron {
                cron: "0/5 * * * * * *".into(),
                time_zone: None,
                times: None,
            },
        ),
    ];

    for (kind, spec) in specs {
        let dir = tempfile::tempdir().unwrap();
        let state = test_state(
            &dir.path().join(format!("{kind}.db")),
            MockProvider::new(vec![text_round("tick output")]),
        );
        let router = build_router(state.clone());
        let created = schedule::create_schedule(
            &state,
            create_request(
                "fire",
                spec,
                continuation(create_conversation(&router).await),
            ),
            ScheduleCreator::User,
        )
        .await
        .unwrap();

        let due_at = created
            .next_run_at
            .expect("every kind computes a first occurrence");
        let executed = tick_to_completion(&state, due_at).await;
        assert_eq!(executed, 1, "{kind} should fire when its occurrence is due");

        let runs = state.storage.list_schedule_runs(created.id).await.unwrap();
        assert_eq!(runs.len(), 1, "{kind} should have recorded one run");
        assert_eq!(runs[0].state, ScheduleRunState::Completed);
        assert_eq!(runs[0].trigger, ScheduleRunTrigger::Tick);
        assert_eq!(runs[0].output_text.as_deref(), Some("tick output"));
        assert_eq!(runs[0].due_at, Some(due_at));

        // One-shots complete; recurring kinds advance to a next occurrence.
        let after = state
            .storage
            .get_schedule(created.id)
            .await
            .unwrap()
            .unwrap();
        if kind == "one_shot" {
            assert_eq!(after.status.to_string(), "completed");
            assert!(after.next_run_at.is_none());
        } else {
            assert_eq!(after.status.to_string(), "active");
            let next = after.next_run_at.expect("recurring kinds advance");
            assert!(next > due_at, "{kind} next occurrence should move forward");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_schedule_keeps_to_the_clock_it_names_and_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(&dir.path().join("zones.db"), MockProvider::new(vec![]));
    let router = build_router(state.clone());
    let session =
        json!({ "policy": "continuation", "session_id": create_conversation(&router).await });
    let create = async |spec: Value| {
        request_json(
            &router,
            "POST",
            "/api/schedules",
            Some(json!({ "message": "report", "spec": spec, "session": session })),
        )
        .await
    };
    let moment =
        |value: &Value| -> chrono::DateTime<Utc> { value.as_str().unwrap().parse().unwrap() };

    // Tokyo keeps nine hours ahead of UTC all year.
    let nine = json!({ "kind": "cron", "cron": "0 0 9 * * *", "time_zone": "Asia/Tokyo" });
    let (status, created) = create(nine).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["spec"]["time_zone"], "Asia/Tokyo");
    assert_eq!(
        moment(&created["next_run_at"]).time(),
        chrono::NaiveTime::MIN
    );

    // One that names no zone goes by UTC.
    let (_, created) = create(json!({ "kind": "cron", "cron": "0 0 9 * * *" })).await;
    assert_eq!(
        moment(&created["next_run_at"]).time(),
        chrono::NaiveTime::from_hms_opt(9, 0, 0).unwrap()
    );
    assert!(created["spec"].get("time_zone").is_none_or(Value::is_null));

    // London is an hour ahead of UTC in July.
    let (_, created) = create(
        json!({ "kind": "one_shot", "at": "2099-07-01T09:00", "time_zone": "Europe/London" }),
    )
    .await;
    assert_eq!(
        moment(&created["next_run_at"]),
        moment(&json!("2099-07-01T08:00:00Z"))
    );
    assert_eq!(
        moment(&created["spec"]["at"]),
        moment(&created["next_run_at"])
    );

    let before = Utc::now();
    let (_, created) = create(json!({ "kind": "one_shot", "at": "in 20 minutes" })).await;
    let wait = moment(&created["next_run_at"]) - before;
    assert!(
        wait >= Duration::minutes(20) && wait < Duration::minutes(21),
        "{wait}"
    );

    let known = state.storage.list_schedules().await.unwrap().len();
    for unreadable in [
        json!({ "kind": "cron", "cron": "0 0 9 * * *", "time_zone": "Mars/Olympus" }),
        // A time on a clock nobody named.
        json!({ "kind": "one_shot", "at": "2099-07-01T09:00" }),
        json!({ "kind": "one_shot", "at": "in a while" }),
        json!({ "kind": "interval", "every": "every 1 hours", "times": 0 }),
    ] {
        let (status, body) = create(unreadable.clone()).await;
        assert!(status.is_client_error(), "{unreadable}: {body}");
    }
    assert_eq!(state.storage.list_schedules().await.unwrap().len(), known);

    for (zone, accepted) in [("Europe/London", true), ("Mars/Olympus", false)] {
        let (status, body) = request_json(
            &router,
            "PUT",
            "/api/time-zone",
            Some(json!({ "time_zone": zone })),
        )
        .await;
        assert_eq!(status.is_success(), accepted, "{zone}: {body}");
        assert_eq!(
            state.storage.person_time_zone().await.unwrap().as_deref(),
            Some("Europe/London")
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_schedule_for_two_runs_makes_two_and_can_be_set_going_again() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(
        &dir.path().join("counted.db"),
        MockProvider::new(vec![
            text_round("asked for"),
            text_round("first"),
            text_round("second"),
        ]),
    );
    let router = build_router(state.clone());
    let created = schedule::create_schedule(
        &state,
        create_request(
            "check the oven",
            ScheduleSpec::Interval {
                every: "every 5 seconds".into(),
                times: Some(2),
            },
            continuation(create_conversation(&router).await),
        ),
        ScheduleCreator::User,
    )
    .await
    .unwrap();
    assert_eq!(created.times_left, Some(2));

    // One the person starts is beside those the schedule was given.
    schedule::trigger_schedule(&state, created.id)
        .await
        .unwrap();

    let mut due = created.next_run_at.unwrap();
    for left in [1, 0] {
        assert_eq!(tick_to_completion(&state, due).await, 1);
        let schedule = state
            .storage
            .get_schedule(created.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(schedule.terms.times_left, Some(left));
        due = schedule.next_run_at.unwrap_or(due + Duration::seconds(5));
    }
    let runs = state.storage.list_schedule_runs(created.id).await.unwrap();
    assert_eq!(runs.len(), 3);
    assert!(
        runs.iter()
            .all(|run| run.state == ScheduleRunState::Completed)
    );
    assert_eq!(tick_to_completion(&state, due).await, 0);

    let finished = &schedule::list_schedules(&state).await.unwrap().schedules[0];
    assert_eq!(finished.status, ScheduleStatus::Completed);
    assert_eq!(finished.next_run_at, None);

    let again = schedule::resume_schedule(&state, created.id).await.unwrap();
    assert_eq!(again.status, ScheduleStatus::Active);
    assert_eq!(again.times_left, Some(2));
    assert!(again.next_run_at.is_some());
}

/// Provider that stalls any turn whose input contains a marker until the
/// test releases a gate, and streams a fixed reply for every other turn. It
/// proves the tick executes runs concurrently: a stalled run cannot hold up
/// a sibling due at the same instant.
struct HeadOfLineProvider {
    gate: Arc<tokio::sync::Semaphore>,
    stall_marker: &'static str,
}

#[async_trait]
impl LlmProvider for HeadOfLineProvider {
    fn model_id(&self) -> &str {
        "head-of-line-mock"
    }

    async fn complete(
        &self,
        _request: CompletionRequest,
    ) -> Result<CompletionResponse, ProviderError> {
        unreachable!("head-of-line test declares no gate")
    }

    async fn complete_with_tools(
        &self,
        _request: ToolCompletionRequest,
    ) -> Result<ToolCompletionResponse, ProviderError> {
        unreachable!("head-of-line test does not use tool completion")
    }

    fn stream(
        &self,
        request: CompletionRequest,
    ) -> Pin<Box<dyn futures::Stream<Item = StreamChunk> + Send>> {
        let stalls = request
            .messages
            .iter()
            .any(|message| message.text_content().contains(self.stall_marker));
        if !stalls {
            return Box::pin(futures::stream::iter(text_round("fast done")));
        }
        // Wait on the gate before producing any output, so this run stays
        // in flight until the test releases a permit.
        let gate = Arc::clone(&self.gate);
        Box::pin(
            futures::stream::once(async move {
                let _permit = gate.acquire().await.expect("gate open");
                futures::stream::iter(text_round("slow done"))
            })
            .flatten(),
        )
    }
}

/// Poll a schedule's newest run until it reaches a terminal state, or panic
/// on timeout. Used to observe one run finishing while another is stalled.
async fn await_terminal_run(state: &AppState, schedule_id: Uuid) -> swage_storage::ScheduleRun {
    // This is a harness safety ceiling, not a product latency guarantee. A
    // full parallel test run can leave an otherwise immediate mock turn
    // waiting for CPU long enough to cross the old five-second deadline.
    let deadline = std::time::Duration::from_secs(45);
    let started = std::time::Instant::now();
    loop {
        if let Some(run) = state
            .storage
            .list_schedule_runs(schedule_id)
            .await
            .unwrap()
            .into_iter()
            .next_back()
        {
            let terminal = matches!(
                run.state,
                ScheduleRunState::Completed
                    | ScheduleRunState::CompletedEmpty
                    | ScheduleRunState::Failed
                    | ScheduleRunState::Skipped
            );
            if terminal {
                return run;
            }
        }
        assert!(
            started.elapsed() < deadline,
            "run for schedule {schedule_id} never reached a terminal state"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn two_due_schedules_do_not_head_of_line_block() {
    let dir = tempfile::tempdir().unwrap();
    let due_at = Utc::now() - Duration::seconds(5);
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let state = test_state(
        &dir.path().join("head-of-line.db"),
        HeadOfLineProvider {
            gate: Arc::clone(&gate),
            stall_marker: "STALL",
        },
    );
    let router = build_router(state.clone());
    let slow_session = create_conversation(&router).await;
    let fast_session = create_conversation(&router).await;

    // Two one-shot schedules due at the same instant: the slow one's turn
    // blocks on the gate, the fast one streams straight through.
    let slow = schedule::create_schedule(
        &state,
        create_request(
            "STALL until released",
            ScheduleSpec::OneShot {
                at: due_at.to_rfc3339(),
                time_zone: None,
            },
            continuation(slow_session),
        ),
        ScheduleCreator::User,
    )
    .await
    .unwrap();
    let fast = schedule::create_schedule(
        &state,
        create_request(
            "run promptly",
            ScheduleSpec::OneShot {
                at: due_at.to_rfc3339(),
                time_zone: None,
            },
            continuation(fast_session),
        ),
        ScheduleCreator::User,
    )
    .await
    .unwrap();

    // tick_once returns as soon as both runs are spawned; it does not wait
    // for them. A serial tick would block here inside the slow run.
    let handles = schedule::tick_once(&state, Utc::now()).await.unwrap();
    assert_eq!(handles.len(), 2);

    // The fast schedule completes while the slow one is still gated — the
    // proof that the slow run did not hold up the tick.
    let fast_run = await_terminal_run(&state, fast.id).await;
    assert_eq!(fast_run.state, ScheduleRunState::Completed);
    assert_eq!(fast_run.output_text.as_deref(), Some("fast done"));

    let slow_run = state
        .storage
        .list_schedule_runs(slow.id)
        .await
        .unwrap()
        .pop()
        .expect("slow run row exists");
    assert!(
        matches!(
            slow_run.state,
            ScheduleRunState::Pending | ScheduleRunState::Running
        ),
        "slow run should still be in flight while the fast run has finished, was {:?}",
        slow_run.state
    );

    // Release the slow run and let both spawned tasks finish cleanly.
    gate.add_permits(1);
    for handle in handles {
        handle.await.unwrap();
    }
    let slow_run = await_terminal_run(&state, slow.id).await;
    assert_eq!(slow_run.state, ScheduleRunState::Completed);
    assert_eq!(slow_run.output_text.as_deref(), Some("slow done"));
}

/// Panics inside `complete` — the gate call, which the run awaits directly in
/// its own spawned task (unlike `stream`, which the turn engine drives on a
/// nested task). Proves a *panicking* run, not merely a failing one, is caught
/// on the schedule's join handle without taking the tick down. `stream` serves
/// a clean reply for the ungated sibling.
struct PanicProvider;

#[async_trait]
impl LlmProvider for PanicProvider {
    fn model_id(&self) -> &str {
        "panic-mock"
    }

    async fn complete(
        &self,
        _request: CompletionRequest,
    ) -> Result<CompletionResponse, ProviderError> {
        panic!("injected panic inside a scheduled run's gate check");
    }

    async fn complete_with_tools(
        &self,
        _request: ToolCompletionRequest,
    ) -> Result<ToolCompletionResponse, ProviderError> {
        unreachable!("panic test does not use tool completion")
    }

    fn stream(
        &self,
        _request: CompletionRequest,
    ) -> Pin<Box<dyn futures::Stream<Item = StreamChunk> + Send>> {
        Box::pin(futures::stream::iter(text_round("survivor done")))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_panicking_spawned_run_is_caught_and_the_tick_survives() {
    let dir = tempfile::tempdir().unwrap();
    let due_at = Utc::now() - Duration::seconds(5);
    let state = test_state_with_config(
        &dir.path().join("panic.db"),
        PanicProvider,
        config_with_gate_model(),
    );
    let router = build_router(state.clone());
    let panic_session = create_conversation(&router).await;
    let survivor_session = create_conversation(&router).await;

    // The panicking schedule declares a gate, so its run calls the (panicking)
    // gate model inline before any turn machinery.
    let panicking = schedule::create_schedule(
        &state,
        CreateScheduleRequest {
            gate: Some(GateConfig {
                model: GATE_MODEL.into(),
                criteria: None,
                observations: Vec::new(),
            }),
            ..create_request(
                "this run panics in the gate",
                ScheduleSpec::OneShot {
                    at: due_at.to_rfc3339(),
                    time_zone: None,
                },
                continuation(panic_session),
            )
        },
        ScheduleCreator::User,
    )
    .await
    .unwrap();
    let survivor = schedule::create_schedule(
        &state,
        create_request(
            "this run just works",
            ScheduleSpec::OneShot {
                at: due_at.to_rfc3339(),
                time_zone: None,
            },
            continuation(survivor_session),
        ),
        ScheduleCreator::User,
    )
    .await
    .unwrap();

    // tick_once returns without panicking, even though the work of one of
    // the runs it spawned will panic, and both runs are carried to an end.
    let handles = schedule::tick_once(&state, Utc::now()).await.unwrap();
    assert_eq!(handles.len(), 2);
    for handle in handles {
        handle.await.expect("a run's task ends cleanly");
    }

    let survivor_run = await_terminal_run(&state, survivor.id).await;
    assert_eq!(survivor_run.state, ScheduleRunState::Completed);
    assert_eq!(survivor_run.output_text.as_deref(), Some("survivor done"));
    let panic_runs = state
        .storage
        .list_schedule_runs(panicking.id)
        .await
        .unwrap();
    assert_eq!(panic_runs.len(), 1);
    assert_eq!(panic_runs[0].state, ScheduleRunState::Failed);
    let error = panic_runs[0].error_message.as_deref().unwrap_or_default();
    assert!(error.contains("internal error"), "{error}");
}

#[tokio::test(flavor = "multi_thread")]
async fn tick_continues_after_a_due_schedule_run_fails() {
    let dir = tempfile::tempdir().unwrap();
    let due_at = Utc::now() - Duration::seconds(5);
    let state = test_state(
        &dir.path().join("tick-continues-after-failure.db"),
        MockProvider::new(vec![
            vec![StreamChunk::Error {
                message: "provider down".into(),
            }],
            text_round("later schedule still ran"),
        ]),
    );
    let router = build_router(state.clone());
    let first_session = create_conversation(&router).await;
    let second_session = create_conversation(&router).await;

    let first = schedule::create_schedule(
        &state,
        create_request(
            "this run will fail",
            ScheduleSpec::OneShot {
                at: due_at.to_rfc3339(),
                time_zone: None,
            },
            continuation(first_session),
        ),
        ScheduleCreator::User,
    )
    .await
    .unwrap();
    let second = schedule::create_schedule(
        &state,
        create_request(
            "this run must still happen",
            ScheduleSpec::OneShot {
                at: due_at.to_rfc3339(),
                time_zone: None,
            },
            continuation(second_session),
        ),
        ScheduleCreator::User,
    )
    .await
    .unwrap();

    let executed = tick_to_completion(&state, Utc::now()).await;
    assert_eq!(
        executed, 2,
        "one failing due schedule must not abort the rest of the tick"
    );

    // Runs are spawned concurrently, so which of the two schedules pops the
    // failing provider round is a race — the guarantee under test is
    // isolation, not order: exactly one run fails and the other completes,
    // each with a single Tick-triggered run.
    let first_runs = state.storage.list_schedule_runs(first.id).await.unwrap();
    let second_runs = state.storage.list_schedule_runs(second.id).await.unwrap();
    assert_eq!(first_runs.len(), 1);
    assert_eq!(second_runs.len(), 1);
    let (failed, completed) = match first_runs[0].state {
        ScheduleRunState::Failed => (&first_runs[0], &second_runs[0]),
        _ => (&second_runs[0], &first_runs[0]),
    };
    assert_eq!(failed.trigger, ScheduleRunTrigger::Tick);
    assert_eq!(failed.state, ScheduleRunState::Failed);
    assert!(failed.error_message.is_some());
    assert!(failed.completed_at.is_some());
    let deliveries = state.storage.list_delivery_records().await.unwrap();
    let notice = deliveries
        .iter()
        .find(|delivery| delivery.run_id == Some(failed.id))
        .expect("the failed turn's destination hears how the run ended");
    assert_eq!(notice.status, "sent");
    assert_eq!(notice.turn_id, failed.turn_id);
    assert!(notice.content.contains("failed"));
    assert_eq!(completed.trigger, ScheduleRunTrigger::Tick);
    assert_eq!(completed.state, ScheduleRunState::Completed);
    assert_eq!(
        completed.output_text.as_deref(),
        Some("later schedule still ran")
    );

    for schedule_id in [first.id, second.id] {
        let schedule = state
            .storage
            .get_schedule(schedule_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(schedule.status, ScheduleStatus::Completed);
        assert!(schedule.next_run_at.is_none());
    }
}

// ---------------------------------------------------------------------------
// Session policies
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn fresh_policy_selects_the_topics_default_model() {
    let dir = tempfile::tempdir().unwrap();
    let mut state = test_state(
        &dir.path().join("fresh-model.db"),
        MockProvider::new(vec![text_round("outcome")]),
    );
    state.config_root = dir.path().to_path_buf();
    let topic = state
        .topic_store
        .create(swage_storage::NewTopic {
            name: "Scheduled model".into(),
            slug: "scheduled-model".into(),
        })
        .await
        .unwrap();
    let topic_dir = topic.location().data_dir(dir.path());
    std::fs::create_dir_all(&topic_dir).unwrap();
    std::fs::write(
        topic_dir.join("config.toml"),
        r#"[providers]
default = "mock"
[providers.entries.mock]
protocol = "openai"
base_url = "http://127.0.0.1:9/v1"
[models]
default = "schedule-mock"
[models.entries.schedule-mock]
provider_id = "mock"
model_id = "schedule-mock"
"#,
    )
    .unwrap();
    let created = schedule::create_schedule(
        &state,
        create_request(
            "Check the queue.",
            ScheduleSpec::Interval {
                every: "every 1 hours".into(),
                times: None,
            },
            SessionPolicy::Fresh {
                topic_id: Some(topic.id),
                agent_id: "gateway".into(),
            },
        ),
        ScheduleCreator::User,
    )
    .await
    .unwrap();
    let run = schedule::trigger_schedule(&state, created.id)
        .await
        .unwrap()
        .run;
    let session = state
        .storage
        .get_session(run.session_id.expect("fresh run records its session"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(session.selected_model_id.as_deref(), Some("schedule-mock"));
}

#[tokio::test(flavor = "multi_thread")]
async fn fresh_policy_creates_a_session_per_run_and_seeds_previous_outcome() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(
        &dir.path().join("fresh.db"),
        MockProvider::new(vec![
            text_round("first outcome"),
            text_round("second outcome"),
        ]),
    );
    let viewing_topic = state.topic_store.general_scope().await.unwrap();
    let target_topic = state
        .topic_store
        .create(swage_storage::NewTopic {
            name: "Scheduled work target".into(),
            slug: "scheduled-work-target".into(),
        })
        .await
        .unwrap();
    assert_ne!(viewing_topic.id, target_topic.id);

    let created = schedule::create_schedule(
        &state,
        create_request(
            "Check the queue.",
            ScheduleSpec::Interval {
                every: "every 1 hours".into(),
                times: None,
            },
            SessionPolicy::Fresh {
                topic_id: Some(target_topic.id),
                agent_id: "gateway".into(),
            },
        ),
        ScheduleCreator::User,
    )
    .await
    .unwrap();

    let first = schedule::trigger_schedule(&state, created.id)
        .await
        .unwrap()
        .run;
    let second = schedule::trigger_schedule(&state, created.id)
        .await
        .unwrap()
        .run;

    // Each run got its own session, recorded on the run row.
    let first_session = first.session_id.expect("first run records its session");
    let second_session = second.session_id.expect("second run records its session");
    assert_ne!(
        first_session, second_session,
        "fresh policy must not reuse sessions"
    );

    // The first run opens with no history; the second carries the first
    // run's outcome into its deliberately assembled opening message.
    let first_turn = state
        .storage
        .get_turn(first.turn_id.unwrap())
        .await
        .unwrap()
        .unwrap();
    let first_input = first_turn.user_input.unwrap();
    assert!(first_input.starts_with("Check the queue."));
    assert!(first_input.contains("first run of this schedule"));

    let second_turn = state
        .storage
        .get_turn(second.turn_id.unwrap())
        .await
        .unwrap()
        .unwrap();
    let second_input = second_turn.user_input.unwrap();
    assert!(second_input.contains("## Previous run outcome"));
    assert!(second_input.contains("first outcome"));

    // The created sessions belong to the schedule's target agent.
    let session = state
        .storage
        .get_session(first_session)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(session.agent_id, "gateway");
    assert_eq!(session.topic_id, target_topic.id);
    assert_ne!(session.topic_id, viewing_topic.id);
}

#[tokio::test(flavor = "multi_thread")]
async fn memory_curation_is_unavailable_to_new_and_stored_schedules() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(&dir.path().join("curator.db"), MockProvider::new(vec![]));
    let topic = state.topic_store.general_scope().await.unwrap();
    let agent_id = swage_gateway::memory::MEMORY_CURATOR_AGENT_ID;
    let session = state
        .storage
        .create_session(swage_storage::NewSession {
            topic_id: topic.id,
            agent_id: agent_id.into(),
            origin: swage_storage::SessionOrigin::MemoryCuration {
                attended_session_id: None,
            },
            metadata: None,
            active_workspace_attachment_id: None,
        })
        .await
        .unwrap();
    for policy in [
        continuation(session.id),
        SessionPolicy::Fresh {
            topic_id: None,
            agent_id: agent_id.into(),
        },
    ] {
        let request = create_request(
            "Check",
            ScheduleSpec::Interval {
                every: "every 1 hour".into(),
                times: None,
            },
            policy,
        );
        let error = schedule::create_schedule(&state, request, ScheduleCreator::User)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("memory curat"), "{error}");
    }

    let id = Uuid::new_v4();
    state
        .storage
        .create_schedule(swage_storage::NewSchedule {
            id,
            message: "Check".into(),
            status: ScheduleStatus::Active,
            kind: swage_storage::ScheduleKind::Interval,
            expression: "every 1 hour".into(),
            terms: Default::default(),
            session_policy: continuation(session.id),
            creator: ScheduleCreator::User,
            delivery_routing: serde_json::to_value(DeliveryRoutingRequest::local_only()).unwrap(),
            gate: None,
            script: None,
            next_run_at: None,
            last_run_at: None,
            limits_handed_on: None,
        })
        .await
        .unwrap();
    let run = schedule::trigger_schedule(&state, id).await.unwrap().run;
    assert_eq!(run.state, ScheduleRunState::Failed);
    assert!(run.error_message.unwrap().contains("memory curation"));
    assert!(run.turn_id.is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn continuation_policy_reuses_the_named_session() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(
        &dir.path().join("continuation.db"),
        MockProvider::new(vec![text_round("beat one"), text_round("beat two")]),
    );
    let router = build_router(state.clone());
    let session_id = create_conversation(&router).await;

    let created = schedule::create_schedule(
        &state,
        create_request(
            "Anything need attention?",
            ScheduleSpec::Interval {
                every: "every 15 minutes".into(),
                times: None,
            },
            continuation(session_id),
        ),
        ScheduleCreator::User,
    )
    .await
    .unwrap();

    let first = schedule::trigger_schedule(&state, created.id)
        .await
        .unwrap()
        .run;
    let second = schedule::trigger_schedule(&state, created.id)
        .await
        .unwrap()
        .run;
    assert_eq!(first.session_id, Some(session_id));
    assert_eq!(second.session_id, Some(session_id));

    // Both turns landed in the same session's thread, as the session's
    // own agent.
    let threads = state.storage.list_by_session(session_id).await.unwrap();
    assert_eq!(threads.len(), 1);
    let turns = state
        .storage
        .list_turns_by_thread(threads[0].id)
        .await
        .unwrap();
    assert_eq!(turns.len(), 2);
    let session = state
        .storage
        .get_session(session_id)
        .await
        .unwrap()
        .unwrap();
    assert!(turns.iter().all(|turn| turn.agent_id == session.agent_id));
}

// ---------------------------------------------------------------------------
// Gate
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn gate_skip_verdict_records_the_run_without_waking_the_main_model() {
    let dir = tempfile::tempdir().unwrap();
    let provider = MockProvider::new(vec![]).with_completions(vec![
        r#"{"decision": "skip", "reasoning": "nothing has changed since the last run"}"#,
    ]);
    let completion_requests = provider.completion_requests();
    let state = test_state_with_config(
        &dir.path().join("gate-skip.db"),
        provider,
        config_with_gate_model(),
    );
    let topic = state.topic_store.general_scope().await.unwrap();

    let mut signals = state.broadcast.subscribe();
    let mut changed = || {
        matches!(
            signals.try_recv(),
            Ok(swage_protocol::client::websocket::ServerEvent::SchedulesChanged)
        )
    };
    let created = schedule::create_schedule(
        &state,
        CreateScheduleRequest {
            message: "Summarise overnight alerts.".into(),
            spec: ScheduleSpec::Interval {
                every: "every 30 minutes".into(),
                times: None,
            },
            session: SessionPolicy::Fresh {
                topic_id: Some(topic.id),
                agent_id: "gateway".into(),
            },
            routing: None,
            gate: Some(GateConfig {
                model: GATE_MODEL.into(),
                criteria: Some("Run only when there are unreviewed alerts.".into()),
                observations: Vec::new(),
            }),
            script: None,
        },
        ScheduleCreator::User,
    )
    .await
    .unwrap();

    assert!(changed(), "creation refreshes other clients");
    let run = schedule::trigger_schedule(&state, created.id)
        .await
        .unwrap()
        .run;

    assert!(changed(), "the pending run is visible");
    assert!(changed(), "the skip refreshes history without a session");

    // The run is recorded, not silent: skipped, reason gate, verdict and
    // reasoning attached.
    assert_eq!(run.state.to_string(), "skipped");
    assert_eq!(run.skip_reason.unwrap().to_string(), "gate");
    let gate = run.gate.expect("gate decision recorded on the run");
    assert_eq!(gate.verdict, GateVerdict::Skip);
    assert_eq!(gate.reasoning, "nothing has changed since the last run");
    assert_eq!(gate.model, GATE_MODEL);

    // The main model never woke: no session, no turn.
    assert!(run.session_id.is_none());
    assert!(run.turn_id.is_none());
    let deliveries = state.storage.list_delivery_records().await.unwrap();
    let no_delivery = deliveries
        .iter()
        .find(|delivery| delivery.run_id == Some(run.id))
        .expect("a gated-out run records why it made no delivery");
    assert_eq!(no_delivery.status, "not_delivered");
    assert_eq!(no_delivery.session_id, None);
    assert_eq!(no_delivery.target["kind"], "no_delivery");
    assert!(no_delivery.error.as_deref().unwrap().contains("no work"));

    // The gate saw the task, the criteria, and asked with the resolved
    // provider-facing model id.
    {
        let requests = completion_requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].model.as_deref(), Some("gate-small-model"));
        let prompt = requests[0].messages[0].text_content();
        assert!(prompt.contains("Summarise overnight alerts."));
        assert!(prompt.contains("Run only when there are unreviewed alerts."));
    }

    // The decision is auditable: an explicit gate event plus the state
    // transition the SQL trigger recorded.
    let events = state.storage.list_audit_events().await.unwrap();
    let gate_event = events
        .iter()
        .find(|event| event.event_kind == "gate_decision")
        .expect("gate decision audit event");
    assert_eq!(gate_event.entity_id, run.id.to_string());
    assert_eq!(gate_event.metadata["verdict"], "skip");
    assert!(
        events.iter().any(|event| {
            event.entity_kind == "schedule_run"
                && event.event_kind == "state_transition"
                && event.metadata["to_state"] == "skipped"
                && event.metadata["skip_reason"] == "gate"
        }),
        "state transition to skipped should be audited"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn gate_run_verdict_proceeds_to_execution() {
    let dir = tempfile::tempdir().unwrap();
    let provider = MockProvider::new(vec![text_round("alert summary")]).with_completions(vec![
        r#"{"decision": "run", "reasoning": "three unreviewed alerts"}"#,
    ]);
    let state = test_state_with_config(
        &dir.path().join("gate-run.db"),
        provider,
        config_with_gate_model(),
    );
    let topic = state.topic_store.general_scope().await.unwrap();

    let created = schedule::create_schedule(
        &state,
        CreateScheduleRequest {
            message: "Summarise overnight alerts.".into(),
            spec: ScheduleSpec::Interval {
                every: "every 30 minutes".into(),
                times: None,
            },
            session: SessionPolicy::Fresh {
                topic_id: Some(topic.id),
                agent_id: "gateway".into(),
            },
            routing: None,
            gate: Some(GateConfig {
                model: GATE_MODEL.into(),
                criteria: None,
                observations: Vec::new(),
            }),
            script: None,
        },
        ScheduleCreator::User,
    )
    .await
    .unwrap();

    let run = schedule::trigger_schedule(&state, created.id)
        .await
        .unwrap()
        .run;
    assert_eq!(run.state.to_string(), "completed");
    assert_eq!(run.output_text.as_deref(), Some("alert summary"));
    let gate = run.gate.expect("gate decision recorded even when running");
    assert_eq!(gate.verdict, GateVerdict::Run);
    assert_eq!(gate.reasoning, "three unreviewed alerts");
    assert!(run.session_id.is_some());
    assert!(run.turn_id.is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn gate_failure_fails_the_run_instead_of_waking_the_main_model() {
    let dir = tempfile::tempdir().unwrap();
    // No completion replies queued: the gate call errors.
    let provider = MockProvider::new(vec![]);
    let state = test_state_with_config(
        &dir.path().join("gate-error.db"),
        provider,
        config_with_gate_model(),
    );
    let topic = state.topic_store.general_scope().await.unwrap();

    let created = schedule::create_schedule(
        &state,
        CreateScheduleRequest {
            message: "Summarise overnight alerts.".into(),
            spec: ScheduleSpec::Interval {
                every: "every 30 minutes".into(),
                times: None,
            },
            session: SessionPolicy::Fresh {
                topic_id: Some(topic.id),
                agent_id: "gateway".into(),
            },
            routing: None,
            gate: Some(GateConfig {
                model: GATE_MODEL.into(),
                criteria: None,
                observations: Vec::new(),
            }),
            script: None,
        },
        ScheduleCreator::User,
    )
    .await
    .unwrap();

    // A gate transport failure is a run failure, not a raised error: the
    // trigger returns the recorded failed run (item 4's contract), with the
    // main model left asleep.
    let run = schedule::trigger_schedule(&state, created.id)
        .await
        .expect("a failed run is returned, not raised")
        .run;
    assert_eq!(run.state, ScheduleRunState::Failed);
    assert!(run.completed_at.is_some());
    assert!(
        run.error_message
            .as_deref()
            .unwrap()
            .contains("gate check failed")
    );
    assert!(run.turn_id.is_none(), "main model must stay asleep");

    let runs = state.storage.list_schedule_runs(created.id).await.unwrap();
    assert_eq!(runs.len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn gate_model_must_exist_in_the_catalogue() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(
        &dir.path().join("gate-unknown.db"),
        MockProvider::new(vec![]),
    );
    let topic = state.topic_store.general_scope().await.unwrap();

    let result = schedule::create_schedule(
        &state,
        CreateScheduleRequest {
            message: "gated".into(),
            spec: ScheduleSpec::Interval {
                every: "every 1 hours".into(),
                times: None,
            },
            session: SessionPolicy::Fresh {
                topic_id: Some(topic.id),
                agent_id: "gateway".into(),
            },
            routing: None,
            gate: Some(GateConfig {
                model: "no-such-model".into(),
                criteria: None,
                observations: Vec::new(),
            }),
            script: None,
        },
        ScheduleCreator::User,
    )
    .await;
    assert!(
        result.is_err(),
        "unknown gate model should be rejected at creation"
    );
}

// ---------------------------------------------------------------------------
// Overlap
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn due_run_meeting_an_executing_predecessor_is_skipped_and_recorded() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(&dir.path().join("overlap.db"), MockProvider::new(vec![]));
    let router = build_router(state.clone());
    let session_id = create_conversation(&router).await;

    let created = schedule::create_schedule(
        &state,
        create_request(
            "long task",
            ScheduleSpec::Interval {
                every: "every 5 seconds".into(),
                times: None,
            },
            continuation(session_id),
        ),
        ScheduleCreator::User,
    )
    .await
    .unwrap();

    // A predecessor is still executing.
    let predecessor = state
        .storage
        .create_schedule_run(NewScheduleRun::pending(
            created.id,
            ScheduleRunTrigger::Tick,
            Some(Utc::now()),
        ))
        .await
        .unwrap();
    state
        .storage
        .update_schedule_run(
            predecessor.id,
            ScheduleRunUpdate {
                state: Some(ScheduleRunState::Running),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    let run = schedule::trigger_schedule(&state, created.id)
        .await
        .unwrap()
        .run;
    assert_eq!(run.state.to_string(), "skipped");
    assert_eq!(run.skip_reason.unwrap().to_string(), "overlap");
    assert!(run.turn_id.is_none());

    // The predecessor is untouched.
    let predecessor = state
        .storage
        .get_schedule_run(predecessor.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(predecessor.state, ScheduleRunState::Running);
}

struct PauseFirstScheduleAdmission(tokio_util::sync::CancellationToken);

#[async_trait]
impl swage_hook::Hook for PauseFirstScheduleAdmission {
    fn name(&self) -> &str {
        "pause-first-schedule-admission"
    }

    async fn execute(&self, event: &swage_hook::HookEvent) -> swage_hook::HookOutcome {
        if matches!(event, swage_hook::HookEvent::BeforeInbound { .. }) && !self.0.is_cancelled() {
            self.0.cancel();
            std::future::pending().await
        } else {
            swage_hook::HookOutcome::Continue
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stopped_queued_schedule_waits_for_restoration_before_accounting() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio_util::sync::CancellationToken;

    let inbound = CancellationToken::new();
    let mut hooks = swage_hook::HookRegistry::new();
    hooks.register(swage_hook::HookRegistration::new(Arc::new(
        PauseFirstScheduleAdmission(inbound.clone()),
    )));
    let storage = Arc::new(SqliteStorage::in_memory().unwrap());
    let state = AppState::for_test(
        storage.clone(),
        storage.clone(),
        Arc::new(MockProvider::new(vec![text_round("restored reply")])),
        swage_config::ResolvedConfig::default(),
        swage_gateway::tool::ToolDispatcher::allow_all(vec![]),
        Some(Arc::new(hooks)),
    );
    let router = build_router(state.clone());
    let session_id = create_conversation(&router).await;
    state
        .occupy_session(session_id, CancellationToken::new())
        .await;
    let schedule = schedule::create_schedule(
        &state,
        create_request(
            "check in",
            ScheduleSpec::Interval {
                every: "every 5 seconds".into(),
                times: None,
            },
            continuation(session_id),
        ),
        ScheduleCreator::User,
    )
    .await
    .unwrap();
    let run = schedule::trigger_schedule(&state, schedule.id)
        .await
        .unwrap()
        .run;
    assert_eq!(run.state, ScheduleRunState::Pending);
    let queued_id = state
        .storage
        .list_queued_turn_inputs(session_id)
        .await
        .unwrap()[0]
        .id;
    state.vacate_session(session_id).await;

    let retry_started = Arc::new(tokio::sync::Notify::new());
    storage
        .with_conn({
            let retry_started = retry_started.clone();
            let attempts = AtomicUsize::new(0);
            move |conn| {
                conn.create_scalar_function(
                    "observe_restore_attempt",
                    0,
                    rusqlite::functions::FunctionFlags::SQLITE_UTF8,
                    move |_| {
                        // The first two attempts are inline. The third is the
                        // hand-off's first background attempt.
                        if attempts.fetch_add(1, Ordering::Relaxed) == 2 {
                            retry_started.notify_one();
                        }
                        Ok(0)
                    },
                )?;
                conn.execute_batch(
                    "CREATE TRIGGER reject_queue_restore BEFORE INSERT ON turn_queue
                 BEGIN
                   SELECT observe_restore_attempt();
                   SELECT RAISE(ABORT, 'injected queue restore failure');
                 END;",
                )?;
                Ok(())
            }
        })
        .await
        .unwrap();

    let mut drain = tokio::spawn({
        let state = state.clone();
        async move { swage_gateway::turn_queue::drain_queue(&state, session_id).await }
    });
    let bound = std::time::Duration::from_secs(10);
    tokio::time::timeout(bound, inbound.cancelled())
        .await
        .unwrap();
    swage_gateway::turn::cancel_turn(&state, session_id)
        .await
        .unwrap();
    tokio::time::timeout(bound, async {
        tokio::select! {
            biased;
            result = &mut drain => panic!("the drain returned before restoration: {result:?}"),
            () = retry_started.notified() => {}
        }
    })
    .await
    .expect("hand-off retries restoration");
    let unsettled = state
        .storage
        .get_schedule_run(run.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(unsettled.state, ScheduleRunState::Running);
    assert!(
        state
            .storage
            .list_delivery_records()
            .await
            .unwrap()
            .is_empty()
    );

    storage
        .with_conn(|conn| {
            conn.execute_batch("DROP TRIGGER reject_queue_restore")?;
            Ok(())
        })
        .await
        .unwrap();
    let _ = tokio::time::timeout(bound, drain).await.unwrap().unwrap();
    let restored = state
        .storage
        .get_schedule_run(run.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(restored.state, ScheduleRunState::Pending);
    assert!(restored.turn_id.is_none());
    assert_eq!(
        state
            .storage
            .list_queued_turn_inputs(session_id)
            .await
            .unwrap()[0]
            .id,
        queued_id
    );

    let finished = swage_gateway::turn_queue::drain_queue(&state, session_id)
        .await
        .unwrap()
        .unwrap();
    let completed = state
        .storage
        .get_schedule_run(run.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(completed.state, ScheduleRunState::Completed);
    assert_eq!(completed.turn_id, Some(finished));
    assert_eq!(completed.output_text.as_deref(), Some("restored reply"));
    let deliveries = state.storage.list_delivery_records().await.unwrap();
    assert_eq!(deliveries.len(), 1);
    assert_eq!(deliveries[0].run_id, Some(run.id));
}

#[tokio::test(flavor = "multi_thread")]
async fn busy_continuation_queues_then_settles_the_run_and_enforces_the_cap() {
    let dir = tempfile::tempdir().unwrap();
    let (started_tx, started_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    let state = test_state(
        &dir.path().join("busy.db"),
        StallProvider::new("queued schedule reply", started_tx, release_rx),
    );
    let router = build_router(state.clone());
    let session_id = create_conversation(&router).await;
    let active = swage_gateway::automated_turn::create_placeholder_turn(
        &state,
        session_id,
        "gateway",
        "person is working",
    )
    .await
    .unwrap();
    let created = schedule::create_schedule(
        &state,
        create_request(
            "check in",
            ScheduleSpec::Interval {
                every: "every 5 seconds".into(),
                times: None,
            },
            continuation(session_id),
        ),
        ScheduleCreator::User,
    )
    .await
    .unwrap();
    let run = schedule::trigger_schedule(&state, created.id)
        .await
        .unwrap()
        .run;
    assert_eq!(
        run.state,
        ScheduleRunState::Pending,
        "a busy session holds the run pending instead of skipping it"
    );
    assert!(run.turn_id.is_none());
    let queued = state
        .storage
        .list_queued_turn_inputs(session_id)
        .await
        .unwrap();
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].origin, swage_storage::MessageOrigin::Schedule);
    let (_, detail) = request_json(
        &router,
        "GET",
        &format!("/api/conversations/{session_id}"),
        None,
    )
    .await;
    assert_eq!(detail["queued"][0]["origin"], "schedule");
    let suppressed = schedule::trigger_schedule(&state, created.id)
        .await
        .unwrap()
        .run;
    assert_eq!(suppressed.state, ScheduleRunState::Skipped);
    assert_eq!(suppressed.skip_reason, Some(SkipReason::Overlap));
    assert_eq!(
        state
            .storage
            .list_queued_turn_inputs(session_id)
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(
        swage_gateway::turn_queue::drain_queue(&state, session_id)
            .await
            .unwrap()
            .is_none(),
        "a lost claim must retain the queue"
    );
    let still_waiting = state
        .storage
        .get_schedule_run(run.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(still_waiting.state, ScheduleRunState::Pending);
    assert!(
        still_waiting.turn_id.is_none(),
        "a lost turn claim cannot attach the run"
    );
    assert_eq!(
        state
            .storage
            .list_queued_turn_inputs(session_id)
            .await
            .unwrap()[0]
            .id,
        queued[0].id
    );
    state
        .storage
        .update_turn_state(active, TurnState::Interrupted)
        .await
        .unwrap();
    assert_eq!(
        state
            .storage
            .list_queued_turn_inputs(session_id)
            .await
            .unwrap()
            .len(),
        1
    );
    // Restart recovery must distinguish a durable queued brief from an orphan.
    assert_eq!(
        state
            .storage
            .recover_incomplete_schedule_runs("restart")
            .await
            .unwrap(),
        0
    );
    let draining_state = state.clone();
    let draining = tokio::spawn(async move {
        swage_gateway::turn_queue::drain_queue(&draining_state, session_id).await
    });
    tokio::time::timeout(std::time::Duration::from_secs(10), started_rx)
        .await
        .unwrap()
        .unwrap();
    let running = state
        .storage
        .get_schedule_run(run.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(running.state, ScheduleRunState::Running);
    assert!(running.turn_id.is_some());
    assert!(running.started_at.is_some());
    release_tx.send(()).unwrap();
    let drained = draining.await.unwrap().unwrap().unwrap();
    let run = state
        .storage
        .get_schedule_run(run.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(run.turn_id, Some(drained));
    assert_eq!(run.state, ScheduleRunState::Completed);
    assert_eq!(run.output_text.as_deref(), Some("queued schedule reply"));
    let deliveries = state.storage.list_delivery_records().await.unwrap();
    let deliveries: Vec<_> = deliveries
        .into_iter()
        .filter(|delivery| delivery.run_id == Some(run.id))
        .collect();
    assert_eq!(deliveries.len(), 1);
    assert_eq!(deliveries[0].turn_id, Some(drained));
    assert!(run.started_at.is_some(), "the drain stamps the run's start");
    assert!(
        state
            .storage
            .list_queued_turn_inputs(session_id)
            .await
            .unwrap()
            .is_empty()
    );
}

// ---------------------------------------------------------------------------
// Delivery
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn completed_runs_deliver_to_local_and_channel_targets() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(
        &dir.path().join("delivery.db"),
        MockProvider::new(vec![text_round("scheduled reply")]),
    );
    let router = build_router(state.clone());
    let session_id = create_conversation(&router).await;

    let created = schedule::create_schedule(
        &state,
        CreateScheduleRequest {
            message: "deliver me".into(),
            spec: ScheduleSpec::Interval {
                every: "every 5 seconds".into(),
                times: None,
            },
            session: continuation(session_id),
            routing: Some(DeliveryRoutingRequest {
                deliver_to_origin: false,
                home_target: None,
                explicit_targets: vec![DeliveryTarget::Channel {
                    integration:
                        swage_protocol::client::delivery::ExternalChannelIntegration::DevThread,
                    account: "workspace-a".into(),
                    conversation: "room-1/topic-9".into(),
                }],
                store_local_output: true,
            }),
            gate: None,
            script: None,
        },
        ScheduleCreator::User,
    )
    .await
    .unwrap();

    tick_to_completion(&state, created.next_run_at.unwrap()).await;

    let runs = state.storage.list_schedule_runs(created.id).await.unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].output_text.as_deref(), Some("scheduled reply"));

    let (_, delivery_log) = request_json(
        &router,
        "GET",
        &format!("/api/deliveries/log?session_id={session_id}"),
        None,
    )
    .await;
    let deliveries = delivery_log["deliveries"].as_array().unwrap();
    assert_eq!(deliveries.len(), 2);
    assert_eq!(deliveries[0]["target"]["kind"], "channel");
    assert_eq!(deliveries[1]["target"]["kind"], "local_storage");
    assert!(
        deliveries
            .iter()
            .all(|delivery| delivery["content"] == "scheduled reply")
    );
    assert!(deliveries.iter().all(|delivery| {
        delivery["run_id"] == runs[0].id.to_string()
            && delivery["turn_id"] == runs[0].turn_id.unwrap().to_string()
    }));
}

#[tokio::test(flavor = "multi_thread")]
async fn completed_runs_deliver_to_a_surface_through_the_surface_substrate() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(
        &dir.path().join("surface-delivery.db"),
        MockProvider::new(vec![text_round("scheduled surface output")]),
    );
    let router = build_router(state.clone());
    let session_id = create_conversation(&router).await;
    let surface = swage_gateway::surface::create_surface(
        &state,
        session_id,
        CreateSurfaceRequest {
            title: "Schedule output".into(),
            library_entry_id: None,
        },
        "user",
    )
    .await
    .unwrap();
    let mut events = state.broadcast.subscribe();

    let created = schedule::create_schedule(
        &state,
        CreateScheduleRequest {
            routing: Some(DeliveryRoutingRequest {
                deliver_to_origin: false,
                home_target: None,
                explicit_targets: vec![DeliveryTarget::Surface {
                    surface_id: surface.id,
                }],
                store_local_output: false,
            }),
            ..create_request(
                "write the scheduled output",
                ScheduleSpec::Interval {
                    every: "every 5 seconds".into(),
                    times: None,
                },
                continuation(session_id),
            )
        },
        ScheduleCreator::User,
    )
    .await
    .unwrap();

    tick_to_completion(&state, created.next_run_at.unwrap()).await;

    let modules = state
        .storage
        .list_surface_modules(surface.id)
        .await
        .unwrap();
    assert_eq!(modules.len(), 1);
    assert_eq!(modules[0].source, "scheduled surface output");
    // The run's own events (its brief announced, its turn's progress) share
    // the broadcast; the surface signal is the one this test is about.
    let event = loop {
        match events.recv().await.unwrap() {
            event @ swage_protocol::client::websocket::ServerEvent::SurfaceUpdated { .. } => {
                break event;
            }
            _ => continue,
        }
    };
    assert!(matches!(
        event,
        swage_protocol::client::websocket::ServerEvent::SurfaceUpdated {
            surface_id,
            module_id: Some(_),
        } if surface_id == surface.id
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn surface_delivery_rejects_a_surface_of_another_session_and_any_fresh_policy() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(
        &dir.path().join("cross-session-surface.db"),
        MockProvider::new(vec![]),
    );
    let router = build_router(state.clone());
    let default = state.topic_store.general_scope().await.unwrap();
    let owner = create_conversation(&router).await;
    let other = create_conversation(&router).await;
    let surface = swage_gateway::surface::create_surface(
        &state,
        owner,
        CreateSurfaceRequest {
            title: "Owner's surface".into(),
            library_entry_id: None,
        },
        "user",
    )
    .await
    .unwrap();
    let routing = || {
        Some(DeliveryRoutingRequest {
            deliver_to_origin: false,
            home_target: None,
            explicit_targets: vec![DeliveryTarget::Surface {
                surface_id: surface.id,
            }],
            store_local_output: false,
        })
    };
    let request = |session: SessionPolicy| CreateScheduleRequest {
        message: "write elsewhere".into(),
        spec: ScheduleSpec::Interval {
            every: "every 5 seconds".into(),
            times: None,
        },
        session,
        routing: routing(),
        gate: None,
        script: None,
    };

    let error = schedule::create_schedule(
        &state,
        request(SessionPolicy::Continuation { session_id: other }),
        ScheduleCreator::User,
    )
    .await
    .expect_err("another session's surface must be refused at schedule creation");
    assert!(error.to_string().contains("schedule's session"));

    let error = schedule::create_schedule(
        &state,
        request(SessionPolicy::Fresh {
            topic_id: Some(default.id),
            agent_id: "gateway".into(),
        }),
        ScheduleCreator::User,
    )
    .await
    .expect_err("a fresh session has no surface to deliver to");
    assert!(error.to_string().contains("continuation"));

    schedule::create_schedule(
        &state,
        request(SessionPolicy::Continuation { session_id: owner }),
        ScheduleCreator::User,
    )
    .await
    .expect("the owning session's surface is a valid target");
}

#[tokio::test(flavor = "multi_thread")]
async fn empty_successful_run_records_a_distinct_state() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(
        &dir.path().join("empty-run.db"),
        MockProvider::new(vec![text_round("")]),
    );
    let router = build_router(state.clone());
    let session_id = create_conversation(&router).await;

    let created = schedule::create_schedule(
        &state,
        create_request(
            "produce no visible text",
            ScheduleSpec::Interval {
                every: "every 5 seconds".into(),
                times: None,
            },
            continuation(session_id),
        ),
        ScheduleCreator::User,
    )
    .await
    .unwrap();

    tick_to_completion(&state, created.next_run_at.unwrap()).await;

    let runs = state.storage.list_schedule_runs(created.id).await.unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].state, ScheduleRunState::CompletedEmpty);
    assert_eq!(runs[0].output_text.as_deref(), Some(""));
    assert!(runs[0].completed_at.is_some());

    let api = schedule::list_schedule_runs(&state, created.id)
        .await
        .unwrap();
    assert_eq!(api.runs[0].state.to_string(), "completed_empty");
}

// ---------------------------------------------------------------------------
// Restart recovery
// ---------------------------------------------------------------------------

/// Emits optional partial text, signals that the stream is being consumed,
/// then waits indefinitely without completing the response.
struct PendingProvider {
    started: Mutex<Option<oneshot::Sender<()>>>,
    partial_output: Option<String>,
}

#[async_trait]
impl LlmProvider for PendingProvider {
    fn model_id(&self) -> &str {
        "non-answering-mock"
    }

    async fn complete(
        &self,
        _request: CompletionRequest,
    ) -> Result<CompletionResponse, ProviderError> {
        unreachable!("the interrupted schedule does not gate")
    }

    async fn complete_with_tools(
        &self,
        _request: ToolCompletionRequest,
    ) -> Result<ToolCompletionResponse, ProviderError> {
        unreachable!("the interrupted schedule does not use tool completion")
    }

    fn stream(
        &self,
        _request: CompletionRequest,
    ) -> Pin<Box<dyn futures::Stream<Item = StreamChunk> + Send>> {
        let started = self.started.lock().unwrap().take().unwrap();
        let partial = self
            .partial_output
            .clone()
            .map(|content| StreamChunk::Delta { content });
        Box::pin(
            futures::stream::iter(partial).chain(futures::stream::once(async move {
                started.send(()).unwrap();
                std::future::pending().await
            })),
        )
    }
}

async fn assert_shutdown_accounts_for_in_flight_schedule(
    via_http: bool,
    partial_output: Option<&str>,
) {
    let dir = tempfile::tempdir().unwrap();
    let (started_tx, started_rx) = oneshot::channel();
    let state = test_state(
        &dir.path().join("shutdown.db"),
        PendingProvider {
            started: Mutex::new(Some(started_tx)),
            partial_output: partial_output.map(str::to_owned),
        },
    );
    let router = build_router(state.clone());
    let session_id = create_conversation(&router).await;
    let created = schedule::create_schedule(
        &state,
        one_shot_request(session_id, Utc::now() + Duration::seconds(5)),
        ScheduleCreator::User,
    )
    .await
    .unwrap();
    let mut handles = schedule::tick_once(&state, created.next_run_at.unwrap())
        .await
        .unwrap();
    assert_eq!(handles.len(), 1);
    tokio::time::timeout(std::time::Duration::from_secs(10), started_rx)
        .await
        .expect("the scheduled turn must reach the provider")
        .unwrap();

    let runs = state.storage.list_schedule_runs(created.id).await.unwrap();
    assert_eq!(runs.len(), 1);
    let run_id = runs[0].id;
    let turn_id = runs[0].turn_id.unwrap();
    assert_eq!(runs[0].state, ScheduleRunState::Running);
    assert!(state.session_is_occupied(session_id).await);

    if via_http {
        // The CLI stop signals this endpoint; startup then cancels active turns.
        let (status, _) = request_json(&router, "POST", "/api/shutdown", None).await;
        assert_eq!(status, StatusCode::OK);
        assert!(state.shutdown_signal.is_cancelled());
    }
    // SIGTERM/SIGINT reach this same cleanup without the HTTP endpoint.
    swage_gateway::shutdown::shutdown_active_turns(&state).await;
    tokio::time::timeout(std::time::Duration::from_secs(10), handles.remove(0))
        .await
        .expect("the cancelled schedule must settle")
        .unwrap();

    let run = state
        .storage
        .get_schedule_run(run_id)
        .await
        .unwrap()
        .unwrap();
    let turn = state.storage.get_turn(turn_id).await.unwrap().unwrap();
    assert_eq!(turn.state, TurnState::Interrupted);
    assert_eq!(turn.assistant_response.as_deref(), partial_output);
    assert_eq!(run.state, ScheduleRunState::Failed);
    assert_eq!(run.output_text.as_deref(), partial_output);
    assert_eq!(
        run.error_message.as_deref(),
        Some(
            "Swage stopped while this run was going, so it did not finish. It is not run again by itself."
        ),
        "a shutdown-cancelled schedule must name the interruption"
    );
    let deliveries = state.storage.list_delivery_records().await.unwrap();
    let records: Vec<_> = deliveries
        .iter()
        .filter(|record| record.run_id == Some(run_id))
        .collect();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].target, json!({ "kind": "no_delivery" }));
    assert_eq!(records[0].status, "not_delivered");
    assert!(records[0].content.is_empty());
    assert_eq!(records[0].error, run.error_message);

    let counts = swage_gateway::shutdown::recover_orphaned_background_runs(&*state.storage)
        .await
        .unwrap();
    assert_eq!(counts.schedule_runs_ended, 0);
    assert_eq!(
        serde_json::to_value(state.storage.list_delivery_records().await.unwrap()).unwrap(),
        serde_json::to_value(deliveries).unwrap(),
        "restart recovery must preserve the shutdown account"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn graceful_http_shutdown_records_interruption_for_in_flight_schedule() {
    assert_shutdown_accounts_for_in_flight_schedule(true, None).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn graceful_signal_shutdown_records_interruption_for_in_flight_schedule() {
    assert_shutdown_accounts_for_in_flight_schedule(false, None).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn graceful_shutdown_keeps_partial_output_without_delivering_it() {
    assert_shutdown_accounts_for_in_flight_schedule(true, Some("unfinished output")).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn provider_failure_without_reply_stays_a_failure_even_during_shutdown() {
    for shutdown_started in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let state = test_state(
            &dir.path().join("no-reply.db"),
            MockProvider::new(vec![vec![StreamChunk::Error {
                message: "provider ended without a reply".into(),
            }]]),
        );
        let router = build_router(state.clone());
        let session_id = create_conversation(&router).await;
        let created = schedule::create_schedule(
            &state,
            one_shot_request(session_id, Utc::now() + Duration::seconds(5)),
            ScheduleCreator::User,
        )
        .await
        .unwrap();
        if shutdown_started {
            // A shutdown marker alone cannot turn a provider failure without
            // a reply into a cancellation; no turn is active here.
            swage_gateway::shutdown::shutdown_active_turns(&state).await;
        }
        tick_to_completion(&state, created.next_run_at.unwrap()).await;
        let runs = state.storage.list_schedule_runs(created.id).await.unwrap();
        assert_eq!(runs.len(), 1);
        let run = &runs[0];
        assert_eq!(run.state, ScheduleRunState::Failed);
        let turn = state
            .storage
            .get_turn(run.turn_id.unwrap())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(turn.state, TurnState::Failed);
        assert!(turn.assistant_response.is_none());
        assert_eq!(run.error_message, turn.failure_message);
        assert!(
            run.error_message
                .as_deref()
                .unwrap()
                .contains("provider ended without a reply")
        );
        let deliveries = state.storage.list_run_deliveries(run.id).await.unwrap();
        assert_eq!(deliveries.len(), 1);
        let notice = &deliveries[0];
        assert!(notice.content.contains("failed"));
        assert!(!notice.content.contains("provider ended without a reply"));
        use swage_protocol::client::schedule::RunDeliveryStatus;
        assert_eq!(
            notice.status,
            if shutdown_started {
                RunDeliveryStatus::Waiting
            } else {
                RunDeliveryStatus::Sent
            }
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn restart_recovery_fails_runs_orphaned_by_a_previous_process() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(&dir.path().join("recovery.db"), MockProvider::new(vec![]));
    let router = build_router(state.clone());
    let session_id = create_conversation(&router).await;

    // Two schedules, each left with a run mid-flight by an unclean
    // shutdown. They sit on separate schedules because the one-in-flight
    // guard permits only one non-terminal run per schedule; recovery sweeps
    // the whole table regardless.
    let make_schedule = || {
        schedule::create_schedule(
            &state,
            create_request(
                "interrupted work",
                ScheduleSpec::Interval {
                    every: "every 5 seconds".into(),
                    times: None,
                },
                continuation(session_id),
            ),
            ScheduleCreator::User,
        )
    };
    let schedule_a = make_schedule().await.unwrap();
    let schedule_b = make_schedule().await.unwrap();
    let schedule_c = make_schedule().await.unwrap();
    let accounted = state
        .storage
        .create_schedule_run(NewScheduleRun::pending(
            schedule_c.id,
            ScheduleRunTrigger::Tick,
            Some(Utc::now()),
        ))
        .await
        .unwrap();
    swage_gateway::channel_gateway::record_no_delivery(&state, accounted.id, "existing account")
        .await
        .unwrap();
    let before = state.storage.list_delivery_records().await.unwrap();

    let pending = state
        .storage
        .create_schedule_run(NewScheduleRun::pending(
            schedule_a.id,
            ScheduleRunTrigger::Tick,
            Some(Utc::now()),
        ))
        .await
        .unwrap();
    let running = state
        .storage
        .create_schedule_run(NewScheduleRun::pending(
            schedule_b.id,
            ScheduleRunTrigger::Tick,
            Some(Utc::now()),
        ))
        .await
        .unwrap();
    state
        .storage
        .update_schedule_run(
            running.id,
            ScheduleRunUpdate {
                state: Some(ScheduleRunState::Running),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    let counts = swage_gateway::shutdown::recover_orphaned_background_runs(&*state.storage)
        .await
        .unwrap();
    assert_eq!(counts.schedule_runs_ended, 3);
    let deliveries = state.storage.list_delivery_records().await.unwrap();

    for run_id in [pending.id, running.id] {
        let run = state
            .storage
            .get_schedule_run(run_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(run.state, ScheduleRunState::Failed);
        assert!(
            run.error_message
                .as_deref()
                .unwrap()
                .contains("Swage stopped")
        );
        assert!(run.completed_at.is_some());
        let records: Vec<_> = deliveries
            .iter()
            .filter(|record| record.run_id == Some(run_id))
            .collect();
        assert_eq!(
            records.len(),
            1,
            "each recovered run needs one delivery account"
        );
        let record = records[0];
        assert_eq!(record.target, serde_json::json!({ "kind": "no_delivery" }));
        assert_eq!(record.status, "not_delivered");
        assert!(record.content.is_empty());
        assert_eq!(record.error, run.error_message);
        assert_eq!(
            record.error.as_deref(),
            Some(
                "Swage stopped while this run was going, so it did not finish. It is not run again by itself."
            )
        );
    }
    let existing: Vec<_> = deliveries
        .iter()
        .filter(|record| record.run_id == Some(accounted.id))
        .collect();
    assert_eq!(
        existing.len(),
        1,
        "recovery preserves an existing delivery account"
    );
    assert_eq!(
        serde_json::to_value(existing[0]).unwrap(),
        serde_json::to_value(&before[0]).unwrap()
    );
    let counts = swage_gateway::shutdown::recover_orphaned_background_runs(&*state.storage)
        .await
        .unwrap();
    assert_eq!(counts.schedule_runs_ended, 0);
    assert_eq!(
        serde_json::to_value(state.storage.list_delivery_records().await.unwrap()).unwrap(),
        serde_json::to_value(deliveries).unwrap()
    );
}

// ---------------------------------------------------------------------------
// One-shot lifecycle (item 1)
// ---------------------------------------------------------------------------

/// A one-shot request at a given moment.
fn one_shot_request(session_id: Uuid, at: chrono::DateTime<Utc>) -> CreateScheduleRequest {
    create_request(
        "one and done",
        ScheduleSpec::OneShot {
            at: at.to_rfc3339(),
            time_zone: None,
        },
        continuation(session_id),
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn paused_future_one_shot_resumes_and_still_fires() {
    // The regression: pausing then resuming a one-shot whose moment is still
    // ahead used to complete it, silently cancelling a pending run. It must
    // resume active and keep its moment.
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(
        &dir.path().join("resume-future.db"),
        MockProvider::new(vec![]),
    );
    let router = build_router(state.clone());
    let session_id = create_conversation(&router).await;

    let moment = Utc::now() + Duration::hours(1);
    let created = schedule::create_schedule(
        &state,
        one_shot_request(session_id, moment),
        ScheduleCreator::User,
    )
    .await
    .unwrap();

    schedule::pause_schedule(&state, created.id).await.unwrap();
    let resumed = schedule::resume_schedule(&state, created.id).await.unwrap();

    assert_eq!(resumed.status, ScheduleStatus::Active);
    assert_eq!(
        resumed.next_run_at.map(|t| t.to_rfc3339()),
        Some(moment.to_rfc3339()),
        "a future one-shot keeps its original moment on resume"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn paused_lapsed_one_shot_resumes_completed_without_firing() {
    // A never-fired one-shot whose moment passed while paused completes on
    // resume — deliberately, without a surprise late run.
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(
        &dir.path().join("resume-lapsed.db"),
        MockProvider::new(vec![]),
    );
    let router = build_router(state.clone());
    let session_id = create_conversation(&router).await;

    let lapsed = Utc::now() - Duration::hours(1);
    let created = schedule::create_schedule(
        &state,
        one_shot_request(session_id, lapsed),
        ScheduleCreator::User,
    )
    .await
    .unwrap();
    schedule::pause_schedule(&state, created.id).await.unwrap();

    let resumed = schedule::resume_schedule(&state, created.id).await.unwrap();
    assert_eq!(resumed.status, ScheduleStatus::Completed);
    assert!(resumed.next_run_at.is_none());

    let runs = state.storage.list_schedule_runs(created.id).await.unwrap();
    assert!(
        runs.is_empty(),
        "resuming a lapsed one-shot must not fire it"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn fired_one_shot_never_refires_via_pause_resume_or_unchanged_update() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(
        &dir.path().join("fired-oneshot.db"),
        MockProvider::new(vec![text_round("first")]),
    );
    let router = build_router(state.clone());
    let session_id = create_conversation(&router).await;

    let moment = Utc::now() - Duration::seconds(1);
    let created = schedule::create_schedule(
        &state,
        one_shot_request(session_id, moment),
        ScheduleCreator::User,
    )
    .await
    .unwrap();

    // Fire it.
    tick_to_completion(&state, Utc::now()).await;
    let after_fire = state
        .storage
        .get_schedule(created.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after_fire.status, ScheduleStatus::Completed);
    assert_eq!(
        state
            .storage
            .list_schedule_runs(created.id)
            .await
            .unwrap()
            .len(),
        1
    );

    // Pause/resume must not revive a fired one-shot.
    schedule::pause_schedule(&state, created.id).await.unwrap();
    let resumed = schedule::resume_schedule(&state, created.id).await.unwrap();
    assert_eq!(resumed.status, ScheduleStatus::Completed);

    // An update that leaves the moment unchanged must not revive it either.
    schedule::update_schedule(
        &state,
        created.id,
        UpdateScheduleRequest {
            message: Some("still done".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    tick_to_completion(&state, Utc::now()).await;
    assert_eq!(
        state
            .storage
            .list_schedule_runs(created.id)
            .await
            .unwrap()
            .len(),
        1,
        "a fired one-shot must never fire again"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn updating_one_shot_moment_to_future_rearms_and_fires_once_more() {
    // The one sanctioned re-arm: fired -> update to a future moment ->
    // fires exactly once more.
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(
        &dir.path().join("rearm-oneshot.db"),
        MockProvider::new(vec![text_round("first"), text_round("second")]),
    );
    let router = build_router(state.clone());
    let session_id = create_conversation(&router).await;

    let created = schedule::create_schedule(
        &state,
        one_shot_request(session_id, Utc::now() - Duration::seconds(1)),
        ScheduleCreator::User,
    )
    .await
    .unwrap();

    tick_to_completion(&state, Utc::now()).await;
    assert_eq!(
        state
            .storage
            .get_schedule(created.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        ScheduleStatus::Completed
    );

    // Re-arm to a future moment: revives from completed.
    let rearm_at = Utc::now() + Duration::seconds(1);
    let rearmed = schedule::update_schedule(
        &state,
        created.id,
        UpdateScheduleRequest {
            spec: Some(ScheduleSpec::OneShot {
                at: rearm_at.to_rfc3339(),
                time_zone: None,
            }),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(rearmed.status, ScheduleStatus::Active);
    assert_eq!(
        rearmed.next_run_at.map(|t| t.to_rfc3339()),
        Some(rearm_at.to_rfc3339())
    );

    // The re-armed moment fires once more, then the schedule is spent again.
    tick_to_completion(&state, rearm_at).await;
    let runs = state.storage.list_schedule_runs(created.id).await.unwrap();
    assert_eq!(runs.len(), 2, "re-armed one-shot fires exactly once more");
    assert!(
        runs.iter()
            .all(|run| run.state == ScheduleRunState::Completed)
    );
    assert_eq!(
        state
            .storage
            .get_schedule(created.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        ScheduleStatus::Completed
    );
}

// ---------------------------------------------------------------------------
// Terminal run state on every failure seam (item 2) + trigger contract (item 4)
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn trigger_returns_the_recorded_failed_run_over_http() {
    // The endpoint's contract: a valid request returns the recorded run in
    // whatever terminal state it reached — a failed run comes back 202 with
    // its failure in the body, never as a 4xx (item 4). The run here fails
    // at delivery, after producing output.
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(
        &dir.path().join("trigger-failed.db"),
        MockProvider::new(vec![text_round("produced output")]),
    );
    let router = build_router(state.clone());
    let session_id = create_conversation(&router).await;
    let (_, created) = request_json(
        &router,
        "POST",
        "/api/schedules",
        Some(json!({
            "message": "undeliverable",
            "spec": {"kind": "interval", "every": "every 5 seconds"},
            "session": {"policy": "continuation", "session_id": session_id},
            "routing": {
                "deliver_to_origin": false,
                "home_target": null,
                "explicit_targets": [{"kind": "webhook", "url": "not-a-valid-url"}],
                "store_local_output": false
            },
        })),
    )
    .await;
    let schedule_id = created["id"].as_str().unwrap();

    let (status, body) = request_json(
        &router,
        "POST",
        &format!("/api/schedules/{schedule_id}/trigger"),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::ACCEPTED,
        "a valid request returns the run whatever becomes of it"
    );
    let ended = settled_run(&router, schedule_id, &body).await;
    assert_eq!(ended["state"], "failed");
    assert!(ended["error_message"].is_string());
    assert!(ended["completed_at"].is_string());
    // The output the turn produced survives on the failed run.
    assert_eq!(ended["output_text"], "produced output");
}

/// The run a trigger's answer named, as the schedule's runs show it once it
/// has ended.
async fn settled_run(
    router: &axum::Router,
    schedule_id: &str,
    triggered: &serde_json::Value,
) -> serde_json::Value {
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        loop {
            let (_, listed) = request_json(
                router,
                "GET",
                &format!("/api/schedules/{schedule_id}/runs"),
                None,
            )
            .await;
            let run = listed["runs"]
                .as_array()
                .unwrap()
                .iter()
                .find(|run| run["id"] == triggered["run"]["id"])
                .expect("the run is recorded")
                .clone();
            if run["completed_at"].is_string() {
                return run;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the run ends")
}

/// Answers a gate only when told to, so that a test can act while a run is
/// still at its gate, and then lets the run through.
struct HeldGateProvider {
    asked: Mutex<Option<oneshot::Sender<()>>>,
    answer: Mutex<Option<oneshot::Receiver<()>>>,
}

#[async_trait]
impl LlmProvider for HeldGateProvider {
    fn model_id(&self) -> &str {
        "held-gate-mock"
    }

    async fn complete(
        &self,
        _request: CompletionRequest,
    ) -> Result<CompletionResponse, ProviderError> {
        if let Some(asked) = self.asked.lock().unwrap().take() {
            let _ = asked.send(());
        }
        let answer = self.answer.lock().unwrap().take();
        if let Some(answer) = answer {
            let _ = answer.await;
        }
        Ok(CompletionResponse {
            content: r#"{"verdict": "run", "reasoning": "there is work"}"#.into(),
            usage: Some(swage_core::TokenUsage::new(1, 1)),
            finish_reason: FinishReason::Stop,
            provider_stop_reason: None,
            cost: None,
            model: None,
            upstream: None,
        })
    }

    async fn complete_with_tools(
        &self,
        _request: ToolCompletionRequest,
    ) -> Result<ToolCompletionResponse, ProviderError> {
        unreachable!("schedule tests do not use tool completion")
    }

    fn stream(
        &self,
        _request: CompletionRequest,
    ) -> Pin<Box<dyn futures::Stream<Item = StreamChunk> + Send>> {
        Box::pin(futures::stream::iter(text_round("the next run's answer")))
    }
}

/// A schedule deleted while its run is at the gate leaves the run nothing to
/// be recorded on. The turn it opened in the conversation is ended all the
/// same, and says why, so the conversation goes on taking messages.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_that_fails_before_its_turn_starts_ends_that_turn() {
    let dir = tempfile::tempdir().unwrap();
    let (asked_tx, asked_rx) = oneshot::channel();
    let (answer_tx, answer_rx) = oneshot::channel();
    let state = test_state_with_config(
        &dir.path().join("deleted-at-the-gate.db"),
        HeldGateProvider {
            asked: Mutex::new(Some(asked_tx)),
            answer: Mutex::new(Some(answer_rx)),
        },
        config_with_gate_model(),
    );
    let router = build_router(state.clone());
    let session_id = create_conversation(&router).await;
    let hourly = || ScheduleSpec::Interval {
        every: "every 1 hour".into(),
        times: None,
    };
    let gated = schedule::create_schedule(
        &state,
        CreateScheduleRequest {
            gate: Some(GateConfig {
                model: GATE_MODEL.into(),
                criteria: None,
                observations: Vec::new(),
            }),
            ..create_request("water the beds", hourly(), continuation(session_id))
        },
        ScheduleCreator::User,
    )
    .await
    .unwrap();

    let firing = tokio::spawn({
        let state = state.clone();
        async move { schedule::trigger_schedule(&state, gated.id).await }
    });
    asked_rx.await.expect("the run reaches its gate");
    assert!(schedule::delete_schedule(&state, gated.id).await.unwrap());
    answer_tx.send(()).expect("the gate is still waiting");
    tokio::time::timeout(std::time::Duration::from_secs(20), firing)
        .await
        .expect("the firing ends")
        .unwrap()
        .expect_err("the run has no record left to answer with");

    let mut opened = Vec::new();
    for thread in state.storage.list_by_session(session_id).await.unwrap() {
        opened.extend(state.storage.list_turns_by_thread(thread.id).await.unwrap());
    }
    assert_eq!(opened.len(), 1, "the run opened its turn");
    assert_eq!(opened[0].state, TurnState::Failed);
    assert!(
        opened[0]
            .failure_message
            .as_deref()
            .is_some_and(|reason| reason.contains("schedule was deleted")),
        "{:?}",
        opened[0].failure_message
    );
    let (status, conversation) = request_json(
        &router,
        "GET",
        &format!("/api/conversations/{session_id}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{conversation}");
    let messages = conversation["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 1, "{conversation}");
    assert_eq!(messages[0]["origin"], "schedule");
    assert_eq!(messages[0]["turn_state"], "failed");
    assert!(
        messages[0]["content"]
            .as_str()
            .is_some_and(|brief| brief.contains("water the beds")),
        "{conversation}"
    );
    assert!(
        messages[0]["failure_message"]
            .as_str()
            .is_some_and(|reason| reason.contains("schedule was deleted")),
        "{conversation}"
    );

    let next = schedule::create_schedule(
        &state,
        create_request("look again", hourly(), continuation(session_id)),
        ScheduleCreator::User,
    )
    .await
    .unwrap();
    let run = schedule::trigger_schedule(&state, next.id)
        .await
        .unwrap()
        .run;
    assert_eq!(
        run.state,
        ScheduleRunState::Completed,
        "the conversation takes the next turn"
    );
}

/// A page that fires a schedule and goes away: the request is given up the
/// moment the run's turn is at work, and the run still reaches its recorded
/// end and lets the next one through.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_outlives_the_request_that_fired_it() {
    let dir = tempfile::tempdir().unwrap();
    let (started_tx, started_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    let state = test_state(
        &dir.path().join("reload.db"),
        StallProvider::new("finished anyway", started_tx, release_rx),
    );
    let router = build_router(state.clone());
    let session_id = create_conversation(&router).await;
    let created = schedule::create_schedule(
        &state,
        create_request(
            "long work",
            ScheduleSpec::Interval {
                every: "every 1 hour".into(),
                times: None,
            },
            continuation(session_id),
        ),
        ScheduleCreator::User,
    )
    .await
    .unwrap();

    let page = tokio::spawn({
        let router = router.clone();
        let path = format!("/api/schedules/{}/trigger", created.id);
        async move { request_json(&router, "POST", &path, None).await }
    });
    started_rx.await.expect("the run's turn starts");
    page.abort();
    let _ = page.await;
    release_tx
        .send(())
        .expect("the turn is still waiting on its provider");

    let run = tokio::time::timeout(std::time::Duration::from_secs(20), async {
        loop {
            let runs = state.storage.list_schedule_runs(created.id).await.unwrap();
            if let [run] = runs.as_slice()
                && run.completed_at.is_some()
            {
                return run.clone();
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the run ends");
    assert_eq!(run.state, ScheduleRunState::Completed);
    assert_eq!(run.output_text.as_deref(), Some("finished anyway"));

    let next = schedule::trigger_schedule(&state, created.id)
        .await
        .unwrap()
        .run;
    assert_ne!(next.skip_reason, Some(SkipReason::Overlap));
}

#[tokio::test(flavor = "multi_thread")]
async fn delivery_failure_preserves_output_on_the_failed_run() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(
        &dir.path().join("delivery-fail.db"),
        MockProvider::new(vec![text_round("hard-won output")]),
    );
    let router = build_router(state.clone());
    let session_id = create_conversation(&router).await;

    // Route to a webhook whose URL cannot even be parsed: delivery fails
    // after the turn has already produced output.
    let created = schedule::create_schedule(
        &state,
        CreateScheduleRequest {
            routing: Some(DeliveryRoutingRequest {
                deliver_to_origin: false,
                home_target: None,
                explicit_targets: vec![DeliveryTarget::Webhook {
                    url: "not-a-valid-url".into(),
                }],
                store_local_output: false,
            }),
            ..create_request(
                "undeliverable",
                ScheduleSpec::Interval {
                    every: "every 5 seconds".into(),
                    times: None,
                },
                continuation(session_id),
            )
        },
        ScheduleCreator::User,
    )
    .await
    .unwrap();

    let run = schedule::trigger_schedule(&state, created.id)
        .await
        .unwrap()
        .run;
    assert_eq!(run.state, ScheduleRunState::Failed);
    assert_eq!(
        run.output_text.as_deref(),
        Some("hard-won output"),
        "output the turn produced stays on the failed run"
    );
    assert!(
        run.error_message.as_deref().unwrap().starts_with(
            "This run could not send its output: The destination is not a web address"
        )
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn webhook_failure_names_its_target_without_repeating_the_reason() {
    // Reserve the port without listening so connection attempts are refused.
    let destination = tokio::net::TcpSocket::new_v4().unwrap();
    destination.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let origin = format!("http://{}", destination.local_addr().unwrap());
    let url = format!("{origin}/schedule-output?key=private");
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(
        &dir.path().join("webhook-failure.db"),
        MockProvider::new(vec![text_round("retained output")]),
    );
    let router = build_router(state.clone());
    let session_id = create_conversation(&router).await;
    let created = schedule::create_schedule(
        &state,
        CreateScheduleRequest {
            routing: Some(DeliveryRoutingRequest {
                deliver_to_origin: false,
                home_target: None,
                explicit_targets: vec![DeliveryTarget::Webhook { url: url.clone() }],
                store_local_output: false,
            }),
            ..create_request(
                "webhook output",
                ScheduleSpec::Interval {
                    every: "every 5 seconds".into(),
                    times: None,
                },
                continuation(session_id),
            )
        },
        ScheduleCreator::User,
    )
    .await
    .unwrap();
    let run = schedule::trigger_schedule(&state, created.id)
        .await
        .unwrap()
        .run;
    assert_eq!(run.state, ScheduleRunState::Failed);
    assert_eq!(run.output_text.as_deref(), Some("retained output"));
    let message = run.error_message.unwrap();
    assert_eq!(
        message.matches("could not be reached").count(),
        1,
        "{message}"
    );
    assert!(message.contains(&origin), "{message}");
    assert!(!message.contains("schedule-output"), "{message}");
    assert!(!message.contains("private"), "{message}");
    let records = state.storage.list_delivery_records().await.unwrap();
    let delivery = records
        .iter()
        .find(|record| record.run_id == Some(run.id))
        .unwrap();
    assert_eq!(delivery.status, "failed");
    assert_eq!(
        message,
        format!(
            "This run could not send its output: {}. What it was to send is kept, and can be sent \
             again.",
            delivery.error.as_ref().unwrap()
        )
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn trigger_on_unknown_schedule_is_a_request_error() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(&dir.path().join("unknown.db"), MockProvider::new(vec![]));
    let router = build_router(state.clone());

    let (status, _) = request_json(
        &router,
        "POST",
        &format!("/api/schedules/{}/trigger", Uuid::new_v4()),
        None,
    )
    .await;
    assert!(
        status.is_client_error(),
        "unknown schedule is a 4xx, got {status}"
    );
}

// ---------------------------------------------------------------------------
// Atomic overlap guard, concurrent racers (item 3)
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_self_wake_queues_once_without_rearming_the_schedule() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(
        &dir.path().join("self-wake.db"),
        MockProvider::new(vec![text_round("awake after the turn")]),
    );
    let router = build_router(state.clone());
    let session_id = create_conversation(&router).await;
    let active = swage_gateway::automated_turn::create_placeholder_turn(
        &state,
        session_id,
        "gateway",
        "wake me after this",
    )
    .await
    .unwrap();
    // The placeholder stands for a running turn, which holds the session's
    // guard: queued input waits for that turn's end instead of draining.
    state
        .occupy_session(session_id, tokio_util::sync::CancellationToken::new())
        .await;
    let created = schedule::create_schedule(
        &state,
        create_request(
            "resume after the active turn",
            ScheduleSpec::OneShot {
                at: (Utc::now() - Duration::seconds(1)).to_rfc3339(),
                time_zone: None,
            },
            continuation(session_id),
        ),
        ScheduleCreator::Agent {
            agent_id: "gateway".into(),
        },
    )
    .await
    .unwrap();
    assert_eq!(tick_to_completion(&state, Utc::now()).await, 1);
    let runs = state.storage.list_schedule_runs(created.id).await.unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(
        runs[0].state,
        ScheduleRunState::Pending,
        "self-wake waits in the shared queue"
    );
    let stored = state
        .storage
        .get_schedule(created.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.status, ScheduleStatus::Completed);
    assert!(
        stored.next_run_at.is_none(),
        "queuing never re-arms a one-shot"
    );
    state
        .storage
        .update_turn_state(active, TurnState::Completed)
        .await
        .unwrap();
    state.vacate_session(session_id).await;
    swage_gateway::turn_queue::drain_queue(&state, session_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        tick_to_completion(&state, Utc::now() + Duration::seconds(5)).await,
        0
    );
    let runs = state.storage.list_schedule_runs(created.id).await.unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].state, ScheduleRunState::Completed);
    assert_eq!(runs[0].output_text.as_deref(), Some("awake after the turn"));
}

/// A provider whose single stream emits one delta, signals that it has
/// started, then blocks until released — so a run can be pinned in-flight
/// while a racing trigger observes the overlap.
struct StallProvider {
    started: Mutex<Option<oneshot::Sender<()>>>,
    release: Mutex<Option<oneshot::Receiver<()>>>,
    output: String,
}

impl StallProvider {
    fn new(output: &str, started: oneshot::Sender<()>, release: oneshot::Receiver<()>) -> Self {
        Self {
            started: Mutex::new(Some(started)),
            release: Mutex::new(Some(release)),
            output: output.into(),
        }
    }
}

#[async_trait]
impl LlmProvider for StallProvider {
    fn model_id(&self) -> &str {
        "stall-mock"
    }

    async fn complete(
        &self,
        _request: CompletionRequest,
    ) -> Result<CompletionResponse, ProviderError> {
        unreachable!("overlap tests do not gate")
    }

    async fn complete_with_tools(
        &self,
        _request: ToolCompletionRequest,
    ) -> Result<ToolCompletionResponse, ProviderError> {
        unreachable!("overlap tests do not use tool completion")
    }

    fn stream(
        &self,
        _request: CompletionRequest,
    ) -> Pin<Box<dyn futures::Stream<Item = StreamChunk> + Send>> {
        if let Some(started) = self.started.lock().unwrap().take() {
            let _ = started.send(());
        }
        let release = self.release.lock().unwrap().take();
        let output = self.output.clone();
        Box::pin(
            futures::stream::once(async move { StreamChunk::Delta { content: output } }).chain(
                futures::stream::once(async move {
                    if let Some(release) = release {
                        let _ = release.await;
                    }
                    StreamChunk::Done {
                        finish_reason: Some(FinishReason::Stop),
                    }
                }),
            ),
        )
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_manual_triggers_run_one_and_skip_the_overlap_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let (started_tx, started_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    let state = test_state(
        &dir.path().join("race.db"),
        StallProvider::new("held output", started_tx, release_rx),
    );
    let router = build_router(state.clone());
    let session_id = create_conversation(&router).await;
    let created = schedule::create_schedule(
        &state,
        create_request(
            "racing",
            ScheduleSpec::Interval {
                every: "every 5 seconds".into(),
                times: None,
            },
            continuation(session_id),
        ),
        ScheduleCreator::User,
    )
    .await
    .unwrap();

    // The winner claims the in-flight slot and stalls mid-turn.
    let winner_state = state.clone();
    let winner_id = created.id;
    let winner =
        tokio::spawn(async move { schedule::trigger_schedule(&winner_state, winner_id).await });
    started_rx
        .await
        .expect("winner's turn should start before the racer triggers");

    // The racer trips the atomic guard and records a clean overlap skip.
    let loser = schedule::trigger_schedule(&state, created.id)
        .await
        .unwrap()
        .run;
    assert_eq!(loser.state, ScheduleRunState::Skipped);
    assert_eq!(loser.skip_reason, Some(SkipReason::Overlap));
    assert!(loser.turn_id.is_none());
    let message = loser.error_message.as_deref().unwrap_or_default();
    assert!(!message.is_empty(), "overlap skip carries a clean message");
    assert!(
        !message.contains("UNIQUE constraint"),
        "overlap skips must never leak raw constraint text, got: {message}"
    );

    // Release the winner: it completes normally.
    release_tx.send(()).unwrap();
    let winner_run = winner.await.unwrap().unwrap().run;
    assert_eq!(winner_run.state, ScheduleRunState::Completed);
    assert_eq!(winner_run.output_text.as_deref(), Some("held output"));
}

#[tokio::test(flavor = "multi_thread")]
async fn tick_racing_an_in_flight_manual_run_records_a_clean_overlap_skip() {
    // The other live interleaving: the serial tick loop firing a due schedule
    // while a manual trigger already holds it in flight. From the index's
    // side this is the same insert-against-a-non-terminal-row collision as
    // manual-vs-manual — the trigger kind is irrelevant to the guard — so the
    // tick's occurrence records a terminal overlap skip rather than executing
    // a second time.
    let dir = tempfile::tempdir().unwrap();
    let (started_tx, started_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    let state = test_state(
        &dir.path().join("race-tick.db"),
        StallProvider::new("held output", started_tx, release_rx),
    );
    let router = build_router(state.clone());
    let session_id = create_conversation(&router).await;
    let created = schedule::create_schedule(
        &state,
        create_request(
            "racing the tick",
            ScheduleSpec::Interval {
                every: "every 5 seconds".into(),
                times: None,
            },
            continuation(session_id),
        ),
        ScheduleCreator::User,
    )
    .await
    .unwrap();
    let due_at = created
        .next_run_at
        .expect("an interval has a first occurrence");

    // A manual trigger claims the in-flight slot and stalls mid-turn.
    let winner_state = state.clone();
    let winner_id = created.id;
    let winner =
        tokio::spawn(async move { schedule::trigger_schedule(&winner_state, winner_id).await });
    started_rx
        .await
        .expect("the manual turn should start before the tick fires");

    // The tick finds the schedule due, tries to run it, and trips the guard.
    let executed = tick_to_completion(&state, due_at).await;
    assert_eq!(executed, 1);

    let runs = state.storage.list_schedule_runs(created.id).await.unwrap();
    let skip = runs
        .iter()
        .find(|run| run.trigger == ScheduleRunTrigger::Tick)
        .expect("the tick recorded a run");
    assert_eq!(skip.state, ScheduleRunState::Skipped);
    assert_eq!(skip.skip_reason, Some(SkipReason::Overlap));
    assert!(skip.turn_id.is_none());
    let message = skip.error_message.as_deref().unwrap_or_default();
    assert!(
        !message.is_empty() && !message.contains("UNIQUE constraint"),
        "overlap skips must never leak raw constraint text, got: {message}"
    );
    let deliveries = state.storage.list_delivery_records().await.unwrap();
    let no_delivery = deliveries
        .iter()
        .find(|delivery| delivery.run_id == Some(skip.id))
        .expect("an overlap-skipped run records why it made no delivery");
    assert_eq!(no_delivery.status, "not_delivered");
    assert!(no_delivery.error.as_deref().unwrap().contains("in flight"));

    // Release the winning manual run: it completes normally.
    release_tx.send(()).unwrap();
    let winner_run = winner.await.unwrap().unwrap().run;
    assert_eq!(winner_run.state, ScheduleRunState::Completed);
}

// ---------------------------------------------------------------------------
// Gate-update tri-state wire contract (item 6)
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn gate_update_tristate_round_trips_over_the_wire() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state_with_config(
        &dir.path().join("gate-tristate.db"),
        MockProvider::new(vec![]),
        config_with_gate_model(),
    );
    let router = build_router(state.clone());
    let session_id = create_conversation(&router).await;

    let (status, created) = request_json(
        &router,
        "POST",
        "/api/schedules",
        Some(json!({
            "message": "clearable gate",
            "spec": {"kind": "interval", "every": "every 5 seconds"},
            "session": {"policy": "continuation", "session_id": session_id},
            "gate": {"model": GATE_MODEL, "criteria": "only when there is work"},
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(created["gate"]["model"], GATE_MODEL);
    let schedule_id = created["id"].as_str().unwrap().to_string();

    // Absent gate field leaves it untouched.
    let (status, unchanged) = request_json(
        &router,
        "PUT",
        &format!("/api/schedules/{schedule_id}"),
        Some(json!({"message": "renamed"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(unchanged["message"], "renamed");
    assert_eq!(unchanged["gate"]["model"], GATE_MODEL);

    // Clear removes it.
    let (status, cleared) = request_json(
        &router,
        "PUT",
        &format!("/api/schedules/{schedule_id}"),
        Some(json!({"gate": {"action": "clear"}})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(cleared["gate"].is_null());

    // Set installs a fresh gate, criteria and all.
    let (status, set) = request_json(
        &router,
        "PUT",
        &format!("/api/schedules/{schedule_id}"),
        Some(json!({"gate": {"action": "set", "model": GATE_MODEL, "criteria": "revised"}})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(set["gate"]["model"], GATE_MODEL);
    assert_eq!(set["gate"]["criteria"], "revised");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_schedules_script_is_set_kept_and_cleared_over_the_wire() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(
        &dir.path().join("schedule-script.db"),
        MockProvider::new(vec![]),
    );
    let router = build_router(state.clone());
    let session_id = create_conversation(&router).await;

    let (status, created) = request_json(
        &router,
        "POST",
        "/api/schedules",
        Some(json!({
            "message": "watch the inbox",
            "spec": {"kind": "interval", "every": "every 5 minutes"},
            "session": {"policy": "continuation", "session_id": session_id},
            "script": {"command": "./check.sh", "then": "wake_agent"},
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["script"]["command"], "./check.sh");
    assert!(created["last_script_run"].is_null());
    let path = format!("/api/schedules/{}", created["id"].as_str().unwrap());

    let (status, renamed) =
        request_json(&router, "PUT", &path, Some(json!({"message": "renamed"}))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(renamed["script"], created["script"]);

    let (status, set) = request_json(
        &router,
        "PUT",
        &path,
        Some(json!({"script": {
            "action": "set",
            "command": "df -h /",
            "then": "deliver_output",
            "timeout_secs": 20,
        }})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{set}");
    assert_eq!(
        set["script"],
        json!({"command": "df -h /", "then": "deliver_output", "timeout_secs": 20})
    );

    let (status, _) = request_json(
        &router,
        "PUT",
        &path,
        Some(json!({"script": {"action": "set", "command": " ", "then": "wake_agent"}})),
    )
    .await;
    assert!(status.is_client_error(), "{status}");

    let (status, cleared) = request_json(
        &router,
        "PUT",
        &path,
        Some(json!({"script": {"action": "clear"}})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(cleared["script"].is_null());
}

#[tokio::test(flavor = "multi_thread")]
async fn queued_schedule_failures_settle_the_run_and_preserve_completed_output() {
    for delivery_fails in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let rounds = if delivery_fails {
            text_round("retained queued output")
        } else {
            vec![StreamChunk::Error {
                message: "queued provider unavailable".into(),
            }]
        };
        let state = test_state(
            &dir.path().join("queued-failure.db"),
            MockProvider::new(vec![rounds]),
        );
        let router = build_router(state.clone());
        let session_id = create_conversation(&router).await;
        let active = swage_gateway::automated_turn::create_placeholder_turn(
            &state, session_id, "gateway", "busy",
        )
        .await
        .unwrap();
        // Model a live turn's in-memory guard as well as its storage claim,
        // so enqueue leaves draining to the fixture's awaited call.
        state
            .occupy_session(session_id, tokio_util::sync::CancellationToken::new())
            .await;
        let mut request = create_request(
            "queued work",
            ScheduleSpec::Interval {
                every: "every 5 seconds".into(),
                times: None,
            },
            continuation(session_id),
        );
        if delivery_fails {
            request.routing = Some(DeliveryRoutingRequest {
                deliver_to_origin: false,
                home_target: None,
                store_local_output: false,
                explicit_targets: vec![DeliveryTarget::Webhook {
                    url: "not-a-valid-url".into(),
                }],
            });
        }
        let created = schedule::create_schedule(&state, request, ScheduleCreator::User)
            .await
            .unwrap();
        let run = schedule::trigger_schedule(&state, created.id)
            .await
            .unwrap()
            .run;
        assert_eq!(
            run.state,
            ScheduleRunState::Pending,
            "the failure must happen after queueing"
        );
        state
            .storage
            .update_turn_state(active, TurnState::Interrupted)
            .await
            .unwrap();
        state.vacate_session(session_id).await;
        let _ = swage_gateway::turn_queue::drain_queue(&state, session_id).await;
        let settled = state
            .storage
            .get_schedule_run(run.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            settled.state,
            ScheduleRunState::Failed,
            "queued failures must not leave a running run"
        );
        assert!(settled.turn_id.is_some());
        assert!(settled.completed_at.is_some());
        if delivery_fails {
            assert_eq!(
                settled.output_text.as_deref(),
                Some("retained queued output")
            );
            assert!(settled.error_message.unwrap().starts_with(
                "This run could not send its output: The destination is not a web address"
            ));
        } else {
            assert!(
                settled
                    .error_message
                    .unwrap()
                    .contains("queued provider unavailable")
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn agent_change_is_refused_without_mutating_the_schedule_api() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(
        &dir.path().join("agent-change.db"),
        MockProvider::new(vec![]),
    );
    let router = build_router(state.clone());
    let (status, created) = request_json(
        &router,
        "POST",
        "/api/schedules",
        Some(json!({
            "message": "original task", "spec": {"kind": "interval", "every": "every 1 hours"},
            "session": {"policy": "fresh", "agent_id": "gateway"},
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let schedule_id = created["id"].as_str().unwrap();
    let uri = format!("/api/schedules/{schedule_id}");
    let (status, updated) = request_json(
        &router,
        "PUT",
        &uri,
        Some(json!({
            "message": "ordinary edit", "spec": {"kind": "interval", "every": "every 2 hours"},
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(updated["message"], "ordinary edit");
    assert_eq!(updated["spec"]["every"], "every 2 hours");
    let before = state
        .storage
        .get_schedule(schedule_id.parse().unwrap())
        .await
        .unwrap()
        .unwrap();
    let (status, body) = request_json(
        &router,
        "PUT",
        &uri,
        Some(json!({
            "agent_id": "researcher", "message": "must not be applied",
            "spec": {"kind": "interval", "every": "every 3 hours"},
        })),
    )
    .await;
    let wording = "A schedule's agent is fixed when the schedule is created. To change it, create a new schedule with that agent.";
    assert!(
        body["message"]
            .as_str()
            .is_some_and(|message| message.contains(wording)),
        "agent change must return an actionable refusal, got {status}: {body}"
    );
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let after = state
        .storage
        .get_schedule(schedule_id.parse().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after.session_policy, before.session_policy);
    assert_eq!(after.message, before.message);
    assert_eq!(after.expression, before.expression);
    assert_eq!(after.updated_at, before.updated_at);
}

#[tokio::test]
async fn default_schedule_fixture_retains_its_root_through_a_live_request() {
    let directory = crate::support::scratch_tempdir();
    let state = test_state(
        &directory.path().join("schedule.db"),
        MockProvider::new(vec![]),
    );
    let root = state.config_root.clone();
    assert!(root.is_dir());
    assert_ne!(root, swage_config::discovery::effective_root_path());
    let router = swage_gateway::server::build_router(state);
    let (address, server) = crate::support::start_live_server(router).await;
    let response = reqwest::get(format!("http://{address}/api/health"))
        .await
        .unwrap();
    assert!(response.status().is_success());
    assert!(
        root.is_dir(),
        "the listening consumer must retain the fixture root"
    );
    server.abort();
    let _ = server.await;
    assert!(!root.exists(), "stopping the consumer releases the root");
}

#[tokio::test(flavor = "multi_thread")]
async fn default_scheduled_session_discovers_topic_workflows() {
    let dir = crate::support::scratch_tempdir();
    let provider = MockProvider::new(crate::support::workflow_discovery_rounds());
    let storage = Arc::new(SqliteStorage::in_memory().unwrap());
    let state = AppState::new_with_config_root(
        storage.clone(),
        storage.clone(),
        Arc::new(provider),
        swage_config::ResolvedConfig::default(),
        swage_gateway::tool::ToolDispatcher::allow_all(vec![
            Arc::new(swage_gateway::tool::workflows::SCRIPTS) as Arc<dyn swage_gateway::tool::Tool>,
            Arc::new(swage_gateway::tool::workflow_run::WorkflowRunTool),
        ]),
        None,
        dir.path().to_path_buf(),
    );
    let router = build_router(state.clone());
    let (status, topic) = request_json(
        &router,
        "POST",
        "/api/topics",
        Some(json!({"name": "Workflow discovery", "slug": "workflow-discovery"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{topic}");
    let topic_id = topic["id"].as_str().unwrap();
    let (status, saved) = request_json(
        &router,
        "POST",
        &format!("/api/topics/{topic_id}/workflow-scripts"),
        Some(json!({
            "name": "fleet-hold",
            "description": "Saved workflow",
            "source": "return { done: true };",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    let due_at = Utc::now() + Duration::seconds(1);
    let created = schedule::create_schedule(
        &state,
        create_request(
            "Check workflows",
            ScheduleSpec::OneShot {
                at: due_at.to_rfc3339(),
                time_zone: None,
            },
            SessionPolicy::Fresh {
                topic_id: Some(topic_id.parse().unwrap()),
                agent_id: "gateway".into(),
            },
        ),
        ScheduleCreator::User,
    )
    .await
    .unwrap();
    assert_eq!(tick_to_completion(&state, due_at).await, 1);
    let runs = state.storage.list_schedule_runs(created.id).await.unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].trigger, ScheduleRunTrigger::Tick);
    assert_eq!(runs[0].state, ScheduleRunState::Completed);
    let session = state
        .storage
        .get_session(runs[0].session_id.unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(session.agent_id, "gateway");
    assert_eq!(session.topic_id.to_string(), topic_id);
    crate::support::assert_workflow_discovery(state.storage.as_ref(), runs[0].turn_id.unwrap())
        .await;
}
