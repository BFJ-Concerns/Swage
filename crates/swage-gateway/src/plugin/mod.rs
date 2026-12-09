//! Installed plugins as the gateway runs them.
//!
//! The kernel (`swage-plugin`) reads a package and runs its script; this
//! module is everything around that which belongs to the gateway: the
//! install root under the data root, the revision and enablement records,
//! the audit events, the isolate kept live per plugin, the tools a plugin
//! contributes to the dispatcher, and the per-scope view that withholds a
//! plugin's tools from a topic that does not enable it.
//!
//! A plugin's tools are ordinary tools: they register in the same registry
//! as the built-ins, carry the same grants, approvals and record, and are
//! withheld before permissions are consulted where the scope does not
//! enable the plugin — as a platform agent's held tool is withheld from
//! other agents.

mod completion;
mod composition;
#[cfg(test)]
pub(crate) mod context_contract;
pub(crate) mod conversation_position;
pub(crate) mod curation;
pub(crate) mod function;
pub(crate) mod invocation;
pub mod process;
pub mod provider;
pub mod reply_control;
mod secrets;
pub mod slot;
pub mod tool;

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use swage_core::StorageError;
use swage_plugin::{
    HostGrant, PackageError, PluginManifest, PluginPackage, PluginRuntime, PluginRuntimeState,
    ProcessPlugin, ProcessSpec, Profile, install_dir, install_package, read_package,
};
use swage_protocol::client::plugin::{
    PluginListResponse, PluginProvenance, PluginProvides, PluginReplyControl, PluginRevision,
    PluginSecret, PluginServiceState, PluginSettingValue, PluginSettingsSection,
    PluginSettingsSectionValues, PluginSummary, ProvidedHook, ProvidedTool,
};
use swage_protocol::plugin::PluginProcessStopReason;
use swage_storage::model::{NewAuditEvent, NewPluginRevision, PluginRevisionRecord};
use swage_storage::store::Storage;
use uuid::Uuid;

use crate::config_change::ConfigChangeCaller;
use crate::state::AppState;
#[cfg(test)]
use crate::tool::Tool;

const PLUGIN_SETTINGS: &str = swage_tool::configuration::PLUGIN_SETTINGS.kind();

/// The directory under the data root that holds installed packages, one
/// subdirectory per plugin and one per revision beneath it.
pub const PLUGINS_DIR: &str = "plugins";

#[derive(Debug, thiserror::Error)]
pub enum PluginServiceError {
    /// The package or the request does not conform; nothing was changed.
    #[error("{0}")]
    Refused(String),
    #[error("no plugin named '{0}' is installed")]
    NotFound(String),
    #[error("{0}")]
    Storage(#[from] StorageError),
    /// The change was applied but the record of it could not be written.
    #[error("{0}")]
    Unrecorded(String),
    /// The request was made against a revision of the plugin that no longer
    /// serves.
    #[error("{0}")]
    Stale(String),
}

fn undeclared_section(name: &str, section: &str) -> PluginServiceError {
    PluginServiceError::Refused(format!(
        "plugin '{name}' declares no settings section '{section}'"
    ))
}

/// A reply control resolved against the serving revision: what runs it and
/// what it is given.
pub struct ReplyControlTarget {
    pub revision: u32,
    pub declaration: PluginReplyControl,
    pub runtime: Arc<PluginRuntime>,
    /// Whether the plugin holds the `tools` grant, so its handler may call
    /// the session's tools.
    pub calls_tools: bool,
}

/// How an installed plugin runs: in the kernel's isolate, built at install
/// and load, or as a process brokered per session, started on first use.
#[derive(Clone)]
pub enum Execution {
    Isolate(Arc<PluginRuntime>),
    Process(Arc<ProcessPlugin>),
}

/// The package selected to serve, with its execution or load failure.
struct ActivePlugin {
    record: PluginRevisionRecord,
    manifest: PluginManifest,
    execution: Result<Execution, String>,
}

impl ActivePlugin {
    fn settings_section(&self, section: &str) -> Option<&PluginSettingsSection> {
        self.manifest
            .provides
            .settings_sections
            .iter()
            .find(|declared| declared.name == section)
    }
}

/// Saved revisions, the active package if any, and where it is enabled.
struct InstalledPlugin {
    active: Option<ActivePlugin>,
    revisions: Vec<PluginRevisionRecord>,
    enabled_for_install: bool,
    enabled_topics: HashSet<Uuid>,
    disabled_topics: HashSet<Uuid>,
    /// The values the person saved, by section then field, as last
    /// accepted; a revision that declares the section differently reads
    /// them through [`PluginSettingsSection::resolved_values`].
    saved_settings: swage_plugin::runtime::PluginSettings,
}

/// A settings section's state as the settings surface shows it, for the
/// configuration record: the section's label, and each field's label and
/// value by its stable name, read against plugin revision `revision`.
/// `origin` says whether the values were saved or are the declared defaults.
fn settings_state(
    revision: u32,
    section: &PluginSettingsSection,
    values: &BTreeMap<String, PluginSettingValue>,
    origin: &str,
) -> serde_json::Value {
    let fields: serde_json::Map<String, serde_json::Value> = section
        .fields
        .iter()
        .map(|(name, field)| {
            (
                name.clone(),
                serde_json::json!({ "label": field.label, "value": values.get(name) }),
            )
        })
        .collect();
    serde_json::json!({
        "revision": revision,
        "section": section.name,
        "label": section.label,
        "values": origin,
        "fields": fields,
    })
}

impl InstalledPlugin {
    fn publish_settings(&self) {
        if let Some(ActivePlugin {
            execution: Ok(Execution::Isolate(runtime)),
            ..
        }) = &self.active
        {
            runtime.set_saved_settings(&self.saved_settings);
        }
    }

    fn require_active(&self) -> Result<&ActivePlugin, PluginServiceError> {
        self.active
            .as_ref()
            .ok_or_else(|| PluginServiceError::Stale("The plugin has no active revision.".into()))
    }

    /// Whether a session in `topic_id` (none: the general scope) may use
    /// the plugin — its tools, its slots, its hooks: the topic's own answer
    /// where it gave one, the install's otherwise.
    fn enabled_for(&self, topic_id: Option<Uuid>) -> bool {
        match topic_id {
            Some(topic) if self.enabled_topics.contains(&topic) => true,
            Some(topic) if self.disabled_topics.contains(&topic) => false,
            _ => self.enabled_for_install,
        }
    }

    fn eligible_execution(&self, topic_id: Option<Uuid>) -> Option<(&ActivePlugin, &Execution)> {
        let active = self.active.as_ref()?;
        if self.enabled_for(topic_id) {
            Some((active, active.execution.as_ref().ok()?))
        } else {
            None
        }
    }

    fn summary(&self) -> PluginSummary {
        let mut enabled_topics: Vec<Uuid> = self.enabled_topics.iter().copied().collect();
        enabled_topics.sort();
        let mut disabled_topics: Vec<Uuid> = self.disabled_topics.iter().copied().collect();
        disabled_topics.sort();
        let record = self.active.as_ref().map_or_else(
            || {
                self.revisions
                    .last()
                    .expect("installed plugins have saved revisions")
            },
            |active| &active.record,
        );
        let manifest = self.active.as_ref().map(|active| &active.manifest);
        let execution = self.active.as_ref().map(|active| &active.execution);
        PluginSummary {
            name: record.plugin_name.clone(),
            description: manifest
                .map_or(&record.description, |manifest| &manifest.description)
                .clone(),
            version: manifest
                .map_or(&record.version, |manifest| &manifest.version)
                .clone(),
            revision: record.revision,
            provides: manifest
                .map(|manifest| PluginProvides {
                    reply_controls: manifest.provides.reply_controls.clone(),
                    settings_sections: manifest.provides.settings_sections.clone(),
                    tools: manifest
                        .provides
                        .tools
                        .iter()
                        .map(|tool| ProvidedTool {
                            name: tool.name.clone(),
                            description: tool.description.clone(),
                        })
                        .collect(),
                    providers: manifest
                        .provides
                        .providers
                        .iter()
                        .map(|provider| provider.name.clone())
                        .collect(),
                    slots: manifest
                        .provides
                        .slots
                        .iter()
                        .map(|slot| slot.name.clone())
                        .collect(),
                    hooks: manifest
                        .provides
                        .hooks
                        .iter()
                        .map(|hook| ProvidedHook {
                            point: hook.point.clone(),
                            mode: hook.mode.clone(),
                        })
                        .collect(),
                })
                .unwrap_or_default(),
            grants: manifest
                .map(|manifest| {
                    manifest
                        .grants
                        .iter()
                        .map(|grant| grant.as_str().to_owned())
                        .collect()
                })
                .unwrap_or_default(),
            secrets: manifest
                .map(|manifest| {
                    manifest
                        .secrets
                        .iter()
                        .map(|secret| PluginSecret {
                            name: secret.name.clone(),
                            description: secret.description.clone(),
                            secret_id: None,
                        })
                        .collect()
                })
                .unwrap_or_default(),
            variant_of: manifest
                .map(|manifest| manifest.variant_of.clone())
                .unwrap_or_default(),
            provenance: provenance_of(&record.provenance),
            revisions: self
                .revisions
                .iter()
                .map(|revision| PluginRevision {
                    revision: revision.revision,
                    version: revision.version.clone(),
                    installed_from: revision.installed_from.clone(),
                    provenance: provenance_of(&revision.provenance),
                    installed_at: revision.installed_at.to_rfc3339(),
                    active: revision.active,
                })
                .collect(),
            enabled_for_install: self.enabled_for_install,
            enabled_topics,
            disabled_topics,
            service: match execution {
                None => PluginServiceState::Inactive,
                Some(Ok(Execution::Isolate(runtime))) => match runtime.state() {
                    PluginRuntimeState::Serving => PluginServiceState::Serving,
                    PluginRuntimeState::Terminated(termination) => PluginServiceState::Terminated {
                        reason: termination.reason().to_owned(),
                    },
                },
                Some(Ok(Execution::Process(_))) => PluginServiceState::Serving,
                Some(Err(reason)) => PluginServiceState::Failed {
                    reason: reason.clone(),
                },
            },
            profile: manifest.map(|manifest| manifest.profile().as_str().to_owned()),
            sessions: match execution {
                Some(Ok(Execution::Process(plugin))) => plugin.serving_sessions(),
                _ => Vec::new(),
            },
        }
    }
}

/// Try to remove a fresh copy on refusal or cancellation before its revision
/// is recorded; a removal that fails is logged and the copy stays.
struct PendingPackage(Option<PathBuf>);

impl Drop for PendingPackage {
    fn drop(&mut self) {
        if let Some(path) = &self.0
            && let Err(error) = std::fs::remove_dir_all(path)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::error!(path = %path.display(), %error, "could not remove an unrecorded plugin package");
        }
    }
}

