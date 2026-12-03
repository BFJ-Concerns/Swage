//! Access decisions inside a mediated project tree. The backend supplies
//! resolved objects and directory slots from one stable namespace operation.
//! See the worked layout in `systemd/mixed-tree.md`.

use std::io;
use std::os::fd::{AsFd, BorrowedFd};
use std::path::Path;

use swage_protocol::client::question::LocationAccess;

/// An effective grant whose host object the supervisor has already resolved.
pub(super) struct PinnedGrant<'a> {
    pub destination: &'a Path,
    pub backing: BorrowedFd<'a>,
    pub access: LocationAccess,
}

/// Installation-owned backend for mixed exports. Its catalogue covers aliases
/// across the placement, including names outside the tree being mounted.
pub(super) trait MixedTreeServer {
    /// AsFd borrows the *projected* directory. Dropping the lease after the
    /// worker stops releases the filesystem and the retained backing pins.
    type Lease: AsFd;

    /// Prepare the tree rooted at `root` with the placement's complete set
    /// of grants. Read-only boundaries limit writes independently of grants.
    /// Every operator exclusion is an installation-owned object.
    /// Return an error before handoff if the view cannot enforce its policy.
    fn project(
        &self,
        root: &PinnedGrant<'_>,
        grants: &[PinnedGrant<'_>],
        read_only: &[BorrowedFd<'_>],
        operator_only: &[BorrowedFd<'_>],
    ) -> io::Result<Self::Lease>;
}

/// Rights on a pinned object, in increasing order of authority.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(super) enum Access {
    Hidden,
    ReadOnly,
    Writable,
}

impl Access {
    /// Intersect the grant at this name with the ceilings on the same backing
    /// object through all its names. Supply None for unknown provenance.
    /// An empty set of known names confers no access.
    pub(super) fn through_aliases(self, ceilings: impl IntoIterator<Item = Option<Self>>) -> Self {
        let ceiling = ceilings
            .into_iter()
            .map(|ceiling| ceiling.unwrap_or(Self::Hidden))
            .min()
            .unwrap_or(Self::Hidden);
        self.min(ceiling)
    }
}

/// One name in a pinned parent. A hidden entry stays occupied even though
/// lookup and directory enumeration omit it. A boundary's name, and every
/// name leading to it, stays fixed even while its parent accepts new entries.
#[derive(Clone, Copy)]
pub(super) enum Slot {
    Reserved,
    Vacant { parent: Access },
    Occupied { parent: Access, object: Access },
}

impl Slot {
    /// Exclusive creation of a new file or directory.
    pub(super) fn permits_create(self) -> bool {
        matches!(
            self,
            Self::Vacant {
                parent: Access::Writable
            }
        )
    }

    /// Ordinary rename, including atomic replacement. The filesystem applies
    /// its own type, ancestry, emptiness and rename-flag checks as well.
    pub(super) fn permits_rename_to(self, destination: Self) -> bool {
        self.permits_removal() && (destination.permits_create() || destination.permits_removal())
    }

    pub(super) fn permits_removal(self) -> bool {
        matches!(
            self,
            Self::Occupied {
                parent: Access::Writable,
                object: Access::Writable
            }
        )
    }
}

mod catalogue;
mod filesystem;

use std::fs::{self, File, Metadata};
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use fuser::BackgroundSession;
use swage_protocol::sandbox::placement::PlacementGrant;

use self::catalogue::{Catalogue, Policy, ROOT, errno};
use self::filesystem::View;
use super::{WorkerIdMap, directory_handle, open_beneath, worker_relative};

/// The private backing of a managed export has only one operator entrance.
/// Its kernel identity comes from the catalogue, shared with all worker views.
pub struct ManagedExport {
    pub(super) visible: PathBuf,
    operator_root: File,
    _operator_mount: BackgroundSession,
    tree: Arc<Mutex<Catalogue>>,
    ids: WorkerIdMap,
    next_policy: AtomicU64,
}

impl ManagedExport {
    /// Mount a dedicated backing directory as the operator's visible project.
    /// The installation supplies a root-private backing parent with no other
    /// writable entrances to the backing namespace.
    pub fn mount(
        backing: &Path,
        visible: PathBuf,
        operator_only: &[PathBuf],
        ids: WorkerIdMap,
    ) -> io::Result<Self> {
        let backing = backing.canonicalize()?;
        if worker_relative(&visible)?.as_os_str().is_empty()
            || visible.canonicalize()? != visible
            || backing.starts_with(&visible)
            || visible.starts_with(&backing)
        {
            return Err(super::refused(
                "the operator mount and its backing must be separate",
            ));
        }
        let parent = backing.parent().ok_or_else(|| errno(libc::EINVAL))?;
        let metadata = fs::metadata(parent)?;
        if metadata.uid() != 0 || metadata.mode() & 0o077 != 0 {
            return Err(super::refused(
                "a managed export requires a root-private backing parent",
            ));
        }
        if fs::read_dir(&visible)?.next().is_some() {
            return Err(super::refused("the operator mountpoint must be empty"));
        }
        let mut catalogue = Catalogue::load(directory_handle(&backing)?)?;
        for exclusion in operator_only {
            let relative = exclusion.strip_prefix(&visible).map_err(io::Error::other)?;
            if relative.as_os_str().is_empty() {
                return Err(super::refused(
                    "the whole operator mount cannot be reserved",
                ));
            }
            let ino = catalogue.inode(relative)?;
            catalogue
                .protected
                .extend(catalogue.node(ino)?.names.clone());
        }
        let tree = Arc::new(Mutex::new(catalogue));
        let operator_mount = View::mount(Arc::clone(&tree), None, ids, &visible)?;
        let operator_root = directory_handle(&visible)?;
        Ok(Self {
            visible,
            operator_root,
            _operator_mount: operator_mount,
            tree,
            ids,
            next_policy: AtomicU64::new(1),
        })
    }

    pub(super) fn project_at(
        &self,
        mountpoint: &Path,
        grants: &[PlacementGrant],
    ) -> io::Result<ManagedLease> {
        let mut handles = Vec::with_capacity(grants.len());
        for grant in grants {
            let relative = grant
                .path
                .strip_prefix(&self.visible)
                .map_err(io::Error::other)?;
            let file = if relative.as_os_str().is_empty() {
                self.operator_root.try_clone()?
            } else {
                open_beneath(&self.operator_root, relative, false, libc::RESOLVE_NO_XDEV)?
            };
            handles.push(file);
        }
        let pinned: Vec<_> = grants
            .iter()
            .zip(&handles)
            .map(|(grant, handle)| PinnedGrant {
                destination: &grant.path,
                backing: handle.as_fd(),
                access: grant.access,
            })
            .collect();
        let root = PinnedGrant {
            destination: &self.visible,
            backing: self.operator_root.as_fd(),
            access: LocationAccess::Read,
        };
        let tree = self.tree.lock().map_err(|_| errno(libc::EIO))?;
        let exclusions: Vec<_> = tree
            .protected
            .iter()
            .map(|path| tree.pin(tree.inode(path)?))
            .collect::<io::Result<_>>()?;
        drop(tree);
        let exclusions: Vec<_> = exclusions.iter().map(AsFd::as_fd).collect();
        let limits: Vec<_> = pinned
            .iter()
            .filter(|grant| grant.access == LocationAccess::Read)
            .map(|grant| grant.backing)
            .collect();
        Projection {
            export: self,
            mountpoint,
        }
        .project(&root, &pinned, &limits, &exclusions)
    }
}

struct Projection<'a> {
    export: &'a ManagedExport,
    mountpoint: &'a Path,
}

impl MixedTreeServer for Projection<'_> {
    type Lease = ManagedLease;

