use async_trait::async_trait;
use chrono::{DateTime, Utc};
use rusqlite::{OptionalExtension, params};
use uuid::Uuid;

use swage_core::StorageError;

use crate::model::{
    GateConfig, GateDecision, LimitsChange, NewDeliveryRecord, NewSchedule, NewScheduleRun,
    Schedule, ScheduleCreator, ScheduleRun, ScheduleRunState, ScheduleRunUpdate, ScheduleScript,
    ScheduleTerms, ScheduleTrouble, ScriptRun, SessionPolicy, UpdateSchedule,
};
use crate::sqlite::SqliteStorage;
use crate::store::ScheduleStore;

const TERMINAL_RUN_STATES_SQL: &str =
    "'completed', 'completed_empty', 'failed', 'stopped', 'skipped'";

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

fn parse_optional_dt(s: Option<String>) -> rusqlite::Result<Option<DateTime<Utc>>> {
    s.map(|value| parse_dt(&value)).transpose()
}

fn parse_enum<T: std::str::FromStr<Err = String>>(
    column: usize,
    value: &str,
) -> rusqlite::Result<T> {
    value.parse().map_err(|error: String| {
        rusqlite::Error::FromSqlConversionFailure(
            column,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(std::io::ErrorKind::InvalidData, error)),
        )
    })
}

/// Reassemble the session policy from its flattened columns.
fn parse_session_policy(
    policy: &str,
    topic_id: Option<String>,
    agent_id: Option<String>,
    session_id: Option<String>,
) -> rusqlite::Result<SessionPolicy> {
    let invalid = |message: &str| {
        rusqlite::Error::FromSqlConversionFailure(
            5,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                message.to_string(),
            )),
        )
    };
    match policy {
        "fresh" => Ok(SessionPolicy::Fresh {
            topic_id: Some(parse_uuid(
                &topic_id.ok_or_else(|| invalid("fresh policy row is missing topic_id"))?,
            )?),
            agent_id: agent_id.ok_or_else(|| invalid("fresh policy row is missing agent_id"))?,
        }),
        "continuation" => Ok(SessionPolicy::Continuation {
            session_id: parse_uuid(
                &session_id
                    .ok_or_else(|| invalid("continuation policy row is missing session_id"))?,
            )?,
        }),
        other => Err(invalid(&format!("unknown session policy: {other}"))),
    }
}

/// Flatten the session policy into its column values.
fn session_policy_columns(
    policy: &SessionPolicy,
) -> (&'static str, Option<String>, Option<String>, Option<String>) {
    match policy {
        SessionPolicy::Fresh { topic_id, agent_id } => (
            "fresh",
            Some(
                topic_id
                    .expect("stored fresh policy has a scope id")
                    .to_string(),
            ),
            Some(agent_id.clone()),
            None,
        ),
        SessionPolicy::Continuation { session_id } => {
            ("continuation", None, None, Some(session_id.to_string()))
        }
    }
}

/// Reassemble schedule provenance from its flattened columns.
fn parse_creator(kind: &str, agent_id: Option<String>) -> rusqlite::Result<ScheduleCreator> {
    let invalid = |message: String| {
        rusqlite::Error::FromSqlConversionFailure(
            16,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                message,
            )),
        )
    };
    match kind {
        "user" => Ok(ScheduleCreator::User),
        "agent" => Ok(ScheduleCreator::Agent {
            agent_id: agent_id
                .ok_or_else(|| invalid("agent creator row is missing creator_agent_id".into()))?,
        }),
        other => Err(invalid(format!("unknown schedule creator: {other}"))),
    }
}

/// Flatten schedule provenance into its column values.
fn creator_columns(creator: &ScheduleCreator) -> (&'static str, Option<String>) {
    match creator {
        ScheduleCreator::User => ("user", None),
        ScheduleCreator::Agent { agent_id } => ("agent", Some(agent_id.clone())),
    }
}

fn gate_from_columns(
    model: Option<String>,
    criteria: Option<String>,
    observations: Option<String>,
) -> rusqlite::Result<Option<GateConfig>> {
    let Some(model) = model else {
        return Ok(None);
    };
    let observations = match observations {
        Some(json) => serde_json::from_str(&json).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                18,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?,
        None => Vec::new(),
    };
    Ok(Some(GateConfig {
        model,
        criteria,
        observations,
    }))
}

/// The gate's three columns from its config: model, criteria, and the
/// observations as a JSON array (absent when there are none).
fn gate_columns(gate: Option<&GateConfig>) -> (Option<String>, Option<String>, Option<String>) {
    match gate {
        Some(gate) => (
            Some(gate.model.clone()),
            gate.criteria.clone(),
            (!gate.observations.is_empty())
                .then(|| serde_json::to_string(&gate.observations).unwrap_or_else(|_| "[]".into())),
        ),
        None => (None, None, None),
    }
}

/// A gate decision is stored as three columns that are always written
/// together; a row with a verdict but no model (or vice versa) cannot be
/// produced through this module.
fn gate_decision_from_columns(
    column: usize,
    model: Option<String>,
    verdict: Option<String>,
    reasoning: Option<String>,
) -> rusqlite::Result<Option<GateDecision>> {
    match (model, verdict) {
        (Some(model), Some(verdict)) => Ok(Some(GateDecision {
            model,
            verdict: parse_enum(column, &verdict)?,
            reasoning: reasoning.unwrap_or_default(),
        })),
        _ => Ok(None),
    }
}

/// A value kept whole as JSON in one optional column.
fn json_from_column<T: serde::de::DeserializeOwned>(
    column: usize,
    json: Option<String>,
) -> rusqlite::Result<Option<T>> {
    json.map(|json| {
        serde_json::from_str(&json).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                column,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })
    })
    .transpose()
}

fn json_column<T: serde::Serialize>(value: Option<&T>) -> Result<Option<String>, StorageError> {
    value
        .map(|value| {
            serde_json::to_string(value)
                .map_err(|error| StorageError::QueryFailed(error.to_string()))
        })
        .transpose()
}

pub(super) const SCHEDULE_COLUMNS: &str = "id, message, status, kind, expression, session_policy, topic_id, \
     agent_id, session_id, delivery_json, gate_model, gate_criteria, next_run_at, last_run_at, \
     created_at, updated_at, creator_kind, creator_agent_id, gate_observations, \
     limits_handed_on_json, script_json, time_zone, times, times_left";

pub(super) fn get_schedule_in(
    conn: &rusqlite::Connection,
    id: Uuid,
) -> rusqlite::Result<Option<Schedule>> {
    conn.query_row(
        &format!("SELECT {SCHEDULE_COLUMNS} FROM schedules WHERE id = ?1"),
        params![id.to_string()],
        row_to_schedule,
    )
    .optional()
}

pub(super) fn row_to_schedule(row: &rusqlite::Row<'_>) -> rusqlite::Result<Schedule> {
    let id: String = row.get(0)?;
    let message: String = row.get(1)?;
    let status: String = row.get(2)?;
    let kind: String = row.get(3)?;
    let expression: String = row.get(4)?;
    let session_policy: String = row.get(5)?;
    let topic_id: Option<String> = row.get(6)?;
    let agent_id: Option<String> = row.get(7)?;
    let session_id: Option<String> = row.get(8)?;
    let delivery_json: String = row.get(9)?;
    let gate_model: Option<String> = row.get(10)?;
    let gate_criteria: Option<String> = row.get(11)?;
    let next_run_at: Option<String> = row.get(12)?;
    let last_run_at: Option<String> = row.get(13)?;
    let created_at: String = row.get(14)?;
    let updated_at: String = row.get(15)?;
    let creator_kind: String = row.get(16)?;
    let creator_agent_id: Option<String> = row.get(17)?;
    let gate_observations: Option<String> = row.get(18)?;
    let script: Option<String> = row.get(20)?;

    Ok(Schedule {
        id: parse_uuid(&id)?,
        message,
        status: parse_enum(2, &status)?,
        kind: parse_enum(3, &kind)?,
        expression,
        terms: ScheduleTerms {
            time_zone: row.get(21)?,
            times: row.get(22)?,
            times_left: row.get(23)?,
        },
        session_policy: parse_session_policy(&session_policy, topic_id, agent_id, session_id)?,
        creator: parse_creator(&creator_kind, creator_agent_id)?,
        delivery_routing: serde_json::from_str(&delivery_json).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                9,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?,
        gate: gate_from_columns(gate_model, gate_criteria, gate_observations)?,
        limits_handed_on: super::optional_json(row, 19)?,
        script: json_from_column(20, script)?,
        next_run_at: parse_optional_dt(next_run_at)?,
        last_run_at: parse_optional_dt(last_run_at)?,
        created_at: parse_dt(&created_at)?,
        updated_at: parse_dt(&updated_at)?,
    })
}

const SCHEDULE_RUN_COLUMNS: &str = "id, schedule_id, trigger_kind, state, skip_reason, \
     due_at, session_id, turn_id, gate_model, gate_verdict, gate_reasoning, output_text, \
     error_message, created_at, started_at, completed_at, script_json, sending_notice, \
     delivery_interruption, instructions, delivery_json";

fn row_to_schedule_run(row: &rusqlite::Row<'_>) -> rusqlite::Result<ScheduleRun> {
    let id: String = row.get(0)?;
    let schedule_id: String = row.get(1)?;
    let trigger_kind: String = row.get(2)?;
    let state: String = row.get(3)?;
    let skip_reason: Option<String> = row.get(4)?;
    let due_at: Option<String> = row.get(5)?;
    let session_id: Option<String> = row.get(6)?;
    let turn_id: Option<String> = row.get(7)?;
    let gate_model: Option<String> = row.get(8)?;
    let gate_verdict: Option<String> = row.get(9)?;
    let gate_reasoning: Option<String> = row.get(10)?;
    let output_text: Option<String> = row.get(11)?;
    let error_message: Option<String> = row.get(12)?;
    let created_at: String = row.get(13)?;
    let started_at: Option<String> = row.get(14)?;
    let completed_at: Option<String> = row.get(15)?;
    let script: Option<String> = row.get(16)?;
    let instructions: Option<String> = row.get(19)?;
    let delivery_json: Option<String> = row.get(20)?;

    Ok(ScheduleRun {
        id: parse_uuid(&id)?,
        schedule_id: parse_uuid(&schedule_id)?,
        trigger: parse_enum(2, &trigger_kind)?,
        state: parse_enum(3, &state)?,
        skip_reason: skip_reason
            .as_deref()
            .map(|value| parse_enum(4, value))
            .transpose()?,
        due_at: parse_optional_dt(due_at)?,
        session_id: session_id.as_deref().map(parse_uuid).transpose()?,
        turn_id: turn_id.as_deref().map(parse_uuid).transpose()?,
        gate: gate_decision_from_columns(9, gate_model, gate_verdict, gate_reasoning)?,
        script: json_from_column(16, script)?,
        instructions,
        delivery_routing: json_from_column(20, delivery_json)?,
        output_text,
        sending_notice: row.get(17)?,
        delivery_interruption: row.get(18)?,
        error_message,
        created_at: parse_dt(&created_at)?,
        started_at: parse_optional_dt(started_at)?,
        completed_at: parse_optional_dt(completed_at)?,
    })
}

