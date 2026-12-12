//! The lock only the account that runs a gateway can take: a file beneath
//! the data root that no other account can open, and the two ranges of it
//! that are locked.
//!
//! The locks are the kernel's locks on an open file (`F_OFD_SETLK`), which
//! Linux has and Swage runs on nothing else. They are the kind SQLite's own
//! locks on the store are, so a filesystem that holds a store holds these.

use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::{MetadataExt, PermissionsExt};

use super::opened_root::OpenedRoot;

/// The name of the lock file beneath a data root. It is there while a start
/// or a gateway has the root, and is empty.
pub const LOCK_FILE: &str = "gateway.lock";

/// What one range of the lock file says while it is locked. A lock is on
/// the open file, so it passes to a process handed the descriptor, and ends
/// when it is unlocked or the last process with that descriptor closes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Range {
    /// A start or a gateway holds the root.
    Held,
    /// The next hold is reserved. It is always taken before [`Range::Held`],
    /// so whoever has it is the only one that can be waiting for the hold.
    Next,
}

impl Range {
    /// The byte of the lock file that stands for this range. Which
    /// processes hold the root is read back by the first of them
    /// (`super::holders`).
    pub(super) const fn start(self) -> libc::off_t {
        match self {
            Self::Held => 0,
            Self::Next => 1,
        }
    }
}

/// Why the next hold could not be reserved.
#[derive(Debug)]
pub(super) enum ReserveRefused {
    /// Another start or restart has it reserved.
    Reserved,
    /// The lock file could not be made, trusted or locked.
    Failed(io::Error),
}

/// The open lock file of one data root.
#[derive(Debug)]
pub(super) struct AccountLock {
    file: File,
}

impl AccountLock {
    /// Open the lock file beneath `root`, making it where there is none,
    /// and reserve the next hold on it.
    pub(super) fn reserve(root: &OpenedRoot) -> Result<Self, ReserveRefused> {
        loop {
            let lock = Self::open(root).map_err(ReserveRefused::Failed)?;
            let reserved = lock.try_lock(Range::Next).map_err(ReserveRefused::Failed)?;
            // A hold that ended as this one came removed the file it had
            // open, and a lock on a file that is gone keeps nobody out: the
            // file that has the name now is the one to lock.
            if !root.entry_is(LOCK_FILE, &lock.file) {
                continue;
            }
            return if reserved {
                Ok(lock)
            } else {
                Err(ReserveRefused::Reserved)
            };
        }
    }

    /// Take `file`, which another process opened as the lock file of
    /// `root`, where it is that file still.
    pub(super) fn adopt(file: File, root: &OpenedRoot) -> io::Result<Self> {
        let lock = Self { file };
        if root.entry_is(LOCK_FILE, &lock.file) {
            lock.keep_private()?;
            Ok(lock)
        } else {
            Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("the file passed is not the data root's {LOCK_FILE}"),
            ))
        }
    }

    fn open(root: &OpenedRoot) -> io::Result<Self> {
        let lock = Self {
            file: root.open_entry(LOCK_FILE, libc::O_RDWR | libc::O_CREAT, 0o600)?,
        };
        lock.keep_private()?;
        Ok(lock)
    }

    /// Refuse a lock file that is not a file of this account's, and close
    /// one of its own to every other account. A lock is only this account's
    /// to take while nobody else can open the file.
    fn keep_private(&self) -> io::Result<()> {
        let metadata = self.file.metadata()?;
        // SAFETY: `geteuid` has no preconditions and cannot fail.
        let account = unsafe { libc::geteuid() };
        if !metadata.is_file() || metadata.uid() != account {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "{LOCK_FILE} under the data root is not a file of this account's; remove it while no gateway runs on the root"
                ),
            ));
        }
        if metadata.mode() & 0o077 != 0 {
            self.file
                .set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        Ok(())
    }

    /// Lock `range`, or say that another open of the file has it locked.
    /// A range this open already has locked stays so.
    pub(super) fn try_lock(&self, range: Range) -> io::Result<bool> {
        match self.set(libc::F_WRLCK, range) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// Let `range` go where this open has it locked.
    pub(super) fn unlock(&self, range: Range) {
        // Unlocking a range of an open file has nothing to refuse it.
        let _ = self.set(libc::F_UNLCK, range);
    }

    /// Remove the lock file where nothing else has the root or is waiting
    /// for it: where this open can have both ranges at once, which keeps
    /// every other start out while the file goes. The reservation is tried
    /// first, so a start that has it reserved never finds the hold taken by
    /// this. A file that cannot be removed is left for the next hold to use.
    pub(super) fn remove_if_unused(&self, root: &OpenedRoot) {
        if matches!(self.try_lock(Range::Next), Ok(true))
            && matches!(self.try_lock(Range::Held), Ok(true))
            && root.entry_is(LOCK_FILE, &self.file)
        {
            let _ = root.remove_entry(LOCK_FILE);
        }
    }

    pub(super) fn file(&self) -> &File {
        &self.file
    }

    pub(super) fn descriptor(&self) -> RawFd {
        self.file.as_raw_fd()
    }

    fn set(&self, kind: libc::c_int, range: Range) -> io::Result<()> {
        // SAFETY: `flock` is plain data for which all zeroes is a value.
        let mut lock: libc::flock = unsafe { std::mem::zeroed() };
        lock.l_type = kind as libc::c_short;
        lock.l_whence = libc::SEEK_SET as libc::c_short;
        lock.l_start = range.start();
        lock.l_len = 1;
        // SAFETY: the descriptor is open for as long as `self` lives, and
        // `lock` is a whole `flock` the call only reads.
        if unsafe { libc::fcntl(self.descriptor(), libc::F_OFD_SETLK, &lock) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}
