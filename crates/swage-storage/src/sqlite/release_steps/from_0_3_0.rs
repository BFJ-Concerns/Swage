//! The step from the schema release 0.3.0 shipped to the release after it.
//!
//! It carries schedule outcomes, firing times, agent choices and turn costs
//! forward.
//!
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
//!
//! The next form keeps with each secret when it was last used, which 0.3.0
//! and the releases before it left to the audit trail, so it is read from
//! there. What else it keeps with a secret they never asked for, and is left
//! empty: a secret carried has no purpose or user name noted, is open to any
//! agent as far as the agent's own permissions go, and is kept until it is
//! removed.
//!
//! What the person had answered is carried as it was given. 0.3.0 asked about
//! a skill again once a file of it changed, and the answer carried no longer
//! does, which the changelog says.

use super::{ColumnValue, LeftBehind, Step};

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
        FROM audited WHERE audited.schedule_id = s.id AND s.last_run_at IS NULL;

        -- 0.3.0 kept what a run sent in the delivery log alone. It recorded a
        -- failure alike where a destination refused and where none could say
        -- whether the message, or its first part, had arrived. It sent a
        -- Telegram message in parts of up to 4,096 UTF-16 units, in which a
        -- character past U+FFFF counts twice, so a refusal of a longer one
        -- may have been of a later part.
        INSERT INTO schedule_deliveries
            (run_id, position, session_id, turn_id, target_json, content,
             received_bytes, status, error, updated_at)
        SELECT run_id, row_number() OVER (PARTITION BY run_id ORDER BY first) - 1,
               session_id, turn_id, target_json, content,
               CASE status WHEN 'sent' THEN length(CAST(content AS BLOB)) ELSE 0 END,
               CASE WHEN unanswered THEN 'uncertain' ELSE status END,
               CASE WHEN unanswered THEN 'No clear answer is on record.' ELSE error END,
               delivered_at
        FROM (
            SELECT *, status = 'failed' AND coalesce(
                       (error LIKE '%webhook delivery failed: %'
                            AND error NOT LIKE '%no client to send it%')
                       OR error LIKE '%telegram sendMessage failed: %'
                       OR error LIKE '%webhook delivery failed with status 504%'
                       OR error LIKE '%telegram sendMessage failed with status 504%'
                       OR (error LIKE '%telegram sendMessage failed with%'
                            AND length(content) > 2048
                            AND length(content) + (
                                WITH RECURSIVE at(n) AS (
                                    SELECT 1 UNION ALL
                                    SELECT n + 1 FROM at WHERE n < min(length(content), 4096)
                                )
                                SELECT count(*) FROM at
                                WHERE unicode(substr(content, n, 1)) > 65535
                            ) > 4096), 0) AS unanswered,
                   min(rowid) OVER same AS first,
                   row_number() OVER (same ORDER BY delivered_at DESC, rowid DESC) AS latest
            FROM delivery_records
            WHERE run_id IS NOT NULL AND status <> 'not_delivered'
            WINDOW same AS (PARTITION BY run_id, target_json)
        ) WHERE latest = 1;

        -- 0.3.0 kept a turn's cost only where it had a price for all of it.
        UPDATE turns SET known_cost_microcents = cost_microcents, cost_settled = 1
        WHERE cost_microcents IS NOT NULL;",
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
    fn what_a_run_sent_is_carried_with_what_nobody_can_know_said_to_be_uncertain() {
        // One part of Telegram's exactly, and one unit more, by characters
        // that count once and by ones that count twice.
        let (one_part, long) = ("é".repeat(4096), "é".repeat(4097));
        let (one_part_of_pairs, long_pairs) = ("😀".repeat(2048), "😀".repeat(2048) + "!");
        let (_directory, path) = made_by_release::store(
            "0.3.0",
            &format!(
                r#"INSERT INTO schedules (id,message,status,kind,expression,session_policy,creator_kind,delivery_json,created_at,updated_at)
               VALUES ('s','','paused','cron','','fresh','user','{{}}','now','now');
               INSERT INTO schedule_runs (id,schedule_id,trigger_kind,state,output_text,created_at)
               VALUES ('r','s','tick','failed','report','now'), ('none','s','tick','failed',NULL,'now');
               INSERT INTO delivery_records (id,run_id,target_json,content,status,error,delivered_at)
               VALUES ('1','r','{{"kind":"local_storage"}}','réport','sent',NULL,'1'),
                      ('2','r','{{"kind":"webhook","url":"http://a/key"}}','report','failed','webhook delivery failed: error sending request for url (http://a/key)','2'),
                      ('3','r','{{"kind":"webhook","url":"http://b/"}}','report','failed','webhook delivery failed with status 500','3'),
                      ('4','r','{{"kind":"channel"}}','{long}','failed','validation error: telegram sendMessage failed with status 400','4'),
                      ('5','r','{{"kind":"channel","conversation":"1"}}','report','failed','validation error: telegram sendMessage failed with status 400','5'),
                      ('8','r','{{"kind":"webhook","url":"http://c/"}}','report','failed','webhook delivery failed with status 504 Gateway Timeout','8'),
                      ('9','r','{{"kind":"channel","conversation":"2"}}','report','failed','validation error: telegram sendMessage failed with status 504 Gateway Timeout','9'),
                      ('10','r','{{"kind":"channel","conversation":"3"}}','{one_part}','failed','validation error: telegram sendMessage failed with status 400','91'),
                      ('11','r','{{"kind":"channel","conversation":"4"}}','{one_part_of_pairs}','failed','validation error: telegram sendMessage failed with status 400','92'),
                      ('12','r','{{"kind":"channel","conversation":"5"}}','{long_pairs}','failed','validation error: telegram sendMessage failed with status 400','93'),
                      ('6','none','{{"kind":"no_delivery"}}','','not_delivered','why','6'),
                      ('7',NULL,'{{"kind":"local_storage"}}','a reply','sent',NULL,'7');"#
            ),
        );
        let from = CARRIED.iter().position(|r| r.version == "0.3.0").unwrap();
        carry::forward(&path, CARRIED, from, &NoDataRoot).unwrap();
        let db = rusqlite::Connection::open(path).unwrap();
        let kept = db
            .prepare(
                "SELECT run_id || position || ' ' || status || ' ' || received_bytes || ' ' || coalesce(error, '')
                 FROM schedule_deliveries ORDER BY run_id, position",
            )
            .unwrap()
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(
            kept,
            [
                "r0 sent 7 ",
                "r1 uncertain 0 No clear answer is on record.",
                "r2 failed 0 webhook delivery failed with status 500",
                "r3 uncertain 0 No clear answer is on record.",
                "r4 failed 0 validation error: telegram sendMessage failed with status 400",
                "r5 uncertain 0 No clear answer is on record.",
                "r6 uncertain 0 No clear answer is on record.",
                "r7 failed 0 validation error: telegram sendMessage failed with status 400",
                "r8 failed 0 validation error: telegram sendMessage failed with status 400",
                "r9 uncertain 0 No clear answer is on record.",
            ]
        );
    }

    #[test]
    fn a_turns_whole_cost_is_all_known() {
        let (_directory, path) = made_by_release::store(
            "0.3.0",
            r#"INSERT INTO topics (id, name, slug, created_at, updated_at)
               VALUES ('topic','Topic','topic','now','now');
               INSERT INTO sessions (id, topic_id, agent_id, created_at, updated_at)
               VALUES ('conversation','topic','reader','now','now');
               INSERT INTO threads (id, session_id, agent_id, created_at, updated_at)
               VALUES ('thread','conversation','reader','now','now');
               INSERT INTO turns (id, thread_id, agent_id, state, created_at, cost_microcents)
               VALUES ('priced','thread','reader','completed','now',700),
                      ('unpriced','thread','reader','completed','now',NULL);"#,
        );
        let from = CARRIED.iter().position(|r| r.version == "0.3.0").unwrap();
        carry::forward(&path, CARRIED, from, &NoDataRoot).unwrap();
        let db = rusqlite::Connection::open(path).unwrap();
        let costs = db
            .prepare(
                "SELECT id, cost_microcents, known_cost_microcents, cost_settled
                 FROM turns ORDER BY id",
            )
            .unwrap()
            .query_map([], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })
            .unwrap()
            .collect::<Result<Vec<(String, Option<i64>, Option<i64>, bool)>, _>>()
            .unwrap();
        assert_eq!(
            costs,
            [
                ("priced".into(), Some(700), Some(700), true),
                ("unpriced".into(), None, None, false),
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
