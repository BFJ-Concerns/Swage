//! Recovery for gateways that are serving but have lost runtime metadata.
//!
//! The metadata file lives under the user's runtime directory. If it is
//! removed while the daemon keeps serving, lifecycle commands lose the PID and
//! the next `gateway start` can spawn a second process that immediately fails
//! to bind. Recovery treats the configured health endpoint as the source of
//! truth, then reconstructs enough metadata for normal status/stop/restart
//! handling to continue.

use std::{
    collections::HashSet,
    ffi::{OsStr, OsString},
    fs,
    net::{IpAddr, Ipv4Addr},
    path::{Path, PathBuf},
};

use swage_client::{http::GatewayClient, runtime::RuntimeMetadata};

const DEFAULT_HOST: &str = "127.0.0.1";
const DEFAULT_PORT: u16 = 3000;

#[derive(Debug, PartialEq, Eq)]
pub struct GatewayLifecycleEnvironment {
    swage_home: PathBuf,
    swage_home_was_explicit: bool,
    home: Option<PathBuf>,
    xdg_runtime_dir: Option<PathBuf>,
}

impl GatewayLifecycleEnvironment {
    pub fn swage_home(&self) -> &Path {
        &self.swage_home
    }

    pub fn metadata_path(&self) -> PathBuf {
        RuntimeMetadata::metadata_path_for(
            self.swage_home_was_explicit
                .then_some(self.swage_home.as_path()),
            self.xdg_runtime_dir.as_deref(),
            &self.swage_home,
        )
    }

    pub(super) fn runtime_dir(&self) -> Option<&Path> {
        self.xdg_runtime_dir.as_deref()
    }

    pub(super) fn launch_directory(&self) -> std::io::Result<PathBuf> {
        let home = self.home.clone().or_else(std::env::home_dir);
        crate::launch::directory_in(self.runtime_dir(), home.as_deref(), self.swage_home())
    }

    fn has_relative_path(&self) -> bool {
        [
            Some(self.swage_home.as_path()),
            self.home.as_deref(),
            self.runtime_dir(),
        ]
        .into_iter()
        .flatten()
        .any(Path::is_relative)
    }

    pub(super) fn resolve_against(&mut self, cwd: &Path) {
        self.swage_home = cwd.join(&self.swage_home);
        self.home = self.home.take().map(|home| cwd.join(home));
        self.xdg_runtime_dir = self.xdg_runtime_dir.take().map(|runtime| cwd.join(runtime));
    }

    pub fn apply_to_command(&self, command: &mut std::process::Command) {
        if self.swage_home_was_explicit {
            command.env("SWAGE_HOME", &self.swage_home);
        } else {
            command.env_remove("SWAGE_HOME");
        }
        match &self.home {
            Some(home) => {
                command.env("HOME", home);
            }
            None => {
                command.env_remove("HOME");
            }
        }
        match &self.xdg_runtime_dir {
            Some(runtime_dir) => {
                command.env("XDG_RUNTIME_DIR", runtime_dir);
            }
            None => {
                command.env_remove("XDG_RUNTIME_DIR");
            }
        }
    }
}

pub fn recover_gateway_lifecycle_environment(
    pid: u32,
) -> Result<GatewayLifecycleEnvironment, String> {
    #[cfg(target_os = "linux")]
    {
        let environ = fs::read(format!("/proc/{pid}/environ"))
            .map_err(|error| format!("could not read /proc/{pid}/environ: {error}"))?;
        let mut environment = lifecycle_environment_from_bytes(&environ).ok_or_else(|| {
            format!(
                "gateway PID {pid} exposes neither SWAGE_HOME nor HOME; its data root cannot be determined"
            )
        })?;
        if environment.has_relative_path() {
            let cwd = fs::read_link(format!("/proc/{pid}/cwd")).map_err(|error| {
                format!("cannot read the working directory of gateway PID {pid}: {error}")
            })?;
            environment.resolve_against(&cwd);
        }
        Ok(environment)
    }

    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        Err("gateway data-root recovery is not supported on this platform".to_string())
    }
}

pub async fn recover_configured_gateway_metadata(
    host: Option<&str>,
    port: Option<u16>,
) -> Option<RuntimeMetadata> {
    recover_configured_gateway_metadata_at(host, port, &RuntimeMetadata::metadata_path()).await
}

