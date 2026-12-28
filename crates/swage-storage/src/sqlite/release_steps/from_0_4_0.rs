//! 0.4.0 kept which Codex thread a conversation was held in, and what the
//! thread was started with, in columns of their own. The next form keeps it
//! as it keeps every installed program's conversation. The ids are left, and
//! with them goes nothing a person had: 0.4.0 went on with a thread only
//! while the Codex process that started it ran, which no upgrade outlasts.
//! The conversation's next turn on Codex starts a new thread, handed
//! everything said, as one on 0.4.0 would have after a restart. The same
//! holds for a thread carried from an earlier release.
//!
//! The next form keeps with each secret when it was last used, which 0.4.0
//! and the releases before it left to the audit trail, so it is read from
//! there. What else it keeps with a secret they never asked for, and is left
//! empty: a secret carried has no purpose or user name noted, is open to any
//! agent as far as the agent's own permissions go, and is kept until it is
//! removed.
//!
//! The header used to be applied again on each worker turn. Preserve
//! that behaviour only through the last command the release recorded.
//! A refusal the script caught may itself have left no row, so matching
//! only the rows for successful calls would miss it.

use super::{ColumnValue, LeftBehind, Step};

pub(super) const STEP: Step = Step {
    afterwards: "
        -- A run parked through the released 0.4.0 upgrade kept its
        -- 0.3.0 journal. Every successful 0.4.0 agent result includes
        -- served_family, even when null. Use the last success because
        -- 0.4.0 may itself have resumed and extended an older run.
        UPDATE workflow_runs SET models_json =
            json_set(models_json, '$.predates_role_work', json('true'))
        WHERE json_valid(models_json) AND (
            SELECT json_type(result_json, '$.served_family') IS NULL
            FROM workflow_journal
            WHERE run_id = workflow_runs.id AND kind = 'agent_call'
              AND status = 'completed' AND json_valid(result_json)
              AND json_type(result_json, '$.output') IS NOT NULL
            ORDER BY seq DESC LIMIT 1
        );

        UPDATE workflow_runs SET legacy_worker_options_through = (
            SELECT max(seq) FROM workflow_journal
            WHERE run_id = workflow_runs.id AND kind != 'terminal_budget'
        );",
    values: &[ColumnValue {
        table: "secrets",
        column: "last_used_at",
        value: "(
            SELECT MAX(event.created_at) FROM previous.audit_events AS event
            WHERE event.entity_kind = 'secret' AND event.entity_id = secrets.id
              AND event.event_kind = 'accessed'
        )",
    }],
    left_behind: &[
        LeftBehind {
            what: "threads.codex_thread_id",
            because: "no restarted gateway goes on with that thread: the next turn on Codex starts a new one, handed all the messages",
        },
        LeftBehind {
            what: "threads.codex_thread_setup_json",
            because: "it describes the thread `codex_thread_id` named",
        },
    ],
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
        for version in ["0.1.0", "0.2.0", "0.3.0", "0.4.0"] {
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

    #[test]
    fn a_conversation_held_on_codex_is_carried_and_starts_a_new_codex_thread() {
        let rows = r#"INSERT INTO topics (id, name, slug, is_general, created_at, updated_at)
                      VALUES ('topic', 'topic', 'topic', 1, 'now', 'now');
                      INSERT INTO sessions (id, topic_id, agent_id, created_at, updated_at)
                      VALUES ('session', 'topic', 'gateway', 'now', 'now');
                      INSERT INTO threads (id, session_id, agent_id, codex_thread_id,
                                           codex_thread_setup_json, created_at, updated_at)
                      VALUES ('held', 'session', 'gateway', 'codex-thread', '{"tools":[]}', 'now', 'now');"#;
        for version in ["0.1.0", "0.2.0", "0.3.0", "0.4.0"] {
            let (_directory, store) = carried(version, rows);
            let kept: Vec<(String, Option<String>)> = store
                .prepare("SELECT id, program_conversation_json FROM threads")
                .unwrap()
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            assert_eq!(kept, [("held".to_owned(), None)], "{version}");
        }
    }

    /// What 0.3.0 and 0.4.0 noted of a conversation Claude Code or Antigravity keeps is
    /// carried as it is, for the next turn to go on with.
    #[test]
    fn a_conversation_another_program_keeps_is_carried_as_it_was_noted() {
        let noted = r#"{"id":"conversation-1","setup":"{\"command\":\"claude\",\"directory\":\"/work\",\"program\":\"Claude Code\",\"provider\":\"claude\",\"roots\":[\"/work\"]}","last_turn_id":"0f8fad5b-d9cb-469f-a165-70867728950e","said_before":""}"#;
        let rows = format!(
            "INSERT INTO topics (id, name, slug, is_general, created_at, updated_at)
             VALUES ('topic', 'topic', 'topic', 1, 'now', 'now');
             INSERT INTO sessions (id, topic_id, agent_id, created_at, updated_at)
             VALUES ('session', 'topic', 'gateway', 'now', 'now');
             INSERT INTO threads (id, session_id, agent_id, program_conversation_json,
                                  created_at, updated_at)
             VALUES ('held', 'session', 'gateway', '{noted}', 'now', 'now');"
        );
        for version in ["0.3.0", "0.4.0"] {
            let (_directory, store) = carried(version, &rows);
            let carried: String = store
                .query_row("SELECT program_conversation_json FROM threads", [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(carried, noted, "{version}");
            serde_json::from_str::<crate::model::ProgramConversation>(&carried).unwrap();
        }
    }
}
