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
//!
//! What the person had answered is carried as it was given. 0.4.0 asked about
//! a skill again once a file of it changed, and the answer carried no longer
//! does, which the changelog says.
//!
//! 0.4.0 and the releases before it had a preset, `read_only`, that refused
//! every change. In the next form asking before changes is a setting of its
//! own beside the preset, so a `read_only` session is carried as a
//! `workspace` one that asks: what was refused waits for the person's yes.
//!
//! What an agent set going is held as the sessions that hold it ran, and
//! 0.4.0 kept the preset each had with it (`held_by` in a `work_behind` audit
//! event, and in the `opened_in_work` of the metadata of a session that work
//! opened). A `read_only` kept there becomes the same `workspace` that asks.
//! An empty `held_by` beside a session meant that the nearest one held the
//! work, and in the next form means that nobody does, so it is taken away,
//! which is how the next form says the nearest. The records are changed where
//! they stand, unlike others in the audit trail: they are what holds the
//! work, and one the next form cannot read holds nothing. An event so changed
//! says which release it was carried from.
//!
//! A schedule a person has changed since is theirs in the next form, and what
//! an agent did to it before that holds it to nothing. The next form tells
//! the two apart by when each was recorded, which the step from 0.2.0 lost:
//! it recorded what held a schedule at the upgrade, whenever the agent's part
//! was. A record it made of an agent's part from before the person's change
//! is carried as holding the schedule to nobody.
//!
//! The skill for writing workflows was on until it was switched off, and in
//! the next form is off until it is switched on, along with the tools that
//! work on a saved workflow. It stays on for a person whose store holds a
//! workflow or a run of one, unless they had settled the switch themselves.
//!
//! 0.4.0 held a saved workflow to nothing, and the next form keeps with it
//! the conversations whose agents last wrote it. They are read from the
//! record of its changes: each conversation there still is that saved it
//! since a person last changed it, as freely as it runs at the upgrade.
//!
//! Keep the large reports and requests out of the rebuilt tables from
//! the start. The step reads them one at a time from the attached store,
//! including the exact escaping of the watched request. Image references
//! still point into that same text once its parts are back together.

use rusqlite::{Connection, params};

use super::super::carry::Failure;
use super::super::record_content::{self, Record};
use super::{ColumnValue, DataRoot, LeftBehind, Step};

// Use the same selection for removing the inline copy and marking the
// rows whose contents the conversion must read from the previous store.
macro_rules! large_event {
    () => {
        "event_kind IN ('turn_graph_step', 'provider_call_leaving')
         AND octet_length(metadata_json) >= 4096"
    };
}

fn share_records(conn: &Connection, _: &dyn DataRoot) -> Result<(), Failure> {
    let mut events = conn.prepare(concat!(
        "SELECT id, metadata_json FROM previous.audit_events WHERE ",
        large_event!()
    ))?;
    let mut update = conn.prepare("UPDATE audit_events SET metadata_json = ?2 WHERE id = ?1")?;
    let mut rows = events.query([])?;
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let metadata: String = row.get(1)?;
        update.execute(params![id, record_content::search_keys(conn, &metadata)?])?;
        Record::Event(&id).store(conn, &metadata)?;
    }
    let mut reports = conn.prepare(
        "SELECT old.turn_id, old.report_json FROM context_snapshots new
         JOIN previous.context_snapshots old ON old.rowid = new.rowid
         WHERE new.shared_bytes IS NOT NULL",
    )?;
    let mut rows = reports.query([])?;
    while let Some(row) = rows.next()? {
        Record::Snapshot(&row.get::<_, String>(0)?).store(conn, &row.get::<_, String>(1)?)?;
    }
    Ok(())
}

/// What holds the work a row's metadata keeps at `$path`, in the next form's
/// words.
macro_rules! held_by_now {
    ($path:literal) => {
        concat!(
            "json((SELECT json_group_array(json(iif(
                 json_extract(holder.value, '$.preset') = 'read_only',
                 json_set(holder.value, '$.preset', 'workspace',
                          '$.ask_before_changes', json('true')),
                 holder.value)))
             FROM json_each(metadata_json, '",
            $path,
            "') AS holder))"
        )
    };
}

