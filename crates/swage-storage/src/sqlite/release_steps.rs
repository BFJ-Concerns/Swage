//! The releases whose stores this build carries forward, and the step that
//! carries each one.
//!
//! For each release, `just record-release-data-root` keeps the configuration
//! and provider listing files its gateway writes beside the store in
//! `crates/swage-config/tests/release_data_roots/`.
//! The configuration load test reads those files from a copy of the release's
//! data root.
//!
//! A store is known by its schema alone: its fingerprint is that of the
//! definitions it was built from, and each carried release's are kept here
//! as the release tagged them (`release_steps/<version>.sql`). The schema
//! does not say which build wrote the store, only which form it has. A store
//! whose fingerprint is neither this build's nor a carried release's is
//! refused (`standing`), which is what refuses a store a build of main
//! between releases wrote in a form no release shipped, and one in the form
//! of a release too far back to carry.
//!
//! So that a store's schema settles which steps it takes, the carried
//! releases' schemas differ from each other and from this build's, but for
//! the latest release's, which is this build's until the schema changes and
//! whose step has nothing to do until then. A schema that returned to an
//! earlier release's form would have a store in that form skip the steps
//! between, and the test that holds this
//! (`a_store_is_known_by_one_form_and_skips_no_step`) fails such a change
//! until the form differs.
//!
//! A store is not migrated statement by statement. It is rebuilt: the next
//! definitions are built whole into a new file, the rows are copied across
//! by table and column name, and the rebuilt store then replaces the
//! store's rows in one transaction (`carry`), so most schema changes owe a
//! step nothing. A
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
//! - rows that need Rust to convert them ([`Step::from_data_root`]), including
//!   any that depend on configuration beside the store, read through [`DataRoot`].
//!
//! A change to what a stored value means is a change of form like any
//! other, and is said in `schema.sql` — in the column's name, a constraint
//! on it, or the column that holds what the new meaning cannot — so that
//! the step deciding it is one a store reaches. While this build's schema
//! is still the latest release's, a store in it is opened as it is and its
//! step never runs, so `a_store_is_known_by_one_form_and_skips_no_step`
//! refuses that step anything to decide.
//!
//! A step never writes to the store it carries from, nor to the data root.
//! Whatever stops it — an undecided difference, a row that fits nowhere, a
//! question the data root cannot answer — leaves the release's store in
//! place, and the next open carries it again from the rows the release
//! wrote.
//!
//! Each distinct form has one step. The step from the latest form reaches
//! this build's schema and grows with each schema change until a release
//! ships a distinct form. At that release cut, `just record-release-schema`
//! saves the definitions and adds an entry to [`CARRIED`] with an empty
//! step. The preceding step then carries stores into that release's form,
//! and is closed: the recipe records its digest in `SHIPPED_STEPS`. A store
//! more than one form behind takes each step in turn.
//!
//! A release can be cut from a revision behind main, and merged into main
//! afterwards. Whatever main had already added to the step that release
//! closed then sits in a step the release's own stores never take, and is
//! lost to them without a word. So
//! `a_closed_step_is_as_its_release_shipped_it` fails until each such
//! addition has moved, with its tests and what its comments say, to the step
//! from the new release, which leaves the closed step's code as it stands at
//! the release's tag.
//!
//! A release that ships the latest form unchanged takes an entry in
//! [`SCHEMA_UNCHANGED`]. Its stores take the step from the form they have,
//! and that step grows until a release ships a distinct form.
//!
//! A release in the 0.x line before this build's is carried, and none
//! further back. Keep each form in [`CARRIED`] as long as any supported
//! release shipped it, including those in [`SCHEMA_UNCHANGED`]. Remove
//! aliases as their releases leave support. When the last release of a
//! form leaves support, remove its definitions and step, and name the
//! last release that shipped it in [`NOT_CARRIED`] under that fingerprint.

mod from_0_0_2;
mod from_0_0_7;
mod from_0_0_8;
mod from_0_1_0;
mod from_0_2_0;
mod from_0_3_0;
mod from_0_4_0;
mod from_0_5_0;

