use async_trait::async_trait;
use chrono::{DateTime, Utc};
use rusqlite::{OptionalExtension, params};
use uuid::Uuid;

use swage_core::StorageError;

use crate::model::{DeliveryRecord, NewDeliveryRecord};
use crate::sqlite::SqliteStorage;
use crate::store::DeliveryStore;

fn parse_uuid(s: &str) -> rusqlite::Result<Uuid> {
    s.parse::<Uuid>().map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(error))
    })
}

fn parse_dt(s: &str) -> rusqlite::Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s)
        .map(|value| value.with_timezone(&Utc))
        .map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                0,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })
}

fn row_to_delivery(row: &rusqlite::Row<'_>) -> rusqlite::Result<DeliveryRecord> {
    let id: String = row.get(0)?;
    let session_id: Option<String> = row.get(1)?;
    let run_id: Option<String> = row.get(2)?;
    let turn_id: Option<String> = row.get(3)?;
    let target_json: String = row.get(4)?;
    let delivered_at: String = row.get(8)?;

    Ok(DeliveryRecord {
        id: parse_uuid(&id)?,
        session_id: session_id.as_deref().map(parse_uuid).transpose()?,
        run_id: run_id.as_deref().map(parse_uuid).transpose()?,
        turn_id: turn_id.as_deref().map(parse_uuid).transpose()?,
        target: serde_json::from_str(&target_json).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                4,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?,
        content: row.get(5)?,
        status: row.get(6)?,
        error: row.get(7)?,
        delivered_at: parse_dt(&delivered_at)?,
    })
}

pub(super) fn insert_delivery_record(
    conn: &rusqlite::Connection,
    delivery: NewDeliveryRecord,
) -> rusqlite::Result<DeliveryRecord> {
    let id = Uuid::new_v4();
    let delivered_at = Utc::now();
    let target_json = serde_json::to_string(&delivery.target)
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;

    conn.execute(
        "INSERT INTO delivery_records (id, session_id, run_id, turn_id, target_json, content, status, error, delivered_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            id.to_string(),
            delivery.session_id.map(|id| id.to_string()),
            delivery.run_id.map(|id| id.to_string()),
            delivery.turn_id.map(|id| id.to_string()),
            target_json,
            delivery.content,
            delivery.status,
            delivery.error,
            delivered_at.to_rfc3339(),
        ],
    )?;

    Ok(DeliveryRecord {
        id,
        session_id: delivery.session_id,
        run_id: delivery.run_id,
        turn_id: delivery.turn_id,
        target: delivery.target,
        content: delivery.content,
        status: delivery.status,
        error: delivery.error,
        delivered_at,
    })
}

/// Gaps supersede the last recorded attempt at the same destination.
/// Keep the earlier records in order so Send again and the card see the
/// same latest outcome, including a newer failure that was not logged.
fn run_records(
    conn: &rusqlite::Connection,
    selection: &str,
    id: &str,
) -> rusqlite::Result<Vec<DeliveryRecord>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT id, session_id, run_id, turn_id, target_json, content, status, error, delivered_at
         FROM (
             SELECT id, session_id, run_id, turn_id, target_json, content, status, error, delivered_at,
                    0 AS gap, rowid AS position FROM delivery_records WHERE {selection}
             UNION ALL
             SELECT id, session_id, run_id, turn_id, target_json, content, status, error, delivered_at,
                    1 AS gap, rowid AS position FROM schedule_delivery_gaps WHERE {selection}
         ) ORDER BY gap, delivered_at, position"
    ))?;
    stmt.query_map([id], row_to_delivery)?.collect()
}

