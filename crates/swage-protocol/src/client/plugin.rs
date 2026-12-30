//! Installed plugins as the settings surface lists and manages them.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;
use uuid::Uuid;

use super::settings_choices::SettingsCatalogue;
use super::turn_graph::{GraphPlacement, PlacementOutcome};

/// A tool a plugin provides, as the model sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
pub struct ProvidedTool {
    pub name: String,
    pub description: String,
}

/// Replacements selected for this conversation, by web action name.
/// An absent name uses the built-in, also while the plugin chosen for the
/// action is switched off or removed. A string is the selected base64
/// WebAssembly module. A null entry means the action is unavailable.
/// Action inputs and results stay in the browser.
#[derive(Debug, Clone, Default, Serialize, Deserialize, TS, JsonSchema)]
pub struct WebActionModules {
    pub modules: BTreeMap<String, Option<String>>,
    /// The plugin whose module serves an action, by web action name, where
    /// the person's own settings name that plugin. A module chosen by a
    /// draw has no entry.
    #[serde(default)]
    #[ts(optional, as = "Option<_>")]
    pub plugins: BTreeMap<String, String>,
}

/// A control the client can draw on an assistant reply. Its name identifies
/// the handler within this plugin revision. Labels are plain text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(deny_unknown_fields)]
#[ts(optional_fields = nullable)]
pub struct PluginReplyControl {
    pub name: String,
    pub label: String,
    /// When present, draw a text field with this accessible label.
    pub text_label: Option<String>,
}

/// The default determines the type accepted on save.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(untagged)]
pub enum PluginSettingValue {
    Text(String),
    Boolean(bool),
    Integer(i32),
}

impl PluginSettingValue {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Text(_) => "text",
            Self::Boolean(_) => "boolean",
            Self::Integer(_) => "integer",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(deny_unknown_fields)]
#[ts(optional_fields = nullable)]
pub struct PluginSettingField {
    pub label: String,
    pub default: PluginSettingValue,
    /// The catalogue the field's value is chosen from: a text field that
    /// holds one of the values the installation offers there, or nothing.
    /// What nothing means is the plugin's to say; for a completion model it
    /// is the conversation's own model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selector: Option<SettingsCatalogue>,
}

/// A catalogue whose keys can each have their own section values.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, TS, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum PluginSettingsDimension {
    Model,
}

impl PluginSettingsDimension {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Model => "model",
        }
    }
}

/// A section in this plugin's settings, with fields keyed by stable name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(deny_unknown_fields)]
#[ts(optional_fields = nullable)]
pub struct PluginSettingsSection {
    pub name: String,
    pub label: String,
    /// Omit for a single shared section. Otherwise, values can vary by catalogue key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub varies_by: Option<PluginSettingsDimension>,
    pub fields: BTreeMap<String, PluginSettingField>,
}

impl PluginSettingsSection {
    /// Each declared field takes its matching saved value or its current default.
    pub fn resolved_values<'a>(
        &self,
        layers: impl IntoIterator<Item = &'a BTreeMap<String, PluginSettingValue>>,
    ) -> BTreeMap<String, PluginSettingValue> {
        let mut values: BTreeMap<_, _> = self
            .fields
            .iter()
            .map(|(name, field)| (name.clone(), field.default.clone()))
            .collect();
        for layer in layers {
            for (name, value) in &mut values {
                if let Some(saved) = layer.get(name).filter(|saved| saved.kind() == value.kind()) {
                    *value = saved.clone();
                }
            }
        }
        values
    }

    /// Check a whole section before saving it. A missing saved section uses
    /// the declared defaults.
    pub fn validate_values(
        &self,
        values: &BTreeMap<String, PluginSettingValue>,
    ) -> Result<(), String> {
        for (name, field) in &self.fields {
            let value = values
                .get(name)
                .ok_or_else(|| format!("missing setting '{}.{name}'", self.name))?;
            if value.kind() != field.default.kind() {
                return Err(format!(
                    "setting '{}.{name}' expects {}, got {}",
                    self.name,
                    field.default.kind(),
                    value.kind()
                ));
            }
        }
        if let Some(name) = values.keys().find(|name| !self.fields.contains_key(*name)) {
            return Err(format!("unknown setting '{}.{name}'", self.name));
        }
        Ok(())
    }
}

