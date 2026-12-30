pub(super) mod redaction;
pub(super) mod stretches;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use rusqlite::{OptionalExtension, params};
use uuid::Uuid;

use swage_core::StorageError;

use super::record_content::{self, Record};
use crate::branch_copy::WrittenStretch;
use crate::model::{ContextSnapshotRecord, ConversationStretch};
use crate::sqlite::SqliteStorage;
use crate::store::ContextSnapshotStore;

fn parse_dt(s: &str) -> rusqlite::Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s)
        .map(|d| d.with_timezone(&Utc))
        .map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e))
        })
}

// ---------------------------------------------------------------------------
// ContextSnapshotStore
// ---------------------------------------------------------------------------

struct SkipTriggerGuard<'a>(&'a AtomicBool);

impl Drop for SkipTriggerGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Relaxed);
    }
}

struct PreparedSnapshot {
    report_json: String,
    secrets_at_mask: Arc<Vec<String>>,
    facts: Option<TurnFacts>,
}

struct TurnFacts {
    history_compacted: bool,
    loaded_skills: Option<String>,
}

/// Write `turn_id`'s report, replacing any earlier one, with the turn's
/// transcript and compaction facts beside it.
fn write_snapshot(
    tx: &rusqlite::Transaction<'_>,
    turn_id: Uuid,
    report_json: &str,
    facts: Option<&TurnFacts>,
) -> rusqlite::Result<()> {
    // REPLACE deletes the earlier snapshot and cascades to its parts.
    let id = turn_id.to_string();
    let shared = report_json.len() >= record_content::MIN_BYTES;
    tx.execute(
        "INSERT OR REPLACE INTO context_snapshots (turn_id, report_json, created_at, shared_bytes)
         VALUES (?1, ?2, ?3, ?4)",
        params![
            id,
            if shared { "" } else { report_json },
            Utc::now().to_rfc3339(),
            shared.then_some(report_json.len() as i64)
        ],
    )?;
    if shared {
        Record::Snapshot(&id).store(tx, report_json)?;
    }
    // Branch copies, transcripts and position queries need these small
    // facts without reading the full context report for every turn.
    match facts {
        Some(facts) => {
            tx.execute(
                "UPDATE turns SET history_compacted = ?2, loaded_skills = ?3 WHERE id = ?1",
                params![id, facts.history_compacted, facts.loaded_skills],
            )?;
        }
        None => {
            tx.execute(
                "UPDATE turns SET history_compacted = EXISTS (
                    SELECT 1 FROM json_each(?2, '$.compaction_applied') AS record
                    WHERE record.value ->> 'element' IN ('history', 'agent_history')
                      AND CAST(record.value ->> 'messages_removed' AS INTEGER) > 0
                 ), loaded_skills = json_extract(?2, '$.loaded_skills') WHERE id = ?1",
                params![id, report_json],
            )?;
        }
    }
    super::workflow::record_deliveries(tx, turn_id, Some(report_json), None)?;
    super::turn_queue::steering::record(tx, turn_id, Some(report_json), None)
}

pub(super) fn read_snapshot(
    conn: &rusqlite::Connection,
    id: &str,
) -> rusqlite::Result<Option<String>> {
    conn.query_row(
        "SELECT report_json, shared_bytes FROM context_snapshots WHERE turn_id = ?1",
        [id],
        |row| match row.get(1)? {
            Some(size) => Record::Snapshot(id).read(conn, size),
            None => row.get(0),
        },
    )
    .optional()
}

impl SqliteStorage {
    async fn prepare_snapshot(&self, report_json: &str) -> Result<PreparedSnapshot, StorageError> {
        let mut report_json = report_json.to_owned();
        let secrets_at_mask = self.secret_values.current();
        let facts = if secrets_at_mask.is_empty() {
            None
        } else {
            let secrets = Arc::clone(&secrets_at_mask);
            let (masked, facts) = tokio::task::spawn_blocking(move || {
                let facts = redaction::prepare_for_store(&mut report_json, &secrets);
                (report_json, facts)
            })
            .await
            .map_err(|error| {
                StorageError::QueryFailed(format!("snapshot masking task failed: {error}"))
            })?;
            report_json = masked;
            facts
        };
        Ok(PreparedSnapshot {
            report_json,
            secrets_at_mask,
            facts,
        })
    }

