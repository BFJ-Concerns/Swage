//! SQLite implementation of ToolCallStore.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use rusqlite::{OptionalExtension, params};
use uuid::Uuid;

use swage_core::StorageError;

use crate::model::{NewToolCall, ToolCallRecord};
use crate::sqlite::SqliteStorage;
use crate::store::ToolCallStore;

/// Write one started call's result, stamped now, with `mask` taking
/// registered secret values out of what it keeps. Returns whether it did: a
/// call that has an ending keeps it, whoever comes second.
pub(super) fn write_call_settlement(
    conn: &rusqlite::Connection,
    settlement: &crate::model::ToolCallSettlement,
    mask: &dyn Fn(&mut String),
) -> rusqlite::Result<bool> {
    let mut result = settlement.result.clone();
    let mut model_result = settlement.model_result.clone();
    mask(&mut result);
    mask(&mut model_result);
    let (admitted_tool, admitted_arguments) = settlement
        .admitted_as
        .as_ref()
        .map(|call| {
            let (mut tool, mut arguments) = (call.tool.clone(), call.arguments.to_string());
            mask(&mut tool);
            mask(&mut arguments);
            (Some(tool), Some(arguments))
        })
        .unwrap_or_default();
    let updated = conn.execute(
        "UPDATE tool_calls
         SET result=?1, model_result=?2, status=?3, duration_ms=?4, truncated=?5,
             total_bytes=?6, execution=?8, admitted_tool=?9, admitted_arguments=?10, settled_at=?11
         WHERE id=?7 AND status IS NULL",
        params![
            &result,
            &model_result,
            &settlement.status,
            settlement.duration_ms,
            settlement.truncated as i32,
            settlement.total_bytes,
            settlement.id.to_string(),
            settlement
                .execution
                .map(|value| serde_json::to_string(&value))
                .transpose()
                .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?,
            &admitted_tool,
            &admitted_arguments,
            Utc::now().to_rfc3339(),
        ],
    )?;
    if updated == 1 {
        return Ok(true);
    }
    conn.query_row(
        "SELECT 1 FROM tool_calls WHERE id=?1",
        params![settlement.id.to_string()],
        |_| Ok(false),
    )
}

/// Settle every started call of `turn_id` that has no recorded result with
/// `result` and `status`, in the caller's write, and say how many it
/// settled. The settlement is stamped `settled_at` where given, and
/// otherwise at the turn's recorded ending where it has one: settling the
/// calls an ending left behind is part of that ending, so a branch cut
/// after the ending reads it as such and not as work done later. `mask`
/// masks registered secret values in the result the model is given, which
/// names the call.
pub(super) fn settle_started_calls(
    conn: &rusqlite::Connection,
    turn_id: Uuid,
    result: &str,
    status: &str,
    settled_at: Option<&str>,
    mask: &dyn Fn(&mut String),
) -> rusqlite::Result<usize> {
    let turn = turn_id.to_string();
    let settled_at = match settled_at {
        Some(at) => at.to_owned(),
        None => conn
            .query_row(
                "SELECT completed_at FROM turns WHERE id = ?1",
                params![&turn],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten()
            .unwrap_or_else(|| Utc::now().to_rfc3339()),
    };
    let mut stmt = conn.prepare(
        "SELECT id, call_id, execution FROM tool_calls WHERE turn_id = ?1 AND status IS NULL",
    )?;
    let started = stmt
        .query_map(params![&turn], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(stmt);
    for (id, call_id, execution) in &started {
        let execution = execution
            .as_deref()
            .map(serde_json::from_str)
            .transpose()
            .map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    2,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })?;
        let record_id = Uuid::parse_str(id).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                0,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?;
        let (mut model_result, execution) = crate::store::started_call_settled_record(
            turn_id, call_id, record_id, execution, result, status,
        );
        mask(&mut model_result);
        let execution = execution
            .map(|value| serde_json::to_string(&value))
            .transpose()
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
        conn.execute(
            "UPDATE tool_calls
             SET result = ?1, model_result = ?2, status = ?3, duration_ms = COALESCE(duration_ms, 0), truncated = 0,
                 total_bytes = NULL, execution = ?4, settled_at = ?5
             WHERE id = ?6 AND status IS NULL",
            params![result, model_result, status, execution, &settled_at, id],
        )?;
    }
    Ok(started.len())
}

// ---------------------------------------------------------------------------
// Row mapping
// ---------------------------------------------------------------------------