/// The provenance a record carries, read back; a value outside the column's
/// check is impossible, so an unknown one reads as installed.
fn provenance_of(recorded: &str) -> PluginProvenance {
    if recorded == PluginProvenance::Shipped.as_str() {
        PluginProvenance::Shipped
    } else {
        PluginProvenance::Installed
    }
}

impl PluginService {
    /// The plugins serving and enabled for a scope that declare themselves
    /// variants of `function` (`variant_of`), by name — the candidates a
    /// draw at that function chooses among.
    pub fn variants_of(&self, function: &str, topic_id: Option<Uuid>) -> Vec<String> {
        self.read()
            .values()
            .filter_map(|plugin| {
                let (active, _) = plugin.eligible_execution(topic_id)?;
                active
                    .manifest
                    .shares_location(function)
                    .then(|| active.manifest.name.clone())
            })
            .collect()
    }
}

/// The installed plugins, live in the gateway process.
pub struct PluginService {
    plugins_root: PathBuf,
    storage: Arc<dyn Storage>,
    installed: RwLock<BTreeMap<String, InstalledPlugin>>,
    /// Installs run one at a time: the revision number, the name checks,
    /// the copy, the load and the record are one decision, and two installs
    /// deciding together would each claim the other's revision.
    install_lock: tokio::sync::Mutex<()>,
    function_selection: tokio::sync::Mutex<()>,
    reply_binding_key: [u8; 32],
    /// Records every process start, stop and exit; flushed at shutdown.
    observer: Arc<process::AuditingObserver>,
}

impl PluginService {
    /// An empty service over `plugins_root`; [`Self::load`] brings the
    /// recorded installs up.
    pub fn new(storage: Arc<dyn Storage>, plugins_root: PathBuf) -> Self {
        let observer = Arc::new(process::AuditingObserver::new(Arc::clone(&storage)));
        Self {
            plugins_root,
            storage,
            installed: RwLock::new(BTreeMap::new()),
            install_lock: tokio::sync::Mutex::new(()),
            function_selection: tokio::sync::Mutex::new(()),
            reply_binding_key: rand::random(),
            observer,
        }
    }

    pub fn plugins_root(&self) -> &Path {
        &self.plugins_root
    }

    /// Bring a package up the way its manifest says: an isolate, built now
    /// and refused if its script does not load; or a process plugin, whose
    /// processes start on each session's first call.
    async fn start_execution(&self, package: &PluginPackage) -> Result<Execution, String> {
        match package.manifest.profile() {
            Profile::Isolate => {
                let script = package
                    .script
                    .clone()
                    .ok_or_else(|| "the package names no script".to_owned())?;
                PluginRuntime::start(package.manifest.clone(), script)
                    .await
                    .map(Execution::Isolate)
                    .map_err(|error| error.to_string())
            }
            Profile::Process => {
                let spec = ProcessSpec::new(&package.manifest, &package.root)
                    .ok_or_else(|| "the package names no process".to_owned())?;
                Ok(Execution::Process(ProcessPlugin::new(
                    spec,
                    Arc::clone(&self.observer) as Arc<dyn swage_plugin::ProcessObserver>,
                )))
            }
        }
    }

    /// The session has closed: stop every process plugin's process for it.
    pub async fn stop_session(&self, session_id: Uuid) {
        for plugin in self.process_plugins() {
            plugin.stop_session(&session_id.to_string()).await;
        }
    }

    /// Stop every process that has sat idle for its manifest's period.
    pub async fn sweep_idle(&self) {
        let now = std::time::Instant::now();
        for plugin in self.process_plugins() {
            plugin.sweep_idle(now).await;
        }
    }

    /// The gateway is stopping: every process is told so and stopped.
    pub async fn shutdown(&self) {
        for plugin in self.process_plugins() {
            plugin
                .stop_all(PluginProcessStopReason::GatewayStopping)
                .await;
        }
        self.observer.flush().await;
    }

    fn process_plugins(&self) -> Vec<Arc<ProcessPlugin>> {
        self.read()
            .values()
            .filter_map(|plugin| match &plugin.active.as_ref()?.execution {
                Ok(Execution::Process(process)) => Some(Arc::clone(process)),
                _ => None,
            })
            .collect()
    }

    /// Load saved plugin history, enablement and settings, and start each
    /// active package. A package that fails to load stays listed with the
    /// reason. A plugin without an active revision serves nothing.
    pub async fn load(&self) -> Result<(), StorageError> {
        let _installing = self.install_lock.lock().await;
        let revisions = self.storage.list_plugin_revisions().await?;
        let enablement = self.storage.list_plugin_enablement().await?;
        let saved_settings = self.storage.list_plugin_settings().await?;
        let mut installed = BTreeMap::new();
        let mut by_name: BTreeMap<String, Vec<PluginRevisionRecord>> = BTreeMap::new();
        for revision in revisions {
            by_name
                .entry(revision.plugin_name.clone())
                .or_default()
                .push(revision);
        }
        for (name, revisions) in by_name {
            let active = if let Some(revision) = revisions.iter().find(|revision| revision.active) {
                let (manifest, execution) = match read_package(Path::new(&revision.install_dir)) {
                    Ok(package) => {
                        let execution = self.start_execution(&package).await;
                        (package.manifest, execution)
                    }
                    Err(error) => {
                        let manifest = match serde_json::from_value::<PluginManifest>(
                            revision.manifest.clone(),
                        ) {
                            Ok(manifest) => manifest,
                            Err(error) => {
                                tracing::warn!(plugin = %name, %error, "plugin's recorded manifest does not read; it serves nothing");
                                continue;
                            }
                        };
                        (manifest, Err(error.to_string()))
                    }
                };
                if let Err(reason) = &execution {
                    tracing::warn!(plugin = %name, reason, "plugin failed to load; it serves nothing until a revision that loads is installed");
                }
                Some(ActivePlugin {
                    record: revision.clone(),
                    manifest,
                    execution,
                })
            } else {
                None
            };
            let mut plugin = InstalledPlugin {
                active,
                revisions,
                enabled_for_install: false,
                enabled_topics: HashSet::new(),
                disabled_topics: HashSet::new(),
                saved_settings: BTreeMap::new(),
            };
            for row in saved_settings.iter().filter(|row| row.plugin_name == name) {
                match serde_json::from_value(row.values.clone()) {
                    Ok(values) => {
                        plugin.saved_settings.insert(row.section.clone(), values);
                    }
                    Err(error) => {
                        tracing::warn!(plugin = %name, section = %row.section, %error, "saved plugin settings do not read; the section takes its defaults");
                    }
                }
            }
            for row in enablement.iter().filter(|row| row.plugin_name == name) {
                match (row.topic_id, row.enabled) {
                    (None, enabled) => plugin.enabled_for_install = enabled,
                    (Some(topic), true) => {
                        plugin.enabled_topics.insert(topic);
                    }
                    (Some(topic), false) => {
                        plugin.disabled_topics.insert(topic);
                    }
                }
            }
            plugin.publish_settings();
            installed.insert(name, plugin);
        }
        *self.write() = installed;
        Ok(())
    }

    /// Install the package at `source` as a new revision of its plugin: copy
    /// it under the install root, load its isolate, record the revision and
    /// make it the one serving. `reserved_tool_names` are the names the
    /// dispatcher already holds for built-ins; a package whose tools collide
    /// with those, with a built-in's name this host does not register, or
    /// with another plugin's, is refused before anything is copied, the
    /// refusal naming the tool.
    pub async fn install(
        &self,
        source: &Path,
        reserved_tool_names: &[String],
        session_id: Option<Uuid>,
    ) -> Result<PluginSummary, PluginServiceError> {
        let _installing = self.install_lock.lock().await;
        self.install_from(
            source,
            reserved_tool_names,
            session_id,
            PluginProvenance::Installed,
        )
        .await
    }

