//! Lifecycle of a source launch and its namespace supervisor.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::{
    DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt, chown, symlink,
};
use std::os::unix::net::UnixStream as Lease;
use std::path::{Path, PathBuf};
use std::process::{Command as HostCommand, Stdio};

use swage_client::pairing::operator::{OperatorPairings, state_home};
use swage_sandbox::first_run::FirstRunResources;
use swage_sandbox::launcher::supervisor::{
    ManagedExport, OpenToolNetwork, PlacementExports, RegisteredToolWorker, WorkerIdMap,
};
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, UnixListener, UnixStream};
use tokio::process::Command;

use super::isolated_origin::IsolatedOrigin;

const CONTROL: &str = "/run/swage-launch";
const TOOL_ID: u32 = 62001;

pub(crate) struct SourceSlot {
    pub(crate) root: PathBuf,
    pub(crate) pairings: OperatorPairings,
    pub(crate) policy: PathBuf,
    pub(crate) socket: PathBuf,
    pub(crate) log: PathBuf,
}

impl SourceSlot {
    pub(crate) fn find(provision: bool) -> io::Result<Self> {
        let root = swage_config::discovery::effective_root_path();
        let state = state_home()?;
        let pairings = if provision {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&root)?;
            if state.starts_with(&root) || root.starts_with(&state) {
                return Err(io::Error::other(
                    "Swage data and operator state must be disjoint",
                ));
            }
            OperatorPairings::provision(&state)?
        } else {
            OperatorPairings::open(&state)?
        };
        let root = root.canonicalize()?;
        let policy = pairings
            .installation_credential(&root)?
            .path()
            .with_extension("policy");
        let slot = pairings.bootstrap_socket(&root)?;
        let socket = slot.with_extension("keeper");
        let log = slot.with_extension("log");
        Ok(Self {
            root,
            pairings,
            policy,
            socket,
            log,
        })
    }

    pub(crate) async fn keeper(&self) -> io::Result<(String, u32)> {
        use tokio::io::AsyncReadExt;
        let stream = UnixStream::connect(&self.socket).await?;
        let peer = stream.peer_cred()?;
        if peer.uid() != current_uid() {
            return Err(io::Error::other(
                "the source keeper must belong to the operator",
            ));
        }
        let pid = peer
            .pid()
            .and_then(|pid| u32::try_from(pid).ok())
            .ok_or_else(|| io::Error::other("no keeper PID"))?;
        let mut origin = String::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            stream.take(128).read_to_string(&mut origin),
        )
        .await??;
        if !swage_client::pairing::isolated_endpoint(&origin).is_some_and(|_| {
            swage_client::pairing::origin(&origin).is_ok_and(|canonical| canonical == origin)
        }) {
            return Err(io::Error::other("invalid source keeper origin"));
        }
        Ok((origin, pid))
    }
}

