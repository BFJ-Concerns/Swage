//! Carries a store a release made forward to this build's form, one release
//! at a time.
//!
//! Each release's form is reached by rebuilding: the next definitions are
//! built whole into a new file beside the store, every table takes the rows
//! of its namesake by column name, the release's [`Step`] decides what names
//! alone cannot, and the new file then replaces the store in one rename. So a
//! carried store has exactly the schema a new one has, and a rebuild that
//! fails or is cut off leaves the store the release made in place.
//!
//! What is carried is the rows of every table, under the rowids they had. No
//! trigger runs on a carried row, and a full-text index is rebuilt from the
//! table it indexes. Nothing of the previous store is kept once it is
//! replaced.
//!
//! A step may read what the release kept beside the store ([`DataRoot`]),
//! and writes nothing there. The store the release made is untouched until
//! the rename, so a carry that stops for any reason is run again at the next
//! open from the same rows and the same data root.

use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags};
use swage_core::StorageError;

use super::release_steps::{CARRIED, DataRoot, Step};
use super::schema;

/// Carry the store at `path`, made by the release at `from` in [`CARRIED`],
/// through each later release's form to this build's. `data_root` answers
/// what a step asks of the data root the store lies in.
pub(super) fn forward(
    path: &Path,
    from: usize,
    data_root: &dyn DataRoot,
) -> Result<(), StorageError> {
    for (index, release) in CARRIED.iter().enumerate().skip(from) {
        let next = CARRIED
            .get(index + 1)
            .map_or(schema::SCHEMA, |next| next.definitions);
        tracing::info!(
            store = %path.display(),
            release = release.version,
            "carrying the store forward from the release that made it"
        );
        rebuild(path, next, release.step, data_root).map_err(|Failure(reason)| {
            StorageError::SchemaFailed(format!(
                "the store could not be carried forward from release {}, and is as that release left it: {reason}",
                release.version
            ))
        })?;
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

/// Replace the store at `path` with one built from `definitions` that holds
/// its rows.
fn rebuild(
    path: &Path,
    definitions: &str,
    step: &Step,
    data_root: &dyn DataRoot,
) -> Result<(), Failure> {
    let beside = beside(path);
    // A rebuild cut off before its rename left its file behind.
    discard(&beside)?;
    if let Err(failure) = build_beside(path, &beside, definitions, step, data_root) {
        discard(&beside)?;
        return Err(failure);
    }
    fold_log(path)?;
    std::fs::rename(&beside, path)?;
    let directory = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    std::fs::File::open(directory)?.sync_all()?;
    Ok(())
}

/// Where the next store is built: beside the one it replaces, so the rename
/// stays within one filesystem.
fn beside(path: &Path) -> PathBuf {
    let mut beside = path.as_os_str().to_owned();
    beside.push(".carrying");
    PathBuf::from(beside)
}

fn discard(beside: &Path) -> Result<(), Failure> {
    let mut journal = beside.as_os_str().to_owned();
    journal.push("-journal");
    for file in [beside, Path::new(&journal)] {
        match std::fs::remove_file(file) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

fn build_beside(
    path: &Path,
    beside: &Path,
    definitions: &str,
    step: &Step,
    data_root: &dyn DataRoot,
) -> Result<(), Failure> {
    let previous = path
        .to_str()
        .ok_or_else(|| Failure("the store's path is not UTF-8".into()))?;
    super::create_private_file(beside)?;
    // No URI reading of names: the store is attached by its path as written.
    let conn = Connection::open_with_flags(
        beside,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    // Tables are filled in no particular order; every reference is checked
    // once all of them hold their rows.
    conn.execute_batch("PRAGMA foreign_keys=OFF;")?;
    conn.execute("ATTACH DATABASE ?1 AS previous", [previous])?;
    let transaction = conn.unchecked_transaction()?;
    transaction.execute_batch(definitions)?;
    let copies = plan(&transaction, step)?;
    let triggers = set_triggers_aside(&transaction)?;
    for copy in &copies {
        transaction.execute_batch(copy)?;
    }
    transaction.execute_batch(step.afterwards)?;
    if let Some(from_data_root) = step.from_data_root {
        from_data_root(&transaction, data_root)?;
    }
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
    // What of the previous form no table or column of the next takes.
    let mut left: Vec<String> = Vec::new();
    let mut sources = Vec::new();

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
        sources.push(source.name.as_str());

        let mut into = Vec::new();
        let mut from = Vec::new();
        let mut read = Vec::new();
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
        left.extend(
            source
                .columns
                .iter()
                .filter(|column| !read.contains(&column.name.as_str()))
                .map(|column| format!("{}.{}", source.name, column.name)),
        );
        copies.push(format!(
            "INSERT INTO main.{} ({}) SELECT {} FROM previous.{};",
            quoted(&table.name),
            into.join(", "),
            from.join(", "),
            quoted(&source.name)
        ));
    }
    left.extend(
        previous
            .iter()
            .filter(|table| !sources.contains(&table.name.as_str()))
            .map(|table| table.name.clone()),
    );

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

/// Fold the write-ahead log of the store being replaced into its file and
/// remove it: left beside the new store, it would be replayed over it.
fn fold_log(path: &Path) -> Result<(), Failure> {
    let conn = Connection::open(path)?;
    let mode: String = conn.query_row("PRAGMA journal_mode=DELETE", [], |row| row.get(0))?;
    if mode != "delete" {
        return Err(Failure(
            "the store is open elsewhere, so its write-ahead log cannot be folded in".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use rusqlite::Connection;

    use swage_config::ModelCatalogConfig;
    use swage_core::ScopeLocation;

    use super::super::release_steps::{
        ColumnValue, DataRoot, LeftBehind, NoDataRoot, RenamedColumn, RenamedTable, Step,
    };
    use super::{Failure, rebuild};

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
                .models(&ScopeLocation::General, "writer")
                .map_err(Failure)?;
            conn.execute(
                "INSERT INTO tags (note_id, label) SELECT id, ?1 FROM notes",
                [models.default],
            )?;
            Ok(())
        }),
        ..STEP
    };

    /// A data root whose configuration offers one default model.
    struct Offers(&'static str);

    impl DataRoot for Offers {
        fn models(&self, _: &ScopeLocation, _: &str) -> Result<ModelCatalogConfig, String> {
            Ok(ModelCatalogConfig {
                default: self.0.into(),
                ..Default::default()
            })
        }
    }

    fn previous_store() -> (tempfile::TempDir, PathBuf) {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("swage.db");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch("PRAGMA journal_mode=WAL;").unwrap();
        conn.execute_batch(PREVIOUS).unwrap();
        conn.execute_batch(
            "INSERT INTO notes (id, body, colour, draft) VALUES
                 ('first', 'buy flour', NULL, 0),
                 ('removed', 'never mind', NULL, 0),
                 ('third', 'ring the plumber', 'red', 1);
             DELETE FROM notes WHERE id = 'removed';
             INSERT INTO labels VALUES ('first', 'shopping');
             INSERT INTO search_cache VALUES ('flour', '[\"first\"]');",
        )
        .unwrap();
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

    fn file_names(directory: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_rebuilt_store_holds_the_rows_in_the_next_form() {
        let (directory, path) = previous_store();

        rebuild(&path, NEXT, &STEP, &NoDataRoot)
            .map_err(|Failure(reason)| reason)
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
    fn a_step_that_leaves_a_difference_undecided_rebuilds_nothing() {
        let (directory, path) = previous_store();
        drop(Connection::open(&path).unwrap());
        let before = std::fs::read(&path).unwrap();

        let Failure(reason) = rebuild(&path, NEXT, &Step::BY_NAME, &NoDataRoot)
            .expect_err("names alone do not decide it");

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
        assert_eq!(file_names(directory.path()), ["swage.db"]);
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[test]
    fn a_step_entry_that_names_nothing_is_reported() {
        let (_directory, path) = previous_store();
        let step = Step {
            left_behind: &[LeftBehind {
                what: "notes.colour",
                because: "still carried by name, so this entry is wrong",
            }],
            ..STEP
        };

        let Failure(reason) =
            rebuild(&path, NEXT, &step, &NoDataRoot).expect_err("an entry is wrong");

        assert!(
            reason.contains("`left_behind` names notes.colour"),
            "{reason}"
        );
        assert!(reason.contains("notes.draft of the previous form is carried nowhere"));
    }

    /// A step that reads the data root is stopped by a question the data
    /// root cannot answer, with the release's store in place, and carries
    /// the same rows once it can.
    #[test]
    fn a_step_the_data_root_cannot_answer_leaves_the_store_to_be_carried_again() {
        let (directory, path) = previous_store();
        drop(Connection::open(&path).unwrap());
        let before = std::fs::read(&path).unwrap();

        let Failure(reason) = rebuild(&path, NEXT, &STEP_FROM_DATA_ROOT, &NoDataRoot)
            .expect_err("nothing answers the step");

        assert!(reason.contains("no data root to read"), "{reason}");
        assert_eq!(file_names(directory.path()), ["swage.db"]);
        assert_eq!(std::fs::read(&path).unwrap(), before);

        rebuild(&path, NEXT, &STEP_FROM_DATA_ROOT, &Offers("house-model"))
            .map_err(|Failure(reason)| reason)
            .expect("the data root answers");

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
}
