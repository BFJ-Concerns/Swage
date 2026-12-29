//! One gateway slot publishes the Chromium host used by new turns. Each host
//! owns its process keeper, session pages and their navigation watches.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::time::Duration;

use swage_config::model::ExperimentationConfig;
use swage_config::{BrowserScreenshotPolicy, BrowserToolConfig, ResolvedConfig};
use swage_core::ToolError;
use swage_protocol::plugin::PluginProcessStopReason;
use tokio::sync::Mutex;
use uuid::Uuid;

use super::{BrowserHost, OwnPort, render::SnapshotPriority};

const SNAPSHOT_PRIORITY_LOCATION: &str = "browser.snapshot_priority";
const SNAPSHOT_PRIORITIES: &[(&str, SnapshotPriority)] = &[
    ("page-outline", SnapshotPriority::PageOutline),
    ("interactive", SnapshotPriority::Interactive),
];

/// Install settings that determine which process and keeper own the profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowserConfig {
    pub binary_path: Option<String>,
    pub profile_root: PathBuf,
    pub process_idle: Duration,
}

impl BrowserConfig {
    pub fn from_tool_config(config: &BrowserToolConfig, config_root: &Path) -> Self {
        Self {
            binary_path: config.binary_path.clone(),
            profile_root: config_root.join("browser").join("profiles"),
            process_idle: Duration::from_secs(config.process_idle_secs),
        }
    }
}

/// Startup, accepted install saves, turn admission and the idle sweep share
/// this slot. Rebuilding a tool dispatcher does not replace it.
pub(crate) struct BrowserRuntime {
    current: Mutex<Option<Arc<BrowserHost>>>,
    // A close may outlive the browser it began on, including across a
    // settings change. Only the handler settling the answer holds it open.
    closing: std::sync::Mutex<Vec<Weak<Uuid>>>,
    storage: Arc<dyn swage_storage::Storage>,
    own_port: OwnPort,
}

impl BrowserRuntime {
    pub fn new(launch: BrowserConfig, storage: Arc<dyn swage_storage::Storage>) -> Self {
        let own_port = OwnPort::default();
        Self {
            closing: Default::default(),
            current: Mutex::new(Some(BrowserHost::for_gateway(
                launch,
                storage.registered_secret_values(),
                own_port.clone(),
            ))),
            storage,
            own_port,
        }
    }

    /// Keep this page out of missing-page expiry until its answer is settled.
    #[must_use]
    pub(crate) fn settling_page(&self, id: Uuid) -> Arc<Uuid> {
        let page = Arc::new(id);
        let mut closing = self.closing.lock().unwrap_or_else(|e| e.into_inner());
        closing.retain(|entry| entry.strong_count() > 0);
        closing.push(Arc::downgrade(&page));
        page
    }

    pub(crate) fn is_settling(&self, id: Uuid) -> bool {
        self.closing
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter_map(Weak::upgrade)
            .any(|page| *page == id)
    }

    /// The gateway serves `port`: every browser this slot publishes refuses
    /// it. Called before the first request is served, so before any browser
    /// starts.
    pub fn gateway_serves(&self, port: u16) {
        self.own_port.serve(port);
    }

    /// The save owner completes retirement before publishing the new runtime
    /// configuration. Closing the keeper cancels reservations and reaps Chromium
    /// before another process can open its profile. The next navigation starts it.
    pub async fn apply_launch(&self, launch: BrowserConfig) {
        let mut current = self.current.lock().await;
        if let Some(host) = current.as_ref()
            && host.config != launch
        {
            // Hold the page owner's lifecycle lock until the old keeper is
            // closed. Even a turn still holding this host cannot reserve a
            // replacement process. Its queued and active calls see process.closed.
            let mut state = host.lifecycle.lock().await;
            state.sessions = Default::default();
            state
                .processes
                .stop_all(PluginProcessStopReason::Superseded)
                .await;
            drop(state);
            *current = Some(BrowserHost::for_gateway(
                launch,
                self.storage.registered_secret_values(),
                self.own_port.clone(),
            ));
        }
    }

    /// Bind once when admitting a turn, from the same configuration snapshot
    /// as its other tools, under the gateway's runtime publication boundary.
    /// Every browser action and its audit capture use it.
    pub async fn for_turn(
        &self,
        session_id: String,
        resolved: &ResolvedConfig,
    ) -> Result<BrowserTurn, ToolError> {
        let host = self
            .current
            .lock()
            .await
            .clone()
            .ok_or_else(|| ToolError::ExecutionFailed {
                name: "browser".into(),
                message: "the gateway is stopping".into(),
            })?;
        let mut turn = BrowserTurn::new(host, session_id, &resolved.runtime.tools.browser);
        turn.snapshot_experiment = Some(Arc::new(SnapshotExperiment {
            storage: Arc::clone(&self.storage),
            config: resolved.experimentation.clone(),
        }));
        Ok(turn)
    }

