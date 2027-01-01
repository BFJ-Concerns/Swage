use swage_protocol::client::permission::PermissionPreset;
use swage_storage::fixtures::new_session;
use uuid::Uuid;

use super::{
    EffectiveAgentDefinitionSourceScope, Json, SessionStart, effective_agent_definition_response,
    effective_agent_definitions_for_scope,
};

#[test]
fn effective_agent_response_maps_each_source_scope() {
    fn effective(
        topic_id: Option<Uuid>,
        is_builtin: bool,
    ) -> crate::service::EffectiveAgentDefinition {
        crate::service::EffectiveAgentDefinition {
            definition: swage_storage::NewAgentDefinition {
                light_work: false,
                id: "agent".into(),
                topic_id,
                display_name: "Agent".into(),
                description: String::new(),
                instructions: String::new(),
                model_id: None,
                tool_permissions: None,
                skills: Vec::new(),
                output_schema: None,
                output_max_retries: None,
            },
            is_builtin,
            selectable: true,
        }
    }

    assert_eq!(
        effective_agent_definition_response(effective(None, true), vec![], None, vec![], None)
            .source_scope,
        EffectiveAgentDefinitionSourceScope::BuiltIn
    );
    assert_eq!(
        effective_agent_definition_response(effective(None, false), vec![], None, vec![], None)
            .source_scope,
        EffectiveAgentDefinitionSourceScope::Global
    );
    assert_eq!(
        effective_agent_definition_response(
            effective(Some(Uuid::new_v4()), false),
            vec![],
            None,
            vec![],
            None
        )
        .source_scope,
        EffectiveAgentDefinitionSourceScope::Topic
    );
}

#[tokio::test]
async fn offers_catalogues_for_existing_workers_and_deleted_agents() {
    let config = crate::test_support::codex_turn_config();
    let (state, _) = crate::test_support::make_state_with_config(vec![], config).await;
    let scope = state.topic_store.general_scope().await.unwrap();
    for id in [swage_config::RESERVED_WORKFLOW_AGENT_ID, "deleted-agent"] {
        state
            .storage
            .create_session(swage_storage::NewSession {
                agent_id: id.into(),
                ..new_session(scope.id)
            })
            .await
            .unwrap();
    }

    let Json(response) = effective_agent_definitions_for_scope(&state, scope.id)
        .await
        .unwrap();
    for id in [swage_config::RESERVED_WORKFLOW_AGENT_ID, "deleted-agent"] {
        let agent = response
            .definitions
            .iter()
            .find(|agent| agent.id == id)
            .unwrap();
        assert!(!agent.selectable);
        let catalogue = agent.model_catalogue.as_ref().unwrap();
        assert_eq!(catalogue.default_model.as_deref(), Some("codex"));
        assert!(catalogue.offered.contains_key("codex"));
    }
}

/// A draft shows how a session opened with an agent would run before it is
/// opened, so each definition says so as its scope's settings give it.
#[tokio::test(flavor = "multi_thread")]
async fn a_definition_says_how_a_session_opened_with_it_starts() {
    let mut config = crate::test_support::codex_turn_config();
    config.permission_preset = PermissionPreset::TakesWhatItNeeds;
    config.sandbox.enabled = false;
    let (state, _) = crate::test_support::make_state_with_config(vec![], config).await;
    let scope = state.topic_store.general_scope().await.unwrap();
    let Json(response) = effective_agent_definitions_for_scope(&state, scope.id)
        .await
        .unwrap();
    assert!(!response.definitions.is_empty());
    for definition in response.definitions {
        assert_eq!(
            definition.session_start,
            Some(SessionStart {
                permission_preset: PermissionPreset::TakesWhatItNeeds,
                ask_before_changes: false,
                sandbox_enabled: false,
                questions_skipped: false,
            })
        );
    }
}

