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
async fn saved_workflow_model_bindings_are_recorded_and_reused_on_resume() {
    use crate::workflow::resumption::resume_workflow_run_record;
    use crate::workflow::test_support::wait_for_run_state;
    use serde_json::json;
    use swage_config::{ModelEndpointConfig, ResolvedConfig};

    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let make_state = |installed_id: &str| {
        let mut config = ResolvedConfig::default();
        for (key, aliases) in [
            ("gpt-6.1-sol", vec![]),
            ("claude-opus-5-5", vec![]),
            (installed_id, vec!["workflow.judge.claude".to_owned()]),
            ("one-run", vec!["requested-alias".to_owned()]),
        ] {
            config.models.entries.insert(
                key.into(),
                ModelEndpointConfig {
                    provider_id: config.providers.default.clone(),
                    model_id: key.into(),
                    aliases,
                    ..Default::default()
                },
            );
        }
        AppState::for_test(
            storage.clone(),
            storage.clone(),
            Arc::new(crate::turn::tests::MockProvider::new(vec![])),
            config,
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
        )
    };
    let (script, _) = storage
        .create_workflow_script(NewWorkflowScript {
            topic_id: topic.id,
            name: "test-staffing".into(),
            description: String::new(),
            source: r#"
                export const meta = {
                    modelRoles: ["workflow.judge.claude", "workflow.judge.gpt"],
                    argumentSchema: {"type":"object","additionalProperties":false,"properties":{"model":{"type":"string"}}}
                };
                return {
                    installed: workerModel("workflow.judge.claude"),
                    shipped: workerModel("workflow.judge.gpt"),
                    requested: workerModel(args.model)
                };
            "#
            .into(),
            delivery_grant: None,
            captured_sources_grant: Default::default(),
            authoring_session_id: None,
        })
        .await
        .expect("workflow");

    let start = |state| {
        start_saved_run(
            State(state),
            Path(script.id),
            Json(StartWorkflowRunRequest {
                args: json!({"model":"requested-alias"}),
                budget: None,
            }),
        )
    };
    let completed = |id| {
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            wait_for_run_state(&storage, id, "completed"),
        )
    };
    let Json(first) = start(make_state("installed-first")).await.expect("start");
    let first = completed(first.id).await.expect("complete");
    assert_eq!(
        first.args["workerModels"]["workflow.judge.claude"],
        "installed-first"
    );
    assert_eq!(
        first.final_output,
        Some(json!({"installed":"installed-first","shipped":"gpt-6.1-sol","requested":"one-run"}))
    );

    let changed = make_state("installed-second");
    let Json(new) = start(changed.clone())
        .await
        .expect("start after config change");
    let new = completed(new.id).await.expect("complete");
    assert_eq!(new.final_output.unwrap()["installed"], "installed-second");

    storage
        .update_workflow_run_state(first.id, "interrupted", None, None, None)
        .await
        .expect("interrupted state");
    let interrupted = storage.get_workflow_run(first.id).await.unwrap().unwrap();
    resume_workflow_run_record(changed, interrupted)
        .await
        .expect("resume");
    let resumed = completed(first.id).await.expect("complete after resume");
    assert_eq!(resumed.final_output, first.final_output);
    assert_eq!(resumed.args, first.args);
}