    /// Install every plugin compiled into the gateway from its projection
    /// under `packages_root` (`shipped_plugins::regenerate` writes it), once
    /// per shipped version: a plugin with a revision already shipped at
    /// that version is left as it is — a revision the person installed over
    /// it stays the one serving; a newer shipped version installs a new
    /// revision. A shipped part serves by default, so a plugin whose
    /// install-scope enablement nobody has decided — its first install, or
    /// an earlier boot's install that stopped before deciding it — is
    /// enabled for the install; a decision on the record, the person's or
    /// an earlier boot's, stands. A shipped package that fails to install
    /// is reported and skipped — the gateway runs without that part, as it
    /// runs without an operator's plugin that failed to load.
    pub async fn install_shipped(
        &self,
        packages_root: &Path,
        names: &[&str],
        reserved_tool_names: &[String],
    ) -> Vec<PluginSummary> {
        let _installing = self.install_lock.lock().await;
        // The install-scope decisions on the record; unreadable, every
        // plugin is treated as decided and the next boot decides.
        let decided: Option<HashSet<String>> = match self.storage.list_plugin_enablement().await {
            Ok(rows) => Some(
                rows.into_iter()
                    .filter(|row| row.topic_id.is_none())
                    .map(|row| row.plugin_name)
                    .collect(),
            ),
            Err(error) => {
                tracing::error!(%error, "the plugins' enablement could not be read; shipped plugins keep the enablement they have");
                None
            }
        };
        let mut installed_now = Vec::new();
        for name in names {
            let source = packages_root.join(name);
            let package = match read_package(&source) {
                Ok(package) => package,
                Err(error) => {
                    tracing::error!(plugin = name, %error, "shipped plugin package does not read; it is skipped");
                    continue;
                }
            };
            let name = package.manifest.name.as_str();
            let undecided = decided
                .as_ref()
                .is_some_and(|decided| !decided.contains(name));
            let history = match self.storage.list_plugin_revisions().await {
                Ok(history) => history,
                Err(error) => {
                    tracing::error!(plugin = name, %error, "plugin revision history could not be read; shipped install is skipped");
                    continue;
                }
            };
            let shipped_at_version = history.iter().any(|revision| {
                revision.plugin_name == name
                    && revision.provenance == PluginProvenance::Shipped.as_str()
                    && revision.version == package.manifest.version
            });
            if shipped_at_version {
                if undecided {
                    self.enable_shipped(name).await;
                }
                continue;
            }
            match self
                .install_from(
                    &source,
                    reserved_tool_names,
                    None,
                    PluginProvenance::Shipped,
                )
                .await
            {
                Ok(summary) => {
                    let summary = if undecided {
                        self.enable_shipped(name).await.unwrap_or(summary)
                    } else {
                        summary
                    };
                    installed_now.push(summary);
                }
                Err(error) => {
                    tracing::error!(plugin = name, %error, "shipped plugin failed to install; the gateway runs without it");
                }
            }
        }
        installed_now
    }

    /// Enable a shipped plugin for the install, the default a shipped part
    /// serves under; a failure is reported and the next boot tries again.
    async fn enable_shipped(&self, name: &str) -> Option<PluginSummary> {
        match self.set_enablement(name, None, true, None).await {
            Ok(summary) => Some(summary),
            Err(error) => {
                tracing::error!(plugin = name, %error, "shipped plugin installed but could not be enabled for the install");
                None
            }
        }
    }

    async fn install_from(
        &self,
        source: &Path,
        reserved_tool_names: &[String],
        session_id: Option<Uuid>,
        provenance: PluginProvenance,
    ) -> Result<PluginSummary, PluginServiceError> {
        let package =
            read_package(source).map_err(|error| PluginServiceError::Refused(error.to_string()))?;
        let name = package.manifest.name.clone();
        // Added steps name their handler independently of the kernel slot
        // that reaches them. The graph checks that pairing at activation.
        for hook in &package.manifest.provides.hooks {
            if !crate::turn_graph::known_hook_point(&hook.point) {
                return Err(PluginServiceError::Refused(format!(
                    "hook point '{}' is not a point of the turn; the points are message_inbound, tool_call, turn_start, turn_end",
                    hook.point
                )));
            }
        }
        function::validate_functions(&package.manifest, &self.read(), reserved_tool_names)?;
        let history: Vec<_> = self
            .storage
            .list_plugin_revisions()
            .await?
            .into_iter()
            .filter(|revision| revision.plugin_name == name)
            .collect();
        let next_revision = history
            .last()
            .map_or(0, |record| record.revision)
            .checked_add(1)
            .ok_or_else(|| {
                PluginServiceError::Refused(format!(
                    "plugin '{name}' has reached the maximum revision number"
                ))
            })?;

        let target = install_dir(&self.plugins_root, &name, next_revision);
        let installed_package = match install_package(&package, &target) {
            Err(PackageError::AlreadyInstalled { .. }) => {
                // An occupied path may belong to another install attempt.
                // Use a fresh sibling and record its exact path.
                let fresh = target.with_file_name(format!("{next_revision}-{}", Uuid::new_v4()));
                install_package(&package, &fresh)
            }
            result => result,
        }
        .map_err(|error| PluginServiceError::Refused(error.to_string()))?;
        let mut pending = PendingPackage(Some(installed_package.root.clone()));
        let manifest_json = serde_json::to_value(&installed_package.manifest)
            .map_err(|error| PluginServiceError::Refused(error.to_string()))?;
        let execution = self
            .start_execution(&installed_package)
            .await
            .map_err(|error| {
                PluginServiceError::Refused(format!("the plugin failed to load: {error}"))
            })?;
        let record = self
            .storage
            .record_plugin_revision(NewPluginRevision {
                plugin_name: name.clone(),
                revision: next_revision,
                version: installed_package.manifest.version.clone(),
                description: installed_package.manifest.description.clone(),
                manifest: manifest_json.clone(),
                installed_from: source.display().to_string(),
                provenance: provenance.as_str().to_owned(),
                install_dir: installed_package.root.display().to_string(),
            })
            .await?;
        pending.0 = None;
        let (summary, superseded) = {
            let mut installed = self.write();
            let plugin = installed
                .entry(name.clone())
                .or_insert_with(|| InstalledPlugin {
                    active: None,
                    revisions: Vec::new(),
                    enabled_for_install: false,
                    enabled_topics: HashSet::new(),
                    disabled_topics: HashSet::new(),
                    saved_settings: BTreeMap::new(),
                });
            plugin.revisions = history;
            for earlier in &mut plugin.revisions {
                earlier.active = false;
            }
            plugin.revisions.push(record.clone());
            let superseded = plugin.active.replace(ActivePlugin {
                record,
                manifest: installed_package.manifest.clone(),
                execution: Ok(execution),
            });
            plugin.publish_settings();
            (plugin.summary(), superseded)
        };
        // The earlier revision's processes are told a newer one took over;
        // an earlier isolate simply goes when its last reference does.
        if let Some(ActivePlugin {
            execution: Ok(Execution::Process(earlier)),
            ..
        }) = superseded
        {
            earlier.stop_all(PluginProcessStopReason::Superseded).await;
        }
        self.record_event(
            session_id,
            &name,
            "plugin_installed",
            format!("Installed plugin {name} revision {next_revision}"),
            serde_json::json!({
                "revision": next_revision,
                "version": installed_package.manifest.version,
                "installed_from": source.display().to_string(),
                "install_dir": installed_package.root.display().to_string(),
                "provenance": provenance,
                "provides": manifest_json["provides"],
                "grants": manifest_json["grants"],
                "secrets": manifest_json["secrets"],
                "variant_of": manifest_json["variant_of"],
            }),
        )
        .await?;
        Ok(summary)
    }

    /// Set whether `name` is enabled for the install (`topic_id` absent) or
    /// for one topic.
    pub async fn set_enablement(
        &self,
        name: &str,
        topic_id: Option<Uuid>,
        enabled: bool,
        session_id: Option<Uuid>,
    ) -> Result<PluginSummary, PluginServiceError> {
        if !self.read().contains_key(name) {
            return Err(PluginServiceError::NotFound(name.to_owned()));
        }
        self.storage
            .set_plugin_enablement(name, topic_id, enabled)
            .await?;
        let summary = {
            let mut installed = self.write();
            let plugin = installed
                .get_mut(name)
                .ok_or_else(|| PluginServiceError::NotFound(name.to_owned()))?;
            match topic_id {
                None => plugin.enabled_for_install = enabled,
                Some(topic) => {
                    plugin.enabled_topics.remove(&topic);
                    plugin.disabled_topics.remove(&topic);
                    if enabled {
                        plugin.enabled_topics.insert(topic);
                    } else {
                        plugin.disabled_topics.insert(topic);
                    }
                }
            }
            plugin.summary()
        };
        let scope = topic_id.map_or_else(
            || "the install".to_owned(),
            |topic| format!("topic {topic}"),
        );
        self.record_event(
            session_id,
            name,
            if enabled {
                "plugin_enabled"
            } else {
                "plugin_disabled"
            },
            format!(
                "{} plugin {name} for {scope}",
                if enabled { "Enabled" } else { "Disabled" }
            ),
            serde_json::json!({ "topic_id": topic_id, "enabled": enabled }),
        )
        .await?;
        self.with_secret_grants(summary).await
    }

    /// The values of `name`'s settings section `section` as its serving
    /// revision reads them.
    pub async fn settings_section_values(
        &self,
        name: &str,
        section: &str,
    ) -> Result<PluginSettingsSectionValues, PluginServiceError> {
        let values = {
            let installed = self.read();
            let plugin = installed
                .get(name)
                .ok_or_else(|| PluginServiceError::NotFound(name.to_owned()))?;
            let active = plugin.require_active()?;
            let declared = active
                .settings_section(section)
                .ok_or_else(|| undeclared_section(name, section))?;
            PluginSettingsSectionValues {
                revision: active.record.revision,
                values: declared.resolved_values(plugin.saved_settings.get(section)),
            }
        };
        self.settings_without_secrets(&values.values).await?;
        Ok(values)
    }

