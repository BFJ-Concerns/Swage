//! 0.5.0 and earlier releases identified scheduled delivery records solely by
//! `run_id IS NOT NULL`, which schedule deletion or run retention clears. The
//! next form stores a durable `scheduled` flag derived from the run link at
//! upgrade.

use super::{ColumnValue, Step};

pub(super) const STEP: Step = Step {
    values: &[ColumnValue {
        table: "delivery_records",
        column: "scheduled",
        value: "run_id IS NOT NULL",
    }],
    ..Step::BY_NAME
};

#[cfg(test)]
mod tests {
    use rusqlite::Connection;

    use super::super::{CARRIED, NoDataRoot, made_by_release};
    use crate::sqlite::carry;

    #[test]
    fn carried_delivery_records_remember_whether_they_came_from_a_schedule() {
        let rows = "
            INSERT INTO topics (id, name, slug, is_general, created_at, updated_at)
            VALUES ('topic-1', 'General', 'general', 1, '2026-12-30T00:00:00Z', '2026-12-30T00:00:00Z');
            INSERT INTO schedules (id, message, status, kind, expression, session_policy,
                                   creator_kind, delivery_json, created_at, updated_at)
            VALUES ('sched-1', 'check status', 'active', 'interval', 'every 5 minutes', 'fresh',
                    'user', '{}', '2026-12-30T00:00:00Z', '2026-12-30T00:00:00Z');
            INSERT INTO schedule_runs (id, schedule_id, trigger_kind, state, scheduled_for, created_at)
            VALUES ('run-1', 'sched-1', 'scheduled', 'failed', '2026-12-30T00:00:00Z', '2026-12-30T00:00:00Z');
            INSERT INTO delivery_records (id, run_id, target_json, content, status, delivered_at)
            VALUES ('sched-delivery', 'run-1',
                    '{\"kind\":\"channel\",\"integration\":\"telegram\",\"account\":\"bot\",\"conversation\":\"777\"}',
                    'report', 'uncertain', '2026-12-30T00:01:00Z'),
                   ('chat-delivery', NULL,
                    '{\"kind\":\"channel\",\"integration\":\"telegram\",\"account\":\"bot\",\"conversation\":\"777\"}',
                    'reply', 'uncertain', '2026-12-30T00:02:00Z');
        ";
        let (_dir, path) = made_by_release::store("0.5.0", rows);
        let from = CARRIED
            .iter()
            .position(|release| release.version == "0.5.0")
            .unwrap();
        carry::forward(&path, CARRIED, from, &NoDataRoot).unwrap();

        let conn = Connection::open(&path).unwrap();
        let flags: Vec<(String, bool)> = conn
            .prepare("SELECT id, scheduled FROM delivery_records ORDER BY id")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            flags,
            vec![
                ("chat-delivery".into(), false),
                ("sched-delivery".into(), true),
            ]
        );
        // Pre-upgrade schedule runs have no recorded routing or instructions
        // snapshot; carrying leaves them NULL so callers never confuse edited
        // schedule settings for what the run was authorised with.
        let run_snapshot: (Option<String>, Option<String>) = conn
            .query_row(
                "SELECT instructions, delivery_json FROM schedule_runs WHERE id = 'run-1'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(run_snapshot, (None, None));
    }
}
