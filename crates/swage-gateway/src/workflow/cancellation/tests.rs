use std::sync::Arc;

use axum::extract::State;
use serde_json::Value;
use swage_protocol::client::error::ErrorCode;
use swage_protocol::client::workflow::{
    PostWorkflowRunEventRequest, StartInlineWorkflowRunRequest, WorkflowBudget,
    WorkflowJournalEntryStatus, WorkflowRunEnding, WorkflowRunHoldState, WorkflowRunState,
};
use swage_storage::{
    NewWorkflowRun, SessionStore, SqliteStorage, Storage, TopicStore, WorkflowStore,
};
use tokio::sync::Notify;

use super::{cancel_run, recorded_cancellation};

use crate::error::{Json, Path};
use crate::state::AppState;
use crate::websocket::ServerEvent;
use crate::workflow::command_loop::PARK_TIMER_THRESHOLD_MS;
use crate::workflow::engine_supervision::launch_existing_run;
use crate::workflow::run_event::post_run_event;
use crate::workflow::run_projection::get_run;
use crate::workflow::staged_pauses::{
    PAUSE_BEFORE_CANCELLATION_CLAIM, workflow_cleanup_test_hook, workflow_pause_test_hook,
    workflow_test_hook,
};
use crate::workflow::start::{source_hash, start_inline_run};
use crate::workflow::test_support::{
    GatedRoundProvider, PlacementWriteTool, PlacementWritingProvider, ScriptedRecordingProvider,
    WorkflowTestApi, active_workflow_run_release, answer_open_hold, grant_workspace,
    parked_on_a_hold, scripted_state, scripted_text_output_with_usage, seed_git_repo,
    terminal_account_of, wait_for_active_workflow_run_release, wait_for_run_state,
    wait_for_terminal, wait_for_workflow_thread_exit, workflow_journey, workflow_test_config,
    workflow_thread_exit,
};

struct ReleasableProvider {
    started: Arc<Notify>,
    release: Arc<Notify>,
}

#[async_trait::async_trait]
impl swage_provider::LlmProvider for ReleasableProvider {
    fn model_id(&self) -> &str {
        "releasable-model"
    }

    async fn complete(
        &self,
        _request: swage_core::CompletionRequest,
    ) -> Result<swage_core::CompletionResponse, swage_core::ProviderError> {
        unimplemented!("workflow calls use streaming")
    }

    async fn complete_with_tools(
        &self,
        _request: swage_core::ToolCompletionRequest,
    ) -> Result<swage_core::ToolCompletionResponse, swage_core::ProviderError> {
        unimplemented!("workflow calls use streaming")
    }

