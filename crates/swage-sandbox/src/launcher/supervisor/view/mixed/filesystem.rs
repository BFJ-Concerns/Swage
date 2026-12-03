//! FUSE transport for a managed export's operator and worker views.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::{self, File, Metadata, OpenOptions, Permissions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, FileExt, OpenOptionsExt, PermissionsExt, symlink};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use fuser::{
    BackgroundSession, BsdFileFlags, Config, Errno, FileAttr, FileHandle, FileType, Filesystem,
    FopenFlags, Generation, INodeNo, LockOwner, MountOption, OpenFlags, RenameFlags, ReplyAttr,
    ReplyCreate, ReplyData, ReplyDirectory, ReplyEmpty, ReplyEntry, ReplyOpen, ReplyWrite, Request,
    SessionACL, TimeOrNow, WriteFlags,
};

use super::super::{WorkerIdMap, fd_path};
use super::Access;
use super::catalogue::{Catalogue, Inode, ROOT, errno};

const TTL: Duration = Duration::ZERO;

pub(super) struct View {
    tree: Arc<Mutex<Catalogue>>,
    policy: Option<u64>,
    ids: WorkerIdMap,
    handles: Mutex<Handles>,
}

#[derive(Default)]
struct Handles {
    next: u64,
    files: HashMap<u64, OpenFile>,
}

struct OpenFile {
    inode: Inode,
    file: File,
    writable: bool,
    access: Access,
}

fn fuse_error(error: io::Error) -> Errno {
    Errno::from_i32(error.raw_os_error().unwrap_or(libc::EIO))
}

fn require_access(actual: Access, required: Access) -> io::Result<Access> {
    match actual {
        Access::Hidden => Err(errno(libc::ENOENT)),
        actual if actual < required => Err(errno(libc::EACCES)),
        _ => Ok(actual),
    }
}

macro_rules! settle {
    ($reply:ident, $result:expr, |$value:pat_param| $success:expr) => {
        match $result {
            Ok($value) => $success,
            Err(error) => $reply.error(fuse_error(error)),
        }
    };
}

impl View {
    pub(super) fn mount(
        tree: Arc<Mutex<Catalogue>>,
        policy: Option<u64>,
        ids: WorkerIdMap,
        path: &Path,
    ) -> io::Result<BackgroundSession> {
        let mut config = Config::default();
        config.acl = SessionACL::All;
        config.mount_options = vec![
            MountOption::DefaultPermissions,
            MountOption::NoSuid,
            MountOption::NoDev,
            MountOption::FSName("swage".into()),
        ];
        fuser::spawn_mount(
            Self {
                tree,
                policy,
                ids,
                handles: Mutex::default(),
            },
            path,
            &config,
        )
    }