use rusqlite::Connection;
use swage_config::ResolvedConfig;
use swage_core::ScopeLocation;

use super::carry::Failure;

/// A release whose stores this build carries forward.
pub(super) struct Release {
    /// The version the release was tagged with.
    pub version: &'static str,
    /// The schema definitions the release builds a store from, as tagged.
    pub definitions: &'static str,
    /// What carries a store in this schema to the next distinct schema in
    /// [`CARRIED`], or to this build's schema for the last.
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
    /// in reach, for conversions SQL alone cannot do. A conversion that
    /// uses configuration beside the store records its decisions in `audit_events`:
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
/// Each method answers a question a carried step needs. An error stops
/// the carry, so the next start can retry from the same store.
pub trait DataRoot {
    /// The configuration of the catalogue a session of `agent` in `scope`
    /// uses, including the providers its listings were read from.
    fn catalogue_config(
        &self,
        scope: &ScopeLocation,
        agent: &str,
    ) -> Result<ResolvedConfig, String>;

    /// The key the release encrypted its managed secrets with, as the
    /// base64 text it read: the process's `SWAGE_MANAGED_SECRET_KEY` where
    /// set, which the store reads first, and otherwise the data root's key
    /// file. `None` where neither holds one.
    fn managed_secret_key(&self) -> Result<Option<String>, String>;

    /// The digests of the skill bundle in `directory`, a directory beneath
    /// the data root, as the files a skill there would run from stand now:
    /// `None` where no bundle is there to run, and an error where files
    /// that are there could not be read, which stops the carry.
    fn skill_bundle_digests(&self, directory: &str) -> Result<Option<SkillBundleDigests>, String>;
}

/// A skill bundle's digest under the algorithm a release took it with and
/// under the one this build takes it with, each in lowercase hex and both of
/// the same bytes, so a bundle the first shows unchanged is the one the
/// second describes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillBundleDigests {
    /// SHA-256, as 0.0.7 and the releases before it took it.
    pub release: String,
    /// SHA-384, as this build takes it.
    pub current: String,
}

/// The answer for a store opened on its own
/// ([`SqliteStorage::open`](super::SqliteStorage::open)): no question can be
/// answered, so a store whose step asks one is not carried this way.
pub(super) struct NoDataRoot;

impl DataRoot for NoDataRoot {
    fn catalogue_config(&self, _: &ScopeLocation, _: &str) -> Result<ResolvedConfig, String> {
        Err(
            "carrying it asks which models the data root's configuration offered, and the store was opened on its own, with no data root to read: start the gateway on its data root, which carries it"
                .into(),
        )
    }