/// The key within the section's declared dimension. Omit to address the default.
#[derive(Debug, Default, Deserialize, Serialize, TS, JsonSchema)]
#[serde(deny_unknown_fields)]
#[ts(optional_fields = nullable)]
pub struct PluginSettingsQuery {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
}

/// The effective values for the addressed section and the revision serving.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(deny_unknown_fields)]
#[ts(optional_fields = nullable)]
pub struct PluginSettingsSectionValues {
    pub revision: u32,
    pub values: BTreeMap<String, PluginSettingValue>,
    /// For a catalogue key, whether it has saved values of its own.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub overridden: Option<bool>,
}

/// With a baseline, the fields edited. Without one, all declared fields.
/// Null returns a catalogue key to its default.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(untagged)]
pub enum PluginSettingsEdit {
    Set(BTreeMap<String, PluginSettingValue>),
    Inherit(()),
}

/// Change the addressed section's values against the named revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SavePluginSettingsSection {
    pub revision: u32,
    pub values: PluginSettingsEdit,
    /// The reading the form edited. Unchanged fields follow the current section.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    pub baseline: Option<PluginSettingsSectionValues>,
    /// Fields of `values` to store as sent. A value equal to the baseline's
    /// is otherwise taken as unchanged and follows the current section. A
    /// caller names a field whose baseline may be out of date for it, as
    /// after a save of its own that was never answered.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[ts(optional, as = "Option<_>")]
    pub store_as_sent: Vec<String>,
}

/// A reply control offered to a conversation, with an opaque binding to its serving revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
pub struct OfferedReplyControl {
    pub function: String,
    pub binding: Uuid,
    pub control: PluginReplyControl,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
pub struct ReplyControlOffers {
    pub controls: Vec<OfferedReplyControl>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(deny_unknown_fields)]
#[ts(optional_fields = nullable)]
pub struct InvokeOfferedReplyControlRequest {
    pub binding: Uuid,
    pub text: Option<String>,
}

/// Submit the named control on the addressed conversation message. The
/// gateway resolves the assistant reply, effective settings and host context.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(deny_unknown_fields)]
#[ts(optional_fields = nullable)]
pub struct InvokeReplyControlRequest {
    pub revision: u32,
    pub text: Option<String>,
}

/// What a person's use of a reply control came to: the handler's feedback,
/// and the reply it started where it asked for one.
#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct ReplyControlOutcome {
    pub message: String,
    pub started_reply: Option<StartedReply>,
}

/// A fresh reply a reply control started: the branch it runs on and its turn.
#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
pub struct StartedReply {
    pub branch: super::conversation::ConversationBranchResponse,
    pub turn_id: Uuid,
}

/// A browser control the package offers to replace. No executable code is included.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct ProvidedWebAction {
    pub name: String,
    pub label: String,
    /// Installation settings for new choices, before topic and agent overrides.
    pub installation_choice: Option<String>,
    /// Effective setting for the requested topic, before agent overrides.
    pub topic_choice: Option<String>,
}

/// A button the package puts under an assistant reply, with who serves it.
/// Where several packages share one button, a conversation gets it from one
/// of them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct ProvidedReplyControl {
    pub shared: bool,
    pub name: String,
    pub label: String,
    /// When present, the button comes with a text field of this label.
    pub text_label: Option<String>,
    /// Who serves the button under installation settings, before topic and
    /// agent overrides.
    pub installation_choice: Option<String>,
    /// Who serves it in the requested topic, before agent overrides.
    pub topic_choice: Option<String>,
}

/// Include browser control settings for the topic shown in Settings.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct PluginListQuery {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub topic_id: Option<Uuid>,
}

