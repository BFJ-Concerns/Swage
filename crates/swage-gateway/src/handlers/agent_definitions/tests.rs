use uuid::Uuid;

use super::{EffectiveAgentDefinitionSourceScope, effective_agent_definition_response};

#[test]
fn effective_agent_response_maps_each_source_scope() {
    fn effective(
        topic_id: Option<Uuid>,
        is_builtin: bool,
    ) -> crate::service::EffectiveAgentDefinition {
        crate::service::EffectiveAgentDefinition {
            definition: swage_storage::NewAgentDefinition {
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
