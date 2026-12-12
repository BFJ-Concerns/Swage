//! Read a WAL snapshot through SQLite without creating or updating its index.

use std::ffi::{c_int, c_void};
use std::path::Path;
use std::ptr::{self, NonNull};

use rusqlite::{Connection, OpenFlags, config::DbConfig, ffi};
use swage_core::StorageError;

use super::{Release, Standing, WAL, file_stamp, look_failed, of, uri, with_suffix};

pub(super) fn read(path: &Path, carried: &[Release]) -> Result<Option<Standing>, StorageError> {
    read_after_open(path, carried, || {})
}

fn read_after_open(
    path: &Path,
    carried: &[Release],
    after_open: impl FnOnce(),
) -> Result<Option<Standing>, StorageError> {
    let failure = |error: rusqlite::Error| look_failed(path, error);
    let conn = Connection::open_with_flags(
        uri(path, "mode=ro&readonly_shm=1"),
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_PRIVATE_CACHE,
    )
    .map_err(failure)?;
    conn.busy_timeout(std::time::Duration::ZERO)
        .map_err(failure)?;
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)
        .map_err(failure)?;

    after_open();
    // Hold SQLite's main-file shared lock before looking for the WAL. A
    // final writer needs an exclusive lock to unlink it. SQLite otherwise
    // may recreate it even when this connection opened the main file read-only.
    if !protect_wal(&conn).map_err(failure)? {
        return Ok(None);
    }
    if file_stamp(&with_suffix(path, WAL))
        .map_err(|error| look_failed(path, error))?
        .is_none()
        || !with_suffix(path, "-shm").is_file()
    {
        return Ok(None);
    }

    let _methods = ReadOnlyIndex::install(&conn).map_err(failure)?;
    let result = conn
        .unchecked_transaction()
        .map_err(failure)
        .and_then(|snapshot| of(&snapshot, carried));
    result.map(Some)
}

fn main_file(conn: &Connection) -> rusqlite::Result<NonNull<ffi::sqlite3_file>> {
    let mut file = ptr::null_mut::<ffi::sqlite3_file>();
    // SAFETY: The handle belongs to this connection. FILE_POINTER writes a
    // pointer to its main file into the out parameter.
    let code = unsafe {
        ffi::sqlite3_file_control(
            conn.handle(),
            c"main".as_ptr(),
            ffi::SQLITE_FCNTL_FILE_POINTER,
            ptr::from_mut(&mut file).cast(),
        )
    };
    if code != ffi::SQLITE_OK {
        return Err(rusqlite::Error::SqliteFailure(ffi::Error::new(code), None));
    }
    NonNull::new(file)
        .ok_or_else(|| rusqlite::Error::SqliteFailure(ffi::Error::new(ffi::SQLITE_CANTOPEN), None))
}

fn protect_wal(conn: &Connection) -> rusqlite::Result<bool> {
    let file = main_file(conn)?.as_ptr();
    // SAFETY: The connection owns the opened main file and its method table.
    // Use its own VFS lock so it participates in SQLite's process-local lock
    // accounting. SQLite releases the lock when it closes this file.
    unsafe {
        let Some(lock) = (*(*file).pMethods).xLock else {
            return Ok(false);
        };
        Ok(lock(file, ffi::SQLITE_LOCK_SHARED) == ffi::SQLITE_OK)
    }
}

#[repr(C)]
struct IndexMethods {
    methods: ffi::sqlite3_io_methods,
    original: *const ffi::sqlite3_io_methods,
}

struct ReadOnlyIndex<'a> {
    file: *mut ffi::sqlite3_file,
    methods: *mut IndexMethods,
    _conn: &'a Connection,
}

impl<'a> ReadOnlyIndex<'a> {
    fn install(conn: &'a Connection) -> rusqlite::Result<Self> {
        let file = main_file(conn)?.as_ptr();
        // SAFETY: The private pager cache gives this connection its own
        // main file handle, which the connection's borrow keeps open. The boxed
        // replacement has a stable address, and Drop restores the original
        // pointer before either the box or the connection is released.
        unsafe {
            let original = (*file).pMethods;
            let mut methods = Box::new(IndexMethods {
                methods: *original,
                original,
            });
            methods.methods.xShmMap = Some(map_read_only);
            let methods = Box::into_raw(methods);
            (*file).pMethods = methods.cast();
            Ok(Self {
                file,
                methods,
                _conn: conn,
            })
        }
    }
}

impl Drop for ReadOnlyIndex<'_> {
    fn drop(&mut self) {
        // SAFETY: The connection's borrow keeps its main file open.
        // This guard owns the allocated methods and frees them only after
        // SQLite's file points back to its original table.
        unsafe {
            (*self.file).pMethods = (*self.methods).original;
            drop(Box::from_raw(self.methods));
        }
    }
}

unsafe extern "C" fn map_read_only(
    file: *mut ffi::sqlite3_file,
    page: c_int,
    page_size: c_int,
    _extend: c_int,
    mapping: *mut *mut c_void,
) -> c_int {
    // SAFETY: Only the replaced methods table calls this function.
    // IndexMethods is repr(C), with the SQLite table as its first field.
    unsafe {
        let methods = &*(*file).pMethods.cast::<IndexMethods>();
        let Some(map) = (*methods.original).xShmMap else {
            return ffi::SQLITE_IOERR_SHMMAP;
        };
        // On Unix SQLite can reuse a writable mapping from a connection in
        // this process despite readonly_shm=1. Forbid extensions and tell
        // SQLite to leave read marks and recovery to the writer.
        match map(file, page, page_size, 0, mapping) {
            ffi::SQLITE_OK => ffi::SQLITE_READONLY,
            error => error,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Connection, read_after_open, with_suffix};

    #[test]
    fn closing_the_writer_after_open_does_not_recreate_its_sidecars() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("store.db");
        let writer = Connection::open(&path).unwrap();
        writer
            .execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE example (id INTEGER);")
            .unwrap();
        assert!(with_suffix(&path, "-wal").is_file());

        assert_eq!(read_after_open(&path, &[], || drop(writer)).unwrap(), None);
        assert!(!with_suffix(&path, "-wal").exists());
        assert!(!with_suffix(&path, "-shm").exists());
    }
}
