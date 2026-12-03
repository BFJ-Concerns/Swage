//! Select the installed gateway before lifecycle commands consult discovery.
//! The system manager owns the listener. Both start modes activate it by
//! connecting to the returned address. Only their wait and output differ.

use std::fs;
use std::io::{self, Read};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use tokio::process::Command;

use super::{Installation, owned_file, refused};
use crate::startup::gateway_bind_address;

const MANIFEST: &str = "/etc/swage/placement.toml";
pub(crate) const SOCKET_UNIT: &str = "swage-placement-supervisor.socket";

/// Installation paths select the existing private bootstrap socket.
/// The address is for reaching the gateway and conveys no operator proof.
pub(crate) struct InstalledGateway {
    pub data_directory: PathBuf,
    pub operator_state_home: PathBuf,
    pub local_address: SocketAddr,
}

impl InstalledGateway {
    /// An absent manifest permits only source-build development commands.
    /// Any existing entry, including an invalid one, must be verified.
    pub(crate) fn provisioned() -> io::Result<bool> {
        match fs::symlink_metadata(MANIFEST) {
            Ok(_) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// Pass a requested root only for an explicit choice (e.g. SWAGE_HOME).
    /// A failed selection ends an installed start before either mode spawns.
    pub(crate) async fn select(
        requested_root: Option<&Path>,
        host: Option<&str>,
        port: Option<u16>,
    ) -> io::Result<Self> {
        let path = Path::new(MANIFEST);
        for parent in path.ancestors().skip(1) {
            let metadata = fs::symlink_metadata(parent)?;
            if !metadata.is_dir() || metadata.uid() != 0 || metadata.mode() & 0o022 != 0 {
                return Err(refused(
                    "the installation manifest needs root-owned parents",
                ));
            }
        }
        let mut config = String::new();
        owned_file(path)?.read_to_string(&mut config)?;
        let installation: Installation = toml::from_str(&config).map_err(io::Error::other)?;
        // SAFETY: geteuid takes no arguments.
        if installation.operator_uid != unsafe { libc::geteuid() } {
            return Err(refused("this gateway belongs to another operator"));
        }
        let operator_state_home = installation.operator_state_home.ok_or_else(|| {
            refused("the installation needs a private state directory for operator pairing")
        })?;
        let data_directory = installation.data_directory.canonicalize()?;
        if let Some(root) = requested_root
            && root.canonicalize()? != data_directory
        {
            return Err(refused(
                "the requested data root differs from the installed gateway",
            ));
        }

        let reserved = reserved_address().await?;
        if port.is_some_and(|port| port != reserved.port()) {
            return Err(refused(
                "the requested port differs from the reserved gateway port",
            ));
        }
        if let Some(host) = host
            && gateway_bind_address(host, reserved.port()).map_err(io::Error::other)? != reserved
        {
            return Err(refused(
                "the requested host differs from the reserved gateway host",
            ));
        }
        let mut local_address = reserved;
        if reserved.ip().is_unspecified() {
            local_address.set_ip(if reserved.is_ipv4() {
                IpAddr::V4(Ipv4Addr::LOCALHOST)
            } else {
                IpAddr::V6(Ipv6Addr::LOCALHOST)
            });
        }
        Ok(Self {
            data_directory,
            operator_state_home,
            local_address,
        })
    }
}

async fn reserved_address() -> io::Result<SocketAddr> {
    let output = Command::new("/usr/bin/systemctl")
        .env_clear()
        .args([
            "--system",
            "show",
            SOCKET_UNIT,
            "--property=ActiveState,Listen",
        ])
        .output()
        .await?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "cannot inspect {SOCKET_UNIT}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    let properties = std::str::from_utf8(&output.stdout).map_err(io::Error::other)?;
    if !properties.lines().any(|line| line == "ActiveState=active") {
        return Err(refused("the installed gateway socket is inactive"));
    }
    let mut listeners = properties
        .lines()
        .filter_map(|line| line.strip_prefix("Listen="));
    let address = listeners
        .next()
        .and_then(|s| s.strip_suffix(" (Stream)"))
        .and_then(|s| s.parse::<SocketAddr>().ok())
        .filter(|s| s.port() != 0);
    address
        .filter(|_| listeners.next().is_none())
        .ok_or_else(|| refused("the installation requires one reserved TCP listener"))
}
