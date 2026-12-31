//! SQLite implementation of ProviderRoundStore.
//!
//! One row per provider request inside a turn. The row is written when the
//! request goes out and settled when the round ends, so a request still
//! outstanding is a row with no `completed_at` — the fact that tells a hung
//! provider request from a tool loop that is making progress. A round ends
//! either because a response arrived or because the request became
//! unanswerable; both are ends, and both are stamped.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use rusqlite::params;
use uuid::Uuid;

use swage_core::StorageError;

use crate::model::{ProviderRoundReasoning, ProviderRoundRecord, ProviderRoundText};
use crate::sqlite::SqliteStorage;
use crate::sqlite::context_snapshot::Requests;
use crate::store::ProviderRoundStore;

const ROUND_COLUMNS: &str = "id, turn_id, round, started_at, completed_at, outcome_json";

fn row_to_round(row: &rusqlite::Row<'_>) -> rusqlite::Result<ProviderRoundRecord> {
    let id: String = row.get(0)?;
    let turn_id: String = row.get(1)?;
    let started: String = row.get(3)?;
    let completed: Option<String> = row.get(4)?;
    let outcome: String = row.get(5)?;
    let parse_time = |value: String, index: usize| {
        chrono::DateTime::parse_from_rfc3339(&value)
            .map(|value| value.with_timezone(&Utc))
            .map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    index,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })
    };
    let parse_uuid = |value: String, index: usize| {
        Uuid::parse_str(&value).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                index,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })
    };
    Ok(ProviderRoundRecord {
        id: parse_uuid(id, 0)?,
        turn_id: parse_uuid(turn_id, 1)?,
        round: row.get(2)?,
        started_at: parse_time(started, 3)?,
        completed_at: completed.map(|value| parse_time(value, 4)).transpose()?,
        outcome: serde_json::from_str(&outcome).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                5,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?,
    })
}

/// End the rounds still open on `turn_id`. No response arrived, but the
/// request stopped being answerable at this moment and that is an observed
/// time, not a guess at when a response would have come: the outcome says
/// which kind of end it was.
pub(super) fn interrupt_open_rounds(
    conn: &rusqlite::Connection,
    turn_id: Uuid,
    now: &str,
    outcome: &str,
) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE provider_rounds SET completed_at=?2, outcome_json=?3
         WHERE turn_id=?1 AND completed_at IS NULL",
        params![turn_id.to_string(), now, outcome],
    )?;
    Ok(())
}

#[async_trait]
impl ProviderRoundStore for SqliteStorage {
    async fn open_provider_round(
        &self,
        turn_id: Uuid,
        round: i64,
        started_at: DateTime<Utc>,
        outcome: serde_json::Value,
    ) -> Result<ProviderRoundRecord, StorageError> {
        let id = Uuid::new_v4();
        let outcome = serde_json::to_string(&outcome)
            .map_err(|error| StorageError::QueryFailed(error.to_string()))?;
        self.with_conn(move |conn| {
            // A replayed round re-opens the same (turn, round) rather than
            // forking the record; the original start time stands.
            conn.execute(
                "INSERT INTO provider_rounds (id, turn_id, round, started_at, outcome_json)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT (turn_id, round) DO NOTHING",
                params![
                    id.to_string(),
                    turn_id.to_string(),
                    round,
                    started_at.to_rfc3339(),
                    outcome
                ],
            )?;
            conn.query_row(
                &format!(
                    "SELECT {ROUND_COLUMNS} FROM provider_rounds WHERE turn_id=?1 AND round=?2"
                ),
                params![turn_id.to_string(), round],
                row_to_round,
            )
        })
        .await
    }

    async fn settle_provider_round(
        &self,
        turn_id: Uuid,
        round: i64,
        completed_at: DateTime<Utc>,
        outcome: serde_json::Value,
    ) -> Result<(), StorageError> {
        let responded = outcome["outcome"] == "responded";
        let outcome = serde_json::to_string(&outcome)
            .map_err(|error| StorageError::QueryFailed(error.to_string()))?;
        self.with_conn(move |conn| {
            let tx = conn.unchecked_transaction()?;
            tx.execute(
                "UPDATE provider_rounds SET completed_at=?3, outcome_json=?4
                 WHERE turn_id=?1 AND round=?2",
                params![
                    turn_id.to_string(),
                    round,
                    completed_at.to_rfc3339(),
                    outcome
                ],
            )?;
            if responded {
                let requests = Requests::OfAnsweredRound(round);
                super::workflow::record_deliveries(&tx, turn_id, requests)?;
                super::turn_queue::steering::record(&tx, turn_id, requests)?;
            }
            tx.commit()
        })
        .await
    }

