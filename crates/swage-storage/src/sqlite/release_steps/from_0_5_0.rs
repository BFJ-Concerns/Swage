//! 0.5.0 and earlier releases identified scheduled delivery records solely by
//! `run_id IS NOT NULL`, which schedule deletion or run retention clears. The
//! next form stores a durable `scheduled` flag derived from the run link at
//! upgrade.
//!
//! They also kept, as the time a run was scheduled for, the moment the clock
//! looked. The next form keeps when the occurrence was due, which those runs
//! never recorded.
//!
//! Every time of day in their schedules was read in UTC, and every recurring
//! schedule went on for good, which is what a schedule with no time zone and
//! no count of runs does in the next form.

use super::{ColumnValue, LeftBehind, Step};

pub(super) const STEP: Step = Step {
    values: &[
        ColumnValue {
            table: "delivery_records",
            column: "scheduled",
            value: "run_id IS NOT NULL",
        },
        ColumnValue {
            table: "schedule_runs",
            column: "due_at",
            value: "NULL",
        },
    ],
    left_behind: &[LeftBehind {
        what: "schedule_runs.scheduled_for",
        because: "it held when the clock took the run, which created_at keeps",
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
        // Nor is when they were due known: the release kept the moment its
        // clock looked, which is still when the run was recorded.
        let run_snapshot: (Option<String>, Option<String>, Option<String>, String) = conn
            .query_row(
                "SELECT instructions, delivery_json, due_at, created_at
                 FROM schedule_runs WHERE id = 'run-1'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(
            run_snapshot,
            (None, None, None, "2026-12-30T00:00:00Z".into())
        );
        // A schedule goes on by UTC, and for good, as it did.
        let terms: (Option<String>, Option<u32>, Option<u32>) = conn
            .query_row(
                "SELECT time_zone, times, times_left FROM schedules WHERE id = 'sched-1'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(terms, (None, None, None));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_report_the_release_kept_whole_reads_the_same_and_can_still_grow() {
        use crate::{ContextSnapshotStore, ReportEntry, ReportList, ReportUpdate, SqliteStorage};
        use serde_json::{Value, json};

        const TURN: &str = "7a0f1f0e-3a3b-4a0e-9b47-0c5d0d3c1f11";
        let mut report = json!({
            "assembly_name": "default",
            "provider_attempts": [{"id": "a", "round": 1, "outcome": "succeeded"}],
            "provider_visible": {"requests": [{"round": 1, "attempt_id": "a", "request": {}}]},
        });
        let (_dir, path) = made_by_release::store(
            "0.5.0",
            &format!(
                "INSERT INTO topics (id, name, slug, is_general, created_at, updated_at)
                 VALUES ('topic', 'General', 'general', 1, '2026-12-30T00:00:00Z', '2026-12-30T00:00:00Z');
                 INSERT INTO sessions (id, topic_id, agent_id, created_at, updated_at)
                 VALUES ('session', 'topic', 'agent', '2026-12-30T00:00:00Z', '2026-12-30T00:00:00Z');
                 INSERT INTO threads (id, session_id, agent_id, created_at, updated_at)
                 VALUES ('thread', 'session', 'agent', '2026-12-30T00:00:00Z', '2026-12-30T00:00:00Z');
                 INSERT INTO turns (id, thread_id, agent_id, created_at)
                 VALUES ('{TURN}', 'thread', 'agent', '2026-12-30T00:00:00Z');
                 INSERT INTO context_snapshots (turn_id, report_json, created_at)
                 VALUES ('{TURN}', '{report}', '2026-12-30T00:00:00Z');"
            ),
        );
        let store = SqliteStorage::open(&path).unwrap();
        let turn = TURN.parse().unwrap();
        let read = async || {
            let stored = store.get_snapshot(turn).await.unwrap().unwrap();
            serde_json::from_str::<Value>(&stored).unwrap()
        };
        assert_eq!(read().await, report);

        let update = ReportUpdate {
            entries: vec![ReportEntry {
                list: ReportList::Attempts,
                position: 1,
                value: json!({"id": "b", "round": 2, "outcome": "running"}),
            }],
            ..Default::default()
        };
        update.clone().apply(&mut report);
        store.update_snapshot(turn, update).await.unwrap();
        assert_eq!(read().await, report);
    }
}
