//! Startup data for one supervisor-leased worker.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::placement::{PlacementGrant, PlacementWorker};
use crate::client::settings::ToolConfig;

/// Settings copied from the resolved turn before acquiring its worker.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkerSettings {
    pub shell_timeout_secs: u64,
    pub max_output_bytes: usize,
    /// A location already projected writable for this turn's output artefacts.
    /// Naming it here confers no filesystem access.
    pub tool_output_directory: Option<PathBuf>,
}

impl WorkerSettings {
    pub fn from_turn(tools: &ToolConfig, tool_output_directory: Option<PathBuf>) -> Self {
        Self {
            shell_timeout_secs: tools.shell_timeout_secs,
            max_output_bytes: tools.max_output_bytes,
            tool_output_directory,
        }
    }
}

/// The worker reads this record before constructing its tools or sending Ready.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkerStartup {
    pub program: PlacementWorker,
    pub settings: WorkerSettings,
    /// The absolute workspace path used to resolve native file requests.
    pub working_directory: PathBuf,
    /// The locations projected at their absolute paths in the worker view.
    pub grants: Vec<PlacementGrant>,
    /// Descriptor order after the call listener on the placement connection.
    pub bridges: BTreeSet<PrivateBridge>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git: Option<super::git::WorkerGitConfig>,
}

impl WorkerStartup {
    pub const PATH: &'static str = "/run/swage/startup.json";
    pub const CALL_SOCKET: &'static str = "/run/swage/worker.sock";
    pub const PLUGIN_DIRECTORY: &'static str = "/run/swage/plugin";
}

/// A service exposed at a fixed socket in this placement only.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum PrivateBridge {
    EgressProxy,
    Git,
}

impl PrivateBridge {
    /// The supervisor binds this name in its private placement directory.
    pub fn socket_name(self) -> &'static str {
        match self {
            Self::EgressProxy => "egress.sock",
            Self::Git => super::git::SOCKET_NAME,
        }
    }

    pub fn worker_path(self) -> PathBuf {
        Path::new("/run/swage").join(self.socket_name())
    }
}
