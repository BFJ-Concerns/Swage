//! Where a store file stands against this build, read without writing: no
//! byte of the store or of the files beside it changes, so a store this
//! build refuses is left exactly as the build that made it expects to find
//! it.

use std::path::{Path, PathBuf};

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
    /// Carried forward to this build's form by a start cut off before it put
    /// the carried store in place, which opening does first.
    CarriedBeside,
}

/// The standing of the store at `path` among the releases `carried`, or the
/// refusal of one whose schema is neither this build's nor theirs.
///
/// A store is known by its schema alone. One whose schema is this build's is
/// opened as it is, whichever build wrote it; the carried releases' schemas
/// differ from each other and from this build's but for the latest
/// release's, whose step then has nothing to do (`release_steps`), so no
/// store skips a step that would change its rows.
pub(super) fn read(path: &Path, carried: &[Release]) -> Result<Standing, StorageError> {
    if is_current(&super::carry::carried_path(path))? {
        return Ok(Standing::CarriedBeside);
    }
    match std::fs::metadata(path) {
        Ok(file) if file.len() > 0 => of(&*open_unwritten(path)?, carried),
        Ok(_) => Ok(Standing::Empty),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Standing::Empty),
        Err(error) => Err(StorageError::ConnectionFailed(error.to_string())),
    }
}

/// Whether a non-empty store file is at `path` with this build's schema,
/// read without writing.
pub(super) fn is_current(path: &Path) -> Result<bool, StorageError> {
    match std::fs::metadata(path) {
        Ok(file) if file.len() > 0 => {
            let conn = open_unwritten(path)?;
            Ok(schema::fingerprint(&conn)? == *schema::expected_fingerprint()?)
        }
        Ok(_) => Ok(false),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(StorageError::ConnectionFailed(error.to_string())),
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

/// A connection that reads the store and writes nothing, with whatever it
/// reads through.
struct Unwritten {
    conn: Connection,
    /// A private directory outside the data root holding a copy of the store
    /// and its log, removed with the connection.
    copy: Option<PathBuf>,
}

impl std::ops::Deref for Unwritten {
    type Target = Connection;

    fn deref(&self) -> &Connection {
        &self.conn
    }
}

impl Drop for Unwritten {
    fn drop(&mut self) {
        if let Some(copy) = &self.copy {
            let _ = std::fs::remove_dir_all(copy);
        }
    }
}

/// Open the store at `path` to read it without writing. A plain read-only
/// connection does not serve: on a store in WAL mode it creates the `-wal`
/// and `-shm` files or rewrites the `-shm` one. A store with no write-ahead
/// log waiting is whole in its one file, which is read as immutable; a store
/// whose gateway was killed keeps its latest writes in the log, which is
/// read through the `-shm` file as it lies. A store restored with its log
/// and without its `-shm` file cannot be read that way, as SQLite needs the
/// `-shm` file to read a log read-only: it is read through a copy of the
/// store and its log in a private directory outside the data root.
fn open_unwritten(path: &Path) -> Result<Unwritten, StorageError> {
    let connection_failed =
        |error: &dyn std::fmt::Display| StorageError::ConnectionFailed(error.to_string());
    let log = with_suffix(path, "-wal");
    let log_waiting = std::fs::metadata(&log).is_ok_and(|log| log.len() > 0);
    if log_waiting && !std::fs::exists(with_suffix(path, "-shm")).unwrap_or(false) {
        let copy = private_directory().map_err(|error| connection_failed(&error))?;
        let unwritten = |copy: &Path| -> std::io::Result<()> {
            std::fs::copy(path, copy.join("store.db"))?;
            std::fs::copy(&log, copy.join("store.db-wal"))?;
            Ok(())
        };
        if let Err(error) = unwritten(&copy) {
            let _ = std::fs::remove_dir_all(&copy);
            return Err(connection_failed(&error));
        }
        let conn = Connection::open(copy.join("store.db"));
        return match conn {
            Ok(conn) => Ok(Unwritten {
                conn,
                copy: Some(copy),
            }),
            Err(error) => {
                let _ = std::fs::remove_dir_all(&copy);
                Err(connection_failed(&error))
            }
        };
    }
    let access = if log_waiting {
        "mode=ro&readonly_shm=1"
    } else {
        "mode=ro&immutable=1"
    };
    let conn = Connection::open_with_flags(
        uri(path, access),
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|error| connection_failed(&error))?;
    Ok(Unwritten { conn, copy: None })
}

/// A new directory under the system's temporary directory that only this
/// account can read.
fn private_directory() -> std::io::Result<PathBuf> {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let directory =
        std::env::temp_dir().join(format!("swage-store-read-{}-{stamp}", std::process::id()));
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(&directory)?;
    Ok(directory)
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
    use super::{Standing, read};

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
