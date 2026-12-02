//! A workflow chooses a worker by role or by a model named in its arguments.
//! Capture the catalogue names once, alongside the arguments that select them.
//! A child gets its own snapshot when created. Replay reads the stored inputs.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use serde_json::{Map, Value};
use uuid::Uuid;

use crate::error::ApiError;
use crate::state::AppState;
use crate::turn::{load_session_config, resolve_model_catalogue_entry};

static SHIPPED_MODELS: LazyLock<BTreeMap<String, String>> = LazyLock::new(|| {
    toml::from_str(include_str!(
        "../../../../shipped/config/workflow-models.toml"
    ))
    .expect("shipped workflow model defaults must be a TOML table of model names")
});

pub(super) async fn run_arguments(
    state: &AppState,
    topic_id: Uuid,
    source: &str,
    mut args: Value,
) -> Result<Value, ApiError> {
    let roles = swage_workflow::script_meta(source)
        .map_err(ApiError::validation)?
        .model_roles;
    if roles.is_empty() {
        return Ok(args);
    }
    let object = args.as_object_mut().ok_or_else(|| {
        ApiError::validation("a workflow declaring modelRoles needs object arguments".into())
    })?;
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
    let mut names = Map::new();
    // Take the same first alias match as the catalogue lookup. An exact
    // key always wins, whichever entry contributes the alias.
    for (key, entry) in &config.models.entries {
        names.insert(key.clone(), Value::String(key.clone()));
        for alias in &entry.aliases {
            names
                .entry(alias)
                .or_insert_with(|| Value::String(key.clone()));
        }
    }
    for role in roles {
        if let Some(default) = SHIPPED_MODELS.get(&role)
            && let Some((key, _)) = resolve_model_catalogue_entry(&config.models, default)
        {
            names
                .entry(role)
                .or_insert_with(|| Value::String(key.into()));
        }
    }
    object.insert("workerModels".into(), Value::Object(names));
    Ok(args)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::SHIPPED_MODELS;

    #[test]
    fn shipped_workflow_roles_match_the_model_defaults() {
        let mut declared = BTreeSet::new();
        for skill in ["assembly", "commission", "maestro", "research", "shakedown"] {
            for file in crate::shipped_skills::workflow_files(skill) {
                swage_workflow::parse_workflow(file.contents)
                    .unwrap_or_else(|error| panic!("{}: {error}", file.path));
                let meta = swage_workflow::script_meta(file.contents)
                    .unwrap_or_else(|error| panic!("{}: {error}", file.path));
                declared.extend(meta.model_roles);
            }
        }
        assert_eq!(declared, SHIPPED_MODELS.keys().cloned().collect());
    }
}
