//! Who serves each control of the page that a plugin can provide: a browser
//! control it offers to replace, and a button it puts under a reply.
//!
//! The Plugins page and the `plugin_package` tool give one account, made
//! here, of how each control stands under the settings for the installation
//! and for a topic, as things are or as they will be once a change being
//! asked about is made ([`Prospect`]). It reads the layers a new
//! conversation would, and neither draws nor records a choice.
//!
//! The account follows the selection in [`super::function`]. Swage's own
//! control is always among the choices for a browser control, and serves
//! wherever the plugin chosen cannot. A button under a reply has nothing of
//! Swage's behind it: a package's own button is its own, and where several
//! packages share one, the settings name the plugin, or a conversation is
//! given one by a draw, or the first by name serves.

use std::collections::BTreeSet;

use swage_config::model::ExperimentationConfig;
use swage_protocol::client::plugin::{
    PluginControlPreview, PluginInstallEnablement, ProvidedReplyControl, ProvidedWebAction,
};
use uuid::Uuid;

use super::PluginService;
use super::function::{BUILT_IN, Function, FunctionKind};
use crate::state::AppState;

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

/// The settings a new conversation would read, for the installation and for
/// one topic. A missing or unreadable topic gives no account of its own, so
/// that it never inherits a misleading one.
#[derive(Clone)]
pub(crate) struct SettingsLayers {
    installation: ExperimentationConfig,
    topic: Option<(Uuid, ExperimentationConfig)>,
}

impl SettingsLayers {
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
                .map(|resolved| (id, resolved.experimentation)),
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

    /// These settings over the plugins installed now, or as `prospect`
    /// would leave them.
    pub(crate) fn over(
        self,
        plugins: &PluginService,
        prospect: Option<Prospect<'_>>,
    ) -> ControlSettings {
        ControlSettings {
            layers: self,
            standings: Standings::read(plugins, prospect),
        }
    }
}

pub(crate) struct ControlSettings {
    layers: SettingsLayers,
    standings: Standings,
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
        SettingsLayers::read(state, topic_id, agent)
            .await
            .over(&state.plugins, prospect)
    }

    /// The control named `name` of `kind` that `plugin` declares. A browser
    /// control is one control whoever offers it. A button is its package's
    /// own unless the package shares it.
    fn control(&self, plugin: &str, kind: FunctionKind, name: &str) -> Function {
        if kind == FunctionKind::WebAction {
            return Function::shared(kind, name);
        }
        self.standings
            .plugins
            .iter()
            .find(|offering| offering.name == plugin)
            .and_then(|offering| {
                offering
                    .functions
                    .iter()
                    .find(|function| function.kind == kind && function.name == name)
            })
            .cloned()
            .unwrap_or_else(|| Function::private(kind, name, plugin))
    }

    fn installation_choice(&self, control: &Function) -> String {
        self.standings
            .account(&self.layers.installation, control, None)
    }

    fn topic_choice_of(&self, control: &Function) -> Option<String> {
        let (id, config) = self.layers.topic.as_ref()?;
        Some(self.standings.account(config, control, Some(*id)))
    }

    /// Who serves `plugin`'s control in the topic read, where it was read.
    pub(crate) fn topic_choice(
        &self,
        plugin: &str,
        kind: FunctionKind,
        name: &str,
    ) -> Option<String> {
        self.topic_choice_of(&self.control(plugin, kind, name))
    }

    /// Say of each control `plugin` declares who serves it.
    pub(crate) fn describe(
        &self,
        plugin: &str,
        actions: &mut [ProvidedWebAction],
        buttons: &mut [ProvidedReplyControl],
    ) {
        for action in actions {
            let control = self.control(plugin, FunctionKind::WebAction, &action.name);
            action.installation_choice = Some(self.installation_choice(&control));
            action.topic_choice = self.topic_choice_of(&control);
        }
        for button in buttons {
            let control = self.control(plugin, FunctionKind::ReplyControl, &button.name);
            button.installation_choice = Some(self.installation_choice(&control));
            button.topic_choice = self.topic_choice_of(&control);
        }
    }

    /// The controls the package of `manifest` declares, each with who
    /// serves it.
    pub(crate) fn preview(&self, manifest: &swage_plugin::PluginManifest) -> PluginControlPreview {
        let mut preview = PluginControlPreview {
            name: manifest.name.clone(),
            web_actions: super::web_action::offers(manifest),
            reply_controls: manifest
                .provides
                .reply_controls
                .iter()
                .cloned()
                .map(Into::into)
                .collect(),
        };
        self.describe(
            &manifest.name,
            &mut preview.web_actions,
            &mut preview.reply_controls,
        );
        preview
    }
}

/// Why a plugin cannot serve a control in a scope.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Standing {
    Serves,
    SwitchedOff,
    NotInstalled,
    DoesNotLoad,
    NotOffered,
}

/// Which installed plugins provide each control, and where each is on.
struct Standings {
    /// By name, which is the order a default is taken in.
    plugins: Vec<Offering>,
}

