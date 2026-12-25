//! Bubblewrap-based sandbox implementation for Linux.
//!
//! Namespace isolation via `bwrap`, with configurable mounts and
//! die-with-parent for automatic child cleanup.

mod command;
mod sandbox;

pub(crate) use command::OWN_FILESYSTEMS;
pub use command::{
    ShownSocket, build_bwrap_command_for, find_bwrap, policy_command, probe_host, reopened_sockets,
};
pub use sandbox::BubblewrapSandbox;
