use std::sync::Arc;

use axum::extract::State;
use swage_protocol::client::workflow::{
    StartInlineWorkflowRunRequest, StartWorkflowRunRequest, WorkflowRunState,
};
use swage_storage::{NewWorkflowScript, SqliteStorage, Storage, TopicStore, WorkflowStore};

use super::{start_inline_run, start_saved_run};

use crate::error::{Json, Path};
use crate::state::AppState;
use crate::workflow::test_support::{SharedKeyCatalogues, workflow_test_state};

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
            limits_handed_on: None,
            held_by: None,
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
        Arc::new(crate::test_support::MockProvider::new(vec![])),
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
            (installed_id, vec!["installed-alias".to_owned()]),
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
            Arc::new(crate::test_support::MockProvider::new(vec![])),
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
                        "installed": {"defaultModel":"installed-alias"},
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
            limits_handed_on: None,
            held_by: None,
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
    let first_state = make_state("installed-first");
    let api = crate::workflow::test_support::WorkflowTestApi::start(first_state.clone()).await;
    let Json(first) = start(first_state).await.expect("start");
    let first = completed(first.id).await.expect("complete");
    let detail = api.detail(first.id).await;
    assert_eq!(
        detail.run.models.roles["installed"].as_deref(),
        Some("installed-first")
    );
    assert!(
        detail.journal.is_empty()
            || detail.journal.iter().all(|entry| entry.kind
                != swage_protocol::client::workflow::WorkflowJournalEntryKind::AgentCall)
    );
    let audit: serde_json::Value = reqwest::get(format!(
        "http://{}/api/operator/audit-events?event_kind=started",
        api.address
    ))
    .await
    .unwrap()
    .error_for_status()
    .unwrap()
    .json()
    .await
    .unwrap();
    let started_event = audit["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|event| event["entity_id"] == first.id.to_string())
        .unwrap();
    assert_eq!(
        started_event["metadata"]["models"]["roles"]["installed"],
        "installed-first"
    );
    assert_eq!(
        first.args,
        json!({"model":"requested-alias", "workerModels":"caller value"})
    );
    assert_eq!(
        first.models.roles["installed"].as_deref(),
        Some("installed-first")
    );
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inline_model_role_metadata_is_checked_before_persisting_a_run() {
    use crate::workflow::test_support::{WorkflowTestApi, wait_for_terminal};

    let (state, storage) = workflow_test_state();
    let topic = storage.general_scope().await.expect("topic");
    let mut config = state.active_config();
    config.models.default = "key-general".into();
    config.set_default_model_id("general-wire".into());
    state.replace_runtime(
        crate::test_support::with_mock_provider_entries(config),
        state.active_provider(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
    );
    let api = WorkflowTestApi::start(state.clone()).await;
    let url = format!(
        "http://{}/api/topics/{}/workflow-runs",
        api.address, topic.id
    );
    let request = |source: &str| StartInlineWorkflowRunRequest {
        source: source.into(),
        args: serde_json::Value::Null,
        budget: None,
    };
    let client = reqwest::Client::new();
    let source = r#"
        export const meta = {
            description: "A draft with a reviewer" /* } */,
            // Required before the draft runs.
            /* model roles follow */ MODEL_ROLES /* choices */ : {"reviewer":{"defaultModel":"REVIEW_KEY"}}
        };
        log("before the first call");
        return workerModel("reviewer");
    "#;
    for (key, expected) in [
        (
            "'modelRoles'",
            "expected a bare ASCII identifier or a double-quoted JSON string",
        ),
        ("modelRoles", "unknown model 'missing-review-model'"),
        (r#""modelRoles""#, "unknown model 'missing-review-model'"),
    ] {
        let source = source
            .replace("MODEL_ROLES", key)
            .replace("REVIEW_KEY", "missing-review-model");
        let response = client
            .post(&url)
            .json(&request(&source))
            .send()
            .await
            .unwrap();
        let status = response.status();
        let body: serde_json::Value = response.json().await.unwrap();
        assert_eq!(status, reqwest::StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert!(
            body["message"].as_str().unwrap().contains(expected),
            "{body}"
        );
    }
    let listing: swage_protocol::client::workflow::WorkflowRunListResponse = client
        .get(&url)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(listing.runs.is_empty());

    for key in ["modelRoles", r#""modelRoles""#] {
        let source = source
            .replace("MODEL_ROLES", key)
            .replace("REVIEW_KEY", "key-general");
        let started = api.start_inline(topic.id, request(&source)).await;
        assert_eq!(
            started.models.roles["reviewer"].as_deref(),
            Some("key-general")
        );
        wait_for_terminal(&state, started.id).await;
        let detail = api.detail(started.id).await;
        assert_eq!(detail.run.state, WorkflowRunState::Completed);
        assert_eq!(
            detail.run.models.roles["reviewer"].as_deref(),
            Some("key-general")
        );
        assert_eq!(
            detail.run.final_output,
            Some(serde_json::json!("key-general"))
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slot_launch_keeps_the_parent_catalogue_key_for_both_model_choices() {
    use serde_json::{Value, json};
    use swage_config::{ModelEndpointConfig, ResolvedConfig};
    use swage_storage::SessionStore;

    let requests = Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
    let captured = requests.clone();
    let endpoint = axum::Router::new().route(
        "/v1/chat/completions",
        axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
            captured.lock().unwrap().push(body);
            async {
                (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    concat!(
                        "data: {\"id\":\"c\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"summary\"},\"finish_reason\":null}]}\n\n",
                        "data: {\"id\":\"c\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                        "data: [DONE]\n\n"
                    ),
                )
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let endpoint_task = tokio::spawn(async move { axum::serve(listener, endpoint).await.unwrap() });
    let config_root = tempfile::tempdir().unwrap();
    let scoped_dir = config_root.path().join("topics/research");
    std::fs::create_dir_all(&scoped_dir).unwrap();
    std::fs::write(
        scoped_dir.join("config.toml"),
        format!(
            r#"
[providers.entries.scoped]
protocol = "openai"
base_url = "http://{address}/v1"

[models.entries."reserve:reserve-wire"]
model_id = "scoped-wire"
provider_id = "scoped"

[models.entries.topic-only]
model_id = "topic-only-wire"
provider_id = "scoped"
"#
        ),
    )
    .unwrap();
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("general");
    let caller = TopicStore::create(
        storage.as_ref(),
        swage_storage::NewTopic {
            name: "Research".into(),
            slug: "research".into(),
        },
    )
    .await
    .unwrap();
    let calling_session = storage
        .create_session(swage_storage::fixtures::new_session(caller.id))
        .await
        .unwrap();
    let agent_dir = scoped_dir.join("agents").join(&calling_session.agent_id);
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::write(
        agent_dir.join("config.toml"),
        r#"
[models.entries.agent-only]
model_id = "agent-only-wire"
provider_id = "scoped"
"#,
    )
    .unwrap();
    let mut config = ResolvedConfig::default();
    config.providers.default = "general".into();
    config.models.default = "installation".into();
    for (key, model_id) in [
        ("installation", "install-wire"),
        ("reserve:reserve-wire", "general-wire"),
    ] {
        config.models.entries.insert(
            key.into(),
            ModelEndpointConfig {
                model_id: model_id.into(),
                provider_id: "general".into(),
                ..Default::default()
            },
        );
    }
    let state = AppState::new_with_config_root(
        storage.clone(),
        storage.clone(),
        Arc::new(crate::test_support::MockProvider::new(vec![])),
        crate::test_support::with_mock_provider_entries(config),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
        config_root.path().to_path_buf(),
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
            limits_handed_on: None,
            held_by: None,
        })
        .await
        .expect("workflow");
    // The person switched the calling conversation to ask before changes;
    // the workflow step's workers do so too, whatever their default.
    storage
        .set_session_permission_preset(calling_session.id, crate::test_support::ASKS_BEFORE_CHANGES)
        .await
        .unwrap();
    for key in ["reserve:reserve-wire", "topic-only", "agent-only"] {
        let args = json!({"model":key});
        let output = super::run_saved_workflow_for_slot(
            state.clone(),
            "turn-summary",
            args.clone(),
            std::time::Duration::from_secs(60),
            Some(calling_session.id),
            None,
            Some(caller.id),
            Some(key.into()),
            None,
            None,
        )
        .await;
        let output = match output {
            Ok(output) => output,
            Err(error) => {
                let seen = requests.lock().unwrap().len();
                let runs = storage.list_workflow_runs(caller.id).await.unwrap();
                let run = runs.iter().find(|run| run.args == args);
                let journal = match run {
                    Some(run) => storage.list_workflow_journal(run.id).await.unwrap(),
                    None => Vec::new(),
                };
                panic!(
                    "saved slot workflow {key}: {error}; endpoint requests: {seen}; journal: {:?}",
                    journal
                        .iter()
                        .map(|entry| (&entry.kind, &entry.status, &entry.error_message))
                        .collect::<Vec<_>>()
                );
            }
        };
        assert_eq!(output, json!({"summary":"summary"}));
        let run = storage
            .list_workflow_runs(caller.id)
            .await
            .unwrap()
            .into_iter()
            .find(|run| run.args == args)
            .unwrap();
        let scope = run.models.catalogue_scope.as_ref().unwrap();
        assert_eq!(scope.topic_id, caller.id);
        assert_eq!(
            scope.agent_id.as_deref(),
            Some(calling_session.agent_id.as_str())
        );
        assert_eq!(run.models.roles["summary"].as_deref(), Some(key));
        let expected_wire = match key {
            "reserve:reserve-wire" => "scoped-wire",
            "topic-only" => "topic-only-wire",
            _ => "agent-only-wire",
        };
        assert_eq!(
            run.models
                .inherited_model
                .as_ref()
                .map(|model| model.model_id.as_str()),
            Some(expected_wire),
            "the run records which model the turn's key named"
        );
        let journal = storage.list_workflow_journal(run.id).await.unwrap();
        let calls: Vec<_> = journal
            .into_iter()
            .filter(|entry| entry.kind == "agent_call")
            .collect();
        assert_eq!(calls.len(), 4);
        for call in &calls {
            assert_eq!(call.request["catalogue_model"], key);
            let result = call.result.as_ref().unwrap();
            assert_eq!(result["served_model"], key);
            assert_eq!(result["provider_route"], "scoped");
        }
        let worker_id = calls[2].result.as_ref().unwrap()["session_id"].clone();
        assert_eq!(calls[3].result.as_ref().unwrap()["session_id"], worker_id);
        let worker = storage
            .get_session(serde_json::from_value(worker_id).unwrap())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(worker.selected_model_id.as_deref(), Some(key));
        assert_eq!(worker.topic_id, caller.id);
        assert_eq!(
            worker.permission_choice(),
            Some(crate::test_support::ASKS_BEFORE_CHANGES)
        );
    }
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 12);
    let (request_groups, _) = requests.as_chunks::<4>();
    for (requests, expected_model) in
        request_groups
            .iter()
            .zip(["scoped-wire", "topic-only-wire", "agent-only-wire"])
    {
        assert!(
            requests
                .iter()
                .all(|request| request["model"] == expected_model)
        );
    }
    endpoint_task.abort();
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
    let session = storage
        .create_session_with_dispatch_bounds(
            swage_storage::fixtures::new_session(survey.id),
            swage_storage::SessionDispatchBounds {
                agent_ids: vec!["dispatcher".into()],
                task_definition_ids: vec!["review".into()],
                tools: Some(vec!["memory_read".into()]),
                ..Default::default()
            },
        )
        .await
        .expect("session");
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
                limits_handed_on: None,
                held_by: None,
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
        Some(survey.id),
        None,
        None,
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
            Some(survey.id),
            None,
            None,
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
        Some(survey.id),
        None,
        None,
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

/// A worker of a run composed by a session's workflow step runs under that
/// session's preset, as a worker of the step's own run does.
#[tokio::test(flavor = "multi_thread")]
async fn a_composed_childs_workers_take_the_calling_sessions_preset() {
    use swage_storage::SessionStore;

    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let (state, _provider) = crate::workflow::test_support::scripted_state(
        &storage,
        vec![crate::workflow::test_support::scripted_text_output(
            "checked",
        )],
    );
    let topic = storage.general_scope().await.expect("general");
    let calling_session = storage
        .create_session(swage_storage::fixtures::new_session(topic.id))
        .await
        .unwrap();
    for (name, source) in [
        (
            "check",
            "return { answer: await agent('check the reply') };",
        ),
        ("review", "return await workflow('check', {});"),
    ] {
        storage
            .create_workflow_script(NewWorkflowScript {
                topic_id: topic.id,
                name: name.into(),
                description: String::new(),
                source: source.into(),
                delivery_grant: None,
                captured_sources_grant: Default::default(),
                authoring_session_id: None,
                limits_handed_on: None,
                held_by: None,
            })
            .await
            .expect("workflow");
    }
    storage
        .set_session_permission_preset(calling_session.id, crate::test_support::ASKS_BEFORE_CHANGES)
        .await
        .unwrap();

    let output = super::run_saved_workflow_for_slot(
        state.clone(),
        "review",
        serde_json::json!({}),
        std::time::Duration::from_secs(60),
        Some(calling_session.id),
        None,
        Some(topic.id),
        None,
        None,
        None,
    )
    .await
    .expect("the composed workflow completes");
    assert_eq!(output, serde_json::json!({"answer": "checked"}));

    let runs = storage.list_workflow_runs(topic.id).await.unwrap();
    let child = runs
        .iter()
        .find(|run| run.parent_run_id.is_some())
        .expect("the child run");
    assert_eq!(child.dispatching_session_id, None);
    let call = storage
        .list_workflow_journal(child.id)
        .await
        .unwrap()
        .into_iter()
        .find(|entry| entry.kind == "agent_call")
        .expect("the child's agent call");
    let worker_id = call.result.as_ref().unwrap()["session_id"].clone();
    let worker = storage
        .get_session(serde_json::from_value(worker_id).unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        worker.permission_choice(),
        Some(crate::test_support::ASKS_BEFORE_CHANGES)
    );
}

/// A graph with `step` added before context assembly and every other step
/// served by the kernel, made active.
async fn activate_with_step_before_assembly(state: &AppState, step: serde_json::Value) {
    use swage_protocol::client::turn_graph::{RevisionActivation, StepFiller, TurnGraph, TurnSlot};
    state.turn_graph.load().await.unwrap();
    let mut graph = TurnGraph::shipped();
    for step in &mut graph.steps {
        step.filler = StepFiller::Builtin;
    }
    let body = graph
        .steps
        .iter()
        .position(|step| step.slot == TurnSlot::ContextProgram)
        .unwrap();
    graph
        .steps
        .insert(body, serde_json::from_value(step).unwrap());
    let revision = state.turn_graph.propose(graph, None).await.unwrap();
    assert_eq!(
        revision.activation,
        RevisionActivation::Active,
        "{:?}",
        revision.failure
    );
}

/// A workflow serving a step before context assembly that asks a worker for
/// help runs once: the worker's own turn runs without that step, so it
/// starts no second run of it.
#[tokio::test(flavor = "multi_thread")]
async fn a_workflow_step_s_worker_does_not_start_the_step_again() {
    use serde_json::json;
    use swage_storage::SessionStore;

    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let (state, provider) = crate::workflow::test_support::scripted_state(
        &storage,
        vec![
            crate::workflow::test_support::scripted_text_output("looked"),
            crate::workflow::test_support::scripted_text_output("replied"),
        ],
    );
    let topic = storage.general_scope().await.expect("general");
    storage
        .create_workflow_script(NewWorkflowScript {
            topic_id: topic.id,
            name: "prepare".into(),
            description: String::new(),
            source: "await agent('look at the elements'); return args;".into(),
            delivery_grant: None,
            captured_sources_grant: Default::default(),
            authoring_session_id: None,
            limits_handed_on: None,
            held_by: None,
        })
        .await
        .expect("workflow");
    activate_with_step_before_assembly(
        &state,
        json!({
            "id": "prepare_context", "slot": "context_program", "position": "before",
            "filler": {"kind": "workflow", "name": "prepare"}
        }),
    )
    .await;
    let session = storage
        .create_session(swage_storage::fixtures::new_session(topic.id))
        .await
        .unwrap();
    swage_storage::ThreadStore::create(
        storage.as_ref(),
        swage_storage::NewThread {
            session_id: session.id,
            agent_id: session.agent_id.clone(),
        },
    )
    .await
    .unwrap();

    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::time::timeout(
        std::time::Duration::from_secs(60),
        crate::turn::process_turn(
            &state,
            session.id,
            None,
            crate::turn::TurnInput::from("hello"),
            tx,
            Arc::new(tokio::sync::Mutex::new(
                crate::subscription::SubscriptionState::new(true),
            )),
            None,
        ),
    )
    .await
    .expect("the turn ends without its step starting itself again")
    .unwrap();

    let runs = storage.list_workflow_runs(topic.id).await.unwrap();
    assert_eq!(runs.len(), 1, "{runs:?}");
    assert_eq!(runs[0].state, "completed");
    assert_eq!(
        runs[0].models.graph_step.as_deref(),
        Some("prepare_context")
    );
    assert_eq!(provider.requests.lock().unwrap().len(), 2);
}

/// Stopping a turn ends the wait on a workflow serving one of its steps, and
/// the run is cancelled rather than left holding a slot.
#[tokio::test(flavor = "multi_thread")]
async fn stopping_the_turn_cancels_a_workflow_step_s_run() {
    use crate::workflow::test_support::wait_for_run_state;
    use serde_json::json;
    use swage_storage::SessionStore;

    let (state, storage) = workflow_test_state();
    let topic = storage.general_scope().await.expect("topic");
    storage
        .create_workflow_script(NewWorkflowScript {
            topic_id: topic.id,
            name: "slow".into(),
            description: String::new(),
            source: "await wait({watches: [], timerMs: 30000}); return args;".into(),
            delivery_grant: None,
            captured_sources_grant: false,
            authoring_session_id: None,
            limits_handed_on: None,
            held_by: None,
        })
        .await
        .expect("workflow");
    let session = storage
        .create_session(swage_storage::fixtures::new_session(topic.id))
        .await
        .unwrap();
    let step: swage_protocol::client::turn_graph::TurnStep = serde_json::from_value(json!({
        "id": "slow_step", "slot": "context_program", "position": "before",
        "filler": {"kind": "workflow", "name": "slow"}
    }))
    .unwrap();
    let config = state.active_config();
    let provider: Arc<dyn swage_provider::LlmProvider> =
        Arc::new(crate::test_support::MockProvider::new(vec![]));
    let stop = tokio_util::sync::CancellationToken::new();
    let runner = crate::turn_graph::steps::StepRunner::for_turn(
        &state,
        "context_program",
        &crate::turn_graph::steps::StepTurn {
            config: &config,
            context: &crate::plugin::slot::slot_context(
                Some(session.id),
                &session.agent_id,
                std::path::Path::new("."),
            ),
            topic_id: topic.id,
            session_id: session.id,
            turn_id: uuid::Uuid::new_v4(),
            graph_revision: 1,
            provider: &provider,
            stop: Some(&crate::plugin::invocation::TurnStop::current(&stop)),
            failures: None,
        },
    );
    let stopper = {
        let stop = stop.clone();
        let storage = Arc::clone(&storage);
        tokio::spawn(async move {
            while storage
                .list_workflow_runs(topic.id)
                .await
                .unwrap()
                .is_empty()
            {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            stop.cancel();
        })
    };
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        runner.transform(
            crate::turn_graph::execution::StepInvocation {
                graph_revision: 1,
                step: &step,
            },
            None,
            json!({}),
            Ok,
        ),
    )
    .await
    .expect("the stop ends the wait");
    stopper.await.unwrap();
    let error = result.unwrap_err().to_string();
    assert!(error.contains("the turn was stopped"), "{error}");
    let run = storage
        .list_workflow_runs(topic.id)
        .await
        .unwrap()
        .remove(0);
    wait_for_run_state(&storage, run.id, "cancelled").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn stopping_a_step_on_either_side_of_run_creation() {
    use crate::workflow::staged_pauses::{
        PAUSE_AFTER_SLOT_START, PAUSE_BEFORE_SLOT_ENGINE_START, PAUSE_DURING_SLOT_MODEL_CAPTURE,
        workflow_pause_test_hook,
    };
    use crate::workflow::test_support::wait_for_run_state;
    use swage_storage::SessionStore;
    use tokio_util::sync::CancellationToken;

    for pause_point in [
        PAUSE_DURING_SLOT_MODEL_CAPTURE,
        PAUSE_BEFORE_SLOT_ENGINE_START,
    ] {
        let (state, storage) = workflow_test_state();
        let topic = storage.general_scope().await.unwrap();
        storage
            .create_workflow_script(NewWorkflowScript {
                topic_id: topic.id,
                name: "quick".into(),
                description: String::new(),
                source: r#"return await agent("should never run");"#.into(),
                delivery_grant: None,
                captured_sources_grant: false,
                authoring_session_id: None,
                limits_handed_on: None,
                held_by: None,
            })
            .await
            .unwrap();
        let session = storage
            .create_session(swage_storage::fixtures::new_session(topic.id))
            .await
            .unwrap();
        let staged = workflow_pause_test_hook::install(pause_point, session.id);
        let settled = workflow_pause_test_hook::install(PAUSE_AFTER_SLOT_START, session.id);
        let stop = CancellationToken::new();
        let mut run = Box::pin(super::run_saved_workflow_for_slot(
            state.clone(),
            "quick",
            serde_json::Value::Null,
            std::time::Duration::from_secs(10),
            Some(session.id),
            None,
            Some(topic.id),
            None,
            Some("quick_step"),
            Some(&stop),
        ));
        let runs = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::select! {
                biased;
                result = &mut run => panic!("step settled before Stop: {result:?}"),
                permit = staged.entered.acquire() => permit.unwrap().forget(),
            }
            let runs = storage.list_workflow_runs(topic.id).await.unwrap();
            assert_eq!(
                runs.len(),
                usize::from(pause_point == PAUSE_BEFORE_SLOT_ENGINE_START)
            );
            stop.cancel();
            // The turn drops its step at Stop. Do that before releasing the
            // starter, which may immediately return its own stopped error.
            drop(run);
            staged.release.add_permits(1);
            settled.entered.acquire().await.unwrap().forget();
            settled.release.add_permits(1);
            runs
        })
        .await
        .expect("step and starter settle");
        if let Some(run) = runs.first() {
            wait_for_run_state(&storage, run.id, "cancelled").await;
            let journal = storage.list_workflow_journal(run.id).await.unwrap();
            assert!(!journal.iter().any(|entry| entry.kind == "agent_call"));
        } else {
            assert!(
                storage
                    .list_workflow_runs(topic.id)
                    .await
                    .unwrap()
                    .is_empty()
            );
            assert!(state.active_workflow_runs.lock().await.is_empty());
        }
    }
}

/// A step whose turn stops while its run is being prepared says the turn was
/// stopped, whether its wait is dropped or awaited to the end, and leaves no
/// run behind.
#[tokio::test(flavor = "multi_thread")]
async fn a_step_stopped_while_its_run_starts_says_the_turn_was_stopped() {
    use crate::workflow::staged_pauses::{
        PAUSE_DURING_SLOT_MODEL_CAPTURE, workflow_pause_test_hook,
    };
    use swage_storage::SessionStore;
    use tokio_util::sync::CancellationToken;

    let (state, storage) = workflow_test_state();
    let topic = storage.general_scope().await.unwrap();
    storage
        .create_workflow_script(NewWorkflowScript {
            topic_id: topic.id,
            name: "quick".into(),
            description: String::new(),
            source: r#"return await agent("should never run");"#.into(),
            delivery_grant: None,
            captured_sources_grant: false,
            authoring_session_id: None,
            limits_handed_on: None,
            held_by: None,
        })
        .await
        .unwrap();
    let session = storage
        .create_session(swage_storage::fixtures::new_session(topic.id))
        .await
        .unwrap();
    let staged = workflow_pause_test_hook::install(PAUSE_DURING_SLOT_MODEL_CAPTURE, session.id);
    let stop = CancellationToken::new();
    let stopper = {
        let stop = stop.clone();
        async move {
            staged.entered.acquire().await.unwrap().forget();
            stop.cancel();
            staged.release.add_permits(1);
        }
    };
    let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::join!(
            super::run_saved_workflow_for_slot(
                state.clone(),
                "quick",
                serde_json::Value::Null,
                std::time::Duration::from_secs(10),
                Some(session.id),
                None,
                Some(topic.id),
                None,
                Some("quick_step"),
                Some(&stop),
            ),
            stopper,
        )
    })
    .await
    .expect("the stopped start settles");

    assert_eq!(result.unwrap_err().to_string(), "the turn was stopped");
    assert!(
        storage
            .list_workflow_runs(topic.id)
            .await
            .unwrap()
            .is_empty()
    );
}

/// A workflow filling a step that throws says why in its own words: the
/// step's failure carries the thrown message apart from the account that
/// names the workflow, which only the step's record keeps.
#[tokio::test(flavor = "multi_thread")]
async fn a_workflow_step_that_throws_is_told_in_its_own_words() {
    use serde_json::json;
    use swage_storage::SessionStore;

    let (state, storage) = workflow_test_state();
    let topic = storage.general_scope().await.expect("topic");
    storage
        .create_workflow_script(NewWorkflowScript {
            topic_id: topic.id,
            name: "signed_only".into(),
            description: String::new(),
            source: "throw new Error(\"Only signed reports may be read\");".into(),
            delivery_grant: None,
            captured_sources_grant: false,
            authoring_session_id: None,
            limits_handed_on: None,
            held_by: None,
        })
        .await
        .expect("workflow");
    let session = storage
        .create_session(swage_storage::fixtures::new_session(topic.id))
        .await
        .unwrap();
    let step: swage_protocol::client::turn_graph::TurnStep = serde_json::from_value(json!({
        "id": "signed_check", "slot": "tool_dispatch", "position": "before",
        "filler": {"kind": "workflow", "name": "signed_only"}
    }))
    .unwrap();
    let config = state.active_config();
    let provider: Arc<dyn swage_provider::LlmProvider> =
        Arc::new(crate::test_support::MockProvider::new(vec![]));
    let runner = crate::turn_graph::steps::StepRunner::for_turn(
        &state,
        "tool_dispatch",
        &crate::turn_graph::steps::StepTurn {
            config: &config,
            context: &crate::plugin::slot::slot_context(
                Some(session.id),
                &session.agent_id,
                std::path::Path::new("."),
            ),
            topic_id: topic.id,
            session_id: session.id,
            turn_id: uuid::Uuid::new_v4(),
            graph_revision: 1,
            provider: &provider,
            stop: None,
            failures: None,
        },
    );

    let failure = runner
        .transform(
            crate::turn_graph::execution::StepInvocation {
                graph_revision: 1,
                step: &step,
            },
            None,
            json!({ "call_id": "a", "name": "file_read", "arguments": {} }),
            Ok,
        )
        .await
        .unwrap_err();

    assert_eq!(
        failure.reason(),
        Some("Error: Only signed reports may be read"),
        "{failure}"
    );
    let recorded = failure.to_string();
    assert!(
        recorded.contains("signed_check") && recorded.contains("signed_only"),
        "the record keeps the step and the workflow: {recorded}"
    );
}

/// A workflow filling a step of a delegated child's turn, where the child
/// runs on a model another agent's own catalogue handed it, works from that
/// catalogue: its unnamed worker reaches the handed model's endpoint, and
/// the run's light work reads the child's own configuration.
#[tokio::test(flavor = "multi_thread")]
async fn a_step_run_for_a_handed_model_works_from_the_catalogue_it_came_from() {
    use swage_storage::SessionStore;

    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let mut config = crate::workflow::test_support::workflow_test_config();
    config.models.entries.insert(
        "install-default".into(),
        swage_config::ModelEndpointConfig {
            provider_id: config.providers.default.clone(),
            model_id: "install-default-wire".into(),
            ..Default::default()
        },
    );
    config.models.default = "install-default".into();
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(crate::test_support::MockProvider::new(vec![])),
        crate::test_support::with_mock_provider_entries(config),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let (url, bodies) =
        crate::test_support::spawn_rejecting_capture_endpoint("/v1/chat/completions").await;
    let root_dir = swage_core::ScopeLocation::General.agent_dir(&state.config_root, "root");
    std::fs::create_dir_all(&root_dir).expect("root agent directory");
    std::fs::write(
        root_dir.join("config.toml"),
        format!(
            "[providers.entries.own]\nprotocol = \"openai\"\nbase_url = {url:?}\n\n\
             [models.entries.own-model]\nprovider_id = \"own\"\nmodel_id = \"own-wire\"\n"
        ),
    )
    .expect("root agent configuration");
    let child = storage
        .create_session_with_runtime(
            swage_storage::fixtures::new_session(topic.id),
            swage_storage::SessionRuntime {
                delegated_selection: Some(swage_storage::DelegatedSelection {
                    model_key: "own-model".into(),
                    model_id: "own-wire".into(),
                    model: Some(Box::new(swage_config::ModelEndpointConfig {
                        provider_id: "own".into(),
                        model_id: "own-wire".into(),
                        ..Default::default()
                    })),
                    preset: None,
                    effort: None,
                    prompt: None,
                    model_source: Some(swage_storage::DelegatedModelSource::Conversation),
                    provider_scope: Some(swage_storage::ModelProviderScope {
                        topic_id: topic.id,
                        agent_id: "root".into(),
                    }),
                }),
                ..Default::default()
            },
        )
        .await
        .expect("child session");
    storage
        .create_workflow_script(NewWorkflowScript {
            topic_id: topic.id,
            name: "step-summary".into(),
            description: String::new(),
            source: "return await agent('Summarise this');".into(),
            delivery_grant: None,
            captured_sources_grant: false,
            authoring_session_id: None,
            limits_handed_on: None,
            held_by: None,
        })
        .await
        .expect("workflow");

    let _ = super::run_saved_workflow_for_slot(
        state.clone(),
        "step-summary",
        serde_json::Value::Null,
        std::time::Duration::from_secs(60),
        Some(child.id),
        None,
        Some(topic.id),
        Some("own-model".into()),
        None,
        None,
    )
    .await;

    let run = storage
        .list_workflow_runs(topic.id)
        .await
        .expect("runs")
        .pop()
        .expect("the run");
    let scope_agent = |scope: Option<&swage_storage::WorkflowCatalogueScope>| {
        scope.and_then(|scope| scope.agent_id.clone())
    };
    assert_eq!(
        scope_agent(run.models.catalogue_scope.as_ref()),
        Some(child.agent_id.clone())
    );
    assert_eq!(
        scope_agent(run.models.inherited_scope.as_ref()).as_deref(),
        Some("root")
    );
    assert_eq!(run.models.inherited.as_deref(), Some("own-model"));
    let wire = crate::workflow::run_projection::run_wire(run.clone())
        .expect("wire run")
        .models;
    assert_eq!(
        wire.catalogue_agent_id,
        scope_agent(run.models.catalogue_scope.as_ref())
    );
    assert_eq!(wire.inherited_agent_id.as_deref(), Some("root"));
    assert!(wire.inherited_topic_id.is_some());
    let bodies = bodies.lock().expect("bodies");
    assert_eq!(
        bodies.len(),
        1,
        "the handed model's endpoint serves the worker"
    );
    assert_eq!(bodies[0]["model"], "own-wire");
}

/// Save `source` as a general workflow named `name` and run it for a step
/// of `session`'s turn on `turn_model`.
async fn step_run(
    catalogues: &SharedKeyCatalogues,
    name: &str,
    source: &str,
    session: uuid::Uuid,
    turn_model: &str,
) -> Result<serde_json::Value, String> {
    catalogues
        .storage
        .create_workflow_script(NewWorkflowScript {
            topic_id: catalogues.topic_id,
            name: name.into(),
            description: String::new(),
            source: source.into(),
            delivery_grant: None,
            captured_sources_grant: false,
            authoring_session_id: None,
            limits_handed_on: None,
            held_by: None,
        })
        .await
        .expect("workflow");
    super::run_saved_workflow_for_slot(
        catalogues.state.clone(),
        name,
        serde_json::Value::Null,
        std::time::Duration::from_secs(60),
        Some(session),
        None,
        Some(catalogues.topic_id),
        Some(turn_model.into()),
        None,
        None,
    )
    .await
    .map_err(|failure| failure.to_string())
}

/// A step's run reads every model it names in the catalogue of the
/// conversation whose turn it serves, never in the one that conversation's
/// model came from: on a call, and through a model role.
#[tokio::test(flavor = "multi_thread")]
async fn a_step_runs_names_are_read_in_its_conversations_own_catalogue() {
    let cases = [
        (
            "a call naming a model",
            "return await agent('x', {model: 'shared'});",
        ),
        (
            "a call on a model role",
            "export const meta = {\"modelRoles\": {\"r\": {\"defaultModel\": \"shared\"}}};\n\
             return await agent('x', {model: workerModel('r')});",
        ),
    ];
    for (case, source) in cases {
        let catalogues = SharedKeyCatalogues::new().await;
        let child = catalogues.child.id;
        let _ = step_run(&catalogues, "step-names", source, child, "handed").await;
        catalogues.assert_only_the_childs_catalogue_served(case);
    }
}

/// A step's run for a conversation whose model is no longer offered where
/// it came from as the model it is on is refused by that model's name, and
/// nothing it would do reaches a model, the Default included.
#[tokio::test(flavor = "multi_thread")]
async fn a_step_run_for_a_withdrawn_conversation_model_is_refused_by_name() {
    use crate::workflow::test_support::Withdrawal;
    let cases = [
        (true, Withdrawal::SwitchedOff),
        (true, Withdrawal::Reassigned),
        (true, Withdrawal::EverythingSwitchedOff),
        (false, Withdrawal::SwitchedOff),
        (false, Withdrawal::EverythingSwitchedOff),
    ];
    for (handed, withdrawal) in cases {
        let case = format!("handed {handed}, {withdrawal:?}");
        let catalogues = SharedKeyCatalogues::new().await;
        let (session, key) = if handed {
            catalogues.withdraw_handed_model(withdrawal);
            (catalogues.child.id, "handed")
        } else {
            let session = catalogues.conversation_on_its_own_shared_model().await;
            catalogues.withdraw_the_childs_shared_model(withdrawal);
            (session, "shared")
        };

        let refused = step_run(
            &catalogues,
            "step-unnamed",
            "return await agent('x');",
            session,
            key,
        )
        .await
        .expect_err("the step is refused");

        assert!(
            refused.contains(&format!("'{key}'")) && refused.contains(withdrawal.reason()),
            "{case}: {refused}"
        );
        catalogues.assert_nothing_served(&case);
    }
}

/// A run no conversation started reads the models its script names in its
/// topic's workflow catalogue, never in the catalogue of the agent a call
/// is addressed to, and its record says which catalogue that was.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_no_conversation_started_reads_its_names_in_the_topics_workflow_catalogue() {
    use crate::workflow::test_support::{ScriptedRecordingProvider, scripted_text_output};
    let catalogues = SharedKeyCatalogues::answering().await;
    // The running provider serves the installation's own entries in process.
    let running = std::sync::Arc::new(ScriptedRecordingProvider {
        outputs: std::sync::Mutex::new(vec![scripted_text_output("done")].into()),
        requests: std::sync::Mutex::default(),
    });
    catalogues.state.replace_runtime(
        catalogues.state.active_config(),
        running.clone(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
    );
    let agent = catalogues.child.agent_id.clone();
    let url = catalogues.root_url();
    catalogues.agent_layer(
        &agent,
        &format!(
            "[providers.entries.own]\nprotocol = \"openai\"\nbase_url = {url:?}\n\n\
             [models.entries.install-default]\nprovider_id = \"own\"\nmodel_id = \"agents-wire\"\n"
        ),
    );
    let api = crate::workflow::test_support::WorkflowTestApi::start(catalogues.state.clone()).await;

    let started = api
        .start_inline(
            catalogues.topic_id,
            swage_protocol::client::workflow::StartInlineWorkflowRunRequest {
                source: format!(
                    "return await agent('x', {{agent: {agent:?}, model: 'install-default'}});"
                ),
                args: serde_json::Value::Null,
                budget: None,
            },
        )
        .await;
    crate::workflow::test_support::wait_for_terminal(&catalogues.state, started.id).await;

    let asked: Vec<_> = running
        .requests
        .lock()
        .expect("requests")
        .iter()
        .map(|request| request.model.clone())
        .collect();
    assert_eq!(asked, [Some("default-wire".to_owned())]);
    assert_eq!(
        crate::workflow::test_support::served_models(&catalogues.root_endpoint),
        Vec::<String>::new(),
        "the addressed agent's own entry of that name is not used"
    );
    let models = api.detail(started.id).await.run.models;
    assert_eq!(models.catalogue_topic_id, Some(catalogues.topic_id));
    assert_eq!(models.catalogue_agent_id, None);
    assert_eq!(models.inherited_topic_id, None);
}

/// Two independent workers can each try their key once. A fallback
/// using that same account must not send it a second time.
#[tokio::test(flavor = "multi_thread")]
async fn a_worker_and_its_fallback_share_a_refusal() {
    let (url, received) = crate::test_support::spawn_endpoint_refusing_every_key().await;
    let (state, storage) = workflow_test_state();
    let topic = storage.general_scope().await.unwrap();
    crate::settings::save_settings(
        &state,
        serde_json::from_value(serde_json::json!({
            "default_provider": "local",
            "providers": {"local": {"protocol":"openai","api":"chat_completions","base_url":url}},
            "default_model":"local:chat",
            "models":{
                "local:chat":{"provider_id":"local","model_id":"chat","aliases":[]},
                "local:other":{"provider_id":"local","model_id":"other","aliases":[]}
            },
            "generation_presets":{}
        }))
        .unwrap(),
    )
    .await
    .unwrap();
    let Json(run) = start_inline_run(
        State(state.clone()),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source: r#"
            const errors = [];
            for (const task of ["first", "second"]) {
                try { await agent(task, {model:"local:chat",fallbackModel:"local:other"}); }
                catch (e) { errors.push(e.message); }
            }
            return errors;
        "#
            .into(),
            args: serde_json::Value::Null,
            budget: None,
        }),
    )
    .await
    .unwrap();
    crate::workflow::test_support::wait_for_terminal(&state, run.id).await;
    let result = storage.get_workflow_run(run.id).await.unwrap().unwrap();
    let failures = result.final_output.unwrap();
    assert_eq!(failures.as_array().map(Vec::len), Some(2), "{failures}");
    assert_eq!(
        received.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "{failures}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_workflow_started_by_an_agent_keeps_its_turns_refusal() {
    use crate::workflow::{GatewayWorkflowLauncher, WorkflowLauncher};
    use swage_storage::SessionStore as _;
    let (url, received) = crate::test_support::spawn_endpoint_refusing_every_key().await;
    let (state, storage) = workflow_test_state();
    let topic = storage.general_scope().await.unwrap();
    let session = storage
        .create_session(swage_storage::fixtures::new_session(topic.id))
        .await
        .unwrap();
    crate::test_support::save_one_model_at(&state, &url).await;
    let launcher = GatewayWorkflowLauncher::new(state);
    swage_provider::live_work::LiveWork::default()
        .within(async {
            for _ in 0..2 {
                let result = launcher
                    .start_inline(
                        session.id,
                        "return await agent('task');",
                        serde_json::json!({}),
                        None,
                        true,
                    )
                    .await
                    .unwrap();
                assert_eq!(result["workers_dispatched"], 1, "{result}");
            }
        })
        .await;
    assert_eq!(received.load(std::sync::atomic::Ordering::SeqCst), 1);
}

/// The workers of a run that serves a turn's step are part of that turn's
/// work. Those of a run started on its own are each their own.
#[tokio::test(flavor = "multi_thread")]
async fn a_key_refused_to_one_worker_of_a_step_run_is_not_sent_by_the_next() {
    use swage_storage::SessionStore as _;
    let (url, received) = crate::test_support::spawn_endpoint_refusing_every_key().await;
    let root = tempfile::tempdir().unwrap();
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let general = storage.general_scope().await.expect("general");
    let session = storage
        .create_session(swage_storage::fixtures::new_session(general.id))
        .await
        .unwrap();
    let state = AppState::new_with_config_root(
        storage.clone(),
        storage.clone(),
        Arc::new(crate::test_support::MockProvider::new(vec![])),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
        root.path().to_path_buf(),
    );
    crate::test_support::save_one_model_at(&state, &url).await;
    for (name, source) in [
        (
            "reader",
            "try { await agent('child'); } catch (e) { return e.message; }",
        ),
        (
            "two-readers",
            r#"
                const failures = [];
                for (const task of ["first", "second"]) {
                    try { await agent(task); } catch (error) { failures.push(error.message); }
                }
                failures.push(await workflow("reader", {}));
                return failures;
            "#,
        ),
    ] {
        storage
            .create_workflow_script(NewWorkflowScript {
                topic_id: general.id,
                name: name.into(),
                description: String::new(),
                source: source.into(),
                delivery_grant: None,
                captured_sources_grant: false,
                authoring_session_id: None,
                limits_handed_on: None,
                held_by: None,
            })
            .await
            .expect("workflow");
    }
    let failures = swage_provider::live_work::LiveWork::default()
        .within(super::run_saved_workflow_for_slot(
            state,
            "two-readers",
            serde_json::json!({}),
            std::time::Duration::from_secs(60),
            Some(session.id),
            None,
            Some(general.id),
            None,
            None,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(failures.as_array().map(Vec::len), Some(3), "{failures}");
    assert_eq!(received.load(std::sync::atomic::Ordering::SeqCst), 1);
}
