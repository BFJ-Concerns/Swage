//! Regular-file data for the operator mount and each worker mount. Both issue
//! passthrough opens on the same private backing inode, so reads, writes and
//! shared mappings across mounts use the backing filesystem's page cache.
//! The catalogue still mediates names, metadata, aliases and each new open.
//!
//! Each connection requires /dev/fuse, Linux FUSE ABI 7.40 (Linux 6.9 or
//! later) with CONFIG_FUSE_PASSTHROUGH, and CAP_SYS_ADMIN for backing
//! registration and release. Negotiate in Filesystem::init before publishing
//! the view. Keep writeback caching off. A failed negotiation or registration
//! fails the mount or open, respectively.
//!
//! An OpenFile retains its backing registration. Concurrent opens of
//! the same projected inode on one connection must use the same registration.
//! Each open still owns its own File for fsync and handle-based attributes,
//! even after unlink. FUSE_RELEASE removes the handle. The final Arc drops
//! the registration. Each mount owns its own handles and registrations.
//!
//! For example, the operator holds /srv/project/draft open for reading. The
//! worker opens the same non-empty file at /work/draft in its writable grant:
//!
//! ```python
//! import mmap
//! with open("/work/draft", "r+b", buffering=0) as draft:
//!     pages = mmap.mmap(draft.fileno(), 0, flags=mmap.MAP_SHARED,
//!                       prot=mmap.PROT_READ | mmap.PROT_WRITE)
//! with pages:
//!     pages[0:1] = b"X"
//! ```
//!
//! An operator pread at offset zero after the store sees X on the original
//! descriptor. The mapping can outlive the worker's descriptor. A read-only
//! alias admits only a read open, whose fd cannot acquire a writable shared
//! mapping. Hidden aliases never reach registration.
//!
//! Treat a placement as the lifetime of its issued rights. Before narrowing
//! any of them, close admission under the catalogue lock, drain in-flight
//! opens and stop and reap the entire affected placement outside that lock.
//! All holders of its descriptors and mappings must be confined to that
//! lifetime. Closing a backing ID or detaching a mount leaves existing kernel
//! references usable. Once the holders are gone, drain the FUSE connection,
//! drop remaining handles and pins, then retire the policy lease. Only then
//! publish the narrower grant. Keep admission closed if quiescence fails.

use std::fs::File;
use std::io;
use std::sync::Arc;

use fuser::{
    BackingId, FileHandle, FopenFlags, INodeNo, InitFlags, KernelConfig, OpenFlags, ReplyOpen,
    Request,
};

use super::{Access, Inode, View, errno, fd_path, fuse_error, options};

/// The entry in this view's file-handle table until FUSE_RELEASE.
pub(super) struct OpenFile {
    pub(super) inode: Inode,
    pub(super) file: File,
    pub(super) writable: bool,
    pub(super) access: Access,
    backing: Arc<BackingId>,
}

pub(super) fn configure(config: &mut KernelConfig) -> io::Result<()> {
    config
        .add_capabilities(InitFlags::FUSE_PASSTHROUGH)
        .map_err(|_| io::Error::new(io::ErrorKind::Unsupported, "FUSE passthrough required"))?;
    // Allow a native backing filesystem or one stacked layer beneath the view.
    config
        .set_max_stack_depth(2)
        .map_err(|_| errno(libc::EINVAL))?;
    Ok(())
}

impl View {
    /// OPEN for a regular file on either mount.
    pub(super) fn open_shared(
        &self,
        request: &Request,
        ino: INodeNo,
        flags: OpenFlags,
        reply: ReplyOpen,
    ) {
        let result = (|| {
            let (mut options, writable) = options(flags.0)?;
            let truncate = flags.0 & libc::O_TRUNC != 0;
            if truncate && !writable {
                return Err(errno(libc::EACCES));
            }
            let tree = self.lock(request)?;
            let required = if writable {
                Access::Writable
            } else {
                Access::ReadOnly
            };
            let access = self.allowed(&tree, ino.0, required)?;
            let pin = tree.pin(ino.0)?;
            if !pin.metadata()?.is_file() {
                return Err(errno(libc::EINVAL));
            }
            // Check the requested mode with operator credentials on every
            // open, including when another handle already has a backing ID.
            let file = self.as_operator(|| options.truncate(false).open(fd_path(&pin)))?;
            self.shared_handle(
                ino.0,
                file,
                writable,
                access,
                |file| reply.open_backing(file),
                truncate,
            )
        })();
        match result {
            Ok((fh, backing)) => reply.opened_passthrough(fh, FopenFlags::empty(), &backing),
            Err(err) => reply.error(fuse_error(err)),
        }
    }

    /// Called with the catalogue locked and an authorised, already-open file.
    /// CREATE uses the same path with ReplyCreate::open_backing, then sends
    /// created_passthrough. Roll back a new entry if handle setup fails.
    pub(super) fn shared_handle(
        &self,
        inode: Inode,
        file: File,
        writable: bool,
        access: Access,
        register: impl FnOnce(&File) -> io::Result<BackingId>,
        truncate: bool,
    ) -> io::Result<(FileHandle, Arc<BackingId>)> {
        let mut handles = self.handles.lock().map_err(|_| errno(libc::EIO))?;
        let next = handles
            .next
            .checked_add(1)
            .ok_or_else(|| errno(libc::EOVERFLOW))?;
        let backing = match handles.files.values().find(|open| open.inode == inode) {
            Some(open) => Arc::clone(&open.backing),
            // Linux captures the registering thread's credentials for data I/O.
            None => Arc::new(self.as_operator(|| register(&file))?),
        };
        if truncate {
            self.as_operator(|| file.set_len(0))?;
        }
        handles.next = next;
        handles.files.insert(
            next,
            OpenFile {
                inode,
                file,
                writable,
                access,
                backing: Arc::clone(&backing),
            },
        );
        Ok((FileHandle(next), backing))
    }
}
