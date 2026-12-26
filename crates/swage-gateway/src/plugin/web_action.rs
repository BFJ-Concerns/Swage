//! Browser actions are selected here and invoked entirely on the page.
//! Even a message that has never left the browser can use the same action.

use std::collections::BTreeSet;

use swage_config::model::ExperimentationConfig;
use swage_core::GatewayError;
use swage_plugin::manifest::WEB_ACTION_NAMESPACE;
use swage_protocol::client::plugin::WebActionModules;
use swage_storage::AuditEventFilter;
use uuid::Uuid;

use super::PluginService;
use super::function::{Function, FunctionKind, FunctionSelection, ScopedFunctions};
use crate::state::AppState;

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
