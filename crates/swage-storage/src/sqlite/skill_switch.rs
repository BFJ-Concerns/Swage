//! The install's skill switches in SQLite: one row for each skill a person
//! has switched on or off, written with the audit event recording it.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use rusqlite::{Row, params};
use swage_core::StorageError;

use super::SqliteStorage;
use super::audit::insert_audit_event_at;
use crate::model::{NewAuditEvent, SkillSwitchRecord};
use crate::store::SkillSwitchStore;

fn row_to_switch(row: &Row<'_>) -> rusqlite::Result<SkillSwitchRecord> {
    let changed_at: String = row.get("changed_at")?;
    Ok(SkillSwitchRecord {
        skill_name: row.get("skill_name")?,
        switched_on: row.get("switched_on")?,
        changed_at: DateTime::parse_from_rfc3339(&changed_at)
            .map(|time| time.with_timezone(&Utc))
            .map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    0,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })?,
    })
}

#[async_trait]
impl SkillSwitchStore for SqliteStorage {
    async fn list_skill_switches(&self) -> Result<Vec<SkillSwitchRecord>, StorageError> {
        self.with_conn(|conn| {
            let mut statement = conn.prepare(
                "SELECT skill_name, switched_on, changed_at FROM skill_switches
                 ORDER BY skill_name",
            )?;
            statement
                .query_map([], row_to_switch)?
                .collect::<Result<Vec<_>, _>>()
        })
        .await
    }

    async fn set_skill_switch(
        &self,
        skill_name: &str,
        switched_on: bool,
        event: NewAuditEvent,
    ) -> Result<SkillSwitchRecord, StorageError> {
        let skill_name = skill_name.to_owned();
        self.with_conn(move |conn| {
            let transaction = conn.unchecked_transaction()?;
            let changed_at = Utc::now();
            transaction.execute(
                "INSERT INTO skill_switches (skill_name, switched_on, changed_at)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT (skill_name) DO UPDATE
                 SET switched_on = excluded.switched_on, changed_at = excluded.changed_at",
                params![skill_name, switched_on, changed_at.to_rfc3339()],
            )?;
            insert_audit_event_at(&transaction, event, changed_at)?;
            transaction.commit()?;
            Ok(SkillSwitchRecord {
                skill_name,
                switched_on,
                changed_at,
            })
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::AuditStore;

    fn event(id: &str) -> NewAuditEvent {
        NewAuditEvent {
            id: id.into(),
            session_id: None,
            entity_kind: "skill".into(),
            entity_id: "research".into(),
            event_kind: "configuration_change".into(),
            summary: "switched research off".into(),
            metadata: serde_json::json!({}),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_switch_is_kept_with_its_record_and_changed_in_place() {
        let storage = SqliteStorage::in_memory().unwrap();
        assert!(storage.list_skill_switches().await.unwrap().is_empty());

        storage
            .set_skill_switch("research", false, event("first"))
            .await
            .unwrap();
        storage
            .set_skill_switch("research", true, event("second"))
            .await
            .unwrap();

        let switches = storage.list_skill_switches().await.unwrap();
        assert_eq!(switches.len(), 1);
        assert!(switches[0].switched_on);
        assert_eq!(storage.list_audit_events().await.unwrap().len(), 2);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_switch_whose_record_cannot_be_written_is_not_made() {
        let storage = SqliteStorage::in_memory().unwrap();
        storage
            .set_skill_switch("research", false, event("taken"))
            .await
            .unwrap();

        assert!(
            storage
                .set_skill_switch("research", true, event("taken"))
                .await
                .is_err()
        );
        assert!(!storage.list_skill_switches().await.unwrap()[0].switched_on);
    }
}
