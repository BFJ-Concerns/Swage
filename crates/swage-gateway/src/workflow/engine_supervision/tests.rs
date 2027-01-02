use std::sync::Arc;
use std::sync::atomic::AtomicUsize;

use super::ActiveWorkflowRun;
use axum::extract::State;
use serde_json::Value;
use swage_protocol::client::workflow::{
    PostWorkflowRunEventRequest, StartInlineWorkflowRunRequest, WorkflowRunState,
};
use swage_storage::{AuditStore, SqliteStorage, Storage, TopicStore, WorkflowStore};
use tokio::sync::Mutex;
use uuid::Uuid;

use super::{launch_existing_run, remove_active_workflow_generation};

use crate::error::{Json, Path};
use crate::state::AppState;
use crate::websocket::ServerEvent;
use crate::workflow::resumption::resume_owed_workflow_runs;
use crate::workflow::run_event::post_run_event;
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
    let completed = ActiveWorkflowRun::new_for_test();
    let replacement = ActiveWorkflowRun::new_for_test();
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

    let Json(posted) = Box::pin(post_run_event(
        State(state.clone()),
        crate::config_change::RouteCaller::default(),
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

    replacement.request_stop(
        swage_protocol::client::workflow::WorkflowRunCancellation {
            source: "API request".into(),
            session_id: None,
            actor: None,
            requested_at: chrono::Utc::now(),
        },
        false,
    );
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
    use crate::workflow::staged_pauses::{PAUSE_AFTER_ENGINE_RESULT, workflow_pause_test_hook};

    // Hold the failure until the worker is in flight. Otherwise the
    // supervisor can stop the call before it reaches the provider.
    let source = "await Promise.all([agent('work'), Promise.reject(new Error('deliberate workflow failure'))]);";
    let started = inline_run(&storage, topic.id, source).await;
    let pause = workflow_pause_test_hook::install(PAUSE_AFTER_ENGINE_RESULT, started.id);
    launch_existing_run(stopping.clone(), started.clone(), source.into(), None)
        .await
        .expect("launch");
    tokio::time::timeout(crate::test_support::HANG_BOUND, async {
        round_opened.notified().await;
        pause.entered.acquire().await.unwrap().forget();
    })
    .await
    .expect("the engine failed beside an open provider round");

    crate::shutdown::shutdown_active_turns(&stopping).await;
    pause.release.add_permits(1);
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
    let stop = cancel_run(
        State(state.clone()),
        crate::config_change::RouteCaller::default(),
        Path(run.id),
    )
    .await;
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
async fn stop_during_host_drain_is_accepted_and_keeps_the_returned_output() {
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
    // The run still has work draining, so the Stop is accepted: it halts
    // that work, and the ending stays the one the engine returned.
    let stop = cancel_run(
        State(state.clone()),
        crate::config_change::RouteCaller::default(),
        Path(run.id),
    )
    .await;
    pause.release.add_permits(1);
    let ended = wait_for_run_state(&storage, run.id, "completed").await;
    assert_eq!(ended.final_output, Some(serde_json::json!("settled")));
    stop.expect("a Stop is accepted while the run's work drains");
    let journal = storage.list_workflow_journal(run.id).await.unwrap();
    assert!(
        journal
            .iter()
            .any(|entry| entry.kind == "log" && entry.status == "completed")
    );
}

async fn audit_event_kinds(storage: &SqliteStorage, run_id: Uuid) -> Vec<String> {
    storage
        .list_audit_events_filtered(swage_storage::AuditEventFilter {
            entity_kind: Some("workflow_run".into()),
            entity_id: Some(run_id.to_string()),
            limit: 100,
            ..Default::default()
        })
        .await
        .expect("audit events")
        .into_iter()
        .map(|event| event.event_kind)
        .collect()
}

async fn stop(
    state: &AppState,
    run_id: Uuid,
) -> Result<swage_protocol::client::workflow::WorkflowRun, crate::error::ApiError> {
    crate::workflow::cancellation::cancel_run(
        State(state.clone()),
        crate::config_change::RouteCaller::default(),
        Path(run_id),
    )
    .await
    .map(|Json(run)| run)
}

async fn assert_never_went_on(storage: &SqliteStorage, run_id: Uuid) {
    let journal = storage.list_workflow_journal(run_id).await.unwrap();
    assert!(
        !journal
            .iter()
            .any(|entry| entry.kind == "log" && entry.request.to_string().contains("went on")),
        "the stopped run's script went on"
    );
}

/// A Stop that arrives as the run parks ends it: the run neither stays parked
/// with no ending nor wakes later, even where its wake falls due before the
/// Stop has been acted on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stop_accepted_while_the_run_parks_ends_it() {
    use crate::workflow::staged_pauses::{PAUSE_BEFORE_HOLD_PARK, workflow_pause_test_hook};

    let (state, storage) = workflow_test_state();
    let topic = storage.general_scope().await.expect("topic");
    let source = "const decision = await hold({ content: 'Ship?', verdicts: ['ship', 'hold'] }); \
                  log('went on'); return decision;";
    let run = inline_run(&storage, topic.id, source).await;
    let parking = workflow_pause_test_hook::install(PAUSE_BEFORE_HOLD_PARK, run.id);
    launch_existing_run(state.clone(), run.clone(), source.into(), None)
        .await
        .expect("launch");
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        parking.entered.acquire(),
    )
    .await
    .expect("the run is about to park")
    .unwrap()
    .forget();
    // Holding the active runs keeps the Stop, which reads the run as running,
    // from being accepted until the run has parked and its wake is due.
    let active = state.active_workflow_runs.lock().await;
    let stopping = tokio::spawn({
        let state = state.clone();
        async move { stop(&state, run.id).await }
    });
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    parking.release.add_permits(1);
    wait_for_run_state(&storage, run.id, "parked").await;
    storage
        .with_conn(|connection| {
            connection.execute_batch(
                "UPDATE workflow_runs SET wake_at='2020-01-01T00:00:00+00:00' WHERE state='parked'",
            )
        })
        .await
        .expect("the wake falls due");
    let waking = tokio::spawn({
        let state = state.clone();
        async move { resume_owed_workflow_runs(&state).await }
    });
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    drop(active);

    stopping
        .await
        .expect("the Stop")
        .expect("a Stop is accepted while the run parks");
    waking.await.expect("the wake pass");
    let cancelled = wait_for_run_state(&storage, run.id, "cancelled").await;
    assert_eq!(cancelled.wake_at, None, "a cancelled run never wakes");
    let account: swage_protocol::client::workflow::WorkflowRunTerminalAccount =
        serde_json::from_value(cancelled.terminal_account.expect("terminal account"))
            .expect("account");
    assert_eq!(
        account.cancellation.map(|cancellation| cancellation.source),
        Some("API request".into())
    );
    assert!(
        audit_event_kinds(&storage, run.id)
            .await
            .contains(&"cancelled".to_string())
    );
    wait_for_active_workflow_run_release(&state, run.id).await;
    assert_eq!(resume_owed_workflow_runs(&state).await, 0);
    assert_never_went_on(&storage, run.id).await;
}

