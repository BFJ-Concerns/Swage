use std::sync::Arc;

use axum::extract::State;
use serde_json::Value;
use swage_storage::{
    AgentDefinitionStore, ContextSnapshotStore, NewSession, NewWorkflowScript, SessionStore,
    SqliteStorage, Storage, TaskDefinitionStore, TopicStore, WorkflowStore,
};
use uuid::Uuid;

use super::{GatewayWorkflowLauncher, WorkflowLauncher};

use crate::error::Path;
use crate::state::AppState;
use crate::test_support::NamedTool;
use crate::workflow::cancellation::cancel_run;
use crate::workflow::test_support::{
    ScriptedRecordingProvider, SharedKeyCatalogues, Withdrawal, answer_open_hold,
    research_sweep_id, research_sweep_source, scripted_state, scripted_text_output, served_models,
    wait_for_open_hold, wait_for_run_state, wait_for_terminal, workflow_test_state,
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
    cancel_run(
        State(state.clone()),
        crate::config_change::RouteCaller::default(),
        Path(run_id),
    )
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
            limits_handed_on: None,
            held_by: None,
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
            limits_handed_on: None,
            held_by: None,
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
            limits_handed_on: None,
            held_by: None,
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
    // The conversation happens to be on the Light work model, which says
    // nothing of where an ordinary worker's model came from.
    config.models.light = "conversation".into();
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
    let turn_id = serde_json::from_value(call.result.as_ref().expect("result")["turn_id"].clone())
        .expect("the worker's turn");
    let snapshot: Value = serde_json::from_str(
        &storage
            .get_snapshot(turn_id)
            .await
            .expect("snapshot")
            .expect("the turn's snapshot"),
    )
    .expect("snapshot JSON");
    assert_eq!(
        snapshot["provider_visible"]["effective_model"]["source"], "conversation",
        "the worker's model is recorded as the conversation's"
    );
}

