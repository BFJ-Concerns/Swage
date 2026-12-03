//! Resolve the workflow's applicable roles against one running catalogue.

use serde_json::Value;
use swage_storage::WorkflowRunModels;
use uuid::Uuid;

use crate::error::ApiError;
use crate::state::AppState;
use crate::turn::load_session_config;

pub(super) async fn capture_models(
    state: &AppState,
    topic_id: Uuid,
    source: &str,
    args: &Value,
    inherited: Option<String>,
) -> Result<WorkflowRunModels, ApiError> {
    let roles = swage_workflow::script_meta(source)
        .map_err(ApiError::validation)?
        .model_roles;
    let mut captured = WorkflowRunModels {
        inherited,
        ..Default::default()
    };
    if roles.is_empty() {
        return Ok(captured);
    }
    let topic = state
        .topic_store
        .get(topic_id)
        .await
        .map_err(super::internal)?
        .ok_or_else(|| ApiError::not_found("topic", topic_id))?;
    let config = load_session_config(
        state,
        &topic.location(),
        swage_config::RESERVED_WORKFLOW_AGENT_ID,
    )
    .map_err(super::internal)?;
    for (name, role) in roles {
        let invalid =
            |reason: String| ApiError::validation(format!("model role '{name}': {reason}"));
        let condition = swage_core::json_schema_validator(&role.when).map_err(invalid)?;
        if !condition.is_valid(args) {
            continue;
        }
        let choice = match role.override_from.as_deref() {
            Some(pointer) => {
                if !valid_pointer(pointer) {
                    return Err(invalid(format!(
                        "invalid override JSON Pointer '{pointer}'"
                    )));
                }
                args.pointer(pointer)
                    .map(|value| {
                        value
                            .as_str()
                            .filter(|choice| !choice.trim().is_empty())
                            .ok_or_else(|| {
                                invalid(format!(
                                    "override at '{pointer}' must name a catalogue model"
                                ))
                            })
                    })
                    .transpose()?
                    .unwrap_or(&role.default_model)
            }
            None => &role.default_model,
        };
        let key = crate::turn::resolve_requested_turn_model(&config, choice)
            .map_err(|error| invalid(error.to_string()))?;
        captured.roles.insert(name, key);
    }
    Ok(captured)
}

fn valid_pointer(pointer: &str) -> bool {
    (pointer.is_empty() || pointer.starts_with('/'))
        && pointer
            .split('~')
            .skip(1)
            .all(|escaped| matches!(escaped.as_bytes().first(), Some(b'0' | b'1')))
}