pub async fn keeper(port: u16) -> io::Result<()> {
    let slot = SourceSlot::find(true)?;
    private_directory(&slot.policy)?;
    let policy = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
        .open(&slot.policy)?;
    let held = IsolatedOrigin::reserve(policy, port)?;
    let ids = SubordinateIds::reserve()?;
    let state = state_home()?.canonicalize()?;
    ensure_safe_root(&slot.root, &state)?;

    // The policy lock fences a replacement from the old verifier. It also
    // lets the replacement reclaim staging left by an abruptly lost keeper.
    let staging_parent = slot.policy.join("source-stage");
    match fs::symlink_metadata(&staging_parent) {
        Ok(metadata) if metadata.is_dir() => {
            make_staging_removable(&staging_parent)?;
            fs::remove_dir_all(&staging_parent)?;
        }
        Ok(_) => return Err(io::Error::other("source staging path is occupied")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    private_directory(&staging_parent)?;
    let staged = tempfile::Builder::new()
        .prefix("generation-")
        .tempdir_in(&staging_parent)?;
    let runtime = staged.path().join("runtime");
    stage_runtime(&runtime)?;
    let work = tempfile::Builder::new()
        .prefix(".swage-overlay-")
        .tempdir_in(
            slot.root
                .parent()
                .ok_or_else(|| io::Error::other("data root needs a parent"))?,
        )?;

    let registration = Registration::bind(&slot.socket)?;
    let listener = TcpListener::from_std(held.listener.try_clone()?)?;
    let activation = tokio::io::unix::AsyncFd::new(listener.into_std()?)?;
    let mut child = None;
    let shutdown = crate::shutdown::graceful_shutdown();
    tokio::pin!(shutdown);
    loop {
        tokio::select! {
            socket = registration.listener.accept() => {
                let (mut socket, _) = socket?;
                if socket.peer_cred()?.uid() == current_uid() {
                    let _ = socket.write_all(held.origin.as_bytes()).await;
                }
            }
            ready = activation.readable(), if child.is_none() => {
                ready?.clear_ready();
                child = Some(launch_namespace(&slot, &runtime, work.path(), &ids, &held)?);
            }
            result = wait_generation(&mut child), if child.is_some() => {
                let status = result?;
                child = None;
                if !status.success() {
                    return Err(io::Error::other(format!("isolated gateway supervisor exited with {status}")));
                }
            }
            () = &mut shutdown => break,
        }
    }
    if let Some((mut supervisor, lease)) = child {
        drop(lease);
        supervisor.wait().await?;
    }
    Ok(())
}

async fn wait_generation(
    child: &mut Option<(tokio::process::Child, Lease)>,
) -> io::Result<std::process::ExitStatus> {
    match child {
        Some((child, _)) => child.wait().await,
        None => std::future::pending().await,
    }
}

fn launch_namespace(
    slot: &SourceSlot,
    runtime: &Path,
    work: &Path,
    ids: &SubordinateIds,
    origin: &IsolatedOrigin,
) -> io::Result<(tokio::process::Child, Lease)> {
    let namespace_inputs = origin.for_gateway()?;
    let (mut lease, channel) = Lease::pair()?;
    lease.write_all(namespace_inputs.paired_credential.as_bytes())?;
    let (uid, gid) = (current_uid(), current_gid());
    let fds = [
        channel.as_raw_fd(),
        namespace_inputs.listener.as_raw_fd(),
        namespace_inputs.ipv6_guard.as_raw_fd(),
        namespace_inputs.policy_directory.as_raw_fd(),
        ids.lock.as_raw_fd(),
    ];
    let arguments = fds.map(|fd| fd.to_string());
    let binary = runtime.join("usr/bin/swage");
    let mut command = Command::new("/usr/bin/unshare");
    command
        .args([
            "--user",
            "--mount",
            "--propagation=private",
            "--setuid=0",
            "--setgid=0",
        ])
        .args([
            format!("--map-users=0:{}:1", ids.uid),
            format!("--map-users={uid}:{uid}:1"),
            format!("--map-users={TOOL_ID}:{}:1", ids.uid + 1),
            format!("--map-groups=0:{}:1", ids.gid),
            format!("--map-groups={gid}:{gid}:1"),
            format!("--map-groups={TOOL_ID}:{}:1", ids.gid + 1),
        ])
        .arg("--")
        .arg(binary)
        .arg("--source-supervisor")
        .arg(uid.to_string())
        .arg(gid.to_string())
        .arg(runtime)
        .arg(work)
        .arg(&slot.policy)
        .arg(&namespace_inputs.origin)
        .args(arguments)
        .env("SWAGE_HOME", &slot.root)
        .current_dir("/")
        .env("XDG_STATE_HOME", state_home()?.canonicalize()?)
        .stdin(Stdio::null())
        .kill_on_drop(true);
    // SAFETY: only async-signal-safe descriptor operations run before exec.
    unsafe {
        command.pre_exec(move || set_cloexec(&fds, 0));
    }
    Ok((command.spawn()?, lease))
}

pub async fn supervisor(arguments: &[String]) -> io::Result<()> {
    let [
        uid,
        gid,
        runtime,
        work,
        policy_path,
        origin,
        lease,
        listen,
        v6,
        directory,
        allocation,
    ] = arguments
    else {
        return Err(io::Error::other(
            "incomplete source supervisor registration",
        ));
    };
    let uid = uid.parse().map_err(io::Error::other)?;
    let gid = gid.parse().map_err(io::Error::other)?;
    if current_uid() != 0 || uid == 0 || uid == TOOL_ID || gid == 0 || gid == TOOL_ID {
        return Err(io::Error::other("isolated worker identities are invalid"));
    }
    // SAFETY: this dedicated supervisor sets the mask before creating any
    // cross-identity mount paths. Private directories and sockets set their
    // own restricted modes.
    unsafe { libc::umask(0o022) };
    // SAFETY: this dedicated process drops supplementary groups before
    // starting the gateway or any tool placement.
    if unsafe { libc::setgroups(0, std::ptr::null()) } == -1 {
        return Err(io::Error::last_os_error());
    }
    let fd = |text: &str| text.parse::<RawFd>().map_err(io::Error::other);
    let fds = [
        fd(lease)?,
        fd(listen)?,
        fd(v6)?,
        fd(directory)?,
        fd(allocation)?,
    ];
    if fds
        .iter()
        .enumerate()
        .any(|(index, fd)| *fd < 3 || fds[..index].contains(fd))
    {
        return Err(io::Error::other("invalid source handoff descriptors"));
    }
    set_cloexec(&fds, libc::FD_CLOEXEC)?;
    // SAFETY: the keeper transferred five distinct opened descriptors.
    let [lease, listener, ipv6, policy, _allocation] =
        fds.map(|fd| unsafe { OwnedFd::from_raw_fd(fd) });
    let mut lease = Lease::from(lease);
    let mut credential = [0; 64];
    lease.read_exact(&mut credential)?;
    let credential = String::from_utf8(credential.to_vec()).map_err(io::Error::other)?;
    lease.set_nonblocking(true)?;
    let lease = UnixStream::from_std(lease)?;

    let listener = std::net::TcpListener::from(listener);
    let port = listener.local_addr()?.port();
    let policy = File::from(policy);
    let root = swage_config::discovery::effective_root_path();
    let policy_path = Path::new(policy_path);
    let meta = policy.metadata()?;
    let named = fs::symlink_metadata(policy_path)?;
    if !named.is_dir()
        || meta.ino() != named.ino()
        || meta.dev() != named.dev()
        || meta.uid() != uid
    {
        return Err(io::Error::other(
            "source policy directory does not match the handoff",
        ));
    }
    let runtime = Path::new(runtime);
    let control = Path::new(CONTROL);
    prepare_control(control)?;
    setup_tools(&root, Path::new(work), control, uid, gid)?;
    provision_host_programs(policy_path, runtime, uid, gid)?;
    let worker_runtime = pinned_runtime(runtime, &control.join("runtime"))?;
    let ids = WorkerIdMap {
        operator_uid: uid,
        operator_gid: gid,
        tool_uid: TOOL_ID,
        tool_gid: TOOL_ID,
    };
    let export = ManagedExport::mount(&control.join("storage/backing"), root.clone(), &[], ids)?;
    let aliases = host_addresses()?;
    let open_network = OpenToolNetwork::isolated(aliases.clone())?;
    let resources = FirstRunResources::new(
        RegisteredToolWorker {
            exports: PlacementExports {
                managed: vec![export],
                registered: Vec::new(),
            },
            runtime: worker_runtime,
            plugins: root.join(crate::plugin::PLUGINS_DIR),
            ids,
            open_network: Some(open_network),
            codex: None,
            isolated: true,
        },
        listener,
        policy,
    )?
    .with_isolated_pairing(ipv6, credential);
    let origins = endpoint(&control.join("origin.sock"), uid, gid)?;
    let placements = endpoint(&control.join("placement.sock"), uid, gid)?;
    let parent = std::process::id();
    let mut command = Command::new(runtime.join("usr/bin/swage"));
    command
        .args([
            "--server-mode",
            "gateway",
            "start",
            "--host",
            "127.0.0.1",
            "--port",
            &port.to_string(),
        ])
        .env(super::SUPERVISOR_SOCKET_ENV, control.join("origin.sock"))
        .env("SWAGE_PLACEMENT_SOCKET", control.join("placement.sock"))
        .env(
            "SWAGE_PLACEMENT_CONTROL_ALIASES",
            aliases
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(" "),
        )
        .env(super::POLICY_DIRECTORY_ENV, "1")
        .env("SWAGE_ISOLATED_ORIGIN", origin)
        .uid(uid)
        .gid(gid)
        .kill_on_drop(true);
    // SAFETY: only prctl and getppid run before exec. Dropping UID clears
    // parent-death state, so install the signal after the identity change.
    unsafe {
        command.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::getppid().cast_unsigned() != parent {
                return Err(io::Error::from_raw_os_error(libc::ECHILD));
            }
            Ok(())
        });
    }
    let mut child = command.spawn()?;
    let pid = child
        .id()
        .ok_or_else(|| io::Error::other("source gateway exited before registration"))?;
    let serving = resources.serve_generation(pid, origins, placements);
    tokio::pin!(serving);
    tokio::select! {
        result = &mut serving => result?,
        _ = lease.readable() => {
            // SAFETY: this process owns the unreaped child.
            let _ = unsafe { libc::kill(pid.cast_signed(), libc::SIGTERM) };
            serving.await?;
        }
        () = crate::shutdown::graceful_shutdown() => {
            // SAFETY: this process owns the unreaped child.
            let _ = unsafe { libc::kill(pid.cast_signed(), libc::SIGTERM) };
            serving.await?;
        }
    }
    let status = child.wait().await?;
    if !status.success() {
        return Err(io::Error::other(format!(
            "source gateway exited with {status}"
        )));
    }
    Ok(())
}

