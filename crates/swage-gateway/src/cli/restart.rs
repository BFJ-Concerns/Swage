//! Restart through the gateway's supervisor, or reserve the next standalone launch.

use std::path::Path;

use swage_client::{error::ClientError, runtime::RuntimeMetadata};

use crate::cli::{RestartArgs, StartArgs};
use crate::data_root_hold::{DataRootHold, Reserved};

pub async fn run(args: &RestartArgs) -> Result<(), ClientError> {
    let mut start = StartArgs {
        port: args.port,
        host: args.host.clone(),
        foreground: args.foreground,
        log_file: args.log_file.clone(),
    };
    let root = swage_config::discovery::effective_root_path();
    let launch = super::stop::active_launch(&root);
    let metadata = if launch.is_none() {
        super::recovery::find_running(
            args.host.as_deref(),
            args.port,
            &root,
            &RuntimeMetadata::metadata_path(),
        )
        .await?
    } else {
        None
    };
    let Some(pid) = launch
        .as_ref()
        .map(|launch| launch.record.process.pid)
        .or_else(|| metadata.as_ref().map(|metadata| metadata.pid))
    else {
        super::stop::refuse_if_root_in_use(&root)?;
        return super::start::run(&start).await;
    };
    if let Some(service) = super::supervisor::gateway_service(pid).await? {
        return service.restart(args, pid, metadata.is_some()).await;
    }
    let environment = super::recovery::recover_gateway_lifecycle_environment(pid).map_err(
        |reason| ClientError::GatewayRestartRefused {
            reason: format!(
                "Cannot preserve the running gateway's data root and runtime directory: {reason}"
            ),
        },
    )?;
    let reservation = preflight(environment.swage_home(), pid, metadata.is_some())?;
    let bind = super::recovery::recover_explicit_bind(pid);
    start.port = start.port.or(bind.port);
    start.host = start.host.or(bind.host);
    if let Some(launch) = &launch {
        super::stop::stop_launch(launch).await?;
    } else if let Some(metadata) = &metadata {
        super::stop::run_with_metadata(metadata).await?;
    }
    let hold = reservation
        .hold_once_released(super::stop::SHUTDOWN_TIMEOUT)
        .await
        .map_err(super::start::hold_error)?;
    super::start::run_holding(&start, Some(&environment), hold).await
}

/// Both restart routes must validate the very directory they identified
/// on the process before they stop it.
pub(super) fn preflight(
    root: &Path,
    pid: u32,
    from_metadata: bool,
) -> Result<Reserved, ClientError> {
    let reservation = DataRootHold::reserve_existing(root).map_err(|reason| {
        ClientError::GatewayRestartRefused {
            reason: reason.to_string(),
        }
    })?;
    let holders = reservation
        .holders()
        .map_err(|error| ClientError::GatewayRestartRefused {
            reason: format!(
                "Cannot identify the holder of {}: {error}",
                reservation.path().display()
            ),
        })?;
    // Releases before 0.0.3 kept their SQLite database open but took no
    // directory lock. Identify that file on the process itself before
    // relying on its metadata to stop it.
    let holds_legacy_store =
        holders.is_empty() && from_metadata && reservation.process_has_store_open(pid);
    if !holders.contains(&pid) && !holds_legacy_store {
        return Err(ClientError::GatewayRestartRefused {
            reason: format!(
                "Gateway PID {pid} does not hold the data root {}.",
                reservation.path().display()
            ),
        });
    }
    crate::startup::check_restart_files(&reservation)
        .map_err(|reason| ClientError::GatewayRestartRefused { reason })?;
    if !reservation.named_by(root) {
        return Err(ClientError::GatewayRestartRefused {
            reason: format!(
                "The data root {} changed during restart checks.",
                root.display()
            ),
        });
    }
    Ok(reservation)
}

#[cfg(test)]
mod tests {
    use std::{process::Command, time::Duration};

    use super::*;

    #[cfg(target_os = "linux")]
    async fn wait_for_empty_process_environment(pid: u32) {
        let environment_path = format!("/proc/{pid}/environ");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);

        loop {
            let environment =
                std::fs::read(&environment_path).expect("read spawned process environment");
            if environment.is_empty() {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "spawned process did not expose its cleared environment"
            );
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn an_unrelated_process_in_metadata_is_not_a_restart_target() {
        let _runtime_dir = crate::test_support::XdgRuntimeDirGuard::new();
        let _swage_home = crate::test_support::SwageHomeGuard::new();
        let mut gateway = Command::new("/bin/sleep")
            .arg("60")
            .env_clear()
            .spawn()
            .unwrap();
        wait_for_empty_process_environment(gateway.id()).await;
        RuntimeMetadata::new(gateway.id(), "http://127.0.0.1:9".to_string())
            .save()
            .unwrap();
        assert!(
            crate::cli::recovery::find_running(
                None,
                None,
                _swage_home.path(),
                &RuntimeMetadata::metadata_path()
            )
            .await
            .unwrap()
            .is_none()
        );
        assert!(gateway.try_wait().unwrap().is_none(), "gateway was stopped");

        gateway.kill().unwrap();
        gateway.wait().unwrap();
        RuntimeMetadata::remove().unwrap();
    }
}