impl SqliteStorage {
    /// Mask what a script holds of a registered secret, as a schedule's
    /// message is masked.
    fn mask_script(&self, script: Option<&mut ScheduleScript>) {
        if let Some(script) = script {
            self.mask(&mut script.command);
        }
    }
}

fn serialise_json(value: &serde_json::Value) -> Result<String, StorageError> {
    serde_json::to_string(value).map_err(|error| StorageError::QueryFailed(error.to_string()))
}

fn serialise_optional_dt(value: Option<DateTime<Utc>>) -> Option<String> {
    value.map(|dt| dt.to_rfc3339())
}

fn no_delivery(tx: &rusqlite::Transaction<'_>, id: Uuid, reason: &str) -> rusqlite::Result<()> {
    super::delivery::insert_delivery_record(
        tx,
        NewDeliveryRecord {
            session_id: None,
            run_id: Some(id),
            turn_id: None,
            target: serde_json::json!({ "kind": "no_delivery" }),
            content: String::new(),
            status: "not_delivered".into(),
            error: Some(reason.to_owned()),
        },
    )?;
    Ok(())
}

fn insert_run(
    tx: &rusqlite::Transaction<'_>,
    run: NewScheduleRun,
) -> rusqlite::Result<ScheduleRun> {
    let run = if run.state.is_terminal() {
        run
    } else {
        // The caller's write holds the slot. An insert that fails for some
        // other reason must never be taken for an overlap.
        let busy = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM schedule_runs
             WHERE schedule_id = ?1 AND state IN ('pending', 'running'))",
            [run.schedule_id.to_string()],
            |row| row.get(0),
        )?;
        run.unless_busy(busy)
    };
    let id = Uuid::new_v4();
    let now = Utc::now();
    let created_at = now.to_rfc3339();
    let (instructions, delivery_json) = match (run.instructions, run.delivery_routing) {
        (Some(instructions), Some(routing)) => (
            Some(instructions),
            Some(
                serde_json::to_string(&routing)
                    .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?,
            ),
        ),
        (instructions, routing) => {
            let from_schedule: Option<(String, String)> = tx
                .query_row(
                    "SELECT message, delivery_json FROM schedules WHERE id = ?1",
                    params![run.schedule_id.to_string()],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            let routing_json = routing
                .map(|value| {
                    serde_json::to_string(&value)
                        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))
                })
                .transpose()?;
            (
                instructions.or_else(|| from_schedule.as_ref().map(|(msg, _)| msg.clone())),
                routing_json.or_else(|| from_schedule.map(|(_, routing)| routing)),
            )
        }
    };
    let inserted = tx.query_row(
        &format!(
            "INSERT INTO schedule_runs
             (id, schedule_id, trigger_kind, state, skip_reason, due_at,
              error_message, created_at, completed_at, instructions, delivery_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
             RETURNING {SCHEDULE_RUN_COLUMNS}"
        ),
        params![
            id.to_string(),
            run.schedule_id.to_string(),
            run.trigger.to_string(),
            run.state.to_string(),
            run.skip_reason.map(|reason| reason.to_string()),
            serialise_optional_dt(run.due_at),
            &run.error_message,
            &created_at,
            run.state.is_terminal().then_some(&created_at),
            &instructions,
            &delivery_json,
        ],
        row_to_schedule_run,
    )?;
    if run.skip_reason == Some(crate::SkipReason::Overlap) {
        let reason = run
            .error_message
            .as_deref()
            .unwrap_or(NewScheduleRun::OVERLAP);
        super::audit::insert_audit_event_at(
            tx,
            crate::NewAuditEvent {
                id: Uuid::new_v4().to_string(),
                session_id: None,
                entity_kind: "schedule_run".into(),
                entity_id: id.to_string(),
                event_kind: "overlap_skip".into(),
                summary: "schedule run skipped: a previous run was still in flight".into(),
                metadata: serde_json::json!({"schedule_id": run.schedule_id, "cause": reason}),
            },
            now,
        )?;
        no_delivery(tx, id, reason)?;
    }

    Ok(inserted)
}