/// The controls of the page a package on disk offers, before installation:
/// each with who serves it once the package is installed and enabled as
/// asked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct PluginControlPreview {
    pub name: String,
    pub version: String,
    /// SHA-384 of the package tree, including process commands and helpers.
    pub package_digest: String,
    pub grants: Vec<String>,
    pub provider_wrappers: Vec<String>,
    /// Effects on Swage’s provider calls immediately and after a restart.
    pub provider_call_effects: Vec<String>,
    /// Topic described by the controls, including those being withdrawn.
    pub controls_topic_id: Option<Uuid>,
    pub replaced_revision: Option<u32>,
    /// The effective change and the resulting scopes, including existing overrides.
    pub enable: PluginInstallEnablement,
    pub enabled_for_install: bool,
    pub enabled_topics: Vec<Uuid>,
    pub disabled_topics: Vec<Uuid>,
    pub removed_web_actions: Vec<ProvidedWebAction>,
    pub removed_reply_controls: Vec<ProvidedReplyControl>,
    pub web_actions: Vec<ProvidedWebAction>,
    pub reply_controls: Vec<ProvidedReplyControl>,
}

/// What a plugin provides, by kind.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, TS, JsonSchema)]
pub struct PluginProvides {
    pub tools: Vec<ProvidedTool>,
    /// Model provider adapters, by the name declared in the package.
    #[serde(default)]
    #[ts(optional, as = "Option<_>")]
    pub providers: Vec<String>,
    /// Wrappers the package can stand around the install's provider calls,
    /// by the name declared in the package. Declaring one places it
    /// nowhere: `provider-calls.toml` in the data root does that.
    #[serde(default)]
    #[ts(optional, as = "Option<_>")]
    pub provider_wrappers: Vec<String>,
    /// Turn slots the plugin fills, by the slot's name.
    #[serde(default)]
    #[ts(optional, as = "Option<_>")]
    pub slots: Vec<String>,
    /// Hook points the plugin attaches to, with the mode it declares.
    #[serde(default)]
    #[ts(optional, as = "Option<_>")]
    pub hooks: Vec<ProvidedHook>,
    #[serde(default)]
    #[ts(optional, as = "Option<_>")]
    pub reply_controls: Vec<ProvidedReplyControl>,
    #[serde(default)]
    #[ts(optional, as = "Option<_>")]
    pub web_actions: Vec<ProvidedWebAction>,
    #[serde(default)]
    #[ts(optional, as = "Option<_>")]
    pub settings_sections: Vec<PluginSettingsSection>,
}

/// A hook a plugin attaches: where, and what it may do there.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct ProvidedHook {
    pub point: String,
    /// `observe`, `rewrite` or `veto`.
    pub mode: String,
}

/// A declared secret as shown for the listed revision. Settings selects a
/// held secret by its ID from the governed secret inventory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct PluginSecret {
    pub name: String,
    pub description: String,
    /// The held secret granted to this declaration, if bound.
    pub secret_id: Option<Uuid>,
}

/// Change one declaration on the revision shown in Settings. A grant can
/// select an active global secret or one scoped to this plugin. Each change
/// and its audit record commit together. A new revision starts unbound.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum SetPluginSecretBinding {
    Grant {
        revision: u32,
        name: String,
        secret_id: Uuid,
    },
    Revoke {
        revision: u32,
        name: String,
    },
}

/// Where a plugin revision came from: compiled into the gateway and
/// installed by its startup, or installed by an operator. The one thing
/// that tells a shipped part from an installed plugin of the same kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PluginProvenance {
    Shipped,
    Installed,
}

impl PluginProvenance {
    pub fn as_str(self) -> &'static str {
        match self {
            PluginProvenance::Shipped => "shipped",
            PluginProvenance::Installed => "installed",
        }
    }
}

/// One installed revision of a plugin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
pub struct PluginRevision {
    pub revision: u32,
    pub version: String,
    /// Where the package was installed from.
    pub installed_from: String,
    pub provenance: PluginProvenance,
    pub installed_at: String,
    /// Whether this is the revision serving now.
    pub active: bool,
}

/// Whether an installed plugin has a revision available to serve calls.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(rename_all = "snake_case", tag = "state")]
pub enum PluginServiceState {
    /// The plugin has saved revisions but none is active.
    Inactive,
    /// The isolate serves calls — or, for a process plugin, the gateway
    /// starts a session's process on its first call.
    Serving,
    /// The last call ended the isolate at a limit; the next call rebuilds it.
    Terminated { reason: String },
    /// The script could not be loaded; nothing serves until a revision that
    /// loads is installed.
    Failed { reason: String },
}