    fn lock(&self, request: &Request) -> io::Result<MutexGuard<'_, Catalogue>> {
        let owner = if self.policy.is_some() {
            self.ids.tool_uid
        } else {
            self.ids.operator_uid
        };
        if request.uid() != Some(owner) && request.uid() != Some(0) {
            return Err(errno(libc::EACCES));
        }
        let tree = self.tree.lock().map_err(|_| errno(libc::EIO))?;
        if tree.failed {
            return Err(errno(libc::EIO));
        }
        Ok(tree)
    }

    fn allowed(&self, tree: &Catalogue, ino: Inode, required: Access) -> io::Result<Access> {
        require_access(tree.access(self.policy, ino)?, required)
    }

    fn handle_access(
        &self,
        tree: &Catalogue,
        file: &OpenFile,
        required: Access,
    ) -> io::Result<Access> {
        if tree.node(file.inode).is_ok() {
            return self.allowed(tree, file.inode, required);
        }
        // The catalogue never reuses inode numbers. After the last name is
        // removed, this handle still refers to the object it opened.
        require_access(file.access, required)
    }

    fn attributes(&self, ino: Inode, stat: &Metadata, access: Access) -> io::Result<FileAttr> {
        let mut attr = FileAttr::try_from(stat).map_err(io::Error::other)?;
        attr.ino = INodeNo(ino);
        attr.perm &= 0o1777;
        if self.policy.is_some() {
            if attr.uid == self.ids.operator_uid {
                attr.uid = self.ids.tool_uid;
            }
            if attr.gid == self.ids.operator_gid {
                attr.gid = self.ids.tool_gid;
            }
            if access != Access::Writable {
                attr.perm &= !0o222;
            }
        }
        Ok(attr)
    }

    fn attr(&self, tree: &Catalogue, ino: Inode) -> io::Result<FileAttr> {
        let access = self.allowed(tree, ino, Access::ReadOnly)?;
        self.attributes(ino, &tree.metadata(ino)?, access)
    }

    fn as_operator<T>(&self, operation: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
        let _identity = FsIdentity::switch(self.ids.operator_uid, self.ids.operator_gid)?;
        operation()
    }

    fn handle(
        &self,
        ino: Inode,
        file: File,
        writable: bool,
        access: Access,
    ) -> io::Result<FileHandle> {
        let mut handles = self.handles.lock().map_err(|_| errno(libc::EIO))?;
        handles.next += 1;
        let next = handles.next;
        handles.files.insert(
            next,
            OpenFile {
                inode: ino,
                file,
                writable,
                access,
            },
        );
        Ok(FileHandle(next))
    }

    fn with_open_file<T>(
        &self,
        ino: INodeNo,
        fh: Option<FileHandle>,
        f: impl FnOnce(&OpenFile) -> io::Result<T>,
    ) -> io::Result<T> {
        let handles = self.handles.lock().map_err(|_| errno(libc::EIO))?;
        let file = match fh {
            Some(fh) => handles
                .files
                .get(&fh.0)
                .filter(|file| file.inode == ino.0)
                .ok_or_else(|| errno(libc::EBADF)),
            // Linux can request attributes using just the open file's
            // inode, even after the path to that inode has been removed.
            None => handles
                .files
                .values()
                .find(|file| file.inode == ino.0)
                .ok_or_else(|| errno(libc::ESTALE)),
        }?;
        f(file)
    }

    fn open_flags(&self) -> FopenFlags {
        if self.policy.is_some() {
            FopenFlags::FOPEN_DIRECT_IO
        } else {
            FopenFlags::empty()
        }
    }

    fn new_entry(
        &self,
        request: &Request,
        parent: INodeNo,
        name: &OsStr,
        create: impl FnOnce(&Path) -> io::Result<()>,
    ) -> io::Result<FileAttr> {
        let mut tree = self.lock(request)?;
        let path = tree.child(parent.0, name)?;
        tree.create_allowed(self.policy, &path)?;
        self.as_operator(|| create(&tree.backing(&path)))?;
        let ino = tree.record_created(&path)?;
        self.attr(&tree, ino)
    }

    fn remove_entry(
        &self,
        request: &Request,
        parent: INodeNo,
        name: &OsStr,
        unlink: impl FnOnce(&Path) -> io::Result<()>,
    ) -> io::Result<()> {
        let mut tree = self.lock(request)?;
        let path = tree.child(parent.0, name)?;
        tree.remove_allowed(self.policy, &path)?;
        self.as_operator(|| unlink(&tree.backing(&path)))?;
        tree.remove_name(&path);
        Ok(())
    }
}

fn options(flags: i32) -> io::Result<(OpenOptions, bool)> {
    let mut options = OpenOptions::new();
    let (read, write) = match flags & libc::O_ACCMODE {
        libc::O_RDONLY => (true, false),
        libc::O_WRONLY => (false, true),
        libc::O_RDWR => (true, true),
        _ => return Err(errno(libc::EINVAL)),
    };
    options.read(read).write(write);
    options.custom_flags(flags & (libc::O_SYNC | libc::O_DSYNC));
    options.truncate(write && flags & libc::O_TRUNC != 0);
    Ok((options, write))
}

impl Filesystem for View {
    fn lookup(&self, request: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let result = (|| {
            let tree = self.lock(request)?;
            let path = tree.child(parent.0, name)?;
            let ino = tree.inode(&path)?;
            let access = self.allowed(&tree, ino, Access::ReadOnly)?;
            let stat = self.as_operator(|| tree.metadata_at(ino, &path))?;
            self.attributes(ino, &stat, access)
        })();
        settle!(reply, result, |attr| reply.entry(
            &TTL,
            &attr,
            Generation(0)
        ));
    }

