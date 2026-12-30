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

mod call_interruption;
mod completion;
mod composition;
#[cfg(test)]
pub(crate) mod context_contract;
pub(crate) mod control_account;
pub(crate) mod conversation_position;
pub(crate) mod curation;
pub(crate) mod function;
mod graph_placement;
pub mod installation;
pub(crate) mod invocation;
pub(crate) mod judge;
pub mod process;
pub mod provider;
pub(crate) mod provider_wrapper;
pub mod provider_wrapper_settings;
pub mod reply_control;
mod secrets;
pub(crate) mod settings;
pub mod slot;
pub mod tool;
pub(crate) mod web_action;

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock, Weak};

use swage_core::StorageError;
use swage_plugin::{
    HostGrant, PackageError, PluginManifest, PluginPackage, PluginRuntime, PluginRuntimeState,
    ProcessPlugin, ProcessSpec, Profile, install_dir, read_package,
};
use swage_protocol::client::plugin::{
    PluginInstallEnablement, PluginListResponse, PluginPlacement, PluginProvenance, PluginProvides,
    PluginReplyControl, PluginRevision, PluginSecret, PluginServiceState, PluginSettingsSection,
    PluginSummary, ProvidedHook, ProvidedTool,
};
use swage_protocol::plugin::PluginProcessStopReason;
use swage_storage::model::{NewAuditEvent, NewPluginRevision, PluginRevisionRecord};
use swage_storage::store::Storage;
use uuid::Uuid;

use crate::state::AppState;
#[cfg(test)]
use crate::tool::Tool;

#[cfg(test)]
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
    /// The request was made against a revision of the plugin that no longer
    /// serves.
    #[error("{0}")]
    Stale(String),
    #[error("no topic with id {0} exists")]
    TopicNotFound(Uuid),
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

impl Execution {
    async fn stop_for_removal(self) {
        match self {
            Self::Isolate(runtime) => runtime.stop().await,
            Self::Process(plugin) => {
                plugin.stop_all(PluginProcessStopReason::Removed).await;
            }
        }
    }

    fn downgrade(&self) -> RetiredExecution {
        match self {
            Self::Isolate(runtime) => RetiredExecution::Isolate(Arc::downgrade(runtime)),
            Self::Process(plugin) => RetiredExecution::Process(Arc::downgrade(plugin)),
        }
    }
}

/// A superseded revision may still be referenced by a call that started
/// before the upgrade. Removal retires that execution too.
enum RetiredExecution {
    Isolate(Weak<PluginRuntime>),
    Process(Weak<ProcessPlugin>),
}

impl RetiredExecution {
    fn upgrade(&self) -> Option<Execution> {
        match self {
            Self::Isolate(runtime) => runtime.upgrade().map(Execution::Isolate),
            Self::Process(plugin) => plugin.upgrade().map(Execution::Process),
        }
    }
}

/// The package selected to serve, with its execution or load failure.
struct ActivePlugin {
    record: PluginRevisionRecord,
    manifest: PluginManifest,
    execution: Result<Execution, String>,
}

impl ActivePlugin {
    fn provides_slot(&self, slot: &str) -> bool {
        self.manifest
            .provides
            .slots
            .iter()
            .any(|declared| declared.name == slot)
    }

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
    judges: judge::JudgeGrants,
    active: Option<ActivePlugin>,
    revisions: Vec<PluginRevisionRecord>,
    retired: Vec<RetiredExecution>,
    enabled_for_install: bool,
    enabled_topics: HashSet<Uuid>,
    disabled_topics: HashSet<Uuid>,
    saved_settings: swage_plugin::runtime::SavedPluginSettings,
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

    /// Whether the plugin's tools, slots and hooks may serve this scope.
    /// A topic decision takes precedence. With no topic decision or no
    /// topic ID, the installation's decision applies.
    fn enabled_for(&self, topic_id: Option<Uuid>) -> bool {
        match topic_id {
            Some(topic) if self.enabled_topics.contains(&topic) => true,
            Some(topic) if self.disabled_topics.contains(&topic) => false,
            _ => self.enabled_for_install,
        }
    }

