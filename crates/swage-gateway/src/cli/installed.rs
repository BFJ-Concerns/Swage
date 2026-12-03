//! Lifecycle commands for the system-managed gateway and its reserved origin.

use std::{io, path::Path, time::Duration};

use swage_client::{error::ClientError, http::GatewayClient, pairing::operator::OperatorPairings};
use tokio::{process::Command, time::Instant};
use uuid::Uuid;

use crate::startup::placement_supervisor::launch::InstalledGateway;

const SERVICE: &str = "swage-placement-supervisor.service";
const WAIT: Duration = Duration::from_secs(30);

pub(super) async fn select(
    host: Option<&str>,
    port: Option<u16>,
) -> Result<Option<InstalledGateway>, ClientError> {
    if !InstalledGateway::provisioned().map_err(start_error)? {
        if cfg!(debug_assertions) {
            return Ok(None);
        }
        return Err(start_error(
            "install the gateway with `just install` before starting it",
        ));
    }
    let root = std::env::var_os("SWAGE_HOME");
    InstalledGateway::select(root.as_deref().map(Path::new), host, port)
        .await
        .map(Some)
        .map_err(|error| {
            start_error(format!(
                "{error}. Check the provisioned gateway installation and its system socket"
            ))
        })
}

pub(super) fn origin(installation: &InstalledGateway) -> String {
    format!("http://{}", installation.local_address)
}

pub(super) fn pairings(installation: &InstalledGateway) -> Result<OperatorPairings, ClientError> {
    OperatorPairings::open(&installation.operator_state_home).map_err(ClientError::OperatorPairing)
}

pub(super) async fn start(
    installation: &InstalledGateway,
    foreground: bool,
) -> Result<(), ClientError> {
    let invocation = activate(installation).await?;
    println!("Gateway started on {}", origin(installation));
    if foreground {
        follow(installation, invocation).await?;
    }
    Ok(())
}

async fn activate(installation: &InstalledGateway) -> Result<Uuid, ClientError> {
    let addr = installation.local_address;
    tokio::time::timeout(Duration::from_secs(3), tokio::net::TcpStream::connect(addr))
        .await
        .map_err(start_error)?
        .map_err(start_error)?;

    let client = GatewayClient::new_direct(&origin(installation))?;
    let until = Instant::now() + WAIT;
    loop {
        let service = Service::read().await?;
        if service.failed {
            return Err(start_error(format!(
                "{SERVICE} failed. See its system journal"
            )));
        }
        if let Some(invocation) = service.invocation
            && service.pid > 0
            && let Ok(store) = pairings(installation)
            && store
                .bootstrap_socket(&installation.data_directory)
                .is_ok_and(|path| {
                    use std::os::unix::fs::FileTypeExt;
                    path.symlink_metadata()
                        .is_ok_and(|entry| entry.file_type().is_socket())
                })
            && matches!(
                tokio::time::timeout(Duration::from_secs(1), client.health()).await,
                Ok(Ok(()))
            )
        {
            return Ok(invocation);
        }
        if Instant::now() >= until {
            return Err(start_error(format!(
                "{SERVICE} did not publish health and operator pairing"
            )));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn follow(installation: &InstalledGateway, invocation: Uuid) -> Result<(), ClientError> {
    let mut journal = Command::new("/usr/bin/journalctl")
        .env_clear()
        .args(["--follow", "--no-pager", "--output=cat"])
        .arg(format!("_SYSTEMD_INVOCATION_ID={}", invocation.simple()))
        .kill_on_drop(true)
        .spawn()
        .map_err(start_error)?;
    tokio::select! {
        result = wait_for_end(invocation) => result,
        () = crate::shutdown::graceful_shutdown() => {
            stop_invocation(installation, invocation, false).await
        }
        result = journal.wait() => Err(start_error(format!("the gateway journal stopped: {}", result.map_err(start_error)?))),
    }
}

pub(super) async fn stop(installation: &InstalledGateway, force: bool) -> Result<(), ClientError> {
    let service = Service::read().await?;
    let invocation = service
        .invocation
        .filter(|_| service.pid > 0)
        .ok_or_else(|| ClientError::GatewayNotRunning {
            reason: "the installation has no running gateway".into(),
        })?;
    stop_invocation(installation, invocation, force).await?;
    println!("Gateway stopped");
    Ok(())
}

async fn stop_invocation(
    installation: &InstalledGateway,
    invocation: Uuid,
    force: bool,
) -> Result<(), ClientError> {
    let service = Service::read().await?;
    if service.invocation != Some(invocation) || service.pid == 0 {
        return Ok(());
    }
    if force {
        let status = Command::new("/usr/bin/systemctl")
            .args(["--system", "--no-ask-password", "stop", "--", SERVICE])
            .status()
            .await
            .map_err(start_error)?;
        if !status.success() {
            return Err(start_error(format!(
                "the system manager could not stop {SERVICE}"
            )));
        }
    } else {
        GatewayClient::new_direct(&origin(installation))?
            .shutdown()
            .await?;
    }
    tokio::time::timeout(WAIT, wait_for_end(invocation))
        .await
        .map_err(start_error)?
}

async fn wait_for_end(invocation: Uuid) -> Result<(), ClientError> {
    loop {
        let service = Service::read().await?;
        if service.invocation != Some(invocation) || service.pid == 0 {
            return if service.failed {
                Err(start_error(format!(
                    "{SERVICE} failed. See its system journal"
                )))
            } else {
                Ok(())
            };
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

pub(super) async fn status(installation: &InstalledGateway) -> Result<(), ClientError> {
    let service = Service::read().await?;
    if service.failed {
        return Err(start_error(format!(
            "{SERVICE} failed. See its system journal"
        )));
    }
    if service.pid == 0 {
        eprintln!("Gateway is not running");
        return Ok(());
    }
    let origin = origin(installation);
    GatewayClient::new_direct(&origin)?.health().await?;
    println!(
        "Gateway is running (PID {})\n  Address: {origin}",
        service.pid
    );
    Ok(())
}

struct Service {
    invocation: Option<Uuid>,
    pid: u32,
    failed: bool,
}

impl Service {
    async fn read() -> Result<Self, ClientError> {
        let output = Command::new("/usr/bin/systemctl")
            .env_clear()
            .args([
                "--system",
                "show",
                SERVICE,
                "--property=MainPID,InvocationID,ActiveState",
            ])
            .output()
            .await
            .map_err(start_error)?;
        if !output.status.success() {
            return Err(start_error(String::from_utf8_lossy(&output.stderr)));
        }
        let props = std::str::from_utf8(&output.stdout).map_err(start_error)?;
        let get = |property: &str| {
            props
                .lines()
                .filter_map(|line| line.split_once('='))
                .find_map(|(key, value)| (key == property).then_some(value))
        };
        let pid = get("MainPID")
            .and_then(|pid| pid.parse().ok())
            .ok_or_else(|| {
                start_error(io::Error::other(
                    "the system manager did not report a MainPID",
                ))
            })?;
        let invocation = get("InvocationID")
            .and_then(|id| Uuid::parse_str(id).ok())
            .filter(|id| !id.is_nil());
        Ok(Self {
            invocation,
            pid,
            failed: get("ActiveState") == Some("failed"),
        })
    }
}

fn start_error(error: impl std::fmt::Display) -> ClientError {
    ClientError::GatewayStartFailed {
        reason: error.to_string(),
    }
}