    fn getattr(&self, request: &Request, ino: INodeNo, fh: Option<FileHandle>, reply: ReplyAttr) {
        let result = (|| {
            let tree = self.lock(request)?;
            if fh.is_some() || tree.node(ino.0).is_err() {
                self.with_open_file(ino, fh, |open| {
                    let access = self.handle_access(&tree, open, Access::ReadOnly)?;
                    self.attributes(ino.0, &open.file.metadata()?, access)
                })
            } else {
                self.attr(&tree, ino.0)
            }
        })();
        settle!(reply, result, |attr| reply.attr(&TTL, &attr));
    }

    fn readlink(&self, request: &Request, ino: INodeNo, reply: ReplyData) {
        let result = (|| {
            let tree = self.lock(request)?;
            self.allowed(&tree, ino.0, Access::ReadOnly)?;
            self.as_operator(|| fs::read_link(tree.backing(tree.path(ino.0)?)))
        })();
        settle!(reply, result, |target| reply
            .data(target.as_os_str().as_encoded_bytes()));
    }

    fn open(
        &self,
        request: &Request,
        ino: INodeNo,
        flags: OpenFlags,
        _kill: bool,
        reply: ReplyOpen,
    ) {
        let result = (|| {
            let (options, write) = options(flags.0)?;
            let tree = self.lock(request)?;
            let access = self.allowed(
                &tree,
                ino.0,
                if write {
                    Access::Writable
                } else {
                    Access::ReadOnly
                },
            )?;
            let pin = tree.pin(ino.0)?;
            if !pin.metadata()?.is_file() {
                return Err(errno(libc::EINVAL));
            }
            let file = self.as_operator(|| options.open(fd_path(&pin)))?;
            self.handle(ino.0, file, write, access)
        })();
        settle!(reply, result, |handle| reply
            .opened(handle, self.open_flags()));
    }

    fn read(
        &self,
        request: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _owner: Option<LockOwner>,
        reply: ReplyData,
    ) {
        let result = (|| {
            let tree = self.lock(request)?;
            if tree.node(ino.0).is_ok() {
                self.allowed(&tree, ino.0, Access::ReadOnly)?;
            }
            self.with_open_file(ino, Some(fh), |open| {
                let mut data = vec![0; size as usize];
                let count = open.file.read_at(&mut data, offset)?;
                data.truncate(count);
                Ok(data)
            })
        })();
        settle!(reply, result, |data| reply.data(&data));
    }

    fn write(
        &self,
        request: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        data: &[u8],
        _write_flags: WriteFlags,
        flags: OpenFlags,
        _owner: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        let result = (|| {
            let tree = self.lock(request)?;
            if tree.node(ino.0).is_ok() {
                self.allowed(&tree, ino.0, Access::Writable)?;
            }
            self.with_open_file(ino, Some(fh), |open| {
                if !open.writable {
                    return Err(errno(libc::EBADF));
                }
                let offset = if flags.0 & libc::O_APPEND != 0 {
                    open.file.metadata()?.len()
                } else {
                    offset
                };
                open.file.write_all_at(data, offset)?;
                Ok(data.len() as u32)
            })
        })();
        settle!(reply, result, |count| reply.written(count));
    }

    fn release(
        &self,
        _request: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        _flags: OpenFlags,
        _owner: Option<LockOwner>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        let result = self
            .handles
            .lock()
            .map_err(|_| errno(libc::EIO))
            .map(|mut handles| {
                handles.files.remove(&fh.0);
            });
        settle!(reply, result, |()| reply.ok());
    }

    fn fsync(
        &self,
        request: &Request,
        ino: INodeNo,
        fh: FileHandle,
        datasync: bool,
        reply: ReplyEmpty,
    ) {
        let result = (|| {
            let _tree = self.lock(request)?;
            self.with_open_file(ino, Some(fh), |open| {
                if datasync {
                    open.file.sync_data()
                } else {
                    open.file.sync_all()
                }
            })
        })();
        settle!(reply, result, |()| reply.ok());
    }