/// A Stop accepted while a run is still being launched ends it: its script
/// never runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_while_a_run_is_being_launched_keeps_its_script_from_running() {
    use crate::workflow::staged_pauses::{
        PAUSE_BEFORE_LAUNCH_JOURNAL_READ, workflow_pause_test_hook,
    };

    for taken_up_again in [false, true] {
        let (state, storage) = workflow_test_state();
        let topic = storage.general_scope().await.expect("topic");
        let source = "log('went on'); return 'went on';";
        let run = inline_run(&storage, topic.id, source).await;
        let pause = workflow_pause_test_hook::install(PAUSE_BEFORE_LAUNCH_JOURNAL_READ, run.id);
        let launching = if taken_up_again {
            storage
                .update_workflow_run_state(run.id, "interrupted", None, None, None)
                .await
                .unwrap();
            let state = state.clone();
            tokio::spawn(async move {
                resume_owed_workflow_runs(&state).await;
            })
        } else {
            let state = state.clone();
            let run = run.clone();
            tokio::spawn(async move {
                launch_existing_run(state, run, source.into(), None)
                    .await
                    .expect("launch");
            })
        };
        tokio::time::timeout(std::time::Duration::from_secs(10), pause.entered.acquire())
            .await
            .expect("the launch reached the journal read")
            .unwrap()
            .forget();

        let accepted = stop(&state, run.id).await;
        pause.release.add_permits(1);
        launching.await.expect("the launch");
        accepted.expect("a Stop is accepted while the run is being launched");
        wait_for_run_state(&storage, run.id, "cancelled").await;
        assert_never_went_on(&storage, run.id).await;
    }
}

/// A Stop accepted after the gateway began stopping, while the run it halted
/// still winds down, ends the run: the next start does not take it up again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_accepted_while_the_gateway_stops_holds_at_the_next_start() {
    use crate::workflow::staged_pauses::{PAUSE_BEFORE_HOST_DRAIN, workflow_pause_test_hook};

    let (state, storage) = workflow_test_state();
    let topic = storage.general_scope().await.expect("topic");
    let source = "log('ran'); await wait({ timerMs: 30_000 }); return 'done';";
    let run = inline_run(&storage, topic.id, source).await;
    let pause = workflow_pause_test_hook::install(PAUSE_BEFORE_HOST_DRAIN, run.id);
    launch_existing_run(state.clone(), run.clone(), source.into(), None)
        .await
        .expect("launch");
    wait_for_journal_kind(&storage, run.id, "log").await;
    state.workflow_shutdown.cancel();
    tokio::time::timeout(std::time::Duration::from_secs(10), pause.entered.acquire())
        .await
        .expect("the engine halted")
        .unwrap()
        .forget();
    stop(&state, run.id).await.expect("Stop is accepted");
    pause.release.add_permits(1);
    wait_for_active_workflow_run_release(&state, run.id).await;

    storage
        .record_gateway_interruption(chrono::Utc::now())
        .await
        .expect("the next start");
    let (restarted, _) = scripted_state(&storage, vec![]);
    assert_eq!(resume_owed_workflow_runs(&restarted).await, 0);
    let ended = storage.get_workflow_run(run.id).await.unwrap().unwrap();
    assert_eq!(ended.state, "cancelled");
}

/// A Stop whose own record could not be written, accepted while a returned
/// run's work drains, is recorded with the ending the script came to.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_that_could_not_be_recorded_is_recorded_with_the_scripts_own_ending() {
    use crate::workflow::staged_pauses::{PAUSE_BEFORE_HOST_DRAIN, workflow_pause_test_hook};

    let (state, storage) = workflow_test_state();
    let topic = storage.general_scope().await.expect("topic");
    let source = "return 'settled';";
    let run = inline_run(&storage, topic.id, source).await;
    let pause = workflow_pause_test_hook::install(PAUSE_BEFORE_HOST_DRAIN, run.id);
    launch_existing_run(state.clone(), run.clone(), source.into(), None)
        .await
        .expect("launch");
    tokio::time::timeout(std::time::Duration::from_secs(10), pause.entered.acquire())
        .await
        .expect("the script returned")
        .unwrap()
        .forget();
    let generation = state
        .active_workflow_runs
        .lock()
        .await
        .get(&run.id)
        .cloned()
        .expect("the run is still ending");
    generation.request_stop(
        swage_protocol::client::workflow::WorkflowRunCancellation {
            source: "parent run cancelled".into(),
            session_id: None,
            actor: None,
            requested_at: chrono::Utc::now(),
        },
        false,
    );
    pause.release.add_permits(1);

    let ended = wait_for_run_state(&storage, run.id, "completed").await;
    assert_eq!(ended.final_output, Some(serde_json::json!("settled")));
    assert!(
        audit_event_kinds(&storage, run.id)
            .await
            .contains(&"drain_stop_requested".to_string())
    );
}

