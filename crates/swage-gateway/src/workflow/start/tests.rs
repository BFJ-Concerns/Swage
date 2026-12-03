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
            ("local:gpt-6.1-sol", vec!["shared".into()]),
            (
                "claude-opus-5-5",
                vec!["shared".into(), "local:gpt-6.1-sol".into()],
            ),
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
                    modelRoles: {
                        "installed": {"defaultModel":"workflow.judge.claude"},
                        "shipped": {"defaultModel":"local:gpt-6.1-sol"},
                        "requested": {"defaultModel":"absent", "overrideFrom":"/model"},
                        "optional": {"defaultModel":"absent", "when":{"required":["optional"]}}
                    },
                    argumentSchema: {"type":"object","additionalProperties":false,"properties":{"model":{"type":"string"},"workerModels":{"type":"string"}}}
                };
                return {
                    installed: workerModel("installed"),
                    shipped: workerModel("shipped"),
                    requested: workerModel("requested"),
                    caller: args.workerModels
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
                args: json!({"model":"requested-alias", "workerModels":"caller value"}),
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
        first.args,
        json!({"model":"requested-alias", "workerModels":"caller value"})
    );
    assert_eq!(first.models.roles["installed"], "installed-first");
    assert!(!first.models.roles.contains_key("optional"));
    assert_eq!(
        first.final_output,
        Some(
            json!({"installed":"installed-first","shipped":"local:gpt-6.1-sol","requested":"one-run","caller":"caller value"})
        )
    );

    for (args, expected) in [
        (json!({}), "unknown model 'absent'"),
        (json!({"model":"shared"}), "ambiguous model alias 'shared'"),
    ] {
        let error = start_saved_run(
            State(make_state("installed-first")),
            Path(script.id),
            Json(StartWorkflowRunRequest { args, budget: None }),
        )
        .await
        .expect_err("reject unresolved staffing at launch");
        assert!(error.message().contains(expected), "{error}");
    }
    assert_eq!(storage.list_workflow_runs(topic.id).await.unwrap().len(), 1);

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

