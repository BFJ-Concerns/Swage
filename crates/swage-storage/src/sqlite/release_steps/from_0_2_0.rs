//! The step from the schema release 0.2.0 shipped to the release after it.
//!
//! 0.2.0 shipped the `project-docs` skill switched on, as every release
//! before it did. The next form ships it off, with the other skills that
//! serve people who keep a repository. An install that has it on keeps it, by
//! a row a person can switch off again; one where a person has switched it
//! keeps their choice.
//!
//! 0.2.0 also had a preset, `read_only`, that refused every change. In the
//! next form asking before changes is a setting of its own beside the preset,
//! so a `read_only` session is carried as a `workspace` one that asks: what
//! was refused waits for the person's yes, or is refused where nobody is
//! there to give it.
//!
//! 0.2.0 kept, with what an agent set going, which sessions' work it was, the
//! nearest first (a `work_behind` audit event, or `opened_in_work` in the
//! metadata of a session that work opened). The next form holds that work to
//! those sessions' permission presets, and to asking before changes where they
//! ask, and keeps with it what each had, which goes on holding it once the
//! session is deleted. A carried store's work is held by its nearest session
//! alone, under what that session has at the upgrade. A record in the audit trail is never rewritten, so
//! that is said in an event of its own beside it. Work whose nearest session
//! was already deleted has no preset on record anywhere, and is held by none.
//! A turn's and a reply control's work is over by the time a store is
//! carried, and is left as it is.
//!
//! A schedule or a workflow run from 0.0.8 or before has no such event. An
//! agent's part in a schedule is in the record of each change it made, filed
//! under its session and deleted with it; a run names the session that
//! dispatched it. Each of those sessions' presets is kept in an event too.
//! It names no session as the work's own, since the gateway goes on reading
//! whose work it was from those older records while they are there.
//!
//! A schedule a person has changed since is theirs in the next form, and what
//! an agent did to it before that holds it to nothing, so no preset is kept
//! for it.

use super::{ColumnValue, Step};