/// A run whose start returned an error never runs, even where the failure
/// could not be written at first: it ends as failed, and a later start of the
/// gateway leaves it so.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_whose_start_returned_an_error_never_runs() {
    for restarts in [false, true] {
        let (state, storage) = workflow_test_state();
        let topic = storage.general_scope().await.expect("topic");
        let source = "log('went on'); return 'went on';";
        let run = inline_run(&storage, topic.id, source).await;
        let run_id = run.id.to_string();
        storage
            .with_conn(move |connection| {
                connection.execute_batch(&format!(
                    "CREATE TEMP TRIGGER reject_started
                     BEFORE INSERT ON audit_events
                     WHEN NEW.event_kind = 'started' AND NEW.entity_id = '{run_id}'
                     BEGIN SELECT RAISE(FAIL, 'injected start failure'); END;"
                ))
            })
            .await
            .expect("make the launch fail");
        reject_terminal_budget_completion(&storage, "reject_ending", run.id).await;
        launch_existing_run(state.clone(), run.clone(), source.into(), None)
            .await
            .expect_err("the run did not start");
        drop_trigger(&storage, "reject_started").await;

        if restarts {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            state.workflow_shutdown.cancel();
            wait_for_active_workflow_run_release(&state, run.id).await;
            drop_trigger(&storage, "reject_ending").await;
            storage
                .record_gateway_interruption(chrono::Utc::now())
                .await
                .expect("the next start");
            let (restarted, _) = scripted_state(&storage, vec![]);
            resume_owed_workflow_runs(&restarted).await;
        } else {
            resume_owed_workflow_runs(&state).await;
            drop_trigger(&storage, "reject_ending").await;
        }
        let ended =
            wait_for_run_state_in(&storage, run.id, &["completed", "cancelled", "failed"]).await;
        assert_eq!(ended.state, "failed", "restarts: {restarts}");
        assert_never_went_on(&storage, run.id).await;
    }
}

/// A script that failed on its own keeps its failure even where the gateway
/// begins stopping between the engine's result and its settlement: only an
/// engine the stop halted is left to resume.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failure_the_engine_returned_before_shutdown_is_settled() {
    use crate::workflow::staged_pauses::{PAUSE_AFTER_ENGINE_RESULT, workflow_pause_test_hook};

    let provider = Arc::new(ScriptedGateProvider {
        replies: std::sync::Mutex::new(std::collections::VecDeque::new()),
        calls: AtomicUsize::new(0),
    });
    let (storage, state, run) = event_gate_fixture(provider).await;
    let pause = workflow_pause_test_hook::install(PAUSE_AFTER_ENGINE_RESULT, run.id);
    launch_existing_run(
        state.clone(),
        run.clone(),
        "throw new Error('deliberate workflow failure');".into(),
        None,
    )
    .await
    .expect("launch");
    tokio::time::timeout(std::time::Duration::from_secs(10), pause.entered.acquire())
        .await
        .expect("the engine returned")
        .unwrap()
        .forget();
    state.workflow_shutdown.cancel();
    pause.release.add_permits(1);

    let failed = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        wait_for_run_state_in(&storage, run.id, &["failed"]),
    )
    .await
    .expect("the failure is settled, not left to be replayed");
    assert!(
        failed
            .error_message
            .as_deref()
            .is_some_and(|error| error.contains("deliberate workflow failure"))
    );
}

/// A launch whose caller goes away while the journal is read still runs the
/// run to its end.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_launch_whose_caller_goes_away_still_runs_the_run() {
    use crate::workflow::staged_pauses::{
        PAUSE_BEFORE_LAUNCH_JOURNAL_READ, workflow_pause_test_hook,
    };

    let provider = Arc::new(ScriptedGateProvider {
        replies: std::sync::Mutex::new(std::collections::VecDeque::new()),
        calls: AtomicUsize::new(0),
    });
    let (storage, state, run) = event_gate_fixture(provider).await;
    let pause = workflow_pause_test_hook::install(PAUSE_BEFORE_LAUNCH_JOURNAL_READ, run.id);
    let launch = tokio::spawn(launch_existing_run(
        state.clone(),
        run.clone(),
        "return 'ran';".into(),
        None,
    ));
    tokio::time::timeout(std::time::Duration::from_secs(10), pause.entered.acquire())
        .await
        .expect("the launch reached the journal read")
        .unwrap()
        .forget();
    launch.abort();
    assert!(launch.await.unwrap_err().is_cancelled());
    pause.release.add_permits(1);

    let completed = wait_for_run_state(&storage, run.id, "completed").await;
    assert_eq!(completed.final_output, Some(serde_json::json!("ran")));
    assert!(
        audit_event_kinds(&storage, run.id)
            .await
            .contains(&"completed".to_string())
    );
}

async fn reject_terminal_budget_completion(storage: &SqliteStorage, name: &str, run_id: Uuid) {
    let sql = format!(
        "CREATE TEMP TRIGGER {name}
         BEFORE UPDATE OF status ON workflow_journal
         WHEN OLD.kind = 'terminal_budget' AND NEW.status = 'completed'
             AND OLD.run_id = '{run_id}'
         BEGIN SELECT RAISE(FAIL, 'injected ending write failure'); END;"
    );
    storage
        .with_conn(move |connection| connection.execute_batch(&sql))
        .await
        .expect("make the ending's write fail");
}

async fn drop_trigger(storage: &SqliteStorage, name: &str) {
    let sql = format!("DROP TRIGGER {name}");
    storage
        .with_conn(move |connection| connection.execute_batch(&sql))
        .await
        .expect("restore durable writes");
}

async fn wait_for_journal_kind(storage: &SqliteStorage, run_id: Uuid, kind: &str) {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while !storage
            .list_workflow_journal(run_id)
            .await
            .unwrap()
            .iter()
            .any(|entry| entry.kind == kind && entry.status == "completed")
        {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the journal records the entry");
}

async fn wait_for_update_notice(
    events: &mut tokio::sync::broadcast::Receiver<ServerEvent>,
    run_id: Uuid,
) {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            match events.recv().await {
                Ok(ServerEvent::WorkflowRunUpdated { run_id: updated }) if updated == run_id => {
                    return;
                }
                Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(error) => panic!("broadcast closed: {error}"),
            }
        }
    })
    .await
    .expect("open views are told the run is still settling");
}

async fn inline_run(
    storage: &SqliteStorage,
    topic_id: Uuid,
    source: &str,
) -> swage_storage::WorkflowRunRecord {
    storage
        .create_workflow_run(swage_storage::NewWorkflowRun {
            source: Some(source.into()),
            source_hash: crate::workflow::start::source_hash(source),
            ..swage_storage::fixtures::new_workflow_run(topic_id)
        })
        .await
        .expect("run")
}

fn assert_no_ending_written(
    run: &swage_storage::WorkflowRunRecord,
    journal: &[swage_storage::WorkflowJournalRecord],
) {
    assert!(
        run.terminal_account.is_none(),
        "no account without its ending"
    );
    assert!(
        !journal
            .iter()
            .any(|entry| entry.kind == "terminal_budget" && entry.status == "completed"),
        "no terminal reading without its ending"
    );
}

