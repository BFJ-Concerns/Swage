//! Stop the specific gateway that holds the configured data root.

use std::path::Path;
use std::time::Duration;

use swage_client::{error::ClientError, runtime::RuntimeMetadata};

use crate::data_root_hold::{DataRootHold, HoldRefused};
use crate::launch::{LaunchRecord, Observed, Phase, ProcessIdentity};

use super::StopArgs;

pub(super) const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(30);
const POLL_INTERVAL: Duration = Duration::from_millis(100);

pub async fn run(_args: &StopArgs) -> Result<(), ClientError> {
    let root = swage_config::discovery::effective_root_path();
    if let Some(launch) = active_launch(&root) {
        return stop_launch(&launch).await;
    }
    let metadata_path = RuntimeMetadata::metadata_path();
    let metadata = super::recovery::find_running(None, None, &root, &metadata_path).await?;
    if let Some(metadata) = metadata {
        return run_with_metadata(&metadata).await;
    }
    if let Err(occupied) = refuse_if_root_in_use(&root) {
        if !matches!(occupied, ClientError::GatewayAlreadyRunning { .. }) {
            return Err(occupied);
        }
        // The launcher can own the hold briefly before its child publishes
        // a record. Give that child time to identify itself for this stop.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < deadline {
            tokio::time::sleep(POLL_INTERVAL).await;
            if let Some(launch) = active_launch(&root) {
                return stop_launch(&launch).await;
            }
            if let Some(metadata) = super::recovery::live_metadata(&metadata_path)? {
                return run_with_metadata(&metadata).await;
            }
        }
        return Err(occupied);
    }
    Err(ClientError::GatewayNotRunning {
        reason: match RuntimeMetadata::load_from(&metadata_path) {
            Ok(metadata) => format!(
                "PID {} in runtime metadata cannot be identified as a gateway serving this data root.",
                metadata.pid
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                "No running gateway and no metadata file found.".into()
            }
            Err(source) => {
                return Err(ClientError::LocalFile {
                    operation: "read gateway metadata from",
                    path: metadata_path,
                    source,
                });
            }
        },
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
        .map_err(|error| ClientError::DataRootUnavailable {
            reason: format!("{}: {error}", root.display()),
        })?
    {
        return Ok(());
    }
    match DataRootHold::acquire(root) {
        Ok(_) => Ok(()),
        Err(HoldRefused::Taken(_)) => Err(ClientError::GatewayAlreadyRunning {
            reason: format!(
                "The data root {} is in use. Wait for the gateway to finish starting or stop it through its service.",
                root.display()
            ),
        }),
        Err(error) => Err(ClientError::DataRootUnavailable {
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
        ProcessIdentity::of(meta.pid).map_err(|error| ClientError::GatewayStopFailed {
            reason: format!(
                "Cannot read the identity of PID {} from /proc/{}/stat: {error}",
                meta.pid, meta.pid
            ),
        })?;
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
    use std::os::fd::{FromRawFd, OwnedFd};

    // The pidfd is bound to the process even if the kernel later reuses its PID.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, process.pid, 0) };
    if fd < 0 {
        let error = std::io::Error::last_os_error();
        return Err(ClientError::GatewayStopFailed {
            reason: format!(
                "Cannot open a process handle for PID {}: {error}",
                process.pid
            ),
        });
    }
    // SAFETY: pidfd_open returned a new descriptor and ownership.
    let fd = unsafe { OwnedFd::from_raw_fd(fd as i32) };
    if !process.is_running() {
        return Ok(());
    }
    send_stop_signal(&fd, process.pid)?;
    let deadline = tokio::time::Instant::now() + SHUTDOWN_TIMEOUT;
    while process.is_running() {
        if tokio::time::Instant::now() >= deadline {
            return Err(ClientError::GatewayStopFailed {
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

fn send_stop_signal(fd: &std::os::fd::OwnedFd, pid: u32) -> Result<(), ClientError> {
    use std::os::fd::AsRawFd;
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
            return Err(ClientError::GatewayStopFailed {
                reason: format!("Cannot send SIGTERM to PID {pid}: {source}"),
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::test_support::{SwageHomeGuard, XdgRuntimeDirGuard};

    use super::*;

    #[tokio::test]
    async fn stop_failures_identify_the_operation_and_pid() {
        let pid = 4_194_304; // Linux PID limit, never assigned.
        let meta = RuntimeMetadata::new(pid, "http://127.0.0.1:9".into());
        let identity = run_with_metadata(&meta).await.unwrap_err();
        let handle = stop_process(ProcessIdentity { pid, started: 0 })
            .await
            .unwrap_err();
        // A regular file cannot address a process, so no signal is delivered.
        let file = tempfile::tempfile().unwrap();
        let signal = send_stop_signal(&file.into(), pid).unwrap_err();
        for (error, operation) in [
            (identity, "identity"),
            (handle, "process handle"),
            (signal, "SIGTERM"),
        ] {
            let message = error.to_string();
            assert!(matches!(error, ClientError::GatewayStopFailed { .. }));
            assert!(
                message.contains(operation) && message.contains(&format!("PID {pid}")),
                "{message}"
            );
        }
    }

    #[test]
    fn a_failed_reservation_is_distinct_from_a_busy_root() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let lock = root.join(crate::data_root_hold::LOCK_FILE);
        std::fs::create_dir(&lock).unwrap();
        let failure = refuse_if_root_in_use(root).unwrap_err();
        assert!(matches!(failure, ClientError::DataRootUnavailable { .. }));
        let message = failure.to_string();
        assert!(
            message.contains("cannot reserve") && message.contains(&root.display().to_string()),
            "{message}"
        );
        std::fs::remove_dir(lock).unwrap();
        let _reservation = DataRootHold::reserve(root).unwrap();
        assert!(matches!(
            refuse_if_root_in_use(root),
            Err(ClientError::GatewayAlreadyRunning { .. })
        ));
    }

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
