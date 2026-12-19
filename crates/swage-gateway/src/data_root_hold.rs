//! One start, or one running gateway, holds a data root at a time, and only
//! the account that runs it can refuse it the root.
//!
//! A gateway holds its root from before it first reads the store until
//! nothing of it writes there, and a command that starts a gateway takes
//! the hold and passes it on. While a root is held, a second start on it by
//! the same account is refused before it reads or writes anything there. So
//! no two starts carry one store, and no start carries a store a gateway is
//! writing.
//!
//! # Which directory is the root
//!
//! The root is a directory. The path that names it (`SWAGE_HOME`, or
//! `.swage` in the home) is how a command finds it and nothing more, since a
//! path can come to name another directory while a gateway runs: a link in
//! it is pointed elsewhere, or a directory above the root is renamed and
//! another made in its place. So the path is read once, when the hold is
//! reserved ([`DataRootHold::reserve`]): every link in it is resolved, the
//! directory it then names is opened, and the hold is on that open
//! directory from there on.
//!
//! - **Both locks are reached through the open directory**, so every path
//!   to one directory meets one hold, and a reservation taken for a restart
//!   is of the directory that was opened, whatever its path names by the
//!   time the hold is taken.
//! - **A process passed the hold is passed the open directory**
//!   ([`DataRootHold::pass_to`], [`DataRootHold::take_inherited`]). Where
//!   its own reading of the path does not name that directory it does not
//!   start ([`HoldRefused::Moved`]), and it never takes the directory the
//!   path has come to name in its place.
//! - **What must be the operator's own is opened beneath the open
//!   directory** ([`DataRootHold::open_entry`]), never by joining a name to
//!   the path. Everything else reaches the root by [`DataRootHold::path`],
//!   and [`DataRootHold::names_held_directory`] says whether that path
//!   still names the root, before a decision that rides on it.
//!
//! # The two locks
//!
//! **The account's lock decides who holds the root.** It is on a file
//! beneath the root, [`LOCK_FILE`], that only the account running the
//! gateway can open, so only that account's processes can take it or be
//! refused by it. Two ranges of the file are locked:
//!
//! - *the hold*, by the start or the gateway that has the root;
//! - *the next hold*, by the command that will take the root next
//!   ([`Reserved`]). Every command reserves before it holds, and one
//!   reservation stands on a root at a time.
//!
//! **The directory's lock is kept for the builds that know no other.**
//! Release 0.0.3 holds a root by locking the directory itself and nothing
//! else. Any account that can read a directory can take that lock, so it
//! decides nothing here by itself. A hold takes it as well whenever it is
//! free, which keeps a start of such a build out; and where it is not free,
//! the hold asks whose it is (the `holders` module):
//!
//! - a process of this account has it, so a gateway of such a build is
//!   running or starting on the root, and the hold is refused;
//! - no process of this account has it, so another account does. That is
//!   not this account's to wait for: the hold stands without it, and
//!   [`DataRootHold::holds_directory_lock`] says so.
//!
//! # What a hold keeps out
//!
//! - Every start and gateway of this account from a build that takes the
//!   account's lock.
//! - A start or gateway of this account from a build that takes the
//!   directory's lock alone, while this hold has that lock too. The other
//!   way round, a gateway of such a build keeps this one out for as long as
//!   it runs.
//!
//! It does not keep out:
//!
//! - release 0.0.2 and earlier, which take no lock, or any program that
//!   opens the store without taking the hold;
//! - a start that takes the directory's lock alone, where another account
//!   had that lock when this hold was taken and has let it go since;
//! - a gateway that takes the directory's lock alone and runs where this
//!   account's processes are not listed, as in a container given the same
//!   directory: its lock reads as another account's;
//! - an account that can write to the root. One that can only read it, or
//!   pass through it, can take the directory's lock and no more. An account
//!   that opened the lock file while its permissions let it can still lock
//!   it; the permissions are put back each time the file is opened, and
//!   removing the file while no gateway runs on the root ends that.
//!
//! # The lock file
//!
//! [`LOCK_FILE`] is the one thing a hold makes under the root. Whoever
//! reserves first makes it, empty and closed to every other account, and
//! the last hold or reservation to end removes it, so a root that a start
//! is refused, or that a gateway has stopped on, is left as it was. A
//! process ends its hold by dropping it: one that is killed, or exits past
//! it, leaves the file behind unlocked, where the next hold uses it and
//! removes it in turn.
//!
//! A hold that is passed on is the receiving process's to end
//! ([`DataRootHold::pass_to`]): the passing process drops its own without
//! removing anything.
//!
//! # A restart
//!
//! A restart that starts the next gateway itself reserves the next hold
//! while the running gateway still has the root, checks what it must, and
//! only then stops that gateway. It takes the hold as the gateway lets go
//! ([`Reserved::hold_once_released`]), on the directory it opened when it
//! reserved, and no start comes between, since none can reserve.
//! [`Reserved::holders`] lists the processes of this account that hold that
//! directory, so a restart can tell that the gateway it is about to stop is
//! the one on the directory it reserved, and refuse where it is not.
//!
//! # After a lock is let go
//!
//! Every lock here is on an open file, and a child process shares its
//! parent's open files from the moment it is forked until it runs its own
//! program. A hold or a reservation that is dropped lets its locks go
//! outright, so the root is free as the drop returns. A process that is
//! killed, and a gateway of a build that takes the directory's lock alone,
//! let go only by closing, and a lock let go that way by a process that
//! starts others can read as taken a moment longer. Whatever follows such a
//! release waits for it, as [`Reserved::hold_once_released`] does, and
//! never tries once.