/// Map a row from `SELECT id, turn_id, agent_id, call_id, tool, arguments,
/// result, model_result, status, duration_ms, truncated,
/// total_bytes, provider_round, position, created_at, parent_call_id,
/// display_summary, execution, admitted_tool, admitted_arguments`.
fn row_to_tool_call(row: &rusqlite::Row<'_>) -> rusqlite::Result<ToolCallRecord> {
    let id: String = row.get(0)?;
    let turn_id: String = row.get(1)?;
    let created: String = row.get(14)?;

    let admitted_tool: Option<String> = row.get(18)?;
    let admitted_arguments: Option<String> = row.get(19)?;
    let admitted_as = admitted_tool
        .zip(admitted_arguments)
        .map(
            |(tool, arguments)| swage_protocol::client::conversation::ToolInvocation {
                tool,
                arguments: serde_json::from_str(&arguments)
                    .unwrap_or(serde_json::Value::String(arguments)),
            },
        );

    // SQLite stores booleans as integers; map 0/1 back to bool.
    let truncated_int: i64 = row.get(10)?;
    Ok(ToolCallRecord {
        admitted_as,
        id: parse_uuid(&id)?,
        turn_id: parse_uuid(&turn_id)?,
        agent_id: row.get(2)?,
        call_id: row.get(3)?,
        tool: row.get(4)?,
        arguments: row.get(5)?,
        result: row.get(6)?,
        model_result: row.get(7)?,
        status: row.get(8)?,
        duration_ms: row.get(9)?,
        truncated: truncated_int != 0,
        total_bytes: row.get(11)?,
        provider_round: row.get(12)?,
        position: row.get(13)?,
        created_at: parse_dt(&created)?,
        parent_call_id: row.get(15)?,
        display_summary: row.get(16)?,
        execution: row
            .get::<_, Option<String>>(17)?
            .map(|encoded| {
                serde_json::from_str(&encoded).map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(
                        17,
                        rusqlite::types::Type::Text,
                        Box::new(error),
                    )
                })
            })
            .transpose()?,
    })
}

fn parse_uuid(s: &str) -> rusqlite::Result<Uuid> {
    s.parse::<Uuid>().map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e))
    })
}

fn parse_dt(s: &str) -> rusqlite::Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s)
        .map(|d| d.with_timezone(&Utc))
        .map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e))
        })
}

// ---------------------------------------------------------------------------
// ToolCallStore
// ---------------------------------------------------------------------------

#[async_trait]
impl ToolCallStore for SqliteStorage {
    async fn create_tool_call(
        &self,
        mut tool_call: NewToolCall,
    ) -> Result<ToolCallRecord, StorageError> {
        self.mask(&mut tool_call.arguments);
        self.mask_option(&mut tool_call.result);
        self.mask_option(&mut tool_call.model_result);
        self.mask_option(&mut tool_call.display_summary);
        self.with_conn(|conn| {
            let id = Uuid::new_v4();
            let now = Utc::now();
            let now_str = now.to_rfc3339();

            conn.execute(
                "INSERT INTO tool_calls
                 (id, turn_id, agent_id, call_id, tool, arguments,
                  result, model_result, status,
                  duration_ms, truncated, total_bytes, provider_round, position, created_at,
                  parent_call_id, display_summary, execution, settled_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, CASE WHEN ?9 IS NOT NULL OR ?7 IS NOT NULL OR ?8 IS NOT NULL THEN ?15 END)",
                params![
                    id.to_string(),
                    tool_call.turn_id.to_string(),
                    &tool_call.agent_id,
                    &tool_call.call_id,
                    &tool_call.tool,
                    &tool_call.arguments,
                    &tool_call.result,
                    &tool_call.model_result,
                    &tool_call.status,
                    tool_call.duration_ms,
                    tool_call.truncated as i32,
                    tool_call.total_bytes,
                    tool_call.provider_round,
                    tool_call.position,
                    &now_str,
                    &tool_call.parent_call_id,
                    &tool_call.display_summary,
                    tool_call.execution.map(|value| serde_json::to_string(&value)).transpose().map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?,
                ],
            )?;

            Ok(ToolCallRecord {
                admitted_as: None,
                execution: tool_call.execution,
                id,
                turn_id: tool_call.turn_id,
                agent_id: tool_call.agent_id,
                call_id: tool_call.call_id,
                tool: tool_call.tool,
                arguments: tool_call.arguments,
                result: tool_call.result,
                model_result: tool_call.model_result,
                status: tool_call.status,
                duration_ms: tool_call.duration_ms,
                truncated: tool_call.truncated,
                total_bytes: tool_call.total_bytes,
                provider_round: tool_call.provider_round,
                position: tool_call.position,
                created_at: now,
                parent_call_id: tool_call.parent_call_id,
                display_summary: tool_call.display_summary,
            })
        })
        .await
    }

