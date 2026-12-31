use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64};

use axum::extract::State;
use serde_json::Value;
use swage_protocol::client::workflow::{
    StartInlineWorkflowRunRequest, WorkflowBudget, WorkflowJournalEntryKind, WorkflowJournalResult,
    WorkflowRunState,
};
use swage_protocol::client::{question::LocationAccess, resource::Resource};
use swage_storage::{
    NewSession, NewWorkflowRun, NewWorkflowScript, NewWorkspaceAttachment, SessionStore,
    SqliteStorage, Storage, ToolCallStore, TopicStore, WorkflowJournalRecord, WorkflowStore,
    WorkspaceAttachmentStore,
};
use swage_tool::run_access::RunAccess;
use swage_workflow::ResolvedWorkerPlacement;
use tokio::sync::{Mutex, mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{
    provision_worker_command, reauthorise_recorded_worker_placement,
    resolve_agent_placement_command, runtime_worker_placement, worker_placement_directory,
};

use crate::error::{Json, Path};
use crate::state::AppState;
use crate::turn::{Limits, resolve_authorised_worker_directory};
use crate::workflow::cancellation::cancel_run;
use crate::workflow::command_loop::{PARK_TIMER_THRESHOLD_MS, run_host_commands};
use crate::workflow::engine_supervision::launch_existing_run;
use crate::workflow::host::HostCommand;
use crate::workflow::launcher::{GatewayWorkflowLauncher, WorkflowLauncher};
use crate::workflow::run_projection::get_run;
use crate::workflow::start::{source_hash, start_inline_run};
use crate::workflow::test_support::{
    PlacementWriteTool, PlacementWritingProvider, ScriptedRecordingProvider, grant_workspace,
    scripted_text_output, seed_git_repo, terminal_account_of, wait_for_run_state,
    wait_for_terminal, wait_for_workflow_thread_exit,
};

#[tokio::test(flavor = "multi_thread")]
async fn worktree_finish_failure_keeps_the_completed_workers_spend() {
    use crate::workflow::staged_pauses::{
        PAUSE_BEFORE_WORKER_WORKTREE_FINISH, workflow_pause_test_hook,
    };
    use crate::workflow::test_support::{fallback_test_state, scripted_text_output_with_usage};

    let fixture = tempfile::tempdir().unwrap();
    let repo = fixture.path().join("repo");
    seed_git_repo(&repo);
    let (state, storage, provider, topic_id) =
        fallback_test_state(vec![scripted_text_output_with_usage(
            "worker completed",
            4,
            3,
        )])
        .await;
    grant_workspace(storage.as_ref(), topic_id, &repo).await;
    let state = state.with_worktree_root(fixture.path().join("workers"));
    let pause = workflow_pause_test_hook::install(PAUSE_BEFORE_WORKER_WORKTREE_FINISH, topic_id);
    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic_id),
        Json(StartInlineWorkflowRunRequest {
            source: r#"
                try { await agent("work in checkout", {model: "pinned", cwd: args.repo, isolation: "worktree"}); }
                catch (error) { return {failure: error.message, budget: await budgetSnapshot()}; }
                throw new Error("expected worktree finish to fail");
            "#.into(),
            args: serde_json::json!({ "repo": repo }),
            budget: Some(WorkflowBudget { max_total_tokens: Some(100), ..Default::default() }),
        }),
    ).await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(10), pause.entered.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    let worktrees = state.worktree_host.list_owner(started.id).await;
    assert_eq!(worktrees.len(), 1);
    std::fs::remove_file(worktrees[0].path.join(".git")).unwrap();
    pause.release.add_permits(1);

    let run = wait_for_run_state(&storage, started.id, "completed").await;
    let output = run.final_output.unwrap();
    assert!(
        output["failure"]
            .as_str()
            .unwrap()
            .contains("not a git repository"),
        "{output}"
    );
    assert_eq!(output["budget"]["spent"], 7);
    assert_eq!(output["budget"]["usage_unavailable_calls"], 0);
    assert_eq!(provider.requests.lock().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn workflow_launched_by_a_placed_worker_keeps_its_exact_filesystem_authority() {
    let fixture = tempfile::tempdir().expect("workspace fixture");
    let workspace = fixture.path().join("workspace");
    let placed = workspace.join("placed");
    let sibling = workspace.join("sibling");
    std::fs::create_dir_all(&placed).expect("create placed directory");
    std::fs::create_dir_all(&sibling).expect("create sibling directory");

    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let workspace_id = grant_workspace(storage.as_ref(), topic.id, &placed).await;
    grant_workspace(storage.as_ref(), topic.id, &sibling).await;
    storage
        .create_workflow_script(NewWorkflowScript {
            topic_id: topic.id,
            name: "placed-launch".into(),
            description: String::new(),
            source: "return await agent('attempt sibling read', { maxAttempts: 1 });".into(),
            delivery_grant: None,
            captured_sources_grant: Default::default(),
            authoring_session_id: None,
            limits_handed_on: None,
            held_by: None,
        })
        .await
        .expect("store workflow");
    let authority_context_id = Uuid::new_v4();
    let placed = std::fs::canonicalize(&placed).expect("canonical placed directory");
    let session = storage
        .create_session(NewSession {
            metadata: Some(serde_json::json!({
                "worker_placement_cwd": placed.to_string_lossy(),
                "worker_placement_can_write": true,
                "worker_placement_authority_path": placed.to_string_lossy(),
                "worker_placement_authority_context_id": authority_context_id,
            })),
            active_workspace_attachment_id: Some(workspace_id),
            ..swage_storage::fixtures::new_session(topic.id)
        })
        .await
        .expect("placed session");
    let outputs = std::collections::VecDeque::from([scripted_text_output("work complete")]);
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(ScriptedRecordingProvider {
            outputs: std::sync::Mutex::new(outputs),
            requests: std::sync::Mutex::new(vec![]),
        }),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );

    let started = GatewayWorkflowLauncher::new(state.clone())
        .start_by_name(session.id, "placed-launch", Value::Null, None, false)
        .await
        .expect("start workflow from placed session");
    let run_id: Uuid = serde_json::from_value(started["id"].clone()).expect("run id");
    wait_for_terminal(&state, run_id).await;
    let run = storage
        .get_workflow_run(run_id)
        .await
        .expect("run query")
        .expect("run");
    assert_eq!(run.state, "completed", "run error: {:?}", run.error_message);
    let inherited = run
        .inherited_worker_placement
        .expect("durable inherited placement");
    assert_eq!(inherited.path, placed.to_string_lossy());
    let worker_session_id = storage
        .list_workflow_journal(run_id)
        .await
        .expect("journal")
        .into_iter()
        .find(|entry| entry.kind == "agent_call")
        .and_then(|entry| entry.result)
        .and_then(|result| result["session_id"].as_str().map(str::to_owned))
        .and_then(|id| Uuid::parse_str(&id).ok())
        .expect("worker session id");
    let worker_session = storage
        .get_session(worker_session_id)
        .await
        .expect("worker session query")
        .expect("worker session");
    assert_eq!(
        worker_session
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.get("worker_placement_cwd"))
            .and_then(Value::as_str),
        Some(placed.to_string_lossy().as_ref()),
        "the child session must carry the placed root so the shared turn path clears sibling attachments"
    );

    storage
        .delete_workspace_attachment(workspace_id)
        .await
        .expect("revoke workspace");
    let child_error = reauthorise_recorded_worker_placement(
        &state,
        topic.id,
        runtime_worker_placement(&inherited),
    )
    .await
    .expect_err("each later child start must re-authorise the durable placement");
    assert!(child_error.contains("permitted workspace roots"));
    let error = GatewayWorkflowLauncher::new(state)
        .start_by_name(session.id, "placed-launch", Value::Null, None, false)
        .await
        .expect_err("revoked placement must fail closed");
    assert!(error.contains("worker placement is no longer authorised"));
}

