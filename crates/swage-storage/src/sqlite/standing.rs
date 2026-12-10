//! Where a store file stands against this build, read without writing: no
//! row of the store changes, and no file beside it but a private copy the
//! read makes and removes, so a store this build refuses is left as the
//! build that made it expects to find it.

use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rusqlite::{Connection, OpenFlags};
use swage_core::StorageError;

use super::release_steps::{self, Release};
use super::schema;

mod live_wal;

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
/// Read a live WAL through one SQLite snapshot. If the index is missing
/// or the journal needs recovery, use a private copy and retry if the
/// original files change while copying.
pub(super) fn read(path: &Path, carried: &[Release]) -> Result<Standing, StorageError> {
    read_settling(path, carried, SETTLING, || {})
}

fn read_settling(
    path: &Path,
    carried: &[Release],
    settling: Duration,
    after_look: impl FnOnce(),
) -> Result<Standing, StorageError> {
    let deadline = Instant::now() + settling;
    let mut after_look = Some(after_look);
    loop {
        let before = store_stamp(path).map_err(|error| look_failed(path, error))?;
        if let Some(after_look) = after_look.take() {
            after_look();
        }
        if before.main.as_ref().is_some_and(|file| file.len > 0)
            && before.wal.is_some()
            && before.journal.as_ref().is_none_or(|file| file.len == 0)
            && with_suffix(path, "-shm").is_file()
        {
            match live_wal::read(path, carried) {
                Ok(Some(standing)) => return Ok(standing),
                Err(error @ StorageError::UnknownSchema { .. }) => return Err(error),
                _ => {} // Retry through a private copy if the index could not be used.
            }
        }
        let result = if before.main.as_ref().is_none_or(|file| file.len == 0) {
            Ok(Standing::Empty)
        } else if [&before.wal, &before.journal]
            .into_iter()
            .flatten()
            .any(|file| file.len > 0)
        {
            ReadingCopy::make(path).and_then(|copy| of(&copy.open()?, carried))
        } else {
            let conn = Connection::open_with_flags(
                uri(path, "mode=ro&immutable=1"),
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
            );
            conn.map_err(|error| look_failed(path, error))
                .and_then(|conn| of(&conn, carried))
        };
        let classified = matches!(&result, Ok(_) | Err(StorageError::UnknownSchema { .. }));
        if store_stamp(path).map_err(|error| look_failed(path, error))? == before && classified {
            return result;
        }
        if Instant::now() >= deadline {
            return Err(StorageError::ConnectionFailed(format!(
                "the store at {} did not settle while it was being read{}",
                path.display(),
                result
                    .err()
                    .map_or_else(String::new, |error| format!(": {error}"))
            )));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn look_failed(path: &Path, error: impl std::fmt::Display) -> StorageError {
    StorageError::ConnectionFailed(format!(
        "the store at {} could not be looked at: {error}",
        path.display()
    ))
}

pub(super) const WAL: &str = "-wal";
pub(super) const JOURNAL: &str = "-journal";

/// The files with the store's persistent state. The WAL index is derived
/// from the log and can change even when no transaction commits.
#[derive(PartialEq, Eq)]
pub(super) struct StoreStamp {
    main: Option<FileStamp>,
    wal: Option<FileStamp>,
    journal: Option<FileStamp>,
}

pub(super) fn store_stamp(path: &Path) -> std::io::Result<StoreStamp> {
    Ok(StoreStamp {
        main: file_stamp(path)?,
        wal: file_stamp(&with_suffix(path, WAL))?,
        journal: file_stamp(&with_suffix(path, JOURNAL))?,
    })
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct FileStamp {
    pub(super) len: u64,
    modified: std::time::SystemTime,
    #[cfg(unix)]
    identity: (u64, u64),
    #[cfg(unix)]
    changed: (i64, i64),
}

impl FileStamp {
    pub(super) fn from_metadata(file: &std::fs::Metadata) -> std::io::Result<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;

        Ok(Self {
            len: file.len(),
            modified: file.modified()?,
            #[cfg(unix)]
            identity: (file.dev(), file.ino()),
            #[cfg(unix)]
            changed: (file.ctime(), file.ctime_nsec()),
        })
    }
}

pub(super) fn file_stamp(path: &Path) -> std::io::Result<Option<FileStamp>> {
    match std::fs::metadata(path) {
        Ok(file) => FileStamp::from_metadata(&file).map(Some),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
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

/// A private snapshot beside the store, removed by the owner on drop.
pub(super) struct ReadingCopy {
    directory: tempfile::TempDir,
}

impl ReadingCopy {
    pub(super) fn make(path: &Path) -> Result<Self, StorageError> {
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let mut prefix = path.file_name().unwrap_or_default().to_owned();
        prefix.push(".reading-");
        let mut builder = tempfile::Builder::new();
        builder.prefix(&prefix);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(std::fs::Permissions::from_mode(0o700));
        }
        let directory = builder
            .tempdir_in(parent)
            .map_err(|error| look_failed(path, error))?;
        let copy = Self { directory };
        std::fs::copy(path, copy.store()).map_err(|error| look_failed(path, error))?;
        for suffix in [WAL, JOURNAL] {
            let original = with_suffix(path, suffix);
            match std::fs::copy(original, with_suffix(&copy.store(), suffix)) {
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(look_failed(path, error)),
            }
        }
        if has_super_journal(&with_suffix(&copy.store(), JOURNAL))
            .map_err(|error| look_failed(path, error))?
        {
            return Err(look_failed(
                path,
                "the rollback journal refers to a transaction across databases",
            ));
        }
        Ok(copy)
    }

    pub(super) fn store(&self) -> PathBuf {
        self.directory.path().join("store.db")
    }

    pub(super) fn open(&self) -> Result<Connection, StorageError> {
        Connection::open_with_flags(self.store(), OpenFlags::SQLITE_OPEN_READ_WRITE)
            .map_err(|error| look_failed(&self.store(), error))
    }
}

/// A super-journal names files outside this snapshot. Recovery could
/// delete one of those files. Swage's store commits one database at a time.
fn has_super_journal(path: &Path) -> std::io::Result<bool> {
    // SQLite's rollback journal footer is a big-endian name length and
    // checksum followed by the journal magic. Refuse plausible references
    // without using the path recorded there.
    const MAGIC: [u8; 8] = [0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7];
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    let len = file.metadata()?.len();
    if len < 16 {
        return Ok(false);
    }
    file.seek(SeekFrom::End(-16))?;
    let mut name_len = [0; 4];
    let mut checksum = [0; 4];
    let mut magic = [0; 8];
    file.read_exact(&mut name_len)?;
    file.read_exact(&mut checksum)?;
    file.read_exact(&mut magic)?;
    let name_len = u64::from(u32::from_be_bytes(name_len));
    Ok(magic == MAGIC && name_len > 0 && name_len <= len - 16)
}

pub(super) fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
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

    #[test]
    fn live_wal_schema_reads_tolerate_commits_and_checkpointing() {
        for (definitions, carried, expected) in [
            (schema::SCHEMA, &[][..], Ok(Standing::Current)),
            (
                ANOTHER_BUILDS,
                &[release_steps::Release {
                    version: "0.0.1-test",
                    definitions: ANOTHER_BUILDS,
                    step: &release_steps::Step::BY_NAME,
                }][..],
                Ok(Standing::ReleaseSchema(0)),
            ),
            (ANOTHER_BUILDS, &[][..], Err(())),
        ] {
            for checkpoint in [false, true] {
                let directory = tempfile::tempdir().unwrap();
                let path = directory.path().join("swage.db");
                let writer = Connection::open(&path).unwrap();
                writer.execute_batch("PRAGMA journal_mode=WAL;").unwrap();
                writer.execute_batch(definitions).unwrap();

                let mut before_read = None;
                let standing = read_settling(&path, carried, std::time::Duration::ZERO, || {
                    writer
                        .execute_batch(
                            "CREATE TABLE IF NOT EXISTS committed_probe (id INTEGER);
                         DROP TABLE committed_probe;",
                        )
                        .unwrap();
                    if checkpoint {
                        writer
                            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
                            .unwrap();
                    }
                    before_read = Some(files(directory.path()));
                });

                match (&expected, standing) {
                    (Ok(expected), Ok(standing)) => assert_eq!(*expected, standing),
                    (Err(()), Err(StorageError::UnknownSchema { .. })) => {}
                    (expected, standing) => panic!("{expected:?}, got {standing:?}"),
                }
                assert!(
                    files(directory.path()) == before_read.unwrap(),
                    "a WAL snapshot preserves the database and sidecar bytes"
                );
            }
        }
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
        assert!(super::with_suffix(&path, "-wal").exists());
        let mut live = Some(live);

        let standing = read_settling(&path, release_steps::CARRIED, super::SETTLING, || {
            drop(live.take())
        });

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

    #[test]
    fn a_read_does_not_recover_a_journal_that_names_files_outside_the_copy() {
        let (_directory, path) = store(ANOTHER_BUILDS, false);
        let original = path.parent().unwrap();
        let name = b"another-transaction";
        let mut journal = name.to_vec();
        journal.extend_from_slice(&(name.len() as u32).to_be_bytes());
        let checksum: u32 = name.iter().map(|&byte| u32::from(byte)).sum();
        journal.extend_from_slice(&checksum.to_be_bytes());
        journal.extend_from_slice(&[0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7]);
        std::fs::write(super::with_suffix(&path, "-journal"), journal).unwrap();
        let before = files(original);

        let result = read_settling(
            &path,
            release_steps::CARRIED,
            std::time::Duration::ZERO,
            || {},
        );
        assert!(
            matches!(result, Err(StorageError::ConnectionFailed(reason)) if reason.contains("across databases"))
        );
        assert_eq!(files(original), before);
    }

    #[test]
    fn a_reading_copy_is_private_and_removed_by_its_owner() {
        let (_directory, path) = store(schema::SCHEMA, true);
        let root = path.parent().unwrap();
        let copy = super::ReadingCopy::make(&path).unwrap();
        assert_eq!(copy.directory.path().parent(), Some(root));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(copy.directory.path())
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o700);
        }
        assert_eq!(reading_copies(root).len(), 1);
        drop(copy);
        assert!(reading_copies(root).is_empty());
    }

    #[test]
    fn a_read_preserves_unrelated_neighbours_and_abandoned_copies_on_refusal() {
        let (_directory, path) = store(ANOTHER_BUILDS, true);
        let root = path.parent().unwrap();
        for name in ["swage.db.reading-notes", "swage.db.reading-123-456"] {
            std::fs::create_dir(root.join(name)).unwrap();
            std::fs::write(root.join(name).join("kept"), "untouched").unwrap();
        }

        assert!(matches!(
            read(&path, release_steps::CARRIED),
            Err(StorageError::UnknownSchema { .. })
        ));
        for name in ["swage.db.reading-notes", "swage.db.reading-123-456"] {
            assert_eq!(
                std::fs::read(root.join(name).join("kept")).unwrap(),
                b"untouched"
            );
        }
    }

    #[test]
    fn an_overlapping_read_keeps_the_first_reads_copy() {
        let (_directory, path) = store(schema::SCHEMA, true);
        std::fs::remove_file(super::with_suffix(&path, "-shm")).unwrap();
        let copy = super::ReadingCopy::make(&path).unwrap();
        assert_eq!(
            read(&path, release_steps::CARRIED).unwrap(),
            Standing::Current
        );
        assert_eq!(
            super::of(&copy.open().unwrap(), release_steps::CARRIED).unwrap(),
            Standing::Current
        );
    }

    #[test]
    fn a_closing_store_that_is_refused_keeps_no_new_log() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("swage.db");
        let live = Connection::open(&path).unwrap();
        live.execute_batch("PRAGMA journal_mode=WAL;").unwrap();
        live.execute_batch(ANOTHER_BUILDS).unwrap();
        let mut live = Some(live);
        let mut after_close = None;

        let standing = read_settling(&path, release_steps::CARRIED, super::SETTLING, || {
            drop(live.take());
            after_close = Some(files(directory.path()));
        });

        assert!(matches!(standing, Err(StorageError::UnknownSchema { .. })));
        assert!(
            files(directory.path()) == after_close.unwrap(),
            "the read left new or changed files"
        );
    }

    #[test]
    fn an_unsettled_read_returns_an_error_at_its_deadline() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("swage.db");
        let result = read_settling(
            &path,
            release_steps::CARRIED,
            std::time::Duration::ZERO,
            || {
                let conn = Connection::open(&path).unwrap();
                conn.execute_batch(ANOTHER_BUILDS).unwrap();
            },
        );

        assert!(
            matches!(result, Err(StorageError::ConnectionFailed(reason)) if reason.contains("did not settle"))
        );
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