    fn stream(
        &self,
        _request: swage_core::CompletionRequest,
    ) -> std::pin::Pin<Box<dyn futures::Stream<Item = swage_core::StreamChunk> + Send>> {
        let started = Arc::clone(&self.started);
        let release = Arc::clone(&self.release);
        let first = futures::stream::once(async move {
            started.notify_one();
            release.notified().await;
            swage_core::StreamChunk::Delta {
                content: "finished after wake".into(),
            }
        });
        Box::pin(futures::StreamExt::chain(
            first,
            futures::stream::iter([
                swage_core::StreamChunk::Usage(swage_core::TokenUsage::new(1, 1)),
                swage_core::StreamChunk::Done {
                    finish_reason: None,
                },
            ]),
        ))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelling_a_parked_run_settles_journal_and_records_terminal_budget() {
    workflow_journey(async {
        let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
        let topic = storage.general_scope().await.expect("topic");
        let source = format!(
            r#"
            await agent("working segment", {{agent: "gateway"}});
            await budgetSnapshot();
            await agent("closing segment", {{agent: "gateway"}});
            const held = await session({{agent: "gateway"}});
            return await wait({{ timerMs: {} }});
        "#,
            PARK_TIMER_THRESHOLD_MS + 1
        );
        let run = storage
            .create_workflow_run(NewWorkflowRun {
                source: Some(source.clone()),
                source_hash: source_hash(&source),
                budget: serde_json::to_value(WorkflowBudget {
                    max_agent_calls: Some(3),
                    per_route: Default::default(),
                    max_total_tokens: Some(10),
                    reserved_closing_tokens: Some(4),
                    max_concurrent_agent_calls: Some(1),
                })
                .expect("budget"),
                ..swage_storage::fixtures::new_workflow_run(topic.id)
            })
            .await
            .expect("run");
        let provider = Arc::new(ScriptedRecordingProvider {
            outputs: std::sync::Mutex::new(std::collections::VecDeque::from(vec![
                scripted_text_output_with_usage("working segment", 2, 3),
                scripted_text_output_with_usage("closing segment", 1, 1),
            ])),
            requests: std::sync::Mutex::new(Vec::new()),
        });
        let root = tempfile::tempdir().expect("isolated workflow root");
        let state = AppState::new_with_config_root(
            Arc::clone(&storage) as Arc<dyn Storage>,
            Arc::clone(&storage) as Arc<dyn TopicStore>,
            provider,
            workflow_test_config(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            root.path().to_path_buf(),
        );
        // Views of running work hear the run park and, once cancelled, end.
        // The broadcast is short, so its signals are gathered as they come.
        let mut events = state.broadcast.subscribe();
        let signals = tokio::spawn(async move {
            let mut seen = Vec::new();
            loop {
                match events.recv().await {
                    Ok(event)
                        if crate::websocket::work_surface::work_surface_signal(&event)
                            .is_some() =>
                    {
                        let done = matches!(event, ServerEvent::WorkflowRunCompleted { .. });
                        seen.push(event);
                        if done {
                            return seen;
                        }
                    }
                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return seen,
                }
            }
        });
        launch_existing_run(state.clone(), run.clone(), source, None)
            .await
            .expect("launch waiting run");
        wait_for_run_state(&storage, run.id, "parked").await;
        workflow_thread_exit(run.id).await;
        active_workflow_run_release(&state, run.id).await;

        let api = WorkflowTestApi::start(state.clone()).await;
        let cancel_requested = api.cancel(run.id).await;
        assert_eq!(cancel_requested.id, run.id);
        wait_for_run_state(&storage, run.id, "cancelled").await;
        let signals = tokio::time::timeout(std::time::Duration::from_secs(10), signals)
            .await
            .expect("the cancelled run is announced")
            .expect("signal collector");
        assert!(
            signals.iter().any(|event| matches!(
                event,
                ServerEvent::WorkflowRunUpdated { run_id } if *run_id == run.id
            )),
            "parking is signalled: {signals:?}"
        );
        assert!(
            matches!(
                signals.last(),
                Some(ServerEvent::WorkflowRunCompleted { event })
                    if event.run.id == run.id && event.run.state == WorkflowRunState::Cancelled
            ),
            "the parked run's cancellation is announced as its end: {signals:?}"
        );
        let journal = storage
            .list_workflow_journal(run.id)
            .await
            .expect("cancelled journal");
        let timer = journal
            .iter()
            .find(|entry| entry.kind == "timer")
            .expect("timer entry");
        assert_eq!(timer.status, "failed");
        assert_eq!(
            timer.error_message.as_deref(),
            Some("WorkflowCancelledError: run cancelled")
        );
        let terminal = journal
            .iter()
            .find(|entry| entry.kind == "terminal_budget")
            .expect("terminal budget entry");
        assert_eq!(terminal.status, "completed");
        assert_eq!(terminal.result.as_ref().unwrap()["spent"], 7);
        assert_eq!(terminal.result.as_ref().unwrap()["remaining"], 2);
        assert_eq!(terminal.result.as_ref().unwrap()["closing_remaining"], 2);
        let held_close = journal
            .iter()
            .find(|entry| {
                entry.kind == "worker"
                    && entry.request["action"] == "close"
                    && entry.request["closed_by"] == "run_end"
            })
            .expect("cancelling a parked run closes its held worker");
        assert_eq!(held_close.status, "completed");
        assert_eq!(
            journal
                .iter()
                .filter(|entry| entry.kind == "terminal_budget")
                .count(),
            1
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn parked_cancellation_losing_to_a_wake_keeps_the_resumed_runs_account() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let source = r#"
        await awaitEvent({ kinds: ["operator.continue"] });
        return await agent("finish after wake", { agent: "gateway", maxAttempts: 1 });
    "#;
    let run = storage
        .create_workflow_run(NewWorkflowRun {
            source: Some(source.into()),
            source_hash: source_hash(source),
            ..swage_storage::fixtures::new_workflow_run(topic.id)
        })
        .await
        .expect("run");
    let provider_started = Arc::new(Notify::new());
    let provider_release = Arc::new(Notify::new());
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(ReleasableProvider {
            started: Arc::clone(&provider_started),
            release: Arc::clone(&provider_release),
        }),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    launch_existing_run(state.clone(), run.clone(), source.into(), None)
        .await
        .expect("launch awaiting run");
    wait_for_run_state(&storage, run.id, "parked").await;
    wait_for_workflow_thread_exit(run.id).await;
    wait_for_active_workflow_run_release(&state, run.id).await;

    let cancellation_pause = workflow_test_hook::install(run.id);
    let cancellation_state = state.clone();
    let cancellation = tokio::spawn(async move {
        cancel_run(
            State(cancellation_state),
            crate::config_change::RouteCaller::default(),
            Path(run.id),
        )
        .await
    });
    cancellation_pause
        .entered
        .acquire()
        .await
        .expect("cancellation pause remains open")
        .forget();

    let Json(posted) = Box::pin(post_run_event(
        State(state.clone()),
        crate::config_change::RouteCaller::default(),
        Path(run.id),
        Json(PostWorkflowRunEventRequest {
            kind: "operator.continue".into(),
            payload: serde_json::json!({"approved": true}),
        }),
    ))
    .await
    .expect("wake the parked run");
    assert!(posted.wake_provisioned);
    provider_started.notified().await;

    cancellation_pause.release.add_permits(1);
    let cancellation = cancellation.await.expect("cancellation task");
    provider_release.notify_one();
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let resumed = storage
                .get_workflow_run(run.id)
                .await
                .expect("resumed run")
                .expect("resumed run remains present");
            if resumed.state == "completed" {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("resumed run completes");

    let account = terminal_account_of(&storage, run.id).await;
    assert_eq!(account.ending, WorkflowRunEnding::Returned);
    assert!(
        cancellation.is_err_and(|error| error.code() == ErrorCode::Conflict),
        "the stale parked cancellation must lose to the resumed generation"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn parked_cancellation_losing_after_return_withdraws_its_retention_claim() {
    let fixture = tempfile::tempdir().expect("scratch fixture");
    let repo = fixture.path().join("repo");
    seed_git_repo(&repo);

    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    grant_workspace(storage.as_ref(), topic.id, &repo).await;
    let placement_tool = Arc::new(PlacementWriteTool::default());
    let worktree_root = fixture.path().join("worker-worktrees");
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(PlacementWritingProvider::default()),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![placement_tool as Arc<dyn crate::tool::Tool>]),
        None,
    )
    .with_worktree_root(worktree_root.clone());
    let cwd = serde_json::to_string(&repo.to_string_lossy()).expect("serialise cwd");
    let source = format!(
        r#"
            await agent("write retained marker", {{ cwd: {cwd}, isolation: "worktree", maxAttempts: 1 }});
            await awaitEvent({{ kinds: ["operator.continue"] }});
            return {{ done: true }};
        "#
    );
    let Json(run) = start_inline_run(
        State(state.clone()),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source,
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start placed waiting run");
    wait_for_run_state(&storage, run.id, "parked").await;
    wait_for_workflow_thread_exit(run.id).await;
    wait_for_active_workflow_run_release(&state, run.id).await;
    let placement = storage
        .list_workflow_journal(run.id)
        .await
        .expect("parked run journal")
        .into_iter()
        .find_map(|entry| {
            (entry.kind == "worker_placement")
                .then(|| entry.result?["path"].as_str().map(std::path::PathBuf::from))?
        })
        .expect("parked run records its isolated worker placement");
    let retained_marker = worktree_root
        .join(run.id.to_string())
        .join(".retained-placements");
    assert!(placement.join("retained-marker").exists());

    let cancellation_start = workflow_test_hook::install(run.id);
    let returned_cleanup = workflow_cleanup_test_hook::install_at(
        run.id,
        workflow_cleanup_test_hook::Point::ReturnedCleanup,
    );
    let cancellation_retained = workflow_cleanup_test_hook::install_at(
        run.id,
        workflow_cleanup_test_hook::Point::ParkedCancellationRetained,
    );
    let cancellation_state = state.clone();
    let cancellation = tokio::spawn(async move {
        cancel_run(
            State(cancellation_state),
            crate::config_change::RouteCaller::default(),
            Path(run.id),
        )
        .await
    });
    cancellation_start
        .entered
        .acquire()
        .await
        .expect("cancellation start pause remains open")
        .forget();

    let Json(posted) = Box::pin(post_run_event(
        State(state.clone()),
        crate::config_change::RouteCaller::default(),
        Path(run.id),
        Json(PostWorkflowRunEventRequest {
            kind: "operator.continue".into(),
            payload: serde_json::json!({"approved": true}),
        }),
    ))
    .await
    .expect("wake the parked run");
    assert!(posted.wake_provisioned);
    returned_cleanup
        .entered
        .acquire()
        .await
        .expect("returned cleanup pause remains open")
        .forget();

    cancellation_start.release.add_permits(1);
    cancellation_retained
        .entered
        .acquire()
        .await
        .expect("retention pause remains open")
        .forget();
    assert!(
        retained_marker.exists(),
        "the stale cancellation has claimed the placement"
    );

    returned_cleanup.release.add_permits(1);
    returned_cleanup
        .finished
        .acquire()
        .await
        .expect("returned cleanup pause remains open")
        .forget();
    assert!(
        placement.exists(),
        "the worker’s work survives cleanup while the cancellation is pending"
    );

    cancellation_retained.release.add_permits(1);
    let cancellation = cancellation.await.expect("cancellation task");
    assert!(
        cancellation.is_err_and(|error| error.code() == ErrorCode::Conflict),
        "the stale parked cancellation must lose to the returned run"
    );
    assert!(
        placement.join("retained-marker").exists(),
        "withdrawing a stale cancellation must leave the finished worker's changes intact"
    );
    assert!(
        !retained_marker.exists(),
        "a returned run must not retain a durable placement claim"
    );
    assert_eq!(
        terminal_account_of(&storage, run.id).await.ending,
        WorkflowRunEnding::Returned
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn stale_parked_cancellation_preserves_a_failed_winner_retention_claim() {
    let fixture = tempfile::tempdir().expect("scratch fixture");
    let repo = fixture.path().join("repo");
    seed_git_repo(&repo);

    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    grant_workspace(storage.as_ref(), topic.id, &repo).await;
    let worktree_root = fixture.path().join("worker-worktrees");
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(PlacementWritingProvider::default()),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![
            Arc::new(PlacementWriteTool::default()) as Arc<dyn crate::tool::Tool>
        ]),
        None,
    )
    .with_worktree_root(worktree_root.clone());
    let cwd = serde_json::to_string(&repo.to_string_lossy()).expect("serialise cwd");
    let source = format!(
        r#"
            await agent("write retained marker", {{ cwd: {cwd}, isolation: "worktree", maxAttempts: 1 }});
            await awaitEvent({{ kinds: ["operator.continue"] }});
            throw new Error("failed after wake");
        "#
    );
    let Json(run) = start_inline_run(
        State(state.clone()),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source,
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start placed waiting run");
    wait_for_run_state(&storage, run.id, "parked").await;
    wait_for_workflow_thread_exit(run.id).await;
    wait_for_active_workflow_run_release(&state, run.id).await;
    let placement = storage
        .list_workflow_journal(run.id)
        .await
        .expect("parked run journal")
        .into_iter()
        .find_map(|entry| {
            (entry.kind == "worker_placement")
                .then(|| entry.result?["path"].as_str().map(std::path::PathBuf::from))?
        })
        .expect("parked run records its isolated worker placement");
    let retained_marker = worktree_root
        .join(run.id.to_string())
        .join(".retained-placements");
    assert!(placement.join("retained-marker").exists());

    let cancellation_start = workflow_test_hook::install(run.id);
    let cancellation_retained = workflow_cleanup_test_hook::install_at(
        run.id,
        workflow_cleanup_test_hook::Point::ParkedCancellationRetained,
    );
    let cancellation_state = state.clone();
    let cancellation = tokio::spawn(async move {
        cancel_run(
            State(cancellation_state),
            crate::config_change::RouteCaller::default(),
            Path(run.id),
        )
        .await
    });
    cancellation_start
        .entered
        .acquire()
        .await
        .expect("cancellation start pause remains open")
        .forget();

    let Json(posted) = Box::pin(post_run_event(
        State(state.clone()),
        crate::config_change::RouteCaller::default(),
        Path(run.id),
        Json(PostWorkflowRunEventRequest {
            kind: "operator.continue".into(),
            payload: serde_json::json!({"approved": true}),
        }),
    ))
    .await
    .expect("wake the parked run");
    assert!(posted.wake_provisioned);
    wait_for_run_state(&storage, run.id, "failed").await;
    assert!(retained_marker.exists());

    cancellation_start.release.add_permits(1);
    cancellation_retained
        .entered
        .acquire()
        .await
        .expect("retention pause remains open")
        .forget();
    cancellation_retained.release.add_permits(1);
    let cancellation = cancellation.await.expect("cancellation task");
    assert!(
        cancellation.is_err_and(|error| error.code() == ErrorCode::Conflict),
        "the stale parked cancellation must lose to the failed resumed generation"
    );

    let account = terminal_account_of(&storage, run.id).await;
    assert!(matches!(account.ending, WorkflowRunEnding::Threw { .. }));
    assert_eq!(account.workers.done.len(), 1);
    assert!(
        account.workers.done[0]
            .worktree
            .as_ref()
            .is_some_and(|worktree| worktree.changed),
        "the retained worker must carry its changed worktree account"
    );
    assert!(
        placement.exists(),
        "the winning account's worktree survives"
    );
    assert!(
        retained_marker.exists(),
        "the winning account's durable retention marker survives"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cancellation_that_loses_to_an_answer_leaves_the_resumed_run_alone() {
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
    let (started, hold_id) = parked_on_a_hold(&state, topic.id, &storage).await;

    // The cancellation reads a parked run and is held there while the
    // answer settles the hold, relaunches the run, and lets it finish.
    let pause = workflow_pause_test_hook::install(PAUSE_BEFORE_CANCELLATION_CLAIM, started.id);
    let cancelling = tokio::spawn({
        let state = state.clone();
        async move {
            cancel_run(
                State(state),
                crate::config_change::RouteCaller::default(),
                Path(started.id),
            )
            .await
        }
    });
    pause
        .entered
        .acquire()
        .await
        .expect("cancellation hook remains open")
        .forget();

    answer_open_hold(&state, hold_id).await;
    let completed = wait_for_run_state(&storage, started.id, "completed").await;
    assert_eq!(
        completed.final_output,
        Some(serde_json::json!({"verdict": "ship", "by": null}))
    );

    pause.release.add_permits(1);
    let refused = cancelling
        .await
        .expect("cancellation task")
        .expect_err("a cancellation that lost the claim settles nothing");
    assert!(
        refused.to_string().contains("no longer parked"),
        "the loser is told the winner's state: {refused}"
    );
    assert!(
        recorded_cancellation(storage.as_ref(), started.id)
            .await
            .unwrap()
            .is_none(),
        "a cancellation that lost its claim records no request"
    );

    let settled = storage
        .get_workflow_run(started.id)
        .await
        .expect("read run")
        .expect("run");
    assert_eq!(
        settled.state, "completed",
        "a losing cancellation never overwrites the winner's outcome"
    );
    let Json(detail) = get_run(State(state.clone()), Path(started.id))
        .await
        .expect("run detail");
    assert!(matches!(
        detail.holds[0].state,
        WorkflowRunHoldState::Answered
    ));
    assert!(
        detail
            .journal
            .iter()
            .all(|entry| !matches!(entry.status, WorkflowJournalEntryStatus::CutShort)),
        "a losing cancellation cuts nothing short of the run it did not claim"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn run_accounts_api_cancellation_retains_source_and_time() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let session = storage
        .create_session(swage_storage::fixtures::new_session(topic.id))
        .await
        .expect("session");
    let opened = Arc::new(Notify::new());
    let state = AppState::for_test(
        storage.clone(),
        storage.clone(),
        Arc::new(GatedRoundProvider {
            round_opened: opened.clone(),
            release: Arc::new(Notify::new()),
        }),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source: "return await agent('wait', {maxAttempts: 1});".into(),
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("launch");
    opened.notified().await;
    let before = chrono::Utc::now();
    cancel_run(
        State(state.clone()),
        crate::config_change::RouteCaller::default(),
        Path(started.id),
    )
    .await
    .expect("API cancellation");
    wait_for_terminal(&state, started.id).await;
    let result = crate::tool::workflow_run_account::account_for_run(&state, session.id, started.id)
        .await
        .expect("read account");
    assert_eq!(result["account"]["cancellation"]["source"], "API request");
    let requested = chrono::DateTime::parse_from_rfc3339(
        result["account"]["cancellation"]["requested_at"]
            .as_str()
            .expect("request time"),
    )
    .expect("timestamp");
    assert!(requested >= before && requested <= chrono::Utc::now());
}

async fn workflow_audit_kinds(storage: &SqliteStorage, run_id: uuid::Uuid) -> Vec<String> {
    use swage_storage::AuditStore;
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

/// An interrupted run is owed a resume, and a Stop before it comes ends the
/// run in its record: its script never runs again.
#[tokio::test(flavor = "multi_thread")]
async fn stopping_an_interrupted_run_ends_it_without_a_replay() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.unwrap();
    let (state, _) = scripted_state(&storage, vec![]);
    let source = "log('replayed'); return 'replayed';";
    let run = storage
        .create_workflow_run(NewWorkflowRun {
            source: Some(source.into()),
            source_hash: source_hash(source),
            ..swage_storage::fixtures::new_workflow_run(topic.id)
        })
        .await
        .unwrap();
    storage
        .update_workflow_run_state(run.id, "interrupted", None, None, None)
        .await
        .unwrap();
    let Json(stopped) = cancel_run(
        State(state.clone()),
        crate::config_change::RouteCaller::default(),
        Path(run.id),
    )
    .await
    .expect("an interrupted run accepts Stop");
    assert!(matches!(stopped.state, WorkflowRunState::Cancelled));
    let account = terminal_account_of(&storage, run.id).await;
    assert_eq!(account.ending, WorkflowRunEnding::Cancelled);
    assert_eq!(
        account.cancellation.map(|cancellation| cancellation.source),
        Some("API request".into())
    );
    let kinds = workflow_audit_kinds(&storage, run.id).await;
    assert!(kinds.contains(&"cancellation_requested".to_string()));
    assert!(kinds.contains(&"cancelled".to_string()));
    assert_eq!(
        crate::workflow::resumption::resume_owed_workflow_runs(&state).await,
        0
    );
    assert!(
        !storage
            .list_workflow_journal(run.id)
            .await
            .unwrap()
            .iter()
            .any(|entry| entry.kind == "log"),
        "the stopped run's script never ran again"
    );
}

/// A Stop an agent asks for through its granted tool is recorded as that
/// agent's, in the session it asked from, where a person's says it came
/// from a client.
#[tokio::test(flavor = "multi_thread")]
async fn an_agents_stop_is_recorded_against_its_session() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.unwrap();
    let (state, _) = scripted_state(&storage, vec![]);
    let source = "return 'unused';";
    let run = storage
        .create_workflow_run(NewWorkflowRun {
            source: Some(source.into()),
            source_hash: source_hash(source),
            ..swage_storage::fixtures::new_workflow_run(topic.id)
        })
        .await
        .unwrap();
    storage
        .update_workflow_run_state(run.id, "interrupted", None, None, None)
        .await
        .unwrap();
    let session_id = uuid::Uuid::new_v4();
    let caller = crate::config_change::AgentCaller {
        tool: "workflow",
        session_id,
        agent_id: "gateway".into(),
        turn_id: None,
        access: None,
        reply_control: None,
    };
    cancel_run(State(state.clone()), caller.into(), Path(run.id))
        .await
        .expect("an interrupted run accepts Stop");

    let cancellation = terminal_account_of(&storage, run.id)
        .await
        .cancellation
        .expect("the Stop is recorded");
    assert_eq!(cancellation.source, "agent request");
    assert_eq!(cancellation.actor.as_deref(), Some("gateway"));
    let found = state
        .storage
        .list_audit_events_filtered(swage_storage::AuditEventFilter {
            involving_session: Some(session_id),
            limit: 10,
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(
        found
            .iter()
            .any(|event| event.event_kind == "cancellation_requested"
                && event.metadata["agent_id"] == "gateway"),
        "the Stop is found from the agent's conversation: {found:?}"
    );
    assert_eq!(cancellation.session_id, Some(session_id));
}

/// A run a Stop was accepted for whose ending was never written — the write
/// failed, or the gateway stopped first — is ended as cancelled by the next
/// wake pass and never replayed.
#[tokio::test(flavor = "multi_thread")]
async fn the_wake_pass_ends_a_stopped_run_whose_ending_was_not_written() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.unwrap();
    let (state, _) = scripted_state(&storage, vec![]);
    let source = "log('replayed'); return 'replayed';";
    let run = storage
        .create_workflow_run(NewWorkflowRun {
            source: Some(source.into()),
            source_hash: source_hash(source),
            ..swage_storage::fixtures::new_workflow_run(topic.id)
        })
        .await
        .unwrap();
    let cancellation = swage_protocol::client::workflow::WorkflowRunCancellation {
        source: "API request".into(),
        session_id: None,
        actor: None,
        requested_at: chrono::Utc::now(),
    };
    super::record_cancellation_request(storage.as_ref(), run.id, None, &cancellation)
        .await
        .unwrap();
    storage
        .update_workflow_run_state(run.id, "interrupted", None, None, Some("write failed"))
        .await
        .unwrap();

    crate::workflow::resumption::resume_owed_workflow_runs(&state).await;

    let ended = storage.get_workflow_run(run.id).await.unwrap().unwrap();
    assert_eq!(ended.state, "cancelled");
    assert_eq!(ended.final_output, None);
    let account = terminal_account_of(&storage, run.id).await;
    assert_eq!(account.ending, WorkflowRunEnding::Cancelled);
    assert_eq!(
        account.cancellation.map(|cancellation| cancellation.source),
        Some("API request".into())
    );
    assert!(
        !storage
            .list_workflow_journal(run.id)
            .await
            .unwrap()
            .iter()
            .any(|entry| entry.kind == "log"),
        "the stopped run's script never ran again"
    );
    assert!(
        storage
            .list_workflow_journal(run.id)
            .await
            .unwrap()
            .iter()
            .any(|entry| entry.kind == "terminal_budget" && entry.status == "completed"),
        "the ending carries its last budget reading"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn parked_cancellation_keeps_its_terminal_reading_when_the_caller_drops() {
    use crate::workflow::staged_pauses::PAUSE_AFTER_PARKED_CANCELLATION;

    let (state, storage) = crate::workflow::test_support::workflow_test_state();
    let topic = storage.general_scope().await.expect("topic");
    let source = format!(
        "return await wait({{ timerMs: {} }});",
        PARK_TIMER_THRESHOLD_MS + 1,
    );
    let Json(run) = start_inline_run(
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
    wait_for_run_state(&storage, run.id, "parked").await;
    wait_for_active_workflow_run_release(&state, run.id).await;
    let pause = workflow_pause_test_hook::install(PAUSE_AFTER_PARKED_CANCELLATION, run.id);
    let cancellation = tokio::spawn(cancel_run(
        State(state.clone()),
        crate::config_change::RouteCaller::default(),
        Path(run.id),
    ));
    tokio::time::timeout(std::time::Duration::from_secs(10), pause.entered.acquire())
        .await
        .expect("parked cancellation committed")
        .unwrap()
        .forget();
    cancellation.abort();
    assert!(cancellation.await.unwrap_err().is_cancelled());

    // The ending, its account, its reading and the audit events of who
    // stopped the run and how it ended were committed together.
    let kinds = workflow_audit_kinds(&storage, run.id).await;
    assert!(kinds.contains(&"cancellation_requested".to_string()));
    assert!(kinds.contains(&"cancelled".to_string()));
    pause.release.add_permits(1);

    let cancelled = storage.get_workflow_run(run.id).await.unwrap().unwrap();
    assert_eq!(cancelled.state, "cancelled");
    assert!(cancelled.terminal_account.is_some());
    let journal = storage.list_workflow_journal(run.id).await.unwrap();
    let terminal = journal
        .iter()
        .find(|entry| entry.kind == "terminal_budget")
        .unwrap();
    assert_eq!(terminal.status, "completed");
    assert_eq!(terminal.result.as_ref().unwrap()["spent"], 0);
}

/// A Stop that was recorded is answered as one and told of, in the open
/// views and in the conversation that started the run, though the run cannot
/// be read back just after.
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_is_told_of_though_the_run_cannot_be_read_back() {
    use swage_storage::{MessageStore, NewThread, NewTurn, ThreadStore, TurnState, TurnStore};
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.unwrap();
    let (state, _) = scripted_state(&storage, vec![]);
    let session = storage
        .create_session(swage_storage::fixtures::new_session(topic.id))
        .await
        .unwrap();
    let thread = ThreadStore::create(
        storage.as_ref(),
        NewThread {
            session_id: session.id,
            agent_id: session.agent_id.clone(),
        },
    )
    .await
    .unwrap();
    let turn = storage
        .create_turn(NewTurn {
            thread_id: thread.id,
            agent_id: session.agent_id.clone(),
            state: TurnState::Processing,
            user_input: Some("Compare the reports".into()),
            parent_turn_id: None,
        })
        .await
        .unwrap();
    storage
        .update_turn_state(turn.id, TurnState::Completed)
        .await
        .unwrap();
    let run = storage
        .create_workflow_run_for_turn(
            NewWorkflowRun {
                dispatching_session_id: Some(session.id),
                ..swage_storage::fixtures::new_workflow_run(topic.id)
            },
            Some(turn.id),
        )
        .await
        .unwrap()
        .id;
    storage
        .update_workflow_run_state(run, "interrupted", None, None, None)
        .await
        .unwrap();
    storage
        .with_conn(|conn| {
            conn.execute_batch(
                "CREATE TRIGGER unreadable AFTER UPDATE OF state ON workflow_runs
                 WHEN NEW.state='cancelled'
                 BEGIN UPDATE workflow_runs SET args_json='{' WHERE id=NEW.id; END;",
            )
        })
        .await
        .unwrap();
    let mut events = state.broadcast.subscribe();

    let Json(stopped) = cancel_run(
        State(state.clone()),
        crate::config_change::RouteCaller::default(),
        Path(run),
    )
    .await
    .expect("the Stop was recorded");
    assert!(matches!(stopped.state, WorkflowRunState::Cancelled));
    assert!(
        std::iter::from_fn(|| events.try_recv().ok()).any(|event| matches!(
            event,
            ServerEvent::WorkflowRunUpdated { run_id } if run_id == run
        )),
        "open views are told"
    );

    storage
        .with_conn(|conn| conn.execute_batch("UPDATE workflow_runs SET args_json='null';"))
        .await
        .unwrap();
    crate::turn::retry_workflow_notices(&state).await;
    let messages = storage.list_messages_by_thread(thread.id).await.unwrap();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].workflow_run_id, Some(run));
}
