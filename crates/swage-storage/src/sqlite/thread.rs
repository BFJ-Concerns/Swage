use async_trait::async_trait;
use chrono::{DateTime, Utc};
use rusqlite::{OptionalExtension, params};
use std::collections::HashMap;
use uuid::Uuid;

use swage_core::StorageError;

use crate::model::{
    ActingAgent, InboundAudit, NewThread, ProgramConversation, Thread, ThreadBranch, ThreadState,
    TurnState,
};
use crate::sqlite::SqliteStorage;
use crate::store::ThreadStore;

// ---------------------------------------------------------------------------
// Row mapping
// ---------------------------------------------------------------------------

fn row_to_thread(row: &rusqlite::Row<'_>) -> rusqlite::Result<Thread> {
    let id: String = row.get(0)?;
    let session_id: String = row.get(1)?;
    let agent_id: String = row.get(2)?;
    let state_str: String = row.get(3)?;
    let created: String = row.get(4)?;
    let updated: String = row.get(5)?;

    // ThreadState::from_str returns String on error — wrap it so we can use ? here.
    let state = state_str.parse::<ThreadState>().map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(
            3,
            rusqlite::types::Type::Text,
            Box::new(StrError(e)),
        )
    })?;

    Ok(Thread {
        id: parse_uuid(&id)?,
        session_id: parse_uuid(&session_id)?,
        agent_id,
        state,
        created_at: parse_dt(&created)?,
        updated_at: parse_dt(&updated)?,
    })
}

fn row_to_branch(row: &rusqlite::Row<'_>) -> rusqlite::Result<ThreadBranch> {
    let child_thread_id: String = row.get(0)?;
    let parent_thread_id: String = row.get(1)?;
    let branched_from_message_id: String = row.get(2)?;
    let created: String = row.get(3)?;

    Ok(ThreadBranch {
        child_thread_id: parse_uuid(&child_thread_id)?,
        parent_thread_id: parse_uuid(&parent_thread_id)?,
        branched_from_message_id: parse_uuid(&branched_from_message_id)?,
        created_at: parse_dt(&created)?,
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

struct BranchMessage {
    id: Uuid,
    steered: bool,
    turn_id: Option<String>,
    role: String,
    content: String,
    position: i32,
    agent_id: String,
    tool_call_id: Option<String>,
    tool_name: Option<String>,
    created_at: String,
    attachments: String,
    origin: String,
    delivered: bool,
    transcript_only: bool,
    client_id: Option<String>,
    workflow_run_id: Option<String>,
    branch_input_source_id: Option<String>,
}

/// Whether a cut through `turn_id` at `last_position` reaches the turn's
/// settlement: the cut is at the turn's last reply or inside the ending
/// account after it, and everything the turn recorded after the cut is
/// that account.
fn reaches_settlement_at(
    messages: &[BranchMessage],
    turn_id: &str,
    last_position: i32,
) -> rusqlite::Result<bool> {
    let rows = messages
        .iter()
        .filter(|message| message.turn_id.as_deref() == Some(turn_id))
        .map(|message| {
            let origin = message.origin.parse().map_err(|error: String| {
                rusqlite::Error::FromSqlConversionFailure(
                    9,
                    rusqlite::types::Type::Text,
                    Box::new(StrError(error)),
                )
            })?;
            Ok((
                message.position,
                crate::model::TurnRow {
                    reply: message.role == "assistant",
                    origin,
                    delivered: message.delivered,
                },
            ))
        })
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let retained = rows
        .iter()
        .take_while(|(position, _)| *position <= last_position)
        .count();
    let account = crate::model::ending_account_start(&rows, |(_, row)| *row);
    let last_reply = rows.iter().rposition(|(_, row)| row.reply);
    Ok(last_reply.is_some_and(|reply| reply < retained) && account <= retained)
}

/// [`crate::branch_copy::retained_batch_input`] over stored rows.
fn retained_input(
    messages: &[&BranchMessage],
    inbound_audit: Option<&str>,
) -> rusqlite::Result<(Option<String>, Option<String>)> {
    let inputs: Vec<_> = messages
        .iter()
        .filter(|message| message.role == "user" && !message.delivered && !message.steered)
        .map(|message| (message.content.as_str(), message.origin == "user"))
        .collect();
    let to_sql =
        |error: serde_json::Error| rusqlite::Error::ToSqlConversionFailure(Box::new(error));
    let audit = inbound_audit
        .map(serde_json::from_str::<InboundAudit>)
        .transpose()
        .map_err(to_sql)?;
    let (input, audit) = crate::branch_copy::retained_batch_input(&inputs, audit);
    let audit = audit
        .map(|audit| serde_json::to_string(&audit))
        .transpose()
        .map_err(to_sql)?;
    Ok((input, audit))
}

/// A person can type while a call is running. Their receipt places the
/// correction among the calls even when the clock would put it elsewhere.
/// Whole earlier rounds replay, but the round that took the correction
/// can include work on both sides of it. Its final text is not yet known.
struct SteeringCut {
    round: i64,
    call_ids: String,
    latest: Option<DateTime<Utc>>,
}

fn activity_before_steer(
    conn: &rusqlite::Connection,
    turn_id: Option<&str>,
    message_id: Uuid,
) -> rusqlite::Result<Option<SteeringCut>> {
    let Some(turn_id) = turn_id.map(parse_uuid).transpose()? else {
        return Ok(None);
    };
    let Some(receipt) = super::turn_queue::steering::receipts(conn, &[turn_id])?
        .into_iter()
        .find(|receipt| receipt.offer.origin.message_id() == message_id)
    else {
        return Ok(None);
    };
    let place = receipt.place();
    let calls = super::tool_call::calls_for_turn(conn, turn_id)?;
    let kept: Vec<_> = calls
        .iter()
        .enumerate()
        .filter_map(|(index, call)| {
            let root = &calls[crate::model::outermost_call(&calls, index)];
            place
                .follows(root.provider_round, Some(root.position))
                .then_some(call.id)
        })
        .collect();
    let call_ids = serde_json::to_string(&kept).expect("turn call ids serialise");
    let round = receipt.offer.round as i64;
    let latest = conn.query_row(
        "SELECT max(stamp) FROM (
             SELECT recorded_at AS stamp FROM provider_round_text
             WHERE turn_id = ?1 AND round < ?2
             UNION ALL
             SELECT coalesce(settled_at, created_at) FROM tool_calls
             WHERE id IN (SELECT value FROM json_each(?3))
         )",
        params![turn_id.to_string(), round, call_ids],
        |row| row.get::<_, Option<String>>(0),
    )?;
    Ok(Some(SteeringCut {
        round,
        call_ids,
        latest: latest.as_deref().map(parse_dt).transpose()?,
    }))
}

/// Copy the replay records whose round had returned by the cut. A missing
/// time bound means the whole turn is in the branch.
fn copy_round_reasoning_for_branch(
    conn: &rusqlite::Connection,
    source_turn_id: &str,
    child_turn_id: &str,
    through: Option<&str>,
    steer: Option<&SteeringCut>,
) -> rusqlite::Result<()> {
    let before_round = steer.map(|cut| cut.round);
    conn.execute(
        "INSERT INTO provider_round_reasoning (turn_id, round, seq, reasoning_json)
         SELECT ?2, r.round, r.seq, r.reasoning_json
         FROM provider_round_reasoning r
         JOIN provider_round_text t ON t.turn_id = r.turn_id AND t.round = r.round
         WHERE r.turn_id = ?1 AND (?3 IS NULL OR t.recorded_at <= ?3)
           AND (?4 IS NULL OR r.round < ?4)",
        params![source_turn_id, child_turn_id, through, before_round],
    )?;
    conn.execute(
        "INSERT INTO provider_round_text (turn_id, round, text, recorded_at, emitted_text, reasoning_passages)
         SELECT ?2, round, text, recorded_at, emitted_text, reasoning_passages FROM provider_round_text
         WHERE turn_id = ?1 AND (?3 IS NULL OR recorded_at <= ?3)
           AND (?4 IS NULL OR round < ?4)",
        params![source_turn_id, child_turn_id, through, before_round],
    )?;
    Ok(())
}

fn copy_tool_calls_for_branch(
    conn: &rusqlite::Connection,
    source_turn_id: &str,
    child_turn_id: &str,
    through: Option<&str>,
    steer: Option<&SteeringCut>,
    record_ids: &mut HashMap<Uuid, Uuid>,
) -> rusqlite::Result<()> {
    let mut stmt = conn.prepare(
        "WITH calls_at_cut AS (
             SELECT *, ?2 IS NULL OR settled_at <= ?2 AS keeps_result
             FROM tool_calls
             WHERE turn_id = ?1 AND (?2 IS NULL OR created_at <= ?2)
               AND (?3 IS NULL OR id IN (SELECT value FROM json_each(?3)))
         )
         SELECT agent_id, call_id, tool, arguments,
                CASE WHEN keeps_result THEN result END,
                CASE WHEN keeps_result THEN status END,
                CASE WHEN keeps_result THEN duration_ms END,
                CASE WHEN keeps_result THEN truncated ELSE 0 END,
                CASE WHEN keeps_result THEN total_bytes END,
                provider_round, position, created_at, parent_call_id, display_summary,
                CASE WHEN keeps_result THEN model_result END,
                CASE WHEN keeps_result THEN execution END,
                CASE WHEN keeps_result THEN admitted_tool END,
                CASE WHEN keeps_result THEN admitted_arguments END,
                CASE WHEN keeps_result THEN settled_at END, id
         FROM calls_at_cut
         ORDER BY provider_round ASC, position ASC",
    )?;
    let call_ids = steer.map(|cut| cut.call_ids.as_str());
    let rows = stmt.query_map(params![source_turn_id, through, call_ids], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, Option<String>>(4)?,
            row.get::<_, Option<String>>(5)?,
            row.get::<_, Option<i64>>(6)?,
            row.get::<_, i64>(7)?,
            row.get::<_, Option<i64>>(8)?,
            row.get::<_, i32>(9)?,
            row.get::<_, i32>(10)?,
            row.get::<_, String>(11)?,
            row.get::<_, Option<String>>(12)?,
            row.get::<_, Option<String>>(13)?,
            row.get::<_, Option<String>>(14)?,
            row.get::<_, Option<String>>(15)?,
            row.get::<_, Option<String>>(16)?,
            row.get::<_, Option<String>>(17)?,
            row.get::<_, Option<String>>(18)?,
            parse_uuid(row.get_ref(19)?.as_str()?)?,
        ))
    })?;
    let calls = rows.collect::<rusqlite::Result<Vec<_>>>()?;
    drop(stmt);

    for (
        agent_id,
        call_id,
        tool,
        arguments,
        result,
        status,
        duration_ms,
        truncated,
        total_bytes,
        provider_round,
        position,
        created_at,
        parent_call_id,
        display_summary,
        source_model_result,
        execution,
        admitted_tool,
        admitted_arguments,
        settled_at,
        source_record_id,
    ) in calls
    {
        // Keep the source's model-safe replay and point its envelope at the
        // branch's copy. Calls with only a raw result stay out of model history.
        let record_id = Uuid::new_v4();
        record_ids.insert(source_record_id, record_id);
        let model_result = source_model_result.map(|stored| {
            crate::branch_copy::branch_model_replay(stored, child_turn_id, &call_id, record_id)
        });

        conn.execute(
            "INSERT INTO tool_calls
	             (id, turn_id, agent_id, call_id, tool, arguments, result,
	              model_result, status, duration_ms, truncated, total_bytes, provider_round,
	              position, created_at, parent_call_id, display_summary, execution,
                  admitted_tool, admitted_arguments, settled_at)
	             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21)",
            params![
                record_id.to_string(),
                child_turn_id,
                agent_id,
                call_id,
                tool,
                arguments,
                result,
                model_result,
                status,
                duration_ms,
                truncated,
                total_bytes,
                provider_round,
                position,
                created_at,
                parent_call_id,
                display_summary,
                execution,
                admitted_tool,
                admitted_arguments,
                settled_at,
            ],
        )?;
    }

    Ok(())
}

/// Wraps a bare `String` as a `std::error::Error` for row-mapping conversions.
///
/// `ThreadState::from_str` produces a `String` on error, which cannot be
/// placed directly into `Box<dyn Error>` since `String` doesn't implement
/// `std::error::Error`. This newtype bridges that gap.
#[derive(Debug)]
struct StrError(String);

impl std::fmt::Display for StrError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for StrError {}

// ---------------------------------------------------------------------------
// ThreadStore
// ---------------------------------------------------------------------------

