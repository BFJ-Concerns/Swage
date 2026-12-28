//! Selection of installed tools, model providers, reply controls and web actions.
//!
//! A package joins a shared function by listing its location in `variant_of`
//! and providing the named declaration. Its other declarations belong to the
//! package alone. For example, two packages declaring `tools.echo` both
//! provide a tool named `echo`. Install validation owns tool-name collisions
//! outside the group and incompatible public declarations within it
//! (tool schemas and descriptions, reply-control labels and input). Built-in
//! tool names remain reserved.
//!
//! A session offers each eligible function once. Offer and dispatch keep the
//! same binding, reopening it at admission. Public names, schemas and errors
//! describe the function. Package identity belongs to install management,
//! the experiment record and invocation attribution.

use std::collections::BTreeMap;

use swage_config::model::ExperimentationConfig;
use swage_plugin::{HostGrant, PluginManifest, PluginRuntime};
use swage_protocol::client::turn_graph::{HookAttachment, HookPoint};
use swage_protocol::plugin::ConversationPosition;
use swage_provider::attribution::CompletionAttribution;
use uuid::Uuid;

use super::{Execution, PluginService, PluginServiceError, tool::PluginTool};
use crate::experimentation::{SelectionReason, select_stored_session_variant};
use swage_storage::store::Storage;

// The underscore keeps this id outside the plugin namespace.
pub(super) const BUILT_IN: &str = "built_in";

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum FunctionKind {
    Tool,
    Provider,
    ReplyControl,
    WebAction,
}

impl FunctionKind {
    pub(super) fn location(self, name: &str) -> String {
        let namespace = match self {
            Self::Tool => "tools",
            Self::Provider => "providers",
            Self::ReplyControl => "reply_controls",
            Self::WebAction => swage_plugin::manifest::WEB_ACTION_NAMESPACE,
        };
        format!("{namespace}.{name}")
    }
}

#[derive(Clone, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct Function {
    pub(crate) kind: FunctionKind,
    pub(crate) name: String,
    /// A declaration outside a shared location belongs to its package.
    pub(super) private_to: Option<String>,
}

impl Function {
    pub(super) fn shared(kind: FunctionKind, name: &str) -> Self {
        Self {
            kind,
            name: name.to_owned(),
            private_to: None,
        }
    }

    pub(super) fn private(kind: FunctionKind, name: &str, owner: &str) -> Self {
        Self {
            kind,
            name: name.to_owned(),
            private_to: Some(owner.to_owned()),
        }
    }

    pub(super) fn provided_by(manifest: &PluginManifest) -> impl Iterator<Item = Self> {
        let provides = &manifest.provides;
        let tools = provides
            .tools
            .iter()
            .map(|tool| (FunctionKind::Tool, &tool.name));
        let providers = provides
            .providers
            .iter()
            .map(|provider| (FunctionKind::Provider, &provider.name));
        let controls = provides
            .reply_controls
            .iter()
            .map(|control| (FunctionKind::ReplyControl, &control.name));
        let actions = provides
            .web_actions
            .keys()
            .map(|name| (FunctionKind::WebAction, name));
        tools
            .chain(providers)
            .chain(controls)
            .chain(actions)
            .map(move |(kind, name)| {
                let location = kind.location(name);
                let shared = manifest.shares_location(&location);
                Self {
                    kind,
                    name: name.clone(),
                    private_to: (!shared).then(|| manifest.name.clone()),
                }
            })
    }
}

/// Package names are ordered so experimentation off has a reproducible
/// default among the eligible members of a shared function.
pub(crate) struct ScopedFunctions {
    topic_id: Option<Uuid>,
    by_function: BTreeMap<Function, BTreeMap<String, u32>>,
}

