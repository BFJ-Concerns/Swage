//! The step from the schema release 0.3.0 shipped to the release after it.
//!
//! It carries schedule outcomes, firing times and agent choices forward.
//! Before schedules recorded their dependence on a deleted topic agent,
//! the scoped deletion was recorded in the configuration audit trail.
//! Only schedules already made at that point need the topic definition.
//!
//! 0.3.0 kept which Codex thread a conversation was held in, and what the
//! thread was started with, in columns of their own. The next form keeps it
//! as it keeps every installed program's conversation. The ids are left, and
//! with them goes nothing a person had: 0.3.0 went on with a thread only
//! while the Codex process that started it ran, which no upgrade outlasts.
//! The conversation's next turn on Codex starts a new thread, handed
//! everything said, as one on 0.3.0 would have after a restart. The same
//! holds for a thread carried from an earlier release.

use super::{LeftBehind, Step};

pub(super) const STEP: Step = Step {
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
    afterwards: "
        -- The release kept a stop in the script result alone. Both a
        -- requested stop and a shutdown could leave this pair.
        UPDATE schedule_runs SET state = 'stopped'
        WHERE state = 'failed' AND json_extract(script_json, '$.result') = 'stopped';

        UPDATE schedules AS s SET requires_topic_agent = 1
        WHERE EXISTS (
            SELECT 1 FROM audit_events AS e
            WHERE e.entity_kind = 'agent_definition'
              AND e.entity_id = coalesce(s.agent_id || '@' || s.topic_id,
                  (SELECT agent_id || '@' || topic_id FROM sessions WHERE id = s.session_id))
              AND e.event_kind = 'configuration_change'
              AND json_extract(e.metadata_json, '$.action') = 'delete_agent_definition'
              AND e.created_at >= s.created_at
        );

        -- 0.3.0 stamped only clock firings. Prefer the recorded start of
        -- the latest run outside the clock. If all runs have aged out,
        -- the audit trail can still say when a run was last active.
        WITH retained AS (
            SELECT schedule_id, max(created_at) AS at FROM schedule_runs
            WHERE trigger_kind IN ('manual', 'agent') GROUP BY schedule_id
        )
        UPDATE schedules AS s SET last_run_at = retained.at
        FROM retained WHERE retained.schedule_id = s.id
          AND (s.last_run_at IS NULL OR retained.at > s.last_run_at);

        WITH audited AS (
            SELECT json_extract(metadata_json, '$.schedule_id') AS schedule_id,
                   max(created_at) AS at
            FROM audit_events WHERE entity_kind = 'schedule_run'
              AND event_kind IN ('state_transition', 'script_ended')
            GROUP BY json_extract(metadata_json, '$.schedule_id')
        )
        UPDATE schedules AS s SET last_run_at = audited.at
        FROM audited WHERE audited.schedule_id = s.id AND s.last_run_at IS NULL;",
    ..Step::BY_NAME
};

#[cfg(test)]
mod tests {
    use rusqlite::Connection;

    use super::super::{CARRIED, NoDataRoot, made_by_release};
    use crate::sqlite::carry;

    #[test]
    fn stopped_scripts_are_distinct_from_failed_scripts_and_turns() {
        let (_directory, path) = made_by_release::store(
            "0.3.0",
            r#"INSERT INTO schedules (id,message,status,kind,expression,session_policy,creator_kind,delivery_json,created_at,updated_at)
               VALUES ('s','','paused','cron','','fresh','user','{}','now','now');
               INSERT INTO schedule_runs (id,schedule_id,trigger_kind,state,script_json,error_message,created_at)
               VALUES ('1','s','manual','failed','{"result":"stopped"}','Stopped by you','now'),
                      ('2','s','tick','failed','{"result":"stopped"}','Shutdown','now'),
                      ('3','s','agent','failed','{"result":"failed"}','Script failed','now'),
                      ('4','s','tick','failed','{"result":"wake_agent"}','Turn failed','now'),
                      ('5','s','tick','failed',NULL,'No script','now');"#,
        );
        let from = CARRIED.iter().position(|r| r.version == "0.3.0").unwrap();
        carry::forward(&path, CARRIED, from, &NoDataRoot).unwrap();
        let db = rusqlite::Connection::open(path).unwrap();
        let outcomes = db
            .prepare("SELECT state || ' ' || error_message FROM schedule_runs ORDER BY id")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(
            outcomes,
            [
                "stopped Stopped by you",
                "stopped Shutdown",
                "failed Script failed",
                "failed Turn failed",
                "failed No script",
            ]
        );
    }

