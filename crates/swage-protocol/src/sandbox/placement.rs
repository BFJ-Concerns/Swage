//! One placement per authenticated gateway connection to the installation's
//! private placement socket. The supervisor authenticates the serving gateway
//! generation before reading a request. The gateway verifies the root peer.
//!
//! Each side sends one JSON frame prefixed by its byte length (big-endian
//! u32, at most 64 KiB). Read exactly that length: the next byte after
//! `Placed` carries the call listener via SCM_RIGHTS. One listening descriptor
//! follows for each private bridge in the worker startup record, in order,
//! each on its own SCM_RIGHTS byte. A Codex executor also receives a relay
//! listener on its App Server’s private loopback after those descriptors.
//! The gateway sends no more bytes. For a managed process the supervisor
//! ends its half with a single
//! JSON ProcessExit document (at most MAX_FRAME_BYTES, terminated by EOF)
//! after the program has exited and the placement has been cleaned up.
//! EOF without that report means the outcome is unknown.
//!
//! Closing the connection releases the placement. EOF during preparation,
//! a failed handoff and explicit close take the same cleanup path. The
//! supervisor stops the worker cgroup and its helpers before releasing its
//! call socket, mounts, network and identifier. A gateway losing its lease
//! stops dispatch. A refused placement has no usable resources.

use std::collections::BTreeSet;
use std::path::PathBuf;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::worker::{PrivateBridge, WorkerSettings, WorkerStartup};
use crate::client::{question::LocationAccess, settings::SandboxNetwork};

/// Maximum payload length of either placement frame, before allocation.
pub const MAX_FRAME_BYTES: u32 = 64 * 1024;

/// A turn's effective reach. The supervisor owns the identity, exclusions,
/// worker entry points, mount destinations and network configuration.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PlacementRequest {
    pub worker: PlacementWorker,
    /// Absolute host location to present at /work. This selects a directory
    /// covered by a grant and confers no additional access to it.
    pub working_directory: PathBuf,
    pub grants: Vec<PlacementGrant>,
    /// Open provides outbound connectivity inside the private namespace.
    pub network: SandboxNetwork,
    pub settings: WorkerSettings,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git: Option<super::git::WorkerGitConfig>,
}

impl PlacementRequest {
    /// The record the supervisor installs read-only in this worker's view.
    pub fn worker_startup(&self) -> WorkerStartup {
        let mut bridges = match self.network {
            SandboxNetwork::Proxy => BTreeSet::from([PrivateBridge::EgressProxy]),
            SandboxNetwork::Open | SandboxNetwork::None => BTreeSet::new(),
        };
        if self.git.is_some() {
            bridges.insert(PrivateBridge::Git);
        }
        WorkerStartup {
            program: self.worker.clone(),
            settings: self.settings.clone(),
            working_directory: self.working_directory.clone(),
            grants: self.grants.clone(),
            bridges,
            git: self.git.clone(),
        }
    }
}

/// The program to start inside the completed worker view.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum PlacementWorker {
    /// Tool IPC, including shell and native file operations.
    Tool,
    /// Run the shipped worker.py bootstrap. Resolve the configured runtime
    /// inside the read-only installation runtime visible to the tool account.
    /// Omission selects the installation's default interpreter.
    Python { runtime: Option<PathBuf> },
    /// Use the command and arguments of this installed manifest revision.
    /// The supervisor pins the package read-only in the worker view. The
    /// name is a catalogue key and confers no right to project a host path.
    Plugin { name: String, revision: u32 },
    /// The shared service gets its trusted runtime, private state and egress
    /// from the installation. It accepts no workspace or tool grants.
    CodexAppServer,
    /// A turn's private executor. The placement identifies the live service
    /// whose namespace receives the gateway's relay listener.
    CodexExecutor { app_server: Uuid },
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PlacementGrant {
    /// Absolute path in the gateway's filesystem view. The supervisor
    /// resolves with the operator's access and holds the resulting object
    /// through classification and projection. Operator exclusions apply to
    /// every alias and take precedence over every grant.
    pub path: PathBuf,
    pub access: LocationAccess,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum PlacementReply {
    /// The supervisor generated the ID and provisioned root, net and the
    /// private call endpoint under `/run/swage-launch/<placement_id>`.
    Placed {
        placement_id: Uuid,
        tool_uid: u32,
        /// PID of the launched call peer in the gateway's PID namespace.
        /// The supervisor tracks this process through descriptor handoff.
        worker_pid: std::num::NonZeroU32,
    },
    Refused {
        reason: String,
    },
}

/// The supervisor's observation of the worker program's termination.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum ProcessExit {
    Exited { code: u8 },
    Signalled { signal: std::num::NonZeroU8 },
}
