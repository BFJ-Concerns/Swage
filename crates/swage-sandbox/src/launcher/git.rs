//! The Git listener belongs to the placement whose control stream carries it.

use std::io;
use std::sync::Arc;
use uuid::Uuid;

use swage_protocol::sandbox::worker::PrivateBridge;
use tokio::net::{UnixListener, UnixStream};

use super::{ToolPlacement, descriptor, require_supervisor};
use crate::private_bridge::take_listener;

impl ToolPlacement {
    /// Called at the Git entry in WorkerStartup.bridges, after the call
    /// listener. The acquire deadline covers the complete descriptor sequence.
    pub(super) async fn receive_git_listener(
        &self,
        supervisor: &UnixStream,
    ) -> io::Result<UnixListener> {
        require_supervisor(supervisor)?;
        take_listener(
            descriptor::receive(supervisor).await?,
            &self.directory(),
            PrivateBridge::Git,
        )
    }
}

/// The gateway starts its broker only after the supervisor has identified and
/// handed over this lease's listener. Its owner lives with the call transport.
pub type GitBridge = Arc<dyn Fn(Uuid, u32, UnixListener) -> io::Result<GitService> + Send + Sync>;
pub type GitService = Box<dyn Send + Sync>;
