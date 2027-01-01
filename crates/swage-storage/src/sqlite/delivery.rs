use async_trait::async_trait;
use chrono::{DateTime, Utc};
use rusqlite::params;
use uuid::Uuid;

use swage_core::StorageError;
use swage_protocol::client::schedule::RunDeliveryStatus;

use crate::model::{DeliveryRecord, NewDeliveryRecord, NewScheduleDeliveries, ScheduleDelivery};
use crate::sqlite::SqliteStorage;
use crate::store::{
    ChannelDeliverySummary, ChatDelivery, DeliveryStore, DiscardedChatInput, PendingChatTurn,
    ReplySource,
};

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

fn read_json<T: serde::de::DeserializeOwned>(
    row: &rusqlite::Row<'_>,
    index: usize,
) -> rusqlite::Result<T> {
    serde_json::from_str(&row.get::<_, String>(index)?).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            index,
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
    let delivered_at: String = row.get(8)?;

    Ok(DeliveryRecord {
        id: parse_uuid(&id)?,
        session_id: session_id.as_deref().map(parse_uuid).transpose()?,
        run_id: run_id.as_deref().map(parse_uuid).transpose()?,
        turn_id: turn_id.as_deref().map(parse_uuid).transpose()?,
        target: read_json(row, 4)?,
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
        "INSERT INTO delivery_records (id, session_id, run_id, turn_id, target_json, content, status, error, delivered_at, scheduled)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?3 IS NOT NULL)",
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

const DELIVERY_COLUMNS: &str = "run_id, position, session_id, turn_id, target_json, content, \
     received_bytes, status, error, updated_at";

fn row_to_schedule_delivery(row: &rusqlite::Row<'_>) -> rusqlite::Result<ScheduleDelivery> {
    let conversion = |column, error| {
        rusqlite::Error::FromSqlConversionFailure(column, rusqlite::types::Type::Text, error)
    };
    let session_id: Option<String> = row.get(2)?;
    let turn_id: Option<String> = row.get(3)?;
    Ok(ScheduleDelivery {
        run_id: parse_uuid(&row.get::<_, String>(0)?)?,
        position: row.get(1)?,
        session_id: session_id.as_deref().map(parse_uuid).transpose()?,
        turn_id: turn_id.as_deref().map(parse_uuid).transpose()?,
        target: serde_json::from_str(&row.get::<_, String>(4)?)
            .map_err(|error| conversion(4, Box::new(error)))?,
        content: row.get(5)?,
        received_bytes: row.get::<_, u32>(6)? as usize,
        status: row
            .get::<_, String>(7)?
            .parse()
            .map_err(|error: String| conversion(7, error.into()))?,
        error: row.get(8)?,
        updated_at: parse_dt(&row.get::<_, String>(9)?)?,
    })
}

/// The deliveries `selection` picks of the runs it names, by run and in the
/// order each run sends in.
fn schedule_deliveries(
    conn: &rusqlite::Connection,
    selection: &str,
    id: &str,
) -> rusqlite::Result<Vec<ScheduleDelivery>> {
    conn.prepare(&format!(
        "SELECT {DELIVERY_COLUMNS} FROM schedule_deliveries WHERE {selection}
         ORDER BY run_id, position"
    ))?
    .query_map([id], row_to_schedule_delivery)?
    .collect()
}

/// Answers whether there was a delivery to write to: a deleted schedule's
/// runs are gone with it, and with `while_running` a run that has ended is
/// left as it is.
fn write_progress(
    conn: &rusqlite::Connection,
    delivery: &ScheduleDelivery,
    while_running: bool,
) -> rusqlite::Result<bool> {
    let written = conn.execute(
        "UPDATE schedule_deliveries
         SET status = ?3, received_bytes = ?4, error = ?5, updated_at = ?6
         WHERE run_id = ?1 AND position = ?2
           AND (NOT ?7 OR EXISTS (SELECT 1 FROM schedule_runs
                                  WHERE id = ?1 AND state IN ('pending', 'running')))",
        params![
            delivery.run_id.to_string(),
            delivery.position,
            delivery.status.to_string(),
            delivery.received_bytes as i64,
            delivery.error,
            Utc::now().to_rfc3339(),
            while_running,
        ],
    )?;
    Ok(written > 0)
}

/// Record how sending `delivery` ended and, where the run was sending word of
/// its schedule's trouble, that it has been told: once somebody outside the
/// gateway has that word or may have, or nobody is left to send it to. One
/// write holds both, so no later run repeats word that got somewhere.
fn write_ending(
    tx: &rusqlite::Transaction<'_>,
    delivery: &ScheduleDelivery,
) -> rusqlite::Result<()> {
    if !write_progress(tx, delivery, false)? {
        return Err(rusqlite::Error::QueryReturnedNoRows);
    }
    tx.execute(
        "INSERT INTO schedule_notices_sent (schedule_id, trouble)
         SELECT schedule_id, active_notice FROM schedule_runs
         WHERE id = ?1 AND active_notice IS NOT NULL
           AND (EXISTS (SELECT 1 FROM schedule_deliveries
                        WHERE run_id = ?1 AND status IN ('sent', 'uncertain')
                          AND json_extract(target_json, '$.kind') <> 'local_storage')
                OR NOT EXISTS (SELECT 1 FROM schedule_deliveries
                               WHERE run_id = ?1 AND status NOT IN ('sent', 'not_sent')))
         ON CONFLICT DO NOTHING",
        [delivery.run_id.to_string()],
    )?;
    Ok(())
}

/// The delivery log's entry for an attempt that has ended.
fn log_entry(delivery: &ScheduleDelivery) -> NewDeliveryRecord {
    NewDeliveryRecord {
        session_id: delivery.session_id,
        run_id: Some(delivery.run_id),
        turn_id: delivery.turn_id,
        target: delivery.target.clone(),
        content: delivery.content.clone(),
        status: delivery.status.to_string(),
        error: delivery.error.clone(),
    }
}

/// Account for the messages a stopped gateway was in the middle of sending.
/// Each may have arrived, so nothing sends one again unasked, word of a
/// schedule's trouble included.
pub(super) fn settle_interrupted_sends(tx: &rusqlite::Transaction<'_>) -> rusqlite::Result<()> {
    for mut delivery in schedule_deliveries(tx, "status = ?1", "sending")? {
        delivery.status = RunDeliveryStatus::Uncertain;
        delivery.error = Some("Swage stopped before it was answered.".into());
        write_ending(tx, &delivery)?;
        insert_delivery_record(tx, log_entry(&delivery))?;
    }
    Ok(())
}

#[async_trait]
impl DeliveryStore for SqliteStorage {
    async fn pending_chat_turns(&self) -> Result<Vec<PendingChatTurn>, StorageError> {
        self.with_conn(|conn| {
            conn.prepare(&format!(
                "SELECT h.session_id, t.id, t.reply_pending = 'refused' FROM turns t JOIN threads h ON h.id = t.thread_id
                 WHERE t.reply_pending IS NOT NULL AND t.state NOT IN {}
                 ORDER BY t.created_at, t.rowid",
                super::turn::LIVE_TURN_STATES
            ))?
            .query_map([], |row| {
                Ok(PendingChatTurn {
                    session_id: parse_uuid(&row.get::<_, String>(0)?)?,
                    turn_id: parse_uuid(&row.get::<_, String>(1)?)?,
                    refused_only: row.get(2)?,
                })
            })?
            .collect()
        })
        .await
    }

    async fn discarded_chat_inputs(&self) -> Result<Vec<DiscardedChatInput>, StorageError> {
        self.with_conn(|conn| {
            conn.prepare(
                "SELECT id, session_id, targets, message_ids, question_links FROM discarded_chat_inputs ORDER BY rowid"
            )?.query_map([], |row| Ok(DiscardedChatInput {
                id: parse_uuid(&row.get::<_, String>(0)?)?,
                session_id: parse_uuid(&row.get::<_, String>(1)?)?,
                targets: read_json(row, 2)?,
                message_ids: read_json(row, 3)?,
                question_links: row
                    .get::<_, Option<String>>(4)?
                    .map(|_| read_json(row, 4))
                    .transpose()?,
            }))?.collect()
        }).await
    }

    async fn prepare_chat_deliveries(
        &self,
        source: ReplySource,
        deliveries: &[ChatDelivery],
    ) -> Result<bool, StorageError> {
        self.with_conn(move |conn| {
            let tx = conn.unchecked_transaction()?;
            let changed = match source {
                ReplySource::Turn(id) => tx.execute(
                    "UPDATE turns SET reply_pending = NULL WHERE id = ?1 AND reply_pending IS NOT NULL",
                    [id.to_string()],
                )?,
                ReplySource::Discarded(id) => tx.execute(
                    "DELETE FROM discarded_chat_inputs WHERE id = ?1", [id.to_string()],
                )?,
            };
            if changed == 0 {
                return Ok(false);
            }
            for delivery in deliveries {
                tx.execute(
                    "INSERT INTO pending_chat_deliveries (id, session_id, turn_id, schedule_id, target_json, content, required_links)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![delivery.id.to_string(), delivery.session_id.map(|id| id.to_string()),
                        delivery.turn_id.map(|id| id.to_string()),
                        delivery.schedule_id.map(|id| id.to_string()),
                        serde_json::to_string(&delivery.target).map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?,
                        delivery.content,
                        serde_json::to_string(&delivery.required_links)
                            .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?],
                )?;
            }
            tx.commit()?;
            Ok(true)
        }).await
    }

    async fn pending_chat_deliveries(&self) -> Result<Vec<ChatDelivery>, StorageError> {
        self.with_conn(|conn| {
            conn.prepare(
                "SELECT id, session_id, turn_id, schedule_id, target_json, content, sending, required_links
                          FROM pending_chat_deliveries ORDER BY rowid",
            )?
            .query_map([], |row| {
                Ok(ChatDelivery {
                    id: parse_uuid(&row.get::<_, String>(0)?)?,
                    session_id: row
                        .get::<_, Option<String>>(1)?
                        .as_deref()
                        .map(parse_uuid)
                        .transpose()?,
                    turn_id: row
                        .get::<_, Option<String>>(2)?
                        .as_deref()
                        .map(parse_uuid)
                        .transpose()?,
                    schedule_id: row
                        .get::<_, Option<String>>(3)?
                        .as_deref()
                        .map(parse_uuid)
                        .transpose()?,
                    target: serde_json::from_str(&row.get::<_, String>(4)?).ok(),
                    content: row.get(5)?,
                    sending: row.get(6)?,
                    required_links: read_json(row, 7)?,
                })
            })?
            .collect()
        })
        .await
    }

    async fn begin_chat_delivery(&self, id: Uuid) -> Result<bool, StorageError> {
        self.with_conn(|conn| {
            Ok(conn.execute(
                "UPDATE pending_chat_deliveries SET sending = 1
                             WHERE id = ?1 AND sending = 0",
                [id.to_string()],
            )? > 0)
        })
        .await
    }

    async fn reset_chat_delivery(&self, id: Uuid) -> Result<(), StorageError> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE pending_chat_deliveries SET sending = 0
                 WHERE id = ?1 AND sending = 1",
                [id.to_string()],
            )?;
            Ok(())
        })
        .await
    }

    async fn settle_chat_delivery(
        &self,
        id: Uuid,
        status: &str,
        error: Option<String>,
    ) -> Result<(), StorageError> {
        self.with_conn(move |conn| {
            let tx = conn.unchecked_transaction()?;
            tx.execute(
                "INSERT INTO delivery_records (id, session_id, scheduled, turn_id, target_json, content, status, error, delivered_at)
                 SELECT id, session_id, schedule_id IS NOT NULL, turn_id,
                        CASE WHEN json_valid(target_json) THEN target_json ELSE 'null' END,
                        CASE WHEN session_id IS NULL OR turn_id IS NULL THEN '' ELSE content END,
                        ?2, ?3, ?4
                 FROM pending_chat_deliveries WHERE id = ?1 AND sending = 1",
                params![id.to_string(), status, error, Utc::now().to_rfc3339()],
            )?;
            tx.execute("DELETE FROM pending_chat_deliveries WHERE id = ?1 AND sending = 1", [id.to_string()])?;
            tx.commit()
        }).await
    }

    async fn create_delivery_record(
        &self,
        delivery: NewDeliveryRecord,
    ) -> Result<DeliveryRecord, StorageError> {
        self.with_conn(move |conn| insert_delivery_record(conn, delivery))
            .await
    }

    async fn begin_schedule_deliveries(
        &self,
        new: NewScheduleDeliveries,
    ) -> Result<Vec<ScheduleDelivery>, StorageError> {
        self.with_conn(move |conn| {
            let tx = conn.unchecked_transaction()?;
            let run_id = new.run_id.to_string();
            tx.execute(
                "UPDATE schedule_runs SET sending_notice = NOT ?3,
                 output_text = CASE WHEN ?3 THEN ?2 ELSE output_text END
                 WHERE id = ?1",
                params![run_id, new.content, new.is_output],
            )?;
            let begun = schedule_deliveries(&tx, "run_id = ?1", &run_id)?;
            if !begun.is_empty() && begun.iter().all(|one| one.content == new.content) {
                tx.commit()?;
                return Ok(begun);
            }
            tx.execute("DELETE FROM schedule_deliveries WHERE run_id = ?1", [&run_id])?;
            for (position, target) in (0u32..).zip(&new.targets) {
                let withdrawn = new
                    .withdrawn
                    .iter()
                    .find(|(pos, _)| *pos == position)
                    .map(|(_, reason)| reason.as_str());
                let status = if withdrawn.is_some() {
                    "failed"
                } else {
                    "waiting"
                };
                tx.execute(
                    "INSERT INTO schedule_deliveries
                     (run_id, position, session_id, turn_id, target_json, content, status, error, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                    params![
                        run_id,
                        position,
                        new.session_id.map(|id| id.to_string()),
                        new.turn_id.map(|id| id.to_string()),
                        target.to_string(),
                        new.content,
                        status,
                        withdrawn,
                        Utc::now().to_rfc3339(),
                    ],
                )?;
            }
            // Read back, since what is kept has any registered secret masked
            // and `received_bytes` counts along it.
            let begun = schedule_deliveries(&tx, "run_id = ?1", &run_id)?;
            tx.commit()?;
            Ok(begun)
        })
        .await
    }

    async fn record_schedule_progress(
        &self,
        delivery: &ScheduleDelivery,
        while_running: bool,
    ) -> Result<bool, StorageError> {
        let delivery = delivery.clone();
        self.with_conn(move |conn| {
            let tx = conn.unchecked_transaction()?;
            let written = write_progress(&tx, &delivery, while_running)?;
            // A Telegram retry may have masked a newly registered secret.
            // The offset belongs to that text. Save them together, without
            // rewriting an unchanged message for every part.
            if written && delivery.target["integration"] == "telegram" {
                tx.execute(
                    "UPDATE schedule_deliveries SET content = ?3
                     WHERE run_id = ?1 AND position = ?2 AND content <> ?3",
                    params![
                        delivery.run_id.to_string(),
                        delivery.position,
                        delivery.content
                    ],
                )?;
            }
            tx.commit()?;
            Ok(written)
        })
        .await
    }

    async fn settle_schedule_delivery(
        &self,
        delivery: &ScheduleDelivery,
        problem: Option<crate::store::DeliveryProblem>,
    ) -> Result<(), StorageError> {
        let mut delivery = delivery.clone();
        self.with_conn(move |conn| {
            let tx = conn.unchecked_transaction()?;
            // A conversation deleted during the request has already been
            // detached from this destination by the foreign keys.
            let mut entry = log_entry(&delivery);
            (entry.session_id, entry.turn_id) = tx.query_row(
                "SELECT session_id, turn_id FROM schedule_deliveries
                 WHERE run_id = ?1 AND position = ?2",
                params![delivery.run_id.to_string(), delivery.position],
                |row| {
                    let session: Option<String> = row.get(0)?;
                    let turn: Option<String> = row.get(1)?;
                    Ok((
                        session.as_deref().map(parse_uuid).transpose()?,
                        turn.as_deref().map(parse_uuid).transpose()?,
                    ))
                },
            )?;
            // For the gateway's own log the entry is the delivery itself.
            // Anywhere else the run's own account of it is enough.
            if let Err(error) = insert_delivery_record(&tx, entry) {
                tracing::warn!(run_id = %delivery.run_id, %error, "a delivery was not logged");
                if delivery.target["kind"] == "local_storage" {
                    delivery.status = RunDeliveryStatus::Failed;
                    delivery.error =
                        Some("The gateway could not save the message in its own log.".into());
                }
            }
            write_ending(&tx, &delivery)?;
            if let Some(problem) = problem {
                let id = delivery.run_id.to_string();
                let remaining = problem(&schedule_deliveries(&tx, "run_id = ?1", &id)?);
                tx.execute(
                    "UPDATE schedule_runs SET error_message =
                         COALESCE(delivery_interruption || ' ', '') || ?2,
                     state = CASE WHEN ?2 IS NULL THEN 'completed' ELSE 'failed' END
                     WHERE id = ?1 AND state = 'failed'",
                    params![id, remaining],
                )?;
            }
            tx.commit()
        })
        .await
    }

    async fn channel_delivery_summaries(
        &self,
    ) -> Result<Vec<ChannelDeliverySummary>, StorageError> {
        self.with_conn(|conn| {
            // With a single MAX, SQLite takes the conversation from the row
            // that supplied that time. The status page never needs the bodies.
            let mut stmt = conn.prepare(
                "SELECT json_extract(target_json, '$.integration'), status, COUNT(*),
                        MAX(delivered_at), json_extract(target_json, '$.conversation')
                 FROM delivery_records
                 WHERE json_extract(target_json, '$.kind') = 'channel'
                   AND (status = 'sent' OR (status = 'uncertain' AND NOT scheduled))
                 GROUP BY 1, 2",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok(ChannelDeliverySummary {
                    integration: row.get(0)?,
                    status: row.get(1)?,
                    count: row.get::<_, i64>(2)? as usize,
                    latest: parse_dt(&row.get::<_, String>(3)?)?,
                    conversation: row.get(4)?,
                })
            })?;
            rows.collect()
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

    async fn list_run_deliveries(
        &self,
        run_id: Uuid,
    ) -> Result<Vec<ScheduleDelivery>, StorageError> {
        self.with_conn(move |conn| schedule_deliveries(conn, "run_id = ?1", &run_id.to_string()))
            .await
    }

    async fn list_schedule_deliveries(
        &self,
        schedule_id: Uuid,
    ) -> Result<Vec<ScheduleDelivery>, StorageError> {
        self.with_conn(move |conn| {
            schedule_deliveries(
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
    ) -> Result<Vec<ScheduleDelivery>, StorageError> {
        self.with_conn(move |conn| {
            schedule_deliveries(
                conn,
                "run_id = (
                     SELECT run.id FROM schedule_runs AS run
                     WHERE run.schedule_id = ?1 AND run.state NOT IN ('pending', 'running')
                       AND EXISTS (SELECT 1 FROM schedule_deliveries s WHERE s.run_id = run.id)
                     ORDER BY run.created_at DESC LIMIT 1)",
                &schedule_id.to_string(),
            )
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
                limits_handed_on: None,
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

    #[tokio::test(flavor = "multi_thread")]
    async fn pending_chat_deliveries_survive_conversation_topic_thread_and_turn_deletions_without_keeping_text()
     {
        use crate::model::NewTopic;
        use crate::store::{ChatDelivery, ReplySource};
        use swage_protocol::client::delivery::DeliveryTarget;

        #[derive(Clone, Copy)]
        enum Deletion {
            Conversation,
            Topic,
            Thread,
            Turn,
        }

        #[derive(Clone, Copy)]
        enum Timing {
            /// Delete while the first delivery is still in flight and the second is waiting.
            WhileFirstInFlight,
            /// Settle the first delivery (logging its receipt and audit event), then delete
            /// before the second delivery begins.
            BetweenFirstAndSecond,
        }

        let mut case = 0usize;
        for kind in [
            Deletion::Conversation,
            Deletion::Topic,
            Deletion::Thread,
            Deletion::Turn,
        ] {
            for timing in [Timing::WhileFirstInFlight, Timing::BetweenFirstAndSecond] {
                case += 1;
                let storage = SqliteStorage::in_memory().unwrap();
                let topic = TopicStore::create(
                    &storage,
                    NewTopic {
                        name: format!("topic-{case}"),
                        slug: format!("topic-{case}").into(),
                    },
                )
                .await
                .unwrap();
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
                        user_input: Some("hello".into()),
                        parent_turn_id: None,
                    })
                    .await
                    .unwrap();
                let turn_id_str = turn.id.to_string();
                storage
                    .with_conn(move |conn| {
                        conn.execute(
                            "UPDATE turns SET reply_pending = 'all' WHERE id = ?1",
                            [turn_id_str],
                        )
                    })
                    .await
                    .unwrap();

                let secret_text = format!("private reply {case}");
                let first = ChatDelivery {
                    id: Uuid::new_v4(),
                    session_id: Some(session.id),
                    turn_id: Some(turn.id),
                    schedule_id: None,
                    required_links: Vec::new(),
                    target: Some(DeliveryTarget::Webhook {
                        url: "https://chat-1.invalid/hook".into(),
                    }),
                    content: secret_text.clone(),
                    sending: false,
                };
                let second = ChatDelivery {
                    id: Uuid::new_v4(),
                    session_id: Some(session.id),
                    turn_id: Some(turn.id),
                    schedule_id: None,
                    required_links: Vec::new(),
                    target: Some(DeliveryTarget::Webhook {
                        url: "https://chat-2.invalid/hook".into(),
                    }),
                    content: secret_text.clone(),
                    sending: false,
                };
                assert!(
                    storage
                        .prepare_chat_deliveries(
                            ReplySource::Turn(turn.id),
                            &[first.clone(), second.clone()],
                        )
                        .await
                        .unwrap()
                );
                assert!(storage.begin_chat_delivery(first.id).await.unwrap());
                if matches!(timing, Timing::BetweenFirstAndSecond) {
                    storage
                        .settle_chat_delivery(first.id, "sent", None)
                        .await
                        .unwrap();
                }

                match kind {
                    Deletion::Conversation => {
                        assert!(storage.delete_session(session.id).await.unwrap());
                    }
                    Deletion::Topic => {
                        TopicStore::delete(&storage, topic.id).await.unwrap();
                    }
                    Deletion::Thread => {
                        assert!(ThreadStore::delete(&storage, thread.id).await.unwrap());
                    }
                    Deletion::Turn => {
                        let turn_id = turn.id.to_string();
                        storage
                            .with_conn(move |conn| {
                                conn.execute("DELETE FROM turns WHERE id = ?1", [turn_id])
                            })
                            .await
                            .unwrap();
                    }
                }

                let pending = storage.pending_chat_deliveries().await.unwrap();
                match timing {
                    Timing::WhileFirstInFlight => {
                        assert_eq!(pending.len(), 2, "prepared rows must survive deletion");
                        assert!(pending[0].sending);
                        assert!(!pending[1].sending);
                        assert_eq!(pending[0].content, secret_text);
                        assert_eq!(pending[1].content, secret_text);
                        assert_eq!(pending[0].turn_id, None);
                        assert_eq!(pending[1].turn_id, None);
                        if matches!(kind, Deletion::Conversation | Deletion::Topic) {
                            assert_eq!(pending[0].session_id, None);
                            assert_eq!(pending[1].session_id, None);
                        }
                        storage
                            .settle_chat_delivery(first.id, "sent", None)
                            .await
                            .unwrap();
                    }
                    Timing::BetweenFirstAndSecond => {
                        assert_eq!(pending.len(), 1, "waiting second row must survive deletion");
                        assert!(!pending[0].sending);
                        assert_eq!(pending[0].content, secret_text);
                        assert_eq!(pending[0].turn_id, None);
                        if matches!(kind, Deletion::Conversation | Deletion::Topic) {
                            assert_eq!(pending[0].session_id, None);
                        }
                    }
                }
                assert!(storage.begin_chat_delivery(second.id).await.unwrap());
                storage
                    .settle_chat_delivery(second.id, "sent", None)
                    .await
                    .unwrap();

                assert!(storage.pending_chat_deliveries().await.unwrap().is_empty());
                let records = storage.list_delivery_records().await.unwrap();
                assert!(!records.is_empty());
                for record in &records {
                    assert_eq!(record.status, "sent");
                    assert!(
                        record.content.is_empty(),
                        "settled receipt for a deleted conversation/turn must retain no reply text: {:?}",
                        record.content
                    );
                }
                let audit_metadata: Vec<String> = storage
                    .with_conn(|conn| {
                        let mut stmt = conn.prepare(
                            "SELECT metadata_json FROM audit_events WHERE event_kind = 'delivery_recorded'",
                        )?;
                        stmt.query_map([], |row| row.get(0))?.collect()
                    })
                    .await
                    .unwrap();
                for metadata in &audit_metadata {
                    assert!(
                        !metadata.contains(&secret_text),
                        "delivery_recorded audit event must retain no deleted reply text: {metadata}"
                    );
                }
            }
        }
    }
}