pub(super) const STEP: Step = Step {
    values: &[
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
    afterwards: AFTERWARDS,
    ..Step::BY_NAME
};

const AFTERWARDS: &str = concat!(
    // Keep on the skill 0.2.0 had on that the next form ships off.
    "
    INSERT INTO skill_switches (skill_name, switched_on, changed_at)
    SELECT 'project-docs', 1, strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
    WHERE NOT EXISTS (SELECT 1 FROM skill_switches WHERE skill_name = 'project-docs');
",
    // Keep the preset that holds each piece of work an agent set going.
    "
    INSERT INTO audit_events
        (id, session_id, entity_kind, entity_id, event_kind, summary, metadata_json, created_at)
    SELECT 'work-held-carried-' || work.id, work.session_id, work.entity_kind, work.entity_id,
           'work_behind',
           'Kept the permission preset of the session whose work this is',
           json_object('sessions', json_array(nearest.id), 'runs', json_array(),
                       'whole', json('true'),
                       'held_by', json_array(json_object(
                           'session', nearest.id, 'preset', nearest.permission_preset,
                           'ask_before_changes',
                           json(iif(nearest.ask_before_changes, 'true', 'false')))),
                       'carried_from', '0.2.0'),
           strftime('%Y-%m-%dT%H:%M:%f+00:00', 'now')
    FROM audit_events AS work
    JOIN sessions AS nearest ON nearest.id = json_extract(work.metadata_json, '$.sessions[0]')
    WHERE work.event_kind = 'work_behind'
      AND work.entity_kind IN ('schedule', 'workflow_run', 'session')
      AND nearest.permission_preset IS NOT NULL
      AND NOT EXISTS (
          SELECT 1 FROM audit_events AS theirs
          WHERE theirs.entity_kind = 'schedule' AND work.entity_kind = 'schedule'
            AND theirs.entity_id = work.entity_id AND theirs.session_id IS NULL
            AND theirs.event_kind = 'configuration_change'
            AND json_extract(theirs.metadata_json, '$.action') = 'update_schedule'
            AND theirs.rowid > work.rowid);

    INSERT INTO audit_events
        (id, session_id, entity_kind, entity_id, event_kind, summary, metadata_json, created_at)
    SELECT 'work-held-carried-' || started.entity_id || '-' || starter.id, NULL,
           started.entity_kind, started.entity_id, 'work_behind',
           'Kept the permission preset of a session that set this going',
           json_object('sessions', json_array(), 'runs', json_array(),
                       'whole', json(started.whole),
                       'held_by', json_array(json_object(
                           'session', starter.id, 'preset', starter.permission_preset,
                           'ask_before_changes',
                           json(iif(starter.ask_before_changes, 'true', 'false')))),
                       'carried_from', '0.2.0'),
           strftime('%Y-%m-%dT%H:%M:%f+00:00', 'now')
    FROM (
        SELECT DISTINCT 'schedule' AS entity_kind, change.entity_id, change.session_id,
               'true' AS whole
        FROM audit_events AS change JOIN schedules ON schedules.id = change.entity_id
        WHERE change.entity_kind = 'schedule' AND change.event_kind = 'configuration_change'
          AND json_extract(change.metadata_json, '$.action')
              IN ('create_schedule', 'update_schedule', 'resume_schedule')
          AND NOT EXISTS (
              SELECT 1 FROM audit_events AS theirs
              WHERE theirs.entity_kind = 'schedule' AND theirs.entity_id = change.entity_id
                AND theirs.session_id IS NULL AND theirs.event_kind = 'configuration_change'
                AND json_extract(theirs.metadata_json, '$.action') = 'update_schedule'
                AND theirs.rowid > change.rowid)
        UNION ALL
        -- Who began a run with no event of its own cannot be read whole.
        SELECT 'workflow_run', run.id, run.dispatching_session_id, 'false'
        FROM workflow_runs AS run
        WHERE NOT EXISTS (
            SELECT 1 FROM audit_events AS work
            WHERE work.event_kind = 'work_behind' AND work.entity_kind = 'workflow_run'
              AND work.entity_id = run.id)
    ) AS started
    JOIN sessions AS starter ON starter.id = started.session_id
    WHERE starter.permission_preset IS NOT NULL
      AND NOT EXISTS (
          SELECT 1 FROM audit_events AS work
          WHERE work.event_kind = 'work_behind' AND work.entity_kind = started.entity_kind
            AND work.entity_id = started.entity_id
            AND json_extract(work.metadata_json, '$.sessions[0]') = starter.id);

    UPDATE sessions
    SET metadata_json = json_set(sessions.metadata_json, '$.opened_in_work.held_by',
            json_array(json_object(
                'session', nearest.id, 'preset', nearest.permission_preset,
                'ask_before_changes', json(iif(nearest.ask_before_changes, 'true', 'false')))))
    FROM sessions AS nearest
    WHERE json_valid(sessions.metadata_json)
      AND nearest.id = json_extract(sessions.metadata_json, '$.opened_in_work.sessions[0]')
      AND nearest.permission_preset IS NOT NULL;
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

    /// Whether the carried store has a row for the skill, and what it says.
    fn project_docs(store: &Connection) -> Option<bool> {
        store
            .query_row(
                "SELECT switched_on FROM skill_switches WHERE skill_name = 'project-docs'",
                [],
                |row| row.get(0),
            )
            .ok()
    }

    #[test]
    fn a_carried_install_keeps_project_docs_as_it_had_it() {
        for version in ["0.0.8", "0.1.0", "0.2.0"] {
            let (_directory, store) = carried(version, "");
            assert_eq!(project_docs(&store), Some(true), "{version} had it on");
        }
        for version in ["0.1.0", "0.2.0"] {
            for chosen in [false, true] {
                let switched = format!(
                    "INSERT INTO skill_switches (skill_name, switched_on, changed_at)
                     VALUES ('project-docs', {chosen}, 'then');"
                );
                let (_directory, store) = carried(version, &switched);
                assert_eq!(
                    project_docs(&store),
                    Some(chosen),
                    "a person's choice on {version} stands"
                );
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
        for version in ["0.0.8", "0.1.0", "0.2.0"] {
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

    #[test]
    fn work_an_agent_set_going_keeps_the_preset_that_holds_it() {
        let work = |nearest: &str| {
            format!(r#"{{"sessions":["{nearest}","further"],"runs":[],"whole":true}}"#)
        };
        let event = |id: &str, kind: &str, nearest: &str| {
            format!(
                "INSERT INTO audit_events (id, session_id, entity_kind, entity_id, event_kind,
                                           summary, metadata_json, created_at)
                 VALUES ('{id}', NULL, '{kind}', '{id}', 'work_behind', '', '{}', 'then');",
                work(nearest)
            )
        };
        let rows = [
            "INSERT INTO topics (id, name, slug, is_general, created_at, updated_at)
             VALUES ('topic', 'topic', 'topic', 1, 'now', 'now');
             INSERT INTO sessions (id, topic_id, agent_id, created_at, updated_at, permission_preset)
             VALUES ('reads', 'topic', 'gateway', 'now', 'now', 'read_only'),
                    ('further', 'topic', 'gateway', 'now', 'now', 'workspace'),
                    ('unsettled', 'topic', 'gateway', 'now', 'now', NULL);"
                .to_owned(),
            format!(
                "INSERT INTO sessions (id, topic_id, agent_id, created_at, updated_at, metadata_json)
                 VALUES ('opened', 'topic', 'gateway', 'now', 'now',
                         '{{\"other\":1,\"opened_in_work\":{}}}'),
                        ('persons', 'topic', 'gateway', 'now', 'now', '{{\"other\":1}}');",
                work("reads")
            ),
            event("daily", "schedule", "reads"),
            event("run", "workflow_run", "reads"),
            event("unknown", "schedule", "unsettled"),
            event("orphaned", "schedule", "deleted"),
            event("ended", "turn", "reads"),
            event("persons-now", "schedule", "reads"),
            "INSERT INTO audit_events (id, session_id, entity_kind, entity_id, event_kind,
                                       summary, metadata_json, created_at)
             VALUES ('changed', NULL, 'schedule', 'persons-now', 'configuration_change', '',
                     '{\"action\":\"update_schedule\"}', 'then'),
                    ('paused', NULL, 'schedule', 'daily', 'configuration_change', '',
                     '{\"action\":\"pause_schedule\"}', 'then');"
                .to_owned(),
        ]
        .concat();
        let (_directory, store) = carried("0.2.0", &rows);

        let held_by = json!([
            { "session": "reads", "preset": "workspace", "ask_before_changes": true }
        ]);
        let added: Vec<(String, String, String)> = store
            .prepare(
                "SELECT entity_kind, entity_id, metadata_json FROM audit_events
                 WHERE event_kind = 'work_behind' AND created_at <> 'then' ORDER BY entity_id",
            )
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let added: Vec<(String, String, Value)> = added
            .into_iter()
            .map(|(kind, id, metadata)| (kind, id, serde_json::from_str(&metadata).unwrap()))
            .collect();
        let expected = json!({
            "sessions": ["reads"], "runs": [], "whole": true,
            "held_by": held_by, "carried_from": "0.2.0",
        });
        assert_eq!(
            added,
            [("schedule", "daily"), ("workflow_run", "run")].map(|(kind, id)| (
                kind.to_owned(),
                id.to_owned(),
                expected.clone()
            ))
        );

        let metadata = |id: &str| -> Value {
            let stored: String = store
                .query_row(
                    "SELECT metadata_json FROM sessions WHERE id = ?1",
                    [id],
                    |row| row.get(0),
                )
                .unwrap();
            serde_json::from_str(&stored).unwrap()
        };
        let mut opened: Value = serde_json::from_str(&work("reads")).unwrap();
        opened["held_by"] = held_by;
        assert_eq!(
            metadata("opened"),
            json!({ "other": 1, "opened_in_work": opened })
        );
        assert_eq!(metadata("persons"), json!({ "other": 1 }));
    }

    /// 0.0.8 kept an agent's part in a schedule only in the record of its
    /// changes, and in a workflow run only the session that dispatched it.
    #[test]
    fn work_set_going_before_its_beginnings_were_kept_has_its_presets_too() {
        let change = |schedule: &str, action: &str, session: &str| {
            format!(
                r#"INSERT INTO audit_events (id, session_id, entity_kind, entity_id, event_kind,
                                             summary, metadata_json, created_at)
                   VALUES (lower(hex(randomblob(8))), {session}, 'schedule', '{schedule}',
                           'configuration_change', '', '{{"action":"{action}"}}', 'then');"#
            )
        };
        let rows = [
            "INSERT INTO topics (id, name, slug, is_general, created_at, updated_at)
             VALUES ('topic', 'topic', 'topic', 1, 'now', 'now');
             INSERT INTO sessions (id, topic_id, agent_id, created_at, updated_at, permission_preset)
             VALUES ('reads', 'topic', 'gateway', 'now', 'now', 'read_only'),
                    ('works', 'topic', 'gateway', 'now', 'now', 'workspace');
             INSERT INTO schedules (id, message, status, kind, expression, session_policy,
                                    creator_kind, delivery_json, created_at, updated_at)
             VALUES ('old', '', 'active', 'cron', '', 'fresh', 'agent', '{}', 'now', 'now'),
                    ('persons-now', '', 'active', 'cron', '', 'fresh', 'agent', '{}', 'now', 'now'),
                    ('kept', '', 'active', 'cron', '', 'fresh', 'agent', '{}', 'now', 'now'),
                    ('persons', '', 'active', 'cron', '', 'fresh', 'user', '{}', 'now', 'now');
             INSERT INTO workflow_runs (id, topic_id, source_hash, args_json, budget_json, state,
                                        engine_version, dispatch_bound_agent_ids_json,
                                        dispatch_bound_task_definition_ids_json, models_json, created_at,
                                        dispatching_session_id)
             VALUES ('run', 'topic', 'hash', '{}', '{}', 'running', 'engine', '[]', '[]', '{}', 'now',
                     'reads'),
                    ('persons-run', 'topic', 'hash', '{}', '{}', 'running', 'engine', '[]', '[]', '{}', 'now',
                     NULL);
             INSERT INTO audit_events (id, session_id, entity_kind, entity_id, event_kind,
                                       summary, metadata_json, created_at)
             VALUES ('kept', NULL, 'schedule', 'kept', 'work_behind', '',
                     '{\"sessions\":[\"reads\"],\"runs\":[],\"whole\":true}', 'then');"
                .to_owned(),
            change("old", "create_schedule", "'reads'"),
            change("old", "update_schedule", "'reads'"),
            change("old", "resume_schedule", "'works'"),
            change("kept", "create_schedule", "'reads'"),
            change("persons-now", "create_schedule", "'reads'"),
            change("persons-now", "update_schedule", "NULL"),
            change("persons-now", "resume_schedule", "'works'"),
            change("persons", "create_schedule", "NULL"),
            change("persons", "pause_schedule", "'reads'"),
            change("deleted", "create_schedule", "'reads'"),
        ]
        .concat();
        let (_directory, store) = carried("0.2.0", &rows);

        let added: Vec<(String, String, String, bool, bool)> = store
            .prepare(
                "SELECT entity_id, json_extract(metadata_json, '$.held_by[0].session'),
                        json_extract(metadata_json, '$.held_by[0].preset'),
                        json_extract(metadata_json, '$.held_by[0].ask_before_changes'),
                        json_extract(metadata_json, '$.whole')
                 FROM audit_events
                 WHERE event_kind = 'work_behind' AND created_at <> 'then' AND session_id IS NULL
                 ORDER BY 1, 2",
            )
            .unwrap()
            .query_map([], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            })
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            added,
            [
                ("kept", "reads", "workspace", true, true),
                ("old", "reads", "workspace", true, true),
                ("old", "works", "workspace", false, true),
                ("persons-now", "works", "workspace", false, true),
                ("run", "reads", "workspace", true, false),
            ]
            .map(|(id, session, preset, asks, whole)| (
                id.to_owned(),
                session.to_owned(),
                preset.to_owned(),
                asks,
                whole
            ))
        );
    }
}
