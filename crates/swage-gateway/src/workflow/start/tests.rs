use std::sync::Arc;

use axum::extract::State;
use swage_protocol::client::workflow::{
    StartInlineWorkflowRunRequest, StartWorkflowRunRequest, WorkflowRunState,
};
use swage_storage::{NewWorkflowScript, SqliteStorage, Storage, TopicStore, WorkflowStore};

use super::{start_inline_run, start_saved_run};

use crate::error::{Json, Path};
use crate::state::AppState;
use crate::workflow::test_support::workflow_test_state;

#[tokio::test(flavor = "multi_thread")]
async fn saved_run_rejects_invalid_arguments_before_creating_a_run() {
    let (state, storage) = workflow_test_state();
    let topic = storage.general_scope().await.expect("topic");
    let (script, _) = storage
        .create_workflow_script(NewWorkflowScript {
            topic_id: topic.id,
            name: "constrained".into(),
            description: String::new(),
            source: r#"export const meta = { argumentSchema: {"type":"object","required":["task"],"properties":{"task":{"type":"string"}}} }; return {};"#.into(),
            delivery_grant: None,
            captured_sources_grant: Default::default(),
            authoring_session_id: None,
        })
        .await
        .expect("workflow");

    let error = start_saved_run(
        State(state),
        Path(script.id),
        Json(StartWorkflowRunRequest {
            args: serde_json::json!({"task": 42}),
            budget: None,
        }),
    )
    .await
    .expect_err("invalid arguments must be rejected");
    assert!(
        error.message().contains("/task"),
        "validation must name the failing field: {error:?}"
    );
    assert!(
        storage
            .list_workflow_runs(topic.id)
            .await
            .expect("runs")
            .is_empty(),
        "rejected arguments must not create a run"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn inline_run_returns_detached_and_completes_from_recorded_args() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(crate::turn::tests::MockProvider::new(vec![])),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );

    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source: "return args".into(),
            args: serde_json::json!({ "value": 42 }),
            budget: None,
        }),
    )
    .await
    .expect("start run");
    assert_eq!(started.state, WorkflowRunState::Running);

    let completed = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let run = state
                .storage
                .get_workflow_run(started.id)
                .await
                .expect("run")
                .expect("present");
            if run.state != "running" {
                break run;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("workflow completes");
    assert_eq!(completed.state, "completed");
    assert_eq!(
        completed.final_output,
        Some(serde_json::json!({ "value": 42 }))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn inline_run_rejects_arguments_its_header_schema_refuses() {
    let (state, storage) = workflow_test_state();
    let topic = storage.general_scope().await.expect("topic");

    let error = start_inline_run(
        State(state),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source: r#"export const meta = { argumentSchema: {"type":"object","required":["task"],"properties":{"task":{"type":"string"}}} }; return args;"#.into(),
            args: serde_json::json!({ "task": 42 }),
            budget: None,
        }),
    )
    .await
    .expect_err("arguments the header refuses must be rejected");
    assert!(
        error.message().contains("/task"),
        "validation must name the failing field: {error:?}"
    );
    assert!(
        storage
            .list_workflow_runs(topic.id)
            .await
            .expect("runs")
            .is_empty(),
        "rejected arguments must not create a run"
    );
}