#[async_trait]
impl DeliveryStore for SqliteStorage {
    async fn record_delivery_attempt(
        &self,
        delivery: NewDeliveryRecord,
        problem: Option<crate::store::DeliveryProblem>,
    ) -> Result<DeliveryRecord, StorageError> {
        self.with_conn(move |conn| {
            let Some(run_id) = delivery.run_id.filter(|_| matches!(delivery.status.as_str(), "sent" | "failed")) else {
                return insert_delivery_record(conn, delivery);
            };
            let tx = conn.unchecked_transaction()?;
            let target = delivery.target.to_string();
            let result = insert_delivery_record(&tx, delivery.clone());
            if result.is_ok() {
                tx.execute(
                    "DELETE FROM schedule_delivery_gaps WHERE run_id = ?1 AND target_json = ?2",
                    params![run_id.to_string(), target],
                )?;
            } else {
                // The gateway's own log only receives the output if the
                // insert succeeded. A failed external send is retryable too.
                let local = delivery.target["kind"] == "local_storage";
                let failed = local || delivery.status == "failed";
                let reason = if local {
                    Some("The gateway could not save the message in its own log.".to_owned())
                } else {
                    delivery.error
                };
                tx.execute(
                    "INSERT OR REPLACE INTO schedule_delivery_gaps
                     (id, run_id, target_json, session_id, turn_id, content, status, error, delivered_at)
                     SELECT ?1, id, ?3, (SELECT id FROM sessions WHERE id = ?4),
                            (SELECT id FROM turns WHERE id = ?5), ?6, ?7, ?8, ?9
                     FROM schedule_runs WHERE id = ?2",
                    params![Uuid::new_v4().to_string(), run_id.to_string(), target,
                        delivery.session_id.map(|id| id.to_string()),
                        delivery.turn_id.map(|id| id.to_string()),
                        if failed { delivery.content.as_str() } else { "" },
                        if failed { "failed" } else { "missing_receipt" },
                        reason, Utc::now().to_rfc3339()],
                )?;
            }
            if let Some(problem) = problem {
                let id = run_id.to_string();
                let remaining = problem(run_records(&tx, "run_id = ?1", &id)?);
                tx.execute(
                    "UPDATE schedule_runs SET error_message = ?2,
                     state = CASE WHEN ?2 IS NULL THEN 'completed' ELSE 'failed' END
                     WHERE id = ?1 AND state = 'failed'",
                    params![id, remaining],
                )?;
            }
            tx.commit()?;
            result
        })
        .await
    }

