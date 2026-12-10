//! Who holds a data root next: settled before the gateway that holds it now
//! is stopped.
//!
//! The hold on a root ([`DataRootLock`]) has one holder, the running
//! gateway, and is free from the moment that gateway stops. A restart that
//! stopped the gateway and then took the hold would leave the root to any
//! start that ran in between. So the next hold is reserved first:
//!
//! - **Every command that takes the hold reserves it first**
//!   ([`Succession::reserve`]), and takes it through the reservation. One
//!   reservation stands on a root at a time, whether or not a gateway holds
//!   the root, and it ends when its hold is taken or it is dropped.
//! - **A start** reserves and takes the hold at once ([`Succession::hold`]):
//!   refused the reservation, another start or a restart is under way;
//!   refused the hold, a gateway is running.
//! - **A restart that starts the next gateway itself** reserves while the
//!   running gateway still holds the root, checks the store the next
//!   gateway will open, and only then stops the running one. It takes the
//!   hold as that gateway lets go ([`Succession::hold_once_released`]), and
//!   no start can come between, since none can reserve.
//! - **A gateway process started with no hold passed to it**, as a service
//!   starts one, is a start: it reserves and takes the hold itself.
//!
//! The reservation, like the hold, is kept by every build that knows of it
//! and by no other: a start of release 0.0.3, which takes the hold alone,
//! is not kept out by a reservation.
//!
//! Both are locks a forked child shares until it execs, so one just let go
//! by a process that starts others can read as taken a moment longer.
//! Whatever follows a release waits for it, as
//! [`Succession::hold_once_released`] does, and never tries once.
//!
//! # A restart through a service
//!
//! A command that restarts a service starts nothing and passes nothing on:
//! the service starts the next gateway, in the environment the service
//! manager gives it. That environment decides the root the next gateway
//! opens, and the running gateway's own does not, since the unit may have
//! been changed since it started. So such a restart reads the environment
//! the manager holds for the unit's next start (what the manager gives
//! every service, the unit's own settings and files over it, and the
//! unit's working directory for a path that is relative), resolves the
//! root from it by the rule a gateway applies to its own environment
//! (`cli::recovery`), and checks that root's store before it asks for the
//! restart. Where that environment cannot be read whole, the restart is
//! refused with the gateway left running: what it cannot check it does not
//! stop.
//!
//! It reserves nothing, since the service and not the command takes the
//! hold; the gateway the service starts reserves for itself. The command
//! knows that gateway by its launch record: the one in the checked root's
//! launch directory, under the runtime directory that same environment
//! names ([`super::directory_in`]), whose process is not the one that was
//! restarted.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::data_root_lock::{DataRootLock, HoldRefused};

/// The reservation of the next hold on a data root, ended when its hold is
/// taken or it is dropped. See the module documentation.
#[derive(Debug)]
pub struct Succession {
    root: PathBuf,
    directory: PathBuf,
    // Kept for its lock alone, which closing it releases.
    _reserved: File,
}

impl Succession {
    /// Reserve the next hold on the data root at `root`, which is created,
    /// private to the account, where there is none yet; or refuse with what
    /// has it reserved.
    pub fn reserve(root: &Path) -> Result<Self, HoldRefused> {
        Self::reserve_with(root, super::directory)
    }

    /// [`Succession::reserve`], for a root whose launch directory is under
    /// the runtime directory `runtime_dir` ([`super::directory_in`]).
    pub fn reserve_in(runtime_dir: Option<&Path>, root: &Path) -> Result<Self, HoldRefused> {
        Self::reserve_with(root, |root| super::directory_in(runtime_dir, root))
    }

    fn reserve_with(
        root: &Path,
        directory: impl FnOnce(&Path) -> std::io::Result<PathBuf>,
    ) -> Result<Self, HoldRefused> {
        swage_config::discovery::create_private_dir_all(root).map_err(|error| {
            HoldRefused::Failed(format!(
                "cannot create the data root {}: {error}",
                root.display()
            ))
        })?;
        let failed = |error: std::io::Error| {
            HoldRefused::Failed(format!(
                "cannot reserve the data root {}: {error}",
                root.display()
            ))
        };
        let directory = directory(root).map_err(failed)?;
        super::record::make_private(&directory).map_err(failed)?;
        // The reservation uses the account's common runtime location.
        // A command with another XDG_RUNTIME_DIR still reserves this root
        // before attempting its hold.
        let reservation_directory = super::directory_in(None, root).map_err(failed)?;
        super::record::make_private(&reservation_directory).map_err(failed)?;
        let reserved = File::open(reservation_directory).map_err(failed)?;
        match reserved.try_lock() {
            Ok(()) => Ok(Self {
                root: root.to_path_buf(),
                directory,
                _reserved: reserved,
            }),
            Err(std::fs::TryLockError::WouldBlock) => Err(HoldRefused::Taken(format!(
                "Another start or restart is under way on the data root {}; wait for it to finish, or stop it with `swage gateway stop`.",
                root.display()
            ))),
            Err(std::fs::TryLockError::Error(error)) => Err(failed(error)),
        }
    }

    /// The root's launch directory, where the gateway that is started keeps
    /// its record.
    pub fn directory(&self) -> &Path {
        &self.directory
    }

    /// Take the hold now, or refuse with what holds the root.
    pub fn hold(self) -> Result<DataRootLock, HoldRefused> {
        DataRootLock::acquire(&self.root)
    }

    /// Take the hold as the gateway that has it lets go, which it has been
    /// asked to: waited for up to `within`, and then refused as
    /// [`Succession::hold`] refuses it. No start takes the root meanwhile.
    pub async fn hold_once_released(self, within: Duration) -> Result<DataRootLock, HoldRefused> {
        let deadline = tokio::time::Instant::now() + within;
        loop {
            match DataRootLock::acquire(&self.root) {
                Err(HoldRefused::Taken(_)) if tokio::time::Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                held => return held,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What `attempt` gives once the lock it wants, which was just let go,
    /// no longer reads as taken: the tests beside this one start processes.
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

    /// A restart's path: the next hold is reserved while a gateway holds
    /// the root, and taken as that gateway lets go, with no start between.
    #[tokio::test]
    async fn a_reserved_root_passes_to_its_reserver_and_to_no_other_start() {
        let home = tempfile::tempdir().unwrap();
        let runtime = tempfile::tempdir().unwrap();
        let root = home.path().join("root");
        let reserve = || Succession::reserve_in(Some(runtime.path()), &root);

        let running = reserve().unwrap().hold().expect("a free root is held");
        let next = once_let_go(reserve).expect("reserved while a gateway holds the root");
        let refusal = reserve().expect_err("one reservation at a time");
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

        let refusal = once_let_go(reserve)
            .expect("free to reserve once the hold is taken")
            .hold()
            .expect_err("the root is held");
        assert!(matches!(refusal, HoldRefused::Taken(_)), "{refusal}");
        assert!(
            std::fs::read_dir(&root).unwrap().next().is_none(),
            "nothing is written under the root"
        );
        drop(held);
    }
}
