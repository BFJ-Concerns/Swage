//! The plugin manifest: what a plugin provides and what it needs.
//!
//! `plugin.toml` at a package's root is the one declaration the kernel reads.
//! Everything the settings surface lists — provided tools, grants, secrets,
//! the functions the plugin shares — comes from here, and a manifest
//! that asks for something the kernel does not offer (an unknown grant, a
//! kind of provision the kernel cannot load) is refused at parse, never
//! accepted and ignored.

use std::collections::BTreeMap;
use std::time::Duration;

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use swage_isolate::IsolateLimits;
use swage_protocol::client::plugin::{
    PluginReplyControl, PluginSettingValue, PluginSettingsSection,
};
use swage_protocol::client::turn_graph::{
    GraphPlacement, HookMode, HookPoint, StepPosition, TurnSlot,
};

/// The manifest's file name at a package's root.
pub const MANIFEST_FILE: &str = "plugin.toml";

/// Web actions always stand in for a built-in at this location.
pub const WEB_ACTION_NAMESPACE: &str = "web_actions";

/// Why a manifest was refused.
#[derive(Debug, thiserror::Error)]
pub enum ManifestError {
    /// The TOML could not be read as a manifest: a syntax error, a missing
    /// field, an unknown field, or a grant or provision kind the kernel does
    /// not offer.
    #[error("plugin manifest could not be read: {0}")]
    Parse(String),
    /// A field held a value the kernel refuses.
    #[error("plugin manifest refused: {0}")]
    Invalid(String),
}

/// A host capability a plugin asks for. The shim exposes a host function only
/// under its grant, and the host refuses a call for anything else, so a grant
/// is a capability in two places and nowhere else.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostGrant {
    /// Call the session's tools through the host, under the session's own
    /// grants, approvals and record: `swage.callTool(name, arguments)`.
    Tools,
    /// Ask the session's model for a completion through the host, recorded
    /// as the plugin's: `swage.complete({ messages, model? })`.
    Model,
    /// Compose context through the host: token counting, history compaction,
    /// and the configured named assembly.
    Context,
    /// Run one agent turn through the host, in the session the plugin's slot
    /// was invoked for and as that session's agent, recorded as the
    /// session's own: `swage.runTurn({ message, instructions? })`.
    RunTurn,
}

impl HostGrant {
    /// The grant as the manifest and the settings surface name it.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Tools => "tools",
            Self::Model => "model",
            Self::Context => "context",
            Self::RunTurn => "run_turn",
        }
    }
}

/// A local name for a secret the plugin needs.
///
/// ```toml
/// [[secrets]]
/// name = "catalogue_key"
/// description = "Key for the catalogue service"
/// ```
///
/// If Settings grants revision 3 access to a held key, it sends:
/// ```json
/// {"action":"grant","revision":3,"name":"catalogue_key","secret_id":"00000000-0000-4000-8000-000000000001"}
/// ```
/// The isolate reads the text with `await swage.readSecret("catalogue_key")`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecretDeclaration {
    pub name: String,
    pub description: String,
}

/// A tool the plugin provides, as the model will see it. The script supplies
/// the handler under the same name.
///
/// A tool that does one kind of thing declares its name, description and
/// parameters, and a person asked to allow a call is asked about the tool
/// as a whole. A tool whose one argument names what a call does declares
/// that argument too, and each action is then asked about, answered and
/// remembered on its own:
///
/// ```toml
/// [[provides.tools]]
/// name = "page_act"
/// description = "Act on the open page."
/// action_argument = "action"
///
/// [provides.tools.parameters]
/// type = "object"
/// required = ["action", "ref"]
///
/// [provides.tools.parameters.properties]
/// action = { type = "string", enum = ["click", "type"] }
/// ref = { type = "string" }
/// text = { type = "string" }
/// ```
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolDeclaration {
    pub name: String,
    pub description: String,
    /// The argument that names what a call does, for a tool whose actions a
    /// person is asked about one at a time. Left out, the tool is asked
    /// about as a whole. A manifest that declares it is accepted only where
    /// `parameters` lists the tool's actions for that argument, as
    /// `swage_core::action_argument` defines: the argument is required, and
    /// its `enum` holds the action names. The embedder's tool wrapper
    /// returns this name as the tool's own declaration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_argument: Option<String>,
    /// The JSON Schema object of the tool's parameters.
    pub parameters: serde_json::Value,
}

/// A model endpoint adapter. Route paths extend the configured base URL.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderDeclaration {
    pub name: String,
    /// GET this path and pass its JSON document to `models`.
    pub models_path: String,
    /// POST the JSON returned by `request` here and pass the reply to `reply`.
    pub completion_path: String,
}

/// A wrapper the package can stand around the calls the embedder makes to
/// its model providers' endpoints. The script supplies its two handlers
/// under the same name, with
/// `swage.provide.providerWrapper(name, { request, reply })`.
///
/// ```toml
/// [[provides.provider_wrappers]]
/// name = "sealed"
/// ```
///
/// Declaring a wrapper makes it available; it stands around nothing until
/// the install places it, which is neither the manifest's to do nor the
/// turn graph's: a wrapper stands around calls no turn makes, so it has no
/// place in `[graph]`.
///
/// A wrapper that judges a provider by what the provider publishes about
/// itself declares where that is published ([`EvidenceDeclaration`]). The
/// package holds no grant and its handlers reach no network: the embedder
/// reads each declared path and hands the handler what it read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderWrapperDeclaration {
    pub name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidence: Vec<EvidenceDeclaration>,
}

