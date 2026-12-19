//! Carries a store a release made forward to this build's form, one release
//! at a time.
//!
//! Each release's form is reached by rebuilding: the next definitions are
//! built whole into a new file beside the store, every table takes the rows
//! of its namesake by column name, and the release's [`Step`] decides what
//! names alone cannot. A store more than one release behind is rebuilt once
//! for each step, each rebuild reading the one before. The original database
//! and its journal are copied into a private directory. An interrupted
//! transaction is recovered on the copy so the rebuild can fail without
//! writing to the store.
//!
//! SQLite's backup replaces the original under a write lock. Before copying
//! pages it checks that the locked store still matches the snapshot the
//! rebuild used. The backup commits as a whole. If interrupted while writing,
//! SQLite recovers the prior state using the original store's write-ahead log
//! or rollback journal. Once it commits, the store has this build's form.
//!
//! A step may read what the release kept beside the store ([`DataRoot`]),
//! and writes nothing there. A question the data root cannot answer stops
//! the carry like any other failure, before the switch, so the store is
//! carried again at the next open from the same rows and the same data root.
//!
//! Nothing here holds the data root: whoever opens the store holds it, so
//! that no two carries run on one store and no gateway is writing to a store
//! being carried.
//!
//! What is carried is the rows of every table, under the rowids they had. No
//! trigger runs on a carried row, and a full-text index is rebuilt from the
//! table it indexes. Nothing of the previous store is kept once it is
//! replaced.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read, Seek};
use std::path::{Path, PathBuf};

use rusqlite::backup::{Backup, StepResult};
use rusqlite::config::DbConfig;
use rusqlite::{Connection, OpenFlags};
use sha2::{Digest, Sha384};
use swage_core::StorageError;

use super::release_steps::{DataRoot, Release, Step};
use super::standing::{
    JOURNAL, ReadingCopy, WAL, file_stamp, store_stamp, with_suffix as suffixed,
};
use super::{schema, standing};

/// Carry the store at `path`, made by the release at `from` in `carried`,
/// through each later release's form to this build's: both halves of
/// [`Built`] in one call, as the test of a release's step takes them.
#[cfg(test)]
pub(super) fn forward(
    path: &Path,
    carried: &[Release],
    from: usize,
    data_root: &dyn DataRoot,
) -> Result<(), StorageError> {
    forward_to(path, carried, from, schema::SCHEMA, data_root)
}

/// [`forward`] to the form `current` defines.
#[cfg(test)]
fn forward_to(
    path: &Path,
    carried: &[Release],
    from: usize,
    current: &str,
    data_root: &dyn DataRoot,
) -> Result<(), StorageError> {
    Built::of(path, carried, from, current, data_root)?.switch()
}

/// The store at a path rebuilt in this build's form, in files beside it,
/// and not yet put in its place: the first half of a carry. The store
/// itself is as its release left it, and stays so where this is dropped,
/// which removes what was built. [`Built::switch`] is the second half, and
/// the only thing that changes the store.
pub(super) struct Built<'a> {
    store: PathBuf,
    carried: &'a [Release],
    from: usize,
    built: Rebuilt,
}

impl<'a> Built<'a> {
    /// Rebuild the store at `path`, made by the release at `from` in
    /// `carried`, in this build's form.
    pub(super) fn forward(
        path: &Path,
        carried: &'a [Release],
        from: usize,
        data_root: &dyn DataRoot,
    ) -> Result<Self, StorageError> {
        Self::of(path, carried, from, schema::SCHEMA, data_root)
    }

    /// [`Built::forward`] to the form `current` defines.
    fn of(
        path: &Path,
        carried: &'a [Release],
        from: usize,
        current: &str,
        data_root: &dyn DataRoot,
    ) -> Result<Self, StorageError> {
        let release = carried[from].version;
        discard_transient(path).map_err(|Failure(reason)| {
            StorageError::SchemaFailed(format!(
                "an earlier carry's files beside the store could not be removed: {reason}"
            ))
        })?;
        let built = build_all(path, carried, from, current, data_root).map_err(|Failure(reason)| {
            // The files a failed carry built are no use to the next attempt.
            let _ = discard_transient(path);
            StorageError::SchemaFailed(format!(
                "the store could not be carried forward from the schema introduced in release {release}, and its contents are unchanged: {reason}"
            ))
        })?;
        Ok(Self {
            store: path.to_path_buf(),
            carried,
            from,
            built,
        })
    }

    /// The release whose store this was built from.
    pub(super) fn release(&self) -> &'a str {
        self.carried[self.from].version
    }

    /// Put the built store in the release's place. The store is this
    /// build's once this returns `Ok`, and is as its release left it where
    /// this fails; what was built is removed either way, as this is dropped.
    pub(super) fn switch(self) -> Result<(), StorageError> {
        let release = self.release();
        switch(&self.store, &self.built).map_err(|Failure(reason)| {
            StorageError::SchemaFailed(format!(
                "the store rebuilt from the schema introduced in release {release} could not replace the original, and keeps every row it held: {reason}"
            ))
        })?;
        for release in &self.carried[self.from..] {
            for left in release.step.left_behind {
                tracing::info!(
                    release = release.version,
                    what = left.what,
                    because = left.because,
                    "left behind in the release's store, by its step"
                );
            }
        }
        Ok(())
    }
}

impl Drop for Built<'_> {
    /// Nothing a carry built is needed once it is switched in or given up.
    fn drop(&mut self) {
        let _ = discard_transient(&self.store);
    }
}

/// Why a rebuild did not finish.
pub(super) struct Failure(pub(super) String);

impl From<rusqlite::Error> for Failure {
    fn from(error: rusqlite::Error) -> Self {
        Self(error.to_string())
    }
}

impl From<std::io::Error> for Failure {
    fn from(error: std::io::Error) -> Self {
        Self(error.to_string())
    }
}

impl From<StorageError> for Failure {
    fn from(error: StorageError) -> Self {
        Self(error.to_string())
    }
}

/// A rebuilt store, with the original file contents from which it was built.
struct Rebuilt {
    path: PathBuf,
    original: StoreContents,
    main_after_recovery: Option<StoreDigest>,
}

type StoreDigest = [u8; 48];

#[derive(PartialEq, Eq)]
struct StoreContents {
    main: Option<StoreDigest>,
    wal: Option<StoreDigest>,
    journal: Option<StoreDigest>,
}

struct StoreFiles {
    main: StoreFile,
    wal: StoreFile,
    journal: StoreFile,
}

impl StoreFiles {
    fn open(path: &Path) -> Result<Self, Failure> {
        Ok(Self {
            main: StoreFile::open(path.to_path_buf())?,
            wal: StoreFile::open(suffixed(path, WAL))?,
            journal: StoreFile::open(suffixed(path, JOURNAL))?,
        })
    }

    fn contents(&mut self) -> Result<StoreContents, Failure> {
        Ok(StoreContents {
            main: self.main.digest()?,
            wal: self.wal.digest()?,
            journal: self.journal.digest()?,
        })
    }
}

