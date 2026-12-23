use swage_storage::fixtures::new_session;
use uuid::Uuid;

use super::{
    EffectiveAgentDefinitionSourceScope, Json, effective_agent_definition_response,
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
        effective_agent_definition_response(effective(None, true), None).source_scope,
        EffectiveAgentDefinitionSourceScope::BuiltIn
    );
    assert_eq!(
        effective_agent_definition_response(effective(None, false), None).source_scope,
        EffectiveAgentDefinitionSourceScope::Global
    );
    assert_eq!(
        effective_agent_definition_response(effective(Some(Uuid::new_v4()), false), None)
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