pub(super) const STEP: Step = Step {
    afterwards: AFTERWARDS,
    from_data_root: Some(share_records),
    values: &[
        ColumnValue {
            table: "audit_events",
            column: "metadata_json",
            value: concat!(
                "CASE WHEN ",
                large_event!(),
                " THEN '{}' ELSE metadata_json END"
            ),
        },
        ColumnValue {
            table: "audit_events",
            column: "shared_bytes",
            value: concat!(
                "CASE WHEN ",
                large_event!(),
                " THEN octet_length(metadata_json) END"
            ),
        },
        ColumnValue {
            table: "context_snapshots",
            column: "report_json",
            value: "CASE WHEN octet_length(report_json) >= 4096 THEN '' ELSE report_json END",
        },
        ColumnValue {
            table: "context_snapshots",
            column: "shared_bytes",
            value: "CASE WHEN octet_length(report_json) >= 4096 THEN octet_length(report_json) END",
        },
        ColumnValue {
            table: "secrets",
            column: "last_used_at",
            value: "(
            SELECT MAX(event.created_at) FROM previous.audit_events AS event
            WHERE event.entity_kind = 'secret' AND event.entity_id = secrets.id
              AND event.event_kind = 'accessed'
        )",
        },
        ColumnValue {
            table: "sessions",
            column: "permission_preset",
            value: "CASE permission_preset WHEN 'read_only' THEN 'workspace'
                ELSE permission_preset END",
        },
        ColumnValue {
            table: "sessions",
            column: "ask_before_changes",
            value: "permission_preset IS 'read_only'",
        },
    ],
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

const AFTERWARDS: &str = concat!(
    "
        INSERT INTO skill_switches (skill_name, switched_on, changed_at)
        SELECT 'workflow-authoring', 1, strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
        WHERE EXISTS (SELECT 1 FROM workflow_scripts)
           OR EXISTS (SELECT 1 FROM workflow_runs)
        ON CONFLICT (skill_name) DO NOTHING;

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
        );