fn prepare_control(control: &Path) -> io::Result<()> {
    let old = tempfile::Builder::new()
        .prefix("swage-run-")
        .tempdir_in("/tmp")?;
    let old_run = old.path().to_str().expect("temporary path on /tmp");
    mount(&["--rbind", "/run", old_run])?;
    let result = (|| {
        mount(&[
            "-t",
            "tmpfs",
            "-o",
            "mode=0755,nosuid,nodev",
            "swage-control",
            "/run",
        ])?;
        let user_runtime = old.path().join("user");
        if user_runtime.is_dir() {
            fs::create_dir("/run/user")?;
            mount(&[
                "--rbind",
                user_runtime.to_str().expect("runtime path"),
                "/run/user",
            ])?;
        }
        fs::DirBuilder::new().mode(0o755).create(control)
    })();
    let cleanup = checked(HostCommand::new("/usr/bin/umount").args(["--lazy", old_run]));
    result.and(cleanup.map(|_| ()))
}

fn setup_tools(
    data_root: &Path,
    work: &Path,
    control: &Path,
    uid: u32,
    gid: u32,
) -> io::Result<()> {
    let private = control.join("storage");
    private_directory(&private)?;
    let lower = private.join("empty");
    let backing = private.join("backing");
    fs::create_dir(&lower)?;
    fs::create_dir(&backing)?;
    let quoted = |path: &Path| -> io::Result<String> {
        let path = path
            .to_str()
            .ok_or_else(|| io::Error::other("data paths must use UTF-8"))?;
        if path.contains([',', ':', '\\']) {
            Err(io::Error::other(
                "data paths cannot contain overlay delimiters",
            ))
        } else {
            Ok(path.to_owned())
        }
    };
    let options = format!(
        "lowerdir={},upperdir={},workdir={},userxattr,nosuid,nodev",
        quoted(&lower)?,
        quoted(data_root)?,
        quoted(work)?
    );
    mount(&[
        "-t",
        "overlay",
        "-o",
        &options,
        "swage-data",
        &quoted(&backing)?,
    ])?;
    let visible = quoted(data_root)?;
    let options = format!("uid={uid},gid={gid},mode=0700,nosuid,nodev");
    mount(&["-t", "tmpfs", "-o", &options, "swage-visible", &visible])?;
    Ok(())
}