    pub async fn host(&self) -> Option<Arc<BrowserHost>> {
        self.current.lock().await.clone()
    }

    pub async fn sweep_idle(&self) {
        if let Some(host) = self.current.lock().await.clone() {
            host.sweep_idle().await;
        }
    }

    pub async fn shutdown(&self) {
        let mut current = self.current.lock().await;
        if let Some(host) = current.take() {
            host.shutdown().await;
        }
    }
}

/// Actions reserve this session's page on this host. Under the reservation,
/// the page takes its idle lifetime from the turn and its watch checks hops
/// against the same allowed hosts as direct navigation. A changed allow-list
/// invalidates cached site decisions before the next action uses the page.
/// Snapshot rendering and its DOM fallback share the turn's byte limit.
#[derive(Clone)]
pub struct BrowserTurn {
    pub(super) host: Arc<BrowserHost>,
    pub(super) session_id: String,
    pub(super) page_idle: Duration,
    pub(super) max_snapshot_bytes: usize,
    screenshots: BrowserScreenshotPolicy,
    pub(super) allow_hosts: Vec<String>,
    snapshot_experiment: Option<Arc<SnapshotExperiment>>,
    turn_id: Option<uuid::Uuid>,
}

impl BrowserTurn {
    pub fn new(host: Arc<BrowserHost>, session_id: String, resolved: &BrowserToolConfig) -> Self {
        Self {
            host,
            session_id,
            page_idle: Duration::from_secs(resolved.page_idle_secs),
            max_snapshot_bytes: resolved.max_snapshot_bytes,
            screenshots: resolved.screenshots.clone(),
            allow_hosts: resolved.allow_hosts.clone(),
            snapshot_experiment: None,
            turn_id: None,
        }
    }

    /// Open without a question only the sites `resolved` lists, which the
    /// limits a turn's work came with can make fewer than it was made with.
    pub(crate) fn listing_the_sites_of(mut self, resolved: &ResolvedConfig) -> Self {
        self.allow_hosts
            .clone_from(&resolved.runtime.tools.browser.allow_hosts);
        self
    }

    pub(crate) fn for_call(
        &self,
        session_id: &str,
        turn_id: Option<uuid::Uuid>,
    ) -> std::borrow::Cow<'_, Self> {
        if !self.session_id.is_empty() && self.turn_id == turn_id {
            return std::borrow::Cow::Borrowed(self);
        }
        let mut turn = self.clone();
        if turn.session_id.is_empty() {
            turn.session_id = session_id.to_owned();
        }
        turn.turn_id = turn_id;
        std::borrow::Cow::Owned(turn)
    }

    pub(super) async fn snapshot_priority(&self) -> Result<SnapshotPriority, ToolError> {
        let (Some(experiment), Ok(session_id)) =
            (&self.snapshot_experiment, self.session_id.parse())
        else {
            return Ok(SnapshotPriority::default());
        };
        experiment.select(session_id, self.turn_id).await
    }

    pub(super) fn screenshots_enabled(&self) -> bool {
        self.screenshots != BrowserScreenshotPolicy::Off
    }

    pub async fn screenshot_after_action(&self) -> Result<Option<Vec<u8>>, ToolError> {
        if !self.screenshots_enabled() {
            return Ok(None);
        }
        self.capture_screenshot().await
    }
}

struct SnapshotExperiment {
    storage: Arc<dyn swage_storage::Storage>,
    config: ExperimentationConfig,
}

impl SnapshotExperiment {
    async fn select(
        &self,
        session_id: uuid::Uuid,
        turn_id: Option<uuid::Uuid>,
    ) -> Result<SnapshotPriority, ToolError> {
        let (default_id, default) = SNAPSHOT_PRIORITIES[0];
        // Include the comparison policy only when the operator configures this
        // location. Ordinary browsing serves the page outline.
        let registered: Vec<_> = crate::experimentation::only_once_configured(
            &self.config,
            SNAPSHOT_PRIORITY_LOCATION,
            SNAPSHOT_PRIORITIES,
        )
        .iter()
        .map(|(id, _)| *id)
        .collect();
        let decision = crate::experimentation::select_stored_session_variant(
            self.storage.as_ref(),
            &self.config,
            SNAPSHOT_PRIORITY_LOCATION,
            &registered,
            default_id,
            session_id,
            turn_id,
        )
        .await
        .map_err(|error| {
            tracing::error!(%error, "invalid browser snapshot experiment");
            ToolError::ExecutionFailed {
                name: "browser_snapshot".into(),
                message: "the browser snapshot settings are invalid".into(),
            }
        })?;
        Ok(SNAPSHOT_PRIORITIES
            .iter()
            .find(|(id, _)| *id == decision.variant)
            .map_or(default, |(_, priority)| *priority))
    }
}