pub async fn recover_configured_gateway_metadata_at(
    host: Option<&str>,
    port: Option<u16>,
    metadata_path: &Path,
) -> Option<RuntimeMetadata> {
    let metadata = find_configured_gateway(host, port, metadata_path).await?;
    restore_metadata(&metadata, metadata_path);
    Some(metadata)
}

pub(super) fn is_gateway_process(pid: u32) -> bool {
    let executable = fs::read_link(format!("/proc/{pid}/exe")).ok();
    let current = std::env::current_exe().ok();
    let executable_matches = executable.as_ref().is_some_and(|path| {
        Some(path) == current.as_ref()
            || path.file_name() == Some(OsStr::new("swage"))
            || path.file_name() == Some(OsStr::new("swage (deleted)"))
    });
    if !executable_matches {
        return false;
    }
    fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|command| {
        let args: Vec<_> = command.split(|byte| *byte == 0).skip(1).collect();
        args.contains(&b"--server-mode".as_slice())
            || (args.starts_with(&[b"gateway".as_slice(), b"start"])
                || args.starts_with(&[b"gateway".as_slice(), b"restart"]))
                && args.contains(&b"--foreground".as_slice())
    })
}

pub(super) fn owns_gateway_listener(metadata: &RuntimeMetadata) -> bool {
    let address = metadata
        .address
        .strip_prefix("http://")
        .and_then(|address| address.parse::<std::net::SocketAddr>().ok());
    address.is_some_and(|address| {
        let inodes = listener_socket_inodes(&address.ip().to_string(), address.port());
        pid_owns_listener(metadata.pid, &inodes)
    })
}

/// Write recovered runtime metadata back to `metadata_path`, saying so where
/// it cannot be written.
pub fn restore_metadata(metadata: &RuntimeMetadata, metadata_path: &Path) {
    let restore = || -> std::io::Result<()> {
        let staging = metadata_path.with_file_name(format!(".recovered-{}", uuid::Uuid::new_v4()));
        metadata.save_to(&staging)?;
        let result = fs::hard_link(&staging, metadata_path);
        let _ = fs::remove_file(staging);
        match result {
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
            result => result,
        }
    };
    if let Err(error) = restore() {
        eprintln!("Gateway is running but runtime metadata could not be restored: {error}");
    }
}

/// The runtime metadata of a gateway serving at the configured address whose
/// metadata belongs at `metadata_path`, found without writing it back.
pub async fn find_configured_gateway(
    host: Option<&str>,
    port: Option<u16>,
    metadata_path: &Path,
) -> Option<RuntimeMetadata> {
    let host = host.unwrap_or(DEFAULT_HOST);
    let port = port.unwrap_or(DEFAULT_PORT);
    let bind = crate::startup::gateway_bind_address(host, port).ok()?;
    let mut connect = bind;
    if bind.ip().is_unspecified() {
        connect.set_ip(if bind.is_ipv4() {
            Ipv4Addr::LOCALHOST.into()
        } else {
            std::net::Ipv6Addr::LOCALHOST.into()
        });
    }
    let address = format!("http://{connect}");

    let pid = listener_pid(host, port)?;
    if !is_gateway_process(pid) || !metadata_belongs_to(pid, metadata_path) {
        return None;
    }
    let client = GatewayClient::from_local_address(&address).ok()?;
    if !matches!(
        tokio::time::timeout(std::time::Duration::from_secs(1), client.health()).await,
        Ok(Ok(()))
    ) {
        return None;
    }
    Some(RuntimeMetadata::new(pid, address))
}

/// The command may discover the same metadata through a relative path,
/// a root alias or a hard link. An unrelated copy cannot select a gateway.
fn metadata_belongs_to(pid: u32, path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Some(expected) = process_metadata_path(pid) else {
        return false;
    };
    if let (Ok(expected), Ok(actual)) = (fs::metadata(&expected), fs::metadata(path)) {
        return expected.dev() == actual.dev() && expected.ino() == actual.ino();
    }
    // Recovery looks for a file which no longer exists. Its parent and
    // filename still identify where the gateway would publish it.
    let location = |file: &Path| {
        let parent = file.parent()?.canonicalize().ok()?;
        Some(parent.join(file.file_name()?))
    };
    expected == path || location(&expected).is_some_and(|expected| Some(expected) == location(path))
}

