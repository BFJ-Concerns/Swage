//! The releases whose stores this build carries forward, and the step that
//! carries each one.
//!
//! A store says which release made it by its schema: its fingerprint is that
//! of the definitions the release built it from, which are kept here as the
//! release tagged them (`release_steps/<version>.sql`). A store whose
//! fingerprint is neither this build's nor a carried release's is refused
//! (`standing`), which is what refuses a build of main between releases and
//! a release too far back to carry.
//!
//! A store is never altered in place. It is rebuilt: the next definitions
//! are built whole into a new file and the rows are copied across by table
//! and column name (`carry`), so most schema changes owe a step nothing. A
//! [`Step`] says only what copying by name cannot decide, and carrying
//! refuses to run until it does:
//!
//! - a table or column under a new name ([`Step::renamed_tables`],
//!   [`Step::renamed_columns`]);
//! - a column whose value is not the previous column's of the same name,
//!   which a new `NOT NULL` column with no default always is
//!   ([`Step::values`]);
//! - a table or column of the previous form with no namesake to copy into
//!   ([`Step::left_behind`]);
//! - rows the next form builds from several of the previous one's
//!   ([`Step::afterwards`]);
//! - rows whose next form depends on what the release kept beside the store,
//!   in the data root's configuration ([`Step::from_data_root`], which reads
//!   it through [`DataRoot`]).
//!
//! A store reaches a step by its schema and by nothing else, so a step runs
//! once for a store and only where the two forms' schemas differ. A change
//! to what a stored value means is a change of form like any other and is
//! said in `schema.sql`, in the column's name, a constraint on it, or the
//! column that holds what the new meaning cannot: a step that decides
//! anything between two forms of one schema is refused by this module's
//! tests, because no store would reach it or a store already in the next
//! form would be put through it again.
//!
//! A step never writes to the store it carries from, nor to the data root.
//! Whatever stops it — an undecided difference, a row that fits nowhere, a
//! question the data root cannot answer — leaves the release's store in
//! place, and the next open carries it again from the rows the release
//! wrote.
//!
//! Each release has one step, from the release before it, in the module
//! `from_<that release>`. The step from the latest release reaches this
//! build's schema and grows with every schema change until the next release
//! is tagged; after that it is that release's step and is not edited again.
//! The first change to the stored schema after a release records the
//! release here: its `schema.sql` as tagged becomes
//! `release_steps/<version>.sql`, and it joins [`CARRIED`] with a step
//! module of its own. A store more than one release behind takes each step
//! in turn.
//!
//! A release in the 0.x line before this build's is carried, and none
//! further back: when a release opens a line, the entries of the line
//! before the previous one leave [`CARRIED`] with their files and modules,
//! and each joins [`NOT_CARRIED`] under the fingerprint its file gives, so a
//! store it made is still refused by its name.

mod from_0_0_2;

use std::sync::OnceLock;

use rusqlite::Connection;
use swage_config::ModelCatalogConfig;
use swage_core::{ScopeLocation, StorageError};

use super::carry::Failure;
use super::schema;

/// A release whose stores this build carries forward.
pub(super) struct Release {
    /// The version the release was tagged with.
    pub version: &'static str,
    /// The schema definitions the release builds a store from, as tagged.
    pub definitions: &'static str,
    /// What carries a store this release made to the form of the release
    /// after it: the next entry of [`CARRIED`], or this build for the last.
    pub step: &'static Step,
}

/// What copying rows by table and column name cannot decide between one
/// release's form and the next. Every name is quoted into SQL as written.
pub(super) struct Step {
    /// Tables whose rows come from a table of another name.
    pub renamed_tables: &'static [RenamedTable],
    /// Columns whose values come from a column of another name.
    pub renamed_columns: &'static [RenamedColumn],
    /// Columns given a computed value.
    pub values: &'static [ColumnValue],
    /// What the previous form holds that nothing above carries.
    pub left_behind: &'static [LeftBehind],
    /// SQL run once every table has its rows, before the full-text indexes
    /// are rebuilt and with no trigger in place, for rows the next form
    /// builds from several of the previous one's. The store being carried is
    /// the schema `previous`; unqualified names are the next form's.
    pub afterwards: &'static str,
    /// Run after `afterwards`, on the same connection with the same names
    /// in reach, for rows whose next form depends on what the release kept
    /// beside the store. It records each row it rewrites in `audit_events`:
    /// the store it reads is not kept, so the audit trail is where what it
    /// decided, and from what, can be read afterwards.
    pub from_data_root: Option<FromDataRoot>,
}

/// A step's conversion over the store being built and the data root it lies
/// in. A failure stops the carry and leaves the release's store in place.
pub(super) type FromDataRoot = fn(&Connection, &dyn DataRoot) -> Result<(), Failure>;

