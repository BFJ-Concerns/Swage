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
use crate::experimentation::{NOT_SERVED, SERVED_AGAIN};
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
        let location = FunctionKind::WebAction.location(name);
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
        let (serving, waiting_on) = match selection {
            Ok(FunctionSelection::BuiltIn) => continue,
            Ok(FunctionSelection::Plugin(binding)) => {
                let module = binding.resolve(plugins, |function, manifest, _| {
                    manifest.provides.web_actions.get(&function.name).cloned()
                });
                match module {
                    Some(module) => (Some((binding.owner, module)), None),
                    // The plugin left the scope after it was chosen from it.
                    None => (None, Some(binding.owner)),
                }
            }
            Ok(FunctionSelection::StandIn { waiting_on }) => (None, Some(waiting_on)),
            Ok(FunctionSelection::Unavailable) | Err(_) => {
                result.modules.insert(action.name, None);
                continue;
            }
        };
        record_service(
            plugins.storage.as_ref(),
            id,
            &location,
            waiting_on.as_deref(),
        )
        .await;
        if let Some((owner, module)) = serving {
            // A plugin the person's own settings name is no secret from
            // them. One drawn on trial stays unnamed.
            if config.is_enabled_for(&location)
                && config.forced_variant_for(&location) == Some(owner.as_str())
            {
                result.plugins.insert(action.name.clone(), owner);
            }
            result.modules.insert(action.name, Some(module));
        }
    }
    Ok(result)
}

/// Keep the session's record true of what serves a web action: a note when
/// the built-in starts to serve in place of the plugin chosen (`waiting_on`),
/// and another when that plugin serves again. A conversation opened many
/// times in one state adds nothing.
async fn record_service(
    storage: &dyn swage_storage::store::Storage,
    session_id: Uuid,
    location: &str,
    waiting_on: Option<&str>,
) {
    let latest = storage
        .list_audit_events_filtered(AuditEventFilter {
            session_id: Some(session_id),
            entity_kind: Some("experiment_location".into()),
            entity_id: Some(location.to_owned()),
            event_kinds: vec!["variant_selected", NOT_SERVED, SERVED_AGAIN],
            limit: 1,
            ..Default::default()
        })
        .await;
    let latest = match &latest {
        Ok(events) => events.first(),
        Err(error) => {
            tracing::warn!(%error, location, "what last served a web action could not be read");
            return;
        }
    };
    let standing_in_for = latest
        .filter(|event| event.event_kind == NOT_SERVED)
        .and_then(|event| event.metadata["variant"].as_str());
    let recorded = match (waiting_on, standing_in_for) {
        (Some(plugin), Some(noted)) if plugin == noted => return,
        (None, None) => return,
        (Some(plugin), _) => {
            crate::experimentation::record_not_served(
                storage,
                location,
                plugin,
                Some("Swage’s built-in control"),
                "it is switched off, removed or no longer offers this control",
                crate::experimentation::SelectionContext {
                    session_id: Some(session_id),
                    ..Default::default()
                },
            )
            .await
        }
        (None, Some(plugin)) => {
            crate::experimentation::record_served_again(storage, location, plugin, session_id).await
        }
    };
    if let Err(error) = recorded {
        tracing::warn!(%error, location, "what serves a web action could not be recorded");
    }
}

#[cfg(test)]
mod tests;
