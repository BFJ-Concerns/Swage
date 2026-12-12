//! The data root as the directory a command opened, and what is reached
//! beneath it.

use std::ffi::CString;
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use super::HoldRefused;

/// A data root: the open directory, with the path that named it once every
/// link in that path was resolved. The directory is the root; the path is
/// what the gateway records, shows and hands a sandbox.
#[derive(Debug)]
pub(super) struct OpenedRoot {
    directory: File,
    path: PathBuf,
}

impl OpenedRoot {
    /// Open the directory `root` names once every link in the path is
    /// resolved.
    pub(super) fn open(root: &Path) -> Result<Self, HoldRefused> {
        let failed = |error: io::Error| {
            HoldRefused::Failed(format!(
                "cannot open the data root {}: {error}",
                root.display()
            ))
        };
        let path = root.canonicalize().map_err(failed)?;
        let directory = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(&path)
            .map_err(failed)?;
        let opened = Self { directory, path };
        if opened.is_named_by_its_path() {
            Ok(opened)
        } else {
            Err(moved(root))
        }
    }

    /// Take `directory`, which another process opened as the root and
    /// `root` is to name. Whether it does is for the caller to ask
    /// ([`Self::is_named_by_its_path`]) and to refuse ([`Self::moved`]): the
    /// directory `root` has come to name in its place is never taken.
    pub(super) fn adopt(directory: File, root: &Path) -> Self {
        let path = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        Self { directory, path }
    }

    /// The refusal of a root whose path does not name its directory.
    pub(super) fn moved(&self) -> HoldRefused {
        moved(&self.path)
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    pub(super) fn directory(&self) -> &File {
        &self.directory
    }

    /// Whether the path still names the open directory.
    pub(super) fn is_named_by_its_path(&self) -> bool {
        match (std::fs::metadata(&self.path), self.directory.metadata()) {
            (Ok(named), Ok(held)) => held.is_dir() && same_file(&named, &held),
            _ => false,
        }
    }

    /// Open the entry `name` of the directory with `flags`, and `mode` for
    /// one that is made: an entry of the directory itself, never one reached
    /// through a link, and without waiting on a pipe or a device.
    pub(super) fn open_entry(
        &self,
        name: &str,
        flags: libc::c_int,
        mode: libc::mode_t,
    ) -> io::Result<File> {
        let name = entry_name(name)?;
        // SAFETY: `name` is a NUL-terminated string valid for the call, and
        // the directory descriptor is open for as long as `self` lives.
        let descriptor = unsafe {
            libc::openat(
                self.descriptor(),
                name.as_ptr(),
                flags | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
                libc::c_uint::from(mode),
            )
        };
        if descriptor < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `openat` returned a descriptor nothing else owns.
        Ok(unsafe { File::from_raw_fd(descriptor) })
    }

    /// Whether the entry `name` of the directory is the open `file`.
    pub(super) fn entry_is(&self, name: &str, file: &File) -> bool {
        let Ok(name) = entry_name(name) else {
            return false;
        };
        let mut named = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: `name` is NUL-terminated, and `named` is room for one
        // `stat`, which a call that succeeds has filled.
        let named = unsafe {
            if libc::fstatat(
                self.descriptor(),
                name.as_ptr(),
                named.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            ) < 0
            {
                return false;
            }
            named.assume_init()
        };
        file.metadata()
            .is_ok_and(|open| open.dev() == named.st_dev && open.ino() == named.st_ino)
    }

    /// Remove the entry `name` of the directory.
    pub(super) fn remove_entry(&self, name: &str) -> io::Result<()> {
        let name = entry_name(name)?;
        // SAFETY: `name` is a NUL-terminated string valid for the call.
        if unsafe { libc::unlinkat(self.descriptor(), name.as_ptr(), 0) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub(super) fn descriptor(&self) -> RawFd {
        self.directory.as_raw_fd()
    }
}

pub(super) fn same_file(one: &std::fs::Metadata, other: &std::fs::Metadata) -> bool {
    one.dev() == other.dev() && one.ino() == other.ino()
}

/// `name` as the name of one entry: no path, and neither the directory
/// itself nor the one above it.
fn entry_name(name: &str) -> io::Result<CString> {
    if name.is_empty() || name == "." || name == ".." || name.contains('/') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("'{name}' is not the name of an entry of the data root"),
        ));
    }
    Ok(CString::new(name)?)
}

fn moved(root: &Path) -> HoldRefused {
    HoldRefused::Moved(format!(
        "The data root {} does not name the directory this start was given: a link in the path, or a directory above the root, changed meanwhile. Check the path, then start Swage again.",
        root.display()
    ))
}
