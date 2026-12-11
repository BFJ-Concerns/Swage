//! A gateway's launch on a data root: who holds the root, what the launch
//! is doing, and the one point past which it cannot be given up.
//!
//! Several processes have a part in one start. A command a person ran takes
//! the root and starts a gateway process, or a service starts one; and a
//! `stop`, a `restart` or a second `start` may arrive while it is under
//! way. Runtime metadata names a gateway only once it serves. What these
//! processes share before that, and the order a launch keeps, is here.
//!
//! # The record
//!
//! The gateway process keeps a [`LaunchRecord`] from the moment it holds
//! the root, taken itself or passed to it, and before it first reads the
//! store ([`Launch::begin`]), until it has stopped. The record names the
//! process, says what the launch is doing ([`Phase`]) and which side of its
//! commit it is on ([`Boundary`]). It is kept outside the root
//! ([`directory`]), so a launch that is refused has written nothing there.
//!
//! A command that starts a gateway keeps no record: it holds the root only
//! to pass it on, and knows the launch it started as the record whose
//! process is the one it spawned. So the gateway process, and never the
//! command, reads the store and carries it, whoever started it.
//!
//! Whether a root is in use is asked of its hold, and never of the record
//! or of runtime metadata: a root that cannot be reserved and held
//! has a start or a gateway on it. The record then says which process that is and what it is doing, before runtime metadata
//! does: a launch that is checking or carrying has a record and nothing
//! else. A root that is held with no record where the command looks is in
//! use all the same, by a gateway that keeps its record under another
//! runtime directory or is of a release that kept none; the command finds
//! that gateway by its runtime metadata, or says that the root is in use
//! and by nothing it can name, and never that no gateway is running.
//!
//! The record is read only by this binary's own commands, on the machine
//! the gateway runs on, so it is defined here and is no part of the wire
//! contract.
//!
//! A wait for a launch to serve reads the record and not the clock alone:
//! time the launch spends in [`Phase::Carrying`] is not counted against it,
//! [`Phase::Failed`] ends the wait with the launch's own reason, and a
//! record whose process is gone ends it too.
//!
//! # The commit
//!
//! A launch has one commit, [`Launch::commit`], and keeps this order about
//! it:
//!
//! 1. **Before.** Hold the root and begin the record. Read the store and
//!    prepare it without changing it (`SqliteStorage::prepare`), then check
//!    everything else that can refuse the start: the configuration loads,
//!    the address binds. The hold uses an account-private lock file. A
//!    release's rebuilt store is prepared in separate files that go when
//!    preparation is dropped. What a
//!    detached launch prints goes to [`output_file`], outside the root, and
//!    a refusal is given to the record ([`Launch::refuse`]); the starting
//!    command reads both back to the person. Stale runtime metadata is left
//!    where it lies.
//! 2. **The commit.** The prepared store becomes this build's and the
//!    record says so. A stop that arrived first is honoured here: the
//!    commit is refused and the launch ends before it.
//! 3. **After.** Open the store, then everything that writes under the
//!    root or takes up the work the store holds: the log under the root,
//!    which takes what the launch printed so far and its output from here
//!    on, the managed key, the shipped skills and plugins, recovery, the
//!    queues.
//!    Runtime metadata is written once the gateway serves, replacing any
//!    that was stale, and the record then says [`Phase::Ready`].
//!
//! Who cleans up follows from the side:
//!
//! - **Before the commit there is nothing to clean up.** The launch may be
//!   ended in any way: refused, stopped, killed, or abandoned by a command
//!   whose wait ran out. The root is as it was. A prepared store that is
//!   dropped removes what it built, and what a killed process left beside
//!   the store is removed by the next start.
//! - **After the commit the launch is a gateway, and only it can end
//!   itself in order.** The store stays this build's whatever follows. A
//!   stop, or a command whose wait ran out, asks the process to stop and
//!   waits for it; the process settles what it took up, as a serving
//!   gateway does at shutdown, and ends its record ([`Admitted::fail`],
//!   [`Admitted::stopped`]). So the stop signal reaches the launch's
//!   cancellation from before the commit, and not from when it serves.
//!
//! What a command says of a launch that did not serve rests on the
//! record's [`Boundary`]: before it, that the root is as it was; after it,
//! that the store is this build's now, and from which release it was
//! carried; and for a process killed as it committed, that the next start
//! reads which.
//!
//! # The next gateway
//!
//! How a restart settles which process holds the root next, and which root
//! a service's next gateway opens, before the running gateway is stopped:
//! see [`DataRootHold`](crate::data_root_hold::DataRootHold) and the gateway CLI.

mod record;

use std::io;
use std::path::{Path, PathBuf};

use swage_core::StorageError;
use swage_storage::{CommittedStore, PreparedStore};
use tokio_util::sync::CancellationToken;

pub(crate) use record::make_private as make_launch_directory;
pub use record::{
    Boundary, LaunchRecord, Observed, Phase, ProcessIdentity, directory, directory_in, output_file,
};