/// Something a provider's endpoint publishes about itself that a wrapper's
/// `request` handler is handed with each request, under `name`.
///
/// ```toml
/// [[provides.provider_wrappers]]
/// name = "attested"
///
/// [[provides.provider_wrappers.evidence]]
/// name = "report"
/// path = "/v1/attestation/report"
/// max_age_seconds = 300
/// ```
///
/// The embedder reads `path` from the endpoint a call is going to — the
/// scheme, host and port of the provider's own address, and nowhere else —
/// with a `GET` that carries no credential, over a connection whose peer the
/// handler is told of. It reads outside any handler, so no call waits on
/// another's read, and records each read. A wrapper is placed around every
/// provider's calls, so the path is read from each provider's endpoint; one
/// that publishes nothing there answers so, and the handler is handed that
/// answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvidenceDeclaration {
    /// The name the handler finds the answer under: a lower-case identifier.
    pub name: String,
    /// The path to read, with any query: it begins with one `/` and is sent
    /// as written.
    pub path: String,
    /// How long an answer may be handed on before it is read again, to
    /// calls that reach the same peer. Left out or zero, nothing is kept:
    /// the path is read for every call, on the connection that call's
    /// request leaves on, which is what evidence bound to one connection
    /// needs.
    #[serde(default)]
    pub max_age_seconds: u64,
}

/// A named step of the turn the plugin fills: the embedder names the
/// slots it has, and refuses a plugin that fills one it does not.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SlotDeclaration {
    pub name: String,
}

/// A point at which the plugin sees a platform event before the embedder
/// acts on it, and what it may do there.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HookDeclaration {
    pub point: String,
    /// `observe`, `rewrite` or `veto`.
    pub mode: String,
}

/// What the plugin provides, by kind. A kind the kernel cannot load is an
/// unknown field here, refused at parse.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Provides {
    pub tools: Vec<ToolDeclaration>,
    pub providers: Vec<ProviderDeclaration>,
    pub provider_wrappers: Vec<ProviderWrapperDeclaration>,
    /// Turn slots the script fills with `swage.provide.slot(name, handler)`.
    pub slots: Vec<SlotDeclaration>,
    /// Hook points the script attaches to with
    /// `swage.provide.hook(point, handler)`.
    pub hooks: Vec<HookDeclaration>,
    /// Browser-only WebAssembly modules, by action name, in standard base64.
    /// Kept with the selected revision. No plugin script runs in the page.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub web_actions: BTreeMap<String, String>,
    pub reply_controls: Vec<PluginReplyControl>,
    pub settings_sections: Vec<PluginSettingsSection>,
}

impl Provides {
    pub fn is_empty(&self) -> bool {
        self == &Self::default()
    }
}

/// An added step the package places around a slot. Its `id` is the graph
/// step ID and the name the script registers with
/// `swage.provide.slot(id, handler)`, so the package also provides a slot of
/// that name.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GraphStepDeclaration {
    pub id: String,
    /// The kernel site the step is reached at.
    pub slot: TurnSlot,
    /// `before` or `after` the slot's body.
    pub position: StepPosition,
}

/// A hook the package attaches at a point, at most in the mode its
/// `[[provides.hooks]]` entry for that point declares.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GraphHookDeclaration {
    pub point: HookPoint,
    pub mode: HookMode,
}

/// Where the package attaches in the turn graph. The gateway composes these
/// into the active revision wherever the package serves, so a package that
/// declares them needs no hand-written revision to run.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct GraphDeclaration {
    pub steps: Vec<GraphStepDeclaration>,
    pub hooks: Vec<GraphHookDeclaration>,
}

impl GraphDeclaration {
    /// The declarations as placements, steps first, each in declaration
    /// order.
    pub fn placements(&self) -> Vec<GraphPlacement> {
        self.steps
            .iter()
            .map(|step| GraphPlacement::Step {
                id: step.id.clone(),
                slot: step.slot,
                position: step.position,
            })
            .chain(self.hooks.iter().map(|hook| GraphPlacement::Hook {
                point: hook.point,
                mode: hook.mode,
            }))
            .collect()
    }
}

/// The isolate's ceilings as the manifest states them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct IsolateLimitsDeclaration {
    /// The most heap the plugin's isolate may hold, in mebibytes.
    pub heap_mib: u64,
    /// The longest a handler may run without yielding to the host, in
    /// seconds.
    pub continuous_execution_secs: u64,
}

impl Default for IsolateLimitsDeclaration {
    fn default() -> Self {
        Self {
            heap_mib: 64,
            continuous_execution_secs: 5,
        }
    }
}

impl IsolateLimitsDeclaration {
    /// The heap limit in bytes, or `None` when the declared size does not
    /// fit this host's address space; validation refuses such a manifest.
    fn heap_bytes(&self) -> Option<usize> {
        self.heap_mib
            .checked_mul(1024 * 1024)
            .and_then(|bytes| usize::try_from(bytes).ok())
    }

    pub fn limits(self) -> IsolateLimits {
        IsolateLimits {
            heap_bytes: self.heap_bytes().unwrap_or(usize::MAX),
            continuous_execution: Duration::from_secs(self.continuous_execution_secs),
        }
    }
}

/// A process the gateway starts for a session on its first call and stops
/// when the session closes, after `idle_secs` without a call, or when the
/// gateway stops.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProcessDeclaration {
    /// The executable, relative to the package root.
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    /// How long the process may go without a call before it is stopped.
    #[serde(default = "default_idle_secs")]
    pub idle_secs: u64,
}

fn default_idle_secs() -> u64 {
    300
}

impl ProcessDeclaration {
    pub fn idle(&self) -> Duration {
        Duration::from_secs(self.idle_secs)
    }
}

/// How a plugin runs: in an isolate the kernel builds, or as a process the
/// gateway brokers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Profile {
    Isolate,
    Process,
}

impl Profile {
    pub fn as_str(self) -> &'static str {
        match self {
            Profile::Isolate => "isolate",
            Profile::Process => "process",
        }
    }
}

/// `plugin.toml`, parsed and validated.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginManifest {
    /// The plugin's identity: `[a-z0-9-]+`, the directory it installs under.
    pub name: String,
    pub version: String,
    pub description: String,
    /// The script file, relative to the package root: the plugin runs in an
    /// isolate. Exactly one of `script` and `process` is declared.
    #[serde(default)]
    pub script: Option<String>,
    /// A process the gateway brokers per session: the plugin runs as that
    /// process, which speaks the plugin-process contract over a socket.
    /// Exactly one of `script` and `process` is declared.
    #[serde(default)]
    pub process: Option<ProcessDeclaration>,
    #[serde(default)]
    pub grants: Vec<HostGrant>,
    #[serde(default)]
    pub secrets: Vec<SecretDeclaration>,
    /// Experimentation locations for the functions this package shares.
    /// Each entry names one independently selected function.
    #[serde(default)]
    pub variant_of: Vec<String>,
    #[serde(default)]
    pub limits: IsolateLimitsDeclaration,
    #[serde(default)]
    pub provides: Provides,
    /// Where the package attaches in the turn graph.
    #[serde(default)]
    pub graph: GraphDeclaration,
}

