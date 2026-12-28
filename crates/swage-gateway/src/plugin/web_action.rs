//! Browser actions are selected here and invoked entirely on the page.
//! Even a message that has never left the browser can use the same action.

use std::collections::BTreeSet;

use swage_config::model::ExperimentationConfig;
use swage_core::GatewayError;
use swage_plugin::manifest::WEB_ACTION_NAMESPACE;
use swage_protocol::client::plugin::{
    PluginInstallEnablement, ProvidedWebAction, WebActionModules,
};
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

/// Read the same layers as a new conversation, without drawing or recording
/// a choice. A missing or unreadable topic must not inherit a misleading answer.
pub(crate) struct ControlSettings {
    installation: ExperimentationConfig,
    topic: Option<(Uuid, ExperimentationConfig)>,
    standings: Standings,
}

/// A change being asked about, so that what is shown before it is how each
/// control stands once it is made.
#[derive(Clone, Copy)]
pub(crate) enum Prospect<'a> {
    /// The package installed and enabled as the request says.
    Install {
        manifest: &'a swage_plugin::PluginManifest,
        enable: &'a PluginInstallEnablement,
    },
    /// An installed plugin switched on or off for the install or a topic.
    Switch {
        plugin: &'a str,
        topic_id: Option<Uuid>,
        enabled: bool,
    },
    /// An installed plugin removed.
    Remove { plugin: &'a str },
}

impl ControlSettings {
    pub(crate) async fn read(
        state: &AppState,
        topic_id: Option<Uuid>,
        agent: Option<&str>,
    ) -> Self {
        Self::read_with(state, topic_id, agent, None).await
    }

    pub(crate) async fn read_with(
        state: &AppState,
        topic_id: Option<Uuid>,
        agent: Option<&str>,
        prospect: Option<Prospect<'_>>,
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
                .map(|resolved| (id, resolved.experimentation)),
                Ok(None) | Err(_) => None,
            }
        } else {
            None
        };
        Self {
            installation: config.experimentation,
            topic,
            standings: Standings::read(&state.plugins, prospect),
        }
    }

    pub(crate) fn topic_choice(&self, name: &str) -> Option<String> {
        let (id, config) = self.topic.as_ref()?;
        Some(self.standings.account(config, name, Some(*id)))
    }

    pub(crate) fn describe(&self, actions: &mut [ProvidedWebAction]) {
        for action in actions {
            action.installation_choice = Some(self.standings.account(
                &self.installation,
                &action.name,
                None,
            ));
            action.topic_choice = self.topic_choice(&action.name);
        }
    }
}

/// Why a plugin the settings name cannot serve a web action in a scope.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Standing {
    Serves,
    SwitchedOff,
    NotInstalled,
    DoesNotLoad,
    NotOffered,
}

/// Which installed plugins offer each web action, and where each is on.
struct Standings {
    plugins: Vec<Offering>,
}

struct Offering {
    name: String,
    actions: BTreeSet<String>,
    loads: bool,
    enabled_for_install: bool,
    enabled_topics: BTreeSet<Uuid>,
    disabled_topics: BTreeSet<Uuid>,
}

impl Offering {
    /// As the plugin service applies one scope's answer.
    fn switch(&mut self, topic_id: Option<Uuid>, enabled: bool) {
        match topic_id {
            None => self.enabled_for_install = enabled,
            Some(topic) => {
                self.enabled_topics.remove(&topic);
                self.disabled_topics.remove(&topic);
                if enabled {
                    self.enabled_topics.insert(topic);
                } else {
                    self.disabled_topics.insert(topic);
                }
            }
        }
    }

    fn enabled_in(&self, topic_id: Option<Uuid>) -> bool {
        match topic_id {
            Some(topic) if self.enabled_topics.contains(&topic) => true,
            Some(topic) if self.disabled_topics.contains(&topic) => false,
            _ => self.enabled_for_install,
        }
    }
}

fn shared_actions(manifest: &swage_plugin::PluginManifest) -> BTreeSet<String> {
    manifest
        .provides
        .web_actions
        .keys()
        .filter(|name| manifest.shares_location(&FunctionKind::WebAction.location(name)))
        .cloned()
        .collect()
}

