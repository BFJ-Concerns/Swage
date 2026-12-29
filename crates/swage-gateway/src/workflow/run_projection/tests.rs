use std::sync::Arc;

use axum::{
    body::{Body, to_bytes},
    extract::State,
    http::{Request, StatusCode},
};
use serde_json::Value;
use swage_protocol::client::workflow::{
    StartInlineWorkflowRunRequest, StartWorkflowRunRequest, WorkflowBudget,
    WorkflowJournalEntryKind, WorkflowJournalResult, WorkflowRunListResponse,
};
use swage_storage::{
    NewWorkflowJournalIntent, NewWorkflowRun, NewWorkflowScript, SqliteStorage, Storage,
    TopicStore, WorkflowStore,
};
use swage_workflow::journal_args_hash;
use tower::ServiceExt;

use super::get_run;

use crate::error::{Json, Path};
use crate::server::build_router;
use crate::state::AppState;
use crate::workflow::start::{source_hash, start_inline_run, start_saved_run};
use crate::workflow::test_support::{scripted_state, wait_for_terminal, workflow_test_state};

#[tokio::test(flavor = "multi_thread")]
async fn workflow_run_task_identity_is_persisted_and_filters_the_listing() {
    let (state, storage) = workflow_test_state();
    let topic = storage.general_scope().await.expect("topic");
    let source = r#"export const meta = { task: "run-task-identity" }; return null;"#;
    let (script, _) = storage
        .create_workflow_script(NewWorkflowScript {
            topic_id: topic.id,
            name: "task identity".into(),
            description: String::new(),
            source: source.into(),
            delivery_grant: None,
            captured_sources_grant: false,
            authoring_session_id: None,
            limits_handed_on: None,
            held_by: None,
        })
        .await
        .expect("script");

    let Json(saved) = start_saved_run(
        State(state.clone()),
        Path(script.id),
        Json(StartWorkflowRunRequest {
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start saved run");
    let Json(inline) = start_inline_run(
        State(state.clone()),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source: source.into(),
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start inline run");
    let Json(without_task) = start_inline_run(
        State(state.clone()),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source: "return null;".into(),
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start unlabelled run");

    let stored = storage
        .get_workflow_run(saved.id)
        .await
        .expect("read saved run")
        .expect("saved run exists");
    assert_eq!(stored.task.as_deref(), Some("run-task-identity"));
    assert_eq!(without_task.task, None);

    let router = build_router(state);
    let list_path = format!("/api/topics/{}/workflow-runs", topic.id);
    let read_runs = |uri: String| {
        let router = router.clone();
        async move {
            let response = router
                .oneshot(Request::get(uri).body(Body::empty()).unwrap())
                .await
                .expect("list workflow runs");
            assert_eq!(response.status(), StatusCode::OK);
            let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            serde_json::from_slice::<WorkflowRunListResponse>(&body).expect("decode workflow runs")
        }
    };
    let list = read_runs(format!("{list_path}?task=run-task-identity")).await;
    assert_eq!(read_runs(list_path).await.runs.len(), 3);
    assert_eq!(list.runs.len(), 2);
    assert!(list.runs.iter().any(|run| run.id == saved.id));
    assert!(list.runs.iter().any(|run| run.id == inline.id));
    assert!(
        list.runs
            .iter()
            .all(|run| run.task.as_deref() == Some("run-task-identity"))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_handover_record_outside_the_contract_is_rejected_not_passed_through() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let source = "return 1;";
    let run = storage
        .create_workflow_run(NewWorkflowRun {
            source: Some(source.into()),
            source_hash: source_hash(source),
            budget: serde_json::to_value(WorkflowBudget::default()).expect("budget"),
            ..swage_storage::fixtures::new_workflow_run(topic.id)
        })
        .await
        .expect("run");
    storage
        .update_workflow_run_state(
            run.id,
            "failed",
            None,
            Some(serde_json::json!({ "classification": "legacy_blob" })),
            Some("stored before the typed contract"),
        )
        .await
        .expect("stored blob");
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(crate::test_support::MockProvider::new(vec![])),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let error = get_run(State(state), Path(run.id))
        .await
        .expect_err("a handover outside the contract must not pass through untyped");
    let message = format!("{error:?}");
    assert!(
        message.contains("does not match the recorded contract"),
        "error names the contract violation: {message}"
    );
    assert!(
        message.contains(&run.id.to_string()),
        "error names the offending record: {message}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn run_detail_survives_malformed_results_and_preserves_workflow_output() {
    let (state, storage) = workflow_test_state();
    let topic = storage.general_scope().await.expect("topic");
    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source: "return { completed: true };".into(),
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start run");
    wait_for_terminal(&state, started.id).await;

    let malformed_await = storage
        .create_workflow_journal_intent(NewWorkflowJournalIntent {
            run_id: started.id,
            seq: 100,
            kind: "await_event".into(),
            args_hash: journal_args_hash(&Value::Null),
            request: Value::Null,
            effect_kind: None,
            idempotency_key: None,
            target_kind: None,
        })
        .await
        .expect("malformed await intent");
    storage
        .complete_workflow_journal_entry(malformed_await.id, serde_json::json!({"delivered": 3}))
        .await
        .expect("malformed await result");

    let workflow_call = storage
        .create_workflow_journal_intent(NewWorkflowJournalIntent {
            run_id: started.id,
            seq: 101,
            kind: "workflow_call".into(),
            args_hash: journal_args_hash(&Value::Null),
            request: Value::Null,
            effect_kind: None,
            idempotency_key: None,
            target_kind: None,
        })
        .await
        .expect("workflow call intent");
    let workflow_output = serde_json::json!({"kind": "gate", "answer": 7});
    storage
        .complete_workflow_journal_entry(workflow_call.id, workflow_output.clone())
        .await
        .expect("workflow call result");

    let Json(detail) = get_run(State(state), Path(started.id))
        .await
        .expect("run detail remains available");
    assert_eq!(
        detail
            .journal
            .iter()
            .find(|entry| entry.id == malformed_await.id)
            .expect("malformed await entry remains visible")
            .result,
        None
    );
    assert!(matches!(
        detail
            .journal
            .iter()
            .find(|entry| entry.id == workflow_call.id)
            .expect("workflow call entry")
            .result
            .as_ref(),
        Some(WorkflowJournalResult::WorkflowCall { output }) if output == &workflow_output
    ));
    assert!(detail.journal.iter().any(|entry| {
        entry.kind == WorkflowJournalEntryKind::TerminalBudget && entry.result.is_some()
    }));
}

#[tokio::test(flavor = "multi_thread")]
async fn saved_run_projects_script_version_and_parallel_failure_log() {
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
    let (script, version) = storage
        .create_workflow_script(NewWorkflowScript {
            topic_id: topic.id,
            name: "trace-contract".into(),
            description: String::new(),
            source: "await parallel([()=>{throw new Error('branch failed')}]); return {spent:budget.spent(),remaining:budget.remaining()};".into(),
            delivery_grant: None,
            captured_sources_grant: Default::default(),
            authoring_session_id: None,
            limits_handed_on: None,
            held_by: None,
        })
        .await
        .expect("script");
    let Json(started) = start_saved_run(
        State(state.clone()),
        Path(script.id),
        Json(StartWorkflowRunRequest {
            args: Value::Null,
            budget: Some(WorkflowBudget {
                max_agent_calls: None,
                per_route: Default::default(),
                max_total_tokens: Some(10),
                reserved_closing_tokens: None,
                max_concurrent_agent_calls: None,
            }),
        }),
    )
    .await
    .expect("start");
    wait_for_terminal(&state, started.id).await;

    let Json(detail) = get_run(State(state), Path(started.id))
        .await
        .expect("detail");
    assert_eq!(detail.run.script_id, Some(script.id));
    assert_eq!(detail.run.script_name.as_deref(), Some("trace-contract"));
    assert_eq!(detail.run.script_version, Some(version.version));
    assert_eq!(
        detail.run.final_output,
        Some(serde_json::json!({"spent":0,"remaining":10}))
    );
    assert!(detail.journal.iter().any(|entry| {
        entry.kind == swage_protocol::client::workflow::WorkflowJournalEntryKind::Log
            && entry
                .request
                .get("message")
                .and_then(Value::as_str)
                .is_some_and(|message| message.contains("parallel thunk 0 failed"))
    }));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_run_detail_rejects_a_terminal_account_outside_the_contract() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let (state, _provider) = scripted_state(&storage, vec![]);
    // A run that has recorded no account of its own, so the blob under
    // test is the only one the projection can read.
    let run = storage
        .create_workflow_run(NewWorkflowRun {
            source: None,
            source_hash: source_hash(""),
            budget: Value::Null,
            ..swage_storage::fixtures::new_workflow_run(topic.id)
        })
        .await
        .expect("run");
    storage
        .set_workflow_run_terminal_account(
            run.id,
            serde_json::json!({"ending": {"ending": "evaporated"}}),
        )
        .await
        .expect("write an out-of-contract account");

    let error = get_run(State(state.clone()), Path(run.id))
        .await
        .expect_err("an out-of-contract account is refused, never projected");
    assert!(
        error
            .to_string()
            .contains("terminal account does not match the recorded contract"),
        "{error}"
    );
}
