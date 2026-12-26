//! Browser actions are selected here and invoked entirely on the page.
//! Even a message that has never left the browser can use the same action.

use swage_core::GatewayError;
use swage_protocol::client::plugin::WebActionModules;
use uuid::Uuid;

use super::function::FunctionKind;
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
    let functions = state.plugins.scoped_functions(Some(session.topic_id));
    let actions: Vec<_> = functions
        .functions()
        .filter(|function| function.kind == FunctionKind::WebAction)
        .collect();
    let mut result = WebActionModules::default();
    if actions.is_empty() {
        return Ok(result);
    }
    let topic =
        state
            .topic_store
            .get(session.topic_id)
            .await?
            .ok_or(GatewayError::TopicNotFound {
                id: session.topic_id,
            })?;
    let config = crate::turn::load_session_config(state, &topic.location(), &session.agent_id)?;
    for action in actions {
        // An unavailable choice leaves just this action with its built-in.
        if let Ok(Some(binding)) = functions
            .select(
                &state.plugins,
                state.storage.as_ref(),
                &config.experimentation,
                action,
                Some(id),
                None,
            )
            .await
            && let Some(module) = binding.resolve(&state.plugins, |function, manifest, _| {
                manifest.provides.web_actions.get(&function.name).cloned()
            })
        {
            result.modules.insert(action.name.clone(), module);
        }
    }
    Ok(result)
}