impl Standings {
    fn read(plugins: &PluginService, prospect: Option<Prospect<'_>>) -> Self {
        let mut offerings: Vec<_> = plugins
            .read()
            .iter()
            .map(|(name, plugin)| Offering {
                name: name.clone(),
                actions: plugin
                    .active
                    .as_ref()
                    .map(|active| shared_actions(&active.manifest))
                    .unwrap_or_default(),
                loads: plugin
                    .active
                    .as_ref()
                    .is_some_and(|active| active.execution.is_ok()),
                enabled_for_install: plugin.enabled_for(None),
                enabled_topics: plugin.enabled_topics.iter().copied().collect(),
                disabled_topics: plugin.disabled_topics.iter().copied().collect(),
            })
            .collect();
        match prospect {
            Some(Prospect::Install { manifest, enable }) => {
                let index = offerings
                    .iter()
                    .position(|offering| offering.name == manifest.name)
                    .unwrap_or_else(|| {
                        offerings.push(Offering {
                            name: manifest.name.clone(),
                            actions: BTreeSet::new(),
                            loads: true,
                            enabled_for_install: false,
                            enabled_topics: BTreeSet::new(),
                            disabled_topics: BTreeSet::new(),
                        });
                        offerings.len() - 1
                    });
                let offering = &mut offerings[index];
                offering.actions = shared_actions(manifest);
                // Whether the new revision loads is known only once it is installed.
                offering.loads = true;
                match enable {
                    PluginInstallEnablement::Install => offering.switch(None, true),
                    PluginInstallEnablement::Topic { topic_id } => {
                        offering.switch(Some(*topic_id), true);
                    }
                    PluginInstallEnablement::Unchanged => {}
                }
            }
            Some(Prospect::Switch {
                plugin,
                topic_id,
                enabled,
            }) => {
                if let Some(offering) = offerings
                    .iter_mut()
                    .find(|offering| offering.name == plugin)
                {
                    offering.switch(topic_id, enabled);
                }
            }
            Some(Prospect::Remove { plugin }) => {
                offerings.retain(|offering| offering.name != plugin)
            }
            None => {}
        }
        Self { plugins: offerings }
    }

    fn standing(&self, plugin: &str, action: &str, topic_id: Option<Uuid>) -> Standing {
        let Some(offering) = self.plugins.iter().find(|offering| offering.name == plugin) else {
            return Standing::NotInstalled;
        };
        if !offering.loads {
            Standing::DoesNotLoad
        } else if !offering.actions.contains(action) {
            Standing::NotOffered
        } else if !offering.enabled_in(topic_id) {
            Standing::SwitchedOff
        } else {
            Standing::Serves
        }
    }

    /// Who serves `action` for a conversation that first opens under
    /// `config` in `topic_id` (none: the installation's own answer).
    fn account(
        &self,
        config: &ExperimentationConfig,
        action: &str,
        topic_id: Option<Uuid>,
    ) -> String {
        const BUILT_IN_CONTROL: &str = "Swage’s built-in control";
        let location = FunctionKind::WebAction.location(action);
        if !config.locations.contains_key(&location) || !config.is_enabled_for(&location) {
            return BUILT_IN_CONTROL.into();
        }
        match config.forced_variant_for(&location) {
            Some(super::function::BUILT_IN) => BUILT_IN_CONTROL.into(),
            Some(plugin) => {
                let here = if topic_id.is_some() {
                    "in this topic"
                } else {
                    "for this installation"
                };
                let waiting = match self.standing(plugin, action, topic_id) {
                    Standing::Serves => return format!("plugin {plugin}"),
                    Standing::SwitchedOff => format!("is switched off {here}"),
                    Standing::NotInstalled => "is not installed".to_owned(),
                    Standing::DoesNotLoad => "does not load".to_owned(),
                    Standing::NotOffered => "does not offer this control".to_owned(),
                };
                format!(
                    "plugin {plugin}, which {waiting}. {BUILT_IN_CONTROL} serves until that plugin can"
                )
            }
            None => {
                let candidates: Vec<_> = self
                    .plugins
                    .iter()
                    .filter(|offering| {
                        self.standing(&offering.name, action, topic_id) == Standing::Serves
                    })
                    .map(|offering| offering.name.as_str())
                    .collect();
                if candidates.is_empty() {
                    format!(
                        "{BUILT_IN_CONTROL}, as no plugin switched on {} offers this one",
                        if topic_id.is_some() {
                            "in this topic"
                        } else {
                            "for this installation"
                        }
                    )
                } else {
                    format!(
                        "a draw for each conversation between {BUILT_IN_CONTROL} and plugin {}",
                        candidates.join(", plugin ")
                    )
                }
            }
        }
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