pub(super) fn insert_thread(
    conn: &rusqlite::Connection,
    thread: NewThread,
) -> rusqlite::Result<Thread> {
    let id = Uuid::new_v4();
    let now = Utc::now();
    let now_str = now.to_rfc3339();
    // New threads always start idle; callers transition state explicitly.
    let state = ThreadState::Idle;

    conn.execute(
        "INSERT INTO threads (id, session_id, agent_id, state, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
        params![
            id.to_string(),
            thread.session_id.to_string(),
            &thread.agent_id,
            state.to_string(),
            &now_str,
        ],
    )?;

    Ok(Thread {
        id,
        session_id: thread.session_id,
        agent_id: thread.agent_id,
        state,
        created_at: now,
        updated_at: now,
    })
}

#[async_trait]
impl ThreadStore for SqliteStorage {
    async fn create(&self, thread: NewThread) -> Result<Thread, StorageError> {
        self.with_conn(|conn| insert_thread(conn, thread)).await
    }

    async fn get(&self, id: Uuid) -> Result<Option<Thread>, StorageError> {
        self.with_conn(|conn| {
            conn.query_row(
                "SELECT id, session_id, agent_id, state, created_at, updated_at
                 FROM threads WHERE id = ?1",
                params![id.to_string()],
                row_to_thread,
            )
            .optional()
        })
        .await
    }