impl PluginService {
    pub(crate) fn scoped_functions(&self, topic_id: Option<Uuid>) -> ScopedFunctions {
        let mut by_function = BTreeMap::<_, BTreeMap<_, _>>::new();
        for (owner, plugin) in self.read().iter() {
            if let Some((active, _)) = plugin.eligible_execution(topic_id) {
                for function in Function::provided_by(&active.manifest) {
                    by_function
                        .entry(function)
                        .or_default()
                        .insert(owner.clone(), active.record.revision);
                }
            }
        }
        ScopedFunctions {
            topic_id,
            by_function,
        }
    }
}

/// Losing a plugin never changes the session's choice. A web action whose
/// chosen plugin cannot serve the scope is given back to the built-in until
/// the plugin can, and anything else is unavailable.
pub(crate) enum FunctionSelection {
    BuiltIn,
    Plugin(FunctionBinding),
    /// The built-in serves a web action while the plugin chosen for it is
    /// off, removed or no longer offers it. The choice stands, so the plugin
    /// serves again once it can.
    StandIn {
        waiting_on: String,
    },
    Unavailable,
}

impl FunctionSelection {
    /// For functions served exclusively by plugins.
    pub(super) fn into_plugin(self) -> Option<FunctionBinding> {
        match self {
            Self::Plugin(binding) => Some(binding),
            Self::BuiltIn | Self::StandIn { .. } | Self::Unavailable => None,
        }
    }
}

impl ScopedFunctions {
    pub(crate) fn functions(&self) -> impl Iterator<Item = &Function> {
        self.by_function.keys()
    }

    /// Use the session's effective configuration on first touch. A recorded
    /// owner that left this scope makes the function unavailable.
    pub(crate) async fn select(
        &self,
        plugins: &PluginService,
        storage: &dyn Storage,
        config: &ExperimentationConfig,
        function: &Function,
        session_id: Option<Uuid>,
        turn_id: Option<Uuid>,
    ) -> Result<FunctionSelection, PluginServiceError> {
        let web_action = function.kind == FunctionKind::WebAction;
        let empty = BTreeMap::new();
        let candidates = self.by_function.get(function).unwrap_or(&empty);
        let owner = match &function.private_to {
            Some(owner) => owner.clone(),
            None => {
                let location = function.kind.location(&function.name);
                // A removed opt-in still admits the session's recorded owner,
                // but never draws a new replacement.
                let names: Vec<_> = if web_action && !config.locations.contains_key(&location) {
                    Vec::new()
                } else {
                    candidates.keys().map(String::as_str).collect()
                };
                let default = if web_action {
                    BUILT_IN
                } else if let Some(&first) = names.first() {
                    first
                } else {
                    return Ok(FunctionSelection::Unavailable);
                };
                let unavailable = || {
                    PluginServiceError::Refused(format!(
                        "The configured selection for '{}' is unavailable",
                        function.name
                    ))
                };
                if let Some(session_id) = session_id {
                    let _drawing = plugins.function_selection.lock().await;
                    let decision = match select_stored_session_variant(
                        storage, config, &location, &names, default, session_id, turn_id,
                    )
                    .await
                    {
                        Ok(decision) => decision,
                        // The settings pin a plugin that is no candidate
                        // here. Nothing is recorded as the session's choice,
                        // so the pin takes hold once the plugin serves.
                        Err(error) if web_action => {
                            return Ok(FunctionSelection::StandIn {
                                waiting_on: error.forced_variant,
                            });
                        }
                        Err(error) => {
                            tracing::warn!(%error, "plugin function selection refused");
                            return Err(unavailable());
                        }
                    };
                    if web_action && decision.reason == SelectionReason::RecordUnavailable {
                        return Ok(FunctionSelection::Unavailable);
                    }
                    decision.variant
                } else {
                    // Install-wide use has no session to draw for. The
                    // configured pin can still choose which adapter lists models.
                    let chosen = config
                        .is_enabled_for(&location)
                        .then(|| config.forced_variant_for(&location))
                        .flatten()
                        .unwrap_or(default);
                    if chosen != default && !candidates.contains_key(chosen) {
                        return Err(unavailable());
                    }
                    chosen.to_owned()
                }
            }
        };
        if web_action && owner == BUILT_IN {
            return Ok(FunctionSelection::BuiltIn);
        }
        let Some(&revision) = candidates.get(&owner) else {
            return Ok(if web_action {
                FunctionSelection::StandIn { waiting_on: owner }
            } else {
                FunctionSelection::Unavailable
            });
        };
        Ok(FunctionSelection::Plugin(FunctionBinding {
            function: function.clone(),
            owner,
            revision,
            topic_id: self.topic_id,
        }))
    }
}