impl PluginManifest {
    /// Parse `plugin.toml` text and validate it.
    pub fn parse(text: &str) -> Result<Self, ManifestError> {
        let manifest: Self = toml::from_str(text)
            .map_err(|error| ManifestError::Parse(error.message().to_owned()))?;
        manifest.validate()?;
        Ok(manifest)
    }

    /// Whether this package declares itself a variant at this exact location.
    pub fn shares_location(&self, location: &str) -> bool {
        self.variant_of.iter().any(|declared| declared == location)
    }

    /// Whether the manifest asks for `grant`.
    pub fn grants(&self, grant: HostGrant) -> bool {
        self.grants.contains(&grant)
    }

    /// How the plugin runs; validation guarantees exactly one declaration.
    pub fn profile(&self) -> Profile {
        if self.process.is_some() {
            Profile::Process
        } else {
            Profile::Isolate
        }
    }

    fn validate(&self) -> Result<(), ManifestError> {
        validate_plugin_name(&self.name)?;
        if self.version.trim().is_empty() {
            return Err(ManifestError::Invalid("version must not be empty".into()));
        }
        if self.description.trim().is_empty() {
            return Err(ManifestError::Invalid(
                "description must not be empty".into(),
            ));
        }
        match (&self.script, &self.process) {
            (Some(script), None) => validate_relative_file(script, "script")?,
            (None, Some(process)) => {
                validate_relative_file(&process.command, "process.command")?;
                if process.idle_secs == 0 {
                    return Err(ManifestError::Invalid(
                        "process.idle_secs must be positive".into(),
                    ));
                }
            }
            (Some(_), Some(_)) => {
                return Err(ManifestError::Invalid(
                    "declare either script (an isolate) or [process] (a brokered process), not both"
                        .into(),
                ));
            }
            (None, None) => {
                return Err(ManifestError::Invalid(
                    "declare how the plugin runs: script (an isolate) or [process] (a brokered process)"
                        .into(),
                ));
            }
        }
        if self.provides.is_empty() {
            return Err(ManifestError::Invalid(
                "the plugin provides nothing: declare at least one provision under [provides]"
                    .into(),
            ));
        }
        if self.process.is_some()
            && !(self.provides.providers.is_empty()
                && self.provides.provider_wrappers.is_empty()
                && self.provides.slots.is_empty()
                && self.provides.hooks.is_empty()
                && self.provides.reply_controls.is_empty()
                && self.provides.web_actions.is_empty()
                && self.provides.settings_sections.is_empty())
        {
            return Err(ManifestError::Invalid(
                "a process plugin provides tools only. Use a script package for other provisions"
                    .into(),
            ));
        }
        if self.grants(HostGrant::RunTurn) && self.provides.slots.is_empty() {
            return Err(ManifestError::Invalid(
                "the run_turn grant serves a slot's handler, and the plugin provides no slot"
                    .into(),
            ));
        }
        let mut providers = std::collections::HashSet::new();
        for provider in &self.provides.providers {
            validate_plugin_name(&provider.name)?;
            if !providers.insert(&provider.name) {
                return Err(ManifestError::Invalid(format!(
                    "provider '{}' is declared twice",
                    provider.name
                )));
            }
            for path in [&provider.models_path, &provider.completion_path] {
                if !path.split('/').all(|part| {
                    !matches!(part, "" | "." | "..")
                        && part
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"-._~".contains(&b))
                }) {
                    return Err(ManifestError::Invalid(format!(
                        "provider '{}' requires a relative endpoint path of URL-unreserved segments, got '{path}'",
                        provider.name
                    )));
                }
            }
        }
        self.validate_provider_wrappers()?;
        for (name, module) in &self.provides.web_actions {
            validate_tool_name(name).map_err(|_| {
                ManifestError::Invalid(format!(
                    "web action name '{name}' must match [a-z][a-z0-9_]*"
                ))
            })?;
            let location = format!("{WEB_ACTION_NAMESPACE}.{name}");
            if !self.shares_location(&location) {
                return Err(ManifestError::Invalid(format!(
                    "include '{location}' in variant_of to replace this web action"
                )));
            }
            // Only the browser compiles the module and checks its exports.
            if !base64::engine::general_purpose::STANDARD
                .decode(module)
                .is_ok_and(|bytes| bytes.starts_with(b"\0asm\x01\0\0\0"))
            {
                return Err(ManifestError::Invalid(format!(
                    "web action '{name}' needs a base64 WebAssembly module"
                )));
            }
        }
        let mut seen_slots = std::collections::HashSet::new();
        for slot in &self.provides.slots {
            validate_tool_name(&slot.name).map_err(|_| {
                ManifestError::Invalid(format!(
                    "slot name '{}' must match [a-z][a-z0-9_]*",
                    slot.name
                ))
            })?;
            if !seen_slots.insert(slot.name.as_str()) {
                return Err(ManifestError::Invalid(format!(
                    "slot '{}' is declared twice",
                    slot.name
                )));
            }
        }
        let mut seen_hooks = std::collections::HashSet::new();
        for hook in &self.provides.hooks {
            validate_tool_name(&hook.point).map_err(|_| {
                ManifestError::Invalid(format!(
                    "hook point '{}' must match [a-z][a-z0-9_]*",
                    hook.point
                ))
            })?;
            if !matches!(hook.mode.as_str(), "observe" | "rewrite" | "veto") {
                return Err(ManifestError::Invalid(format!(
                    "hook mode '{}' must be observe, rewrite or veto",
                    hook.mode
                )));
            }
            if !seen_hooks.insert(hook.point.as_str()) {
                return Err(ManifestError::Invalid(format!(
                    "hook point '{}' is declared twice",
                    hook.point
                )));
            }
        }
        validate_named_labels(
            "reply control",
            self.provides
                .reply_controls
                .iter()
                .map(|control| (control.name.as_str(), control.label.as_str())),
        )?;
        for control in &self.provides.reply_controls {
            if control
                .text_label
                .as_ref()
                .is_some_and(|label| label.trim().is_empty())
            {
                return Err(ManifestError::Invalid(format!(
                    "reply control '{}' has an empty text label",
                    control.name
                )));
            }
        }
        validate_named_labels(
            "settings section",
            self.provides
                .settings_sections
                .iter()
                .map(|section| (section.name.as_str(), section.label.as_str())),
        )?;
        for section in &self.provides.settings_sections {
            if section.fields.is_empty() {
                return Err(ManifestError::Invalid(format!(
                    "settings section '{}' has no fields",
                    section.name
                )));
            }
            for (name, field) in &section.fields {
                // A manifest cannot know what an installation offers, so a
                // field chosen from a catalogue starts with nothing chosen.
                if field.selector.is_some()
                    && !matches!(&field.default, PluginSettingValue::Text(value) if value.is_empty())
                {
                    return Err(ManifestError::Invalid(format!(
                        "setting '{}.{name}' is chosen from what the installation offers, so it needs an empty text default",
                        section.name
                    )));
                }
            }
            validate_named_labels(
                "settings field",
                section
                    .fields
                    .iter()
                    .map(|(name, field)| (name.as_str(), field.label.as_str())),
            )?;
        }
        let mut seen = std::collections::HashSet::new();
        for grant in &self.grants {
            if !seen.insert(*grant) {
                return Err(ManifestError::Invalid(format!(
                    "grant '{}' is declared twice",
                    grant.as_str()
                )));
            }
        }
        let mut seen = std::collections::HashSet::new();
        for secret in &self.secrets {
            if secret.name.trim().is_empty() {
                return Err(ManifestError::Invalid(
                    "a secret declaration must carry a name".into(),
                ));
            }
            if !seen.insert(secret.name.as_str()) {
                return Err(ManifestError::Invalid(format!(
                    "secret '{}' is declared twice",
                    secret.name
                )));
            }
        }
        for location in &self.variant_of {
            if location.trim().is_empty() {
                return Err(ManifestError::Invalid(
                    "variant_of entries must name a function".into(),
                ));
            }
            if let Some(slot) = location.strip_prefix("slot.")
                && !self
                    .provides
                    .slots
                    .iter()
                    .any(|declared| declared.name == slot)
            {
                return Err(ManifestError::Invalid(format!(
                    "variant_of entry '{location}' requires the plugin to provide the slot '{slot}'"
                )));
            }
        }
        self.validate_graph()?;
        if self.limits.heap_mib == 0 || self.limits.continuous_execution_secs == 0 {
            return Err(ManifestError::Invalid(
                "limits.heap_mib and limits.continuous_execution_secs must be positive".into(),
            ));
        }
        if self.limits.heap_bytes().is_none() {
            return Err(ManifestError::Invalid(
                "limits.heap_mib is larger than this host can address".into(),
            ));
        }
        if self
            .limits
            .heap_bytes()
            .is_some_and(|bytes| bytes < swage_isolate::MIN_HEAP_BYTES)
        {
            return Err(ManifestError::Invalid(format!(
                "limits.heap_mib must be at least {}: the engine cannot start in less",
                swage_isolate::MIN_HEAP_BYTES / (1024 * 1024)
            )));
        }
        let mut seen = std::collections::HashSet::new();
        for tool in &self.provides.tools {
            validate_tool_name(&tool.name)?;
            if !seen.insert(tool.name.as_str()) {
                return Err(ManifestError::Invalid(format!(
                    "tool '{}' is declared twice",
                    tool.name
                )));
            }
            if tool.description.trim().is_empty() {
                return Err(ManifestError::Invalid(format!(
                    "tool '{}' must carry a description",
                    tool.name
                )));
            }
            if !tool.parameters.is_object() {
                return Err(ManifestError::Invalid(format!(
                    "tool '{}' parameters must be a JSON Schema object",
                    tool.name
                )));
            }
            if let Some(argument) = &tool.action_argument {
                swage_core::action_argument::listed_actions(&tool.parameters, argument).map_err(
                    |error| ManifestError::Invalid(format!("tool '{}': {error}", tool.name)),
                )?;
            }
        }
        Ok(())
    }
}

