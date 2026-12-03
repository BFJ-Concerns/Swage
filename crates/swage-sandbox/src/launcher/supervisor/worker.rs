//! The installed systemd tool worker and its call endpoint.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt, chown};
use std::path::Path;
use std::process::Stdio;

use swage_protocol::sandbox::worker::WorkerStartup;
use tokio::net::UnixListener;

use super::{PreparedPlacement, ToolPlacement};

/// Resources retained through worker shutdown. The view owns the mount and
/// network cleanup, after the worker and every child have stopped.
pub struct ToolUnit<View> {
    unit: String,
    view: Option<View>,
}

impl<View> Drop for ToolUnit<View> {
    fn drop(&mut self) {
        let stopped = std::process::Command::new("/usr/bin/systemctl")
            .args(["--system", "--quiet", "stop", &self.unit])
            .stdin(Stdio::null())
            .status()
            .is_ok_and(|status| status.success());
        if !stopped {
            tracing::error!(unit = %self.unit, "tool unit did not stop; retaining its placement");
            if let Some(view) = self.view.take() {
                std::mem::forget(view);
            }
            return;
        }
    }
}

/// Start the fixed tool IPC unit in the view the supervisor provisioned.
/// The caller moves in the cleanup guard before systemd can queue a job.
pub async fn start_tool_unit<View: Send + 'static>(
    placement: ToolPlacement,
    tool_uid: u32,
    tool_gid: u32,
    startup: WorkerStartup,
    view: View,
) -> io::Result<PreparedPlacement<ToolUnit<View>>> {
    // SAFETY: geteuid takes no arguments.
    if unsafe { libc::geteuid() } != 0 || tool_uid == 0 || tool_gid == 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "starting a placement requires a root supervisor and a non-root worker",
        ));
    }
    let directory = placement.directory();
    let dir_metadata = fs::symlink_metadata(&directory)?;
    if !dir_metadata.is_dir() || dir_metadata.uid() != 0 || dir_metadata.mode() & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the placement directory must be private to the root supervisor",
        ));
    }

    let record = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o444)
        .open(directory.join("startup.json"))?;
    serde_json::to_writer(record, &startup).map_err(io::Error::other)?;
    let listener = bind_worker_socket(&directory.join("worker.sock"), tool_uid, tool_gid)?;
    let mut bridges = BTreeMap::new();
    for bridge in startup.bridges {
        let listener =
            bind_worker_socket(&directory.join(bridge.socket_name()), tool_uid, tool_gid)?;
        bridges.insert(bridge, listener);
    }
    // The task owns cleanup until start has settled. Cancellation can drop
    // its result, but cannot send stop before the start job was submitted.
    tokio::task::spawn_blocking(move || {
        let resources = ToolUnit {
            unit: placement.relaxed_worker_unit(),
            view: Some(view),
        };
        let status = std::process::Command::new("/usr/bin/systemctl")
            .args(["--system", "--quiet", "start", &resources.unit])
            .stdin(Stdio::null())
            .status()?;
        if !status.success() {
            return Err(io::Error::other(format!(
                "could not start the tool worker ({status})"
            )));
        }

        Ok(PreparedPlacement {
            placement,
            tool_uid,
            listener,
            bridges,
            resources,
        })
    })
    .await?
}

fn bind_worker_socket(path: &Path, uid: u32, gid: u32) -> io::Result<UnixListener> {
    let listener = UnixListener::bind(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    chown(path, Some(uid), Some(gid))?;
    Ok(listener)
}