/// A Stop whose ending cannot be written is written once writes recover,
/// with the Stop's record, and the run's script never runs again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stopped_run_whose_ending_fails_to_write_is_ended_and_not_replayed() {
    let (state, storage) = workflow_test_state();
    let topic = storage.general_scope().await.expect("topic");
    let source = "log('ran'); return await wait({ timerMs: 30_000 });";
    let run = inline_run(&storage, topic.id, source).await;
    let mut events = state.broadcast.subscribe();
    launch_existing_run(state.clone(), run.clone(), source.into(), None)
        .await
        .expect("launch");
    wait_for_journal_kind(&storage, run.id, "log").await;
    reject_terminal_budget_completion(&storage, "reject_ending", run.id).await;

    crate::workflow::cancellation::cancel_run(
        State(state.clone()),
        crate::config_change::RouteCaller::default(),
        Path(run.id),
    )
    .await
    .expect("Stop is accepted");
    wait_for_update_notice(&mut events, run.id).await;
    let settling = storage.get_workflow_run(run.id).await.unwrap().unwrap();
    assert_eq!(settling.state, "running", "the run is still settling");
    assert_no_ending_written(
        &settling,
        &storage.list_workflow_journal(run.id).await.unwrap(),
    );
    assert!(
        !audit_event_kinds(&storage, run.id)
            .await
            .contains(&"cancelled".to_string())
    );
    // A wake pass meanwhile neither resumes the run nor accounts for it.
    resume_owed_workflow_runs(&state).await;
    let settling = storage.get_workflow_run(run.id).await.unwrap().unwrap();
    assert_no_ending_written(
        &settling,
        &storage.list_workflow_journal(run.id).await.unwrap(),
    );

    drop_trigger(&storage, "reject_ending").await;
    let ended = wait_for_run_state(&storage, run.id, "cancelled").await;
    let account: swage_protocol::client::workflow::WorkflowRunTerminalAccount =
        serde_json::from_value(ended.terminal_account.expect("account")).unwrap();
    assert_eq!(
        account.cancellation.map(|cancellation| cancellation.source),
        Some("API request".into())
    );
    assert!(
        audit_event_kinds(&storage, run.id)
            .await
            .contains(&"cancelled".to_string())
    );
    assert_eq!(
        storage
            .list_workflow_journal(run.id)
            .await
            .unwrap()
            .iter()
            .filter(|entry| entry.kind == "log")
            .count(),
        1,
        "the stopped run's script never ran again"
    );
}

/// A stopped run whose ending was still unwritten when the gateway stopped
/// is ended as cancelled at the next start, and never replayed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stopped_run_the_gateway_stops_before_its_ending_is_written_is_not_replayed() {
    let (state, storage) = workflow_test_state();
    let topic = storage.general_scope().await.expect("topic");
    let source = "log('ran'); return await wait({ timerMs: 30_000 });";
    let run = inline_run(&storage, topic.id, source).await;
    let mut events = state.broadcast.subscribe();
    launch_existing_run(state.clone(), run.clone(), source.into(), None)
        .await
        .expect("launch");
    wait_for_journal_kind(&storage, run.id, "log").await;
    reject_terminal_budget_completion(&storage, "reject_ending", run.id).await;
    crate::workflow::cancellation::cancel_run(
        State(state.clone()),
        crate::config_change::RouteCaller::default(),
        Path(run.id),
    )
    .await
    .expect("Stop is accepted");
    wait_for_update_notice(&mut events, run.id).await;
    state.workflow_shutdown.cancel();
    wait_for_active_workflow_run_release(&state, run.id).await;
    assert_eq!(
        storage
            .get_workflow_run(run.id)
            .await
            .unwrap()
            .unwrap()
            .state,
        "running"
    );

    drop_trigger(&storage, "reject_ending").await;
    storage
        .record_gateway_interruption(chrono::Utc::now())
        .await
        .expect("the next start marks the run interrupted");
    let (restarted, _) = scripted_state(&storage, vec![]);
    assert_eq!(resume_owed_workflow_runs(&restarted).await, 0);
    let ended = storage.get_workflow_run(run.id).await.unwrap().unwrap();
    assert_eq!(ended.state, "cancelled");
    assert_eq!(
        storage
            .list_workflow_journal(run.id)
            .await
            .unwrap()
            .iter()
            .filter(|entry| entry.kind == "log")
            .count(),
        1,
        "the stopped run's script never ran again"
    );
}

/// The outcome the engine settled is the one written: a script whose result
/// a replay would change keeps the result it returned, and the error it
/// threw, through a failed ending write and a Stop during its drain — and
/// through a gateway restart while that write was still failing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_settled_outcome_survives_a_failed_ending_write_without_a_replay() {
    use crate::workflow::staged_pauses::{PAUSE_BEFORE_HOST_DRAIN, workflow_pause_test_hook};

    for (returns, expected_state, restarts) in [
        (true, "completed", false),
        (false, "failed", false),
        (true, "completed", true),
        (false, "failed", true),
    ] {
        let (state, storage) = workflow_test_state();
        let topic = storage.general_scope().await.expect("topic");
        let _skill_root = crate::skill::TestSkillRootGuard::empty(topic.id);
        storage
            .create_workflow_script(swage_storage::NewWorkflowScript {
                topic_id: topic.id,
                name: "slow-child".into(),
                description: String::new(),
                source: "await wait({ timerMs: 30_000 }); return 'child';".into(),
                delivery_grant: None,
                captured_sources_grant: Default::default(),
                authoring_session_id: None,
                limits_handed_on: None,
                held_by: None,
            })
            .await
            .expect("child script");
        let ending = if returns {
            "return result;"
        } else {
            "throw new Error(result);"
        };
        let source = format!(
            "let result = 'original'; workflow('slow-child', {{}}).catch(() => {{ result = 'changed'; }}); \
             for (let i = 0; i < 20; i++) await wait({{ timerMs: 25 }}); {ending}"
        );
        let run = inline_run(&storage, topic.id, &source).await;
        let mut events = state.broadcast.subscribe();
        let pause = workflow_pause_test_hook::install(PAUSE_BEFORE_HOST_DRAIN, run.id);
        launch_existing_run(state.clone(), run.clone(), source.clone(), None)
            .await
            .expect("launch");
        tokio::time::timeout(std::time::Duration::from_secs(10), pause.entered.acquire())
            .await
            .expect("the script settled")
            .unwrap()
            .forget();
        crate::workflow::cancellation::cancel_run(
            State(state.clone()),
            crate::config_change::RouteCaller::default(),
            Path(run.id),
        )
        .await
        .expect("a Stop while work drains is accepted");
        let kinds = audit_event_kinds(&storage, run.id).await;
        assert!(kinds.contains(&"drain_stop_requested".to_string()));
        assert!(!kinds.contains(&"cancellation_requested".to_string()));
        reject_terminal_budget_completion(&storage, "reject_parent_ending", run.id).await;
        pause.release.add_permits(1);
        wait_for_update_notice(&mut events, run.id).await;
        if restarts {
            state.workflow_shutdown.cancel();
            wait_for_active_workflow_run_release(&state, run.id).await;
            let unwritten = storage.get_workflow_run(run.id).await.unwrap().unwrap();
            assert_eq!(unwritten.state, "running");
            assert!(
                audit_event_kinds(&storage, run.id)
                    .await
                    .contains(&"ending_reached".to_string())
            );
            drop_trigger(&storage, "reject_parent_ending").await;
            storage
                .record_gateway_interruption(chrono::Utc::now())
                .await
                .expect("the next start marks the run interrupted");
            let (restarted, _) = scripted_state(&storage, vec![]);
            assert_eq!(
                resume_owed_workflow_runs(&restarted).await,
                0,
                "the run is ended, not replayed"
            );
        } else {
            drop_trigger(&storage, "reject_parent_ending").await;
        }

        let ended = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            wait_for_run_state_in(&storage, run.id, &["completed", "cancelled", "failed"]),
        )
        .await
        .expect("the run ends");
        assert_eq!(
            ended.state, expected_state,
            "restarts {restarts}: {:?}",
            ended.error_message
        );
        if returns {
            assert_eq!(ended.final_output, Some(serde_json::json!("original")));
        } else {
            assert!(
                ended
                    .error_message
                    .as_deref()
                    .is_some_and(|error| error.contains("original") && !error.contains("changed")),
                "{:?}",
                ended.error_message
            );
        }
    }
}