/// What a release kept beside its store, under the data root, as a step
/// reads it: configuration the store's rows were written against and do not
/// hold themselves.
///
/// Whoever opens the store answers from the data root as the release left
/// it, which is how it stands until this build first writes there; the
/// store is opened, and so carried, before that
/// ([`SqliteStorage::open_in_data_root`](super::SqliteStorage::open_in_data_root)).
/// Each method is one thing a carried release's step asks, added with the
/// step that first asks it and removed when no step in [`CARRIED`] does. An
/// `Err` says why the data root cannot be asked at all; it stops the carry,
/// and the store is carried again at the next open. A file there that does
/// not load is answered for, as each method says, and is no `Err`: one
/// broken file does not keep the whole store from opening.
pub trait DataRoot {
    /// The models a session of `agent` in `scope` is offered: the
    /// installation's catalogue with the scope's and the agent's own
    /// configuration over it. A scope or agent whose configuration does not
    /// load offers none.
    fn models(&self, scope: &ScopeLocation, agent: &str) -> Result<ModelCatalogConfig, String>;
}

/// The answer for a store opened on its own
/// ([`SqliteStorage::open`](super::SqliteStorage::open)): no question can be
/// answered, so a store whose step asks one is not carried this way.
pub(super) struct NoDataRoot;

impl DataRoot for NoDataRoot {
    fn models(&self, _: &ScopeLocation, _: &str) -> Result<ModelCatalogConfig, String> {
        Err(
            "carrying it asks which models the data root's configuration offered, and the store was opened on its own, with no data root to read: start the gateway on its data root, which carries it"
                .into(),
        )
    }
}

impl Step {
    /// The step between two forms that copying by name carries whole.
    pub const BY_NAME: Step = Step {
        renamed_tables: &[],
        renamed_columns: &[],
        values: &[],
        left_behind: &[],
        afterwards: "",
        from_data_root: None,
    };
}

/// A table of the next form that takes the rows of the previous form's
/// table `was`.
pub(super) struct RenamedTable {
    pub table: &'static str,
    pub was: &'static str,
}

/// A column of the next form that takes the values of the previous form's
/// column `was`, in the table `table` takes its rows from.
pub(super) struct RenamedColumn {
    /// The table's name in the next form.
    pub table: &'static str,
    pub column: &'static str,
    pub was: &'static str,
}

/// A column of the next form whose value is computed for each row carried.
pub(super) struct ColumnValue {
    /// The table's name in the next form.
    pub table: &'static str,
    pub column: &'static str,
    /// An SQL expression over the previous row: an unqualified column name
    /// is the previous table's, and any other table of the store being
    /// carried is reached as `previous.<table>`.
    pub value: &'static str,
}

/// A table (`table`) or column (`table.column`) of the previous form that
/// has no namesake in the next and that no rename takes.
pub(super) struct LeftBehind {
    pub what: &'static str,
    /// Why its data is not lost: where [`Step::values`] or
    /// [`Step::afterwards`] carries it, or that the next form derives it
    /// again. Data that cannot be carried is a break, which only the release
    /// that opens a line may make and whose notes name it; `because` then
    /// says what the previous form never recorded or the next has no place
    /// for.
    pub because: &'static str,
}

/// The carried releases, oldest first. The last is the latest release, and
/// its step is the one a schema change extends.
pub(super) const CARRIED: &[Release] = &[Release {
    version: "0.0.2",
    definitions: include_str!("release_steps/0.0.2.sql"),
    step: &from_0_0_2::STEP,
}];

/// A release whose stores this build knows by their schema and does not
/// carry forward.
pub(super) struct PastRelease {
    pub version: &'static str,
    /// The fingerprint of a store the release made, in lowercase hex.
    pub fingerprint: &'static str,
}

/// The releases a refusal names, newest first: 0.0.1, which no step carries
/// because nothing runs it, and each release that has left [`CARRIED`].
pub(super) const NOT_CARRIED: &[PastRelease] = &[PastRelease {
    version: "0.0.1",
    fingerprint: "e2ee1b4679cacdf62fde0b763f75655ec10e05efdd2fc825c62f9248d3be0a3b",
}];

/// The release in [`NOT_CARRIED`] whose stores have `fingerprint`.
pub(super) fn not_carried(fingerprint: &[u8]) -> Option<&'static str> {
    let fingerprint: String = fingerprint
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    NOT_CARRIED
        .iter()
        .find(|release| release.fingerprint == fingerprint)
        .map(|release| release.version)
}

/// The fingerprint of a store each carried release made, in the order of
/// [`CARRIED`], computed once per process.
pub(super) fn fingerprints() -> Result<&'static [Vec<u8>], StorageError> {
    static FINGERPRINTS: OnceLock<Vec<Vec<u8>>> = OnceLock::new();
    if let Some(fingerprints) = FINGERPRINTS.get() {
        return Ok(fingerprints);
    }
    let fingerprints = CARRIED
        .iter()
        .map(|release| schema::fingerprint_of(release.definitions))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(FINGERPRINTS.get_or_init(|| fingerprints))
}

/// Stores as a carried release left them, for a step's tests.
#[cfg(test)]
pub(super) mod made_by_release {
    use std::path::PathBuf;

    use rusqlite::Connection;

    use super::CARRIED;

