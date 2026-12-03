//! One gateway slot publishes the Chromium host used by new turns. Each host
//! owns its process keeper, session pages and their navigation watches.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use swage_config::{BrowserScreenshotPolicy, BrowserToolConfig};
use swage_core::ToolError;
use swage_protocol::plugin::PluginProcessStopReason;
use tokio::sync::Mutex;

use super::BrowserHost;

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
}

impl BrowserRuntime {
    pub fn new(launch: BrowserConfig) -> Self {
        Self::with_operator_policy(launch, None)
    }

    pub fn with_operator_policy(
        launch: BrowserConfig,
        policy: Option<Arc<crate::operator_policy::OperatorPolicy>>,
    ) -> Self {
        Self {
            current: Mutex::new(Some(BrowserHost::with_operator_policy(launch, policy))),
        }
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
            *current = Some(BrowserHost::with_operator_policy(
                launch,
                host.policy.clone(),
            ));
        }
    }

    /// Bind once when admitting a turn, from the same configuration snapshot
    /// as its other tools, under the gateway's runtime publication boundary.
    /// Every browser action and its audit capture use it.
    pub async fn for_turn(
        &self,
        session_id: String,
        resolved: &BrowserToolConfig,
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
        Ok(BrowserTurn::new(host, session_id, resolved))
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
        }
    }

    pub(crate) fn for_session(&self, session_id: &str) -> std::borrow::Cow<'_, Self> {
        if self.session_id.is_empty() {
            let mut turn = self.clone();
            turn.session_id = session_id.to_owned();
            std::borrow::Cow::Owned(turn)
        } else {
            std::borrow::Cow::Borrowed(self)
        }
    }

    pub async fn screenshot_after_action(
        &self,
        tool_name: &str,
    ) -> Result<Option<Vec<u8>>, ToolError> {
        if self.screenshots == BrowserScreenshotPolicy::Off {
            return Ok(None);
        }
        self.capture_screenshot(tool_name).await
    }
}