mod account_lock;
mod holders;
mod opened_root;
#[cfg(any(test, feature = "test-fixtures"))]
pub mod second_account;

use std::fs::File;
use std::io;
use std::os::fd::{FromRawFd, RawFd};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use account_lock::{AccountLock, Range, ReserveRefused};
use opened_root::OpenedRoot;

pub use account_lock::LOCK_FILE;

/// The variable that names, to a gateway process, the descriptors of the
/// hold its starting command passed it: the root's open directory, then its
/// open lock file.
const HELD_DESCRIPTORS: &str = "SWAGE_DATA_ROOT_HOLD_FDS";

/// Why a data root could not be reserved or held.
#[derive(Debug)]
pub enum HoldRefused {
    /// A start, a restart or a running gateway of this account has it.
    Taken(String),
    /// The path does not name the directory that was to be held.
    Moved(String),
    /// The directory or its lock file could not be made, opened or locked.
    Failed(String),
}

impl std::fmt::Display for HoldRefused {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Taken(reason) | Self::Moved(reason) | Self::Failed(reason) => {
                formatter.write_str(reason)
            }
        }
    }
}

/// A root's open directory and lock file, with whatever is locked through
/// them.
#[derive(Debug)]
struct Locks {
    root: OpenedRoot,
    account: AccountLock,
    /// Whether dropping these ends what they hold: the locks let go, and
    /// the lock file removed where nothing else has the root. Not once they
    /// are passed to another process, which is then the one to end it; this
    /// process only closes its own.
    ends_here: AtomicBool,
}

impl Locks {
    fn io_root(&self) -> PathBuf {
        PathBuf::from(format!("/proc/self/fd/{}", self.root.descriptor()))
    }

    fn of(root: OpenedRoot, account: AccountLock) -> Self {
        Self {
            root,
            account,
            ends_here: AtomicBool::new(true),
        }
    }
}

impl Drop for Locks {
    fn drop(&mut self) {
        if !self.ends_here.load(Ordering::Relaxed) {
            return;
        }
        self.account.remove_if_unused(&self.root);
        // Let go outright, and not by closing alone: a child forked from
        // this process shares these open files until it runs its own
        // program, and a lock left to closing reads as taken until then.
        self.account.unlock(Range::Next);
        self.account.unlock(Range::Held);
        let _ = self.root.directory().unlock();
    }
}

