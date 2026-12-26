//! Stop, taken through a turn to the saved call and the client's event, for
//! the tools that run a program: what the program had written by the stop
//! is kept, within the time a stop allows a call to answer.

use std::path::Path;
use std::time::Duration;

use swage_core::StreamChunk;
use swage_provider::LlmProvider;
use swage_storage::fixtures::new_session;
use swage_storage::model::{NewThread, NewWorkspaceAttachment};
use swage_storage::store::{
    SessionStore, ThreadStore, ToolCallStore, TopicStore, TurnStore, WorkspaceAttachmentStore,
};

use super::*;

use crate::subscription::SubscriptionState;
use crate::test_support::MultiRoundMockProvider;

/// Run one call of `tool` with `arguments` in a turn, Stop the turn once
/// `started` exists, and return the call's stored result and status, the
/// client's events, and how long the stopped turn took to end.
async fn stop_once_started(
    tool: Arc<dyn crate::tool::Tool>,
    arguments: serde_json::Value,
    started: &Path,
    workspace: &Path,
) -> (
    serde_json::Value,
    Option<String>,
    Vec<ServerEvent>,
    Duration,
) {
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    let attachment = storage
        .create_workspace_attachment(NewWorkspaceAttachment {
            topic_id: topic.id,
            label: "stop-workspace".to_string(),
            path: workspace.to_string_lossy().into_owned(),
            permissions: vec!["read".to_string(), "write".to_string()],
            is_trusted: true,
        })
        .await
        .unwrap();
    storage
        .set_topic_default_workspace(topic.id, Some(attachment.id))
        .await
        .unwrap();
    let session = storage.create_session(new_session(topic.id)).await.unwrap();
    ThreadStore::create(
        storage.as_ref(),
        NewThread {
            session_id: session.id,
            agent_id: session.agent_id.clone(),
        },
    )
    .await
    .unwrap();
    let name = tool.name().to_owned();
    let round = vec![
        StreamChunk::ToolUse {
            call_id: "call_program".into(),
            name,
            arguments,
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ];
    let mut config = swage_config::ResolvedConfig {
        permission_preset: swage_protocol::client::permission::PermissionPreset::Unrestricted,
        ..Default::default()
    };
    // The programs run on the host, without depending on an installed
    // sandbox backend.
    config.sandbox.enabled = false;
    let state = Arc::new(AppState::for_test(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(MultiRoundMockProvider::new(vec![round])) as Arc<dyn LlmProvider>,
        config,
        crate::tool::ToolDispatcher::allow_all(vec![tool]),
        None,
    ));
    let (tx, mut rx) = mpsc::unbounded_channel();
    let worker_state = Arc::clone(&state);
    let session_id = session.id;
    let turn = tokio::spawn(async move {
        process_turn(
            &worker_state,
            session_id,
            None,
            "Run the program".to_string(),
            tx,
            Arc::new(Mutex::new(SubscriptionState::new(true))),
            None,
        )
        .await
    });
    tokio::time::timeout(Duration::from_secs(20), async {
        while !started.exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the program starts");
    let stopped_at = tokio::time::Instant::now();
    cancel_turn(&state, session_id).await.unwrap();
    turn.await.unwrap().unwrap();
    let took = stopped_at.elapsed();

    let thread = storage.list_by_session(session_id).await.unwrap()[0].id;
    let turn_id = storage.list_turns_by_thread(thread).await.unwrap()[0].id;
    let calls = storage.list_tool_calls_by_turn(turn_id).await.unwrap();
    let call = calls
        .iter()
        .find(|call| call.parent_call_id.is_none())
        .expect("the program's call is saved");
    let result = serde_json::from_str(call.result.as_deref().expect("a saved result")).unwrap();
    let events = std::iter::from_fn(|| rx.try_recv().ok()).collect();
    (result, call.status.clone(), events, took)
}

fn program_end(events: &[ServerEvent]) -> (&serde_json::Value, &str) {
    events
        .iter()
        .find_map(|event| match event {
            ServerEvent::ToolEnd {
                call_id,
                result,
                status,
                ..
            } if call_id == "call_program" => Some((result, status.as_str())),
            _ => None,
        })
        .expect("the client is told how the call ended")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stopped_shell_command_keeps_its_output_in_the_record_and_the_event() {
    let workspace = tempfile::tempdir().unwrap();
    let started = workspace.path().join("started");
    let tool = Arc::new(crate::tool::shell::ShellTool {
        timeout: Duration::from_secs(60),
        max_output_bytes: 4096,
        environment: crate::tool::shell::ShellEnvironment::Inherited,
    });
    let (result, status, events, took) = stop_once_started(
        tool,
        serde_json::json!({
            "command": format!("printf 'written before the stop'; touch '{}'; sleep 30", started.display())
        }),
        &started,
        workspace.path(),
    )
    .await;

    assert!(took < Duration::from_secs(1), "the stop took {took:?}");
    assert_eq!(result["output"], "written before the stop", "{result}");
    assert_eq!(result["partial"], true, "{result}");
    assert_eq!(status.as_deref(), Some("cancelled"));
    let (sent, sent_status) = program_end(&events);
    assert_eq!(sent["output"], "written before the stop", "{sent}");
    assert_eq!(sent_status, "cancelled");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stopped_python_program_keeps_its_printout_in_the_record_and_the_event() {
    let workspace = tempfile::tempdir().unwrap();
    let started = workspace.path().join("started");
    let storage: Arc<dyn swage_storage::Storage> =
        Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    let runtime = swage_python::PythonWorkerRuntime::new(
        swage_config::model::PythonExecuteToolConfig::default(),
    )
    .expect("Python runs here");
    let pool = swage_python::WorkerPool::new(Arc::new(runtime), true).unwrap();
    let tool = Arc::new(crate::tool::python_execute::PythonExecuteTool::new(
        Arc::clone(pool.runtime()),
        Arc::clone(&pool),
        storage,
    ));
    let code = format!(
        "import time\nprint('printed before the stop', flush=True)\nopen({:?}, 'w').close()\ntime.sleep(30)\n",
        started.display().to_string()
    );
    let (result, status, events, took) = stop_once_started(
        tool,
        serde_json::json!({ "code": code }),
        &started,
        workspace.path(),
    )
    .await;

    assert!(took < Duration::from_secs(1), "the stop took {took:?}");
    assert_eq!(result["output"], "printed before the stop\n", "{result}");
    assert_eq!(result["partial"], true, "{result}");
    assert_eq!(status.as_deref(), Some("cancelled"));
    let (sent, sent_status) = program_end(&events);
    assert_eq!(sent["output"], "printed before the stop\n", "{sent}");
    assert_eq!(sent_status, "cancelled");
}