#[tokio::test(flavor = "multi_thread")]
async fn worktree_provisioning_journal_replays_lists_and_rejects_changed_arguments() {
    let fixture = tempfile::tempdir().expect("scratch fixture");
    let repo = fixture.path().join("repo");
    seed_git_repo(&repo);

    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let repo_grant = grant_workspace(storage.as_ref(), topic.id, &repo).await;
    let newly_allowed = fixture.path().join("newly-allowed");
    std::fs::create_dir(&newly_allowed).expect("newly allowed fixture");
    let run = storage
        .create_workflow_run(NewWorkflowRun {
            source_hash: source_hash("return null"),
            ..swage_storage::fixtures::new_workflow_run(topic.id)
        })
        .await
        .expect("run");
    let make_state = || {
        AppState::for_test(
            Arc::clone(&storage) as Arc<dyn Storage>,
            Arc::clone(&storage) as Arc<dyn TopicStore>,
            Arc::new(ScriptedRecordingProvider {
                outputs: std::sync::Mutex::new(Default::default()),
                requests: std::sync::Mutex::new(vec![]),
            }),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
        )
        .with_worktree_root(fixture.path().join("worker-worktrees"))
    };
    let state = make_state();
    let run_loop = |state: AppState, replay: Vec<WorkflowJournalRecord>| {
        let (tx, rx) = mpsc::unbounded_channel();
        let task = tokio::spawn(run_host_commands(
            state,
            run.id,
            topic.id,
            vec![],
            vec![],
            None,
            None,
            WorkflowBudget::default(),
            replay,
            Arc::new(AtomicU32::new(0)),
            Arc::default(),
            Arc::new(Mutex::new(std::collections::HashMap::new())),
            CancellationToken::new(),
            PARK_TIMER_THRESHOLD_MS,
            rx,
        ));
        (tx, task)
    };
    let (tx, task) = run_loop(state.clone(), vec![]);
    let (allowed_reply, allowed_receive) = oneshot::channel();
    tx.send(HostCommand::ResolveWorkerDirectory {
        cwd: repo.to_string_lossy().into_owned(),
        reply: allowed_reply,
    })
    .unwrap();
    let allowed = allowed_receive.await.unwrap().unwrap().unwrap();
    assert_eq!(allowed.path, repo.to_string_lossy());
    assert!(allowed.can_write);
    let (denied_reply, denied_receive) = oneshot::channel();
    tx.send(HostCommand::ResolveWorkerDirectory {
        cwd: newly_allowed.to_string_lossy().into_owned(),
        reply: denied_reply,
    })
    .unwrap();
    assert!(
        denied_receive
            .await
            .unwrap()
            .unwrap_err()
            .contains("outside the dispatching context's permitted workspace roots")
    );
    let (placement_reply, placement_receive) = oneshot::channel();
    tx.send(HostCommand::ProvisionWorker {
        cancellation: CancellationToken::new(),
        cwd: Some(repo.to_string_lossy().into_owned()),
        isolation: swage_protocol::client::workflow::WorkerIsolation::Worktree,
        reply: placement_reply,
    })
    .unwrap();
    let first_placement = placement_receive.await.unwrap().unwrap().unwrap();
    let first_path = first_placement.path;
    let (list_reply, list_receive) = oneshot::channel();
    tx.send(HostCommand::ListWorkerPlacements { reply: list_reply })
        .unwrap();
    assert_eq!(
        list_receive.await.unwrap().unwrap()["paths"],
        serde_json::json!([first_path])
    );
    drop(tx);
    task.await.unwrap();

    let replay = storage.list_workflow_journal(run.id).await.unwrap();
    assert_eq!(
        replay
            .iter()
            .map(|entry| entry.kind.as_str())
            .collect::<Vec<_>>(),
        [
            "worker_placement",
            "worker_placement",
            "worker_placement",
            "worker_placement"
        ]
    );
    assert_eq!(replay[2].request["cwd"], repo.to_string_lossy().as_ref());
    assert_eq!(replay[2].result.as_ref().unwrap()["path"], first_path);

    assert!(
        storage
            .delete_workspace_attachment(repo_grant)
            .await
            .expect("revoke repository grant")
    );
    grant_workspace(storage.as_ref(), topic.id, &newly_allowed).await;
    let replay_state = make_state();
    let (replay_tx, replay_task) = run_loop(replay_state.clone(), replay.clone());
    let (reply, receive) = oneshot::channel();
    replay_tx
        .send(HostCommand::ResolveWorkerDirectory {
            cwd: repo.to_string_lossy().into_owned(),
            reply,
        })
        .unwrap();
    assert!(
        receive
            .await
            .unwrap()
            .unwrap_err()
            .contains("outside the dispatching context's permitted workspace roots"),
        "a replayed directory resolution must re-authorise its recorded path"
    );
    let (reply, receive) = oneshot::channel();
    replay_tx
        .send(HostCommand::ResolveWorkerDirectory {
            cwd: newly_allowed.to_string_lossy().into_owned(),
            reply,
        })
        .unwrap();
    assert!(
        receive
            .await
            .unwrap()
            .unwrap_err()
            .contains("outside the dispatching context's permitted workspace roots"),
        "replay must return the journalled rejection after live policy changes"
    );
    let (reply, receive) = oneshot::channel();
    replay_tx
        .send(HostCommand::ProvisionWorker {
            cancellation: CancellationToken::new(),
            cwd: Some(repo.to_string_lossy().into_owned()),
            isolation: swage_protocol::client::workflow::WorkerIsolation::Worktree,
            reply,
        })
        .unwrap();
    assert!(
        receive
            .await
            .unwrap()
            .unwrap_err()
            .contains("outside the dispatching context's permitted workspace roots"),
        "a replayed worktree must not be restored after its repository grant is revoked"
    );
    let (reply, receive) = oneshot::channel();
    replay_tx
        .send(HostCommand::ListWorkerPlacements { reply })
        .unwrap();
    assert_eq!(
        receive.await.unwrap().unwrap()["paths"],
        serde_json::json!([first_path])
    );
    drop(replay_tx);
    replay_task.await.unwrap();
    assert_eq!(
        storage.list_workflow_journal(run.id).await.unwrap().len(),
        4,
        "replay must not add a worktree journal entry"
    );
    assert_eq!(replay_state.worktree_host.list_owner(run.id).await.len(), 0);
    replay_state.worktree_host.cleanup_owner(run.id).await;

    let (changed_tx, changed_task) = run_loop(make_state(), replay);
    let (reply, receive) = oneshot::channel();
    changed_tx
        .send(HostCommand::ResolveWorkerDirectory {
            cwd: newly_allowed.to_string_lossy().into_owned(),
            reply,
        })
        .unwrap();
    assert_eq!(
        receive.await.unwrap().unwrap_err(),
        "NondeterministicReplayError"
    );
    drop(changed_tx);
    changed_task.await.unwrap();
    storage
        .update_workflow_run_state(run.id, "failed", None, None, Some("replay failed"))
        .await
        .unwrap();
    state.worktree_host.shutdown(state.storage.as_ref()).await;
    assert!(
        !fixture
            .path()
            .join("worker-worktrees")
            .join(run.id.to_string())
            .exists()
    );
}

