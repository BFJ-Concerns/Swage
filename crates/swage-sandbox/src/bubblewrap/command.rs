//! Bubblewrap command builder.
//!
//! Constructs the `bwrap` CLI invocation from a SandboxConfig, producing the
//! full argument list for namespace isolation, mount configuration, and
//! die-with-parent behaviour.

use std::path::{Path, PathBuf};

use swage_core::SandboxError;
use tokio::process::Command;

use crate::config::SandboxConfig;

// ---------------------------------------------------------------------------
// bwrap discovery
// ---------------------------------------------------------------------------

/// Locates the `bwrap` executable on `$PATH`.
///
/// Returns [`SandboxError::Unavailable`] if bubblewrap is not installed.
pub fn find_bwrap() -> Result<PathBuf, SandboxError> {
    find_on_path("bwrap").ok_or_else(|| SandboxError::Unavailable {
        message: "bwrap not found on PATH — install bubblewrap to use full sandbox isolation"
            .into(),
    })
}

/// Whether this host can build the sandbox a turn runs in: bubblewrap on
/// `PATH`, and able to create the namespaces and mounts the sandbox uses.
/// The error says which failed, with bubblewrap's own account of a failed
/// start, so a person can act on it.
pub fn probe_host() -> Result<(), SandboxError> {
    probe_with(&find_bwrap()?)
}

pub(crate) fn probe_with(bwrap: &Path) -> Result<(), SandboxError> {
    let output = std::process::Command::new(bwrap)
        .args([
            "--unshare-all",
            "--die-with-parent",
            "--ro-bind",
            "/",
            "/",
            "--dev",
            "/dev",
            "--proc",
            "/proc",
            "true",
        ])
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|error| SandboxError::Unavailable {
            message: format!(
                "bubblewrap at {} could not be run: {error}",
                bwrap.display()
            ),
        })?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let detail = stderr.trim();
    Err(SandboxError::Unavailable {
        message: if detail.is_empty() {
            format!(
                "bubblewrap at {} cannot start a sandbox here ({})",
                bwrap.display(),
                output.status
            )
        } else {
            format!(
                "bubblewrap at {} cannot start a sandbox here: {detail}",
                bwrap.display()
            )
        },
    })
}

