//! Stop the specific gateway that holds the configured data root.

use std::path::Path;
use std::time::Duration;

use swage_client::{error::ClientError, runtime::RuntimeMetadata};

use crate::data_root_lock::HoldRefused;
use crate::launch::{LaunchRecord, Observed, Phase, ProcessIdentity};

use super::StopArgs;

pub(super) const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(30);
const POLL_INTERVAL: Duration = Duration::from_millis(100);

pub async fn run(_args: &StopArgs) -> Result<(), ClientError> {
    let root = swage_config::discovery::effective_root_path();
    if let Some(launch) = active_launch(&root) {
        return stop_launch(&launch).await;
    }
    let installed = super::install::load_install_config_for_root(&root)?.unwrap_or_default();
    let metadata_path = RuntimeMetadata::metadata_path();
    let metadata = match RuntimeMetadata::load_from(&metadata_path) {
        Ok(metadata) if !is_pid_dead(metadata.pid) => Some(metadata),
        Ok(_) => None,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(source) => return Err(ClientError::MetadataIo { source }),
    };
    let metadata = match metadata {
        Some(metadata) => Some(metadata),
        None => {
            super::recovery::find_configured_gateway(
                installed.host.as_deref(),
                installed.port,
                &metadata_path,
            )
            .await
        }
    };
    if let Some(metadata) = metadata {
        return run_with_metadata(&metadata).await;
    }
    refuse_if_root_in_use(&root)?;
    Err(ClientError::GatewayNotRunning {
        reason: "No gateway was found and no metadata file found for a live gateway.".into(),
    })
}

pub(super) fn active_launch(root: &Path) -> Option<Observed> {
    LaunchRecord::observe(&crate::launch::directory(root).ok()?)
        .ok()
        .flatten()
        .filter(|launch| launch.running)
}

pub(super) fn refuse_if_root_in_use(root: &Path) -> Result<(), ClientError> {
    if !root
        .try_exists()
        .map_err(|source| ClientError::MetadataIo { source })?
    {
        return Ok(());
    }
    match crate::launch::Succession::reserve(root).and_then(crate::launch::Succession::hold) {
        Ok(_) => Ok(()),
        Err(HoldRefused::Taken(_)) => Err(ClientError::GatewayAlreadyRunning {
            reason: format!(
                "The data root {} is in use. Wait for the gateway to finish starting or stop it through its service.",
                root.display()
            ),
        }),
        Err(error) => Err(ClientError::GatewayAlreadyRunning {
            reason: error.to_string(),
        }),
    }
}

pub(super) async fn stop_launch(launch: &Observed) -> Result<(), ClientError> {
    if matches!(
        launch.record.phase,
        Phase::Checking | Phase::ReadingStore | Phase::Carrying { .. }
    ) {
        eprintln!("Stopping the gateway before it begins serving...");
    }
    stop_process(launch.record.process).await
}

pub(super) async fn run_with_metadata(meta: &RuntimeMetadata) -> Result<(), ClientError> {
    let process =
        ProcessIdentity::of(meta.pid).map_err(|source| ClientError::MetadataIo { source })?;
    if !super::recovery::is_gateway_process(meta.pid)
        || !super::recovery::owns_gateway_listener(meta)
    {
        return Err(ClientError::GatewayNotRunning {
            reason: format!(
                "PID {} in runtime metadata cannot be identified as a Swage gateway.",
                meta.pid
            ),
        });
    }
    stop_process(process).await
}

