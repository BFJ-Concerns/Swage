//! The step from the schema release 0.3.0 shipped to the release after it.
//!
//! The next form keeps with each secret when it was last used, which 0.3.0
//! and the releases before it left to the audit trail, so it is read from
//! there. What else it keeps with a secret they never asked for, and is left
//! empty: a secret carried has no purpose or user name noted, is open to any
//! agent as far as the agent's own permissions go, and is kept until it is
//! removed.

use super::{ColumnValue, Step};

pub(super) const STEP: Step = Step {
    values: &[ColumnValue {
        table: "secrets",
        column: "last_used_at",
        value: "(
            SELECT MAX(event.created_at) FROM previous.audit_events AS event
            WHERE event.entity_kind = 'secret' AND event.entity_id = secrets.id
              AND event.event_kind = 'accessed'
        )",
    }],
    ..Step::BY_NAME
};

#[cfg(test)]
mod tests {
    use rusqlite::Connection;

    use super::super::{CARRIED, NoDataRoot, made_by_release};
    use crate::sqlite::carry;

    fn carried(version: &str, rows: &str) -> (tempfile::TempDir, Connection) {
        let (directory, path) = made_by_release::store(version, rows);
        let from = CARRIED
            .iter()
            .position(|release| release.version == version)
            .unwrap();
        carry::forward(&path, CARRIED, from, &NoDataRoot).unwrap();
        let store = Connection::open(path).unwrap();
        (directory, store)
    }

    #[test]
    fn a_carried_secret_keeps_its_last_use_and_no_limit_nobody_set() {
        let rows = "
            INSERT INTO secrets (id, name, material_kind, owner_kind, backend_kind, scope_kind,
                                 reference, metadata_json, status, created_at, updated_at)
            VALUES ('used', 'used', 'password', 'operator', 'managed', 'global',
                    'secret://managed/used', '{}', 'active', 'then', 'then'),
                   ('unused', 'unused', 'password', 'operator', 'managed', 'global',
                    'secret://managed/unused', '{}', 'active', 'then', 'then');
            INSERT INTO audit_events (id, entity_kind, entity_id, event_kind, summary,
                                      metadata_json, created_at)
            VALUES ('1', 'secret', 'used', 'accessed', '', '{}', '2026-12-01'),
                   ('2', 'secret', 'used', 'accessed', '', '{}', '2026-12-02'),
                   ('3', 'secret', 'used', 'rotated', '', '{}', '2026-12-03'),
                   ('4', 'secret', 'unused', 'created', '', '{}', '2026-12-01');";
        for version in ["0.1.0", "0.2.0", "0.3.0"] {
            let (_directory, store) = carried(version, rows);
            let kept: Vec<(String, Option<String>, bool, bool)> = store
                .prepare(
                    "SELECT id, last_used_at, waits_for_yes,
                            COALESCE(agents_json, purpose, username, kept_until) IS NULL
                     FROM secrets ORDER BY id",
                )
                .unwrap()
                .query_map([], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
                })
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            assert_eq!(
                kept,
                [
                    ("unused".to_owned(), None, false, true),
                    (
                        "used".to_owned(),
                        Some("2026-12-02".to_owned()),
                        false,
                        true
                    ),
                ],
                "{version}"
            );
        }
    }
}