",
    // Hold what an agent set going as this form says it.
    "
        UPDATE audit_events AS kept
        SET metadata_json = json_set(kept.metadata_json, '$.held_by', json_array())
        WHERE kept.event_kind = 'work_behind' AND kept.entity_kind = 'schedule'
          AND json_extract(kept.metadata_json, '$.carried_from') = '0.2.0'
          AND (
              SELECT max(theirs.rowid) FROM audit_events AS theirs
              WHERE theirs.entity_kind = 'schedule' AND theirs.entity_id = kept.entity_id
                AND theirs.session_id IS NULL AND theirs.event_kind = 'configuration_change'
                AND json_extract(theirs.metadata_json, '$.action') = 'update_schedule'
                AND theirs.rowid < kept.rowid
          ) > (
              SELECT max(agents.rowid) FROM audit_events AS agents
              WHERE agents.entity_kind = 'schedule' AND agents.entity_id = kept.entity_id
                AND agents.rowid < kept.rowid
                AND ((agents.event_kind = 'work_behind'
                      AND json_extract(agents.metadata_json, '$.carried_from') IS NULL
                      AND json_extract(agents.metadata_json, '$.sessions[0]')
                          = json_extract(kept.metadata_json, '$.held_by[0].session'))
                  OR (agents.event_kind = 'configuration_change'
                      AND json_extract(agents.metadata_json, '$.action')
                          IN ('create_schedule', 'update_schedule', 'resume_schedule')
                      AND agents.session_id
                          = json_extract(kept.metadata_json, '$.held_by[0].session')))
          );

        UPDATE audit_events
        SET metadata_json = json_insert(json_remove(metadata_json, '$.held_by'),
                                        '$.carried_from', '0.4.0')
        WHERE event_kind = 'work_behind'
          AND json_extract(metadata_json, '$.sessions[0]') IS NOT NULL
          AND json_array_length(metadata_json, '$.held_by') = 0
          AND json_extract(metadata_json, '$.carried_from') IS NULL;

        UPDATE audit_events
        SET metadata_json = json_insert(
            json_set(metadata_json, '$.held_by', ",
    held_by_now!("$.held_by"),
    "), '$.carried_from', '0.4.0')
        WHERE event_kind = 'work_behind'
          AND EXISTS (SELECT 1 FROM json_each(metadata_json, '$.held_by') AS holder
                      WHERE json_extract(holder.value, '$.preset') = 'read_only');

        UPDATE workflow_scripts AS script
        SET held_by_json = nullif((
            SELECT json_group_array(json_object(
                'session', author.id, 'preset', author.permission_preset,
                'ask_before_changes', json(iif(author.ask_before_changes, 'true', 'false'))))
            FROM sessions AS author
            WHERE author.id IN (
                SELECT change.session_id FROM audit_events AS change
                WHERE change.entity_kind = 'workflow_script' AND change.entity_id = script.id
                  AND change.event_kind = 'configuration_change'
                  AND change.rowid > (
                      SELECT coalesce(max(theirs.rowid), 0) FROM audit_events AS theirs
                      WHERE theirs.entity_kind = 'workflow_script'
                        AND theirs.entity_id = script.id AND theirs.session_id IS NULL
                        AND theirs.event_kind = 'configuration_change'
                        AND json_extract(theirs.metadata_json, '$.action')
                            = 'update_workflow_script'))
        ), '[]');

        UPDATE sessions
        SET metadata_json = json_remove(metadata_json, '$.opened_in_work.held_by')
        WHERE json_valid(metadata_json)
          AND json_extract(metadata_json, '$.opened_in_work.sessions[0]') IS NOT NULL
          AND json_array_length(metadata_json, '$.opened_in_work.held_by') = 0;

        UPDATE sessions
        SET metadata_json = json_set(metadata_json, '$.opened_in_work.held_by', ",
    held_by_now!("$.opened_in_work.held_by"),
    ")
        WHERE json_valid(metadata_json)
          AND EXISTS (SELECT 1 FROM json_each(metadata_json, '$.opened_in_work.held_by') AS holder
                      WHERE json_extract(holder.value, '$.preset') = 'read_only');
",
);

#[cfg(test)]
mod tests {
    use rusqlite::Connection;
    use serde_json::{Value, json};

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
    fn writing_workflows_stays_on_for_whoever_has_one() {
        let topic = "INSERT INTO topics (id, name, slug, is_general, created_at, updated_at)
                     VALUES ('topic', 'topic', 'topic', 1, 'now', 'now');";
        let saved = "INSERT INTO workflow_scripts (id, topic_id, name, description, created_at,
                                                   updated_at)
                     VALUES ('script', 'topic', 'digest', 'A digest.', 'now', 'now');";
        let switched_off = "INSERT INTO skill_switches (skill_name, switched_on, changed_at)
                            VALUES ('workflow-authoring', 0, 'then');";
        for version in ["0.1.0", "0.2.0", "0.3.0", "0.4.0"] {
            for (rows, on) in [
                (topic.to_owned(), None),
                (format!("{topic}{saved}"), Some(true)),
                (format!("{topic}{saved}{switched_off}"), Some(false)),
            ] {
                let (_directory, store) = carried(version, &rows);
                let kept: Vec<bool> = store
                    .prepare(
                        "SELECT switched_on FROM skill_switches
                         WHERE skill_name = 'workflow-authoring'",
                    )
                    .unwrap()
                    .query_map([], |row| row.get(0))
                    .unwrap()
                    .collect::<Result<_, _>>()
                    .unwrap();
                assert_eq!(
                    kept,
                    on.into_iter().collect::<Vec<_>>(),
                    "{version}: {rows}"
                );
            }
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
    /// The metadata of a session of the carried store.
    fn session_metadata(store: &Connection, id: &str) -> Value {
        let stored: String = store
            .query_row(
                "SELECT metadata_json FROM sessions WHERE id = ?1",
                [id],
                |row| row.get(0),
            )
            .unwrap();
        serde_json::from_str(&stored).unwrap()
    }

    /// Each place 0.3.0 and 0.4.0 kept a preset with what an agent set going, as the
    /// next form says it.
    #[test]
    fn work_set_going_is_held_as_it_was() {
        let reads = json!({ "session": "reads", "preset": "read_only" });
        let asks = json!({ "session": "reads", "preset": "workspace", "ask_before_changes": true });
        let works = json!({ "session": "works", "preset": "workspace" });
        let free = json!({ "session": "free", "preset": "unrestricted" });
        let unsettled = json!({ "session": "old", "preset": null });
        let work = |held_by: Option<Value>| {
            let mut work = json!({ "sessions": ["reads", "works"], "runs": [], "whole": true });
            if let Some(held_by) = held_by {
                work["held_by"] = held_by;
            }
            work
        };
        // What was kept, and the holders it is carried with.
        let cases = [
            ("read-only", Some(json!([reads])), Some(json!([asks]))),
            (
                "several",
                Some(json!([works, reads, free, unsettled])),
                Some(json!([works, asks, free, unsettled])),
            ),
            ("as-it-was", Some(json!([works])), Some(json!([works]))),
            // Held by the nearest session, which the next form says by
            // naming no holders.
            ("nearest", Some(json!([])), None),
            ("before-0-3-0", None, None),
        ];

        let mut rows = "INSERT INTO topics (id, name, slug, is_general, created_at, updated_at)
             VALUES ('topic', 'topic', 'topic', 1, 'now', 'now');"
            .to_owned();
        for (id, kept, _) in &cases {
            let kept = work(kept.clone());
            for kind in ["schedule", "workflow_run", "session", "turn"] {
                rows += &format!(
                    "INSERT INTO audit_events (id, session_id, entity_kind, entity_id, event_kind,
                                               summary, metadata_json, created_at)
                     VALUES ('{kind}-{id}', NULL, '{kind}', '{id}', 'work_behind', 'kept',
                             '{kept}', 'then');"
                );
            }
            rows += &format!(
                "INSERT INTO sessions (id, topic_id, agent_id, created_at, updated_at, metadata_json)
                 VALUES ('{id}', 'topic', 'gateway', 'now', 'now', '{}');",
                json!({ "other": 1, "opened_in_work": kept })
            );
        }
        let nobodys = json!({ "sessions": [], "runs": [], "whole": true, "held_by": [] });
        rows += &format!(
            "INSERT INTO audit_events (id, session_id, entity_kind, entity_id, event_kind,
                                       summary, metadata_json, created_at)
             VALUES ('nobodys', NULL, 'schedule', 'nobodys', 'work_behind', 'kept', '{nobodys}',
                     'then');
             INSERT INTO sessions (id, topic_id, agent_id, created_at, updated_at, metadata_json)
             VALUES ('persons', 'topic', 'gateway', 'now', 'now', '{{\"other\":1}}'),
                    ('plain', 'topic', 'gateway', 'now', 'now', NULL);"
        );
        for version in ["0.3.0", "0.4.0"] {
            let (_directory, store) = carried(version, &rows);

            let event = |id: &str| -> Value {
                let (stored, summary, at): (String, String, String) = store
                    .query_row(
                        "SELECT metadata_json, summary, created_at FROM audit_events WHERE id = ?1",
                        [id],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                    )
                    .unwrap();
                assert_eq!((summary.as_str(), at.as_str()), ("kept", "then"), "{id}");
                let mut stored: Value = serde_json::from_str(&stored).unwrap();
                stored.as_object_mut().unwrap().remove("carried_from");
                stored
            };
            for (id, _, carried) in &cases {
                let carried = work(carried.clone());
                for kind in ["schedule", "workflow_run", "session", "turn"] {
                    assert_eq!(event(&format!("{kind}-{id}")), carried, "{kind} {id}");
                }
                assert_eq!(
                    session_metadata(&store, id),
                    json!({ "other": 1, "opened_in_work": carried }),
                    "{id}"
                );
            }
            assert_eq!(event("nobodys"), nobodys);
            assert_eq!(session_metadata(&store, "persons"), json!({ "other": 1 }));
            let left: i64 = store
                .query_row(
                    "SELECT (SELECT count(*) FROM audit_events WHERE metadata_json LIKE '%read_only%')
                          + (SELECT count(*) FROM sessions WHERE metadata_json LIKE '%read_only%')",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(left, 0);
        }
    }

    /// A workflow an agent saved is held to its conversation from the upgrade
    /// on. One the person changed since is their own.
    #[test]
    fn a_saved_workflow_is_held_to_the_conversations_that_wrote_it() {
        let mut rows = "
            INSERT INTO topics (id, name, slug, is_general, created_at, updated_at)
            VALUES ('topic', 'topic', 'topic', 1, 'now', 'now');
            INSERT INTO sessions (id, topic_id, agent_id, created_at, updated_at,
                                  permission_preset)
            VALUES ('reads', 'topic', 'gateway', 'now', 'now', 'read_only'),
                   ('works', 'topic', 'gateway', 'now', 'now', 'workspace');"
            .to_owned();
        let reads =
            json!({ "session": "reads", "preset": "workspace", "ask_before_changes": true });
        let works =
            json!({ "session": "works", "preset": "workspace", "ask_before_changes": false });
        // Who saved each in turn, `None` for the person, and what holds it.
        let cases = [
            ("agents", vec![Some("reads")], Some(json!([reads]))),
            (
                "two-agents",
                vec![Some("reads"), Some("works")],
                Some(json!([reads, works])),
            ),
            ("persons", vec![None], None),
            ("taken-over", vec![Some("reads"), None], None),
            (
                "given-back",
                vec![Some("reads"), None, Some("works")],
                Some(json!([works])),
            ),
        ];
        for (id, savings, _) in &cases {
            rows += &format!(
                "INSERT INTO workflow_scripts (id, topic_id, name, description, created_at,
                                               updated_at)
                 VALUES ('{id}', 'topic', '{id}', '', 'now', 'now');"
            );
            for (at, session) in savings.iter().enumerate() {
                let action = ["create_workflow_script", "update_workflow_script"][at.min(1)];
                let session = session.map_or("NULL".to_owned(), |id| format!("'{id}'"));
                rows += &format!(
                    "INSERT INTO audit_events (id, session_id, entity_kind, entity_id, event_kind,
                                               summary, metadata_json, created_at)
                     VALUES ('{id}-{at}', {session}, 'workflow_script', '{id}',
                             'configuration_change', '', '{{\"action\":\"{action}\"}}', 'then');"
                );
            }
        }
        for version in ["0.3.0", "0.4.0"] {
            let (_directory, store) = carried(version, &rows);
            for (id, _, held_by) in &cases {
                let kept: Option<String> = store
                    .query_row(
                        "SELECT held_by_json FROM workflow_scripts WHERE id = ?1",
                        [id],
                        |row| row.get(0),
                    )
                    .unwrap();
                let kept = kept.map(|kept| serde_json::from_str::<Value>(&kept).unwrap());
                assert_eq!(&kept, held_by, "{version} {id}");
            }
        }
    }

    #[test]
    fn a_read_only_session_becomes_a_workspace_one_that_asks_before_changes() {
        let rows = "
            INSERT INTO topics (id, name, slug, is_general, created_at, updated_at)
            VALUES ('topic', 'topic', 'topic', 1, 'now', 'now');
            INSERT INTO sessions (id, topic_id, agent_id, created_at, updated_at,
                                  permission_preset)
            VALUES ('read-only', 'topic', 'gateway', 'now', 'now', 'read_only'),
                   ('workspace', 'topic', 'gateway', 'now', 'now', 'workspace'),
                   ('unrestricted', 'topic', 'gateway', 'now', 'now', 'unrestricted'),
                   ('unsettled', 'topic', 'gateway', 'now', 'now', NULL);";
        for version in ["0.0.8", "0.1.0", "0.2.0", "0.3.0", "0.4.0"] {
            let (_directory, store) = carried(version, rows);
            for (id, expected) in [
                ("read-only", (Some("workspace"), true)),
                ("workspace", (Some("workspace"), false)),
                ("unrestricted", (Some("unrestricted"), false)),
                ("unsettled", (None, false)),
            ] {
                let kept: (Option<String>, bool) = store
                    .query_row(
                        "SELECT permission_preset, ask_before_changes FROM sessions WHERE id = ?1",
                        [id],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .unwrap();
                assert_eq!((kept.0.as_deref(), kept.1), expected, "{version}: {id}");
            }
        }
    }

    /// The step from 0.2.0 records what holds a schedule at the upgrade,
    /// whichever came first of the agent's part in it and a person's change.
    #[test]
    fn a_schedule_a_person_made_theirs_after_the_agents_part_is_held_to_nobody() {
        let change = |schedule: &str, action: &str, session: &str| {
            format!(
                r#"INSERT INTO audit_events (id, session_id, entity_kind, entity_id, event_kind,
                                             summary, metadata_json, created_at)
                   VALUES (lower(hex(randomblob(8))), {session}, 'schedule', '{schedule}',
                           'configuration_change', '', '{{"action":"{action}"}}', 'then');"#
            )
        };
        let work = |schedule: &str| {
            format!(
                r#"INSERT INTO audit_events (id, session_id, entity_kind, entity_id, event_kind,
                                             summary, metadata_json, created_at)
                   VALUES ('{schedule}', NULL, 'schedule', '{schedule}', 'work_behind', '',
                           '{{"sessions":["reads"],"runs":[],"whole":true}}', 'then');"#
            )
        };
        let schedule = |id: &str| {
            format!(
                "INSERT INTO schedules (id, message, status, kind, expression, session_policy,
                                        creator_kind, delivery_json, created_at, updated_at)
                 VALUES ('{id}', '', 'active', 'cron', '', 'fresh', 'agent', '{{}}', 'now', 'now');"
            )
        };
        let rows = [
            "INSERT INTO topics (id, name, slug, is_general, created_at, updated_at)
             VALUES ('topic', 'topic', 'topic', 1, 'now', 'now');
             INSERT INTO sessions (id, topic_id, agent_id, created_at, updated_at, permission_preset)
             VALUES ('reads', 'topic', 'gateway', 'now', 'now', 'read_only'),
                    ('works', 'topic', 'gateway', 'now', 'now', 'workspace');"
                .to_owned(),
            schedule("theirs"),
            work("theirs"),
            change("theirs", "update_schedule", "NULL"),
            schedule("paused"),
            work("paused"),
            change("paused", "pause_schedule", "NULL"),
            schedule("resumed-since"),
            change("resumed-since", "create_schedule", "'reads'"),
            change("resumed-since", "update_schedule", "NULL"),
            change("resumed-since", "resume_schedule", "'works'"),
        ]
        .concat();
        let (_directory, store) = carried("0.2.0", &rows);

        let held: Vec<(String, String)> = store
            .prepare(
                "SELECT entity_id, json_extract(holder.value, '$.session')
                 FROM audit_events, json_each(metadata_json, '$.held_by') AS holder
                 WHERE event_kind = 'work_behind' ORDER BY 1, 2",
            )
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            held,
            [("paused", "reads"), ("resumed-since", "works")]
                .map(|(schedule, session)| (schedule.to_owned(), session.to_owned()))
        );
    }
}