/// Internal handle retained between offering a declaration and admitting a
/// call. Each operation obtains its declaration, execution and grants together.
#[derive(Clone)]
pub(crate) struct FunctionBinding {
    function: Function,
    pub(super) owner: String,
    pub(super) revision: u32,
    topic_id: Option<Uuid>,
}

impl FunctionBinding {
    pub(super) fn resolve<T>(
        &self,
        plugins: &PluginService,
        project: impl FnOnce(&Function, &PluginManifest, &Execution) -> Option<T>,
    ) -> Option<T> {
        let installed = plugins.read();
        let plugin = installed.get(&self.owner)?;
        let (active, execution) = plugin.eligible_execution(self.topic_id)?;
        if active.record.revision != self.revision
            || !Function::provided_by(&active.manifest).any(|function| function == self.function)
        {
            return None;
        }
        project(&self.function, &active.manifest, execution)
    }

    /// Materialise the tool for one use. A provider round likewise holds one
    /// resolution across path, request and reply translation.
    pub(crate) fn tool(&self, plugins: &PluginService) -> Option<PluginTool> {
        self.resolve(plugins, |function, manifest, execution| {
            if function.kind != FunctionKind::Tool {
                return None;
            }
            let tool = manifest
                .provides
                .tools
                .iter()
                .find(|tool| tool.name == function.name)?;
            Some(PluginTool::new(
                manifest.name.clone(),
                self.revision,
                tool.clone(),
                manifest.grants(HostGrant::Tools),
                execution.clone(),
            ))
        })
    }
}

/// A tool a serving plugin provides, as a list of tools names it.
pub(crate) struct ServingTool {
    pub plugin: String,
    pub name: String,
    pub description: String,
}

impl PluginService {
    /// Stable names available to the operator's approval picker, including
    /// tools enabled only for a topic.
    pub(crate) fn serving_tool_names(&self) -> Vec<String> {
        self.serving_tools()
            .into_iter()
            .map(|tool| tool.name)
            .collect()
    }

    /// Every tool a serving plugin provides, with the plugin it comes from
    /// and what the plugin says it does, including tools enabled only for a
    /// topic.
    pub(crate) fn serving_tools(&self) -> Vec<ServingTool> {
        self.read()
            .values()
            .filter_map(|plugin| plugin.active.as_ref())
            .filter(|active| active.execution.is_ok())
            .flat_map(|active| {
                active
                    .manifest
                    .provides
                    .tools
                    .iter()
                    .map(|tool| ServingTool {
                        plugin: active.manifest.name.clone(),
                        name: tool.name.clone(),
                        description: tool.description.clone(),
                    })
            })
            .collect()
    }

    pub(crate) async fn register_scoped_tools(
        &self,
        registry: &mut swage_tool::registry::ToolRegistry,
        storage: &dyn Storage,
        config: &ExperimentationConfig,
        topic_id: Option<Uuid>,
        attribution: Option<CompletionAttribution>,
        conversation_position: Option<ConversationPosition>,
        offered: impl Fn(&str) -> bool,
    ) {
        let scoped = self.scoped_functions(topic_id);
        for function in scoped.functions().filter(|f| {
            f.kind == FunctionKind::Tool
                && (f.private_to.is_some() || (attribution.is_some() && offered(&f.name)))
        }) {
            if registry.get(&function.name).is_some() {
                continue;
            }
            if let Ok(FunctionSelection::Plugin(binding)) = scoped
                .select(
                    self,
                    storage,
                    config,
                    function,
                    attribution.map(|owner| owner.session_id),
                    attribution.and_then(|owner| owner.turn_id),
                )
                .await
                && let Some(tool) = binding.tool(self)
                && let Err(error) = registry.register(std::sync::Arc::new(
                    tool.bound(binding, conversation_position),
                ))
            {
                tracing::error!(%error, "plugin tool could not be registered");
            }
        }
    }
}