    fn write_prepared_snapshot(
        tx: &rusqlite::Transaction<'_>,
        turn_id: Uuid,
        mut prepared: PreparedSnapshot,
        secret_values: &swage_core::RegisteredSecretValues,
        skip_trigger: &AtomicBool,
    ) -> rusqlite::Result<()> {
        // The trigger can see only the inline column. If registration
        // changed while this writer waited, mask the whole report again
        // before splitting it or deriving facts for the turn.
        let current = secret_values.current();
        if !Arc::ptr_eq(&prepared.secrets_at_mask, &current) {
            prepared.facts = redaction::prepare_for_store(&mut prepared.report_json, &current);
        }
        skip_trigger.store(true, Ordering::Relaxed);
        let _skip_guard = SkipTriggerGuard(skip_trigger);
        write_snapshot(tx, turn_id, &prepared.report_json, prepared.facts.as_ref())
    }
}

#[async_trait]
impl ContextSnapshotStore for SqliteStorage {
    async fn conversation_stretches(
        &self,
        thread_id: Uuid,
    ) -> Result<Vec<ConversationStretch>, StorageError> {
        self.with_conn(|conn| {
            Ok(stretches::read(conn, thread_id)?
                .into_iter()
                .map(|entry| entry.stretch)
                .collect())
        })
        .await
    }

    async fn save_stretch(&self, mut stretch: ConversationStretch) -> Result<(), StorageError> {
        let saved = self
            .with_conn(|conn| {
                let tx = conn.unchecked_transaction()?;
                stretch.mask(&self.secret_values);
                if !stretches::append(&tx, &WrittenStretch::new(stretch))? {
                    return Ok(false);
                }
                tx.commit()?;
                Ok(true)
            })
            .await?;
        if !saved {
            return Err(StorageError::ConstraintViolation(
                "The summary does not cover the next stretch of this conversation".into(),
            ));
        }
        Ok(())
    }

    async fn save_stretch_account(
        &self,
        thread_id: Uuid,
        sequence: usize,
        mut account: String,
    ) -> Result<(), StorageError> {
        if account.trim().is_empty() {
            return Err(StorageError::ConstraintViolation(
                "The conversation account is empty".into(),
            ));
        }
        let saved = self
            .with_conn(|conn| {
                self.mask(&mut account);
                conn.execute(
                    "UPDATE conversation_stretches SET account = ?3, account_written_at = ?4
                 WHERE thread_id = ?1 AND sequence = ?2 AND sequence > 1 AND account IS NULL",
                    params![
                        thread_id.to_string(),
                        sequence as i64,
                        account,
                        Utc::now().to_rfc3339()
                    ],
                )
            })
            .await?;
        if saved == 0 {
            return Err(StorageError::ConstraintViolation(
                "No conversation summary is awaiting that account".into(),
            ));
        }
        Ok(())
    }

    async fn store_snapshot(&self, turn_id: Uuid, report_json: &str) -> Result<(), StorageError> {
        let prepared = self.prepare_snapshot(report_json).await?;
        let secret_values = self.secret_values.clone();
        let skip_trigger = Arc::clone(&self.skip_context_snapshot_trigger);

        self.with_conn(move |conn| {
            let tx = conn.unchecked_transaction()?;
            Self::write_prepared_snapshot(&tx, turn_id, prepared, &secret_values, &skip_trigger)?;
            tx.commit()?;
            Ok(())
        })
        .await
    }

