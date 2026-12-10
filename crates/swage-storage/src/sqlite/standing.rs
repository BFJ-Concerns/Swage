//! Where a store file stands against this build, read without writing: no
//! byte of the store or of the files beside it changes, so a store this
//! build refuses is left exactly as the build that made it expects to find
//! it.

use std::path::Path;

use rusqlite::{Connection, OpenFlags};
use swage_core::StorageError;

use super::{release_steps, schema};

/// What opening a store has to do with it.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Standing {
    /// No store yet, or a file holding no object: the schema is built into
    /// it.
    Empty,
    /// Built from this build's schema.
    Current,
    /// Made by the release at this index of [`release_steps::CARRIED`], and
    /// carried forward from there.
    MadeBy(usize),
}

/// The standing of the store at `path`, or the refusal of one that neither
/// this build nor a carried release made.
pub(super) fn read(path: &Path) -> Result<Standing, StorageError> {
    match std::fs::metadata(path) {
        Ok(file) if file.len() > 0 => of(&open_unwritten(path)?),
        Ok(_) => Ok(Standing::Empty),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Standing::Empty),
        Err(error) => Err(StorageError::ConnectionFailed(error.to_string())),
    }
}

fn of(conn: &Connection) -> Result<Standing, StorageError> {
    if schema::is_empty(conn)? {
        return Ok(Standing::Empty);
    }
    let fingerprint = schema::fingerprint(conn)?;
    if fingerprint == *schema::expected_fingerprint()? {
        return Ok(Standing::Current);
    }
    if let Some(release) = release_steps::fingerprints()?
        .iter()
        .position(|release| *release == fingerprint)
    {
        return Ok(Standing::MadeBy(release));
    }
    Err(schema::unknown_schema(release_steps::not_carried(
        &fingerprint,
    )))
}

/// A connection that reads the store and writes nothing. A plain read-only
/// connection does not serve: on a store in WAL mode it creates the `-wal`
/// and `-shm` files or rewrites the `-shm` one. A store with no write-ahead
/// log waiting is whole in its one file, which is read as immutable; a store
/// whose gateway was killed keeps its latest writes in the log, which is
/// read through the `-shm` file as it lies.
fn open_unwritten(path: &Path) -> Result<Connection, StorageError> {
    let mut log = path.as_os_str().to_owned();
    log.push("-wal");
    let log_waiting = std::fs::metadata(&log).is_ok_and(|log| log.len() > 0);
    let access = if log_waiting {
        "mode=ro&readonly_shm=1"
    } else {
        "mode=ro&immutable=1"
    };
    // An absolute path follows an empty authority, so that one opening with
    // two slashes is not read as naming a host.
    let authority = if path.is_absolute() { "//" } else { "" };
    let uri = format!("file:{authority}{}?{access}", uri_path(path));
    Connection::open_with_flags(
        uri,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|error| StorageError::ConnectionFailed(error.to_string()))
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

    use super::super::{SqliteStorage, schema};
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

        assert_eq!(read(&path).unwrap(), Standing::Current);
        assert!(files(root) == before, "reading changes no file");
    }

    #[test]
    fn a_path_with_no_store_is_empty_and_stays_absent() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("swage.db");

        assert_eq!(read(&path).unwrap(), Standing::Empty);
        assert!(files(directory.path()).is_empty());
    }
}