pub(super) fn live_metadata(
    path: &Path,
) -> Result<Option<RuntimeMetadata>, swage_client::error::ClientError> {
    match RuntimeMetadata::load_from(path) {
        Ok(meta) => Ok((is_gateway_process(meta.pid)
            && owns_gateway_listener(&meta)
            && metadata_belongs_to(meta.pid, path))
        .then_some(meta)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(swage_client::error::ClientError::LocalFile {
            operation: "read gateway metadata from",
            path: path.to_owned(),
            source,
        }),
    }
}

pub(super) async fn find_running(
    host: Option<&str>,
    port: Option<u16>,
    root: &Path,
    metadata_path: &Path,
) -> Result<Option<RuntimeMetadata>, swage_client::error::ClientError> {
    if let Some(metadata) = live_metadata(metadata_path)? {
        return Ok(Some(metadata));
    }
    let installed = super::install::load_install_config_for_root(root)?.unwrap_or_default();
    Ok(find_configured_gateway(
        host.or(installed.host.as_deref()),
        port.or(installed.port),
        metadata_path,
    )
    .await)
}

/// A serving gateway can publish metadata even when its launch record is
/// missing or still says it is starting.
pub(super) fn observe_launch(
    directory: &Path,
    metadata_path: &Path,
    root: &Path,
    matches: impl Fn(&crate::launch::LaunchRecord) -> bool,
) -> Result<Option<crate::launch::Observed>, String> {
    use crate::launch::{Boundary, LaunchRecord, Observed, Phase, ProcessIdentity};
    let mut observed = LaunchRecord::observe(directory)
        .map_err(|error| {
            format!(
                "Cannot read the launch record in {}: {error}",
                directory.display()
            )
        })?
        .filter(|entry| matches(&entry.record));
    if observed
        .as_ref()
        .is_some_and(|entry| !entry.running || !matches!(entry.record.phase, Phase::Admitting))
    {
        return Ok(observed);
    }
    if let Some(metadata) = live_metadata(metadata_path).map_err(|error| error.to_string())?
        && let Ok(process) = ProcessIdentity::of(metadata.pid)
    {
        let ready = Phase::Ready {
            address: metadata.address,
        };
        if let Some(entry) = &mut observed {
            if entry.record.process == process {
                entry.record.phase = ready;
            }
        } else {
            let record = LaunchRecord {
                process,
                root: root.to_owned(),
                began_at: metadata.started_at,
                invocation: None,
                phase: ready,
                boundary: Boundary::After { carried_from: None },
            };
            if matches(&record) {
                observed = Some(Observed {
                    running: true,
                    record,
                });
            }
        }
    }
    Ok(observed)
}

fn listener_pid(host: &str, port: u16) -> Option<u32> {
    #[cfg(target_os = "linux")]
    {
        let inodes = listener_socket_inodes(host, port);
        if inodes.is_empty() {
            return None;
        }
        pid_owning_any_socket_inode(&inodes)
    }

    #[cfg(not(target_os = "linux"))]
    {
        let _ = (host, port);
        None
    }
}

#[cfg(target_os = "linux")]
fn listener_socket_inodes(host: &str, port: u16) -> HashSet<String> {
    let mut inodes = HashSet::new();
    collect_listener_socket_inodes(Path::new("/proc/net/tcp"), host, port, &mut inodes);
    collect_listener_socket_inodes(Path::new("/proc/net/tcp6"), host, port, &mut inodes);
    inodes
}

#[cfg(target_os = "linux")]
fn collect_listener_socket_inodes(
    table_path: &Path,
    host: &str,
    port: u16,
    inodes: &mut HashSet<String>,
) {
    let Ok(contents) = fs::read_to_string(table_path) else {
        return;
    };

    for line in contents.lines().skip(1) {
        let fields = line.split_whitespace().collect::<Vec<_>>();
        if fields.len() <= 9 || fields[3] != "0A" {
            continue;
        }
        let Some((local_host, local_port)) = parse_proc_net_local_address(fields[1]) else {
            continue;
        };
        if local_port == port && host_matches(host, local_host) {
            inodes.insert(fields[9].to_string());
        }
    }
}

#[cfg(target_os = "linux")]
fn parse_proc_net_local_address(value: &str) -> Option<(IpAddr, u16)> {
    let (host_hex, port_hex) = value.split_once(':')?;
    let port = u16::from_str_radix(port_hex, 16).ok()?;

    if host_hex.len() == 8 {
        let raw = u32::from_str_radix(host_hex, 16).ok()?;
        return Some((IpAddr::V4(Ipv4Addr::from(raw.to_ne_bytes())), port));
    }

    if host_hex.len() == 32 && host_hex.is_ascii() {
        let mut bytes = [0; 16];
        for (word, output) in bytes.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let start = word * 8;
            output.copy_from_slice(
                &u32::from_str_radix(&host_hex[start..start + 8], 16)
                    .ok()?
                    .to_ne_bytes(),
            );
        }
        return Some((IpAddr::V6(std::net::Ipv6Addr::from(bytes)), port));
    }

    None
}