    async fn store_snapshot_pinning_model(
        &self,
        turn_id: Uuid,
        report_json: &str,
        session_id: Uuid,
        model_key: String,
    ) -> Result<bool, StorageError> {
        let prepared = self.prepare_snapshot(report_json).await?;
        let secret_values = self.secret_values.clone();
        let skip_trigger = Arc::clone(&self.skip_context_snapshot_trigger);

        self.with_conn(move |conn| {
            let tx = conn.unchecked_transaction()?;
            Self::write_prepared_snapshot(&tx, turn_id, prepared, &secret_values, &skip_trigger)?;
            let pinned = tx.execute(
                "UPDATE sessions SET selected_model_id = ?2, updated_at = ?3
                 WHERE id = ?1 AND unmatched_model_choice IS NULL
                   AND (selected_model_id IS NULL OR trim(selected_model_id) = '')",
                params![session_id.to_string(), model_key, Utc::now().to_rfc3339()],
            )? != 0;
            tx.commit()?;
            Ok(pinned)
        })
        .await
    }

    async fn get_snapshot(&self, turn_id: Uuid) -> Result<Option<String>, StorageError> {
        self.with_conn(move |conn| read_snapshot(conn, &turn_id.to_string()))
            .await
    }

    async fn loaded_skills(
        &self,
        turns: &[Uuid],
    ) -> Result<std::collections::HashMap<Uuid, Vec<String>>, StorageError> {
        let ids = serde_json::to_string(turns).expect("turn ids serialise");
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT id, loaded_skills FROM turns
                 WHERE loaded_skills IS NOT NULL AND id IN (SELECT value FROM json_each(?1))",
            )?;
            let mut rows = stmt.query([ids])?;
            let mut loaded = std::collections::HashMap::new();
            while let Some(row) = rows.next()? {
                let id = Uuid::parse_str(&row.get::<_, String>(0)?).map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(
                        0,
                        rusqlite::types::Type::Text,
                        Box::new(error),
                    )
                })?;
                let names = serde_json::from_str(&row.get::<_, String>(1)?).map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(
                        1,
                        rusqlite::types::Type::Text,
                        Box::new(error),
                    )
                })?;
                loaded.insert(id, names);
            }
            Ok(loaded)
        })
        .await
    }

    async fn list_snapshots_by_topic(
        &self,
        topic_id: Uuid,
        limit: usize,
    ) -> Result<Vec<ContextSnapshotRecord>, StorageError> {
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT cs.turn_id, th.session_id, s.topic_id, cs.created_at, cs.report_json, cs.shared_bytes
                 FROM context_snapshots cs
                 INNER JOIN turns t ON t.id = cs.turn_id
                 INNER JOIN threads th ON th.id = t.thread_id
                 INNER JOIN sessions s ON s.id = th.session_id
                 WHERE s.topic_id = ?1
                 ORDER BY cs.created_at DESC
                 LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![topic_id.to_string(), limit as i64], |row| {
                Ok(ContextSnapshotRecord {
                    turn_id: row.get::<_, String>(0)?.parse().map_err(|error| {
                        rusqlite::Error::FromSqlConversionFailure(
                            0,
                            rusqlite::types::Type::Text,
                            Box::new(error),
                        )
                    })?,
                    session_id: row.get::<_, String>(1)?.parse().map_err(|error| {
                        rusqlite::Error::FromSqlConversionFailure(
                            1,
                            rusqlite::types::Type::Text,
                            Box::new(error),
                        )
                    })?,
                    topic_id: row.get::<_, String>(2)?.parse().map_err(|error| {
                        rusqlite::Error::FromSqlConversionFailure(
                            2,
                            rusqlite::types::Type::Text,
                            Box::new(error),
                        )
                    })?,
                    created_at: parse_dt(&row.get::<_, String>(3)?)?,
                    report_json: match row.get(5)? {
                        Some(size) => Record::Snapshot(row.get_ref(0)?.as_str()?).read(conn, size)?,
                        None => row.get(4)?,
                    },
                })
            })?;
            rows.collect()
        })
        .await
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use uuid::Uuid;

    use crate::model::{NewSession, NewTopic, NewTurn, TurnState};
    use crate::sqlite::SqliteStorage;
    use crate::store::{ContextSnapshotStore, SessionStore, TopicStore, TurnStore};

    /// Create a topic → session → thread → turn chain, returning storage + turn_id.
    async fn make_turn() -> (SqliteStorage, Uuid) {
        let (storage, turn_id, _) = make_session_turn().await;
        (storage, turn_id)
    }

    async fn make_session_turn() -> (SqliteStorage, Uuid, Uuid) {
        let storage = SqliteStorage::in_memory().unwrap();
        let topic = storage
            .create(NewTopic {
                name: "p".into(),
                slug: "p".into(),
            })
            .await
            .unwrap();
        let session = storage
            .create_session(NewSession {
                agent_id: "agent".to_string(),
                ..crate::fixtures::new_session(topic.id)
            })
            .await
            .unwrap();

        // Insert thread via raw SQL (same pattern used in turn tests).
        let thread_id = Uuid::new_v4();
        let now = chrono::Utc::now().to_rfc3339();
        storage
            .with_conn(|conn| {
                conn.execute(
                    "INSERT INTO threads (id, session_id, agent_id, created_at, updated_at)
                     VALUES (?1, ?2, 'agent', ?3, ?3)",
                    rusqlite::params![thread_id.to_string(), session.id.to_string(), &now],
                )?;
                Ok(())
            })
            .await
            .unwrap();

        let turn = storage
            .create_turn(NewTurn {
                thread_id,
                agent_id: "agent".to_string(),
                state: TurnState::Pending,
                user_input: None,
                parent_turn_id: None,
            })
            .await
            .unwrap();

        (storage, turn.id, session.id)
    }

    async fn selected_model(storage: &SqliteStorage, session_id: Uuid) -> Option<String> {
        storage
            .get_session(session_id)
            .await
            .unwrap()
            .unwrap()
            .selected_model_id
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_first_snapshot_pins_the_model_of_a_session_with_none() {
        let (storage, turn_id, session_id) = make_session_turn().await;

        assert!(
            storage
                .store_snapshot_pinning_model(turn_id, "{}", session_id, "first".into())
                .await
                .unwrap()
        );
        assert_eq!(
            selected_model(&storage, session_id).await.as_deref(),
            Some("first")
        );
        assert_eq!(
            storage.get_snapshot(turn_id).await.unwrap().as_deref(),
            Some("{}")
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_first_snapshot_keeps_a_newer_choice_and_an_unmatched_one() {
        let (storage, turn_id, session_id) = make_session_turn().await;
        storage
            .set_session_selected_model(session_id, Some("newer".into()))
            .await
            .unwrap();
        assert!(
            !storage
                .store_snapshot_pinning_model(turn_id, "{}", session_id, "first".into())
                .await
                .unwrap()
        );
        assert_eq!(
            selected_model(&storage, session_id).await.as_deref(),
            Some("newer")
        );
        assert_eq!(
            storage.get_snapshot(turn_id).await.unwrap().as_deref(),
            Some("{}")
        );

        storage
            .with_conn(move |conn| {
                conn.execute(
                    "UPDATE sessions SET selected_model_id = NULL,
                     unmatched_model_choice = 'gone' WHERE id = ?1",
                    rusqlite::params![session_id.to_string()],
                )
            })
            .await
            .unwrap();
        assert!(
            !storage
                .store_snapshot_pinning_model(turn_id, "{}", session_id, "first".into())
                .await
                .unwrap()
        );
        assert_eq!(selected_model(&storage, session_id).await, None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_snapshot_that_cannot_be_written_pins_no_model() {
        let (storage, _, session_id) = make_session_turn().await;

        assert!(
            storage
                .store_snapshot_pinning_model(Uuid::new_v4(), "{}", session_id, "first".into())
                .await
                .is_err()
        );
        assert_eq!(selected_model(&storage, session_id).await, None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn store_and_retrieve_snapshot() {
        let (storage, turn_id) = make_turn().await;
        let report = r#"{"total_tokens":500,"elements":[]}"#;

        storage.store_snapshot(turn_id, report).await.unwrap();

        let retrieved = storage.get_snapshot(turn_id).await.unwrap();
        assert_eq!(retrieved.as_deref(), Some(report));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn get_snapshot_returns_none_for_unknown_turn() {
        let (storage, _) = make_turn().await;
        let unknown_id = Uuid::new_v4();

        let result = storage.get_snapshot(unknown_id).await.unwrap();
        assert!(result.is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn store_snapshot_overwrites_existing() {
        let (storage, turn_id) = make_turn().await;

        storage.store_snapshot(turn_id, r#"{"v":1}"#).await.unwrap();
        storage.store_snapshot(turn_id, r#"{"v":2}"#).await.unwrap();

        let retrieved = storage.get_snapshot(turn_id).await.unwrap().unwrap();
        assert_eq!(
            retrieved, r#"{"v":2}"#,
            "newer snapshot should replace the old one"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn store_snapshot_masks_secrets_and_preserves_clean_snapshot_without_reordering() {
        let (storage, turn_id) = make_turn().await;
        storage
            .secret_values
            .replace(vec!["top-secret-token-777".into()]);

        // Alphabetical key order (as `serde_json::Value::to_string()` emits):
        // clean snapshots must stay bit-for-bit identical rather than being
        // rewritten into struct field order by the masking trigger.
        let clean = serde_json::json!({
            "assembly_name": "default",
            "loaded_skills": ["notes"],
            "budget": 8000,
            "budget_remaining": 7000,
            "compaction_applied": [{
                "element": "history",
                "requested_strategy": "trim",
                "actual_strategy": "trim",
                "tokens_before": 1000,
                "tokens_after": 500,
                "messages_removed": 2
            }],
            "declared_omissions": [],
            "duration": {"secs": 0, "nanos": 1000},
            "elements": [],
            "errors": [],
            "provider_attempts": [],
            "total_tokens": 1000,
            "warnings": []
        })
        .to_string();
        storage.store_snapshot(turn_id, &clean).await.unwrap();
        let stored = storage.get_snapshot(turn_id).await.unwrap().unwrap();
        assert_eq!(stored, clean);
        let history_compacted: bool = storage
            .with_conn(move |conn| {
                conn.query_row(
                    "SELECT history_compacted FROM turns WHERE id = ?1",
                    rusqlite::params![turn_id.to_string()],
                    |row| row.get(0),
                )
            })
            .await
            .unwrap();
        assert!(history_compacted);
        let turn = storage.get_turn(turn_id).await.unwrap().unwrap();

        // Snapshots containing a secret must still be masked before resting in SQLite.
        assert_eq!(
            storage.loaded_skills(&[turn_id]).await.unwrap()[&turn_id],
            ["notes"]
        );
        let dirty = clean
            .replace("default", "has top-secret-token-777 inside")
            .replace("notes", "top-secret-token-777");
        storage.store_snapshot(turn_id, &dirty).await.unwrap();
        let masked = storage.get_snapshot(turn_id).await.unwrap().unwrap();
        assert!(!masked.contains("top-secret-token-777"));
        assert_eq!(
            storage.loaded_skills(&[turn_id]).await.unwrap()[&turn_id],
            ["[REDACTED_SECRET]"]
        );
        assert!(masked.contains("[REDACTED_SECRET]"));

        // Direct SQL writes bypassing `store_snapshot` are still covered by the trigger.
        let raw_turn = storage
            .create_turn(NewTurn {
                thread_id: turn.thread_id,
                agent_id: "agent".to_string(),
                state: TurnState::Completed,
                user_input: None,
                parent_turn_id: None,
            })
            .await
            .unwrap();
        let raw_dirty = dirty.clone();
        let now = chrono::Utc::now().to_rfc3339();
        storage
            .with_conn(move |conn| {
                conn.execute(
                    "INSERT INTO context_snapshots (turn_id, report_json, created_at)
                     VALUES (?1, ?2, ?3)",
                    rusqlite::params![raw_turn.id.to_string(), &raw_dirty, &now],
                )?;
                Ok(())
            })
            .await
            .unwrap();
        let raw_stored = storage.get_snapshot(raw_turn.id).await.unwrap().unwrap();
        assert!(!raw_stored.contains("top-secret-token-777"));
        assert!(raw_stored.contains("[REDACTED_SECRET]"));
    }
}