/// The reservation of the next hold on a data root, ended when its hold is
/// taken or it is dropped. See *The two locks* and *A restart* in the
/// module documentation.
#[derive(Debug)]
pub struct Reserved {
    locks: Locks,
}

/// A held data root, released when dropped.
#[derive(Debug)]
pub struct DataRootHold {
    locks: Locks,
    directory_locked: bool,
}

impl Reserved {
    /// Read the directory reserved for restart even through a rename.
    pub(crate) fn io_root(&self) -> PathBuf {
        self.locks.io_root()
    }

    /// Recheck the service's original path, including any links in it.
    pub(crate) fn named_by(&self, path: &Path) -> bool {
        self.locks.root.directory().metadata().is_ok_and(|held| {
            std::fs::metadata(path).is_ok_and(|named| opened_root::same_file(&held, &named))
        })
    }

    /// The root's path with every link in it resolved, as it stood when the
    /// reservation opened the root.
    pub fn path(&self) -> &Path {
        self.locks.root.path()
    }

    /// The processes of this account that hold the reserved root now,
    /// lowest id first: a gateway, and for a moment the command that
    /// started it. Empty where nothing of this account's holds it, as when
    /// the running gateway is on another directory than the path names, or
    /// is of a release that takes no lock (0.0.2 and earlier).
    pub fn holders(&self) -> io::Result<Vec<u32>> {
        holders::of(self.locks.root.directory(), Some(self.locks.account.file()))
    }

    /// Whether a gateway from a release without root locks has this
    /// directory's database open, even if the directory has been renamed.
    pub(crate) fn process_has_store_open(&self, pid: u32) -> bool {
        let Ok(store) = self
            .locks
            .root
            .open_entry(crate::startup::STORE_FILE, libc::O_RDONLY, 0)
            .and_then(|file| file.metadata())
        else {
            return false;
        };
        std::fs::read_dir(format!("/proc/{pid}/fd")).is_ok_and(|descriptors| {
            descriptors.flatten().any(|fd| {
                std::fs::metadata(fd.path()).is_ok_and(|file| opened_root::same_file(&store, &file))
            })
        })
    }

    /// Take the hold now, or refuse with what holds the root.
    pub fn hold(self) -> Result<DataRootHold, HoldRefused> {
        let directory_locked = self.take()?;
        Ok(self.held(directory_locked))
    }

    /// Take the hold as the gateway that has it lets go, which it has been
    /// asked to: waited for up to `within`, and then refused as
    /// [`Reserved::hold`] refuses it. No start takes the root meanwhile.
    pub async fn hold_once_released(self, within: Duration) -> Result<DataRootHold, HoldRefused> {
        let deadline = tokio::time::Instant::now() + within;
        loop {
            match self.take() {
                Err(HoldRefused::Taken(_)) if tokio::time::Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                taken => return taken.map(|directory_locked| self.held(directory_locked)),
            }
        }
    }

    /// Lock the hold, and the directory where that is this account's to
    /// have, saying whether the directory was locked. Refused, nothing but
    /// the reservation stays locked.
    fn take(&self) -> Result<bool, HoldRefused> {
        let path = self.path();
        match self.locks.account.try_lock(Range::Held) {
            Ok(true) => {}
            Ok(false) => return Err(taken(path, None)),
            Err(error) => {
                return Err(HoldRefused::Failed(format!(
                    "cannot hold the data root {}: {error}",
                    path.display()
                )));
            }
        }
        self.lock_directory()
            .inspect_err(|_| self.locks.account.unlock(Range::Held))
    }

