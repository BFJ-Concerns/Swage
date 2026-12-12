//! Opening a store in two halves, for a caller with more to settle than the
//! store before anything under its data root may change.
//!
//! [`SqliteStorage::open`] reads where a store stands, brings it to this
//! build's form and opens it in one call. A gateway start has other things
//! that can refuse it: its configuration, the address it binds. So the
//! opening is offered as the steps `open` itself takes:
//!
//! 1. [`SqliteStorage::prepare`] reads where the store stands, and rebuilds
//!    one a carried release made in this build's form, in files beside it,
//!    telling its caller first, since the rebuilding takes as long as the
//!    store is large. The store is not written. A store this build will
//!    not open is refused here, as `open` refuses it.
//! 2. [`PreparedStore::commit`] makes the store this build's: a rebuilt
//!    store replaces its release's, and a store there was none of is
//!    created. This is the one step that cannot be taken back.
//! 3. [`CommittedStore::open`] opens it for use.
//!
//! A [`PreparedStore`] that is dropped gives the preparation up: what was
//! built beside the store is removed, and the store and every file the
//! release kept beside it are as they were. Where the process is killed
//! instead, what was built is left beside the store, and the next
//! preparation or commit removes it. So whoever holds a `PreparedStore`
//! decides, by committing or dropping it, and has nothing to clean up
//! either way.
//!
//! The caller holds the store's data root from before `prepare` until it has
//! dropped what `open` returns, as for [`SqliteStorage::open`].

use std::path::{Path, PathBuf};

use rusqlite::Connection;
use swage_core::StorageError;

use super::release_steps::{self, DataRoot, NoDataRoot, Release};
use super::standing::{self, Standing};
use super::{SqliteStorage, carry, schema};

/// A store read, and rebuilt where a carried release made it, with nothing
/// of it changed yet. See the module documentation.
pub struct PreparedStore {
    path: PathBuf,
    owed: Owed,
}

/// What the commit of a prepared store has to do.
enum Owed {
    /// No schema exists yet. Commit builds this build's schema.
    Creation,
    /// The store is this build's already.
    Nothing,
    /// A carried release made the store: what was built takes its place.
    Switch(Box<carry::Built<'static>>),
}

/// A store that is this build's for good, not yet open.
#[derive(Debug)]
pub struct CommittedStore {
    path: PathBuf,
    carried_from: Option<&'static str>,
}

impl SqliteStorage {
    /// Read the store at `path` and prepare it for this build without
    /// changing it: the first half of [`SqliteStorage::open`].
    ///
    /// Where a carried release made the store, `before_rebuilding` is
    /// called with that release once the store is read and before it is
    /// rebuilt.
    pub fn prepare(
        path: &Path,
        before_rebuilding: impl FnOnce(&'static str),
    ) -> Result<PreparedStore, StorageError> {
        Self::prepare_in_data_root(path, &NoDataRoot, before_rebuilding)
    }

    /// Prepare using the configuration and other files left by the previous release.
    pub fn prepare_in_data_root(
        path: &Path,
        data_root: &dyn DataRoot,
        before_rebuilding: impl FnOnce(&'static str),
    ) -> Result<PreparedStore, StorageError> {
        PreparedStore::among(path, release_steps::CARRIED, data_root, before_rebuilding)
    }
}

impl PreparedStore {
    /// [`SqliteStorage::prepare`], carrying forward from the releases
    /// `carried`.
    pub(super) fn among(
        path: &Path,
        carried: &'static [Release],
        data_root: &dyn DataRoot,
        before_rebuilding: impl FnOnce(&'static str),
    ) -> Result<Self, StorageError> {
        let owed = match standing::read(path, carried)? {
            Standing::Empty => Owed::Creation,
            Standing::Current => Owed::Nothing,
            Standing::ReleaseSchema(release) => {
                before_rebuilding(carried[release].version);
                Owed::Switch(Box::new(carry::Built::forward(
                    path, carried, release, data_root,
                )?))
            }
        };
        Ok(Self {
            path: path.to_path_buf(),
            owed,
        })
    }

    /// The release whose store this is, where committing carries it
    /// forward.
    pub fn carrying_from(&self) -> Option<&'static str> {
        match &self.owed {
            Owed::Switch(built) => Some(built.release()),
            Owed::Creation | Owed::Nothing => None,
        }
    }

    /// Make the store this build's. Once this returns `Ok` the store is
    /// permanent: a release's store has been replaced by its rebuilt form,
    /// and nothing puts it back. Where this fails the store is as it was
    /// before the preparation.
    pub fn commit(self) -> Result<CommittedStore, StorageError> {
        let carried_from = self.carrying_from();
        match self.owed {
            Owed::Switch(built) => built.switch()?,
            Owed::Creation | Owed::Nothing => {
                // What a carry cut off left is no use, and would read as a
                // carry under way.
                carry::discard_transient(&self.path).map_err(|carry::Failure(reason)| {
                    StorageError::ConnectionFailed(format!(
                        "an earlier carry's files beside the store could not be removed: {reason}"
                    ))
                })?;
                if matches!(self.owed, Owed::Creation) {
                    initialise_empty_store(&self.path)?;
                }
            }
        }
        Ok(CommittedStore {
            path: self.path,
            carried_from,
        })
    }
}

/// Publish a new database only after its schema transaction commits. An
/// existing empty database keeps its inode and permissions.
fn initialise_empty_store(path: &Path) -> Result<(), StorageError> {
    use rusqlite::OpenFlags;
    match Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE) {
        Ok(conn) => return schema::ensure_schema(&conn),
        Err(error) if path.try_exists().unwrap_or(true) => {
            return Err(StorageError::ConnectionFailed(error.to_string()));
        }
        Err(_) => {}
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let staged = tempfile::NamedTempFile::new_in(parent)
        .map_err(|error| StorageError::ConnectionFailed(error.to_string()))?;
    let conn = Connection::open(staged.path())
        .map_err(|error| StorageError::ConnectionFailed(error.to_string()))?;
    schema::ensure_schema(&conn)?;
    drop(conn);
    staged
        .persist_noclobber(path)
        .map_err(|error| StorageError::ConnectionFailed(error.to_string()))?;
    Ok(())
}

impl CommittedStore {
    /// The release the store was carried forward from, where it was.
    pub fn carried_from(&self) -> Option<&'static str> {
        self.carried_from
    }

    /// Open the store for use. A failure here is of a store that is this
    /// build's already, and the next opening finds it so.
    pub fn open(self) -> Result<SqliteStorage, StorageError> {
        let conn = Connection::open(&self.path)
            .map_err(|e| StorageError::ConnectionFailed(e.to_string()))?;
        SqliteStorage::configure_and_open(conn)
    }
}

#[cfg(test)]
mod tests {
    use rusqlite::Connection;