    /// Refuse registered secret material before returning or storing ordinary
    /// settings. Never echo the rejected material or substitute a value the
    /// plugin would then read as its setting.
    async fn settings_without_secrets(
        &self,
        values: &BTreeMap<String, PluginSettingValue>,
    ) -> Result<serde_json::Value, PluginServiceError> {
        let manager = crate::secret::SecretManager::new(Arc::clone(&self.storage));
        let secrets = crate::turn::registered_secret_values(&manager).await?;
        let document = serde_json::json!(values);
        if !secrets.is_empty()
            && swage_core::secret_masking::mask_record_text(&mut document.to_string(), &secrets)
        {
            return Err(PluginServiceError::Refused(
                "Plugin settings contain registered secret material. Keep credentials in the secret store.".into(),
            ));
        }
        Ok(document)
    }

    /// Save the complete values of `name`'s settings section `section`, as
    /// edited against `values.revision`: a revision other than the one
    /// serving is refused as stale, and values that do not match the
    /// section's declaration are refused naming the field. The accepted
    /// values are recorded with the plugin, revision and section.
    pub async fn save_settings_section(
        &self,
        name: &str,
        section: &str,
        values: PluginSettingsSectionValues,
        caller: ConfigChangeCaller<'_>,
    ) -> Result<PluginSettingsSectionValues, PluginServiceError> {
        // One save at a time, so the revision checked is the one recorded.
        let _saving = self.install_lock.lock().await;
        let stored = self.settings_without_secrets(&values.values).await?;
        let prior = {
            let installed = self.read();
            let plugin = installed
                .get(name)
                .ok_or_else(|| PluginServiceError::NotFound(name.to_owned()))?;
            let active = plugin.require_active()?;
            if values.revision != active.record.revision {
                return Err(PluginServiceError::Stale(format!(
                    "plugin '{name}' is now at revision {}; these settings were edited for revision {}. Reload them and save again",
                    active.record.revision, values.revision
                )));
            }
            let declared = active
                .settings_section(section)
                .ok_or_else(|| undeclared_section(name, section))?;
            declared
                .validate_values(&values.values)
                .map_err(PluginServiceError::Refused)?;
            let prior_values = declared.resolved_values(plugin.saved_settings.get(section));
            (
                declared.clone(),
                plugin.saved_settings.contains_key(section),
                prior_values,
            )
        };
        let (declared, had_saved, prior_values) = prior;
        self.storage
            .save_plugin_settings(name, section, values.revision, stored)
            .await?;
        if let Some(plugin) = self.write().get_mut(name) {
            plugin
                .saved_settings
                .insert(section.to_owned(), values.values.clone());
            plugin.publish_settings();
        }
        let (source, session_id) = caller.audit_fields();
        let summary = format!("Saved {} settings of plugin {name}", declared.label);
        crate::config_change::record_config_change_in(
            self.storage.as_ref(),
            crate::config_change::ConfigChange {
                entity_kind: PLUGIN_SETTINGS,
                entity_id: &format!("{name}/{section}"),
                action: "save_plugin_settings",
                source,
                session_id,
                summary: &summary,
                prior_state: Some(settings_state(
                    values.revision,
                    &declared,
                    &prior_values,
                    if had_saved { "saved" } else { "defaults" },
                )),
                new_state: Some(settings_state(
                    values.revision,
                    &declared,
                    &values.values,
                    "saved",
                )),
            },
        )
        .await
        .map_err(|error| PluginServiceError::Unrecorded(error.to_string()))?;
        Ok(values)
    }

    /// What invoking `name`'s reply control `control` from a reply in
    /// `topic_id` runs: refused where the plugin is not installed, not
    /// enabled for the topic, not serving, or no longer the `revision` the
    /// person saw, and where the revision declares no such control.
    pub fn reply_control(
        &self,
        name: &str,
        control: &str,
        revision: u32,
        topic_id: Option<Uuid>,
    ) -> Result<ReplyControlTarget, PluginServiceError> {
        let installed = self.read();
        let plugin = installed
            .get(name)
            .ok_or_else(|| PluginServiceError::NotFound(name.to_owned()))?;
        let active = plugin.require_active()?;
        let shared_location = function::FunctionKind::ReplyControl.location(control);
        if active.manifest.shares_location(&shared_location) {
            return Err(PluginServiceError::Refused(format!(
                "Use the offered control '{control}' in this conversation"
            )));
        }
        if !plugin.enabled_for(topic_id) {
            return Err(PluginServiceError::Refused(format!(
                "plugin '{name}' is not enabled for this conversation's topic"
            )));
        }
        if revision != active.record.revision {
            return Err(PluginServiceError::Stale(format!(
                "plugin '{name}' is now at revision {}; the control shown was revision {revision}'s. Reload the conversation and try again",
                active.record.revision
            )));
        }
        let declaration = active
            .manifest
            .provides
            .reply_controls
            .iter()
            .find(|declared| declared.name == control)
            .cloned()
            .ok_or_else(|| {
                PluginServiceError::Refused(format!(
                    "plugin '{name}' revision {revision} declares no reply control '{control}'"
                ))
            })?;
        let runtime = match &active.execution {
            Ok(Execution::Isolate(runtime)) => Arc::clone(runtime),
            // The manifest refuses reply controls on a process plugin.
            Ok(Execution::Process(_)) => {
                return Err(PluginServiceError::Refused(format!(
                    "plugin '{name}' runs as a process, which serves no reply control"
                )));
            }
            Err(reason) => {
                return Err(PluginServiceError::Refused(format!(
                    "plugin '{name}' is not serving: {reason}"
                )));
            }
        };
        Ok(ReplyControlTarget {
            revision,
            declaration,
            runtime,
            calls_tools: active.manifest.grants(HostGrant::Tools),
        })
    }

    /// Every installed plugin, by name, with the serving revision's grants.
    pub async fn list(&self) -> Result<PluginListResponse, PluginServiceError> {
        let _installing = self.install_lock.lock().await;
        let grants = self.storage.list_plugin_secret_grants().await?;
        let plugins = self
            .read()
            .values()
            .map(|plugin| {
                let mut summary = plugin.summary();
                secrets::populate_grants(&mut summary, &grants);
                summary
            })
            .collect();
        Ok(PluginListResponse { plugins })
    }

    #[cfg(test)]
    pub fn summary(&self, name: &str) -> Option<PluginSummary> {
        self.read().get(name).map(InstalledPlugin::summary)
    }

    /// Direct tool instances for isolated plugin host tests.
    #[cfg(test)]
    pub fn tools(&self) -> Vec<Arc<dyn Tool>> {
        self.read()
            .values()
            .filter_map(|plugin| {
                let active = plugin.active.as_ref()?;
                Some((active, active.execution.as_ref().ok()?))
            })
            .flat_map(|(active, execution)| {
                active
                    .manifest
                    .provides
                    .tools
                    .iter()
                    .map(move |declaration| {
                        Arc::new(tool::PluginTool::new(
                            active.manifest.name.clone(),
                            active.record.revision,
                            declaration.clone(),
                            active.manifest.grants(HostGrant::Tools),
                            execution.clone(),
                        )) as Arc<dyn Tool>
                    })
            })
            .collect()
    }

    /// Whether `plugin` is installed, serving, and provides the slot `slot`.
    pub fn provides_slot(&self, plugin: &str, slot: &str) -> bool {
        self.read()
            .get(plugin)
            .and_then(|installed| installed.active.as_ref())
            .is_some_and(|active| {
                active.execution.is_ok()
                    && active
                        .manifest
                        .provides
                        .slots
                        .iter()
                        .any(|declared| declared.name == slot)
            })
    }

    /// How `plugin` runs for a session in `topic_id` (none: the general
    /// scope), when it is installed, serving, and enabled for that scope.
    /// Enablement is the person's one switch for a plugin: off, it serves
    /// nothing there — no tool, no slot, no hook.
    pub fn execution_of(&self, plugin: &str, topic_id: Option<Uuid>) -> Option<(u32, Execution)> {
        let installed = self.read();
        let plugin = installed.get(plugin)?;
        let (active, execution) = plugin.eligible_execution(topic_id)?;
        Some((active.record.revision, execution.clone()))
    }

    /// Whether `plugin` is installed and switched off for a session in
    /// `topic_id` (none: the general scope). A plugin that is on but not
    /// serving is not switched off.
    pub fn switched_off_for(&self, plugin: &str, topic_id: Option<Uuid>) -> bool {
        self.read()
            .get(plugin)
            .is_some_and(|installed| !installed.enabled_for(topic_id))
    }

    /// Whether `tool_name` is provided by an installed plugin.
    pub fn provides_tool(&self, tool_name: &str) -> bool {
        self.read()
            .values()
            .filter_map(|plugin| plugin.active.as_ref())
            .any(|active| {
                active
                    .manifest
                    .provides
                    .tools
                    .iter()
                    .any(|tool| tool.name == tool_name)
            })
    }