#[async_trait]
impl ScheduleStore for SqliteStorage {
    async fn create_schedule(&self, mut schedule: NewSchedule) -> Result<Schedule, StorageError> {
        self.mask(&mut schedule.message);
        self.mask_script(schedule.script.as_mut());
        let script_json = json_column(schedule.script.as_ref())?;
        let delivery_json = serialise_json(&schedule.delivery_routing)?;
        self.with_conn(move |conn| {
            let id = schedule.id;
            let now = Utc::now();
            let now_str = now.to_rfc3339();
            let (policy, topic_id, agent_id, session_id) =
                session_policy_columns(&schedule.session_policy);
            let (creator_kind, creator_agent_id) = creator_columns(&schedule.creator);
            let next_run_at = serialise_optional_dt(schedule.next_run_at);
            let last_run_at = serialise_optional_dt(schedule.last_run_at);
            let (gate_model, gate_criteria, gate_observations) =
                gate_columns(schedule.gate.as_ref());

            conn.execute(
                "INSERT INTO schedules
                 (id, message, status, kind, expression, session_policy, topic_id, agent_id,
                  session_id, creator_kind, creator_agent_id, delivery_json, gate_model,
                  gate_criteria, next_run_at, last_run_at, created_at, updated_at,
                  gate_observations, limits_handed_on_json, script_json, time_zone, times,
                  times_left)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16,
                  ?17, ?17, ?18, ?19, ?20, ?21, ?22, ?23)",
                params![
                    id.to_string(),
                    &schedule.message,
                    schedule.status.to_string(),
                    schedule.kind.to_string(),
                    &schedule.expression,
                    policy,
                    &topic_id,
                    &agent_id,
                    &session_id,
                    creator_kind,
                    &creator_agent_id,
                    &delivery_json,
                    &gate_model,
                    &gate_criteria,
                    &next_run_at,
                    &last_run_at,
                    &now_str,
                    &gate_observations,
                    super::json_text(schedule.limits_handed_on.as_ref()),
                    &script_json,
                    &schedule.terms.time_zone,
                    schedule.terms.times,
                    schedule.terms.times_left,
                ],
            )?;

            Ok(Schedule {
                id,
                message: schedule.message,
                status: schedule.status,
                kind: schedule.kind,
                expression: schedule.expression,
                terms: schedule.terms,
                session_policy: schedule.session_policy,
                creator: schedule.creator,
                delivery_routing: schedule.delivery_routing,
                gate: schedule.gate,
                limits_handed_on: schedule.limits_handed_on,
                script: schedule.script,
                next_run_at: schedule.next_run_at,
                last_run_at: schedule.last_run_at,
                created_at: now,
                updated_at: now,
            })
        })
        .await
    }

    async fn get_schedule(&self, id: Uuid) -> Result<Option<Schedule>, StorageError> {
        self.with_conn(move |conn| {
            conn.query_row(
                &format!("SELECT {SCHEDULE_COLUMNS} FROM schedules WHERE id = ?1"),
                params![id.to_string()],
                row_to_schedule,
            )
            .optional()
        })
        .await
    }

    async fn list_schedules(&self) -> Result<Vec<Schedule>, StorageError> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {SCHEDULE_COLUMNS} FROM schedules ORDER BY created_at ASC"
            ))?;
            let rows = stmt.query_map([], row_to_schedule)?;
            rows.collect()
        })
        .await
    }

    async fn list_due_schedules(&self, now: DateTime<Utc>) -> Result<Vec<Schedule>, StorageError> {
        let now = now.to_rfc3339();
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {SCHEDULE_COLUMNS} FROM schedules
                 WHERE status = 'active' AND next_run_at IS NOT NULL AND next_run_at <= ?1
                 ORDER BY next_run_at ASC, created_at ASC"
            ))?;
            let rows = stmt.query_map(params![&now], row_to_schedule)?;
            rows.collect()
        })
        .await
    }

    async fn update_schedule(
        &self,
        id: Uuid,
        mut update: UpdateSchedule,
    ) -> Result<Schedule, StorageError> {
        self.mask_option(&mut update.message);
        if let Some(script) = &mut update.script {
            self.mask_script(script.as_mut());
        }
        // Apply only the fields the caller supplied. Expanding a partial
        // update from a previously-read row would let an operator edit write
        // stale lifecycle values over a scheduler tick that landed between
        // the read and this statement.
        let message_set = update.message.is_some();
        let kind_set = update.kind.is_some();
        let expression_set = update.expression.is_some();
        let terms_set = update.terms.is_some();
        let delivery_set = update.delivery_routing.is_some();
        let gate_set = update.gate.is_some();
        let script_set = update.script.is_some();
        let last_run_set = update.last_run_at.is_some();

        let message = update.message.take();
        let kind = update.kind.map(|kind| kind.to_string());
        let expression = update.expression.take();
        let terms = update.terms.take().unwrap_or_default();
        let delivery_json = update
            .delivery_routing
            .as_ref()
            .map(serialise_json)
            .transpose()?;
        let gate = update.gate.take().flatten();
        let (gate_model, gate_criteria, gate_observations) = gate_columns(gate.as_ref());
        let limits_set = update.limits_handed_on.is_some();
        let limits = match &update.limits_handed_on {
            Some(LimitsChange::Hold { to, .. }) => super::json_text(Some(to)),
            Some(LimitsChange::Lift) | None => None,
        };
        let script_json = json_column(update.script.take().flatten().as_ref())?;
        let last_run_at = update.last_run_at.map(serialise_optional_dt);
        let id_text = id.to_string();

        self.with_conn(move |conn| {
            super::secret::keep_ends_reached(conn, Utc::now())?;
            let tx = conn.unchecked_transaction()?;
            let Some(before) = get_schedule_in(&tx, id)? else {
                return Ok(Err(StorageError::NotFound {
                    entity: "Schedule".into(),
                    id: id_text,
                }));
            };
            let updated_at = match update.next_revision(&before) {
                Ok(at) => at,
                Err(error) => return Ok(Err(error)),
            };
            update.apply_resume();
            let status_set = update.status.is_some();
            let next_run_set = update.next_run_at.is_some();
            let status = update.status.map(|status| status.to_string());
            let next_run_at = update.next_run_at.map(serialise_optional_dt);
            tx.execute(
                "UPDATE schedules
                 SET message = CASE WHEN ?1 THEN ?2 ELSE message END,
                     status = CASE WHEN ?3 THEN ?4 ELSE status END,
                     kind = CASE WHEN ?5 THEN ?6 ELSE kind END,
                     expression = CASE WHEN ?7 THEN ?8 ELSE expression END,
                     delivery_json = CASE WHEN ?9 THEN ?10 ELSE delivery_json END,
                     gate_model = CASE WHEN ?11 THEN ?12 ELSE gate_model END,
                     gate_criteria = CASE WHEN ?11 THEN ?13 ELSE gate_criteria END,
                     gate_observations = CASE WHEN ?11 THEN ?20 ELSE gate_observations END,
                     limits_handed_on_json = CASE WHEN ?21 THEN ?22 ELSE limits_handed_on_json END,
                     script_json = CASE WHEN ?23 THEN ?24 ELSE script_json END,
                     time_zone = CASE WHEN ?25 THEN ?26 ELSE time_zone END,
                     times = CASE WHEN ?25 THEN ?27 ELSE times END,
                     times_left = CASE WHEN ?25 THEN ?28 ELSE times_left END,
                     next_run_at = CASE WHEN ?14 THEN ?15 ELSE next_run_at END,
                     last_run_at = CASE WHEN ?16 THEN ?17 ELSE last_run_at END,
                     updated_at = ?18
                 WHERE id = ?19",
                params![
                    message_set,
                    &message,
                    status_set,
                    &status,
                    kind_set,
                    &kind,
                    expression_set,
                    &expression,
                    delivery_set,
                    &delivery_json,
                    gate_set,
                    &gate_model,
                    &gate_criteria,
                    next_run_set,
                    &next_run_at,
                    last_run_set,
                    &last_run_at,
                    updated_at.to_rfc3339(),
                    &id_text,
                    &gate_observations,
                    limits_set,
                    &limits,
                    script_set,
                    &script_json,
                    terms_set,
                    &terms.time_zone,
                    terms.times,
                    terms.times_left,
                ],
            )?;
            let after = get_schedule_in(&tx, id)?.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
            if let Some(event) = update.beside {
                super::audit::insert_audit_event_at(&tx, event, updated_at)?;
            }
            if let Some(audit) = update.audit {
                super::audit::insert_audit_event_at(&tx, audit(&before, &after), updated_at)?;
            }
            tx.commit()?;
            Ok(Ok(after))
        })
        .await?
    }

    async fn delete_schedule(&self, id: Uuid) -> Result<bool, StorageError> {
        self.with_conn(move |conn| {
            let affected = conn.execute(
                "DELETE FROM schedules WHERE id = ?1",
                params![id.to_string()],
            )?;
            Ok(affected > 0)
        })
        .await
    }

    async fn delete_schedule_at_revision(
        &self,
        id: Uuid,
        expected_updated_at: DateTime<Utc>,
    ) -> Result<bool, StorageError> {
        let id_text = id.to_string();
        let outcome = self
            .with_conn(move |conn| {
                let tx = conn.unchecked_transaction()?;
                let Some(current) = get_schedule_in(&tx, id)? else {
                    return Ok(Some(false));
                };
                if current.updated_at != expected_updated_at {
                    return Ok(None);
                }
                let affected =
                    tx.execute("DELETE FROM schedules WHERE id = ?1", params![&id_text])?;
                tx.commit()?;
                Ok(Some(affected > 0))
            })
            .await?;
        outcome.ok_or_else(|| StorageError::Superseded {
            entity: "schedule".into(),
        })
    }

    async fn claim_due_schedule(
        &self,
        id: Uuid,
        expected_updated_at: DateTime<Utc>,
        now: DateTime<Utc>,
        next: Option<DateTime<Utc>>,
    ) -> Result<ScheduleRun, StorageError> {
        self.with_conn(move |conn| {
            let tx = conn.unchecked_transaction()?;
            // Check expiring logins before marking a one-off complete. Its
            // pending run must already exist when that status becomes visible.
            super::secret::keep_ends_reached(&tx, Utc::now())?;
            let Some(mut schedule) = get_schedule_in(&tx, id)? else {
                return Ok(Err(StorageError::NotFound {
                    entity: "Schedule".into(),
                    id: id.to_string(),
                }));
            };
            let due_at = match schedule.advance_due(expected_updated_at, now, next) {
                Ok(due_at) => due_at,
                Err(error) => return Ok(Err(error)),
            };
            let run = insert_run(
                &tx,
                NewScheduleRun::pending(id, crate::ScheduleRunTrigger::Tick, Some(due_at))
                    .with_authorised(schedule.message.clone(), schedule.delivery_routing.clone()),
            )?;
            // One skipped for a run still going is not one of those asked for.
            if !run.state.is_terminal() {
                schedule.count_run();
            }
            tx.execute(
                "UPDATE schedules SET status = ?2, last_run_at = ?3, next_run_at = ?4,
                     updated_at = ?5, times_left = ?6
                 WHERE id = ?1",
                params![
                    id.to_string(),
                    schedule.status.to_string(),
                    now.to_rfc3339(),
                    serialise_optional_dt(schedule.next_run_at),
                    schedule.updated_at.to_rfc3339(),
                    schedule.terms.times_left
                ],
            )?;
            tx.commit()?;
            Ok(Ok(run))
        })
        .await?
    }

    async fn create_schedule_run(&self, run: NewScheduleRun) -> Result<ScheduleRun, StorageError> {
        self.with_conn(move |conn| {
            let tx = conn.unchecked_transaction()?;
            super::secret::keep_ends_reached(&tx, Utc::now())?;
            if get_schedule_in(&tx, run.schedule_id)?.is_none() {
                return Ok(Err(StorageError::NotFound {
                    entity: "Schedule".into(),
                    id: run.schedule_id.to_string(),
                }));
            }
            let created = insert_run(&tx, run)?;
            if created.trigger != crate::ScheduleRunTrigger::Tick {
                tx.execute(
                    "UPDATE schedules SET last_run_at = ?2 WHERE id = ?1",
                    params![
                        created.schedule_id.to_string(),
                        created.created_at.to_rfc3339()
                    ],
                )?;
            }
            tx.commit()?;
            Ok(Ok(created))
        })
        .await?
    }

    async fn get_schedule_run(&self, id: Uuid) -> Result<Option<ScheduleRun>, StorageError> {
        self.with_conn(move |conn| {
            conn.query_row(
                &format!("SELECT {SCHEDULE_RUN_COLUMNS} FROM schedule_runs WHERE id = ?1"),
                params![id.to_string()],
                row_to_schedule_run,
            )
            .optional()
        })
        .await
    }

    async fn schedule_at_work(&self, session_id: Uuid) -> Result<Option<Uuid>, StorageError> {
        self.with_conn(move |conn| {
            conn.query_row(
                &format!(
                    "SELECT MIN(runs.schedule_id) FROM schedule_runs AS runs
                     JOIN turns ON turns.id = runs.turn_id
                     JOIN threads ON threads.id = turns.thread_id
                     WHERE threads.session_id = ?1 AND runs.state = 'running'
                       AND turns.state IN {}
                     HAVING COUNT(DISTINCT runs.schedule_id) = 1",
                    super::turn::LIVE_TURN_STATES
                ),
                params![session_id.to_string()],
                |row| row.get::<_, String>(0),
            )
            .optional()?
            .map(|id| {
                Uuid::parse_str(&id).map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(
                        0,
                        rusqlite::types::Type::Text,
                        Box::new(error),
                    )
                })
            })
            .transpose()
        })
        .await
    }

    async fn schedule_runs_of_turn(&self, turn_id: Uuid) -> Result<Vec<ScheduleRun>, StorageError> {
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {SCHEDULE_RUN_COLUMNS} FROM schedule_runs
                 WHERE turn_id = ?1 ORDER BY created_at ASC"
            ))?;
            let rows = stmt.query_map(params![turn_id.to_string()], row_to_schedule_run)?;
            rows.collect()
        })
        .await
    }

    async fn list_schedule_runs(
        &self,
        schedule_id: Uuid,
    ) -> Result<Vec<ScheduleRun>, StorageError> {
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {SCHEDULE_RUN_COLUMNS} FROM schedule_runs
                 WHERE schedule_id = ?1 ORDER BY created_at ASC"
            ))?;
            let rows = stmt.query_map(params![schedule_id.to_string()], row_to_schedule_run)?;
            rows.collect()
        })
        .await
    }

    async fn latest_script_run(
        &self,
        schedule_id: Uuid,
    ) -> Result<Option<ScriptRun>, StorageError> {
        self.with_conn(move |conn| {
            let script = conn
                .query_row(
                    "SELECT script_json FROM schedule_runs
                     WHERE schedule_id = ?1 AND script_json IS NOT NULL
                     ORDER BY created_at DESC LIMIT 1",
                    params![schedule_id.to_string()],
                    |row| row.get::<_, String>(0),
                )
                .optional()?;
            json_from_column(0, script)
        })
        .await
    }

    async fn update_schedule_run(
        &self,
        id: Uuid,
        mut update: ScheduleRunUpdate,
    ) -> Result<(), StorageError> {
        // A secret may have been stored since the schedule was saved.
        self.mask_script(update.script.as_mut().map(|run| &mut run.script));
        let script_json = json_column(update.script.as_ref())?;
        self.with_conn(move |conn| {
            let now = Utc::now().to_rfc3339();
            let state = update.state.map(|state| state.to_string());
            let skip_reason = update.skip_reason.map(|reason| reason.to_string());
            let session_id = update.session_id.map(|value| value.to_string());
            let turn_id = update.turn_id.map(|value| value.to_string());
            let (gate_model, gate_verdict, gate_reasoning) = match update.gate {
                Some(gate) => (
                    Some(gate.model),
                    Some(gate.verdict.to_string()),
                    Some(gate.reasoning),
                ),
                None => (None, None, None),
            };
            // Timestamps follow the state transition: entering Running
            // stamps started_at, any terminal state stamps completed_at.
            let started_at =
                matches!(update.state, Some(ScheduleRunState::Running)).then(|| now.clone());
            let completed_at = update
                .state
                .is_some_and(ScheduleRunState::is_terminal)
                .then_some(now);

            // Deleting the conversation and the task carrying the run can
            // both reach an ending. Only the first gets to account for it.
            let tx = conn.unchecked_transaction()?;
            let changed = tx.execute(
                "UPDATE schedule_runs
                 SET state = COALESCE(?1, state),
                     skip_reason = COALESCE(?2, skip_reason),
                     session_id = COALESCE(?3, session_id),
                     turn_id = COALESCE(?4, turn_id),
                     gate_model = COALESCE(?5, gate_model),
                     gate_verdict = COALESCE(?6, gate_verdict),
                     gate_reasoning = COALESCE(?7, gate_reasoning),
                     output_text = COALESCE(?8, output_text),
                     error_message = COALESCE(?9, error_message),
                     started_at = COALESCE(?10, started_at),
                     completed_at = COALESCE(?11, completed_at),
                     script_json = COALESCE(?13, script_json),
                     delivery_interruption = COALESCE(?14, delivery_interruption)
                 WHERE id = ?12 AND state IN ('pending', 'running')",
                params![
                    &state,
                    &skip_reason,
                    &session_id,
                    &turn_id,
                    &gate_model,
                    &gate_verdict,
                    &gate_reasoning,
                    &update.output_text,
                    &update.error_message,
                    &started_at,
                    &completed_at,
                    id.to_string(),
                    &script_json,
                    &update.delivery_interruption,
                ],
            )?;
            if changed > 0
                && let Some(reason) = update.no_delivery
            {
                no_delivery(&tx, id, &reason)?;
            }
            tx.commit()?;
            Ok(())
        })
        .await
    }

    async fn requires_topic_agent(&self, id: Uuid) -> Result<bool, StorageError> {
        self.with_conn(move |conn| {
            conn.query_row(
                "SELECT requires_topic_agent FROM schedules WHERE id = ?1",
                params![id.to_string()],
                |row| row.get(0),
            )
            .optional()
            .map(Option::unwrap_or_default)
        })
        .await
    }

    async fn person_time_zone(&self) -> Result<Option<String>, StorageError> {
        self.with_conn(|conn| {
            conn.query_row("SELECT name FROM person_time_zone", [], |row| row.get(0))
                .optional()
        })
        .await
    }

    async fn set_person_time_zone(&self, name: &str) -> Result<(), StorageError> {
        let name = name.to_owned();
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO person_time_zone (id, name) VALUES (1, ?1)
                 ON CONFLICT (id) DO UPDATE SET name = excluded.name",
                params![name],
            )?;
            Ok(())
        })
        .await
    }

    async fn schedule_trouble_told(
        &self,
        id: Uuid,
        trouble: ScheduleTrouble,
    ) -> Result<bool, StorageError> {
        self.with_conn(move |conn| {
            conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM schedule_notices_sent WHERE schedule_id = ?1 AND trouble = ?2)",
                params![id.to_string(), trouble.to_string()],
                |row| row.get(0),
            )
        })
        .await
    }

    async fn begin_schedule_notice(
        &self,
        id: Uuid,
        trouble: ScheduleTrouble,
        reason: &str,
    ) -> Result<(), StorageError> {
        let reason = reason.to_owned();
        self.with_conn(move |conn| {
            conn.execute(
                "UPDATE schedule_runs SET active_notice = ?2, error_message = ?3 WHERE id = ?1",
                params![id.to_string(), trouble.to_string(), reason],
            )?;
            Ok(())
        })
        .await
    }

    async fn clear_schedule_trouble_told(
        &self,
        id: Uuid,
        trouble: ScheduleTrouble,
    ) -> Result<(), StorageError> {
        self.with_conn(move |conn| {
            let tx = conn.unchecked_transaction()?;
            let args = params![id.to_string(), trouble.to_string()];
            tx.execute(
                "DELETE FROM schedule_notices_sent WHERE schedule_id = ?1 AND trouble = ?2",
                args,
            )?;
            tx.execute(
                "UPDATE schedule_runs SET active_notice = NULL
                 WHERE schedule_id = ?1 AND active_notice = ?2",
                args,
            )?;
            tx.commit()
        })
        .await
    }

    async fn prune_schedule_runs(
        &self,
        now: DateTime<Utc>,
        max_age: std::time::Duration,
        max_per_schedule: u32,
    ) -> Result<u64, StorageError> {
        let cutoff = chrono::Duration::from_std(max_age)
            .map_err(|error| StorageError::QueryFailed(error.to_string()))
            .map(|duration| now - duration)?
            .to_rfc3339();
        let max_per_schedule = i64::from(max_per_schedule);

        self.with_conn(move |conn| {
            let sql = format!(
                "DELETE FROM schedule_runs
                 WHERE state IN ({terminal_states})
                   AND (
                       created_at < ?1
                       OR id IN (
                           SELECT id
                           FROM (
                               SELECT id,
                                      ROW_NUMBER() OVER (
                                          PARTITION BY schedule_id
                                          ORDER BY created_at DESC, id DESC
                                      ) AS rn
                               FROM schedule_runs
                               WHERE state IN ({terminal_states})
                           )
                           WHERE rn > ?2
                       )
                   )",
                terminal_states = TERMINAL_RUN_STATES_SQL,
            );
            let changed = conn.execute(&sql, params![&cutoff, max_per_schedule])?;
            Ok(changed as u64)
        })
        .await
    }

    async fn recover_incomplete_schedule_runs(
        &self,
        error_message: &str,
    ) -> Result<u64, StorageError> {
        let error_message = error_message.to_string();
        self.with_conn(move |conn| {
            let tx = conn.unchecked_transaction()?;
            super::delivery::settle_interrupted_sends(&tx)?;
            // A run whose brief still waits in the turn queue is left to its
            // drain.
            let ended = end_open_runs(
                &tx,
                "NOT EXISTS (SELECT 1 FROM turn_queue q WHERE q.schedule_run_id = schedule_runs.id)",
                [],
                &error_message,
            )?;
            tx.commit()?;
            Ok(ended)
        })
        .await
    }
}

