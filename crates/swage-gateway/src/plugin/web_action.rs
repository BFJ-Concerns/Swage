//! Browser actions are selected here and invoked entirely on the page.
//! Even a message that has never left the browser can use the same action.

use std::collections::BTreeSet;

use swage_config::model::ExperimentationConfig;
use swage_core::GatewayError;
use swage_plugin::manifest::WEB_ACTION_NAMESPACE;
use swage_protocol::client::plugin::{ProvidedWebAction, WebActionModules};
use swage_storage::AuditEventFilter;
use uuid::Uuid;

use super::PluginService;
use super::function::{Function, FunctionKind, FunctionSelection, ScopedFunctions};
use crate::state::AppState;

pub(crate) fn offers(manifest: &swage_plugin::PluginManifest) -> Vec<ProvidedWebAction> {
    manifest
        .provides
        .web_actions
        .keys()
        .map(|name| ProvidedWebAction {
            name: name.clone(),
            label: match name.as_str() {
                "copy_message" => "Copy message".into(),
                "download_transcript" => "Download transcript".into(),
                other => other.replace('_', " "),
            },
            installation_choice: None,
            topic_choice: None,
        })
        .collect()
}

/// Read the same layers as a new conversation, without drawing or recording
/// a choice. A missing or unreadable topic must not inherit a misleading answer.
pub(crate) struct ControlSettings {
    installation: ExperimentationConfig,
    topic: Option<ExperimentationConfig>,
}

impl ControlSettings {
    pub(crate) async fn read(
        state: &AppState,
        topic_id: Option<Uuid>,
        agent: Option<&str>,
    ) -> Self {
        let config = state.active_config();
        let topic = if let Some(id) = topic_id {
            match state.topic_store.get(id).await {
                Ok(Some(topic)) => swage_config::overlay_scope_configuration(
                    config.clone(),
                    &state.config_root,
                    &topic.location(),
                    agent,
                )
                .ok()
                .map(|resolved| resolved.experimentation),
                Ok(None) | Err(_) => None,
            }
        } else {
            None
        };
        Self {
            installation: config.experimentation,
            topic,
        }
    }

    pub(crate) fn topic_choice(&self, name: &str) -> Option<String> {
        self.topic
            .as_ref()
            .map(|config| choice(config, &FunctionKind::WebAction.location(name)))
    }

    pub(crate) fn describe(&self, actions: &mut [ProvidedWebAction]) {
        for action in actions {
            let location = FunctionKind::WebAction.location(&action.name);
            action.installation_choice = Some(choice(&self.installation, &location));
            action.topic_choice = self.topic_choice(&action.name);
        }
    }
}

fn choice(config: &ExperimentationConfig, location: &str) -> String {
    let selection = if config.locations.contains_key(location) && config.is_enabled_for(location) {
        config.forced_variant_for(location)
    } else {
        Some(super::function::BUILT_IN)
    };
    match selection {
        Some(super::function::BUILT_IN) => "Swage’s built-in control".into(),
        Some(plugin) => format!("plugin {plugin}"),
        None => "a draw between Swage and enabled plugins for each conversation".into(),
    }
}

pub(crate) async fn for_session(
    state: &AppState,
    id: Uuid,
) -> Result<WebActionModules, GatewayError> {
    let session = state
        .storage
        .get_session(id)
        .await?
        .ok_or(GatewayError::ConversationNotFound { id })?;
    let topic =
        state
            .topic_store
            .get(session.topic_id)
            .await?
            .ok_or(GatewayError::TopicNotFound {
                id: session.topic_id,
            })?;
    let config = crate::turn::load_session_config(state, &topic.location(), &session.agent_id)?;
    let functions = state.plugins.scoped_functions(Some(session.topic_id));
    select(&state.plugins, &functions, &config.experimentation, id).await
}

async fn select(
    plugins: &PluginService,
    functions: &ScopedFunctions,
    config: &ExperimentationConfig,
    id: Uuid,
) -> Result<WebActionModules, GatewayError> {
    // Installing a candidate alone never opts an action in. A session's
    // choice outlives both its configuration and its last eligible plugin.
    let prefix = format!("{WEB_ACTION_NAMESPACE}.");
    let recorded = plugins
        .storage
        .list_audit_events_filtered(AuditEventFilter {
            session_id: Some(id),
            entity_kind: Some("experiment_location".into()),
            entity_id_prefix: Some(prefix.clone()),
            event_kind: Some("variant_selected".into()),
            // One decision per web action. A page boundary must never turn
            // an older choice into an implicit built-in.
            limit: usize::MAX,
            ..Default::default()
        })
        .await?;
    let names: BTreeSet<_> = config
        .locations
        .keys()
        .chain(recorded.iter().map(|event| &event.entity_id))
        .filter_map(|location| location.strip_prefix(&prefix))
        .collect();
    let mut result = WebActionModules::default();
    for name in names {
        let action = Function::shared(FunctionKind::WebAction, name);
        let selection = functions
            .select(
                plugins,
                plugins.storage.as_ref(),
                config,
                &action,
                Some(id),
                None,
            )
            .await;
        let module = match selection {
            Ok(FunctionSelection::BuiltIn) => continue,
            Ok(FunctionSelection::Plugin(binding)) => binding
                .resolve(plugins, |function, manifest, _| {
                    manifest.provides.web_actions.get(&function.name).cloned()
                }),
            Ok(FunctionSelection::Unavailable) | Err(_) => None,
        };
        result.modules.insert(action.name, module);
    }
    Ok(result)
}

#[cfg(test)]
mod tests;