fn pinned_runtime(staged: &Path, root: &Path) -> io::Result<PathBuf> {
    fs::DirBuilder::new().mode(0o755).create(root)?;
    for entry in fs::read_dir(staged)? {
        let entry = entry?;
        let source = entry.path();
        let target = root.join(entry.file_name());
        let kind = entry.file_type()?;
        if kind.is_symlink() {
            symlink(fs::read_link(source)?, target)?;
            continue;
        }
        if kind.is_dir() {
            fs::create_dir(&target)?;
        } else if kind.is_file() {
            File::create_new(&target)?;
        } else {
            return Err(io::Error::other(
                "isolated worker runtime contains a special file",
            ));
        }
        checked(
            HostCommand::new("/usr/bin/mount")
                .args(["--bind", "-o", "ro,nosuid,nodev"])
                .args([source, target]),
        )?;
    }
    Ok(root.to_owned())
}

fn provision_host_programs(policy: &Path, runtime: &Path, uid: u32, gid: u32) -> io::Result<()> {
    let catalogue = policy.join("host-programs");
    let git = policy.join("git");
    for path in [
        catalogue.clone(),
        git.clone(),
        git.join("empty"),
        git.join("home"),
        git.join("placements"),
        git.join("workspaces"),
    ] {
        owned_directory(&path, uid, gid)?;
    }
    for (role, executable) in [
        ("git", runtime.join("usr/bin/git")),
        ("ssh-keygen", PathBuf::from("/usr/bin/ssh-keygen")),
        ("gpg", PathBuf::from("/usr/bin/gpg")),
        ("chromium", PathBuf::from("/usr/bin/chromium")),
    ] {
        let directory = catalogue.join(role);
        owned_directory(&directory, uid, gid)?;
        if executable.is_file() {
            let slot = directory.join("default");
            match fs::symlink_metadata(&slot) {
                Ok(meta) if meta.file_type().is_symlink() => fs::remove_file(&slot)?,
                Ok(_) => return Err(io::Error::other("invalid source host program slot")),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
            symlink(executable.canonicalize()?, slot)?;
        }
    }
    Ok(())
}

fn endpoint(path: &Path, uid: u32, gid: u32) -> io::Result<UnixListener> {
    let endpoint = UnixListener::bind(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    chown(path, Some(uid), Some(gid))?;
    Ok(endpoint)
}

struct Registration {
    listener: UnixListener,
    path: PathBuf,
}

impl Registration {
    fn bind(path: &Path) -> io::Result<Self> {
        match fs::symlink_metadata(path) {
            Ok(metadata) if metadata.file_type().is_socket() && metadata.uid() == current_uid() => {
                fs::remove_file(path)?
            }
            Ok(_) => return Err(io::Error::other("the source keeper socket is occupied")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let listener = endpoint(path, current_uid(), current_gid())?;
        Ok(Self {
            listener,
            path: path.to_owned(),
        })
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn ensure_safe_root(root: &Path, state: &Path) -> io::Result<()> {
    if state.starts_with(root) || root.starts_with(state) || root.parent().is_none() {
        return Err(io::Error::other(
            "Swage data and operator state must be disjoint",
        ));
    }
    if fs::metadata(root)?.uid() != current_uid() {
        return Err(io::Error::other(
            "the source data root must belong to the operator",
        ));
    }
    Ok(())
}

fn set_cloexec(fds: &[RawFd], flag: i32) -> io::Result<()> {
    for &fd in fds {
        // SAFETY: fcntl updates descriptor flags only.
        if unsafe { libc::fcntl(fd, libc::F_SETFD, flag) } == -1 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

fn mount(args: &[&str]) -> io::Result<()> {
    checked(HostCommand::new("/usr/bin/mount").args(args)).map(|_| ())
}

fn checked(command: &mut HostCommand) -> io::Result<String> {
    let output = command.stdin(Stdio::null()).output()?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "{}: {}",
            command.get_program().display(),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    String::from_utf8(output.stdout).map_err(io::Error::other)
}

fn make_staging_removable(directory: &Path) -> io::Result<()> {
    let mode = fs::symlink_metadata(directory)?.mode();
    fs::set_permissions(directory, fs::Permissions::from_mode(mode | 0o700))?;
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            make_staging_removable(&entry.path())?;
        }
    }
    Ok(())
}

fn stage_runtime(runtime: &Path) -> io::Result<()> {
    for program in ["unshare", "newuidmap", "newgidmap", "slirp4netns"] {
        if !Path::new("/usr/bin").join(program).is_file() {
            return Err(io::Error::other(format!(
                "install {program} before starting an isolated gateway"
            )));
        }
    }
    let mut script = include_str!("../../../swage-sandbox/systemd/provision.py").to_owned();
    script.push_str("\nimport sys\nos.umask(0o022)\nbinary, runtime = map(Path, sys.argv[1:])\nprovision_runtime(binary, None, lambda path: None, runtime, 'nameserver 10.0.2.3\\n')\nshutil.copyfile(binary, runtime / 'usr/bin/swage')\n(runtime / 'usr/bin/swage').chmod(0o555)\n");
    checked(
        HostCommand::new("/usr/bin/python3")
            .args(["-I", "-c", &script])
            .arg(std::env::current_exe()?)
            .arg(runtime),
    )?;
    make_staging_removable(runtime)
}

fn private_directory(path: &Path) -> io::Result<()> {
    owned_directory(path, current_uid(), current_gid())
}

fn owned_directory(path: &Path, uid: u32, gid: u32) -> io::Result<()> {
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) if uid != current_uid() => chown(path, Some(uid), Some(gid))?,
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_dir() || meta.uid() != uid || meta.mode() & 0o7777 != 0o700 {
        return Err(io::Error::other(
            "isolated custody requires an owner-only directory",
        ));
    }
    Ok(())
}

fn host_addresses() -> io::Result<Vec<std::net::IpAddr>> {
    let ip = ["/usr/bin/ip", "/usr/sbin/ip"]
        .into_iter()
        .find(|path| Path::new(path).is_file())
        .ok_or_else(|| io::Error::other("install iproute2 to launch an isolated gateway"))?;
    let output = checked(HostCommand::new(ip).args(["-j", "address"]))?;
    let interfaces: Vec<serde_json::Value> =
        serde_json::from_str(&output).map_err(io::Error::other)?;
    Ok(interfaces
        .into_iter()
        .flat_map(|interface| {
            interface["addr_info"]
                .as_array()
                .cloned()
                .unwrap_or_default()
        })
        .filter_map(|address| address["local"].as_str()?.parse().ok())
        .collect())
}

struct SubordinateIds {
    uid: u32,
    gid: u32,
    lock: File,
}

impl SubordinateIds {
    fn reserve() -> io::Result<Self> {
        let login = checked(HostCommand::new("/usr/bin/id").arg("-un"))?;
        let range = |groups: bool| -> io::Result<(u32, u32)> {
            let mut command = HostCommand::new("/usr/bin/getsubids");
            if groups {
                command.arg("-g");
            }
            let output = checked(command.arg(login.trim()))?;
            let line = output.lines().next().ok_or_else(|| {
                io::Error::other("delegate subordinate user and group IDs for the operator")
            })?;
            let mut fields = line.split_whitespace().rev();
            let number = |field: Option<&str>| -> io::Result<u32> {
                field
                    .ok_or_else(|| io::Error::other("invalid subordinate ID range"))?
                    .parse()
                    .map_err(io::Error::other)
            };
            Ok((number(fields.next())?, number(fields.next())?))
        };
        let ((uid_count, uid), (gid_count, gid)) = (range(false)?, range(true)?);
        let parent = PathBuf::from(format!("/run/user/{}", current_uid())).join("swage-source-ids");
        private_directory(&parent)?;
        for offset in (0..uid_count.min(gid_count).min(1024).saturating_sub(1)).step_by(2) {
            let lock = OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(parent.join(format!("{uid}-{gid}-{offset}")))?;
            if lock.try_lock().is_ok() {
                return Ok(Self {
                    uid: uid + offset,
                    gid: gid + offset,
                    lock,
                });
            }
        }
        Err(io::Error::other(
            "no subordinate ID pair is available for the source gateway",
        ))
    }
}

fn current_uid() -> u32 {
    // SAFETY: geteuid has no preconditions.
    unsafe { libc::geteuid() }
}

fn current_gid() -> u32 {
    // SAFETY: getegid has no preconditions.
    unsafe { libc::getegid() }
}