/// Deleting a conversation must not leave a surviving schedule stuck or
/// erase its delivery history. Ordinary deliveries and those of schedules
/// going away with the conversation still cascade with it.
pub(super) fn before_conversations_deleted(
    tx: &rusqlite::Transaction<'_>,
    sessions: &str,
    id: Uuid,
    topic: Option<Uuid>,
) -> rusqlite::Result<()> {
    end_open_runs(
        tx,
        &format!("session_id IN ({sessions})"),
        params![id.to_string()],
        CONVERSATION_DELETED,
    )?;
    tx.execute(
        &format!(
            "UPDATE delivery_records SET session_id = NULL
             WHERE session_id IN ({sessions})
               AND run_id IN (
                   SELECT r.id FROM schedule_runs r JOIN schedules s ON s.id = r.schedule_id
                   WHERE (s.session_id IS NULL OR s.session_id NOT IN ({sessions}))
                     AND (?2 IS NULL OR s.topic_id IS NOT ?2)
               )"
        ),
        params![id.to_string(), topic.map(|id| id.to_string())],
    )?;
    Ok(())
}

/// Why a run ended whose conversation was deleted from under it.
pub(super) const CONVERSATION_DELETED: &str =
    "The conversation this run was working in was deleted.";

/// Whether a row of `schedule_runs` has sent all its output everywhere.
const ALL_SENT: &str = "(NOT sending_notice AND output_text IS NOT NULL
     AND EXISTS (SELECT 1 FROM schedule_deliveries WHERE run_id = schedule_runs.id)
     AND NOT EXISTS (SELECT 1 FROM schedule_deliveries
                     WHERE run_id = schedule_runs.id AND status NOT IN ('sent', 'not_sent')))";