/// A launch before its commit, kept by the gateway process that holds the
/// root. It ends in [`Launch::commit`] or [`Launch::refuse`]; one that is
/// dropped, or whose process dies, leaves its record as it stood, which a
/// reader finds to be of a process that is gone once it is.
#[derive(Debug)]
pub struct Launch {
    directory: PathBuf,
    record: LaunchRecord,
    stop: CancellationToken,
}

/// A launch past its commit: a gateway taking up its work, then serving.
#[derive(Debug)]
pub struct Admitted {
    directory: PathBuf,
    record: LaunchRecord,
}

/// Why a launch did not commit. It ended before its commit, and the root is
/// as it was.
#[derive(Debug)]
pub enum CommitRefused {
    /// The launch was asked to stop first.
    Stopped,
    /// The store could not be made this build's, and is as it was.
    Store(StorageError),
    /// The record could not say the commit had begun.
    Record(io::Error),
}

impl Launch {
    /// Begin the record of this process's launch on the data root `root`,
    /// in the root's launch directory `directory` ([`directory`]). The
    /// process holds the root already and has not yet read the store.
    ///
    /// `stop` is cancelled when the process is asked to stop, by a signal
    /// or otherwise, from now until it exits.
    pub fn begin(directory: &Path, root: &Path, stop: CancellationToken) -> io::Result<Self> {
        record::make_private(directory)?;
        let launch = Self {
            directory: directory.to_path_buf(),
            record: LaunchRecord {
                process: ProcessIdentity::current()?,
                root: root.to_path_buf(),
                began_at: chrono::Utc::now(),
                invocation: std::env::var("INVOCATION_ID").ok(),
                phase: Phase::Checking,
                boundary: Boundary::Before,
            },
            stop,
        };
        launch.record.write(&launch.directory)?;
        Ok(launch)
    }

    pub(crate) fn reading_store(&mut self) {
        self.set_phase(Phase::ReadingStore);
    }

    pub(crate) fn checking(&mut self) {
        self.set_phase(Phase::Checking);
    }

    fn set_phase(&mut self, phase: Phase) {
        self.record.phase = phase;
        if let Err(error) = self.record.write(&self.directory) {
            tracing::warn!(%error, "the launch record could not be brought up to date");
        }
    }

    /// Say that the store of release `from` is being rebuilt, as the
    /// preparing of the store says it is about to be
    /// (`SqliteStorage::prepare`). A record that cannot be written is left
    /// saying the launch is checking, and said so in the log.
    pub fn carrying(&mut self, from: &str) {
        self.set_phase(Phase::Carrying {
            from: from.to_owned(),
        });
    }

    /// End the launch before its commit, for `reason`, which the command
    /// that started it shows the person. The root is as it was. A record
    /// that cannot be written is left as it stood, of a process about to be
    /// gone.
    pub fn refuse(mut self, reason: impl Into<String>) {
        self.record.phase = Phase::Failed {
            reason: reason.into(),
        };
        if let Err(error) = self.record.write(&self.directory) {
            tracing::warn!(%error, "the launch record could not take the refusal");
        }
    }

    /// The commit: make `prepared` this build's store for good, and the
    /// launch a gateway.
    ///
    /// Refused, the launch ends here, before its commit: `prepared` is
    /// given up, the root is as it was, and the record takes what `reason`
    /// makes of the refusal for the person who started the launch.
    pub fn commit(
        mut self,
        prepared: PreparedStore,
        reason: impl FnOnce(&CommitRefused) -> String,
    ) -> Result<(Admitted, CommittedStore), CommitRefused> {
        let refused = if self.stop.is_cancelled() {
            drop(prepared);
            CommitRefused::Stopped
        } else {
            self.record.boundary = Boundary::Crossing;
            match self.record.write(&self.directory) {
                Err(error) => {
                    drop(prepared);
                    CommitRefused::Record(error)
                }
                Ok(()) => match prepared.commit() {
                    Err(error) => CommitRefused::Store(error),
                    Ok(committed) => {
                        let mut admitted = Admitted {
                            directory: self.directory,
                            record: self.record,
                        };
                        admitted.record.boundary = Boundary::After {
                            carried_from: committed.carried_from().map(str::to_owned),
                        };
                        admitted.record.phase = Phase::Admitting;
                        admitted.write();
                        return Ok((admitted, committed));
                    }
                },
            }
        };
        self.record.boundary = Boundary::Before;
        self.refuse(reason(&refused));
        Err(refused)
    }
}

impl Admitted {
    /// Say that the gateway serves at `address`.
    pub fn ready(&mut self, address: &str) {
        self.record.phase = Phase::Ready {
            address: address.to_owned(),
        };
        self.write();
    }

    /// End a launch that will not serve, for `reason`, once it has settled
    /// what it took up. The store stays this build's.
    pub fn fail(mut self, reason: impl Into<String>) {
        self.record.phase = Phase::Failed {
            reason: reason.into(),
        };
        self.write();
    }

