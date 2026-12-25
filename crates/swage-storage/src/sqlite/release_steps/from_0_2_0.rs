//! The step from the schema release 0.2.0 shipped to the release after it.
//!
//! 0.2.0 shipped the `project-docs` skill switched on, as every release
//! before it did. The next form ships it off, with the other skills that
//! serve people who keep a repository. An install that has it on keeps it, by
//! a row a person can switch off again; one where a person has switched it
//! keeps their choice.
//!
//! 0.2.0 kept, with what an agent set going, which sessions' work it was, the
//! nearest first (a `work_behind` audit event, or `opened_in_work` in the
//! metadata of a session that work opened). The next form holds that work to
//! those sessions' permission presets, and keeps with it the preset each had,
//! which goes on holding it once the session is deleted. A carried store's
//! work is held by its nearest session alone, under the preset that session
//! has at the upgrade. A record in the audit trail is never rewritten, so
//! that is said in an event of its own beside it. Work whose nearest session
//! was already deleted has no preset on record anywhere, and is held by none.
//! A turn's and a reply control's work is over by the time a store is
//! carried, and is left as it is.

use super::Step;

pub(super) const STEP: Step = Step {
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
                       'held_by', json_array(json_object('session', nearest.id,
                                                         'preset', nearest.permission_preset)),
                       'carried_from', '0.2.0'),
           strftime('%Y-%m-%dT%H:%M:%f+00:00', 'now')
    FROM audit_events AS work
    JOIN sessions AS nearest ON nearest.id = json_extract(work.metadata_json, '$.sessions[0]')
    WHERE work.event_kind = 'work_behind'
      AND work.entity_kind IN ('schedule', 'workflow_run', 'session')
      AND nearest.permission_preset IS NOT NULL;

    UPDATE sessions
    SET metadata_json = json_set(sessions.metadata_json, '$.opened_in_work.held_by',
            json_array(json_object('session', nearest.id, 'preset', nearest.permission_preset)))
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
        ]
        .concat();
        let (_directory, store) = carried("0.2.0", &rows);

        let held_by = json!([{ "session": "reads", "preset": "read_only" }]);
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
}
