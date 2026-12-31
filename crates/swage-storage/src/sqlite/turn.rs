use async_trait::async_trait;
use chrono::{DateTime, Utc};
use rusqlite::{OptionalExtension, params};
use uuid::Uuid;

use swage_core::StorageError;

use crate::model::{
    InboundAudit, NewTurn, Turn, TurnAttribution, TurnCost, TurnIsolation, TurnState,
};
use crate::sqlite::SqliteStorage;
use crate::store::{SecretStore, TurnStore};

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Wraps a plain-string parse error so it satisfies `Box<dyn Error + Send + Sync>`.
#[derive(Debug)]
struct ParseError(String);

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for ParseError {}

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
// Row mapping
// ---------------------------------------------------------------------------

#[derive(serde::Deserialize)]
struct RecordedStepNotice {
    message: String,
}

/// Column order: id, thread_id, agent_id, user_input, inbound_audit,
/// assistant_response, input_tokens, output_tokens, state, created_at,
/// completed_at, cost_microcents, structured_output, parent_turn_id,
/// delegated_input_tokens, delegated_output_tokens, isolation_kind,
/// isolation_detail, failure_message, attendance, delivery, automation,
/// resume_delegation, client_id, step_failure_notices, branch_source_turn_id, provider_failure_json,
/// known_cost_microcents, limits_handed_on_json, waited_helpers
fn row_to_turn(row: &rusqlite::Row<'_>) -> rusqlite::Result<Turn> {
    let id: String = row.get(0)?;
    let thread_id: String = row.get(1)?;
    let agent_id: String = row.get(2)?;
    let inbound_audit_text: Option<String> = row.get(4)?;
    let inbound_audit = inbound_audit_text
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(
                4,
                rusqlite::types::Type::Text,
                Box::new(ParseError(e.to_string())),
            )
        })?;
    let state_str: String = row.get(8)?;
    let created: String = row.get(9)?;
    let completed: Option<String> = row.get(10)?;
    // structured_output is stored as a JSON text string; deserialise on read.
    let structured_output_text: Option<String> = row.get(12)?;
    let structured_output = structured_output_text
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(
                12,
                rusqlite::types::Type::Text,
                Box::new(ParseError(e.to_string())),
            )
        })?;
    let parent_turn_id_str: Option<String> = row.get(13)?;
    let parent_turn_id = parent_turn_id_str.as_deref().map(parse_uuid).transpose()?;

    Ok(Turn {
        id: parse_uuid(&id)?,
        thread_id: parse_uuid(&thread_id)?,
        agent_id,
        state: state_str.parse::<TurnState>().map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(
                8,
                rusqlite::types::Type::Text,
                Box::new(ParseError(e)),
            )
        })?,
        user_input: row.get(3)?,
        inbound_audit,
        assistant_response: row.get(5)?,
        input_tokens: row.get(6)?,
        output_tokens: row.get(7)?,
        cost_microcents: row.get(11)?,
        known_cost_microcents: row.get(27)?,
        structured_output,
        parent_turn_id,
        delegated_input_tokens: row.get(14)?,
        delegated_output_tokens: row.get(15)?,
        execution_isolation: {
            let kind: Option<String> = row.get(16)?;
            let detail: Option<String> = row.get(17)?;
            kind.map(|kind| TurnIsolation::from_columns(&kind, detail))
                .transpose()
                .map_err(|e| {
                    rusqlite::Error::FromSqlConversionFailure(
                        16,
                        rusqlite::types::Type::Text,
                        Box::new(ParseError(e)),
                    )
                })?
        },
        failure_message: row.get(18)?,
        provider_failure: row
            .get::<_, Option<String>>(26)?
            .map(|text| {
                serde_json::from_str(&text).map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(
                        26,
                        rusqlite::types::Type::Text,
                        Box::new(error),
                    )
                })
            })
            .transpose()?,
        branch_source_turn_id: row
            .get::<_, Option<String>>(25)?
            .as_deref()
            .map(parse_uuid)
            .transpose()?,
        step_failure_notices: serde_json::from_str::<Vec<RecordedStepNotice>>(
            &row.get::<_, String>(24)?,
        )
        .map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                24,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?
        .into_iter()
        .map(|notice| notice.message)
        .collect(),
        attribution: TurnAttribution {
            client_id: row
                .get::<_, Option<String>>(23)?
                .as_deref()
                .map(parse_uuid)
                .transpose()?,
            attended: row.get(19)?,
            delivery_targets: serde_json::from_str(&row.get::<_, String>(20)?).map_err(
                |error| {
                    rusqlite::Error::FromSqlConversionFailure(
                        20,
                        rusqlite::types::Type::Text,
                        Box::new(error),
                    )
                },
            )?,
            automation_owned: row.get(21)?,
            limits_handed_on: crate::sqlite::optional_json(row, 28)?,
        },
        resume_delegation: row.get(22)?,
        waited_helpers: row.get(29)?,
        created_at: parse_dt(&created)?,
        completed_at: completed.as_deref().map(parse_dt).transpose()?,
    })
}

/// The states in which a turn is live: running, or recorded and about to.
pub(crate) const LIVE_TURN_STATES: &str =
    "('pending', 'processing', 'awaiting_approval', 'delegating')";

/// The session of the thread a new turn names, as an SQL expression over its
/// `?2` parameter.
const TARGET_SESSION: &str = "(SELECT session_id FROM threads WHERE id = ?2)";

/// The conversation-wide live-turn rule, as an SQL condition: `session` (an
/// SQL expression) has a live turn on any of its threads. A session runs one
/// turn at a time; the per-thread unique index only backs this for a single
/// thread.
pub(crate) fn session_has_live_turn(session: &str) -> String {
    format!(
        "EXISTS (SELECT 1 FROM turns JOIN threads ON threads.id = turns.thread_id
                 WHERE threads.session_id = {session} AND turns.state IN {LIVE_TURN_STATES})"
    )
}

/// Whether `session` cannot take a turn registered directly: a turn is live
/// there, or messages wait in its queue for the turn the queue's drain starts.
fn session_is_taken(session: &str) -> String {
    format!(
        "({} OR EXISTS (SELECT 1 FROM turn_queue WHERE session_id = {session}))",
        session_has_live_turn(session)
    )
}

// ---------------------------------------------------------------------------
// TurnStore
// ---------------------------------------------------------------------------

/// Keep `message`, already masked, as turn `id`'s failure message unless an
/// earlier one stands: the first explanation a person saw is never
/// replaced by a later error on the same turn.
fn keep_failure_message(
    conn: &rusqlite::Connection,
    id: Uuid,
    message: &str,
) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE turns SET failure_message = ?1
         WHERE id = ?2 AND failure_message IS NULL",
        params![message, id.to_string()],
    )?;
    Ok(())
}

/// Append `message`, already masked, to turn `id`'s step failure notices.
fn append_notice(conn: &rusqlite::Connection, id: Uuid, message: &str) -> rusqlite::Result<()> {
    let updated = conn.execute(
        "UPDATE turns SET step_failure_notices = json_insert(step_failure_notices, '$[#]', json_object('message', ?1, 'recorded_at', ?3))
         WHERE id = ?2",
        params![message, id.to_string(), Utc::now().to_rfc3339()],
    )?;
    if updated == 0 {
        return Err(rusqlite::Error::QueryReturnedNoRows);
    }
    Ok(())
}

pub(super) fn thread_turns(
    conn: &rusqlite::Connection,
    thread_id: Uuid,
) -> rusqlite::Result<Vec<Turn>> {
    let mut stmt = conn.prepare(
                "SELECT id, thread_id, agent_id, user_input, inbound_audit, assistant_response,
                        input_tokens, output_tokens, state, created_at, completed_at, cost_microcents,
                        structured_output, parent_turn_id,
                        delegated_input_tokens, delegated_output_tokens,
                        isolation_kind, isolation_detail, failure_message,
                        attended, delivery_targets, automation_owned, resume_delegation, client_id, step_failure_notices, branch_source_turn_id, provider_failure_json, known_cost_microcents, limits_handed_on_json, waited_helpers
                 FROM turns WHERE thread_id = ?1
                 ORDER BY created_at ASC",
            )?;
    let rows = stmt.query_map(params![thread_id.to_string()], row_to_turn)?;
    rows.collect()
}

/// True of an open turn that waits for a helper's answer, as
/// [`Turn::waits_for_helper`] tells it.
pub(super) const WAITS_FOR_HELPER: &str =
    "(state = 'delegating' OR (state = 'awaiting_approval' AND waited_helpers > 0))";