    async fn interrupt_outstanding_provider_rounds(
        &self,
        turn_id: Uuid,
        outcome: serde_json::Value,
    ) -> Result<(), StorageError> {
        let now = Utc::now();
        let outcome = serde_json::to_string(&outcome)
            .map_err(|error| StorageError::QueryFailed(error.to_string()))?;
        self.with_conn(move |conn| {
            interrupt_open_rounds(conn, turn_id, &now.to_rfc3339(), &outcome)
        })
        .await
    }

    async fn list_provider_rounds_by_turn(
        &self,
        turn_id: Uuid,
    ) -> Result<Vec<ProviderRoundRecord>, StorageError> {
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {ROUND_COLUMNS} FROM provider_rounds WHERE turn_id=?1 ORDER BY round ASC"
            ))?;
            let rows = stmt.query_map(params![turn_id.to_string()], row_to_round)?;
            rows.collect()
        })
        .await
    }

    async fn record_provider_round_reply(
        &self,
        turn_id: Uuid,
        round: i64,
        mut text: String,
        mut emitted_text: Option<String>,
        mut passages: Vec<crate::model::ReasoningPassage>,
        reasoning: Vec<swage_core::NativeReasoning>,
    ) -> Result<(), StorageError> {
        self.mask(&mut text);
        if let Some(emitted) = &mut emitted_text {
            self.mask(emitted);
        }
        for passage in &mut passages {
            self.mask(&mut passage.text);
        }
        let passages = serde_json::to_string(&passages)
            .map_err(|error| StorageError::QueryFailed(error.to_string()))?;
        let rows = reasoning
            .iter()
            .map(serde_json::to_string)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| StorageError::QueryFailed(error.to_string()))?;
        self.with_conn(move |conn| {
            let tx = conn.unchecked_transaction()?;
            tx.execute(
                "DELETE FROM provider_round_reasoning WHERE turn_id=?1 AND round=?2",
                params![turn_id.to_string(), round],
            )?;
            for (seq, reasoning_json) in rows.iter().enumerate() {
                tx.execute(
                    "INSERT INTO provider_round_reasoning (turn_id, round, seq, reasoning_json)
                     VALUES (?1, ?2, ?3, ?4)",
                    params![turn_id.to_string(), round, seq as i64, reasoning_json],
                )?;
            }
            tx.execute(
                "INSERT INTO provider_round_text (turn_id, round, text, recorded_at, emitted_text, reasoning_passages)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT (turn_id, round) DO UPDATE SET text = excluded.text,
                     recorded_at = excluded.recorded_at, emitted_text = excluded.emitted_text,
                     reasoning_passages = excluded.reasoning_passages",
                params![
                    turn_id.to_string(),
                    round,
                    text,
                    chrono::Utc::now().to_rfc3339(),
                    emitted_text, passages
                ],
            )?;
            tx.commit()
        })
        .await
    }

    async fn list_provider_round_reasoning(
        &self,
        turn_id: Uuid,
    ) -> Result<Vec<ProviderRoundReasoning>, StorageError> {
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT round, reasoning_json FROM provider_round_reasoning
                 WHERE turn_id=?1 ORDER BY round ASC, seq ASC",
            )?;
            let rows = stmt.query_map(params![turn_id.to_string()], |row| {
                let round: i64 = row.get(0)?;
                let reasoning: String = row.get(1)?;
                let reasoning = serde_json::from_str(&reasoning).map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(
                        1,
                        rusqlite::types::Type::Text,
                        Box::new(error),
                    )
                })?;
                Ok(ProviderRoundReasoning { round, reasoning })
            })?;
            rows.collect()
        })
        .await
    }

    async fn list_provider_round_text(
        &self,
        turn_id: Uuid,
    ) -> Result<Vec<ProviderRoundText>, StorageError> {
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT round, text, emitted_text, reasoning_passages FROM provider_round_text
                 WHERE turn_id=?1 ORDER BY round ASC",
            )?;
            let rows = stmt.query_map(params![turn_id.to_string()], |row| {
                Ok(ProviderRoundText {
                    round: row.get(0)?,
                    text: row.get(1)?,
                    emitted_text: row.get(2)?,
                    reasoning: row
                        .get::<_, Option<String>>(3)?
                        .map(|json| {
                            serde_json::from_str(&json).map_err(|error| {
                                rusqlite::Error::FromSqlConversionFailure(
                                    3,
                                    rusqlite::types::Type::Text,
                                    Box::new(error),
                                )
                            })
                        })
                        .transpose()?,
                })
            })?;
            rows.collect()
        })
        .await
    }
}