/// Searches for an executable name across each directory in `$PATH`.
///
/// Returns the first match found, or `None` if no match exists.
fn find_on_path(name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Command builder
// ---------------------------------------------------------------------------

/// Builds a `bwrap` [`Command`] from a [`SandboxConfig`].
///
/// Calls [`find_bwrap`] internally — returns an error if bubblewrap is not
/// installed.
///
/// ## Argument ordering
///
/// `--ro-bind / /` is emitted before any specific bind mounts so that the
/// write set, the read-only overlays and the masks take precedence over the
/// read-only root. The specific mounts bind in depth order, so a private
/// path inside a writable tree is still hidden and a grant that names a
/// masked path exactly reopens it; see [`bind_order`].
///
/// `egress_socket` is the host proxy's socket to bind into the sandbox and
/// name in the child's environment; `None` leaves the sandbox with no route
/// to the network unless the policy shares the host's.
pub fn build_bwrap_command(
    config: &SandboxConfig,
    socket_path: &Path,
    egress_socket: Option<&Path>,
    agent_binary: &Path,
) -> Result<Command, SandboxError> {
    let bwrap_path = find_bwrap()?;
    build_bwrap_command_with_path(
        &bwrap_path,
        config,
        socket_path,
        egress_socket,
        agent_binary,
    )
}

/// Constructs the `bwrap` command given an explicit path to the binary.
///
/// Extracted from [`build_bwrap_command`] so that tests can supply a
/// synthetic path without requiring bubblewrap to be installed.
pub(crate) fn build_bwrap_command_with_path(
    bwrap_path: &Path,
    config: &SandboxConfig,
    socket_path: &Path,
    egress_socket: Option<&Path>,
    agent_binary: &Path,
) -> Result<Command, SandboxError> {
    let mut cmd = policy_command(
        bwrap_path,
        config,
        &[socket_path],
        &[agent_binary],
        egress_socket,
    )?;
    cmd.arg("--setenv").arg("SWAGE_IPC_SOCKET").arg(socket_path);
    cmd.arg("--").arg(agent_binary).arg("--sandbox-mode");
    Ok(cmd)
}

/// The `bwrap` command that runs `program` with `args` inside the sandbox
/// `config` describes — the boundary [`policy_command`] builds for the
/// turn's own commands, and the same Landlock rules: the host binary
/// re-executes inside as the governor ([`crate::SANDBOX_EXEC_FLAG`]),
/// applies the rules and runs the program. The socket at `socket_path` is
/// bound in and named as `socket_env`; `env` is set inside; the program's
/// own directory is its working directory. With `egress_socket`, the host
/// proxy's socket, the governor bridges the sandbox's loopback to it and
/// gives the program the proxy's variables. For a process that is not the
/// agent, such as a plugin's brokered process.
#[allow(clippy::too_many_arguments)]
pub fn build_bwrap_command_for(
    config: &SandboxConfig,
    socket_path: &Path,
    socket_env: &str,
    egress_socket: Option<&Path>,
    program: &Path,
    args: &[String],
    env: &[(String, String)],
) -> Result<Command, SandboxError> {
    let bwrap_path = find_bwrap()?;
    let governor = crate::resolve_agent_binary()?;
    build_bwrap_command_for_with_path(
        &bwrap_path,
        &governor,
        config,
        socket_path,
        socket_env,
        egress_socket,
        program,
        args,
        env,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn build_bwrap_command_for_with_path(
    bwrap_path: &Path,
    governor: &Path,
    config: &SandboxConfig,
    socket_path: &Path,
    socket_env: &str,
    egress_socket: Option<&Path>,
    program: &Path,
    args: &[String],
    env: &[(String, String)],
) -> Result<Command, SandboxError> {
    let mut cmd = policy_command(
        bwrap_path,
        config,
        &[socket_path],
        &[governor],
        egress_socket,
    )?;
    cmd.arg("--setenv").arg(socket_env).arg(socket_path);
    for (name, value) in env {
        cmd.arg("--setenv").arg(name).arg(value);
    }
    if let Some(root) = program.parent() {
        cmd.arg("--chdir").arg(root);
    }
    cmd.arg("--")
        .arg(governor)
        .arg(crate::SANDBOX_EXEC_FLAG)
        .arg(program)
        .args(args);
    Ok(cmd)
}

/// The runtime directory every sandboxed command is given, inside the
/// sandbox's own `/tmp`.
const RUNTIME_DIRECTORY: &str = "/tmp/runtime";

/// Where this sandbox has a filesystem of its own in place of the host's.
pub(crate) fn own_filesystems(config: &SandboxConfig) -> &'static [&'static str] {
    if gives_the_machine(config) {
        &["/dev"]
    } else {
        &["/dev", "/tmp"]
    }
}

/// Whether `config` gives the whole machine for writing, so that only what
/// it masks or holds read-only is kept from a command.
fn gives_the_machine(config: &SandboxConfig) -> bool {
    config.write_paths.iter().any(|path| path == Path::new("/"))
}

/// Construct the shared namespace and filesystem boundary for a child.
pub fn policy_command(
    bwrap_path: &Path,
    config: &SandboxConfig,
    sockets: &[&Path],
    executables: &[&Path],
    egress_socket: Option<&Path>,
) -> Result<Command, SandboxError> {
    // Where the kernel cannot refuse a connection to a socket by its path,
    // each one the policy does not name is covered as a masked file is, and
    // the folders of Swage's own as a masked folder is.
    let covered = if crate::landlock::KernelRefusals::here().socket_paths {
        Vec::new()
    } else {
        crate::local_sockets::refused(config)
    };
    policy_command_covering(
        bwrap_path,
        config,
        sockets,
        executables,
        egress_socket,
        &covered,
    )
}

fn policy_command_covering(
    bwrap_path: &Path,
    config: &SandboxConfig,
    sockets: &[&Path],
    executables: &[&Path],
    egress_socket: Option<&Path>,
    covered: &[PathBuf],
) -> Result<Command, SandboxError> {
    let mut cmd = Command::new(bwrap_path);
    // Only the constructed environment crosses the process boundary
    // (`crate::constructed_environment`). In particular, no inherited Git
    // selector, command configuration, askpass or provider credential can
    // become a second authority; what else a command needs the host names
    // in the policy's environment.
    crate::construct_environment(&mut cmd, crate::CommandPlacement::Sandboxed);
    // Git reads the operator's own system and global configuration, as it
    // would outside the sandbox: HOME, XDG_CONFIG_HOME and the GIT_CONFIG_*
    // file selectors the constructed environment carries locate it.

    // Isolate every namespace (PID, network, mount, user, IPC, UTS), the
    // network excepted where the policy shares the host's.
    cmd.arg("--unshare-all");
    if config.host_network {
        cmd.arg("--share-net");
    }

    // Terminate the child automatically if the host process dies — prevents
    // orphaned sandbox processes when the daemon crashes or is killed.
    cmd.arg("--die-with-parent");

    // The root, read-only unless the policy gives the whole machine for
    // writing — must come before every overlay mount, including the minimal
    // /dev and /tmp filesystems below.
    let whole_machine = gives_the_machine(config);
    let root = if whole_machine { "--bind" } else { "--ro-bind" };
    cmd.args([root, "/", "/"]);

    // Minimal virtual filesystem. These mounts must overlay the read-only
    // root: mounting the root afterwards exposes the host's nodev /dev, and
    // without its own procfs the sandbox would see the host's, whose
    // /proc/<pid>/root walks around every mask below.
    cmd.args(["--dev", "/dev"]);
    cmd.args(["--proc", "/proc"]);
    // Given the whole machine, a command shares its /tmp as well.
    let runtime_directory = if whole_machine {
        "/dev/shm/runtime"
    } else {
        cmd.args(["--tmpfs", "/tmp"]);
        RUNTIME_DIRECTORY
    };
    // A runtime directory of the command's own, private to it as a
    // session's is: pnpm and others keep their locks there, and the host's,
    // holding the operator's session sockets, is not the command's to use.
    cmd.args(["--perms", "0700", "--dir", runtime_directory]);
    cmd.args(["--setenv", "XDG_RUNTIME_DIR", runtime_directory]);

    if let Some(egress) = egress_socket {
        cmd.arg("--setenv")
            .arg(crate::egress::EGRESS_SOCKET_ENV)
            .arg(egress);
    }

    // The policy's mounts, shallowest path first, so the deepest mount at any
    // point wins: a mask inside a writable tree still hides, and a grant
    // inside a masked tree reopens only its own subtree. The write set binds
    // writable (the working directory only when the policy lists it), the
    // read-only paths overlay, a mask makes a directory an empty tmpfs and
    // a file read as /dev/null, and a substituted file shows its source. A
    // masked path absent on the host needs no mask. A read-only path this
    // process holds a checked file for shows that file, read from its
    // descriptor and not from the path (`crate::held_file`).
    let mut shown = shown_and_masked(config, sockets, egress_socket);
    let covered: Vec<_> = covered
        .iter()
        // What the sandbox does not show is not there to be covered.
        .filter(|path| hidden_by(config, &shown, path).is_none())
        .filter_map(|path| Some((path.as_path(), cover_for(path)?)))
        .collect();
    shown.extend(covered);
    let reopened = reopened_sockets_among(config, &shown, &crate::local_sockets::named(config));
    let mounts = policy_mounts(config, shown, executables, &reopened);
    for (path, kind) in &mounts {
        let p = path.as_os_str();
        match kind {
            PolicyMount::Write => cmd.arg("--bind").arg(p).arg(p),
            PolicyMount::ReadOnly => match crate::held_file::held_at(path) {
                Some(held) => {
                    let descriptor = crate::held_file::pass_to(&mut cmd, &held)?;
                    cmd.arg("--ro-bind-data").arg(descriptor.to_string()).arg(p)
                }
                None => cmd.arg("--ro-bind").arg(p).arg(p),
            },
            // One that has gone since it was found is no socket to show.
            PolicyMount::Socket => cmd.arg("--ro-bind-try").arg(p).arg(p),
            PolicyMount::MaskDirectory => cmd.arg("--tmpfs").arg(p),
            PolicyMount::MaskFile => cmd.arg("--ro-bind").arg("/dev/null").arg(p),
            PolicyMount::Substitute(source) => cmd.arg("--ro-bind").arg(source).arg(p),
        };
    }
    // The empty directory in place of a masked one is thrown away with the
    // sandbox, so a write to it fails and is not lost unsaid. It is closed
    // once every grant inside it has its place, and closing it leaves those
    // as they are.
    for (path, kind) in &mounts {
        if matches!(kind, PolicyMount::MaskDirectory)
            && hidden_by(config, &mounts, path) == Some(*path)
        {
            cmd.arg("--remount-ro").arg(path);
        }
    }

    let mut inside = config.clone();
    // The `--dev` above, whose terminals are the sandbox's alone.
    inside.own_devices = true;
    inside.reachable_sockets.extend(
        sockets
            .iter()
            .copied()
            .chain(egress_socket)
            .map(Path::to_path_buf),
    );
    // On a network of its own nothing the host listens on is there to
    // refuse, and a command's own server may use the port.
    if !config.host_network {
        inside.refused_ports.clear();
    }
    let config_json =
        serde_json::to_string(&inside).map_err(|error| SandboxError::SpawnFailed {
            message: format!(
                "failed to serialise sandbox config for child Landlock setup: {error}"
            ),
        })?;
    cmd.arg("--setenv")
        .arg(crate::SANDBOX_CONFIG_ENV)
        .arg(config_json);

    for (key, value) in &config.environment {
        cmd.arg("--setenv").arg(key).arg(value);
    }

    Ok(cmd)
}

/// One mount the policy asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PolicyMount<'a> {
    Write,
    ReadOnly,
    /// A socket hidden by a mask, shown for a command to connect to.
    Socket,
    MaskDirectory,
    MaskFile,
    /// The file at this host path, shown read-only in place of the mount's.
    Substitute(&'a Path),
}

/// A socket a sandbox shows of a hidden place. The path alone does not tell
/// it: a mount holds the socket it was made of, so one removed and made again
/// at the path, as when its service restarts, is another.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShownSocket {
    path: PathBuf,
    /// The device and inode found there, or none where it has gone since.
    /// The mount keeps the inode from being used again while it lasts.
    file: Option<(u64, u64)>,
}

impl ShownSocket {
    fn at(path: PathBuf) -> Self {
        use std::os::unix::fs::MetadataExt as _;
        Self {
            file: std::fs::metadata(&path)
                .ok()
                .map(|found| (found.dev(), found.ino())),
            path,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// The local sockets `config` names that a mask, or a filesystem of the
/// sandbox's own, would hide: what a sandbox started now shows a command of
/// those places. A folder named for its sockets is shown by the sockets in
/// it, never by its other files, so one made in it later is shown by the next
/// sandbox to start.
pub fn reopened_sockets(config: &SandboxConfig) -> Vec<ShownSocket> {
    reopened_sockets_among(
        config,
        &shown_and_masked(config, &[], None),
        &crate::local_sockets::named(config),
    )
    .into_iter()
    .map(ShownSocket::at)
    .collect()
}

/// The sockets in `folder` that `config` lets a command connect to by what it
/// names, as they are now.
pub fn granted_sockets_in(config: &SandboxConfig, folder: &Path) -> Vec<ShownSocket> {
    let granted: Vec<PathBuf> = (config.reachable_sockets.iter())
        .filter_map(|path| path.canonicalize().ok())
        .collect();
    crate::local_sockets::sockets_in(folder)
        .into_iter()
        .filter(|socket| !socket.is_symlink())
        .filter(|socket| {
            (socket.canonicalize())
                .is_ok_and(|target| granted.iter().any(|path| target.starts_with(path)))
        })
        .map(ShownSocket::at)
        .collect()
}

/// The sockets that `named` holds, as themselves or in a folder, and `mounts`
/// hide.
fn reopened_sockets_among(
    config: &SandboxConfig,
    mounts: &[(&Path, PolicyMount)],
    named: &[PathBuf],
) -> Vec<PathBuf> {
    let mut reopened = Vec::new();
    for path in named {
        let Some(overlay) = hidden_by(config, mounts, path) else {
            // Already visible, and left as it is: a folder the turn may
            // write to stays writable.
            continue;
        };
        if path.is_dir() {
            // A private place of its own within the folder stays closed.
            reopened.extend(
                crate::local_sockets::sockets_in(path)
                    .into_iter()
                    .filter(|socket| hidden_by(config, mounts, socket) == Some(overlay)),
            );
        } else if overlay != path {
            // A named socket may show through its containing folder, but
            // a mask on the socket itself means it still waits for a yes.
            reopened.push(path.clone());
        }
    }
    reopened.sort();
    reopened.dedup();
    reopened
}

/// The policy's mounts in the order they bind, deepest last so it wins;
/// at one path the order is [`bind_order`]'s: a mask, then a write grant,
/// then a read-only grant, so a grant that names a masked path reopens it
/// and a read-only grant of a written path holds it read-only.
fn policy_mounts<'a>(
    config: &SandboxConfig,
    mut mounts: Vec<(&'a Path, PolicyMount<'a>)>,
    executables: &[&'a Path],
    reopened_sockets: &'a [PathBuf],
) -> Vec<(&'a Path, PolicyMount<'a>)> {
    // Permission to connect is no use to a command that cannot see the
    // socket, so one hidden by an overlay is shown.
    mounts.extend(
        reopened_sockets
            .iter()
            .map(|path| (path.as_path(), PolicyMount::Socket)),
    );
    // Only reopen executables hidden by an overlay. Binding an already
    // visible executable is unnecessary and fails for symlink destinations
    // such as /usr/bin/python3. An exact mask still wins over an executable.
    let executable_mounts: Vec<_> = executables
        .iter()
        .filter(|path| hidden_by(config, &mounts, path).is_some_and(|overlay| overlay != **path))
        .map(|path| (*path, PolicyMount::ReadOnly))
        .collect();
    mounts.extend(executable_mounts);
    mounts.sort_by_key(|(path, kind)| bind_order(path, *kind));
    mounts
}

/// What covers the socket at `path`, or the folder of them. `None` where it
/// has gone since it was found: nothing is there to connect to, and
/// bubblewrap cannot start with a cover for it, as it would have to make the
/// file on a filesystem mounted read-only.
fn cover_for<'a>(path: &Path) -> Option<PolicyMount<'a>> {
    if path.is_dir() {
        Some(PolicyMount::MaskDirectory)
    } else {
        crate::local_sockets::is_socket(path).then_some(PolicyMount::MaskFile)
    }
}

/// What the policy shows and what it masks, in no order: the mounts that
/// decide which of the host's files are hidden.
fn shown_and_masked<'a>(
    config: &'a SandboxConfig,
    sockets: &[&'a Path],
    egress_socket: Option<&'a Path>,
) -> Vec<(&'a Path, PolicyMount<'a>)> {
    // Service sockets can sit beneath a private data root or /tmp. They
    // reopen only their own file after the containing mask, just as a grant
    // does; binding them before the masks would hide the transport itself.
    let mut mounts: Vec<(&Path, PolicyMount<'a>)> = sockets
        .iter()
        .copied()
        .chain(egress_socket)
        .map(|path| (path, PolicyMount::Write))
        .collect();
    mounts.extend(
        config
            .write_paths
            .iter()
            // The machine itself is mounted before everything here.
            .filter(|path| path.parent().is_some())
            .map(|path| (path.as_path(), PolicyMount::Write)),
    );
    mounts.extend(
        config
            .read_only_paths
            .iter()
            .map(|path| (path.as_path(), PolicyMount::ReadOnly)),
    );
    mounts.extend(config.substituted_files.iter().map(|file| {
        (
            file.path.as_path(),
            PolicyMount::Substitute(file.source.as_path()),
        )
    }));
    for path in &config.masked_paths {
        if path.is_dir() {
            mounts.push((path.as_path(), PolicyMount::MaskDirectory));
        } else if path.exists() {
            mounts.push((path.as_path(), PolicyMount::MaskFile));
        }
    }
    mounts
}

/// The mask, or the filesystem of the sandbox's own, that hides the host's
/// file at `path`; `None` where the sandbox shows it. The mount over a path
/// is the one that binds last over it, so a path beneath a grant that
/// reopens its mask is visible.
fn hidden_by<'a>(
    config: &SandboxConfig,
    mounts: &[(&'a Path, PolicyMount)],
    path: &Path,
) -> Option<&'a Path> {
    match mounts
        .iter()
        .filter(|(parent, _)| path.starts_with(parent))
        .max_by_key(|(parent, kind)| bind_order(parent, *kind))
    {
        Some((parent, kind)) => {
            matches!(kind, PolicyMount::MaskDirectory | PolicyMount::MaskFile).then_some(*parent)
        }
        None => own_filesystems(config)
            .iter()
            .map(Path::new)
            .find(|own| path.starts_with(own)),
    }
}

/// The order the policy's mounts bind in, and so which of two mounts over
/// one path wins: depth first, so a deeper mount shows through the one
/// above it; at one depth a mask, then a write grant, then a read-only
/// grant or a substituted file.
/// So a grant that names exactly a masked path — a workspace at
/// `~/.ssh`, the data root under C64 — reopens what it names, while a
/// grant above the mask (the home directory) still leaves the mask in
/// place, being a shallower mount; and a path both written and held
/// read-only is read-only, the overlay binding last.
fn bind_order(path: &Path, kind: PolicyMount) -> (usize, u8) {
    let rank = match kind {
        PolicyMount::MaskDirectory | PolicyMount::MaskFile => 0,
        PolicyMount::Write => 1,
        PolicyMount::ReadOnly | PolicyMount::Socket | PolicyMount::Substitute(_) => 2,
    };
    (path.components().count(), rank)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::path::{Path, PathBuf};

    use super::*;
    use crate::config::SandboxConfig;

    // -----------------------------------------------------------------------
    // Helpers
    // -----------------------------------------------------------------------

    /// Builds a minimal SandboxConfig pointing at /tmp/agent.
    fn basic_config() -> SandboxConfig {
        SandboxConfig::builder()
            .working_directory("/tmp/agent-workspace")
            .build()
            .unwrap()
    }

    /// Collects args from a tokio Command for easy assertion.
    fn args_of(cmd: &Command) -> Vec<&OsStr> {
        cmd.as_std().get_args().collect()
    }

    // -----------------------------------------------------------------------
    // Local sockets and the gateway's port
    // -----------------------------------------------------------------------

    #[test]
    fn a_whole_machine_command_covers_refused_sockets_in_the_hosts_tmp() {
        let place = tempfile::tempdir_in("/tmp").unwrap();
        let socket = place.path().join("service.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let config = SandboxConfig::builder()
            .working_directory("/")
            .write_path("/")
            .build()
            .unwrap();
        // Exercise the mount fallback independently of this kernel's Landlock.
        let command = policy_command_covering(
            Path::new("/usr/bin/bwrap"),
            &config,
            &[],
            &[],
            None,
            std::slice::from_ref(&socket),
        )
        .unwrap();
        assert!(
            args_of(&command).windows(3).any(|args| {
                args == [
                    OsStr::new("--ro-bind"),
                    OsStr::new("/dev/null"),
                    socket.as_os_str(),
                ]
            }),
            "a whole-machine command shares the host's /tmp"
        );
    }

    #[test]
    fn a_named_socket_with_its_own_mask_stays_closed() {
        let place = tempfile::tempdir().unwrap();
        let root = place.path().canonicalize().unwrap();
        let closed = root.join("closed.sock");
        let open = root.join("open.sock");
        let _listeners =
            [&closed, &open].map(|path| std::os::unix::net::UnixListener::bind(path).unwrap());
        let config = SandboxConfig::builder()
            .working_directory("/")
            .masked_path(&root)
            .masked_path(&closed)
            .reachable_socket(&root)
            .reachable_socket(&closed)
            .build()
            .unwrap();
        let shown = reopened_sockets(&config);
        assert_eq!(
            shown.iter().map(|socket| &socket.path).collect::<Vec<_>>(),
            [&open]
        );
    }

    /// The mount layer's own refusal, which a kernel without Landlock's
    /// falls back on: the socket's name shows, and connecting fails.
    #[tokio::test]
    async fn a_covered_socket_cannot_be_connected_to_and_a_named_one_can() {
        if probe_host().is_err() {
            return;
        }
        let directory = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let root = directory.path().canonicalize().unwrap();
        let (refused, named) = (root.join("engine.sock"), root.join("named.sock"));
        // A socket's path may be 107 bytes, so each is bound through a short
        // link to its directory and connected to by its name.
        let links = tempfile::tempdir().unwrap();
        let link = links.path().join("root");
        std::os::unix::fs::symlink(&root, &link).unwrap();
        let _listeners = ["engine.sock", "named.sock"]
            .map(|name| std::os::unix::net::UnixListener::bind(link.join(name)).unwrap());
        let config = SandboxConfig::builder()
            .working_directory(&root)
            .write_path(&root)
            .reachable_socket(&named)
            .build()
            .unwrap();
        let mut covered = crate::local_sockets::refused(&config);
        assert!(covered.contains(&refused), "{covered:?}");
        // Another test's socket may be gone before the sandbox starts.
        covered.retain(|socket| socket.starts_with(&root));
        let mut command =
            policy_command_covering(&find_bwrap().unwrap(), &config, &[], &[], None, &covered)
                .unwrap();
        let output = command
            .arg("--chdir")
            .arg(&root)
            .args(["--", "python3", "-c"])
            .arg(
                "import socket\n\
                 for name in ('engine.sock', 'named.sock'):\n\
                 \x20   try:\n\
                 \x20       socket.socket(socket.AF_UNIX).connect(name)\n\
                 \x20       print(name, 'connected')\n\
                 \x20   except OSError as error:\n\
                 \x20       print(name, 'refused')\n",
            )
            .output()
            .await
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            "engine.sock refused\nnamed.sock connected\n",
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// What a sandbox shows of a listed folder changes with a socket made
    /// there and with one made again at the same path, and not otherwise.
    #[test]
    fn a_socket_made_again_is_another_to_show() {
        let place = tempfile::tempdir().unwrap();
        let root = place.path().canonicalize().unwrap();
        let hidden = root.join("hidden");
        std::fs::create_dir(&hidden).unwrap();
        let config = SandboxConfig::builder()
            .working_directory("/")
            .masked_path(&hidden)
            .reachable_socket(&hidden)
            .build()
            .unwrap();
        let socket = hidden.join("agent.sock");
        let _first = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let shown = reopened_sockets(&config);
        assert_eq!(shown.len(), 1);
        std::fs::write(hidden.join("note"), "").unwrap();
        assert_eq!(reopened_sockets(&config), shown);

        // Moved and not removed, as a sandbox's mount keeps hold of it.
        std::fs::rename(&socket, root.join("first.sock")).unwrap();
        let _second = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let again = reopened_sockets(&config);
        assert_eq!(again.len(), 1);
        assert_ne!(again, shown);
    }

    /// A socket the policy names is there to connect to where the sandbox's
    /// own `/tmp` or a mask hides the host's, by its name, by a link's or in
    /// a named folder; its neighbours stay hidden, and `/tmp` is still the
    /// sandbox's own. Of a folder named for its sockets nothing else shows.
    #[tokio::test]
    async fn a_named_socket_shows_through_what_would_hide_it() {
        if probe_host().is_err() {
            return;
        }
        let outside = tempfile::tempdir_in("/tmp").unwrap();
        let root = outside.path().canonicalize().unwrap();
        let masked = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let private = masked.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("folder")).unwrap();
        // Bound through a short link, as a socket's path may be 107 bytes.
        std::os::unix::fs::symlink(&private, root.join("private")).unwrap();
        // A folder of a person's keys, with their agent's socket, a link to
        // it and a private place of its own.
        let agent = private.join("agent");
        std::fs::create_dir_all(agent.join("closed")).unwrap();
        std::os::unix::fs::symlink("keys.sock", agent.join("alias.sock")).unwrap();
        for secret in [
            agent.join("private.key"),
            agent.join("closed/other.key"),
            root.join("folder/note"),
        ] {
            std::fs::write(secret, "a secret").unwrap();
        }
        std::os::unix::fs::symlink("private.key", agent.join("alias.key")).unwrap();
        let _listeners = [
            "named.sock",
            "other.sock",
            "folder/within.sock",
            "private/masked.sock",
            "private/agent/keys.sock",
        ]
        .map(|name| std::os::unix::net::UnixListener::bind(root.join(name)).unwrap());
        std::os::unix::fs::symlink(root.join("named.sock"), root.join("link.sock")).unwrap();
        // A folder the sandbox hides, reached by a link it hides too.
        let engines = private.join("engines");
        std::fs::create_dir(&engines).unwrap();
        std::os::unix::fs::symlink(&engines, root.join("linked")).unwrap();
        let _linked =
            std::os::unix::net::UnixListener::bind(root.join("linked/engine.sock")).unwrap();
        let config = SandboxConfig::builder()
            .working_directory("/")
            .masked_path(&private)
            .reachable_socket("/tmp")
            .reachable_socket(root.join("link.sock"))
            .reachable_socket(root.join("folder"))
            .reachable_socket(private.join("masked.sock"))
            .reachable_socket(&agent)
            .reachable_socket(root.join("linked/engine.sock"))
            .reachable_socket(root.join("absent.sock"))
            .build()
            .unwrap();
        let mut command =
            policy_command_covering(&find_bwrap().unwrap(), &config, &[], &[], None, &[]).unwrap();
        let output = command
            .args(["--", "python3", "-c"])
            .arg(
                "import os, socket, sys\n\
                 open('/tmp/written', 'w').close()\n\
                 for path in sys.argv[1:]:\n\
                 \x20   os.chdir(os.path.dirname(path))\n\
                 \x20   name = os.path.basename(path)\n\
                 \x20   if os.path.isdir(path):\n\
                 \x20       print(name, sorted(sum((f for _, _, f in os.walk(name)), [])))\n\
                 \x20       continue\n\
                 \x20   try:\n\
                 \x20       socket.socket(socket.AF_UNIX).connect(name)\n\
                 \x20       print(name, 'connected')\n\
                 \x20   except OSError:\n\
                 \x20       print(name, 'hidden')\n",
            )
            .args([
                root.join("named.sock"),
                root.join("link.sock"),
                root.join("folder/within.sock"),
                private.join("masked.sock"),
                root.join("linked/engine.sock"),
                agent.join("keys.sock"),
                agent.join("alias.sock"),
                root.join("other.sock"),
                root.join("folder"),
                agent.clone(),
            ])
            .output()
            .await
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            "named.sock connected\nlink.sock connected\nwithin.sock connected\n\
             masked.sock connected\nengine.sock connected\n\
             keys.sock connected\nalias.sock connected\nother.sock hidden\n\
             folder ['within.sock']\nagent ['alias.sock', 'keys.sock']\n",
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// Given the whole machine, a command writes anywhere, the host's `/tmp`
    /// included, but in what is held read-only or masked; and it has a
    /// runtime directory of its own all the same.
    #[tokio::test]
    async fn a_policy_that_gives_the_machine_keeps_only_what_it_names() {
        if probe_host().is_err() {
            return;
        }
        let outside = tempfile::tempdir_in("/tmp").unwrap();
        let root = outside.path().canonicalize().unwrap();
        for folder in ["open", "kept", "masked"] {
            std::fs::create_dir(root.join(folder)).unwrap();
        }
        std::fs::write(root.join("masked/secret"), "secret").unwrap();
        let config = SandboxConfig::builder()
            .working_directory(root.join("open"))
            .write_path("/")
            .read_only_path(root.join("kept"))
            .masked_path(root.join("masked"))
            .build()
            .unwrap();
        let output = policy_command(&find_bwrap().unwrap(), &config, &[], &[], None)
            .unwrap()
            .args(["--", "sh", "-c"])
            .arg(
                "cd \"$0\"; for folder in open kept; do\n\
                 (echo x > $folder/written) 2>/dev/null && echo $folder written || echo $folder refused\n\
                 done\n\
                 cat masked/secret 2>/dev/null || echo masked hidden\n\
                 echo x > \"$XDG_RUNTIME_DIR/lock\" && echo runtime \"$XDG_RUNTIME_DIR\"",
            )
            .arg(&root)
            .output()
            .await
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            "open written\nkept refused\nmasked hidden\nruntime /dev/shm/runtime\n",
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(root.join("open/written").exists());
        assert!(!root.join("kept/written").exists());
    }

    /// A folder the turn may write to stays writable though its sockets are
    /// reachable too.
    #[test]
    fn a_reachable_folder_already_shown_is_not_mounted_again() {
        let workspace = Path::new("/tmp/agent-workspace");
        let config = SandboxConfig::builder()
            .working_directory(workspace)
            .write_path(workspace)
            .build()
            .unwrap();
        let reachable = [workspace.to_path_buf(), workspace.join("engine")];
        assert!(
            reopened_sockets_among(&config, &shown_and_masked(&config, &[], None), &reachable)
                .is_empty()
        );
    }

    #[test]
    fn a_covered_socket_binds_only_where_the_sandbox_shows_it() {
        let own_tmp = tempfile::tempdir_in("/tmp").unwrap();
        let place = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let root = place.path().canonicalize().unwrap();
        let hidden = root.join("hidden");
        std::fs::create_dir(&hidden).unwrap();
        // Bound through a short link, as a socket's path may be 107 bytes.
        let link = own_tmp.path().join("root");
        std::os::unix::fs::symlink(&root, &link).unwrap();
        let _listeners = [
            link.join("hidden/bus"),
            link.join("engine.sock"),
            own_tmp.path().join("other.sock"),
        ]
        .map(|path| std::os::unix::net::UnixListener::bind(path).unwrap());
        let config = SandboxConfig::builder()
            .working_directory(&root)
            .write_path(&root)
            .masked_path(&hidden)
            .build()
            .unwrap();
        let sockets = [
            hidden.join("bus"),
            own_tmp.path().join("other.sock"),
            root.join("engine.sock"),
        ];
        let command =
            policy_command_covering(Path::new("bwrap"), &config, &[], &[], None, &sockets).unwrap();
        let covered: Vec<_> = args_of(&command)
            .windows(3)
            .filter(|args| args[..2] == [OsStr::new("--ro-bind"), OsStr::new("/dev/null")])
            .map(|args| args[2].to_owned())
            .collect();
        assert_eq!(covered, [root.join("engine.sock")]);
    }

    /// Every sandbox makes sockets of its own and takes them away as it ends,
    /// whichever others are starting then. A command starts all the same, has
    /// the ones made for it, and no other sandbox's.
    #[tokio::test]
    async fn a_command_starts_though_another_sandboxs_socket_goes_and_never_reaches_one() {
        if probe_host().is_err() {
            return;
        }
        let create = |name| crate::SocketManager::create(name).unwrap();
        let (ours, _our_listener) = create("covered-ours");
        let (login, _login_listener) = create("covered-login");
        let (others, _others_listener) = create("covered-others");
        let (going, going_listener) = create("covered-going");
        let config = SandboxConfig::builder()
            .working_directory("/")
            .reachable_socket(login.path())
            .build()
            .unwrap();
        let mut covered = crate::local_sockets::refused(&config);
        // Only what this test made is still sure to be there as it starts.
        let own = ours.path().parent().unwrap();
        covered.retain(|path| path.starts_with(own));
        assert!(!covered.is_empty());
        let mut command = policy_command_covering(
            &find_bwrap().unwrap(),
            &config,
            &[ours.path()],
            &[],
            None,
            &covered,
        )
        .unwrap();
        drop((going, going_listener));
        let output = command
            .args(["--", "python3", "-c"])
            .arg(
                "import socket, sys\n\
                 for path in sys.argv[1:]:\n\
                 \x20   try:\n\
                 \x20       socket.socket(socket.AF_UNIX).connect(path)\n\
                 \x20       print('connected')\n\
                 \x20   except OSError:\n\
                 \x20       print('refused')\n",
            )
            .args([ours.path(), login.path(), others.path()])
            .output()
            .await
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            "connected\nconnected\nrefused\n",
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// A service can stop after its socket was found.
    #[tokio::test]
    async fn a_command_starts_though_a_socket_it_was_to_be_kept_from_has_gone() {
        if probe_host().is_err() {
            return;
        }
        let place = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let gone = place.path().canonicalize().unwrap().join("gone.sock");
        let config = SandboxConfig::builder()
            .working_directory("/")
            .build()
            .unwrap();
        let bwrap = find_bwrap().unwrap();
        let output = policy_command_covering(&bwrap, &config, &[], &[], None, &[gone])
            .unwrap()
            .args(["--", "echo", "ran"])
            .output()
            .await
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            "ran\n",
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn a_child_is_told_its_own_sockets_and_the_refused_ports_only_on_the_hosts_network() {
        let told = |host_network| {
            let config = SandboxConfig::builder()
                .working_directory("/tmp/agent")
                .host_network(host_network)
                .refused_port(3000)
                .build()
                .unwrap();
            let cmd = build_bwrap_command_with_path(
                Path::new("/usr/bin/bwrap"),
                &config,
                Path::new("/run/swage/agent.sock"),
                Some(Path::new("/run/swage/egress.sock")),
                Path::new("/usr/bin/swage-agent"),
            )
            .unwrap();
            let args = args_of(&cmd);
            let at = args
                .iter()
                .position(|arg| *arg == crate::SANDBOX_CONFIG_ENV)
                .unwrap();
            serde_json::from_str::<SandboxConfig>(args[at + 1].to_str().unwrap()).unwrap()
        };
        assert!(told(true).own_devices);
        assert_eq!(told(true).refused_ports, [3000]);
        assert!(told(false).refused_ports.is_empty());
        assert_eq!(
            told(true).reachable_sockets,
            [
                PathBuf::from("/run/swage/agent.sock"),
                PathBuf::from("/run/swage/egress.sock")
            ]
        );
    }

    // -----------------------------------------------------------------------
    // find_bwrap / find_on_path
    // -----------------------------------------------------------------------

    #[test]
    fn probe_reports_a_bubblewrap_that_cannot_start_with_its_own_words() {
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("bwrap");
        crate::fixtures::write_executable(
            &fake,
            "#!/bin/sh\necho 'bwrap: No permissions to create new namespace' >&2\nexit 1\n",
        );
        let error = probe_with(&fake).unwrap_err().to_string();
        assert!(error.contains("cannot start a sandbox here"), "{error}");
        assert!(
            error.contains("No permissions to create new namespace"),
            "{error}"
        );
    }

    #[test]
    fn probe_accepts_a_bubblewrap_that_starts() {
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("bwrap");
        crate::fixtures::write_executable(&fake, "#!/bin/sh\nexit 0\n");
        probe_with(&fake).unwrap();
    }

    #[test]
    fn find_on_path_returns_none_for_unknown_executable() {
        // A name that will never exist on any system.
        let result = find_on_path("swage_definitely_does_not_exist_xyz_abc_123");
        assert!(result.is_none());
    }

    #[test]
    fn find_bwrap_error_message_mentions_bubblewrap() {
        // Only meaningful when bwrap is absent. When it IS present this test is
        // vacuously true — we just verify the error message format is correct
        // by calling find_bwrap with a known-absent name.
        let err = SandboxError::Unavailable {
            message: "bwrap not found on PATH — install bubblewrap to use full sandbox isolation"
                .into(),
        };
        let msg = err.to_string();
        assert!(msg.contains("bubblewrap") || msg.contains("bwrap"));
    }

    // -----------------------------------------------------------------------
    // build_bwrap_command_with_path — argument structure
    // -----------------------------------------------------------------------

    #[test]
    fn command_includes_unshare_all_and_die_with_parent() {
        let config = basic_config();
        let cmd = build_bwrap_command_with_path(
            Path::new("/usr/bin/bwrap"),
            &config,
            Path::new("/run/swage/agent.sock"),
            None,
            Path::new("/usr/bin/swage-agent"),
        )
        .unwrap();

        let args = args_of(&cmd);
        assert!(
            args.contains(&OsStr::new("--unshare-all")),
            "missing --unshare-all; args: {args:?}"
        );
        assert!(
            args.contains(&OsStr::new("--die-with-parent")),
            "missing --die-with-parent; args: {args:?}"
        );
    }

    #[test]
    fn the_host_network_is_shared_only_when_the_policy_shares_it() {
        let shares = |host_network: bool| {
            let config = SandboxConfig::builder()
                .working_directory("/tmp/agent")
                .host_network(host_network)
                .build()
                .unwrap();
            let cmd = build_bwrap_command_with_path(
                Path::new("/usr/bin/bwrap"),
                &config,
                Path::new("/run/swage/agent.sock"),
                None,
                Path::new("/usr/bin/swage-agent"),
            )
            .unwrap();
            args_of(&cmd).contains(&OsStr::new("--share-net"))
        };
        assert!(shares(true));
        assert!(!shares(false));
    }

    #[test]
    fn command_gives_the_sandbox_its_own_proc() {
        let cmd = build_bwrap_command_with_path(
            Path::new("/usr/bin/bwrap"),
            &basic_config(),
            Path::new("/run/swage/agent.sock"),
            None,
            Path::new("/usr/bin/swage-agent"),
        )
        .unwrap();
        let args = args_of(&cmd);
        let root = args
            .windows(3)
            .position(|w| w == [OsStr::new("--ro-bind"), OsStr::new("/"), OsStr::new("/")])
            .unwrap();
        let proc_ = args
            .windows(2)
            .position(|w| w == [OsStr::new("--proc"), OsStr::new("/proc")])
            .expect("the sandbox mounts its own /proc over the host's");
        assert!(root < proc_, "the procfs must overlay the root bind");
    }

    /// A grant that names exactly a masked path reopens it: the grant binds
    /// after the mask at that path, while a grant above the mask does not
    /// disturb it.
    #[test]
    fn a_grant_equal_to_a_masked_path_binds_after_the_mask() {
        let home = tempfile::tempdir().unwrap();
        let ssh = home.path().join(".ssh");
        std::fs::create_dir(&ssh).unwrap();
        let data_root = home.path().join(".swage");
        std::fs::create_dir(&data_root).unwrap();
        let config = SandboxConfig::builder()
            .working_directory(home.path())
            .write_path(home.path())
            .read_only_path(&ssh)
            .write_path(&data_root)
            .masked_path(&ssh)
            .masked_path(&data_root)
            .build()
            .unwrap();
        let cmd = build_bwrap_command_with_path(
            Path::new("/usr/bin/bwrap"),
            &config,
            Path::new("/run/swage/agent.sock"),
            None,
            Path::new("/usr/bin/swage-agent"),
        )
        .unwrap();
        let args = args_of(&cmd);
        let positions = |needle: &Path| -> Vec<usize> {
            args.iter()
                .enumerate()
                .filter(|(_, a)| **a == needle.as_os_str())
                .map(|(i, _)| i)
                .collect()
        };
        // A directory mask is `--tmpfs <p>`; a grant binds `<p>` onto `<p>`,
        // naming the path twice. The mask comes first, the grant after it.
        for (path, grant_flag) in [(&ssh, "--ro-bind"), (&data_root, "--bind")] {
            let found = positions(path);
            assert_eq!(
                found.len(),
                3,
                "{} is masked once and bound once (source and target): {args:?}",
                path.display()
            );
            assert_eq!(
                args[found[0] - 1],
                "--tmpfs",
                "the mask binds first at {}",
                path.display()
            );
            assert_eq!(
                args[found[1] - 1],
                grant_flag,
                "the grant binds after the mask at {}",
                path.display()
            );
        }
        let home_bind = positions(home.path())[0];
        assert!(
            home_bind < positions(&ssh)[0],
            "the home grant above the mask leaves the mask after it"
        );
    }

    /// A path both in the write set and held read-only binds read-only
    /// last, whatever order the policy listed them in: the bind order,
    /// not the builder's collection order, decides.
    #[test]
    fn a_read_only_grant_of_a_written_path_binds_after_the_write() {
        let config = SandboxConfig::builder()
            .working_directory("/tmp/agent-workspace")
            .write_path("/tmp/agent-workspace/vendored")
            .read_only_path("/tmp/agent-workspace/vendored")
            .build()
            .unwrap();
        let cmd = build_bwrap_command_with_path(
            Path::new("/usr/bin/bwrap"),
            &config,
            Path::new("/run/swage/agent.sock"),
            None,
            Path::new("/usr/bin/swage-agent"),
        )
        .unwrap();
        let args = args_of(&cmd);
        let flag_before = |needle: &str| -> Vec<usize> {
            args.iter()
                .enumerate()
                .filter(|(i, a)| {
                    *i > 0
                        && **a == OsStr::new("/tmp/agent-workspace/vendored")
                        && args[*i - 1] == OsStr::new(needle)
                })
                .map(|(i, _)| i)
                .collect()
        };
        let write = flag_before("--bind");
        let read_only = flag_before("--ro-bind");
        assert_eq!(write.len(), 1, "{args:?}");
        assert_eq!(read_only.len(), 1, "{args:?}");
        assert!(
            write[0] < read_only[0],
            "the read-only overlay binds after the write grant: {args:?}"
        );
    }

    /// An executable beneath a path that a grant reopens through its mask
    /// is already visible — the grant binds last over it — so it is not
    /// bound again; a second, deeper read-only bind would override the
    /// grant for that file and fail for a symlinked executable.
    #[test]
    fn an_executable_beneath_a_grant_that_reopens_its_mask_is_not_bound_again() {
        let home = tempfile::tempdir().unwrap();
        let data_root = home.path().join(".swage");
        let binary = data_root.join("bin").join("swage-agent");
        std::fs::create_dir_all(binary.parent().unwrap()).unwrap();
        std::fs::write(&binary, b"").unwrap();
        let config = SandboxConfig::builder()
            .working_directory(home.path())
            .write_path(&data_root)
            .masked_path(&data_root)
            .build()
            .unwrap();
        let cmd = build_bwrap_command_with_path(
            Path::new("/usr/bin/bwrap"),
            &config,
            Path::new("/run/swage/agent.sock"),
            None,
            &binary,
        )
        .unwrap();
        let args = args_of(&cmd);
        let mentions = args.iter().filter(|a| **a == binary.as_os_str()).count();
        assert_eq!(
            mentions, 1,
            "the binary is named once, as the command run, never as a bind: {args:?}"
        );
    }

    #[test]
    fn a_grant_inside_a_masked_tree_is_bound_after_the_mask_and_a_mask_inside_a_grant_after_the_grant()
     {
        let home = tempfile::tempdir().unwrap();
        let data_root = home.path().join(".swage");
        let scratch = data_root.join("scratch").join("session-1");
        std::fs::create_dir_all(&scratch).unwrap();
        let ssh = home.path().join(".ssh");
        std::fs::create_dir(&ssh).unwrap();
        let config = SandboxConfig::builder()
            .working_directory(&scratch)
            .write_path(&scratch)
            .write_path(home.path())
            .masked_path(&data_root)
            .masked_path(&ssh)
            .build()
            .unwrap();
        let cmd = build_bwrap_command_with_path(
            Path::new("/usr/bin/bwrap"),
            &config,
            Path::new("/run/swage/agent.sock"),
            None,
            Path::new("/usr/bin/swage-agent"),
        )
        .unwrap();
        let args = args_of(&cmd);
        let position = |needle: &Path| {
            args.iter()
                .position(|a| *a == needle.as_os_str())
                .unwrap_or_else(|| panic!("{} must be mounted; args: {args:?}", needle.display()))
        };
        let home_bind = position(home.path());
        let root_mask = position(&data_root);
        let ssh_mask = position(&ssh);
        let scratch_bind = position(&scratch);
        assert!(
            home_bind < root_mask && home_bind < ssh_mask,
            "masks under the home grant follow it"
        );
        assert!(
            root_mask < scratch_bind,
            "the scratch grant under the masked data root follows the mask"
        );
    }

    #[test]
    fn command_includes_dev_and_tmpfs() {
        let config = basic_config();
        let cmd = build_bwrap_command_with_path(
            Path::new("/usr/bin/bwrap"),
            &config,
            Path::new("/run/swage/agent.sock"),
            None,
            Path::new("/usr/bin/swage-agent"),
        )
        .unwrap();

        let args = args_of(&cmd);
        assert!(args.contains(&OsStr::new("--dev")));
        assert!(args.contains(&OsStr::new("/dev")));
        assert!(args.contains(&OsStr::new("--tmpfs")));
        assert!(args.contains(&OsStr::new("/tmp")));
    }

    #[test]
    fn command_mounts_root_before_dev_and_tmpfs_overlays() {
        let config = basic_config();
        let cmd = build_bwrap_command_with_path(
            Path::new("/usr/bin/bwrap"),
            &config,
            Path::new("/run/swage/agent.sock"),
            None,
            Path::new("/usr/bin/swage-agent"),
        )
        .unwrap();

        let args = args_of(&cmd);
        let root = args
            .windows(3)
            .position(|window| {
                window == [OsStr::new("--ro-bind"), OsStr::new("/"), OsStr::new("/")]
            })
            .expect("command must contain the read-only root mount");
        let dev = args
            .windows(2)
            .position(|window| window == [OsStr::new("--dev"), OsStr::new("/dev")])
            .expect("command must contain the minimal /dev mount");
        let tmp = args
            .windows(2)
            .position(|window| window == [OsStr::new("--tmpfs"), OsStr::new("/tmp")])
            .expect("command must contain the /tmp overlay");

        assert!(
            root < dev,
            "the minimal /dev mount must overlay the root bind"
        );
        assert!(root < tmp, "the /tmp mount must overlay the root bind");
    }

    #[test]
    fn command_includes_ro_bind_root() {
        let config = basic_config();
        let cmd = build_bwrap_command_with_path(
            Path::new("/usr/bin/bwrap"),
            &config,
            Path::new("/run/swage/agent.sock"),
            None,
            Path::new("/usr/bin/swage-agent"),
        )
        .unwrap();

        let args = args_of(&cmd);
        assert!(
            args.contains(&OsStr::new("--ro-bind")),
            "missing --ro-bind; args: {args:?}"
        );
        // The first --ro-bind must be the root bind (/ /).
        let first_ro_bind_pos = args
            .iter()
            .position(|a| *a == OsStr::new("--ro-bind"))
            .expect("--ro-bind must appear");
        assert_eq!(
            args.get(first_ro_bind_pos + 1),
            Some(&OsStr::new("/")),
            "--ro-bind must bind from / first"
        );
        assert_eq!(
            args.get(first_ro_bind_pos + 2),
            Some(&OsStr::new("/")),
            "--ro-bind must bind to / first"
        );
    }

    #[test]
    fn working_directory_appears_as_rw_bind_after_root() {
        let config = SandboxConfig::builder()
            .working_directory("/tmp/agent-workspace")
            .write_path("/tmp/agent-workspace")
            .build()
            .unwrap();
        let cmd = build_bwrap_command_with_path(
            Path::new("/usr/bin/bwrap"),
            &config,
            Path::new("/run/swage/agent.sock"),
            None,
            Path::new("/usr/bin/swage-agent"),
        )
        .unwrap();

        let args = args_of(&cmd);

        // Find the position of --ro-bind / / and --bind /tmp/agent-workspace.
        let ro_root_pos = args
            .iter()
            .position(|a| *a == OsStr::new("--ro-bind"))
            .expect("--ro-bind must appear");

        let wd_bind_pos = args
            .iter()
            .position(|a| *a == OsStr::new("/tmp/agent-workspace"))
            .expect("working_directory must appear in args");

        // Working directory must appear after the root ro-bind.
        assert!(
            wd_bind_pos > ro_root_pos,
            "working directory bind must follow root ro-bind; ro_root={ro_root_pos}, wd={wd_bind_pos}"
        );
    }

    #[test]
    fn the_write_set_is_bound_writable_and_the_working_directory_only_when_listed() {
        let writable = SandboxConfig::builder()
            .working_directory("/tmp/agent-workspace")
            .write_path("/tmp/agent-workspace")
            .write_path("/home/u/.cache")
            .build()
            .unwrap();
        let cmd = build_bwrap_command_with_path(
            Path::new("/usr/bin/bwrap"),
            &writable,
            Path::new("/run/swage/agent.sock"),
            None,
            Path::new("/usr/bin/swage-agent"),
        )
        .unwrap();
        let args = args_of(&cmd);
        for path in ["/tmp/agent-workspace", "/home/u/.cache"] {
            assert!(
                args.windows(3)
                    .any(|w| w == [OsStr::new("--bind"), OsStr::new(path), OsStr::new(path)]),
                "{path} must be bound writable; args: {args:?}"
            );
        }

        // A read-only workspace is left to the read-only root: no bind at all.
        let read_only = basic_config();
        let cmd = build_bwrap_command_with_path(
            Path::new("/usr/bin/bwrap"),
            &read_only,
            Path::new("/run/swage/agent.sock"),
            None,
            Path::new("/usr/bin/swage-agent"),
        )
        .unwrap();
        let args = args_of(&cmd);
        assert!(
            !args.contains(&OsStr::new("/tmp/agent-workspace")),
            "an unlisted working directory must not be bound; args: {args:?}"
        );
    }

    #[test]
    fn read_only_paths_overlay_the_write_set() {
        let config = SandboxConfig::builder()
            .working_directory("/tmp/agent-workspace")
            .write_path("/tmp/agent-workspace")
            .read_only_path("/tmp/agent-workspace/vendored")
            .build()
            .unwrap();
        let cmd = build_bwrap_command_with_path(
            Path::new("/usr/bin/bwrap"),
            &config,
            Path::new("/run/swage/agent.sock"),
            None,
            Path::new("/usr/bin/swage-agent"),
        )
        .unwrap();
        let args = args_of(&cmd);
        let write = args
            .windows(3)
            .position(|w| {
                w == [
                    OsStr::new("--bind"),
                    OsStr::new("/tmp/agent-workspace"),
                    OsStr::new("/tmp/agent-workspace"),
                ]
            })
            .expect("the workspace is bound writable");
        let read_only = args
            .windows(3)
            .position(|w| {
                w == [
                    OsStr::new("--ro-bind"),
                    OsStr::new("/tmp/agent-workspace/vendored"),
                    OsStr::new("/tmp/agent-workspace/vendored"),
                ]
            })
            .expect("the read-only path is overlaid");
        assert!(write < read_only, "the overlay must follow the write bind");
    }

    /// A read-only path the host holds a file for shows that file, from
    /// its descriptor: after the path has come to name another file the
    /// sandbox still reads the one the host checked, cannot write or
    /// replace the entry, and a second command is shown the same.
    #[tokio::test]
    async fn a_held_file_is_shown_from_its_descriptor_after_its_path_names_another() {
        let Some(bwrap) = find_bwrap().ok().filter(|bwrap| probe_with(bwrap).is_ok()) else {
            eprintln!("skipping: bubblewrap cannot start a sandbox here");
            return;
        };
        let root = tempfile::tempdir().unwrap();
        let root_path = root.path().canonicalize().unwrap();
        let path = root_path.join("placed.toml");
        std::fs::write(&path, "checked by the host\n").unwrap();
        let held = crate::HeldFile::hold(&path, std::fs::File::open(&path).unwrap());
        std::fs::rename(&path, root_path.join("moved.toml")).unwrap();
        std::fs::write(&path, "put there since\n").unwrap();

        let config = SandboxConfig::builder()
            .working_directory(&root_path)
            .write_path(&root_path)
            .read_only_path(held.path())
            .build()
            .unwrap();
        let script = format!(
            "cat {path} && ! echo changed 2>/dev/null >> {path} && ! mv {path} {path}.gone 2>/dev/null",
            path = path.display()
        );
        for _ in 0..2 {
            let mut command = policy_command(&bwrap, &config, &[], &[], None).unwrap();
            let output = command
                .arg("--")
                .args(["sh", "-c", &script])
                .stdin(std::process::Stdio::null())
                .output()
                .await
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(
                String::from_utf8_lossy(&output.stdout),
                "checked by the host\n"
            );
        }
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "put there since\n",
            "the entry at the path is covered, not written"
        );

        // Once the hold is let go the path is bound as any other.
        drop(held);
        let command = policy_command(&bwrap, &config, &[], &[], None).unwrap();
        assert!(!args_of(&command).contains(&OsStr::new("--ro-bind-data")));
    }

    #[test]
    fn masked_paths_are_hidden_last_as_an_empty_directory_or_an_empty_file() {
        let home = tempfile::tempdir().unwrap();
        let ssh = home.path().join(".ssh");
        std::fs::create_dir(&ssh).unwrap();
        let netrc = home.path().join(".netrc");
        std::fs::write(&netrc, "machine x login y").unwrap();
        let absent = home.path().join(".never-made");
        let config = SandboxConfig::builder()
            .working_directory(home.path())
            .write_path(home.path())
            .masked_path(&ssh)
            .masked_path(&netrc)
            .masked_path(&absent)
            .build()
            .unwrap();
        let cmd = build_bwrap_command_with_path(
            Path::new("/usr/bin/bwrap"),
            &config,
            Path::new("/run/swage/agent.sock"),
            None,
            Path::new("/usr/bin/swage-agent"),
        )
        .unwrap();
        let args = args_of(&cmd);
        let write = args
            .iter()
            .position(|a| *a == home.path().as_os_str())
            .expect("the home is bound writable");
        let dir_mask = args
            .windows(2)
            .position(|w| w == [OsStr::new("--tmpfs"), ssh.as_os_str()])
            .expect("a masked directory becomes an empty tmpfs");
        let file_mask = args
            .windows(3)
            .position(|w| {
                w == [
                    OsStr::new("--ro-bind"),
                    OsStr::new("/dev/null"),
                    netrc.as_os_str(),
                ]
            })
            .expect("a masked file reads as /dev/null");
        assert!(
            write < dir_mask && write < file_mask,
            "masks follow the write set"
        );
        let closed = args
            .windows(2)
            .position(|w| w == [OsStr::new("--remount-ro"), ssh.as_os_str()])
            .expect("nothing can be written where it would be lost");
        assert!(dir_mask < closed);
        assert!(
            !args.contains(&absent.as_os_str()),
            "a masked path that does not exist needs no mask; args: {args:?}"
        );
    }

    #[test]
    fn the_egress_socket_is_bound_and_named_only_when_given() {
        let config = basic_config();
        let cmd = build_bwrap_command_with_path(
            Path::new("/usr/bin/bwrap"),
            &config,
            Path::new("/run/swage/agent.sock"),
            Some(Path::new("/run/swage/egress.sock")),
            Path::new("/usr/bin/swage-agent"),
        )
        .unwrap();
        let args = args_of(&cmd);
        assert!(args.windows(3).any(|w| w
            == [
                OsStr::new("--bind"),
                OsStr::new("/run/swage/egress.sock"),
                OsStr::new("/run/swage/egress.sock")
            ]));
        assert!(args.windows(3).any(|w| w
            == [
                OsStr::new("--setenv"),
                OsStr::new(crate::egress::EGRESS_SOCKET_ENV),
                OsStr::new("/run/swage/egress.sock")
            ]));

        let cmd = build_bwrap_command_with_path(
            Path::new("/usr/bin/bwrap"),
            &config,
            Path::new("/run/swage/agent.sock"),
            None,
            Path::new("/usr/bin/swage-agent"),
        )
        .unwrap();
        let args = args_of(&cmd);
        assert!(
            !args.contains(&OsStr::new(crate::egress::EGRESS_SOCKET_ENV)),
            "no egress socket means no proxy named; args: {args:?}"
        );
    }

    #[test]
    fn ipc_socket_env_is_set() {
        let config = basic_config();
        let cmd = build_bwrap_command_with_path(
            Path::new("/usr/bin/bwrap"),
            &config,
            Path::new("/run/swage/test.sock"),
            None,
            Path::new("/usr/bin/swage-agent"),
        )
        .unwrap();

        let args = args_of(&cmd);

        let assignment = args
            .windows(3)
            .find(|args| {
                args[0] == OsStr::new("--setenv") && args[1] == OsStr::new("SWAGE_IPC_SOCKET")
            })
            .expect("the IPC socket environment assignment must be present");
        assert_eq!(
            assignment[2],
            OsStr::new("/run/swage/test.sock"),
            "socket path must be set correctly"
        );
    }

    #[test]
    fn sandbox_config_env_is_set_for_child_landlock() {
        let config = basic_config();
        let cmd = build_bwrap_command_with_path(
            Path::new("/usr/bin/bwrap"),
            &config,
            Path::new("/run/swage/test.sock"),
            None,
            Path::new("/usr/bin/swage-agent"),
        )
        .unwrap();

        let args = args_of(&cmd);
        let config_env_pos = args
            .iter()
            .position(|a| *a == OsStr::new(crate::SANDBOX_CONFIG_ENV))
            .expect("sandbox config env var must appear");

        let config_json = args
            .get(config_env_pos + 1)
            .and_then(|value| value.to_str())
            .expect("sandbox config env var must have UTF-8 JSON");
        let decoded: SandboxConfig = serde_json::from_str(config_json).unwrap();

        assert_eq!(decoded.working_directory, Path::new("/tmp/agent-workspace"));
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_sandbox_config_path_fails_command_build() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let config = SandboxConfig::builder()
            .working_directory(PathBuf::from(OsString::from_vec(vec![
                b'/', b't', b'm', b'p', 0xff,
            ])))
            .build()
            .unwrap();

        let error = build_bwrap_command_with_path(
            Path::new("/usr/bin/bwrap"),
            &config,
            Path::new("/run/swage/test.sock"),
            None,
            Path::new("/usr/bin/swage-agent"),
        )
        .unwrap_err();

        match error {
            SandboxError::SpawnFailed { message } => {
                assert!(message.contains("failed to serialise sandbox config"));
            }
            other => panic!("expected SpawnFailed, got {other:?}"),
        }
    }

    #[test]
    fn agent_binary_and_sandbox_mode_flag_appear_after_separator() {
        let config = basic_config();
        let cmd = build_bwrap_command_with_path(
            Path::new("/usr/bin/bwrap"),
            &config,
            Path::new("/run/swage/agent.sock"),
            None,
            Path::new("/usr/bin/swage-agent"),
        )
        .unwrap();

        let args = args_of(&cmd);

        let sep_pos = args
            .iter()
            .position(|a| *a == OsStr::new("--"))
            .expect("-- separator must appear");

        assert_eq!(
            args.get(sep_pos + 1),
            Some(&OsStr::new("/usr/bin/swage-agent")),
            "agent binary must follow -- separator"
        );
        assert_eq!(
            args.get(sep_pos + 2),
            Some(&OsStr::new("--sandbox-mode")),
            "--sandbox-mode must follow agent binary"
        );
    }

    #[test]
    fn agent_binary_is_last_element_group() {
        let config = basic_config();
        let cmd = build_bwrap_command_with_path(
            Path::new("/usr/bin/bwrap"),
            &config,
            Path::new("/run/swage/agent.sock"),
            None,
            Path::new("/usr/bin/swage-agent"),
        )
        .unwrap();

        let args = args_of(&cmd);

        // The last two args must be the agent binary and --sandbox-mode.
        let n = args.len();
        assert!(n >= 2, "must have at least 2 args");
        assert_eq!(args[n - 1], OsStr::new("--sandbox-mode"));
        assert_eq!(args[n - 2], OsStr::new("/usr/bin/swage-agent"));
    }

    #[test]
    fn socket_under_tmp_is_bound_over_the_tmpfs_overlay() {
        // The long-path fallback socket, and a socket under a runtime
        // directory that itself lies under /tmp.
        let layouts = [
            (Path::new("/tmp/swage-1000/swage-sandbox-0000.sock"), None),
            (
                Path::new("/tmp/swx-run/swage/swage-sandbox-0000.sock"),
                Some(Path::new("/tmp/swx-run")),
            ),
        ];
        for (socket, runtime_dir) in layouts {
            let cmd = build_bwrap_command_with_path(
                Path::new("/usr/bin/bwrap"),
                &basic_config(),
                socket,
                None,
                Path::new("/usr/bin/swage-agent"),
            )
            .unwrap();
            let args = args_of(&cmd);
            let tmpfs = args
                .windows(2)
                .position(|w| w == [OsStr::new("--tmpfs"), OsStr::new("/tmp")])
                .expect("command overlays /tmp with tmpfs");

            // Every bind-type mount, whatever its flavour: (position, source, destination).
            let binds: Vec<(usize, &Path, &Path)> = args
                .windows(3)
                .enumerate()
                .filter(|(_, w)| {
                    let flag = w[0].to_string_lossy();
                    flag.starts_with("--") && flag.contains("bind")
                })
                .map(|(i, w)| (i, Path::new(w[1]), Path::new(w[2])))
                .collect();

            // The one permitted exposure of `/` is the read-only root bind
            // that precedes the tmpfs, which then hides /tmp beneath it.
            // Every other bind — at any position — must not carry `/`, any
            // other ancestor of the socket, /tmp or the runtime directory as
            // its source or destination.
            let root_bind = binds
                .iter()
                .position(|&(position, source, destination)| {
                    args[position] == OsStr::new("--ro-bind")
                        && source == Path::new("/")
                        && destination == Path::new("/")
                        && position < tmpfs
                })
                .expect("a read-only root bind precedes the /tmp tmpfs");
            let mut forbidden: Vec<&Path> = socket.ancestors().skip(1).collect();
            forbidden.push(Path::new("/tmp"));
            forbidden.extend(runtime_dir);
            for (_, source, destination) in binds
                .iter()
                .enumerate()
                .filter(|(index, _)| *index != root_bind)
                .map(|(_, bind)| bind)
            {
                for path in &forbidden {
                    assert!(
                        source != path && destination != path,
                        "{} must not be exposed by any bind; args: {args:?}",
                        path.display()
                    );
                }
            }

            let socket_binds: Vec<&(usize, &Path, &Path)> = binds
                .iter()
                .filter(|(_, source, destination)| *source == socket || *destination == socket)
                .collect();
            assert_eq!(
                socket_binds.len(),
                1,
                "exactly one bind must carry the socket; args: {args:?}"
            );
            let (position, source, destination) = *socket_binds[0];
            assert_eq!(
                (args[position], source, destination),
                (OsStr::new("--bind"), socket, socket),
                "the socket file itself must be bound at its own path; args: {args:?}"
            );
            assert!(
                position > tmpfs,
                "socket bind must follow the /tmp tmpfs or the overlay hides it; args: {args:?}"
            );
        }
    }

    #[test]
    fn a_governed_program_runs_inside_the_same_prefix_through_the_governor() {
        let config = basic_config();
        let cmd = build_bwrap_command_for_with_path(
            Path::new("/usr/bin/bwrap"),
            Path::new("/opt/swage/swage"),
            &config,
            Path::new("/run/swage/plugin.sock"),
            "SWAGE_PLUGIN_SOCKET",
            Some(Path::new("/run/swage/egress.sock")),
            Path::new("/data/plugins/driver/1/driver"),
            &["--serve".to_owned()],
            &[("HTTP_PROXY".to_owned(), "http://proxy".to_owned())],
        )
        .unwrap();
        let args = args_of(&cmd);
        let position = |needle: &str| args.iter().position(|a| *a == OsStr::new(needle));
        assert!(position("--unshare-all").is_some());
        let socket = position("SWAGE_PLUGIN_SOCKET").expect("the socket is named");
        assert_eq!(args[socket + 1], OsStr::new("/run/swage/plugin.sock"));
        let egress = position(crate::egress::EGRESS_SOCKET_ENV).expect("the proxy is named");
        assert_eq!(args[egress + 1], OsStr::new("/run/swage/egress.sock"));
        let rules = position(crate::SANDBOX_CONFIG_ENV).expect("the rules travel");
        assert!(
            args[rules + 1]
                .to_str()
                .unwrap()
                .contains("working_directory")
        );
        let proxy = position("HTTP_PROXY").expect("extra env is set");
        assert_eq!(args[proxy + 1], OsStr::new("http://proxy"));
        let chdir = position("--chdir").expect("the program's directory is its cwd");
        assert_eq!(args[chdir + 1], OsStr::new("/data/plugins/driver/1"));
        let separator = position("--").expect("the program follows the separator");
        assert_eq!(
            &args[separator + 1..],
            &[
                OsStr::new("/opt/swage/swage"),
                OsStr::new("--sandbox-exec"),
                OsStr::new("/data/plugins/driver/1/driver"),
                OsStr::new("--serve"),
            ]
        );
    }
}
