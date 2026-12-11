//! A second account on the machine, for a test of what another account can
//! do to a data root: take the lock on a directory it can read, and fail to
//! open a file it cannot.
//!
//! The account is one of those the machine sets aside for this account's
//! user namespaces (`/etc/subuid`): the kernel checks its access to files as
//! it does any other account's, and it is not this one. A machine that sets
//! none aside, or forbids such namespaces, has no second account to give,
//! and a test that needs one is skipped there, saying so; with
//! `SWAGE_SECOND_ACCOUNT_TESTS=required` in the environment it fails
//! instead.
//!
//! The second account reaches only what every account can, so the
//! directory a test hands it, and each directory above that, must let
//! others in ([`open_to_other_accounts`] for the test's own).

use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};

/// Says whether a machine without a second account fails the test.
const REQUIRED_ENV: &str = "SWAGE_SECOND_ACCOUNT_TESTS";

/// A command that runs `program` as the second account.
pub fn command(program: &str) -> Command {
    let mut command = Command::new("unshare");
    command
        .args(["--user", "--map-auto", "--map-root-user"])
        .args(["--setuid", "65534", "--setgid", "65534", "--"])
        .arg(program);
    command
}

/// Let other accounts read and enter `directory`, as a data root made with
/// an open mode lets them.
pub fn open_to_other_accounts(directory: &Path) {
    std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o755))
        .expect("open the directory to other accounts");
}

/// The lock on a directory, held by a process of the second account until
/// this is dropped.
#[derive(Debug)]
pub struct DirectoryLock {
    locker: Child,
}

/// Have the second account take the lock on `directory`, as any account
/// that can read a directory can. `None` where this machine has no second
/// account or the account cannot reach `directory`, which is said on
/// standard error.
pub fn lock_directory(directory: &Path) -> Option<DirectoryLock> {
    let started = command("flock")
        .arg("--nonblock")
        .arg(directory)
        // Says it has the lock, then keeps it until its input closes.
        .args(["sh", "-c", "echo held; exec cat"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn();
    let mut held = String::new();
    let locker = started.ok().and_then(|mut locker| {
        let said = locker.stdout.take()?;
        let _ = BufReader::new(said).read_line(&mut held);
        Some(locker)
    });
    match locker {
        Some(locker) if held.trim() == "held" => Some(DirectoryLock { locker }),
        locker => {
            if let Some(mut locker) = locker {
                let _ = locker.kill();
                let _ = locker.wait();
            }
            assert!(
                std::env::var(REQUIRED_ENV).as_deref() != Ok("required"),
                "{REQUIRED_ENV}=required but a second account could not lock {}",
                directory.display()
            );
            eprintln!(
                "skipping: no second account on this machine could lock {}",
                directory.display()
            );
            None
        }
    }
}

impl Drop for DirectoryLock {
    /// Ends the locker by closing its input and waits for it, so the lock
    /// is free once this returns. Killing it would leave the process it
    /// started holding the lock a while longer.
    fn drop(&mut self) {
        drop(self.locker.stdin.take());
        let _ = self.locker.wait();
    }
}
