//! Launch an installed gateway on the listener held by the system manager.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::net::{IpAddr, TcpListener};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::{
    DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt, chown, symlink,
};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Deserialize;
use sha2::{Digest, Sha256};
use swage_protocol::client::question::LocationAccess;
use swage_sandbox::launcher::supervisor::{
    CodexPlacement, GatewayGeneration, ManagedExport, OpenToolNetwork, PlacementExports,
    RegisteredExport, RegisteredToolWorker, ToolSubnets, WorkerIdMap,
};
use tokio::net::UnixListener;
use tokio::process::Command;

pub(crate) mod launch;

const RUN_DIRECTORY: &str = "/run/swage-launch";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Installation {
    operator_uid: u32,
    operator_gid: u32,
    operator_home: PathBuf,
    operator_state_home: Option<PathBuf>,
    #[serde(default)]
    chromium: ChromiumPrograms,
    codex: Option<CodexInstallation>,
    data_directory: PathBuf,
    runtime_directory: PathBuf,
    tool_uid: u32,
    tool_gid: u32,
    tool_runtime: PathBuf,
    exports: Vec<Export>,
    #[serde(default)]
    managed_exports: Vec<ManagedExportConfig>,
    uplink: Option<Uplink>,
    #[serde(default)]
    control_aliases: Vec<IpAddr>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CodexInstallation {
    directory: PathBuf,
    /// Every file in the pinned distribution, keyed by its relative path.
    sha256: BTreeMap<PathBuf, String>,
    service_uid: u32,
    service_gid: u32,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ChromiumPrograms {
    default: Option<PathBuf>,
    #[serde(default)]
    named: BTreeMap<String, PathBuf>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Export {
    visible: PathBuf,
    backing: PathBuf,
    access: LocationAccess,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ManagedExportConfig {
    visible: PathBuf,
    backing: PathBuf,
    #[serde(default)]
    operator_only: Vec<PathBuf>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Uplink {
    interface: String,
    subnets: Vec<Subnet>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Subnet {
    ipv4: Option<std::net::Ipv4Addr>,
    ipv6: Option<std::net::Ipv6Addr>,
}

/// Run the root service for one gateway generation. Its socket unit retains
/// the original origin through service restarts.
pub async fn run(config: &Path) -> io::Result<()> {
    // SAFETY: geteuid takes no arguments.
    if unsafe { libc::geteuid() } != 0 {
        return Err(refused("the installation supervisor requires root"));
    }
    // SAFETY: changing the dedicated supervisor process's supplementary
    // groups leaves children with only their configured primary group.
    if unsafe { libc::setgroups(0, std::ptr::null()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let origin = Arc::new(activation_listener()?);
    let address = origin.local_addr()?;
    let mut config_text = String::new();
    owned_file(config)?.read_to_string(&mut config_text)?;
    let installation: Installation = toml::from_str(&config_text).map_err(io::Error::other)?;
    let directory = prepare_directory()?;
    let _lock = lock_directory(directory)?;
    let policy_path = installation.policy_directory()?;
    let policy_directory = policy_path
        .as_ref()
        .map(|path| {
            OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
                .open(path)
        })
        .transpose()?;
    let codex = installation.codex_placement(directory, policy_path.as_deref())?;
    let codex_enabled = codex.is_some();
    if policy_path.is_some() {
        use swage_sandbox::launcher::{ToolPlacement, supervisor::verify_worker_unit};
        let probe = ToolPlacement::new(uuid::Uuid::nil());
        verify_worker_unit(&probe.relaxed_worker_unit(), &probe)?;
        if codex_enabled {
            verify_worker_unit(&probe.codex_app_server_unit(), &probe)?;
        }
    }
    let tools = Arc::new(installation.tool_worker(codex)?);
    let (origins, origin_path) = Endpoint::bind(directory, "supervisor.sock", &installation)?;
    let (placements, placement_path) = Endpoint::bind(directory, "placement.sock", &installation)?;
    let excluded = installation
        .control_aliases
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(" ");
    let mut command = Command::new(std::env::current_exe()?);
    command
        .args([
            "--server-mode",
            "gateway",
            "start",
            "--host",
            &address.ip().to_string(),
            "--port",
            &address.port().to_string(),
        ])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", &installation.operator_home)
        .env("SWAGE_HOME", &installation.data_directory)
        .env("XDG_RUNTIME_DIR", &installation.runtime_directory)
        .env(super::SUPERVISOR_SOCKET_ENV, &origin_path.0)
        .env("SWAGE_PLACEMENT_SOCKET", &placement_path.0)
        .env("SWAGE_PLACEMENT_CONTROL_ALIASES", excluded)
        .current_dir(&installation.operator_home)
        .uid(installation.operator_uid)
        .gid(installation.operator_gid)
        .kill_on_drop(true);
    if let Some(state_home) = &installation.operator_state_home {
        command
            .env("XDG_STATE_HOME", state_home)
            .env(super::POLICY_DIRECTORY_ENV, "1");
    }
    if codex_enabled {
        command.env(super::CODEX_INSTALLED_ENV, "1");
    }
    let mut child = command.spawn()?;
    let pid = child
        .id()
        .ok_or_else(|| io::Error::other("gateway exited before registration"))?;
    let generation = GatewayGeneration::new(pid, installation.operator_uid)?;
    let gateway = Arc::new(match policy_directory {
        Some(directory) => generation.with_policy_directory(directory)?,
        None => generation,
    });

    let supervisor = tools.serve_generation(gateway, origin, origins, placements);
    tokio::pin!(supervisor);
    tokio::select! {
        result = &mut supervisor => result?,
        () = crate::shutdown::graceful_shutdown() => {
            // SAFETY: the supervisor owns this child and has not reaped it.
            let result = unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
            if result != 0 && io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH) {
                return Err(io::Error::last_os_error());
            }
            supervisor.await?;
        }
    }
    let status = child.wait().await?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "the installed gateway ended with {status}"
        )))
    }
}

impl Installation {
    fn policy_directory(&self) -> io::Result<Option<PathBuf>> {
        use swage_client::pairing::operator::{DIRECTORY, OperatorPairings};

        let Some(state_home) = &self.operator_state_home else {
            return Ok(None);
        };
        let canonical = state_home.canonicalize()?;
        if state_home != &canonical || !state_home.is_absolute() {
            return Err(refused(
                "operator state home must be the canonical installation path",
            ));
        }
        for path in canonical.ancestors() {
            let metadata = fs::symlink_metadata(path)?;
            if !metadata.is_dir()
                || (metadata.uid() != 0 && metadata.uid() != self.operator_uid)
                || metadata.mode() & 0o022 != 0
            {
                return Err(refused("operator state has a replaceable ancestor"));
            }
        }
        let device = fs::metadata(&canonical)?.dev();
        let paths_overlap =
            |left: &Path, right: &Path| left.starts_with(right) || right.starts_with(left);
        for export in &self.exports {
            if fs::metadata(&export.backing)?.dev() == device
                || paths_overlap(&canonical, &export.visible.canonicalize()?)
                || paths_overlap(&canonical, &export.backing.canonicalize()?)
            {
                return Err(refused(
                    "a direct export can alias the operator state filesystem",
                ));
            }
        }
        for export in &self.managed_exports {
            if paths_overlap(&canonical, &export.visible.canonicalize()?)
                || paths_overlap(&canonical, &export.backing.canonicalize()?)
            {
                return Err(refused(
                    "a managed export overlaps the operator state directory",
                ));
            }
        }
        let mut directory = canonical;
        for component in Path::new(DIRECTORY) {
            directory.push(component);
            self.provision_private_directory(&directory)?;
        }
        let slot = OperatorPairings::installation_slot(&directory, &self.data_directory)?
            .with_extension("policy");
        self.provision_private_directory(&slot)?;
        self.provision_chromium(&slot)?;
        self.provision_git(&slot)?;
        Ok(Some(slot))
    }

    fn provision_chromium(&self, policy: &Path) -> io::Result<()> {
        use crate::operator_policy::host_program::named_slot;
        let catalogue = policy.join("host-programs");
        let chromium = catalogue.join("chromium");
        self.provision_private_directory(&catalogue)?;
        self.provision_private_directory(&chromium)?;
        let mut programs = BTreeMap::new();
        for (name, entry) in &self.chromium.named {
            programs.insert(named_slot(name), self.verify_host_executable(entry)?);
        }
        if let Some(entry) = &self.chromium.default {
            programs.insert("default".to_owned(), self.verify_host_executable(entry)?);
        }
        // This private directory is projected exclusively from the installation
        // catalogue. Removing a role from the service configuration removes
        // its executable at the next generation.
        for entry in fs::read_dir(&chromium)? {
            let entry = entry?;
            if !entry.file_type()?.is_symlink() {
                return Err(refused("host program catalogue contains an invalid slot"));
            }
            fs::remove_file(entry.path())?;
        }
        for (slot, entry) in programs {
            symlink(entry, chromium.join(slot))?;
        }
        Ok(())
    }

    fn provision_git(&self, policy: &Path) -> io::Result<()> {
        for role in ["git", "ssh-keygen", "gpg"] {
            let catalogue = policy.join("host-programs").join(role);
            self.provision_private_directory(&catalogue)?;
            let slot = catalogue.join("default");
            match fs::symlink_metadata(&slot) {
                Ok(metadata) if metadata.file_type().is_symlink() => fs::remove_file(&slot)?,
                Ok(_) => return Err(refused("host Git catalogue contains an invalid slot")),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
            let entry = Path::new("/usr/bin").join(role);
            if role == "git" || entry.exists() {
                symlink(self.verify_host_executable(&entry)?, slot)?;
            }
        }
        let git = policy.join("git");
        self.provision_private_directory(&git)?;
        for child in ["empty", "home", "placements", "workspaces"] {
            self.provision_private_directory(&git.join(child))?;
        }
        Ok(())
    }

    fn verify_host_executable(&self, entry: &Path) -> io::Result<PathBuf> {
        if !entry.is_absolute() {
            return Err(refused("a host program needs an absolute installed entry"));
        }
        let path = entry.canonicalize()?;
        let file = owned_file(&path)?;
        let metadata = file.metadata()?;
        if metadata.mode() & 0o111 == 0 {
            return Err(refused("a host program slot needs an executable file"));
        }
        for parent in path.ancestors().skip(1) {
            let metadata = fs::symlink_metadata(parent)?;
            if !metadata.is_dir() || metadata.uid() != 0 || metadata.mode() & 0o022 != 0 {
                return Err(refused("a host program has a replaceable ancestor"));
            }
        }
        for (backing, visible) in self
            .exports
            .iter()
            .map(|export| (&export.backing, &export.visible))
            .chain(
                self.managed_exports
                    .iter()
                    .map(|export| (&export.backing, &export.visible)),
            )
        {
            if fs::metadata(backing)?.dev() == metadata.dev()
                || path.starts_with(backing.canonicalize()?)
                || path.starts_with(visible.canonicalize()?)
            {
                return Err(refused("a host program overlaps a tool export"));
            }
        }
        Ok(path)
    }

    fn provision_private_directory(&self, path: &Path) -> io::Result<()> {
        match fs::DirBuilder::new().mode(0o700).create(path) {
            Ok(()) => chown(path, Some(self.operator_uid), Some(self.operator_gid))?,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        let metadata = fs::symlink_metadata(path)?;
        if !metadata.is_dir()
            || metadata.uid() != self.operator_uid
            || metadata.mode() & 0o7777 != 0o700
        {
            return Err(refused("operator policy requires an owner-only directory"));
        }
        Ok(())
    }

    fn codex_placement(
        &self,
        launch_directory: &Path,
        policy: Option<&Path>,
    ) -> io::Result<Option<Arc<CodexPlacement>>> {
        let Some(installation) = &self.codex else {
            return Ok(None);
        };
        let policy = policy.ok_or_else(|| refused("Codex needs private operator state"))?;
        if self.uplink.is_none()
            || [0, self.operator_uid, self.tool_uid].contains(&installation.service_uid)
            || [0, self.operator_gid, self.tool_gid].contains(&installation.service_gid)
        {
            return Err(refused(
                "Codex needs its own non-root account and private uplink",
            ));
        }
        let state = policy.join("codex-state");
        self.provision_private_directory(&state)?;
        let runtime = installation.pin_distribution(launch_directory)?;
        Ok(Some(Arc::new(CodexPlacement::new(
            runtime,
            state,
            WorkerIdMap {
                operator_uid: self.operator_uid,
                operator_gid: self.operator_gid,
                tool_uid: installation.service_uid,
                tool_gid: installation.service_gid,
            },
        ))))
    }

    fn tool_worker(&self, codex: Option<Arc<CodexPlacement>>) -> io::Result<RegisteredToolWorker> {
        if self.operator_uid == 0
            || self.operator_gid == 0
            || self.tool_uid == 0
            || self.tool_gid == 0
            || self.operator_uid == self.tool_uid
            || self.operator_gid == self.tool_gid
        {
            return Err(refused(
                "the operator and tool accounts must be separate non-root identities",
            ));
        }
        if [
            &self.operator_home,
            &self.data_directory,
            &self.runtime_directory,
            &self.tool_runtime,
        ]
        .iter()
        .any(|path| !path.is_absolute())
        {
            return Err(refused("the installation paths must be absolute"));
        }
        let ids = WorkerIdMap {
            operator_uid: self.operator_uid,
            operator_gid: self.operator_gid,
            tool_uid: self.tool_uid,
            tool_gid: self.tool_gid,
        };
        let registered = self
            .exports
            .iter()
            .map(|export| {
                let backing = OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
                    .open(&export.backing)?;
                RegisteredExport::new(export.visible.clone(), backing, export.access)
            })
            .collect::<io::Result<Vec<_>>>()?;
        let mut managed = Vec::new();
        for (index, export) in self.managed_exports.iter().enumerate() {
            let backing = export.backing.canonicalize()?;
            let metadata = fs::metadata(&backing)?;
            // Keep raw registered views away from the filesystem that holds
            // a managed backing tree, including through alternate mounts.
            for raw in &self.exports {
                if fs::metadata(&raw.backing)?.dev() == metadata.dev()
                    || export.visible.starts_with(&raw.visible)
                    || raw.visible.starts_with(&export.visible)
                {
                    return Err(refused("a raw export overlaps a managed filesystem"));
                }
            }
            for other in &self.managed_exports[..index] {
                let other_backing = other.backing.canonicalize()?;
                if fs::metadata(&other_backing)?.dev() == metadata.dev()
                    || export.visible.starts_with(&other.visible)
                    || other.visible.starts_with(&export.visible)
                {
                    return Err(refused(
                        "managed exports must have independent backing filesystems and mountpoints",
                    ));
                }
            }
            managed.push(ManagedExport::mount(
                &backing,
                export.visible.clone(),
                &export.operator_only,
                ids,
            )?);
        }
        let exports = PlacementExports {
            registered,
            managed,
        };
        let open_network = self
            .uplink
            .as_ref()
            .map(|uplink| {
                OpenToolNetwork::new(
                    uplink.interface.clone(),
                    self.control_aliases.clone(),
                    uplink
                        .subnets
                        .iter()
                        .map(|subnet| ToolSubnets {
                            ipv4: subnet.ipv4,
                            ipv6: subnet.ipv6,
                        })
                        .collect(),
                )
                .map(Arc::new)
            })
            .transpose()?;
        Ok(RegisteredToolWorker {
            exports,
            runtime: self.tool_runtime.clone(),
            plugins: self.data_directory.join(crate::plugin::PLUGINS_DIR),
            ids,
            open_network,
            codex,
        })
    }
}

impl CodexInstallation {
    fn pin_distribution(&self, launch_directory: &Path) -> io::Result<tempfile::TempDir> {
        use std::io::{Seek, Write};
        use std::path::Component;

        if !self.directory.is_absolute()
            || ["bin/codex", "bin/codex-exec-server"]
                .iter()
                .any(|entry| !self.sha256.contains_key(Path::new(entry)))
        {
            return Err(refused(
                "the Codex distribution must name both installed entry points",
            ));
        }
        let runtime = tempfile::Builder::new()
            .prefix("codex-runtime-")
            .tempdir_in(launch_directory)?;
        for (relative, digest) in &self.sha256 {
            if relative.as_os_str().is_empty()
                || relative
                    .components()
                    .any(|part| !matches!(part, Component::Normal(_)))
                || digest.len() != 64
            {
                return Err(refused("invalid Codex distribution manifest entry"));
            }
            let mut source = owned_file(&self.directory.join(relative))?;
            let destination = runtime.path().join(relative);
            fs::create_dir_all(destination.parent().expect("runtime entry parent"))?;
            let mut copy = OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(destination)?;
            io::copy(&mut source, &mut copy)?;
            copy.flush()?;
            copy.rewind()?;
            let mut hash = Sha256::new();
            let mut buffer = [0; 32 * 1024];
            loop {
                let length = copy.read(&mut buffer)?;
                if length == 0 {
                    break;
                }
                hash.update(&buffer[..length]);
            }
            let pinned: String = hash
                .finalize()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect();
            if !pinned.eq_ignore_ascii_case(digest) {
                return Err(refused(
                    "the pinned Codex file does not match its installation digest",
                ));
            }
            let mode = if source.metadata()?.mode() & 0o111 != 0 {
                0o555
            } else {
                0o444
            };
            if matches!(
                relative.to_str(),
                Some("bin/codex" | "bin/codex-exec-server")
            ) && mode != 0o555
            {
                return Err(refused("the pinned Codex entry point is not executable"));
            }
            copy.set_permissions(fs::Permissions::from_mode(mode))?;
        }
        fs::set_permissions(runtime.path(), fs::Permissions::from_mode(0o555))?;
        Ok(runtime)
    }
}

fn activation_listener() -> io::Result<TcpListener> {
    let pid = std::process::id().to_string();
    if std::env::var("LISTEN_PID").as_deref() != Ok(pid.as_str())
        || std::env::var("LISTEN_FDS").as_deref() != Ok("1")
    {
        return Err(refused(
            "the system manager must supply one reserved listener",
        ));
    }
    const LISTEN_FD: libc::c_int = 3;
    // SAFETY: F_SETFD validates the inherited descriptor and takes an integer flag.
    if unsafe { libc::fcntl(LISTEN_FD, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the service manager transferred ownership of this descriptor.
    let listener = TcpListener::from(unsafe { OwnedFd::from_raw_fd(LISTEN_FD) });
    let mut option = 0 as libc::c_int;
    let mut length = std::mem::size_of_val(&option) as libc::socklen_t;
    // SAFETY: SO_ACCEPTCONN writes one integer to option.
    let result = unsafe {
        libc::getsockopt(
            listener.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_ACCEPTCONN,
            (&raw mut option).cast(),
            &raw mut length,
        )
    };
    if result != 0 || option != 1 {
        return Err(refused(
            "the activation descriptor must be a listening socket",
        ));
    }
    Ok(listener)
}

fn prepare_directory() -> io::Result<&'static Path> {
    let directory = Path::new(RUN_DIRECTORY);
    if let Err(error) = fs::DirBuilder::new().mode(0o755).create(directory)
        && error.kind() != io::ErrorKind::AlreadyExists
    {
        return Err(error);
    }
    let metadata = fs::symlink_metadata(directory)?;
    if !metadata.is_dir() || metadata.uid() != 0 || metadata.mode() & 0o022 != 0 {
        return Err(refused("the runtime directory must be controlled by root"));
    }
    Ok(directory)
}

fn lock_directory(directory: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(directory.join("supervisor.lock"))?;
    check_owned(&file)?;
    // SAFETY: file owns the descriptor for the lifetime of the lock.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(file)
}

fn owned_file(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    check_owned(&file)?;
    Ok(file)
}

fn check_owned(file: &File) -> io::Result<()> {
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.uid() != 0
        || metadata.mode() & 0o022 != 0
        || metadata.nlink() != 1
    {
        return Err(refused("the supervisor requires a root-controlled file"));
    }
    Ok(())
}

struct Endpoint(PathBuf);

impl Endpoint {
    fn bind(
        directory: &Path,
        name: &str,
        installation: &Installation,
    ) -> io::Result<(UnixListener, Self)> {
        let path = directory.join(name);
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.file_type().is_socket() => fs::remove_file(&path)?,
            Ok(_) => return Err(refused("a supervisor socket path is already occupied")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let listener = UnixListener::bind(&path)?;
        let endpoint = Self(path);
        fs::set_permissions(&endpoint.0, fs::Permissions::from_mode(0o600))?;
        chown(
            &endpoint.0,
            Some(installation.operator_uid),
            Some(installation.operator_gid),
        )?;
        Ok((listener, endpoint))
    }
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_file(&self.0) {
            tracing::warn!(%error, "could not remove a gateway supervisor socket");
        }
    }
}

fn refused(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, message)
}
