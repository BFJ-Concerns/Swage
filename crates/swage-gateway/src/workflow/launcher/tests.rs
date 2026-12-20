use std::sync::Arc;

use axum::extract::State;
use serde_json::Value;
use swage_storage::{
    NewSession, NewWorkflowScript, SessionStore, SqliteStorage, Storage, TaskDefinitionStore,
    TopicStore, WorkflowStore,
};
use uuid::Uuid;

use super::{GatewayWorkflowLauncher, WorkflowLauncher};

use crate::error::Path;
use crate::state::AppState;
use crate::test_support::NamedTool;
use crate::workflow::cancellation::cancel_run;
use crate::workflow::test_support::{
    ScriptedRecordingProvider, research_sweep_id, research_sweep_source, scripted_state,
    scripted_text_output, wait_for_terminal, workflow_test_state,
};

#[tokio::test(flavor = "multi_thread")]
async fn workflow_tool_name_resolution_reaches_a_shipped_carried_workflow() {
    let (state, storage) = workflow_test_state();
    let topic = storage.general_scope().await.expect("topic");
    let session = storage
        .create_session(NewSession {
            ..swage_storage::fixtures::new_session(topic.id)
        })
        .await
        .expect("session");
    let _skill_root = crate::skill::TestSkillRootGuard::empty(session.id);

    let started = GatewayWorkflowLauncher::new(state.clone())
        .start_by_name(session.id, "research-sweep", Value::Null, None, false)
        .await
        .expect("shipped name resolution");
    let run_id: Uuid = serde_json::from_value(started["id"].clone()).expect("run id");
    wait_for_terminal(&state, run_id).await;
    let run = storage
        .get_workflow_run(run_id)
        .await
        .expect("run query")
        .expect("run");
    assert_eq!(run.script_id, Some(research_sweep_id(topic.id)));
    assert_eq!(run.script_name.as_deref(), Some("research-sweep"));
    assert_eq!(run.script_version, Some(1));
    assert_eq!(run.carrying_skill.as_deref(), Some("research"));
    assert_eq!(run.source.as_deref(), Some(research_sweep_source()));

    // Starting it activated the skill that carries it, and the result says so.
    assert_eq!(started["activated_skill"], "research");
    let active =
        swage_storage::SkillActivationStore::list_active_skills(storage.as_ref(), session.id)
            .await
            .expect("active skills");
    assert!(active.iter().any(|skill| skill.skill_name == "research"));

    // A second start finds the skill already active and activates nothing.
    let again = GatewayWorkflowLauncher::new(state.clone())
        .start_by_name(session.id, "research-sweep", Value::Null, None, false)
        .await
        .expect("second start");
    assert!(again["activated_skill"].is_null(), "{again}");
    let again_id: Uuid = serde_json::from_value(again["id"].clone()).expect("run id");
    wait_for_terminal(&state, again_id).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wait_that_ends_before_its_run_returns_the_run_still_running() {
    let _guard = crate::test_support::SwageHomeGuard::new();
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let session = storage
        .create_session(swage_storage::fixtures::new_session(topic.id))
        .await
        .expect("session");
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(crate::test_support::PendingProvider),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );

    let result = GatewayWorkflowLauncher::new(state.clone())
        .with_wait_limit(std::time::Duration::from_millis(500))
        .start_inline(
            session.id,
            "return await agent('work that outlasts the wait');",
            Value::Null,
            None,
            true,
        )
        .await
        .expect("a wait that ends is not a failed call");

    let run_id: Uuid = serde_json::from_value(result["id"].clone()).expect("run id");
    assert_eq!(result["state"], "running");
    assert_eq!(result["view_url"], format!("/workflow-runs/{run_id}"));
    let run = storage
        .get_workflow_run(run_id)
        .await
        .expect("run query")
        .expect("run");
    assert_eq!(run.state, "running", "the run goes on after the wait ends");
    cancel_run(State(state.clone()), Path(run_id))
        .await
        .expect("stop the run");
    wait_for_terminal(&state, run_id).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn workflow_launches_carry_task_bounds_and_fail_closed_when_the_task_disappears() {
    let _guard = crate::test_support::SwageHomeGuard::new();
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    storage
        .upsert_task_definition(swage_storage::NewTaskDefinition {
            id: "restricted".into(),
            instructions: "Remain within the restricted task.".into(),
            model_id: None,
            tool_permissions: Some(serde_json::json!({
                "allow": [], "deny": [], "bundles": {}, "require_approval": []
            })),
            output_schema: None,
            output_max_retries: None,
        })
        .await
        .expect("store task definition");
    let source = "return await agent('bounded workflow work');";
    storage
        .create_workflow_script(NewWorkflowScript {
            topic_id: topic.id,
            name: "bounded-workflow".into(),
            description: String::new(),
            source: source.into(),
            delivery_grant: None,
            captured_sources_grant: Default::default(),
            authoring_session_id: None,
        })
        .await
        .expect("store workflow");
    let session = storage
        .create_session_with_dispatch_bounds(
            swage_storage::fixtures::new_session(topic.id),
            swage_storage::SessionDispatchBounds {
                task_definition_id: Some("restricted".into()),
                ..Default::default()
            },
        )
        .await
        .expect("session");
    let _skill_root = crate::skill::TestSkillRootGuard::empty(session.id);
    let provider = Arc::new(ScriptedRecordingProvider {
        outputs: std::sync::Mutex::new(std::collections::VecDeque::from([scripted_text_output(
            "bounded work completed",
        )])),
        requests: std::sync::Mutex::new(Vec::new()),
    });
    let config = swage_config::ResolvedConfig {
        runtime: swage_protocol::client::runtime_settings::RuntimeSettings {
            tools: swage_config::ToolConfig {
                permissions: swage_config::ToolPermissionConfig {
                    allow: vec!["shell".into()],
                    ..Default::default()
                },
                ..Default::default()
            },
            ..Default::default()
        },
        ..Default::default()
    };
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::clone(&provider) as Arc<dyn swage_provider::LlmProvider>,
        config,
        crate::tool::ToolDispatcher::allow_all(vec![
            Arc::new(NamedTool::new("shell")) as Arc<dyn crate::tool::Tool>
        ]),
        None,
    );

    let started = GatewayWorkflowLauncher::new(state.clone())
        .start_by_name(session.id, "bounded-workflow", Value::Null, None, false)
        .await
        .expect("start task-bounded workflow");
    let run_id: Uuid = serde_json::from_value(started["id"].clone()).expect("run id");
    wait_for_terminal(&state, run_id).await;
    let run = storage
        .get_workflow_run(run_id)
        .await
        .expect("run query")
        .expect("run");
    assert_eq!(run.dispatch_bound_task_definition_ids, vec!["restricted"]);
    assert_eq!(run.state, "completed");
    let journal = storage
        .list_workflow_journal(run_id)
        .await
        .expect("journal");
    let worker_session_id = journal[0].result.as_ref().unwrap()["session_id"]
        .as_str()
        .and_then(|id| Uuid::parse_str(id).ok())
        .expect("worker session id");
    let worker_session = storage
        .get_session(worker_session_id)
        .await
        .expect("worker session query")
        .expect("worker session");
    assert_eq!(
        worker_session.dispatch_bounds.task_definition_ids,
        ["restricted"]
    );
    assert!(
        provider.requests.lock().expect("requests")[0]
            .tool_definitions
            .is_empty(),
        "the caller's task overlay must remove shell from the workflow worker"
    );

    assert!(
        storage
            .delete_task_definition("restricted")
            .await
            .expect("delete task definition")
    );
    let started = GatewayWorkflowLauncher::new(state.clone())
        .start_by_name(session.id, "bounded-workflow", Value::Null, None, false)
        .await
        .expect("start workflow with stale task bound");
    let stale_run_id: Uuid = serde_json::from_value(started["id"].clone()).expect("stale run id");
    wait_for_terminal(&state, stale_run_id).await;
    let stale_run = storage
        .get_workflow_run(stale_run_id)
        .await
        .expect("stale run query")
        .expect("stale run");
    assert_eq!(stale_run.state, "failed");
    assert!(
        stale_run
            .error_message
            .as_deref()
            .is_some_and(|error| error.contains("no task definition 'restricted' exists"))
    );
    assert_eq!(
        provider.requests.lock().expect("requests").len(),
        1,
        "a missing inherited task bound must fail before provider dispatch"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn workflow_launches_preserve_call_scoped_tools_through_nested_runs() {
    let _guard = crate::test_support::SwageHomeGuard::new();
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    storage
        .create_workflow_script(NewWorkflowScript {
            topic_id: topic.id,
            name: "inner-bounded".into(),
            description: String::new(),
            source: "return await agent('nested bounded work');".into(),
            delivery_grant: None,
            captured_sources_grant: Default::default(),
            authoring_session_id: None,
        })
        .await
        .expect("store inner workflow");
    storage
        .create_workflow_script(NewWorkflowScript {
            topic_id: topic.id,
            name: "outer-bounded".into(),
            description: String::new(),
            source: "return await workflow('inner-bounded', {});".into(),
            delivery_grant: None,
            captured_sources_grant: Default::default(),
            authoring_session_id: None,
        })
        .await
        .expect("store outer workflow");
    let session = storage
        .create_session_with_dispatch_bounds(
            swage_storage::fixtures::new_session(topic.id),
            swage_storage::SessionDispatchBounds {
                tools: Some(vec!["workflow_run".into()]),
                ..Default::default()
            },
        )
        .await
        .expect("call-scoped worker session");
    let _skill_root = crate::skill::TestSkillRootGuard::empty(session.id);
    let provider = Arc::new(ScriptedRecordingProvider {
        outputs: std::sync::Mutex::new(std::collections::VecDeque::from([scripted_text_output(
            "nested bounded work completed",
        )])),
        requests: std::sync::Mutex::new(Vec::new()),
    });
    let config = swage_config::ResolvedConfig {
        runtime: swage_protocol::client::runtime_settings::RuntimeSettings {
            tools: swage_config::ToolConfig {
                permissions: swage_config::ToolPermissionConfig {
                    allow: vec!["workflow_run".into(), "shell".into()],
                    ..Default::default()
                },
                ..Default::default()
            },
            ..Default::default()
        },
        ..Default::default()
    };
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::clone(&provider) as Arc<dyn swage_provider::LlmProvider>,
        config,
        crate::tool::ToolDispatcher::allow_all(vec![
            Arc::new(crate::tool::workflow_run::WorkflowRunTool) as Arc<dyn crate::tool::Tool>,
            Arc::new(NamedTool::new("shell")) as Arc<dyn crate::tool::Tool>,
        ]),
        None,
    );

    let started = GatewayWorkflowLauncher::new(state.clone())
        .start_by_name(session.id, "outer-bounded", Value::Null, None, false)
        .await
        .expect("launch workflow from call-scoped worker");
    let parent_id: Uuid = serde_json::from_value(started["id"].clone()).expect("run id");
    wait_for_terminal(&state, parent_id).await;

    let runs = storage
        .list_workflow_runs(topic.id)
        .await
        .expect("workflow runs");
    assert_eq!(runs.len(), 2);
    assert!(runs.iter().all(|run| {
        run.workflow_call_tools.as_deref() == Some(["workflow_run".to_string()].as_slice())
    }));
    let request = provider
        .requests
        .lock()
        .expect("requests")
        .first()
        .cloned()
        .expect("nested worker request");
    let advertised_tools = request
        .tool_definitions
        .iter()
        .map(|definition| definition["name"].as_str().expect("tool name"))
        .collect::<Vec<_>>();
    assert_eq!(advertised_tools, vec!["workflow_run"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn run_accounts_start_with_wait_returns_the_settled_run() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let (state, _) = scripted_state(&storage, vec![]);
    let session = storage
        .create_session(swage_storage::fixtures::new_session(topic.id))
        .await
        .expect("session");
    let launcher = GatewayWorkflowLauncher::new(state);
    for (source, expected) in [
        ("return 42;", "completed"),
        ("await agent('bad', {bogusOption: true});", "failed"),
    ] {
        let result = launcher
            .start_inline(session.id, source, Value::Null, None, true)
            .await
            .expect("start");
        assert_eq!(result["state"], expected);
        if expected == "completed" {
            assert_eq!(result["final_output"], 42);
            assert_eq!(result["workers_dispatched"], 0);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_conversations_inline_start_checks_its_header_schema() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let (state, _) = scripted_state(&storage, vec![]);
    let session = storage
        .create_session(swage_storage::fixtures::new_session(topic.id))
        .await
        .expect("session");
    let launcher = GatewayWorkflowLauncher::new(state);
    let source = r#"export const meta = { argumentSchema: {"type":"object","required":["task"],"properties":{"task":{"type":"string"}}} }; return args.task;"#;

    let error = launcher
        .start_inline(
            session.id,
            source,
            serde_json::json!({ "task": 42 }),
            None,
            true,
        )
        .await
        .expect_err("arguments the header refuses must be rejected");
    assert!(
        error.contains("/task"),
        "the refusal names the failing field: {error}"
    );
    let result = launcher
        .start_inline(
            session.id,
            source,
            serde_json::json!({ "task": "go" }),
            None,
            true,
        )
        .await
        .expect("conforming arguments start");
    assert_eq!(result["final_output"], "go");
}

/// A workflow a conversation starts runs its workers that name no model on
/// the model the conversation is on, not on the Default.
#[tokio::test(flavor = "multi_thread")]
async fn a_conversations_workflow_workers_run_on_the_conversations_model() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let provider = Arc::new(ScriptedRecordingProvider {
        outputs: std::sync::Mutex::new(std::collections::VecDeque::from([scripted_text_output(
            "summarised",
        )])),
        requests: std::sync::Mutex::new(Vec::new()),
    });
    let mut config = crate::workflow::test_support::workflow_test_config();
    let provider_id = config.providers.default.clone();
    for key in ["install-default", "conversation"] {
        config.models.entries.insert(
            key.into(),
            swage_config::ModelEndpointConfig {
                provider_id: provider_id.clone(),
                model_id: format!("{key}-wire"),
                ..Default::default()
            },
        );
    }
    config.models.default = "install-default".into();
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::clone(&provider) as Arc<dyn swage_provider::LlmProvider>,
        crate::test_support::with_mock_provider_entries(config),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let session = storage
        .create_session(swage_storage::fixtures::new_session(topic.id))
        .await
        .expect("session");
    storage
        .set_session_selected_model(session.id, Some("conversation".into()))
        .await
        .expect("choose the conversation's model");

    let result = GatewayWorkflowLauncher::new(state)
        .start_inline(
            session.id,
            "return await agent('Summarise this');",
            Value::Null,
            None,
            true,
        )
        .await
        .expect("start");

    assert_eq!(result["state"], "completed", "{result}");
    let run = storage
        .list_workflow_runs(topic.id)
        .await
        .expect("runs")
        .pop()
        .expect("the run");
    assert_eq!(run.models.inherited.as_deref(), Some("conversation"));
    let call = storage
        .list_workflow_journal(run.id)
        .await
        .expect("journal")
        .into_iter()
        .find(|entry| entry.kind == "agent_call")
        .expect("the worker's call");
    assert_eq!(
        call.result.as_ref().expect("result")["served_model"],
        "conversation"
    );
    assert_eq!(
        provider.requests.lock().expect("requests")[0]
            .model
            .as_deref(),
        Some("conversation-wire")
    );
}

/// A delegated child on a model it was handed from another agent's own
/// catalogue starts a workflow: the run works from that catalogue, its
/// unnamed worker reaches that model's endpoint, and the worker's own
/// delegations would run on the same model and endpoint.
#[tokio::test(flavor = "multi_thread")]
async fn a_delegated_childs_workflow_runs_on_the_model_it_was_handed() {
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

    GatewayWorkflowLauncher::new(state.clone())
        .start_inline(
            child.id,
            "return await agent('Summarise this');",
            Value::Null,
            None,
            true,
        )
        .await
        .expect("start");

    let run = storage
        .list_workflow_runs(topic.id)
        .await
        .expect("runs")
        .pop()
        .expect("the run");
    assert_eq!(run.models.inherited.as_deref(), Some("own-model"));
    assert_eq!(
        run.models
            .catalogue_scope
            .as_ref()
            .and_then(|scope| scope.agent_id.as_deref()),
        Some("root")
    );
    {
        let bodies = bodies.lock().expect("bodies");
        assert_eq!(
            bodies.len(),
            1,
            "the handed model's endpoint serves the worker"
        );
        assert_eq!(bodies[0]["model"], "own-wire");
    }
    let worker = storage
        .list_sessions_by_agent_id(swage_config::RESERVED_WORKFLOW_AGENT_ID)
        .await
        .expect("sessions")
        .pop()
        .expect("the worker's session");
    let handed_on = crate::turn::conversation_model(&state, &worker)
        .await
        .expect("the worker's model")
        .expect("a model");
    assert_eq!(handed_on.key, "own-model");
    assert_eq!(
        handed_on.provider.and_then(|provider| provider.base_url),
        Some(url),
        "the worker's own delegations reach the same endpoint"
    );
}

/// A worker whose agent's definition marks its work light runs on the Light
/// work model of that agent's own configuration, not the installation's
/// and not the conversation's, in a workflow a conversation starts.
#[tokio::test(flavor = "multi_thread")]
async fn a_light_marked_workers_own_light_work_model_serves_it() {
    use swage_storage::store::AgentDefinitionStore;

    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let provider = Arc::new(ScriptedRecordingProvider {
        outputs: std::sync::Mutex::new(std::collections::VecDeque::from([scripted_text_output(
            "counted",
        )])),
        requests: std::sync::Mutex::new(Vec::new()),
    });
    let mut config = crate::workflow::test_support::workflow_test_config();
    let provider_id = config.providers.default.clone();
    for key in [
        "install-default",
        "conversation",
        "install-light",
        "agent-light",
    ] {
        config.models.entries.insert(
            key.into(),
            swage_config::ModelEndpointConfig {
                provider_id: provider_id.clone(),
                model_id: format!("{key}-wire"),
                ..Default::default()
            },
        );
    }
    config.models.default = "install-default".into();
    config.models.light = "install-light".into();
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::clone(&provider) as Arc<dyn swage_provider::LlmProvider>,
        crate::test_support::with_mock_provider_entries(config),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let agent_dir = swage_core::ScopeLocation::General.agent_dir(&state.config_root, "counter");
    std::fs::create_dir_all(&agent_dir).expect("agent directory");
    std::fs::write(
        agent_dir.join("config.toml"),
        "[models]\nlight = \"agent-light\"\n",
    )
    .expect("agent configuration");
    storage
        .upsert_agent_definition(swage_storage::NewAgentDefinition {
            light_work: true,
            id: "counter".into(),
            topic_id: None,
            display_name: "Counter".into(),
            description: "Counts things.".into(),
            instructions: String::new(),
            model_id: None,
            tool_permissions: None,
            skills: Vec::new(),
            output_schema: None,
            output_max_retries: None,
        })
        .await
        .expect("definition");
    let session = storage
        .create_session(swage_storage::fixtures::new_session(topic.id))
        .await
        .expect("session");
    storage
        .set_session_selected_model(session.id, Some("conversation".into()))
        .await
        .expect("choose the conversation's model");

    let result = GatewayWorkflowLauncher::new(state)
        .start_inline(
            session.id,
            "return await agent('Count the files', {agent: 'counter'});",
            Value::Null,
            None,
            true,
        )
        .await
        .expect("start");

    assert_eq!(result["state"], "completed", "{result}");
    assert_eq!(
        provider.requests.lock().expect("requests")[0]
            .model
            .as_deref(),
        Some("agent-light-wire")
    );
}
