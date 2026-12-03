//! Discover and manage the source keeper without reading grantable metadata.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::time::Duration;

use swage_client::{error::ClientError, http::GatewayClient};
use tokio::{
    process::Command,
    time::{Instant, sleep},
};

use crate::startup::isolated_launch::SourceSlot;

const WAIT: Duration = Duration::from_secs(30);

pub(super) struct SourceGateway {
    pub(super) slot: SourceSlot,
    pub(super) origin: String,
    pid: u32,
}

impl SourceGateway {
    pub(super) fn client(&self) -> Result<GatewayClient, ClientError> {
        GatewayClient::new_direct(&self.origin)
    }

    async fn ready(&self) -> Result<(), ClientError> {
        let client = self.client()?;
        let until = Instant::now() + WAIT;
        while Instant::now() < until {
            let bootstrapped = self
                .slot
                .pairings
                .bootstrap_socket(&self.slot.root)
                .is_ok_and(|socket| socket.exists());
            if matches!(
                tokio::time::timeout(Duration::from_secs(2), client.health()).await,
                Ok(Ok(()))
            ) && bootstrapped
            {
                return Ok(());
            }
            if self.slot.keeper().await.is_err() {
                break;
            }
            sleep(Duration::from_millis(100)).await;
        }
        Err(start_error(format!(
            "the isolated gateway did not become ready. See {}",
            self.slot.log.display()
        )))
    }

    pub(super) async fn stop(&self, force: bool) -> Result<(), ClientError> {
        if force {
            let (origin, pid) = self.slot.keeper().await.map_err(start_error)?;
            if (origin.as_str(), pid) != (self.origin.as_str(), self.pid) {
                return Err(start_error("the source keeper changed"));
            }
            // SAFETY: the keeper's PID came from its authenticated Unix socket.
            if unsafe { libc::kill(pid.cast_signed(), libc::SIGTERM) } == -1 {
                return Err(start_error(io::Error::last_os_error()));
            }
            let until = Instant::now() + WAIT;
            loop {
                let policy = File::open(&self.slot.policy).map_err(start_error)?;
                if policy.try_lock().is_ok() {
                    break;
                }
                if Instant::now() >= until {
                    return Err(start_error("the source origin is still reserved"));
                }
                sleep(Duration::from_millis(50)).await;
            }
        } else {
            let socket = self
                .slot
                .pairings
                .bootstrap_socket(&self.slot.root)
                .map_err(start_error)?;
            if !socket.exists() {
                return Err(ClientError::GatewayNotRunning {
                    reason: "the isolated gateway is stopped".into(),
                });
            }
            self.client()?.shutdown().await?;
            let until = Instant::now() + WAIT;
            while Instant::now() < until && socket.exists() {
                sleep(Duration::from_millis(50)).await;
            }
            if socket.exists() {
                return Err(start_error("the isolated gateway did not stop"));
            }
        }
        println!("Gateway stopped");
        Ok(())
    }

    pub(super) fn status(&self) -> Result<(), ClientError> {
        let socket = self
            .slot
            .pairings
            .bootstrap_socket(&self.slot.root)
            .map_err(start_error)?;
        if socket.exists() {
            println!("Gateway is running at {}", self.origin);
        } else {
            println!(
                "Gateway is stopped. The source keeper reserves {}",
                self.origin
            );
        }
        Ok(())
    }
}

pub(super) async fn select() -> Result<Option<SourceGateway>, ClientError> {
    let slot = match SourceSlot::find(false) {
        Ok(slot) => slot,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(start_error(error)),
    };
    match slot.keeper().await {
        Ok((origin, pid)) => Ok(Some(SourceGateway { slot, origin, pid })),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(start_error(error)),
    }
}

pub(super) async fn start(
    port: Option<u16>,
    host: Option<&str>,
    foreground: bool,
    log_file: Option<&str>,
) -> Result<(), ClientError> {
    if host.is_some_and(|host| !matches!(host, "localhost" | "127.0.0.1")) {
        return Err(start_error(
            "isolated source starts bind loopback. Use just install-lan for a private-network bind",
        ));
    }
    if log_file.is_some() {
        return Err(start_error(
            "isolated source launches write to their private keeper log",
        ));
    }
    let gateway = if let Some(gateway) = select().await? {
        if port.is_some_and(|port| {
            port != 0
                && url::Url::parse(&gateway.origin)
                    .ok()
                    .and_then(|origin| origin.port_or_known_default())
                    != Some(port)
        }) {
            return Err(start_error(
                "the source keeper already reserves a different port",
            ));
        }
        gateway
    } else {
        let slot = SourceSlot::find(true).map_err(start_error)?;
        let log = OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&slot.log)
            .map_err(start_error)?;
        let stderr = log.try_clone().map_err(start_error)?;
        let mut command = Command::new(std::env::current_exe().map_err(start_error)?);
        command
            .arg("--source-keeper")
            .arg(port.unwrap_or(3000).to_string())
            .stdin(std::process::Stdio::null())
            .stdout(log)
            .stderr(stderr)
            .process_group(0);
        let mut child = command.spawn().map_err(start_error)?;
        let until = Instant::now() + WAIT;
        loop {
            if let Some(gateway) = select().await? {
                break gateway;
            }
            if Instant::now() >= until || child.try_wait().map_err(start_error)?.is_some() {
                return Err(start_error(format!(
                    "could not prepare isolated source launch. See {}",
                    slot.log.display()
                )));
            }
            sleep(Duration::from_millis(50)).await;
        }
    };
    gateway.ready().await?;
    println!("Gateway started on {}", gateway.origin);
    println!("Detached output: {}", gateway.slot.log.display());
    if foreground {
        let socket = gateway
            .slot
            .pairings
            .bootstrap_socket(&gateway.slot.root)
            .map_err(start_error)?;
        tokio::select! {
            () = crate::shutdown::graceful_shutdown() => gateway.stop(false).await?,
            () = async { while socket.exists() { sleep(Duration::from_millis(100)).await; } } => {}
        }
    }
    Ok(())
}

pub(super) fn start_error(error: impl std::fmt::Display) -> ClientError {
    ClientError::GatewayStartFailed {
        reason: error.to_string(),
    }
}