    #[test]
    fn runs_outside_the_clock_survive_retention() {
        let (_directory, path) = made_by_release::store(
            "0.3.0",
            r#"INSERT INTO schedules (id,message,status,kind,expression,session_policy,creator_kind,delivery_json,created_at,updated_at)
               VALUES ('kept','','paused','cron','','fresh','user','{}','now','now'),
                      ('pruned','','paused','cron','','fresh','user','{}','now','now'),
                      ('new','','paused','cron','','fresh','user','{}','now','now');
               INSERT INTO schedule_runs (id,schedule_id,trigger_kind,state,created_at)
               VALUES ('1','kept','agent','skipped','2026-01-01T00:00:00+00:00');
               INSERT INTO audit_events (id,entity_kind,entity_id,event_kind,summary,metadata_json,created_at)
               VALUES ('2','schedule_run','gone','script_ended','','{"schedule_id":"pruned"}','2026-01-02T00:00:00+00:00');"#,
        );
        let from = CARRIED.iter().position(|r| r.version == "0.3.0").unwrap();
        carry::forward(&path, CARRIED, from, &NoDataRoot).unwrap();
        let db = rusqlite::Connection::open(path).unwrap();
        let stamp = |id| {
            db.query_row(
                "SELECT last_run_at FROM schedules WHERE id = ?1",
                [id],
                |row| row.get::<_, Option<String>>(0),
            )
            .unwrap()
        };
        assert_eq!(stamp("kept").as_deref(), Some("2026-01-01T00:00:00+00:00"));
        assert_eq!(
            stamp("pruned").as_deref(),
            Some("2026-01-02T00:00:00+00:00")
        );
        assert_eq!(stamp("new"), None);
    }

    #[test]
    fn a_global_namesake_cannot_take_over_after_a_recorded_topic_deletion() {
        let (_directory, path) = made_by_release::store(
            "0.3.0",
            r#"INSERT INTO topics (id, name, slug, created_at, updated_at)
               VALUES ('topic','Topic','topic','now','now'), ('other','Other','other','now','now');
               INSERT INTO sessions (id, topic_id, agent_id, created_at, updated_at)
               VALUES ('conversation','topic','reader','now','now');
               INSERT INTO agent_definitions (id, display_name, created_at, updated_at)
               VALUES ('reader','Global reader','now','now');
               INSERT INTO schedules (id,message,status,kind,expression,session_policy,topic_id,
                                      agent_id,session_id,creator_kind,delivery_json,created_at,updated_at)
               VALUES ('fresh','','paused','cron','','fresh','topic','reader',NULL,'user','{}','2026-01-01T00:00:00+00:00','now'),
                      ('continued','','active','cron','','continuation',NULL,NULL,'conversation','agent','{}','2026-01-01T00:00:00+00:00','now'),
                      ('later','','active','cron','','fresh','topic','reader',NULL,'user','{}','2026-01-03T00:00:00+00:00','now'),
                      ('elsewhere','','active','cron','','fresh','other','reader',NULL,'user','{}','2026-01-01T00:00:00+00:00','now');
               INSERT INTO audit_events (id,entity_kind,entity_id,event_kind,summary,metadata_json,created_at)
               VALUES ('1','agent_definition','reader@topic','configuration_change','','{"action":"delete_agent_definition"}','2026-01-02T00:00:00+00:00'),
                      ('2','agent_definition','reader@other','configuration_change','','{"action":"upsert_agent_definition"}','2026-01-02T00:00:00+00:00'),
                      ('3','agent_definition','reader@global','configuration_change','','{"action":"delete_agent_definition"}','2026-01-02T00:00:00+00:00');"#,
        );
        let from = CARRIED.iter().position(|r| r.version == "0.3.0").unwrap();
        carry::forward(&path, CARRIED, from, &NoDataRoot).unwrap();
        let db = rusqlite::Connection::open(path).unwrap();
        let blocked = db
            .prepare("SELECT id FROM schedules WHERE requires_topic_agent ORDER BY id")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(blocked, ["continued", "fresh"]);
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
        for version in ["0.1.0", "0.2.0", "0.3.0"] {
            let (_directory, path) = made_by_release::store(version, rows);
            let from = CARRIED
                .iter()
                .position(|release| release.version == version)
                .unwrap();
            carry::forward(&path, CARRIED, from, &NoDataRoot).unwrap();
            let kept: Vec<(String, Option<String>)> = Connection::open(path)
                .unwrap()
                .prepare("SELECT id, program_conversation_json FROM threads")
                .unwrap()
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            assert_eq!(kept, [("held".to_owned(), None)], "{version}");
        }
    }

    /// What 0.3.0 noted of a conversation Claude Code or Antigravity keeps is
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
        let (_directory, path) = made_by_release::store("0.3.0", &rows);
        let from = CARRIED
            .iter()
            .position(|release| release.version == "0.3.0")
            .unwrap();
        carry::forward(&path, CARRIED, from, &NoDataRoot).unwrap();
        let carried: String = Connection::open(path)
            .unwrap()
            .query_row("SELECT program_conversation_json FROM threads", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(carried, noted);
        serde_json::from_str::<crate::model::ProgramConversation>(&carried).unwrap();
    }
}
