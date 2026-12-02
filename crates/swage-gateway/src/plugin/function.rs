//! Selection of installed tools, model providers and reply controls.
//!
//! A package joins a shared function by declaring its location in `variant_of`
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
use swage_plugin::{HostGrant, PluginManifest};
use uuid::Uuid;

use super::{Execution, PluginService, PluginServiceError, tool::PluginTool};
use crate::{experimentation::select_session_variant, state::AppState};

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum FunctionKind {
    Tool,
    Provider,
    ReplyControl,
}

impl FunctionKind {
    fn location(self, name: &str) -> String {
        let namespace = match self {
            Self::Tool => "tools",
            Self::Provider => "providers",
            Self::ReplyControl => "reply_controls",
        };
        format!("{namespace}.{name}")
    }
}

#[derive(Clone, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct Function {
    pub(crate) kind: FunctionKind,
    pub(crate) name: String,
    /// A declaration outside a shared location belongs to its package.
    private_to: Option<String>,
}

impl Function {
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
        tools
            .chain(providers)
            .chain(controls)
            .map(move |(kind, name)| {
                let location = kind.location(name);
                let shared = manifest.variant_of.as_deref() == Some(location.as_str());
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
            if plugin.eligible_execution(topic_id).is_some() {
                for function in Function::provided_by(&plugin.manifest) {
                    by_function
                        .entry(function)
                        .or_default()
                        .insert(owner.clone(), plugin.active.revision);
                }
            }
        }
        ScopedFunctions {
            topic_id,
            by_function,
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
        state: &AppState,
        config: &ExperimentationConfig,
        function: &Function,
        session_id: Uuid,
        turn_id: Option<Uuid>,
    ) -> Result<Option<FunctionBinding>, PluginServiceError> {
        let Some(candidates) = self.by_function.get(function) else {
            return Ok(None);
        };
        let owner = match &function.private_to {
            Some(owner) => owner.clone(),
            None => {
                let names: Vec<_> = candidates.keys().map(String::as_str).collect();
                let Some(&default) = names.first() else {
                    return Ok(None);
                };
                select_session_variant(
                    state,
                    config,
                    &function.kind.location(&function.name),
                    &names,
                    default,
                    session_id,
                    turn_id,
                )
                .await
                .map_err(|error| {
                    tracing::warn!(%error, "plugin function selection refused");
                    PluginServiceError::Refused(format!(
                        "The configured selection for '{}' is unavailable",
                        function.name
                    ))
                })?
                .variant
            }
        };
        Ok(candidates.get(&owner).map(|&revision| FunctionBinding {
            function: function.clone(),
            owner,
            revision,
            topic_id: self.topic_id,
        }))
    }
}

/// Internal handle retained between offering a declaration and admitting a
/// call. Each operation obtains its declaration, execution and grants together.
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
        let execution = plugin.eligible_execution(self.topic_id)?;
        if plugin.active.revision != self.revision {
            return None;
        }
        project(&self.function, &plugin.manifest, execution)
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
                tool.clone(),
                manifest.grants(HostGrant::Tools),
                execution.clone(),
            ))
        })
    }
}
