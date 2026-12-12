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
//!
//! # Which directory is the root
//!
//! The root is a directory. The path that names it (`SWAGE_HOME`, or
//! `.swage` in the home) is how a start finds it and nothing more, because
//! a path can come to name another directory while a gateway runs: a link
//! in it is pointed elsewhere, or a directory above the root is renamed and
//! another made in its place by a command whose grant reaches that far up.
//! So the path is read once and the directory is kept:
//!
//! - **A start** resolves every link in the path, opens the directory the
//!   path then names, and holds that ([`DataRootLock::acquire`]).
//!   [`DataRootLock::path`] is the resolved path; the open directory is the
//!   root.
//! - **The gateway process** is handed the open directory. Where its own
//!   reading of the path does not name that directory it does not start
//!   ([`HoldRefused::Moved`]), and it never takes the directory the path
//!   has come to name in its place
//!   ([`DataRootLock::inherited_or_acquire`]).
//! - **A restart** takes the directory the running gateway holds before it
//!   stops that gateway ([`DataRootLock::running`]) and starts the next
//!   gateway on the same directory ([`RunningRoot::hold`]), whatever the
//!   path names by then. A directory no gateway holds is not the running
//!   gateway's, so the restart is refused with the gateway left running
//!   ([`HoldRefused::NotHeld`]).
//! - **What must be the operator's own** is opened beneath the open
//!   directory ([`DataRootLock::open_entry`]) and never by joining a name
//!   to the path. The file that places what stands around provider calls
//!   is such a file: read that way, it is the one in the directory the
//!   start was given.
//!
//! Everything else reaches the root by [`DataRootLock::path`]. Before a
//! decision that rides on the path still naming the root,
//! [`DataRootLock::names_held_directory`] says whether it does.
//!
//! A restart through a service hands nothing over, since the service starts
//! the gateway itself: that start reads the path afresh, as the first start
//! of an install does.

use std::fs::File;
use std::path::{Path, PathBuf};

/// The variable that names, to a gateway process, the descriptor of the
/// hold its starting command passed it.
const HELD_DESCRIPTOR: &str = "SWAGE_DATA_ROOT_HOLD_FD";

/// Why a data root could not be held.
#[derive(Debug)]
pub enum HoldRefused {
    /// Another start or a running gateway holds it.
    Taken(String),
    /// The path does not name the directory that was to be held.
    Moved(String),
    /// No gateway holds the directory the path names.
    NotHeld(String),
    /// The directory could not be made, opened or locked.
    Failed(String),
}

impl std::fmt::Display for HoldRefused {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Taken(reason)
            | Self::Moved(reason)
            | Self::NotHeld(reason)
            | Self::Failed(reason) => formatter.write_str(reason),
        }
    }
}

/// A held data root, released when dropped.
#[derive(Debug)]
pub struct DataRootLock {
    /// The root itself. Closing it releases the lock.
    directory: File,
    path: PathBuf,
}

/// The data root a running gateway holds, kept open across that gateway's
/// stop so that the start which follows is on the same directory.
#[derive(Debug)]
pub struct RunningRoot {
    directory: File,
    path: PathBuf,
}