    async fn list_by_session(&self, session_id: Uuid) -> Result<Vec<Thread>, StorageError> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, session_id, agent_id, state, created_at, updated_at
                 FROM threads WHERE session_id = ?1
                 ORDER BY created_at ASC",
            )?;
            let rows = stmt.query_map(params![session_id.to_string()], row_to_thread)?;
            rows.collect()
        })
        .await
    }

    async fn latest_activity_by_session(
        &self,
        session_id: Uuid,
    ) -> Result<Vec<(Uuid, DateTime<Utc>)>, StorageError> {
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT t.id, t.created_at,
                        (SELECT MAX(m.created_at) FROM messages m WHERE m.thread_id = t.id),
                        (SELECT MAX(u.created_at) FROM turns u WHERE u.thread_id = t.id),
                        (SELECT MAX(u.completed_at) FROM turns u WHERE u.thread_id = t.id)
                 FROM threads t WHERE t.session_id = ?1
                 ORDER BY t.created_at ASC",
            )?;
            let rows = stmt.query_map(params![session_id.to_string()], |row| {
                let id: String = row.get(0)?;
                let made: String = row.get(1)?;
                let mut latest = parse_dt(&made)?;
                for column in 2..=4 {
                    if let Some(time) = row.get::<_, Option<String>>(column)? {
                        latest = latest.max(parse_dt(&time)?);
                    }
                }
                Ok((parse_uuid(&id)?, latest))
            })?;
            rows.collect()
        })
        .await
    }

    async fn list_threads_by_agent_id(&self, agent_id: &str) -> Result<Vec<Thread>, StorageError> {
        let agent_id = agent_id.to_owned();
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT id, session_id, agent_id, state, created_at, updated_at
                 FROM threads WHERE agent_id = ?1
                 ORDER BY created_at DESC",
            )?;
            let rows = stmt.query_map(params![&agent_id], row_to_thread)?;
            rows.collect()
        })
        .await
    }

    async fn update_state(&self, id: Uuid, state: ThreadState) -> Result<(), StorageError> {
        // Pre-flight: fetch current state to validate the transition.
        let current = match self.get(id).await? {
            None => {
                return Err(StorageError::NotFound {
                    entity: "Thread".into(),
                    id: id.to_string(),
                });
            }
            Some(t) => t,
        };

        if !current.state.can_transition_to(&state) {
            return Err(StorageError::ConstraintViolation(format!(
                "invalid thread state transition: {} → {}",
                current.state, state
            )));
        }

        // The write is conditional on the state the transition was judged
        // from: two writers that both read `idle` cannot both land, so a
        // terminal state a racing turn did not see stays terminal.
        let expected = current.state.to_string();
        let target = state.to_string();
        let written = target.clone();
        let affected = self
            .with_conn(move |conn| {
                let now_str = Utc::now().to_rfc3339();
                conn.execute(
                    "UPDATE threads SET state = ?1, updated_at = ?2 WHERE id = ?3 AND state = ?4",
                    params![written, &now_str, id.to_string(), expected],
                )
            })
            .await?;
        if affected == 0 {
            let now = self.get(id).await?.map(|thread| thread.state.to_string());
            return Err(StorageError::ConstraintViolation(format!(
                "thread state changed under the transition to {target}: now {}",
                now.unwrap_or_else(|| "missing".to_owned())
            )));
        }
        Ok(())
    }

    async fn get_program_conversation(
        &self,
        id: Uuid,
    ) -> Result<Option<ProgramConversation>, StorageError> {
        let kept: Option<String> = self
            .with_conn(move |conn| {
                conn.query_row(
                    "SELECT program_conversation_json FROM threads WHERE id = ?1",
                    params![id.to_string()],
                    |row| row.get(0),
                )
                .optional()
                .map(Option::flatten)
            })
            .await?;
        kept.map(|kept| {
            serde_json::from_str(&kept).map_err(|error| StorageError::Corruption {
                message: format!("thread {id} keeps no readable program conversation: {error}"),
            })
        })
        .transpose()
    }

    async fn set_program_conversation(
        &self,
        id: Uuid,
        conversation: Option<&ProgramConversation>,
    ) -> Result<(), StorageError> {
        let conversation = conversation
            .map(serde_json::to_string)
            .transpose()
            .map_err(|error| StorageError::Serialisation {
                message: error.to_string(),
            })?;
        self.with_conn(move |conn| {
            conn.execute(
                "UPDATE threads SET program_conversation_json = ?2, updated_at = ?3 WHERE id = ?1",
                params![id.to_string(), conversation, Utc::now().to_rfc3339()],
            )?;
            Ok(())
        })
        .await
    }

    async fn delete(&self, id: Uuid) -> Result<bool, StorageError> {
        self.with_conn(move |conn| {
            let tx = conn.unchecked_transaction()?;
            crate::sqlite::turn_queue::record_discarded_requests(
                &tx,
                crate::sqlite::turn_queue::QueueRemoval::Thread,
                id,
            )?;
            let affected =
                tx.execute("DELETE FROM threads WHERE id = ?1", params![id.to_string()])?;
            tx.commit()?;
            Ok(affected > 0)
        })
        .await
    }

    async fn create_branch_beside(
        &self,
        parent_thread_id: Uuid,
        branched_from_message_id: Uuid,
        before: bool,
        unsettled_turn: Option<Uuid>,
        made_by: Option<ActingAgent>,
    ) -> Result<ThreadBranch, StorageError> {
        let unsettled_turn = unsettled_turn.map(|id| id.to_string());
        let parent = self
            .get(parent_thread_id)
            .await?
            .ok_or_else(|| StorageError::NotFound {
                entity: "Thread".into(),
                id: parent_thread_id.to_string(),
            })?;

        let branch = self.with_conn(move |conn| {
            let tx = conn.unchecked_transaction()?;
            let anchor = tx
                .query_row(
                    "SELECT position, created_at, turn_id FROM messages WHERE id = ?1 AND thread_id = ?2",
                    params![
                        branched_from_message_id.to_string(),
                        parent_thread_id.to_string()
                    ],
                    |row| Ok((row.get::<_, i32>(0)?, row.get::<_, String>(1)?, row.get::<_, Option<String>>(2)?)),
                )
                .optional()?;
            let Some((source_position, source_created_at, source_turn_id)) = anchor else {
                return Ok(None);
            };
            // For an exclusive cut, effects stamped at the anchor belong
            // beyond the prefix, just as the anchor message does.
            let anchor_time = parse_dt(&source_created_at)?;
            let through = if before {
                anchor_time - chrono::TimeDelta::nanoseconds(1)
            } else {
                anchor_time
            };
            let steering_cut = activity_before_steer(&tx, source_turn_id.as_deref(), branched_from_message_id)?;
            let through = steering_cut.as_ref().and_then(|cut| cut.latest)
                .map_or(through, |latest| latest.max(through));
            let through_text = through.to_rfc3339();
            let last_position = source_position - i32::from(before);
            let child_thread_id = Uuid::new_v4();
            let now = Utc::now();
            let now_str = now.to_rfc3339();

            tx.execute(
                "INSERT INTO threads (id, session_id, agent_id, state, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
                params![
                    child_thread_id.to_string(),
                    parent.session_id.to_string(),
                    &parent.agent_id,
                    ThreadState::Idle.to_string(),
                    &now_str,
                ],
            )?;

            // The anchor's turn is fetched whole: rows after the cut are
            // copied only where they are the turn's ending account.
            let mut stmt = tx.prepare(
                "SELECT m.turn_id, m.role, m.content, m.position, m.agent_id, m.tool_call_id,
                        m.tool_name, m.created_at, m.attachments, m.origin, m.delivered,
                        m.transcript_only, m.client_id, COALESCE(m.branch_input_source_id, a.message_id), m.workflow_run_id,
                        r.message_id IS NOT NULL, m.id
                 FROM messages m
                 LEFT JOIN turn_input_accounts a ON a.message_id = m.id AND a.outcome = 'awaiting'
                 LEFT JOIN steering_receipts r ON r.message_id = m.id
                 WHERE m.thread_id = ?1 AND (
                     m.position <= ?2 OR m.turn_id = ?3
                 )
                 ORDER BY m.position ASC",
            )?;
            let rows = stmt.query_map(
                params![parent_thread_id.to_string(), last_position, source_turn_id.as_deref().filter(|_| !before)],
                |row| {
                    Ok(BranchMessage {
                        id: parse_uuid(row.get_ref(16)?.as_str()?)?,
                        steered: row.get(15)?,
                        turn_id: row.get(0)?,
                        role: row.get(1)?,
                        content: row.get(2)?,
                        position: row.get(3)?,
                        agent_id: row.get(4)?,
                        tool_call_id: row.get(5)?,
                        tool_name: row.get(6)?,
                        created_at: row.get(7)?,
                        attachments: row.get(8)?,
                        origin: row.get(9)?,
                        delivered: row.get(10)?,
                        transcript_only: row.get(11)?,
                        client_id: row.get(12)?,
                        workflow_run_id: row.get(14)?,
                        branch_input_source_id: row.get(13)?,
                    })
                },
            )?;
            let messages = rows.collect::<rusqlite::Result<Vec<_>>>()?;
            drop(stmt);

            let mut retained_messages = HashMap::<&str, Vec<_>>::new();
            for message in messages.iter().take_while(|message| message.position <= last_position) {
                if let Some(turn_id) = message.turn_id.as_deref() {
                    retained_messages.entry(turn_id).or_default().push(message);
                }
            }
            let settled_at_cut = match source_turn_id.as_deref().filter(|_| !before) {
                Some(turn_id) if reaches_settlement_at(&messages, turn_id, last_position)? => Some(turn_id),
                _ => None,
            };
            let mut turn_id_map = HashMap::new();
            let mut record_ids = HashMap::new();
            let mut ending_notice_turn = None;
            // Follow the same written order as history replay. A stopped
            // retry can leave rounds and summaries without a message.
            let turns = tx.prepare(
                "SELECT id FROM turns WHERE thread_id = ?1
                   AND coalesce((SELECT min(position) FROM messages WHERE turn_id = turns.id), ?2) <= ?2
                 ORDER BY rowid",
            )?.query_map(params![parent_thread_id.to_string(), last_position], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            for original_turn_id in turns.iter().map(String::as_str) {
                let retained = retained_messages.remove(original_turn_id).unwrap_or_default();
                let steer = steering_cut.as_ref().filter(|_| source_turn_id.as_deref() == Some(original_turn_id));
                let retained_reply = retained.iter().rev().find(|message| message.role == "assistant");

                let reaches_settlement = settled_at_cut == Some(original_turn_id);
                let child_turn_id = Uuid::new_v4().to_string();
                let turn = tx
                    .query_row(
                        "SELECT agent_id, user_input, inbound_audit, assistant_response,
                                input_tokens, output_tokens, state, created_at, completed_at,
                                cost_microcents, structured_output, failure_message,
                                ?4 OR NOT EXISTS(SELECT 1 FROM messages
                                                 WHERE turn_id = turns.id AND position > ?2),
                                EXISTS(SELECT 1 FROM messages
                                       WHERE turn_id = turns.id AND position > ?2
                                         AND role = 'user' AND NOT delivered
                                         AND NOT EXISTS (SELECT 1 FROM steering_receipts
                                                         WHERE message_id = messages.id)),
                                EXISTS(SELECT 1 FROM tool_calls WHERE turn_id = turns.id
                                       AND (created_at > ?3 OR (settled_at > ?3 AND NOT ?4)))
                                OR EXISTS(SELECT 1 FROM provider_round_text
                                          WHERE turn_id = turns.id AND recorded_at > ?3)
                                OR EXISTS(SELECT 1 FROM json_each(step_failure_notices)
                                          WHERE value ->> 'recorded_at' > ?3),
                                step_failure_notices, branch_source_turn_id, provider_failure_json,
                                (SELECT min(written_at) FROM conversation_stretches WHERE turn_id = turns.id),
                                EXISTS(SELECT 1 FROM tool_calls WHERE turn_id = turns.id AND created_at <= ?3)
                                OR EXISTS(SELECT 1 FROM provider_round_text
                                          WHERE turn_id = turns.id AND recorded_at <= ?3)
                         FROM turns WHERE id = ?1",
                        params![original_turn_id, last_position, through_text, reaches_settlement],
                        |row| {
                            Ok((
                                row.get::<_, String>(0)?,
                                row.get::<_, Option<String>>(1)?,
                                row.get::<_, Option<String>>(2)?,
                                row.get::<_, Option<String>>(3)?,
                                row.get::<_, Option<i64>>(4)?,
                                row.get::<_, Option<i64>>(5)?,
                                row.get::<_, String>(6)?,
                                row.get::<_, String>(7)?,
                                row.get::<_, Option<String>>(8)?,
                                row.get::<_, Option<i64>>(9)?,
                                row.get::<_, Option<String>>(10)?,
                                row.get::<_, Option<String>>(11)?,
                                row.get::<_, bool>(12)?,
                                row.get::<_, bool>(13)?,
                                row.get::<_, bool>(14)?,
                                row.get::<_, String>(15)?,
                                row.get::<_, Option<String>>(16)?,
                                row.get::<_, Option<String>>(17)?,
                                row.get::<_, Option<String>>(18)?,
                                row.get::<_, bool>(19)?,
                            ))
                        },
                    )
                    .optional()?;

                if let Some((
                    agent_id,
                    user_input,
                    inbound_audit,
                    assistant_response,
                    input_tokens,
                    output_tokens,
                    state,
                    created_at,
                    completed_at,
                    cost_microcents,
                    structured_output,
                    failure_message,
                    all_messages_retained,
                    omitted_input,
                    later_activity,
                    step_failure_notices,
                    branch_source_turn_id,
                    provider_failure,
                    first_summary,
                    recorded_work,
                )) = turn
                {
                    let recorded_state = state.parse::<TurnState>().map_err(|error| {
                        rusqlite::Error::FromSqlConversionFailure(
                            6,
                            rusqlite::types::Type::Text,
                            Box::new(StrError(error)),
                        )
                    })?;
                    // Work is evidence in its own right. Neither a reply
                    // nor the correction that first bounded it need remain.
                    // For a correction, the receipt can exclude a later
                    // call even if it was already on disk at submission.
                    let work_before_cut = steer.map_or(recorded_work, |cut| cut.latest.is_some());
                    let has_activity = work_before_cut || retained_reply.is_some()
                        || retained.iter().any(|m| m.steered)
                        || first_summary.as_deref().map(parse_dt).transpose()?.is_some_and(|time| time <= through);
                    if !has_activity && (retained.is_empty() || !recorded_state.is_terminal()) {
                        continue;
                    }
                    let ended_at = completed_at.as_deref().map(parse_dt).transpose()?;
                    let ends_on_reply = retained_reply.is_some_and(|reply| {
                        (reaches_settlement || retained.last().is_some_and(|last| last.position == reply.position))
                            && assistant_response.as_ref().is_none_or(|text| text == &reply.content)
                    });
                    // The final reply carries the turn's settlement: the
                    // ending account recorded after it and the settling of
                    // calls already started. Other later work makes this a
                    // prefix.
                    let keeps_turn_outcome = recorded_state.is_terminal()
                        && steer.is_none()
                        && recorded_state != TurnState::BranchPrefix
                        && unsettled_turn.as_deref() != Some(original_turn_id)
                        && all_messages_retained
                        && !later_activity
                        && (ended_at.is_some_and(|ended| ended <= through) || ends_on_reply);
                    if keeps_turn_outcome && reaches_settlement {
                        ending_notice_turn = Some(original_turn_id.to_owned());
                    }
                    let child_state = if keeps_turn_outcome {
                        recorded_state
                    } else {
                        TurnState::BranchPrefix
                    };
                    let (user_input, inbound_audit) = if omitted_input {
                        retained_input(&retained, inbound_audit.as_deref())?
                    } else {
                        (user_input, inbound_audit)
                    };
                    let activity_cut = if keeps_turn_outcome {
                        None
                    } else {
                        Some(through_text.as_str())
                    };
                    let keeps_activity = keeps_turn_outcome || has_activity;
                    let step_failure_notices = if keeps_turn_outcome {
                        step_failure_notices
                    } else if keeps_activity {
                        tx.query_row(
                            "SELECT json_group_array(json(value)) FROM json_each(?1)
                             WHERE value ->> 'recorded_at' <= ?2",
                            params![step_failure_notices, through_text],
                            |row| row.get(0),
                        )?
                    } else {
                        "[]".to_owned()
                    };
                    let assistant_response = if keeps_turn_outcome {
                        assistant_response
                    } else {
                        retained_reply.map(|message| message.content.clone())
                    };
                    tx.execute(
                        "INSERT INTO turns
                         (id, thread_id, agent_id, user_input, inbound_audit, assistant_response,
                          input_tokens, output_tokens, state, created_at, completed_at,
                          cost_microcents, structured_output, parent_turn_id, failure_message, step_failure_notices, branch_source_turn_id, provider_failure_json)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)",
                        params![
                            &child_turn_id,
                            child_thread_id.to_string(),
                            agent_id,
                            user_input,
                            inbound_audit,
                            assistant_response,
                            input_tokens.filter(|_| keeps_turn_outcome),
                            output_tokens.filter(|_| keeps_turn_outcome),
                            child_state.to_string(),
                            created_at,
                            completed_at.filter(|_| keeps_turn_outcome),
                            cost_microcents.filter(|_| keeps_turn_outcome),
                            structured_output.filter(|_| keeps_turn_outcome),
                            // A copy is nobody's delegated child: the
                            // parent that delegated never waits on it.
                            None::<String>,
                            failure_message.filter(|_| keeps_turn_outcome),
                            step_failure_notices,
                            branch_source_turn_id.as_deref().unwrap_or(original_turn_id),
                            provider_failure.filter(|_| keeps_turn_outcome),
                        ],
                    )?;
                    // Older reports only recorded a flag. Where we know
                    // when each summary was written, the stretches that
                    // survive the cut determine the branch's count.
                    tx.execute(
                        "UPDATE turns SET (history_compacted, loaded_skills, known_cost_microcents) =
                            (SELECT history_compacted AND ?5,
                                    CASE WHEN ?3 THEN loaded_skills END,
                                    CASE WHEN ?4 THEN known_cost_microcents END
                             FROM turns WHERE id = ?1)
                         WHERE id = ?2",
                        params![
                            original_turn_id,
                            &child_turn_id,
                            keeps_activity,
                            keeps_turn_outcome,
                            first_summary.is_none()
                        ],
                    )?;

                    tx.execute(
                        "INSERT INTO turn_openings
                         (turn_id, opening_json, opened_for, changes_json, told_text, lent_json)
                         SELECT ?2, opening_json, opened_for, changes_json, told_text, lent_json
                         FROM turn_openings WHERE turn_id = ?1",
                        params![original_turn_id, &child_turn_id],
                    )?;

                    if keeps_activity {
                        copy_tool_calls_for_branch(&tx, original_turn_id, &child_turn_id, activity_cut, steer, &mut record_ids)?;
                        copy_round_reasoning_for_branch(&tx, original_turn_id, &child_turn_id, activity_cut, steer)?;
                    }
                    if keeps_turn_outcome {
                        // A copy keeps its turn's ending, so a call the
                        // source had yet to settle at the cut is settled
                        // here as that ending settles it, in the same
                        // write as the branch: start-up recovery leaves
                        // copies as they are.
                        // Stamped with the time the source's ending stood,
                        // so a later cut through the copy reads the
                        // settlement as part of the ending.
                        let settled_at = ended_at.map_or(through, |ended| ended.min(through));
                        let (result, status) = crate::store::started_call_settlement(&child_state);
                        super::tool_call::settle_started_calls(
                            &tx,
                            parse_uuid(&child_turn_id)?,
                            result,
                            status,
                            Some(&settled_at.to_rfc3339()),
                            &|text| self.mask(text),
                        )?;
                    }
                    turn_id_map.insert(parse_uuid(original_turn_id)?, parse_uuid(&child_turn_id)?);
                }
            }

            for row in messages {
                if row.position > last_position && row.turn_id != ending_notice_turn {
                    continue;
                }
                let BranchMessage {
                    id,
                    steered,
                    turn_id,
                    role,
                    content,
                    position,
                    agent_id,
                    tool_call_id,
                    tool_name,
                    created_at,
                    attachments,
                    origin,
                    delivered,
                    transcript_only,
                    client_id,
                    branch_input_source_id,
                    workflow_run_id,
                } = row;
                let child_turn_id = turn_id
                    .as_deref()
                    .map(parse_uuid)
                    .transpose()?
                    .as_ref()
                    .and_then(|turn_id| turn_id_map.get(turn_id))
                    .map(Uuid::to_string);
                let child_id = Uuid::new_v4();
                record_ids.insert(id, child_id);
                let child_message_id = child_id.to_string();
                tx.execute(
                    "INSERT INTO messages (id, thread_id, turn_id, role, content, position, agent_id, tool_call_id, tool_name, created_at, attachments, origin, delivered, transcript_only, client_id, branch_input_source_id, workflow_run_id)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
                    params![
                        child_message_id,
                        child_thread_id.to_string(),
                        child_turn_id,
                        role,
                        content,
                        position,
                        agent_id,
                        tool_call_id,
                        tool_name,
                        created_at,
                        attachments,
                        origin,
                        delivered,
                        transcript_only,
                        client_id,
                        branch_input_source_id,
                        workflow_run_id,
                    ],
                )?;
                if steered {
                    tx.execute(
                        "INSERT INTO steering_receipts(message_id, turn_id, round, position, request)
                         SELECT ?1, ?2, r.round, r.position, r.request
                         FROM messages m JOIN steering_receipts r ON r.message_id = m.id
                         WHERE m.thread_id = ?3 AND m.position = ?4",
                        params![child_message_id, child_turn_id, parent_thread_id.to_string(), position],
                    )?;
                }
            }

            super::context_snapshot::stretches::copy_to_branch(
                &tx, parent_thread_id, child_thread_id, through, &turn_id_map, &record_ids,
            )?;
            tx.execute(
                "INSERT INTO thread_branches (child_thread_id, parent_thread_id, branched_from_message_id, created_at)
                 VALUES (?1, ?2, ?3, ?4)",
                params![
                    child_thread_id.to_string(),
                    parent_thread_id.to_string(),
                    branched_from_message_id.to_string(),
                    &now_str,
                ],
            )?;
            let mut metadata = serde_json::json!({
                "child_thread_id": child_thread_id,
                "parent_thread_id": parent_thread_id,
                "branched_from_message_id": branched_from_message_id,
                "before": before,
            });
            if let Some(agent) = made_by {
                agent.name_in(&mut metadata);
            }
            // The lineage is audit-trail material, kept with the branch:
            // a reader reconstructs where a branch came from without
            // opening the thread, and no branch stands without it.
            super::audit::insert_audit_event_at(
                &tx,
                crate::model::NewAuditEvent {
                    id: Uuid::new_v4().to_string(),
                    session_id: Some(parent.session_id),
                    entity_kind: "thread".to_owned(),
                    entity_id: child_thread_id.to_string(),
                    event_kind: "thread_branched".to_owned(),
                    summary: format!(
                        "Branched thread {child_thread_id} from thread {parent_thread_id} at message {branched_from_message_id}"
                    ),
                    metadata,
                },
                now,
            )?;

            tx.commit()?;
            Ok(Some(ThreadBranch {
                child_thread_id,
                parent_thread_id,
                branched_from_message_id,
                created_at: now,
            }))
        })
        .await?
        .ok_or_else(|| StorageError::NotFound {
            entity: "Message".into(),
            id: branched_from_message_id.to_string(),
        })?;
        Ok(branch)
    }

    async fn list_branches_by_session(
        &self,
        session_id: Uuid,
    ) -> Result<Vec<ThreadBranch>, StorageError> {
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT tb.child_thread_id, tb.parent_thread_id, tb.branched_from_message_id, tb.created_at
                 FROM thread_branches tb
                 INNER JOIN threads child ON child.id = tb.child_thread_id
                 WHERE child.session_id = ?1
                 ORDER BY tb.created_at ASC",
            )?;
            let rows = stmt.query_map(params![session_id.to_string()], row_to_branch)?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
        })
        .await
    }

    async fn get_branch(
        &self,
        child_thread_id: Uuid,
    ) -> Result<Option<ThreadBranch>, StorageError> {
        self.with_conn(move |conn| {
            conn.query_row(
                "SELECT child_thread_id, parent_thread_id, branched_from_message_id, created_at
                 FROM thread_branches WHERE child_thread_id = ?1",
                params![child_thread_id.to_string()],
                row_to_branch,
            )
            .optional()
        })
        .await
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use crate::model::{NewMessage, NewSession, NewToolCall, NewTopic, NewTurn, TurnState};
    use crate::store::{MessageStore, SessionStore, ToolCallStore, TopicStore, TurnStore};
    use swage_core::{
        Role, compact_tool_result_for_model, compact_tool_result_for_model_with_reference,
        tool_result_reference,
    };

    use super::*;

    // Create a storage instance and return a valid (topic_id, session_id) pair.
    async fn make_session() -> (SqliteStorage, Uuid, Uuid) {
        let storage = SqliteStorage::in_memory().unwrap();
        // Explicit trait qualification: both TopicStore and ThreadStore define `create`.
        let topic = TopicStore::create(
            &storage,
            NewTopic {
                name: "proj".into(),
                slug: "proj".into(),
            },
        )
        .await
        .unwrap();
        let session = storage
            .create_session(NewSession {
                agent_id: "agent-1".into(),
                ..crate::fixtures::new_session(topic.id)
            })
            .await
            .unwrap();
        (storage, topic.id, session.id)
    }

    fn new_thread(session_id: Uuid) -> NewThread {
        NewThread {
            session_id,
            agent_id: "agent-1".into(),
        }
    }

    // --- CRUD ---

    #[tokio::test(flavor = "multi_thread")]
    async fn create_and_get_thread() {
        let (storage, _, session_id) = make_session().await;
        let thread = ThreadStore::create(&storage, new_thread(session_id))
            .await
            .unwrap();

        assert_eq!(thread.session_id, session_id);
        assert_eq!(thread.agent_id, "agent-1");
        assert_eq!(thread.state, ThreadState::Idle);

        let fetched = ThreadStore::get(&storage, thread.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(fetched.id, thread.id);
        assert_eq!(fetched.session_id, session_id);
        assert_eq!(fetched.agent_id, "agent-1");
        assert_eq!(fetched.state, ThreadState::Idle);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn create_defaults_to_idle_state() {
        let (storage, _, session_id) = make_session().await;
        let thread = ThreadStore::create(&storage, new_thread(session_id))
            .await
            .unwrap();
        assert_eq!(
            thread.state,
            ThreadState::Idle,
            "new thread should start idle"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn get_returns_none_for_unknown_id() {
        let (storage, _, _) = make_session().await;
        let result = ThreadStore::get(&storage, Uuid::new_v4()).await.unwrap();
        assert!(result.is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn delete_returns_true_then_false() {
        let (storage, _, session_id) = make_session().await;
        let thread = ThreadStore::create(&storage, new_thread(session_id))
            .await
            .unwrap();

        assert!(
            ThreadStore::delete(&storage, thread.id).await.unwrap(),
            "first delete should succeed"
        );
        assert!(
            !ThreadStore::delete(&storage, thread.id).await.unwrap(),
            "second delete should return false"
        );
    }

    // --- Listing order ---

    #[tokio::test(flavor = "multi_thread")]
    async fn list_by_session_ordered_by_created_at_asc() {
        let (storage, _, session_id) = make_session().await;
        // Create two threads — ordering must be stable.
        let t1 = ThreadStore::create(&storage, new_thread(session_id))
            .await
            .unwrap();
        let t2 = ThreadStore::create(&storage, new_thread(session_id))
            .await
            .unwrap();

        let threads = storage.list_by_session(session_id).await.unwrap();
        assert_eq!(threads.len(), 2);
        assert!(
            threads[0].created_at <= threads[1].created_at,
            "list_by_session must be ordered by created_at ASC"
        );
        assert_eq!(threads[0].id, t1.id);
        assert_eq!(threads[1].id, t2.id);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn list_by_agent_id_ordered_by_created_at_desc() {
        let (storage, _, session_id) = make_session().await;
        let t1 = ThreadStore::create(
            &storage,
            NewThread {
                session_id,
                agent_id: "agent-x".into(),
            },
        )
        .await
        .unwrap();
        let t2 = ThreadStore::create(
            &storage,
            NewThread {
                session_id,
                agent_id: "agent-x".into(),
            },
        )
        .await
        .unwrap();

        let threads = ThreadStore::list_threads_by_agent_id(&storage, "agent-x")
            .await
            .unwrap();
        assert_eq!(threads.len(), 2);
        // Most-recently created appears first (DESC).
        assert!(
            threads[0].created_at >= threads[1].created_at,
            "list_threads_by_agent_id must be ordered by created_at DESC"
        );
        // t2 was created last so it should be first.
        assert_eq!(threads[0].id, t2.id);
        assert_eq!(threads[1].id, t1.id);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn list_by_session_excludes_other_sessions() {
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
        let s1 = storage
            .create_session(NewSession {
                agent_id: "a".into(),
                ..crate::fixtures::new_session(topic.id)
            })
            .await
            .unwrap();
        let s2 = storage
            .create_session(NewSession {
                agent_id: "a".into(),
                ..crate::fixtures::new_session(topic.id)
            })
            .await
            .unwrap();

        ThreadStore::create(
            &storage,
            NewThread {
                session_id: s1.id,
                agent_id: "a".into(),
            },
        )
        .await
        .unwrap();
        ThreadStore::create(
            &storage,
            NewThread {
                session_id: s2.id,
                agent_id: "a".into(),
            },
        )
        .await
        .unwrap();

        let threads = storage.list_by_session(s1.id).await.unwrap();
        assert_eq!(
            threads.len(),
            1,
            "list_by_session should only return threads for that session"
        );
        assert_eq!(threads[0].session_id, s1.id);
    }

    // --- State transitions ---

    #[tokio::test(flavor = "multi_thread")]
    async fn update_state_valid_transition() {
        let (storage, _, session_id) = make_session().await;
        let thread = ThreadStore::create(&storage, new_thread(session_id))
            .await
            .unwrap();

        // Idle → Processing is a valid transition.
        storage
            .update_state(thread.id, ThreadState::Processing)
            .await
            .unwrap();

        let fetched = ThreadStore::get(&storage, thread.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(fetched.state, ThreadState::Processing);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn update_state_updates_updated_at() {
        let (storage, _, session_id) = make_session().await;
        let thread = ThreadStore::create(&storage, new_thread(session_id))
            .await
            .unwrap();
        let original_updated = thread.updated_at;

        // Small sleep to ensure a measurable time difference.
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        storage
            .update_state(thread.id, ThreadState::Processing)
            .await
            .unwrap();

        let fetched = ThreadStore::get(&storage, thread.id)
            .await
            .unwrap()
            .unwrap();
        assert!(
            fetched.updated_at > original_updated,
            "update_state should bump updated_at"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn update_state_invalid_transition_returns_constraint_violation() {
        let (storage, _, session_id) = make_session().await;
        let thread = ThreadStore::create(&storage, new_thread(session_id))
            .await
            .unwrap();

        // Idle → Interrupted is invalid per the state machine.
        let result = storage
            .update_state(thread.id, ThreadState::Interrupted)
            .await;
        assert!(
            matches!(result, Err(StorageError::ConstraintViolation(_))),
            "invalid transition should return ConstraintViolation, got: {result:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn update_state_completed_is_terminal() {
        let (storage, _, session_id) = make_session().await;
        let thread = ThreadStore::create(&storage, new_thread(session_id))
            .await
            .unwrap();

        // Idle → Completed.
        storage
            .update_state(thread.id, ThreadState::Completed)
            .await
            .unwrap();

        // Completed → anything must fail.
        for state in [
            ThreadState::Idle,
            ThreadState::Processing,
            ThreadState::Interrupted,
            ThreadState::Completed,
        ] {
            let result = storage.update_state(thread.id, state.clone()).await;
            assert!(
                matches!(result, Err(StorageError::ConstraintViolation(_))),
                "Completed → {state:?} should be rejected"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_idle_or_interrupted_thread_can_be_abandoned_and_stays_abandoned() {
        let (storage, _, session_id) = make_session().await;
        let idle = ThreadStore::create(&storage, new_thread(session_id))
            .await
            .unwrap();
        storage
            .update_state(idle.id, ThreadState::Abandoned)
            .await
            .unwrap();
        assert_eq!(
            ThreadStore::get(&storage, idle.id)
                .await
                .unwrap()
                .unwrap()
                .state,
            ThreadState::Abandoned
        );
        let back_to_idle = storage.update_state(idle.id, ThreadState::Idle).await;
        assert!(matches!(
            back_to_idle,
            Err(StorageError::ConstraintViolation(_))
        ));

        let interrupted = ThreadStore::create(&storage, new_thread(session_id))
            .await
            .unwrap();
        storage
            .update_state(interrupted.id, ThreadState::Processing)
            .await
            .unwrap();
        storage
            .update_state(interrupted.id, ThreadState::Interrupted)
            .await
            .unwrap();
        storage
            .update_state(interrupted.id, ThreadState::Abandoned)
            .await
            .unwrap();

        let processing = ThreadStore::create(&storage, new_thread(session_id))
            .await
            .unwrap();
        storage
            .update_state(processing.id, ThreadState::Processing)
            .await
            .unwrap();
        assert!(matches!(
            storage
                .update_state(processing.id, ThreadState::Abandoned)
                .await,
            Err(StorageError::ConstraintViolation(_))
        ));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn update_state_not_found_returns_not_found() {
        let (storage, _, _) = make_session().await;
        let result = storage
            .update_state(Uuid::new_v4(), ThreadState::Processing)
            .await;
        assert!(
            matches!(result, Err(StorageError::NotFound { .. })),
            "update on missing thread should return NotFound, got: {result:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn create_branch_copies_messages_and_records_lineage() {
        let (storage, _, session_id) = make_session().await;
        let parent = ThreadStore::create(&storage, new_thread(session_id))
            .await
            .unwrap();

        let first = storage
            .create_message(NewMessage {
                agent_id: "agent-1".into(),
                ..crate::fixtures::new_message(parent.id, Role::User, "hello", 0)
            })
            .await
            .unwrap();
        storage
            .create_message(NewMessage {
                agent_id: "agent-1".into(),
                ..crate::fixtures::new_message(parent.id, Role::Assistant, "world", 1)
            })
            .await
            .unwrap();

        let branch = storage
            .create_branch(parent.id, first.id, false)
            .await
            .unwrap();
        let copied = storage
            .list_messages_by_thread(branch.child_thread_id)
            .await
            .unwrap();
        assert_eq!(copied.len(), 1);
        assert_eq!(copied[0].content, "hello");

        let fetched = storage
            .get_branch(branch.child_thread_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(fetched.parent_thread_id, parent.id);
        assert_eq!(fetched.branched_from_message_id, first.id);

        let before_first = storage
            .create_branch(parent.id, first.id, true)
            .await
            .unwrap();
        assert_eq!(before_first.branched_from_message_id, first.id);
        assert!(
            storage
                .list_messages_by_thread(before_first.child_thread_id)
                .await
                .unwrap()
                .is_empty()
        );
        let original = storage.list_messages_by_thread(parent.id).await.unwrap();
        assert_eq!(original.len(), 2);
        assert_eq!(original[0].id, first.id);
        assert_eq!(original[1].content, "world");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_branch_from_a_failed_reply_keeps_why_the_turn_failed() {
        let (storage, _, session_id) = make_session().await;
        let parent = ThreadStore::create(&storage, new_thread(session_id))
            .await
            .unwrap();
        let failed = storage
            .create_turn(NewTurn {
                thread_id: parent.id,
                agent_id: "agent-1".into(),
                state: TurnState::Failed,
                user_input: Some("ask".into()),
                parent_turn_id: None,
            })
            .await
            .unwrap();
        storage
            .record_turn_failure_message(failed.id, "the provider's stream broke")
            .await
            .unwrap();
        let reply = storage
            .create_message(NewMessage {
                turn_id: Some(failed.id),
                agent_id: "agent-1".into(),
                ..crate::fixtures::new_message(parent.id, Role::Assistant, "partial", 0)
            })
            .await
            .unwrap();

        let branch = storage
            .create_branch(parent.id, reply.id, false)
            .await
            .unwrap();

        let child_turns = storage
            .list_turns_by_thread(branch.child_thread_id)
            .await
            .unwrap();
        assert_eq!(child_turns[0].state, TurnState::Failed);
        assert_eq!(
            child_turns[0].failure_message.as_deref(),
            Some("the provider's stream broke")
        );
        let events = crate::AuditStore::list_audit_events_filtered(
            &storage,
            crate::model::AuditEventFilter {
                entity_kind: Some("turn".into()),
                entity_id: Some(child_turns[0].id.to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(events.is_empty(), "the copy never ran: {events:?}");
    }

    /// How a turn's started call stands when the turn ends.
    #[derive(Clone, Copy, PartialEq)]
    enum CallAtEnd {
        None,
        /// Settled after the reply, as the turn's ending settles it.
        SettledByEnding,
        /// Not yet settled: the ending's settling is still to come.
        Unsettled,
    }

    /// A turn in `thread` that wrote a partial reply and then ended in
    /// `state`, recording `notice` after the reply as its ending account.
    async fn ended_turn(
        storage: &SqliteStorage,
        thread: &Thread,
        state: TurnState,
        notice: Option<&str>,
        call: CallAtEnd,
    ) -> (
        crate::model::Turn,
        crate::model::Message,
        Option<crate::model::Message>,
    ) {
        let turn = storage
            .create_turn(NewTurn {
                thread_id: thread.id,
                agent_id: thread.agent_id.clone(),
                state: TurnState::Processing,
                user_input: Some("ask".into()),
                parent_turn_id: None,
            })
            .await
            .unwrap();
        if call != CallAtEnd::None {
            storage
                .create_tool_call(NewToolCall {
                    turn_id: turn.id,
                    agent_id: thread.agent_id.clone(),
                    call_id: "running".into(),
                    tool: "lookup".into(),
                    arguments: "{}".into(),
                    result: None,
                    model_result: None,
                    execution: None,
                    status: None,
                    duration_ms: None,
                    truncated: false,
                    total_bytes: None,
                    provider_round: 0,
                    position: 0,
                    parent_call_id: None,
                    display_summary: None,
                })
                .await
                .unwrap();
        }
        let position = storage
            .list_messages_by_thread(thread.id)
            .await
            .unwrap()
            .len() as i32;
        let reply = storage
            .create_message(NewMessage {
                thread_id: thread.id,
                attachments: vec![],
                turn_id: Some(turn.id),
                role: Role::Assistant,
                origin: crate::model::MessageOrigin::Assistant,
                delivered: false,
                content: "partial reply".into(),
                position,
                agent_id: thread.agent_id.clone(),
            })
            .await
            .unwrap();
        storage
            .update_response(turn.id, &reply.content)
            .await
            .unwrap();
        storage.update_tokens(turn.id, 9, 3).await.unwrap();
        storage
            .update_cost(turn.id, crate::model::TurnCost::whole(42))
            .await
            .unwrap();
        storage
            .update_turn_state(turn.id, state.clone())
            .await
            .unwrap();
        if call == CallAtEnd::SettledByEnding {
            let (result, status) = crate::store::started_call_settlement(&state);
            storage
                .settle_started_tool_calls(turn.id, result, status)
                .await
                .unwrap();
        }
        let notice = match notice {
            Some(notice) => Some(
                storage
                    .create_message(NewMessage {
                        thread_id: thread.id,
                        attachments: vec![],
                        turn_id: Some(turn.id),
                        role: Role::User,
                        origin: crate::model::MessageOrigin::Platform,
                        delivered: true,
                        content: notice.into(),
                        position: position + 1,
                        agent_id: thread.agent_id.clone(),
                    })
                    .await
                    .unwrap(),
            ),
            None => None,
        };
        let turn = storage.get_turn(turn.id).await.unwrap().unwrap();
        (turn, reply, notice)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_branch_at_the_final_reply_keeps_how_the_turn_ended() {
        for (state, notice, call) in [
            (
                TurnState::Incomplete,
                Some("The reply stopped early: output token limit reached (length)."),
                CallAtEnd::None,
            ),
            (
                TurnState::Incomplete,
                Some(
                    "The reply stopped early: the provider's content filter stopped the response (content_filter).",
                ),
                CallAtEnd::None,
            ),
            (
                TurnState::Refused,
                Some(
                    "The model refused this request. You can amend your request in the message box or retry it.",
                ),
                CallAtEnd::None,
            ),
            (
                TurnState::Failed,
                Some(
                    "The provider could not complete this response: the stream ended early. You can amend your request in the message box or retry it.",
                ),
                CallAtEnd::None,
            ),
            (TurnState::Cancelled, None, CallAtEnd::SettledByEnding),
            // The gateway's shutdown, with a call waiting on approval.
            (TurnState::Interrupted, None, CallAtEnd::SettledByEnding),
        ] {
            let (storage, _, session_id) = make_session().await;
            let parent = ThreadStore::create(&storage, new_thread(session_id))
                .await
                .unwrap();
            let (turn, reply, _) = ended_turn(&storage, &parent, state.clone(), notice, call).await;

            let branch = storage
                .create_branch(parent.id, reply.id, false)
                .await
                .unwrap();
            let copied = storage
                .list_turns_by_thread(branch.child_thread_id)
                .await
                .unwrap()
                .pop()
                .unwrap();
            assert_eq!(copied.state, state);
            assert_eq!(copied.input_tokens, Some(9));
            assert_eq!(copied.output_tokens, Some(3));
            assert_eq!(copied.cost_microcents, Some(42));
            assert_eq!(copied.failure_message, turn.failure_message);
            assert!(copied.completed_at.is_some());
            let messages = storage
                .list_messages_by_thread(branch.child_thread_id)
                .await
                .unwrap();
            assert_eq!(messages.len(), 1 + usize::from(notice.is_some()), "{state}");
            assert_eq!(messages[0].content, reply.content);
            if let Some(notice) = notice {
                assert_eq!(messages[1].content, notice);
                assert_eq!(messages[1].turn_id, Some(copied.id));
                assert_eq!(messages[1].origin, crate::model::MessageOrigin::Platform);
                assert!(messages[1].delivered);
            }
            if call != CallAtEnd::None {
                let calls = storage.list_tool_calls_by_turn(copied.id).await.unwrap();
                let source = storage.list_tool_calls_by_turn(turn.id).await.unwrap();
                assert_eq!(calls[0].status, source[0].status, "{state}");
                assert_eq!(calls[0].result, source[0].result, "{state}");
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_branch_at_the_ending_account_keeps_how_the_turn_ended() {
        let (storage, _, session_id) = make_session().await;
        let parent = ThreadStore::create(&storage, new_thread(session_id))
            .await
            .unwrap();
        let notice_text = "The reply stopped early: output token limit reached (length).";
        let (_, _, notice) = ended_turn(
            &storage,
            &parent,
            TurnState::Incomplete,
            Some(notice_text),
            CallAtEnd::None,
        )
        .await;

        let branch = storage
            .create_branch(parent.id, notice.unwrap().id, false)
            .await
            .unwrap();
        let copied = storage
            .list_turns_by_thread(branch.child_thread_id)
            .await
            .unwrap()
            .pop()
            .unwrap();
        assert_eq!(copied.state, TurnState::Incomplete);
        let messages = storage
            .list_messages_by_thread(branch.child_thread_id)
            .await
            .unwrap();
        assert_eq!(
            messages
                .iter()
                .map(|m| m.content.as_str())
                .collect::<Vec<_>>(),
            ["partial reply", notice_text]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_branch_cut_before_a_stopped_turns_calls_settle_settles_them_as_the_stop_does() {
        use crate::store::{CANCELLED_TOOL_RESULT, CANCELLED_TOOL_STATUS};

        let (storage, _, session_id) = make_session().await;
        let parent = ThreadStore::create(&storage, new_thread(session_id))
            .await
            .unwrap();
        let (turn, reply, _) = ended_turn(
            &storage,
            &parent,
            TurnState::Cancelled,
            None,
            CallAtEnd::Unsettled,
        )
        .await;

        let branch = storage
            .create_branch(parent.id, reply.id, false)
            .await
            .unwrap();
        let copied = storage
            .list_turns_by_thread(branch.child_thread_id)
            .await
            .unwrap()
            .pop()
            .unwrap();
        assert_eq!(copied.state, TurnState::Cancelled);
        let calls = storage.list_tool_calls_by_turn(copied.id).await.unwrap();
        assert_eq!(calls[0].status.as_deref(), Some(CANCELLED_TOOL_STATUS));
        assert_eq!(calls[0].result.as_deref(), Some(CANCELLED_TOOL_RESULT));
        // The source's own settling is still the stop's to write.
        let source = storage.list_tool_calls_by_turn(turn.id).await.unwrap();
        assert!(source[0].status.is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_branch_of_a_branch_keeps_the_ending_the_first_branch_copied() {
        use crate::store::{CANCELLED_TOOL_RESULT, CANCELLED_TOOL_STATUS};

        let (storage, _, session_id) = make_session().await;
        let parent = ThreadStore::create(&storage, new_thread(session_id))
            .await
            .unwrap();
        let (_, stopped_reply, _) = ended_turn(
            &storage,
            &parent,
            TurnState::Cancelled,
            None,
            CallAtEnd::Unsettled,
        )
        .await;
        let (_, later_reply, _) = ended_turn(
            &storage,
            &parent,
            TurnState::Completed,
            None,
            CallAtEnd::None,
        )
        .await;

        let first = storage
            .create_branch(parent.id, later_reply.id, false)
            .await
            .unwrap();
        let first_messages = storage
            .list_messages_by_thread(first.child_thread_id)
            .await
            .unwrap();
        // Cut the first branch again at the stopped turn's reply and at
        // the later turn's: nothing has run on it between the two cuts.
        for anchor in [&stopped_reply, &later_reply] {
            let copied_anchor = first_messages
                .iter()
                .find(|message| message.position == anchor.position)
                .unwrap();
            let second = storage
                .create_branch(first.child_thread_id, copied_anchor.id, false)
                .await
                .unwrap();
            let stopped = storage
                .list_turns_by_thread(second.child_thread_id)
                .await
                .unwrap()
                .into_iter()
                .next()
                .unwrap();
            assert_eq!(
                stopped.state,
                TurnState::Cancelled,
                "cut at {}",
                anchor.position
            );
            let calls = storage.list_tool_calls_by_turn(stopped.id).await.unwrap();
            assert_eq!(calls[0].status.as_deref(), Some(CANCELLED_TOOL_STATUS));
            assert_eq!(calls[0].result.as_deref(), Some(CANCELLED_TOOL_RESULT));
        }
    }

    /// A branch's copy of each call names that copy's own record as its
    /// full result, so two calls sharing an id stay apart in every
    /// generation of branch.
    #[tokio::test(flavor = "multi_thread")]
    async fn each_copied_call_names_its_own_record_as_its_full_result() {
        let (storage, _, session_id) = make_session().await;
        let parent = ThreadStore::create(&storage, new_thread(session_id))
            .await
            .unwrap();
        let turn = storage
            .create_turn(NewTurn {
                thread_id: parent.id,
                agent_id: parent.agent_id.clone(),
                state: TurnState::Processing,
                user_input: Some("ask".into()),
                parent_turn_id: None,
            })
            .await
            .unwrap();
        for result in ["FIRST", "SECOND"] {
            let call = storage
                .create_tool_call(NewToolCall {
                    turn_id: turn.id,
                    agent_id: parent.agent_id.clone(),
                    call_id: "same".into(),
                    tool: "lookup".into(),
                    arguments: "{}".into(),
                    result: None,
                    model_result: None,
                    execution: None,
                    status: None,
                    duration_ms: None,
                    truncated: false,
                    total_bytes: None,
                    provider_round: 0,
                    position: 0,
                    parent_call_id: None,
                    display_summary: None,
                })
                .await
                .unwrap();
            let model_result = swage_core::compact_tool_result_for_model_with_reference(
                result,
                false,
                tool_result_reference(&turn.id.to_string(), "same", Some(call.id)),
            );
            storage
                .update_tool_call_result(
                    call.id,
                    result,
                    &model_result,
                    "success",
                    1,
                    false,
                    None,
                    None,
                    None,
                )
                .await
                .unwrap();
        }
        let reply = storage
            .create_message(NewMessage {
                thread_id: parent.id,
                attachments: vec![],
                turn_id: Some(turn.id),
                role: Role::Assistant,
                origin: crate::model::MessageOrigin::Assistant,
                delivered: false,
                content: "done".into(),
                position: 0,
                agent_id: parent.agent_id.clone(),
            })
            .await
            .unwrap();
        storage.update_response(turn.id, "done").await.unwrap();
        storage
            .update_turn_state(turn.id, TurnState::Completed)
            .await
            .unwrap();

        let mut thread_id = parent.id;
        let mut anchor = reply.id;
        for generation in 1..=2 {
            let branch = storage
                .create_branch(thread_id, anchor, false)
                .await
                .unwrap();
            let copied = storage
                .list_turns_by_thread(branch.child_thread_id)
                .await
                .unwrap()
                .pop()
                .unwrap();
            let calls = storage.list_tool_calls_by_turn(copied.id).await.unwrap();
            assert_eq!(calls.len(), 2);
            for call in &calls {
                let envelope: swage_core::CompactToolReplay =
                    serde_json::from_str(call.model_result.as_deref().unwrap()).unwrap();
                let reference =
                    swage_core::parse_tool_result_reference(&envelope.full_result_ref.unwrap())
                        .unwrap();
                assert_eq!(reference.turn_id, copied.id, "generation {generation}");
                assert_eq!(
                    reference.record_id,
                    Some(call.id),
                    "generation {generation}"
                );
            }
            thread_id = branch.child_thread_id;
            anchor = storage
                .list_messages_by_thread(thread_id)
                .await
                .unwrap()
                .into_iter()
                .find(|message| message.position == reply.position)
                .unwrap()
                .id;
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_branch_of_a_delegated_turn_is_no_child_of_its_parent() {
        let (storage, topic_id, session_id) = make_session().await;
        let parent_thread = ThreadStore::create(&storage, new_thread(session_id))
            .await
            .unwrap();
        // A delegated child runs in a conversation of its own.
        let child_session = storage
            .create_session(crate::fixtures::new_session(topic_id))
            .await
            .unwrap();
        let child_thread = ThreadStore::create(&storage, new_thread(child_session.id))
            .await
            .unwrap();
        let parent_turn = storage
            .create_turn(NewTurn {
                thread_id: parent_thread.id,
                agent_id: parent_thread.agent_id.clone(),
                state: TurnState::Delegating,
                user_input: Some("delegate".into()),
                parent_turn_id: None,
            })
            .await
            .unwrap();
        let child_turn = storage
            .create_turn(NewTurn {
                thread_id: child_thread.id,
                agent_id: child_thread.agent_id.clone(),
                state: TurnState::Processing,
                user_input: Some("brief".into()),
                parent_turn_id: Some(parent_turn.id),
            })
            .await
            .unwrap();
        let reply = storage
            .create_message(NewMessage {
                thread_id: child_thread.id,
                attachments: vec![],
                turn_id: Some(child_turn.id),
                role: Role::Assistant,
                origin: crate::model::MessageOrigin::Assistant,
                delivered: false,
                content: "done".into(),
                position: 0,
                agent_id: child_thread.agent_id.clone(),
            })
            .await
            .unwrap();
        storage
            .update_response(child_turn.id, "done")
            .await
            .unwrap();
        storage
            .update_turn_state(child_turn.id, TurnState::Completed)
            .await
            .unwrap();

        let branch = storage
            .create_branch(child_thread.id, reply.id, false)
            .await
            .unwrap();
        let copied = storage
            .list_turns_by_thread(branch.child_thread_id)
            .await
            .unwrap()
            .pop()
            .unwrap();
        assert_eq!(copied.state, TurnState::Completed);
        assert_eq!(copied.parent_turn_id, None);
        let children = storage.list_child_turns(parent_turn.id).await.unwrap();
        assert_eq!(
            children.iter().map(|turn| turn.id).collect::<Vec<_>>(),
            [child_turn.id]
        );
    }
    #[tokio::test(flavor = "multi_thread")]
    async fn a_branch_at_a_request_keeps_compaction_without_the_turn_outcome() {
        let (storage, _, session_id) = make_session().await;
        let parent = ThreadStore::create(&storage, new_thread(session_id))
            .await
            .unwrap();
        let turn = storage
            .create_turn(NewTurn {
                thread_id: parent.id,
                agent_id: "agent-1".into(),
                state: TurnState::Processing,
                user_input: Some("ask".into()),
                parent_turn_id: None,
            })
            .await
            .unwrap();
        let request = storage
            .create_message(NewMessage {
                turn_id: Some(turn.id),
                agent_id: "agent-1".into(),
                ..crate::fixtures::new_message(parent.id, Role::User, "ask", 0)
            })
            .await
            .unwrap();
        storage
            .create_message(NewMessage {
                turn_id: Some(turn.id),
                agent_id: "agent-1".into(),
                ..crate::fixtures::new_message(parent.id, Role::Assistant, "answer", 1)
            })
            .await
            .unwrap();
        crate::store::ContextSnapshotStore::store_snapshot(
            &storage,
            turn.id,
            &serde_json::json!({
                "loaded_skills": ["notes"],
                "compaction_applied": [{ "element": "history", "messages_removed": 3 }]
            })
            .to_string(),
        )
        .await
        .unwrap();

        storage.update_response(turn.id, "answer").await.unwrap();
        storage.update_tokens(turn.id, 8, 4).await.unwrap();
        storage
            .update_cost(turn.id, crate::model::TurnCost::whole(50))
            .await
            .unwrap();
        storage
            .update_structured_output(turn.id, &serde_json::json!({"answer": true}))
            .await
            .unwrap();
        storage
            .record_turn_failure_message(turn.id, "the provider's stream broke")
            .await
            .unwrap();
        storage
            .update_turn_state(turn.id, TurnState::Failed)
            .await
            .unwrap();

        let branch = storage
            .create_branch(parent.id, request.id, false)
            .await
            .unwrap();
        let messages = storage
            .list_messages_by_thread(branch.child_thread_id)
            .await
            .unwrap();
        let [message] = messages.as_slice() else {
            panic!("the branch should hold only the request");
        };
        assert_eq!(message.content, "ask");
        let copied = storage
            .get_turn(message.turn_id.unwrap())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(copied.state, TurnState::BranchPrefix);
        assert_eq!(copied.user_input.as_deref(), Some("ask"));
        let skills =
            crate::store::ContextSnapshotStore::loaded_skills(&storage, &[turn.id, copied.id])
                .await
                .unwrap();
        assert_eq!(skills[&turn.id], ["notes"]);
        assert!(!skills.contains_key(&copied.id));
        assert!(copied.assistant_response.is_none());
        assert!(copied.failure_message.is_none());
        assert!(copied.completed_at.is_none());
        assert!(copied.input_tokens.is_none());
        assert!(copied.output_tokens.is_none());
        assert!(copied.cost_microcents.is_none());
        assert!(copied.structured_output.is_none());

        let position = storage
            .conversation_position(branch.child_thread_id, None, None)
            .await
            .unwrap();
        assert_eq!(position.prior_assistant_replies, 0);
        assert_eq!(position.prior_compacted_turns, 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_branch_at_an_early_reply_keeps_only_the_work_through_that_reply() {
        use crate::store::ProviderRoundStore;

        let (storage, _, session_id) = make_session().await;
        let parent = ThreadStore::create(&storage, new_thread(session_id))
            .await
            .unwrap();
        let turn = storage
            .create_turn(NewTurn {
                thread_id: parent.id,
                agent_id: parent.agent_id.clone(),
                state: TurnState::Processing,
                user_input: Some("ask".into()),
                parent_turn_id: None,
            })
            .await
            .unwrap();
        let call = |round, id: &str, result: Option<&str>| NewToolCall {
            execution: None,
            turn_id: turn.id,
            agent_id: parent.agent_id.clone(),
            call_id: id.into(),
            tool: "lookup".into(),
            arguments: "{}".into(),
            result: result.map(str::to_owned),
            model_result: result.map(|text| compact_tool_result_for_model(text, false)),
            status: result.map(|_| "success".into()),
            duration_ms: result.map(|_| 1),
            truncated: false,
            total_bytes: None,
            provider_round: round,
            position: 0,
            parent_call_id: None,
            display_summary: None,
        };
        let reply = |position, text: &str| NewMessage {
            turn_id: Some(turn.id),
            agent_id: parent.agent_id.clone(),
            ..crate::fixtures::new_message(parent.id, Role::Assistant, text, position)
        };
        let reasoning = swage_core::NativeReasoning {
            format: swage_core::NativeReasoningFormat::AnthropicMessages,
            provider: "house".into(),
            model: "claude-test".into(),
            item: serde_json::json!({"type": "thinking", "thinking": "", "signature": "sig"}),
        };

        storage
            .create_tool_call(call(0, "earlier", Some("found")))
            .await
            .unwrap();
        storage
            .record_provider_round_reply(
                turn.id,
                0,
                "early round".into(),
                Some("early round".into()),
                Vec::new(),
                vec![reasoning.clone()],
            )
            .await
            .unwrap();
        storage
            .append_step_failure_notice(turn.id, "earlier notice")
            .await
            .unwrap();
        let pending = storage
            .create_tool_call(call(1, "straddles", None))
            .await
            .unwrap();
        let early = storage
            .create_message(reply(0, "first reply"))
            .await
            .unwrap();
        let live = storage
            .create_branch(parent.id, early.id, false)
            .await
            .unwrap();
        storage
            .update_tool_call_result(
                pending.id,
                "late result",
                "late model result",
                "success",
                10,
                false,
                None,
                None,
                None,
            )
            .await
            .unwrap();
        storage
            .create_tool_call(call(2, "later", Some("late call")))
            .await
            .unwrap();
        storage
            .record_provider_round_reply(
                turn.id,
                2,
                "late round".into(),
                Some("late round".into()),
                Vec::new(),
                vec![reasoning],
            )
            .await
            .unwrap();
        storage
            .append_step_failure_notice(turn.id, "later notice")
            .await
            .unwrap();
        let late = storage
            .create_message(reply(1, "final reply"))
            .await
            .unwrap();
        storage
            .update_response(turn.id, &late.content)
            .await
            .unwrap();
        storage.update_tokens(turn.id, 8, 4).await.unwrap();
        storage
            .update_cost(turn.id, crate::model::TurnCost::whole(50))
            .await
            .unwrap();
        storage
            .record_turn_failure_message(turn.id, "later failure")
            .await
            .unwrap();
        storage
            .update_turn_state(turn.id, TurnState::Failed)
            .await
            .unwrap();

        let prefix = storage
            .create_branch(parent.id, early.id, false)
            .await
            .unwrap();
        let full = storage
            .create_branch(parent.id, late.id, false)
            .await
            .unwrap();
        let exclusive = storage
            .create_branch(parent.id, late.id, true)
            .await
            .unwrap();
        // An exclusive cut right before the final message keeps everything
        // already done, even though there is still no completed outcome.
        let exclusive_turn = &storage
            .list_turns_by_thread(exclusive.child_thread_id)
            .await
            .unwrap()[0];
        assert_eq!(exclusive_turn.state, TurnState::BranchPrefix);
        assert_eq!(
            storage
                .list_tool_calls_by_turn(exclusive_turn.id)
                .await
                .unwrap()
                .len(),
            3
        );

        let full_turn = &storage
            .list_turns_by_thread(full.child_thread_id)
            .await
            .unwrap()[0];
        assert_eq!(full_turn.state, TurnState::Failed);
        assert_eq!(full_turn.failure_message.as_deref(), Some("later failure"));
        assert_eq!(full_turn.cost_microcents, Some(50));

        let messages = storage
            .list_messages_by_thread(prefix.child_thread_id)
            .await
            .unwrap();
        let [first] = messages.as_slice() else {
            panic!("expected the first reply alone")
        };
        assert_eq!(first.content, "first reply");
        let nested = storage
            .create_branch(prefix.child_thread_id, first.id, false)
            .await
            .unwrap();
        for branch in [prefix, nested, live] {
            let copied = &storage
                .list_turns_by_thread(branch.child_thread_id)
                .await
                .unwrap()[0];
            assert_eq!(copied.branch_source_turn_id, Some(turn.id));
            assert_eq!(copied.state, TurnState::BranchPrefix);
            assert_eq!(copied.assistant_response.as_deref(), Some("first reply"));
            assert_eq!(copied.step_failure_notices, ["earlier notice"]);
            assert!(copied.failure_message.is_none());
            assert!(copied.completed_at.is_none());
            assert!(copied.input_tokens.is_none());
            assert!(copied.output_tokens.is_none());
            assert!(copied.cost_microcents.is_none());
            let calls = storage.list_tool_calls_by_turn(copied.id).await.unwrap();
            let [earlier, straddles] = calls.as_slice() else {
                panic!("expected two calls at the cut")
            };
            assert_eq!(earlier.call_id, "earlier");
            assert_eq!(earlier.result.as_deref(), Some("found"));
            assert_eq!(straddles.call_id, "straddles");
            assert!(straddles.result.is_none());
            assert!(straddles.model_result.is_none());
            assert!(straddles.status.is_none());
            let texts = storage.list_provider_round_text(copied.id).await.unwrap();
            assert_eq!(
                texts
                    .iter()
                    .map(|text| text.text.as_str())
                    .collect::<Vec<_>>(),
                ["early round"]
            );
            let reasoning = storage
                .list_provider_round_reasoning(copied.id)
                .await
                .unwrap();
            assert_eq!(
                reasoning.iter().map(|row| row.round).collect::<Vec<_>>(),
                [0]
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn create_branch_copies_turns_and_compact_tool_replay() {
        let (storage, _, session_id) = make_session().await;
        let parent = ThreadStore::create(&storage, new_thread(session_id))
            .await
            .unwrap();
        let parent_turn = storage
            .create_turn(NewTurn {
                thread_id: parent.id,
                agent_id: "agent-1".into(),
                state: TurnState::Completed,
                user_input: Some("use a tool".into()),
                parent_turn_id: None,
            })
            .await
            .unwrap();
        storage
            .create_message(NewMessage {
                turn_id: Some(parent_turn.id),
                agent_id: "agent-1".into(),
                ..crate::fixtures::new_message(parent.id, Role::User, "use a tool", 0)
            })
            .await
            .unwrap();
        let recorded_call = storage
            .create_tool_call(NewToolCall {
                execution: None,
                turn_id: parent_turn.id,
                agent_id: "agent-1".into(),
                call_id: "call_1".into(),
                tool: "shell".into(),
                arguments: r#"{"cmd":"pwd"}"#.into(),
                result: Some("workspace".into()),
                model_result: Some(compact_tool_result_for_model("workspace", false)),
                status: Some("success".into()),
                duration_ms: Some(12),
                truncated: false,
                total_bytes: Some(9),
                provider_round: 2,
                position: 0,
                parent_call_id: None,
                display_summary: None,
            })
            .await
            .unwrap();

        let admitted = swage_protocol::client::conversation::ToolInvocation {
            tool: "shell".into(),
            arguments: serde_json::json!({"cmd": "pwd -P"}),
        };
        storage
            .update_tool_call_result(
                recorded_call.id,
                "workspace",
                recorded_call.model_result.as_deref().unwrap(),
                "success",
                12,
                false,
                Some(9),
                Some(swage_protocol::client::conversation::ToolExecution::succeeded()),
                Some(admitted.clone()),
            )
            .await
            .unwrap();

        let reasoning = swage_core::NativeReasoning {
            format: swage_core::NativeReasoningFormat::AnthropicMessages,
            provider: "house".into(),
            model: "claude-test".into(),
            item: serde_json::json!({"type": "thinking", "thinking": "", "signature": "sig"}),
        };
        crate::store::ProviderRoundStore::record_provider_round_reply(
            &storage,
            parent_turn.id,
            2,
            "Looking.".into(),
            Some("".into()),
            Vec::new(),
            vec![reasoning.clone()],
        )
        .await
        .unwrap();

        crate::store::ContextSnapshotStore::store_snapshot(
            &storage,
            parent_turn.id,
            r#"{"loaded_skills":["research","notes"]}"#,
        )
        .await
        .unwrap();

        let assistant_message = storage
            .create_message(NewMessage {
                turn_id: Some(parent_turn.id),
                agent_id: "agent-1".into(),
                ..crate::fixtures::new_message(parent.id, Role::Assistant, "done", 1)
            })
            .await
            .unwrap();

        let branch = storage
            .create_branch(parent.id, assistant_message.id, false)
            .await
            .unwrap();
        let child_turns = storage
            .list_turns_by_thread(branch.child_thread_id)
            .await
            .unwrap();
        assert_eq!(child_turns.len(), 1);
        assert_ne!(child_turns[0].id, parent_turn.id);
        assert_eq!(child_turns[0].user_input.as_deref(), Some("use a tool"));
        let skills =
            crate::store::ContextSnapshotStore::loaded_skills(&storage, &[child_turns[0].id])
                .await
                .unwrap();
        assert_eq!(skills[&child_turns[0].id], ["research", "notes"]);
        let child_reasoning = crate::store::ProviderRoundStore::list_provider_round_reasoning(
            &storage,
            child_turns[0].id,
        )
        .await
        .unwrap();
        assert_eq!(
            child_reasoning
                .iter()
                .map(|kept| (kept.round, &kept.reasoning))
                .collect::<Vec<_>>(),
            [(2, &reasoning)],
            "the branch sends the model the reasoning its source turn returned"
        );
        let child_text =
            crate::store::ProviderRoundStore::list_provider_round_text(&storage, child_turns[0].id)
                .await
                .unwrap();
        assert_eq!(
            child_text
                .iter()
                .map(|kept| (kept.round, kept.text.as_str(), kept.emitted_text.as_deref()))
                .collect::<Vec<_>>(),
            [(2, "Looking.", Some(""))],
            "the branch keeps the text and emitted_text that round's reasoning came with"
        );

        let child_messages = storage
            .list_messages_by_thread(branch.child_thread_id)
            .await
            .unwrap();
        assert_eq!(child_messages.len(), 2);
        assert_eq!(child_messages[0].turn_id, Some(child_turns[0].id));
        assert_eq!(child_messages[1].turn_id, Some(child_turns[0].id));

        let child_tool_calls = storage
            .list_tool_calls_by_turn(child_turns[0].id)
            .await
            .unwrap();
        assert_eq!(child_tool_calls.len(), 1);
        let expected_model_result = compact_tool_result_for_model_with_reference(
            "workspace",
            false,
            tool_result_reference(
                &child_turns[0].id.to_string(),
                "call_1",
                Some(child_tool_calls[0].id),
            ),
        );
        assert_eq!(child_tool_calls[0].call_id, "call_1");
        assert_eq!(child_tool_calls[0].arguments, r#"{"cmd":"pwd"}"#);
        assert_eq!(child_tool_calls[0].admitted_as.as_ref(), Some(&admitted));
        assert_eq!(
            child_tool_calls[0].model_result.as_deref(),
            Some(expected_model_result.as_str())
        );
        assert_eq!(child_tool_calls[0].provider_round, 2);
    }

    /// A branch copies its ancestor's settled tool calls; the copies are not
    /// calls that ran again, so the audit record gains no tool_call event.
    #[tokio::test(flavor = "multi_thread")]
    async fn branching_records_no_tool_call_event_for_copied_calls() {
        let (storage, _, session_id) = make_session().await;
        let parent = ThreadStore::create(&storage, new_thread(session_id))
            .await
            .unwrap();
        let turn = storage
            .create_turn(NewTurn {
                thread_id: parent.id,
                agent_id: "agent-1".into(),
                state: TurnState::Processing,
                user_input: Some("use a tool".into()),
                parent_turn_id: None,
            })
            .await
            .unwrap();
        storage
            .create_tool_call(NewToolCall {
                execution: None,
                turn_id: turn.id,
                agent_id: "agent-1".into(),
                call_id: "call_1".into(),
                tool: "shell".into(),
                arguments: r#"{"cmd":"pwd"}"#.into(),
                result: Some("workspace".into()),
                model_result: Some(compact_tool_result_for_model("workspace", false)),
                status: Some("success".into()),
                duration_ms: Some(12),
                truncated: false,
                total_bytes: Some(9),
                provider_round: 1,
                position: 0,
                parent_call_id: None,
                display_summary: None,
            })
            .await
            .unwrap();
        storage
            .update_turn_state(turn.id, TurnState::Completed)
            .await
            .unwrap();
        for (position, (role, origin)) in [
            (Role::User, crate::model::MessageOrigin::User),
            (Role::Assistant, crate::model::MessageOrigin::Assistant),
        ]
        .into_iter()
        .enumerate()
        {
            storage
                .create_message(NewMessage {
                    turn_id: Some(turn.id),
                    origin,
                    agent_id: "agent-1".into(),
                    ..crate::fixtures::new_message(parent.id, role, "text", position as i32)
                })
                .await
                .unwrap();
        }
        let tool_call_events = || async {
            crate::AuditStore::list_audit_events_filtered(
                &storage,
                crate::AuditEventFilter {
                    event_kind: Some("tool_call".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap()
            .len()
        };
        assert_eq!(tool_call_events().await, 1, "the call that ran");

        let assistant = storage
            .list_messages_by_thread(parent.id)
            .await
            .unwrap()
            .into_iter()
            .find(|message| message.role == Role::Assistant)
            .unwrap();
        let branch = storage
            .create_branch(parent.id, assistant.id, false)
            .await
            .unwrap();
        let child_turn = &storage
            .list_turns_by_thread(branch.child_thread_id)
            .await
            .unwrap()[0];
        assert_eq!(
            storage
                .list_tool_calls_by_turn(child_turn.id)
                .await
                .unwrap()
                .len(),
            1,
            "the branch carries the call"
        );
        assert_eq!(tool_call_events().await, 1, "and records it no second time");
    }

    /// A branch keeps a replay the raw result cannot rebuild: the approval
    /// account before the envelope and the flag that frames a delivered
    /// result for the model.
    #[tokio::test(flavor = "multi_thread")]
    async fn create_branch_keeps_an_approved_delivered_replay() {
        let (storage, _, session_id) = make_session().await;
        let parent = ThreadStore::create(&storage, new_thread(session_id))
            .await
            .unwrap();
        let parent_turn = storage
            .create_turn(NewTurn {
                thread_id: parent.id,
                agent_id: "agent-1".into(),
                state: TurnState::Completed,
                user_input: Some("delegate".into()),
                parent_turn_id: None,
            })
            .await
            .unwrap();
        let account = "The user approved this call once.";
        storage
            .create_tool_call(NewToolCall {
                execution: None,
                turn_id: parent_turn.id,
                agent_id: "agent-1".into(),
                call_id: "call_1".into(),
                tool: "delegate".into(),
                arguments: "{}".into(),
                result: Some("the child's answer".into()),
                model_result: Some(format!(
                    "{account}\n{}",
                    swage_core::compact_delivered_tool_result_for_model(
                        "the child's answer",
                        false,
                        Some(tool_result_reference(
                            &parent_turn.id.to_string(),
                            "call_1",
                            None
                        )),
                    )
                )),
                status: Some("success".into()),
                duration_ms: Some(1),
                truncated: false,
                total_bytes: None,
                provider_round: 0,
                position: 0,
                parent_call_id: None,
                display_summary: None,
            })
            .await
            .unwrap();

        let assistant_message = storage
            .create_message(NewMessage {
                turn_id: Some(parent_turn.id),
                agent_id: "agent-1".into(),
                ..crate::fixtures::new_message(parent.id, Role::Assistant, "done", 0)
            })
            .await
            .unwrap();

        let branch = storage
            .create_branch(parent.id, assistant_message.id, false)
            .await
            .unwrap();
        let child_turn = storage
            .list_turns_by_thread(branch.child_thread_id)
            .await
            .unwrap()
            .remove(0);
        let copied_call = storage
            .list_tool_calls_by_turn(child_turn.id)
            .await
            .unwrap()
            .remove(0);
        let copied = copied_call.model_result.clone().expect("copied replay");
        let (copied_account, envelope) = copied.rsplit_once('\n').expect("account kept");
        assert_eq!(copied_account, account);
        let replay: swage_core::CompactToolReplay = serde_json::from_str(envelope).unwrap();
        assert!(replay.delivered, "the delivered flag survives the branch");
        assert_eq!(
            replay.full_result_ref,
            Some(tool_result_reference(
                &child_turn.id.to_string(),
                "call_1",
                Some(copied_call.id)
            ))
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn step_failure_notices_follow_the_reply_they_were_raised_on() {
        let (storage, _, session_id) = make_session().await;
        let parent = ThreadStore::create(&storage, new_thread(session_id))
            .await
            .unwrap();
        let turn = storage
            .create_turn(NewTurn {
                thread_id: parent.id,
                agent_id: "agent-1".into(),
                state: TurnState::Completed,
                user_input: Some("ask".into()),
                parent_turn_id: None,
            })
            .await
            .unwrap();
        storage
            .append_step_failure_notice(turn.id, "the lookup step failed")
            .await
            .unwrap();
        let mut ids = Vec::new();
        for (position, role, origin, content) in [
            (0, Role::User, crate::model::MessageOrigin::User, "ask"),
            (
                1,
                Role::Assistant,
                crate::model::MessageOrigin::Assistant,
                "answer",
            ),
        ] {
            let message = storage
                .create_message(NewMessage {
                    turn_id: Some(turn.id),
                    origin,
                    agent_id: "agent-1".into(),
                    ..crate::fixtures::new_message(parent.id, role, content, position)
                })
                .await
                .unwrap();
            ids.push(message.id);
        }

        let notices_on_branch_from = async |message_id| {
            let branch = storage
                .create_branch(parent.id, message_id, false)
                .await
                .unwrap();
            let child_turns = storage
                .list_turns_by_thread(branch.child_thread_id)
                .await
                .unwrap();
            child_turns[0].step_failure_notices.clone()
        };
        assert!(notices_on_branch_from(ids[0]).await.is_empty());
        assert_eq!(
            notices_on_branch_from(ids[1]).await,
            vec!["the lookup step failed".to_owned()]
        );

        // A turn that settles without a reply keeps its notices only on a
        // branch from a message after its ending: a branch from its own
        // request, or from a later message written while it still ran,
        // leaves them behind. The anchors and the ending carry explicit
        // times so the order does not rest on the clock.
        let unanswered = storage
            .create_turn(NewTurn {
                thread_id: parent.id,
                agent_id: "agent-1".into(),
                state: TurnState::Processing,
                user_input: Some("ask again".into()),
                parent_turn_id: None,
            })
            .await
            .unwrap();
        storage
            .append_step_failure_notice(unanswered.id, "the check step failed")
            .await
            .unwrap();
        storage
            .update_turn_state(unanswered.id, TurnState::Failed)
            .await
            .unwrap();
        let mut later = Vec::new();
        for (position, turn_id, content, stamp) in [
            (2, unanswered.id, "ask again", "2026-12-01T10:00:00+00:00"),
            (3, turn.id, "while it runs", "2026-12-01T10:01:00+00:00"),
            (4, turn.id, "and once more", "2026-12-01T10:03:00+00:00"),
        ] {
            let message = storage
                .create_message(NewMessage {
                    turn_id: Some(turn_id),
                    agent_id: "agent-1".into(),
                    ..crate::fixtures::new_message(parent.id, Role::User, content, position)
                })
                .await
                .unwrap();
            let id = message.id.to_string();
            storage
                .with_conn(move |conn| {
                    conn.execute(
                        "UPDATE messages SET created_at = ?1 WHERE id = ?2",
                        params![stamp, id],
                    )
                })
                .await
                .unwrap();
            later.push(message.id);
        }
        let unanswered_id = unanswered.id.to_string();
        storage
            .with_conn(move |conn| {
                conn.execute(
                    "UPDATE turns SET completed_at = '2026-12-01T10:02:00+00:00',
                        step_failure_notices = json_set(step_failure_notices, '$[0].recorded_at',
                                                       '2026-12-01T10:01:30+00:00')
                     WHERE id = ?1",
                    params![unanswered_id],
                )
            })
            .await
            .unwrap();
        let unanswered_notices_on_branch_from = async |message_id| {
            let branch = storage
                .create_branch(parent.id, message_id, false)
                .await
                .unwrap();
            storage
                .list_turns_by_thread(branch.child_thread_id)
                .await
                .unwrap()
                .into_iter()
                .find(|copy| copy.user_input.as_deref() == Some("ask again"))
                .map(|copy| copy.step_failure_notices)
        };
        assert_eq!(
            unanswered_notices_on_branch_from(later[0]).await,
            Some(Vec::new())
        );
        assert_eq!(
            unanswered_notices_on_branch_from(later[1]).await,
            Some(Vec::new())
        );
        assert_eq!(
            unanswered_notices_on_branch_from(later[2]).await,
            Some(vec!["the check step failed".to_owned()])
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn create_branch_from_user_message_does_not_copy_future_tool_replay() {
        let (storage, _, session_id) = make_session().await;
        let parent = ThreadStore::create(&storage, new_thread(session_id))
            .await
            .unwrap();
        let parent_turn = storage
            .create_turn(NewTurn {
                thread_id: parent.id,
                agent_id: "agent-1".into(),
                state: TurnState::Completed,
                user_input: Some("use a tool".into()),
                parent_turn_id: None,
            })
            .await
            .unwrap();
        let user_message = storage
            .create_message(NewMessage {
                turn_id: Some(parent_turn.id),
                agent_id: "agent-1".into(),
                ..crate::fixtures::new_message(parent.id, Role::User, "use a tool", 0)
            })
            .await
            .unwrap();
        storage
            .create_message(NewMessage {
                turn_id: Some(parent_turn.id),
                agent_id: "agent-1".into(),
                ..crate::fixtures::new_message(parent.id, Role::Assistant, "done", 1)
            })
            .await
            .unwrap();
        storage
            .create_tool_call(NewToolCall {
                execution: None,
                turn_id: parent_turn.id,
                agent_id: "agent-1".into(),
                call_id: "call_future".into(),
                tool: "shell".into(),
                arguments: r#"{"cmd":"pwd"}"#.into(),
                result: Some("workspace".into()),
                model_result: Some(compact_tool_result_for_model("workspace", false)),
                status: Some("success".into()),
                duration_ms: Some(12),
                truncated: false,
                total_bytes: Some(9),
                provider_round: 1,
                position: 0,
                parent_call_id: None,
                display_summary: None,
            })
            .await
            .unwrap();

        let branch = storage
            .create_branch(parent.id, user_message.id, false)
            .await
            .unwrap();
        let child_turns = storage
            .list_turns_by_thread(branch.child_thread_id)
            .await
            .unwrap();
        assert_eq!(child_turns.len(), 1);

        let child_messages = storage
            .list_messages_by_thread(branch.child_thread_id)
            .await
            .unwrap();
        assert_eq!(child_messages.len(), 1);
        assert_eq!(child_messages[0].turn_id, Some(child_turns[0].id));

        let child_tool_calls = storage
            .list_tool_calls_by_turn(child_turns[0].id)
            .await
            .unwrap();
        assert!(
            child_tool_calls.is_empty(),
            "branching before the assistant response must not copy future tool replay"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn list_branches_by_session_returns_session_branches_only() {
        let (storage, _, session_id) = make_session().await;
        let parent_a = ThreadStore::create(&storage, new_thread(session_id))
            .await
            .unwrap();
        let parent_b = ThreadStore::create(&storage, new_thread(session_id))
            .await
            .unwrap();

        let msg_a = storage
            .create_message(NewMessage {
                agent_id: "agent-1".into(),
                ..crate::fixtures::new_message(parent_a.id, Role::User, "a", 0)
            })
            .await
            .unwrap();
        let msg_b = storage
            .create_message(NewMessage {
                agent_id: "agent-1".into(),
                ..crate::fixtures::new_message(parent_b.id, Role::User, "b", 0)
            })
            .await
            .unwrap();

        let branch_a = storage
            .create_branch(parent_a.id, msg_a.id, false)
            .await
            .unwrap();
        let branch_b = storage
            .create_branch(parent_b.id, msg_b.id, false)
            .await
            .unwrap();

        let branches = storage.list_branches_by_session(session_id).await.unwrap();
        assert_eq!(branches.len(), 2);
        assert!(
            branches
                .iter()
                .any(|branch| branch.child_thread_id == branch_a.child_thread_id)
        );
        assert!(
            branches
                .iter()
                .any(|branch| branch.child_thread_id == branch_b.child_thread_id)
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_threads_latest_activity_is_its_making_a_message_or_a_turn() {
        let (storage, topic_id, session_id) = make_session().await;
        let root = ThreadStore::create(&storage, new_thread(session_id))
            .await
            .unwrap();
        let said = storage
            .create_message(NewMessage {
                agent_id: "agent-1".into(),
                ..crate::fixtures::new_message(root.id, Role::User, "hello", 0)
            })
            .await
            .unwrap();
        let branch = storage
            .create_branch(root.id, said.id, false)
            .await
            .unwrap()
            .child_thread_id;
        let elsewhere = storage
            .create_session(NewSession {
                agent_id: "agent-1".into(),
                ..crate::fixtures::new_session(topic_id)
            })
            .await
            .unwrap();
        ThreadStore::create(&storage, new_thread(elsewhere.id))
            .await
            .unwrap();

        // The times are set by hand, an hour apart: the root made, its
        // message said, then the branch made with its copy of the message.
        let hour = |n: i64| DateTime::UNIX_EPOCH + chrono::Duration::hours(n);
        let storage = &storage;
        let set = |sql: &'static str, id: Uuid, at: DateTime<Utc>| async move {
            storage
                .with_conn(move |conn| conn.execute(sql, params![id.to_string(), at.to_rfc3339()]))
                .await
                .unwrap();
        };
        set(
            "UPDATE threads SET created_at = ?2 WHERE id = ?1",
            root.id,
            hour(1),
        )
        .await;
        set(
            "UPDATE messages SET created_at = ?2 WHERE thread_id = ?1",
            root.id,
            hour(2),
        )
        .await;
        set(
            "UPDATE messages SET created_at = ?2 WHERE thread_id = ?1",
            branch,
            hour(2),
        )
        .await;
        set(
            "UPDATE threads SET created_at = ?2 WHERE id = ?1",
            branch,
            hour(3),
        )
        .await;

        // In no promised order, so read by thread.
        let latest = || async {
            storage
                .latest_activity_by_session(session_id)
                .await
                .unwrap()
                .into_iter()
                .collect::<HashMap<_, _>>()
        };
        // A message counts on the thread it was said on, and a branch's
        // copy of it does not outlast the branch's own making. Another
        // session's thread is none of this one's.
        assert_eq!(
            latest().await,
            HashMap::from([(root.id, hour(2)), (branch, hour(3))])
        );

        // A turn counts from its start, and again when it ends.
        set(
            "INSERT INTO turns (id, thread_id, agent_id, state, created_at)
             VALUES (lower(hex(randomblob(16))), ?1, 'agent-1', 'pending', ?2)",
            root.id,
            hour(4),
        )
        .await;
        assert_eq!(
            latest().await,
            HashMap::from([(root.id, hour(4)), (branch, hour(3))])
        );
        set(
            "UPDATE turns SET completed_at = ?2 WHERE thread_id = ?1",
            root.id,
            hour(5),
        )
        .await;
        assert_eq!(
            latest().await,
            HashMap::from([(root.id, hour(5)), (branch, hour(3))])
        );
    }

    // --- Cascade delete ---

    #[tokio::test(flavor = "multi_thread")]
    async fn cascade_delete_removes_turns() {
        let (storage, _, session_id) = make_session().await;
        let thread = ThreadStore::create(&storage, new_thread(session_id))
            .await
            .unwrap();
        let now = Utc::now().to_rfc3339();

        // Insert a turn directly using the new schema (TurnStore not yet updated).
        storage
            .with_conn(|conn| {
                conn.execute(
                    "INSERT INTO turns (id, thread_id, agent_id, state, created_at)
                     VALUES (?1, ?2, 'agent-1', 'pending', ?3)",
                    rusqlite::params![Uuid::new_v4().to_string(), thread.id.to_string(), &now],
                )
            })
            .await
            .unwrap();

        ThreadStore::delete(&storage, thread.id).await.unwrap();

        let turn_count: i64 = storage
            .with_conn(|conn| conn.query_row("SELECT COUNT(*) FROM turns", [], |r| r.get(0)))
            .await
            .unwrap();
        assert_eq!(
            turn_count, 0,
            "turns should be cascade-deleted when thread is deleted"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn cascade_delete_removes_messages() {
        let (storage, _, session_id) = make_session().await;
        let thread = ThreadStore::create(&storage, new_thread(session_id))
            .await
            .unwrap();
        let now = Utc::now().to_rfc3339();

        // Insert a message directly using the new schema (MessageStore not yet updated).
        storage
            .with_conn(|conn| {
                conn.execute(
                    "INSERT INTO messages (id, thread_id, role, origin, content, position, agent_id, created_at)
                     VALUES (?1, ?2, 'user', 'user', 'hello', 0, 'agent-1', ?3)",
                    rusqlite::params![Uuid::new_v4().to_string(), thread.id.to_string(), &now],
                )
            })
            .await
            .unwrap();

        ThreadStore::delete(&storage, thread.id).await.unwrap();

        let msg_count: i64 = storage
            .with_conn(|conn| conn.query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0)))
            .await
            .unwrap();
        assert_eq!(
            msg_count, 0,
            "messages should be cascade-deleted when thread is deleted"
        );
    }
}