#[tokio::test(flavor = "multi_thread")]
async fn inline_launch_refuses_unavailable_role_before_the_first_call() {
    let (state, storage) = workflow_test_state();
    let topic = storage.general_scope().await.expect("topic");
    let error = start_inline_run(
        State(state),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source: r#"
                export const meta = { modelRoles: {"reviewer":{"defaultModel":"missing-review-model"}} };
                await agent('write a draft');
                return await agent('review it', {model: workerModel('reviewer')});
            "#
            .into(),
            args: serde_json::Value::Null,
            budget: None,
        }),
    )
    .await
    .expect_err("refuse before starting any worker");
    assert!(error.message().contains("reviewer"), "{error}");
    assert!(
        storage
            .list_workflow_runs(topic.id)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn slot_launch_keeps_the_parent_catalogue_key_for_both_model_choices() {
    use serde_json::json;
    use swage_config::{ModelEndpointConfig, ResolvedConfig};
    use swage_core::StreamChunk;
    use swage_storage::SessionStore;

    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let mut config = ResolvedConfig::default();
    config.set_default_model_id("install-wire".into());
    config.models.entries.insert(
        "reserve:reserve-wire".into(),
        ModelEndpointConfig {
            model_id: "reserve-wire".into(),
            provider_id: config.providers.default.clone(),
            ..Default::default()
        },
    );
    let (provider, _) = crate::turn::tests::CapturingMultiRoundProvider::new(vec![
        vec![
            StreamChunk::Delta {
                content: "summary".into()
            },
            StreamChunk::Done {
                finish_reason: None
            },
        ];
        4
    ]);
    let state = AppState::for_test(
        storage.clone(),
        storage.clone(),
        Arc::new(provider),
        crate::test_support::with_mock_provider_entries(config),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let _script = storage
        .create_workflow_script(NewWorkflowScript {
            topic_id: topic.id,
            name: "turn-summary".into(),
            description: String::new(),
            source: r#"
                export const meta = {
                    argumentSchema: {"type":"object", "additionalProperties":false, "required":["model"], "properties":{"model":{"type":"string"}}},
                    modelRoles: {"summary":{"defaultModel":"missing", "overrideFrom":"/model"}}
                };
                await agent('use the caller choice', {model: args.model});
                await agent('use the role', {model: workerModel('summary')});
                const worker = agentStart('use the inherited model');
                await worker.result;
                return {summary: await agent('continue the worker', {session: worker.session})};
            "#
            .into(),
            delivery_grant: None,
            captured_sources_grant: false,
            authoring_session_id: None,
        })
        .await
        .expect("workflow");
    let key = "reserve:reserve-wire";
    let args = json!({"model":key});
    let output = super::run_saved_workflow_for_slot(
        state,
        "turn-summary",
        args.clone(),
        // An upper bound only: four sequential worker calls outlast a few
        // seconds when the suite runs alongside it.
        std::time::Duration::from_secs(60),
        None,
        Some(key.into()),
    )
    .await
    .expect("saved slot workflow");
    assert_eq!(output, json!({"summary":"summary"}));
    let run = storage
        .list_workflow_runs(topic.id)
        .await
        .unwrap()
        .remove(0);
    assert_eq!(run.args, args);
    assert_eq!(run.models.roles["summary"], key);
    let journal = storage.list_workflow_journal(run.id).await.unwrap();
    let calls: Vec<_> = journal
        .into_iter()
        .filter(|entry| entry.kind == "agent_call")
        .collect();
    assert_eq!(calls.len(), 4);
    for call in &calls[..3] {
        assert_eq!(call.request["catalogue_model"], key);
    }
    for call in &calls {
        assert_eq!(call.result.as_ref().unwrap()["served_model"], key);
    }
    let worker_id = calls[2].result.as_ref().unwrap()["session_id"].clone();
    assert_eq!(calls[3].result.as_ref().unwrap()["session_id"], worker_id);
    let worker = storage
        .get_session(serde_json::from_value(worker_id).unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(worker.selected_model_id.as_deref(), Some(key));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_slot_run_holds_its_sessions_authority_and_ends_with_its_step() {
    use crate::workflow::test_support::wait_for_run_state;
    use serde_json::json;
    use swage_storage::SessionStore;

    let (state, storage) = workflow_test_state();
    let topic = storage.general_scope().await.expect("topic");
    let survey = TopicStore::create(
        storage.as_ref(),
        swage_storage::NewTopic {
            name: "Survey".into(),
            slug: "survey".into(),
        },
    )
    .await
    .expect("topic");
    // The serving conversation is in a topic; the scripts are general.
    let mut new_session = swage_storage::fixtures::new_session(survey.id);
    new_session.metadata = Some(json!({
        "dispatch_bound_agent_ids": ["dispatcher"],
        "dispatch_bound_task_definition_ids": ["review"],
        "workflow_call_tools": ["memory_read"],
    }));
    let session = storage.create_session(new_session).await.expect("session");
    for (name, source) in [
        ("notes", "return {summary: 'noted'};"),
        (
            "waiting-notes",
            "await wait({watches: [], timerMs: 30000}); return {summary: 'late'};",
        ),
        (
            "parked-notes",
            "await wait({watches: [], timerMs: 60000}); return {summary: 'late'};",
        ),
    ] {
        storage
            .create_workflow_script(NewWorkflowScript {
                topic_id: topic.id,
                name: name.into(),
                description: String::new(),
                source: source.into(),
                delivery_grant: None,
                captured_sources_grant: false,
                authoring_session_id: None,
            })
            .await
            .expect("workflow");
    }

    let output = super::run_saved_workflow_for_slot(
        state.clone(),
        "notes",
        json!({}),
        std::time::Duration::from_secs(5),
        Some(session.id),
        None,
    )
    .await
    .expect("slot run");
    assert_eq!(output, json!({"summary": "noted"}));
    // The run is the serving topic's, so its workers resolve that topic's
    // definitions, as the serving turn does.
    assert!(
        storage
            .list_workflow_runs(topic.id)
            .await
            .unwrap()
            .is_empty()
    );
    let run = storage
        .list_workflow_runs(survey.id)
        .await
        .unwrap()
        .remove(0);
    assert_eq!(
        run.dispatch_bound_agent_ids,
        ["dispatcher".to_owned(), session.agent_id.clone()]
    );
    assert_eq!(run.dispatch_bound_task_definition_ids, ["review"]);
    assert_eq!(
        run.workflow_call_tools,
        Some(vec!["memory_read".to_owned()])
    );

    // A step whose turn stops lets go of its run before the run ends.
    let abandoned = tokio::time::timeout(
        std::time::Duration::from_millis(500),
        super::run_saved_workflow_for_slot(
            state.clone(),
            "waiting-notes",
            json!({}),
            std::time::Duration::from_secs(60),
            Some(session.id),
            None,
        ),
    )
    .await;
    assert!(abandoned.is_err(), "{abandoned:?}");
    let waiting = storage
        .list_workflow_runs(survey.id)
        .await
        .unwrap()
        .into_iter()
        .find(|candidate| candidate.id != run.id)
        .expect("the waiting run");
    wait_for_run_state(&storage, waiting.id, "cancelled").await;

    // A run parked on a long wait has no engine to stop; the step's
    // letting go cancels it in its record, so it never wakes.
    let step = tokio::spawn(super::run_saved_workflow_for_slot(
        state.clone(),
        "parked-notes",
        json!({}),
        std::time::Duration::from_secs(600),
        Some(session.id),
        None,
    ));
    let parked = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            if let Some(parked) = storage
                .list_workflow_runs(survey.id)
                .await
                .unwrap()
                .into_iter()
                .find(|candidate| candidate.id != run.id && candidate.id != waiting.id)
            {
                return parked;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the parked run starts");
    wait_for_run_state(&storage, parked.id, "parked").await;
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while state
            .active_workflow_runs
            .lock()
            .await
            .contains_key(&parked.id)
        {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the parked run's engine stops");
    step.abort();
    assert!(step.await.unwrap_err().is_cancelled());
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        wait_for_run_state(&storage, parked.id, "cancelled"),
    )
    .await
    .expect("the parked run is cancelled");
}