impl PluginManifest {
    /// A package that provides a provider wrapper provides nothing else an
    /// isolate serves and holds no host grant. An isolate serves one call at
    /// a time, and a placed wrapper is called for every request to every
    /// provider: were the same isolate also serving a tool, a slot or a hook,
    /// each model call of the install would wait behind that handler, and a
    /// handler that asked for a completion or a turn would wait for ever on
    /// the wrapper it was itself holding. Its secrets and its settings
    /// sections are served outside any handler, so it keeps those.
    fn validate_provider_wrappers(&self) -> Result<(), ManifestError> {
        let mut seen = std::collections::HashSet::new();
        for wrapper in &self.provides.provider_wrappers {
            validate_plugin_name(&wrapper.name)?;
            if !seen.insert(&wrapper.name) {
                return Err(ManifestError::Invalid(format!(
                    "provider wrapper '{}' is declared twice",
                    wrapper.name
                )));
            }
        }
        for wrapper in &self.provides.provider_wrappers {
            validate_evidence(wrapper)?;
        }
        if self.provides.provider_wrappers.is_empty() {
            return Ok(());
        }
        if !(self.grants.is_empty()
            && self.provides.tools.is_empty()
            && self.provides.providers.is_empty()
            && self.provides.slots.is_empty()
            && self.provides.hooks.is_empty()
            && self.provides.web_actions.is_empty()
            && self.provides.reply_controls.is_empty())
        {
            return Err(ManifestError::Invalid(
                "a package that provides a provider wrapper holds no grants and provides no tools, providers, slots, hooks, web actions or reply controls: its isolate is called for every request to a provider and must be serving nothing else; put the rest in a package of its own".into(),
            ));
        }
        // A wrapper's handlers are handed a request's bytes, not the model
        // it names, so a value saved for one model would reach no handler.
        if let Some(section) = self
            .provides
            .settings_sections
            .iter()
            .find(|section| section.varies_by.is_some())
        {
            return Err(ManifestError::Invalid(format!(
                "settings section '{}' varies by model, and a provider wrapper's handlers are not told which model a call is for; a package that provides a provider wrapper offers settings that hold for every call",
                section.name
            )));
        }
        Ok(())
    }