impl RunningRoot {
    /// Hold the root, once the gateway that held it has stopped.
    pub fn hold(self) -> Result<DataRootLock, HoldRefused> {
        lock(self.directory, self.path)
    }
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
        let (directory, path) = open(root)?;
        lock(directory, path)
    }

    /// The directory at `root` that a running gateway holds, for a restart
    /// to carry across that gateway's stop. Where nothing holds the
    /// directory the path names, the path has come to name another
    /// directory than the gateway's, or the gateway is of a release that
    /// held nothing (0.0.2 and earlier): either way it is not restarted on.
    pub fn running(root: &Path) -> Result<RunningRoot, HoldRefused> {
        let (directory, path) = open(root)?;
        match directory.try_lock() {
            Err(std::fs::TryLockError::WouldBlock) => Ok(RunningRoot { directory, path }),
            // Taken just now, and let go as `directory` closes.
            Ok(()) => Err(HoldRefused::NotHeld(format!(
                "No running gateway holds the data root {}: the path names another directory than the gateway's, or the gateway is of a release before 0.0.3. Stop the gateway, check the path, and start it again.",
                path.display()
            ))),
            Err(std::fs::TryLockError::Error(error)) => Err(HoldRefused::Failed(format!(
                "cannot read who holds the data root {}: {error}",
                path.display()
            ))),
        }
    }

    /// The hold the command that started this process passed it, where it
    /// passed one; otherwise the root held afresh. A hold that was passed
    /// is the root: where `root` does not name it, that is a refusal.
    pub fn inherited_or_acquire(root: &Path) -> Result<Self, HoldRefused> {
        match Self::inherited(root) {
            Some(held) => held,
            None => Self::acquire(root),
        }
    }

    /// The root's path with every link in it resolved, as it stood when the
    /// root was held. What the gateway records, shows and hands a sandbox.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Whether [`Self::path`] still names the held directory.
    pub fn names_held_directory(&self) -> bool {
        names(&self.path, &self.directory)
    }

    /// Open the entry `name` of the held directory for reading: an entry of
    /// the directory itself, never one reached through a link, and without
    /// waiting on a pipe or a device. The file returned may be of any other
    /// kind; whoever reads it checks what it is on the descriptor, as
    /// `swage_config::ProviderCallPlacement` does.
    #[cfg(unix)]
    pub fn open_entry(&self, name: &str) -> std::io::Result<File> {
        self.entry(name, libc::O_RDONLY)
    }

    /// Create a vacant entry atomically. An existing entry is never opened for writing.
    #[cfg(unix)]
    pub(crate) fn create_empty_entry(&self, name: &str) -> std::io::Result<File> {
        self.entry(name, libc::O_RDONLY | libc::O_CREAT | libc::O_EXCL)
    }

    #[cfg(unix)]
    fn entry(&self, name: &str, access: libc::c_int) -> std::io::Result<File> {
        use std::os::fd::{AsRawFd, FromRawFd};
        if name.is_empty() || name == "." || name == ".." || name.contains('/') {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("'{name}' is not the name of an entry of the data root"),
            ));
        }
        let name = std::ffi::CString::new(name)?;
        // SAFETY: `name` is a NUL-terminated string valid for the call, and
        // the directory descriptor is open for as long as `self` lives.
        let descriptor = unsafe {
            libc::openat(
                self.directory.as_raw_fd(),
                name.as_ptr(),
                access | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
                0o600 as libc::c_uint,
            )
        };
        if descriptor < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: `openat` returned a descriptor nothing else owns.
        Ok(unsafe { File::from_raw_fd(descriptor) })
    }

    #[cfg(not(unix))]
    pub fn open_entry(&self, name: &str) -> std::io::Result<File> {
        File::open(self.path.join(name))
    }

    #[cfg(not(unix))]
    pub(crate) fn create_empty_entry(&self, name: &str) -> std::io::Result<File> {
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(self.path.join(name))
    }

    /// Pass this hold to the process `command` starts, which keeps the root
    /// held after this one exits.
    #[cfg(unix)]
    pub fn pass_to(&self, command: &mut std::process::Command) {
        use std::os::fd::AsRawFd;
        use std::os::unix::process::CommandExt;
        let descriptor = self.directory.as_raw_fd();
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

    /// The hold named by [`HELD_DESCRIPTOR`], where the starting command
    /// passed one. The variable is cleared either way, and the descriptor
    /// is closed again on exec, so nothing this process starts inherits it.
    #[cfg(unix)]
    fn inherited(root: &Path) -> Option<Result<Self, HoldRefused>> {
        let named = std::env::var(HELD_DESCRIPTOR).ok()?;
        // SAFETY: the process is still starting, before any thread that
        // reads the environment.
        unsafe { std::env::remove_var(HELD_DESCRIPTOR) };
        Self::adopt(named.parse().ok()?, root)
    }

    #[cfg(not(unix))]
    fn inherited(_root: &Path) -> Option<Result<Self, HoldRefused>> {
        None
    }

    /// Take `descriptor` as the hold on `root`. `None` where it is not an
    /// open directory, so that nothing was passed; a refusal where it is
    /// one and `root` does not name it, or something else holds it.
    #[cfg(unix)]
    fn adopt(descriptor: std::os::fd::RawFd, root: &Path) -> Option<Result<Self, HoldRefused>> {
        use std::os::fd::FromRawFd;
        // SAFETY: `fcntl` on a descriptor number only queries it.
        if unsafe { libc::fcntl(descriptor, libc::F_GETFD) } < 0 {
            return None;
        }
        // SAFETY: the starting command passed this descriptor for this
        // process to own, and nothing else in the process uses it.
        let directory = unsafe { File::from_raw_fd(descriptor) };
        // SAFETY: as above, `fcntl` on a descriptor this process owns.
        unsafe { libc::fcntl(descriptor, libc::F_SETFD, libc::FD_CLOEXEC) };
        if !directory.metadata().ok()?.is_dir() {
            return None;
        }
        let Some(path) = root
            .canonicalize()
            .ok()
            .filter(|path| names(path, &directory))
        else {
            return Some(Err(moved(root)));
        };
        // Already held through this descriptor where the starting command
        // held it, which locking again leaves as it is.
        Some(lock(directory, path))
    }
}