    /// Take the directory's own lock, or settle whose it is: refused where
    /// a process of this account has it, and left where none does, which is
    /// `Ok(false)`.
    fn lock_directory(&self) -> Result<bool, HoldRefused> {
        let directory = self.locks.root.directory();
        let failed = |error: io::Error| {
            HoldRefused::Failed(format!(
                "cannot tell what holds the data root {}: {error}",
                self.path().display()
            ))
        };
        // Tried twice: a process of this account that let the lock go
        // between its refusal and the reading of who has it leaves it free,
        // not another account's.
        for _ in 0..2 {
            match directory.try_lock() {
                Ok(()) => return Ok(true),
                Err(std::fs::TryLockError::WouldBlock) => {}
                Err(std::fs::TryLockError::Error(error)) => return Err(failed(error)),
            }
            if let Some(holder) = holders::of(directory, None).map_err(failed)?.first() {
                return Err(taken(self.path(), Some(*holder)));
            }
        }
        Ok(false)
    }

    fn held(self, directory_locked: bool) -> DataRootHold {
        self.locks.account.unlock(Range::Next);
        DataRootHold {
            locks: self.locks,
            directory_locked,
        }
    }
}

impl DataRootHold {
    /// Reserve the next hold on the data root at `root`, which is created,
    /// private to the account, where there is none yet; or refuse with what
    /// has it reserved. The directory opened here is the root from now on.
    pub fn reserve(root: &Path) -> Result<Reserved, HoldRefused> {
        swage_config::discovery::create_private_dir_all(root).map_err(|error| {
            HoldRefused::Failed(format!(
                "cannot create the data root {}: {error}",
                root.display()
            ))
        })?;
        Self::reserve_existing(root)
    }

    /// A restart must find the running gateway's directory, even if a
    /// missing ancestor could be created at the configured path.
    pub(crate) fn reserve_existing(root: &Path) -> Result<Reserved, HoldRefused> {
        let root = OpenedRoot::open(root)?;
        let account = AccountLock::reserve(&root).map_err(|refused| match refused {
            ReserveRefused::Reserved => HoldRefused::Taken(format!(
                "Another start or restart is under way on the data root {}; wait for it to finish, or stop it with `swage gateway stop`.",
                root.path().display()
            )),
            ReserveRefused::Failed(error) => HoldRefused::Failed(format!(
                "cannot reserve the data root {}: {error}",
                root.path().display()
            )),
        })?;
        Ok(Reserved {
            locks: Locks::of(root, account),
        })
    }

    /// Reserve the data root at `root` and hold it at once, as a start
    /// does: refused the reservation, another start or a restart is under
    /// way; refused the hold, a gateway is running.
    pub fn acquire(root: &Path) -> Result<Self, HoldRefused> {
        Self::reserve(root)?.hold()
    }

    /// The root's path with every link in it resolved, as it stood when the
    /// root was opened. What the gateway records, shows and hands a sandbox.
    pub fn path(&self) -> &Path {
        self.locks.root.path()
    }

    /// A process-local path for filesystem operations which must follow the
    /// opened directory through a rename. The caller retains this hold for
    /// every use of the path; externally visible paths use [`Self::path`].
    pub(crate) fn io_root(&self) -> PathBuf {
        self.locks.io_root()
    }

    /// Whether [`Self::path`] still names the held directory.
    pub fn names_held_directory(&self) -> bool {
        self.locks.root.is_named_by_its_path()
    }

    /// Open the entry `name` of the held directory for reading: an entry of
    /// the directory itself, never one reached through a link, and without
    /// waiting on a pipe or a device. The file returned may be of any other
    /// kind; whoever reads it checks what it is on the descriptor.
    pub fn open_entry(&self, name: &str) -> io::Result<File> {
        self.locks.root.open_entry(name, libc::O_RDONLY, 0)
    }

    /// Create a vacant private file within the held directory.
    pub(crate) fn create_empty_entry(&self, name: &str) -> io::Result<File> {
        self.locks
            .root
            .open_entry(name, libc::O_RDONLY | libc::O_CREAT | libc::O_EXCL, 0o600)
    }