    fn mkdir(
        &self,
        request: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        _owner: fuser::Owner,
        reply: ReplyEntry,
    ) {
        let result = self.new_entry(request, parent, name, |path| {
            fs::DirBuilder::new()
                .mode(mode & !umask & 0o1777)
                .create(path)
        });
        settle!(reply, result, |attr| reply.entry(
            &TTL,
            &attr,
            Generation(0)
        ));
    }

    fn symlink(
        &self,
        request: &Request,
        parent: INodeNo,
        name: &OsStr,
        target: &Path,
        _owner: fuser::Owner,
        reply: ReplyEntry,
    ) {
        let result = self.new_entry(request, parent, name, |path| symlink(target, path));
        settle!(reply, result, |attr| reply.entry(
            &TTL,
            &attr,
            Generation(0)
        ));
    }

    fn create(
        &self,
        request: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        flags: i32,
        _kill: bool,
        _owner: fuser::Owner,
        reply: ReplyCreate,
    ) {
        let result = (|| {
            let (mut options, write) = options(flags)?;
            let mut tree = self.lock(request)?;
            let path = tree.child(parent.0, name)?;
            tree.create_allowed(self.policy, &path)?;
            let file = self.as_operator(|| {
                options
                    .create_new(true)
                    .mode(mode & !umask & 0o777)
                    .open(tree.backing(&path))
            })?;
            let ino = tree.record_created(&path)?;
            let attr = self.attr(&tree, ino)?;
            Ok((attr, self.handle(ino, file, write, Access::Writable)?))
        })();
        settle!(reply, result, |(attr, fh)| reply.created(
            &TTL,
            &attr,
            Generation(0),
            fh,
            self.open_flags()
        ));
    }

    fn unlink(&self, request: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let result = self.remove_entry(request, parent, name, |path| fs::remove_file(path));
        settle!(reply, result, |()| reply.ok());
    }

    fn rmdir(&self, request: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let result = self.remove_entry(request, parent, name, |path| fs::remove_dir(path));
        settle!(reply, result, |()| reply.ok());
    }

    fn rename(
        &self,
        request: &Request,
        parent: INodeNo,
        name: &OsStr,
        new_parent: INodeNo,
        new_name: &OsStr,
        flags: RenameFlags,
        _owner: Option<fuser::Owner>,
        reply: ReplyEmpty,
    ) {
        let result = (|| {
            if !flags.is_empty() {
                return Err(errno(libc::EINVAL));
            }
            let mut tree = self.lock(request)?;
            let source = tree.child(parent.0, name)?;
            let destination = tree.child(new_parent.0, new_name)?;
            tree.rename_allowed(self.policy, &source, &destination)?;
            self.as_operator(|| fs::rename(tree.backing(&source), tree.backing(&destination)))?;
            tree.move_names(&source, &destination);
            Ok(())
        })();
        settle!(reply, result, |()| reply.ok());
    }

    fn link(
        &self,
        request: &Request,
        ino: INodeNo,
        parent: INodeNo,
        name: &OsStr,
        reply: ReplyEntry,
    ) {
        let result = (|| {
            let mut tree = self.lock(request)?;
            let path = tree.child(parent.0, name)?;
            tree.link_allowed(self.policy, ino.0, &path)?;
            self.as_operator(|| {
                fs::hard_link(tree.backing(tree.path(ino.0)?), tree.backing(&path))
            })?;
            let recorded = tree.record_created(&path)?;
            self.attr(&tree, recorded)
        })();
        settle!(reply, result, |attr| reply.entry(
            &TTL,
            &attr,
            Generation(0)
        ));
    }