/// Open the directory `root` names once every link in the path is
/// resolved, with that resolved path.
fn open(root: &Path) -> Result<(File, PathBuf), HoldRefused> {
    let failed = |error: std::io::Error| {
        HoldRefused::Failed(format!(
            "cannot open the data root {}: {error}",
            root.display()
        ))
    };
    let path = root.canonicalize().map_err(failed)?;
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW);
    }
    let directory = options.open(&path).map_err(failed)?;
    if !names(&path, &directory) {
        return Err(moved(root));
    }
    Ok((directory, path))
}

fn lock(directory: File, path: PathBuf) -> Result<DataRootLock, HoldRefused> {
    match directory.try_lock() {
        Ok(()) => Ok(DataRootLock { directory, path }),
        Err(std::fs::TryLockError::WouldBlock) => Err(HoldRefused::Taken(format!(
            "Another gateway is running or starting on the data root {}; stop it first, or point SWAGE_HOME at another directory.",
            path.display()
        ))),
        Err(std::fs::TryLockError::Error(error)) => Err(HoldRefused::Failed(format!(
            "cannot hold the data root {}: {error}",
            path.display()
        ))),
    }
}

/// Whether `path` names the open `directory`.
#[cfg(unix)]
fn names(path: &Path, directory: &File) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (std::fs::metadata(path), directory.metadata()) {
        (Ok(named), Ok(held)) => {
            held.is_dir() && named.dev() == held.dev() && named.ino() == held.ino()
        }
        _ => false,
    }
}

#[cfg(not(unix))]
fn names(path: &Path, _directory: &File) -> bool {
    path.is_dir()
}

fn moved(root: &Path) -> HoldRefused {
    HoldRefused::Moved(format!(
        "The data root {} does not name the directory this start was given: a link in the path, or a directory above the root, changed meanwhile. Check the path, then start Swage again.",
        root.display()
    ))
}

#[cfg(test)]
mod tests {
    use super::{DataRootLock, HoldRefused};

    /// The root is the directory a start opened: its path has no link left
    /// in it, and what is opened beneath the root comes from that directory
    /// after the path has come to name another.
    #[cfg(unix)]
    #[test]
    fn the_root_is_the_directory_held_and_not_what_its_path_comes_to_name() {
        let directory = tempfile::tempdir().unwrap();
        let above = directory.path().join("above");
        std::fs::create_dir_all(above.join("root")).unwrap();
        std::fs::write(above.join("root/placed.toml"), "the operator's").unwrap();
        let linked = directory.path().join("linked");
        std::os::unix::fs::symlink(&above, &linked).unwrap();

        let held = DataRootLock::acquire(&linked.join("root")).unwrap();
        assert_eq!(held.path(), above.join("root").canonicalize().unwrap());
        assert!(held.names_held_directory());

        // A directory above the root is renamed and another made in its
        // place, with a file of the same name.
        std::fs::rename(&above, directory.path().join("moved")).unwrap();
        std::fs::create_dir_all(above.join("root")).unwrap();
        std::fs::write(above.join("root/placed.toml"), "a command's").unwrap();

        assert!(!held.names_held_directory());
        let mut text = String::new();
        std::io::Read::read_to_string(&mut held.open_entry("placed.toml").unwrap(), &mut text)
            .unwrap();
        assert_eq!(text, "the operator's");
    }