    /// Whether this hold has the directory's own lock, which keeps out a
    /// start that takes that lock alone. It has not where another account
    /// had the lock when the hold was taken: worth a line in the gateway's
    /// log, since such a start is then kept out only while that account
    /// keeps the lock.
    pub fn holds_directory_lock(&self) -> bool {
        self.directory_locked
    }

    /// Pass this hold to the process `command` starts, which keeps the root
    /// held after this one lets go and is the one to end the hold. Where
    /// that process is never started, [`Self::not_passed`] takes the hold
    /// back.
    pub fn pass_to(&self, command: &mut std::process::Command) {
        let descriptors = [
            self.locks.root.descriptor(),
            self.locks.account.descriptor(),
        ];
        command.env(
            HELD_DESCRIPTORS,
            format!("{},{}", descriptors[0], descriptors[1]),
        );
        // SAFETY: the hook runs in the forked child before exec and calls
        // only `fcntl`, which is async-signal-safe.
        unsafe {
            command.pre_exec(move || {
                for descriptor in descriptors {
                    let flags = libc::fcntl(descriptor, libc::F_GETFD);
                    if flags < 0
                        || libc::fcntl(descriptor, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0
                    {
                        return Err(io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
        self.locks.ends_here.store(false, Ordering::Relaxed);
    }

    /// Say that the process this hold was to pass to was never started, so
    /// the hold ends here after all and leaves the root as it was.
    pub fn not_passed(&self) {
        self.locks.ends_here.store(true, Ordering::Relaxed);
    }

    /// The hold the command that started this process passed it, where it
    /// passed one: `None` where it passed none, and the root is then held
    /// afresh ([`Self::acquire`]). A hold that was passed is the root:
    /// where `root` does not name its directory, that is a refusal. The
    /// variable is cleared either way, and the descriptors are closed again
    /// on exec, so nothing this process starts inherits them.
    ///
    /// # Safety
    ///
    /// Call once, at process entry, before any other thread exists: it
    /// changes the environment, and takes as its own the descriptors the
    /// variable names, which nothing else in the process may be using.
    pub unsafe fn take_inherited(root: &Path) -> Option<Result<Self, HoldRefused>> {
        let named = std::env::var_os(HELD_DESCRIPTORS)?;
        // SAFETY: the caller keeps process entry single-threaded.
        unsafe { std::env::remove_var(HELD_DESCRIPTORS) };
        let invalid = || HoldRefused::Failed("Invalid inherited data-root hold.".into());
        let (directory, account) = named
            .to_str()
            .and_then(|s| s.split_once(','))
            .unwrap_or(("", ""));
        let directory = directory.parse::<RawFd>().ok();
        let account = account.parse::<RawFd>().ok();
        // Take each valid descriptor exactly once even when the other is
        // malformed. Returning the refusal then closes what was passed.
        let distinct = directory != account;
        let directory = directory.and_then(|fd| unsafe { inherited(fd) });
        let account = account
            .filter(|_| distinct)
            .and_then(|fd| unsafe { inherited(fd) });
        Some(match (directory, account) {
            (Some(directory), Some(account)) => Self::adopt(directory, account, root),
            _ => Err(invalid()),
        })
    }

    /// Take `directory` and `account`, opened by the process that held the
    /// root, as the hold on `root`. Refused, the hold ends here, as it does
    /// for the process it was passed to, and the root is left as it was.
    fn adopt(directory: File, account: File, root: &Path) -> Result<Self, HoldRefused> {
        let root = OpenedRoot::adopt(directory, root);
        let account = AccountLock::adopt(account, &root).map_err(|error| {
            HoldRefused::Failed(format!(
                "cannot take the hold passed on the data root {}: {error}",
                root.path().display()
            ))
        })?;
        let passed = Reserved {
            locks: Locks::of(root, account),
        };
        if !passed.locks.root.is_named_by_its_path() {
            return Err(passed.locks.root.moved());
        }
        // Held already through these descriptors where the starting command
        // held it, which locking again leaves as it is.
        passed.hold()
    }
}

/// The open file behind `descriptor`, for this process to own, closed again
/// on exec; `None` where the descriptor is not an open one.
///
/// # Safety
///
/// Nothing else in the process may own `descriptor`.
unsafe fn inherited(descriptor: RawFd) -> Option<File> {
    // SAFETY: `fcntl` on a descriptor number only queries it.
    if descriptor <= 2 || unsafe { libc::fcntl(descriptor, libc::F_GETFD) } < 0 {
        return None;
    }
    // SAFETY: the caller gives this process the descriptor to own.
    let file = unsafe { File::from_raw_fd(descriptor) };
    // SAFETY: `fcntl` on a descriptor this process owns.
    (unsafe { libc::fcntl(descriptor, libc::F_SETFD, libc::FD_CLOEXEC) } >= 0).then_some(file)
}

fn taken(path: &Path, holder: Option<u32>) -> HoldRefused {
    let holder = holder.map_or_else(String::new, |pid| format!(", as process {pid}"));
    HoldRefused::Taken(format!(
        "Another gateway is running or starting on the data root {}{holder}; stop it first, or point SWAGE_HOME at another directory.",
        path.display()
    ))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    /// A directory of the test's own, with the path of a data root in it
    /// that is not there yet.
    fn fresh() -> (tempfile::TempDir, PathBuf) {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join("root");
        (home, root)
    }

    fn entries(root: &Path) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(root)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    /// What `attempt` gives once a lock it wants, which a process let go
    /// only by closing, no longer reads as taken: the tests beside this one
    /// start processes, which share that open file for a moment.
    fn once_let_go<T>(
        mut attempt: impl FnMut() -> Result<T, HoldRefused>,
    ) -> Result<T, HoldRefused> {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            match attempt() {
                Err(HoldRefused::Taken(_)) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                settled => return settled,
            }
        }
    }

    /// A start's path: the root is held, a second start is refused, and
    /// nothing is under the root but the lock file, which goes with the
    /// last hold.
    #[test]
    fn a_held_root_refuses_this_accounts_next_start_and_ends_as_it_was() {
        let (_home, root) = fresh();

        let held = DataRootHold::acquire(&root).expect("a free root is held");
        assert!(held.holds_directory_lock());
        assert_eq!(entries(&root), [LOCK_FILE]);

        let refusal = DataRootHold::acquire(&root).expect_err("a held root is refused");
        assert!(
            matches!(&refusal, HoldRefused::Taken(reason) if reason.contains("Another gateway is running or starting")),
            "{refusal}"
        );
        assert_eq!(
            entries(&root),
            [LOCK_FILE],
            "a refused start leaves the hold"
        );

        drop(held);
        assert!(entries(&root).is_empty(), "the root is as it was");
        DataRootHold::acquire(&root).expect("a released root is held again at once");
    }

    /// A restart's path: the next hold is reserved while a gateway holds
    /// the root, and taken as that gateway lets go, with no start between.
    #[tokio::test]
    async fn a_reserved_root_passes_to_its_reserver_and_to_no_other_start() {
        let (_home, root) = fresh();

        let running = DataRootHold::acquire(&root).expect("a free root is held");
        let next = DataRootHold::reserve(&root).expect("reserved while a gateway holds the root");
        assert_eq!(
            next.holders().unwrap(),
            [std::process::id()],
            "the gateway to stop is the one on the reserved directory"
        );
        let refusal = DataRootHold::reserve(&root).expect_err("one reservation at a time");
        assert!(
            matches!(&refusal, HoldRefused::Taken(reason) if reason.contains("start or restart is under way")),
            "{refusal}"
        );

        let stopping = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            drop(running);
        });
        let held = next
            .hold_once_released(Duration::from_secs(5))
            .await
            .expect("held as the gateway lets go");
        stopping.await.unwrap();
        assert_eq!(
            entries(&root),
            [LOCK_FILE],
            "the stopped gateway left the lock file to the hold that follows"
        );

        let refusal = DataRootHold::reserve(&root)
            .expect("free to reserve once the hold is taken")
            .hold()
            .expect_err("the root is held");
        assert!(matches!(refusal, HoldRefused::Taken(_)), "{refusal}");

        drop(held);
        assert!(entries(&root).is_empty(), "the root is as it was");
    }

    /// The root is the directory that was opened: every path to it meets
    /// the one hold, and what is opened beneath the root comes from that
    /// directory after its path has come to name another.
    #[test]
    fn every_path_to_a_directory_meets_one_hold_and_the_directory_stays_the_root() {
        let home = tempfile::tempdir().unwrap();
        let above = home.path().join("above");
        std::fs::create_dir_all(above.join("root")).unwrap();
        std::fs::write(above.join("root/placed.toml"), "the operator's").unwrap();
        let linked = home.path().join("linked");
        std::os::unix::fs::symlink(&above, &linked).unwrap();

        let held = DataRootHold::acquire(&linked.join("root")).unwrap();
        assert_eq!(held.path(), above.join("root").canonicalize().unwrap());
        assert!(held.names_held_directory());
        let refusal = DataRootHold::acquire(&above.join("root"))
            .expect_err("the same directory by another path");
        assert!(matches!(refusal, HoldRefused::Taken(_)), "{refusal}");

        // A directory above the root is renamed and another made in its
        // place, with a file of the same name.
        std::fs::rename(&above, home.path().join("moved")).unwrap();
        std::fs::create_dir_all(above.join("root")).unwrap();
        std::fs::write(above.join("root/placed.toml"), "a command's").unwrap();

        assert!(!held.names_held_directory());
        let mut text = String::new();
        io::Read::read_to_string(&mut held.open_entry("placed.toml").unwrap(), &mut text).unwrap();
        assert_eq!(text, "the operator's");
        for name in ["", ".", "..", "../outside.toml", "a/b"] {
            let refused = held.open_entry(name).expect_err("not an entry's name");
            assert_eq!(refused.kind(), io::ErrorKind::InvalidInput, "{name}");
        }
    }

    /// A process passed the hold keeps the root held once the passing
    /// process lets go of its own handles, and the lock file is that
    /// process's to end.
    #[test]
    fn a_passed_hold_outlives_the_passer() {
        let (_home, root) = fresh();
        let held = DataRootHold::acquire(&root).unwrap();
        let mut command = std::process::Command::new("/bin/sleep");
        command.arg("30");
        held.pass_to(&mut command);
        let mut child = command.spawn().unwrap();
        drop(held);

        assert_eq!(entries(&root), [LOCK_FILE], "the passer removes nothing");
        assert!(
            DataRootHold::acquire(&root).is_err(),
            "the child holds the root"
        );

        // The child is killed, so it leaves the lock file behind unlocked,
        // for the next hold to use and remove.
        child.kill().unwrap();
        child.wait().unwrap();
        let next =
            once_let_go(|| DataRootHold::acquire(&root)).expect("released when the child exits");
        drop(next);
        assert!(entries(&root).is_empty(), "the root is as it was");
    }

    /// The receiving side of a passed hold: the descriptors are the hold
    /// where the path names their directory. A path that names another
    /// directory is refused, with that directory not taken in its place and
    /// the passed hold ended.
    #[test]
    fn a_passed_hold_is_refused_where_the_path_names_another_directory() {
        let (home, root) = fresh();
        let other = home.path().join("other");
        std::fs::create_dir(&other).unwrap();
        // The descriptors as the started process has them: the same open
        // files as the passer's.
        let pass = |held: &DataRootHold| {
            held.pass_to(&mut std::process::Command::new("/bin/true"));
            let inherited = |descriptor: RawFd| {
                // SAFETY: the descriptor is open for as long as `held`
                // lives, and is only borrowed to be duplicated.
                let borrowed = unsafe { std::os::fd::BorrowedFd::borrow_raw(descriptor) };
                File::from(borrowed.try_clone_to_owned().unwrap())
            };
            (
                inherited(held.locks.root.descriptor()),
                inherited(held.locks.account.descriptor()),
            )
        };

        let held = DataRootHold::acquire(&root).unwrap();
        let (directory, account) = pass(&held);
        let refused = DataRootHold::adopt(directory, account, &other)
            .expect_err("the path names another directory");
        assert!(matches!(refused, HoldRefused::Moved(_)), "{refused}");
        DataRootHold::acquire(&other).expect("the other directory was not taken");
        drop(held);
        assert!(
            entries(&root).is_empty(),
            "the refused process ended the hold it was passed"
        );

        let held = DataRootHold::acquire(&root).unwrap();
        let (directory, account) = pass(&held);
        let adopted = DataRootHold::adopt(directory, account, &root).expect("the path names it");
        assert_eq!(adopted.path(), held.path());
        drop(held);
        assert!(
            DataRootHold::acquire(&root).is_err(),
            "the process passed the hold has the root"
        );
        drop(adopted);
        assert!(entries(&root).is_empty(), "the root is as it was");
    }

    /// A gateway that holds a root by the directory's lock alone, as
    /// release 0.0.3 does, and a hold of this build keep each other out.
    #[test]
    fn a_gateway_that_locks_the_directory_alone_and_this_hold_keep_each_other_out() {
        let (_home, root) = fresh();
        std::fs::create_dir(&root).unwrap();
        let lock_directory_alone = || {
            let directory = File::open(&root).unwrap();
            directory.try_lock().map(|()| directory)
        };

        let theirs = lock_directory_alone().expect("such a gateway holds a free root");
        let refusal = DataRootHold::acquire(&root).expect_err("held by a gateway of this account");
        assert!(
            matches!(&refusal, HoldRefused::Taken(reason) if reason.contains(&format!("as process {}", std::process::id()))),
            "{refusal}"
        );
        assert!(entries(&root).is_empty(), "the root is as it was");

        drop(theirs);
        let held = once_let_go(|| DataRootHold::acquire(&root)).expect("held once it stops");
        assert!(held.holds_directory_lock());
        assert!(
            lock_directory_alone().is_err(),
            "a start of such a build is kept out"
        );
    }

    /// Another account that locks a root it can read refuses the owner
    /// nothing: the owner holds the root, this account's next start is
    /// still refused, and the lock that decides is one the other account
    /// cannot open.
    #[test]
    fn another_account_with_the_directorys_lock_refuses_the_owner_nothing() {
        let (home, root) = fresh();
        second_account::open_to_other_accounts(home.path());
        std::fs::create_dir(&root).unwrap();
        second_account::open_to_other_accounts(&root);
        let Some(theirs) = second_account::lock_directory(&root) else {
            return;
        };

        let held = DataRootHold::acquire(&root).expect("the owner holds its root");
        assert!(!held.holds_directory_lock(), "the other account has it");
        let refusal = DataRootHold::acquire(&root).expect_err("held by this account");
        assert!(matches!(refusal, HoldRefused::Taken(_)), "{refusal}");
        let locked_by_them = second_account::command("flock")
            .arg("--nonblock")
            .arg(root.join(LOCK_FILE))
            .arg("true")
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(
            !locked_by_them.success(),
            "the lock file is closed to the other account"
        );

        drop(held);
        drop(theirs);
        let held = DataRootHold::acquire(&root).expect("held again");
        assert!(held.holds_directory_lock(), "free once the other lets go");
    }
}
