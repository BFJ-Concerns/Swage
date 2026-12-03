//! Backing namespace shared by all views of a managed export.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, Metadata};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

use super::super::{fd_path, open_beneath_with};
use super::{Access, Slot};

pub(super) type Inode = u64;
pub(super) const ROOT: Inode = 1;

type Identity = (u64, u64);

fn identity(metadata: &Metadata) -> Identity {
    (metadata.dev(), metadata.ino())
}

pub(super) fn errno(error: i32) -> io::Error {
    io::Error::from_raw_os_error(error)
}

pub(super) struct Node {
    identity: Identity,
    pub names: BTreeSet<PathBuf>,
}

impl Node {
    fn check_identity(&self, stat: Metadata) -> io::Result<Metadata> {
        if identity(&stat) != self.identity {
            return Err(errno(libc::ESTALE));
        }
        Ok(stat)
    }
}

pub(super) struct Catalogue {
    root: File,
    paths: BTreeMap<PathBuf, Inode>,
    nodes: HashMap<Inode, Node>,
    by_identity: HashMap<Identity, Inode>,
    next: Inode,
    pub policies: HashMap<u64, Policy>,
    pub protected: BTreeSet<PathBuf>,
    pub failed: bool,
}

#[derive(Default)]
pub(super) struct Policy {
    pub grants: BTreeMap<PathBuf, Access>,
    pub read_only: BTreeSet<PathBuf>,
    pub hidden: BTreeSet<PathBuf>,
}

impl Policy {
    fn access(&self, path: &Path) -> Access {
        if self.hidden.iter().any(|root| path.starts_with(root)) {
            return Access::Hidden;
        }
        let grant = path
            .ancestors()
            .find_map(|ancestor| self.grants.get(ancestor).copied());
        let access = grant.unwrap_or_else(|| {
            if self.grants.keys().any(|root| root.starts_with(path)) {
                Access::ReadOnly
            } else {
                Access::Hidden
            }
        });
        if self.read_only.iter().any(|root| path.starts_with(root)) {
            access.min(Access::ReadOnly)
        } else {
            access
        }
    }

    fn reserves(&self, path: &Path) -> bool {
        self.grants
            .keys()
            .chain(&self.read_only)
            .chain(&self.hidden)
            .any(|root| root.starts_with(path))
    }

    fn keeps_access(&self, source: &Path, destination: &Path) -> bool {
        self.access(source) == self.access(destination)
            && !self.reserves(source)
            && !self.reserves(destination)
    }
}

impl Catalogue {
    pub(super) fn load(root: File) -> io::Result<Self> {
        let mut catalogue = Self {
            root,
            paths: BTreeMap::new(),
            nodes: HashMap::new(),
            by_identity: HashMap::new(),
            next: ROOT,
            policies: HashMap::new(),
            protected: BTreeSet::new(),
            failed: false,
        };
        let mut pending = vec![PathBuf::new()];
        while let Some(path) = pending.pop() {
            let stat = if path.as_os_str().is_empty() {
                catalogue.root.metadata()?
            } else {
                catalogue.pin_path(&path)?.metadata()?
            };
            catalogue.record(&path, &stat);
            if stat.is_dir() {
                for entry in fs::read_dir(catalogue.backing(&path))? {
                    pending.push(path.join(entry?.file_name()));
                }
            }
        }
        Ok(catalogue)
    }

    pub(super) fn backing(&self, path: &Path) -> PathBuf {
        fd_path(&self.root).join(path)
    }

    pub(super) fn inode(&self, path: &Path) -> io::Result<Inode> {
        self.paths
            .get(path)
            .copied()
            .ok_or_else(|| errno(libc::ENOENT))
    }

    pub(super) fn node(&self, ino: Inode) -> io::Result<&Node> {
        self.nodes.get(&ino).ok_or_else(|| errno(libc::ESTALE))
    }

    fn pin_path(&self, path: &Path) -> io::Result<File> {
        open_beneath_with(&self.root, path, libc::O_NOFOLLOW, libc::RESOLVE_NO_XDEV)
    }

    // The private backing has no other writers. The catalogue lock keeps
    // indexed names stable while an operation resolves and pins an object.
    pub(super) fn pin(&self, ino: Inode) -> io::Result<File> {
        let pin = if ino == ROOT {
            self.root.try_clone()?
        } else {
            self.pin_path(self.path(ino)?)?
        };
        self.node(ino)?.check_identity(pin.metadata()?)?;
        Ok(pin)
    }