    /// Only an entry of the root itself is opened beneath it: no path, and
    /// nothing reached through a link.
    #[cfg(unix)]
    #[test]
    fn an_entry_is_opened_by_name_and_never_through_a_link() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("root");
        let held = DataRootLock::acquire(&root).unwrap();
        std::fs::write(directory.path().join("outside.toml"), "outside").unwrap();
        std::os::unix::fs::symlink("../outside.toml", root.join("linked.toml")).unwrap();

        assert!(held.open_entry("linked.toml").is_err());
        for name in ["", ".", "..", "../outside.toml", "a/b"] {
            let refused = held.open_entry(name).expect_err("not an entry's name");
            assert_eq!(refused.kind(), std::io::ErrorKind::InvalidInput, "{name}");
        }
    }

    /// A restart carries the running gateway's directory across its stop,
    /// and is refused where no gateway holds the directory the path names.
    #[test]
    fn a_restart_holds_the_directory_the_running_gateway_held() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("root");
        std::fs::create_dir(&root).unwrap();

        let refused = DataRootLock::running(&root).expect_err("nothing holds it");
        assert!(matches!(refused, HoldRefused::NotHeld(_)), "{refused}");

        let gateway = DataRootLock::acquire(&root).unwrap();
        let running = DataRootLock::running(&root).expect("a gateway holds it");
        drop(gateway);
        let held = hold_once_released(running, "held once the gateway has stopped");
        assert!(
            DataRootLock::acquire(&root).is_err(),
            "the restart holds it"
        );
        drop(held);
    }

    /// A hold that was passed is the root: a path that names another
    /// directory is refused, and that directory is not taken in its place.
    #[cfg(unix)]
    #[test]
    fn a_passed_hold_is_refused_where_the_path_names_another_directory() {
        use std::os::fd::IntoRawFd;
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("root");
        let other = directory.path().join("other");
        std::fs::create_dir(&other).unwrap();
        let held = DataRootLock::acquire(&root).unwrap();
        let passed = || held.directory.try_clone().unwrap().into_raw_fd();

        let refused = DataRootLock::adopt(passed(), &other)
            .expect("a directory was passed")
            .expect_err("the path names another directory");
        assert!(matches!(refused, HoldRefused::Moved(_)), "{refused}");
        DataRootLock::acquire(&other).expect("the other directory was not taken");

        let adopted = DataRootLock::adopt(passed(), &root)
            .expect("a directory was passed")
            .expect("the path names it");
        assert_eq!(adopted.path(), held.path());
    }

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
        acquire_once_released(&root, "a released root is held again");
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
        acquire_once_released(&root, "released when the child exits");
    }

    /// Re-acquire a root that was just released. Any process this test binary
    /// forks while a hold is open shares the open file description's flock
    /// until it execs, so under a full threaded run another test's fork can
    /// keep the root held briefly after the holder drops or exits.
    fn acquire_once_released(root: &std::path::Path, context: &str) -> DataRootLock {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            match DataRootLock::acquire(root) {
                Ok(held) => return held,
                Err(HoldRefused::Taken(_)) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                Err(refused) => panic!("{context}: {refused:?}"),
            }
        }
    }

    /// Wait out sibling forks before calling [`RunningRoot::hold`], for the
    /// same reason as [`acquire_once_released`].
    fn hold_once_released(running: super::RunningRoot, context: &str) -> DataRootLock {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            match running.directory.try_lock() {
                Ok(()) => return running.hold().expect(context),
                Err(std::fs::TryLockError::WouldBlock) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                Err(error) => panic!("{context}: {error:?}"),
            }
        }
    }
}