/// Open this store's files before taking SQLite's write lock. Keep the
/// descriptors open until that lock is released: on Unix, closing any
/// descriptor for an inode can drop the process's SQLite locks on it.
struct StoreFile {
    path: PathBuf,
    file: Option<File>,
}

impl StoreFile {
    fn open(path: PathBuf) -> Result<Self, Failure> {
        let file = match File::open(&path) {
            Ok(file) => Some(file),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        Ok(Self { path, file })
    }

    fn digest(&mut self) -> Result<Option<StoreDigest>, Failure> {
        let stamp = file_stamp(&self.path)?;
        let Some(stamp) = stamp.filter(|file| file.len > 0) else {
            return Ok(None);
        };
        let file = self.file.as_mut().ok_or_else(changed)?;
        if standing::FileStamp::from_metadata(&file.metadata()?)? != stamp {
            return Err(changed());
        }
        file.rewind()?;
        let mut hash = Sha384::new();
        let mut buffer = [0; 8192];
        let mut contents = file.take(stamp.len);
        loop {
            let read = contents.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            hash.update(&buffer[..read]);
        }
        if contents.limit() != 0 || file_stamp(&self.path)?.as_ref() != Some(&stamp) {
            return Err(changed());
        }
        Ok(Some(hash.finalize().into()))
    }
}

fn changed() -> Failure {
    Failure(
        "the store changed while it was being carried; retry with other connections stopped"
            .to_owned(),
    )
}

/// Build each step from `from` on, each into a file of its own, and return
/// the last. The release's store is read and never written.
fn build_all(
    path: &Path,
    carried: &[Release],
    from: usize,
    current: &str,
    data_root: &dyn DataRoot,
) -> Result<Rebuilt, Failure> {
    let before = store_stamp(path)?;
    let snapshot = ReadingCopy::make(path)?;
    if store_stamp(path)? != before {
        return Err(changed());
    }
    let mut source = snapshot.store();
    let original = StoreFiles::open(&source)?.contents()?;
    let conn = snapshot.open()?;
    // The source may have changed since the initial classification. Let
    // SQLite recover the copy and check the schema that the step will read.
    if schema::fingerprint(&conn)? != schema::fingerprint_of(carried[from].definitions)? {
        return Err(changed());
    }
    if original.wal.is_some() {
        conn.query_row("PRAGMA journal_mode=DELETE", [], |row| {
            row.get::<_, String>(0)
        })?;
    }
    conn.close().map_err(|(_, error)| error)?;
    let main_after_recovery = if original.journal.is_some() && original.wal.is_none() {
        StoreFile::open(source.clone())?.digest()?
    } else {
        original.main
    };
    // The caller can address the store through an open directory. Log
    // the resolved name, keeping all I/O relative to that directory.
    let display_path = path.canonicalize().unwrap_or_else(|_| path.to_owned());
    for (index, release) in carried.iter().enumerate().skip(from) {
        let next = carried
            .get(index + 1)
            .map_or(current, |next| next.definitions);
        tracing::info!(
            store = %display_path.display(),
            release = release.version,
            "carrying the store forward from the schema this release shipped"
        );
        let target = transient(path, &index.to_string());
        build(&source, &target, next, release.step, data_root)?;
        if source != snapshot.store() {
            remove_store_files(&source)?;
        }
        source = target;
    }
    Ok(Rebuilt {
        path: source,
        original,
        main_after_recovery,
    })
}

/// Build `definitions` into `target` holding the rows of the store at
/// `source`, which is attached read-only.
fn build(
    source: &Path,
    target: &Path,
    definitions: &str,
    step: &Step,
    data_root: &dyn DataRoot,
) -> Result<(), Failure> {
    super::create_private_file(target)?;
    let conn = open_uri(target, "mode=rw")?;
    // Tables are filled in no particular order; every reference is checked
    // once all of them hold their rows.
    conn.execute_batch("PRAGMA foreign_keys=OFF;")?;
    // The private source is self-contained and no writer can change it.
    conn.execute(
        "ATTACH DATABASE ?1 AS previous",
        [standing::uri(source, "mode=ro&immutable=1")],
    )?;
    // The release's page size, which the switch's page-by-page copy into
    // its store needs.
    let page_size: i64 = conn.query_row("PRAGMA previous.page_size", [], |row| row.get(0))?;
    conn.execute_batch(&format!("PRAGMA main.page_size={page_size};"))?;
    let transaction = conn.unchecked_transaction()?;
    transaction.execute_batch(definitions)?;
    let copies = plan(&transaction, step)?;
    let triggers = set_triggers_aside(&transaction)?;
    // A row's own constraints may hold only once the step has decided what
    // copying by name cannot, so each is checked after the step.
    transaction.execute_batch("PRAGMA ignore_check_constraints=ON;")?;
    for copy in &copies {
        transaction.execute_batch(copy)?;
    }
    transaction.execute_batch(step.afterwards)?;
    if let Some(from_data_root) = step.from_data_root {
        from_data_root(&transaction, data_root)?;
    }
    transaction.execute_batch("PRAGMA ignore_check_constraints=OFF;")?;
    check_constraints(&transaction)?;
    rebuild_text_indexes(&transaction)?;
    for trigger in &triggers {
        transaction.execute_batch(trigger)?;
    }
    check_references(&transaction)?;
    transaction.commit()?;
    conn.execute_batch("DETACH DATABASE previous;")?;
    conn.close().map_err(|(_, error)| error)?;
    Ok(())
}

/// Replace the rows of the store at `path` with those of the store `built`,
/// in one transaction of the store's own.
///
/// Nothing beside the store is put back where this fails: the store's log
/// is left as it lies, holding every commit made to it, this attempt's
/// unsealed frames aside, which SQLite ignores. Putting back a copy of the
/// log taken before the store's write lock was held would lose a commit
/// another connection made in between.
fn switch(path: &Path, built: &Rebuilt) -> Result<(), Failure> {
    switch_watched(path, built, &mut |_| {})
}

/// How far [`switch_watched`] has gone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Switching {
    /// The store is open and nothing of it is written yet.
    Opened,
    /// Some of the built store's pages are written and none committed.
    Writing,
}

/// [`switch`], telling `watch` how far it has gone.
fn switch_watched(
    path: &Path,
    built: &Rebuilt,
    watch: &mut dyn FnMut(Switching),
) -> Result<(), Failure> {
    let mut files = StoreFiles::open(path)?;
    if files.contents()? != built.original {
        return Err(changed());
    }
    let mut conn = open_uri(path, "mode=rw")?;
    // No checkpoint writes the store's file before the commit, nor on the
    // close that follows a failure.
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
    conn.execute_batch("PRAGMA wal_autocheckpoint=0;")?;
    watch(Switching::Opened);
    let source = Connection::open_with_flags(
        standing::uri(&built.path, "mode=ro&immutable=1"),
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    {
        let backup = Backup::new(&source, &mut conn)?;
        // Take the destination's write lock before copying any pages.
        // A newer commit made after the rebuild now either prevents the
        // lock or changes the files we see under it.
        match backup.step(0)? {
            StepResult::More => {}
            other => {
                return Err(Failure(format!(
                    "the store was in use while it was being replaced ({other:?})"
                )));
            }
        }
        if files.main.digest()? != built.main_after_recovery
            || files.wal.digest()? != built.original.wal
        {
            return Err(changed());
        }
        loop {
            match backup.step(PAGES_A_STEP)? {
                StepResult::Done => break,
                StepResult::More => watch(Switching::Writing),
                other => {
                    return Err(Failure(format!(
                        "the store was in use while it was being replaced ({other:?})"
                    )));
                }
            }
        }
    }
    // The store is this build's from here on, and a failure in folding its
    // log into its file is not a failed switch.
    let folded = conn
        .set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, false)
        .and_then(|_| conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);"))
        .and_then(|()| conn.close().map_err(|(_, error)| error));
    if let Err(error) = folded {
        tracing::warn!(%error, "the carried store's log was not folded into its file");
    }
    Ok(())
}