/// End every open run `which` selects, for `reason`: as stopped where its
/// script was still running, and as failed otherwise. What a run had already
/// recorded says more than `reason` does: one whose output every destination
/// has was only yet to be marked completed, and one sending word of its own
/// failure, or whose turn had failed, keeps that failure as why it ended.
/// Leave each the no-delivery entry its history owes, unless its deliveries
/// already account for it. The caller's transaction holds both, so neither is there without
/// the other. `which` is a condition on `schedule_runs`, and `by` its
/// parameters. Returns how many runs it ended.
pub(super) fn end_open_runs(
    tx: &rusqlite::Transaction<'_>,
    which: &str,
    by: impl rusqlite::Params,
    reason: &str,
) -> rusqlite::Result<u64> {
    let open = tx
        .prepare(&format!(
            "SELECT id, EXISTS (SELECT 1 FROM delivery_records WHERE run_id = schedule_runs.id)
                 OR EXISTS (SELECT 1 FROM schedule_deliveries WHERE run_id = schedule_runs.id),
                 COALESCE(
                     (SELECT COALESCE(assistant_response, '') FROM turns
                      WHERE id = schedule_runs.turn_id AND state = 'completed'),
                     CASE WHEN json_extract(script_json, '$.result') = 'done'
                          THEN json_extract(script_json, '$.output') END
                 ),
                 COALESCE(
                     error_message,
                     (SELECT failure_message FROM turns
                      WHERE id = schedule_runs.turn_id AND state = 'failed')
                 )
             FROM schedule_runs
             WHERE state IN ('pending', 'running') AND {which}"
        ))?
        .query_map(by, |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, bool>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let now = Utc::now().to_rfc3339();
    for (run_id, accounted, output, failure) in &open {
        if !accounted
            && failure.is_none()
            && let Some(empty) = output.as_ref().filter(|text| text.trim().is_empty())
        {
            tx.execute(
                "UPDATE schedule_runs SET state = 'completed_empty', output_text = ?2,
                 completed_at = ?3 WHERE id = ?1",
                params![run_id, empty, now],
            )?;
            no_delivery(tx, parse_uuid(run_id)?, "the run wrote nothing to send")?;
            continue;
        }
        if !accounted {
            no_delivery(
                tx,
                parse_uuid(run_id)?,
                failure.as_deref().unwrap_or(reason),
            )?;
        }
        tx.execute(
            &format!(
                "UPDATE schedule_runs
             SET state = CASE
                     WHEN script_json IS NOT NULL
                          AND json_extract(script_json, '$.result') IS NULL
                     THEN 'stopped'
                     WHEN {ALL_SENT} THEN 'completed'
                     ELSE 'failed'
                 END,
                 error_message = CASE
                     WHEN {ALL_SENT} THEN NULL
                     ELSE ?4
                 END,
                 delivery_interruption = CASE WHEN NOT sending_notice AND output_text IS NOT NULL
                     AND NOT {ALL_SENT} THEN ?2 END,
                 completed_at = ?3,
                 -- A script still running for the run ends with it.
                 script_json = CASE
                     WHEN script_json IS NOT NULL
                          AND json_extract(script_json, '$.result') IS NULL
                     THEN json_set(script_json, '$.result', 'stopped', '$.ended_at', ?3)
                     ELSE script_json
                 END
             WHERE id = ?1"
            ),
            params![run_id, reason, now, failure.as_deref().unwrap_or(reason)],
        )?;
    }
    Ok(open.len() as u64)
}

#[cfg(test)]
mod tests {
    use crate::model::NewScheduleDeliveries;
    use crate::model::{
        GateObservation, GateVerdict, NewTopic, ScheduleKind, ScheduleRunTrigger, ScheduleStatus,
        ScriptFollowUp, ScriptResult, SkipReason,
    };
    use crate::store::{DeliveryStore, SessionStore, TopicStore};
    use swage_protocol::client::schedule::RunDeliveryStatus;

    use super::*;

    #[tokio::test(flavor = "multi_thread")]
    async fn a_gates_observations_are_stored_with_it_and_cleared_with_it() {
        let storage = SqliteStorage::in_memory().unwrap();
        let topic = storage.general_scope().await.unwrap();
        let created = storage
            .create_schedule(NewSchedule {
                id: Uuid::new_v4(),
                message: "Clear the inbox.".into(),
                status: ScheduleStatus::Active,
                kind: ScheduleKind::Interval,
                expression: "every 5 minutes".into(),
                terms: Default::default(),
                session_policy: SessionPolicy::Fresh {
                    topic_id: Some(topic.id),
                    agent_id: "gateway".into(),
                },
                creator: ScheduleCreator::User,
                delivery_routing: serde_json::json!({}),
                gate: Some(GateConfig {
                    model: "small".into(),
                    criteria: Some("Only when inbox/todo.txt has lines.".into()),
                    observations: vec![GateObservation::File {
                        path: "inbox/todo.txt".into(),
                    }],
                }),
                script: None,
                next_run_at: None,
                last_run_at: None,
                limits_handed_on: None,
            })
            .await
            .unwrap();
        let read = storage.get_schedule(created.id).await.unwrap().unwrap();
        assert_eq!(
            read.gate.as_ref().unwrap().observations,
            vec![GateObservation::File {
                path: "inbox/todo.txt".into()
            }]
        );

        storage
            .update_schedule(
                created.id,
                UpdateSchedule {
                    gate: Some(Some(GateConfig {
                        model: "small".into(),
                        criteria: None,
                        observations: Vec::new(),
                    })),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let read = storage.get_schedule(created.id).await.unwrap().unwrap();
        assert!(
            read.gate.as_ref().unwrap().observations.is_empty(),
            "a replaced gate carries only its own observations"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_script_is_stored_replaced_and_cleared_without_touching_the_gate() {
        let (storage, topic_id, _) = make_storage_with_session().await;
        let script = |command: &str| ScheduleScript {
            command: command.into(),
            then: ScriptFollowUp::WakeAgent,
            timeout_secs: Some(30),
            needs: Vec::new(),
        };
        let gate = GateConfig {
            model: "small".into(),
            criteria: None,
            observations: Vec::new(),
        };
        let id = storage
            .create_schedule(NewSchedule {
                gate: Some(gate.clone()),
                script: Some(script("./check.sh")),
                ..fresh_schedule(topic_id)
            })
            .await
            .unwrap()
            .id;
        let stored = || async { storage.get_schedule(id).await.unwrap().unwrap() };
        assert_eq!(stored().await.script, Some(script("./check.sh")));

        // An update that says nothing of the script leaves it.
        let update = |update: UpdateSchedule| storage.update_schedule(id, update);
        update(UpdateSchedule {
            message: Some("another instruction".into()),
            ..Default::default()
        })
        .await
        .unwrap();
        assert_eq!(stored().await.script, Some(script("./check.sh")));

        update(UpdateSchedule {
            script: Some(Some(script("./other.sh"))),
            ..Default::default()
        })
        .await
        .unwrap();
        assert_eq!(stored().await.script, Some(script("./other.sh")));

        update(UpdateSchedule {
            script: Some(None),
            ..Default::default()
        })
        .await
        .unwrap();
        assert_eq!(stored().await.script, None);
        assert_eq!(stored().await.gate, Some(gate));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_runs_script_is_recorded_as_it_starts_and_again_as_it_ends() {
        let (storage, topic_id, _) = make_storage_with_session().await;
        let schedule = storage
            .create_schedule(fresh_schedule(topic_id))
            .await
            .unwrap();
        assert_eq!(storage.latest_script_run(schedule.id).await.unwrap(), None);

        let run = |state| {
            let storage = &storage;
            async move {
                storage
                    .create_schedule_run(NewScheduleRun {
                        state,
                        ..NewScheduleRun::pending(schedule.id, ScheduleRunTrigger::Tick, None)
                    })
                    .await
                    .unwrap()
                    .id
            }
        };
        let started = ScriptRun {
            script: ScheduleScript {
                command: "./check.sh".into(),
                then: ScriptFollowUp::WakeAgent,
                timeout_secs: None,
                needs: Vec::new(),
            },
            started_at: Utc::now(),
            ended_at: None,
            result: None,
            exit_code: None,
            output: String::new(),
            errors: String::new(),
            problem: None,
        };
        let ended = ScriptRun {
            ended_at: Some(Utc::now()),
            result: Some(ScriptResult::NothingToDo),
            exit_code: Some(0),
            output: "nothing new".into(),
            ..started.clone()
        };
        let scripted = run(ScheduleRunState::Pending).await;
        for (record, state) in [(&started, None), (&ended, Some(ScheduleRunState::Skipped))] {
            storage
                .update_schedule_run(
                    scripted,
                    ScheduleRunUpdate {
                        state,
                        script: Some(record.clone()),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            let kept = storage.get_schedule_run(scripted).await.unwrap().unwrap();
            assert_eq!(kept.script.as_ref(), Some(record));
        }

        // A later run with no script of its own is not the latest script run.
        run(ScheduleRunState::Skipped).await;
        assert_eq!(
            storage.latest_script_run(schedule.id).await.unwrap(),
            Some(ended)
        );

        // A script still running when the process went down is not running
        // any more once the next one has recovered its run.
        let cut_off = run(ScheduleRunState::Pending).await;
        storage
            .update_schedule_run(
                cut_off,
                ScheduleRunUpdate {
                    script: Some(started.clone()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        storage
            .recover_incomplete_schedule_runs("gateway stopped")
            .await
            .unwrap();
        let recovered = storage
            .latest_script_run(schedule.id)
            .await
            .unwrap()
            .expect("the script that was cut off");
        assert_eq!(recovered.result, Some(ScriptResult::Stopped));
        assert!(recovered.ended_at.is_some());
        assert_eq!(recovered.script, started.script);
        let run = storage.get_schedule_run(cut_off).await.unwrap().unwrap();
        assert_eq!(run.state, ScheduleRunState::Stopped);
        assert_eq!(run.error_message.as_deref(), Some("gateway stopped"));
    }

    /// The trouble told of outlasts the runs that had it, and only its own
    /// end clears it.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_trouble_a_schedule_was_told_of_is_kept_with_it() {
        use crate::model::ScheduleTrouble::{AgentMissing, ScriptFailed};

        let (storage, topic_id, _) = make_storage_with_session().await;
        let id = storage
            .create_schedule(fresh_schedule(topic_id))
            .await
            .unwrap()
            .id;
        assert!(
            !storage
                .schedule_trouble_told(id, ScriptFailed)
                .await
                .unwrap()
        );

        // Word of the trouble gets to the one place it goes.
        let send_notice = async |run: Uuid| {
            let mut begun = storage
                .begin_schedule_deliveries(NewScheduleDeliveries {
                    run_id: run,
                    session_id: None,
                    turn_id: None,
                    targets: vec![serde_json::json!({ "kind": "webhook", "url": "http://a/" })],
                    withdrawn: Vec::new(),
                    content: "It went wrong".into(),
                    is_output: false,
                })
                .await
                .unwrap()
                .remove(0);
            begun.status = RunDeliveryStatus::Sent;
            storage
                .settle_schedule_delivery(&begun, None)
                .await
                .unwrap();
        };
        let told = async |trouble| storage.schedule_trouble_told(id, trouble).await.unwrap();
        let mut runs = Vec::new();
        for trouble in [ScriptFailed, AgentMissing] {
            let run = storage
                .create_schedule_run(NewScheduleRun {
                    state: ScheduleRunState::Failed,
                    ..NewScheduleRun::pending(id, ScheduleRunTrigger::Manual, None)
                })
                .await
                .unwrap();
            storage
                .begin_schedule_notice(run.id, trouble, "why")
                .await
                .unwrap();
            assert!(!told(trouble).await);
            send_notice(run.id).await;
            runs.push(run.id);
        }
        let [failed, missing] = runs[..] else {
            unreachable!()
        };
        for retry in [missing, failed, missing] {
            send_notice(retry).await;
            assert!(told(ScriptFailed).await && told(AgentMissing).await);
        }
        storage
            .clear_schedule_trouble_told(id, AgentMissing)
            .await
            .unwrap();
        send_notice(missing).await;
        assert!(!told(AgentMissing).await && told(ScriptFailed).await);
        storage
            .clear_schedule_trouble_told(id, ScriptFailed)
            .await
            .unwrap();
        send_notice(failed).await;
        assert!(!told(ScriptFailed).await);
    }

    /// A run cut off before it could be marked ended is ended by what its
    /// receipts say.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_run_cut_off_as_it_ends_is_recovered_from_what_it_had_recorded() {
        let (storage, topic_id, _) = make_storage_with_session().await;
        let mut ended = Vec::new();
        for (is_output, answers) in [
            (true, [RunDeliveryStatus::Sent, RunDeliveryStatus::NotSent]),
            (true, [RunDeliveryStatus::Sent, RunDeliveryStatus::Failed]),
            (true, [RunDeliveryStatus::Sent, RunDeliveryStatus::Sending]),
            (false, [RunDeliveryStatus::Sent, RunDeliveryStatus::Sent]),
        ] {
            let schedule = storage
                .create_schedule(fresh_schedule(topic_id))
                .await
                .unwrap()
                .id;
            let run = storage
                .create_schedule_run(NewScheduleRun::pending(
                    schedule,
                    ScheduleRunTrigger::Tick,
                    None,
                ))
                .await
                .unwrap()
                .id;
            if !is_output {
                storage
                    .begin_schedule_notice(
                        run,
                        crate::model::ScheduleTrouble::ScriptFailed,
                        "The script failed.",
                    )
                    .await
                    .unwrap();
            }
            let begun = storage
                .begin_schedule_deliveries(NewScheduleDeliveries {
                    run_id: run,
                    session_id: None,
                    turn_id: None,
                    targets: vec![
                        serde_json::json!({ "kind": "webhook", "url": "http://a/" }),
                        serde_json::json!({ "kind": "webhook", "url": "http://b/" }),
                    ],
                    withdrawn: Vec::new(),
                    content: "said".into(),
                    is_output,
                })
                .await
                .unwrap();
            for (mut delivery, answer) in begun.into_iter().zip(answers) {
                delivery.status = answer;
                if answer == RunDeliveryStatus::Sending {
                    assert!(
                        storage
                            .record_schedule_progress(&delivery, true)
                            .await
                            .unwrap()
                    );
                } else {
                    storage
                        .settle_schedule_delivery(&delivery, None)
                        .await
                        .unwrap();
                }
            }
            ended.push(run);
        }

        storage
            .recover_incomplete_schedule_runs("Swage stopped.")
            .await
            .unwrap();

        let mut outcomes = Vec::new();
        for run in &ended {
            let run = storage.get_schedule_run(*run).await.unwrap().unwrap();
            outcomes.push((run.state, run.error_message));
        }
        assert_eq!(
            outcomes,
            [
                (ScheduleRunState::Completed, None),
                (ScheduleRunState::Failed, Some("Swage stopped.".into())),
                (ScheduleRunState::Failed, Some("Swage stopped.".into())),
                (ScheduleRunState::Failed, Some("The script failed.".into())),
            ]
        );
        // An ended run begins no further part, and one asked for again does.
        let mut late = storage
            .list_run_deliveries(ended[1])
            .await
            .unwrap()
            .remove(1);
        late.status = RunDeliveryStatus::Sending;
        assert!(!storage.record_schedule_progress(&late, true).await.unwrap());
        assert!(
            storage
                .record_schedule_progress(&late, false)
                .await
                .unwrap()
        );
    }

    /// The latest run to have sent something is the one read, past a later
    /// one that sent nothing, and a run whose output has arrived is done.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_schedules_deliveries_are_read_by_run_and_settle_it() {
        let (storage, topic_id, _) = make_storage_with_session().await;
        let schedule = storage
            .create_schedule(fresh_schedule(topic_id))
            .await
            .unwrap();
        let mut runs = Vec::new();
        for (state, sends) in [
            (ScheduleRunState::Completed, true),
            (ScheduleRunState::Failed, true),
            (ScheduleRunState::Skipped, false),
        ] {
            let run = storage
                .create_schedule_run(NewScheduleRun::pending(
                    schedule.id,
                    ScheduleRunTrigger::Tick,
                    None,
                ))
                .await
                .unwrap();
            if sends {
                let new = NewScheduleDeliveries {
                    run_id: run.id,
                    session_id: None,
                    turn_id: None,
                    targets: vec![serde_json::json!({ "kind": "local_storage" })],
                    withdrawn: Vec::new(),
                    content: "said".into(),
                    is_output: true,
                };
                let begun = storage
                    .begin_schedule_deliveries(new.clone())
                    .await
                    .unwrap();
                assert_eq!(begun[0].status, RunDeliveryStatus::Waiting);
                // Beginning the same message anew keeps what is known.
                assert_eq!(storage.begin_schedule_deliveries(new).await.unwrap(), begun);
            }
            storage
                .update_schedule_run(
                    run.id,
                    ScheduleRunUpdate {
                        state: Some(state),
                        error_message: Some("why".into()),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            runs.push(run.id);
        }

        let latest = storage
            .list_latest_schedule_deliveries(schedule.id)
            .await
            .unwrap();
        assert_eq!(latest.len(), 1);
        assert_eq!(latest[0].run_id, runs[1]);
        let all = storage.list_schedule_deliveries(schedule.id).await.unwrap();
        assert_eq!(all.len(), 2);

        for mut delivery in all {
            delivery.status = RunDeliveryStatus::Sent;
            storage
                .settle_schedule_delivery(
                    &delivery,
                    Some(|deliveries| {
                        assert_eq!(deliveries[0].status, RunDeliveryStatus::Sent);
                        None
                    }),
                )
                .await
                .unwrap();
        }
        let delivered = storage.get_schedule_run(runs[1]).await.unwrap().unwrap();
        assert_eq!(delivered.state, ScheduleRunState::Completed);
        assert_eq!(delivered.error_message, None);
        assert_eq!(delivered.output_text.as_deref(), Some("said"));
        assert_eq!(storage.list_delivery_records().await.unwrap().len(), 2);
    }

    async fn make_storage_with_session() -> (SqliteStorage, Uuid, Uuid) {
        let storage = SqliteStorage::in_memory().unwrap();
        let topic = storage
            .create(NewTopic {
                name: "sched".into(),
                slug: "sched".into(),
            })
            .await
            .unwrap();
        let session = storage
            .create_session(crate::model::NewSession {
                ..crate::fixtures::new_session(topic.id)
            })
            .await
            .unwrap();
        (storage, topic.id, session.id)
    }

    fn fresh_schedule(topic_id: Uuid) -> NewSchedule {
        NewSchedule {
            id: Uuid::new_v4(),
            message: "run now".into(),
            status: ScheduleStatus::Active,
            kind: ScheduleKind::Interval,
            expression: "every 5 seconds".into(),
            terms: Default::default(),
            session_policy: SessionPolicy::Fresh {
                topic_id: Some(topic_id),
                agent_id: "gateway".into(),
            },
            creator: ScheduleCreator::User,
            delivery_routing: serde_json::json!({"store_local_output": true}),
            gate: None,
            script: None,
            next_run_at: Some(Utc::now()),
            last_run_at: None,
            limits_handed_on: None,
        }
    }

    async fn force_run_timestamp(storage: &SqliteStorage, run_id: Uuid, timestamp: DateTime<Utc>) {
        let value = timestamp.to_rfc3339();
        storage
            .with_conn(move |conn| {
                conn.execute(
                    "UPDATE schedule_runs
                     SET created_at = ?1, completed_at = COALESCE(completed_at, ?1)
                     WHERE id = ?2",
                    params![&value, run_id.to_string()],
                )?;
                Ok(())
            })
            .await
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn schedule_round_trips_both_session_policies_and_gate() {
        let (storage, topic_id, session_id) = make_storage_with_session().await;

        let fresh = storage
            .create_schedule(NewSchedule {
                id: Uuid::new_v4(),
                gate: Some(GateConfig {
                    model: "small".into(),
                    criteria: Some("only when the queue is non-empty".into()),
                    observations: Vec::new(),
                }),
                ..fresh_schedule(topic_id)
            })
            .await
            .unwrap();
        let continuation = storage
            .create_schedule(NewSchedule {
                message: "check in".into(),
                session_policy: SessionPolicy::Continuation { session_id },
                ..fresh_schedule(topic_id)
            })
            .await
            .unwrap();

        let fetched = storage.get_schedule(fresh.id).await.unwrap().unwrap();
        assert_eq!(
            fetched.session_policy,
            SessionPolicy::Fresh {
                topic_id: Some(topic_id),
                agent_id: "gateway".into()
            }
        );
        let gate = fetched.gate.expect("gate persisted");
        assert_eq!(gate.model, "small");
        assert_eq!(
            gate.criteria.as_deref(),
            Some("only when the queue is non-empty")
        );

        let fetched = storage
            .get_schedule(continuation.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            fetched.session_policy,
            SessionPolicy::Continuation { session_id }
        );
        assert!(fetched.gate.is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn creator_provenance_round_trips() {
        let (storage, topic_id, _) = make_storage_with_session().await;

        // fresh_schedule stamps User; an agent-created schedule carries the
        // agent id through storage unchanged.
        let user = storage
            .create_schedule(fresh_schedule(topic_id))
            .await
            .unwrap();
        let agent = storage
            .create_schedule(NewSchedule {
                creator: ScheduleCreator::Agent {
                    agent_id: "researcher".into(),
                },
                ..fresh_schedule(topic_id)
            })
            .await
            .unwrap();

        let fetched_user = storage.get_schedule(user.id).await.unwrap().unwrap();
        assert_eq!(fetched_user.creator, ScheduleCreator::User);

        let fetched_agent = storage.get_schedule(agent.id).await.unwrap().unwrap();
        assert_eq!(
            fetched_agent.creator,
            ScheduleCreator::Agent {
                agent_id: "researcher".into()
            }
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn due_query_only_returns_active_rows() {
        let (storage, topic_id, _) = make_storage_with_session().await;
        let due = storage
            .create_schedule(fresh_schedule(topic_id))
            .await
            .unwrap();
        storage
            .create_schedule(NewSchedule {
                status: ScheduleStatus::Paused,
                ..fresh_schedule(topic_id)
            })
            .await
            .unwrap();

        let due_schedules = storage.list_due_schedules(Utc::now()).await.unwrap();
        assert_eq!(due_schedules.len(), 1);
        assert_eq!(due_schedules[0].id, due.id);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn update_can_remove_the_gate() {
        let (storage, topic_id, _) = make_storage_with_session().await;
        let schedule = storage
            .create_schedule(NewSchedule {
                gate: Some(GateConfig {
                    model: "small".into(),
                    criteria: None,
                    observations: Vec::new(),
                }),
                ..fresh_schedule(topic_id)
            })
            .await
            .unwrap();

        let updated = storage
            .update_schedule(
                schedule.id,
                UpdateSchedule {
                    gate: Some(None),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(updated.gate.is_none());
        let fetched = storage.get_schedule(schedule.id).await.unwrap().unwrap();
        assert!(fetched.gate.is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn run_accumulates_gate_decision_skip_reason_and_state() {
        let (storage, topic_id, session_id) = make_storage_with_session().await;
        let schedule = storage
            .create_schedule(fresh_schedule(topic_id))
            .await
            .unwrap();
        let run = storage
            .create_schedule_run(NewScheduleRun::pending(
                schedule.id,
                ScheduleRunTrigger::Tick,
                Some(Utc::now()),
            ))
            .await
            .unwrap();
        assert_eq!(run.state, ScheduleRunState::Pending);

        storage
            .update_schedule_run(
                run.id,
                ScheduleRunUpdate {
                    state: Some(ScheduleRunState::Skipped),
                    skip_reason: Some(SkipReason::Gate),
                    gate: Some(GateDecision {
                        model: "small".into(),
                        verdict: GateVerdict::Skip,
                        reasoning: "nothing has changed since the last run".into(),
                    }),
                    session_id: Some(session_id),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        let fetched = storage.get_schedule_run(run.id).await.unwrap().unwrap();
        assert_eq!(fetched.state, ScheduleRunState::Skipped);
        assert_eq!(fetched.skip_reason, Some(SkipReason::Gate));
        assert_eq!(fetched.session_id, Some(session_id));
        let gate = fetched.gate.expect("gate decision persisted");
        assert_eq!(gate.verdict, GateVerdict::Skip);
        assert_eq!(gate.reasoning, "nothing has changed since the last run");
        assert!(
            fetched.completed_at.is_some(),
            "skipping is a terminal state and stamps completed_at"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_run_beside_an_open_one_is_recorded_as_skipped_for_it() {
        let (storage, topic_id, _) = make_storage_with_session().await;
        let schedule = storage
            .create_schedule(fresh_schedule(topic_id))
            .await
            .unwrap();

        // The first pending run claims the schedule's one in-flight slot.
        let first = storage
            .create_schedule_run(NewScheduleRun::pending(
                schedule.id,
                ScheduleRunTrigger::Tick,
                None,
            ))
            .await
            .unwrap();

        let second = storage
            .create_schedule_run(NewScheduleRun::pending(
                schedule.id,
                ScheduleRunTrigger::Manual,
                None,
            ))
            .await
            .unwrap();
        assert_eq!(second.state, ScheduleRunState::Skipped);
        assert_eq!(second.skip_reason, Some(SkipReason::Overlap));
        assert_eq!(second.trigger, ScheduleRunTrigger::Manual);
        // Nor can one skipped be opened beside it by any other write.
        let clash = storage
            .with_conn(move |conn| {
                conn.execute(
                    "UPDATE schedule_runs SET state = 'pending' WHERE id = ?1",
                    [second.id.to_string()],
                )
            })
            .await;
        assert!(
            matches!(clash, Err(StorageError::ConstraintViolation(_))),
            "a schedule has one open run at most, got {clash:?}"
        );

        // Once the first run finishes, the slot frees and a fresh run inserts.
        storage
            .update_schedule_run(
                first.id,
                ScheduleRunUpdate {
                    state: Some(ScheduleRunState::Completed),
                    output_text: Some("done".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let next = storage
            .create_schedule_run(NewScheduleRun::pending(
                schedule.id,
                ScheduleRunTrigger::Tick,
                None,
            ))
            .await
            .unwrap();
        assert_eq!(next.state, ScheduleRunState::Pending);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_run_of_a_schedule_that_has_gone_is_no_overlap() {
        let (storage, _, _) = make_storage_with_session().await;
        let gone = storage
            .create_schedule_run(NewScheduleRun::pending(
                Uuid::new_v4(),
                ScheduleRunTrigger::Manual,
                None,
            ))
            .await;
        assert!(
            matches!(gone, Err(StorageError::NotFound { .. })),
            "{gone:?}"
        );
    }

    /// Swage was not running at nine, and looks at ten: the run says which
    /// report it is, and so does one skipped for a run still going.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_run_keeps_when_it_was_due_apart_from_when_the_clock_took_it() {
        let (storage, topic_id, _) = make_storage_with_session().await;
        let nine = Utc::now() - chrono::Duration::hours(1);
        let mut schedule = storage
            .create_schedule(NewSchedule {
                next_run_at: Some(nine),
                ..fresh_schedule(topic_id)
            })
            .await
            .unwrap();
        for (due, state) in [
            (nine, ScheduleRunState::Pending),
            (
                nine + chrono::Duration::minutes(5),
                ScheduleRunState::Skipped,
            ),
        ] {
            let took = Utc::now();
            let run = storage
                .claim_due_schedule(
                    schedule.id,
                    schedule.updated_at,
                    took,
                    Some(nine + chrono::Duration::minutes(5)),
                )
                .await
                .unwrap();
            assert_eq!(run.due_at, Some(due));
            assert_eq!(run.state, state);
            assert!(run.created_at >= took);
            schedule = storage.get_schedule(schedule.id).await.unwrap().unwrap();
            assert_eq!(schedule.last_run_at, Some(took));
        }
    }

    /// "Three times and then stop" means three runs that went ahead: one
    /// skipped for a run still going is not among them.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_schedule_with_so_many_runs_is_finished_by_the_last_the_clock_starts() {
        let (storage, topic_id, _) = make_storage_with_session().await;
        let terms = ScheduleTerms {
            time_zone: None,
            times: Some(2),
            times_left: Some(2),
        };
        let id = storage
            .create_schedule(NewSchedule {
                terms: terms.clone(),
                ..fresh_schedule(topic_id)
            })
            .await
            .unwrap()
            .id;
        assert_eq!(
            storage.get_schedule(id).await.unwrap().unwrap().terms,
            terms
        );

        let mut going = None;
        for (state, left) in [
            (ScheduleRunState::Pending, 1),
            (ScheduleRunState::Skipped, 1),
            (ScheduleRunState::Pending, 0),
        ] {
            if left == 0 {
                // The run still going comes to its end before the last is due.
                storage
                    .update_schedule_run(
                        going.unwrap(),
                        ScheduleRunUpdate {
                            state: Some(ScheduleRunState::Completed),
                            ..Default::default()
                        },
                    )
                    .await
                    .unwrap();
            }
            let schedule = storage.get_schedule(id).await.unwrap().unwrap();
            assert_eq!(schedule.status, ScheduleStatus::Active);
            let run = storage
                .claim_due_schedule(id, schedule.updated_at, Utc::now(), Some(Utc::now()))
                .await
                .unwrap();
            assert_eq!(run.state, state);
            if state == ScheduleRunState::Pending {
                going = Some(run.id);
            }
            let after = storage.get_schedule(id).await.unwrap().unwrap();
            assert_eq!(after.terms.times_left, Some(left));
        }
        let finished = storage.get_schedule(id).await.unwrap().unwrap();
        assert_eq!(finished.status, ScheduleStatus::Completed);
        assert_eq!(finished.next_run_at, None);
        assert_eq!(finished.terms.times, Some(2));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_person_is_in_the_time_zone_they_were_last_seen_in() {
        let storage = SqliteStorage::in_memory().unwrap();
        assert_eq!(storage.person_time_zone().await.unwrap(), None);
        for zone in ["Europe/London", "Asia/Tokyo"] {
            storage.set_person_time_zone(zone).await.unwrap();
            assert_eq!(
                storage.person_time_zone().await.unwrap().as_deref(),
                Some(zone)
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn deleting_a_topic_keeps_only_deliveries_of_surviving_runs() {
        use crate::store::DeliveryStore;
        let (storage, topic_id, session_id) = make_storage_with_session().await;
        let general = storage.general_scope().await.unwrap();
        for topic in [general.id, topic_id] {
            let schedule = storage
                .create_schedule(fresh_schedule(topic))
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
            for run_id in [Some(run.id), None] {
                storage
                    .create_delivery_record(NewDeliveryRecord {
                        session_id: Some(session_id),
                        run_id,
                        turn_id: None,
                        target: serde_json::json!({"kind":"local_storage"}),
                        content: topic.to_string(),
                        status: "sent".into(),
                        error: None,
                    })
                    .await
                    .unwrap();
            }
        }
        storage.delete(topic_id).await.unwrap();
        let records = storage.list_delivery_records().await.unwrap();
        assert_eq!(records.len(), 1, "{records:?}");
        assert_eq!(records[0].content, general.id.to_string());
        assert_eq!(records[0].session_id, None);
        assert!(records[0].run_id.is_some());
    }

    /// A schedule pointed elsewhere outlives the conversation its run was in,
    /// and its history says what became of that run.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_run_whose_conversation_is_deleted_is_accounted_for() {
        let (storage, topic_id, session_id) = make_storage_with_session().await;
        let schedule = storage
            .create_schedule(fresh_schedule(topic_id))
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
            .update_schedule_run(
                run.id,
                ScheduleRunUpdate {
                    session_id: Some(session_id),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        assert!(storage.delete_session(session_id).await.unwrap());

        let ended = storage.get_schedule_run(run.id).await.unwrap().unwrap();
        assert_eq!(ended.state, ScheduleRunState::Failed);
        assert!(ended.error_message.is_some());
        let deliveries = crate::store::DeliveryStore::list_delivery_records(&storage)
            .await
            .unwrap();
        assert_eq!(deliveries.len(), 1, "{deliveries:?}");
        assert_eq!(deliveries[0].run_id, Some(run.id));
        assert_eq!(deliveries[0].status, "not_delivered");
        assert_eq!(
            deliveries[0].target,
            serde_json::json!({ "kind": "no_delivery" })
        );
        assert_eq!(deliveries[0].error, ended.error_message);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn recovery_fails_incomplete_runs_and_leaves_finished_ones() {
        let (storage, topic_id, _) = make_storage_with_session().await;
        // Incomplete runs land on separate schedules: the one-in-flight
        // guard forbids two non-terminal runs on a single schedule, and
        // recovery sweeps them across the whole table regardless.
        let schedule_a = storage
            .create_schedule(fresh_schedule(topic_id))
            .await
            .unwrap();
        let schedule_b = storage
            .create_schedule(fresh_schedule(topic_id))
            .await
            .unwrap();

        // A finished run first, so it frees schedule A's slot for the
        // still-running run that follows.
        let completed = storage
            .create_schedule_run(NewScheduleRun::pending(
                schedule_a.id,
                ScheduleRunTrigger::Manual,
                None,
            ))
            .await
            .unwrap();
        storage
            .update_schedule_run(
                completed.id,
                ScheduleRunUpdate {
                    state: Some(ScheduleRunState::Completed),
                    output_text: Some("done".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let running = storage
            .create_schedule_run(NewScheduleRun::pending(
                schedule_a.id,
                ScheduleRunTrigger::Tick,
                Some(Utc::now()),
            ))
            .await
            .unwrap();
        storage
            .update_schedule_run(
                running.id,
                ScheduleRunUpdate {
                    state: Some(ScheduleRunState::Running),
                    turn_id: Some(Uuid::new_v4()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let pending = storage
            .create_schedule_run(NewScheduleRun::pending(
                schedule_b.id,
                ScheduleRunTrigger::Tick,
                Some(Utc::now()),
            ))
            .await
            .unwrap();

        let count = storage
            .recover_incomplete_schedule_runs("gateway stopped")
            .await
            .unwrap();
        assert_eq!(count, 2);

        let deliveries = crate::store::DeliveryStore::list_delivery_records(&storage)
            .await
            .unwrap();
        assert_eq!(
            deliveries.len(),
            2,
            "recovery accounts for both incomplete runs"
        );
        for id in [running.id, pending.id] {
            let recovered = storage.get_schedule_run(id).await.unwrap().unwrap();
            assert_eq!(recovered.state, ScheduleRunState::Failed);
            assert_eq!(recovered.error_message.as_deref(), Some("gateway stopped"));
            assert!(recovered.completed_at.is_some());
            let record = deliveries
                .iter()
                .find(|record| record.run_id == Some(id))
                .unwrap();
            assert_eq!(record.status, "not_delivered");
            assert_eq!(record.target, serde_json::json!({ "kind": "no_delivery" }));
            assert_eq!(record.error, recovered.error_message);
        }

        let untouched = storage
            .get_schedule_run(completed.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(untouched.state, ScheduleRunState::Completed);
        assert_eq!(untouched.output_text.as_deref(), Some("done"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn recovery_rolls_back_when_the_delivery_account_cannot_be_written() {
        let (storage, topic_id, _) = make_storage_with_session().await;
        let schedule = storage
            .create_schedule(fresh_schedule(topic_id))
            .await
            .unwrap();
        let run = storage
            .create_schedule_run(NewScheduleRun::pending(
                schedule.id,
                ScheduleRunTrigger::Tick,
                None,
            ))
            .await
            .unwrap();
        storage
            .with_conn(|conn| {
                conn.execute_batch(
                    "CREATE TRIGGER refuse_recovery_delivery BEFORE INSERT ON delivery_records
             BEGIN SELECT RAISE(ABORT, 'delivery write refused'); END;",
                )
            })
            .await
            .unwrap();
        let result = storage
            .recover_incomplete_schedule_runs("gateway stopped")
            .await;
        assert!(
            result.is_err(),
            "recovery must report a delivery write failure"
        );
        let unchanged = storage.get_schedule_run(run.id).await.unwrap().unwrap();
        assert_eq!(
            unchanged.state,
            ScheduleRunState::Pending,
            "failed recording must not settle the run"
        );
        assert!(unchanged.error_message.is_none());
        assert!(unchanged.completed_at.is_none());
        assert!(
            crate::store::DeliveryStore::list_delivery_records(&storage)
                .await
                .unwrap()
                .is_empty()
        );
        storage
            .with_conn(|conn| conn.execute_batch("DROP TRIGGER refuse_recovery_delivery"))
            .await
            .unwrap();
        storage
            .with_conn(|conn| {
                conn.execute_batch(
                    "CREATE TRIGGER refuse_recovery_settlement BEFORE UPDATE ON schedule_runs
             BEGIN SELECT RAISE(ABORT, 'settlement refused'); END;",
                )
            })
            .await
            .unwrap();
        assert!(
            storage
                .recover_incomplete_schedule_runs("gateway stopped")
                .await
                .is_err()
        );
        assert_eq!(
            storage
                .get_schedule_run(run.id)
                .await
                .unwrap()
                .unwrap()
                .state,
            ScheduleRunState::Pending
        );
        assert!(
            crate::store::DeliveryStore::list_delivery_records(&storage)
                .await
                .unwrap()
                .is_empty(),
            "failed settlement must not leave a delivery account"
        );
        storage
            .with_conn(|conn| conn.execute_batch("DROP TRIGGER refuse_recovery_settlement"))
            .await
            .unwrap();
        assert_eq!(
            storage
                .recover_incomplete_schedule_runs("gateway stopped")
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            crate::store::DeliveryStore::list_delivery_records(&storage)
                .await
                .unwrap()
                .len(),
            1
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn retention_reaps_terminal_runs_older_than_the_age_cap() {
        let (storage, topic_id, _) = make_storage_with_session().await;
        let schedule = storage
            .create_schedule(fresh_schedule(topic_id))
            .await
            .unwrap();
        let now = DateTime::parse_from_rfc3339("2026-07-06T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);

        let old = storage
            .create_schedule_run(NewScheduleRun::pending(
                schedule.id,
                ScheduleRunTrigger::Tick,
                None,
            ))
            .await
            .unwrap();
        storage
            .update_schedule_run(
                old.id,
                ScheduleRunUpdate {
                    state: Some(ScheduleRunState::Completed),
                    output_text: Some("old".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        force_run_timestamp(&storage, old.id, now - chrono::Duration::days(91)).await;

        let recent = storage
            .create_schedule_run(NewScheduleRun::pending(
                schedule.id,
                ScheduleRunTrigger::Manual,
                None,
            ))
            .await
            .unwrap();
        storage
            .update_schedule_run(
                recent.id,
                ScheduleRunUpdate {
                    state: Some(ScheduleRunState::CompletedEmpty),
                    output_text: Some(String::new()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        force_run_timestamp(&storage, recent.id, now - chrono::Duration::days(10)).await;

        let removed = storage
            .prune_schedule_runs(now, std::time::Duration::from_secs(90 * 24 * 60 * 60), 500)
            .await
            .unwrap();
        assert_eq!(removed, 1);

        let remaining = storage.list_schedule_runs(schedule.id).await.unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].id, recent.id);
        assert_eq!(remaining[0].state, ScheduleRunState::CompletedEmpty);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn retention_reaps_beyond_count_cap_but_spares_active_runs() {
        let (storage, topic_id, _) = make_storage_with_session().await;
        let schedule = storage
            .create_schedule(fresh_schedule(topic_id))
            .await
            .unwrap();
        let now = DateTime::parse_from_rfc3339("2026-07-06T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);

        let mut terminal_ids = Vec::new();
        for offset in 0..3 {
            let run = storage
                .create_schedule_run(NewScheduleRun::pending(
                    schedule.id,
                    ScheduleRunTrigger::Tick,
                    None,
                ))
                .await
                .unwrap();
            storage
                .update_schedule_run(
                    run.id,
                    ScheduleRunUpdate {
                        state: Some(ScheduleRunState::Completed),
                        output_text: Some(format!("run {offset}")),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            force_run_timestamp(&storage, run.id, now - chrono::Duration::hours(3 - offset)).await;
            terminal_ids.push(run.id);
        }

        let active = storage
            .create_schedule_run(NewScheduleRun::pending(
                schedule.id,
                ScheduleRunTrigger::Manual,
                None,
            ))
            .await
            .unwrap();
        force_run_timestamp(&storage, active.id, now - chrono::Duration::hours(10)).await;

        let removed = storage
            .prune_schedule_runs(now, std::time::Duration::from_secs(365 * 24 * 60 * 60), 2)
            .await
            .unwrap();
        assert_eq!(removed, 1);

        let remaining = storage.list_schedule_runs(schedule.id).await.unwrap();
        let remaining_ids: std::collections::HashSet<_> =
            remaining.iter().map(|run| run.id).collect();
        assert!(!remaining_ids.contains(&terminal_ids[0]));
        assert!(remaining_ids.contains(&terminal_ids[1]));
        assert!(remaining_ids.contains(&terminal_ids[2]));
        assert!(remaining_ids.contains(&active.id));
        assert_eq!(
            remaining
                .iter()
                .find(|run| run.id == active.id)
                .unwrap()
                .state,
            ScheduleRunState::Pending
        );
    }

    /// A schedule is at work in a session only while the turn under way is its
    /// run's, and no other schedule's as well.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_schedule_at_work_is_the_one_whose_run_has_the_turn_under_way() {
        let (storage, topic_id, session_id) = make_storage_with_session().await;
        let thread_id = Uuid::new_v4();
        let turns = [Uuid::new_v4(), Uuid::new_v4()];
        storage
            .with_conn(move |conn| {
                conn.execute(
                    "INSERT INTO threads (id, session_id, agent_id, created_at, updated_at)
                     VALUES (?1, ?2, 'a', 'now', 'now')",
                    params![thread_id.to_string(), session_id.to_string()],
                )?;
                for (turn, state) in turns.iter().zip(["completed", "processing"]) {
                    conn.execute(
                        "INSERT INTO turns (id, thread_id, agent_id, state, created_at)
                         VALUES (?1, ?2, 'a', ?3, 'now')",
                        params![turn.to_string(), thread_id.to_string(), state],
                    )?;
                }
                Ok(())
            })
            .await
            .unwrap();
        let running = async |turn_id| {
            let schedule = storage
                .create_schedule(fresh_schedule(topic_id))
                .await
                .unwrap();
            let run = NewScheduleRun::pending(schedule.id, ScheduleRunTrigger::Tick, None);
            let run = storage.create_schedule_run(run).await.unwrap();
            let runs = ScheduleRunUpdate {
                state: Some(ScheduleRunState::Running),
                session_id: Some(session_id),
                turn_id: Some(turn_id),
                ..Default::default()
            };
            storage.update_schedule_run(run.id, runs).await.unwrap();
            schedule.id
        };
        // Its turn is over and its output still being sent.
        running(turns[0]).await;
        assert_eq!(storage.schedule_at_work(session_id).await.unwrap(), None);
        let at_work = running(turns[1]).await;
        assert_eq!(
            storage.schedule_at_work(session_id).await.unwrap(),
            Some(at_work)
        );
        // One turn that takes two schedules' briefs is neither's.
        running(turns[1]).await;
        assert_eq!(storage.schedule_at_work(session_id).await.unwrap(), None);
    }
}