struct Offering {
    name: String,
    /// What the serving revision provides, as selection sees it: a browser
    /// control only where the package shares it, since one it keeps to
    /// itself replaces nothing.
    functions: BTreeSet<Function>,
    installed: bool,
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

fn provided(manifest: &swage_plugin::PluginManifest) -> BTreeSet<Function> {
    Function::provided_by(manifest).collect()
}

impl Standings {
    fn read(plugins: &PluginService, prospect: Option<Prospect<'_>>) -> Self {
        let mut offerings: Vec<_> = plugins
            .read()
            .iter()
            .map(|(name, plugin)| Offering {
                name: name.clone(),
                functions: plugin
                    .active
                    .as_ref()
                    .map(|active| provided(&active.manifest))
                    .unwrap_or_default(),
                installed: true,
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
                            functions: BTreeSet::new(),
                            installed: true,
                            loads: true,
                            enabled_for_install: false,
                            enabled_topics: BTreeSet::new(),
                            disabled_topics: BTreeSet::new(),
                        });
                        offerings.len() - 1
                    });
                let offering = &mut offerings[index];
                offering.functions = provided(manifest);
                // Whether the new revision loads is known only once it is installed.
                offering.loads = true;
                // A package with a wrapper for provider calls is installed
                // with its enablement left as it is, whatever was asked.
                let enable = if manifest.provides.provider_wrappers.is_empty() {
                    enable
                } else {
                    &PluginInstallEnablement::Unchanged
                };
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
            // What it provided is kept, so that its controls can still be
            // told apart as shared or its own.
            Some(Prospect::Remove { plugin }) => {
                if let Some(offering) = offerings
                    .iter_mut()
                    .find(|offering| offering.name == plugin)
                {
                    offering.installed = false;
                }
            }
            None => {}
        }
        offerings.sort_by(|a, b| a.name.cmp(&b.name));
        Self { plugins: offerings }
    }

    fn standing(&self, plugin: &str, control: &Function, topic_id: Option<Uuid>) -> Standing {
        let Some(offering) = self
            .plugins
            .iter()
            .find(|offering| offering.name == plugin && offering.installed)
        else {
            return Standing::NotInstalled;
        };
        if !offering.loads {
            Standing::DoesNotLoad
        } else if !offering.functions.contains(control) {
            Standing::NotOffered
        } else if !offering.enabled_in(topic_id) {
            Standing::SwitchedOff
        } else {
            Standing::Serves
        }
    }

    /// The plugins that can serve `control` in the scope, by name.
    fn serving(&self, control: &Function, topic_id: Option<Uuid>) -> Vec<&str> {
        self.plugins
            .iter()
            .filter(|offering| self.standing(&offering.name, control, topic_id) == Standing::Serves)
            .map(|offering| offering.name.as_str())
            .collect()
    }

    /// Who serves `control` for a conversation that first opens under
    /// `config` in `topic_id` (none: the installation's own answer).
    fn account(
        &self,
        config: &ExperimentationConfig,
        control: &Function,
        topic_id: Option<Uuid>,
    ) -> String {
        let here = if topic_id.is_some() {
            "in this topic"
        } else {
            "for this installation"
        };
        let cannot = |plugin: &str| match self.standing(plugin, control, topic_id) {
            Standing::Serves => None,
            Standing::SwitchedOff => Some(format!("is switched off {here}")),
            Standing::NotInstalled => Some("is not installed".to_owned()),
            Standing::DoesNotLoad => Some("does not load".to_owned()),
            Standing::NotOffered => Some(
                if control.kind == FunctionKind::WebAction {
                    "does not offer this control"
                } else {
                    "does not offer this button"
                }
                .to_owned(),
            ),
        };
        let listed = |plugins: &[&str]| format!("plugin {}", plugins.join(", plugin "));
        let location = control.kind.location(&control.name);
        let serving = self.serving(control, topic_id);

        if control.kind == FunctionKind::WebAction {
            const BUILT_IN_CONTROL: &str = "Swage’s built-in control";
            if !config.locations.contains_key(&location) || !config.is_enabled_for(&location) {
                return BUILT_IN_CONTROL.into();
            }
            return match config.forced_variant_for(&location) {
                Some(BUILT_IN) => BUILT_IN_CONTROL.into(),
                Some(plugin) => match cannot(plugin) {
                    None => format!("plugin {plugin}"),
                    Some(waiting) => format!(
                        "plugin {plugin}, which {waiting}. {BUILT_IN_CONTROL} serves until that plugin can"
                    ),
                },
                None if serving.is_empty() => {
                    format!("{BUILT_IN_CONTROL}, as no plugin switched on {here} offers this one")
                }
                None => format!(
                    "a draw for each conversation between {BUILT_IN_CONTROL} and {}",
                    listed(&serving)
                ),
            };
        }

        const NO_BUTTON: &str = "no button";
        if let Some(owner) = &control.private_to {
            return match cannot(owner) {
                None => format!("plugin {owner}"),
                Some(why) => format!("{NO_BUTTON}, as plugin {owner} {why}"),
            };
        }
        let none_offers =
            || format!("{NO_BUTTON}, as no plugin switched on {here} offers this one");
        if !config.is_enabled_for(&location) {
            return match serving.as_slice() {
                [] => none_offers(),
                [only] => format!("plugin {only}"),
                [first, ..] => format!(
                    "plugin {first}, as the first by name of those that offer this button {here}: {}",
                    listed(&serving)
                ),
            };
        }
        match config.forced_variant_for(&location) {
            Some(plugin) => match cannot(plugin) {
                None => format!("plugin {plugin}"),
                Some(waiting) => format!(
                    "plugin {plugin}, which {waiting}. No button is shown until that plugin can serve"
                ),
            },
            None => match serving.as_slice() {
                [] => none_offers(),
                [only] => format!("plugin {only}"),
                _ => format!("a draw for each conversation between {}", listed(&serving)),
            },
        }
    }
}