/// The pages a switch copies between looks at how far it has gone.
const PAGES_A_STEP: std::ffi::c_int = 256;

/// Open the store file at `path` through a URI, so a path that is not UTF-8
/// or that reads as URI syntax names the file it is.
fn open_uri(path: &Path, access: &str) -> Result<Connection, Failure> {
    Ok(Connection::open_with_flags(
        standing::uri(path, access),
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?)
}

/// A file a carry builds while it runs, beside the store so a rename stays
/// within one filesystem.
fn transient(path: &Path, which: &str) -> PathBuf {
    suffixed(path, &format!(".carrying.{which}"))
}

/// Whether a file named as a carry names the files it builds is beside the
/// store at `path`: a carry is running, or one was cut off, or failed and
/// could not remove them, and no opening of the store has removed them
/// since. Only the names are read, so this says a carry may be under way,
/// never that one is.
pub(super) fn in_progress(path: &Path) -> bool {
    transient_files(path).is_ok_and(|files| !files.is_empty())
}

/// Remove every file a carry builds while it runs: those a carry cut off
/// left, or those a failed one built.
pub(super) fn discard_transient(path: &Path) -> Result<(), Failure> {
    for file in transient_files(path)? {
        remove_if_present(&file)?;
    }
    Ok(())
}

fn transient_files(path: &Path) -> Result<Vec<PathBuf>, Failure> {
    let directory = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let mut prefix = path.file_name().unwrap_or_default().to_owned();
    prefix.push(".carrying.");
    let prefix = prefix.as_encoded_bytes();
    let mut files = Vec::new();
    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        if entry.file_name().as_encoded_bytes().starts_with(prefix) {
            files.push(entry.path());
        }
    }
    Ok(files)
}

/// Remove a store file built while carrying, with any journal beside it.
fn remove_store_files(path: &Path) -> Result<(), Failure> {
    for suffix in ["", "-journal", "-wal", "-shm"] {
        remove_if_present(&suffixed(path, suffix))?;
    }
    Ok(())
}

fn remove_if_present(path: &Path) -> Result<(), Failure> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// A table that holds rows of its own: not a virtual table, nor the shadow
/// tables behind one.
struct Table {
    name: String,
    has_rowid: bool,
    columns: Vec<Column>,
}

struct Column {
    name: String,
    /// `NOT NULL` with no default: a row cannot be inserted without it.
    needs_value: bool,
}

impl Table {
    fn has(&self, column: &str) -> bool {
        self.columns.iter().any(|known| known.name == column)
    }
}

