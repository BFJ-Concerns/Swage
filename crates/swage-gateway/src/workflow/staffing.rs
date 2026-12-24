//! The models a run's roles are given when it starts.
//!
//! A role that names a model, through the caller's argument or its own
//! `defaultModel`, is resolved in the run's catalogue and refuses the start
//! where that catalogue has no such model. A role marked light takes the
//! Light work model. Any other role is given none, and its work runs on the
//! model of the conversation that started the run, or the topic's default
//! where none did, as work naming no model does everywhere: nothing here picks a model nobody chose.

use serde_json::Value;
use swage_storage::{WorkflowCatalogueScope, WorkflowRunModels};
use uuid::Uuid;

use crate::error::ApiError;
use crate::state::AppState;
use crate::turn::load_session_config;

/// Bind the roles `source` declares that apply to `args`, and settle the
/// catalogue the run reads its model names in: the starting conversation's,
/// or the topic's workflow catalogue where no conversation started the run.
pub(super) async fn capture_models(
    state: &AppState,
    topic_id: Uuid,
    source: &str,
    args: &Value,
    mut captured: WorkflowRunModels,
) -> Result<WorkflowRunModels, ApiError> {
    let roles = swage_workflow::script_meta(source)
        .map_err(ApiError::validation)?
        .model_roles;
    let scope = captured
        .catalogue_scope
        .get_or_insert(WorkflowCatalogueScope {
            topic_id,
            agent_id: None,
        })
        .clone();
    if roles.is_empty() && captured.inherited.is_none() {
        return Ok(captured);
    }
    let config = scoped_catalogue_config(state, &scope).await?;
    // The model work naming none runs on, for the family its roles are of.
    let own_family = if captured.inherited.is_some() {
        let origin = inherited_catalogue_config(state, topic_id, &captured).await?;
        ensure_inherited_model_offered(&origin, &captured).map_err(ApiError::validation)?;
        captured
            .inherited
            .as_deref()
            .and_then(|key| model_family(&origin, key))
    } else {
        model_family(&config, &config.models.default)
    };
    for (name, role) in roles {
        let invalid =
            |reason: String| ApiError::validation(format!("model role '{name}': {reason}"));
        let condition = swage_core::json_schema_validator(&role.when).map_err(invalid)?;
        if !condition.is_valid(args) {
            continue;
        }
        let named = match role.override_from.as_deref() {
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
            }
            None => None,
        }
        .or(role.default_model.as_deref());
        let key = match named {
            Some(named) => Some(
                crate::turn::resolve_requested_turn_model(&config, named)
                    .map_err(|error| invalid(error.to_string()))?,
            ),
            None if role.light_work => {
                Some(config.models.light_work_key("").to_owned()).filter(|key| !key.is_empty())
            }
            None => None,
        };
        let family = match key.as_deref() {
            Some(key) => model_family(&config, key),
            None => own_family,
        };
        if let Some(family) = family {
            captured
                .role_families
                .insert(name.clone(), family.to_owned());
        }
        captured.roles.insert(name, key);
    }
    Ok(captured)
}

/// The vendor family of the model `key` names in `config`, where its name
/// says one.
fn model_family(config: &swage_config::ResolvedConfig, key: &str) -> Option<&'static str> {
    let entry = config.models.entries.get(key)?;
    swage_context::working_norms::ModelFamily::from_model_id(&entry.model_id).name()
}

pub(super) async fn scoped_catalogue_config(
    state: &AppState,
    scope: &swage_storage::WorkflowCatalogueScope,
) -> Result<swage_config::ResolvedConfig, ApiError> {
    catalogue_config(
        state,
        scope.topic_id,
        scope
            .agent_id
            .as_deref()
            .unwrap_or(swage_config::RESERVED_WORKFLOW_AGENT_ID),
    )
    .await
}

/// The configuration a run's own model choices resolve against: the scope
/// that supplied its catalogue, where one did, else its topic's.
pub(super) async fn run_catalogue_config(
    state: &AppState,
    run: &swage_storage::WorkflowRunRecord,
) -> Result<swage_config::ResolvedConfig, ApiError> {
    match &run.models.catalogue_scope {
        Some(scope) => scoped_catalogue_config(state, scope).await,
        None => {
            catalogue_config(
                state,
                run.topic_id,
                swage_config::RESERVED_WORKFLOW_AGENT_ID,
            )
            .await
        }
    }
}

/// The configuration whose catalogue a run's inherited model is a key of:
/// the scope it came from, else the run's own catalogue.
pub(super) async fn inherited_catalogue_config(
    state: &AppState,
    topic_id: Uuid,
    models: &WorkflowRunModels,
) -> Result<swage_config::ResolvedConfig, ApiError> {
    match models
        .inherited_scope
        .as_ref()
        .or(models.catalogue_scope.as_ref())
    {
        Some(scope) => scoped_catalogue_config(state, scope).await,
        None => catalogue_config(state, topic_id, swage_config::RESERVED_WORKFLOW_AGENT_ID).await,
    }
}

/// Refuse work that would run on the model of the conversation that started
/// its run, `models.inherited`, once `origin` (the configuration it came
/// from) no longer offers it as the model the run started on. The work is
/// the conversation's, so it never moves to another model.
pub(super) fn ensure_inherited_model_offered(
    origin: &swage_config::ResolvedConfig,
    models: &WorkflowRunModels,
) -> Result<(), String> {
    let Some(key) = models.inherited.as_deref() else {
        return Ok(());
    };
    let reason = match origin.models.entries.get(key) {
        Some(entry)
            if models.inherited_model.as_ref().is_some_and(|started_on| {
                started_on.provider_id != entry.provider_id || started_on.model_id != entry.model_id
            }) =>
        {
            "now the name of a different model"
        }
        Some(_) => return Ok(()),
        None => crate::turn::model_unavailable_reason(&origin.models, key),
    };
    Err(conversation_model_refusal(key, reason))
}

/// Why work on the model of the conversation that started a workflow,
/// `key`, cannot run: that model is `reason`.
pub(super) fn conversation_model_refusal(key: &str, reason: &str) -> String {
    format!(
        "the model of the conversation that started this workflow, '{key}', is {reason}. \
         Switch it back on, or choose an offered model for the conversation and start the \
         workflow again."
    )
}

async fn catalogue_config(
    state: &AppState,
    topic_id: Uuid,
    agent_id: &str,
) -> Result<swage_config::ResolvedConfig, ApiError> {
    let topic = state
        .topic_store
        .get(topic_id)
        .await
        .map_err(super::internal)?
        .ok_or_else(|| ApiError::not_found("topic", topic_id))?;
    load_session_config(state, &topic.location(), agent_id).map_err(super::internal)
}

fn valid_pointer(pointer: &str) -> bool {
    (pointer.is_empty() || pointer.starts_with('/'))
        && pointer
            .split('~')
            .skip(1)
            .all(|escaped| matches!(escaped.as_bytes().first(), Some(b'0' | b'1')))
}