    async fn get_tool_call(&self, id: Uuid) -> Result<Option<ToolCallRecord>, StorageError> {
        self.with_conn(|conn| {
            conn.query_row(
                "SELECT id, turn_id, agent_id, call_id, tool, arguments,
                        result, model_result, status, duration_ms, truncated, total_bytes,
                        provider_round, position, created_at, parent_call_id,
                        display_summary, execution, admitted_tool, admitted_arguments
                 FROM tool_calls WHERE id = ?1",
                params![id.to_string()],
                row_to_tool_call,
            )
            .optional()
        })
        .await
    }

    async fn get_tool_call_by_turn_and_call_id(
        &self,
        turn_id: Uuid,
        call_id: &str,
    ) -> Result<Option<ToolCallRecord>, StorageError> {
        let call_id = call_id.to_owned();
        self.with_conn(move |conn| {
            conn.query_row(
                "SELECT id, turn_id, agent_id, call_id, tool, arguments,
                        result, model_result, status, duration_ms, truncated, total_bytes,
                        provider_round, position, created_at, parent_call_id,
                        display_summary, execution, admitted_tool, admitted_arguments
                 FROM tool_calls WHERE turn_id = ?1 AND call_id = ?2
                 ORDER BY created_at ASC, rowid ASC LIMIT 1",
                params![turn_id.to_string(), call_id],
                row_to_tool_call,
            )
            .optional()
        })
        .await
    }

    async fn update_tool_call_result(
        &self,
        id: Uuid,
        result: &str,
        model_result: &str,
        status: &str,
        duration_ms: i64,
        truncated: bool,
        total_bytes: Option<i64>,
        execution: Option<swage_protocol::client::conversation::ToolExecution>,
        admitted_as: Option<swage_protocol::client::conversation::ToolInvocation>,
    ) -> Result<bool, StorageError> {
        let settlement = crate::model::ToolCallSettlement {
            id,
            result: result.to_owned(),
            model_result: model_result.to_owned(),
            status: status.to_owned(),
            duration_ms,
            truncated,
            total_bytes,
            execution,
            admitted_as,
        };
        self.with_conn(move |conn| {
            write_call_settlement(conn, &settlement, &|text| self.mask(text))
        })
        .await
    }

    async fn record_tool_call_handover(
        &self,
        id: Uuid,
        admitted_as: Option<swage_protocol::client::conversation::ToolInvocation>,
    ) -> Result<(), StorageError> {
        let id = id.to_string();
        let (mut admitted_tool, mut admitted_arguments) = admitted_as
            .map(|call| (Some(call.tool), Some(call.arguments.to_string())))
            .unwrap_or_default();
        self.mask_option(&mut admitted_tool);
        self.mask_option(&mut admitted_arguments);
        self.with_conn(move |conn| {
            conn.execute(
                "UPDATE tool_calls SET admitted_tool=?1, admitted_arguments=?2
                 WHERE id=?3 AND status IS NULL",
                params![&admitted_tool, &admitted_arguments, &id],
            )?;
            Ok(())
        })
        .await
    }

    async fn record_cut_off_tool_call(
        &self,
        id: Uuid,
        execution: swage_protocol::client::conversation::ToolExecution,
        duration_ms: i64,
        admitted_as: Option<swage_protocol::client::conversation::ToolInvocation>,
    ) -> Result<(), StorageError> {
        let (mut admitted_tool, mut admitted_arguments) = admitted_as
            .map(|call| (Some(call.tool), Some(call.arguments.to_string())))
            .unwrap_or_default();
        self.mask_option(&mut admitted_tool);
        self.mask_option(&mut admitted_arguments);
        let execution =
            serde_json::to_string(&execution).map_err(|error| StorageError::Serialisation {
                message: error.to_string(),
            })?;
        self.with_conn(move |conn| {
            conn.execute(
                "UPDATE tool_calls
                 SET execution = ?2, duration_ms = ?3, admitted_tool = ?4, admitted_arguments = ?5
                 WHERE id = ?1 AND status IS NULL",
                params![
                    id.to_string(),
                    execution,
                    duration_ms,
                    &admitted_tool,
                    &admitted_arguments
                ],
            )?;
            Ok(())
        })
        .await
    }