    fn setattr(
        &self,
        request: &Request,
        ino: INodeNo,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        size: Option<u64>,
        atime: Option<TimeOrNow>,
        mtime: Option<TimeOrNow>,
        _ctime: Option<std::time::SystemTime>,
        fh: Option<FileHandle>,
        _created: Option<std::time::SystemTime>,
        _changed: Option<std::time::SystemTime>,
        _backup: Option<std::time::SystemTime>,
        flags: Option<BsdFileFlags>,
        _kill: bool,
        reply: ReplyAttr,
    ) {
        let result = (|| {
            let tree = self.lock(request)?;
            if uid.is_some() || gid.is_some() || flags.is_some() {
                return Err(errno(libc::EPERM));
            }
            let permissions = mode.map(|mode| Permissions::from_mode(mode & 0o1777));
            let times = (atime.is_some() || mtime.is_some()).then(|| {
                let mut times = fs::FileTimes::new();
                let time = |value| match value {
                    TimeOrNow::SpecificTime(time) => time,
                    TimeOrNow::Now => std::time::SystemTime::now(),
                };
                if let Some(atime) = atime {
                    times = times.set_accessed(time(atime));
                }
                if let Some(mtime) = mtime {
                    times = times.set_modified(time(mtime));
                }
                times
            });
            if fh.is_some() || (size.is_none() && tree.node(ino.0).is_err()) {
                return self.with_open_file(ino, fh, |open| {
                    let access = self.handle_access(&tree, open, Access::Writable)?;
                    self.as_operator(|| {
                        if let Some(size) = size {
                            open.file.set_len(size)?;
                        }
                        if let Some(permissions) = permissions {
                            open.file.set_permissions(permissions)?;
                        }
                        if let Some(times) = times {
                            open.file.set_times(times)?;
                        }
                        Ok(())
                    })?;
                    self.attributes(ino.0, &open.file.metadata()?, access)
                });
            }
            self.allowed(&tree, ino.0, Access::Writable)?;
            let pin = tree.pin(ino.0)?;
            if pin.metadata()?.file_type().is_symlink() {
                return Err(errno(libc::EOPNOTSUPP));
            }
            let path = fd_path(&pin);
            self.as_operator(|| {
                if let Some(size) = size {
                    OpenOptions::new().write(true).open(&path)?.set_len(size)?;
                }
                if let Some(permissions) = permissions {
                    fs::set_permissions(&path, permissions)?;
                }
                if let Some(times) = times {
                    File::open(&path)?.set_times(times)?;
                }
                Ok(())
            })?;
            self.attr(&tree, ino.0)
        })();
        settle!(reply, result, |attr| reply.attr(&TTL, &attr));
    }

    fn readdir(
        &self,
        request: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        let result = (|| {
            let tree = self.lock(request)?;
            self.allowed(&tree, ino.0, Access::ReadOnly)?;
            let path = tree.path(ino.0)?;
            self.as_operator(|| fs::read_dir(tree.backing(path)))?;
            let parent = match path.parent() {
                Some(parent) => tree.inode(parent)?,
                None => ROOT,
            };
            let mut entries = vec![
                (".".into(), ino.0, FileType::Directory),
                ("..".into(), parent, FileType::Directory),
            ];
            for (name, child) in tree.children(path) {
                if tree.access(self.policy, child)? != Access::Hidden {
                    entries.push((name, child, self.attr(&tree, child)?.kind));
                }
            }
            for (index, (name, ino, kind)) in entries.into_iter().enumerate().skip(offset as usize)
            {
                if reply.add(INodeNo(ino), index as u64 + 1, kind, name) {
                    break;
                }
            }
            Ok(())
        })();
        settle!(reply, result, |()| reply.ok());
    }
}

/// Linux filesystem credentials apply only to the current request thread.
struct FsIdentity {
    uid: libc::uid_t,
    gid: libc::gid_t,
}

impl FsIdentity {
    fn switch(uid: u32, gid: u32) -> io::Result<Self> {
        // SAFETY: setfsuid/setfsgid change only this thread's filesystem identity.
        let previous = unsafe {
            Self {
                gid: libc::setfsgid(gid) as u32,
                uid: libc::setfsuid(uid) as u32,
            }
        };
        // SAFETY: the all-ones argument queries the current values.
        if unsafe {
            libc::setfsuid(u32::MAX) as u32 != uid || libc::setfsgid(u32::MAX) as u32 != gid
        } {
            return Err(errno(libc::EACCES));
        }
        Ok(previous)
    }
}

impl Drop for FsIdentity {
    fn drop(&mut self) {
        // SAFETY: restore this thread's previously held identity.
        unsafe {
            libc::setfsuid(self.uid);
            libc::setfsgid(self.gid);
        }
    }
}