#[cfg(target_os = "linux")]
fn host_matches(configured_host: &str, listener_host: IpAddr) -> bool {
    configured_host
        .trim_matches(['[', ']'])
        .parse::<IpAddr>()
        .is_ok_and(|configured| {
            configured == listener_host
                || (listener_host.is_unspecified()
                    && configured.is_ipv4() == listener_host.is_ipv4())
        })
}

#[cfg(target_os = "linux")]
fn pid_owning_any_socket_inode(inodes: &HashSet<String>) -> Option<u32> {
    fs::read_dir("/proc")
        .ok()?
        .flatten()
        .filter_map(|entry| entry.file_name().to_str()?.parse().ok())
        .find(|&pid| pid_owns_listener(pid, inodes))
}

#[cfg(target_os = "linux")]
fn pid_owns_listener(pid: u32, inodes: &HashSet<String>) -> bool {
    let Ok(descriptors) = fs::read_dir(format!("/proc/{pid}/fd")) else {
        return false;
    };
    descriptors
        .flatten()
        .filter_map(|entry| fs::read_link(entry.path()).ok())
        .any(|target| {
            target
                .to_str()
                .and_then(|target| target.strip_prefix("socket:["))
                .and_then(|inode| inode.strip_suffix(']'))
                .is_some_and(|inode| inodes.contains(inode))
        })
}

/// The bind a running gateway was started with on its own command line —
/// `--host` and `--port` as given to `gateway start`. Each is absent where
/// the gateway took it from configuration, or where its command line cannot
/// be read.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ExplicitBind {
    pub host: Option<String>,
    pub port: Option<u16>,
}

#[cfg(target_os = "linux")]
pub fn recover_explicit_bind(pid: u32) -> ExplicitBind {
    fs::read(format!("/proc/{pid}/cmdline"))
        .map(|cmdline| explicit_bind_from_cmdline(&cmdline))
        .unwrap_or_default()
}

#[cfg(not(target_os = "linux"))]
pub fn recover_explicit_bind(_pid: u32) -> ExplicitBind {
    ExplicitBind::default()
}

#[cfg(target_os = "linux")]
fn explicit_bind_from_cmdline(cmdline: &[u8]) -> ExplicitBind {
    let mut arguments = cmdline
        .split(|byte| *byte == 0)
        .map(|argument| String::from_utf8_lossy(argument).into_owned());
    let mut bind = ExplicitBind::default();
    while let Some(argument) = arguments.next() {
        let (flag, inline) = match argument.split_once('=') {
            Some((flag, value)) => (flag.to_owned(), Some(value.to_owned())),
            None => (argument, None),
        };
        match flag.as_str() {
            "--host" => bind.host = inline.or_else(|| arguments.next()),
            "--port" => {
                bind.port = inline
                    .or_else(|| arguments.next())
                    .and_then(|port| port.parse().ok());
            }
            _ => {}
        }
    }
    bind
}

#[cfg(target_os = "linux")]
fn process_metadata_path(pid: u32) -> Option<PathBuf> {
    recover_gateway_lifecycle_environment(pid)
        .ok()
        .map(|env| env.metadata_path())
}

#[cfg(not(target_os = "linux"))]
fn process_metadata_path(_pid: u32) -> Option<PathBuf> {
    None
}