    pub(super) fn metadata(&self, ino: Inode) -> io::Result<Metadata> {
        self.metadata_at(ino, self.path(ino)?)
    }

    pub(super) fn metadata_at(&self, ino: Inode, path: &Path) -> io::Result<Metadata> {
        let stat = if ino == ROOT {
            self.root.metadata()?
        } else {
            fs::symlink_metadata(self.backing(path))?
        };
        self.node(ino)?.check_identity(stat)
    }

    pub(super) fn pinned_inode(&self, metadata: &Metadata) -> io::Result<Inode> {
        self.by_identity
            .get(&identity(metadata))
            .copied()
            .ok_or_else(|| errno(libc::EXDEV))
    }

    pub(super) fn path(&self, ino: Inode) -> io::Result<&Path> {
        self.node(ino)?
            .names
            .first()
            .map(PathBuf::as_path)
            .ok_or_else(|| errno(libc::ESTALE))
    }

    pub(super) fn child(&self, parent: Inode, name: &OsStr) -> io::Result<PathBuf> {
        let mut components = Path::new(name).components();
        if !matches!(
            (components.next(), components.next()),
            (Some(Component::Normal(component)), None) if component == name
        ) {
            return Err(errno(libc::EINVAL));
        }
        if !self.metadata(parent)?.is_dir() {
            return Err(errno(libc::ENOTDIR));
        }
        Ok(self.path(parent)?.join(name))
    }

    pub(super) fn access(&self, view: Option<u64>, ino: Inode) -> io::Result<Access> {
        if self.failed {
            return Err(errno(libc::EIO));
        }
        let Some(view) = view else {
            return Ok(Access::Writable);
        };
        let policy = self
            .policies
            .get(&view)
            .ok_or_else(|| errno(libc::ESTALE))?;
        let node = self.node(ino)?;
        let stat = self.metadata(ino)?;
        let kind = stat.file_type();
        if !(kind.is_dir() || kind.is_file() || kind.is_symlink())
            || (!kind.is_dir() && stat.nlink() != node.names.len() as u64)
        {
            return Ok(Access::Hidden);
        }
        Ok(Access::Writable
            .through_aliases(node.names.iter().map(|name| Some(policy.access(name)))))
    }

    fn slot(&self, view: u64, path: &Path) -> io::Result<Slot> {
        let policy = self
            .policies
            .get(&view)
            .ok_or_else(|| errno(libc::ESTALE))?;
        if policy.reserves(path) {
            return Ok(Slot::Reserved);
        }
        let parent = self.access(
            Some(view),
            self.inode(path.parent().ok_or_else(|| errno(libc::EINVAL))?)?,
        )?;
        Ok(match self.paths.get(path) {
            Some(ino) => Slot::Occupied {
                parent,
                object: self.access(Some(view), *ino)?,
            },
            None => Slot::Vacant { parent },
        })
    }

    pub(super) fn create_allowed(&self, view: Option<u64>, path: &Path) -> io::Result<()> {
        if self.failed {
            return Err(errno(libc::EIO));
        }
        if let Some(view) = view
            && !self.slot(view, path)?.permits_create()
        {
            return Err(errno(libc::EACCES));
        }
        if self.protected.iter().any(|root| root.starts_with(path)) {
            return Err(errno(libc::EACCES));
        }
        if self.paths.contains_key(path) {
            return Err(errno(libc::EEXIST));
        }
        Ok(())
    }

    pub(super) fn remove_allowed(&self, view: Option<u64>, path: &Path) -> io::Result<()> {
        if self.failed {
            return Err(errno(libc::EIO));
        }
        self.inode(path)?;
        let allowed = match view {
            Some(view) => self.slot(view, path)?.permits_removal(),
            None => {
                self.policies.values().all(|policy| !policy.reserves(path))
                    && !self.protected.iter().any(|root| root.starts_with(path))
            }
        };
        if !allowed || !self.removal_keeps_alias_rights(path)? {
            return Err(errno(libc::EACCES));
        }
        Ok(())
    }

    pub(super) fn rename_allowed(
        &self,
        view: Option<u64>,
        source: &Path,
        destination: &Path,
    ) -> io::Result<()> {
        if self.failed {
            return Err(errno(libc::EIO));
        }
        self.inode(source)?;
        if source != destination
            && (destination.starts_with(source) || source.starts_with(destination))
        {
            return Err(errno(libc::EINVAL));
        }
        if let Some(view) = view
            && !self
                .slot(view, source)?
                .permits_rename_to(self.slot(view, destination)?)
        {
            return Err(errno(libc::EACCES));
        }
        if self
            .protected
            .iter()
            .any(|path| path.starts_with(source) || path.starts_with(destination))
        {
            return Err(errno(libc::EACCES));
        }
        // Check every live view, since a rename must preserve the rights of
        // another placement that already has an open handle.
        if !self
            .policies
            .values()
            .all(|policy| policy.keeps_access(source, destination))
            || !self.removal_keeps_alias_rights(destination)?
        {
            return Err(errno(libc::EACCES));
        }
        Ok(())
    }