    async fn settle_started_tool_calls(
        &self,
        turn_id: Uuid,
        result: &str,
        status: &str,
    ) -> Result<usize, StorageError> {
        let mut result = result.to_owned();
        self.mask(&mut result);
        self.with_conn(move |conn| {
            let tx = conn.unchecked_transaction()?;
            let settled =
                settle_started_calls(&tx, turn_id, &result, status, None, &|text| self.mask(text))?;
            tx.commit()?;
            Ok(settled)
        })
        .await
    }

    async fn list_tool_calls_by_turn(
        &self,
        turn_id: Uuid,
    ) -> Result<Vec<ToolCallRecord>, StorageError> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, turn_id, agent_id, call_id, tool, arguments,
                        result, model_result, status, duration_ms, truncated, total_bytes,
                        provider_round, position, created_at,
                        parent_call_id, display_summary, execution, admitted_tool, admitted_arguments
                 FROM tool_calls
                 WHERE turn_id = ?1
                 ORDER BY provider_round ASC, position ASC",
            )?;
            let rows = stmt.query_map(params![turn_id.to_string()], row_to_tool_call)?;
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
    use crate::model::{NewSession, NewTopic, NewTurn, TurnState};
    use crate::store::{SessionStore, ToolCallStore, TopicStore, TurnStore};

    use super::*;
    use swage_core::{compact_tool_result_for_model_with_reference, tool_result_reference};

    /// Set up an in-memory DB with a topic, session, thread, and turn.
    ///
    /// Inserts the thread via raw SQL because create_thread (task 6ay8) is not
    /// yet implemented. Task 1byf will update this once the trait lands.
    async fn make_turn() -> (SqliteStorage, Uuid) {
        use chrono::Utc;
        use rusqlite::params as sql_params;

        let storage = SqliteStorage::in_memory().unwrap();
        let topic = TopicStore::create(
            &storage,
            NewTopic {
                name: "p".into(),
                slug: "p".into(),
            },
        )
        .await
        .unwrap();
        let session = storage
            .create_session(NewSession {
                agent_id: "test-agent".to_string(),
                ..crate::fixtures::new_session(topic.id)
            })
            .await
            .unwrap();

        // Insert a thread row so the FK on turns.thread_id is satisfied.
        let thread_id = Uuid::new_v4();
        let now = Utc::now().to_rfc3339();
        storage
            .with_conn(|conn| {
                conn.execute(
                    "INSERT INTO threads (id, session_id, agent_id, created_at, updated_at)
                     VALUES (?1, ?2, 'test-agent', ?3, ?3)",
                    sql_params![thread_id.to_string(), session.id.to_string(), &now],
                )
            })
            .await
            .unwrap();

        let turn = storage
            .create_turn(NewTurn {
                thread_id,
                agent_id: "test-agent".into(),
                state: TurnState::Pending,
                user_input: None,
                parent_turn_id: None,
            })
            .await
            .unwrap();
        (storage, turn.id)
    }

    fn new_call(turn_id: Uuid, call_id: &str, position: i32) -> NewToolCall {
        NewToolCall {
            execution: None,
            turn_id,
            agent_id: "agent-test".into(),
            call_id: call_id.into(),
            tool: "shell".into(),
            arguments: r#"{"cmd":"ls"}"#.into(),
            result: None,
            model_result: None,
            status: None,
            duration_ms: None,
            truncated: false,
            total_bytes: None,
            provider_round: 1,
            position,
            parent_call_id: None,
            display_summary: Some("ls".into()),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn create_returns_record_with_id() {
        let (storage, turn_id) = make_turn().await;
        let record = storage
            .create_tool_call(new_call(turn_id, "toolu_01", 0))
            .await
            .unwrap();

        assert_eq!(record.turn_id, turn_id);
        assert_eq!(record.call_id, "toolu_01");
        assert_eq!(record.tool, "shell");
        assert_eq!(record.arguments, r#"{"cmd":"ls"}"#);
        assert!(record.result.is_none());
        assert!(!record.truncated);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn list_by_turn_ordered_by_provider_round_then_position() {
        let (storage, turn_id) = make_turn().await;

        // Insert out of order to verify round sorting before position sorting.
        let mut round_two_first = new_call(turn_id, "toolu_03", 0);
        round_two_first.provider_round = 2;
        storage.create_tool_call(round_two_first).await.unwrap();
        let mut round_one_second = new_call(turn_id, "toolu_02", 1);
        round_one_second.provider_round = 1;
        storage.create_tool_call(round_one_second).await.unwrap();
        let mut round_one_first = new_call(turn_id, "toolu_01", 0);
        round_one_first.provider_round = 1;
        storage.create_tool_call(round_one_first).await.unwrap();

        let calls = storage.list_tool_calls_by_turn(turn_id).await.unwrap();
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[0].call_id, "toolu_01");
        assert_eq!(calls[0].provider_round, 1);
        assert_eq!(calls[0].position, 0);
        assert_eq!(calls[1].call_id, "toolu_02");
        assert_eq!(calls[1].provider_round, 1);
        assert_eq!(calls[1].position, 1);
        assert_eq!(calls[2].call_id, "toolu_03");
        assert_eq!(calls[2].provider_round, 2);
        assert_eq!(calls[2].position, 0);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn update_result_round_trip() {
        let (storage, turn_id) = make_turn().await;
        let record = storage
            .create_tool_call(new_call(turn_id, "toolu_03", 0))
            .await
            .unwrap();

        // The raw output carries a secret; the caller's leak scan redacted it.
        // The store keeps the raw result and settles the model-facing text the
        // caller hands over — never one recomputed from the raw output.
        let scanned = compact_tool_result_for_model_with_reference(
            "file1\n[REDACTED]",
            false,
            tool_result_reference(&turn_id.to_string(), &record.call_id, None),
        );
        storage
            .update_tool_call_result(
                record.id,
                "file1\nsk-live-secret",
                &scanned,
                "success",
                42,
                false,
                Some(22),
                None,
                None,
            )
            .await
            .unwrap();

        let calls = storage.list_tool_calls_by_turn(turn_id).await.unwrap();
        assert_eq!(calls.len(), 1);
        let updated = &calls[0];
        assert_eq!(updated.result.as_deref(), Some("file1\nsk-live-secret"));
        assert_eq!(updated.model_result.as_deref(), Some(scanned.as_str()));
        assert!(
            !updated
                .model_result
                .as_deref()
                .unwrap()
                .contains("sk-live-secret"),
            "the model-facing result must not carry the raw secret"
        );
        assert_eq!(updated.status.as_deref(), Some("success"));
        assert_eq!(updated.duration_ms, Some(42));
        assert!(!updated.truncated);
        assert_eq!(updated.total_bytes, Some(22));
        let envelope: swage_core::CompactToolReplay =
            serde_json::from_str(updated.model_result.as_deref().unwrap())
                .expect("model_result should be a compact replay envelope");
        assert_eq!(
            envelope.full_result_ref.as_deref(),
            Some(tool_result_reference(&turn_id.to_string(), &record.call_id, None).as_str())
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn repeated_provider_call_id_keeps_each_rounds_result() {
        let (storage, turn_id) = make_turn().await;
        let first = storage
            .create_tool_call(new_call(turn_id, "reused", 0))
            .await
            .unwrap();
        storage
            .update_tool_call_result(
                first.id, "first", "first", "success", 1, false, None, None, None,
            )
            .await
            .unwrap();
        let mut later = new_call(turn_id, "reused", 0);
        later.provider_round = 2;
        let second = storage.create_tool_call(later).await.unwrap();
        storage
            .update_tool_call_result(
                second.id, "second", "second", "success", 2, false, None, None, None,
            )
            .await
            .unwrap();

        let calls = storage.list_tool_calls_by_turn(turn_id).await.unwrap();
        assert_eq!(calls[0].id, first.id);
        assert_eq!(calls[0].result.as_deref(), Some("first"));
        assert_eq!(calls[1].id, second.id);
        assert_eq!(calls[1].result.as_deref(), Some("second"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn update_result_with_truncation() {
        let (storage, turn_id) = make_turn().await;
        let record = storage
            .create_tool_call(new_call(turn_id, "toolu_04", 0))
            .await
            .unwrap();

        storage
            .update_tool_call_result(
                record.id,
                "...truncated",
                "...truncated",
                "success",
                10,
                true,
                Some(50_000),
                None,
                None,
            )
            .await
            .unwrap();

        let calls = storage.list_tool_calls_by_turn(turn_id).await.unwrap();
        let updated = &calls[0];
        assert!(updated.truncated, "truncated flag should be set");
        assert_eq!(updated.total_bytes, Some(50_000));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn list_by_turn_returns_empty_for_unknown_turn() {
        let (storage, _) = make_turn().await;
        let unknown = Uuid::new_v4();
        let calls = storage.list_tool_calls_by_turn(unknown).await.unwrap();
        assert!(calls.is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn parent_call_id_persists_and_retrieves() {
        let (storage, turn_id) = make_turn().await;

        // Native call — no parent.
        let native = storage
            .create_tool_call(NewToolCall {
                parent_call_id: None,
                ..new_call(turn_id, "native_01", 0)
            })
            .await
            .unwrap();
        assert!(native.parent_call_id.is_none());

        // Sub-tool call — has a parent.
        let sub = storage
            .create_tool_call(NewToolCall {
                parent_call_id: Some("native_01".to_string()),
                ..new_call(turn_id, "sub_01", 1)
            })
            .await
            .unwrap();
        assert_eq!(sub.parent_call_id.as_deref(), Some("native_01"));

        // Verify round-trip via list.
        let calls = storage.list_tool_calls_by_turn(turn_id).await.unwrap();
        assert_eq!(calls.len(), 2);
        assert!(
            calls[0].parent_call_id.is_none(),
            "native call should have no parent"
        );
        assert_eq!(
            calls[1].parent_call_id.as_deref(),
            Some("native_01"),
            "sub-call should carry parent_call_id"
        );
    }

    /// get_tool_call returns the stored record with agent_id.
    #[tokio::test(flavor = "multi_thread")]
    async fn get_tool_call_returns_record_with_agent_id() {
        let (storage, turn_id) = make_turn().await;
        let created = storage
            .create_tool_call(new_call(turn_id, "toolu_get", 0))
            .await
            .unwrap();

        let fetched = storage.get_tool_call(created.id).await.unwrap();
        assert!(fetched.is_some(), "should find tool call by id");
        let fetched = fetched.unwrap();
        assert_eq!(fetched.id, created.id);
        assert_eq!(fetched.agent_id, "agent-test");
        assert_eq!(fetched.call_id, "toolu_get");
        assert_eq!(fetched.tool, "shell");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn get_tool_call_by_turn_and_call_id_scopes_lookup_to_turn() {
        let (storage, first_turn_id) = make_turn().await;
        let first_turn = storage.get_turn(first_turn_id).await.unwrap().unwrap();
        storage
            .update_turn_state(first_turn_id, TurnState::Completed)
            .await
            .unwrap();
        let second_turn = storage
            .create_turn(NewTurn {
                thread_id: first_turn.thread_id,
                agent_id: "test-agent".into(),
                state: TurnState::Pending,
                user_input: None,
                parent_turn_id: None,
            })
            .await
            .unwrap();
        let first = storage
            .create_tool_call(new_call(first_turn_id, "shared_call_id", 0))
            .await
            .unwrap();
        let second = storage
            .create_tool_call(new_call(second_turn.id, "shared_call_id", 0))
            .await
            .unwrap();

        let fetched = storage
            .get_tool_call_by_turn_and_call_id(first_turn_id, "shared_call_id")
            .await
            .unwrap()
            .expect("call should be found");

        assert_eq!(fetched.id, first.id);
        assert_ne!(fetched.id, second.id);
        assert!(
            storage
                .get_tool_call_by_turn_and_call_id(first_turn_id, "missing")
                .await
                .unwrap()
                .is_none()
        );
    }

    /// get_tool_call returns None for unknown id.
    #[tokio::test(flavor = "multi_thread")]
    async fn get_tool_call_returns_none_for_unknown() {
        let (storage, _) = make_turn().await;
        let result = storage.get_tool_call(Uuid::new_v4()).await.unwrap();
        assert!(result.is_none());
    }

    /// create_tool_call persists agent_id and it round-trips through list_by_turn.
    #[tokio::test(flavor = "multi_thread")]
    async fn agent_id_persists_through_create_and_list() {
        let (storage, turn_id) = make_turn().await;
        let record = storage
            .create_tool_call(new_call(turn_id, "toolu_aid", 0))
            .await
            .unwrap();

        assert_eq!(record.agent_id, "agent-test");

        let calls = storage.list_tool_calls_by_turn(turn_id).await.unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].agent_id, "agent-test");
    }

    /// Full round-trip: create → update → list → verify all fields.
    #[tokio::test(flavor = "multi_thread")]
    async fn full_round_trip() {
        let (storage, turn_id) = make_turn().await;

        // Create two tool calls.
        let call_a = storage
            .create_tool_call(NewToolCall {
                execution: None,
                turn_id,
                agent_id: "agent-test".into(),
                call_id: "toolu_a".into(),
                tool: "file_read".into(),
                arguments: r#"{"path":"/etc/hosts"}"#.into(),
                result: None,
                model_result: None,
                status: None,
                duration_ms: None,
                truncated: false,
                total_bytes: None,
                provider_round: 1,
                position: 0,
                parent_call_id: None,
                display_summary: Some("/etc/hosts".into()),
            })
            .await
            .unwrap();

        let _call_b = storage
            .create_tool_call(NewToolCall {
                execution: None,
                turn_id,
                agent_id: "agent-test".into(),
                call_id: "toolu_b".into(),
                tool: "shell".into(),
                arguments: r#"{"cmd":"pwd"}"#.into(),
                result: None,
                model_result: None,
                status: None,
                duration_ms: None,
                truncated: false,
                total_bytes: None,
                provider_round: 2,
                position: 1,
                parent_call_id: None,
                display_summary: None,
            })
            .await
            .unwrap();

        // Update only call_a's result.
        storage
            .update_tool_call_result(
                call_a.id,
                "127.0.0.1 localhost",
                "127.0.0.1 localhost",
                "success",
                5,
                false,
                Some(20),
                None,
                None,
            )
            .await
            .unwrap();

        let calls = storage.list_tool_calls_by_turn(turn_id).await.unwrap();
        assert_eq!(calls.len(), 2);

        // call_a should have a result now.
        assert_eq!(calls[0].call_id, "toolu_a");
        assert_eq!(calls[0].result.as_deref(), Some("127.0.0.1 localhost"));
        assert_eq!(calls[0].tool, "file_read");

        // call_b should be unchanged.
        assert_eq!(calls[1].call_id, "toolu_b");
        assert!(calls[1].result.is_none());
    }

    async fn session_of(storage: &SqliteStorage) -> String {
        storage
            .with_conn(|conn| {
                conn.query_row("SELECT id FROM sessions", [], |row| row.get::<_, String>(0))
            })
            .await
            .unwrap()
    }

    async fn tool_call_events(storage: &SqliteStorage) -> Vec<crate::AuditEvent> {
        crate::AuditStore::list_audit_events_filtered(
            storage,
            crate::AuditEventFilter {
                event_kind: Some("tool_call".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn admitted_arguments_are_masked_and_the_raised_call_stays_available() {
        use swage_protocol::client::conversation::{ToolExecution, ToolInvocation};

        let (storage, turn_id) = make_turn().await;
        let raised = storage
            .create_tool_call(new_call(turn_id, "rewritten", 0))
            .await
            .unwrap();
        storage
            .secret_values
            .replace(vec!["test-admission-secret".into()]);
        storage
            .update_tool_call_result(
                raised.id,
                "done",
                "done",
                "success",
                1,
                false,
                None,
                Some(ToolExecution::succeeded()),
                Some(ToolInvocation {
                    tool: "replacement".into(),
                    arguments: serde_json::json!({"path": "test-admission-secret"}),
                }),
            )
            .await
            .unwrap();

        let saved = storage.get_tool_call(raised.id).await.unwrap().unwrap();
        assert_eq!(saved.tool, raised.tool);
        assert_eq!(saved.arguments, raised.arguments);
        assert_eq!(
            saved.admitted_as,
            Some(ToolInvocation {
                tool: "replacement".into(),
                arguments: serde_json::json!({"path": swage_core::secret_masking::REDACTED_SECRET}),
            })
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_settled_calls_event_names_what_ran_in_place_of_the_raised_call() {
        use swage_protocol::client::conversation::{ToolExecution, ToolInvocation};

        let (storage, turn_id) = make_turn().await;
        let raised = storage
            .create_tool_call(new_call(turn_id, "rewritten", 0))
            .await
            .unwrap();
        storage
            .update_tool_call_result(
                raised.id,
                "done",
                "done",
                "success",
                1,
                false,
                None,
                Some(ToolExecution::succeeded()),
                Some(ToolInvocation {
                    tool: "file_read".into(),
                    arguments: serde_json::json!({"path": "/srv/notes"}),
                }),
            )
            .await
            .unwrap();

        let events = tool_call_events(&storage).await;
        let [event] = events.as_slice() else {
            panic!("one settled event: {events:?}");
        };
        assert_eq!(event.summary, "tool shell ran as file_read success");
        assert_eq!(
            event.metadata["tool"], "shell",
            "the raised call stays named"
        );
        assert_eq!(event.metadata["admitted_as"]["tool"], "file_read");
        assert_eq!(
            event.metadata["admitted_as"]["arguments"],
            serde_json::json!({"path": "/srv/notes"}).to_string()
        );
    }

    /// A replacement handed over and then stopped before its execution
    /// began ran nothing: the event keeps what it was handed over as without
    /// saying it ran as that tool.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_replacement_stopped_before_it_started_is_not_said_to_have_run() {
        use swage_protocol::client::conversation::{ToolExecution, ToolInvocation};

        let (storage, turn_id) = make_turn().await;
        let raised = storage
            .create_tool_call(new_call(turn_id, "rewritten", 0))
            .await
            .unwrap();
        storage
            .update_tool_call_result(
                raised.id,
                "cancelled",
                "cancelled",
                "cancelled",
                1,
                false,
                None,
                Some(ToolExecution::cancelled(false)),
                Some(ToolInvocation {
                    tool: "file_read".into(),
                    arguments: serde_json::json!({"path": "/srv/notes"}),
                }),
            )
            .await
            .unwrap();

        let events = tool_call_events(&storage).await;
        let [event] = events.as_slice() else {
            panic!("one settled event: {events:?}");
        };
        assert_eq!(
            event.summary,
            "tool shell handed over as file_read cancelled"
        );
        assert_eq!(event.metadata["admitted_as"]["tool"], "file_read");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn settling_a_call_records_one_tool_call_event_attributed_to_its_session() {
        let (storage, turn_id) = make_turn().await;
        let record = storage
            .create_tool_call(new_call(turn_id, "call-1", 0))
            .await
            .unwrap();
        assert!(
            tool_call_events(&storage).await.is_empty(),
            "a call that has not settled is not yet an event"
        );

        storage
            .update_tool_call_result(
                record.id,
                "{\"ok\":true}",
                "{\"ok\":true}",
                "success",
                12,
                false,
                None,
                None,
                None,
            )
            .await
            .unwrap();
        let events = tool_call_events(&storage).await;
        assert_eq!(events.len(), 1);
        let event = &events[0];
        assert_eq!(event.entity_kind, "tool_call");
        assert_eq!(event.entity_id, record.id.to_string());
        assert_eq!(
            event.session_id.map(|id| id.to_string()),
            Some(session_of(&storage).await)
        );
        assert_eq!(event.summary, "tool shell success");
        assert_eq!(event.metadata["tool"], "shell");
        assert_eq!(event.metadata["status"], "success");
        assert_eq!(event.metadata["call_id"], "call-1");
        assert_eq!(event.metadata["turn_id"], turn_id.to_string());
        assert_eq!(event.metadata["duration_ms"], 12);
        assert_eq!(event.metadata["display_summary"], "ls");
        assert_eq!(event.metadata["arguments"], r#"{"cmd":"ls"}"#);
        assert_eq!(event.metadata["result"], "{\"ok\":true}");

        // The ending it has is the one it keeps, whatever arrives later.
        for status in ["success", "interrupted"] {
            let written = storage
                .update_tool_call_result(
                    record.id, "late", "late", status, 13, false, None, None, None,
                )
                .await
                .unwrap();
            assert!(!written, "a second ending is not written");
        }
        assert_eq!(tool_call_events(&storage).await.len(), 1);
        let kept = storage.list_tool_calls_by_turn(turn_id).await.unwrap();
        assert_eq!(kept[0].status.as_deref(), Some("success"));
        assert_eq!(kept[0].result.as_deref(), Some("{\"ok\":true}"));
        assert_eq!(kept[0].duration_ms, Some(12));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_call_inserted_already_settled_is_an_event_at_insertion() {
        let (storage, turn_id) = make_turn().await;
        let mut call = new_call(turn_id, "whole", 0);
        call.status = Some("success".into());
        call.result = Some("done".into());
        let record = storage.create_tool_call(call).await.unwrap();
        let events = tool_call_events(&storage).await;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].entity_id, record.id.to_string());
        assert_eq!(
            events[0].session_id.map(|id| id.to_string()),
            Some(session_of(&storage).await)
        );
    }
}