/// A delegated child on a model it was handed from another agent's own
/// catalogue starts a workflow: the run reads the names it is given in the
/// child's own catalogue and its inherited model in the one it came from,
/// its unnamed worker reaches that model's endpoint, and the worker's own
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
            .inherited_scope
            .as_ref()
            .and_then(|scope| scope.agent_id.as_deref()),
        Some("root")
    );
    assert_eq!(
        run.models
            .catalogue_scope
            .as_ref()
            .and_then(|scope| scope.agent_id.clone()),
        Some(child.agent_id.clone())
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
        match handed_on.standing {
            crate::turn::ModelStanding::Offered { provider, .. } => {
                provider.and_then(|provider| provider.base_url)
            }
            _ => None,
        },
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

/// A script's model roles, with `r` on the model the catalogues share.
const SHARED_ROLE: &str =
    "export const meta = {\"modelRoles\": {\"r\": {\"defaultModel\": \"shared\"}}};\n";

/// Every model a run names is read in the catalogue of the conversation that
/// started it, never in the one its inherited model came from, so a key two
/// catalogues share reaches the namer's own endpoint: on a call, through a
/// model role, and on a held worker's opening, by name and by
/// `workerModel(role)`.
#[tokio::test(flavor = "multi_thread")]
async fn every_model_a_childs_run_names_is_read_in_the_childs_own_catalogue() {
    let cases = [
        (
            "a call naming a model",
            "return await agent('x', {model: 'shared'});".to_owned(),
        ),
        (
            "a call on a model role",
            format!("{SHARED_ROLE}return await agent('x', {{model: workerModel('r')}});"),
        ),
        (
            "a held worker naming a model",
            "const w = await session({model: 'shared'}); return await send(w, 'x');".to_owned(),
        ),
        (
            "a held worker on a model role",
            format!(
                "{SHARED_ROLE}const w = await session({{model: workerModel('r')}}); \
                 return await send(w, 'x');"
            ),
        ),
    ];
    for (case, source) in cases {
        let catalogues = SharedKeyCatalogues::new().await;
        let _ = catalogues.run_for_child(&source).await;
        catalogues.assert_only_the_childs_catalogue_served(case);
    }
}

/// A model a call names wins over what the called agent says of its own
/// model, whether its definition marks its work light (with a Light work
/// model of its own) or names a model, for a held worker as for `agent()`:
/// the name is read in the calling conversation's catalogue, never the
/// agent's.
#[tokio::test(flavor = "multi_thread")]
async fn a_model_a_call_names_wins_over_the_called_agents_own_choice() {
    let definitions = [
        ("marks its work light", None, true),
        ("names its own model", Some("shared"), false),
    ];
    let sources = [
        (
            "agent()",
            "return await agent('x', {agent: 'reviewer', model: 'shared'});",
        ),
        (
            "a held worker",
            "const w = await session({agent: 'reviewer', model: 'shared'}); return await send(w, 'x');",
        ),
    ];
    for (definition, model_id, light_work) in definitions {
        for (call, source) in sources {
            let catalogues = SharedKeyCatalogues::new().await;
            catalogues
                .storage
                .upsert_agent_definition(swage_storage::NewAgentDefinition {
                    light_work,
                    id: "reviewer".into(),
                    topic_id: Some(catalogues.topic_id),
                    display_name: "Reviewer".into(),
                    description: String::new(),
                    instructions: String::new(),
                    model_id: model_id.map(str::to_owned),
                    tool_permissions: None,
                    skills: Vec::new(),
                    output_schema: None,
                    output_max_retries: None,
                })
                .await
                .expect("reviewer definition");
            // The reviewer's own catalogue holds `shared` too, on the other
            // catalogue's endpoint, and makes it its Light work model.
            let url = catalogues.root_url();
            catalogues.agent_layer(
                "reviewer",
                &format!(
                    "[providers.entries.own]\nprotocol = \"openai\"\nbase_url = {url:?}\n\n\
                     [models]\nlight = \"shared\"\n\n\
                     [models.entries.shared]\nprovider_id = \"own\"\nmodel_id = \"reviewer-shared-wire\"\n"
                ),
            );
            let _ = catalogues.run_for_child(source).await;
            catalogues.assert_only_the_childs_catalogue_served(&format!(
                "{call} on an agent that {definition}"
            ));
        }
    }
}

/// Work a run's script names no model for runs on the model of the
/// conversation that started it, sent to the endpoint of the catalogue that
/// model came from: for a held worker as for `agent()`.
#[tokio::test(flavor = "multi_thread")]
async fn a_held_worker_naming_no_model_runs_on_the_childs_handed_model() {
    let catalogues = SharedKeyCatalogues::new().await;

    let _ = catalogues
        .run_for_child("const w = await session({label: 'w'}); return await send(w, 'x');")
        .await;

    assert_eq!(
        crate::workflow::test_support::served_models(&catalogues.root_endpoint),
        vec!["handed-wire".to_owned()]
    );
    assert!(crate::workflow::test_support::served_models(&catalogues.child_endpoint).is_empty());
    assert!(crate::workflow::test_support::served_models(&catalogues.default_endpoint).is_empty());
}

/// A conversation's work never falls to the Default, nor to any model but
/// the one it started on. Where the conversation's model is withdrawn while
/// its run waits (switched off, its key pointed at a different model, or
/// switched off with every other model its catalogue offers), the run's
/// next worker naming no model is refused by the model's name, in the
/// run's failure: on `agent()`, on `agentStart()` and on a held worker's
/// opening; whether the conversation chose that model from its own
/// catalogue or was handed it from another agent's.
#[tokio::test(flavor = "multi_thread")]
async fn a_model_withdrawn_while_a_run_waits_refuses_its_next_worker_by_name() {
    let hold = "await hold({content: 'Carry on?', verdicts: ['ship', 'stop']});\n";
    let workers = [
        ("agent()", "return await agent('x');"),
        (
            "agentStart()",
            "const w = agentStart('x'); return await w.result;",
        ),
        (
            "a held worker",
            "const w = await session({label: 'w'}); return await send(w, 'x');",
        ),
    ];
    let withdrawals = [
        Withdrawal::SwitchedOff,
        Withdrawal::Reassigned,
        Withdrawal::EverythingSwitchedOff,
    ];
    for (conversation, handed) in [
        ("a delegated child", true),
        ("a conversation on its own model", false),
    ] {
        for withdrawal in withdrawals {
            for (worker, script) in workers {
                let case = format!("{conversation}, {withdrawal:?}, {worker}");
                let catalogues = SharedKeyCatalogues::new().await;
                let (session, key) = if handed {
                    (catalogues.child.id, "handed")
                } else {
                    (
                        catalogues.conversation_on_its_own_shared_model().await,
                        "shared",
                    )
                };
                GatewayWorkflowLauncher::new(catalogues.state.clone())
                    .start_inline(
                        session,
                        &format!("{hold}{script}"),
                        Value::Null,
                        None,
                        false,
                    )
                    .await
                    .expect("start");
                let run = catalogues.latest_run().await;
                let hold_id = wait_for_open_hold(&catalogues.storage, run.id).await;
                if handed {
                    catalogues.withdraw_handed_model(withdrawal);
                } else {
                    catalogues.withdraw_the_childs_shared_model(withdrawal);
                }
                answer_open_hold(&catalogues.state, hold_id).await;
                wait_for_run_state(&catalogues.storage, run.id, "failed").await;

                let run = catalogues
                    .storage
                    .get_workflow_run(run.id)
                    .await
                    .expect("run")
                    .expect("present");
                assert!(
                    run.error_message.as_deref().is_some_and(|message| {
                        message.contains(&format!("'{key}'"))
                            && message.contains(withdrawal.reason())
                    }),
                    "{case}: the run says which model was withdrawn: {:?}",
                    run.error_message
                );
                catalogues.assert_nothing_served(&case);
            }
        }
    }
}

/// A worker continued after its model was withdrawn is refused by that
/// model's name, as a new worker would be: a held worker's second send and
/// a call continuing an `agentStart()` worker's session, for a model
/// switched off, one whose key now names another model, and one left the
/// last its catalogue offered and then switched off.
#[tokio::test(flavor = "multi_thread")]
async fn a_worker_continued_after_its_model_is_withdrawn_is_refused_by_name() {
    let hold = "await hold({content: 'Carry on?', verdicts: ['ship', 'stop']});\n";
    let workers = [
        (
            "a held worker's second send",
            "const w = await session({label: 'w'}); await send(w, 'a');\n",
            "return await send(w, 'b');",
        ),
        (
            "a call continuing an agentStart() worker",
            "const w = agentStart('a'); await w.result;\n",
            "return await agent('b', {session: w.session});",
        ),
    ];
    for (conversation, handed) in [
        ("a delegated child", true),
        ("a conversation on its own model", false),
    ] {
        for withdrawal in [
            Withdrawal::SwitchedOff,
            Withdrawal::Reassigned,
            Withdrawal::EverythingSwitchedOff,
        ] {
            for (worker, first, second) in workers {
                let case = format!("{conversation}, {withdrawal:?}, {worker}");
                let catalogues = SharedKeyCatalogues::answering().await;
                let (session, key) = if handed {
                    (catalogues.child.id, "handed")
                } else {
                    (
                        catalogues.conversation_on_its_own_shared_model().await,
                        "shared",
                    )
                };
                GatewayWorkflowLauncher::new(catalogues.state.clone())
                    .start_inline(
                        session,
                        &format!("{first}{hold}{second}"),
                        Value::Null,
                        None,
                        false,
                    )
                    .await
                    .expect("start");
                let run = catalogues.latest_run().await;
                let hold_id = wait_for_open_hold(&catalogues.storage, run.id).await;
                assert!(
                    !served_models(if handed {
                        &catalogues.root_endpoint
                    } else {
                        &catalogues.child_endpoint
                    })
                    .is_empty(),
                    "{case}: the worker's first turn ran on the conversation's model"
                );
                catalogues.clear_endpoints();
                if handed {
                    catalogues.withdraw_handed_model(withdrawal);
                } else {
                    catalogues.withdraw_the_childs_shared_model(withdrawal);
                }
                answer_open_hold(&catalogues.state, hold_id).await;
                wait_for_run_state(&catalogues.storage, run.id, "failed").await;

                let run = catalogues
                    .storage
                    .get_workflow_run(run.id)
                    .await
                    .expect("run")
                    .expect("present");
                assert!(
                    run.error_message.as_deref().is_some_and(|message| {
                        message.contains(&format!("'{key}'"))
                            && message.contains(withdrawal.reason())
                    }),
                    "{case}: the run says which model was withdrawn: {:?}",
                    run.error_message
                );
                catalogues.assert_nothing_served(&case);
            }
        }
    }
}

/// A held worker opened on a model whose key then comes to name another,
/// before its first send, is refused by the model's name: the opening
/// fixed the model, whoever chose it.
#[tokio::test(flavor = "multi_thread")]
async fn a_held_workers_first_send_is_refused_once_its_key_names_another_model() {
    let catalogues = SharedKeyCatalogues::answering().await;
    let source = "const w = await session({model: 'shared'});\n\
                  await hold({content: 'Carry on?', verdicts: ['ship', 'stop']});\n\
                  return await send(w, 'x');";
    GatewayWorkflowLauncher::new(catalogues.state.clone())
        .start_inline(catalogues.child.id, source, Value::Null, None, false)
        .await
        .expect("start");
    let run = catalogues.latest_run().await;
    let hold_id = wait_for_open_hold(&catalogues.storage, run.id).await;
    catalogues.withdraw_the_childs_shared_model(Withdrawal::Reassigned);
    answer_open_hold(&catalogues.state, hold_id).await;
    let run = wait_for_run_state(&catalogues.storage, run.id, "failed").await;

    assert!(
        run.error_message.as_deref().is_some_and(|message| {
            message.contains("'shared'") && message.contains(Withdrawal::Reassigned.reason())
        }),
        "{:?}",
        run.error_message
    );
    catalogues.assert_nothing_served("a reassigned held worker");
}

/// A person who opens a delegated child and chooses another model moves the
/// child to it: the work it then sets going runs on that model, in the
/// child's own catalogue, and no longer on the one it was handed.
#[tokio::test(flavor = "multi_thread")]
async fn a_model_a_person_chooses_in_a_delegated_child_serves_the_childs_work() {
    let catalogues = SharedKeyCatalogues::answering().await;
    catalogues
        .storage
        .set_session_selected_model(catalogues.child.id, Some("shared".into()))
        .await
        .expect("choose the child's model");

    catalogues
        .run_for_child("return await agent('x');")
        .await
        .expect("run");

    catalogues.assert_only_the_childs_catalogue_served("the person's choice");
}

/// The bare workflow worker reads no agent configuration, so a file at the
/// place its configuration would have names no model for it.
#[tokio::test(flavor = "multi_thread")]
async fn a_configuration_file_for_the_bare_worker_chooses_no_model() {
    let catalogues = SharedKeyCatalogues::answering().await;
    catalogues.agent_layer(
        swage_config::RESERVED_WORKFLOW_AGENT_ID,
        "[models]\ndefault = \"install-default\"\n",
    );

    catalogues
        .run_for_child("return await agent('x');")
        .await
        .expect("run");

    assert_eq!(
        served_models(&catalogues.root_endpoint),
        vec!["handed-wire".to_owned()]
    );
    assert!(served_models(&catalogues.default_endpoint).is_empty());
}

/// Work a workflow worker sets going is on the worker's own model: refused
/// once its key names another model, and never read in another catalogue
/// where the one it was read in cannot be. A choice an upgrade could not
/// match is refused by its name, not moved to the Default.
#[tokio::test(flavor = "multi_thread")]
async fn a_sessions_model_is_never_replaced_for_the_work_it_sets_going() {
    use crate::turn::ModelStanding;

    let catalogues = SharedKeyCatalogues::new().await;
    let state = &catalogues.state;
    let id = catalogues.conversation_on_its_own_shared_model().await;
    let set = async |key: &str, value: Value| {
        catalogues
            .storage
            .set_session_metadata_key(id, key, value)
            .await
            .expect("metadata");
    };
    set(
        crate::turn::MODEL_CATALOGUE_SCOPE_METADATA_KEY,
        serde_json::json!({"topic_id": catalogues.topic_id, "agent_id": "root"}),
    )
    .await;
    let standing = async || {
        let session = catalogues
            .storage
            .get_session(id)
            .await
            .expect("session")
            .expect("present");
        crate::turn::conversation_model(state, &session)
            .await
            .map(|model| model.expect("a model"))
    };
    for (opened_on, replaced) in [("root-shared-wire", false), ("earlier-wire", true)] {
        set(
            crate::turn::WORKER_MODEL_METADATA_KEY,
            serde_json::json!({"provider_id": "own", "model_id": opened_on}),
        )
        .await;
        let model = standing().await.expect("readable");
        assert_eq!(
            matches!(model.standing, ModelStanding::Replaced(_)),
            replaced,
            "{opened_on}: {:?}",
            model.standing
        );
    }

    catalogues.agent_layer("root", "this is not a configuration");
    standing()
        .await
        .expect_err("the child's own `shared` does not stand in");

    let mut session = catalogues
        .storage
        .get_session(id)
        .await
        .expect("session")
        .expect("present");
    session.selected_model_id = None;
    session.unmatched_model_choice = Some("earlier-choice".into());
    let model = crate::turn::conversation_model(state, &session)
        .await
        .expect("readable")
        .expect("a model");
    assert_eq!(model.key, "earlier-choice");
    assert!(matches!(model.standing, ModelStanding::Gone));
}

/// A task's own model is the worker's only where nothing else names one:
/// a worker the script gives a model, directly or as its fallback, runs on
/// that model under the task's other settings, even where the task names a
/// model only the worker's agent offers, or one switched off. On `agent()`,
/// `agentStart()` and a held worker.
#[tokio::test(flavor = "multi_thread")]
async fn a_task_naming_a_model_yields_to_the_model_the_script_names() {
    use swage_storage::store::{AgentDefinitionStore, TaskDefinitionStore};

    let sources = [
        (
            "agent()",
            "return await agent('x', {agent: 'reviewer', task: 'review', NAMES: 'shared'});",
        ),
        (
            "agentStart()",
            "const w = agentStart('x', {agent: 'reviewer', task: 'review', NAMES: 'shared'}); return await w.result;",
        ),
        (
            "a held worker",
            "const w = await session({agent: 'reviewer', task: 'review', NAMES: 'shared'}); return await send(w, 'x');",
        ),
    ];
    for (names, served) in [("model", false), ("fallbackModel", true)] {
        for (private, offered) in [("offered", ""), ("switched off", "offered = false\n")] {
            for (call, source) in sources {
                let case = format!("{call} naming {names}, task model {private}");
                let catalogues = SharedKeyCatalogues::new().await;
                catalogues
                    .storage
                    .upsert_agent_definition(swage_storage::NewAgentDefinition {
                        light_work: false,
                        id: "reviewer".into(),
                        topic_id: Some(catalogues.topic_id),
                        display_name: "Reviewer".into(),
                        description: String::new(),
                        instructions: String::new(),
                        model_id: None,
                        tool_permissions: None,
                        skills: Vec::new(),
                        output_schema: None,
                        output_max_retries: None,
                    })
                    .await
                    .expect("reviewer definition");
                catalogues
                    .storage
                    .upsert_task_definition(swage_storage::NewTaskDefinition {
                        id: "review".into(),
                        instructions: "Review it.".into(),
                        model_id: Some("private".into()),
                        tool_permissions: None,
                        output_schema: None,
                        output_max_retries: None,
                    })
                    .await
                    .expect("review task");
                let url = catalogues.root_url();
                catalogues.agent_layer(
                    "reviewer",
                    &format!(
                        "[providers.entries.own]\nprotocol = \"openai\"\nbase_url = {url:?}\n\n\
                         [models.entries.private]\nprovider_id = \"own\"\nmodel_id = \"private-wire\"\n{offered}\n\
                         [models.entries.install-default]\nprovider_id = \"install\"\nmodel_id = \"default-wire\"\n"
                    ),
                );

                let outcome = catalogues
                    .run_for_child(&source.replace("NAMES", names))
                    .await;

                // Only a fallback that runs after its primary failed reaches
                // the reviewer's own model; a named model never does.
                let reviewer = served_models(&catalogues.root_endpoint);
                let tried_as_primary = served && offered.is_empty();
                assert!(
                    reviewer.iter().all(|model| model == "private-wire")
                        && reviewer.is_empty() != tried_as_primary,
                    "{case}: the task's model is tried only as the worker's own: {reviewer:?} ({outcome:?})"
                );
                if served && !offered.is_empty() {
                    // The task's own model is the primary, switched off:
                    // the worker is refused by its name.
                    let run = catalogues.latest_run().await;
                    assert!(
                        run.error_message
                            .as_deref()
                            .is_some_and(|error| error.contains("'private'")
                                && error.contains("switched off")),
                        "{case}: {:?}",
                        run.error_message
                    );
                    catalogues.assert_nothing_served(&case);
                    continue;
                }
                assert_eq!(
                    served_models(&catalogues.child_endpoint),
                    vec!["child-shared-wire".to_owned()],
                    "{case}: the named model is read in the conversation's own catalogue ({outcome:?})"
                );
                assert!(
                    served_models(&catalogues.default_endpoint).is_empty(),
                    "{case}"
                );
            }
        }
    }
}

/// A continued worker runs on the model and in the catalogue its opening
/// recorded, whatever its task or its agent's definition would choose now:
/// a held worker's second send, a call continuing an `agentStart()` worker's
/// session, and a held worker's first send after its run resumed, for a model the script named, a fallback that served
/// the opening, the conversation's handed model, and the task's or the
/// agent's own.
#[tokio::test(flavor = "multi_thread")]
async fn a_continued_worker_keeps_the_model_its_opening_recorded() {
    use swage_storage::store::{AgentDefinitionStore, TaskDefinitionStore};

    const FIRST_SEND: &str = "a held worker's first send after the hold";

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Serves {
        /// The starting conversation's own `shared`.
        Child,
        /// `handed`, at the endpoint of the catalogue it came from.
        Handed,
        /// The reviewer's own `private`, at the same endpoint.
        Private,
    }
    let hold = "await hold({content: 'Carry on?', verdicts: ['ship', 'stop']});\n";
    let workers = [
        (
            "a held worker's second send",
            "const w = await session({OPTIONS}); await send(w, 'a');\n",
            "return await send(w, 'b');",
        ),
        (
            "a call continuing an agentStart() worker",
            "const w = agentStart('a', {OPTIONS}); await w.result;\n",
            "return await agent('b', {session: w.session});",
        ),
        (
            FIRST_SEND,
            "const w = await session({OPTIONS});\n",
            "return await send(w, 'b');",
        ),
    ];
    let task = "agent: 'reviewer', task: 'review'";
    // The opening's options, the models the task and the agent name when
    // the worker opens, and the model that serves it.
    let openings = [
        (
            format!("{task}, model: 'shared'"),
            Some("private"),
            None,
            Serves::Child,
        ),
        (
            format!("{task}, fallbackModel: 'shared'"),
            Some("refused"),
            None,
            Serves::Child,
        ),
        (task.to_owned(), None, None, Serves::Handed),
        (task.to_owned(), Some("private"), None, Serves::Private),
        (
            "agent: 'reviewer'".to_owned(),
            None,
            Some("private"),
            Serves::Private,
        ),
    ];
    for (options, task_model, agent_model, serves) in &openings {
        for (worker, first, second) in workers {
            let opened_with_a_turn = worker != FIRST_SEND;
            if !opened_with_a_turn && *task_model == Some("refused") {
                // The fallback is chosen by a turn, and none came before.
                continue;
            }
            let case = format!("{worker}, opened with {{{options}}} on {serves:?}");
            let catalogues = SharedKeyCatalogues::answering().await;
            let (refusing_url, refused) =
                crate::test_support::spawn_rejecting_capture_endpoint("/v1/chat/completions").await;
            let name_models = async |task_model: Option<&str>, agent_model: Option<&str>| {
                catalogues
                    .storage
                    .upsert_agent_definition(swage_storage::NewAgentDefinition {
                        light_work: false,
                        id: "reviewer".into(),
                        topic_id: Some(catalogues.topic_id),
                        display_name: "Reviewer".into(),
                        description: String::new(),
                        instructions: String::new(),
                        model_id: agent_model.map(str::to_owned),
                        tool_permissions: None,
                        skills: Vec::new(),
                        output_schema: None,
                        output_max_retries: None,
                    })
                    .await
                    .expect("reviewer definition");
                catalogues
                    .storage
                    .upsert_task_definition(swage_storage::NewTaskDefinition {
                        id: "review".into(),
                        instructions: "Review it.".into(),
                        model_id: task_model.map(str::to_owned),
                        tool_permissions: None,
                        output_schema: None,
                        output_max_retries: None,
                    })
                    .await
                    .expect("review task");
            };
            name_models(*task_model, *agent_model).await;
            let url = catalogues.root_url();
            catalogues.agent_layer(
                "reviewer",
                &format!(
                    "[providers.entries.own]\nprotocol = \"openai\"\nbase_url = {url:?}\n\n\
                     [providers.entries.refusing]\nprotocol = \"openai\"\nbase_url = {refusing_url:?}\n\n\
                     [models.entries.private]\nprovider_id = \"own\"\nmodel_id = \"private-wire\"\n\n\
                     [models.entries.other]\nprovider_id = \"own\"\nmodel_id = \"other-wire\"\n\n\
                     [models.entries.off]\nprovider_id = \"own\"\nmodel_id = \"off-wire\"\noffered = false\n\n\
                     [models.entries.refused]\nprovider_id = \"refusing\"\nmodel_id = \"refused-wire\"\n\n\
                     [models.entries.install-default]\nprovider_id = \"install\"\nmodel_id = \"default-wire\"\n"
                ),
            );
            let source = format!("{first}{hold}{second}").replace("OPTIONS", options);
            GatewayWorkflowLauncher::new(catalogues.state.clone())
                .start_inline(catalogues.child.id, &source, Value::Null, None, false)
                .await
                .expect("start");
            let run = catalogues.latest_run().await;
            let hold_id = wait_for_open_hold(&catalogues.storage, run.id).await;
            let (endpoint, wire) = match serves {
                Serves::Child => (&catalogues.child_endpoint, "child-shared-wire"),
                Serves::Handed => (&catalogues.root_endpoint, "handed-wire"),
                Serves::Private => (&catalogues.root_endpoint, "private-wire"),
            };
            assert_eq!(
                served_models(endpoint),
                vec![wire.to_owned(); usize::from(opened_with_a_turn)],
                "{case}: the opening"
            );
            assert_eq!(
                served_models(&refused).is_empty(),
                *task_model != Some("refused"),
                "{case}: the fallback opening tries its primary"
            );
            catalogues.clear_endpoints();
            refused.lock().expect("captured bodies").clear();
            // Where the opening ran on `shared`, its task goes on naming a
            // model `shared`'s catalogue does not hold. Elsewhere the task
            // now names a model switched off, and the agent another model.
            if *serves != Serves::Child {
                name_models(Some("off"), Some("other")).await;
            }

            answer_open_hold(&catalogues.state, hold_id).await;
            wait_for_run_state(&catalogues.storage, run.id, "completed").await;

            let everything = [
                &catalogues.root_endpoint,
                &catalogues.child_endpoint,
                &catalogues.default_endpoint,
                &refused,
            ]
            .map(served_models)
            .concat();
            assert_eq!(
                served_models(endpoint),
                vec![wire.to_owned()],
                "{case}: the next turn"
            );
            assert_eq!(
                everything,
                vec![wire.to_owned()],
                "{case}: nothing else is sent"
            );
        }
    }
}

/// A conversation whose model is no longer offered as the model it is on
/// starts no workflow: the start is refused by the model's name, for a
/// delegated child whose handed model was switched off, pointed elsewhere
/// or left the last of its catalogue switched off, and for a conversation
/// whose own model was switched off.
#[tokio::test(flavor = "multi_thread")]
async fn a_conversation_whose_model_is_withdrawn_starts_no_workflow() {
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

        let refused = GatewayWorkflowLauncher::new(catalogues.state.clone())
            .start_inline(session, "return await agent('x');", Value::Null, None, true)
            .await
            .expect_err("the start is refused");

        assert!(
            refused.contains(&format!("'{key}'")) && refused.contains(withdrawal.reason()),
            "{case}: {refused}"
        );
        catalogues.assert_nothing_served(&case);
    }
}

