//! Where a store file stands against this build, read without writing: no
//! row of the store changes, and no file beside it but a private copy the
//! read makes and removes, so a store this build refuses is left as the
//! build that made it expects to find it.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rusqlite::{Connection, OpenFlags};
use swage_core::StorageError;

use super::release_steps::{self, Release};
use super::schema;

/// What opening a store has to do with it.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Standing {
    /// No store yet, or a file holding no object: the schema is built into
    /// it.
    Empty,
    /// Built from this build's schema.
    Current,
    /// Has the schema of the release at this index of the carried releases,
    /// and is carried forward from there.
    ReleaseSchema(usize),
}

/// How long a read waits for the files beside a store to stop changing: as
/// long as a connection still closing in this or another process takes to
/// fold its log into the store and remove it.
const SETTLING: Duration = Duration::from_secs(5);

/// The standing of the store at `path` among the releases `carried`, or the
/// refusal of one whose schema is neither this build's nor theirs.
///
/// A store is known by its schema alone. One whose schema is this build's is
/// opened as it is, whichever build wrote it; the carried releases' schemas
/// differ from each other and from this build's but for the latest
/// release's, whose step then has nothing to do (`release_steps`), so no
/// store skips a step that would change its rows.
///
/// How the store is read depends on its log and its log's index, which a
/// connection still closing removes, the index first: a read that fails, or
/// that finds them changed once it is done, is made again until they have
/// stopped changing.
///
/// Every read first removes the copies an earlier read of the store was
/// cut off before removing, whether it then opens the store or refuses
/// it. A read another process makes at the same time may lose its copy,
/// and reads again.
pub(super) fn read(path: &Path, carried: &[Release]) -> Result<Standing, StorageError> {
    read_settling(path, carried, || {})
}