    /// Each `[graph]` placement names something the package provides: a
    /// step's ID is a slot it registers, and a hook's point one it provides
    /// a hook at, in a mode its declaration covers. A slot's body is the turn
    /// graph's own choice, so a package places steps only either side of it.
    fn validate_graph(&self) -> Result<(), ManifestError> {
        let mut seen_steps = std::collections::HashSet::new();
        for step in &self.graph.steps {
            if !self
                .provides
                .slots
                .iter()
                .any(|declared| declared.name == step.id)
            {
                return Err(ManifestError::Invalid(format!(
                    "graph step '{}' requires the plugin to provide the slot '{}'",
                    step.id, step.id
                )));
            }
            if step.position == StepPosition::Body {
                return Err(ManifestError::Invalid(format!(
                    "graph step '{}' must sit before or after its slot; which filler serves a slot's body is the turn graph's choice",
                    step.id
                )));
            }
            if !seen_steps.insert(step.id.as_str()) {
                return Err(ManifestError::Invalid(format!(
                    "graph step '{}' is declared twice",
                    step.id
                )));
            }
        }
        let mut seen_points = std::collections::HashSet::new();
        for hook in &self.graph.hooks {
            let point = hook.point.as_str();
            let Some(declared) = self
                .provides
                .hooks
                .iter()
                .find(|declared| declared.point == point)
            else {
                return Err(ManifestError::Invalid(format!(
                    "graph hook at '{point}' requires the plugin to provide a hook there"
                )));
            };
            if !hook.mode.accepts_declaration(&declared.mode) {
                return Err(ManifestError::Invalid(format!(
                    "graph hook at '{point}' asks for a mode its provided hook, declared '{}', does not allow",
                    declared.mode
                )));
            }
            if !seen_points.insert(point) {
                return Err(ManifestError::Invalid(format!(
                    "graph hook at '{point}' is declared twice"
                )));
            }
        }
        Ok(())
    }
}

/// A plugin name is its install directory and its audit identity: lower-case
/// letters, digits and hyphens.
pub fn validate_plugin_name(name: &str) -> Result<(), ManifestError> {
    if name.is_empty() {
        return Err(ManifestError::Invalid("name must not be empty".into()));
    }
    if !name
        .chars()
        .all(|c| matches!(c, 'a'..='z' | '0'..='9' | '-'))
    {
        return Err(ManifestError::Invalid(format!(
            "name '{name}' must match [a-z0-9-]+"
        )));
    }
    Ok(())
}

/// Each source of evidence a wrapper declares has a name of its own that a
/// script can read as a property, and a path that can be sent as written to
/// whichever endpoint a call is going to: it names no other host and holds
/// nothing a request line cannot.
fn validate_evidence(wrapper: &ProviderWrapperDeclaration) -> Result<(), ManifestError> {
    let mut seen = std::collections::HashSet::new();
    for source in &wrapper.evidence {
        let refused = |what: &str| {
            Err(ManifestError::Invalid(format!(
                "evidence '{}' of provider wrapper '{}' {what}",
                source.name, wrapper.name
            )))
        };
        let mut chars = source.name.chars();
        if !(chars.next().is_some_and(|first| first.is_ascii_lowercase())
            && chars.all(|c| matches!(c, 'a'..='z' | '0'..='9' | '_')))
        {
            return refused("must have a name matching [a-z][a-z0-9_]*");
        }
        if !seen.insert(&source.name) {
            return refused("is declared twice");
        }
        let path = &source.path;
        if !path.starts_with('/')
            || path.starts_with("//")
            || !path.chars().all(|c| c.is_ascii_graphic() && c != '#')
        {
            return refused(
                "must have a path that begins with a single '/' and holds only visible ASCII without a '#': it is read from the endpoint a call goes to, and from nowhere else",
            );
        }
    }
    Ok(())
}

/// A tool name is what the model calls: a lower-case identifier.
fn validate_tool_name(name: &str) -> Result<(), ManifestError> {
    let mut chars = name.chars();
    let well_formed = chars.next().is_some_and(|first| first.is_ascii_lowercase())
        && chars.all(|c| matches!(c, 'a'..='z' | '0'..='9' | '_'));
    if !well_formed {
        return Err(ManifestError::Invalid(format!(
            "tool name '{name}' must match [a-z][a-z0-9_]*"
        )));
    }
    Ok(())
}

fn validate_named_labels<'a>(
    kind: &str,
    items: impl Iterator<Item = (&'a str, &'a str)>,
) -> Result<(), ManifestError> {
    let mut names = std::collections::HashSet::new();
    for (name, label) in items {
        validate_tool_name(name).map_err(|_| {
            ManifestError::Invalid(format!("{kind} name '{name}' must match [a-z][a-z0-9_]*"))
        })?;
        if !names.insert(name) {
            return Err(ManifestError::Invalid(format!(
                "{kind} '{name}' is declared twice"
            )));
        }
        if label.trim().is_empty() {
            return Err(ManifestError::Invalid(format!(
                "{kind} '{name}' needs a label"
            )));
        }
    }
    Ok(())
}