    /// Remove the record of a gateway that has stopped in order, once
    /// nothing of it writes under the root and before it lets the root go.
    pub fn stopped(self) {
        if let Err(error) = LaunchRecord::remove(&self.directory) {
            tracing::warn!(%error, "the launch record could not be removed");
        }
    }

    /// Past the commit nothing turns on the record being written: one that
    /// cannot be is left a step behind, and said so in the log.
    fn write(&self) {
        if let Err(error) = self.record.write(&self.directory) {
            tracing::warn!(%error, "the launch record could not be brought up to date");
        }
    }
}

#[cfg(test)]
mod tests {
    use swage_storage::SqliteStorage;

    use super::*;

    /// A fresh data root and runtime directory, with the root's store path.
    struct Machine {
        _home: tempfile::TempDir,
        runtime: tempfile::TempDir,
        root: PathBuf,
    }

    impl Machine {
        fn new() -> Self {
            let home = tempfile::tempdir().unwrap();
            Self {
                root: home.path().join("root"),
                runtime: tempfile::tempdir().unwrap(),
                _home: home,
            }
        }

        fn directory(&self) -> PathBuf {
            directory_in(Some(self.runtime.path()), &self.root).unwrap()
        }

        /// What a command watching the root reads of the launch on it.
        fn observed(&self) -> Option<Observed> {
            LaunchRecord::observe(&self.directory()).unwrap()
        }

        fn filenames_under_root(&self) -> Vec<std::ffi::OsString> {
            std::fs::read_dir(&self.root)
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect()
        }
    }

    /// One launch from the hold to the stop, in the order a start keeps,
    /// with what a command watching the root reads at each step.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_launch_changes_the_root_only_from_its_commit_on() {
        let machine = Machine::new();
        let stop = CancellationToken::new();

        // The start reserves the root, holds it, and begins its record
        // before it reads the store.
        let reserved = crate::data_root_hold::DataRootHold::reserve(&machine.root).unwrap();
        let directory = machine.directory();
        let hold = reserved.hold().unwrap();
        let mut launch = Launch::begin(&directory, &machine.root, stop).unwrap();
        let seen = machine.observed().expect("the launch is recorded");
        assert!(seen.running);
        assert_eq!(seen.record.process.pid, std::process::id());
        assert_eq!(seen.record.phase, Phase::Checking);

        // The store is prepared, and with it everything else that can
        // refuse the start is checked here: the configuration, the bind.
        let prepared =
            SqliteStorage::prepare(&machine.root.join("swage.db"), |from| launch.carrying(from))
                .unwrap();
        assert_eq!(
            machine.filenames_under_root(),
            [crate::data_root_hold::LOCK_FILE]
        );
        assert_eq!(
            machine.observed().unwrap().record.boundary,
            Boundary::Before
        );

        // The commit, and only then the opening and all that writes.
        let (mut admitted, committed) = launch
            .commit(prepared, |refused| format!("{refused:?}"))
            .expect("nothing refuses the commit");
        let seen = machine.observed().unwrap().record;
        assert_eq!(seen.phase, Phase::Admitting);
        assert_eq!(seen.boundary, Boundary::After { carried_from: None });
        let storage = committed.open().unwrap();

        admitted.ready("http://127.0.0.1:3000");
        assert_eq!(
            machine.observed().unwrap().record.phase,
            Phase::Ready {
                address: "http://127.0.0.1:3000".to_owned()
            }
        );

        // The stop: the store is closed, the record removed, the root let
        // go, in that order.
        drop(storage);
        admitted.stopped();
        drop(hold);
        assert_eq!(machine.observed(), None);
    }

    /// A launch asked to stop before its commit is refused the commit, and
    /// leaves the root as it was with its reason in the record.
    #[test]
    fn a_launch_stopped_before_its_commit_leaves_the_root_as_it_was() {
        let machine = Machine::new();
        let stop = CancellationToken::new();
        let reserved = crate::data_root_hold::DataRootHold::reserve(&machine.root).unwrap();
        let directory = machine.directory();
        let hold = reserved.hold().unwrap();
        let mut launch = Launch::begin(&directory, &machine.root, stop.clone()).unwrap();
        let prepared =
            SqliteStorage::prepare(&machine.root.join("swage.db"), |from| launch.carrying(from))
                .unwrap();

        stop.cancel();
        let refused = launch
            .commit(prepared, |refused| match refused {
                CommitRefused::Stopped => {
                    "The start was stopped before it changed the data root.".to_owned()
                }
                other => format!("{other:?}"),
            })
            .expect_err("a stopped launch does not commit");
        assert!(matches!(refused, CommitRefused::Stopped), "{refused:?}");

        drop(hold);
        assert!(machine.filenames_under_root().is_empty());
        let seen = machine.observed().unwrap().record;
        assert_eq!(seen.boundary, Boundary::Before);
        assert_eq!(
            seen.phase,
            Phase::Failed {
                reason: "The start was stopped before it changed the data root.".to_owned()
            }
        );
    }
}