    fn project(
        &self,
        root: &PinnedGrant<'_>,
        grants: &[PinnedGrant<'_>],
        read_only: &[BorrowedFd<'_>],
        operator_only: &[BorrowedFd<'_>],
    ) -> io::Result<ManagedLease> {
        let export = self.export;
        let root_metadata = export.operator_root.metadata()?;
        if root.destination != export.visible || !same_pin(&root_metadata, &metadata(root.backing)?)
        {
            return Err(errno(libc::EXDEV));
        }

        // The operator view also uses the catalogue. Fetch attributes
        // from it before taking the lock, then verify the pinned inode
        // still matches the name in the catalogue.
        let grant_stats = grants
            .iter()
            .map(|grant| metadata(grant.backing))
            .collect::<io::Result<Vec<_>>>()?;
        let read_only_stats = read_only
            .iter()
            .copied()
            .map(metadata)
            .collect::<io::Result<Vec<_>>>()?;
        let operator_only_stats = operator_only
            .iter()
            .copied()
            .map(metadata)
            .collect::<io::Result<Vec<_>>>()?;
        let id = export.next_policy.fetch_add(1, Ordering::Relaxed);
        let mut tree = export.tree.lock().map_err(|_| errno(libc::EIO))?;
        if tree.failed {
            return Err(errno(libc::EIO));
        }
        let mut policy = Policy::default();
        for (grant, stat) in grants.iter().zip(grant_stats) {
            let relative = grant
                .destination
                .strip_prefix(&export.visible)
                .map_err(io::Error::other)?;
            if root_metadata.dev() != stat.dev() || tree.inode(relative)? != stat.ino() {
                return Err(errno(libc::ESTALE));
            }
            let access = match grant.access {
                LocationAccess::Read => Access::ReadOnly,
                LocationAccess::Write => Access::Writable,
            };
            if policy.grants.insert(relative.to_owned(), access).is_some() {
                return Err(errno(libc::EINVAL));
            }
        }
        for stat in read_only_stats {
            if stat.dev() != root_metadata.dev() {
                return Err(errno(libc::EXDEV));
            }
            policy
                .read_only
                .extend(tree.node(stat.ino())?.names.iter().cloned());
        }
        for stat in operator_only_stats {
            let ino = tree.pinned_inode(&stat)?;
            policy.hidden.extend(tree.node(ino)?.names.iter().cloned());
        }
        if policy.grants.is_empty()
            || policy.hidden.contains(Path::new(""))
            || tree.node(ROOT)?.names.is_empty()
        {
            return Err(errno(libc::EACCES));
        }
        tree.policies.insert(id, policy);
        drop(tree);
        let guard = PolicyLease {
            tree: Arc::clone(&export.tree),
            id,
        };
        let mount = View::mount(
            Arc::clone(&export.tree),
            Some(id),
            export.ids,
            self.mountpoint,
        )?;
        let root = directory_handle(self.mountpoint)?;
        Ok(ManagedLease {
            root,
            _mount: mount,
            _policy: guard,
        })
    }
}

fn metadata(fd: BorrowedFd<'_>) -> io::Result<Metadata> {
    File::from(fd.try_clone_to_owned()?).metadata()
}

fn same_pin(left: &Metadata, right: &Metadata) -> bool {
    left.dev() == right.dev() && left.ino() == right.ino()
}

pub(super) struct ManagedLease {
    root: File,
    _mount: BackgroundSession,
    _policy: PolicyLease,
}

impl AsFd for ManagedLease {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.root.as_fd()
    }
}

struct PolicyLease {
    tree: Arc<Mutex<Catalogue>>,
    id: u64,
}

impl Drop for PolicyLease {
    fn drop(&mut self) {
        if let Ok(mut tree) = self.tree.lock() {
            tree.policies.remove(&self.id);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{chown, symlink};
    use std::process::Command;

    use super::super::super::network::private_loopback;
    use super::super::{PlacementExports, RegisteredView};
    use super::*;
    use swage_protocol::client::settings::SandboxNetwork;
    use swage_protocol::sandbox::placement::{PlacementRequest, PlacementWorker};
    use swage_protocol::sandbox::worker::WorkerSettings;

    #[test]
    #[ignore = "requires root, a private mount namespace and /dev/fuse"]
    fn managed_view_preserves_alias_rights_and_atomic_rename() {
        // SAFETY: confine all fixture mounts to this test thread's namespace.
        assert_eq!(unsafe { libc::unshare(libc::CLONE_NEWNS) }, 0);
        assert!(
            Command::new("/usr/bin/mount")
                .args(["--make-rprivate", "/"])
                .status()
                .unwrap()
                .success()
        );
        let fixture = tempfile::tempdir().unwrap();
        let private = fixture.path().join("private");
        let visible = fixture.path().join("project");
        let runtime = fixture.path().join("runtime");
        let directory = fixture.path().join("placement");
        fs::create_dir(&private).unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&private, fs::Permissions::from_mode(0o700)).unwrap();
        fs::create_dir(&visible).unwrap();
        fs::create_dir(&runtime).unwrap();
        let backing = private.join("tree");
        let reference = backing.join("reference");
        let operator = backing.join("operator");
        fs::create_dir_all(&reference).unwrap();
        fs::create_dir(&operator).unwrap();
        fs::write(reference.join("guide"), "reference").unwrap();
        fs::write(operator.join("private"), "private").unwrap();
        fs::write(backing.join("replace"), "outdated").unwrap();
        fs::hard_link(reference.join("guide"), backing.join("guide-alias")).unwrap();
        fs::hard_link(operator.join("private"), backing.join("hidden-alias")).unwrap();
        fs::hard_link(operator.join("private"), private.join("outside-alias")).unwrap();
        fs::write(private.join("unknown"), "unindexed").unwrap();
        fs::hard_link(private.join("unknown"), backing.join("unknown")).unwrap();
        symlink("reference/guide", backing.join("guide-symlink")).unwrap();
        for index in 0..384 {
            fs::write(backing.join(format!("existing-{index}")), "").unwrap();
        }
        let ids = WorkerIdMap {
            operator_uid: 1000,
            operator_gid: 1000,
            tool_uid: 62001,
            tool_gid: 62001,
        };
        for path in [
            &backing,
            &reference,
            &operator,
            &reference.join("guide"),
            &operator.join("private"),
            &backing.join("replace"),
        ] {
            chown(path, Some(ids.operator_uid), Some(ids.operator_gid)).unwrap();
        }

        let managed =
            ManagedExport::mount(&backing, visible.clone(), &[visible.join("operator")], ids)
                .unwrap();
        let exports = PlacementExports {
            registered: Vec::new(),
            managed: vec![managed],
        };
        let request = PlacementRequest {
            git: None,
            worker: PlacementWorker::Tool,
            working_directory: visible.clone(),
            grants: vec![
                PlacementGrant {
                    path: visible.clone(),
                    access: LocationAccess::Write,
                },
                PlacementGrant {
                    path: visible.join("reference"),
                    access: LocationAccess::Read,
                },
            ],
            network: SandboxNetwork::None,
            settings: WorkerSettings {
                shell_timeout_secs: 5,
                max_output_bytes: 4096,
                tool_output_directory: None,
            },
        };
        let namespace = private_loopback().unwrap();
        let view = RegisteredView::prepare_in(
            directory.clone(),
            &request,
            &exports,
            &runtime,
            &ids,
            &namespace,
            (),
        )
        .unwrap();
        let status = Command::new("/usr/bin/python3")
            .args([
                "-c",
                r#"
import os, sys
root, project = sys.argv[1:]
os.chroot(root)
os.chdir("/")
os.setgroups([])
os.setgid(62001)
os.setuid(62001)
assert os.listdir("/work")
with open("/work/draft", "x") as draft:
    draft.write("result")
os.replace("/work/draft", project + "/replace")
assert open("/work/replace").read() == "result"
for index in range(384):
    with open(f"/work/new-{index}", "x") as entry:
        entry.write("result")
assert open("/work/new-383").read() == "result"
assert open("/work/existing-383").read() == ""
with open("/work/temporary", "x+b") as temporary:
    temporary.write(b"original")
    temporary.flush()
    os.unlink("/work/temporary")
    with open("/work/temporary", "xb") as replacement:
        replacement.write(b"replacement")
    fd = temporary.fileno()
    os.ftruncate(fd, 4)
    os.fchmod(fd, 0o640)
    modified = 1_700_000_000_000_000_000
    os.utime(fd, ns=(modified, modified))
    attrs = os.fstat(fd)
    assert attrs.st_size == 4
    assert attrs.st_mode & 0o777 == 0o640
    assert attrs.st_mtime_ns == modified
    temporary.seek(0)
    assert temporary.read() == b"orig"
assert open("/work/temporary", "rb").read() == b"replacement"
assert open("/work/guide-symlink").read() == "reference"
assert open("/work/guide-alias").read() == "reference"
assert not {"operator", "hidden-alias", "unknown"}.intersection(os.listdir("/work"))
for name in ("reference/guide", "guide-alias", "operator/private", "hidden-alias", "unknown"):
    try:
        open("/work/" + name, "r+")
    except PermissionError:
        continue
    except FileNotFoundError:
        continue
    raise AssertionError(name)
for src, dest in (("/work/reference", "/work/renamed"), ("/work/replace", "/work/operator")):
    try:
        os.rename(src, dest)
    except OSError:
        continue
    raise AssertionError((src, dest))
"#,
            ])
            .arg(directory.join("root"))
            .arg(&visible)
            .status()
            .unwrap();
        assert!(status.success());
        assert_eq!(
            fs::read_to_string(visible.join("replace")).unwrap(),
            "result"
        );
        assert_eq!(
            fs::read_to_string(visible.join("operator/private")).unwrap(),
            "private"
        );
        assert_eq!(
            fs::read_to_string(backing.join("replace")).unwrap(),
            "result"
        );
        assert_eq!(
            fs::remove_file(visible.join("reference/guide"))
                .unwrap_err()
                .raw_os_error(),
            Some(libc::EACCES)
        );
        drop(view);
        assert!(!directory.exists());
        fs::remove_file(visible.join("reference/guide")).unwrap();
        assert_eq!(
            fs::read_to_string(visible.join("guide-alias")).unwrap(),
            "reference"
        );
        drop(exports);
        assert!(fs::read_dir(&visible).unwrap().next().is_none());
    }
}
