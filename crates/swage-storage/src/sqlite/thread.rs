use async_trait::async_trait;
use chrono::{DateTime, Utc};
use rusqlite::{OptionalExtension, params};
use std::collections::HashMap;
use uuid::Uuid;

use swage_core::{CompactToolReplay, StorageError, tool_result_reference};

use crate::model::{InboundAudit, NewThread, Thread, ThreadBranch, ThreadState, TurnState};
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
    branch_input_source_id: Option<String>,
}

/// Queued requests record the batch as joined input and its individual
/// messages in order. A cut through the batch can only keep its prefix.
fn retained_input(
    messages: &[&BranchMessage],
    inbound_audit: Option<&str>,
) -> rusqlite::Result<(Option<String>, Option<String>)> {
    let inputs: Vec<_> = messages
        .iter()
        .filter(|message| message.role == "user" && !message.delivered)
        .collect();
    if inputs.is_empty() {
        return Ok((None, None));
    }
    let canonical_input = inputs
        .iter()
        .map(|message| message.content.as_str())
        .collect::<Vec<_>>()
        .join("\n\n");
    let audit = inbound_audit
        .map(|audit| {
            let mut audit: InboundAudit = serde_json::from_str(audit)?;
            audit.canonical_input.clone_from(&canonical_input);
            // Rewrites are indexed by person-authored input. The aggregate hook
            // names cannot be attributed to a particular retained message.
            audit.submitted_inputs.truncate(
                inputs
                    .iter()
                    .filter(|message| message.origin == "user")
                    .count(),
            );
            audit.modified_by_hooks.clear();
            serde_json::to_string(&audit)
        })
        .transpose()
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
    Ok((Some(canonical_input), audit))
}

/// Copy the replay records whose round had returned by the cut. A missing
/// time bound means the whole turn is in the branch.
fn copy_round_reasoning_for_branch(
    conn: &rusqlite::Connection,
    source_turn_id: &str,
    child_turn_id: &str,
    through: Option<&str>,
) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO provider_round_reasoning (turn_id, round, seq, reasoning_json)
         SELECT ?2, r.round, r.seq, r.reasoning_json
         FROM provider_round_reasoning r
         JOIN provider_round_text t ON t.turn_id = r.turn_id AND t.round = r.round
         WHERE r.turn_id = ?1 AND (?3 IS NULL OR t.recorded_at <= ?3)",
        params![source_turn_id, child_turn_id, through],
    )?;
    conn.execute(
        "INSERT INTO provider_round_text (turn_id, round, text, recorded_at)
         SELECT ?2, round, text, recorded_at FROM provider_round_text
         WHERE turn_id = ?1 AND (?3 IS NULL OR recorded_at <= ?3)",
        params![source_turn_id, child_turn_id, through],
    )?;
    Ok(())
}

