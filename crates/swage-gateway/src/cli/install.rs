//! `swage gateway set-defaults` and `clear-defaults` support.
//!
//! Stores operator-selected service defaults locally so lifecycle commands can
//! reuse one canonical configuration.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use swage_client::error::ClientError;

use crate::cli::{InstallArgs, UninstallArgs};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct ServiceInstallConfig {
    pub port: Option<u16>,
    pub host: Option<String>,
}

pub fn install_config_path() -> PathBuf {
    swage_config::discovery::resolve_root()
        .unwrap_or_else(|_| swage_config::discovery::effective_root_path())
        .join("service.json")
}

fn load_install_config_at_path(path: PathBuf) -> Result<Option<ServiceInstallConfig>, ClientError> {
    match std::fs::read_to_string(&path) {
        Ok(content) => {
            serde_json::from_str(&content)
                .map(Some)
                .map_err(|source| ClientError::MetadataIo {
                    source: std::io::Error::new(std::io::ErrorKind::InvalidData, source),
                })
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(ClientError::MetadataIo { source }),
    }
}

pub(super) fn load_install_config_for_root(
    root: &std::path::Path,
) -> Result<Option<ServiceInstallConfig>, ClientError> {
    load_install_config_at_path(root.join("service.json"))
}

pub fn load_install_config() -> Result<Option<ServiceInstallConfig>, ClientError> {
    load_install_config_at_path(install_config_path())
}

/// The bind a gateway serves on: what its own command line named, and the
/// saved lifecycle defaults beneath it.
pub fn with_saved_defaults(
    port: Option<u16>,
    host: Option<String>,
) -> Result<(Option<u16>, Option<String>), ClientError> {
    if port.is_some() && host.is_some() {
        return Ok((port, host));
    }
    let saved = load_install_config()?.unwrap_or_default();
    Ok((port.or(saved.port), host.or(saved.host)))
}

pub async fn install(args: &InstallArgs) -> Result<(), ClientError> {
    #[cfg(target_os = "linux")]
    require_development_defaults()?;
    install_at_path(args, install_config_path()).await
}

async fn install_at_path(args: &InstallArgs, path: PathBuf) -> Result<(), ClientError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|source| ClientError::MetadataIo { source })?;
    }
    let saved = load_install_config_at_path(path.clone())?.unwrap_or_default();
    let config = ServiceInstallConfig {
        port: args.port.or(saved.port),
        host: args.host.clone().or(saved.host),
    };
    if let Some(host) = &config.host {
        crate::startup::gateway_bind_address(host, config.port.unwrap_or_default())?;
    }
    let json = serde_json::to_string_pretty(&config).map_err(|source| ClientError::MetadataIo {
        source: std::io::Error::new(std::io::ErrorKind::InvalidData, source),
    })?;
    std::fs::write(&path, json).map_err(|source| ClientError::MetadataIo { source })?;
    println!("Gateway lifecycle defaults saved at {}", path.display());
    Ok(())
}

pub async fn uninstall(_args: &UninstallArgs) -> Result<(), ClientError> {
    #[cfg(target_os = "linux")]
    require_development_defaults()?;
    uninstall_at_path(install_config_path()).await
}

#[cfg(target_os = "linux")]
fn require_development_defaults() -> Result<(), ClientError> {
    use crate::startup::placement_supervisor::launch::InstalledGateway;

    if InstalledGateway::provisioned().map_err(|source| ClientError::MetadataIo { source })? {
        return Err(ClientError::GatewayStartFailed {
            reason: "the system socket owns the installed gateway's binding".into(),
        });
    }
    Ok(())
}

async fn uninstall_at_path(path: PathBuf) -> Result<(), ClientError> {
    match std::fs::remove_file(&path) {
        Ok(()) => {
            println!("Gateway lifecycle defaults removed");
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            println!("Gateway lifecycle defaults were not set");
            Ok(())
        }
        Err(source) => Err(ClientError::MetadataIo { source }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_path_uses_the_swage_root() {
        let home = crate::test_support::SwageHomeGuard::new();
        assert_eq!(install_config_path(), home.path().join("service.json"));
    }

    #[tokio::test]
    async fn install_and_load_round_trip() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("service.json");

        install_at_path(
            &InstallArgs {
                port: Some(4000),
                host: Some("127.0.0.1".into()),
            },
            path.clone(),
        )
        .await
        .unwrap();

        assert_eq!(
            load_install_config_at_path(path).unwrap(),
            Some(ServiceInstallConfig {
                port: Some(4000),
                host: Some("127.0.0.1".into()),
            })
        );
    }

    #[tokio::test]
    async fn partial_defaults_preserve_unspecified_saved_values() {
        let dir = tempfile::Builder::new()
            .prefix("install-defaults-")
            .tempdir_in(
                std::env::var_os("SWAGE_TEST_SCRATCH_DIR")
                    .map(PathBuf::from)
                    .unwrap_or_else(std::env::temp_dir),
            )
            .unwrap();
        let path = dir.path().join("service.json");
        install_at_path(
            &InstallArgs {
                port: Some(4000),
                host: Some("127.0.0.1".into()),
            },
            path.clone(),
        )
        .await
        .unwrap();
        for (args, expected) in [
            (
                InstallArgs {
                    port: Some(4321),
                    host: Some("192.0.2.10".into()),
                },
                ServiceInstallConfig {
                    port: Some(4321),
                    host: Some("192.0.2.10".into()),
                },
            ),
            (
                InstallArgs {
                    port: None,
                    host: None,
                },
                ServiceInstallConfig {
                    port: Some(4321),
                    host: Some("192.0.2.10".into()),
                },
            ),
            (
                InstallArgs {
                    port: Some(0),
                    host: None,
                },
                ServiceInstallConfig {
                    port: Some(0),
                    host: Some("192.0.2.10".into()),
                },
            ),
            (
                InstallArgs {
                    port: None,
                    host: Some("::1".into()),
                },
                ServiceInstallConfig {
                    port: Some(0),
                    host: Some("::1".into()),
                },
            ),
        ] {
            install_at_path(&args, path.clone()).await.unwrap();
            assert_eq!(
                load_install_config_at_path(path.clone()).unwrap(),
                Some(expected)
            );
        }
    }

    #[tokio::test]
    async fn uninstall_is_idempotent() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("service.json");

        uninstall_at_path(path.clone()).await.unwrap();
        install_at_path(
            &InstallArgs {
                port: None,
                host: None,
            },
            path.clone(),
        )
        .await
        .unwrap();
        uninstall_at_path(path.clone()).await.unwrap();
        assert_eq!(load_install_config_at_path(path).unwrap(), None);
    }
}
