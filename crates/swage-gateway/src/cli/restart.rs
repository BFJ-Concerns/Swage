//! Restart through the gateway's supervisor, or stop and start a standalone daemon.

use swage_client::{error::ClientError, runtime::RuntimeMetadata};

use crate::cli::{RestartArgs, StartArgs, StopArgs};

pub async fn run(args: &RestartArgs) -> Result<(), ClientError> {
    let stop_args = StopArgs { force: args.force };
    // A standalone gateway restarts on the bind it was explicitly started
    // with, unless this command names another. A supervised gateway
    // restarts through its service, on the service's own configuration.
    let mut explicit_bind = super::recovery::ExplicitBind::default();
    // The directory a standalone gateway holds as its data root, taken
    // before the stop so that the start below is on that directory and not
    // on whatever its path names once the gateway has stopped.
    let mut stopped = None;
    let environment = match running_gateway_metadata(args).await? {
        Some(RunningGateway {
            metadata,
            metadata_path,
            recovered,
        }) => {
            if let Some(service) = super::supervisor::gateway_service(metadata.pid).await? {
                // The service starts the gateway again on the root the
                // running one has; where that root cannot be read, nothing
                // here can tell what the service would refuse.
                let data_root =
                    super::recovery::recover_gateway_lifecycle_environment(metadata.pid)
                        .ok()
                        .map(|environment| environment.swage_home().to_path_buf());
                let admit = || {
                    if let Some(root) = &data_root {
                        refuse_unknown_store(root)?;
                    }
                    if recovered {
                        super::recovery::restore_metadata(&metadata, &metadata_path);
                    }
                    Ok(())
                };
                return service
                    .restart(args, &metadata, &metadata_path, admit, data_root.as_deref())
                    .await;
            }
            let environment =
                super::recovery::recover_gateway_lifecycle_environment(metadata.pid).map_err(
                    |reason| ClientError::GatewayRestartRefused {
                        reason: format!(
                            "cannot preserve the running gateway's data root and runtime directory: {reason}"
                        ),
                    },
                )?;
            explicit_bind = super::recovery::recover_explicit_bind(metadata.pid);
            refuse_unknown_store(environment.swage_home())?;
            stopped = Some(
                crate::data_root_lock::DataRootLock::running(environment.swage_home()).map_err(
                    |refused| ClientError::GatewayRestartRefused {
                        reason: refused.to_string(),
                    },
                )?,
            );
            if recovered {
                super::recovery::restore_metadata(&metadata, &metadata_path);
            }
            super::stop::run_with_metadata(&stop_args, &metadata, &metadata_path).await?;
            Some(environment)
        }
        None => {
            refuse_unknown_store(&swage_config::discovery::effective_root_path())?;
            if let Err(error) = super::stop::run(&stop_args).await
                && !matches!(error, ClientError::GatewayNotRunning { .. })
            {
                return Err(error);
            }
            None
        }
    };

    let start_args = StartArgs {
        port: args.port.or(explicit_bind.port),
        host: args.host.clone().or(explicit_bind.host),
        foreground: args.foreground,
        log_file: args.log_file.clone(),
    };
    super::start::run_with_environment(&start_args, environment.as_ref(), stopped).await
}

/// Refuse the restart where the start would refuse the data root at
/// `root`, before the stop or the service's restart: the running gateway
/// keeps running, and runtime metadata, stale or missing, stays as it is in
/// a root this build will not open.
fn refuse_unknown_store(root: &std::path::Path) -> Result<(), ClientError> {
    crate::startup::check_data_root_store(root)
        .map(|_| ())
        .map_err(|reason| ClientError::GatewayRestartRefused { reason })
}

/// A gateway found running, with where its runtime metadata belongs.
struct RunningGateway {
    metadata: RuntimeMetadata,
    metadata_path: std::path::PathBuf,
    /// Found serving at the configured address with its metadata missing,
    /// which is written back only once the restart goes ahead.
    recovered: bool,
}

async fn running_gateway_metadata(
    args: &RestartArgs,
) -> Result<Option<RunningGateway>, ClientError> {
    let metadata_path = RuntimeMetadata::metadata_path();
    match RuntimeMetadata::load_from(&metadata_path) {
        Ok(metadata) if !metadata.is_stale() => Ok(Some(RunningGateway {
            metadata,
            metadata_path,
            recovered: false,
        })),
        Ok(_) => Ok(None),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let installed = super::install::load_install_config()?;
            Ok(super::recovery::find_configured_gateway(
                args.host
                    .as_deref()
                    .or_else(|| installed.as_ref().and_then(|config| config.host.as_deref())),
                args.port
                    .or_else(|| installed.as_ref().and_then(|config| config.port)),
                &metadata_path,
            )
            .await
            .map(|metadata| RunningGateway {
                metadata,
                metadata_path,
                recovered: true,
            }))
        }
        Err(source) => Err(ClientError::MetadataIo { source }),
    }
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
    async fn restart_fails_before_stop_when_gateway_provenance_is_unavailable() {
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
        let args = RestartArgs {
            force: true,
            port: None,
            host: None,
            foreground: false,
            log_file: None,
        };

        let error = run(&args).await.unwrap_err();

        match error {
            ClientError::GatewayRestartRefused { reason } => {
                assert!(reason.contains("exposes neither SWAGE_HOME nor HOME"));
            }
            other => panic!("expected GatewayRestartRefused, got: {other:?}"),
        }
        assert!(gateway.try_wait().unwrap().is_none(), "gateway was stopped");

        gateway.kill().unwrap();
        gateway.wait().unwrap();
        RuntimeMetadata::remove().unwrap();
    }
}