/// A hook's location names the point and the function it implements there.
pub(super) const WRAPPER_LOCATION: &str = "provider_wrappers.";

fn hook_variant(location: &str) -> Option<(&str, &str)> {
    location.strip_prefix("hooks.")?.split_once('.')
}

pub(crate) fn valid_hook_function(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes.next().is_some_and(|b| b.is_ascii_lowercase())
        && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

fn hook_declaration<'a>(
    manifest: &'a PluginManifest,
    point: HookPoint,
    location: Option<&str>,
) -> Option<&'a str> {
    let matches_attachment = match location {
        Some(location) => manifest.shares_location(location),
        None => !manifest.variant_of.iter().any(|location| {
            hook_variant(location).is_some_and(|(declared, _)| declared == point.as_str())
        }),
    };
    matches_attachment.then_some(())?;
    manifest
        .provides
        .hooks
        .iter()
        .find(|hook| hook.point == point.as_str())
        .map(|hook| hook.mode.as_str())
}

pub(super) struct HookBinding {
    pub(super) owner: String,
    pub(super) revision: u32,
    pub(super) runtime: std::sync::Arc<PluginRuntime>,
}

impl PluginService {
    pub(crate) fn attached_hook_mode(&self, attachment: &HookAttachment) -> Option<String> {
        let installed = self.read();
        let plugin = installed.get(&attachment.plugin)?;
        let active = plugin.active.as_ref()?;
        let Ok(Execution::Isolate(_)) = &active.execution else {
            return None;
        };
        hook_declaration(
            &active.manifest,
            attachment.point,
            attachment.variant_location().as_deref(),
        )
        .map(str::to_owned)
    }

    pub(super) fn resolve_hook(
        &self,
        attachment: &HookAttachment,
        topic_id: Option<Uuid>,
        owner: &str,
    ) -> Option<HookBinding> {
        let installed = self.read();
        let plugin = installed.get(owner)?;
        let (active, Execution::Isolate(runtime)) = plugin.eligible_execution(topic_id)? else {
            return None;
        };
        let declared = hook_declaration(
            &active.manifest,
            attachment.point,
            attachment.variant_location().as_deref(),
        )?;
        if !attachment.mode.accepts_declaration(declared) {
            return None;
        }
        Some(HookBinding {
            owner: owner.to_owned(),
            revision: active.record.revision,
            runtime: std::sync::Arc::clone(runtime),
        })
    }

    /// The package serving the hook at `location` for the session in
    /// `attribution`, drawn among the eligible ones where experimentation is
    /// on there: `Ok(None)` where none serves, and `Err` with why where the
    /// session's variant could not be chosen.
    pub(super) async fn select_hook(
        &self,
        storage: &dyn Storage,
        config: &ExperimentationConfig,
        attachment: &HookAttachment,
        location: &str,
        topic_id: Option<Uuid>,
        attribution: Option<CompletionAttribution>,
    ) -> Result<Option<HookBinding>, String> {
        let Some(attribution) = attribution else {
            return Ok(self.resolve_hook(attachment, topic_id, &attachment.plugin));
        };
        let mut candidates: BTreeMap<_, _> = self
            .read()
            .iter()
            .filter_map(|(owner, plugin)| {
                let (active, Execution::Isolate(runtime)) = plugin.eligible_execution(topic_id)?
                else {
                    return None;
                };
                let declared =
                    hook_declaration(&active.manifest, attachment.point, Some(location))?;
                attachment.mode.accepts_declaration(declared).then(|| {
                    (
                        owner.clone(),
                        HookBinding {
                            owner: owner.clone(),
                            revision: active.record.revision,
                            runtime: runtime.clone(),
                        },
                    )
                })
            })
            .collect();
        let names: Vec<_> = candidates.keys().map(String::as_str).collect();
        // The graph's default is authoritative with experimentation off.
        // A live draw may only include eligible implementations.
        let default =
            if config.is_enabled_for(location) && !candidates.contains_key(&attachment.plugin) {
                let Some(first) = names.first() else {
                    return Ok(None);
                };
                *first
            } else {
                &attachment.plugin
            };
        let _drawing = self.function_selection.lock().await;
        let chosen = select_stored_session_variant(
            storage,
            config,
            location,
            &names,
            default,
            attribution.session_id,
            attribution.turn_id,
        )
        .await
        .map_err(|error| {
            tracing::warn!(%error, "hook function selection refused");
            error.to_string()
        })?;
        let owner = if chosen.reason == SelectionReason::RecordUnavailable {
            &attachment.plugin
        } else {
            &chosen.variant
        };
        Ok(candidates.remove(owner))
    }
}