/// The listing says which of a definition's tools the agent is not given,
/// and stops saying it once the installation's rules name them.
#[tokio::test(flavor = "multi_thread")]
async fn a_definition_is_listed_with_the_tools_it_names_without_effect() {
    async fn without_effect(allow: &[&str]) -> Vec<String> {
        let mut config = swage_config::ResolvedConfig::default();
        config.runtime.tools.permissions.allow =
            allow.iter().map(|tool| (*tool).to_owned()).collect();
        let storage = std::sync::Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
        let state = crate::state::AppState::for_test(
            storage.clone(),
            storage,
            std::sync::Arc::new(crate::test_support::MockProvider::new(vec![])),
            config,
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
        );
        state
            .storage
            .upsert_agent_definition(swage_storage::NewAgentDefinition {
                light_work: false,
                id: "steward".into(),
                topic_id: None,
                display_name: "Steward".into(),
                description: String::new(),
                instructions: String::new(),
                model_id: None,
                tool_permissions: Some(serde_json::json!({
                    "allow": ["*", "settings", "channel"], "deny": [], "bundles": {},
                })),
                skills: Vec::new(),
                output_schema: None,
                output_max_retries: None,
            })
            .await
            .unwrap();
        let general = state.topic_store.general_scope().await.unwrap();
        let Json(listed) = effective_agent_definitions_for_scope(&state, general.id)
            .await
            .unwrap();
        let steward = listed
            .definitions
            .into_iter()
            .find(|agent| agent.id == "steward")
            .unwrap();
        steward
            .tools_without_effect
            .into_iter()
            .map(|tool| tool.name)
            .collect()
    }

    assert_eq!(without_effect(&["shell"]).await, ["channel", "settings"]);
    assert_eq!(without_effect(&["shell", "settings"]).await, ["channel"]);
    assert!(without_effect(&["*"]).await.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_catalogue_names_unmatched_denials_in_files_and_definitions() {
    let root = tempfile::tempdir().unwrap();
    let storage = std::sync::Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    let mut install = swage_config::ResolvedConfig::default();
    install.runtime.tools.permissions.deny = vec!["review".into()];
    let state = crate::state::AppState::new_with_config_root(
        storage.clone(),
        storage,
        std::sync::Arc::new(crate::test_support::MockProvider::new(vec![])),
        install,
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
        root.path().to_owned(),
    );
    let topic = state.topic_store.general_scope().await.unwrap();
    state
        .storage
        .create_session(swage_storage::NewSession {
            agent_id: "retired".into(),
            ..new_session(topic.id)
        })
        .await
        .unwrap();
    let dir = topic.location().agent_dir(root.path(), "steward");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("config.toml"), "[tools]\ndeny=['former-group']").unwrap();
    std::fs::write(
        topic.location().data_dir(root.path()).join("config.toml"),
        "[tools]\ndeny=['topic-group']",
    )
    .unwrap();
    state.storage.upsert_agent_definition(serde_json::from_value(serde_json::json!({
        "id":"steward","topic_id":null,"display_name":"Steward","description":"","instructions":"",
        "model_id":null,"skills":[],"output_schema":null,"output_max_retries":null,"light_work":false,
        "tool_permissions":{"allow":["*"],"deny":["other-group"],"bundles":{}}
    })).unwrap()).await.unwrap();
    let Json(response) = effective_agent_definitions_for_scope(&state, topic.id)
        .await
        .unwrap();
    for id in ["gateway", "retired"] {
        let agent = response
            .definitions
            .iter()
            .find(|row| row.id == id)
            .unwrap();
        assert_eq!(agent.unmatched_denials, ["review", "topic-group"]);
    }
    let agent = response
        .definitions
        .iter()
        .find(|row| row.id == "steward")
        .unwrap();
    assert_eq!(
        serde_json::to_value(agent).unwrap()["unmatched_denials"],
        serde_json::json!(["former-group", "other-group", "review"])
    );
}