    /// A store file built from the definitions release `version` shipped,
    /// holding the rows `rows` inserts, and closed as that release's gateway
    /// closes it on a clean stop.
    pub fn store(version: &str, rows: &str) -> (tempfile::TempDir, PathBuf) {
        let index = CARRIED
            .iter()
            .position(|release| release.version == version)
            .unwrap_or_else(|| panic!("release {version} is not carried"));
        let directory = tempfile::tempdir().expect("temporary data root");
        let path = directory.path().join("swage.db");
        let conn = Connection::open(&path).expect("a new store file");
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON;")
            .expect("the pragmas a gateway sets");
        conn.execute_batch(CARRIED[index].definitions)
            .expect("the release's definitions build");
        conn.execute_batch(rows)
            .expect("the rows fit the release's form");
        drop(conn);
        (directory, path)
    }
}

#[cfg(test)]
mod tests {
    use rusqlite::Connection;

    use super::super::{carry, schema};
    use super::{CARRIED, NOT_CARRIED, NoDataRoot, fingerprints, made_by_release, not_carried};

    /// A release a refusal names is told apart from every form this build
    /// opens, and found by the fingerprint its entry gives.
    #[test]
    fn a_release_not_carried_is_named_by_its_fingerprint_alone() {
        let opened: Vec<&Vec<u8>> = fingerprints()
            .unwrap()
            .iter()
            .chain([schema::expected_fingerprint().unwrap()])
            .collect();
        for release in NOT_CARRIED {
            let fingerprint: Vec<u8> = (0..release.fingerprint.len())
                .step_by(2)
                .map(|at| u8::from_str_radix(&release.fingerprint[at..at + 2], 16).unwrap())
                .collect();
            assert_eq!(fingerprint.len(), 32, "release {}", release.version);
            assert!(
                !opened.contains(&&fingerprint),
                "release {} is carried or current, not refused",
                release.version
            );
            assert_eq!(not_carried(&fingerprint), Some(release.version));
        }
        assert_eq!(not_carried(schema::expected_fingerprint().unwrap()), None);
    }

    /// The check a schema change meets first: it fails, naming each
    /// difference, until the latest release's step says what copying by name
    /// cannot decide. The stores hold no rows, so no step has a question for
    /// the data root.
    #[test]
    fn a_store_each_carried_release_made_reaches_this_builds_schema() {
        for (index, release) in CARRIED.iter().enumerate() {
            let (_directory, path) = made_by_release::store(release.version, "");
            carry::forward(&path, index, &NoDataRoot)
                .unwrap_or_else(|error| panic!("from release {}: {error}", release.version));
            let carried = Connection::open(&path).unwrap();
            assert!(
                schema::fingerprint(&carried).unwrap() == *schema::expected_fingerprint().unwrap(),
                "a store carried from release {} has this build's schema",
                release.version
            );
        }
    }

    /// A store reaches a step by its schema alone. Between two forms of one
    /// schema a step would never run where the next form is this build's,
    /// and would run again on a store the next release made otherwise, so
    /// such a step decides nothing: what it would convert is said in
    /// `schema.sql` first.
    #[test]
    fn a_step_that_decides_anything_has_a_schema_change_to_run_under() {
        let made = fingerprints().unwrap();
        for (index, release) in CARRIED.iter().enumerate() {
            let next = made
                .get(index + 1)
                .unwrap_or_else(|| schema::expected_fingerprint().unwrap());
            if made[index] != *next {
                continue;
            }
            let step = release.step;
            assert!(
                step.renamed_tables.is_empty()
                    && step.renamed_columns.is_empty()
                    && step.values.is_empty()
                    && step.left_behind.is_empty()
                    && step.afterwards.trim().is_empty()
                    && step.from_data_root.is_none(),
                "the step from release {} converts stored rows between two forms of one \
                 schema, and a store reaches a step by its schema alone: say what the \
                 conversion changes in schema.sql, in the name of the column whose meaning \
                 changes, a constraint on it, or the column that holds what the new \
                 meaning cannot",
                release.version
            );
        }
    }

    /// Stores of the release this tree's version names are opened as they
    /// are until the schema changes, and from then on need that release in
    /// [`CARRIED`]: without it a schema change would be written into the
    /// step of the release before, and refuse every store the latest made.
    #[test]
    fn the_release_this_version_names_is_carried_once_the_schema_has_changed() {
        let version = env!("CARGO_PKG_VERSION");
        if CARRIED.iter().any(|release| release.version == version) {
            return;
        }
        let recorded = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(format!("src/sqlite/release_steps/{version}.sql"));
        let definitions = std::fs::read_to_string(&recorded).unwrap_or_else(|_| {
            panic!(
                "release {version} is not recorded: its schema.sql, as tagged, belongs at {}",
                recorded.display()
            )
        });
        assert!(
            schema::fingerprint_of(&definitions).unwrap()
                == *schema::expected_fingerprint().unwrap(),
            "the schema has changed since release {version}, whose stores nothing carries: \
             add the release to CARRIED with a step module of its own"
        );
    }
}