#[cfg(target_os = "linux")]
pub(super) fn lifecycle_environment_from_bytes(
    environ: &[u8],
) -> Option<GatewayLifecycleEnvironment> {
    use std::os::unix::ffi::{OsStrExt, OsStringExt};

    let mut home = None;
    let mut swage_home = None;
    let mut swage_home_was_explicit = false;
    let mut xdg_runtime_dir = None;

    for entry in environ.split(|byte| *byte == 0) {
        let Some(separator) = entry.iter().position(|byte| *byte == b'=') else {
            continue;
        };
        let key = OsStr::from_bytes(&entry[..separator]);
        let value = OsString::from_vec(entry[separator + 1..].to_vec());
        if key == "HOME" {
            home = Some(PathBuf::from(value));
        } else if key == "SWAGE_HOME" {
            swage_home_was_explicit = true;
            if !value.is_empty() {
                swage_home = Some(PathBuf::from(value));
            }
        } else if key == "XDG_RUNTIME_DIR" && !value.is_empty() {
            xdg_runtime_dir = Some(PathBuf::from(value));
        }
    }

    if swage_home_was_explicit && swage_home.is_none() {
        return None;
    }
    let root = swage_home.or_else(|| {
        home.as_ref()
            .filter(|home| !home.as_os_str().is_empty())
            .map(|home| home.join(".swage"))
    })?;
    Some(GatewayLifecycleEnvironment {
        swage_home: root,
        swage_home_was_explicit,
        home,
        xdg_runtime_dir,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_relative_root_and_runtime_directory_use_the_gateway_working_directory() {
        use std::io::BufRead;
        use std::process::{Command, Stdio};

        let mut subprocess = Command::new("/bin/sh")
            .args(["-c", "printf 'ready\\n'; read -r finish"])
            .current_dir("/usr")
            .env("SWAGE_HOME", "state")
            .env("XDG_RUNTIME_DIR", "runtime")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut ready = String::new();
        std::io::BufReader::new(subprocess.stdout.take().unwrap())
            .read_line(&mut ready)
            .unwrap();
        assert_eq!(ready, "ready\n");
        let environment = recover_gateway_lifecycle_environment(subprocess.id());
        subprocess.kill().unwrap();
        subprocess.wait().unwrap();
        let environment = environment.unwrap();
        assert_eq!(environment.swage_home(), Path::new("/usr/state"));
        assert_eq!(environment.runtime_dir(), Some(Path::new("/usr/runtime")));
    }

    #[test]
    fn recovering_metadata_cannot_replace_a_published_record() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("metadata.json");
        RuntimeMetadata::new(22, "http://127.0.0.1:2".into())
            .save_to(&path)
            .unwrap();
        restore_metadata(
            &RuntimeMetadata::new(11, "http://127.0.0.1:1".into()),
            &path,
        );
        assert_eq!(RuntimeMetadata::load_from(&path).unwrap().pid, 22);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn explicit_bind_is_read_from_the_gateway_command_line() {
        // /proc/<pid>/cmdline: each argument followed by a NUL.
        let cmdline = |arguments: &[&str]| -> Vec<u8> {
            arguments
                .iter()
                .flat_map(|argument| argument.bytes().chain(std::iter::once(0)))
                .collect()
        };
        let spawned = cmdline(&[
            "/usr/bin/swage",
            "--server-mode",
            "gateway",
            "start",
            "--port",
            "18731",
            "--host",
            "0.0.0.0",
        ]);
        assert_eq!(
            explicit_bind_from_cmdline(&spawned),
            ExplicitBind {
                host: Some("0.0.0.0".into()),
                port: Some(18731),
            }
        );
        let foreground = cmdline(&["swage", "gateway", "start", "--foreground", "--port=4100"]);
        assert_eq!(
            explicit_bind_from_cmdline(&foreground),
            ExplicitBind {
                host: None,
                port: Some(4100),
            }
        );
        assert_eq!(
            explicit_bind_from_cmdline(&cmdline(&["swage", "--server-mode", "gateway", "start"])),
            ExplicitBind::default()
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn parses_ipv4_proc_net_address() {
        let parsed = parse_proc_net_local_address("0100007F:0BB8").unwrap();
        assert_eq!(parsed, (IpAddr::V4(Ipv4Addr::LOCALHOST), 3000));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn host_matching_respects_wildcard_and_exact_addresses() {
        assert!(host_matches("127.0.0.1", IpAddr::V4(Ipv4Addr::LOCALHOST)));
        assert!(host_matches("0.0.0.0", IpAddr::V4(Ipv4Addr::UNSPECIFIED)));
        assert!(host_matches("127.0.0.1", IpAddr::V4(Ipv4Addr::UNSPECIFIED)));
        assert!(!host_matches("127.0.0.1", "::".parse().unwrap()));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn lifecycle_environment_preserves_explicit_root_and_runtime_directory() {
        let environment = lifecycle_environment_from_bytes(
            b"HOME=/operator\0SWAGE_HOME=/data/swage\0XDG_RUNTIME_DIR=/run/user/1000\0",
        )
        .unwrap();

        assert_eq!(environment.swage_home, PathBuf::from("/data/swage"));
        assert_eq!(environment.home, Some(PathBuf::from("/operator")));
        assert_eq!(
            environment.metadata_path(),
            PathBuf::from("/data/swage/run/metadata.json")
        );
        assert_eq!(
            environment.xdg_runtime_dir,
            Some(PathBuf::from("/run/user/1000"))
        );

        let mut command = std::process::Command::new("swage");
        environment.apply_to_command(&mut command);
        let variables = command.get_envs().collect::<Vec<_>>();
        assert!(variables.contains(&(OsStr::new("SWAGE_HOME"), Some(OsStr::new("/data/swage")))));
        assert!(variables.contains(&(OsStr::new("HOME"), Some(OsStr::new("/operator")))));
        assert!(variables.contains(&(
            OsStr::new("XDG_RUNTIME_DIR"),
            Some(OsStr::new("/run/user/1000"))
        )));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn lifecycle_environment_materialises_the_effective_default_root() {
        let environment = lifecycle_environment_from_bytes(b"HOME=/operator\0").unwrap();

        assert_eq!(environment.swage_home, PathBuf::from("/operator/.swage"));
        assert_eq!(environment.home, Some(PathBuf::from("/operator")));
        assert_eq!(environment.xdg_runtime_dir, None);
        assert_eq!(
            environment.metadata_path(),
            PathBuf::from("/operator/.swage/run/metadata.json")
        );

        let mut command = std::process::Command::new("swage");
        environment.apply_to_command(&mut command);
        assert!(
            command
                .get_envs()
                .any(|entry| entry == (OsStr::new("SWAGE_HOME"), None))
        );
        assert!(
            command
                .get_envs()
                .any(|entry| entry == (OsStr::new("XDG_RUNTIME_DIR"), None))
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn lifecycle_environment_uses_xdg_metadata_without_explicit_root() {
        let environment =
            lifecycle_environment_from_bytes(b"HOME=/operator\0XDG_RUNTIME_DIR=/run/user/1000\0")
                .unwrap();

        assert_eq!(environment.swage_home, PathBuf::from("/operator/.swage"));
        assert_eq!(
            environment.metadata_path(),
            PathBuf::from("/run/user/1000/swage/metadata.json")
        );

        let mut command = std::process::Command::new("swage");
        environment.apply_to_command(&mut command);
        assert!(
            command
                .get_envs()
                .any(|entry| entry == (OsStr::new("SWAGE_HOME"), None))
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn lifecycle_environment_rejects_unknown_data_root() {
        assert_eq!(lifecycle_environment_from_bytes(b"PATH=/usr/bin\0"), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn lifecycle_environment_rejects_empty_explicit_root() {
        assert_eq!(
            lifecycle_environment_from_bytes(b"HOME=/operator\0SWAGE_HOME=\0"),
            None
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn lifecycle_environment_removes_home_when_the_gateway_did_not_have_one() {
        let environment = lifecycle_environment_from_bytes(b"SWAGE_HOME=/data/swage\0").unwrap();

        assert_eq!(environment.home, None);

        let mut command = std::process::Command::new("swage");
        environment.apply_to_command(&mut command);
        assert!(
            command
                .get_envs()
                .any(|entry| entry == (OsStr::new("HOME"), None))
        );
    }
}