/// [`read`], calling `after_look` once, between the first look at the files
/// beside the store and the read that look chose.
fn read_settling(
    path: &Path,
    carried: &[Release],
    mut after_look: impl FnMut(),
) -> Result<Standing, StorageError> {
    discard_reading_copies(path).map_err(|error| {
        StorageError::ConnectionFailed(format!(
            "an earlier read's copy of the store at {} could not be removed: {error}",
            path.display()
        ))
    })?;
    let deadline = Instant::now() + SETTLING;
    let mut after_look = Some(&mut after_look);
    loop {
        let looked = Reading::of(path)?;
        if let Some(after_look) = after_look.take() {
            after_look();
        }
        let result = looked.standing(path, carried);
        let failed =
            matches!(&result, Err(error) if !matches!(error, StorageError::UnknownSchema { .. }));
        if (!failed && Reading::of(path)? == looked) || Instant::now() >= deadline {
            return result;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// How a store is read without writing, chosen from the files beside it.
#[derive(Debug, PartialEq, Eq)]
enum Reading {
    /// No store, or an empty file.
    Nothing,
    /// No write-ahead log waiting: the store is whole in its one file, read
    /// as immutable.
    Whole,
    /// A log waiting beside its index, as a running or killed gateway
    /// leaves it: read through the index as it lies.
    ThroughIndex,
    /// A log waiting with no index, as a store restored from a backup with
    /// its log may be: SQLite needs the index to read a log without writing,
    /// so the store and its log are read through a private copy.
    ThroughCopy,
}

impl Reading {
    fn of(path: &Path) -> Result<Self, StorageError> {
        let connection_failed = |error: std::io::Error| {
            StorageError::ConnectionFailed(format!(
                "the store at {} could not be looked at: {error}",
                path.display()
            ))
        };
        match std::fs::metadata(path) {
            Ok(file) if file.len() > 0 => {}
            Ok(_) => return Ok(Self::Nothing),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::Nothing);
            }
            Err(error) => return Err(connection_failed(error)),
        }
        if !log_waiting(path).map_err(connection_failed)? {
            return Ok(Self::Whole);
        }
        let index = std::fs::symlink_metadata(with_suffix(path, "-shm"));
        match index {
            Ok(_) => Ok(Self::ThroughIndex),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::ThroughCopy),
            Err(error) => Err(connection_failed(error)),
        }
    }

    fn standing(&self, path: &Path, carried: &[Release]) -> Result<Standing, StorageError> {
        let connection_failed =
            |error: &dyn std::fmt::Display| StorageError::ConnectionFailed(error.to_string());
        let read_only = |access: &str| {
            Connection::open_with_flags(
                uri(path, access),
                OpenFlags::SQLITE_OPEN_READ_ONLY
                    | OpenFlags::SQLITE_OPEN_URI
                    | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
            .map_err(|error| connection_failed(&error))
        };
        match self {
            Self::Nothing => Ok(Standing::Empty),
            Self::Whole => of(&read_only("mode=ro&immutable=1")?, carried),
            Self::ThroughIndex => of(&read_only("mode=ro&readonly_shm=1")?, carried),
            Self::ThroughCopy => {
                let copy = ReadingCopy::make(path)?;
                of(&copy.open()?, carried)
            }
        }
    }
}

/// Whether the store at `path` has a write-ahead log holding frames. A log
/// that cannot be looked at is an error, never taken for no log: a read
/// without it would miss the rows only it holds.
pub(super) fn log_waiting(path: &Path) -> std::io::Result<bool> {
    match std::fs::metadata(with_suffix(path, "-wal")) {
        Ok(log) => Ok(log.len() > 0),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn of(conn: &Connection, carried: &[Release]) -> Result<Standing, StorageError> {
    if schema::is_empty(conn)? {
        return Ok(Standing::Empty);
    }
    let fingerprint = schema::fingerprint(conn)?;
    if fingerprint == *schema::expected_fingerprint()? {
        return Ok(Standing::Current);
    }
    for (index, release) in carried.iter().enumerate() {
        if schema::fingerprint_of(release.definitions)? == fingerprint {
            return Ok(Standing::ReleaseSchema(index));
        }
    }
    Err(schema::unknown_schema(release_steps::not_carried(
        &fingerprint,
    )))
}

/// A copy of a store and its log in a directory beside it that only this
/// account can read, under the data root's protections. It is removed when
/// dropped, and one a read cut off left is removed by the next read of the
/// store ([`discard_reading_copies`]).
struct ReadingCopy {
    directory: PathBuf,
}

impl ReadingCopy {
    fn make(path: &Path) -> Result<Self, StorageError> {
        let failed = |error: std::io::Error| {
            StorageError::ConnectionFailed(format!(
                "the store at {} could not be copied to be read: {error}",
                path.display()
            ))
        };
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let directory = with_suffix(
            path,
            &format!("{READING_COPY}{}-{stamp}", std::process::id()),
        );
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(&directory).map_err(failed)?;
        let copy = Self { directory };
        std::fs::copy(path, copy.store()).map_err(failed)?;
        std::fs::copy(
            with_suffix(path, "-wal"),
            with_suffix(&copy.store(), "-wal"),
        )
        .map_err(failed)?;
        Ok(copy)
    }

    fn store(&self) -> PathBuf {
        self.directory.join("store.db")
    }

    fn open(&self) -> Result<Connection, StorageError> {
        Connection::open(self.store())
            .map_err(|error| StorageError::ConnectionFailed(error.to_string()))
    }
}

impl Drop for ReadingCopy {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

/// What follows the store's file name in the name of a reading copy's
/// directory.
const READING_COPY: &str = ".reading-";

/// Remove every copy a read of the store at `path` made and was cut off
/// before removing.
fn discard_reading_copies(path: &Path) -> std::io::Result<()> {
    let directory = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let mut prefix = path.file_name().unwrap_or_default().to_owned();
    prefix.push(READING_COPY);
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = entry?;
        if entry
            .file_name()
            .as_encoded_bytes()
            .starts_with(prefix.as_encoded_bytes())
        {
            match std::fs::remove_dir_all(entry.path()) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
    }
    Ok(())
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// The SQLite URI that opens the file at `path` with the query `access`,
/// whatever bytes the path holds.
pub(super) fn uri(path: &Path, access: &str) -> String {
    // An absolute path follows an empty authority, so that one opening with
    // two slashes is not read as naming a host.
    let authority = if path.is_absolute() { "//" } else { "" };
    format!("file:{authority}{}?{access}", uri_path(path))
}

/// `path` with every byte a URI could read as syntax percent-encoded.
fn uri_path(path: &Path) -> String {
    let mut encoded = String::new();
    for &byte in path.as_os_str().as_encoded_bytes() {
        if byte.is_ascii_alphanumeric() || b"/-._~".contains(&byte) {
            encoded.push(char::from(byte));
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};

    use rusqlite::Connection;
    use swage_core::StorageError;

    use super::super::{SqliteStorage, release_steps, schema};
    use super::{Standing, read, read_settling};

    /// Every file in `directory`, by name, with its bytes.
    fn files(directory: &Path) -> BTreeMap<String, Vec<u8>> {
        std::fs::read_dir(directory)
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                (
                    entry.file_name().to_string_lossy().into_owned(),
                    std::fs::read(entry.path()).unwrap(),
                )
            })
            .collect()
    }

    /// A store built from `definitions` in a directory of its own, left as a
    /// killed gateway leaves it when `killed`: the write-ahead log still
    /// holding every write, beside the `-shm` file. Otherwise as a clean
    /// stop leaves it, in one file.
    fn store(definitions: &str, killed: bool) -> (tempfile::TempDir, PathBuf) {
        let directory = tempfile::tempdir().unwrap();
        // A name a URI would misread unless it is encoded.
        let root = directory.path().join("data root #1?");
        std::fs::create_dir(&root).unwrap();
        let path = root.join("swage.db");
        let building = directory.path().join("building");
        std::fs::create_dir(&building).unwrap();
        let conn = Connection::open(building.join("swage.db")).unwrap();
        conn.execute_batch("PRAGMA journal_mode=WAL;").unwrap();
        conn.execute_batch(definitions).unwrap();
        if !killed {
            drop(conn);
        }
        // Copied while the connection is open, the three files are what a
        // kill leaves; copied after it closes, there is only the one.
        for (name, _) in files(&building) {
            std::fs::copy(building.join(&name), root.join(&name)).unwrap();
        }
        (directory, path)
    }

    const ANOTHER_BUILDS: &str = "CREATE TABLE topics (id TEXT NOT NULL PRIMARY KEY);";

    #[test]
    fn a_store_another_build_made_is_refused_with_every_file_as_it_was() {
        for killed in [false, true] {
            let (_directory, path) = store(ANOTHER_BUILDS, killed);
            let root = path.parent().unwrap();
            let before = files(root);
            assert_eq!(before.len(), if killed { 3 } else { 1 });

            let refusal = SqliteStorage::open(&path).err().expect("refused");

            assert!(
                matches!(refusal, StorageError::UnknownSchema { .. }),
                "{refusal:?}"
            );
            assert!(
                files(root) == before,
                "a refused store and the files beside it keep their bytes (killed: {killed})"
            );
        }
    }

    #[test]
    fn a_store_is_read_through_the_log_a_killed_gateway_left() {
        let (_directory, path) = store(schema::SCHEMA, true);
        let root = path.parent().unwrap();
        let before = files(root);

        assert_eq!(
            read(&path, release_steps::CARRIED).unwrap(),
            Standing::Current
        );
        assert!(files(root) == before, "reading changes no file");
    }

    /// A store restored from a backup with its write-ahead log and without
    /// its `-shm` file, which holds nothing a later opening needs.
    #[test]
    fn a_store_restored_with_its_log_and_no_shm_file_is_read_as_it_lies() {
        let (_directory, path) = store(schema::SCHEMA, true);
        let root = path.parent().unwrap();
        std::fs::remove_file(root.join("swage.db-shm")).unwrap();
        let before = files(root);
        assert_eq!(before.len(), 2);

        assert_eq!(
            read(&path, release_steps::CARRIED).unwrap(),
            Standing::Current
        );
        assert!(
            files(root) == before,
            "reading creates no file under the root"
        );
    }

    /// A store whose last connection closes while it is read: SQLite folds
    /// the log into the store, then removes the log's index and the log,
    /// between the read's look at them and its opening of the store, as a
    /// task still holding a gateway's store does when its last handle is
    /// dropped on another thread. The read is made again once they are gone.
    #[test]
    fn a_store_whose_last_connection_closes_while_it_is_read_is_read_once_it_has() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("swage.db");
        let live = Connection::open(&path).unwrap();
        live.execute_batch("PRAGMA journal_mode=WAL;").unwrap();
        live.execute_batch(schema::SCHEMA).unwrap();
        assert!(super::log_waiting(&path).unwrap());
        let mut live = Some(live);

        let standing = read_settling(&path, release_steps::CARRIED, || drop(live.take()));

        assert_eq!(standing.unwrap(), Standing::Current);
    }

    /// A log that cannot be looked at may hold rows the store's file does
    /// not, so it is an error and never taken for no log.
    #[cfg(unix)]
    #[test]
    fn a_log_that_cannot_be_looked_at_is_an_error() {
        let (_directory, path) = store(schema::SCHEMA, false);
        let log = super::with_suffix(&path, "-wal");
        // A link to itself, which no look can follow.
        std::os::unix::fs::symlink(&log, &log).unwrap();

        let error = read(&path, release_steps::CARRIED).expect_err("not read");

        assert!(
            matches!(&error, StorageError::ConnectionFailed(reason) if reason.contains("could not be looked at")),
            "{error:?}"
        );
    }

    /// A log's index left wrong, as a writer cut off while it rewrote the
    /// index leaves it, holds nothing the log needs: with no connection
    /// sharing it, the read rebuilds what it needs from the log itself.
    #[test]
    fn a_store_whose_index_was_left_wrong_is_read_through_its_log() {
        let (_directory, path) = store(schema::SCHEMA, true);
        let root = path.parent().unwrap();
        let index = root.join("swage.db-shm");
        let length = std::fs::metadata(&index).unwrap().len();
        std::fs::write(&index, vec![0xA5; length as usize]).unwrap();
        let before = files(root);

        assert_eq!(
            read(&path, release_steps::CARRIED).unwrap(),
            Standing::Current
        );
        assert!(files(root) == before, "reading changes no file");
    }

    fn reading_copies(root: &Path) -> Vec<String> {
        std::fs::read_dir(root)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".reading-"))
            .collect()
    }

    /// The copy a read makes of a store and its log is beside the store,
    /// under the data root's protections, and one a read was cut off before
    /// removing goes at the next read, whether that opens the store, only
    /// checks it, or refuses it.
    #[test]
    fn a_reading_copy_is_made_beside_the_store_and_cleared_by_the_next_read() {
        for (definitions, opening) in [
            (schema::SCHEMA, true),
            (schema::SCHEMA, false),
            (ANOTHER_BUILDS, true),
            (ANOTHER_BUILDS, false),
        ] {
            let (_directory, path) = store(definitions, true);
            let root = path.parent().unwrap();
            std::fs::remove_file(root.join("swage.db-shm")).unwrap();
            let copy = super::ReadingCopy::make(&path).unwrap();
            assert_eq!(copy.directory.parent(), Some(root));
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = std::fs::metadata(&copy.directory)
                    .unwrap()
                    .permissions()
                    .mode();
                assert_eq!(mode & 0o777, 0o700, "readable by the account alone");
            }
            // As a read cut off leaves it.
            std::mem::forget(copy);
            assert_eq!(reading_copies(root).len(), 1);

            let refused = definitions == ANOTHER_BUILDS;
            if opening {
                assert_eq!(SqliteStorage::open(&path).is_err(), refused);
            } else {
                assert_eq!(SqliteStorage::check_known(&path).is_err(), refused);
            }

            assert!(
                reading_copies(root).is_empty(),
                "the copy is gone (refused: {refused}, opening: {opening})"
            );
        }
    }

    #[test]
    fn a_path_with_no_store_is_empty_and_stays_absent() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("swage.db");

        assert_eq!(
            read(&path, release_steps::CARRIED).unwrap(),
            Standing::Empty
        );
        assert!(files(directory.path()).is_empty());
    }
}
