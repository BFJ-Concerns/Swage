//! Before schedules recorded their dependence on a deleted topic agent,
//! the scoped deletion was recorded in the configuration audit trail.
//! Only schedules already made at that point need the topic definition.

use super::Step;

pub(super) const STEP: Step = Step {
    afterwards: "
        UPDATE schedules AS s SET requires_topic_agent = 1
        WHERE EXISTS (
            SELECT 1 FROM audit_events AS e
            WHERE e.entity_kind = 'agent_definition'
              AND e.entity_id = coalesce(s.agent_id || '@' || s.topic_id,
                  (SELECT agent_id || '@' || topic_id FROM sessions WHERE id = s.session_id))
              AND e.event_kind = 'configuration_change'
              AND json_extract(e.metadata_json, '$.action') = 'delete_agent_definition'
              AND e.created_at >= s.created_at
        );",
    ..Step::BY_NAME
};

#[cfg(test)]
mod tests {
    use super::super::{CARRIED, NoDataRoot, made_by_release};
    use crate::sqlite::carry;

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
}