fn validate_relative_file(path: &str, field: &str) -> Result<(), ManifestError> {
    let candidate = std::path::Path::new(path);
    if path.trim().is_empty() {
        return Err(ManifestError::Invalid(format!("{field} must name a file")));
    }
    if candidate.is_absolute()
        || candidate
            .components()
            .any(|component| !matches!(component, std::path::Component::Normal(_)))
    {
        return Err(ManifestError::Invalid(format!(
            "{field} '{path}' must be a plain path inside the package"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ECHO: &str = r#"
        name = "echo"
        version = "1.0.0"
        description = "Echoes its input."
        script = "plugin.js"
        grants = ["tools"]
        secrets = [{ name = "api_key", description = "The upstream key." }]
        variant_of = ["tools.echo"]

        [limits]
        heap_mib = 8
        continuous_execution_secs = 2

        [[provides.tools]]
        name = "echo"
        description = "Echo the text back."
        parameters = { type = "object", properties = { text = { type = "string" } }, required = ["text"] }
    "#;

    /// A field chosen from a catalogue names any catalogue the installation
    /// keeps, and starts with nothing chosen whichever it names.
    #[test]
    fn a_field_chosen_from_a_catalogue_starts_with_nothing_chosen() {
        use swage_protocol::client::settings_choices::SettingsCatalogue;
        for catalogue in SettingsCatalogue::ALL {
            let declaration = format!(
                r#"
                [[provides.settings_sections]]
                name = "writing"
                label = "Writing"
                [provides.settings_sections.fields.writer]
                label = "Writer"
                selector = "{}"
            "#,
                catalogue.as_str()
            );
            let parse = |default: &str| {
                PluginManifest::parse(&format!("{ECHO}{declaration}default = {default}"))
            };
            let manifest = parse(r#""""#).unwrap();
            assert_eq!(
                manifest.provides.settings_sections[0].fields["writer"].selector,
                Some(catalogue)
            );
            for default in ["false", "42", r#""some-model""#] {
                let error = parse(default).unwrap_err();
                assert!(error.to_string().contains("writing.writer"), "{error}");
            }
        }
    }

    #[test]
    fn a_field_cannot_be_chosen_from_a_catalogue_nobody_keeps() {
        let error = PluginManifest::parse(&format!(
            r#"{ECHO}
            [[provides.settings_sections]]
            name = "writing"
            label = "Writing"
            [provides.settings_sections.fields.writer]
            label = "Writer"
            selector = "weather"
            default = ""
        "#
        ))
        .unwrap_err();
        assert!(error.to_string().contains("weather"), "{error}");
    }

    #[test]
    fn plugin_settings_refuse_an_unknown_dimension() {
        let error = PluginManifest::parse(
            r#"
            name = "probe"
            version = "1"
            description = "A probe."
            script = "plugin.js"
            [[provides.settings_sections]]
            name = "editing"
            label = "Editing"
            varies_by = "provider"
            [provides.settings_sections.fields.enabled]
            label = "Enabled"
            default = false
        "#,
        )
        .expect_err("unknown dimensions cannot address settings");
        assert!(error.to_string().contains("unknown variant"), "{error}");
    }

    const WRAPPER: &str = r#"
        name = "sealed-calls"
        version = "1"
        description = "Seals each request to a provider."
        script = "plugin.js"
        secrets = [{ name = "sealing_key", description = "The key requests are sealed to." }]

        [[provides.provider_wrappers]]
        name = "sealed"
    "#;

    #[test]
    fn a_provider_wrapper_is_declared_by_name_in_a_package_that_serves_nothing_else() {
        let manifest = PluginManifest::parse(WRAPPER).expect("parses");
        assert_eq!(manifest.provides.provider_wrappers[0].name, "sealed");

        let granted = WRAPPER.replace("secrets =", "grants = [\"model\"]\n        secrets =");
        assert_ne!(granted, WRAPPER);
        let with_tool = format!(
            "{WRAPPER}\n[[provides.tools]]\nname = \"probe\"\ndescription = \"Probes.\"\nparameters = {{ type = \"object\" }}\n"
        );
        for refused in [granted, with_tool] {
            let error = PluginManifest::parse(&refused).expect_err("refused");
            assert!(
                error.to_string().contains("must be serving nothing else"),
                "{error}"
            );
        }
        let twice = PluginManifest::parse(&format!(
            "{WRAPPER}\n[[provides.provider_wrappers]]\nname = \"sealed\"\n"
        ))
        .expect_err("refused");
        assert!(twice.to_string().contains("declared twice"), "{twice}");

        let section = "[[provides.settings_sections]]\nname = \"sealing\"\nlabel = \"Sealing\"\n[provides.settings_sections.fields.strict]\nlabel = \"Strict\"\ndefault = true\n";
        PluginManifest::parse(&format!("{WRAPPER}\n{section}"))
            .expect("a section that holds for every call");
        let by_model = PluginManifest::parse(&format!(
            "{WRAPPER}\n{}",
            section.replace(
                "label = \"Sealing\"\n",
                "label = \"Sealing\"\nvaries_by = \"model\"\n"
            )
        ))
        .expect_err("refused");
        assert!(
            by_model.to_string().contains("varies by model"),
            "{by_model}"
        );
    }

    #[test]
    fn a_wrapper_declares_the_evidence_it_is_handed_by_name_and_path() {
        let source = |name: &str, path: &str| {
            format!(
                "{WRAPPER}\n[[provides.provider_wrappers.evidence]]\nname = \"{name}\"\npath = \"{path}\"\n"
            )
        };
        let manifest =
            PluginManifest::parse(&source("report", "/v1/attestation/report?format=json"))
                .expect("parses");
        assert_eq!(
            manifest.provides.provider_wrappers[0].evidence,
            [EvidenceDeclaration {
                name: "report".to_owned(),
                path: "/v1/attestation/report?format=json".to_owned(),
                max_age_seconds: 0,
            }]
        );

        for (name, path, says) in [
            ("Report", "/report", "must have a name"),
            (
                "report",
                "https://elsewhere.example/report",
                "must have a path",
            ),
            ("report", "//elsewhere.example/report", "must have a path"),
            ("report", "/report#part", "must have a path"),
        ] {
            let error = PluginManifest::parse(&source(name, path)).expect_err("refused");
            assert!(error.to_string().contains(says), "{error}");
        }
        let twice = format!(
            "{}\n[[provides.provider_wrappers.evidence]]\nname = \"report\"\npath = \"/other\"\n",
            source("report", "/report")
        );
        let error = PluginManifest::parse(&twice).expect_err("refused");
        assert!(error.to_string().contains("declared twice"), "{error}");
    }

    #[test]
    fn a_slot_variant_provides_the_slot_it_stands_in_for() {
        let as_variant = ECHO.replace(
            r#"variant_of = ["tools.echo"]"#,
            r#"variant_of = ["tools.echo", "slot.succession"]"#,
        );
        let without = PluginManifest::parse(&as_variant);
        assert!(
            matches!(&without, Err(ManifestError::Invalid(message)) if message.contains("provide the slot 'succession'")),
            "{without:?}"
        );
        let with = PluginManifest::parse(&format!(
            "{as_variant}\n[[provides.slots]]\nname = \"succession\"\n"
        ))
        .expect("a variant providing its slot parses");
        assert!(with.shares_location("slot.succession"));
    }

    const STEP_AND_HOOK: &str = r#"
        name = "call-guard"
        version = "1"
        description = "Guards tool calls."
        script = "plugin.js"

        [[provides.slots]]
        name = "guard_calls"

        [[provides.hooks]]
        point = "tool_call"
        mode = "rewrite"

        [[graph.steps]]
        id = "guard_calls"
        slot = "tool_dispatch"
        position = "before"

        [[graph.hooks]]
        point = "tool_call"
        mode = "observe"
    "#;

    #[test]
    fn a_graph_table_declares_the_steps_and_hooks_a_package_places() {
        let manifest = PluginManifest::parse(STEP_AND_HOOK).expect("parses");
        assert_eq!(
            manifest.graph.placements(),
            vec![
                GraphPlacement::Step {
                    id: "guard_calls".into(),
                    slot: TurnSlot::ToolDispatch,
                    position: StepPosition::Before,
                },
                GraphPlacement::Hook {
                    point: HookPoint::ToolCall,
                    mode: HookMode::Observe,
                },
            ]
        );
        let quiet = PluginManifest::parse(ECHO).expect("parses");
        assert!(quiet.graph.placements().is_empty());
    }

    #[test]
    fn a_graph_placement_names_only_what_the_package_provides() {
        let cases = [
            (
                r#"id = "guard_calls"
        slot"#,
                r#"id = "other_step"
        slot"#,
                "requires the plugin to provide the slot 'other_step'",
            ),
            (
                r#"position = "before""#,
                r#"position = "body""#,
                "the turn graph's choice",
            ),
            (
                r#"point = "tool_call"
        mode = "observe""#,
                r#"point = "message_inbound"
        mode = "observe""#,
                "provide a hook there",
            ),
            (
                r#"point = "tool_call"
        mode = "observe""#,
                r#"point = "tool_call"
        mode = "veto""#,
                "declared 'rewrite', does not allow",
            ),
        ];
        for (from, to, expected) in cases {
            let changed = STEP_AND_HOOK.replace(from, to);
            assert_ne!(changed, STEP_AND_HOOK, "{from}");
            let error = PluginManifest::parse(&changed).expect_err(expected);
            assert!(error.to_string().contains(expected), "{error}");
        }
        let twice = PluginManifest::parse(&format!(
            "{STEP_AND_HOOK}\n[[graph.steps]]\nid = \"guard_calls\"\nslot = \"model_call\"\nposition = \"after\"\n"
        ))
        .expect_err("refused");
        assert!(twice.to_string().contains("declared twice"), "{twice}");
        let hook_twice = PluginManifest::parse(&format!(
            "{STEP_AND_HOOK}\n[[graph.hooks]]\npoint = \"tool_call\"\nmode = \"observe\"\n"
        ))
        .expect_err("refused");
        assert!(
            hook_twice
                .to_string()
                .contains("graph hook at 'tool_call' is declared twice"),
            "{hook_twice}"
        );
        let unknown = PluginManifest::parse(
            &STEP_AND_HOOK.replace(r#"slot = "tool_dispatch""#, r#"slot = "elsewhere""#),
        )
        .expect_err("refused");
        assert!(
            matches!(&unknown, ManifestError::Parse(message) if message.contains("elsewhere")),
            "{unknown}"
        );
    }

    #[test]
    fn the_run_turn_grant_is_refused_to_a_plugin_that_provides_no_slot() {
        let granted = ECHO.replace(r#"grants = ["tools"]"#, r#"grants = ["run_turn"]"#);
        let without = PluginManifest::parse(&granted);
        assert!(
            matches!(&without, Err(ManifestError::Invalid(message)) if message.contains("provides no slot")),
            "{without:?}"
        );
        let with = PluginManifest::parse(&format!(
            "{granted}\n[[provides.slots]]\nname = \"curator\"\n"
        ))
        .expect("a slot's plugin may hold the grant");
        assert!(with.grants(HostGrant::RunTurn));
        assert_eq!(HostGrant::RunTurn.as_str(), "run_turn");
    }

    #[test]
    fn a_conforming_manifest_reads_every_declaration() {
        let manifest = PluginManifest::parse(ECHO).expect("parses");
        assert_eq!(manifest.name, "echo");
        assert!(manifest.grants(HostGrant::Tools));
        assert_eq!(manifest.secrets[0].name, "api_key");
        assert!(manifest.shares_location("tools.echo"));
        assert_eq!(manifest.limits.limits().heap_bytes, 8 * 1024 * 1024);
        assert_eq!(
            manifest.limits.limits().continuous_execution,
            Duration::from_secs(2)
        );
        let tool = &manifest.provides.tools[0];
        assert_eq!(tool.name, "echo");
        assert_eq!(tool.parameters["required"][0], "text");
    }

    const PAGE_ACT: &str = r#"
        name = "page"
        version = "1"
        description = "Acts on the open page."
        script = "plugin.js"

        [[provides.tools]]
        name = "page_act"
        description = "Act on the open page."
        action_argument = "action"

        [provides.tools.parameters]
        type = "object"
        required = ["action", "ref"]

        [provides.tools.parameters.properties]
        action = { type = "string", enum = ["click", "type"] }
        ref = { type = "string" }
        text = { type = "string" }
    "#;

    #[test]
    fn a_tool_declares_the_argument_that_names_its_action() {
        let manifest = PluginManifest::parse(PAGE_ACT).expect("parses");
        assert_eq!(
            manifest.provides.tools[0].action_argument.as_deref(),
            Some("action")
        );
        let whole = PluginManifest::parse(ECHO).expect("parses");
        assert_eq!(whole.provides.tools[0].action_argument, None);
        let stored = serde_json::to_value(whole).expect("serialises");
        assert!(
            stored["provides"]["tools"][0]
                .get("action_argument")
                .is_none()
        );
    }

    #[test]
    fn an_action_argument_is_refused_where_the_schema_does_not_list_its_actions() {
        let cases = [
            (
                r#"action_argument = "action""#,
                r#"action_argument = "mode""#,
                "action argument 'mode' is not one of the parameters",
            ),
            (
                r#"action = { type = "string", enum = ["click", "type"] }"#,
                r#"action = { type = "string" }"#,
                "action argument 'action' must list its actions",
            ),
            (
                r#"required = ["action", "ref"]"#,
                r#"required = ["ref"]"#,
                "action argument 'action' must be required",
            ),
        ];
        for (from, to, expected) in cases {
            let changed = PAGE_ACT.replace(from, to);
            assert_ne!(changed, PAGE_ACT, "{from}");
            let error = PluginManifest::parse(&changed).expect_err(expected);
            assert!(
                matches!(&error, ManifestError::Invalid(message) if message.contains("tool 'page_act'") && message.contains(expected)),
                "{error}"
            );
        }
    }

    #[test]
    fn defaults_fill_what_the_manifest_leaves_out() {
        let manifest = PluginManifest::parse(
            r#"
            name = "quiet"
            version = "0.1"
            description = "Says nothing."
            script = "main.js"
            [[provides.tools]]
            name = "nothing"
            description = "Does nothing."
            parameters = { type = "object" }
            "#,
        )
        .expect("parses");
        assert!(manifest.grants.is_empty());
        assert!(manifest.secrets.is_empty());
        assert!(manifest.variant_of.is_empty());
        assert_eq!(manifest.limits, IsolateLimitsDeclaration::default());
    }

    #[test]
    fn an_unknown_grant_is_refused_by_name() {
        let error = PluginManifest::parse(
            &ECHO.replace(r#"grants = ["tools"]"#, r#"grants = ["network"]"#),
        )
        .expect_err("refused");
        assert!(
            matches!(&error, ManifestError::Parse(message) if message.contains("network")),
            "{error}"
        );
    }

    #[test]
    fn a_kind_the_kernel_cannot_load_is_refused() {
        let error =
            PluginManifest::parse(&format!("{ECHO}\n[[provides.channels]]\nname = \"irc\"\n"))
                .expect_err("refused");
        assert!(
            matches!(&error, ManifestError::Parse(message) if message.contains("channels")),
            "{error}"
        );
    }

    #[test]
    fn a_manifest_declares_exactly_one_way_to_run() {
        let neither = PluginManifest::parse(&ECHO.replace(r#"script = "plugin.js""#, ""))
            .expect_err("refused");
        assert!(
            matches!(&neither, ManifestError::Invalid(message) if message.contains("script") && message.contains("[process]")),
            "{neither}"
        );
        let both = PluginManifest::parse(&format!("{ECHO}\n[process]\ncommand = \"server\"\n"))
            .expect_err("refused");
        assert!(
            matches!(&both, ManifestError::Invalid(message) if message.contains("not both")),
            "{both}"
        );
    }

    #[test]
    fn a_process_plugin_names_its_command_and_defaults_its_idle_period() {
        let manifest = PluginManifest::parse(&format!(
            "{}\n[process]\ncommand = \"server.py\"\nargs = [\"--serve\"]\n",
            ECHO.replace(r#"script = "plugin.js""#, "")
        ))
        .expect("parses");
        assert_eq!(manifest.profile(), Profile::Process);
        let process = manifest.process.as_ref().expect("declared");
        assert_eq!(process.command, "server.py");
        assert_eq!(process.args, vec!["--serve"]);
        assert_eq!(process.idle(), Duration::from_secs(300));
        let absolute = PluginManifest::parse(&format!(
            "{}\n[process]\ncommand = \"/usr/bin/server\"\n",
            ECHO.replace(r#"script = "plugin.js""#, "")
        ))
        .expect_err("refused");
        assert!(
            matches!(&absolute, ManifestError::Invalid(message) if message.contains("process.command")),
            "{absolute}"
        );
    }

    #[test]
    fn a_heap_limit_beyond_the_address_space_is_refused() {
        let error =
            PluginManifest::parse(&ECHO.replace("heap_mib = 8", "heap_mib = 17592186044416"))
                .expect_err("refused");
        assert!(
            matches!(&error, ManifestError::Invalid(message) if message.contains("heap_mib")),
            "{error}"
        );
    }

    #[test]
    fn the_rules_each_name_the_field_they_refuse() {
        let cases = [
            (r#"name = "echo""#, r#"name = "Echo Plugin""#, "[a-z0-9-]+"),
            (
                r#"script = "plugin.js""#,
                r#"script = "../plugin.js""#,
                "inside the package",
            ),
            (
                r#"name = "echo"
        description = "Echo the text back.""#,
                r#"name = "Echo"
        description = "Echo the text back.""#,
                "[a-z][a-z0-9_]*",
            ),
            (
                r#"parameters = { type = "object", properties = { text = { type = "string" } }, required = ["text"] }"#,
                r#"parameters = "string""#,
                "JSON Schema object",
            ),
            (r#"heap_mib = 8"#, r#"heap_mib = 0"#, "positive"),
            (r#"heap_mib = 8"#, r#"heap_mib = 1"#, "at least 4"),
        ];
        for (from, to, expected) in cases {
            let error = PluginManifest::parse(&ECHO.replace(from, to)).expect_err(expected);
            assert!(error.to_string().contains(expected), "{error}");
        }
        let error = PluginManifest::parse(
            r#"
            name = "empty"
            version = "0.1"
            description = "Provides nothing."
            script = "main.js"
            "#,
        )
        .expect_err("refused");
        assert!(error.to_string().contains("provides nothing"), "{error}");
    }
}