    use super::super::release_steps::{LeftBehind, Step};
    use super::*;

    // A release whose form is this build's but for one table, as a store a
    // schema change would meet.
    const RELEASE: &[Release] = &[Release {
        version: "0.0.9-test",
        definitions: concat!(
            include_str!("schema.sql"),
            "CREATE TABLE retired_notes (id TEXT NOT NULL PRIMARY KEY);"
        ),
        step: &Step {
            left_behind: &[LeftBehind {
                what: "retired_notes",
                because: "no longer kept",
            }],
            ..Step::BY_NAME
        },
    }];

    /// A data root holding a store the test release made, with one row.
    fn release_root() -> (tempfile::TempDir, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("swage.db");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(RELEASE[0].definitions).unwrap();
        conn.execute_batch("INSERT INTO retired_notes VALUES ('kept');")
            .unwrap();
        drop(conn);
        (root, path)
    }

    /// Every file under `root`, with its bytes.
    fn files(root: &Path) -> Vec<(std::ffi::OsString, Vec<u8>)> {
        let mut files: Vec<_> = std::fs::read_dir(root)
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                (entry.file_name(), std::fs::read(entry.path()).unwrap())
            })
            .collect();
        files.sort();
        files
    }

    /// The path a start takes that is refused after its store was prepared:
    /// the release's store was rebuilt, never switched in, and given up.
    #[test]
    fn a_prepared_store_given_up_leaves_the_root_as_it_was() {
        let (root, path) = release_root();
        let before = files(root.path());

        let mut told = None;
        let prepared =
            PreparedStore::among(&path, RELEASE, &NoDataRoot, |release| told = Some(release))
                .expect("the store is prepared");
        assert_eq!(told, Some("0.0.9-test"), "told before the rebuilding");
        assert_eq!(prepared.carrying_from(), Some("0.0.9-test"));
        assert_eq!(
            std::fs::read(&path).unwrap(),
            before[0].1,
            "the store is not written while it is prepared"
        );
        drop(prepared);

        assert_eq!(files(root.path()), before);
        assert_eq!(
            standing::read(&path, RELEASE).unwrap(),
            Standing::ReleaseSchema(0),
            "the release's store still stands"
        );
    }

    /// The path a start takes that goes ahead: the commit is where the
    /// store becomes this build's, and the opening follows it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_committed_store_is_this_builds_and_opens() {
        let (root, path) = release_root();

        let committed = PreparedStore::among(&path, RELEASE, &NoDataRoot, |_| {})
            .expect("the store is prepared")
            .commit()
            .expect("the store is committed");
        assert_eq!(committed.carried_from(), Some("0.0.9-test"));
        assert_eq!(standing::read(&path, RELEASE).unwrap(), Standing::Current);
        assert_eq!(files(root.path()).len(), 1, "nothing is left beside it");

        let storage = committed.open().expect("the committed store opens");
        let tables: i64 = storage
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE name = 'retired_notes'",
                    [],
                    |row| row.get(0),
                )
            })
            .await
            .unwrap();
        assert_eq!(tables, 0, "the store has this build's tables");
    }

    /// A root with no store is given one only by the commit.
    #[test]
    fn a_store_is_created_by_the_commit_and_not_before() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("swage.db");

        let prepared = PreparedStore::among(&path, RELEASE, &NoDataRoot, |_| {
            panic!("nothing to rebuild")
        })
        .expect("an absent store is prepared");
        assert_eq!(prepared.carrying_from(), None);
        assert!(files(root.path()).is_empty(), "preparing creates nothing");

        prepared.commit().expect("the store is created");
        assert_eq!(standing::read(&path, RELEASE).unwrap(), Standing::Current);
    }
}