    async fn list_delivery_records(&self) -> Result<Vec<DeliveryRecord>, StorageError> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, session_id, run_id, turn_id, target_json, content, status, error, delivered_at
                 FROM delivery_records
                 ORDER BY delivered_at ASC, rowid ASC",
            )?;
            let rows = stmt.query_map([], row_to_delivery)?;
            rows.collect()
        })
        .await
    }

    async fn list_delivery_records_by_session(
        &self,
        session_id: Uuid,
    ) -> Result<Vec<DeliveryRecord>, StorageError> {
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT id, session_id, run_id, turn_id, target_json, content, status, error, delivered_at
                 FROM delivery_records
                 WHERE session_id = ?1
                 ORDER BY delivered_at ASC, rowid ASC",
            )?;
            let rows = stmt.query_map(params![session_id.to_string()], row_to_delivery)?;
            rows.collect()
        })
        .await
    }

    async fn list_delivery_records_by_run(
        &self,
        run_id: Uuid,
    ) -> Result<Vec<DeliveryRecord>, StorageError> {
        self.with_conn(move |conn| run_records(conn, "run_id = ?1", &run_id.to_string()))
            .await
    }

    async fn list_delivery_records_by_schedule(
        &self,
        schedule_id: Uuid,
    ) -> Result<Vec<DeliveryRecord>, StorageError> {
        self.with_conn(move |conn| {
            run_records(
                conn,
                "run_id IN (SELECT id FROM schedule_runs WHERE schedule_id = ?1)",
                &schedule_id.to_string(),
            )
        })
        .await
    }

    async fn list_latest_schedule_deliveries(
        &self,
        schedule_id: Uuid,
    ) -> Result<Vec<DeliveryRecord>, StorageError> {
        self.with_conn(move |conn| {
            // A run that sent nothing has a record of its own saying so.
            let run_id: Option<String> = conn
                .query_row(
                    "SELECT run.id FROM schedule_runs AS run
                 WHERE run.schedule_id = ?1
                   AND (EXISTS (
                       SELECT 1 FROM delivery_records AS sent
                       WHERE sent.run_id = run.id AND sent.status <> 'not_delivered')
                     OR EXISTS (SELECT 1 FROM schedule_delivery_gaps g WHERE g.run_id = run.id))
                 ORDER BY run.created_at DESC LIMIT 1",
                    [schedule_id.to_string()],
                    |row| row.get(0),
                )
                .optional()?;
            match run_id {
                Some(id) => run_records(conn, "run_id = ?1", &id),
                None => Ok(Vec::new()),
            }
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use crate::sqlite::SqliteStorage;
    use chrono::Utc;
    use uuid::Uuid;

    use crate::model::{
        NewSchedule, NewScheduleRun, NewThread, NewTurn, ScheduleCreator, ScheduleKind,
        ScheduleRunTrigger, ScheduleStatus, SessionPolicy, TurnState,
    };
    use crate::store::{
        DeliveryStore, ScheduleStore, SessionStore, ThreadStore, TopicStore, TurnStore,
    };
    use crate::{NewDeliveryRecord, NewSession};

    #[tokio::test(flavor = "multi_thread")]
    async fn delivery_record_round_trips_and_lists_by_session() {
        let storage = SqliteStorage::in_memory().unwrap();
        let topic = storage.general_scope().await.unwrap();
        let session = storage
            .create_session(NewSession {
                ..crate::fixtures::new_session(topic.id)
            })
            .await
            .unwrap();

        let created = storage
            .create_delivery_record(NewDeliveryRecord {
                session_id: Some(session.id),
                run_id: None,
                turn_id: None,
                target: json!({"kind": "local_storage"}),
                content: "delivered".into(),
                status: "sent".into(),
                error: None,
            })
            .await
            .unwrap();

        let session_records = storage
            .list_delivery_records_by_session(session.id)
            .await
            .unwrap();
        assert_eq!(session_records.len(), 1);
        assert_eq!(session_records[0].id, created.id);
        assert_eq!(session_records[0].run_id, None);
        assert_eq!(session_records[0].turn_id, None);

        let all = storage.list_delivery_records().await.unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].content, "delivered");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn delivery_record_round_trips_schedule_run_and_turn_attribution() {
        let storage = SqliteStorage::in_memory().unwrap();
        let topic = storage.general_scope().await.unwrap();
        let session = storage
            .create_session(NewSession {
                ..crate::fixtures::new_session(topic.id)
            })
            .await
            .unwrap();
        let thread = ThreadStore::create(
            &storage,
            NewThread {
                session_id: session.id,
                agent_id: "gateway".into(),
            },
        )
        .await
        .unwrap();
        let turn = storage
            .create_turn(NewTurn {
                thread_id: thread.id,
                agent_id: "gateway".into(),
                state: TurnState::Completed,
                user_input: Some("deliver".into()),
                parent_turn_id: None,
            })
            .await
            .unwrap();
        let schedule = storage
            .create_schedule(NewSchedule {
                id: Uuid::new_v4(),
                message: "deliver".into(),
                status: ScheduleStatus::Active,
                kind: ScheduleKind::Interval,
                expression: "every 5 seconds".into(),
                session_policy: SessionPolicy::Continuation {
                    session_id: session.id,
                },
                creator: ScheduleCreator::User,
                delivery_routing: json!({"store_local_output": true}),
                gate: None,
                script: None,
                next_run_at: Some(Utc::now()),
                last_run_at: None,
            })
            .await
            .unwrap();
        let run = storage
            .create_schedule_run(NewScheduleRun::pending(
                schedule.id,
                ScheduleRunTrigger::Manual,
                None,
            ))
            .await
            .unwrap();

        storage
            .create_delivery_record(NewDeliveryRecord {
                session_id: Some(session.id),
                run_id: Some(run.id),
                turn_id: Some(turn.id),
                target: json!({"kind": "local_storage"}),
                content: "delivered".into(),
                status: "sent".into(),
                error: None,
            })
            .await
            .unwrap();

        let records = storage
            .list_delivery_records_by_session(session.id)
            .await
            .unwrap();
        assert_eq!(records[0].run_id, Some(run.id));
        assert_eq!(records[0].turn_id, Some(turn.id));
    }
}