/// An installed plugin with everything the settings surface shows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct PluginSummary {
    pub name: String,
    pub description: String,
    /// The version of the active revision, or the latest saved revision.
    pub version: String,
    /// The active revision number, or the highest saved revision number.
    pub revision: u32,
    pub provides: PluginProvides,
    /// Where the serving revision's manifest attaches in the turn graph,
    /// in the order it declares them, each with what became of it.
    pub placements: Vec<PluginPlacement>,
    /// The host grants the plugin asks for.
    pub grants: Vec<String>,
    pub secrets: Vec<PluginSecret>,
    /// Experimentation locations for the functions this package shares.
    /// Each entry names one independently selected function.
    pub variant_of: Vec<String>,
    /// The provenance of the revision described by `revision`.
    pub provenance: PluginProvenance,
    /// Every recorded revision, oldest first.
    pub revisions: Vec<PluginRevision>,
    /// Whether the install enables it everywhere.
    pub enabled_for_install: bool,
    /// Topics that enable it on their own.
    pub enabled_topics: Vec<Uuid>,
    /// Topics that disable it on their own, over the install's answer.
    pub disabled_topics: Vec<Uuid>,
    pub service: PluginServiceState,
    /// How the plugin runs: `isolate` (a script in a V8 isolate the kernel
    /// builds) or `process` (a process the gateway brokers per session).
    /// Null when no revision is active.
    pub profile: Option<String>,
    /// For a process plugin, the sessions with a process serving now.
    pub sessions: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
pub struct PluginListResponse {
    pub plugins: Vec<PluginSummary>,
    /// What stands around every call the install makes to a provider.
    pub provider_calls: ProviderCallPlacement,
}

/// The wrappers placed around every call the install makes to a provider,
/// as the gateway read them when it started. A change saved since is among
/// them after the next start.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, TS, JsonSchema)]
pub struct ProviderCallPlacement {
    /// Where the placement is set: the file's path on the gateway's host.
    pub file: String,
    /// The wrappers in the order a request passes them; its reply passes
    /// them in reverse.
    pub wrappers: Vec<PlacedProviderWrapper>,
}

/// One wrapper placed around the install's provider calls.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct PlacedProviderWrapper {
    pub plugin: String,
    pub wrapper: String,
    /// The plugin revision placed; no other revision stands in for it.
    pub revision: u32,
    /// Why the placement cannot be met now, so every provider call is
    /// stopped; absent while the wrapper is serving.
    pub problem: Option<String>,
    /// What the gateway reads from each provider's endpoint for this
    /// wrapper before it decides on a call, as the placed revision
    /// declares it; empty where it declares nothing or cannot be met.
    #[serde(default)]
    #[ts(optional, as = "Option<_>")]
    pub evidence: Vec<PlacedWrapperEvidence>,
}

/// One path a placed wrapper declares, read from the endpoint of every
/// call it stands around and handed to it under `name`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
pub struct PlacedWrapperEvidence {
    pub name: String,
    /// The path read, with any query, on the call's own endpoint.
    pub path: String,
    /// How long an answer is handed on to later calls that reach the same
    /// peer; zero where the path is read afresh for every call.
    #[ts(type = "number")]
    pub max_age_seconds: u64,
}

/// A provider wrapper named as a placement names it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProviderWrapperChoice {
    pub plugin: String,
    pub wrapper: String,
    /// The plugin revision placed; no other revision stands in for it.
    pub revision: u32,
}

