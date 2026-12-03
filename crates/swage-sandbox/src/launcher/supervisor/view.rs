//! Filesystem projection for installation-registered exports.

use std::collections::BTreeMap;
use std::ffi::{CString, OsStr};
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::{AsFd, AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{
    DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt, chown, symlink,
};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

use swage_protocol::client::question::LocationAccess;
use swage_protocol::sandbox::placement::{PlacementGrant, PlacementRequest, PlacementWorker};

use crate::launcher::ToolPlacement;

mod mixed;
pub use mixed::ManagedExport;

/// A root selected by the installation. The backing directory is a pinned
/// export containing only grantable data, with private mount propagation.
pub struct RegisteredExport {
    visible: PathBuf,
    backing: File,
    access: LocationAccess,
}

impl RegisteredExport {
    /// Register an installation-owned, private export containing only
    /// grantable data. The caller supplies a pinned backing mount, not a
    /// descriptor obtained from a gateway request.
    pub fn new(visible: PathBuf, backing: File, access: LocationAccess) -> io::Result<Self> {
        let path = worker_relative(&visible)?;
        if path.as_os_str().is_empty() || !backing.metadata()?.is_dir() {
            return Err(refused(
                "a registered export must be a directory below the host root",
            ));
        }
        verify_identity(&visible, &backing)?;
        Ok(Self {
            visible,
            backing,
            access,
        })
    }
}

/// The numeric ownership map for this installation's project files.
#[derive(Clone, Copy)]
pub struct WorkerIdMap {
    pub operator_uid: u32,
    pub operator_gid: u32,
    pub tool_uid: u32,
    pub tool_gid: u32,
}

#[derive(Default)]
pub struct PlacementExports {
    pub registered: Vec<RegisteredExport>,
    pub managed: Vec<ManagedExport>,
}

/// A view and its namespace lease. Only release it after the tool unit stops.
pub struct RegisteredView<Network> {
    directory: PathBuf,
    has_root_mount: bool,
    managed: Vec<mixed::ManagedLease>,
    _network: Network,
}

impl<Network> RegisteredView<Network> {
    pub(super) fn mount_plugin(
        &self,
        packages: &Path,
        name: &str,
        revision: u32,
    ) -> io::Result<()> {
        if !matches!(
            Path::new(name).components().collect::<Vec<_>>().as_slice(),
            [Component::Normal(component)] if *component == name
        ) || revision == 0
        {
            return Err(refused("expected an installed plugin name and revision"));
        }
        let packages = directory_handle(packages)?;
        let package = open_beneath(
            &packages,
            &Path::new(name).join(revision.to_string()),
            true,
            libc::RESOLVE_NO_XDEV,
        )?;
        let target = self.directory.join("package");
        fs::create_dir(&target)?;
        mount(
            &fd_path(&package),
            &target,
            &["--no-canonicalize", "--bind", "-o", "ro,nosuid,nodev"],
        )
    }

    pub(super) fn mount_codex(
        &self,
        runtime: &Path,
        state: Option<(&Path, &WorkerIdMap)>,
    ) -> io::Result<()> {
        let root = self.directory.join("root");
        let runtime_target = root.join("opt/swage/codex");
        fs::create_dir_all(&runtime_target)?;
        mount(
            runtime,
            &runtime_target,
            &["--bind", "-o", "ro,nosuid,nodev"],
        )?;
        if let Some((state, ids)) = state {
            let state_target = root.join("var/lib/swage-codex");
            fs::create_dir_all(&state_target)?;
            let user_map = format!("{}:{}:1", ids.operator_uid, ids.tool_uid);
            let group_map = format!("{}:{}:1", ids.operator_gid, ids.tool_gid);
            mount(
                &fd_path(&directory_handle(state)?),
                &state_target,
                &[
                    "--internal-only",
                    "--no-canonicalize",
                    "--no-mtab",
                    "--bind",
                    "--map-users",
                    "0:0:1",
                    "--map-users",
                    &user_map,
                    "--map-groups",
                    "0:0:1",
                    "--map-groups",
                    &group_map,
                    "-o",
                    "rw,nosuid,nodev,noexec",
                ],
            )?;
        }
        Ok(())
    }

    /// Assemble the fixed runtime, exact registered grants and /work alias.
    /// The network argument carries the independently provisioned namespace
    /// and its lifetime guard.
    pub fn prepare(
        placement: &ToolPlacement,
        request: &PlacementRequest,
        exports: &PlacementExports,
        runtime: &Path,
        ids: &WorkerIdMap,
        namespace: &File,
        network: Network,
    ) -> io::Result<Self> {
        Self::prepare_in(
            placement.directory(),
            request,
            exports,
            runtime,
            ids,
            namespace,
            network,
        )
    }

    fn prepare_in(
        directory: PathBuf,
        request: &PlacementRequest,
        exports: &PlacementExports,
        runtime: &Path,
        ids: &WorkerIdMap,
        namespace: &File,
        network: Network,
    ) -> io::Result<Self> {
        validate_ids(ids)?;
        validate_namespace(namespace)?;
        validate_grants(request)?;
        let service = matches!(request.worker, PlacementWorker::CodexAppServer);
        let mut direct = Vec::new();
        let mut mediated = BTreeMap::<usize, Vec<PlacementGrant>>::new();
        for grant in &request.grants {
            if let Some(index) = exports
                .managed
                .iter()
                .position(|export| grant.path.starts_with(&export.visible))
            {
                mediated.entry(index).or_default().push(grant.clone());
            } else {
                direct.push(grant.clone());
            }
        }
        let plan = plan_direct(&direct, &exports.registered)?;
        let runtime_paths = runtime_entries(runtime)?;
        let direct_paths = plan.iter().map(|(_, path, _)| Ok(path.as_path()));
        let managed_paths = mediated.keys().map(|index| {
            let path = worker_relative(&exports.managed[*index].visible)?;
            validate_managed_mount_destination(path)?;
            if plan
                .iter()
                .any(|(_, other, _)| path.starts_with(other) || other.starts_with(path))
            {
                return Err(refused("a direct grant overlaps a managed export"));
            }
            Ok(path)
        });
        for path in direct_paths.chain(managed_paths) {
            let path = path?;
            if runtime_paths.iter().any(|entry| {
                path.components()
                    .next()
                    .is_some_and(|top| top.as_os_str() == entry.file_name())
            }) {
                return Err(refused(
                    "a workspace grant overlaps the installed worker runtime",
                ));
            }
        }
        let parent = directory.parent().expect("placement parent");
        let parent_metadata = fs::symlink_metadata(parent)?;
        if !parent_metadata.is_dir()
            || parent_metadata.uid() != 0
            || parent_metadata.mode() & 0o022 != 0
        {
            return Err(refused("the placement parent must be controlled by root"));
        }
        fs::DirBuilder::new().mode(0o700).create(&directory)?;
        let mut view = Self {
            directory,
            has_root_mount: false,
            managed: Vec::new(),
            _network: network,
        };
        let root = view.directory.join("root");
        fs::create_dir(&root)?;
        mount(&root, &root, &["--bind"])?;
        view.has_root_mount = true;
        command(
            "/usr/bin/mount",
            &[OsStr::new("--make-private"), root.as_os_str()],
        )?;

        for directory in [
            "home",
            "home/tool",
            "tmp",
            "dev",
            "proc",
            "sys",
            "run",
            "run/swage",
        ] {
            fs::create_dir(root.join(directory))?;
        }
        chown(
            root.join("home/tool"),
            Some(ids.tool_uid),
            Some(ids.tool_gid),
        )?;
        fs::set_permissions(root.join("home/tool"), fs::Permissions::from_mode(0o700))?;
        fs::set_permissions(root.join("tmp"), fs::Permissions::from_mode(0o1777))?;

        for entry in runtime_paths {
            let from = entry.path();
            let to = root.join(entry.file_name());
            let kind = entry.file_type()?;
            if kind.is_symlink() {
                symlink(fs::read_link(&from)?, &to)?;
            } else {
                if kind.is_dir() {
                    fs::create_dir(&to)?;
                } else if kind.is_file() {
                    File::create_new(&to)?;
                } else {
                    return Err(refused("the worker runtime contains a special file"));
                }
                mount(&from, &to, &["--bind", "-o", "ro,nosuid,nodev"])?;
            }
        }

        let user_map = format!("{}:{}:1", ids.operator_uid, ids.tool_uid);
        let group_map = format!("{}:{}:1", ids.operator_gid, ids.tool_gid);
        let staging = root.join("run/swage/export");
        fs::create_dir(&staging)?;
        let staging_file = root.join("run/swage/export-file");
        File::create_new(&staging_file)?;
        let mut projected = Vec::<&Path>::new();
        for (backing, path, access) in &plan {
            let directory = backing.metadata()?.is_dir();
            let target = if let Some(parent) = projected
                .iter()
                .rev()
                .find(|parent| path.starts_with(parent))
            {
                pin_reserved_slot(&root, parent, path, directory)?
            } else {
                let destination = root.join(path);
                if directory {
                    fs::create_dir_all(&destination)?;
                } else {
                    fs::create_dir_all(destination.parent().expect("a grant has a parent"))?;
                    File::create_new(&destination)?;
                }
                open_beneath(&directory_handle(&root)?, path, directory, 0)?
            };
            let staging = if directory { &staging } else { &staging_file };
            let options = match access {
                LocationAccess::Read => "ro,nosuid,nodev",
                LocationAccess::Write => "rw,nosuid,nodev",
            };
            mount(
                &fd_path(backing),
                staging,
                &[
                    "--internal-only",
                    "--no-canonicalize",
                    "--no-mtab",
                    "--bind",
                    "--map-users",
                    "0:0:1",
                    "--map-users",
                    &user_map,
                    "--map-groups",
                    "0:0:1",
                    "--map-groups",
                    &group_map,
                    "-o",
                    options,
                ],
            )?;
            attach_at(staging, &target)?;
            detach(staging)?;
            projected.push(path);
        }
        fs::remove_dir(&staging)?;
        fs::remove_file(&staging_file)?;

        let mut managed_work = false;
        for (index, grants) in mediated {
            let export = &exports.managed[index];
            let staging = view.directory.join(format!("managed-{index}"));
            fs::create_dir(&staging)?;
            let lease = export.project_at(&staging, &grants)?;
            let destination = root.join(worker_relative(&export.visible)?);
            fs::create_dir_all(&destination)?;
            let fd = lease.as_fd().as_raw_fd();
            mount(
                Path::new(&format!("/proc/{}/fd/{fd}", std::process::id())),
                &destination,
                &["--no-canonicalize", "--bind"],
            )?;
            view.managed.push(lease);
            managed_work |= request.working_directory.starts_with(&export.visible);
        }

        let relative = worker_relative(&request.working_directory)?;
        if service {
            fs::create_dir(root.join("work"))?;
        }
        let work = pin_directory(&root, relative)?;
        if let Some(directory) = &request.settings.tool_output_directory {
            let output = worker_relative(directory)?;
            pin_directory(&root, output)?;
        }
        if service {
            mount(
                &root.join("work"),
                &root.join("work"),
                &["--bind", "-o", "ro,nosuid,nodev,noexec"],
            )?;
        } else if managed_work {
            // A single mount gives both spellings the same rename domain.
            symlink(&request.working_directory, root.join("work"))?;
        } else {
            // The complete tree and its mount flags travel together.
            fs::create_dir(root.join("work"))?;
            mount(
                &fd_path(&work),
                &root.join("work"),
                &["--no-canonicalize", "--rbind"],
            )?;
        }
        let net = view.directory.join("net");
        File::create_new(&net)?;
        mount(&fd_path(namespace), &net, &["--no-canonicalize", "--bind"])?;
        Ok(view)
    }
}

impl<Network> Drop for RegisteredView<Network> {
    fn drop(&mut self) {
        if let Err(error) = detach(&self.directory.join("package"))
            && !matches!(error.raw_os_error(), Some(libc::EINVAL | libc::ENOENT))
        {
            tracing::error!(%error, "retaining placement after plugin package unmount failed");
            return;
        }
        if self.has_root_mount
            && let Err(error) = detach(&self.directory.join("root"))
        {
            tracing::error!(%error, "retaining placement after tool root unmount failed");
            return;
        }
        if let Err(error) = detach(&self.directory.join("net"))
            && !matches!(error.raw_os_error(), Some(libc::EINVAL | libc::ENOENT))
        {
            tracing::error!(%error, "retaining placement after tool network unmount failed");
            return;
        }
        self.managed.clear();
        if let Err(error) = fs::remove_dir_all(&self.directory) {
            tracing::warn!(%error, "could not remove the placement directory");
        }
    }
}

fn mount(source: &Path, target: &Path, options: &[&str]) -> io::Result<()> {
    let mut args: Vec<_> = options.iter().map(OsStr::new).collect();
    args.extend([source.as_os_str(), target.as_os_str()]);
    command("/usr/bin/mount", &args)
}

fn detach(path: &Path) -> io::Result<()> {
    let path = CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: path is NUL terminated. Detach releases the whole mount tree.
    let result = unsafe { libc::umount2(path.as_ptr(), libc::MNT_DETACH) };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn attach_at(source: &Path, destination: &File) -> io::Result<()> {
    let source = CString::new(source.as_os_str().as_bytes())?;
    // SAFETY: source is NUL terminated. open_tree returns a new descriptor.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_open_tree,
            libc::AT_FDCWD,
            source.as_ptr(),
            libc::OPEN_TREE_CLONE | libc::OPEN_TREE_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: open_tree transferred ownership on success.
    let tree = unsafe { File::from_raw_fd(fd as libc::c_int) };
    // SAFETY: both descriptors remain open. Empty paths select their pinned
    // mount and directory respectively.
    let result = unsafe {
        libc::syscall(
            libc::SYS_move_mount,
            tree.as_raw_fd(),
            c"".as_ptr(),
            destination.as_raw_fd(),
            c"".as_ptr(),
            libc::MOVE_MOUNT_F_EMPTY_PATH | libc::MOVE_MOUNT_T_EMPTY_PATH,
        )
    };
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(test)]
fn plan(
    request: &PlacementRequest,
    exports: &[RegisteredExport],
) -> io::Result<Vec<(File, PathBuf, LocationAccess)>> {
    validate_grants(request)?;
    plan_direct(&request.grants, exports)
}

fn plan_direct(
    requested: &[PlacementGrant],
    exports: &[RegisteredExport],
) -> io::Result<Vec<(File, PathBuf, LocationAccess)>> {
    let mut grants = BTreeMap::<PathBuf, (File, LocationAccess, u64)>::new();
    for grant in requested {
        let path = worker_relative(&grant.path)?;
        validate_mount_destination(path)?;
        let export = exports
            .iter()
            .filter(|export| grant.path.starts_with(&export.visible))
            .max_by_key(|export| export.visible.components().count())
            .ok_or_else(|| refused("the requested location has no registered export"))?;
        if !export.access.includes(grant.access) {
            return Err(refused(
                "the registered export does not allow the requested access",
            ));
        }
        verify_identity(&export.visible, &export.backing)?;
        let relative = grant
            .path
            .strip_prefix(&export.visible)
            .map_err(io::Error::other)?;
        let backing = if relative.as_os_str().is_empty() {
            export.backing.try_clone()?
        } else {
            open_beneath(&export.backing, relative, false, libc::RESOLVE_NO_XDEV)?
        };
        let identity = verify_identity(&grant.path, &backing)?;
        if grants.iter().any(|(other, (_, _, device))| {
            *device == identity.dev() && (path.starts_with(other) || other.starts_with(path))
        }) {
            return Err(refused(
                "overlapping grants on one volume require a mixed filesystem view",
            ));
        }
        if grants.values().any(|(_, other_access, other_device)| {
            *other_device == identity.dev() && *other_access != grant.access
        }) {
            return Err(refused(
                "different access levels on the same export volume require a mixed filesystem view",
            ));
        }
        if grants
            .insert(path.to_path_buf(), (backing, grant.access, identity.dev()))
            .is_some()
        {
            return Err(refused("the placement repeats a location grant"));
        }
    }
    Ok(grants
        .into_iter()
        .map(|(path, (backing, access, _))| (backing, path, access))
        .collect())
}

fn validate_grants(request: &PlacementRequest) -> io::Result<()> {
    if matches!(request.worker, PlacementWorker::CodexAppServer) {
        if request.working_directory != Path::new("/work")
            || !request.grants.is_empty()
            || request.settings.tool_output_directory.is_some()
            || request.git.is_some()
            || request.network != swage_protocol::client::settings::SandboxNetwork::Open
        {
            return Err(refused(
                "the App Server accepts only installation-owned reach",
            ));
        }
        return Ok(());
    }
    let mut grants = BTreeMap::new();
    for grant in &request.grants {
        let path = worker_relative(&grant.path)?;
        if grants.insert(path, grant.access).is_some() {
            return Err(refused("the placement repeats a location grant"));
        }
    }
    let directory = worker_relative(&request.working_directory)?;
    if !grants.keys().any(|root| directory.starts_with(root)) {
        return Err(refused(
            "the working directory is outside the registered grants",
        ));
    }
    if let Some(directory) = &request.settings.tool_output_directory {
        let relative = worker_relative(directory)?;
        let access = grants
            .iter()
            .rev()
            .find_map(|(root, access)| relative.starts_with(root).then_some(*access));
        if access != Some(LocationAccess::Write) {
            return Err(refused(
                "the tool output directory requires a writable grant",
            ));
        }
    }
    Ok(())
}

fn validate_managed_mount_destination(path: &Path) -> io::Result<()> {
    if !path.starts_with("tmp") && !path.starts_with("run") {
        return validate_mount_destination(path);
    }
    // The managed filesystem may occupy a child of these directories.
    // The worker's runtime directories and control mounts stay reserved.
    if path == Path::new("tmp")
        || path == Path::new("run")
        || path.starts_with("run/swage")
        || path.starts_with("run/swage-launch")
    {
        return Err(refused("a managed export overlaps worker control paths"));
    }
    Ok(())
}

fn validate_mount_destination(path: &Path) -> io::Result<()> {
    if path.as_os_str().is_empty()
        || [
            "work",
            "tmp",
            "dev",
            "proc",
            "sys",
            "run",
            "home/tool",
            "opt/swage/codex",
            "var/lib/swage-codex",
            "usr",
        ]
        .iter()
        .any(|reserved| path.starts_with(reserved) || Path::new(reserved).starts_with(path))
    {
        return Err(refused(
            "a requested grant overlaps a reserved worker location",
        ));
    }
    Ok(())
}

fn worker_relative(path: &Path) -> io::Result<&Path> {
    if path
        .components()
        .any(|part| matches!(part, Component::ParentDir | Component::CurDir))
    {
        return Err(refused("the placement requires resolved absolute paths"));
    }
    path.strip_prefix("/")
        .map_err(|_| refused("the placement requires absolute paths"))
}

fn verify_identity(visible: &Path, backing: &File) -> io::Result<fs::Metadata> {
    let resolved = fs::symlink_metadata(visible)?;
    let pinned = backing.metadata()?;
    if !(resolved.is_dir() || resolved.is_file())
        || resolved.dev() != pinned.dev()
        || resolved.ino() != pinned.ino()
    {
        return Err(refused(
            "the visible grant no longer names the registered export",
        ));
    }
    Ok(pinned)
}

fn runtime_entries(runtime: &Path) -> io::Result<Vec<fs::DirEntry>> {
    let metadata = fs::symlink_metadata(runtime)?;
    if !metadata.is_dir() || metadata.uid() != 0 || metadata.mode() & 0o022 != 0 {
        return Err(refused(
            "the installed worker runtime must be controlled by root",
        ));
    }
    let mut entries = fs::read_dir(runtime)?.collect::<io::Result<Vec<_>>>()?;
    entries.sort_by_key(fs::DirEntry::file_name);
    Ok(entries)
}

fn pin_directory(root: &Path, relative: &Path) -> io::Result<File> {
    pin_beneath(&directory_handle(root)?, relative)
}

fn directory_handle(root: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(root)
}

fn pin_beneath(root: &File, relative: &Path) -> io::Result<File> {
    open_beneath(root, relative, true, 0)
}

fn open_beneath(root: &File, relative: &Path, directory: bool, extra: u64) -> io::Result<File> {
    let flags = if directory { libc::O_DIRECTORY } else { 0 };
    open_beneath_with(root, relative, flags, extra)
}

fn open_beneath_with(root: &File, relative: &Path, flags: i32, extra: u64) -> io::Result<File> {
    let path = CString::new(relative.as_os_str().as_bytes())?;
    // SAFETY: all integer fields of open_how accept zero.
    let mut how: libc::open_how = unsafe { std::mem::zeroed() };
    how.flags = (libc::O_PATH | flags | libc::O_CLOEXEC) as u64;
    how.resolve = libc::RESOLVE_BENEATH | libc::RESOLVE_NO_SYMLINKS | extra;
    // SAFETY: root is open and path and how are valid for the call.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            root.as_raw_fd(),
            path.as_ptr(),
            &raw const how,
            std::mem::size_of_val(&how),
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: successful openat2 returned ownership of this fd.
    Ok(unsafe { File::from_raw_fd(fd as libc::c_int) })
}

fn pin_reserved_slot(root: &Path, parent: &Path, slot: &Path, directory: bool) -> io::Result<File> {
    let suffix = slot.strip_prefix(parent).map_err(io::Error::other)?;
    let mut current = pin_directory(root, parent)?;
    let mut components = suffix.components().peekable();
    while let Some(component) = components.next() {
        let metadata = current.metadata()?;
        let writable_by_tools = metadata.mode() & 0o022 != 0;
        if metadata.uid() != 0 || (writable_by_tools && metadata.mode() & 0o1000 == 0) {
            return Err(refused("the nested export requires a protected mount slot"));
        }
        current = open_beneath(
            &current,
            Path::new(component.as_os_str()),
            directory || components.peek().is_some(),
            0,
        )?;
    }
    let metadata = current.metadata()?;
    if metadata.uid() != 0 || metadata.mode() & 0o022 != 0 || metadata.is_dir() != directory {
        return Err(refused(
            "the nested export's mount slot must belong to root",
        ));
    }
    Ok(current)
}

fn validate_namespace(namespace: &File) -> io::Result<()> {
    // SAFETY: this ioctl takes no pointer and namespace remains open.
    if unsafe { libc::ioctl(namespace.as_raw_fd(), libc::NS_GET_NSTYPE) } != libc::CLONE_NEWNET {
        return Err(refused(
            "the tool network requires a network namespace descriptor",
        ));
    }
    let current = fs::metadata("/proc/self/ns/net")?;
    let selected = namespace.metadata()?;
    if current.dev() == selected.dev() && current.ino() == selected.ino() {
        return Err(refused(
            "the tool network namespace must be separate from the supervisor",
        ));
    }
    Ok(())
}

fn validate_ids(ids: &WorkerIdMap) -> io::Result<()> {
    if ids.operator_uid == 0
        || ids.operator_gid == 0
        || ids.tool_uid == 0
        || ids.tool_gid == 0
        || ids.operator_uid == ids.tool_uid
        || ids.operator_gid == ids.tool_gid
    {
        return Err(refused(
            "the tool identity must be separate from the operator and root",
        ));
    }
    Ok(())
}

fn fd_path(file: &File) -> PathBuf {
    PathBuf::from(format!(
        "/proc/{}/fd/{}",
        std::process::id(),
        file.as_raw_fd()
    ))
}

fn command(program: &str, args: &[&OsStr]) -> io::Result<()> {
    let output = Command::new(program)
        .args(args)
        .env_clear()
        .stdin(Stdio::null())
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "{program} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(())
}

fn refused(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use swage_protocol::client::settings::SandboxNetwork;
    use swage_protocol::sandbox::placement::{PlacementGrant, PlacementWorker};

    fn grant(path: &Path, access: LocationAccess) -> PlacementGrant {
        PlacementGrant {
            path: path.to_path_buf(),
            access,
        }
    }

    fn export(path: &Path, access: LocationAccess) -> RegisteredExport {
        RegisteredExport::new(path.to_path_buf(), File::open(path).unwrap(), access).unwrap()
    }

    fn request(directory: &Path, grants: Vec<PlacementGrant>) -> PlacementRequest {
        PlacementRequest {
            git: None,
            worker: PlacementWorker::Tool,
            working_directory: directory.to_path_buf(),
            grants,
            network: SandboxNetwork::None,
            settings: swage_protocol::sandbox::worker::WorkerSettings::from_turn(
                &Default::default(),
                None,
            ),
        }
    }

    #[test]
    fn registered_views_refuse_unregistered_or_excess_grants() {
        let work = tempfile::tempdir().unwrap();
        let work = work.path();
        use LocationAccess::{Read, Write};
        let exports = [export(work, Read)];
        assert!(plan(&request(work, vec![grant(work, Read)]), &exports).is_ok());
        assert!(plan(&request(work, vec![grant(work, Read)]), &[]).is_err());
        assert!(plan(&request(work, vec![grant(work, Write)]), &exports).is_err());
    }

    #[test]
    fn registered_views_refuse_overlapping_grants() {
        let work = tempfile::tempdir().unwrap();
        let work = work.path();
        let child = work.join("reference");
        fs::create_dir(&child).unwrap();
        use LocationAccess::Read;
        let exports = [export(work, Read), export(&child, Read)];
        let request = request(work, vec![grant(work, Read), grant(&child, Read)]);
        let Err(error) = plan(&request, &exports) else {
            panic!("overlapping grants must be refused");
        };
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn registered_views_refuse_mixed_access_on_one_backing_volume() {
        let work = tempfile::tempdir().unwrap();
        let writable = work.path().join("project");
        let readable = work.path().join("reference");
        fs::create_dir(&writable).unwrap();
        fs::create_dir(&readable).unwrap();
        use LocationAccess::{Read, Write};
        let exports = [export(&writable, Write), export(&readable, Read)];
        let request = request(
            &writable,
            vec![grant(&writable, Write), grant(&readable, Read)],
        );
        assert!(plan(&request, &exports).is_err());
    }

    #[test]
    fn a_registered_export_covers_new_directories_beneath_it() {
        let project = tempfile::tempdir().unwrap();
        let exports = [export(project.path(), LocationAccess::Write)];
        let scratch = project.path().join("scratch");
        fs::create_dir(&scratch).unwrap();
        let request = request(&scratch, vec![grant(&scratch, LocationAccess::Write)]);
        let plan = plan(&request, &exports).unwrap();
        assert_eq!(plan.len(), 1);
        assert_eq!(
            plan[0].0.metadata().unwrap().ino(),
            scratch.metadata().unwrap().ino()
        );
        assert_eq!(plan[0].1, scratch.strip_prefix("/").unwrap());
    }

    #[test]
    fn managed_runtime_grants_preserve_worker_control_mounts() {
        for path in ["/run/user/1000/sw.fixture/data", "/tmp/sw.fixture/data"] {
            let root = Path::new(path);
            let work = root.join("scratch/session");
            let mut request = request(&work, vec![grant(&work, LocationAccess::Write)]);
            request.settings.tool_output_directory = Some(work.join("output"));
            validate_grants(&request).unwrap();
            validate_managed_mount_destination(worker_relative(root).unwrap()).unwrap();
            let error = plan_direct(&request.grants, &[]).unwrap_err();
            assert_eq!(
                error.to_string(),
                "a requested grant overlaps a reserved worker location"
            );
        }

        for reserved in [
            "run",
            "tmp",
            "run/swage",
            "run/swage-launch/task",
            "proc/task",
        ] {
            assert!(validate_managed_mount_destination(Path::new(reserved)).is_err());
        }
    }

    #[test]
    fn working_directory_pin_does_not_follow_symlinks() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("directory");
        fs::create_dir(&directory).unwrap();
        symlink(&directory, root.path().join("alias")).unwrap();
        let pin = pin_directory(root.path(), Path::new("directory")).unwrap();
        assert_eq!(
            pin.metadata().unwrap().ino(),
            directory.metadata().unwrap().ino()
        );
        assert!(pin_directory(root.path(), Path::new("alias")).is_err());
        assert!(pin_directory(root.path(), Path::new("..")).is_err());
    }

    #[test]
    #[ignore = "requires root, idmapped mounts and network namespace support"]
    fn registered_export_mounts_keep_access_and_release_the_view() {
        use super::super::network::private_loopback;

        // SAFETY: the test changes only its own thread's mount namespace.
        assert_eq!(
            unsafe { libc::unshare(libc::CLONE_NEWNS) },
            0,
            "{}",
            io::Error::last_os_error()
        );
        command(
            "/usr/bin/mount",
            &[OsStr::new("--make-rprivate"), OsStr::new("/")],
        )
        .unwrap();
        let fixture = tempfile::tempdir().unwrap();
        let project = fixture.path().join("project");
        let auxiliary = fixture.path().join("auxiliary");
        let runtime = fixture.path().join("runtime");
        let protected = project.join("operator");
        let reference = project.join("reference");
        fs::create_dir(&runtime).unwrap();
        fs::create_dir(&auxiliary).unwrap();
        mount(Path::new("tmpfs"), &auxiliary, &["-t", "tmpfs"]).unwrap();
        let guide = auxiliary.join("guide");
        fs::write(&guide, "single-file grant").unwrap();
        fs::write(auxiliary.join("neighbour"), "outside the grant").unwrap();
        fs::create_dir(&project).unwrap();
        mount(Path::new("tmpfs"), &project, &["-t", "tmpfs"]).unwrap();
        chown(&project, Some(0), Some(1000)).unwrap();
        fs::set_permissions(&project, fs::Permissions::from_mode(0o3770)).unwrap();
        fs::create_dir(&protected).unwrap();
        fs::set_permissions(&protected, fs::Permissions::from_mode(0o000)).unwrap();
        fs::create_dir(&reference).unwrap();
        let file = project.join("draft");
        fs::write(&file, "workspace").unwrap();
        chown(&file, Some(1000), Some(1000)).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        let backing = fixture.path().join("export");
        fs::create_dir(&backing).unwrap();
        mount(&project, &backing, &["--bind"]).unwrap();
        mount(Path::new("tmpfs"), &protected, &["-t", "tmpfs"]).unwrap();
        fs::write(protected.join("fixture"), "separate volume").unwrap();
        mount(Path::new("tmpfs"), &reference, &["-t", "tmpfs"]).unwrap();
        fs::write(reference.join("draft"), "reference").unwrap();
        chown(reference.join("draft"), Some(1000), Some(1000)).unwrap();

        let ids = WorkerIdMap {
            operator_uid: 1000,
            operator_gid: 1000,
            tool_uid: 62001,
            tool_gid: 62001,
        };
        let exports = PlacementExports {
            registered: vec![
                RegisteredExport::new(
                    project.clone(),
                    File::open(&backing).unwrap(),
                    LocationAccess::Write,
                )
                .unwrap(),
                export(&reference, LocationAccess::Read),
                export(&auxiliary, LocationAccess::Read),
            ],
            managed: Vec::new(),
        };
        let namespace = private_loopback().unwrap();
        let operator_grant = request(&protected, vec![grant(&protected, LocationAccess::Read)]);
        assert!(plan(&operator_grant, &exports.registered).is_err());
        for access in [LocationAccess::Read, LocationAccess::Write] {
            let directory = fixture.path().join("placement");
            let view = RegisteredView::prepare_in(
                directory.clone(),
                &request(
                    &project,
                    vec![grant(&project, access), grant(&guide, LocationAccess::Read)],
                ),
                &exports,
                &runtime,
                &ids,
                &namespace,
                (),
            )
            .unwrap();
            let work = directory.join("root/work");
            let guide_view = directory
                .join("root")
                .join(guide.strip_prefix("/").unwrap());
            assert_eq!(
                fs::read_to_string(&guide_view).unwrap(),
                "single-file grant"
            );
            assert!(!guide_view.with_file_name("neighbour").exists());
            assert!(!work.join("operator/fixture").exists());
            assert_eq!(work.join("draft").metadata().unwrap().uid(), ids.tool_uid);
            let result = write_as_tool(&File::open(&work).unwrap(), ids.tool_uid, ids.tool_gid);
            match access {
                LocationAccess::Read => {
                    assert_eq!(result.unwrap_err().raw_os_error(), Some(libc::EROFS));
                    assert_eq!(fs::read_to_string(&file).unwrap(), "workspace");
                }
                LocationAccess::Write => {
                    result.unwrap();
                    assert_eq!(fs::read_to_string(&file).unwrap(), "edited");
                    assert_eq!(file.metadata().unwrap().uid(), ids.operator_uid);
                }
            }
            drop(view);
            assert!(!directory.exists());
            assert!(protected.join("fixture").is_file());
        }
        let directory = fixture.path().join("placement");
        let mut mixed = request(
            &project,
            vec![
                grant(&project, LocationAccess::Write),
                grant(&reference, LocationAccess::Read),
            ],
        );
        mixed.settings.tool_output_directory = Some(reference.clone());
        assert!(plan(&mixed, &exports.registered).is_err());
        mixed.settings.tool_output_directory = Some(project.clone());
        let view = RegisteredView::prepare_in(
            directory.clone(),
            &mixed,
            &exports,
            &runtime,
            &ids,
            &namespace,
            (),
        )
        .unwrap();
        let work = directory.join("root/work");
        let absolute = directory
            .join("root")
            .join(reference.strip_prefix("/").unwrap());
        for alias in [work.join("reference"), absolute] {
            let reader = File::open(&alias).unwrap();
            assert_eq!(
                fs::read_to_string(alias.join("draft")).unwrap(),
                "reference"
            );
            let error = write_as_tool(&reader, ids.tool_uid, ids.tool_gid).unwrap_err();
            assert_eq!(error.raw_os_error(), Some(libc::EROFS));
        }
        write_as_tool(&File::open(work).unwrap(), ids.tool_uid, ids.tool_gid).unwrap();
        drop(view);
        assert!(!directory.exists());
        drop(exports);
        detach(&backing).unwrap();
        detach(&project).unwrap();
        detach(&auxiliary).unwrap();
    }

    fn write_as_tool(directory: &File, uid: u32, gid: u32) -> io::Result<()> {
        use std::io::Write;

        // SAFETY: setfsuid and setfsgid change only the calling thread.
        // openat uses a live directory descriptor and a NUL-terminated name.
        let fd = unsafe {
            let previous_gid = libc::syscall(libc::SYS_setfsgid, libc::c_uint::from(gid));
            let previous_uid = libc::syscall(libc::SYS_setfsuid, libc::c_uint::from(uid));
            let fd = libc::openat(
                directory.as_raw_fd(),
                c"draft".as_ptr(),
                libc::O_WRONLY | libc::O_TRUNC | libc::O_CLOEXEC,
            );
            let result = if fd < 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(fd)
            };
            libc::syscall(libc::SYS_setfsuid, previous_uid);
            libc::syscall(libc::SYS_setfsgid, previous_gid);
            result?
        };
        // SAFETY: successful openat returned ownership of this fd.
        unsafe { File::from_raw_fd(fd) }.write_all(b"edited")
    }
}
