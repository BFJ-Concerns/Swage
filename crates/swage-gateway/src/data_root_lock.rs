//! One start, or one running gateway, holds a data root at a time.
//!
//! A start holds the root from the moment it first reads the store until the
//! gateway it starts stops: a second start on the same root, of this build
//! or another, is refused before it reads or writes anything there. So no
//! two starts carry one store, no start carries a store a gateway is
//! writing, and no start writes beside a store another start has changed
//! under it.
//!
//! The hold is an advisory lock on the data root directory itself, which
//! writes nothing under the root. `swage gateway start` takes it and hands
//! it to the gateway process it starts, which keeps it until it exits, so
//! the root is never free between the command's check and the gateway's
//! opening of the store.

use std::fs::File;
use std::path::Path;

/// The variable that names, to a gateway process, the descriptor of the
/// hold its starting command passed it.
const HELD_DESCRIPTOR: &str = "SWAGE_DATA_ROOT_HOLD_FD";

/// Why a data root could not be held.
#[derive(Debug)]
pub enum HoldRefused {
    /// Another start or a running gateway holds it.
    Taken(String),
    /// The directory could not be made, opened or locked.
    Failed(String),
}

impl std::fmt::Display for HoldRefused {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Taken(reason) | Self::Failed(reason) => formatter.write_str(reason),
        }
    }
}

/// A held data root, released when dropped.
#[derive(Debug)]
pub struct DataRootLock {
    // Held for its lock alone, which closing it releases.
    _directory: File,
}

impl DataRootLock {
    /// Hold the data root at `root`, creating the directory, private to the
    /// account, where there is none yet; or refuse with what holds it.
    pub fn acquire(root: &Path) -> Result<Self, HoldRefused> {
        swage_config::discovery::create_private_dir_all(root).map_err(|error| {
            HoldRefused::Failed(format!(
                "cannot create the data root {}: {error}",
                root.display()
            ))
        })?;
        let directory = File::open(root).map_err(|error| {
            HoldRefused::Failed(format!(
                "cannot open the data root {}: {error}",
                root.display()
            ))
        })?;
        match directory.try_lock() {
            Ok(()) => Ok(Self {
                _directory: directory,
            }),
            Err(std::fs::TryLockError::WouldBlock) => Err(HoldRefused::Taken(format!(
                "Another gateway is running or starting on the data root {}; stop it first, or point SWAGE_HOME at another directory.",
                root.display()
            ))),
            Err(std::fs::TryLockError::Error(error)) => Err(HoldRefused::Failed(format!(
                "cannot hold the data root {}: {error}",
                root.display()
            ))),
        }
    }

    /// The hold the command that started this process passed it, where it
    /// passed one for `root`; otherwise the root held afresh.
    pub fn inherited_or_acquire(root: &Path) -> Result<Self, HoldRefused> {
        match Self::inherited(root) {
            Some(held) => Ok(held),
            None => Self::acquire(root),
        }
    }

    /// Pass this hold to the process `command` starts, which keeps the root
    /// held after this one exits.
    #[cfg(unix)]
    pub fn pass_to(&self, command: &mut std::process::Command) {
        use std::os::fd::AsRawFd;
        use std::os::unix::process::CommandExt;
        let descriptor = self._directory.as_raw_fd();
        command.env(HELD_DESCRIPTOR, descriptor.to_string());
        // SAFETY: the hook runs in the forked child before exec and calls
        // only `fcntl`, which is async-signal-safe.
        unsafe {
            command.pre_exec(move || {
                let flags = libc::fcntl(descriptor, libc::F_GETFD);
                if flags < 0
                    || libc::fcntl(descriptor, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0
                {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }

    #[cfg(not(unix))]
    pub fn pass_to(&self, _command: &mut std::process::Command) {}

    /// The hold named by [`HELD_DESCRIPTOR`], where it is a directory lock on
    /// `root`. The variable is cleared either way, and the descriptor is
    /// closed again on exec, so nothing this process starts inherits it.
    #[cfg(unix)]
    fn inherited(root: &Path) -> Option<Self> {
        use std::os::fd::{FromRawFd, RawFd};
        use std::os::unix::fs::MetadataExt;
        let named = std::env::var(HELD_DESCRIPTOR).ok()?;
        // SAFETY: the process is still starting, before any thread that
        // reads the environment.
        unsafe { std::env::remove_var(HELD_DESCRIPTOR) };
        let descriptor: RawFd = named.parse().ok()?;
        // SAFETY: `fcntl` on a descriptor number only queries it.
        if unsafe { libc::fcntl(descriptor, libc::F_GETFD) } < 0 {
            return None;
        }
        // SAFETY: the starting command passed this descriptor for this
        // process to own, and nothing else in the process uses it.
        let directory = unsafe { File::from_raw_fd(descriptor) };
        // SAFETY: as above, `fcntl` on a descriptor this process owns.
        unsafe { libc::fcntl(descriptor, libc::F_SETFD, libc::FD_CLOEXEC) };
        let held = directory.metadata().ok()?;
        let wanted = std::fs::metadata(root).ok()?;
        (held.is_dir() && held.dev() == wanted.dev() && held.ino() == wanted.ino()).then_some(
            Self {
                _directory: directory,
            },
        )
    }

    #[cfg(not(unix))]
    fn inherited(_root: &Path) -> Option<Self> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::DataRootLock;

    #[test]
    fn a_held_root_refuses_a_second_hold_until_released() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("root");

        let held = DataRootLock::acquire(&root).expect("a free root is held");
        let refusal = DataRootLock::acquire(&root)
            .expect_err("a held root is refused")
            .to_string();
        assert!(
            refusal.contains("Another gateway is running or starting"),
            "{refusal}"
        );
        assert!(
            std::fs::read_dir(&root).unwrap().next().is_none(),
            "holding writes nothing"
        );

        drop(held);
        DataRootLock::acquire(&root).expect("a released root is held again");
    }

    /// A process passed the hold keeps the root held once the passing
    /// process lets go of its own handle.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_passed_hold_outlives_the_passer() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("root");
        let held = DataRootLock::acquire(&root).unwrap();
        let mut command = std::process::Command::new("/bin/sleep");
        command.arg("30");
        held.pass_to(&mut command);
        let mut child = command.spawn().unwrap();
        drop(held);

        assert!(
            DataRootLock::acquire(&root).is_err(),
            "the child holds the root"
        );

        child.kill().unwrap();
        child.wait().unwrap();
        DataRootLock::acquire(&root).expect("released when the child exits");
    }
}