fn tables(conn: &Connection, schema: &str) -> Result<Vec<Table>, Failure> {
    let mut statement = conn.prepare(
        "SELECT name, wr = 0 FROM pragma_table_list
         WHERE schema = ?1 AND type = 'table' AND substr(name, 1, 7) <> 'sqlite_'
         ORDER BY name",
    )?;
    let named = statement
        .query_map([schema], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<Vec<(String, bool)>, _>>()?;
    // `table_info` lists the columns a row is inserted with, and so leaves
    // out a generated column.
    let mut statement = conn.prepare(
        "SELECT name, \"notnull\" AND dflt_value IS NULL FROM pragma_table_info(?1, ?2)",
    )?;
    named
        .into_iter()
        .map(|(name, has_rowid)| {
            let columns = statement
                .query_map([name.as_str(), schema], |row| {
                    Ok(Column {
                        name: row.get(0)?,
                        needs_value: row.get(1)?,
                    })
                })?
                .collect::<Result<_, _>>()?;
            Ok(Table {
                name,
                has_rowid,
                columns,
            })
        })
        .collect()
}

/// The statement that fills each table of the next form from the store being
/// carried, or every difference between the two forms that `step` leaves
/// undecided or names wrongly.
fn plan(conn: &Connection, step: &Step) -> Result<Vec<String>, Failure> {
    let next = tables(conn, "main")?;
    let previous = tables(conn, "previous")?;
    let mut undecided = Vec::new();
    let mut copies = Vec::new();
    // Each previous table any table of the next reads from, with every
    // column read from it by any of them: a table split in two leaves behind
    // only what neither half reads.
    let mut read: BTreeMap<&str, Vec<&str>> = BTreeMap::new();

    for table in &next {
        let renamed = step
            .renamed_tables
            .iter()
            .find(|renamed| renamed.table == table.name);
        let source = renamed.map_or(table.name.as_str(), |renamed| renamed.was);
        let Some(source) = previous.iter().find(|previous| previous.name == source) else {
            if let Some(renamed) = renamed {
                undecided.push(format!(
                    "`renamed_tables` fills {} from {}, which the previous form does not hold",
                    table.name, renamed.was
                ));
            }
            continue;
        };
        let read = read.entry(source.name.as_str()).or_default();

        let mut into = Vec::new();
        let mut from = Vec::new();
        if table.has_rowid && source.has_rowid {
            into.push("rowid".to_owned());
            from.push("rowid".to_owned());
        }
        for column in &table.columns {
            let computed = step
                .values
                .iter()
                .find(|value| value.table == table.name && value.column == column.name);
            let renamed = step
                .renamed_columns
                .iter()
                .find(|renamed| renamed.table == table.name && renamed.column == column.name);
            let namesake = renamed.map_or(column.name.as_str(), |renamed| renamed.was);
            if source.has(namesake) {
                read.push(namesake);
            }
            let value = match (computed, renamed) {
                (Some(computed), _) => format!("({})", computed.value),
                (None, _) if source.has(namesake) => quoted(namesake),
                (None, Some(renamed)) => {
                    undecided.push(format!(
                        "`renamed_columns` fills {}.{} from {}.{}, which the previous form does not hold",
                        table.name, column.name, source.name, renamed.was
                    ));
                    continue;
                }
                (None, None) if column.needs_value => {
                    undecided.push(format!(
                        "{}.{} is NOT NULL with no default and the previous form has no such column: give its value in `values`, or name the column it was in `renamed_columns`",
                        table.name, column.name
                    ));
                    continue;
                }
                // A column the previous form lacks takes its default.
                (None, None) => continue,
            };
            into.push(quoted(&column.name));
            from.push(value);
        }
        copies.push(format!(
            "INSERT INTO main.{} ({}) SELECT {} FROM previous.{};",
            quoted(&table.name),
            into.join(", "),
            from.join(", "),
            quoted(&source.name)
        ));
    }
    // What of the previous form no table or column of the next takes.
    let left: Vec<String> = previous
        .iter()
        .flat_map(|table| match read.get(table.name.as_str()) {
            None => vec![table.name.clone()],
            Some(read) => table
                .columns
                .iter()
                .filter(|column| !read.contains(&column.name.as_str()))
                .map(|column| format!("{}.{}", table.name, column.name))
                .collect(),
        })
        .collect();

    for what in &left {
        if !step.left_behind.iter().any(|entry| entry.what == what) {
            undecided.push(format!(
                "{what} of the previous form is carried nowhere: rename it, or say in `left_behind` why its data is not lost"
            ));
        }
    }
    for entry in step.left_behind {
        if !left.iter().any(|what| what == entry.what) {
            undecided.push(format!(
                "`left_behind` names {}, which the previous form does not leave behind",
                entry.what
            ));
        }
    }
    for value in step.values {
        if !next
            .iter()
            .any(|table| table.name == value.table && table.has(value.column))
        {
            undecided.push(format!(
                "`values` names {}.{}, which the next form does not hold",
                value.table, value.column
            ));
        }
    }
    for renamed in step.renamed_columns {
        if !next
            .iter()
            .any(|table| table.name == renamed.table && table.has(renamed.column))
        {
            undecided.push(format!(
                "`renamed_columns` names {}.{}, which the next form does not hold",
                renamed.table, renamed.column
            ));
        }
    }
    for renamed in step.renamed_tables {
        if !next.iter().any(|table| table.name == renamed.table) {
            undecided.push(format!(
                "`renamed_tables` names {}, which the next form does not hold",
                renamed.table
            ));
        }
    }
    for (name, definition) in virtual_tables(conn)? {
        if !definition.contains("content=") {
            undecided.push(format!(
                "the virtual table {name} keeps rows of its own, and carrying copies none: only an index over another table's rows is rebuilt"
            ));
        }
    }

    if undecided.is_empty() {
        return Ok(copies);
    }
    Err(Failure(format!(
        "the release's step leaves these undecided:\n- {}",
        undecided.join("\n- ")
    )))
}

fn quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// The next form's virtual tables, each with its definition.
fn virtual_tables(conn: &Connection) -> Result<Vec<(String, String)>, Failure> {
    let mut statement = conn.prepare(
        "SELECT name, sql FROM main.sqlite_schema
         WHERE type = 'table' AND sql LIKE 'CREATE VIRTUAL TABLE%' ORDER BY name",
    )?;
    let tables = statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<_, _>>()?;
    Ok(tables)
}

/// Drop every trigger of the next form and return their definitions, to be
/// run again once the rows are in: a trigger records or indexes a row as it
/// is first written, which a carried row already was.
fn set_triggers_aside(conn: &Connection) -> Result<Vec<String>, Failure> {
    let mut statement = conn
        .prepare("SELECT name, sql FROM main.sqlite_schema WHERE type = 'trigger' ORDER BY name")?;
    let triggers = statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<Vec<(String, String)>, _>>()?;
    triggers
        .into_iter()
        .map(|(name, definition)| {
            conn.execute_batch(&format!("DROP TRIGGER main.{};", quoted(&name)))?;
            Ok(definition)
        })
        .collect()
}

fn rebuild_text_indexes(conn: &Connection) -> Result<(), Failure> {
    for (name, _) in virtual_tables(conn)? {
        let name = quoted(&name);
        conn.execute_batch(&format!(
            "INSERT INTO main.{name} ({name}) VALUES ('rebuild');"
        ))?;
    }
    Ok(())
}

/// Fail where a carried row refers to a row that was not carried.
/// Fail where a carried row breaks a constraint of the next form that the
/// step left undecided.
fn check_constraints(conn: &Connection) -> Result<(), Failure> {
    let mut statement = conn.prepare("PRAGMA main.quick_check")?;
    let mut broken = statement
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    if broken == ["ok"] {
        return Ok(());
    }
    broken.sort();
    broken.dedup();
    Err(Failure(format!(
        "carried rows break the next form's constraints: {}",
        broken.join("; ")
    )))
}

fn check_references(conn: &Connection) -> Result<(), Failure> {
    let mut statement = conn.prepare("PRAGMA main.foreign_key_check")?;
    let mut broken = statement
        .query_map([], |row| {
            Ok(format!(
                "{} (to {})",
                row.get::<_, String>(0)?,
                row.get::<_, String>(2)?
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    if broken.is_empty() {
        return Ok(());
    }
    let rows = broken.len();
    broken.sort();
    broken.dedup();
    Err(Failure(format!(
        "{rows} carried rows refer to rows that were not carried, in {}",
        broken.join(", ")
    )))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};

    use rusqlite::Connection;
    use swage_config::ModelCatalogConfig;
    use swage_core::{ScopeLocation, StorageError};

    use super::super::SqliteStorage;
    use super::super::release_steps::{
        ColumnValue, DataRoot, LeftBehind, NoDataRoot, Release, RenamedColumn, RenamedTable, Step,
    };
    use super::{Switching, build_all, forward_to, switch, switch_watched};

    // A small store in two forms, differing in each way a step decides.
    const PREVIOUS: &str = "
        CREATE TABLE notes (
            id     TEXT NOT NULL PRIMARY KEY,
            body   TEXT NOT NULL,
            colour TEXT,
            draft  INTEGER NOT NULL DEFAULT 0
        );
        CREATE TABLE labels (
            note_id TEXT NOT NULL REFERENCES notes(id),
            label   TEXT NOT NULL
        );
        CREATE TABLE search_cache (query TEXT NOT NULL, note_ids TEXT NOT NULL);
    ";
    const NEXT: &str = "
        CREATE TABLE notes (
            id         TEXT NOT NULL PRIMARY KEY,
            text       TEXT NOT NULL,
            colour     TEXT NOT NULL DEFAULT 'plain',
            written_at TEXT NOT NULL,
            pinned     INTEGER NOT NULL DEFAULT 0
        );
        CREATE TABLE tags (
            note_id TEXT NOT NULL REFERENCES notes(id),
            label   TEXT NOT NULL
        );
        CREATE TABLE note_events (note_id TEXT NOT NULL, event TEXT NOT NULL);
        CREATE TRIGGER notes_written AFTER INSERT ON notes BEGIN
            INSERT INTO note_events VALUES (NEW.id, 'written');
        END;
        CREATE VIRTUAL TABLE notes_fts USING fts5(text, content='notes', content_rowid='rowid');
        CREATE TRIGGER notes_indexed AFTER INSERT ON notes BEGIN
            INSERT INTO notes_fts (rowid, text) VALUES (NEW.rowid, NEW.text);
        END;
    ";
    const STEP: Step = Step {
        renamed_tables: &[RenamedTable {
            table: "tags",
            was: "labels",
        }],
        renamed_columns: &[RenamedColumn {
            table: "notes",
            column: "text",
            was: "body",
        }],
        values: &[
            ColumnValue {
                table: "notes",
                column: "colour",
                value: "coalesce(colour, 'plain')",
            },
            ColumnValue {
                table: "notes",
                column: "written_at",
                value: "'2026-01-01T00:00:00Z'",
            },
        ],
        left_behind: &[
            LeftBehind {
                what: "notes.draft",
                because: "a draft is carried as a 'draft' tag by `afterwards`",
            },
            LeftBehind {
                what: "search_cache",
                because: "derived from notes, and filled again as searches run",
            },
        ],
        afterwards: "INSERT INTO tags (note_id, label)
                     SELECT id, 'draft' FROM previous.notes WHERE draft = 1;",
        from_data_root: None,
    };

    /// [`STEP`], which then tags every note with the model the data root
    /// offers by default.
    const STEP_FROM_DATA_ROOT: Step = Step {
        from_data_root: Some(|conn, data_root| {
            let models = data_root
                .catalogue_config(&ScopeLocation::General, "writer")
                .map_err(super::Failure)?;
            conn.execute(
                "INSERT INTO tags (note_id, label) SELECT id, ?1 FROM notes",
                [models.models.default],
            )?;
            Ok(())
        }),
        ..STEP
    };

    /// A data root whose configuration offers one default model.
    struct Offers(&'static str);

    impl DataRoot for Offers {
        fn catalogue_config(
            &self,
            _: &ScopeLocation,
            _: &str,
        ) -> Result<swage_config::ResolvedConfig, String> {
            Ok(swage_config::ResolvedConfig {
                models: ModelCatalogConfig {
                    default: self.0.into(),
                    ..Default::default()
                },
                ..Default::default()
            })
        }

        fn managed_secret_key(&self) -> Result<Option<String>, String> {
            Ok(None)
        }

        fn skill_bundle_digests(
            &self,
            _: &str,
        ) -> Result<Option<super::super::release_steps::SkillBundleDigests>, String> {
            Ok(None)
        }
    }

    const MADE_BY: &[Release] = &[Release {
        version: "0.0.1-test",
        definitions: PREVIOUS,
        step: &STEP,
    }];

    const PREVIOUS_ROWS: &str = "
        INSERT INTO notes (id, body, colour, draft) VALUES
            ('first', 'buy flour', NULL, 0),
            ('removed', 'never mind', NULL, 0),
            ('third', 'ring the plumber', 'red', 1);
        DELETE FROM notes WHERE id = 'removed';
        INSERT INTO labels VALUES ('first', 'shopping');
        INSERT INTO search_cache VALUES ('flour', '[\"first\"]');
    ";

    /// A store in `root` built from `definitions` holding `rows`, left as a
    /// killed gateway leaves it when `killed`: the write-ahead log holding
    /// every row, beside the `-shm` file. Otherwise in its one file.
    fn store_in(root: &Path, definitions: &str, rows: &str, killed: bool) -> PathBuf {
        let building = tempfile::tempdir().unwrap();
        let conn = Connection::open(building.path().join("swage.db")).unwrap();
        conn.execute_batch("PRAGMA journal_mode=WAL;").unwrap();
        conn.execute_batch(definitions).unwrap();
        conn.execute_batch(rows).unwrap();
        if !killed {
            drop(conn);
        }
        for (name, _) in files(building.path()) {
            std::fs::copy(building.path().join(&name), root.join(&name)).unwrap();
        }
        root.join("swage.db")
    }

    fn previous_store() -> (tempfile::TempDir, PathBuf) {
        let directory = tempfile::tempdir().unwrap();
        let path = store_in(directory.path(), PREVIOUS, PREVIOUS_ROWS, false);
        (directory, path)
    }

    fn column<T: rusqlite::types::FromSql>(conn: &Connection, query: &str) -> Vec<T> {
        let mut statement = conn.prepare(query).unwrap();
        statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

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

    fn file_names(directory: &Path) -> Vec<String> {
        files(directory).into_keys().collect()
    }

    fn reason(error: StorageError) -> String {
        match error {
            StorageError::SchemaFailed(reason) => reason,
            other => panic!("expected a failed carry, got {other:?}"),
        }
    }

    #[test]
    fn a_carried_store_holds_the_rows_in_the_next_form() {
        let (directory, path) = previous_store();

        forward_to(&path, MADE_BY, 0, NEXT, &NoDataRoot)
            .expect("the step decides every difference");

        assert_eq!(file_names(directory.path()), ["swage.db"]);
        let conn = Connection::open(&path).unwrap();
        assert_eq!(
            column::<String>(
                &conn,
                "SELECT rowid || ' ' || text || ' ' || colour || ' ' || written_at || ' ' || pinned
                 FROM notes ORDER BY rowid"
            ),
            [
                "1 buy flour plain 2026-01-01T00:00:00Z 0",
                "3 ring the plumber red 2026-01-01T00:00:00Z 0",
            ],
            "renamed, computed and defaulted columns, under the rowids the rows had"
        );
        assert_eq!(
            column::<String>(&conn, "SELECT note_id || ' ' || label FROM tags ORDER BY 1"),
            ["first shopping", "third draft"],
            "the renamed table's rows, and the rows `afterwards` adds"
        );
        assert_eq!(
            column::<String>(
                &conn,
                "SELECT text FROM notes_fts WHERE notes_fts MATCH 'plumber'"
            ),
            ["ring the plumber"],
            "the full-text index covers the carried rows"
        );
        assert!(
            column::<String>(&conn, "SELECT event FROM note_events").is_empty(),
            "no trigger ran on a carried row"
        );
        conn.execute_batch(
            "INSERT INTO notes (id, text, written_at) VALUES ('new', 'post the letter', 'now');",
        )
        .unwrap();
        assert_eq!(
            column::<String>(&conn, "SELECT note_id FROM note_events"),
            ["new"],
            "the triggers are in place for rows written from here on"
        );
    }

    #[test]
    fn a_step_that_leaves_a_difference_undecided_carries_nothing() {
        let (directory, path) = previous_store();
        let before = files(directory.path());
        let by_name = &[Release {
            step: &Step::BY_NAME,
            ..MADE_BY[0]
        }];

        let reason = reason(
            forward_to(&path, by_name, 0, NEXT, &NoDataRoot)
                .expect_err("names alone do not decide it"),
        );

        for undecided in [
            "notes.text is NOT NULL with no default",
            "notes.written_at is NOT NULL with no default",
            "notes.body of the previous form is carried nowhere",
            "notes.draft of the previous form is carried nowhere",
            "labels of the previous form is carried nowhere",
            "search_cache of the previous form is carried nowhere",
        ] {
            assert!(reason.contains(undecided), "{undecided}: {reason}");
        }
        assert!(
            files(directory.path()) == before,
            "every file keeps its bytes, and nothing else is left"
        );
    }

    /// A step that reads the data root is stopped by a question the data
    /// root cannot answer, with the release's store as it was, and carries
    /// the same rows once it can.
    #[test]
    fn a_step_the_data_root_cannot_answer_leaves_the_store_to_be_carried_again() {
        let (directory, path) = previous_store();
        let before = files(directory.path());
        let asks = &[Release {
            step: &STEP_FROM_DATA_ROOT,
            ..MADE_BY[0]
        }];

        let reason = reason(
            forward_to(&path, asks, 0, NEXT, &NoDataRoot).expect_err("nothing answers the step"),
        );

        assert!(reason.contains("no data root to read"), "{reason}");
        assert!(
            files(directory.path()) == before,
            "every file keeps its bytes, and nothing else is left"
        );

        forward_to(&path, asks, 0, NEXT, &Offers("house-model")).expect("the data root answers");

        let conn = Connection::open(&path).unwrap();
        assert_eq!(
            column::<String>(&conn, "SELECT note_id || ' ' || label FROM tags ORDER BY 1"),
            [
                "first house-model",
                "first shopping",
                "third draft",
                "third house-model",
            ],
            "the rows `afterwards` left, and the rows built from the data root's answer"
        );
    }

    /// A constraint of the next form that copying by name breaks holds once
    /// the step has rewritten the rows it concerns, and stops the carry
    /// where the step leaves a row breaking it.
    #[test]
    fn a_rows_constraint_is_checked_after_the_step_decides_its_rows() {
        let checked = NEXT.replace(
            "pinned     INTEGER NOT NULL DEFAULT 0\n",
            "pinned     INTEGER NOT NULL DEFAULT 0,\n            CHECK (length(text) > 9)\n",
        );
        assert_ne!(checked, NEXT, "the next form takes the constraint");
        let (directory, path) = previous_store();
        let before = files(directory.path());

        let reason = reason(
            forward_to(&path, MADE_BY, 0, &checked, &NoDataRoot)
                .expect_err("'buy flour' is too short for the next form"),
        );

        assert!(
            reason.contains("CHECK constraint failed in notes"),
            "{reason}"
        );
        assert!(
            files(directory.path()) == before,
            "every file keeps its bytes, and nothing else is left"
        );

        let lengthens = &[Release {
            step: &Step {
                from_data_root: Some(|conn, _| {
                    conn.execute(
                        "UPDATE notes SET text = text || ' (carried)' WHERE length(text) <= 9",
                        [],
                    )?;
                    Ok(())
                }),
                ..STEP
            },
            ..MADE_BY[0]
        }];
        forward_to(&path, lengthens, 0, &checked, &NoDataRoot).expect("the step mends the row");

        let conn = Connection::open(&path).unwrap();
        assert_eq!(
            column::<String>(&conn, "SELECT text FROM notes ORDER BY id"),
            ["buy flour (carried)", "ring the plumber"]
        );
    }

    #[test]
    fn a_step_entry_that_names_nothing_is_reported() {
        let (_directory, path) = previous_store();
        let wrong = &[Release {
            step: &Step {
                left_behind: &[LeftBehind {
                    what: "notes.colour",
                    because: "still carried by name, so this entry is wrong",
                }],
                ..STEP
            },
            ..MADE_BY[0]
        }];

        let reason =
            reason(forward_to(&path, wrong, 0, NEXT, &NoDataRoot).expect_err("an entry is wrong"));

        assert!(
            reason.contains("`left_behind` names notes.colour"),
            "{reason}"
        );
        assert!(reason.contains("notes.draft of the previous form is carried nowhere"));
    }

    /// A table split in two leaves behind only what neither half reads.
    #[test]
    fn a_table_split_in_two_names_nothing_left_behind() {
        let directory = tempfile::tempdir().unwrap();
        let previous = "CREATE TABLE people (id TEXT PRIMARY KEY, name TEXT, email TEXT);";
        let path = store_in(
            directory.path(),
            previous,
            "INSERT INTO people VALUES ('ann', 'Ann', 'ann@example.org');",
            false,
        );
        let split = &[Release {
            version: "0.0.1-test",
            definitions: previous,
            step: &Step {
                renamed_tables: &[RenamedTable {
                    table: "contacts",
                    was: "people",
                }],
                ..Step::BY_NAME
            },
        }];

        forward_to(
            &path,
            split,
            0,
            "CREATE TABLE people (id TEXT PRIMARY KEY, name TEXT);
             CREATE TABLE contacts (id TEXT PRIMARY KEY, email TEXT);",
            &NoDataRoot,
        )
        .expect("each column is read by one half");

        let conn = Connection::open(&path).unwrap();
        assert_eq!(
            column::<String>(
                &conn,
                "SELECT name || ' ' || email FROM people JOIN contacts USING (id)"
            ),
            ["Ann ann@example.org"]
        );
    }

    /// The form between the two steps below: notes gain a column.
    const MIDDLE: &str = "
        CREATE TABLE notes (
            id     TEXT NOT NULL PRIMARY KEY,
            body   TEXT NOT NULL,
            colour TEXT,
            draft  INTEGER NOT NULL DEFAULT 0,
            seen   INTEGER NOT NULL DEFAULT 0
        );
        CREATE TABLE labels (
            note_id TEXT NOT NULL REFERENCES notes(id),
            label   TEXT NOT NULL
        );
        CREATE TABLE search_cache (query TEXT NOT NULL, note_ids TEXT NOT NULL);
    ";

    /// A store two steps behind whose second step fails once its rows are
    /// copied, and whose newest rows only its log holds, keeps every byte
    /// its release wrote, and the next attempt finds no file of this one.
    #[test]
    fn a_carry_whose_later_step_fails_late_leaves_every_byte_the_release_wrote() {
        let directory = tempfile::tempdir().unwrap();
        let path = store_in(directory.path(), PREVIOUS, PREVIOUS_ROWS, true);
        let before = files(directory.path());
        assert_eq!(before.len(), 3, "the store, its log and its -shm file");
        let two_steps = &[
            Release {
                version: "0.0.1-test",
                definitions: PREVIOUS,
                step: &Step::BY_NAME,
            },
            Release {
                version: "0.0.2-test",
                definitions: MIDDLE,
                step: &Step {
                    left_behind: &[
                        LeftBehind {
                            what: "notes.draft",
                            because: "carried as a tag",
                        },
                        LeftBehind {
                            what: "notes.seen",
                            because: "not kept",
                        },
                        LeftBehind {
                            what: "search_cache",
                            because: "derived",
                        },
                    ],
                    // A reference to a note that was never carried, which
                    // only the check of references once every row is in finds.
                    afterwards: "INSERT INTO tags (note_id, label) VALUES ('gone', 'x');",
                    ..STEP
                },
            },
        ];

        let reason = reason(
            forward_to(&path, two_steps, 0, NEXT, &NoDataRoot)
                .expect_err("the second step breaks a reference"),
        );

        assert!(reason.contains("release 0.0.1-test"), "{reason}");
        assert!(
            reason.contains("refer to rows that were not carried"),
            "{reason}"
        );
        assert!(
            files(directory.path()) == before,
            "the store, its log and its -shm file keep their bytes, and nothing else is left"
        );
    }

    /// Rows a killed gateway left only in the log are carried, and the log
    /// is not left beside the carried store.
    #[test]
    fn rows_only_the_log_holds_are_carried() {
        let directory = tempfile::tempdir().unwrap();
        let path = store_in(directory.path(), PREVIOUS, PREVIOUS_ROWS, true);

        forward_to(&path, MADE_BY, 0, NEXT, &NoDataRoot).expect("carried");

        assert_eq!(file_names(directory.path()), ["swage.db"]);
        let conn = Connection::open(&path).unwrap();
        assert_eq!(
            column::<String>(&conn, "SELECT id FROM notes ORDER BY id"),
            ["first", "third"]
        );
    }

    /// A data root on a path that is not UTF-8 is carried like any other.
    #[cfg(unix)]
    #[test]
    fn a_store_on_a_path_that_is_not_utf8_is_carried() {
        use std::os::unix::ffi::OsStrExt;
        let directory = tempfile::tempdir().unwrap();
        let root = directory
            .path()
            .join(std::ffi::OsStr::from_bytes(b"root \xff #1?"));
        std::fs::create_dir(&root).unwrap();
        let path = store_in(&root, PREVIOUS, PREVIOUS_ROWS, true);

        forward_to(&path, MADE_BY, 0, NEXT, &NoDataRoot).expect("carried");

        let conn = Connection::open(&path).unwrap();
        assert_eq!(column::<i64>(&conn, "SELECT COUNT(*) FROM notes"), [2]);
    }

    // A release whose form is this build's but for one table, as a store a
    // schema change would meet, carried through the store's own opening.
    const RELEASE_FORM: &str = concat!(
        include_str!("schema.sql"),
        "CREATE TABLE retired_notes (id TEXT NOT NULL PRIMARY KEY, topic_id TEXT REFERENCES topics(id));"
    );
    const RELEASE_ROWS: &str = "
        INSERT INTO topics (id, name, is_general, slug, created_at, updated_at)
        VALUES ('topic-general', 'general', 1, 'general', '2026-12-01T09:00:00Z', '2026-12-01T09:00:00Z');
        INSERT INTO retired_notes VALUES ('old', 'topic-general');
        INSERT INTO sessions (id, topic_id, agent_id, created_at, updated_at)
        VALUES ('session-1', 'topic-general', 'agent-1', '2026-12-01T09:01:00Z', '2026-12-01T09:01:00Z');
    ";
    const RETIRED: &[LeftBehind] = &[LeftBehind {
        what: "retired_notes",
        because: "no longer kept",
    }];
    const RELEASE: &[Release] = &[Release {
        version: "0.0.9-test",
        definitions: RELEASE_FORM,
        step: &Step {
            left_behind: RETIRED,
            ..Step::BY_NAME
        },
    }];

    async fn sessions(storage: &SqliteStorage) -> Vec<String> {
        storage
            .with_conn(|conn| {
                let mut statement = conn.prepare("SELECT id FROM sessions ORDER BY id")?;
                statement.query_map([], |row| row.get(0))?.collect()
            })
            .await
            .unwrap()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn opening_a_store_in_a_release_form_carries_it_with_the_rows_its_log_holds() {
        let directory = tempfile::tempdir().unwrap();
        let path = store_in(directory.path(), RELEASE_FORM, RELEASE_ROWS, true);

        let storage =
            SqliteStorage::open_among(&path, RELEASE, &NoDataRoot).expect("carried on opening");

        assert_eq!(sessions(&storage).await, ["session-1"]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn opening_a_store_whose_step_fails_late_leaves_its_bytes() {
        let directory = tempfile::tempdir().unwrap();
        let path = store_in(directory.path(), RELEASE_FORM, RELEASE_ROWS, true);
        let before = files(directory.path());
        const FAILING: &[Release] = &[Release {
            version: RELEASE[0].version,
            definitions: RELEASE_FORM,
            step: &Step {
                left_behind: RETIRED,
                afterwards: "INSERT INTO sessions (id, topic_id, agent_id, created_at, updated_at)
                             VALUES ('stray', 'no-topic', 'agent-1', 'x', 'x');",
                ..Step::BY_NAME
            },
        }];

        let error = SqliteStorage::open_among(&path, FAILING, &NoDataRoot)
            .err()
            .expect("refused");

        assert!(reason(error).contains("its contents are unchanged"));
        assert!(
            files(directory.path()) == before,
            "every file keeps its bytes, and nothing else is left"
        );
    }

    /// A switch that fails, here because another connection holds the
    /// store's write lock, leaves the store's file and its log with their
    /// bytes, and its rows as the release wrote them.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_switch_that_fails_leaves_the_store_and_its_log_as_they_lie() {
        let directory = tempfile::tempdir().unwrap();
        let path = store_in(directory.path(), RELEASE_FORM, RELEASE_ROWS, true);
        let built = build_all(&path, RELEASE, 0, super::schema::SCHEMA, &NoDataRoot)
            .map_err(|super::Failure(reason)| reason)
            .unwrap();
        let writer = Connection::open(&path).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE;").unwrap();
        let store_and_log = || -> BTreeMap<_, _> {
            files(directory.path())
                .into_iter()
                .filter(|(name, _)| name == "swage.db" || name == "swage.db-wal")
                .collect()
        };
        let before = store_and_log();

        let super::Failure(reason) = switch(&path, &built).expect_err("the store is locked");

        assert!(reason.contains("in use"), "{reason}");
        assert!(
            store_and_log() == before,
            "the store and its log keep their bytes"
        );
        writer.execute_batch("ROLLBACK;").unwrap();
        drop(writer);
        let release = Connection::open(&path).unwrap();
        assert_eq!(
            column::<String>(&release, "SELECT id FROM retired_notes"),
            ["old"],
            "the release's rows, the log's included"
        );
    }

    /// A commit another connection makes once the switch has the store
    /// open, as a release's gateway that holds nothing on its data root
    /// may, is in the store when the switch is then refused.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_refused_switch_keeps_a_commit_made_while_it_ran() {
        let directory = tempfile::tempdir().unwrap();
        let path = store_in(directory.path(), RELEASE_FORM, RELEASE_ROWS, true);
        let built = build_all(&path, RELEASE, 0, super::schema::SCHEMA, &NoDataRoot)
            .map_err(|super::Failure(reason)| reason)
            .unwrap();
        let writer = Connection::open(&path).unwrap();

        let log = directory.path().join("swage.db-wal");
        let mut committed_log = None;
        let refused = switch_watched(&path, &built, &mut |stage| {
            if stage == Switching::Opened {
                writer
                    .execute_batch(
                        "INSERT INTO retired_notes (id) VALUES ('during');
                         BEGIN IMMEDIATE;",
                    )
                    .unwrap();
                committed_log = Some(std::fs::read(&log).unwrap());
            }
        });

        assert!(refused.is_err(), "the store is locked");
        assert_eq!(std::fs::read(&log).unwrap(), committed_log.unwrap());
        writer.execute_batch("ROLLBACK;").unwrap();
        assert_eq!(
            column::<String>(&writer, "SELECT id FROM retired_notes ORDER BY id"),
            ["during", "old"],
            "the commit made during the attempt is kept"
        );
    }

    #[test]
    fn a_store_whose_schema_changed_after_classification_is_left_as_it_is() {
        let directory = tempfile::tempdir().unwrap();
        let path = store_in(directory.path(), RELEASE_FORM, RELEASE_ROWS, false);
        assert_eq!(
            super::standing::read(&path, RELEASE).unwrap(),
            super::standing::Standing::ReleaseSchema(0)
        );
        let writer = Connection::open(&path).unwrap();
        writer
            .execute_batch("CREATE INDEX added_after_look ON topics(name);")
            .unwrap();
        drop(writer);
        let before = files(directory.path());

        let error = forward_to(&path, RELEASE, 0, super::schema::SCHEMA, &NoDataRoot).unwrap_err();
        assert!(reason(error).contains("the store changed"));
        assert!(
            files(directory.path()) == before,
            "the changed store keeps its bytes"
        );
    }

    #[test]
    fn a_commit_after_rebuilding_cannot_be_overwritten() {
        let directory = tempfile::tempdir().unwrap();
        let path = store_in(directory.path(), RELEASE_FORM, RELEASE_ROWS, false);
        let writer = Connection::open(&path).unwrap();
        writer.execute_batch("PRAGMA journal_mode=WAL;").unwrap();
        writer
            .execute_batch("INSERT INTO retired_notes (id) VALUES ('before-build');")
            .unwrap();
        let built = build_all(&path, RELEASE, 0, super::schema::SCHEMA, &NoDataRoot)
            .map_err(|super::Failure(reason)| reason)
            .unwrap();

        let log = directory.path().join("swage.db-wal");
        let mut committed_log = None;
        let super::Failure(reason) = switch_watched(&path, &built, &mut |stage| {
            if stage == Switching::Opened {
                writer
                    .execute_batch("INSERT INTO retired_notes (id) VALUES ('after-build');")
                    .unwrap();
                committed_log = Some(std::fs::read(&log).unwrap());
            }
        })
        .expect_err("the rebuilt copy is stale");

        assert!(reason.contains("the store changed"), "{reason}");
        assert_eq!(std::fs::read(&log).unwrap(), committed_log.unwrap());
        assert_eq!(
            column::<String>(&writer, "SELECT id FROM retired_notes ORDER BY id"),
            ["after-build", "before-build", "old"]
        );
    }

    #[test]
    fn a_switch_cut_off_in_rollback_mode_is_read_through_its_journal() {
        let directory = tempfile::tempdir().unwrap();
        let cut_off = tempfile::tempdir().unwrap();
        let path = directory.path().join("swage.db");
        let original = Connection::open(&path).unwrap();
        original.execute_batch(RELEASE_FORM).unwrap();
        original.execute_batch(RELEASE_ROWS).unwrap();
        original
            .execute_batch(
                "WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM n WHERE x < 20000)
             INSERT INTO topics (id, name, slug, created_at, updated_at)
             SELECT 'filler-' || x, hex(zeroblob(200)) || x, 'filler-' || x, 'now', 'now'
             FROM n;",
            )
            .unwrap();
        drop(original);
        let main_before = std::fs::read(&path).unwrap();
        let built = build_all(&path, RELEASE, 0, super::schema::SCHEMA, &NoDataRoot)
            .map_err(|super::Failure(reason)| reason)
            .unwrap();
        let journal = directory.path().join("swage.db-journal");
        let mut taken = false;
        switch_watched(&path, &built, &mut |stage| {
            if stage == Switching::Writing && !taken && std::fs::read(&path).unwrap() != main_before
            {
                std::fs::copy(&path, cut_off.path().join("swage.db")).unwrap();
                std::fs::copy(&journal, cut_off.path().join("swage.db-journal")).unwrap();
                taken = true;
            }
        })
        .map_err(|super::Failure(reason)| reason)
        .unwrap();
        assert!(taken, "the switch reached the main file before committing");
        let before = files(cut_off.path());
        let cut_off_path = cut_off.path().join("swage.db");
        assert_eq!(
            super::standing::read(&cut_off_path, RELEASE).unwrap(),
            super::standing::Standing::ReleaseSchema(0)
        );
        assert_eq!(files(cut_off.path()), before);
        forward_to(
            &cut_off_path,
            RELEASE,
            0,
            super::schema::SCHEMA,
            &NoDataRoot,
        )
        .map_err(|error| error.to_string())
        .unwrap();
        let recovered = Connection::open(&cut_off_path).unwrap();
        assert_eq!(
            column::<i64>(&recovered, "SELECT count(*) FROM topics"),
            [20001]
        );
    }

    /// A switch cut off once it has begun to write into the store's log
    /// leaves files the release reads as it left them: the frames the switch
    /// wrote are never sealed, and a read of the store and its log, index
    /// included, finds the release's schema and rows.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_switch_cut_off_while_it_writes_leaves_the_release_its_rows() {
        let directory = tempfile::tempdir().unwrap();
        // More pages than a connection's cache holds, so the switch's pages
        // reach the log before it commits.
        let rows = format!(
            "{RELEASE_ROWS}
             WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM n WHERE x < 20000)
             INSERT INTO topics (id, name, is_general, slug, created_at, updated_at)
             SELECT 'filler-' || x, 'filler ' || x || hex(zeroblob(200)), 0, 'filler-' || x,
                    '2026-12-01T09:00:00Z', '2026-12-01T09:00:00Z'
             FROM n;"
        );
        let path = store_in(directory.path(), RELEASE_FORM, &rows, true);
        let built = build_all(&path, RELEASE, 0, super::schema::SCHEMA, &NoDataRoot)
            .map_err(|super::Failure(reason)| reason)
            .unwrap();
        let log = directory.path().join("swage.db-wal");
        let log_before = std::fs::metadata(&log).unwrap().len();
        let cut_off = tempfile::tempdir().unwrap();
        let mut taken = false;

        switch_watched(&path, &built, &mut |stage| {
            let written = std::fs::metadata(&log).unwrap().len() > log_before;
            if stage == Switching::Writing && written && !taken {
                // The files as a kill at this moment leaves them.
                for name in ["swage.db", "swage.db-wal", "swage.db-shm"] {
                    std::fs::copy(directory.path().join(name), cut_off.path().join(name)).unwrap();
                }
                taken = true;
            }
        })
        .map_err(|super::Failure(reason)| reason)
        .unwrap();

        assert!(taken, "the switch wrote into the log before it committed");
        let cut_off = cut_off.path().join("swage.db");
        assert_eq!(
            super::standing::read(&cut_off, RELEASE).unwrap(),
            super::standing::Standing::ReleaseSchema(0)
        );
        let release = Connection::open(&cut_off).unwrap();
        assert_eq!(
            column::<i64>(&release, "SELECT count(*) FROM topics"),
            [20001]
        );
    }

    /// Opening a store removes the files a cut-off carry left, so their
    /// presence means a carry is running.
    #[tokio::test(flavor = "multi_thread")]
    async fn opening_a_store_removes_what_a_cut_off_carry_left() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("swage.db");
        drop(SqliteStorage::open(&path).unwrap());
        std::fs::write(directory.path().join("swage.db.carrying.0"), "cut off").unwrap();
        assert!(super::in_progress(&path));

        drop(SqliteStorage::open(&path).unwrap());

        assert!(!super::in_progress(&path));
    }
}