/// A relaunch whose preparation fails returns the run to `interrupted`,
/// with no account written apart from its ending, and a later pass whose
/// writes succeed runs it to its end.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_relaunch_that_fails_to_prepare_returns_the_run_to_interrupted() {
    let (state, storage) = workflow_test_state();
    let topic = storage.general_scope().await.expect("topic");
    let source = "return 'settled';";
    let run = inline_run(&storage, topic.id, source).await;
    storage
        .update_workflow_run_state(run.id, "interrupted", None, None, None)
        .await
        .unwrap();
    let run_id = run.id.to_string();
    storage
        .with_conn(move |connection| {
            connection.execute_batch(&format!(
                "CREATE TEMP TRIGGER reject_started
                 BEFORE INSERT ON audit_events
                 WHEN NEW.event_kind = 'started' AND NEW.entity_id = '{run_id}'
                 BEGIN SELECT RAISE(FAIL, 'injected start failure'); END;"
            ))
        })
        .await
        .expect("make the relaunch fail to prepare");

    assert_eq!(resume_owed_workflow_runs(&state).await, 0);
    let returned = storage.get_workflow_run(run.id).await.unwrap().unwrap();
    assert_eq!(
        returned.state, "interrupted",
        "the run is not left running without an engine"
    );
    assert_no_ending_written(
        &returned,
        &storage.list_workflow_journal(run.id).await.unwrap(),
    );

    drop_trigger(&storage, "reject_started").await;
    assert_eq!(resume_owed_workflow_runs(&state).await, 1);
    let completed = wait_for_run_state(&storage, run.id, "completed").await;
    assert_eq!(completed.final_output, Some(serde_json::json!("settled")));
}

/// A relaunch that fails to prepare while returning the run to
/// `interrupted` also fails keeps trying that return, so the run is never
/// left recorded as running with nothing to run it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_relaunch_whose_return_to_interrupted_fails_is_returned_once_writes_recover() {
    let (state, storage) = workflow_test_state();
    let topic = storage.general_scope().await.expect("topic");
    let source = "return 'settled';";
    let run = inline_run(&storage, topic.id, source).await;
    storage
        .update_workflow_run_state(run.id, "interrupted", None, None, None)
        .await
        .unwrap();
    let run_id = run.id.to_string();
    storage
        .with_conn(move |connection| {
            connection.execute_batch(&format!(
                "CREATE TEMP TRIGGER reject_started
                 BEFORE INSERT ON audit_events
                 WHEN NEW.event_kind = 'started' AND NEW.entity_id = '{run_id}'
                 BEGIN SELECT RAISE(FAIL, 'injected start failure'); END;
                 CREATE TEMP TRIGGER reject_return
                 BEFORE UPDATE OF state ON workflow_runs
                 WHEN OLD.id = '{run_id}' AND OLD.state = 'running'
                     AND NEW.state = 'interrupted'
                 BEGIN SELECT RAISE(FAIL, 'injected return failure'); END;"
            ))
        })
        .await
        .expect("make the relaunch and its return fail");

    assert_eq!(resume_owed_workflow_runs(&state).await, 0);
    let stranded = storage.get_workflow_run(run.id).await.unwrap().unwrap();
    assert_eq!(stranded.state, "running");
    assert_no_ending_written(
        &stranded,
        &storage.list_workflow_journal(run.id).await.unwrap(),
    );

    drop_trigger(&storage, "reject_return").await;
    wait_for_run_state(&storage, run.id, "interrupted").await;
    drop_trigger(&storage, "reject_started").await;
    assert_eq!(resume_owed_workflow_runs(&state).await, 1);
    let completed = wait_for_run_state(&storage, run.id, "completed").await;
    assert_eq!(completed.final_output, Some(serde_json::json!("settled")));
}