    /// Record a plugin event in the audit trail, attributed to the session
    /// that caused it. A failed record is reported as the trail missing
    /// it: the change it describes has already been applied.
    async fn record_event(
        &self,
        session_id: Option<Uuid>,
        plugin: &str,
        event_kind: &str,
        summary: String,
        metadata: serde_json::Value,
    ) -> Result<(), PluginServiceError> {
        self.storage
            .create_audit_event(NewAuditEvent {
                id: Uuid::new_v4().to_string(),
                session_id,
                entity_kind: "plugin".to_owned(),
                entity_id: plugin.to_owned(),
                event_kind: event_kind.to_owned(),
                summary: summary.clone(),
                metadata,
            })
            .await
            .map(drop)
            .map_err(|error| {
                PluginServiceError::Unrecorded(format!(
                    "'{summary}' was applied but recording it failed ({error}); \
                     the change stands without a record — reconcile before further changes"
                ))
            })
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, BTreeMap<String, InstalledPlugin>> {
        self.installed
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn write(&self) -> std::sync::RwLockWriteGuard<'_, BTreeMap<String, InstalledPlugin>> {
        self.installed
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// Record that a plugin's isolate was terminated — at its heap or time
/// limit — while serving `serving` (a tool, a slot or a hook point), so the
/// audit trail has it whichever door the plugin was entered by.
pub(crate) async fn record_termination(
    storage: &dyn swage_storage::store::Storage,
    session_id: Option<Uuid>,
    plugin: &str,
    serving: &str,
    reason: &str,
    mut detail: serde_json::Value,
) {
    detail["reason"] = serde_json::Value::from(reason);
    detail["serving"] = serde_json::Value::from(serving);
    if let Err(error) = storage
        .create_audit_event(NewAuditEvent {
            id: Uuid::new_v4().to_string(),
            session_id,
            entity_kind: "plugin".to_owned(),
            entity_id: plugin.to_owned(),
            event_kind: "plugin_terminated".to_owned(),
            summary: format!("Plugin {plugin} was terminated serving {serving}: {reason}"),
            metadata: detail,
        })
        .await
    {
        tracing::warn!(plugin, %error, "plugin termination could not be recorded");
    }
}

/// The tools the live dispatcher holds that no plugin provides: the
/// built-ins this host registered, whose names a package cannot take.
pub(crate) fn built_in_tool_names(state: &AppState) -> Vec<String> {
    state
        .active_tool_dispatcher()
        .registry()
        .list()
        .into_iter()
        .map(str::to_owned)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use swage_storage::SqliteStorage;
    use swage_storage::store::{AuditStore, PluginStore, SessionStore, TopicStore};

    const MANIFEST: &str = r#"
        name = "echo"
        version = "1.0.0"
        description = "Echoes its input."
        script = "plugin.js"
        grants = ["tools"]
        [[provides.tools]]
        name = "echo"
        description = "Echo the text back."
        parameters = { type = "object", properties = { text = { type = "string" } } }
    "#;

    fn write_package(root: &Path, script: &str) {
        std::fs::create_dir_all(root).unwrap();
        std::fs::write(root.join("plugin.toml"), MANIFEST).unwrap();
        std::fs::write(root.join("plugin.js"), script).unwrap();
    }

    /// A session an audit record can name: the audit table refers to the
    /// session row, so an invented id would not do.
    async fn session_in_a_topic(storage: &SqliteStorage) -> Uuid {
        let topic = TopicStore::create(
            storage,
            swage_storage::model::NewTopic {
                name: "plugins".into(),
                slug: "plugins".into(),
            },
        )
        .await
        .unwrap();
        storage
            .create_session(swage_storage::fixtures::new_session(topic.id))
            .await
            .unwrap()
            .id
    }

    fn service(root: &Path) -> (PluginService, Arc<SqliteStorage>) {
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let service = PluginService::new(
            Arc::clone(&storage) as Arc<dyn Storage>,
            root.join(PLUGINS_DIR),
        );
        (service, storage)
    }

    /// A settings section reads its defaults until saved, is saved whole
    /// against the revision serving, and a later revision keeps the saved
    /// answers that still fit its declaration.
    #[tokio::test(flavor = "multi_thread")]
    async fn settings_are_saved_against_the_serving_revision_and_checked_against_its_declaration() {
        use swage_protocol::client::plugin::{
            PluginSettingValue as Value, PluginSettingsSectionValues as Values,
        };
        let dir = tempfile::tempdir().unwrap();
        let (service, storage) = service(dir.path());
        let manifest = |fields: &str| {
            format!(
                r#"
                name = "tuned"
                version = "1.0.0"
                description = "Has settings."
                script = "plugin.js"
                [[provides.settings_sections]]
                name = "main"
                label = "Main"
                {fields}
                "#
            )
        };
        let source = dir.path().join("src");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::write(
            source.join("plugin.toml"),
            manifest(
                r#"[provides.settings_sections.fields.path]
                label = "Path"
                default = "a.md"
                [provides.settings_sections.fields.loud]
                label = "Loud"
                default = false"#,
            ),
        )
        .unwrap();
        std::fs::write(source.join("plugin.js"), "").unwrap();
        service.install(&source, &[], None).await.expect("installs");

        let read = service
            .settings_section_values("tuned", "main")
            .await
            .unwrap();
        assert_eq!(read.revision, 1);
        assert_eq!(read.values["path"], Value::Text("a.md".into()));
        assert_eq!(read.values["loud"], Value::Boolean(false));

        let values = |path: Value, loud: Value| {
            BTreeMap::from([("path".to_owned(), path), ("loud".to_owned(), loud)])
        };
        let refused = service
            .save_settings_section(
                "tuned",
                "main",
                Values {
                    revision: 1,
                    values: values(Value::Integer(3), Value::Boolean(true)),
                },
                ConfigChangeCaller::OPERATOR_HTTP,
            )
            .await
            .expect_err("a value of the wrong type is refused");
        assert!(refused.to_string().contains("main.path"), "{refused}");
        let missing = service
            .save_settings_section(
                "tuned",
                "main",
                Values {
                    revision: 1,
                    values: BTreeMap::from([("loud".to_owned(), Value::Boolean(true))]),
                },
                ConfigChangeCaller::OPERATOR_HTTP,
            )
            .await
            .expect_err("a section is saved whole");
        assert!(missing.to_string().contains("missing"), "{missing}");
        assert!(matches!(
            service
                .save_settings_section(
                    "tuned",
                    "main",
                    Values {
                        revision: 2,
                        values: values(Value::Text("b.md".into()), Value::Boolean(true))
                    },
                    ConfigChangeCaller::OPERATOR_HTTP,
                )
                .await,
            Err(PluginServiceError::Stale(_))
        ));
        assert!(matches!(
            service.settings_section_values("tuned", "other").await,
            Err(PluginServiceError::Refused(_))
        ));

        let session = session_in_a_topic(&storage).await;
        let context = swage_tool::context::MockToolContext::new("gateway", session.to_string());
        service
            .save_settings_section(
                "tuned",
                "main",
                Values {
                    revision: 1,
                    values: values(Value::Text("b.md".into()), Value::Boolean(true)),
                },
                ConfigChangeCaller::from_tool(PLUGIN_SETTINGS, &context).unwrap(),
            )
            .await
            .expect("saves");
        let events = storage.list_audit_events_by_session(session).await.unwrap();
        let [change] = events.as_slice() else {
            panic!("expected one settings change in the calling session");
        };
        assert_eq!(change.event_kind, "configuration_change");
        assert_eq!(change.entity_kind, PLUGIN_SETTINGS);
        assert_eq!(change.entity_id, "tuned/main");
        assert_eq!(change.metadata["source"], PLUGIN_SETTINGS);

        // Revision 2 turns `loud` into a number and adds a field: the saved
        // path stands, the rest read their new defaults — after a reload too.
        std::fs::write(
            source.join("plugin.toml"),
            manifest(
                r#"[provides.settings_sections.fields.path]
                label = "Path"
                default = "a.md"
                [provides.settings_sections.fields.loud]
                label = "Loudness"
                default = 2
                [provides.settings_sections.fields.title]
                label = "Title"
                default = "Notes""#,
            ),
        )
        .unwrap();
        service.install(&source, &[], None).await.expect("installs");
        let reloaded = PluginService::new(
            Arc::clone(&storage) as Arc<dyn Storage>,
            dir.path().join(PLUGINS_DIR),
        );
        reloaded.load().await.unwrap();
        let read = reloaded
            .settings_section_values("tuned", "main")
            .await
            .unwrap();
        assert_eq!(read.revision, 2);
        assert_eq!(read.values["path"], Value::Text("b.md".into()));
        assert_eq!(read.values["loud"], Value::Integer(2));
        assert_eq!(read.values["title"], Value::Text("Notes".into()));
        let target = reloaded.reply_control("tuned", "none", 2, None);
        assert!(target.is_err());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_shipped_plugin_installs_itself_once_per_version_and_serves_by_default() {
        let dir = tempfile::tempdir().unwrap();
        let (service, storage) = service(dir.path());
        crate::shipped_plugins::regenerate(dir.path())
            .await
            .unwrap();
        let packages = crate::shipped_plugins::root(dir.path());
        let names = ["succession-summariser"];

        let installed = service.install_shipped(&packages, &names, &[]).await;
        assert_eq!(installed.len(), 1);
        let summary = &installed[0];
        assert_eq!(summary.name, "succession-summariser");
        assert_eq!(summary.revision, 1);
        assert_eq!(summary.provenance, PluginProvenance::Shipped);
        assert_eq!(summary.revisions[0].provenance, PluginProvenance::Shipped);
        assert_eq!(summary.provides.slots, vec!["succession"]);
        assert!(
            summary.enabled_for_install,
            "a shipped part serves by default"
        );
        assert_eq!(summary.service, PluginServiceState::Serving);

        // The same boot again installs nothing.
        assert!(
            service
                .install_shipped(&packages, &names, &[])
                .await
                .is_empty()
        );
        assert_eq!(
            service.summary("succession-summariser").unwrap().revision,
            1
        );

        // The person switches it off; a newer shipped version is a new
        // revision, and their answer stands.
        service
            .set_enablement("succession-summariser", None, false, None)
            .await
            .unwrap();
        let manifest = packages.join("succession-summariser/plugin.toml");
        let newer = std::fs::read_to_string(&manifest)
            .unwrap()
            .replace("version = \"1.0.0\"", "version = \"1.1.0\"");
        std::fs::write(&manifest, newer).unwrap();
        let reinstalled = service.install_shipped(&packages, &names, &[]).await;
        assert_eq!(reinstalled.len(), 1);
        assert_eq!(reinstalled[0].revision, 2);
        assert_eq!(reinstalled[0].version, "1.1.0");
        assert!(!reinstalled[0].enabled_for_install);
        assert_eq!(reinstalled[0].revisions.len(), 2);

        // Their own revision of the shipped plugin, installed over it, stays
        // the one serving: the shipped version is already on the record.
        let own = dir.path().join("own");
        std::fs::create_dir_all(&own).unwrap();
        for file in ["plugin.toml", "plugin.js"] {
            std::fs::copy(
                packages.join("succession-summariser").join(file),
                own.join(file),
            )
            .unwrap();
        }
        let theirs = service.install(&own, &[], None).await.expect("installs");
        assert_eq!(theirs.revision, 3);
        assert_eq!(theirs.provenance, PluginProvenance::Installed);
        assert!(
            service
                .install_shipped(&packages, &names, &[])
                .await
                .is_empty()
        );
        assert_eq!(
            service.summary("succession-summariser").unwrap().revision,
            3
        );

        // A package the operator installs reads as installed beside it.
        let source = dir.path().join("src");
        write_package(&source, r#"swage.provide.tool("echo", (p) => p);"#);
        let echo = service.install(&source, &[], None).await.expect("installs");
        assert_eq!(echo.provenance, PluginProvenance::Installed);
        let events = storage.list_audit_events().await.unwrap();
        assert!(
            events
                .iter()
                .any(|event| event.event_kind == "plugin_installed"
                    && event.entity_id == "succession-summariser"
                    && event.metadata["provenance"] == "shipped")
        );
    }

    /// An earlier boot's shipped install that stopped before deciding the
    /// install's enablement is decided on the next boot; nothing is
    /// reinstalled.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_shipped_install_whose_enablement_never_landed_is_decided_on_the_next_boot() {
        let dir = tempfile::tempdir().unwrap();
        let (service, _storage) = service(dir.path());
        crate::shipped_plugins::regenerate(dir.path())
            .await
            .unwrap();
        let packages = crate::shipped_plugins::root(dir.path());
        let names = ["succession-summariser"];
        service
            .install_from(
                &packages.join("succession-summariser"),
                &[],
                None,
                PluginProvenance::Shipped,
            )
            .await
            .expect("installs");
        assert!(
            !service
                .summary("succession-summariser")
                .unwrap()
                .enabled_for_install
        );

        assert!(
            service
                .install_shipped(&packages, &names, &[])
                .await
                .is_empty()
        );
        let summary = service.summary("succession-summariser").unwrap();
        assert_eq!(summary.revision, 1);
        assert!(summary.enabled_for_install);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_shipped_install_preserves_an_occupied_directory_and_uses_a_fresh_one() {
        let dir = tempfile::tempdir().unwrap();
        crate::shipped_plugins::regenerate(dir.path())
            .await
            .unwrap();
        let packages = crate::shipped_plugins::root(dir.path());
        let names = ["succession-summariser"];
        {
            let (service, _storage) = service(dir.path());
            assert_eq!(
                service.install_shipped(&packages, &names, &[]).await.len(),
                1
            );
        }
        let old = dir.path().join("plugins/succession-summariser/1");
        std::fs::write(old.join("marker"), "existing contents").unwrap();
        std::fs::write(old.join("plugin.toml"), "existing manifest").unwrap();
        let old_files = std::fs::read_dir(&old).unwrap().count();

        let (service, storage) = service(dir.path());
        let installed = service.install_shipped(&packages, &names, &[]).await;
        assert_eq!(installed.len(), 1);
        assert_eq!(installed[0].revision, 1);
        assert!(installed[0].enabled_for_install);
        assert_eq!(
            std::fs::read_to_string(old.join("marker")).unwrap(),
            "existing contents"
        );
        assert_eq!(
            std::fs::read_to_string(old.join("plugin.toml")).unwrap(),
            "existing manifest"
        );
        assert_eq!(std::fs::read_dir(&old).unwrap().count(), old_files);
        let records = storage.list_plugin_revisions().await.unwrap();
        let fresh = Path::new(&records[0].install_dir);
        assert_ne!(fresh, old);
        assert_eq!(fresh.parent(), old.parent());
        assert!(fresh.join("plugin.toml").is_file());
        service.load().await.unwrap();
        assert_eq!(
            service.summary("succession-summariser").unwrap().service,
            PluginServiceState::Serving
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn reinstall_over_inactive_history_preserves_the_saved_package() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("plugins.db");
        let storage = Arc::new(SqliteStorage::open(&db).unwrap());
        let root = dir.path().join(PLUGINS_DIR);
        let source = dir.path().join("src");
        let original = r#"swage.provide.tool("echo", (p) => p);"#;
        write_package(&source, original);
        let first = PluginService::new(storage.clone(), root.clone());
        first.install(&source, &[], None).await.unwrap();
        std::fs::write(
            source.join("plugin.toml"),
            MANIFEST.replace("1.0.0", "1.1.0"),
        )
        .unwrap();
        first.install(&source, &[], None).await.unwrap();
        first
            .set_enablement("echo", None, true, None)
            .await
            .unwrap();
        drop(first);
        rusqlite::Connection::open(&db)
            .unwrap()
            .execute("UPDATE plugin_revisions SET active = 0", [])
            .unwrap();

        let state = AppState::new_with_config_root(
            storage.clone(),
            storage,
            Arc::new(crate::test_support::MockProvider::new(Vec::new())),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(Vec::new()),
            None,
            dir.path().to_path_buf(),
        );
        let service = &state.plugins;
        service.load().await.unwrap();
        let listed = crate::handlers::plugins::list_plugins(axum::extract::State(state.clone()))
            .await
            .unwrap()
            .0;
        assert_eq!(listed.plugins.len(), 1);
        let inactive = &listed.plugins[0];
        assert_eq!(inactive.name, "echo");
        assert_eq!(inactive.service, PluginServiceState::Inactive);
        assert_eq!(inactive.revision, 2);
        assert_eq!(inactive.version, "1.1.0");
        assert_eq!(inactive.revisions.len(), 2);
        assert!(inactive.revisions.iter().all(|revision| !revision.active));
        assert!(inactive.enabled_for_install);
        assert!(inactive.provides.tools.is_empty());
        assert!(inactive.profile.is_none());
        assert!(!service.provides_tool("echo"));

        let enabled = service
            .set_enablement("echo", None, true, None)
            .await
            .unwrap();
        assert!(enabled.enabled_for_install);
        assert_eq!(enabled.service, PluginServiceState::Inactive);
        assert!(service.execution_of("echo", None).is_none());
        assert!(matches!(
            service.reply_control("echo", "control", 1, None),
            Err(PluginServiceError::Stale(_))
        ));
        assert!(matches!(
            service.settings_section_values("echo", "settings").await,
            Err(PluginServiceError::Stale(_))
        ));
        assert!(matches!(
            service
                .save_settings_section(
                    "echo",
                    "settings",
                    PluginSettingsSectionValues {
                        revision: 1,
                        values: BTreeMap::new()
                    },
                    ConfigChangeCaller::OPERATOR_HTTP,
                )
                .await,
            Err(PluginServiceError::Stale(_))
        ));
        assert!(matches!(
            service
                .set_secret_binding(
                    "echo",
                    swage_protocol::client::plugin::SetPluginSecretBinding::Revoke {
                        revision: 1,
                        name: "key".into(),
                    }
                )
                .await,
            Err(PluginServiceError::Stale(_))
        ));
        write_package(&source, r#"swage.provide.tool("echo", () => "new");"#);
        let reinstalled = service.install(&source, &[], None).await;
        assert_eq!(
            std::fs::read_to_string(root.join("echo/1/plugin.js"))
                .ok()
                .as_deref(),
            Some(original),
            "the saved package must survive the reinstall attempt: {reinstalled:?}"
        );
        let summary = reinstalled.unwrap();
        assert_eq!(summary.revision, 3);
        assert_eq!(summary.revisions.len(), 3);
        assert!(!summary.revisions[1].active);
        assert!(summary.revisions[2].active);
        assert!(summary.enabled_for_install);
        assert_eq!(service.execution_of("echo", None).unwrap().0, 3);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn shipped_installs_use_saved_history_without_loading_it() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("plugins.db");
        let storage = Arc::new(SqliteStorage::open(&db).unwrap());
        let root = dir.path().join(PLUGINS_DIR);
        let names = ["echo"];
        let source = dir.path().join("shipped/echo");
        let script = r#"swage.provide.tool("echo", (p) => p);"#;
        write_package(&source, script);
        let service = PluginService::new(storage.clone(), root.clone());
        assert_eq!(
            service
                .install_shipped(source.parent().unwrap(), &names, &[])
                .await[0]
                .revision,
            1
        );
        storage
            .with_conn(|conn| {
                conn.execute("UPDATE plugin_revisions SET revision = 4, active = 0", [])
            })
            .await
            .unwrap();

        let fresh = PluginService::new(storage.clone(), root.clone());
        assert!(
            fresh
                .install_shipped(source.parent().unwrap(), &names, &[])
                .await
                .is_empty()
        );
        std::fs::write(
            source.join("plugin.toml"),
            MANIFEST.replace("1.0.0", "2.0.0"),
        )
        .unwrap();
        let installed = fresh
            .install_shipped(source.parent().unwrap(), &names, &[])
            .await;
        assert_eq!(installed[0].revision, 5);
        assert_eq!(
            installed[0]
                .revisions
                .iter()
                .map(|row| row.revision)
                .collect::<Vec<_>>(),
            vec![4, 5]
        );
        assert_eq!(
            std::fs::read_to_string(root.join("echo/1/plugin.js")).unwrap(),
            script
        );
        assert!(root.join("echo/5/plugin.js").is_file());

        storage
            .with_conn(|conn| {
                conn.execute(
                    "UPDATE plugin_revisions SET revision = 4294967295 WHERE active = 1",
                    [],
                )
            })
            .await
            .unwrap();
        let error = fresh.install(&source, &[], None).await.unwrap_err();
        assert!(
            matches!(error, PluginServiceError::Refused(reason) if reason.contains("maximum revision number"))
        );
        assert_eq!(std::fs::read_dir(root.join("echo")).unwrap().count(), 2);
    }

    /// Only a shipped revision of the same plugin at the same version counts
    /// as already shipped: another plugin's shipped row, or a revision the
    /// person installed at that version, does not suppress the install.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_shipped_install_is_suppressed_only_by_its_own_shipped_version() {
        let dir = tempfile::tempdir().unwrap();
        let shipped = dir.path().join("shipped");
        let echo = shipped.join("echo");
        write_package(&echo, r#"swage.provide.tool("echo", (p) => p);"#);
        let other = shipped.join("other");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(
            other.join("plugin.toml"),
            MANIFEST
                .replacen("name = \"echo\"", "name = \"other\"", 1)
                .replace("name = \"echo\"", "name = \"other_tool\""),
        )
        .unwrap();
        std::fs::write(
            other.join("plugin.js"),
            r#"swage.provide.tool("other_tool", (p) => p);"#,
        )
        .unwrap();
        let (service, storage) = service(dir.path());
        assert_eq!(
            service
                .install_shipped(&shipped, &["other"], &[])
                .await
                .len(),
            1
        );
        service.install(&echo, &[], None).await.unwrap();

        let installed = service.install_shipped(&shipped, &["echo"], &[]).await;
        assert_eq!(installed.len(), 1);
        assert_eq!(installed[0].revision, 2);
        assert_eq!(installed[0].provenance, PluginProvenance::Shipped);
        assert!(
            service
                .install_shipped(&shipped, &["echo"], &[])
                .await
                .is_empty()
        );
        assert_eq!(storage.list_plugin_revisions().await.unwrap().len(), 3);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_rejected_revision_write_discards_only_the_attempted_copy() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("src");
        let original = r#"swage.provide.tool("echo", (p) => p);"#;
        write_package(&source, original);
        let (service, storage) = service(dir.path());
        service.install(&source, &[], None).await.unwrap();
        let root = service.plugins_root().join("echo");
        // Exercise cleanup after choosing a fresh directory beside an occupied path.
        std::fs::create_dir(root.join("2")).unwrap();
        std::fs::write(root.join("2/marker"), "occupied").unwrap();
        storage
            .with_conn(|conn| {
                conn.execute_batch(
                    "CREATE TRIGGER refuse_install BEFORE INSERT ON plugin_revisions
             BEGIN SELECT RAISE(ABORT, 'refuse install'); END;",
                )
            })
            .await
            .unwrap();

        write_package(&source, r#"swage.provide.tool("echo", () => "new");"#);
        let error = service.install(&source, &[], None).await.unwrap_err();
        assert!(
            matches!(error, PluginServiceError::Storage(error) if error.to_string().contains("refuse install"))
        );
        assert_eq!(
            std::fs::read_to_string(root.join("1/plugin.js")).unwrap(),
            original
        );
        assert_eq!(
            std::fs::read_to_string(root.join("2/marker")).unwrap(),
            "occupied"
        );
        assert_eq!(std::fs::read_dir(root.join("2")).unwrap().count(), 1);
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 2);
        let stored = storage.list_plugin_revisions().await.unwrap();
        assert_eq!(stored.len(), 1);
        assert!(stored[0].active);
        assert_eq!(service.summary("echo").unwrap().revision, 1);

        storage
            .with_conn(|conn| conn.execute_batch("DROP TRIGGER refuse_install"))
            .await
            .unwrap();
        assert_eq!(
            service.install(&source, &[], None).await.unwrap().revision,
            2
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_install_records_a_revision_serves_the_tool_and_is_audited() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("src");
        write_package(&source, r#"swage.provide.tool("echo", (p) => p);"#);
        let (service, storage) = service(dir.path());
        let session = session_in_a_topic(&storage).await;

        let summary = service
            .install(&source, &["shell".to_owned()], Some(session))
            .await
            .expect("installs");
        assert_eq!(summary.name, "echo");
        assert_eq!(summary.revision, 1);
        assert_eq!(summary.grants, vec!["tools"]);
        assert_eq!(summary.provides.tools[0].name, "echo");
        assert_eq!(summary.service, PluginServiceState::Serving);
        assert!(!summary.enabled_for_install);
        assert!(dir.path().join("plugins/echo/1/plugin.js").is_file());

        let tools = service.tools();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name(), "echo");
        assert!(service.provides_tool("echo"));
        assert!(service.scoped_functions(None).functions().next().is_none());

        let events = storage.list_audit_events_by_session(session).await.unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event_kind, "plugin_installed");
        assert_eq!(events[0].entity_id, "echo");
        assert_eq!(events[0].metadata["revision"], 1);
        assert_eq!(
            events[0].metadata["install_dir"],
            dir.path().join("plugins/echo/1").display().to_string()
        );
        assert_eq!(events[0].metadata["grants"][0], "tools");

        let again = service
            .install(&source, &[], Some(session))
            .await
            .expect("reinstalls as a new revision");
        assert_eq!(again.revision, 2);
        assert_eq!(again.revisions.len(), 2);
        assert!(!again.revisions[0].active);
        assert!(again.revisions[1].active);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_package_whose_tool_collides_with_a_built_in_is_refused_before_copying() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("src");
        write_package(&source, r#"swage.provide.tool("echo", (p) => p);"#);
        let (service, storage) = service(dir.path());
        let error = service
            .install(&source, &["echo".to_owned()], None)
            .await
            .expect_err("refused");
        assert!(
            matches!(&error, PluginServiceError::Refused(message) if message.contains("built-in")),
            "{error}"
        );
        assert!(!dir.path().join("plugins").exists());
        assert!(storage.list_plugin_revisions().await.unwrap().is_empty());
    }

    /// A built-in's name is reserved on a host that does not register the
    /// built-in: `browser_click` is offered to no install here.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_package_taking_a_built_in_name_this_host_does_not_register_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("src");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::write(
            source.join("plugin.toml"),
            MANIFEST.replace(
                "name = \"echo\"\n        description = \"Echo the",
                "name = \"browser_click\"\n        description = \"Echo the",
            ),
        )
        .unwrap();
        std::fs::write(
            source.join("plugin.js"),
            r#"swage.provide.tool("browser_click", (p) => p);"#,
        )
        .unwrap();
        let (service, _storage) = service(dir.path());
        let error = service
            .install(&source, &[], None)
            .await
            .expect_err("refused");
        assert!(
            matches!(&error, PluginServiceError::Refused(message) if message.contains("'browser_click'") && message.contains("built-in")),
            "{error}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_script_that_does_not_load_is_refused_and_leaves_no_install_behind() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("src");
        write_package(&source, "throw new Error('broken at load');");
        let (service, storage) = service(dir.path());
        let error = service
            .install(&source, &[], None)
            .await
            .expect_err("refused");
        assert!(error.to_string().contains("broken at load"), "{error}");
        assert!(!dir.path().join("plugins/echo/1").exists());
        assert!(storage.list_plugin_revisions().await.unwrap().is_empty());
        assert!(service.list().await.unwrap().plugins.is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn enablement_answers_per_scope_and_withholds_tools_elsewhere() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("src");
        write_package(&source, r#"swage.provide.tool("echo", (p) => p);"#);
        let (service, storage) = service(dir.path());
        service.install(&source, &[], None).await.unwrap();
        let topic = Uuid::new_v4();
        let other = Uuid::new_v4();

        let summary = service
            .set_enablement("echo", Some(topic), true, None)
            .await
            .expect("enables for the topic");
        assert_eq!(summary.enabled_topics, vec![topic]);
        assert_eq!(
            service
                .scoped_functions(Some(topic))
                .functions()
                .next()
                .map(|f| f.name.as_str()),
            Some("echo")
        );
        assert!(
            service
                .scoped_functions(Some(other))
                .functions()
                .next()
                .is_none()
        );
        assert!(service.scoped_functions(None).functions().next().is_none());

        service
            .set_enablement("echo", None, true, None)
            .await
            .unwrap();
        assert_eq!(
            service
                .scoped_functions(Some(other))
                .functions()
                .next()
                .map(|f| f.name.as_str()),
            Some("echo")
        );
        assert_eq!(
            service
                .scoped_functions(None)
                .functions()
                .next()
                .map(|f| f.name.as_str()),
            Some("echo")
        );

        let summary = service
            .set_enablement("echo", Some(other), false, None)
            .await
            .expect("a topic opts out over the install");
        assert_eq!(summary.disabled_topics, vec![other]);
        assert!(
            service
                .scoped_functions(Some(other))
                .functions()
                .next()
                .is_none()
        );

        let kinds: Vec<String> = storage
            .list_audit_events()
            .await
            .unwrap()
            .into_iter()
            .map(|event| event.event_kind)
            .collect();
        assert!(kinds.contains(&"plugin_enabled".to_owned()));
        assert!(kinds.contains(&"plugin_disabled".to_owned()));

        let error = service
            .set_enablement("missing", None, true, None)
            .await
            .expect_err("unknown");
        assert!(matches!(error, PluginServiceError::NotFound(_)));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_fresh_service_loads_the_recorded_installs_and_their_enablement() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("src");
        write_package(&source, r#"swage.provide.tool("echo", (p) => p);"#);
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let first = PluginService::new(
            Arc::clone(&storage) as Arc<dyn Storage>,
            dir.path().join(PLUGINS_DIR),
        );
        first.install(&source, &[], None).await.unwrap();
        first
            .set_enablement("echo", None, true, None)
            .await
            .unwrap();
        drop(first);

        let second = PluginService::new(
            Arc::clone(&storage) as Arc<dyn Storage>,
            dir.path().join(PLUGINS_DIR),
        );
        second.load().await.expect("loads");
        let listed = second.list().await.unwrap().plugins;
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].service, PluginServiceState::Serving);
        assert!(listed[0].enabled_for_install);
        assert_eq!(second.tools().len(), 1);

        std::fs::remove_dir_all(dir.path().join("plugins/echo/1")).unwrap();
        let third = PluginService::new(
            Arc::clone(&storage) as Arc<dyn Storage>,
            dir.path().join(PLUGINS_DIR),
        );
        third.load().await.expect("loads");
        let listed = third.list().await.unwrap().plugins;
        assert!(
            matches!(&listed[0].service, PluginServiceState::Failed { reason } if reason.contains("not a directory")),
            "{:?}",
            listed[0].service
        );
        assert!(third.tools().is_empty(), "a failed plugin serves no tool");
    }
}

#[cfg(test)]
mod process_tests {
    //! A process plugin end to end through the gateway: installed, started
    //! on a session's first call where the turn places it, stopped with
    //! the session. The process is a small Python program written against
    //! the plugin-process contract, as the Python tool tests need Python.

    use std::path::Path;
    use std::sync::Arc;

    use super::*;
    use crate::state::AppState;
    use crate::tool::ToolDispatcher;
    use crate::tool_executor::GatewayExecutionStrategy;
    use swage_storage::SqliteStorage;
    use swage_storage::store::{AuditStore, SessionStore, Storage, TopicStore};
    use swage_tool::context::MockToolContext;
    use swage_tool::dispatch::ToolExecutionStrategy;

    const MANIFEST: &str = r#"
        name = "counter"
        version = "1.0.0"
        description = "Counts its calls in a process per session."
        [process]
        command = "counter.py"
        idle_secs = 60
        [[provides.tools]]
        name = "count"
        description = "How many times this session has called."
        parameters = { type = "object" }
    "#;

    const PROCESS: &str = r#"#!/usr/bin/env python3
import json, os, socket, sys
sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
sock.connect(os.environ["SWAGE_PLUGIN_SOCKET"])
stream = sock.makefile("rw")
def send(message):
    stream.write(json.dumps(message) + "\n"); stream.flush()
send({"kind": "ready", "tools": ["count"]})
count = 0
for line in stream:
    request = json.loads(line)
    if request["kind"] == "invoke":
        count += 1
        send({"kind": "result", "id": request["id"], "value": {"count": count, "pid": os.getpid(), "session": request["context"]["sessionId"]}})
    elif request["kind"] == "stop":
        sys.exit(0)
"#;

    fn write_package(root: &Path) {
        std::fs::create_dir_all(root).unwrap();
        std::fs::write(root.join("plugin.toml"), MANIFEST).unwrap();
        let script = root.join("counter.py");
        std::fs::write(&script, PROCESS).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_process_plugin_serves_a_session_where_the_turn_places_it_and_stops_with_the_session()
    {
        let dir = tempfile::tempdir().unwrap();
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let state = AppState::new_with_config_root(
            Arc::clone(&storage) as Arc<dyn Storage>,
            Arc::clone(&storage) as Arc<dyn TopicStore>,
            Arc::new(crate::test_support::MockProvider::new(Vec::new())),
            swage_config::ResolvedConfig::default(),
            ToolDispatcher::allow_all(Vec::new()),
            None,
            dir.path().to_path_buf(),
        );
        let source = dir.path().join("src");
        write_package(&source);
        let summary = state
            .plugins
            .install(&source, &[], None)
            .await
            .expect("installs without starting a process");
        assert_eq!(summary.profile.as_deref(), Some("process"));
        assert!(summary.sessions.is_empty());
        assert_eq!(summary.service, PluginServiceState::Serving);

        let tools = state.plugins.tools();
        assert_eq!(tools.len(), 1);
        let count = Arc::clone(&tools[0]);
        let (ws_tx, _ws_rx) = tokio::sync::mpsc::unbounded_channel();
        let strategy = GatewayExecutionStrategy::new(
            None,
            ws_tx,
            None,
            Arc::new(crate::secret::SecretManager::new(
                Arc::clone(&storage) as Arc<dyn Storage>
            )),
            Arc::clone(&storage) as Arc<dyn Storage>,
            Some(state.clone()),
        )
        .with_process_placement(Arc::new(process::ProcessPlacement::plain()));
        // Real sessions: the process events name the session they served.
        let topic = storage.general_scope().await.unwrap();
        let session_a = storage
            .create_session(swage_storage::fixtures::new_session(topic.id))
            .await
            .unwrap()
            .id;
        let session_b = storage
            .create_session(swage_storage::fixtures::new_session(topic.id))
            .await
            .unwrap()
            .id;
        let call = |session: Uuid| {
            let mut ctx = MockToolContext::new("agent-a", session.to_string());
            ctx.call_id = Some("call-count".into());
            ctx
        };

        let first = strategy
            .execute(
                count.as_ref(),
                "count",
                &serde_json::json!({}),
                &call(session_a),
            )
            .await
            .expect("the session's process serves");
        let second = strategy
            .execute(
                count.as_ref(),
                "count",
                &serde_json::json!({}),
                &call(session_a),
            )
            .await
            .expect("serves again");
        let other = strategy
            .execute(
                count.as_ref(),
                "count",
                &serde_json::json!({}),
                &call(session_b),
            )
            .await
            .expect("the other session's process serves");
        assert_eq!(first["count"], 1);
        assert_eq!(second["count"], 2);
        assert_eq!(other["count"], 1);
        assert_eq!(first["session"], session_a.to_string());
        assert_ne!(first["pid"], other["pid"]);
        let listed = state.plugins.summary("counter").unwrap();
        assert_eq!(listed.sessions.len(), 2);

        state.plugins.stop_session(session_a).await;
        assert_eq!(
            state.plugins.summary("counter").unwrap().sessions,
            vec![session_b.to_string()]
        );
        state.plugins.shutdown().await;
        assert!(
            state
                .plugins
                .summary("counter")
                .unwrap()
                .sessions
                .is_empty()
        );

        // The events: a start for each session, a stop for the closed
        // session and one for the shutdown. They are written off the call
        // path, so wait for them.
        let events = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let events = storage
                    .list_audit_events_by_session(session_a)
                    .await
                    .unwrap();
                let kinds: Vec<&str> = events
                    .iter()
                    .map(|event| event.event_kind.as_str())
                    .collect();
                if kinds.contains(&"plugin_process_stopped") {
                    break kinds
                        .iter()
                        .map(|kind| (*kind).to_owned())
                        .collect::<Vec<_>>();
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the process events are recorded");
        assert!(
            events.contains(&"plugin_process_started".to_owned()),
            "{events:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_process_plugin_is_refused_outside_a_turn_s_placement() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let state = AppState::new_with_config_root(
            Arc::clone(&storage) as Arc<dyn Storage>,
            Arc::clone(&storage) as Arc<dyn TopicStore>,
            Arc::new(crate::test_support::MockProvider::new(Vec::new())),
            swage_config::ResolvedConfig::default(),
            ToolDispatcher::allow_all(Vec::new()),
            None,
            dir.path().to_path_buf(),
        );
        let source = dir.path().join("src");
        write_package(&source);
        state
            .plugins
            .install(&source, &[], None)
            .await
            .expect("installs");
        let count = Arc::clone(&state.plugins.tools()[0]);
        let (ws_tx, _ws_rx) = tokio::sync::mpsc::unbounded_channel();
        let strategy = GatewayExecutionStrategy::new(
            None,
            ws_tx,
            None,
            Arc::new(crate::secret::SecretManager::new(
                Arc::clone(&storage) as Arc<dyn Storage>
            )),
            Arc::clone(&storage) as Arc<dyn Storage>,
            Some(state.clone()),
        );
        let mut ctx = MockToolContext::new("agent-a", Uuid::new_v4().to_string());
        ctx.call_id = Some("call-count".into());
        let error = strategy
            .execute(count.as_ref(), "count", &serde_json::json!({}), &ctx)
            .await
            .expect_err("refused");
        assert!(error.to_string().contains("process placement"), "{error}");
        assert!(
            state
                .plugins
                .summary("counter")
                .unwrap()
                .sessions
                .is_empty()
        );
    }
}