fn copy_tool_calls_for_branch(
    conn: &rusqlite::Connection,
    source_turn_id: &str,
    child_turn_id: &str,
    through: Option<&str>,
) -> rusqlite::Result<()> {
    let mut stmt = conn.prepare(
        "WITH calls_at_cut AS (
             SELECT *, ?2 IS NULL OR settled_at <= ?2 AS keeps_result
             FROM tool_calls
             WHERE turn_id = ?1 AND (?2 IS NULL OR created_at <= ?2)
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
                CASE WHEN keeps_result THEN settled_at END
         FROM calls_at_cut
         ORDER BY provider_round ASC, position ASC",
    )?;
    let rows = stmt.query_map(params![source_turn_id, through], |row| {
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
    ) in calls
    {
        // Keep the source's model-safe replay and point its envelope at the
        // branch's copy. Calls with only a raw result stay out of model history.
        let model_result = source_model_result.map(|stored| {
            let (account, envelope) = match stored.rsplit_once('\n') {
                Some((account, envelope)) => (Some(account), envelope),
                None => (None, stored.as_str()),
            };
            let Ok(mut replay) = serde_json::from_str::<CompactToolReplay>(envelope) else {
                return stored;
            };
            replay.full_result_ref = Some(tool_result_reference(child_turn_id, &call_id));
            let envelope = replay.to_stable_json();
            match account {
                Some(account) => format!("{account}\n{envelope}"),
                None => envelope,
            }
        });

        conn.execute(
            "INSERT INTO tool_calls
	             (id, turn_id, agent_id, call_id, tool, arguments, result,
	              model_result, status, duration_ms, truncated, total_bytes, provider_round,
	              position, created_at, parent_call_id, display_summary, execution,
                  admitted_tool, admitted_arguments, settled_at)
	             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21)",
            params![
                Uuid::new_v4().to_string(),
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

#[async_trait]
impl ThreadStore for SqliteStorage {
    async fn create(&self, thread: NewThread) -> Result<Thread, StorageError> {
        self.with_conn(|conn| {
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
        })
        .await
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

    async fn get_codex_thread_id(&self, id: Uuid) -> Result<Option<String>, StorageError> {
        self.with_conn(move |conn| {
            conn.query_row(
                "SELECT codex_thread_id FROM threads WHERE id = ?1",
                params![id.to_string()],
                |row| row.get(0),
            )
            .optional()
            .map(|value| value.flatten())
        })
        .await
    }

    async fn set_codex_thread_id(
        &self,
        id: Uuid,
        codex_thread_id: Option<&str>,
    ) -> Result<(), StorageError> {
        if self.get(id).await?.is_none() {
            return Err(StorageError::NotFound {
                entity: "thread".to_string(),
                id: id.to_string(),
            });
        }
        let codex_thread_id = codex_thread_id.map(ToString::to_string);
        self.with_conn(move |conn| {
            conn.execute(
                "UPDATE threads SET codex_thread_id = ?2, updated_at = ?3 WHERE id = ?1",
                params![id.to_string(), codex_thread_id, Utc::now().to_rfc3339()],
            )?;
            Ok(())
        })
        .await
    }

    async fn get_codex_tools_json(&self, id: Uuid) -> Result<Option<String>, StorageError> {
        self.with_conn(move |conn| {
            conn.query_row(
                "SELECT codex_tools_json FROM threads WHERE id = ?1",
                params![id.to_string()],
                |row| row.get(0),
            )
            .optional()
            .map(|value| value.flatten())
        })
        .await
    }

    async fn set_codex_tools_json(
        &self,
        id: Uuid,
        tools_json: Option<&str>,
    ) -> Result<(), StorageError> {
        let tools_json = tools_json.map(ToString::to_string);
        self.with_conn(move |conn| {
            conn.execute(
                "UPDATE threads SET codex_tools_json = ?2, updated_at = ?3 WHERE id = ?1",
                params![id.to_string(), tools_json, Utc::now().to_rfc3339()],
            )?;
            Ok(())
        })
        .await
    }

    async fn delete(&self, id: Uuid) -> Result<bool, StorageError> {
        self.with_conn(|conn| {
            let affected =
                conn.execute("DELETE FROM threads WHERE id = ?1", params![id.to_string()])?;
            Ok(affected > 0)
        })
        .await
    }

    async fn create_branch(
        &self,
        parent_thread_id: Uuid,
        branched_from_message_id: Uuid,
        before: bool,
    ) -> Result<ThreadBranch, StorageError> {
        let parent = self
            .get(parent_thread_id)
            .await?
            .ok_or_else(|| StorageError::NotFound {
                entity: "Thread".into(),
                id: parent_thread_id.to_string(),
            })?;

        self.with_conn(move |conn| {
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

            // Fetch possible ending notices with the prefix. Only copy them
            // if the anchor proves to be an incomplete turn's final reply.
            let mut stmt = tx.prepare(
                "SELECT m.turn_id, m.role, m.content, m.position, m.agent_id, m.tool_call_id,
                        m.tool_name, m.created_at, m.attachments, m.origin, m.delivered,
                        m.transcript_only, m.client_id, COALESCE(m.branch_input_source_id, a.message_id)
                 FROM messages m
                 LEFT JOIN turn_input_accounts a ON a.message_id = m.id AND a.outcome = 'awaiting'
                 WHERE m.thread_id = ?1 AND (
                     m.position <= ?2 OR (m.turn_id = ?3 AND m.origin = 'platform' AND m.delivered)
                 )
                 ORDER BY m.position ASC",
            )?;
            let rows = stmt.query_map(
                params![parent_thread_id.to_string(), last_position, source_turn_id.filter(|_| !before)],
                |row| {
                    Ok(BranchMessage {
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
            let mut turn_id_map: HashMap<String, String> = HashMap::new();
            let mut ending_notice_turn = None;
            for original_turn_id in messages.iter().filter_map(|message| message.turn_id.as_deref()) {
                let Some(retained) = retained_messages.remove(original_turn_id) else {
                    continue;
                };
                let retained_reply = retained.iter().rev().find(|message| message.role == "assistant");

                let anchor_is_reply = !before && retained.last().is_some_and(|message| {
                    message.position == last_position && message.role == "assistant"
                });
                let child_turn_id = Uuid::new_v4().to_string();
                let turn = tx
                    .query_row(
                        "SELECT agent_id, user_input, inbound_audit, assistant_response,
                                input_tokens, output_tokens, state, created_at, completed_at,
                                cost_microcents, structured_output, parent_turn_id, failure_message,
                                NOT EXISTS(SELECT 1 FROM messages
                                           WHERE turn_id = turns.id AND position > ?2
                                             AND NOT (?4 AND turns.state = 'incomplete'
                                                      AND origin = 'platform' AND delivered)),
                                EXISTS(SELECT 1 FROM messages
                                       WHERE turn_id = turns.id AND position > ?2
                                         AND role = 'user' AND NOT delivered),
                                EXISTS(SELECT 1 FROM tool_calls WHERE turn_id = turns.id
                                       AND (created_at > ?3 OR (settled_at > ?3
                                            AND NOT (?4 AND turns.state = 'cancelled'
                                                     AND status IS ?5))))
                                OR EXISTS(SELECT 1 FROM provider_round_text
                                          WHERE turn_id = turns.id AND recorded_at > ?3)
                                OR EXISTS(SELECT 1 FROM json_each(step_failure_notices)
                                          WHERE value ->> 'recorded_at' > ?3),
                                step_failure_notices, branch_source_turn_id
                         FROM turns WHERE id = ?1",
                        params![
                            original_turn_id, last_position, through_text, anchor_is_reply,
                            crate::store::CANCELLED_TOOL_STATUS,
                        ],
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
                                row.get::<_, Option<String>>(12)?,
                                row.get::<_, bool>(13)?,
                                row.get::<_, bool>(14)?,
                                row.get::<_, bool>(15)?,
                                row.get::<_, String>(16)?,
                                row.get::<_, Option<String>>(17)?,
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
                    parent_turn_id,
                    failure_message,
                    all_messages_retained,
                    omitted_input,
                    later_activity,
                    step_failure_notices,
                    branch_source_turn_id,
                )) = turn
                {
                    let recorded_state = state.parse::<TurnState>().map_err(|error| {
                        rusqlite::Error::FromSqlConversionFailure(
                            6,
                            rusqlite::types::Type::Text,
                            Box::new(StrError(error)),
                        )
                    })?;
                    // A live request stays unbound on the branch. A reply
                    // already in the transcript can carry its recorded work
                    // without carrying the live turn's state.
                    if !recorded_state.is_terminal() && retained_reply.is_none() {
                        continue;
                    }
                    let ended_at = completed_at.as_deref().map(parse_dt).transpose()?;
                    let ends_on_reply = retained.last().is_some_and(|message| {
                        message.role == "assistant"
                            && assistant_response.as_ref().is_none_or(|text| text == &message.content)
                    });
                    // The final reply carries the turn's settlement, including
                    // a delivered incomplete account and cancellation of calls
                    // already started. Other later work makes this a prefix.
                    let keeps_turn_outcome = recorded_state.is_terminal()
                        && recorded_state != TurnState::BranchPrefix
                        && all_messages_retained
                        && !later_activity
                        && (ended_at.is_some_and(|ended| ended <= through) || ends_on_reply);
                    if keeps_turn_outcome && anchor_is_reply && recorded_state == TurnState::Incomplete {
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
                    let keeps_activity = keeps_turn_outcome || retained_reply.is_some();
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
                          cost_microcents, structured_output, parent_turn_id, failure_message, step_failure_notices, branch_source_turn_id)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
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
                            parent_turn_id.filter(|_| keeps_turn_outcome),
                            failure_message.filter(|_| keeps_turn_outcome),
                            step_failure_notices,
                            branch_source_turn_id.as_deref().unwrap_or(original_turn_id),
                        ],
                    )?;
                    // A retained turn keeps its compaction fact whether or
                    // not its reply, or every input of a batched request,
                    // survives the cut: the fact belongs to the turn record
                    // copied here, and the history it compacted precedes
                    // the turn's first input, so it is in the prefix.
                    tx.execute(
                        "UPDATE turns SET history_compacted =
                            (SELECT history_compacted FROM turns WHERE id = ?1)
                         WHERE id = ?2",
                        params![original_turn_id, &child_turn_id],
                    )?;

                    if keeps_activity {
                        copy_tool_calls_for_branch(&tx, original_turn_id, &child_turn_id, activity_cut)?;
                        copy_round_reasoning_for_branch(&tx, original_turn_id, &child_turn_id, activity_cut)?;
                    }
                    turn_id_map.insert(original_turn_id.to_owned(), child_turn_id);
                }
            }

            for row in messages {
                if row.position > last_position && row.turn_id != ending_notice_turn {
                    continue;
                }
                let BranchMessage {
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
                } = row;
                let child_turn_id = turn_id
                    .as_ref()
                    .and_then(|turn_id| turn_id_map.get(turn_id))
                    .cloned();
                tx.execute(
                    "INSERT INTO messages (id, thread_id, turn_id, role, content, position, agent_id, tool_call_id, tool_name, created_at, attachments, origin, delivered, transcript_only, client_id, branch_input_source_id)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
                    params![
                        Uuid::new_v4().to_string(),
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
                    ],
                )?;
            }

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
        })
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
                thread_id: parent.id,
                attachments: Vec::new(),
                turn_id: None,
                role: Role::User,
                origin: crate::model::MessageOrigin::User,
                delivered: false,
                content: "hello".into(),
                position: 0,
                agent_id: "agent-1".into(),
            })
            .await
            .unwrap();
        storage
            .create_message(NewMessage {
                thread_id: parent.id,
                attachments: Vec::new(),
                turn_id: None,
                role: Role::Assistant,
                origin: crate::model::MessageOrigin::Assistant,
                delivered: false,
                content: "world".into(),
                position: 1,
                agent_id: "agent-1".into(),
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
                thread_id: parent.id,
                attachments: Vec::new(),
                turn_id: Some(failed.id),
                role: Role::Assistant,
                origin: crate::model::MessageOrigin::Assistant,
                delivered: false,
                content: "partial".into(),
                position: 0,
                agent_id: "agent-1".into(),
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
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_branch_at_the_final_reply_carries_a_later_ending_account() {
        use crate::store::{CANCELLED_TOOL_RESULT, CANCELLED_TOOL_STATUS};

        for (state, notice) in [
            (
                TurnState::Incomplete,
                Some("The reply stopped early: output token limit reached (length)."),
            ),
            (
                TurnState::Incomplete,
                Some(
                    "The reply stopped early: the provider's content filter stopped the response (content_filter).",
                ),
            ),
            (TurnState::Cancelled, None),
        ] {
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
            if state == TurnState::Cancelled {
                storage
                    .create_tool_call(NewToolCall {
                        turn_id: turn.id,
                        agent_id: parent.agent_id.clone(),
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
            let reply = storage
                .create_message(NewMessage {
                    thread_id: parent.id,
                    attachments: vec![],
                    turn_id: Some(turn.id),
                    role: Role::Assistant,
                    origin: crate::model::MessageOrigin::Assistant,
                    delivered: false,
                    content: "partial reply".into(),
                    position: 0,
                    agent_id: parent.agent_id.clone(),
                })
                .await
                .unwrap();
            if let Some(notice) = notice {
                storage
                    .create_message(NewMessage {
                        thread_id: parent.id,
                        attachments: vec![],
                        turn_id: Some(turn.id),
                        role: Role::User,
                        origin: crate::model::MessageOrigin::Platform,
                        delivered: true,
                        content: notice.into(),
                        position: 1,
                        agent_id: parent.agent_id.clone(),
                    })
                    .await
                    .unwrap();
            } else {
                storage
                    .settle_started_tool_calls(
                        turn.id,
                        CANCELLED_TOOL_RESULT,
                        CANCELLED_TOOL_STATUS,
                    )
                    .await
                    .unwrap();
            }
            storage
                .update_response(turn.id, &reply.content)
                .await
                .unwrap();
            storage.update_tokens(turn.id, 9, 3).await.unwrap();
            storage.update_cost(turn.id, 42).await.unwrap();
            storage
                .update_turn_state(turn.id, state.clone())
                .await
                .unwrap();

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
            assert!(copied.completed_at.is_some());
            let messages = storage
                .list_messages_by_thread(branch.child_thread_id)
                .await
                .unwrap();
            assert_eq!(messages.len(), 1 + usize::from(notice.is_some()));
            assert_eq!(messages[0].content, reply.content);
            if let Some(notice) = notice {
                assert_eq!(messages[1].content, notice);
                assert_eq!(messages[1].turn_id, Some(copied.id));
                assert_eq!(messages[1].origin, crate::model::MessageOrigin::Platform);
                assert!(messages[1].delivered);
            } else {
                let calls = storage.list_tool_calls_by_turn(copied.id).await.unwrap();
                assert_eq!(calls[0].status.as_deref(), Some(CANCELLED_TOOL_STATUS));
            }
        }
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
                thread_id: parent.id,
                attachments: Vec::new(),
                turn_id: Some(turn.id),
                role: Role::User,
                origin: crate::model::MessageOrigin::User,
                delivered: false,
                content: "ask".into(),
                position: 0,
                agent_id: "agent-1".into(),
            })
            .await
            .unwrap();
        storage
            .create_message(NewMessage {
                thread_id: parent.id,
                attachments: Vec::new(),
                turn_id: Some(turn.id),
                role: Role::Assistant,
                origin: crate::model::MessageOrigin::Assistant,
                delivered: false,
                content: "answer".into(),
                position: 1,
                agent_id: "agent-1".into(),
            })
            .await
            .unwrap();
        crate::store::ContextSnapshotStore::store_snapshot(
            &storage,
            turn.id,
            &serde_json::json!({
                "compaction_applied": [{ "element": "history", "messages_removed": 3 }]
            })
            .to_string(),
        )
        .await
        .unwrap();

        storage.update_response(turn.id, "answer").await.unwrap();
        storage.update_tokens(turn.id, 8, 4).await.unwrap();
        storage.update_cost(turn.id, 50).await.unwrap();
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
            thread_id: parent.id,
            attachments: Vec::new(),
            turn_id: Some(turn.id),
            role: Role::Assistant,
            origin: crate::model::MessageOrigin::Assistant,
            delivered: false,
            content: text.into(),
            position,
            agent_id: parent.agent_id.clone(),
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
            .record_provider_round_reply(turn.id, 0, "early round".into(), vec![reasoning.clone()])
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
            .record_provider_round_reply(turn.id, 2, "late round".into(), vec![reasoning])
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
        storage.update_cost(turn.id, 50).await.unwrap();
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
                thread_id: parent.id,
                attachments: Vec::new(),
                turn_id: Some(parent_turn.id),
                role: Role::User,
                origin: crate::model::MessageOrigin::User,
                delivered: false,
                content: "use a tool".into(),
                position: 0,
                agent_id: "agent-1".into(),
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
            vec![reasoning.clone()],
        )
        .await
        .unwrap();

        let assistant_message = storage
            .create_message(NewMessage {
                thread_id: parent.id,
                attachments: Vec::new(),
                turn_id: Some(parent_turn.id),
                role: Role::Assistant,
                origin: crate::model::MessageOrigin::Assistant,
                delivered: false,
                content: "done".into(),
                position: 1,
                agent_id: "agent-1".into(),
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
                .map(|kept| (kept.round, kept.text.as_str()))
                .collect::<Vec<_>>(),
            [(2, "Looking.")],
            "the branch keeps the text that round's reasoning came with"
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
            tool_result_reference(&child_turns[0].id.to_string(), "call_1"),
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
                    thread_id: parent.id,
                    attachments: Vec::new(),
                    turn_id: Some(turn.id),
                    role,
                    origin,
                    delivered: false,
                    content: "text".into(),
                    position: position as i32,
                    agent_id: "agent-1".into(),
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
                        Some(tool_result_reference(&parent_turn.id.to_string(), "call_1")),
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
                thread_id: parent.id,
                attachments: Vec::new(),
                turn_id: Some(parent_turn.id),
                role: Role::Assistant,
                origin: crate::model::MessageOrigin::Assistant,
                delivered: false,
                content: "done".into(),
                position: 0,
                agent_id: "agent-1".into(),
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
        let copied = storage
            .list_tool_calls_by_turn(child_turn.id)
            .await
            .unwrap()
            .remove(0)
            .model_result
            .expect("copied replay");
        let (copied_account, envelope) = copied.rsplit_once('\n').expect("account kept");
        assert_eq!(copied_account, account);
        let replay: CompactToolReplay = serde_json::from_str(envelope).unwrap();
        assert!(replay.delivered, "the delivered flag survives the branch");
        assert_eq!(
            replay.full_result_ref,
            Some(tool_result_reference(&child_turn.id.to_string(), "call_1"))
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
                    thread_id: parent.id,
                    attachments: Vec::new(),
                    turn_id: Some(turn.id),
                    role,
                    origin,
                    delivered: false,
                    content: content.into(),
                    position,
                    agent_id: "agent-1".into(),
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
                    thread_id: parent.id,
                    attachments: Vec::new(),
                    turn_id: Some(turn_id),
                    role: Role::User,
                    origin: crate::model::MessageOrigin::User,
                    delivered: false,
                    content: content.into(),
                    position,
                    agent_id: "agent-1".into(),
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
                thread_id: parent.id,
                attachments: Vec::new(),
                turn_id: Some(parent_turn.id),
                role: Role::User,
                origin: crate::model::MessageOrigin::User,
                delivered: false,
                content: "use a tool".into(),
                position: 0,
                agent_id: "agent-1".into(),
            })
            .await
            .unwrap();
        storage
            .create_message(NewMessage {
                thread_id: parent.id,
                attachments: Vec::new(),
                turn_id: Some(parent_turn.id),
                role: Role::Assistant,
                origin: crate::model::MessageOrigin::Assistant,
                delivered: false,
                content: "done".into(),
                position: 1,
                agent_id: "agent-1".into(),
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
                thread_id: parent_a.id,
                attachments: Vec::new(),
                turn_id: None,
                role: Role::User,
                origin: crate::model::MessageOrigin::User,
                delivered: false,
                content: "a".into(),
                position: 0,
                agent_id: "agent-1".into(),
            })
            .await
            .unwrap();
        let msg_b = storage
            .create_message(NewMessage {
                thread_id: parent_b.id,
                attachments: Vec::new(),
                turn_id: None,
                role: Role::User,
                origin: crate::model::MessageOrigin::User,
                delivered: false,
                content: "b".into(),
                position: 0,
                agent_id: "agent-1".into(),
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