    fn apply_enablement(&mut self, topic_id: Option<Uuid>, enabled: bool) {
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
                    web_actions: web_action::offers(manifest),
                    reply_controls: control_account::buttons(manifest),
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
                    provider_wrappers: manifest
                        .provides
                        .provider_wrappers
                        .iter()
                        .map(|wrapper| wrapper.name.clone())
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
            placements: manifest
                .map(|manifest| {
                    manifest
                        .graph
                        .placements()
                        .into_iter()
                        .map(|placement| PluginPlacement {
                            placement,
                            outcome: None,
                        })
                        .collect()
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

/// Publication is complete. Retirement belongs to the service even if
/// whoever installed the package stops waiting for it.
struct CommittedInstall {
    summary: PluginSummary,
    retirement: Option<tokio::task::JoinHandle<()>>,
}

impl CommittedInstall {
    async fn finish(self) -> PluginSummary {
        if let Some(retirement) = self.retirement
            && let Err(error) = retirement.await
        {
            tracing::error!(plugin = self.summary.name, %error, "retiring plugin processes failed");
        }
        self.summary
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

fn package_error(error: PackageError) -> PluginServiceError {
    // A TOML parser diagnostic may quote private lines from a package.
    match error {
        PackageError::Manifest(swage_plugin::ManifestError::Parse(_)) => {
            PluginServiceError::Refused(
                "Could not read plugin.toml. Check its syntax and required fields.".into(),
            )
        }
        other => PluginServiceError::Refused(other.to_string()),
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
    /// Serialises package changes and their settings writes so the
    /// persistent and live state move together.
    install_lock: Arc<tokio::sync::Mutex<()>>,
    function_selection: tokio::sync::Mutex<()>,
    retiring_processes: tokio_util::task::TaskTracker,
    /// The sessions whose limits changed while a turn ran, and whose
    /// processes are stopped once it has ended ([`process::limits_changed`]).
    outdated_after_turn: std::sync::Mutex<HashSet<Uuid>>,
    reply_binding_key: [u8; 32],
    /// Records every process start, stop and exit; flushed at shutdown.
    observer: Arc<process::AuditingObserver>,
    /// Moves on every change to the installed set, so the turn graph knows
    /// when the placements packages declare must be composed again.
    generation: std::sync::atomic::AtomicU64,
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
            install_lock: Arc::new(tokio::sync::Mutex::new(())),
            function_selection: tokio::sync::Mutex::new(()),
            retiring_processes: tokio_util::task::TaskTracker::new(),
            outdated_after_turn: std::sync::Mutex::new(HashSet::new()),
            reply_binding_key: rand::random(),
            observer,
            generation: std::sync::atomic::AtomicU64::new(0),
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
            plugin
                .stop_session(
                    &session_id.to_string(),
                    PluginProcessStopReason::SessionClosed,
                )
                .await;
        }
    }

    /// A turn of `session_id` places processes where `placement` says: stop
    /// each process kept for the session under another boundary, whether or
    /// not the turn comes to call it.
    pub(crate) async fn hold_to(
        &self,
        session_id: Uuid,
        placement: &Arc<process::ProcessPlacement>,
    ) {
        let launcher = process::GatewayProcessLauncher::new(Arc::clone(placement));
        let session = session_id.to_string();
        let plugins = self.process_plugins();
        futures::future::join_all(
            plugins
                .iter()
                .map(|plugin| plugin.hold_to(&session, &launcher)),
        )
        .await;
    }

    /// The sessions some plugin keeps a process for.
    fn sessions_with_processes(&self) -> HashSet<Uuid> {
        self.process_plugins()
            .iter()
            .flat_map(|plugin| plugin.serving_sessions())
            .filter_map(|session| session.parse().ok())
            .collect()
    }

    /// Mark the processes kept for `sessions` now as under limits that no
    /// longer hold. A turn that starts later and finds one fit unmarks it.
    fn mark_outdated<'a>(&self, sessions: impl IntoIterator<Item = &'a Uuid>) {
        let plugins = self.process_plugins();
        for session in sessions {
            for plugin in &plugins {
                plugin.mark_outdated(&session.to_string());
            }
        }
    }

    /// Stop the processes `session_id` keeps from before a turn that may not
    /// run, without waiting for them to go.
    pub(crate) fn stop_kept(&self, session_id: Uuid) {
        self.mark_outdated([&session_id]);
        self.stop_outdated([session_id]);
    }

    /// Stop the processes of `sessions` still marked outdated, without
    /// waiting for them to go. The next call of each starts one under the
    /// limits there are then.
    fn stop_outdated(&self, sessions: impl IntoIterator<Item = Uuid>) {
        let plugins = self.process_plugins();
        for session in sessions {
            for plugin in &plugins {
                let plugin = Arc::clone(plugin);
                self.retiring_processes.spawn(async move {
                    plugin.stop_outdated(&session.to_string()).await;
                });
            }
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
        let _installing = self.install_lock.lock().await;
        self.retiring_processes.close();
        self.retiring_processes.wait().await;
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
            if revisions.last().is_some_and(|revision| revision.removed) {
                continue;
            }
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
                judges: Default::default(),
                active,
                revisions,
                retired: Vec::new(),
                enabled_for_install: false,
                enabled_topics: HashSet::new(),
                disabled_topics: HashSet::new(),
                saved_settings: Default::default(),
            };
            for row in saved_settings.iter().filter(|row| row.plugin_name == name) {
                settings::load_saved(&mut plugin, row);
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
            PluginInstallEnablement::Unchanged,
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
        let decided: HashSet<String> = match self.storage.list_plugin_enablement().await {
            Ok(rows) => rows
                .into_iter()
                .filter(|row| row.topic_id.is_none())
                .map(|row| row.plugin_name)
                .collect(),
            Err(error) => {
                tracing::error!(%error, "the plugins' enablement could not be read; shipped installs are deferred");
                return Vec::new();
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
            let undecided = !decided.contains(name);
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
            let enable = if undecided {
                PluginInstallEnablement::Install
            } else {
                PluginInstallEnablement::Unchanged
            };
            match self
                .install_from(
                    &source,
                    reserved_tool_names,
                    None,
                    PluginProvenance::Shipped,
                    enable,
                )
                .await
            {
                Ok(summary) => installed_now.push(summary),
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
        match self.set_enablement_locked(name, None, true, None).await {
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
        enable: PluginInstallEnablement,
    ) -> Result<PluginSummary, PluginServiceError> {
        let committed = self
            .install_checked(
                source,
                reserved_tool_names,
                session_id,
                provenance,
                enable,
                None,
            )
            .await?;
        Ok(committed.finish().await)
    }

    // Removed revisions still count, even when there is no installed summary.
    async fn install_history(
        &self,
        name: &str,
    ) -> Result<(Vec<PluginRevisionRecord>, u32), PluginServiceError> {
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
        Ok((history, next_revision))
    }

    /// Install the package at `source` where `agreed` passes its manifest.
    /// What `agreed` sees is the manifest of the copy taken for this
    /// install, which is the one that serves, whatever the directory held
    /// before the copy or holds after it.
    async fn install_checked(
        &self,
        source: &Path,
        reserved_tool_names: &[String],
        session_id: Option<Uuid>,
        provenance: PluginProvenance,
        enable: PluginInstallEnablement,
        agreed: Option<installation::Agreement<'_>>,
    ) -> Result<CommittedInstall, PluginServiceError> {
        let path = source.to_owned();
        let package = installation::package_work(move |stopped| {
            swage_plugin::package::read_package_until(&path, stopped).map_err(package_error)
        })
        .await?;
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
        let (history, next_revision) = self.install_history(&name).await?;

        #[cfg(test)]
        crate::settings::config_write_pause::wait(source).await;
        let target = install_dir(&self.plugins_root, &name, next_revision);
        let (installed_package, package_digest, mut pending) =
            installation::package_work(move |stopped| {
                use swage_plugin::package::install_package_until;

                let copy = match install_package_until(&package, &target, stopped) {
                    Err(PackageError::AlreadyInstalled { .. }) => {
                        // Another attempt may still own the directory, even while
                        // it is cleaning up after cancellation.
                        let fresh =
                            target.with_file_name(format!("{next_revision}-{}", Uuid::new_v4()));
                        install_package_until(&package, &fresh, stopped)
                    }
                    result => result,
                }
                .map_err(package_error)?;
                // Keep cleanup with the copy, including when the caller drops
                // the job before receiving its result.
                let pending = PendingPackage(Some(copy.root.clone()));
                if copy.manifest != package.manifest {
                    return Err(PluginServiceError::Stale(
                        "The package changed during installation. Nothing was installed.".into(),
                    ));
                }
                let digest = installation::digest(&copy, stopped)?;
                Ok((copy, digest, pending))
            })
            .await?;
        let manifest = &installed_package.manifest;
        let enable = installation::effective_enablement(manifest, enable);
        if let Some(agreement) = agreed {
            agreement.check(manifest, &package_digest, &enable).await?;
        }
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
            .record_plugin_revision(
                NewPluginRevision {
                    package_digest,
                    plugin_name: name.clone(),
                    revision: next_revision,
                    version: installed_package.manifest.version.clone(),
                    description: installed_package.manifest.description.clone(),
                    manifest: manifest_json,
                    installed_from: source.display().to_string(),
                    provenance: provenance.as_str().to_owned(),
                    install_dir: installed_package.root.display().to_string(),
                },
                enable.clone(),
                session_id,
            )
            .await?;
        pending.0 = None;
        let (summary, superseded) = {
            let mut installed = self.write();
            let plugin = installed
                .entry(name.clone())
                .or_insert_with(|| InstalledPlugin {
                    judges: Default::default(),
                    active: None,
                    revisions: Vec::new(),
                    retired: Vec::new(),
                    enabled_for_install: false,
                    enabled_topics: HashSet::new(),
                    disabled_topics: HashSet::new(),
                    saved_settings: Default::default(),
                });
            match enable {
                PluginInstallEnablement::Install => plugin.apply_enablement(None, true),
                PluginInstallEnablement::Topic { topic_id } => {
                    plugin.apply_enablement(Some(topic_id), true);
                }
                PluginInstallEnablement::Unchanged => {}
            }
            plugin.revisions = history;
            for earlier in &mut plugin.revisions {
                earlier.active = false;
            }
            plugin.revisions.push(record.clone());
            plugin.judges = Default::default();
            let superseded = plugin.active.replace(ActivePlugin {
                record,
                manifest: installed_package.manifest.clone(),
                execution: Ok(execution),
            });
            plugin.retired.retain(|retired| retired.upgrade().is_some());
            if let Some(Ok(execution)) = superseded.as_ref().map(|active| &active.execution) {
                plugin.retired.push(execution.downgrade());
            }
            plugin.publish_settings();
            (plugin.summary(), superseded)
        };
        let retirement = match superseded {
            Some(ActivePlugin {
                execution: Ok(Execution::Process(earlier)),
                ..
            }) => Some(self.retiring_processes.spawn(async move {
                earlier.stop_all(PluginProcessStopReason::Superseded).await;
            })),
            _ => None,
        };
        Ok(CommittedInstall {
            summary,
            retirement,
        })
    }

    /// Hold up every install, removal and change of grants, as one under way
    /// does, until the guard is dropped.
    pub(crate) async fn hold_installs(&self) -> tokio::sync::OwnedMutexGuard<()> {
        Arc::clone(&self.install_lock).lock_owned().await
    }

    /// Archive an operator-installed package and stop all its executions,
    /// recorded as `caller`'s change. A shipped name may be part of the
    /// gateway's default turn graph.
    ///
    /// A caller that stops waiting while another install or removal is under
    /// way leaves the package as it is. Once the removal begins it finishes
    /// without its caller, since the package's execution is still to be
    /// stopped after the removal is recorded.
    pub async fn remove(
        self: &Arc<Self>,
        name: &str,
        caller: crate::config_change::ConfigChangeCaller<'_>,
    ) -> Result<(), PluginServiceError> {
        let installing = Arc::clone(&self.install_lock).lock_owned().await;
        let plugins = Arc::clone(self);
        let name = name.to_owned();
        let caller = crate::config_change::HeldConfigChangeCaller::from(caller);
        tokio::spawn(async move {
            let _installing = installing;
            plugins.remove_locked(&name, caller.caller()).await
        })
        .await
        .map_err(|error| {
            PluginServiceError::Storage(StorageError::QueryFailed(format!(
                "the removal stopped before it finished: {error}"
            )))
        })?
    }

    async fn remove_locked(
        &self,
        name: &str,
        caller: crate::config_change::ConfigChangeCaller<'_>,
    ) -> Result<(), PluginServiceError> {
        let revision = {
            let installed = self.read();
            let plugin = installed
                .get(name)
                .ok_or_else(|| PluginServiceError::NotFound(name.to_owned()))?;
            if plugin
                .revisions
                .iter()
                .any(|record| record.provenance == PluginProvenance::Shipped.as_str())
            {
                return Err(PluginServiceError::Refused(format!(
                    "Plugin '{name}' is shipped with the gateway and cannot be removed."
                )));
            }
            plugin
                .revisions
                .last()
                .expect("installed plugins have saved revisions")
                .revision
        };

        // Settings may contain material that a file-backed secret acquired
        // after those settings were saved. Refresh the audit masking values.
        let manager = crate::secret::SecretManager::new(Arc::clone(&self.storage));
        crate::turn::registered_secret_values(&manager).await?;
        let (source, session_id) = caller.audit_fields();
        self.storage
            .remove_plugin(name, revision, source, session_id)
            .await?;
        let removed = {
            let mut installed = self.write();
            let removed = installed.remove(name).expect("the install lock is held");
            removed.judges.retain(|_| false);
            removed
        };
        if let Some(Ok(execution)) = removed.active.map(|active| active.execution) {
            execution.stop_for_removal().await;
        }
        for execution in removed.retired.iter().filter_map(RetiredExecution::upgrade) {
            execution.stop_for_removal().await;
        }
        Ok(())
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
        let _installing = self.install_lock.lock().await;
        self.set_enablement_locked(name, topic_id, enabled, session_id)
            .await
    }

    async fn set_enablement_locked(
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
            .set_plugin_enablement(name, topic_id, enabled, session_id)
            .await?;
        let summary = {
            let mut installed = self.write();
            let plugin = installed
                .get_mut(name)
                .ok_or_else(|| PluginServiceError::NotFound(name.to_owned()))?;
            plugin.apply_enablement(topic_id, enabled);
            plugin.judges.retain(|topic| plugin.enabled_for(topic));
            plugin.summary()
        };
        self.with_secret_grants(summary).await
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
        self.list_installed().await
    }

    async fn list_installed(&self) -> Result<PluginListResponse, PluginServiceError> {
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
        Ok(PluginListResponse {
            plugins,
            provider_calls: Default::default(),
        })
    }

    pub(crate) fn summary(&self, name: &str) -> Option<PluginSummary> {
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
            .is_some_and(|active| active.execution.is_ok() && active.provides_slot(slot))
    }

    /// How `plugin` runs when installed, serving and enabled for the
    /// given topic or installation scope.
    /// Enablement is the person's one switch for a plugin: off, it serves
    /// nothing there — no tool, no slot, no hook.
    pub fn execution_of(&self, plugin: &str, topic_id: Option<Uuid>) -> Option<(u32, Execution)> {
        let installed = self.read();
        let plugin = installed.get(plugin)?;
        let (active, execution) = plugin.eligible_execution(topic_id)?;
        Some((active.record.revision, execution.clone()))
    }

    /// Whether `plugin` is installed and switched off for a session in
    /// `topic_id` (none: the installation scope). A plugin that is on but not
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

    fn read(&self) -> std::sync::RwLockReadGuard<'_, BTreeMap<String, InstalledPlugin>> {
        self.installed
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The installed set to change. Taking it moves the generation: a
    /// reader of the new generation waits on this guard, so it sees the
    /// change.
    fn write(&self) -> std::sync::RwLockWriteGuard<'_, BTreeMap<String, InstalledPlugin>> {
        let guard = self
            .installed
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.generation
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        guard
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
    detail: serde_json::Value,
) {
    let event = termination_event(session_id, plugin, serving, reason, detail);
    if let Err(error) = storage.create_audit_event(event).await {
        tracing::warn!(plugin, %error, "plugin termination could not be recorded");
    }
}

/// The record of a plugin's isolate terminated while serving `serving`, for
/// a caller that writes it with the records it belongs beside.
pub(crate) fn termination_event(
    session_id: Option<Uuid>,
    plugin: &str,
    serving: &str,
    reason: &str,
    mut detail: serde_json::Value,
) -> NewAuditEvent {
    detail["reason"] = serde_json::Value::from(reason);
    detail["serving"] = serde_json::Value::from(serving);
    NewAuditEvent {
        id: Uuid::new_v4().to_string(),
        session_id,
        entity_kind: "plugin".to_owned(),
        entity_id: plugin.to_owned(),
        event_kind: "plugin_terminated".to_owned(),
        summary: format!("Plugin {plugin} was terminated serving {serving}: {reason}"),
        metadata: detail,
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
        use crate::config_change::ConfigChangeCaller;
        use swage_protocol::client::plugin::{
            PluginSettingValue as Value, PluginSettingsEdit::Set,
            SavePluginSettingsSection as Values,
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
            .settings_section_values("tuned", "main", None)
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
                None,
                &swage_config::ResolvedConfig::default(),
                &Default::default(),
                Values {
                    baseline: None,
                    revision: 1,
                    values: Set(values(Value::Integer(3), Value::Boolean(true))),
                    store_as_sent: Vec::new(),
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
                None,
                &swage_config::ResolvedConfig::default(),
                &Default::default(),
                Values {
                    baseline: None,
                    revision: 1,
                    values: Set(BTreeMap::from([("loud".to_owned(), Value::Boolean(true))])),
                    store_as_sent: Vec::new(),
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
                    None,
                    &swage_config::ResolvedConfig::default(),
                    &Default::default(),
                    Values {
                        baseline: None,
                        revision: 2,
                        values: Set(values(Value::Text("b.md".into()), Value::Boolean(true))),
                        store_as_sent: Vec::new(),
                    },
                    ConfigChangeCaller::OPERATOR_HTTP,
                )
                .await,
            Err(PluginServiceError::Stale(_))
        ));
        assert!(matches!(
            service
                .settings_section_values("tuned", "other", None)
                .await,
            Err(PluginServiceError::Refused(_))
        ));

        let session = session_in_a_topic(&storage).await;
        let context = swage_tool::context::MockToolContext::new("gateway", session.to_string());
        service
            .save_settings_section(
                "tuned",
                "main",
                None,
                &swage_config::ResolvedConfig::default(),
                &Default::default(),
                Values {
                    baseline: None,
                    revision: 1,
                    values: Set(values(Value::Text("b.md".into()), Value::Boolean(true))),
                    store_as_sent: Vec::new(),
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

        // Another page still shows a.md and false. Editing only the
        // path must leave loud on, in storage as well as the response.
        let merged = service
            .save_settings_section(
                "tuned",
                "main",
                None,
                &swage_config::ResolvedConfig::default(),
                &Default::default(),
                Values {
                    baseline: Some(read),
                    revision: 1,
                    values: Set(BTreeMap::from([(
                        "path".into(),
                        Value::Text("c.md".into()),
                    )])),
                    store_as_sent: Vec::new(),
                },
                ConfigChangeCaller::OPERATOR_HTTP,
            )
            .await
            .unwrap();
        assert_eq!(
            merged.values,
            values(Value::Text("c.md".into()), Value::Boolean(true))
        );
        assert_eq!(
            service
                .settings_section_values("tuned", "main", None)
                .await
                .unwrap(),
            merged
        );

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
            .settings_section_values("tuned", "main", None)
            .await
            .unwrap();
        assert_eq!(read.revision, 2);
        assert_eq!(read.values["path"], Value::Text("c.md".into()));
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
                PluginInstallEnablement::Unchanged,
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
        let listed = crate::handlers::plugins::list_plugins(
            axum::extract::Query(Default::default()),
            axum::extract::State(state.clone()),
        )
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
            service
                .settings_section_values("echo", "settings", None)
                .await,
            Err(PluginServiceError::Stale(_))
        ));
        assert!(matches!(
            service
                .save_settings_section(
                    "echo",
                    "settings",
                    None,
                    &swage_config::ResolvedConfig::default(),
                    &Default::default(),
                    swage_protocol::client::plugin::SavePluginSettingsSection {
                        baseline: None,
                        revision: 1,
                        values: swage_protocol::client::plugin::PluginSettingsEdit::Set(
                            BTreeMap::new()
                        ),
                        store_as_sent: Vec::new(),
                    },
                    crate::config_change::ConfigChangeCaller::OPERATOR_HTTP,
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
                    },
                    crate::config_change::ConfigChangeCaller::OPERATOR_HTTP,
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
    /// built-in: `browser_act` is offered to no install here.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_package_taking_a_built_in_name_this_host_does_not_register_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("src");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::write(
            source.join("plugin.toml"),
            MANIFEST.replace(
                "name = \"echo\"\n        description = \"Echo the",
                "name = \"browser_act\"\n        description = \"Echo the",
            ),
        )
        .unwrap();
        std::fs::write(
            source.join("plugin.js"),
            r#"swage.provide.tool("browser_act", (p) => p);"#,
        )
        .unwrap();
        let (service, _storage) = service(dir.path());
        let error = service
            .install(&source, &[], None)
            .await
            .expect_err("refused");
        assert!(
            matches!(&error, PluginServiceError::Refused(message) if message.contains("'browser_act'") && message.contains("built-in")),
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
        let create_topic = |name: &str| {
            TopicStore::create(
                storage.as_ref(),
                swage_storage::NewTopic {
                    name: name.to_owned(),
                    slug: name.into(),
                },
            )
        };
        let topic = create_topic("active").await.unwrap().id;
        let other = create_topic("other").await.unwrap().id;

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
    async fn settings_remembers_tool_names_when_a_plugin_cannot_serve() {
        use swage_protocol::client::settings_choices::SettingsCatalogue;
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("src");
        write_package(&source, r#"swage.provide.tool("echo", (p) => p);"#);
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let state = crate::state::AppState::new_with_config_root(
            storage.clone(),
            storage,
            Arc::new(crate::test_support::MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            dir.path().to_path_buf(),
        );
        let plugins = &state.plugins;
        plugins.install(&source, &[], None).await.unwrap();
        for enabled in [true, false] {
            plugins
                .set_enablement("echo", None, enabled, None)
                .await
                .unwrap();
            let choices = crate::settings::choices::read(&state).await.unwrap();
            assert!(choices.offers(SettingsCatalogue::Tool, "echo"));
            assert!(choices.unavailable_tool_names.is_none());
        }
        std::fs::remove_dir_all(dir.path().join("plugins/echo/1")).unwrap();
        plugins.load().await.unwrap();
        let choices = crate::settings::choices::read(&state).await.unwrap();
        assert!(!choices.offers(SettingsCatalogue::Tool, "echo"));
        assert_eq!(choices.unavailable_tool_names, Some(vec!["echo".into()]));

        plugins
            .remove(
                "echo",
                crate::config_change::ConfigChangeCaller::OPERATOR_HTTP,
            )
            .await
            .unwrap();
        let removed = crate::settings::choices::read(&state).await.unwrap();
        assert!(!removed.offers(SettingsCatalogue::Tool, "echo"));
        assert_eq!(removed.unavailable_tool_names, Some(vec!["echo".into()]));

        plugins.install(&source, &[], None).await.unwrap();
        let restored = crate::settings::choices::read(&state).await.unwrap();
        assert!(restored.offers(SettingsCatalogue::Tool, "echo"));
        assert!(restored.unavailable_tool_names.is_none());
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
mod kept_process_tests;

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

    pub(super) fn write_package(root: &Path) {
        std::fs::create_dir_all(root).unwrap();
        std::fs::write(root.join("plugin.toml"), MANIFEST).unwrap();
        let script = root.join("counter.py");
        std::fs::write(&script, PROCESS).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn process_strategy(
        state: &AppState,
        storage: &Arc<SqliteStorage>,
    ) -> GatewayExecutionStrategy {
        let (ws_tx, _ws_rx) = tokio::sync::mpsc::unbounded_channel();
        GatewayExecutionStrategy::new(
            None,
            ws_tx,
            None,
            Arc::new(crate::secret::SecretManager::new(
                Arc::clone(storage) as Arc<dyn Storage>
            )),
            Arc::clone(storage) as Arc<dyn Storage>,
            Some(state.clone()),
        )
        .with_process_placement(Arc::new(process::ProcessPlacement::plain()))
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn cancelling_a_reinstall_while_the_earlier_process_stops_still_reaps_it() {
        use std::time::Duration;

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
        let stopping = dir.path().join("stopping");
        let release = dir.path().join("release");
        write_package(&source);
        let script = PROCESS.replace("        sys.exit(0)", &format!(
            "        import time\n        open({:?}, 'w').close()\n        while not os.path.exists({:?}):\n            time.sleep(0.01)\n        sys.exit(0)",
            stopping.to_str().unwrap(), release.to_str().unwrap(),
        ));
        std::fs::write(source.join("counter.py"), script).unwrap();
        state.plugins.install(&source, &[], None).await.unwrap();
        let earlier = state.plugins.process_plugins().pop().unwrap();
        let tool = state.plugins.tools().pop().unwrap();
        let topic = storage.general_scope().await.unwrap();
        let session = storage
            .create_session(swage_storage::fixtures::new_session(topic.id))
            .await
            .unwrap()
            .id;
        let mut ctx = MockToolContext::new("agent-a", session.to_string());
        ctx.call_id = Some("call-count".into());
        let result = process_strategy(&state, &storage)
            .execute(tool.as_ref(), "count", &serde_json::json!({}), &ctx)
            .await
            .unwrap();
        let mut changes = state.broadcast.subscribe();
        let installing = state.clone();
        let reinstall = tokio::spawn(async move {
            installation::install_as_shown(
                &installing,
                &source,
                PluginInstallEnablement::Unchanged,
                None,
            )
            .await
        });
        tokio::time::timeout(crate::test_support::HANG_BOUND, async {
            while !stopping.exists() {
                assert!(
                    !reinstall.is_finished() || stopping.exists(),
                    "the replacement must reach the earlier child"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the earlier process receives Stop");
        assert_eq!(state.plugins.summary("counter").unwrap().revision, 2);
        reinstall.abort();
        // The host kills a process that has not gone five seconds after its
        // Stop, so a test held up that long finds the reinstall finished. The
        // earlier process is reaped and recorded either way.
        match reinstall.await {
            Err(error) => assert!(error.is_cancelled(), "{error}"),
            Ok(finished) => drop(finished.expect("the reinstall finishes")),
        }
        std::fs::write(&release, "").unwrap();
        assert!(
            matches!(
                changes.try_recv(),
                Ok(swage_protocol::client::websocket::ServerEvent::SettingsChanged)
            ),
            "open Settings pages must learn of the committed revision"
        );

        let retired = tokio::time::timeout(crate::test_support::HANG_BOUND, async {
            loop {
                if storage
                    .list_audit_events()
                    .await
                    .unwrap()
                    .iter()
                    .any(|event| {
                        event.event_kind == "plugin_process_stopped"
                            && event.session_id == Some(session)
                            && event.metadata["reason"] == "superseded"
                    })
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        if retired.is_err() {
            earlier
                .stop_all(PluginProcessStopReason::GatewayStopping)
                .await;
        }
        retired.expect("the disconnected reinstall still settles the earlier stop");
        assert!(earlier.serving_sessions().is_empty());
        #[cfg(target_os = "linux")]
        assert!(!Path::new("/proc").join(result["pid"].to_string()).exists());
        #[cfg(not(target_os = "linux"))]
        let _ = result;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_process_plugin_stops_on_session_close_and_package_removal() {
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
        let strategy = process_strategy(&state, &storage);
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
        let removed = crate::handlers::plugins::remove_plugin(
            axum::extract::State(state.clone()),
            crate::config_change::RouteCaller::default(),
            crate::error::Path("counter".into()),
        )
        .await
        .unwrap();
        assert_eq!(removed, axum::http::StatusCode::NO_CONTENT);
        assert!(state.plugins.summary("counter").is_none());
        #[cfg(target_os = "linux")]
        assert!(!Path::new("/proc").join(other["pid"].to_string()).exists());
        assert!(
            strategy
                .execute(
                    count.as_ref(),
                    "count",
                    &serde_json::json!({}),
                    &call(session_b)
                )
                .await
                .is_err(),
            "a tool reference held before removal cannot start the process again"
        );

        state.plugins.observer.flush().await;
        for (session, reason) in [(session_a, "session_closed"), (session_b, "removed")] {
            let events = storage.list_audit_events_by_session(session).await.unwrap();
            assert!(
                events
                    .iter()
                    .any(|event| event.event_kind == "plugin_process_started")
            );
            assert!(events.iter().any(|event| {
                event.event_kind == "plugin_process_stopped" && event.metadata["reason"] == reason
            }));
        }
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