/// Deleting a topic waits for a run in it to wind down, and what begins in
/// the topic meanwhile is stopped with the rest.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_topics_deletion_waits_for_its_runs_and_reaches_what_begins_meanwhile() {
    use crate::workflow::staged_pauses::{PAUSE_BEFORE_HOST_DRAIN, workflow_pause_test_hook};

    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = TopicStore::create(
        storage.as_ref(),
        swage_storage::NewTopic {
            name: "Garden".into(),
            slug: swage_storage::TopicSlug::new("garden").unwrap(),
        },
    )
    .await
    .unwrap();
    let (state, _) = scripted_state(&storage, vec![]);
    let run = storage
        .create_workflow_run(swage_storage::fixtures::new_workflow_run(topic.id))
        .await
        .unwrap();
    let pause = workflow_pause_test_hook::install(PAUSE_BEFORE_HOST_DRAIN, run.id);
    launch_existing_run(state.clone(), run.clone(), "return 'done';".into(), None)
        .await
        .expect("launch");
    tokio::time::timeout(std::time::Duration::from_secs(10), pause.entered.acquire())
        .await
        .expect("the run is winding down")
        .unwrap()
        .forget();

    let deletion = tokio::spawn({
        let state = state.clone();
        async move {
            crate::removal::remove_topic(
                &state,
                topic.id,
                &crate::config_change::RouteCaller::PERSON,
            )
            .await
        }
    });
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while !audit_event_kinds(&storage, run.id)
            .await
            .contains(&"drain_stop_requested".to_owned())
        {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the deletion stops the run");
    let begun_meanwhile = storage
        .create_workflow_run(swage_storage::fixtures::new_workflow_run(topic.id))
        .await
        .expect("the topic stands while a run in it winds down");
    storage
        .update_workflow_run_state(begun_meanwhile.id, "parked", None, None, None)
        .await
        .unwrap();
    pause.release.add_permits(1);

    tokio::time::timeout(std::time::Duration::from_secs(10), deletion)
        .await
        .expect("the deletion ends")
        .unwrap()
        .expect("the topic is deleted");
    assert!(
        audit_event_kinds(&storage, begun_meanwhile.id)
            .await
            .contains(&"cancellation_requested".to_owned()),
        "the run begun meanwhile was stopped, and by whom is recorded"
    );
    assert!(state.active_workflow_runs.lock().await.is_empty());
    assert!(
        TopicStore::get(storage.as_ref(), topic.id)
            .await
            .unwrap()
            .is_none()
    );
}