    fn managed_secret_key(&self) -> Result<Option<String>, String> {
        Err(
            "carrying it asks which key the data root's managed secrets were encrypted with, and the store was opened on its own, with no data root to read: start the gateway on its data root, which carries it"
                .into(),
        )
    }
    fn skill_bundle_digests(&self, _: &str) -> Result<Option<SkillBundleDigests>, String> {
        Err(
            "carrying it asks whether the skills its remembered answers were given for are unchanged in the data root, and the store was opened on its own, with no data root to read: start the gateway on its data root, which carries it"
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

/// The releases that introduced distinct carried schemas, oldest first.
/// A schema change extends the last entry's step. Later releases with
/// that same schema belong in [`SCHEMA_UNCHANGED`].
pub(super) const CARRIED: &[Release] = &[
    Release {
        version: "0.0.2",
        definitions: include_str!("release_steps/0.0.2.sql"),
        step: &from_0_0_2::STEP,
    },
    Release {
        version: "0.0.4",
        definitions: include_str!("release_steps/0.0.4.sql"),
        step: &Step::BY_NAME,
    },
    Release {
        version: "0.0.5",
        definitions: include_str!("release_steps/0.0.5.sql"),
        step: &Step::BY_NAME,
    },
    Release {
        version: "0.0.7",
        definitions: include_str!("release_steps/0.0.7.sql"),
        step: &from_0_0_7::STEP,
    },
    Release {
        version: "0.0.8",
        definitions: include_str!("release_steps/0.0.8.sql"),
        step: &from_0_0_8::STEP,
    },
    Release {
        version: "0.1.0",
        definitions: include_str!("release_steps/0.1.0.sql"),
        step: &from_0_1_0::STEP,
    },
    Release {
        version: "0.2.0",
        definitions: include_str!("release_steps/0.2.0.sql"),
        step: &from_0_2_0::STEP,
    },
    Release {
        version: "0.3.0",
        definitions: include_str!("release_steps/0.3.0.sql"),
        step: &from_0_3_0::STEP,
    },
    Release {
        version: "0.4.0",
        definitions: include_str!("release_steps/0.4.0.sql"),
        step: &from_0_4_0::STEP,
    },
    Release {
        version: "0.5.0",
        definitions: include_str!("release_steps/0.5.0.sql"),
        step: &from_0_5_0::STEP,
    },
];

/// A release that shipped, unchanged, the schema of the release in
/// [`CARRIED`] it names. A store it made has that release's form and is
/// carried by that release's step, so it has no entry of its own there.
pub(super) struct SchemaUnchanged {
    /// The version the release was tagged with.
    pub version: &'static str,
    /// The version of the entry in [`CARRIED`] whose schema it shipped.
    pub schema_of: &'static str,
}

/// The releases that shipped the schema of a carried release unchanged,
/// oldest first.
pub(super) const SCHEMA_UNCHANGED: &[SchemaUnchanged] = &[
    SchemaUnchanged {
        version: "0.0.3",
        schema_of: "0.0.2",
    },
    SchemaUnchanged {
        version: "0.0.6",
        schema_of: "0.0.5",
    },
];

/// The digest of each closed step's code as the release that closed it
/// shipped it, by the version the step carries from. A step changed since on
/// purpose, to mend how it carries a store, has the digest of its mended code.
#[cfg(test)]
const SHIPPED_STEPS: &[(&str, &str)] = &[
    (
        "0.0.2",
        "6a002d4ea6fe77573686fe050cdfab8406298e6c32516c21b1e2d084af83ef1d733acb52fad5c6f09399cdcc08cec6c7",
    ),
    (
        "0.0.4",
        "38b060a751ac96384cd9327eb1b1e36a21fdb71114be07434c0cc7bf63f6e1da274edebfe76f65fbd51ad2f14898b95b",
    ),
    (
        "0.0.5",
        "38b060a751ac96384cd9327eb1b1e36a21fdb71114be07434c0cc7bf63f6e1da274edebfe76f65fbd51ad2f14898b95b",
    ),
    (
        "0.0.7",
        "362d60125c2d3ceead81168df4ee46b58f3e38c3a6a7cf164b5e36543dd7e334aad5e7e1b62994e9a12094343162b46f",
    ),
    (
        "0.0.8",
        "c8cbf5dd81193e1f3938ed10b39cf055de28cc69686f1baf713b7d55b8b2873c83d3b1dc859aaa833009cc40f75b1d02",
    ),
    (
        "0.1.0",
        "1a78448ffb54ecafed163582ecd67dc98c3f6aeee05319411e4e71ee808064730a3222350bd3c58b7b3d1b1822cd2891",
    ),
    (
        "0.2.0",
        "2b3239034b00288e28a0f3d9e1ef7d1a3265020e2fe79c91b890cf5d6eece7727a11341ec877e35cfb02649c0ae2e810",
    ),
    (
        "0.3.0",
        "16dbbbd0f1b3d600b7a6fd0506e8abdb301d8f41122f58275bea3599da1e24ed71534c22f16cf570a79fbc599ee76318",
    ),
    (
        "0.4.0",
        "07e317de84bf9075eed44d322aade813b3bc32eb0695c74f7778a448e00049b82460d76fc0cf1c662a12aa7d0c699d8c",
    ),
];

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

/// Stores as a carried release left them, for a step's tests.
#[cfg(test)]
pub(super) mod made_by_release {
    use std::path::PathBuf;

    use rusqlite::Connection;

    use super::{CARRIED, SCHEMA_UNCHANGED};

    /// A store file built from the definitions release `version` shipped,
    /// holding the rows `rows` inserts, and closed as that release's gateway
    /// closes it on a clean stop.
    pub fn store(version: &str, rows: &str) -> (tempfile::TempDir, PathBuf) {
        let schema_of = SCHEMA_UNCHANGED
            .iter()
            .find(|release| release.version == version)
            .map_or(version, |release| release.schema_of);
        let index = CARRIED
            .iter()
            .position(|release| release.version == schema_of)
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
    use super::{
        CARRIED, NOT_CARRIED, NoDataRoot, SCHEMA_UNCHANGED, SHIPPED_STEPS, made_by_release,
        not_carried,
    };

    fn fingerprints() -> Vec<Vec<u8>> {
        CARRIED
            .iter()
            .map(|release| schema::fingerprint_of(release.definitions).unwrap())
            .collect()
    }

    /// A release a refusal names is told apart from every form this build
    /// opens, and found by the fingerprint its entry gives.
    #[test]
    fn a_release_not_carried_is_named_by_its_fingerprint_alone() {
        let carried = fingerprints();
        let opened: Vec<&Vec<u8>> = carried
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
            carry::forward(&path, CARRIED, index, &NoDataRoot)
                .unwrap_or_else(|error| panic!("from release {}: {error}", release.version));
            let carried = Connection::open(&path).unwrap();
            assert!(
                schema::fingerprint(&carried).unwrap() == *schema::expected_fingerprint().unwrap(),
                "a store carried from release {} has this build's schema",
                release.version
            );
        }
    }

    /// A store's schema names one form, so it takes every step from that
    /// form on: no two carried releases share a schema, and none shares this
    /// build's but the latest, whose step is then empty.
    #[test]
    fn a_store_is_known_by_one_form_and_skips_no_step() {
        let carried = fingerprints();
        let current = schema::expected_fingerprint().unwrap();
        for (index, release) in CARRIED.iter().enumerate() {
            for later in &CARRIED[index + 1..] {
                assert!(
                    carried[index] != schema::fingerprint_of(later.definitions).unwrap(),
                    "releases {} and {} share a schema",
                    release.version,
                    later.version
                );
            }
            if carried[index] != *current {
                continue;
            }
            assert_eq!(
                index + 1,
                CARRIED.len(),
                "this build's schema is release {}'s, so a store in it would skip every later step",
                release.version
            );
            let step = release.step;
            assert!(
                step.renamed_tables.is_empty()
                    && step.renamed_columns.is_empty()
                    && step.values.is_empty()
                    && step.left_behind.is_empty()
                    && step.afterwards.trim().is_empty()
                    && step.from_data_root.is_none(),
                "release {}'s schema is this build's, which is opened as it is, so its step would \
                 never run: say what it converts in schema.sql, in the name of the column whose \
                 meaning changes, a constraint on it, or the column that holds what the new \
                 meaning cannot",
                release.version
            );
        }
    }

    /// The digest of the code of the step from release `version`: the lines of
    /// its module, and of the files in the module's own directory by name,
    /// each file as far as its tests, without comments or indentation. A step
    /// with no module has the digest of nothing. `record-release-schema.py`
    /// takes the same.
    fn step_digest(version: &str) -> String {
        use sha2::{Digest, Sha384};

        let steps =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/sqlite/release_steps");
        let module = steps.join(format!("from_{}", version.replace('.', "_")));
        let mut parts: Vec<_> = std::fs::read_dir(&module)
            .map(|entries| entries.map(|entry| entry.unwrap().path()).collect())
            .unwrap_or_default();
        parts.sort();
        parts.insert(0, module.with_extension("rs"));
        let mut code = Sha384::new();
        for part in parts.iter().filter(|part| part.exists()) {
            let source = std::fs::read_to_string(part).unwrap();
            for line in source
                .lines()
                .take_while(|line| *line != "#[cfg(test)]")
                .map(str::trim)
                .filter(|line| !line.is_empty() && !line.starts_with("//"))
            {
                code.update(line);
                code.update("\n");
            }
        }
        code.finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    /// What is added to a step once a release has closed it never reaches
    /// that release's stores, which is how a release cut from behind main and
    /// merged back would lose what main had written there.
    #[test]
    fn a_closed_step_is_as_its_release_shipped_it() {
        let closed: Vec<&str> = CARRIED[..CARRIED.len() - 1]
            .iter()
            .map(|release| release.version)
            .collect();
        let recorded: Vec<&str> = SHIPPED_STEPS.iter().map(|(from, _)| *from).collect();
        assert_eq!(
            recorded, closed,
            "SHIPPED_STEPS has one entry for each step but the latest, in CARRIED's order"
        );
        for ((from, digest), closed_by) in SHIPPED_STEPS.iter().zip(&CARRIED[1..]) {
            let now = step_digest(from);
            assert!(
                now == *digest,
                "the step from {from} is not as release {by} shipped it, and a store {by} made \
                 never takes it: move what was added since to the step from {latest}, which every \
                 older store takes too (`git diff v{by} -- \
                 crates/swage-storage/src/sqlite/release_steps/` shows it). Where the step itself \
                 was mended on purpose, record {now} for it in SHIPPED_STEPS",
                by = closed_by.version,
                latest = CARRIED[CARRIED.len() - 1].version,
            );
        }
    }

    /// Stores of the release this tree's version names are opened as they
    /// are until the schema changes, and from then on need that release in
    /// the registry: without it a schema change would be written into the
    /// step of the release before, and refuse every store the latest made.
    /// A release that shipped the latest entry's schema has its place in
    /// [`SCHEMA_UNCHANGED`], with `schema.sql` as it is.
    #[test]
    fn the_release_this_version_names_is_carried_once_the_schema_has_changed() {
        let version = env!("CARGO_PKG_VERSION");
        if CARRIED.iter().any(|release| release.version == version)
            || SCHEMA_UNCHANGED
                .iter()
                .any(|release| release.version == version)
        {
            return;
        }
        let recorded = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(format!("src/sqlite/release_steps/{version}.sql"));
        let latest = CARRIED.last().map_or("none", |release| release.version);
        let definitions = std::fs::read_to_string(&recorded).unwrap_or_else(|_| {
            panic!(
                "release {version} has no place in the registry: where its schema.sql as \
                 tagged is release {latest}'s, name it in SCHEMA_UNCHANGED; otherwise its \
                 schema.sql, as tagged, belongs at {}",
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

    #[test]
    fn a_store_made_by_0_0_3_is_carried_by_the_step_from_0_0_2() {
        let (_directory, path) = made_by_release::store(
            "0.0.3",
            "INSERT INTO topics (id, name, slug, is_general, created_at, updated_at)
             VALUES ('general', 'general', 'general', 1, 'now', 'now');",
        );
        let original = Connection::open(&path).unwrap();
        let fingerprint = schema::fingerprint(&original).unwrap();
        drop(original);
        let index = fingerprints()
            .iter()
            .position(|form| *form == fingerprint)
            .unwrap();
        assert_eq!(CARRIED[index].version, "0.0.2");
        carry::forward(&path, CARRIED, index, &NoDataRoot).unwrap();
        let store = Connection::open(path).unwrap();
        assert_eq!(
            schema::fingerprint(&store).unwrap(),
            *schema::expected_fingerprint().unwrap()
        );
        let name: String = store
            .query_row("SELECT name FROM topics WHERE id = 'general'", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(name, "general");
    }

    /// Each release that shipped a carried release's schema names one that
    /// is carried, and no version has two places in the registry.
    #[test]
    fn a_release_that_shipped_its_predecessors_schema_names_a_carried_release() {
        let mut versions: Vec<&str> = CARRIED.iter().map(|release| release.version).collect();
        for release in SCHEMA_UNCHANGED {
            assert!(
                CARRIED
                    .iter()
                    .any(|carried| carried.version == release.schema_of),
                "release {} names release {}, which is not carried",
                release.version,
                release.schema_of
            );
            versions.push(release.version);
        }
        let mut distinct = versions.clone();
        distinct.sort_unstable();
        distinct.dedup();
        assert_eq!(distinct.len(), versions.len(), "{versions:?}");
    }
}