/// A declared fallback is a model the script names, so it is read in the
/// starting conversation's own catalogue, whichever catalogue the primary
/// came from: the conversation's handed model, or a model the worker's
/// agent names in its own. On `agent()`, `agentStart()` and a held worker.
#[tokio::test(flavor = "multi_thread")]
async fn a_declared_fallback_is_read_in_the_starting_conversations_catalogue() {
    let sources = [
        (
            "agent()",
            "return await agent('x', {AGENT fallbackModel: 'shared'});",
        ),
        (
            "agentStart()",
            "const w = agentStart('x', {AGENT fallbackModel: 'shared'}); return await w.result;",
        ),
        (
            "a held worker",
            "const w = await session({AGENT fallbackModel: 'shared'}); return await send(w, 'x');",
        ),
    ];
    for (primary, agent) in [
        ("the handed model", ""),
        ("the agent's own model", "agent: 'reviewer', "),
    ] {
        for (call, source) in sources {
            let case = format!("{call} with {primary} as primary");
            let catalogues = SharedKeyCatalogues::new().await;
            if !agent.is_empty() {
                catalogues
                    .storage
                    .upsert_agent_definition(swage_storage::NewAgentDefinition {
                        light_work: false,
                        id: "reviewer".into(),
                        topic_id: Some(catalogues.topic_id),
                        display_name: "Reviewer".into(),
                        description: String::new(),
                        instructions: String::new(),
                        model_id: Some("reviewer-own".into()),
                        tool_permissions: None,
                        skills: Vec::new(),
                        output_schema: None,
                        output_max_retries: None,
                    })
                    .await
                    .expect("reviewer definition");
                let url = catalogues.root_url();
                catalogues.agent_layer(
                    "reviewer",
                    &format!(
                        "[providers.entries.own]\nprotocol = \"openai\"\nbase_url = {url:?}\n\n\
                         [models.entries.reviewer-own]\nprovider_id = \"own\"\nmodel_id = \"reviewer-own-wire\"\n\n\
                         [models.entries.shared]\nprovider_id = \"own\"\nmodel_id = \"reviewer-shared-wire\"\n"
                    ),
                );
            }

            let _ = catalogues
                .run_for_child(&source.replace("AGENT ", agent))
                .await;

            let primary_served = served_models(&catalogues.root_endpoint);
            assert!(
                !primary_served.is_empty()
                    && primary_served
                        .iter()
                        .all(|model| model == "handed-wire" || model == "reviewer-own-wire"),
                "{case}: the primary is tried and nothing else reaches its catalogue: {primary_served:?}"
            );
            assert_eq!(
                served_models(&catalogues.child_endpoint),
                vec!["child-shared-wire".to_owned()],
                "{case}: the fallback reaches the conversation's own `shared`"
            );
            assert!(
                served_models(&catalogues.default_endpoint).is_empty(),
                "{case}"
            );
        }
    }
}