impl SqliteStorage {
    /// Apply `update` to an open turn. The count of its waits and the state
    /// that follows from it are one write, since its calls overlap.
    async fn record_helper_wait(
        &self,
        turn_id: Uuid,
        update: &'static str,
    ) -> Result<(), StorageError> {
        self.with_conn(move |conn| {
            conn.execute(
                &format!("{update} WHERE id = ?1 AND state IN {LIVE_TURN_STATES}"),
                [turn_id.to_string()],
            )
        })
        .await?;
        Ok(())
    }
}

#[async_trait]
impl TurnStore for SqliteStorage {
    async fn create_attributed_turn(
        &self,
        turn: NewTurn,
        attribution: TurnAttribution,
    ) -> Result<Turn, StorageError> {
        self.create_reserved_turn(Uuid::new_v4(), turn, attribution)
            .await
    }

    async fn create_reserved_turn(
        &self,
        id: Uuid,
        mut turn: NewTurn,
        attribution: TurnAttribution,
    ) -> Result<Turn, StorageError> {
        self.mask_option(&mut turn.user_input);
        self.with_conn(move |conn| {
            let now = Utc::now();
            let now_str = now.to_rfc3339();
            let state_str = turn.state.to_string();

            let parent_str = turn.parent_turn_id.map(|p| p.to_string());

            let targets = serde_json::to_string(&attribution.delivery_targets)
                .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
            // A live turn is registered only where the session is free: no
            // turn live on any of its threads and no message waiting in its
            // queue, which the session's next turn takes first.
            let inserted = conn.execute(
                &format!("INSERT INTO turns (id, thread_id, agent_id, user_input, state, created_at,
                                    parent_turn_id, attended, delivery_targets, automation_owned, client_id, limits_handed_on_json, reply_pending)
                 SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?13, CASE WHEN ?9 <> '[]' THEN 'all' END
                 WHERE ?12 OR NOT {}", session_is_taken(TARGET_SESSION)),
                params![
                    id.to_string(),
                    turn.thread_id.to_string(),
                    &turn.agent_id,
                    &turn.user_input,
                    &state_str,
                    &now_str,
                    &parent_str,
                    attribution.attended,
                    targets,
                    attribution.automation_owned,
                    attribution.client_id.map(|id| id.to_string()),
                    turn.state.is_terminal(),
                    crate::sqlite::json_text(attribution.limits_handed_on.as_ref()),
                ],
            )?;

            if inserted == 0 {
                return Ok(None);
            }

            Ok(Some(Turn {
                id,
                thread_id: turn.thread_id,
                agent_id: turn.agent_id,
                state: turn.state,
                user_input: turn.user_input,
                inbound_audit: None,
                assistant_response: None,
                input_tokens: None,
                output_tokens: None,
                cost_microcents: None,
                known_cost_microcents: None,
                structured_output: None,
                parent_turn_id: turn.parent_turn_id,
                created_at: now,
                completed_at: None,
                delegated_input_tokens: None,
                delegated_output_tokens: None,
                execution_isolation: None,
                failure_message: None,
                provider_failure: None,
                step_failure_notices: Vec::new(),
                branch_source_turn_id: None,
                attribution,
                resume_delegation: false,
                waited_helpers: 0,
            }))
        })
        .await?
        .ok_or_else(|| StorageError::ConstraintViolation(
                "conversation already has a live turn or messages waiting for its next".into(),
            ))
    }

    async fn get_turn(&self, id: Uuid) -> Result<Option<Turn>, StorageError> {
        self.with_conn(|conn| {
            conn.query_row(
                "SELECT id, thread_id, agent_id, user_input, inbound_audit, assistant_response,
                        input_tokens, output_tokens, state, created_at, completed_at, cost_microcents,
                        structured_output, parent_turn_id,
                        delegated_input_tokens, delegated_output_tokens,
                        isolation_kind, isolation_detail, failure_message,
                        attended, delivery_targets, automation_owned, resume_delegation, client_id, step_failure_notices, branch_source_turn_id, provider_failure_json, known_cost_microcents, limits_handed_on_json, waited_helpers
                 FROM turns WHERE id = ?1",
                params![id.to_string()],
                row_to_turn,
            )
            .optional()
        })
        .await
    }

