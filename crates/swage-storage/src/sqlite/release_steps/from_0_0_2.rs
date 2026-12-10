//! The step from release 0.0.2 to the release after it.

use super::{RenamedColumn, Step};

pub(super) const STEP: Step = Step {
    renamed_columns: &[RenamedColumn {
        table: "turn_queue",
        column: "own_turn",
        was: "unattended_only",
    }],
    ..Step::BY_NAME
};

#[cfg(test)]
mod tests {
    use super::super::super::{SqliteStorage, carry};
    use super::super::made_by_release;

    /// Rows in the form 0.0.2 stored them, one for each kind of thing the
    /// assertions below read back. A schema change that touches a table adds
    /// a row of that table here and an assertion of what became of it.
    const ROWS: &str = "
        INSERT INTO topics (id, name, is_general, slug, created_at, updated_at)
        VALUES ('topic-general', 'general', 1, 'general', '2026-12-01T09:00:00Z', '2026-12-01T09:00:00Z');
        INSERT INTO sessions (id, topic_id, agent_id, created_at, updated_at)
        VALUES ('session-1', 'topic-general', 'agent-1', '2026-12-01T09:01:00Z', '2026-12-01T09:01:00Z');
        INSERT INTO threads (id, session_id, agent_id, created_at, updated_at)
        VALUES ('thread-1', 'session-1', 'agent-1', '2026-12-01T09:01:00Z', '2026-12-01T09:01:00Z');
        INSERT INTO turns (id, thread_id, agent_id, state, created_at)
        VALUES ('turn-1', 'thread-1', 'agent-1', 'pending', '2026-12-01T09:02:00Z');
        INSERT INTO turn_queue (id, session_id, thread_id, seq, origin, content, created_at, attended, unattended_only)
        VALUES ('queued-1', 'session-1', 'thread-1', 0, 'user', 'waiting', '2026-12-01T09:03:00Z', 0, 1);
    ";

    #[tokio::test(flavor = "multi_thread")]
    async fn a_store_release_0_0_2_made_opens_with_its_rows() {
        let (_directory, path) = made_by_release::store("0.0.2", ROWS);
        // Carried directly: `open` carries a store only where its schema
        // differs from this build's, and the step is checked either way.
        carry::forward(&path, super::super::CARRIED, 0).expect("a 0.0.2 store carries forward");

        let storage = SqliteStorage::open(&path).expect("the carried store opens");
        let (topics, turn_thread, own_turn): (i64, String, bool) = storage
            .with_conn(|conn| {
                Ok((
                    conn.query_row("SELECT COUNT(*) FROM topics", [], |row| row.get(0))?,
                    conn.query_row(
                        "SELECT thread_id FROM turns WHERE id = 'turn-1'",
                        [],
                        |row| row.get(0),
                    )?,
                    conn.query_row(
                        "SELECT own_turn FROM turn_queue WHERE id = 'queued-1'",
                        [],
                        |row| row.get(0),
                    )?,
                ))
            })
            .await
            .unwrap();
        assert_eq!(
            topics, 1,
            "the general topic is carried and not seeded again"
        );
        assert_eq!(turn_thread, "thread-1");
        assert!(own_turn);
    }
}