/// A held worker's opening replayed after its run resumes keeps the choice
/// of model it opened with, even where its agent's settings have changed
/// meanwhile: a worker that opened on the conversation's handed model goes
/// on running on it, read where it came from, after its agent is given a
/// model of its own.
#[tokio::test(flavor = "multi_thread")]
async fn a_replayed_held_worker_keeps_the_choice_it_opened_with() {
    use swage_storage::store::AgentDefinitionStore;

    let catalogues = SharedKeyCatalogues::new().await;
    let reviewer = |model_id: Option<&str>| swage_storage::NewAgentDefinition {
        light_work: false,
        id: "reviewer".into(),
        topic_id: Some(catalogues.topic_id),
        display_name: "Reviewer".into(),
        description: String::new(),
        instructions: String::new(),
        model_id: model_id.map(str::to_owned),
        tool_permissions: None,
        skills: Vec::new(),
        output_schema: None,
        output_max_retries: None,
    };
    catalogues
        .storage
        .upsert_agent_definition(reviewer(None))
        .await
        .expect("reviewer definition");
    let url = catalogues.root_url();
    catalogues.agent_layer(
        "reviewer",
        &format!(
            "[providers.entries.own]\nprotocol = \"openai\"\nbase_url = {url:?}\n\n\
             [models.entries.reviewer-own]\nprovider_id = \"own\"\nmodel_id = \"reviewer-own-wire\"\n\n\
             [models.entries.install-default]\nprovider_id = \"install\"\nmodel_id = \"default-wire\"\n"
        ),
    );
    let source = "const w = await session({agent: 'reviewer'});\n\
                  await hold({content: 'Carry on?', verdicts: ['ship', 'stop']});\n\
                  return await send(w, 'x');";
    GatewayWorkflowLauncher::new(catalogues.state.clone())
        .start_inline(catalogues.child.id, source, Value::Null, None, false)
        .await
        .expect("start");
    let run = catalogues.latest_run().await;
    let hold_id = wait_for_open_hold(&catalogues.storage, run.id).await;
    catalogues
        .storage
        .upsert_agent_definition(reviewer(Some("reviewer-own")))
        .await
        .expect("the reviewer is given a model of its own");
    answer_open_hold(&catalogues.state, hold_id).await;
    wait_for_run_state(&catalogues.storage, run.id, "failed").await;

    let run = catalogues
        .storage
        .get_workflow_run(run.id)
        .await
        .expect("run")
        .expect("present");
    assert!(
        run.error_message
            .as_deref()
            .is_none_or(|message| !message.contains("Nondeterministic")),
        "the opening replays: {:?}",
        run.error_message
    );
    assert_eq!(
        served_models(&catalogues.root_endpoint),
        vec!["handed-wire".to_owned()],
        "the worker runs on the handed model where it came from: {:?}",
        run.error_message
    );
    assert!(served_models(&catalogues.child_endpoint).is_empty());
    assert!(served_models(&catalogues.default_endpoint).is_empty());
}