/// The hold can only put the run to sleep if its sibling still waits too.
#[tokio::test(flavor = "multi_thread")]
async fn parking_checks_the_event_beside_a_hold_as_it_writes_the_wait() {
    use crate::workflow::staged_pauses::{PAUSE_BEFORE_HOLD_PARK, workflow_pause_test_hook};

    let (state, storage) = workflow_test_state();
    let topic = storage.general_scope().await.expect("topic");
    let source = r#"
        const message = awaitEvent({kinds: ["operator.decision"]});
        const question = hold({content: "Ship?", verdicts: ["ship", "hold"]});
        return (await Promise.race([message, question])).payload;
    "#;
    let run = inline_run(&storage, topic.id, source).await;
    let parking = workflow_pause_test_hook::install(PAUSE_BEFORE_HOLD_PARK, run.id);
    launch_existing_run(state.clone(), run.clone(), source.into(), None)
        .await
        .expect("launch");
    tokio::time::timeout(std::time::Duration::from_secs(5), parking.entered.acquire())
        .await
        .expect("about to park")
        .unwrap()
        .forget();
    let posted = post_run_event(
        State(state),
        crate::config_change::RouteCaller::default(),
        Path(run.id),
        Json(PostWorkflowRunEventRequest {
            kind: "operator.decision".into(),
            payload: serde_json::json!("ship"),
        }),
    )
    .await
    .expect("post before the park");
    parking.release.add_permits(1);
    assert!(!posted.0.wake_provisioned);
    let ended = wait_for_run_state_in(&storage, run.id, &["completed", "parked"]).await;
    assert_eq!(ended.final_output, Some(serde_json::json!("ship")));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stop_during_a_failed_start_wins_and_a_stale_resume_cannot_restart_it() {
    for first_start in [true, false] {
        let (state, storage) = workflow_test_state();
        let topic = storage.general_scope().await.unwrap();
        let run = inline_run(&storage, topic.id, "return 1;").await;
        storage
            .update_workflow_run_state(run.id, "interrupted", None, None, None)
            .await
            .unwrap();
        let stale = storage.get_workflow_run(run.id).await.unwrap().unwrap();
        let generation = super::claim_run(&state, &stale).await.unwrap().unwrap();
        stop(&state, run.id).await.unwrap();
        if first_start {
            super::fail_unlaunched_run(&state, &run, generation, "journal unavailable").await;
        } else {
            super::return_unlaunched_run(&state, run.id, generation).await;
            assert!(super::claim_run(&state, &stale).await.unwrap().is_none());
            resume_owed_workflow_runs(&state).await;
        }
        let ended = storage.get_workflow_run(run.id).await.unwrap().unwrap();
        assert_eq!(ended.state, "cancelled");
        assert_eq!(
            ended.terminal_account.unwrap()["cancellation"]["source"],
            "API request"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stop_after_restart_keeps_the_output_the_engine_already_returned() {
    let (state, storage) = workflow_test_state();
    let topic = storage.general_scope().await.unwrap();
    let run = inline_run(&storage, topic.id, "return 'different';").await;
    let outcome = super::WorkflowRunOutcome {
        expected_state: "running",
        state: "completed",
        output: Some(serde_json::json!("original")),
        error: None,
        handover: None,
        cancellation: None,
        events: vec![],
    };
    storage
        .create_audit_event(crate::workflow::reached_ending::reached_ending_event(
            run.id, &outcome,
        ))
        .await
        .unwrap();
    storage
        .record_gateway_interruption(chrono::Utc::now())
        .await
        .unwrap();
    stop(&state, run.id).await.unwrap();
    let ended = storage.get_workflow_run(run.id).await.unwrap().unwrap();
    assert_eq!(ended.state, "completed");
    assert_eq!(ended.final_output, outcome.output);
    assert!(
        !audit_event_kinds(&storage, run.id)
            .await
            .iter()
            .any(|kind| kind == "cancellation_requested")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unwritable_child_ending_does_not_block_other_wakes() {
    let (state, storage) = workflow_test_state();
    let topic = storage.general_scope().await.unwrap();
    let parent = inline_run(&storage, topic.id, "return null;").await;
    let child = storage
        .create_workflow_run(swage_storage::NewWorkflowRun {
            parent_run_id: Some(parent.id),
            parent_seq: Some(0),
            ..swage_storage::fixtures::new_workflow_run(topic.id)
        })
        .await
        .unwrap();
    storage
        .create_workflow_journal_intent(swage_storage::NewWorkflowJournalIntent {
            run_id: parent.id,
            seq: 0,
            kind: "workflow_call".into(),
            args_hash: "child".into(),
            request: serde_json::json!({}),
            effect_kind: None,
            idempotency_key: None,
            target_kind: None,
        })
        .await
        .unwrap();
    storage
        .set_workflow_run_parked(child.id, chrono::Utc::now() + chrono::Duration::days(2))
        .await
        .unwrap();
    storage
        .update_workflow_run_state(parent.id, "interrupted", None, None, None)
        .await
        .unwrap();
    let stop = swage_protocol::client::workflow::WorkflowRunCancellation {
        source: "API request".into(),
        actor: None,
        session_id: None,
        requested_at: chrono::Utc::now(),
    };
    crate::workflow::cancellation::record_cancellation_request(
        storage.as_ref(),
        parent.id,
        None,
        &stop,
    )
    .await
    .unwrap();
    let other = inline_run(&storage, topic.id, "return 42;").await;
    storage
        .update_workflow_run_state(other.id, "interrupted", None, None, None)
        .await
        .unwrap();
    reject_terminal_budget_completion(&storage, "reject_child", child.id).await;
    tokio::time::timeout(
        crate::test_support::HANG_BOUND,
        resume_owed_workflow_runs(&state),
    )
    .await
    .expect("one wake pass completes");
    wait_for_run_state(&storage, other.id, "completed").await;
    drop_trigger(&storage, "reject_child").await;
    resume_owed_workflow_runs(&state).await;
    wait_for_run_state(&storage, child.id, "cancelled").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_isolate_limit_stops_a_parked_child_and_keeps_the_limit_as_the_reason() {
    Box::pin(check_parent_ending(None, false, ParentEnding::Limit)).await;
    Box::pin(check_parent_ending(None, true, ParentEnding::Limit)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_isolate_limit_prevents_a_pending_child_launch() {
    Box::pin(check_parent_ending(
        Some(crate::workflow::staged_pauses::PAUSE_BEFORE_CHILD_CREATION),
        false,
        ParentEnding::Limit,
    ))
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_isolate_limit_during_child_setup_prevents_the_script_from_running() {
    Box::pin(check_parent_ending(
        Some(crate::workflow::staged_pauses::PAUSE_BEFORE_CHILD_SCRIPT),
        false,
        ParentEnding::Limit,
    ))
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_returned_script_stops_only_specialist_children_during_launch() {
    use crate::workflow::staged_pauses::{PAUSE_BEFORE_CHILD_CREATION, PAUSE_BEFORE_CHILD_SCRIPT};
    for pause in [PAUSE_BEFORE_CHILD_CREATION, PAUSE_BEFORE_CHILD_SCRIPT] {
        Box::pin(check_parent_ending(Some(pause), true, ParentEnding::Return)).await;
        Box::pin(check_parent_ending(Some(pause), true, ParentEnding::Limit)).await;
    }
    Box::pin(check_parent_ending(
        Some(PAUSE_BEFORE_CHILD_SCRIPT),
        false,
        ParentEnding::Return,
    ))
    .await;
    Box::pin(check_parent_ending(None, true, ParentEnding::Return)).await;
}

enum ParentEnding {
    Limit,
    Return,
}

async fn check_parent_ending(
    pause_at: Option<&'static str>,
    specialist: bool,
    ending: ParentEnding,
) {
    use crate::workflow::staged_pauses::{
        PAUSE_BEFORE_CHILD_CREATION, PAUSE_BEFORE_HOST_DRAIN, workflow_pause_test_hook,
    };
    let (state, storage) = workflow_test_state();
    let topic = storage.general_scope().await.unwrap();
    let _skill_root = crate::skill::TestSkillRootGuard::empty(topic.id);
    let returns = matches!(ending, ParentEnding::Return);
    let continues = returns && !specialist;
    storage
        .create_workflow_script(swage_storage::NewWorkflowScript {
            topic_id: topic.id,
            name: "child".into(),
            description: String::new(),
            source: if continues {
                "log('started'); return 1;".into()
            } else {
                "log('started'); return await wait({ timerMs: 120_000 });".into()
            },
            delivery_grant: None,
            captured_sources_grant: Default::default(),
            authoring_session_id: None,
            limits_handed_on: None,
            held_by: None,
        })
        .await
        .unwrap();
    let bytes = swage_workflow::EngineLimits::default().memory_bytes + 1;
    let finish = if returns {
        "return 42;".to_owned()
    } else {
        format!("return new Uint8Array({bytes}).length;")
    };
    let launch = if specialist {
        r#"await openBoard({workers: [], specialists: [{
            address: "research", responsibility: "Research",
            run: () => workflow("child", {})
        }]});"#
    } else {
        r#"workflow("child", {});"#
    };
    let source = format!(
        r#"
        {launch}
        await awaitEvent({{kinds: ["operator.decision"]}});
        {finish}
    "#
    );
    let run = inline_run(&storage, topic.id, &source).await;
    let launching = pause_at.map(|point| workflow_pause_test_hook::install(point, run.id));
    launch_existing_run(state.clone(), run.clone(), source, None)
        .await
        .unwrap();
    if specialist {
        wait_for_run_state(&storage, run.id, "parked").await;
        wait_for_active_workflow_run_release(&state, run.id).await;
        crate::workflow::test_support::ask_specialist(&state, run.id).await;
    }
    // The parent ends only once it receives the decision below.
    let draining = workflow_pause_test_hook::install(PAUSE_BEFORE_HOST_DRAIN, run.id);
    let child = if let Some(pause) = &launching {
        tokio::time::timeout(crate::test_support::HANG_BOUND, pause.entered.acquire())
            .await
            .unwrap()
            .unwrap()
            .forget();
        storage
            .list_workflow_runs(topic.id)
            .await
            .unwrap()
            .into_iter()
            .find(|child| child.parent_run_id == Some(run.id))
    } else {
        Some(
            crate::test_support::observe_until(async || {
                storage
                    .list_workflow_runs(topic.id)
                    .await
                    .unwrap()
                    .into_iter()
                    .find(|child| child.parent_run_id == Some(run.id) && child.state == "parked")
            })
            .await
            .expect("child parked before the parent ended"),
        )
    };
    post_run_event(
        State(state.clone()),
        crate::config_change::RouteCaller::default(),
        Path(run.id),
        Json(PostWorkflowRunEventRequest {
            kind: "operator.decision".into(),
            payload: Value::Null,
        }),
    )
    .await
    .unwrap();
    tokio::time::timeout(crate::test_support::HANG_BOUND, draining.entered.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    if let Some(pause) = launching {
        pause.release.add_permits(1);
    }
    let expected =
        swage_workflow::WorkflowEngineError::Terminated(swage_workflow::Termination::BufferLimit)
            .to_string();
    if pause_at != Some(PAUSE_BEFORE_CHILD_CREATION) {
        let child = child.expect("the child already had a record");
        wait_for_run_state(
            &storage,
            child.id,
            if continues { "completed" } else { "cancelled" },
        )
        .await;
        let journal = storage.list_workflow_journal(child.id).await.unwrap();
        assert_eq!(
            journal.iter().any(|row| row.kind == "log"),
            continues || pause_at.is_none()
        );
        if !returns {
            let owed = crate::workflow::resumption::owed_ending(&state, &run)
                .await
                .unwrap();
            let Some(crate::workflow::resumption::OwedEnding::Reached(reached)) = owed else {
                panic!("a restart after cancelling the child must keep the parent's failure");
            };
            let outcome = reached.into_outcome(run.id, "interrupted").unwrap();
            assert_eq!(outcome.state, "failed");
            assert_eq!(outcome.error.as_deref(), Some(expected.as_str()));
        }
    }
    draining.release.add_permits(1);
    wait_for_terminal(&state, run.id).await;
    let ended = storage.get_workflow_run(run.id).await.unwrap().unwrap();
    if returns {
        assert_eq!(ended.state, "completed");
        assert_eq!(ended.final_output, Some(serde_json::json!(42)));
    } else {
        assert_eq!(ended.state, "failed");
        assert_eq!(ended.error_message, Some(expected));
    }
    if pause_at == Some(PAUSE_BEFORE_CHILD_CREATION) {
        assert!(
            !storage
                .list_workflow_runs(topic.id)
                .await
                .unwrap()
                .iter()
                .any(|child| child.parent_run_id == Some(run.id)),
            "a halted parent started a child"
        );
    }
}

/// Keep the normal Stop and its audit write behind the active-run lock.
/// Even with the webhook ready to answer, the child must have stopped
/// dispatching when the parent's result arrives.
#[tokio::test(flavor = "multi_thread")]
async fn a_running_specialist_child_stops_delivering_before_its_stop_can_be_written() {
    for restart in [false, true] {
        crate::workflow::test_support::workflow_journey(running_child_delivery(restart)).await;
    }
}

async fn running_child_delivery(restart: bool) {
    use crate::workflow::resumption::resume_run;
    use crate::workflow::staged_pauses::{PAUSE_AFTER_ENGINE_RESULT, workflow_pause_test_hook};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (sent, mut received) = tokio::sync::mpsc::unbounded_channel();
    let receiver = axum::Router::new().route(
        "/print",
        axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
            let (release, held) = tokio::sync::oneshot::channel();
            sent.send((body, release)).unwrap();
            async move {
                let _ = held.await;
            }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, receiver).await.unwrap() });
    let (mut state, storage) = workflow_test_state();
    let topic = storage.general_scope().await.unwrap();
    let _skill_root = crate::skill::TestSkillRootGuard::empty(topic.id);
    storage
        .create_workflow_script(swage_storage::NewWorkflowScript {
            topic_id: topic.id,
            name: "print".into(),
            description: String::new(),
            source: r#"
            await deliver({content:"first"});
            await deliver({content:"second"});
        "#
            .into(),
            delivery_grant: Some(
                serde_json::json!([{"kind":"webhook","url":format!("http://{address}/print")}]),
            ),
            captured_sources_grant: false,
            authoring_session_id: None,
            limits_handed_on: None,
            held_by: None,
        })
        .await
        .unwrap();
    let source = r#"
        await openBoard({workers: [], specialists: [{
            address: "research", responsibility: "Research",
            run: () => workflow("print")
        }]});
        await awaitEvent({kinds:["operator.decision"]});
        return 42;
    "#;
    let run = inline_run(&storage, topic.id, source).await;
    launch_existing_run(state.clone(), run.clone(), source.into(), None)
        .await
        .unwrap();
    wait_for_run_state(&storage, run.id, "parked").await;
    wait_for_active_workflow_run_release(&state, run.id).await;
    crate::workflow::test_support::ask_specialist(&state, run.id).await;
    let (first, mut release) = received.recv().await.unwrap();
    assert_eq!(first["content"], "first");
    let child = storage
        .list_workflow_runs(topic.id)
        .await
        .unwrap()
        .into_iter()
        .find(|r| r.parent_run_id == Some(run.id))
        .unwrap();
    if restart {
        state.workflow_shutdown.cancel();
        wait_for_active_workflow_run_release(&state, run.id).await;
        wait_for_active_workflow_run_release(&state, child.id).await;
        storage
            .record_gateway_interruption(chrono::Utc::now())
            .await
            .unwrap();
        state = scripted_state(&storage, vec![]).0;
        // A wake may take up the child before the parent replays the call.
        resume_run(State(state.clone()), Path(child.id))
            .await
            .unwrap();
        let (retried, response) = received.recv().await.unwrap();
        assert_eq!(retried["content"], "first");
        release = response;
        resume_run(State(state.clone()), Path(run.id))
            .await
            .unwrap();
    }
    let parent_result = workflow_pause_test_hook::install(PAUSE_AFTER_ENGINE_RESULT, run.id);
    let child_result = workflow_pause_test_hook::install(PAUSE_AFTER_ENGINE_RESULT, child.id);
    let active = state.active_workflow_runs.lock().await;
    post_run_event(
        State(state.clone()),
        crate::config_change::RouteCaller::default(),
        Path(run.id),
        Json(PostWorkflowRunEventRequest {
            kind: "operator.decision".into(),
            payload: Value::Null,
        }),
    )
    .await
    .unwrap();
    parent_result.entered.acquire().await.unwrap().forget();
    // The client may already have disconnected.
    let _ = release.send(());
    tokio::select! {
        result = child_result.entered.acquire() => result.unwrap().forget(),
        next = received.recv() => panic!("child sent another delivery: {next:?}"),
    }
    drop(active);
    child_result.release.add_permits(1);
    parent_result.release.add_permits(1);
    let ended = wait_for_run_state(&storage, run.id, "completed").await;
    assert_eq!(ended.final_output, Some(serde_json::json!(42)));
    let stopped = wait_for_run_state(&storage, child.id, "cancelled").await;
    let account: swage_protocol::client::workflow::WorkflowRunTerminalAccount =
        serde_json::from_value(stopped.terminal_account.unwrap()).unwrap();
    assert_eq!(
        account.cancellation.unwrap().source,
        crate::workflow::child_run::PARENT_CANCELLATION_SOURCE
    );
    assert!(received.try_recv().is_err());
    server.abort();
}