/// The topic has the repository, and the agent that started the run may not
/// read it: a worktree would be a copy of it to read.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_makes_a_worktree_only_of_what_whoever_started_it_may_read() {
    let fixture = tempfile::tempdir().expect("scratch fixture");
    let repo = fixture.path().join("repo");
    seed_git_repo(&repo);
    let repo = repo.canonicalize().unwrap();
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    grant_workspace(storage.as_ref(), topic.id, &repo).await;
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(ScriptedRecordingProvider {
            outputs: std::sync::Mutex::new(Default::default()),
            requests: std::sync::Mutex::new(vec![]),
        }),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    )
    .with_worktree_root(fixture.path().join("worker-worktrees"));

    let may_read = RunAccess {
        held: vec![Resource::folder(
            repo.to_str().unwrap(),
            LocationAccess::Read,
        )],
        ..RunAccess::default()
    };
    for (limits, made) in [(RunAccess::default(), false), (may_read, true)] {
        let run = storage
            .create_workflow_run(NewWorkflowRun {
                source_hash: source_hash("return null"),
                limits_handed_on: Limits::of(limits).stored(),
                ..swage_storage::fixtures::new_workflow_run(topic.id)
            })
            .await
            .expect("run");
        let placed = provision_worker_command(
            &state,
            run.id,
            topic.id,
            &[],
            0,
            None,
            Some(repo.to_string_lossy().into_owned()),
            swage_protocol::client::workflow::WorkerIsolation::Worktree,
            &CancellationToken::new(),
        )
        .await;
        assert_eq!(placed.is_ok(), made, "{placed:?}");
        let worktrees = state.worktree_host.list_owner(run.id).await;
        assert_eq!(worktrees.len(), usize::from(made));
        state.worktree_host.cleanup_owner(run.id).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn workflow_read_only_attachment_placement_stays_read_only() {
    let fixture = tempfile::tempdir().expect("scratch fixture");
    let attachment = fixture.path().join("read-only");
    std::fs::create_dir(&attachment).unwrap();
    std::fs::write(attachment.join("readable.txt"), "readable proof").unwrap();
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    storage
        .create_workspace_attachment(NewWorkspaceAttachment {
            topic_id: topic.id,
            label: "read-only placement".into(),
            path: attachment.to_string_lossy().into_owned(),
            permissions: vec!["read".into()],
            is_trusted: true,
        })
        .await
        .unwrap();
    let outputs = std::collections::VecDeque::from([
        vec![
            swage_core::StreamChunk::ToolUse {
                call_id: "read-placement".into(),
                name: "file_read".into(),
                arguments: serde_json::json!({"path": "readable.txt"}),
            },
            swage_core::StreamChunk::Done {
                finish_reason: None,
            },
        ],
        vec![
            swage_core::StreamChunk::ToolUse {
                call_id: "write-placement".into(),
                name: "file_write".into(),
                arguments: serde_json::json!({
                    "path": "blocked.txt",
                    "content": "must not be written",
                }),
            },
            swage_core::StreamChunk::Done {
                finish_reason: None,
            },
        ],
        scripted_text_output("read succeeded and write was refused"),
    ]);
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(ScriptedRecordingProvider {
            outputs: std::sync::Mutex::new(outputs),
            requests: std::sync::Mutex::new(vec![]),
        }),
        crate::test_support::sandboxed_turn_config(),
        crate::tool::ToolDispatcher::allow_all(vec![
            Arc::new(crate::test_support::SandboxedFileTool::new("file_read"))
                as Arc<dyn crate::tool::Tool>,
            Arc::new(crate::test_support::SandboxedFileTool::new("file_write"))
                as Arc<dyn crate::tool::Tool>,
        ]),
        None,
    )
    .with_worktree_root(fixture.path().join("worker-worktrees"))
    .with_test_sandbox();
    let cwd = serde_json::to_string(&attachment.to_string_lossy()).unwrap();
    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source: format!(
                r#"return await agent("exercise read-only placement", {{ cwd: {cwd}, maxAttempts: 1 }});"#
            ),
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start read-only placement workflow");
    wait_for_terminal(&state, started.id).await;
    let run = storage.get_workflow_run(started.id).await.unwrap().unwrap();
    assert_eq!(run.state, "completed", "run error: {:?}", run.error_message);
    let turn_id = storage
        .list_workflow_journal(started.id)
        .await
        .unwrap()
        .into_iter()
        .find(|entry| entry.kind == "agent_call")
        .and_then(|entry| entry.result)
        .and_then(|result| result["turn_id"].as_str().map(str::to_owned))
        .and_then(|id| Uuid::parse_str(&id).ok())
        .expect("workflow agent call turn id");
    let calls = storage.list_tool_calls_by_turn(turn_id).await.unwrap();
    assert_eq!(
        calls.len(),
        2,
        "read and write calls should both be audited"
    );
    assert_eq!(calls[0].tool, "file_read");
    assert_eq!(calls[0].status.as_deref(), Some("success"));
    assert!(
        calls[0]
            .result
            .as_deref()
            .is_some_and(|result| result.contains("readable proof")),
        "read should succeed inside the placed attachment: {calls:?}"
    );
    assert_eq!(calls[1].tool, "file_write");
    assert_eq!(calls[1].status.as_deref(), Some("error"));
    assert!(
        !attachment.join("blocked.txt").exists(),
        "read-only placement must reject the sandboxed write"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_workflow_workers_write_only_inside_their_own_worktrees() {
    Box::pin(assert_live_workflow_workers_write_only_inside_their_own_worktrees()).await;
}

async fn assert_live_workflow_workers_write_only_inside_their_own_worktrees() {
    let fixture = tempfile::tempdir().expect("scratch fixture");
    let repo = fixture.path().join("repo");
    seed_git_repo(&repo);

    let base_commit = String::from_utf8(
        std::process::Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["rev-parse", "HEAD"])
            .output()
            .expect("read repository base")
            .stdout,
    )
    .expect("base commit is UTF-8")
    .trim()
    .to_string();
    let storage = Arc::new(SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    grant_workspace(storage.as_ref(), topic.id, &repo).await;
    let placement_tool = Arc::new(PlacementWriteTool::default());
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(PlacementWritingProvider::default()),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![
            Arc::clone(&placement_tool) as Arc<dyn crate::tool::Tool>
        ]),
        None,
    )
    .with_worktree_root(fixture.path().join("worker-worktrees"));
    let cwd = serde_json::to_string(&repo.to_string_lossy()).unwrap();
    let source = format!(
        r#"
        const first = agentStart("write first-marker", {{ cwd: {cwd}, isolation: "worktree", maxAttempts: 1 }});
        const second = agentStart("write second-marker", {{ cwd: {cwd}, isolation: "worktree", maxAttempts: 1 }});
        const unchanged = agentStart("leave worktree unchanged", {{ cwd: {cwd}, isolation: "worktree", maxAttempts: 1 }});
        await Promise.all([first.result, second.result, unchanged.result]);
        return {{ first: first.workingDirectory, second: second.workingDirectory, unchanged: unchanged.workingDirectory }};
    "#
    );
    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source,
            args: Value::Null,
            budget: Some(WorkflowBudget {
                max_concurrent_agent_calls: Some(3),
                ..WorkflowBudget::default()
            }),
        }),
    )
    .await
    .expect("start live placement run");
    wait_for_terminal(&state, started.id).await;
    let run = storage.get_workflow_run(started.id).await.unwrap().unwrap();
    assert_eq!(run.state, "completed", "run error: {:?}", run.error_message);
    let journal = storage.list_workflow_journal(started.id).await.unwrap();
    let detail = get_run(State(state.clone()), Path(started.id))
        .await
        .expect("project completed worker calls")
        .0;
    let projected_first = detail
        .journal
        .iter()
        .find(|entry| {
            entry.kind == WorkflowJournalEntryKind::AgentCall
                && entry.request["prompt"] == "write first-marker"
        })
        .and_then(|entry| entry.result.as_ref())
        .expect("the completed worker result survives its typed projection");
    assert!(matches!(
        projected_first,
        WorkflowJournalResult::AgentCall {
            output,
            worktree: Some(_),
            ..
        } if output == "written"
    ));
    let paths = journal
        .iter()
        .filter(|entry| entry.kind == "worker_placement")
        .filter_map(|entry| entry.result.as_ref()?.get("path")?.as_str())
        .map(std::path::PathBuf::from)
        .collect::<Vec<_>>();
    assert_eq!(paths.len(), 3);
    let agent_call_results = journal
        .iter()
        .filter(|entry| entry.kind == "agent_call")
        .map(|entry| {
            assert_eq!(
                entry.request["cwd"],
                repo.to_string_lossy().as_ref(),
                "the journal retains the caller's requested directory"
            );
            entry
                .result
                .as_ref()
                .and_then(|result| result["working_directory"].as_str())
                .map(std::path::PathBuf::from)
                .expect("completed worker call records its host-resolved directory")
        })
        .collect::<Vec<_>>();
    assert_eq!(agent_call_results.len(), 3);
    assert!(
        agent_call_results.iter().all(|path| paths.contains(path)),
        "each call result must report one of this run's provisioned paths"
    );
    assert_ne!(
        agent_call_results[0], agent_call_results[1],
        "parallel isolated siblings expose independently verifiable directories"
    );
    {
        let writes = placement_tool.writes.lock().expect("placement writes");
        assert_eq!(writes.len(), 2);
        assert!(
            writes
                .iter()
                .any(|(file, path)| file == "first-marker" && paths.contains(path))
        );
        assert!(
            writes
                .iter()
                .any(|(file, path)| file == "second-marker" && paths.contains(path))
        );
        assert_ne!(
            writes[0].1, writes[1].1,
            "workers must use distinct tool roots"
        );
    }
    assert!(!repo.join("first-marker").exists() && !repo.join("second-marker").exists());
    let path_for = |prompt: &str| {
        journal
            .iter()
            .find(|entry| entry.kind == "agent_call" && entry.request["prompt"] == prompt)
            .and_then(|entry| entry.result.as_ref())
            .and_then(|result| result["working_directory"].as_str())
            .map(std::path::PathBuf::from)
            .expect("worker call records its host-resolved directory")
    };
    let completion_for = |prompt: &str| {
        journal
            .iter()
            .find(|entry| entry.kind == "agent_call" && entry.request["prompt"] == prompt)
            .and_then(|entry| entry.result.as_ref())
            .and_then(|result| result.get("worktree"))
            .cloned()
            .map(serde_json::from_value::<swage_workflow::WorktreeCompletion>)
            .transpose()
            .expect("worktree completion record is well formed")
            .expect("isolated worker call persists its worktree completion")
    };
    let first_path = path_for("write first-marker");
    let second_path = path_for("write second-marker");
    let unchanged_path = path_for("leave worktree unchanged");
    for prompt in ["write first-marker", "write second-marker"] {
        let completion = completion_for(prompt);
        assert_eq!(completion.base_commit, base_commit);
        assert_eq!(completion.tip_commit, base_commit);
        assert!(completion.changed);
        assert!(!completion.removed);
    }
    let unchanged_completion = completion_for("leave worktree unchanged");
    assert_eq!(unchanged_completion.base_commit, base_commit);
    assert_eq!(unchanged_completion.tip_commit, base_commit);
    assert!(!unchanged_completion.changed);
    assert!(unchanged_completion.removed);
    assert!(
        first_path.join("first-marker").exists(),
        "the first marker remains inside its changed worktree"
    );
    assert!(
        second_path.join("second-marker").exists(),
        "the second marker remains inside its changed worktree"
    );
    let completed_run_root = fixture
        .path()
        .join("worker-worktrees")
        .join(started.id.to_string());
    for _ in 0..20 {
        if !unchanged_path.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert!(
        !unchanged_path.exists(),
        "the unchanged worktree must be removed after its async cleanup: {unchanged_path:?}"
    );
    assert!(
        first_path.exists() && second_path.exists(),
        "changed worktrees remain available as completion evidence: {first_path:?}, {second_path:?}"
    );
    assert!(
        completed_run_root.exists(),
        "retained worktrees keep their per-run directory"
    );

    let failed_source = format!(
        r#"
        await agent("write retained marker", {{ cwd: {cwd}, isolation: "worktree", maxAttempts: 1 }});
        throw new Error("retain failed run for inspection");
    "#
    );
    let Json(failed) = start_inline_run(
        State(state.clone()),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source: failed_source,
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start failed placement run");
    wait_for_terminal(&state, failed.id).await;
    let failed_record = storage.get_workflow_run(failed.id).await.unwrap().unwrap();
    assert_eq!(failed_record.state, "failed");
    let retained_path = storage
        .list_workflow_journal(failed.id)
        .await
        .unwrap()
        .into_iter()
        .find_map(|entry| {
            (entry.kind == "worker_placement")
                .then(|| entry.result?["path"].as_str().map(std::path::PathBuf::from))?
        })
        .expect("failed run should retain its worktree path");
    assert!(
        retained_path.join("retained-marker").exists(),
        "the failed run keeps its changed worker worktree"
    );
    let failed_account = terminal_account_of(&storage, failed.id).await;
    assert_eq!(
        failed_account.workers.done[0].placement.as_deref(),
        Some(retained_path.to_string_lossy().as_ref())
    );
    assert!(
        failed_account.workers.done[0]
            .worktree
            .as_ref()
            .is_some_and(|completion| completion.changed && !completion.removed)
    );
    assert_eq!(
        failed_account
            .partial_results
            .as_ref()
            .expect("a run that never returned offers its completed work")
            .results[0]
            .placement
            .as_deref(),
        Some(retained_path.to_string_lossy().as_ref())
    );

    let cancelled_source = format!(
        r#"
        await agent("prepare cancelled run", {{ cwd: {cwd}, isolation: "worktree", maxAttempts: 1 }});
        return await wait({{ timerMs: 120000 }});
    "#
    );
    let Json(cancelled) = start_inline_run(
        State(state.clone()),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source: cancelled_source,
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start cancellable placement run");
    wait_for_run_state(&storage, cancelled.id, "parked").await;
    wait_for_workflow_thread_exit(cancelled.id).await;
    let cancelled_path = storage
        .list_workflow_journal(cancelled.id)
        .await
        .unwrap()
        .into_iter()
        .find_map(|entry| {
            (entry.kind == "worker_placement")
                .then(|| entry.result?["path"].as_str().map(std::path::PathBuf::from))?
        })
        .expect("cancelled run should have a worktree path");
    let Json(cancelled_record) = cancel_run(
        State(state.clone()),
        crate::config_change::RouteCaller::default(),
        Path(cancelled.id),
    )
    .await
    .expect("cancel parked placement run");
    assert_eq!(cancelled_record.state, WorkflowRunState::Cancelled);
    assert!(
        !cancelled_path.exists(),
        "a terminal cancelled run reclaims its completed worker worktree"
    );
    let cancelled_account = terminal_account_of(&storage, cancelled.id).await;
    assert!(cancelled_account.workers.done[0].placement.is_none());
    assert!(
        cancelled_account.workers.done[0]
            .worktree
            .as_ref()
            .is_some_and(|completion| !completion.changed && completion.removed)
    );

    // A worktree no account names is still the gateway's to reclaim; this
    // one stands in for the ordinary case shutdown exists for.
    let unclaimed_owner = Uuid::new_v4();
    let unclaimed_path = state
        .worktree_host
        .provision(unclaimed_owner, 0, &repo)
        .await
        .expect("provision a worktree no account names");
    assert!(unclaimed_path.path.exists());

    state.worktree_host.shutdown(state.storage.as_ref()).await;
    assert!(
        !unclaimed_path.path.exists(),
        "shutdown must still reclaim a worktree no terminal account names"
    );
    assert!(
        retained_path.join("retained-marker").exists() && !cancelled_path.exists(),
        "shutdown keeps the changed placement named by the failed run's account"
    );

    // Nor may the next gateway's reclaim sweep take them. It starts with
    // an empty map, so the claim has to be readable from the disk.
    let leftover_owner = Uuid::new_v4();
    let leftover_path = state
        .worktree_host
        .provision(leftover_owner, 0, &repo)
        .await
        .expect("provision a crash-stranded worktree");
    let restarted = crate::worktree::WorktreeHost::new(crate::worktree::WorktreeConfig {
        root: fixture.path().join("worker-worktrees"),
    });
    restarted
        .recover(&crate::worktree::WorktreeRecoveryClaims::default())
        .await
        .expect("startup worktree recovery");
    assert!(
        !leftover_path.path.exists(),
        "startup recovery must still reclaim a crash-stranded worktree no account names"
    );
    assert!(
        retained_path.join("retained-marker").exists() && !cancelled_path.exists(),
        "startup recovery honours the failed run account's durable placement claim"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn parallel_cwd_placement_replays_in_dispatch_order() {
    let fixture = tempfile::tempdir().expect("scratch fixture");
    let workspace = fixture.path().join("workspace");
    let first_cwd = workspace.join("first");
    let second_cwd = workspace.join("second");
    std::fs::create_dir_all(&first_cwd).unwrap();
    std::fs::create_dir_all(&second_cwd).unwrap();
    let storage = Arc::new(SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    grant_workspace(storage.as_ref(), topic.id, &workspace).await;
    let provider = Arc::new(ScriptedRecordingProvider {
        outputs: std::sync::Mutex::new(std::collections::VecDeque::from([
            scripted_text_output("first result"),
            scripted_text_output("second result"),
        ])),
        requests: std::sync::Mutex::new(Vec::new()),
    });
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::clone(&provider) as Arc<dyn swage_provider::LlmProvider>,
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    )
    .with_worktree_root(fixture.path().join("worker-worktrees"));
    let first_json = serde_json::to_string(&first_cwd.to_string_lossy()).unwrap();
    let second_json = serde_json::to_string(&second_cwd.to_string_lossy()).unwrap();
    let source = format!(
        r#"
        return await Promise.all([
            agent("first placed call", {{ cwd: {first_json}, maxAttempts: 1 }}),
            agent("second placed call", {{ cwd: {second_json}, maxAttempts: 1 }})
        ]);
    "#
    );
    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source: source.clone(),
            args: Value::Null,
            budget: Some(WorkflowBudget {
                max_concurrent_agent_calls: Some(2),
                ..WorkflowBudget::default()
            }),
        }),
    )
    .await
    .expect("start parallel cwd run");
    wait_for_terminal(&state, started.id).await;
    let first_record = storage.get_workflow_run(started.id).await.unwrap().unwrap();
    assert_eq!(
        first_record.state, "completed",
        "{:?}",
        first_record.error_message
    );
    let first_journal = storage.list_workflow_journal(started.id).await.unwrap();
    assert_eq!(
        first_journal
            .iter()
            .filter(|entry| entry.kind == "agent_call")
            .map(|entry| entry.request["prompt"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["first placed call", "second placed call"]
    );

    storage
        .update_workflow_run_state(started.id, "running", None, None, None)
        .await
        .unwrap();
    let replay_record = storage.get_workflow_run(started.id).await.unwrap().unwrap();
    launch_existing_run(state.clone(), replay_record, source, None)
        .await
        .expect("relaunch placed parallel run");
    wait_for_terminal(&state, started.id).await;
    let replayed = storage.get_workflow_run(started.id).await.unwrap().unwrap();
    assert_eq!(replayed.state, "completed", "{:?}", replayed.error_message);
    let replay_journal = storage.list_workflow_journal(started.id).await.unwrap();
    assert_eq!(
        replay_journal
            .iter()
            .map(|entry| (entry.id, entry.seq, entry.kind.clone()))
            .collect::<Vec<_>>(),
        first_journal
            .iter()
            .map(|entry| (entry.id, entry.seq, entry.kind.clone()))
            .collect::<Vec<_>>(),
        "parallel replay must consume the original entries without reordering or appending"
    );
    assert_eq!(
        provider.requests.lock().unwrap().len(),
        2,
        "completed replay must not invoke either worker again"
    );
}

/// A run a placed worker started places its own workers in the directory it
/// inherited, by any of the ways a call can name one. A link that has replaced
/// that directory, or the one it was authorised by, places nobody where it
/// leads, though the attached folder they were given under still stands.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_run_places_no_worker_where_a_link_took_its_inherited_directory() {
    let fixture = tempfile::tempdir().expect("workspace fixture");
    let root = fixture.path().canonicalize().unwrap();
    let (project, private) = (root.join("project"), root.join("private"));
    let part = project.join("part");
    std::fs::create_dir_all(&part).unwrap();
    std::fs::create_dir(&private).unwrap();
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    grant_workspace(storage.as_ref(), topic.id, &project).await;
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(ScriptedRecordingProvider {
            outputs: std::sync::Mutex::new(Default::default()),
            requests: std::sync::Mutex::new(vec![]),
        }),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let inherited = |path: &std::path::Path, authority: &std::path::Path| ResolvedWorkerPlacement {
        path: path.to_string_lossy().into_owned(),
        can_write: true,
        authority_path: authority.to_string_lossy().into_owned(),
        authority_context_id: Uuid::new_v4(),
        worktree_seq: None,
        worktree_base_commit: None,
    };
    let cwd = part.to_string_lossy().into_owned();
    let place = async |placement: &ResolvedWorkerPlacement, call: Value| {
        resolve_agent_placement_command(
            &state,
            Uuid::new_v4(),
            topic.id,
            &[],
            &AtomicU64::new(0),
            Some(placement),
            &serde_json::from_value(call).expect("a call"),
            &CancellationToken::new(),
        )
        .await
    };
    let plain = serde_json::json!({"prompt": "work", "max_attempts": 1});
    let placed = place(&inherited(&part, &project), plain.clone())
        .await
        .expect("the directory the run was given")
        .expect("a placement");
    assert_eq!((placed.path, placed.can_write), (cwd.clone(), true));

    std::fs::rename(&part, project.join("aside")).unwrap();
    std::os::unix::fs::symlink(&private, &part).unwrap();
    for (placement, call) in [
        (inherited(&part, &project), plain.clone()),
        (
            inherited(&part, &project),
            serde_json::json!({"prompt": "work", "max_attempts": 1, "cwd": cwd}),
        ),
        (
            inherited(&part, &project),
            serde_json::json!({"prompt": "work", "max_attempts": 1, "cwd": cwd, "isolation": "worktree"}),
        ),
        (inherited(&project, &part), plain),
    ] {
        let error = place(&placement, call.clone())
            .await
            .expect_err("nobody gave the run that place");
        assert!(error.contains("now leads to"), "{call}: {error}");
    }

    // The resolution every placement comes to follows no such link either.
    let error = resolve_authorised_worker_directory(
        &state,
        topic.id,
        Uuid::new_v4(),
        None,
        None,
        Some(&worker_placement_directory(&inherited(&part, &project))),
        &cwd,
    )
    .await
    .expect_err("the link leads out of the placement");
    assert!(error.contains("placed workspace root"), "{error}");
}

#[tokio::test(flavor = "multi_thread")]
async fn stop_during_checkout_ends_the_hook_and_settles_the_placement() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = tempfile::tempdir().unwrap();
    let repo = fixture.path().join("repo");
    seed_git_repo(&repo);
    let hook = repo.join(".git/hooks/post-checkout");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    std::fs::write(&hook, "#!/bin/sh\ntouch checkout-started\nexec sleep 90\n").unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    let root = fixture.path().join("worker-worktrees");
    let (state, storage) = crate::workflow::test_support::workflow_test_state();
    let state = state.with_worktree_root(&root);
    let topic = storage.general_scope().await.unwrap();
    grant_workspace(&storage, topic.id, &repo).await;
    let run = storage
        .create_workflow_run(swage_storage::fixtures::new_workflow_run(topic.id))
        .await
        .unwrap();
    let stop = CancellationToken::new();
    let checkout = root.join(run.id.to_string()).join("worker-0");
    let place = |seq| {
        provision_worker_command(
            &state,
            run.id,
            topic.id,
            &[],
            seq,
            None,
            Some(repo.to_string_lossy().into_owned()),
            swage_protocol::client::workflow::WorkerIsolation::Worktree,
            &stop,
        )
    };
    let interrupt = async {
        while !checkout.join("checkout-started").exists() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        stop.cancel();
    };
    let (result, ()) = tokio::time::timeout(crate::test_support::HANG_BOUND, async {
        tokio::join!(place(0), interrupt)
    })
    .await
    .expect("checkout ends at Stop");
    assert!(result.is_err());
    assert!(!checkout.exists());
    let journal = storage.list_workflow_journal(run.id).await.unwrap();
    assert_eq!(journal.len(), 1);
    assert_eq!(journal[0].status, "failed");
    assert!(place(1).await.is_err());
    assert_eq!(
        storage.list_workflow_journal(run.id).await.unwrap().len(),
        1
    );
    assert!(state.worktree_host.list_owner(run.id).await.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelling_a_run_during_worker_checkout_stops_git_before_dispatch() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = tempfile::tempdir().unwrap();
    let repo = fixture.path().join("repo");
    seed_git_repo(&repo);
    let hook = repo.join(".git/hooks/post-checkout");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    std::fs::write(&hook, "#!/bin/sh\ntouch checkout-started\nexec sleep 15\n").unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    let root = fixture.path().join("workers");
    let (state, storage, provider, topic) =
        crate::workflow::test_support::fallback_test_state(vec![]).await;
    grant_workspace(&storage, topic, &repo).await;
    let state = state.with_worktree_root(&root);
    let Json(run) = start_inline_run(
        State(state.clone()),
        Path(topic),
        Json(StartInlineWorkflowRunRequest {
            source:
                r#"await agent("work", {model:"pinned", cwd:args.repo, isolation:"worktree"});"#
                    .into(),
            args: serde_json::json!({ "repo": repo }),
            budget: None,
        }),
    )
    .await
    .unwrap();
    let checkout = root.join(run.id.to_string()).join("worker-0");
    tokio::time::timeout(crate::test_support::HANG_BOUND, async {
        while !checkout.join("checkout-started").exists() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("Git reached the hook");
    tokio::time::timeout(std::time::Duration::from_secs(8), async {
        cancel_run(State(state.clone()), Default::default(), Path(run.id))
            .await
            .unwrap();
        wait_for_run_state(&storage, run.id, "cancelled").await;
    })
    .await
    .expect("Stop ends the checkout without waiting for Git");
    assert!(provider.requests.lock().unwrap().is_empty());
    assert!(!checkout.exists());
    let journal = storage.list_workflow_journal(run.id).await.unwrap();
    let placement = journal
        .iter()
        .find(|row| row.kind == "worker_placement")
        .unwrap();
    assert_eq!(placement.status, "failed");
    assert!(!journal.iter().any(|row| row.kind == "agent_call"));
}

#[tokio::test(flavor = "multi_thread")]
async fn finished_workers_keep_their_results_when_the_script_returns_after_restart() {
    use crate::workflow::staged_pauses::{
        PAUSE_BEFORE_WORKER_WORKTREE_FINISH,
        workflow_cleanup_test_hook::{Point, install_at},
        workflow_pause_test_hook,
    };
    use swage_protocol::client::workflow::PostWorkflowRunEventRequest;

    let fixture = tempfile::tempdir().unwrap();
    let repo = fixture.path().join("repo");
    seed_git_repo(&repo);
    let storage = Arc::new(SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap().id;
    grant_workspace(&storage, topic, &repo).await;
    let tool = Arc::new(PlacementWriteTool::default());
    let gateway = || {
        AppState::for_test(
            storage.clone(),
            storage.clone(),
            Arc::new(PlacementWritingProvider::default()),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(
                vec![tool.clone() as Arc<dyn crate::tool::Tool>],
            ),
            None,
        )
        .with_worktree_root(fixture.path().join("workers"))
    };
    let state = gateway();
    let finish = workflow_pause_test_hook::install(PAUSE_BEFORE_WORKER_WORKTREE_FINISH, topic);
    let Json(run) = start_inline_run(
        State(state.clone()),
        Path(topic),
        Json(StartInlineWorkflowRunRequest {
            source: r#"
                const options = { cwd: args.repo, isolation: "worktree" };
                await agent("write first-marker", options);
                await agent("write second-marker", options);
                await agent("leave worktree unchanged", options);
                await awaitEvent({ kinds: ["operator.continue"] });
                return "finished";
            "#
            .into(),
            args: serde_json::json!({"repo":repo}),
            budget: None,
        }),
    )
    .await
    .unwrap();
    // Commit the first worker's edit before it finishes. Its status will
    // be clean, but its detached HEAD is the only copy of the commit.
    tokio::time::timeout(crate::test_support::HANG_BOUND, finish.entered.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    let committed = tool.writes.lock().unwrap()[0].1.clone();
    for args in [
        &["add", "first-marker"][..],
        &["commit", "-m", "worker edit"][..],
    ] {
        assert!(
            std::process::Command::new("git")
                .arg("-C")
                .arg(&committed)
                .args(args)
                .status()
                .unwrap()
                .success()
        );
    }
    finish.release.add_permits(1);
    wait_for_run_state(&storage, run.id, "parked").await;
    crate::workflow::test_support::wait_for_active_workflow_run_release(&state, run.id).await;
    let changed = tool.writes.lock().unwrap()[1].1.clone();
    let unchanged = storage
        .list_workflow_journal(run.id)
        .await
        .unwrap()
        .into_iter()
        .find(|row| row.kind == "agent_call" && row.request["prompt"] == "leave worktree unchanged")
        .unwrap()
        .result
        .unwrap()["working_directory"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(!std::path::Path::new(&unchanged).exists());
    let marker = changed.join("second-marker");
    assert!(marker.exists());
    crate::shutdown::shutdown_active_turns(&state).await;
    drop(state);

    storage
        .record_gateway_interruption(chrono::Utc::now())
        .await
        .unwrap();
    let restarted = gateway();
    restarted
        .worktree_host
        .recover(&restarted.worktree_recovery_claims().await.unwrap())
        .await
        .unwrap();
    let cleanup = install_at(run.id, Point::ReturnedCleanup);
    crate::workflow::run_event::post_run_event(
        State(restarted.clone()),
        Default::default(),
        Path(run.id),
        Json(PostWorkflowRunEventRequest {
            kind: "operator.continue".into(),
            payload: Value::Null,
        }),
    )
    .await
    .unwrap();
    let ended = wait_for_run_state(&storage, run.id, "completed").await;
    assert_eq!(ended.final_output, Some(serde_json::json!("finished")));
    tokio::time::timeout(crate::test_support::HANG_BOUND, cleanup.entered.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    assert!(
        !std::path::Path::new(&unchanged).exists(),
        "replay recreated a clean checkout"
    );
    cleanup.release.add_permits(1);
    tokio::time::timeout(crate::test_support::HANG_BOUND, cleanup.finished.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    assert_eq!(tool.writes.lock().unwrap().len(), 2);
    let saved = std::process::Command::new("git")
        .arg("-C")
        .arg(&committed)
        .args(["show", "HEAD:first-marker"])
        .output()
        .unwrap();
    assert_eq!(saved.stdout, b"first-marker");
    assert_eq!(std::fs::read_to_string(marker).unwrap(), "second-marker");
    assert!(!std::path::Path::new(&unchanged).exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn shutdown_mid_checkout_retries_the_same_placement_on_restart() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = tempfile::tempdir().unwrap();
    let repo = fixture.path().join("repo");
    seed_git_repo(&repo);
    let hook = repo.join(".git/hooks/post-checkout");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    std::fs::write(&hook, "#!/bin/sh\ntouch checkout-started\nexec sleep 90\n").unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    let root = fixture.path().join("workers");
    let (state, storage) = crate::workflow::test_support::workflow_test_state();
    let topic = storage.general_scope().await.unwrap().id;
    grant_workspace(&storage, topic, &repo).await;
    let state = state.with_worktree_root(&root);
    let Json(run) = start_inline_run(
        State(state.clone()),
        Path(topic),
        Json(StartInlineWorkflowRunRequest {
            source: r#"await agent("work", {cwd:args.repo, isolation:"worktree"}); return true;"#
                .into(),
            args: serde_json::json!({"repo":repo}),
            budget: None,
        }),
    )
    .await
    .unwrap();
    let checkout = root.join(run.id.to_string()).join("worker-0");
    crate::test_support::observe_until(async || {
        checkout.join("checkout-started").exists().then_some(())
    })
    .await
    .expect("Git reached checkout");
    crate::shutdown::shutdown_active_turns(&state).await;
    crate::workflow::test_support::wait_for_active_workflow_run_release(&state, run.id).await;
    let before = storage.list_workflow_journal(run.id).await.unwrap();
    assert_eq!(before[0].status, "started");
    std::fs::remove_file(hook).unwrap();
    storage
        .record_gateway_interruption(chrono::Utc::now())
        .await
        .unwrap();
    let (restarted, _) = crate::workflow::test_support::scripted_state(
        &storage,
        vec![scripted_text_output("finished")],
    );
    let restarted = restarted.with_worktree_root(root);
    assert_eq!(
        crate::workflow::resumption::resume_owed_workflow_runs(&restarted).await,
        1
    );
    wait_for_run_state(&storage, run.id, "completed").await;
    let after = storage.list_workflow_journal(run.id).await.unwrap();
    assert_eq!(after[0].id, before[0].id);
    assert_eq!(after[0].status, "completed");
    assert!(!checkout.exists());
}
