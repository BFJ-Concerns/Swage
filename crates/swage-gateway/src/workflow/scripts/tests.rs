use std::sync::Arc;

use axum::extract::State;
use serde_json::Value;
use swage_config::{ModelEndpointConfig, ProviderEndpointConfig, ResolvedConfig};
use swage_protocol::client::workflow::{StartWorkflowRunRequest, UpdateWorkflowScriptRequest};
use swage_storage::{SqliteStorage, TopicStore, WorkflowStore};
use uuid::Uuid;

use super::{get_script, list_scripts, update_script};

use crate::config_change::RouteCaller;
use crate::error::{Json, Path};
use crate::state::AppState;
use crate::workflow::start::{source_hash, start_saved_run};
use crate::workflow::test_support::{
    research_sweep_source, wait_for_terminal, workflow_test_state,
};

#[tokio::test(flavor = "multi_thread")]
async fn shipped_research_sweep_can_be_read_and_started_but_not_updated() {
    let (state, storage) = workflow_test_state();
    let topic = storage.general_scope().await.expect("topic");
    let _skill_root = crate::skill::TestSkillRootGuard::empty(topic.id);
    let Json(list) = list_scripts(State(state.clone()), RouteCaller::default(), Path(topic.id))
        .await
        .expect("workflow list");
    let listed = list
        .scripts
        .into_iter()
        .find(|script| script.name == "research-sweep")
        .expect("research sweep");

    let Json(read) = get_script(
        State(state.clone()),
        RouteCaller::default(),
        Path(listed.id),
    )
    .await
    .expect("read shipped workflow");
    assert_eq!(read.script.id, listed.id);
    assert_eq!(read.script.carrying_skill.as_deref(), Some("research"));
    assert_eq!(read.source, research_sweep_source());

    let update_error = update_script(
        State(state.clone()),
        RouteCaller::default(),
        Path(listed.id),
        Json(UpdateWorkflowScriptRequest {
            description: Some("changed".into()),
            ..Default::default()
        }),
    )
    .await
    .expect_err("shipped update must fail");
    assert!(
        matches!(update_error.cause(), Some(swage_core::GatewayError::TopicConflict(message)) if message.contains("immutable"))
    );

    let Json(started) = start_saved_run(
        State(state.clone()),
        Path(listed.id),
        Json(StartWorkflowRunRequest {
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start shipped research sweep");
    wait_for_terminal(&state, started.id).await;
    let run = storage
        .get_workflow_run(started.id)
        .await
        .expect("run query")
        .expect("run");
    let embedded = research_sweep_source();
    assert_eq!(run.engine_version, swage_workflow::engine_version());
    assert_eq!(run.state, "failed");
    assert_eq!(run.script_version_id, None);
    assert_eq!(run.script_id, Some(listed.id));
    assert_eq!(run.script_name.as_deref(), Some("research-sweep"));
    assert_eq!(run.script_version, Some(1));
    assert_eq!(run.carrying_skill.as_deref(), Some("research"));
    assert_eq!(run.source.as_deref(), Some(embedded));
    assert_eq!(run.source_hash, source_hash(embedded));
}

#[tokio::test(flavor = "multi_thread")]
async fn updating_an_absent_workflow_script_returns_not_found() {
    let (state, _) = workflow_test_state();
    let missing = Uuid::new_v4();

    let error = update_script(
        State(state),
        RouteCaller::default(),
        Path(missing),
        Json(UpdateWorkflowScriptRequest {
            description: Some("still absent".into()),
            ..Default::default()
        }),
    )
    .await
    .expect_err("an absent workflow script must remain absent");

    assert_eq!(error.status(), axum::http::StatusCode::NOT_FOUND);
    assert_eq!(
        error.code(),
        swage_protocol::client::error::ErrorCode::NotFound
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn listed_shipped_carried_workflow_can_start_but_not_update() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let mut config = ResolvedConfig::default();
    config.providers.default = "test-provider".into();
    config
        .providers
        .entries
        .insert("test-provider".into(), ProviderEndpointConfig::default());
    config.models.default = "test-builder".into();
    config.models.entries.insert(
        "test-builder".into(),
        ModelEndpointConfig {
            provider_id: "test-provider".into(),
            model_id: "test-builder-upstream".into(),
            aliases: vec![
                "openai:gpt-6.1-sol".into(),
                "anthropic:claude-opus-5-5".into(),
            ],
            ..Default::default()
        },
    );
    let state = AppState::for_test(
        storage.clone(),
        storage.clone(),
        Arc::new(crate::test_support::MockProvider::new(vec![])),
        config,
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let topic = storage.general_scope().await.expect("topic");
    let _skill_root = crate::skill::TestSkillRootGuard::empty(topic.id);
    state.skill_switches.switch_on_unrecorded(&["assembly"]);
    let Json(list) = list_scripts(State(state.clone()), RouteCaller::default(), Path(topic.id))
        .await
        .expect("workflow list");
    let listed = list
        .scripts
        .into_iter()
        .find(|script| script.name == "build-verify")
        .expect("shipped carried workflow");
    assert_eq!(listed.carrying_skill.as_deref(), Some("assembly"));
        RouteCaller::default(),

    let update_error = update_script(
        State(state.clone()),
        Path(listed.id),
        Json(UpdateWorkflowScriptRequest {
            source: Some("return 'changed';".into()),
            ..Default::default()
        }),
    )
    .await
    .expect_err("carried update must fail");
    assert!(
        matches!(update_error.cause(), Some(swage_core::GatewayError::TopicConflict(message)) if message.contains("immutable"))
    );

    let Json(started) = start_saved_run(
        State(state.clone()),
        Path(listed.id),
        Json(StartWorkflowRunRequest {
            args: serde_json::json!({
                "briefPath": "/workspace/brief.md",
                "worktree": "/workspace",
                "commissionPath": "/workspace/commission.md",
                "spinePath": "/workspace/spine.md",
                "verificationPath": "/workspace/verification.md",
                "unitDir": "/workspace/unit",
                "mergePolicy": "direct-merge",
                "annexeConfigPath": "/workspace/config.toml"
            }),
            budget: None,
        }),
    )
    .await
    .expect("start shipped carried workflow");
    wait_for_terminal(&state, started.id).await;
    let run = storage
        .get_workflow_run(started.id)
        .await
        .expect("run query")
        .expect("run");
    let embedded = crate::shipped_skills::workflow_files("assembly")
        .find(|file| file.path.ends_with("/build-verify.js"))
        .expect("embedded build verify")
        .contents;
    assert_eq!(run.carrying_skill.as_deref(), Some("assembly"));
    assert_eq!(run.source.as_deref(), Some(embedded));
    assert_eq!(run.source_hash, source_hash(embedded));
    assert_eq!(
        run.models.roles["workflow.build-verify.builder.gpt"],
        "test-builder"
    );
    let journal = storage
        .list_workflow_journal(started.id)
        .await
        .expect("workflow journal");
    assert!(
        journal.iter().any(|entry| {
            entry.kind == "phase" && entry.request == serde_json::json!({ "message": "restate" })
        }),
        "run: {run:?}; journal: {journal:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shipped_blind_rederivation_resolves_only_the_roles_for_its_stages() {
    use crate::workflow::staffing::capture_models;
    use serde_json::json;

    let (state, storage) = workflow_test_state();
    let topic = storage.general_scope().await.expect("topic");
    let source = crate::shipped_skills::workflow_files("commission")
        .find(|file| file.path.ends_with("/blind-rederivation.js"))
        .expect("shipped blind rederivation")
        .contents;
    let mut config = state.active_config();
    let designer_role = "workflow.blind-rederivation.designer.claude";
    let comparison_models = [
        (
            "workflow.blind-rederivation.comparison.claude",
            "anthropic:claude-opus-5-5",
        ),
        (
            "workflow.blind-rederivation.comparison.gpt",
            "openai:gpt-6.1-sol",
        ),
    ];
    let model_entry = |key: &str| ModelEndpointConfig {
        provider_id: config.providers.default.clone(),
        model_id: key.into(),
        ..Default::default()
    };
    config.models.entries.insert(
        "anthropic:claude-fable-5-1".into(),
        model_entry("anthropic:claude-fable-5-1"),
    );
    let install = |config| {
        state.replace_runtime(
            crate::test_support::with_mock_provider_entries(config),
            state.active_provider(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
        );
    };
    install(config.clone());

    for args in [
        json!({}),
        json!({"existing": null}),
        json!({"existing": ""}),
        json!({"existing": " \t\r\n"}),
        json!({"existing": "\u{a0}\u{1680}\u{2009}\u{2028}\u{202f}\u{3000}\u{feff}"}),
    ] {
        let bindings = capture_models(&state, topic.id, source, &args, Default::default())
            .await
            .expect("derivation needs only the designer");
        assert_eq!(bindings.roles.len(), 1, "{args}");
        assert_eq!(bindings.roles[designer_role], "anthropic:claude-fable-5-1");
    }

    // U+0085 is Unicode whitespace but JavaScript trim() leaves it in the text.
    let args = json!({"existing": " \u{85}\n "});
    for (role, model) in comparison_models {
        let error = capture_models(&state, topic.id, source, &args, Default::default())
            .await
            .expect_err("comparison requires each comparator at admission");
        assert!(error.message().contains(role), "{error}");
        assert!(error.message().contains(model), "{error}");
        config
            .models
            .entries
            .insert(model.into(), model_entry(model));
        install(config.clone());
    }
    let bindings = capture_models(&state, topic.id, source, &args, Default::default())
        .await
        .expect("comparison can run with both comparators and the designer");
    assert_eq!(bindings.roles.len(), 3);
    assert_eq!(bindings.roles[designer_role], "anthropic:claude-fable-5-1");
    for (role, model) in comparison_models {
        assert_eq!(bindings.roles[role], model);
    }
}
