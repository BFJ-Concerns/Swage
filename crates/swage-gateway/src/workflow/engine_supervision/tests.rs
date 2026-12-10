use std::sync::Arc;
use std::sync::atomic::AtomicUsize;

use axum::extract::State;
use serde_json::Value;
use swage_protocol::client::workflow::{
    PostWorkflowRunEventRequest, StartInlineWorkflowRunRequest, WorkflowRunState,
};
use swage_storage::{AuditStore, SqliteStorage, Storage, TopicStore, WorkflowStore};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{launch_existing_run, remove_active_workflow_generation};

use crate::error::{Json, Path};
use crate::state::AppState;
use crate::websocket::ServerEvent;
use crate::workflow::resumption::resume_owed_workflow_runs;
use crate::workflow::run_event::post_operator_run_event;
use crate::workflow::staged_pauses::workflow_cleanup_test_hook;
use crate::workflow::start::start_inline_run;
use crate::workflow::test_support::{
    GatedRoundProvider, ScriptedGateProvider, event_gate_fixture, scripted_state,
    scripted_text_output, wait_for_active_workflow_run_release, wait_for_run_state,
    wait_for_run_state_in, wait_for_terminal, wait_for_workflow_thread_exit, workflow_test_state,
};

#[tokio::test(flavor = "multi_thread")]
async fn a_run_terminated_at_the_isolate_heap_limit_fails_with_the_reason_recorded() {
    assert_workflow_limit_is_recorded(
        "const held = []; for (;;) { held.push(new Array(100000).fill('x')); }".into(),
        swage_workflow::Termination::HeapLimit,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_run_terminated_at_the_buffer_limit_fails_with_the_reason_recorded() {
    let bytes = swage_workflow::EngineLimits::default().memory_bytes + 1;
    assert_workflow_limit_is_recorded(
        format!("return new Uint8Array({bytes}).length;"),
        swage_workflow::Termination::BufferLimit,
    )
    .await;
}

async fn assert_workflow_limit_is_recorded(source: String, reason: swage_workflow::Termination) {
    let (state, storage) = workflow_test_state();
    let topic = storage.general_scope().await.expect("topic");
    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source,
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start");
    wait_for_terminal(&state, started.id).await;
    let run = storage
        .get_workflow_run(started.id)
        .await
        .expect("run query")
        .expect("run");
    assert_eq!(run.state, "failed");
    assert_eq!(
        run.error_message,
        Some(swage_workflow::WorkflowEngineError::Terminated(reason).to_string())
    );
    let audit = storage.list_audit_events().await.expect("audit");
    assert!(
        audit.iter().any(|event| {
            event.entity_kind == "workflow_run"
                && event.entity_id == started.id.to_string()
                && event.event_kind == "engine_terminated"
                && event.metadata["reason"] == reason.reason()
        }),
        "no termination record: {audit:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_parked_run_releases_its_workflow_thread() {
    let provider = Arc::new(ScriptedGateProvider {
        replies: std::sync::Mutex::new(std::collections::VecDeque::new()),
        calls: AtomicUsize::new(0),
    });
    let (storage, state, run) = event_gate_fixture(provider).await;

    launch_existing_run(
        state,
        run.clone(),
        "return await wait({ timerMs: 120_000 });".into(),
        None,
    )
    .await
    .expect("launch parked run");

    let parked = wait_for_run_state(&storage, run.id, "parked").await;
    assert!(parked.wake_at.is_some(), "parked run records its wake time");
    wait_for_workflow_thread_exit(run.id).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_parked_run_survives_its_terminal_completion_task() {
    let provider = Arc::new(ScriptedGateProvider {
        replies: std::sync::Mutex::new(std::collections::VecDeque::new()),
        calls: AtomicUsize::new(0),
    });
    let (storage, state, run) = event_gate_fixture(provider).await;

    launch_existing_run(
        state.clone(),
        run.clone(),
        "return await wait({ timerMs: 120_000 });".into(),
        None,
    )
    .await
    .expect("launch parked run");

    let parked = wait_for_run_state(&storage, run.id, "parked").await;
    let wake_at = parked.wake_at.expect("parked run records its wake time");
    wait_for_workflow_thread_exit(run.id).await;
    wait_for_active_workflow_run_release(&state, run.id).await;

    let after_terminal_task = storage
        .get_workflow_run(run.id)
        .await
        .expect("get parked run after terminal task")
        .expect("parked run after terminal task");
    assert_eq!(after_terminal_task.state, "parked");
    assert_eq!(after_terminal_task.wake_at, Some(wake_at));
}

#[tokio::test]
async fn completed_generation_does_not_remove_its_replacement_token() {
    let run_id = Uuid::new_v4();
    let completed = CancellationToken::new();
    let replacement = CancellationToken::new();
    let active = Mutex::new(std::collections::HashMap::from([(
        run_id,
        replacement.clone(),
    )]));

    remove_active_workflow_generation(&active, run_id, &completed).await;

    assert_eq!(active.lock().await.get(&run_id), Some(&replacement));
}

#[tokio::test(flavor = "multi_thread")]
async fn external_post_relaunch_keeps_the_replacement_cancellation_token() {
    let provider = Arc::new(ScriptedGateProvider {
        replies: std::sync::Mutex::new(std::collections::VecDeque::new()),
        calls: AtomicUsize::new(0),
    });
    let (storage, state, run) = event_gate_fixture(provider).await;
    let source = r#"
        const answer = awaitEvent({ kinds: ["operator.decision"] });
        const resolved = await answer;
        await wait({ timerMs: 5_000 });
        return resolved.payload;
    "#;
    let cleanup_pause = workflow_cleanup_test_hook::install(run.id);
    launch_existing_run(state.clone(), run.clone(), source.into(), None)
        .await
        .expect("start awaiting run");
    cleanup_pause
        .entered
        .acquire()
        .await
        .expect("workflow cleanup test hook remains open")
        .forget();
    let original = state
        .active_workflow_runs
        .lock()
        .await
        .get(&run.id)
        .cloned()
        .expect("the original generation remains installed while cleanup is paused");

    let Json(posted) = Box::pin(post_operator_run_event(
        State(state.clone()),
        Path(run.id),
        Json(PostWorkflowRunEventRequest {
            kind: "operator.decision".into(),
            payload: serde_json::json!({"verdict": "accept"}),
        }),
    ))
    .await
    .expect("post event and relaunch while the parked generation still owns its token");
    assert!(posted.wake_provisioned);

    let replacement = state
        .active_workflow_runs
        .lock()
        .await
        .get(&run.id)
        .cloned()
        .expect("the external post installs a replacement generation");
    assert_ne!(replacement, original);

    cleanup_pause.release.add_permits(1);
    cleanup_pause
        .finished
        .acquire()
        .await
        .expect("workflow cleanup test hook remains open")
        .forget();
    assert!(
        !cleanup_pause.removed_generation(),
        "the original generation must not remove the relaunched run's token"
    );

    replacement.cancel();
    wait_for_run_state_in(&storage, run.id, &["cancelled", "completed"]).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_completed_run_releases_its_workflow_thread() {
    let provider = Arc::new(ScriptedGateProvider {
        replies: std::sync::Mutex::new(std::collections::VecDeque::new()),
        calls: AtomicUsize::new(0),
    });
    let (storage, state, run) = event_gate_fixture(provider).await;

    launch_existing_run(
        state.clone(),
        run.clone(),
        "return { done: true };".into(),
        None,
    )
    .await
    .expect("launch completed run");

    wait_for_run_state(&storage, run.id, "completed").await;
    wait_for_workflow_thread_exit(run.id).await;
    wait_for_active_workflow_run_release(&state, run.id).await;
    assert!(
        !state
            .active_workflow_runs
            .lock()
            .await
            .contains_key(&run.id),
        "completed run must release its active-run registration"
    );
}

/// A run starting and reaching its terminal state reaches the signal channel
/// that views of running work listen on, so a list of live runs refetches as
/// the run changes rather than waiting for the person to refresh it.
#[tokio::test(flavor = "multi_thread")]
async fn run_start_and_completion_reach_the_signal_channel() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(crate::test_support::MockProvider::new(vec![])),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let mut events = state.broadcast.subscribe();
    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source: "return null".into(),
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start");
    let mut signalled_start = false;
    let completed = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let event = events.recv().await.expect("broadcast open");
            let Some(signal) = crate::websocket::work_surface::work_surface_signal(&event) else {
                continue;
            };
            if matches!(event, ServerEvent::WorkflowRunStarted { .. } | ServerEvent::WorkflowRunCompleted { .. }) {
                // The signal socket carries the run's id, never the run.
                assert!(
                    matches!(signal, ServerEvent::WorkflowRunUpdated { run_id } if run_id == started.id),
                    "a run's start and end reach the signal socket as its id alone: {signal:?}"
                );
            }
            match event {
                ServerEvent::WorkflowRunStarted { event } if event.run.id == started.id => {
                    signalled_start = true;
                }
                ServerEvent::WorkflowRunCompleted { event } if event.run.id == started.id => {
                    break event.run;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("the run's completion is signalled");
    assert!(signalled_start, "the run's start is signalled");
    assert_ne!(completed.state, WorkflowRunState::Running);
}

/// A gateway stopped gracefully while a worker is mid-call leaves the run as
/// a hard stop would: still `running`, the call's entry `started`, and the
/// next start resumes it from the journal and finishes it.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_the_gateway_stops_under_resumes_at_the_next_start() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let round_opened = Arc::new(tokio::sync::Notify::new());
    let stopping = AppState::for_test(
        storage.clone(),
        storage.clone(),
        Arc::new(GatedRoundProvider {
            round_opened: round_opened.clone(),
            release: Arc::new(tokio::sync::Notify::new()),
        }),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let Json(started) = start_inline_run(
        State(stopping.clone()),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source: "const answer = await agent('work'); return { answer };".into(),
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("launch");
    round_opened.notified().await;

    crate::shutdown::shutdown_active_turns(&stopping).await;
    wait_for_active_workflow_run_release(&stopping, started.id).await;

    let run = storage
        .get_workflow_run(started.id)
        .await
        .expect("read run")
        .expect("run");
    assert_eq!(run.state, "running", "{:?}", run.error_message);
    let journal = storage
        .list_workflow_journal(started.id)
        .await
        .expect("journal");
    let call = journal
        .iter()
        .find(|entry| entry.kind == "agent_call")
        .expect("the worker's call is journalled");
    assert_eq!(call.status, "started", "{:?}", call.error_message);

    // The next start: the run reads interrupted, and the wake pass resumes it.
    storage
        .record_gateway_interruption(chrono::Utc::now())
        .await
        .expect("mark the run interrupted");
    let (restarted, _) = scripted_state(&storage, vec![scripted_text_output("finished")]);
    assert_eq!(resume_owed_workflow_runs(&restarted).await, 1);
    let run = wait_for_run_state(&storage, started.id, "completed").await;
    assert!(
        run.final_output
            .as_ref()
            .is_some_and(|output| output.to_string().contains("finished")),
        "{:?}",
        run.final_output
    );
}

/// A script that had already failed when the gateway began stopping keeps
/// its failure: only an engine the stop halted is left to resume.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_that_failed_before_the_gateway_stopped_keeps_its_failure() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let round_opened = Arc::new(tokio::sync::Notify::new());
    let stopping = AppState::for_test(
        storage.clone(),
        storage.clone(),
        Arc::new(GatedRoundProvider {
            round_opened: round_opened.clone(),
            release: Arc::new(tokio::sync::Notify::new()),
        }),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let Json(started) = start_inline_run(
        State(stopping.clone()),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source: "await Promise.all([agent('work'), Promise.reject(new Error('deliberate workflow failure'))]);".into(),
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("launch");
    round_opened.notified().await;
    // The script has thrown; its worker's call is still outstanding.
    wait_for_workflow_thread_exit(started.id).await;

    crate::shutdown::shutdown_active_turns(&stopping).await;
    let run = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        wait_for_run_state_in(&storage, started.id, &["failed"]),
    )
    .await
    .expect("the run settles with its own failure, not left to resume");
    assert!(
        run.error_message
            .as_deref()
            .is_some_and(|error| error.contains("deliberate workflow failure")),
        "{:?}",
        run.error_message
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_can_cancel_an_announced_run_before_its_engine_starts() {
    use crate::workflow::cancellation::cancel_run;
    use crate::workflow::staged_pauses::{
        PAUSE_AFTER_START_ANNOUNCEMENT, workflow_pause_test_hook,
    };

    let provider = Arc::new(ScriptedGateProvider {
        replies: std::sync::Mutex::new(std::collections::VecDeque::new()),
        calls: AtomicUsize::new(0),
    });
    let (storage, state, run) = event_gate_fixture(provider).await;
    let pause = workflow_pause_test_hook::install(PAUSE_AFTER_START_ANNOUNCEMENT, run.id);
    let launch = tokio::spawn(launch_existing_run(
        state.clone(),
        run.clone(),
        "log('should not run'); return true;".into(),
        None,
    ));
    tokio::time::timeout(std::time::Duration::from_secs(10), pause.entered.acquire())
        .await
        .expect("run announced")
        .unwrap()
        .forget();
    let stop = cancel_run(State(state.clone()), Path(run.id)).await;
    pause.release.add_permits(1);
    launch.await.unwrap().expect("launch");
    stop.expect("announced run accepts Stop");
    let cancelled = wait_for_run_state(&storage, run.id, "cancelled").await;
    assert_eq!(cancelled.final_output, None);
    assert!(
        !storage
            .list_workflow_journal(run.id)
            .await
            .unwrap()
            .iter()
            .any(|entry| entry.kind == "log")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_during_host_drain_does_not_replace_the_returned_output() {
    use crate::workflow::cancellation::cancel_run;
    use crate::workflow::staged_pauses::{PAUSE_BEFORE_HOST_DRAIN, workflow_pause_test_hook};

    let provider = Arc::new(ScriptedGateProvider {
        replies: std::sync::Mutex::new(std::collections::VecDeque::new()),
        calls: AtomicUsize::new(0),
    });
    let (storage, state, run) = event_gate_fixture(provider).await;
    let pause = workflow_pause_test_hook::install(PAUSE_BEFORE_HOST_DRAIN, run.id);
    launch_existing_run(
        state.clone(),
        run.clone(),
        "log('drain me'); return 'settled';".into(),
        None,
    )
    .await
    .expect("launch");
    tokio::time::timeout(std::time::Duration::from_secs(10), pause.entered.acquire())
        .await
        .expect("engine returned")
        .unwrap()
        .forget();
    let stop = cancel_run(State(state.clone()), Path(run.id)).await;
    pause.release.add_permits(1);
    let ended = wait_for_run_state(&storage, run.id, "completed").await;
    assert_eq!(ended.final_output, Some(serde_json::json!("settled")));
    assert_eq!(
        stop.expect_err("the engine has already returned").code(),
        swage_protocol::client::error::ErrorCode::Conflict
    );
    let journal = storage.list_workflow_journal(run.id).await.unwrap();
    assert!(
        journal
            .iter()
            .any(|entry| entry.kind == "log" && entry.status == "completed")
    );
}