/// A held worker's opening replayed after its run resumes reads the
/// script's names in the catalogues its opening read them in, so a model
/// only the starting conversation's catalogue holds is no cause for a
/// replay mismatch: named, through `workerModel(role)` and as a fallback.
#[tokio::test(flavor = "multi_thread")]
async fn a_replayed_held_worker_opening_reads_its_names_where_it_opened() {
    let hold = "await hold({content: 'Carry on?', verdicts: ['ship', 'stop']});\n";
    let cases = [
        ("a named model", String::new(), "{model: 'shared'}"),
        (
            "a model role",
            SHARED_ROLE.to_owned(),
            "{model: workerModel('r')}",
        ),
        (
            "a fallback",
            String::new(),
            "{model: 'shared', fallbackModel: 'shared'}",
        ),
    ];
    for (case, meta, options) in cases {
        let catalogues = SharedKeyCatalogues::new().await;
        let source =
            format!("{meta}const w = await session({options});\n{hold}return await send(w, 'x');");
        GatewayWorkflowLauncher::new(catalogues.state.clone())
            .start_inline(catalogues.child.id, &source, Value::Null, None, false)
            .await
            .expect("start");
        let run = catalogues.latest_run().await;
        let hold_id = wait_for_open_hold(&catalogues.storage, run.id).await;
        answer_open_hold(&catalogues.state, hold_id).await;
        wait_for_run_state(&catalogues.storage, run.id, "failed").await;

        let run = catalogues
            .storage
            .get_workflow_run(run.id)
            .await
            .expect("run")
            .expect("present");
        assert!(
            run.error_message
                .as_deref()
                .is_none_or(|message| !message.contains("Nondeterministic")),
            "{case}: the opening replays: {:?}",
            run.error_message
        );
        catalogues.assert_only_the_childs_catalogue_served(case);
    }
}