pub(super) fn validate_functions(
    manifest: &PluginManifest,
    installed: &BTreeMap<String, super::InstalledPlugin>,
    reserved_tool_names: &[String],
) -> Result<(), PluginServiceError> {
    let functions: Vec<_> = Function::provided_by(manifest).collect();
    let mut declared_locations = std::collections::HashSet::new();
    for location in &manifest.variant_of {
        let provides_location = if let Some(slot) = location.strip_prefix("slot.") {
            manifest
                .provides
                .slots
                .iter()
                .any(|declared| declared.name == slot)
        } else if let Some((point, function)) = hook_variant(location) {
            valid_hook_function(function)
                && manifest
                    .provides
                    .hooks
                    .iter()
                    .any(|hook| hook.point == point)
        } else if let Some(wrapper) = location.strip_prefix(WRAPPER_LOCATION) {
            manifest
                .provides
                .provider_wrappers
                .iter()
                .any(|declared| declared.name == wrapper)
        } else {
            functions
                .iter()
                .any(|function| function.kind.location(&function.name) == *location)
        };
        if !provides_location || !declared_locations.insert(location) {
            return Err(PluginServiceError::Refused(format!(
                "variant location '{location}' must name a function the plugin provides and be declared once"
            )));
        }
    }
    for tool in &manifest.provides.tools {
        if reserved_tool_names.contains(&tool.name)
            || swage_tool::registry::is_built_in_name(&tool.name)
        {
            return Err(PluginServiceError::Refused(format!(
                "tool '{}' is the name of a built-in tool; a plugin cannot provide it",
                tool.name
            )));
        }
    }
    for (owner, plugin) in installed {
        if *owner == manifest.name {
            continue;
        }
        let Some(active) = &plugin.active else {
            continue;
        };
        let other = &active.manifest;
        for existing in Function::provided_by(other) {
            for function in functions
                .iter()
                .filter(|f| f.kind == existing.kind && f.name == existing.name)
            {
                let name = &function.name;
                match function.kind {
                    FunctionKind::Tool => {
                        if *function != existing {
                            return Err(PluginServiceError::Refused(format!(
                                "tool '{name}' is already provided by plugin '{owner}'"
                            )));
                        }
                        let public = manifest
                            .provides
                            .tools
                            .iter()
                            .find(|tool| tool.name == *name);
                        let current = other.provides.tools.iter().find(|tool| tool.name == *name);
                        if public != current {
                            return Err(PluginServiceError::Refused(format!(
                                "variants of tool '{name}' must declare the same description, parameters and action argument"
                            )));
                        }
                    }
                    FunctionKind::ReplyControl if *function == existing => {
                        let public = manifest
                            .provides
                            .reply_controls
                            .iter()
                            .find(|control| control.name == *name);
                        let current = other
                            .provides
                            .reply_controls
                            .iter()
                            .find(|control| control.name == *name);
                        if public != current {
                            return Err(PluginServiceError::Refused(format!(
                                "variants of reply control '{name}' must declare the same label and text input"
                            )));
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    Ok(())
}
