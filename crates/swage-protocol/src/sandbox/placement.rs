//! One placement per authenticated gateway connection to the installation's
//! private placement socket. The supervisor authenticates the serving gateway
//! generation before reading a request. The gateway verifies the root peer.
//!
//! Each side sends one JSON frame prefixed by its byte length (big-endian
//! u32, at most 64 KiB). Read exactly that length: the next byte after
//! `Placed` carries the call listener via SCM_RIGHTS. One listening descriptor
//! follows for each private bridge in the worker startup record, in order,
//! each on its own SCM_RIGHTS byte. The connection then carries no messages.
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
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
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
}

impl PlacementRequest {
    /// The record the supervisor installs read-only in this worker's view.
    pub fn worker_startup(&self) -> WorkerStartup {
        let bridges = match self.network {
            SandboxNetwork::Proxy => BTreeSet::from([PrivateBridge::EgressProxy]),
            SandboxNetwork::Open | SandboxNetwork::None => BTreeSet::new(),
        };
        WorkerStartup {
            settings: self.settings.clone(),
            bridges,
        }
    }
}

/// The call transport and installed entry point the supervisor prepares.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PlacementWorker {
    /// Tool IPC, including shell and native file operations.
    Tool,
    Python,
    Plugin,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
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
    },
    Refused {
        reason: String,
    },
}