/// The same key on the worker's own agent permits tools. The model
/// inherited from the starting conversation does not.
#[tokio::test(flavor = "multi_thread")]
async fn board_checks_the_inherited_catalogue_before_and_after_a_worker_turn() {
    use crate::workflow::{BoardAccess, BoardCaller};

    for continued in [false, true] {
        let catalogues = SharedKeyCatalogues::answering().await;
        let state = &catalogues.state;
        state.replace_tool_dispatcher(crate::tool::ToolDispatcher::allow_all(vec![Arc::new(
            crate::tool::workflows::CONTROL,
        )
            as Arc<dyn crate::tool::Tool>]));
        let layer = |supports_tools| {
            format!(
                "[providers.entries.own]\nprotocol = \"openai\"\nbase_url = {:?}\n\n\
             [models.entries.install-default]\nprovider_id = \"install\"\nmodel_id = \"default-wire\"\n\n\
             [models.entries.handed]\nprovider_id = \"own\"\nmodel_id = \"handed-wire\"\n\
             [models.entries.handed.capabilities]\nsupports_tools = {supports_tools}\n",
                catalogues.root_url()
            )
        };
        catalogues.agent_layer("root", &layer(false));
        catalogues.agent_layer(
            super::super::agent_call::BARE_WORKFLOW_AGENT_ID,
            &layer(true),
        );
        let source = format!(
            r#"
            const w = await session({{tools:["workflow_board_post"]}});
            await openBoard({{workers:[{{worker_id:w.workerId,address:"writer",responsibility:"Write"}}]}});
            if ({continued}) await send(w, "Draft");
            await hold({{content:"Finish?",verdicts:["ship","stop"]}});
        "#
        );
        GatewayWorkflowLauncher::new(state.clone())
            .start_inline(catalogues.child.id, &source, Value::Null, None, false)
            .await
            .expect("start");
        let run = catalogues.latest_run().await;
        wait_for_run_state(&catalogues.storage, run.id, "parked").await;
        let board =
            BoardAccess::resolve(catalogues.storage.as_ref(), run.id, BoardCaller::Operator)
                .await
                .expect("board");
        let cannot_post = async || {
            board
                .directory_now(state)
                .await
                .members
                .iter()
                .find(|m| m.address == "writer")
                .expect("writer")
                .cannot_post
        };
        assert!(cannot_post().await, "continued={continued}");
        catalogues.agent_layer("root", &layer(true));
        assert!(!cannot_post().await, "continued={continued}");
        answer_open_hold(state, wait_for_open_hold(&catalogues.storage, run.id).await).await;
        wait_for_run_state(&catalogues.storage, run.id, "completed").await;
    }
}
