//! One start, or one running gateway, holds a data root at a time.
//!
//! A cooperating gateway holds the directory from before its first store read
//! until its runtime has stopped. Its launcher may take the hold and pass it
//! to the gateway so the root stays held across exec.
//!
//! This advisory lock writes nothing under the root. It coordinates builds
//! that take the lock. Earlier releases and other programs that open the
//! store directly can still do so. Any account that can open the directory
//! can also take its advisory lock.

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

    /// Take the inherited descriptor before constructing the runtime.
    ///
    /// # Safety
    ///
    /// Call only during process entry, before other threads exist. The
    /// descriptor, when supplied by the launcher, must be available to own.
    #[cfg(unix)]
    pub unsafe fn take_inherited(root: &Path) -> Option<Self> {
        use std::os::fd::{FromRawFd, RawFd};
        use std::os::unix::fs::MetadataExt;
        let named = std::env::var(HELD_DESCRIPTOR).ok()?;
        // SAFETY: the caller keeps process entry single-threaded.
        unsafe { std::env::remove_var(HELD_DESCRIPTOR) };
        let descriptor: RawFd = named.parse().ok()?;
        // SAFETY: `fcntl` on a descriptor number only queries it.
        if descriptor <= 2 || unsafe { libc::fcntl(descriptor, libc::F_GETFD) } < 0 {
            return None;
        }
        // SAFETY: the starting command passed this descriptor for this
        // process to own, and nothing else in the process uses it.
        let directory = unsafe { File::from_raw_fd(descriptor) };
        // SAFETY: as above, `fcntl` on a descriptor this process owns.
        if unsafe { libc::fcntl(descriptor, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            return None;
        }
        let held = directory.metadata().ok()?;
        let wanted = std::fs::metadata(root).ok()?;
        (held.is_dir()
            && held.dev() == wanted.dev()
            && held.ino() == wanted.ino()
            && directory.try_lock().is_ok())
        .then_some(Self {
            _directory: directory,
        })
    }

    #[cfg(not(unix))]
    pub unsafe fn take_inherited(_root: &Path) -> Option<Self> {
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
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            match DataRootLock::acquire(&root) {
                Ok(_) => break,
                Err(super::HoldRefused::Taken(_)) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(error) => panic!("a released root is held again: {error}"),
            }
        }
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
