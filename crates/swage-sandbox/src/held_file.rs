//! Files this process has checked and keeps open, which a sandbox shows
//! from the open file and never from the path.
//!
//! A policy names what a sandbox holds read-only by path, and bubblewrap
//! binds whatever the path names as the command starts. That serves a
//! path nobody has checked. It does not serve a file the host read and
//! decided on: between that reading and the bind the path can come to name
//! another file, and the sandbox would hold that one read-only while the
//! one the host decided on stays open to change.
//!
//! So the host holds such a file. It opens the file, checks what it opened
//! on the descriptor, and gives the descriptor to [`HeldFile::hold`] with
//! the path the file is shown at. From then until the [`HeldFile`] is
//! dropped, every bubblewrap command this process builds
//! ([`crate::policy_command`], and so the turn's sandbox, the Python
//! workers and a plugin's brokered process alike) whose policy lists that
//! path in `read_only_paths` shows the held file's content there, read
//! from the descriptor and mounted read-only over the path's entry. The
//! policy is unchanged and stays a wire type: it names the path, and what
//! this process holds for the path decides how it is bound. A policy that
//! does not list the path shows nothing of the file.
//!
//! The mount is bubblewrap's `--ro-bind-data`, which every bubblewrap has
//! and which reads a descriptor. `--ro-bind-fd` is not used: it needs
//! bubblewrap 0.10, and it turns the descriptor back into a path to bind.
//!
//! The fallback backend has no mount layer: it keeps no path read-only
//! inside a write path, and a held file is no exception there.

use std::collections::BTreeMap;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use swage_core::SandboxError;

/// What this process holds, by the path each is shown at.
static HELD: Mutex<BTreeMap<PathBuf, Arc<File>>> = Mutex::new(BTreeMap::new());

/// A file held for the sandboxes this process starts, until dropped.
#[derive(Debug)]
pub struct HeldFile {
    path: PathBuf,
    file: Arc<File>,
}

impl HeldFile {
    /// Hold `file`, which the caller opened for reading and has checked,
    /// as what a sandbox shows at `path` wherever its policy lists `path`
    /// read-only. `path` is the path as policies name it: absolute, with
    /// every link resolved. A second hold at one path takes it over.
    pub fn hold(path: impl Into<PathBuf>, file: File) -> Self {
        let path = path.into();
        let file = Arc::new(file);
        HELD.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(path.clone(), Arc::clone(&file));
        Self { path, file }
    }

    /// The path the file is shown at, for a policy to list read-only.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The held file, for its holder to read what the sandboxes are shown.
    pub fn file(&self) -> &File {
        &self.file
    }
}

impl Drop for HeldFile {
    fn drop(&mut self) {
        let mut held = HELD.lock().unwrap_or_else(PoisonError::into_inner);
        // A later hold at the path is not this one's to let go.
        if held
            .get(&self.path)
            .is_some_and(|file| Arc::ptr_eq(file, &self.file))
        {
            held.remove(&self.path);
        }
    }
}

/// The file this process holds for `path`, where it holds one.
pub(crate) fn held_at(path: &Path) -> Option<Arc<File>> {
    HELD.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(path)
        .cloned()
}

/// Give the process `command` starts a descriptor of its own on the held
/// `file`, read from the file's start, and return the descriptor's number
/// for the command's arguments. The descriptor is opened from the held one
/// and not from a path, lives as long as `command` does, and reaches no
/// other process this one starts.
pub(crate) fn pass_to(
    command: &mut tokio::process::Command,
    file: &File,
) -> Result<std::os::fd::RawFd, SandboxError> {
    use std::os::fd::AsRawFd;
    // A descriptor of the same file with a reading position of its own,
    // which a duplicate would share with every other command's.
    let passed = File::open(format!("/proc/self/fd/{}", file.as_raw_fd())).map_err(|error| {
        SandboxError::SpawnFailed {
            message: format!("a file held for the sandbox could not be opened again: {error}"),
        }
    })?;
    let descriptor = passed.as_raw_fd();
    // SAFETY: the hook runs in the forked child before exec and calls only
    // `lseek` and `fcntl`, which are async-signal-safe. It owns `passed`,
    // so the descriptor is open whenever the command is started.
    unsafe {
        command.pre_exec(move || {
            let descriptor = passed.as_raw_fd();
            // The command may be started more than once, and each start
            // reads the file to its end.
            if libc::lseek(descriptor, 0, libc::SEEK_SET) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            let flags = libc::fcntl(descriptor, libc::F_GETFD);
            if flags < 0 || libc::fcntl(descriptor, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    Ok(descriptor)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_is_held_until_its_hold_is_dropped_and_a_later_hold_takes_it_over() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("held.toml");
        std::fs::write(&path, "first").unwrap();
        assert!(held_at(&path).is_none());

        let first = HeldFile::hold(&path, File::open(&path).unwrap());
        assert_eq!(first.path(), path);
        assert!(Arc::ptr_eq(&held_at(&path).unwrap(), &first.file));

        let second = HeldFile::hold(&path, File::open(&path).unwrap());
        drop(first);
        assert!(Arc::ptr_eq(&held_at(&path).unwrap(), &second.file));
        drop(second);
        assert!(held_at(&path).is_none());
    }
}