    fn removal_keeps_alias_rights(&self, path: &Path) -> io::Result<bool> {
        let Some(ino) = self.paths.get(path) else {
            return Ok(true);
        };
        let names = &self.node(*ino)?.names;
        if names.len() < 2 {
            return Ok(true);
        }
        Ok(self.policies.values().all(|policy| {
            let remaining = names
                .iter()
                .filter(|name| name.as_path() != path)
                .map(|name| policy.access(name))
                .min();
            remaining.is_some_and(|access| access <= policy.access(path))
        }))
    }

    pub(super) fn link_allowed(
        &self,
        view: Option<u64>,
        ino: Inode,
        destination: &Path,
    ) -> io::Result<()> {
        self.create_allowed(view, destination)?;
        if self.access(view, ino)? != Access::Writable {
            return Err(errno(libc::EACCES));
        }
        let names = &self.node(ino)?.names;
        let hidden = |path: &Path| self.protected.iter().any(|root| path.starts_with(root));
        if names
            .iter()
            .any(|alias| hidden(alias) != hidden(destination))
        {
            return Err(errno(libc::EACCES));
        }
        if names.is_empty()
            || !self.policies.values().all(|policy| {
                names
                    .iter()
                    .all(|alias| policy.access(alias) == policy.access(destination))
            })
        {
            return Err(errno(libc::EACCES));
        }
        Ok(())
    }

    pub(super) fn children(&self, parent: &Path) -> Vec<(OsString, Inode)> {
        self.paths
            .range(parent.to_owned()..)
            .take_while(|(path, _)| path.starts_with(parent))
            .filter(|(path, _)| path.parent() == Some(parent))
            .map(|(path, ino)| (path.file_name().expect("child name").to_owned(), *ino))
            .collect()
    }

    pub(super) fn record_created(&mut self, path: &Path) -> io::Result<Inode> {
        // The entry was created under the namespace lock in an indexed
        // directory. Reading its metadata needs no additional descriptor.
        let stat = fs::symlink_metadata(self.backing(path)).inspect_err(|_| self.failed = true)?;
        Ok(self.record(path, &stat))
    }

    fn record(&mut self, path: &Path, stat: &Metadata) -> Inode {
        let identity = identity(stat);
        let ino = if let Some(ino) = self.by_identity.get(&identity) {
            *ino
        } else {
            let ino = self.next;
            self.next += 1;
            self.by_identity.insert(identity, ino);
            self.nodes.insert(
                ino,
                Node {
                    identity,
                    names: BTreeSet::new(),
                },
            );
            ino
        };
        self.paths.insert(path.to_owned(), ino);
        self.nodes
            .get_mut(&ino)
            .expect("recorded node")
            .names
            .insert(path.to_owned());
        ino
    }

    pub(super) fn remove_name(&mut self, path: &Path) {
        if let Some(ino) = self.paths.remove(path) {
            let node = self.nodes.get_mut(&ino).expect("recorded node");
            node.names.remove(path);
            if node.names.is_empty() {
                let node = self.nodes.remove(&ino).expect("recorded node");
                self.by_identity.remove(&node.identity);
            }
        }
    }

    pub(super) fn move_names(&mut self, source: &Path, destination: &Path) {
        if source == destination || self.paths.get(source) == self.paths.get(destination) {
            return;
        }
        self.remove_name(destination);
        let moved: Vec<_> = self
            .paths
            .range(source.to_owned()..)
            .take_while(|(path, _)| path.starts_with(source))
            .map(|(path, ino)| (path.clone(), *ino))
            .collect();
        for (path, ino) in moved {
            let relative = path.strip_prefix(source).expect("indexed descendant");
            let target = if relative.as_os_str().is_empty() {
                destination.to_owned()
            } else {
                destination.join(relative)
            };
            self.paths.remove(&path);
            self.paths.insert(target.clone(), ino);
            let names = &mut self.nodes.get_mut(&ino).expect("recorded node").names;
            names.remove(&path);
            names.insert(target);
        }
    }
}