/// The saved list of wrappers around the install's provider calls, which
/// the gateway takes up when it starts, and what can be added to it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct ProviderWrapperSettings {
    /// The file the list is kept in, on the gateway's host.
    pub file: String,
    /// The saved wrappers, in the order a request passes them, each with
    /// whether it could be met now.
    pub saved: Vec<PlacedProviderWrapper>,
    /// Why the file cannot be read as a list, so `saved` is empty and the
    /// gateway would not start; absent where it can.
    pub problem: Option<String>,
    /// Opaque identifier for the bytes of a file that could be read but could not be
    /// interpreted as a wrapper list. Without it an unreadable file cannot be replaced.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unreadable_revision: Option<String>,
    /// Whether the saved list differs from the one in force, which a
    /// restart settles.
    pub restart_required: bool,
    /// Every wrapper an installed plugin is serving now, at the revision it
    /// serves.
    pub offered: Vec<ProviderWrapperChoice>,
}

/// Replaces the list of wrappers around the install's provider calls, from the
/// gateway's next start. A conversation that runs in a maker's installed
/// program, such as Codex, passes through none.
///
/// The save is refused where the saved list has changed or can no longer be
/// read, or where a file that could not be read has been edited or repaired.
/// A conflict can also mean Swage could not check whether the write took
/// effect. In that case Swage records the outcome as uncertain. Tell the
/// person the save is unconfirmed.
///
/// Read the list again. If the change is already there, report what the file
/// holds without saving again. Otherwise make only the wanted change to what it
/// holds now. Where that would undo somebody else's edit, the person chooses
/// which to keep.
///
/// An entry whose reading carries a `problem` can be kept, moved to an offered
/// revision or left out. Leaving it out lets calls go without what it was there
/// to do, so that is the person's to choose, and so is overwriting a file that
/// could not be read, which may still hold wrappers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SaveProviderWrappersRequest {
    /// The complete list wanted, every entry to keep included, in the order a
    /// request passes them; its reply passes them in reverse. An empty list
    /// places none.
    pub wrappers: Vec<ProviderWrapperChoice>,
    /// The saved list this one was made from: every entry of `saved`, in its
    /// order, or `[]` where it was empty or could not be read. The save is
    /// refused where another list has been saved since. An agent always gives
    /// it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    pub replaces: Option<Vec<ProviderWrapperChoice>>,
    /// Only when the person chooses to overwrite the unreadable file, copy
    /// unreadable_revision from that reading and send replaces: [] alongside the
    /// complete wrappers list. A changed or repaired file invalidates the request.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    pub replace_unreadable: Option<String>,
}

/// A turn-graph placement a plugin's manifest declares (its `[graph]`
/// table), and what the gateway made of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct PluginPlacement {
    pub placement: GraphPlacement,
    /// What became of it against the serving turn-graph revision. Absent
    /// while the plugin is enabled nowhere or does not load: the gateway
    /// composes only the placements of a plugin that serves somewhere.
    pub outcome: Option<PlacementOutcome>,
}

/// Install a plugin package from a directory on the gateway's host. A
/// package already installed under its name becomes a new revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
pub struct InstallPluginRequest {
    /// The package directory: the one holding `plugin.toml`.
    pub source_path: String,
    /// Where the install enables the plugin, in the same act. Absent: the
    /// whole install.
    #[serde(default)]
    #[ts(optional, as = "Option<_>")]
    pub enable: PluginInstallEnablement,
    /// The topic chosen on the page. A preview says who serves each control
    /// there as well as for the installation, whatever `enable` is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    pub shown_topic_id: Option<Uuid>,
    /// The preview the person was shown, as it was returned. Given, the
    /// install is refused where the package it takes would now be previewed
    /// differently, so that no control changes hands in a way they did not
    /// see. Absent: nothing is compared.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    pub shown: Option<PluginControlPreview>,
}

/// Where an install enables the plugin it installs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(tag = "scope", rename_all = "snake_case")]
pub enum PluginInstallEnablement {
    /// The whole install: every topic that has not switched the plugin off.
    #[default]
    Install,
    /// One topic.
    Topic { topic_id: Uuid },
    /// Enablement stays as it is: a plugin installed for the first time is
    /// enabled nowhere, and a new revision serves wherever the plugin is
    /// enabled already.
    Unchanged,
}

/// Enable or disable a plugin for the install, or for one topic.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct PluginEnablementRequest {
    /// The topic whose answer this is; absent means the install's.
    pub topic_id: Option<Uuid>,
    pub enabled: bool,
}