    async fn interrupt_turn_for_shutdown(
        &self,
        id: Uuid,
        reason: &str,
    ) -> Result<(), StorageError> {
        let mut reason = reason.to_owned();
        self.mask(&mut reason);
        self.with_conn(move |conn| {
            conn.execute(
                &format!("UPDATE turns SET state = 'interrupted', completed_at = ?2,
                        failure_message = COALESCE(failure_message, ?3),
                        resume_delegation = {WAITS_FOR_HELPER} AND parent_turn_id IS NULL AND NOT automation_owned
                 WHERE id = ?1 AND state IN ('pending', 'processing', 'awaiting_approval', 'delegating')"),
                params![id.to_string(), Utc::now().to_rfc3339(), reason],
            )
        })
        .await?;
        Ok(())
    }

    async fn list_turns_by_thread(&self, thread_id: Uuid) -> Result<Vec<Turn>, StorageError> {
        self.with_conn(|conn| thread_turns(conn, thread_id)).await
    }

    async fn list_turn_ids_in_written_order(
        &self,
        thread_id: Uuid,
    ) -> Result<Vec<Uuid>, StorageError> {
        self.with_conn(move |conn| {
            // A row's rowid grows with each row written, whatever the clock
            // said; carrying a store forward copies the rows in that order.
            let mut stmt =
                conn.prepare("SELECT id FROM turns WHERE thread_id = ?1 ORDER BY rowid ASC")?;
            let ids = stmt.query_map(params![thread_id.to_string()], |row| {
                let id: String = row.get(0)?;
                Uuid::parse_str(&id).map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(
                        0,
                        rusqlite::types::Type::Text,
                        Box::new(error),
                    )
                })
            })?;
            ids.collect()
        })
        .await
    }

    async fn list_child_turns(&self, parent_turn_id: Uuid) -> Result<Vec<Turn>, StorageError> {
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT id, thread_id, agent_id, user_input, inbound_audit, assistant_response,
                        input_tokens, output_tokens, state, created_at, completed_at, cost_microcents,
                        structured_output, parent_turn_id,
                        delegated_input_tokens, delegated_output_tokens,
                        isolation_kind, isolation_detail, failure_message,
                        attended, delivery_targets, automation_owned, resume_delegation, client_id, step_failure_notices, branch_source_turn_id, provider_failure_json, known_cost_microcents, limits_handed_on_json, waited_helpers
                 FROM turns WHERE parent_turn_id = ?1
                 ORDER BY created_at ASC",
            )?;
            let rows = stmt.query_map(params![parent_turn_id.to_string()], row_to_turn)?;
            rows.collect()
        })
        .await
    }

    async fn update_turn_state(&self, id: Uuid, new_state: TurnState) -> Result<(), StorageError> {
        // Verify the turn exists before updating.
        let _current = self
            .get_turn(id)
            .await?
            .ok_or_else(|| StorageError::NotFound {
                entity: "turn".into(),
                id: id.to_string(),
            })?;

        // Terminal-state guard is enforced atomically in the SQL WHERE clause
        // below — "first terminal state wins" without a read-then-write race.
        let is_terminal = new_state.is_terminal();

        self.with_conn(move |conn| {
            let state_str = new_state.to_string();
            // The WHERE excludes terminal states so a concurrent Interrupted
            // write can't be overwritten by a late Completed transition.
            if is_terminal {
                let now_str = Utc::now().to_rfc3339();
                conn.execute(
                    "UPDATE turns SET state = ?1, completed_at = ?2
                     WHERE id = ?3 AND state NOT IN ('completed', 'refused', 'incomplete', 'failed', 'interrupted', 'cancelled', 'branch_prefix')",
                    params![&state_str, &now_str, id.to_string()],
                )?;
            } else {
                conn.execute(
                    "UPDATE turns SET state = CASE
                         WHEN ?1 = 'processing' AND waited_helpers > 0 THEN 'delegating'
                         ELSE ?1 END
                     WHERE id = ?2 AND state NOT IN ('completed', 'refused', 'incomplete', 'failed', 'interrupted', 'cancelled', 'branch_prefix')",
                    params![&state_str, id.to_string()],
                )?;
            }
            Ok(())
        })
        .await
    }

    async fn begin_helper_wait(&self, turn_id: Uuid) -> Result<(), StorageError> {
        self.record_helper_wait(
            turn_id,
            "UPDATE turns SET waited_helpers = waited_helpers + 1,
                    state = CASE WHEN state = 'awaiting_approval' THEN state ELSE 'delegating' END",
        )
        .await
    }

    async fn end_helper_wait(&self, turn_id: Uuid) -> Result<(), StorageError> {
        self.record_helper_wait(
            turn_id,
            "UPDATE turns SET waited_helpers = MAX(waited_helpers - 1, 0),
                    state = CASE WHEN state = 'awaiting_approval' THEN state
                                 WHEN waited_helpers > 1 THEN 'delegating'
                                 ELSE 'processing' END",
        )
        .await
    }

    async fn end_turn(
        &self,
        thread_id: Uuid,
        turn_id: Uuid,
        reply: Option<crate::model::AppendMessage>,
        calls: Vec<crate::model::ToolCallSettlement>,
        ending: crate::model::TurnEnding,
    ) -> Result<TurnState, StorageError> {
        let reply = reply.map(|mut reply| {
            self.mask(&mut reply.content);
            reply
        });
        let reason = ending.reason().map(|reason| {
            let mut reason = reason.to_owned();
            self.mask(&mut reason);
            reason
        });
        let shut_down = matches!(ending, crate::model::TurnEnding::ShutDown(_));
        let provider_failure = match &ending {
            crate::model::TurnEnding::ProviderFailed { failure, .. } => {
                let mut failure = failure.clone();
                failure.mask(|text| self.mask(text));
                Some(serde_json::to_string(&failure).map_err(|error| {
                    StorageError::Serialisation {
                        message: error.to_string(),
                    }
                })?)
            }
            _ => None,
        };
        let ending = ending.state();
        self.with_conn(move |conn| {
            let tx = conn.unchecked_transaction()?;
            let turn = turn_id.to_string();
            let recorded: String = tx.query_row(
                "SELECT state FROM turns WHERE id = ?1",
                params![&turn],
                |row| row.get(0),
            )?;
            let recorded = recorded.parse::<TurnState>().map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    0,
                    rusqlite::types::Type::Text,
                    Box::new(ParseError(error)),
                )
            })?;
            if let Some(reply) = reply {
                let reply = super::message::append_message_row(
                    &tx,
                    reply,
                    crate::model::MessageHistory::Replay,
                )?;
                tx.execute(
                    "UPDATE turns SET assistant_response = ?1 WHERE id = ?2",
                    params![&reply.content, &turn],
                )?;
            }
            let ending = if recorded.is_terminal() {
                recorded
            } else {
                // The resume mark reads the state before this write, as
                // `interrupt_turn_for_shutdown`'s does.
                tx.execute(
                    &format!("UPDATE turns SET state = ?2, completed_at = ?3,
                                      provider_failure_json = CASE WHEN failure_message IS NULL THEN ?6 ELSE provider_failure_json END,
                                      failure_message = COALESCE(failure_message, ?4),
                                      resume_delegation = CASE WHEN ?5
                                          THEN {WAITS_FOR_HELPER} AND parent_turn_id IS NULL
                                               AND NOT automation_owned
                                          ELSE resume_delegation END
                     WHERE id = ?1"),
                    params![
                        &turn,
                        ending.to_string(),
                        Utc::now().to_rfc3339(),
                        reason,
                        shut_down,
                        provider_failure
                    ],
                )?;
                ending
            };
            for call in &calls {
                super::tool_call::write_call_settlement(&tx, call, &|text| self.mask(text))?;
            }
            let (result, status) = crate::store::started_call_settlement(&ending);
            super::tool_call::settle_started_calls(&tx, turn_id, result, status, None, &|text| {
                self.mask(text)
            })?;
            tx.execute(
                "UPDATE threads SET state = 'idle', updated_at = ?2
                 WHERE id = ?1 AND state = 'processing'",
                params![thread_id.to_string(), Utc::now().to_rfc3339()],
            )?;
            super::workflow::record_deliveries(&tx, turn_id, super::context_snapshot::Requests::OfTurn)?;
            tx.commit()?;
            Ok(ending)
        })
        .await
    }

    async fn end_turn_with_reason(
        &self,
        id: Uuid,
        state: TurnState,
        reason: &str,
    ) -> Result<(), StorageError> {
        debug_assert!(state.is_terminal());
        self.get_turn(id)
            .await?
            .ok_or_else(|| StorageError::NotFound {
                entity: "turn".into(),
                id: id.to_string(),
            })?;
        let mut reason = reason.to_owned();
        self.mask(&mut reason);
        self.with_conn(move |conn| {
            conn.execute(
                "UPDATE turns SET state = ?1, completed_at = ?2,
                                  failure_message = CASE WHEN ?1 IN ('failed', 'interrupted')
                                      THEN COALESCE(failure_message, ?3) ELSE failure_message END,
                                  provider_ending_reason = CASE WHEN ?1 IN ('refused', 'incomplete')
                                      THEN ?3 ELSE provider_ending_reason END
                 WHERE id = ?4 AND state NOT IN ('completed', 'refused', 'incomplete', 'failed', 'interrupted', 'cancelled', 'branch_prefix')",
                params![state.to_string(), Utc::now().to_rfc3339(), reason, id.to_string()],
            )?;
            Ok(())
        })
        .await
    }

    async fn fail_turn(&self, id: Uuid, reason: &str) -> Result<(), StorageError> {
        self.end_turn_with_reason(id, TurnState::Failed, reason)
            .await
    }

    async fn force_turn_failure(&self, id: Uuid, reason: &str) -> Result<(), StorageError> {
        let _current = self
            .get_turn(id)
            .await?
            .ok_or_else(|| StorageError::NotFound {
                entity: "turn".into(),
                id: id.to_string(),
            })?;

        // Deliberately no terminal guard: the record durability escalation
        // must be able to fail a turn the agent already marked Completed —
        // a known-incomplete record must not stand as a completed turn.
        let mut reason = reason.to_owned();
        self.mask(&mut reason);
        self.with_conn(move |conn| {
            let now_str = Utc::now().to_rfc3339();
            conn.execute(
                "UPDATE turns SET state = 'failed', completed_at = COALESCE(completed_at, ?1),
                                  failure_message = COALESCE(failure_message, ?3)
                 WHERE id = ?2",
                params![&now_str, id.to_string(), reason],
            )?;
            Ok(())
        })
        .await
    }

    async fn find_in_progress_by_agent(&self, agent_id: &str) -> Result<Vec<Turn>, StorageError> {
        let agent_id = agent_id.to_owned();
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT id, thread_id, agent_id, user_input, inbound_audit, assistant_response,
                        input_tokens, output_tokens, state, created_at, completed_at, cost_microcents,
                        structured_output, parent_turn_id,
                        delegated_input_tokens, delegated_output_tokens,
                        isolation_kind, isolation_detail, failure_message,
                        attended, delivery_targets, automation_owned, resume_delegation, client_id, step_failure_notices, branch_source_turn_id, provider_failure_json, known_cost_microcents, limits_handed_on_json, waited_helpers
                 FROM turns WHERE state IN ('pending', 'processing', 'awaiting_approval', 'delegating') AND agent_id = ?1",
            )?;
            let rows = stmt.query_map(params![&agent_id], row_to_turn)?;
            rows.collect()
        })
        .await
    }

    async fn update_response(&self, id: Uuid, response: &str) -> Result<(), StorageError> {
        let mut response = response.to_owned();
        self.mask(&mut response);
        self.with_conn(move |conn| {
            conn.execute(
                "UPDATE turns SET assistant_response = ?1 WHERE id = ?2",
                params![&response, id.to_string()],
            )?;
            Ok(())
        })
        .await
    }

    async fn update_inbound_audit(
        &self,
        id: Uuid,
        inbound_audit: &InboundAudit,
    ) -> Result<(), StorageError> {
        let mut inbound_audit = inbound_audit.clone();
        self.mask(&mut inbound_audit.canonical_input);
        for hook in &mut inbound_audit.modified_by_hooks {
            self.mask(hook);
        }
        for text in &mut inbound_audit.submitted_inputs {
            self.mask_option(text);
        }
        let inbound_audit_json =
            serde_json::to_string(&inbound_audit).map_err(|error| StorageError::Serialisation {
                message: format!("failed to serialise inbound_audit: {error}"),
            })?;
        self.with_conn(move |conn| {
            conn.execute(
                "UPDATE turns SET inbound_audit = ?1 WHERE id = ?2",
                params![inbound_audit_json, id.to_string()],
            )?;
            Ok(())
        })
        .await
    }

    async fn update_reported_tokens(
        &self,
        id: Uuid,
        input: Option<i64>,
        output: Option<i64>,
    ) -> Result<(), StorageError> {
        self.with_conn(move |conn| {
            conn.execute(
                "UPDATE turns SET input_tokens = ?1, output_tokens = ?2 WHERE id = ?3",
                params![input, output, id.to_string()],
            )?;
            Ok(())
        })
        .await
    }

    async fn add_delegated_tokens(
        &self,
        id: Uuid,
        input: i64,
        output: i64,
    ) -> Result<(), StorageError> {
        self.with_conn(move |conn| {
            conn.execute(
                "UPDATE turns
                 SET delegated_input_tokens = COALESCE(delegated_input_tokens, 0) + ?1,
                     delegated_output_tokens = COALESCE(delegated_output_tokens, 0) + ?2
                 WHERE id = ?3",
                params![input, output, id.to_string()],
            )?;
            Ok(())
        })
        .await
    }

    async fn update_cost(&self, id: Uuid, cost: TurnCost) -> Result<(), StorageError> {
        self.with_conn(move |conn| {
            conn.execute(
                "UPDATE turns SET cost_microcents = ?1, known_cost_microcents = ?2,
                                  cost_settled = 1
                 WHERE id = ?3",
                params![cost.total(), cost.known_microcents, id.to_string()],
            )?;
            Ok(())
        })
        .await
    }

    async fn record_turn_isolation(
        &self,
        id: Uuid,
        isolation: &TurnIsolation,
    ) -> Result<(), StorageError> {
        let kind = isolation.kind().to_string();
        let detail = isolation.detail().map(str::to_string);
        self.with_conn(move |conn| {
            conn.execute(
                "UPDATE turns SET isolation_kind = ?1, isolation_detail = ?2 WHERE id = ?3",
                params![kind, detail, id.to_string()],
            )?;
            Ok(())
        })
        .await
    }

    async fn record_turn_failure_message(
        &self,
        id: Uuid,
        message: &str,
    ) -> Result<(), StorageError> {
        let mut message = message.to_owned();
        self.mask(&mut message);
        self.with_conn(move |conn| keep_failure_message(conn, id, &message))
            .await
    }

    async fn append_step_failure_notice(
        &self,
        id: Uuid,
        message: &str,
    ) -> Result<(), StorageError> {
        let mut message = message.to_owned();
        self.mask(&mut message);
        self.with_conn(move |conn| append_notice(conn, id, &message))
            .await
    }

    async fn record_told_step_failure(
        &self,
        id: Uuid,
        telling: &crate::model::StepFailureTelling,
        event: crate::model::NewAuditEvent,
    ) -> Result<(), StorageError> {
        let mut telling = telling.clone();
        match &mut telling {
            crate::model::StepFailureTelling::Notice(message)
            | crate::model::StepFailureTelling::TurnFailure(message) => self.mask(message),
        }
        self.with_conn(move |conn| {
            let tx = conn.unchecked_transaction()?;
            match &telling {
                crate::model::StepFailureTelling::Notice(message) => {
                    append_notice(&tx, id, message)?
                }
                crate::model::StepFailureTelling::TurnFailure(message) => {
                    keep_failure_message(&tx, id, message)?
                }
            }
            super::audit::insert_audit_event(&tx, event)?;
            tx.commit()
        })
        .await
    }

    async fn update_structured_output(
        &self,
        id: Uuid,
        output: &serde_json::Value,
    ) -> Result<(), StorageError> {
        // Serialise the JSON value to a text string for storage. This mirrors
        // how cost_microcents stores a scalar — we store structured_output as
        // a TEXT column containing compact JSON.
        let mut output = output.clone();
        swage_core::secret_masking::mask_json_strings(
            &mut output,
            &self.registered_secret_values().current(),
        );
        let json_text =
            serde_json::to_string(&output).map_err(|e| StorageError::Serialisation {
                message: e.to_string(),
            })?;
        self.with_conn(move |conn| {
            conn.execute(
                "UPDATE turns SET structured_output = ?1 WHERE id = ?2",
                params![json_text, id.to_string()],
            )?;
            Ok(())
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use rusqlite::params;
    use uuid::Uuid;

    use crate::model::{NewSession, NewTopic};
    use crate::store::{SessionStore, TopicStore};

    use super::*;

    // Create a topic → session → thread chain.
    //
    // Threads are inserted via raw SQL because the ThreadStore SQLite
    // implementation lives in a separate task and may not be wired yet.
    async fn make_thread() -> (SqliteStorage, Uuid) {
        let (storage, _session_id, thread_id) = make_session_thread().await;
        (storage, thread_id)
    }

    async fn make_session_thread() -> (SqliteStorage, Uuid, Uuid) {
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
                agent_id: "test-agent".to_string(),
                ..crate::fixtures::new_session(topic.id)
            })
            .await
            .unwrap();

        let thread_id = Uuid::new_v4();
        let now = Utc::now().to_rfc3339();
        storage
            .with_conn(|conn| {
                conn.execute(
                    "INSERT INTO threads (id, session_id, agent_id, created_at, updated_at)
                     VALUES (?1, ?2, 'test-agent', ?3, ?3)",
                    params![thread_id.to_string(), session.id.to_string(), &now],
                )?;
                Ok(())
            })
            .await
            .unwrap();

        (storage, session.id, thread_id)
    }

    async fn thread_in_new_session(
        storage: &SqliteStorage,
        topic_id: Uuid,
        agent_id: &str,
    ) -> Uuid {
        let session = storage
            .create_session(NewSession {
                agent_id: agent_id.to_owned(),
                ..crate::fixtures::new_session(topic_id)
            })
            .await
            .unwrap();
        crate::store::ThreadStore::create(
            storage,
            crate::model::NewThread {
                session_id: session.id,
                agent_id: agent_id.to_owned(),
            },
        )
        .await
        .unwrap()
        .id
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_turn_carries_its_reason_and_an_ended_turn_keeps_its_ending() {
        let (storage, thread_id) = make_thread().await;
        let open = storage.create_turn(new_turn(thread_id)).await.unwrap();
        storage
            .fail_turn(open.id, "the provider refused")
            .await
            .unwrap();
        let failed = storage.get_turn(open.id).await.unwrap().unwrap();
        assert_eq!(failed.state, TurnState::Failed);
        assert_eq!(
            failed.failure_message.as_deref(),
            Some("the provider refused")
        );
        assert!(failed.completed_at.is_some());

        let ended = storage.create_turn(new_turn(thread_id)).await.unwrap();
        storage
            .update_turn_state(ended.id, TurnState::Cancelled)
            .await
            .unwrap();
        storage.fail_turn(ended.id, "too late").await.unwrap();
        let kept = storage.get_turn(ended.id).await.unwrap().unwrap();
        assert_eq!(kept.state, TurnState::Cancelled);
        assert_eq!(kept.failure_message, None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_audit_keeps_a_late_reason_once_and_masks_it() {
        use crate::store::AuditStore;

        let (storage, session_id, thread_id) = make_session_thread().await;
        storage
            .registered_secret_values()
            .replace(vec!["private-token".into()]);
        let turn = storage.create_turn(new_turn(thread_id)).await.unwrap();
        storage
            .update_turn_state(turn.id, TurnState::Interrupted)
            .await
            .unwrap();
        storage
            .record_turn_failure_message(turn.id, "Stopped with private-token")
            .await
            .unwrap();
        storage
            .record_turn_failure_message(turn.id, "A later explanation")
            .await
            .unwrap();

        let events = storage
            .list_audit_events_by_session(session_id)
            .await
            .unwrap();
        let reasons: Vec<_> = events
            .iter()
            .filter(|event| event.event_kind == "ending_reason_recorded")
            .collect();
        assert_eq!(reasons.len(), 1, "{events:?}");
        assert_eq!(reasons[0].entity_id, turn.id.to_string());
        assert_eq!(reasons[0].metadata["to_state"], "interrupted");
        assert_eq!(
            reasons[0].metadata["reason"],
            "Stopped with [REDACTED_SECRET]"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_turn_whose_reason_cannot_be_kept_is_not_failed() {
        let (storage, thread_id) = make_thread().await;
        let turn = storage.create_turn(new_turn(thread_id)).await.unwrap();
        storage
            .with_conn(|conn| {
                conn.execute_batch(
                    "CREATE TRIGGER reject_reason BEFORE UPDATE OF failure_message ON turns
                     BEGIN SELECT RAISE(FAIL, 'injected explanation-write failure'); END;",
                )?;
                Ok(())
            })
            .await
            .unwrap();
        storage
            .fail_turn(turn.id, "the provider refused")
            .await
            .expect_err("the reason cannot be written");
        let open = storage.get_turn(turn.id).await.unwrap().unwrap();
        assert_eq!(
            open.state,
            TurnState::Pending,
            "the turn is not failed without why"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn force_turn_failure_overrides_a_completed_state() {
        let (storage, thread_id) = make_thread().await;
        let turn = storage.create_turn(new_turn(thread_id)).await.unwrap();

        storage
            .update_turn_state(turn.id, TurnState::Completed)
            .await
            .unwrap();
        // The ordinary write's first-terminal-wins guard makes this a no-op…
        storage
            .update_turn_state(turn.id, TurnState::Failed)
            .await
            .unwrap();
        let unchanged = storage.get_turn(turn.id).await.unwrap().unwrap();
        assert_eq!(unchanged.state, TurnState::Completed);

        // …which is exactly why the durability escalation has its own write.
        storage
            .force_turn_failure(turn.id, "the record is incomplete")
            .await
            .unwrap();
        let forced = storage.get_turn(turn.id).await.unwrap().unwrap();
        assert_eq!(forced.state, TurnState::Failed);
        assert_eq!(
            forced.failure_message.as_deref(),
            Some("the record is incomplete")
        );
        assert!(forced.completed_at.is_some());
    }

    async fn processing_turn_with_a_started_call(storage: &SqliteStorage, thread_id: Uuid) -> Uuid {
        use crate::store::{ThreadStore, ToolCallStore};
        storage
            .update_state(thread_id, crate::model::ThreadState::Processing)
            .await
            .unwrap();
        let turn = storage.create_turn(new_turn(thread_id)).await.unwrap();
        storage
            .update_turn_state(turn.id, TurnState::Processing)
            .await
            .unwrap();
        storage
            .create_tool_call(crate::model::NewToolCall {
                execution: None,
                turn_id: turn.id,
                agent_id: "test-agent".into(),
                call_id: "call-1".into(),
                tool: "shell".into(),
                arguments: "{}".into(),
                result: None,
                model_result: None,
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
        turn.id
    }

    fn stopped_reply(thread_id: Uuid, turn_id: Uuid) -> crate::model::AppendMessage {
        crate::model::AppendMessage {
            turn_id: Some(turn_id),
            ..crate::fixtures::append_message(
                thread_id,
                swage_core::Role::Assistant,
                "half a reply",
            )
        }
    }

    /// A stopped turn's reply, response, calls, ending and thread are
    /// written together, and the calls' settlement is stamped at the ending.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_stopped_turn_ends_with_its_reply_calls_and_thread_together() {
        use crate::store::{MessageStore, ThreadStore, ToolCallStore};
        let (storage, thread_id) = make_thread().await;
        let turn_id = processing_turn_with_a_started_call(&storage, thread_id).await;

        let ended = storage
            .end_turn(
                thread_id,
                turn_id,
                Some(stopped_reply(thread_id, turn_id)),
                Vec::new(),
                crate::model::TurnEnding::Cancelled,
            )
            .await
            .unwrap();

        assert_eq!(ended, TurnState::Cancelled);
        let turn = storage.get_turn(turn_id).await.unwrap().unwrap();
        assert_eq!(turn.state, TurnState::Cancelled);
        assert_eq!(turn.assistant_response.as_deref(), Some("half a reply"));
        let messages = storage.list_messages_by_thread(thread_id).await.unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].content, "half a reply");
        let calls = storage.list_tool_calls_by_turn(turn_id).await.unwrap();
        assert_eq!(
            calls[0].status.as_deref(),
            Some(crate::store::CANCELLED_TOOL_STATUS)
        );
        let settled_at: String = storage
            .with_conn(|conn| {
                conn.query_row("SELECT settled_at FROM tool_calls", [], |row| row.get(0))
            })
            .await
            .unwrap();
        assert_eq!(
            parse_dt(&settled_at).unwrap(),
            turn.completed_at.unwrap(),
            "the settlement is part of the ending"
        );
        let thread = ThreadStore::get(&storage, thread_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(thread.state, crate::model::ThreadState::Idle);
    }

    /// A turn shutdown interrupted before the Stop's write keeps that
    /// ending, and its calls are settled as interrupted, never as cancelled.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_stopped_turn_shutdown_ended_first_keeps_the_interruption() {
        use crate::store::ToolCallStore;
        let (storage, thread_id) = make_thread().await;
        let turn_id = processing_turn_with_a_started_call(&storage, thread_id).await;
        storage
            .interrupt_turn_for_shutdown(turn_id, "the gateway shut down")
            .await
            .unwrap();

        let ended = storage
            .end_turn(
                thread_id,
                turn_id,
                Some(stopped_reply(thread_id, turn_id)),
                Vec::new(),
                crate::model::TurnEnding::Cancelled,
            )
            .await
            .unwrap();

        assert_eq!(ended, TurnState::Interrupted);
        let turn = storage.get_turn(turn_id).await.unwrap().unwrap();
        assert_eq!(turn.state, TurnState::Interrupted);
        assert_eq!(turn.assistant_response.as_deref(), Some("half a reply"));
        let calls = storage.list_tool_calls_by_turn(turn_id).await.unwrap();
        assert_eq!(
            calls[0].status.as_deref(),
            Some(crate::store::INTERRUPTED_TOOL_STATUS)
        );
        assert_eq!(calls[0].execution, None);
    }

    /// An interrupted ending keeps its reason beside its reply, and settles
    /// the turn's calls as interrupted, in the same write.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_interrupted_turn_ends_with_its_reason_reply_and_calls() {
        use crate::store::{ThreadStore, ToolCallStore};
        let (storage, thread_id) = make_thread().await;
        let turn_id = processing_turn_with_a_started_call(&storage, thread_id).await;

        let ended = storage
            .end_turn(
                thread_id,
                turn_id,
                Some(stopped_reply(thread_id, turn_id)),
                Vec::new(),
                crate::model::TurnEnding::Interrupted("the gateway shut down".into()),
            )
            .await
            .unwrap();

        assert_eq!(ended, TurnState::Interrupted);
        let turn = storage.get_turn(turn_id).await.unwrap().unwrap();
        assert_eq!(turn.state, TurnState::Interrupted);
        assert_eq!(
            turn.failure_message.as_deref(),
            Some("the gateway shut down")
        );
        assert_eq!(turn.assistant_response.as_deref(), Some("half a reply"));
        let calls = storage.list_tool_calls_by_turn(turn_id).await.unwrap();
        assert_eq!(
            calls[0].status.as_deref(),
            Some(crate::store::INTERRUPTED_TOOL_STATUS)
        );
        let thread = ThreadStore::get(&storage, thread_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(thread.state, crate::model::ThreadState::Idle);
    }

    /// A shutdown ending marks a top-level turn waiting on a delegated child
    /// to resume, as `interrupt_turn_for_shutdown` does; an interruption for
    /// any other reason does not.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_shut_down_delegating_turn_is_marked_to_resume() {
        for (ending, resumes) in [
            (
                crate::model::TurnEnding::ShutDown("the gateway shut down".into()),
                true,
            ),
            (
                crate::model::TurnEnding::Interrupted("approval timed out".into()),
                false,
            ),
        ] {
            let (storage, thread_id) = make_thread().await;
            let turn_id = processing_turn_with_a_started_call(&storage, thread_id).await;
            storage
                .update_turn_state(turn_id, TurnState::Delegating)
                .await
                .unwrap();

            storage
                .end_turn(thread_id, turn_id, None, Vec::new(), ending.clone())
                .await
                .unwrap();

            let turn = storage.get_turn(turn_id).await.unwrap().unwrap();
            assert_eq!(turn.state, TurnState::Interrupted);
            assert_eq!(turn.resume_delegation, resumes, "{ending:?}");
        }
    }

    /// The calls of a turn overlap. While any waits for a helper the turn is
    /// waiting for one, and while a question of it is open it awaits that,
    /// whichever came first and whichever is over first.
    #[tokio::test(flavor = "multi_thread")]
    async fn overlapping_waits_and_questions_leave_each_other_be() {
        use TurnState::{AwaitingApproval, Delegating, Processing};
        #[derive(Clone, Copy)]
        enum Does {
            Waits,
            HasItsAnswer,
            Asks,
            IsAnswered,
        }
        use Does::*;
        let ways: [&[(Does, TurnState)]; 5] = [
            &[
                (Waits, Delegating),
                (Waits, Delegating),
                (HasItsAnswer, Delegating),
                (HasItsAnswer, Processing),
            ],
            &[
                (Waits, Delegating),
                (Asks, AwaitingApproval),
                (HasItsAnswer, AwaitingApproval),
                (IsAnswered, Processing),
            ],
            &[
                (Asks, AwaitingApproval),
                (Waits, AwaitingApproval),
                (IsAnswered, Delegating),
                (HasItsAnswer, Processing),
            ],
            &[
                (Waits, Delegating),
                (Waits, Delegating),
                (Asks, AwaitingApproval),
                (HasItsAnswer, AwaitingApproval),
                (IsAnswered, Delegating),
                (HasItsAnswer, Processing),
            ],
            &[(Asks, AwaitingApproval), (IsAnswered, Processing)],
        ];
        for steps in ways {
            for closes_after in 0..=steps.len() {
                let (storage, thread_id) = make_thread().await;
                let id = processing_turn_with_a_started_call(&storage, thread_id).await;
                let mut waits = 0;
                for (does, state) in &steps[..closes_after] {
                    match does {
                        Waits => {
                            waits += 1;
                            storage.begin_helper_wait(id).await
                        }
                        HasItsAnswer => {
                            waits -= 1;
                            storage.end_helper_wait(id).await
                        }
                        Asks => storage.update_turn_state(id, AwaitingApproval).await,
                        IsAnswered => storage.update_turn_state(id, Processing).await,
                    }
                    .unwrap();
                    let turn = storage.get_turn(id).await.unwrap().unwrap();
                    assert_eq!(turn.state, *state);
                    assert_eq!(turn.waits_for_helper(), waits > 0);
                }

                storage
                    .interrupt_turn_for_shutdown(id, "the gateway shut down")
                    .await
                    .unwrap();
                storage.begin_helper_wait(id).await.unwrap();
                storage.end_helper_wait(id).await.unwrap();
                let turn = storage.get_turn(id).await.unwrap().unwrap();
                assert_eq!(turn.state, TurnState::Interrupted);
                assert_eq!(turn.resume_delegation, waits > 0);
            }
        }
    }

    /// A write that fails part-way leaves none of the ending behind: the
    /// turn is still open for recovery, with no reply it does not report.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_stopped_turn_whose_ending_cannot_be_written_is_left_open() {
        use crate::store::{MessageStore, ThreadStore, ToolCallStore};
        let (storage, thread_id) = make_thread().await;
        let turn_id = processing_turn_with_a_started_call(&storage, thread_id).await;
        storage
            .with_conn(|conn| {
                conn.execute_batch(
                    "CREATE TRIGGER reject_idle BEFORE UPDATE OF state ON threads
                     BEGIN SELECT RAISE(FAIL, 'injected thread-write failure'); END;",
                )?;
                Ok(())
            })
            .await
            .unwrap();

        storage
            .end_turn(
                thread_id,
                turn_id,
                Some(stopped_reply(thread_id, turn_id)),
                Vec::new(),
                crate::model::TurnEnding::Cancelled,
            )
            .await
            .expect_err("the thread cannot be written");

        let turn = storage.get_turn(turn_id).await.unwrap().unwrap();
        assert_eq!(turn.state, TurnState::Processing);
        assert_eq!(turn.assistant_response, None);
        assert!(
            storage
                .list_messages_by_thread(thread_id)
                .await
                .unwrap()
                .is_empty()
        );
        let calls = storage.list_tool_calls_by_turn(turn_id).await.unwrap();
        assert_eq!(calls[0].status, None);
        let thread = ThreadStore::get(&storage, thread_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(thread.state, crate::model::ThreadState::Processing);
    }

    /// A step's told failure and its event are kept together or not at all.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_told_step_failure_is_kept_only_with_its_event() {
        let (storage, thread_id) = make_thread().await;
        let turn = storage.create_turn(new_turn(thread_id)).await.unwrap();
        let event = || crate::model::NewAuditEvent {
            id: Uuid::new_v4().to_string(),
            session_id: None,
            entity_kind: "turn_graph".into(),
            entity_id: "step".into(),
            event_kind: "turn_graph_step".into(),
            summary: "Turn graph step failed".into(),
            metadata: serde_json::json!({ "reported": true }),
        };
        let notice = crate::model::StepFailureTelling::Notice("the step broke".into());
        storage
            .record_told_step_failure(turn.id, &notice, event())
            .await
            .unwrap();
        storage
            .with_conn(|conn| {
                conn.execute_batch(
                    "CREATE TRIGGER reject_event BEFORE INSERT ON audit_events
                     BEGIN SELECT RAISE(FAIL, 'injected event-write failure'); END;",
                )?;
                Ok(())
            })
            .await
            .unwrap();
        storage
            .record_told_step_failure(turn.id, &notice, event())
            .await
            .expect_err("the event cannot be written");

        let kept = storage.get_turn(turn.id).await.unwrap().unwrap();
        assert_eq!(kept.step_failure_notices, vec!["the step broke".to_owned()]);
    }

    fn new_turn(thread_id: Uuid) -> NewTurn {
        NewTurn {
            thread_id,
            agent_id: "test-agent".to_string(),
            state: TurnState::Pending,
            user_input: None,
            parent_turn_id: None,
        }
    }

    /// A round's reasoning is kept in the order it came and read back by
    /// round; running the same round again replaces what it kept, and the
    /// reasoning goes with its turn.
    #[tokio::test(flavor = "multi_thread")]
    async fn provider_round_reasoning_is_kept_by_round_and_replaced_on_rerun() {
        use crate::store::ProviderRoundStore;
        use swage_core::{NativeReasoning, NativeReasoningFormat};

        let kept = |signature: &str| NativeReasoning {
            format: NativeReasoningFormat::AnthropicMessages,
            provider: "house".into(),
            model: "claude-test".into(),
            item: serde_json::json!({"type": "thinking", "thinking": "", "signature": signature}),
        };
        let (storage, thread_id) = make_thread().await;
        let turn = storage.create_turn(new_turn(thread_id)).await.unwrap();

        storage
            .record_provider_round_reply(
                turn.id,
                1,
                "Then.".into(),
                Some("Then.".into()),
                Vec::new(),
                vec![kept("b")],
            )
            .await
            .unwrap();
        storage
            .record_provider_round_reply(
                turn.id,
                0,
                "Stale.".into(),
                Some("".into()),
                Vec::new(),
                vec![kept("stale")],
            )
            .await
            .unwrap();
        storage
            .record_provider_round_reply(
                turn.id,
                0,
                "First.".into(),
                Some("First.".into()),
                Vec::new(),
                vec![kept("a1"), kept("a2")],
            )
            .await
            .unwrap();

        let listed = storage
            .list_provider_round_reasoning(turn.id)
            .await
            .unwrap();
        let read: Vec<(i64, &str)> = listed
            .iter()
            .map(|kept| {
                (
                    kept.round,
                    kept.reasoning.item["signature"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(read, [(0, "a1"), (0, "a2"), (1, "b")]);
        assert_eq!(listed[0].reasoning, kept("a1"));
        let texts: Vec<(i64, String, Option<String>)> = storage
            .list_provider_round_text(turn.id)
            .await
            .unwrap()
            .into_iter()
            .map(|kept| (kept.round, kept.text, kept.emitted_text))
            .collect();
        assert_eq!(
            texts,
            [
                (0, "First.".into(), Some("First.".into())),
                (1, "Then.".into(), Some("Then.".into())),
            ]
        );

        let turn_id = turn.id;
        storage
            .with_conn(move |conn| {
                conn.execute(
                    "DELETE FROM turns WHERE id=?1",
                    params![turn_id.to_string()],
                )
            })
            .await
            .unwrap();
        assert!(
            storage
                .list_provider_round_reasoning(turn.id)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            storage
                .list_provider_round_text(turn.id)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn provider_round_text_masks_registered_secrets_on_write() {
        use crate::store::{ProviderRoundStore, SecretStore};
        let (storage, thread_id) = make_thread().await;
        storage
            .registered_secret_values()
            .replace(vec!["top-secret-token-42".into()]);
        let turn = storage.create_turn(new_turn(thread_id)).await.unwrap();

        storage
            .record_provider_round_reply(
                turn.id,
                0,
                "Using top-secret-token-42 now.".into(),
                Some("Using top-secret-token-42 now.".into()),
                vec![crate::model::ReasoningPassage {
                    text: "Checking top-secret-token-42.".into(),
                    after_bytes: 0,
                }],
                Vec::new(),
            )
            .await
            .unwrap();

        let texts = storage.list_provider_round_text(turn.id).await.unwrap();
        assert_eq!(texts.len(), 1);
        assert_eq!(texts[0].text, "Using [REDACTED_SECRET] now.");
        assert_eq!(
            texts[0].reasoning.as_ref().unwrap()[0].text,
            "Checking [REDACTED_SECRET]."
        );
        assert_eq!(
            texts[0].emitted_text.as_deref(),
            Some("Using [REDACTED_SECRET] now.")
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn create_and_get_turn() {
        let (storage, thread_id) = make_thread().await;
        let turn = storage.create_turn(new_turn(thread_id)).await.unwrap();

        assert_eq!(turn.thread_id, thread_id);
        assert_eq!(turn.agent_id, "test-agent");
        assert_eq!(turn.state, TurnState::Pending);
        assert!(turn.completed_at.is_none());
        // Optional fields start as None on creation.
        assert!(turn.user_input.is_none());
        assert!(turn.assistant_response.is_none());
        assert!(turn.input_tokens.is_none());
        assert!(turn.output_tokens.is_none());

        let fetched = storage.get_turn(turn.id).await.unwrap().unwrap();
        assert_eq!(fetched.id, turn.id);
        assert_eq!(fetched.thread_id, thread_id);
        assert_eq!(fetched.agent_id, "test-agent");
        assert_eq!(fetched.state, TurnState::Pending);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn list_turns_ordered_by_created_at_asc() {
        let (storage, thread_id) = make_thread().await;

        let t1 = storage.create_turn(new_turn(thread_id)).await.unwrap();
        storage
            .update_turn_state(t1.id, TurnState::Completed)
            .await
            .unwrap();
        let t2 = storage.create_turn(new_turn(thread_id)).await.unwrap();

        let turns = storage.list_turns_by_thread(thread_id).await.unwrap();
        assert_eq!(turns.len(), 2);
        // Older turn first.
        assert!(turns[0].created_at <= turns[1].created_at);
        assert_eq!(turns[0].id, t1.id);
        assert_eq!(turns[1].id, t2.id);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn update_state_to_terminal_sets_completed_at() {
        let (storage, thread_id) = make_thread().await;
        let turn = storage.create_turn(new_turn(thread_id)).await.unwrap();

        storage
            .update_turn_state(turn.id, TurnState::Completed)
            .await
            .unwrap();

        let updated = storage.get_turn(turn.id).await.unwrap().unwrap();
        assert_eq!(updated.state, TurnState::Completed);
        // completed_at should be set for terminal states.
        assert!(updated.completed_at.is_some());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn update_state_non_terminal_does_not_set_completed_at() {
        let (storage, thread_id) = make_thread().await;
        let turn = storage.create_turn(new_turn(thread_id)).await.unwrap();

        // Transitioning to Processing (non-terminal) must leave completed_at unset.
        storage
            .update_turn_state(turn.id, TurnState::Processing)
            .await
            .unwrap();
        let updated = storage.get_turn(turn.id).await.unwrap().unwrap();
        assert_eq!(updated.state, TurnState::Processing);
        assert!(updated.completed_at.is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn find_in_progress_by_agent_filters_by_agent_id() {
        let (storage, session_id, thread_id) = make_session_thread().await;
        let topic_id = storage
            .get_session(session_id)
            .await
            .unwrap()
            .unwrap()
            .topic_id;
        let agent_b_thread_id = thread_in_new_session(&storage, topic_id, "agent-b").await;
        let completed_agent_a_thread_id =
            thread_in_new_session(&storage, topic_id, "agent-a").await;
        let approval_agent_a_thread_id = thread_in_new_session(&storage, topic_id, "agent-a").await;

        // Create turns for two different agents.
        let t1 = storage
            .create_turn(NewTurn {
                thread_id,
                agent_id: "agent-a".to_string(),
                state: TurnState::Pending,
                user_input: None,
                parent_turn_id: None,
            })
            .await
            .unwrap();
        let t2 = storage
            .create_turn(NewTurn {
                thread_id: agent_b_thread_id,
                agent_id: "agent-b".to_string(),
                state: TurnState::Pending,
                user_input: None,
                parent_turn_id: None,
            })
            .await
            .unwrap();
        // Advance t2 to Processing — still in-progress for agent-b.
        storage
            .update_turn_state(t2.id, TurnState::Processing)
            .await
            .unwrap();

        // Complete t3 for agent-a — must NOT appear in results.
        let t3 = storage
            .create_turn(NewTurn {
                thread_id: completed_agent_a_thread_id,
                agent_id: "agent-a".to_string(),
                state: TurnState::Pending,
                user_input: None,
                parent_turn_id: None,
            })
            .await
            .unwrap();
        storage
            .update_turn_state(t3.id, TurnState::Completed)
            .await
            .unwrap();

        // t4 for agent-a in AwaitingApproval — still active, must appear.
        let t4 = storage
            .create_turn(NewTurn {
                thread_id: approval_agent_a_thread_id,
                agent_id: "agent-a".to_string(),
                state: TurnState::Pending,
                user_input: None,
                parent_turn_id: None,
            })
            .await
            .unwrap();
        storage
            .update_turn_state(t4.id, TurnState::AwaitingApproval)
            .await
            .unwrap();

        // agent-a has two active turns (t1 pending, t4 awaiting approval).
        let a_results = storage.find_in_progress_by_agent("agent-a").await.unwrap();
        assert_eq!(a_results.len(), 2);
        let a_ids: Vec<_> = a_results.iter().map(|t| t.id).collect();
        assert!(a_ids.contains(&t1.id));
        assert!(a_ids.contains(&t4.id));

        // agent-b has one in-progress turn (t2 is processing).
        let b_results = storage.find_in_progress_by_agent("agent-b").await.unwrap();
        assert_eq!(b_results.len(), 1);
        assert_eq!(b_results[0].id, t2.id);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn update_response_persists_text() {
        let (storage, thread_id) = make_thread().await;
        let turn = storage.create_turn(new_turn(thread_id)).await.unwrap();

        // assistant_response is None on creation.
        assert!(
            storage
                .get_turn(turn.id)
                .await
                .unwrap()
                .unwrap()
                .assistant_response
                .is_none()
        );

        storage
            .update_response(turn.id, "The assistant replied.")
            .await
            .unwrap();

        let updated = storage.get_turn(turn.id).await.unwrap().unwrap();
        assert_eq!(
            updated.assistant_response.as_deref(),
            Some("The assistant replied.")
        );
    }

    /// A delegating turn's children are the turns that name it as parent,
    /// in creation order, wherever their threads are; a turn with none has
    /// none.
    #[tokio::test(flavor = "multi_thread")]
    async fn child_turns_list_by_parent_in_creation_order() {
        let (storage, session_id, parent_thread) = make_session_thread().await;
        let topic_id = storage
            .get_session(session_id)
            .await
            .unwrap()
            .unwrap()
            .topic_id;
        let parent = storage
            .create_turn(NewTurn {
                thread_id: parent_thread,
                agent_id: "test-agent".into(),
                state: TurnState::Delegating,
                user_input: Some("delegate".into()),
                parent_turn_id: None,
            })
            .await
            .unwrap();
        let mut children = Vec::new();
        for name in ["child-a", "child-b"] {
            let thread = thread_in_new_session(&storage, topic_id, name).await;
            children.push(
                storage
                    .create_turn(NewTurn {
                        thread_id: thread,
                        agent_id: name.into(),
                        state: TurnState::Processing,
                        user_input: Some("the task".into()),
                        parent_turn_id: Some(parent.id),
                    })
                    .await
                    .unwrap()
                    .id,
            );
        }
        let listed = storage.list_child_turns(parent.id).await.unwrap();
        assert_eq!(listed.iter().map(|t| t.id).collect::<Vec<_>>(), children);
        assert!(
            storage
                .list_child_turns(children[0])
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn create_turn_rejects_second_in_flight_turn_for_thread() {
        let (storage, thread_id) = make_thread().await;

        storage.create_turn(new_turn(thread_id)).await.unwrap();
        let result = storage.create_turn(new_turn(thread_id)).await;

        assert!(
            matches!(result, Err(StorageError::ConstraintViolation(_))),
            "expected unique in-flight turn constraint, got: {result:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn create_turn_allows_new_in_flight_after_terminal_turn() {
        let (storage, thread_id) = make_thread().await;

        let completed = storage.create_turn(new_turn(thread_id)).await.unwrap();
        storage
            .update_turn_state(completed.id, TurnState::Completed)
            .await
            .unwrap();

        let next = storage.create_turn(new_turn(thread_id)).await.unwrap();
        assert_eq!(next.thread_id, thread_id);
        assert_eq!(next.state, TurnState::Pending);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn update_tokens_persists_counts() {
        let (storage, thread_id) = make_thread().await;
        let turn = storage.create_turn(new_turn(thread_id)).await.unwrap();

        // Token counts are None on creation.
        let fresh = storage.get_turn(turn.id).await.unwrap().unwrap();
        assert!(fresh.input_tokens.is_none());
        assert!(fresh.output_tokens.is_none());

        storage.update_tokens(turn.id, 1024, 256).await.unwrap();

        let updated = storage.get_turn(turn.id).await.unwrap().unwrap();
        assert_eq!(updated.input_tokens, Some(1024));
        assert_eq!(updated.output_tokens, Some(256));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn cost_microcents_is_none_on_creation() {
        let (storage, thread_id) = make_thread().await;
        let turn = storage.create_turn(new_turn(thread_id)).await.unwrap();
        assert!(turn.cost_microcents.is_none());

        let fetched = storage.get_turn(turn.id).await.unwrap().unwrap();
        assert!(fetched.cost_microcents.is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn update_cost_persists_value() {
        let (storage, thread_id) = make_thread().await;
        let turn = storage.create_turn(new_turn(thread_id)).await.unwrap();

        storage
            .update_cost(turn.id, TurnCost::whole(1_050))
            .await
            .unwrap();

        let updated = storage.get_turn(turn.id).await.unwrap().unwrap();
        assert_eq!(updated.cost_microcents, Some(1_050));
        assert_eq!(updated.known_cost_microcents, Some(1_050));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_cost_known_in_part_has_no_total() {
        let (storage, thread_id) = make_thread().await;
        for known_microcents in [None, Some(30)] {
            let turn = storage.create_turn(new_turn(thread_id)).await.unwrap();
            storage
                .update_cost(
                    turn.id,
                    TurnCost {
                        known_microcents,
                        complete: false,
                    },
                )
                .await
                .unwrap();
            let updated = storage.get_turn(turn.id).await.unwrap().unwrap();
            assert_eq!(updated.cost_microcents, None);
            assert_eq!(updated.known_cost_microcents, known_microcents);
            storage
                .update_turn_state(turn.id, TurnState::Completed)
                .await
                .unwrap();
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn structured_output_is_none_on_creation() {
        let (storage, thread_id) = make_thread().await;
        let turn = storage.create_turn(new_turn(thread_id)).await.unwrap();
        // Freshly created turns have no structured output.
        assert!(turn.structured_output.is_none());

        let fetched = storage.get_turn(turn.id).await.unwrap().unwrap();
        assert!(fetched.structured_output.is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_turn_reads_back_the_boundary_its_dispatcher_settled_at() {
        let (storage, thread_id) = make_thread().await;
        let turn = storage.create_turn(new_turn(thread_id)).await.unwrap();
        assert_eq!(
            turn.execution_isolation, None,
            "a turn that has not settled its dispatcher names no boundary yet"
        );

        for isolation in [
            TurnIsolation::Isolated,
            TurnIsolation::SandboxDisabled,
            TurnIsolation::Degraded {
                reason: "bubblewrap_unavailable".into(),
            },
        ] {
            storage
                .record_turn_isolation(turn.id, &isolation)
                .await
                .unwrap();
            let read = storage.get_turn(turn.id).await.unwrap().unwrap();
            assert_eq!(read.execution_isolation, Some(isolation));
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn update_structured_output_persists_and_is_retrievable() {
        let (storage, thread_id) = make_thread().await;
        let turn = storage.create_turn(new_turn(thread_id)).await.unwrap();

        let output = serde_json::json!({"x": 1, "label": "ok"});
        storage
            .update_structured_output(turn.id, &output)
            .await
            .unwrap();

        let updated = storage.get_turn(turn.id).await.unwrap().unwrap();
        assert_eq!(updated.structured_output, Some(output));
    }

    /// A turn written after another stands after it in written order even
    /// where its clock read earlier.
    #[tokio::test(flavor = "multi_thread")]
    async fn turns_keep_the_order_they_were_written_in_when_the_clock_stepped_back() {
        let (storage, thread_id) = make_thread().await;
        let first = storage.create_turn(new_turn(thread_id)).await.unwrap();
        storage
            .update_turn_state(first.id, TurnState::Completed)
            .await
            .unwrap();
        let second = storage.create_turn(new_turn(thread_id)).await.unwrap();
        let stepped_back = (first.created_at - chrono::Duration::minutes(30)).to_rfc3339();
        let second_id = second.id;
        storage
            .with_conn(move |conn| {
                conn.execute(
                    "UPDATE turns SET created_at = ?1 WHERE id = ?2",
                    params![stepped_back, second_id.to_string()],
                )
            })
            .await
            .unwrap();
        let by_clock: Vec<Uuid> = storage
            .list_turns_by_thread(thread_id)
            .await
            .unwrap()
            .into_iter()
            .map(|turn| turn.id)
            .collect();
        assert_eq!(by_clock, [second.id, first.id]);
        assert_eq!(
            storage
                .list_turn_ids_in_written_order(thread_id)
                .await
                .unwrap(),
            [first.id, second.id]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_numeric_secret_in_structured_output_stays_valid_json() {
        let (storage, thread_id) = make_thread().await;
        storage
            .registered_secret_values()
            .replace(vec!["4938102".to_owned()]);
        let turn = storage.create_turn(new_turn(thread_id)).await.unwrap();
        storage
            .update_structured_output(turn.id, &serde_json::json!(4_938_102))
            .await
            .unwrap();
        assert_eq!(
            storage
                .get_turn(turn.id)
                .await
                .unwrap()
                .unwrap()
                .structured_output,
            Some(serde_json::json!(
                swage_core::secret_masking::REDACTED_SECRET
            )),
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn terminal_state_guard_prevents_overwrite() {
        let (storage, thread_id) = make_thread().await;
        let turn = storage.create_turn(new_turn(thread_id)).await.unwrap();

        // Transition to Interrupted (terminal).
        storage
            .update_turn_state(turn.id, TurnState::Interrupted)
            .await
            .unwrap();
        let interrupted = storage.get_turn(turn.id).await.unwrap().unwrap();
        assert_eq!(interrupted.state, TurnState::Interrupted);

        // Attempting to transition to Completed should be a silent no-op.
        storage
            .update_turn_state(turn.id, TurnState::Completed)
            .await
            .unwrap();
        let still_interrupted = storage.get_turn(turn.id).await.unwrap().unwrap();
        assert_eq!(
            still_interrupted.state,
            TurnState::Interrupted,
            "terminal state should not be overwritten"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn refused_and_incomplete_turns_reject_later_transitions() {
        let (storage, thread_id) = make_thread().await;
        let mut observed = Vec::new();
        let mut expected = Vec::new();
        for state in [TurnState::Refused, TurnState::Incomplete] {
            let turn = storage.create_turn(new_turn(thread_id)).await.unwrap();
            storage
                .update_turn_state(turn.id, state.clone())
                .await
                .unwrap();
            let settled = storage.get_turn(turn.id).await.unwrap().unwrap();
            for later_state in [TurnState::Completed, TurnState::Processing] {
                storage
                    .update_turn_state(turn.id, later_state)
                    .await
                    .unwrap();
                let retained = storage.get_turn(turn.id).await.unwrap().unwrap();
                observed.push((retained.state, retained.completed_at));
                expected.push((state.clone(), settled.completed_at));
            }
        }
        assert_eq!(
            observed, expected,
            "both terminal accounts must survive later writes"
        );
    }

    /// The delegated aggregate accumulates separately from the turn's own
    /// tokens: billing sums both, the context measure reads own alone, and
    /// which-child-spent-what stays on the child rows.
    #[tokio::test(flavor = "multi_thread")]
    async fn delegated_tokens_accumulate_beside_the_turns_own() {
        let (storage, thread_id) = make_thread().await;
        let parent = storage
            .create_turn(NewTurn {
                thread_id,
                agent_id: "test-agent".into(),
                state: TurnState::Processing,
                user_input: None,
                parent_turn_id: None,
            })
            .await
            .unwrap();
        assert!(parent.delegated_input_tokens.is_none(), "starts unset");

        storage.update_tokens(parent.id, 100, 40).await.unwrap();
        storage
            .add_delegated_tokens(parent.id, 500, 200)
            .await
            .unwrap();
        storage
            .add_delegated_tokens(parent.id, 30, 10)
            .await
            .unwrap();

        let read = storage.get_turn(parent.id).await.unwrap().unwrap();
        // The turn's own figures — the context measure's inputs — are
        // untouched by the children's spend.
        assert_eq!(read.input_tokens, Some(100));
        assert_eq!(read.output_tokens, Some(40));
        // The billing aggregate accumulated both children.
        assert_eq!(read.delegated_input_tokens, Some(530));
        assert_eq!(read.delegated_output_tokens, Some(210));
    }
}