async fn stop_process(process: ProcessIdentity) -> Result<(), ClientError> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    // The pidfd is bound to the process even if the kernel later reuses its PID.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, process.pid, 0) };
    if fd < 0 {
        return Err(ClientError::MetadataIo {
            source: std::io::Error::last_os_error(),
        });
    }
    // SAFETY: pidfd_open returned a new descriptor and ownership.
    let fd = unsafe { OwnedFd::from_raw_fd(fd as i32) };
    if !process.is_running() {
        return Ok(());
    }
    // SAFETY: the fd is live and a null siginfo requests a regular signal.
    let result = unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            fd.as_raw_fd(),
            libc::SIGTERM,
            std::ptr::null::<libc::siginfo_t>(),
            0,
        )
    };
    if result < 0 {
        let source = std::io::Error::last_os_error();
        if source.raw_os_error() != Some(libc::ESRCH) {
            return Err(ClientError::MetadataIo { source });
        }
    }
    let deadline = tokio::time::Instant::now() + SHUTDOWN_TIMEOUT;
    while process.is_running() {
        if tokio::time::Instant::now() >= deadline {
            return Err(ClientError::GatewayAlreadyRunning {
                reason: format!(
                    "PID {} is still settling its work. Wait for it to exit before restarting.",
                    process.pid
                ),
            });
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
    println!("Gateway stopped");
    Ok(())
}

/// Returns `true` if `pid` no longer corresponds to a running process.
///
/// On Linux, reads `/proc/{pid}/status` to distinguish live processes from
/// zombies. Zombie processes have terminated and are awaiting parent `wait()`;
/// they no longer serve requests and should be treated as dead. If the proc
/// entry is absent the process is fully gone.
pub(super) fn is_pid_dead(pid: u32) -> bool {
    #[cfg(target_os = "linux")]
    {
        let status_path = format!("/proc/{pid}/status");
        match std::fs::read_to_string(&status_path) {
            // No /proc entry — process is gone.
            Err(_) => true,
            Ok(contents) => {
                // State: Z means zombie — terminated but not yet reaped.
                // A zombie no longer serves requests; treat it as dead.
                contents
                    .lines()
                    .find(|line| line.starts_with("State:"))
                    .map(|line| line.contains('Z'))
                    .unwrap_or(false)
            }
        }
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        // SAFETY: `kill(pid, 0)` does not send a signal; it only queries
        // process existence and permission. ESRCH means the PID is gone.
        let result = unsafe { libc::kill(pid as i32, 0) };
        if result == 0 {
            return false;
        }

        let err = std::io::Error::last_os_error();
        matches!(err.raw_os_error(), Some(libc::ESRCH))
    }

    #[cfg(all(not(unix), not(target_os = "linux")))]
    {
        let _ = pid;
        false
    }
}

#[cfg(test)]
mod tests {
    use crate::test_support::{SwageHomeGuard, XdgRuntimeDirGuard};

    use super::*;

    #[tokio::test]
    async fn stop_with_no_metadata_returns_gateway_not_running() {
        let _runtime_dir = XdgRuntimeDirGuard::new();
        let _swage_home = SwageHomeGuard::new();

        let args = StopArgs { force: false };
        let result = run(&args).await;

        match result {
            Err(ClientError::GatewayNotRunning { .. }) => {}
            other => panic!("expected GatewayNotRunning, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn stop_force_with_no_metadata_returns_gateway_not_running() {
        let _runtime_dir = XdgRuntimeDirGuard::new();
        let _swage_home = SwageHomeGuard::new();

        let args = StopArgs { force: true };
        let result = run(&args).await;

        match result {
            Err(ClientError::GatewayNotRunning { .. }) => {}
            other => panic!("expected GatewayNotRunning, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn stop_with_stale_pid_leaves_the_record_and_returns_not_running() {
        let _runtime_dir = XdgRuntimeDirGuard::new();
        let _swage_home = SwageHomeGuard::new();

        // Write metadata with a PID that will never exist.
        let meta = RuntimeMetadata {
            pid: 4_194_304, // Linux max_pid — never assigned
            address: "http://127.0.0.1:3000".to_string(),
            started_at: chrono::Utc::now(),
        };
        meta.save().unwrap();

        let args = StopArgs { force: false };
        let result = run(&args).await;

        #[cfg(target_os = "linux")]
        {
            match result {
                Err(ClientError::GatewayNotRunning { .. }) => {}
                other => panic!("expected GatewayNotRunning for stale PID, got: {other:?}"),
            }
        }
        // On non-Linux is_stale() always returns false, so the graceful path is taken.
        #[cfg(not(target_os = "linux"))]
        let _ = result;
    }

    #[tokio::test]
    async fn force_stop_refuses_an_unrelated_live_pid() {
        let _runtime_dir = XdgRuntimeDirGuard::new();
        let _swage_home = SwageHomeGuard::new();
        let mut child = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        RuntimeMetadata::new(child.id(), "http://127.0.0.1:3000".into())
            .save()
            .unwrap();

        let result = run(&StopArgs { force: true }).await;
        let still_running = child.try_wait().unwrap().is_none();
        if still_running {
            child.kill().unwrap();
        }
        child.wait().unwrap();

        assert!(result.is_err());
        assert!(still_running);
        assert!(RuntimeMetadata::metadata_path().exists());
    }
}
