mod board;
pub(super) use board::record_deliveries;

use crate::{
    BOARD_SPECIALIST_REQUESTED_EVENT, BoardPublication, BoardResult, NewBoardPost,
    SpecialistOutcome, WORKFLOW_SCRIPT_RETURNED_EVENT,
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use rusqlite::{OptionalExtension, params};
use swage_protocol::client::workflow::{
    WorkflowRunEventSource,
    board::{BoardDirectory, BoardFollowRequest, WorkflowBoard},
};
use uuid::Uuid;

use swage_core::StorageError;

use crate::model::{
    GatewayInterruptionCounts, LimitsChange, NewAuditEvent, NewWorkflowJournalIntent,
    NewWorkflowRun, NewWorkflowRunEvent, NewWorkflowRunHold, NewWorkflowRunHoldRejection,
    NewWorkflowScript, OpenWorkflowQuestion, UpdateWorkflowScript, WorkflowHoldSettlement,
    WorkflowJournalRecord, WorkflowRunEventRecord, WorkflowRunFinalisation, WorkflowRunHoldAnswer,
    WorkflowRunHoldRecord, WorkflowRunHoldRejectionRecord, WorkflowRunRecord, WorkflowScriptLimits,
    WorkflowScriptRecord, WorkflowScriptVersion,
};
use crate::sqlite::SqliteStorage;
use crate::store::WorkflowStore;

fn uuid(value: String) -> rusqlite::Result<Uuid> {
    value.parse().map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(error))
    })
}

fn time(value: String) -> rusqlite::Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(&value)
        .map(|value| value.with_timezone(&Utc))
        .map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                0,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })
}

fn script_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<WorkflowScriptRecord> {
    let id = uuid(row.get(0)?)?;
    Ok(WorkflowScriptRecord {
        id,
        topic_id: uuid(row.get(1)?)?,
        name: row.get(2)?,
        description: row.get(3)?,
        delivery_grant: super::optional_json(row, 4)?,
        captured_sources_grant: row.get(5)?,
        authoring_session_id: row.get::<_, Option<String>>(6)?.map(uuid).transpose()?,
        created_at: time(row.get(7)?)?,
        updated_at: time(row.get(8)?)?,
        limits_handed_on: super::optional_json(row, 9)?,
        held_by: super::optional_json(row, 10)?,
        head: WorkflowScriptVersion {
            id: uuid(row.get(11)?)?,
            script_id: id,
            version: row.get(12)?,
            source: row.get(13)?,
            created_at: time(row.get(14)?)?,
        },
    })
}

fn read_script(conn: &rusqlite::Connection, id: Uuid) -> rusqlite::Result<WorkflowScriptRecord> {
    conn.query_row(
        &format!("{SELECT_SCRIPTS} WHERE s.id = ?1"),
        [id.to_string()],
        script_row,
    )
}

fn version_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<WorkflowScriptVersion> {
    Ok(WorkflowScriptVersion {
        id: uuid(row.get(0)?)?,
        script_id: uuid(row.get(1)?)?,
        version: row.get(2)?,
        source: row.get(3)?,
        created_at: time(row.get(4)?)?,
    })
}

fn run_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<WorkflowRunRecord> {
    let parent_run_id: Option<String> = row.get(2)?;
    let script_version_id: Option<String> = row.get(4)?;
    let script_id: Option<String> = row.get(5)?;
    let final_output: Option<String> = row.get(15)?;
    let handover: Option<String> = row.get(16)?;
    let completed_at: Option<String> = row.get(20)?;
    Ok(WorkflowRunRecord {
        id: uuid(row.get(0)?)?,
        topic_id: uuid(row.get(1)?)?,
        parent_run_id: parent_run_id.map(uuid).transpose()?,
        parent_seq: row.get::<_, Option<i64>>(3)?.map(|value| value as u64),
        script_version_id: script_version_id.map(uuid).transpose()?,
        script_id: script_id.map(uuid).transpose()?,
        script_name: row.get(6)?,
        script_version: row.get::<_, Option<i64>>(7)?.map(|value| value as u32),
        carrying_skill: row.get(8)?,
        task: row.get(9)?,
        source: row.get(10)?,
        source_hash: row.get(11)?,
        args: serde_json::from_str(&row.get::<_, String>(12)?).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                12,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?,
        budget: serde_json::from_str(&row.get::<_, String>(13)?).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                13,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?,
        state: row.get(14)?,
        final_output: final_output
            .map(|value| serde_json::from_str(&value))
            .transpose()
            .map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    15,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })?,
        handover: handover
            .map(|value| serde_json::from_str(&value))
            .transpose()
            .map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    16,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })?,
        error_message: row.get(17)?,
        engine_version: row.get(18)?,
        legacy_worker_options_through: row.get::<_, Option<i64>>(31)?.map(|value| value as u64),
        dispatch_bound_agent_ids: serde_json::from_str(&row.get::<_, String>(21)?).map_err(
            |error| {
                rusqlite::Error::FromSqlConversionFailure(
                    21,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            },
        )?,
        dispatch_bound_task_definition_ids: serde_json::from_str(&row.get::<_, String>(22)?)
            .map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    22,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })?,
        wake_at: row.get::<_, Option<String>>(23)?.map(time).transpose()?,
        inherited_worker_placement: row
            .get::<_, Option<String>>(24)?
            .map(|value| serde_json::from_str(&value))
            .transpose()
            .map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    24,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })?,
        workflow_call_tools: row
            .get::<_, Option<String>>(25)?
            .map(|value| serde_json::from_str(&value))
            .transpose()
            .map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    25,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })?,
        terminal_account: row
            .get::<_, Option<String>>(26)?
            .map(|value| serde_json::from_str(&value))
            .transpose()
            .map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    26,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })?,
        dispatching_session_id: row.get::<_, Option<String>>(27)?.map(uuid).transpose()?,
        limits_handed_on: super::optional_json(row, 32)?,
        interruptions: serde_json::from_str(&row.get::<_, String>(28)?).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                28,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?,
        timer_wake_at: row.get::<_, Option<String>>(29)?.map(time).transpose()?,
        models: serde_json::from_str(&row.get::<_, String>(30)?).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                30,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?,
        created_at: time(row.get(19)?)?,
        completed_at: completed_at.map(time).transpose()?,
    })
}

/// The attempts recorded on a journal entry, oldest first; `None` when the
/// entry is not there — reporting success for a missing entry would leave
/// the caller believing the account was written.
fn read_call_attempts(
    tx: &rusqlite::Transaction<'_>,
    id: Uuid,
) -> rusqlite::Result<Option<Vec<serde_json::Value>>> {
    let stored: Option<Option<String>> = tx
        .query_row(
            "SELECT dispatch_attempts_json FROM workflow_journal WHERE id=?1",
            [id.to_string()],
            |row| row.get(0),
        )
        .optional()?;
    let Some(stored) = stored else {
        return Ok(None);
    };
    match stored {
        Some(json) => serde_json::from_str(&json).map(Some).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                0,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        }),
        None => Ok(Some(Vec::new())),
    }
}

fn write_call_attempts(
    tx: &rusqlite::Transaction<'_>,
    id: Uuid,
    attempts: &[serde_json::Value],
) -> rusqlite::Result<()> {
    let encoded = serde_json::to_string(attempts)
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
    tx.execute(
        "UPDATE workflow_journal SET dispatch_attempts_json=?2 WHERE id=?1",
        params![id.to_string(), encoded],
    )?;
    Ok(())
}

/// Every script with its newest version, read together: what a run runs and
/// what holds it are then of one saving.
const SELECT_SCRIPTS: &str =
    "SELECT s.id, s.topic_id, s.name, s.description, s.delivery_grant_json,
        s.captured_sources_grant, s.authoring_session_id, s.created_at, s.updated_at,
        s.limits_handed_on_json, s.held_by_json, v.id, v.version, v.source, v.created_at
    FROM workflow_scripts s
    LEFT JOIN workflow_script_versions v ON v.script_id = s.id
        AND v.version = (SELECT max(version) FROM workflow_script_versions WHERE script_id = s.id)";
const VERSION_COLUMNS: &str = "id, script_id, version, source, created_at";
const RUN_COLUMNS: &str = "id, topic_id, parent_run_id, parent_seq, script_version_id, \
    COALESCE((SELECT script_id FROM workflow_script_versions WHERE id = workflow_runs.script_version_id), inline_workflow_id), \
    COALESCE((SELECT name FROM workflow_scripts WHERE id = (SELECT script_id FROM workflow_script_versions WHERE id = workflow_runs.script_version_id)), inline_workflow_name), \
    COALESCE((SELECT version FROM workflow_script_versions WHERE id = workflow_runs.script_version_id), inline_workflow_version), \
    carrying_skill, task, source, source_hash, args_json, budget_json, state, final_output_json, handover_json, error_message, engine_version, created_at, completed_at, dispatch_bound_agent_ids_json, dispatch_bound_task_definition_ids_json, wake_at, inherited_worker_placement_json, workflow_call_tools_json, terminal_account_json, dispatching_session_id, interruptions_json, timer_wake_at, models_json, legacy_worker_options_through, limits_handed_on_json";
const JOURNAL_COLUMNS: &str = "id, run_id, seq, completed_order, kind, status, args_hash, request_json, result_json, terminal_metadata_json, error_message, effect_kind, idempotency_key, target_kind, started_at, completed_at, dispatch_json, dispatch_attempts_json, termination_json";
const RUN_EVENT_COLUMNS: &str = "id, run_id, journal_entry_id, seq, kind, payload_json, source_surface, source_agent_id, source_session_id, source_turn_id, posted_at, delivered_wake_seq, delivered_at";

fn insert_run_event(
    conn: &rusqlite::Connection,
    event: NewWorkflowRunEvent,
) -> rusqlite::Result<WorkflowRunEventRecord> {
    let id = Uuid::new_v4();
    let now = Utc::now();
    let payload = serde_json::to_string(&event.payload)
        .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;

    // Seq assignment and the idempotency key live in one statement:
    // a replayed post (same journal entry) inserts nothing and reads
    // back the row the original run created.
    conn.execute(
        "INSERT INTO workflow_run_events (id, run_id, journal_entry_id, seq, kind, payload_json, source_surface, source_agent_id, source_session_id, source_turn_id, posted_at) \
         VALUES (?1, ?2, ?3, (SELECT COALESCE(MAX(seq), 0) + 1 FROM workflow_run_events WHERE run_id = ?2), ?4, ?5, ?6, ?7, ?8, ?9, ?10) \
         ON CONFLICT(journal_entry_id) DO NOTHING",
        params![
            id.to_string(),
            event.run_id.to_string(),
            event.journal_entry_id.to_string(),
            event.kind,
            payload,
            event.source_surface,
            event.source_agent_id,
            event.source_session_id.map(|id| id.to_string()),
            event.source_turn_id.map(|id| id.to_string()),
            now.to_rfc3339()
        ],
    )?;
    conn.query_row(
        &format!("SELECT {RUN_EVENT_COLUMNS} FROM workflow_run_events WHERE journal_entry_id = ?1"),
        [event.journal_entry_id.to_string()],
        run_event_row,
    )
}

fn run_event_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<WorkflowRunEventRecord> {
    let delivered_at: Option<String> = row.get(12)?;
    Ok(WorkflowRunEventRecord {
        id: uuid(row.get(0)?)?,
        run_id: uuid(row.get(1)?)?,
        journal_entry_id: uuid(row.get(2)?)?,
        seq: row.get::<_, i64>(3)? as u64,
        kind: row.get(4)?,
        payload: serde_json::from_str(&row.get::<_, String>(5)?).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                5,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?,
        source_surface: row.get(6)?,
        source_agent_id: row.get(7)?,
        source_session_id: row.get::<_, Option<String>>(8)?.map(uuid).transpose()?,
        source_turn_id: row.get::<_, Option<String>>(9)?.map(uuid).transpose()?,
        posted_at: time(row.get(10)?)?,
        delivered_wake_seq: row.get::<_, Option<i64>>(11)?.map(|value| value as u64),
        delivered_at: delivered_at.map(time).transpose()?,
    })
}

const RUN_HOLD_COLUMNS: &str = "id, run_id, journal_entry_id, seq, content, verdicts_json, state, verdict, answer_surface, answer_agent_id, answer_session_id, answer_turn_id, raised_at, answered_at, answer_note";

fn run_hold_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<WorkflowRunHoldRecord> {
    let answered_at: Option<String> = row.get(13)?;
    Ok(WorkflowRunHoldRecord {
        id: uuid(row.get(0)?)?,
        run_id: uuid(row.get(1)?)?,
        journal_entry_id: uuid(row.get(2)?)?,
        seq: row.get::<_, i64>(3)? as u64,
        content: row.get(4)?,
        verdicts: serde_json::from_str(&row.get::<_, String>(5)?).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                5,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?,
        state: row.get(6)?,
        verdict: row.get(7)?,
        answer_surface: row.get(8)?,
        answer_agent_id: row.get(9)?,
        answer_session_id: row.get::<_, Option<String>>(10)?.map(uuid).transpose()?,
        answer_turn_id: row.get::<_, Option<String>>(11)?.map(uuid).transpose()?,
        answer_note: row.get(14)?,
        raised_at: time(row.get(12)?)?,
        answered_at: answered_at.map(time).transpose()?,
    })
}

const RUN_HOLD_REJECTION_COLUMNS: &str = "id, hold_id, attempted_verdict, feedback, source_surface, source_agent_id, source_session_id, source_turn_id, rejected_at";

fn run_hold_rejection_row(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<WorkflowRunHoldRejectionRecord> {
    Ok(WorkflowRunHoldRejectionRecord {
        id: uuid(row.get(0)?)?,
        hold_id: uuid(row.get(1)?)?,
        attempted_verdict: row.get(2)?,
        feedback: row.get(3)?,
        source_surface: row.get(4)?,
        source_agent_id: row.get(5)?,
        source_session_id: row.get::<_, Option<String>>(6)?.map(uuid).transpose()?,
        source_turn_id: row.get::<_, Option<String>>(7)?.map(uuid).transpose()?,
        rejected_at: time(row.get(8)?)?,
    })
}

fn journal_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<WorkflowJournalRecord> {
    let result: Option<String> = row.get(8)?;
    let terminal_metadata: Option<String> = row.get(9)?;
    let key: Option<String> = row.get(12)?;
    let completed: Option<String> = row.get(15)?;
    Ok(WorkflowJournalRecord {
        id: uuid(row.get(0)?)?,
        run_id: uuid(row.get(1)?)?,
        seq: row.get::<_, i64>(2)? as u64,
        completed_order: row.get::<_, Option<i64>>(3)?.map(|value| value as u64),
        kind: row.get(4)?,
        status: row.get(5)?,
        args_hash: row.get(6)?,
        request: serde_json::from_str(&row.get::<_, String>(7)?).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                7,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?,
        result: result
            .map(|value| serde_json::from_str(&value))
            .transpose()
            .map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    8,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })?,
        terminal_metadata: terminal_metadata
            .map(|value| serde_json::from_str(&value))
            .transpose()
            .map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    9,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })?,
        error_message: row.get(10)?,
        effect_kind: row.get(11)?,
        idempotency_key: key.map(uuid).transpose()?,
        target_kind: row.get(13)?,
        started_at: time(row.get(14)?)?,
        completed_at: completed.map(time).transpose()?,
        dispatch: json_column(row, 16)?,
        dispatch_attempts: json_column(row, 17)?,
        termination: json_column(row, 18)?,
    })
}

/// Read a nullable generic-JSON column, failing the row rather than dropping
/// a record the projection is contracted to read.
fn json_column(
    row: &rusqlite::Row<'_>,
    index: usize,
) -> rusqlite::Result<Option<serde_json::Value>> {
    row.get::<_, Option<String>>(index)?
        .map(|value| serde_json::from_str(&value))
        .transpose()
        .map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                index,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })
}

/// A valid answer to the question `q` posted at the journal entry
/// `asked`. The script has its answer only once the await is complete.
/// When accepting a reply by question id, also count a queued answer
/// and one claimed by an await between its two writes.
fn has_answer(include_pending: bool) -> String {
    let delivery = if include_pending {
        "(a.delivered_at IS NULL OR (j.kind = 'await_event' AND j.seq > asked.seq
           AND j.status IN ('started','completed')))"
    } else {
        "j.kind = 'await_event' AND j.status = 'completed' AND j.seq > asked.seq"
    };
    format!(
        "EXISTS (
        SELECT 1 FROM workflow_run_events a
        LEFT JOIN workflow_journal j ON j.run_id = a.run_id AND j.seq = a.delivered_wake_seq
        WHERE a.run_id = q.run_id AND a.kind = 'decision.answer' AND {delivery}
          AND json_type(a.payload_json,'$.nonce') = 'text'
          AND json_type(a.payload_json,'$.verdict') = 'text'
          AND json_extract(a.payload_json,'$.nonce') = json_extract(q.payload_json,'$.nonce')
          AND coalesce(json_type(a.payload_json,'$.note'),'null') IN ('text','null')
          AND (json_type(q.payload_json,'$.options') IS NULL
               OR json_extract(a.payload_json,'$.verdict') IN
                  (SELECT value FROM json_each(q.payload_json,'$.options'))))"
    )
}

/// A run nothing will run again: it has ended, or it was interrupted and its
/// account says it cannot resume. It keeps the state it was interrupted in,
/// and wants no answer.
pub(super) const NEVER_GOES_ON: &str =
    "(r.state IN ('completed','failed','cancelled') OR (r.state IN ('parked','interrupted') AND
    json_extract(r.terminal_account_json,'$.ending.ending') IS 'interrupted_without_resume'))";

/// These states also describe resumable runs. Only an ending in one of
/// them needs to be distinguished from the state the caller already saw.
fn cannot_resume() -> String {
    format!("({NEVER_GOES_ON} AND r.state IN ('parked','interrupted'))")
}

/// Withdraw permission questions in the same transaction as the worker
/// or run ending. A session can work on successive calls, so only the
/// asking turn identifies a failed call. At startup also cover runs that
/// ended before the gateway began withdrawing these questions. A specialist's
/// call ends as the script returns, while its entry waits for the run's ending.
pub(super) fn close_finished_worker_questions(
    conn: &rusqlite::Connection,
    run: Option<&str>,
) -> rusqlite::Result<usize> {
    conn.execute(
        &format!(
            "UPDATE approval_requests AS q
             SET state='expired', offered='[]', decided_at=?2,
                 decision_reason='The workflow work that asked has ended.'
             WHERE q.state='pending' AND q.owner_session_id IS NOT NULL
               AND json_extract(q.subject,'$.kind') NOT IN ('keep_change','schedule_needs','unrestricted')
               AND json_extract(q.place,'$.turn_id') IS NOT NULL
               AND EXISTS (
                 SELECT 1 FROM sessions s JOIN workflow_runs r ON r.id=s.origin_source_id
                 WHERE s.id=json_extract(q.place,'$.session_id') AND s.origin_kind='workflow_worker'
                   AND (?1 IS NULL OR r.id=?1)
                   AND ({NEVER_GOES_ON} OR EXISTS (
                     SELECT 1 FROM workflow_journal j, json_each(j.dispatch_attempts_json) a
                     WHERE j.run_id=r.id AND j.kind='agent_call'
                       AND json_extract(a.value,'$.turn_id')=json_extract(q.place,'$.turn_id')
                       AND (j.status!='started' OR (
                         json_type(j.request_json,'$.specialist_request')='object' AND EXISTS (
                           SELECT 1 FROM audit_events e
                           WHERE e.entity_kind='workflow_run' AND e.entity_id=r.id
                             AND e.event_kind='{WORKFLOW_SCRIPT_RETURNED_EVENT}')))
                   ))
               )"
        ),
        params![run, Utc::now().to_rfc3339()],
    )
}

/// The questions run `?1` posted as events that nobody has answered, `q` the
/// event and `asked` the journal entry that posted it.
fn open_event_questions(include_pending: bool) -> String {
    format!(
        "workflow_run_events q
         JOIN workflow_journal asked ON asked.id = q.journal_entry_id
         WHERE asked.status = 'completed' AND q.run_id = ?1 AND q.kind = 'decision.needed' AND q.source_surface = 'script'
           AND json_type(q.payload_json,'$.nonce') = 'text'
           AND json_extract(q.payload_json,'$.nonce') <> ''
           AND json_array_length(q.payload_json,'$.options') > 0
           AND NOT EXISTS (SELECT 1 FROM json_each(q.payload_json,'$.options') WHERE type <> 'text')
           AND NOT {}", has_answer(include_pending)
    )
}

fn complete_entry(
    tx: &rusqlite::Transaction<'_>,
    id: Uuid,
    result: serde_json::Value,
) -> rusqlite::Result<WorkflowJournalRecord> {
    let id = id.to_string();
    tx.execute(
        "UPDATE workflow_journal AS entry
         SET status='completed', result_json=?2, completed_at=?3,
             completed_order=(SELECT COALESCE(MAX(j.completed_order),0)+1
                              FROM workflow_journal j WHERE j.run_id=entry.run_id)
         WHERE id=?1",
        params![id, result.to_string(), Utc::now().to_rfc3339()],
    )?;
    tx.query_row(
        &format!("SELECT {JOURNAL_COLUMNS} FROM workflow_journal WHERE id=?1"),
        [id],
        journal_row,
    )
}

/// Put the settled entry at `seq` before the settled ones at `unheard` and
/// any from `from` on, whose order among themselves stays as it was.
fn order_answer(
    tx: &rusqlite::Transaction<'_>,
    run_id: &str,
    seq: u64,
    unheard: &[u64],
    from: u64,
) -> rusqlite::Result<()> {
    let ahead = tx
        .prepare(
            "SELECT id FROM workflow_journal
             WHERE run_id=?1 AND seq<>?2
               AND (seq>=?3 OR seq IN (SELECT value FROM json_each(?4)))
               AND completed_order < (SELECT completed_order FROM workflow_journal
                                      WHERE run_id=?1 AND seq=?2)
             ORDER BY completed_order",
        )?
        .query_map(
            params![
                run_id,
                seq as i64,
                from as i64,
                serde_json::json!(unheard).to_string()
            ],
            |row| row.get::<_, String>(0),
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for id in ahead {
        tx.execute(
            "UPDATE workflow_journal SET completed_order=
                (SELECT MAX(completed_order)+1 FROM workflow_journal WHERE run_id=?1)
             WHERE id=?2",
            params![run_id, id],
        )?;
    }
    Ok(())
}

#[async_trait]
impl WorkflowStore for SqliteStorage {
    async fn open_workflow_board(
        &self,
        opening_id: Uuid,
        board: BoardDirectory,
    ) -> Result<Option<WorkflowJournalRecord>, StorageError> {
        self.with_conn(move |conn| board::open(conn, opening_id, board))
            .await
    }

    async fn workflow_board(&self, run_id: Uuid) -> Result<Option<BoardDirectory>, StorageError> {
        self.with_conn(move |conn| board::directory(conn, run_id))
            .await
    }

    async fn workflow_board_inputs(
        &self,
        run_ids: &[Uuid],
    ) -> Result<std::collections::HashMap<Uuid, std::collections::HashSet<u64>>, StorageError> {
        let ids = serde_json::to_string(run_ids)
            .map_err(|error| StorageError::QueryFailed(error.to_string()))?;
        self.with_conn(move |conn| {
            // Walk only the requested subtrees. Keep the first call's
            // position even if the board belongs to a grandchild.
            let mut query = conn.prepare_cached(
                "WITH RECURSIVE calls(root, run, first_call) AS (
                   SELECT value, value, NULL FROM json_each(?1)
                   UNION ALL
                   SELECT c.root, child.id, COALESCE(c.first_call, child.parent_seq)
                   FROM calls c JOIN workflow_runs child ON child.parent_run_id=c.run
                 )
                 SELECT DISTINCT root, first_call FROM calls
                 WHERE EXISTS (SELECT 1 FROM workflow_journal j
                               WHERE j.run_id=calls.run AND j.kind='board')",
            )?;
            let mut inputs = std::collections::HashMap::new();
            let mut rows = query.query([ids])?;
            while let Some(row) = rows.next()? {
                let calls = inputs
                    .entry(uuid(row.get(0)?)?)
                    .or_insert_with(std::collections::HashSet::new);
                if let Some(seq) = row.get::<_, Option<i64>>(1)? {
                    calls.insert(seq as u64);
                }
            }
            Ok(inputs)
        })
        .await
    }

    async fn workflow_private_replies(
        &self,
        run_ids: &[Uuid],
        reader: Option<Uuid>,
    ) -> Result<std::collections::HashSet<Uuid>, StorageError> {
        let ids = serde_json::to_string(run_ids)
            .map_err(|error| StorageError::QueryFailed(error.to_string()))?;
        self.with_conn(move |conn| board::private_replies(conn, &ids, reader))
            .await
    }

    async fn board_worker(&self, session_id: Uuid) -> Result<Option<(Uuid, Uuid)>, StorageError> {
        self.with_conn(move |conn| board::worker(conn, session_id))
            .await
    }
    async fn board_snapshot(&self, run_id: Uuid) -> Result<WorkflowBoard, StorageError> {
        self.with_conn(move |conn| board::snapshot(conn, run_id, None))
            .await
    }

    async fn board_snapshot_for(
        &self,
        run_id: Uuid,
        viewer: Option<Uuid>,
    ) -> Result<WorkflowBoard, StorageError> {
        self.with_conn(move |conn| board::snapshot(conn, run_id, viewer))
            .await
    }

    async fn board_prefixes(
        &self,
        run_id: Uuid,
        member_id: Uuid,
    ) -> Result<std::collections::HashMap<Uuid, crate::BoardPrefix>, StorageError> {
        self.with_conn(move |conn| {
            conn.prepare_cached(
                "SELECT post_id, prefix_turn_id, swage_mask(prefix_body), prefix_whole
                 FROM workflow_board_deliveries
                 WHERE run_id=?1 AND member_id=?2 AND prefix_turn_id IS NOT NULL",
            )?
            .query_map(params![run_id.to_string(), member_id.to_string()], |row| {
                Ok((
                    uuid(row.get(0)?)?,
                    crate::BoardPrefix {
                        turn_id: uuid(row.get(1)?)?,
                        shown_body: row.get(2)?,
                        whole: row.get(3)?,
                    },
                ))
            })?
            .collect()
        })
        .await
    }

    async fn send_board_post(
        &self,
        post: NewBoardPost,
        followers: Vec<String>,
    ) -> Result<BoardResult<BoardPublication>, StorageError> {
        self.with_conn(move |conn| board::send(conn, post, followers))
            .await
    }

    async fn take_up_board_request(
        &self,
        run_id: Uuid,
        entry_id: Uuid,
        post_id: Uuid,
        member_id: Uuid,
        refusal: Option<&'static str>,
    ) -> Result<BoardResult<WorkflowJournalRecord>, StorageError> {
        self.with_conn(move |conn| {
            board::take_up(conn, run_id, entry_id, post_id, member_id, refusal)
        })
        .await
    }

    async fn start_board_request(
        &self,
        run_id: Uuid,
        post_id: Uuid,
        member_id: Uuid,
    ) -> Result<bool, StorageError> {
        self.with_conn(move |conn| board::start(conn, run_id, post_id, member_id))
            .await
    }

    async fn outstanding_board_requests(
        &self,
        run_id: Uuid,
        entry_id: Uuid,
    ) -> Result<WorkflowJournalRecord, StorageError> {
        self.with_conn(move |conn| board::outstanding(conn, run_id, entry_id))
            .await
    }

    async fn reply_as_specialist(
        &self,
        post: NewBoardPost,
        outcome: SpecialistOutcome,
    ) -> Result<BoardResult<BoardPublication>, StorageError> {
        self.with_conn(move |conn| board::reply_as_specialist(conn, post, outcome))
            .await
    }

    async fn board_findings(
        &self,
        run_id: Uuid,
        post_id: Uuid,
    ) -> Result<Option<String>, StorageError> {
        self.with_conn(move |conn| board::findings(conn, run_id, post_id))
            .await
    }

    async fn board_worker_settings(
        &self,
        run_id: Uuid,
    ) -> Result<Vec<crate::BoardWorkerSettings>, StorageError> {
        self.with_conn(move |conn| board::worker_settings(conn, run_id))
            .await
    }

    async fn reconsider_board_wakes(
        &self,
        run_id: Option<Uuid>,
        worker_id: Option<Uuid>,
    ) -> Result<Vec<Uuid>, StorageError> {
        self.with_conn(move |conn| board::reconsider_wakes(conn, run_id, worker_id))
            .await
    }

    async fn set_board_following(
        &self,
        run_id: Uuid,
        member_id: Uuid,
        choice: BoardFollowRequest,
        source: WorkflowRunEventSource,
    ) -> Result<BoardResult<WorkflowBoard>, StorageError> {
        self.with_conn(move |conn| board::follow(conn, run_id, member_id, choice, source))
            .await
    }

    async fn list_unacknowledged_workflow_runs(
        &self,
        topic_id: Uuid,
        consumer: &str,
        limit: usize,
    ) -> Result<Vec<WorkflowRunRecord>, StorageError> {
        let consumer = consumer.to_owned();
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(&format!("SELECT {RUN_COLUMNS} FROM workflow_runs
                WHERE id IN (SELECT r.id FROM workflow_runs r WHERE r.topic_id=?1 AND {NEVER_GOES_ON})
                AND NOT EXISTS (SELECT 1 FROM workflow_run_acknowledgements a WHERE a.run_id=workflow_runs.id AND a.consumer=?2)
                ORDER BY COALESCE(completed_at, json_extract(terminal_account_json,'$.settled_at')), id LIMIT ?3"))?;
            stmt.query_map(params![topic_id.to_string(), consumer, limit.min(101) as i64], run_row)?.collect()
        }).await
    }
    async fn acknowledge_workflow_runs(
        &self,
        topic_id: Uuid,
        consumer: &str,
        run_ids: &[Uuid],
    ) -> Result<(), StorageError> {
        if run_ids.len() > 100 {
            return Err(StorageError::QueryFailed(
                "at most 100 endings can be acknowledged together".into(),
            ));
        }
        let consumer = consumer.to_owned();
        let run_ids = run_ids.to_vec();
        self.with_conn(move |conn| {
            let tx = conn.unchecked_transaction()?;
            for id in run_ids {
                tx.execute(&format!("INSERT INTO workflow_run_acknowledgements (run_id, consumer, acknowledged_at)
                    SELECT r.id, ?2, ?3 FROM workflow_runs r WHERE r.id=?1 AND r.topic_id=?4 AND {NEVER_GOES_ON}
                    ON CONFLICT (consumer, run_id) DO NOTHING"),
                    params![id.to_string(), consumer, Utc::now().to_rfc3339(), topic_id.to_string()])?;
            }
            tx.commit()?;
            Ok(())
        }).await
    }

    async fn create_workflow_script(
        &self,
        script: NewWorkflowScript,
    ) -> Result<(WorkflowScriptRecord, WorkflowScriptVersion), StorageError> {
        let id = Uuid::new_v4();
        let version_id = Uuid::new_v4();
        let now = Utc::now();
        let grant = script
            .delivery_grant
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(|error| StorageError::QueryFailed(error.to_string()))?;
        self.with_conn(move |conn| {
            let tx = conn.unchecked_transaction()?;
            tx.execute("INSERT INTO workflow_scripts (id, topic_id, name, description, delivery_grant_json, captured_sources_grant, authoring_session_id, created_at, updated_at, limits_handed_on_json, held_by_json) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8, ?9, ?10)", params![id.to_string(), script.topic_id.to_string(), script.name, script.description, grant, script.captured_sources_grant, script.authoring_session_id.map(|id| id.to_string()), now.to_rfc3339(), super::json_text(script.limits_handed_on.as_ref()), super::json_text(script.held_by.as_ref())])?;
            tx.execute("INSERT INTO workflow_script_versions (id, script_id, version, source, created_at) VALUES (?1, ?2, 1, ?3, ?4)", params![version_id.to_string(), id.to_string(), script.source, now.to_rfc3339()])?;
            let record = read_script(&tx, id)?;
            tx.commit()?;
            Ok((record.clone(), record.head))
        })
        .await
    }

    async fn get_workflow_script(
        &self,
        id: Uuid,
    ) -> Result<Option<WorkflowScriptRecord>, StorageError> {
        self.with_conn(move |conn| read_script(conn, id).optional())
            .await
    }

    async fn get_workflow_script_version(
        &self,
        id: Uuid,
    ) -> Result<Option<WorkflowScriptVersion>, StorageError> {
        self.with_conn(move |conn| {
            conn.query_row(
                &format!("SELECT {VERSION_COLUMNS} FROM workflow_script_versions WHERE id = ?1"),
                [id.to_string()],
                version_row,
            )
            .optional()
        })
        .await
    }

    async fn update_workflow_script(
        &self,
        id: Uuid,
        update: UpdateWorkflowScript,
    ) -> Result<WorkflowScriptRecord, StorageError> {
        let now = Utc::now().to_rfc3339();
        self.with_conn(move |conn| {
            let tx = conn.unchecked_transaction()?;
            let limits = match update.limits {
                LimitsChange::Lift => WorkflowScriptLimits::default(),
                LimitsChange::Hold {
                    to,
                    worked_out_from,
                } => {
                    if Some(read_script(&tx, id)?.limits()) != worked_out_from {
                        return Ok(None);
                    }
                    to
                }
            };
            tx.execute(
                "UPDATE workflow_scripts
                 SET description = COALESCE(?2, description),
                     delivery_grant_json = COALESCE(?3, delivery_grant_json),
                     captured_sources_grant = COALESCE(?4, captured_sources_grant),
                     authoring_session_id = COALESCE(?5, authoring_session_id),
                     limits_handed_on_json = ?6, held_by_json = ?7, updated_at = ?8
                 WHERE id = ?1",
                params![
                    id.to_string(),
                    update.description,
                    super::json_text(update.delivery_grant.as_ref()),
                    update.captured_sources_grant,
                    update.authoring_session_id.map(|id| id.to_string()),
                    super::json_text(limits.limits_handed_on.as_ref()),
                    super::json_text(limits.held_by.as_ref()),
                    now,
                ],
            )?;
            if let Some(source) = update.source {
                tx.execute(
                    "INSERT INTO workflow_script_versions (id, script_id, version, source, created_at)
                     SELECT ?1, ?2, COALESCE(MAX(version), 0) + 1, ?3, ?4
                     FROM workflow_script_versions WHERE script_id = ?2",
                    params![Uuid::new_v4().to_string(), id.to_string(), source, now],
                )?;
            }
            let record = read_script(&tx, id)?;
            tx.commit()?;
            Ok(Some(record))
        })
        .await?
        .ok_or_else(|| StorageError::Superseded {
            entity: "workflow script".into(),
        })
    }

    async fn list_workflow_scripts(
        &self,
        topic_id: Uuid,
    ) -> Result<Vec<WorkflowScriptRecord>, StorageError> {
        self.with_conn(move |conn| {
            conn.prepare(&format!(
                "{SELECT_SCRIPTS} WHERE s.topic_id = ?1 ORDER BY s.name"
            ))?
            .query_map([topic_id.to_string()], script_row)?
            .collect()
        })
        .await
    }

    async fn record_workflow_run(
        &self,
        run: NewWorkflowRun,
        turn_id: Option<Uuid>,
        beside: Option<NewAuditEvent>,
    ) -> Result<WorkflowRunRecord, StorageError> {
        let id = Uuid::new_v4();
        let now = Utc::now();
        let args = serde_json::to_string(&run.args)
            .map_err(|e| StorageError::QueryFailed(e.to_string()))?;
        let budget = serde_json::to_string(&run.budget)
            .map_err(|e| StorageError::QueryFailed(e.to_string()))?;
        let dispatch_bound_agent_ids = serde_json::to_string(&run.dispatch_bound_agent_ids)
            .map_err(|e| StorageError::QueryFailed(e.to_string()))?;
        let dispatch_bound_task_definition_ids =
            serde_json::to_string(&run.dispatch_bound_task_definition_ids)
                .map_err(|e| StorageError::QueryFailed(e.to_string()))?;
        let inherited_worker_placement = run
            .inherited_worker_placement
            .map(|placement| serde_json::to_string(&placement))
            .transpose()
            .map_err(|e| StorageError::QueryFailed(e.to_string()))?;
        let workflow_call_tools = run
            .workflow_call_tools
            .map(|tools| serde_json::to_string(&tools))
            .transpose()
            .map_err(|e| StorageError::QueryFailed(e.to_string()))?;
        let models = serde_json::to_string(&run.models)
            .map_err(|error| StorageError::QueryFailed(error.to_string()))?;
        self.with_conn(move |conn| { let tx = conn.unchecked_transaction()?; tx.execute("INSERT INTO workflow_runs (id, topic_id, parent_run_id, parent_seq, script_version_id, inline_workflow_id, inline_workflow_name, inline_workflow_version, carrying_skill, task, source, source_hash, args_json, budget_json, state, engine_version, dispatch_bound_agent_ids_json, dispatch_bound_task_definition_ids_json, inherited_worker_placement_json, workflow_call_tools_json, created_at, dispatching_session_id, models_json, dispatching_turn_id, limits_handed_on_json) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, 'running', ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24)", params![id.to_string(), run.topic_id.to_string(), run.parent_run_id.map(|v| v.to_string()), run.parent_seq.map(|v| v as i64), run.script_version_id.map(|v| v.to_string()), run.inline_workflow_id.map(|v| v.to_string()), run.inline_workflow_name, run.inline_workflow_version, run.carrying_skill, run.task, run.source, run.source_hash, args, budget, run.engine_version, dispatch_bound_agent_ids, dispatch_bound_task_definition_ids, inherited_worker_placement, workflow_call_tools, now.to_rfc3339(), run.dispatching_session_id.map(|v| v.to_string()), models, turn_id.map(|v| v.to_string()), super::json_text(run.limits_handed_on.as_ref())])?; let record = tx.query_row(&format!("SELECT {RUN_COLUMNS} FROM workflow_runs WHERE id = ?1"), [id.to_string()], run_row)?;
            if let Some(event) = beside { super::audit::insert_audit_event(&tx, NewAuditEvent { entity_id: id.to_string(), ..event })?; }
            tx.commit()?; Ok(record) }).await
    }

    async fn pending_workflow_notices(
        &self,
        thread_id: Option<Uuid>,
        run_id: Option<Uuid>,
    ) -> Result<Vec<crate::model::WorkflowNotice>, StorageError> {
        // A launch can return a running or parked snapshot long before the
        // reply ends. Suppress a duplicate only for the matching terminal
        // result recorded on that turn. A stopped or interrupted reply may
        // never have conveyed it. The message itself is the durable receipt.
        //
        // A run that cannot be resumed has ended too, and keeps the state it
        // was interrupted in. A launch that returned that state said nothing
        // of its never resuming.
        let unavailable = cannot_resume();
        let filter = match (thread_id, run_id) {
            (Some(id), _) => ("t.thread_id = ?1", Some(id.to_string())),
            (_, Some(id)) => ("r.id = ?1", Some(id.to_string())),
            _ => ("r.dispatching_turn_id IS NOT NULL", None),
        };
        self.with_conn(move |conn| {
            let mut query = conn.prepare(&format!(
                "SELECT t.thread_id, r.id, r.state, CASE WHEN NOT {NEVER_GOES_ON} THEN t.id END, {unavailable}
                 FROM workflow_runs r JOIN turns t ON t.id = r.dispatching_turn_id
                 JOIN threads h ON h.id = t.thread_id AND h.session_id = r.dispatching_session_id
                 WHERE {} AND (
                   t.state = 'cancelled' OR
                   ({NEVER_GOES_ON} AND t.completed_at IS NOT NULL AND
                    (t.state = 'interrupted' OR {unavailable} OR NOT EXISTS (
                      SELECT 1 FROM tool_calls c
                      WHERE c.turn_id = t.id AND coalesce(c.admitted_tool, c.tool) = 'workflow_run'
                        AND CASE WHEN json_valid(c.result) THEN
                          json_extract(c.result, '$.id') = r.id AND json_extract(c.result, '$.state') = r.state
                        END))))
                 AND NOT EXISTS (
                   SELECT 1 FROM messages m WHERE m.workflow_run_id = r.id AND m.thread_id = t.thread_id
                   AND (m.turn_id IS NULL) = {NEVER_GOES_ON})
                 ORDER BY coalesce(r.completed_at, json_extract(r.terminal_account_json,'$.settled_at'), r.created_at)",filter.0))?;
            query.query_map(rusqlite::params_from_iter(filter.1), |row| Ok(crate::model::WorkflowNotice {
                thread_id: uuid(row.get(0)?)?, run_id: uuid(row.get(1)?)?, state: row.get(2)?,
                stopped_turn: row.get::<_,Option<String>>(3)?.map(uuid).transpose()?,
                not_resumable: row.get(4)?,
            }))?.collect()
        }).await
    }

    async fn append_workflow_notice(
        &self,
        run_id: Uuid,
        mut message: crate::model::AppendMessage,
    ) -> Result<crate::model::Message, StorageError> {
        self.mask(&mut message.content);
        self.with_conn(move |conn| {
            let tx = conn.unchecked_transaction()?;
            let mut row = super::message::append_message_row(
                &tx,
                message,
                crate::model::MessageHistory::Replay,
            )?;
            tx.execute(
                "UPDATE messages SET workflow_run_id = ?1 WHERE id = ?2",
                params![run_id.to_string(), row.id.to_string()],
            )?;
            row.workflow_run_id = Some(run_id);
            tx.commit()?;
            Ok(row)
        })
        .await
    }

    async fn answered_workflow_questions(&self, run_id: Uuid) -> Result<Vec<u64>, StorageError> {
        self.with_conn(move |conn| {
            conn.prepare(&format!(
                "SELECT q.seq FROM workflow_run_events q
                 JOIN workflow_journal asked ON asked.id = q.journal_entry_id
                 WHERE q.run_id = ?1 AND q.kind = 'decision.needed' AND q.source_surface = 'script'
                   AND {} ORDER BY q.seq",
                has_answer(false)
            ))?
            .query_map([run_id.to_string()], |row| Ok(row.get::<_, i64>(0)? as u64))?
            .collect()
        })
        .await
    }

    async fn workflow_run_standing(
        &self,
        id: Uuid,
    ) -> Result<Option<(String, u32, bool)>, StorageError> {
        self.with_conn(move |conn| {
            conn.query_row(
                &format!(
                    "SELECT r.state, CASE WHEN {NEVER_GOES_ON} THEN 0 ELSE
                    (SELECT COUNT(*) FROM workflow_run_holds WHERE run_id = ?1 AND state = 'open') +
                    (SELECT COUNT(*) FROM {})
                 END, {} FROM workflow_runs r WHERE r.id = ?1",
                    open_event_questions(false),
                    cannot_resume()
                ),
                [id.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
        })
        .await
    }

    async fn open_workflow_questions(
        &self,
        run_id: Uuid,
    ) -> Result<Vec<OpenWorkflowQuestion>, StorageError> {
        self.with_conn(move |conn| {
            let going: Option<bool> = conn
                .query_row(
                    &format!("SELECT NOT {NEVER_GOES_ON} FROM workflow_runs r WHERE r.id = ?1"),
                    [run_id.to_string()],
                    |row| row.get(0),
                )
                .optional()?;
            if going != Some(true) {
                return Ok(Vec::new());
            }
            let text = |value: &serde_json::Value| {
                value
                    .as_str()
                    .filter(|text| !text.is_empty())
                    .map(str::to_owned)
            };
            let verdicts = |value: &serde_json::Value| -> Vec<String> {
                // Event options are literal strings, including the empty
                // string. Holds have already validated their choices.
                value
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(serde_json::Value::as_str)
                    .map(str::to_owned)
                    .collect()
            };
            let mut questions = conn
                .prepare(
                    "SELECT h.id, h.content, h.verdicts_json, raised.seq FROM workflow_run_holds h
                     LEFT JOIN workflow_journal raised ON raised.id = h.journal_entry_id
                     WHERE h.run_id = ?1 AND h.state = 'open' ORDER BY h.seq",
                )?
                .query_map([run_id.to_string()], |row| {
                    let offered: serde_json::Value = json_column(row, 2)?.unwrap_or_default();
                    Ok((
                        row.get::<_, Option<i64>>(3)?,
                        OpenWorkflowQuestion {
                            event_seq: None,
                            hold_id: Some(uuid(row.get(0)?)?),
                            nonce: None,
                            stage: None,
                            content: serde_json::Value::String(row.get(1)?),
                            verdicts: verdicts(&offered),
                        },
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let posted = conn
                .prepare(&format!(
                    "SELECT q.payload_json, asked.seq, q.seq FROM {} ORDER BY q.seq",
                    open_event_questions(false)
                ))?
                .query_map([run_id.to_string()], |row| {
                    let mut payload: serde_json::Value = json_column(row, 0)?.unwrap_or_default();
                    Ok((
                        row.get::<_, Option<i64>>(1)?,
                        OpenWorkflowQuestion {
                            event_seq: Some(row.get::<_, i64>(2)? as u64),
                            hold_id: None,
                            nonce: text(&payload["nonce"]),
                            stage: text(&payload["stage"]),
                            verdicts: verdicts(&payload["options"]),
                            content: payload["content"].take(),
                        },
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            questions.extend(posted);
            // A script asks either way through a call of its own, and the
            // journal numbers its calls as it makes them: that is the order
            // asked, whichever way each was. The sort keeps the order above
            // among any the journal does not place.
            questions.sort_by_key(|(asked, _)| asked.unwrap_or(i64::MAX));
            Ok(questions
                .into_iter()
                .map(|(_, question)| question)
                .collect())
        })
        .await
    }

    async fn workflow_call_labels(
        &self,
        run_id: Uuid,
    ) -> Result<Vec<(Uuid, String)>, StorageError> {
        self.with_conn(move |conn| {
            conn.prepare(
                "SELECT turn_id, label FROM (
                     SELECT json_extract(attempt.value,'$.turn_id') AS turn_id,
                            json_extract(call.request_json,'$.label') AS label
                     FROM workflow_journal call, json_each(call.dispatch_attempts_json) attempt
                     WHERE call.run_id = ?1 AND call.kind = 'agent_call'
                     UNION
                     SELECT json_extract(attempt.value,'$.turn_id'),
                            json_extract(call.request_json,'$.label')
                     FROM workflow_journal call, json_each(call.dispatch_json,'$.attempts') attempt
                     WHERE call.run_id = ?1 AND call.kind = 'agent_call'
                     UNION
                     SELECT json_extract(result_json,'$.turn_id'), json_extract(request_json,'$.label')
                     FROM workflow_journal WHERE run_id = ?1 AND kind = 'agent_call'
                 ) WHERE turn_id IS NOT NULL AND label IS NOT NULL",
            )?
            .query_map([run_id.to_string()], |row| {
                Ok((uuid(row.get(0)?)?, row.get(1)?))
            })?
            .collect()
        })
        .await
    }

    async fn get_workflow_run(&self, id: Uuid) -> Result<Option<WorkflowRunRecord>, StorageError> {
        self.with_conn(move |conn| {
            conn.query_row(
                &format!("SELECT {RUN_COLUMNS} FROM workflow_runs WHERE id = ?1"),
                [id.to_string()],
                run_row,
            )
            .optional()
        })
        .await
    }
    async fn find_child_workflow_run(
        &self,
        parent_run_id: Uuid,
        parent_seq: u64,
    ) -> Result<Option<WorkflowRunRecord>, StorageError> {
        self.with_conn(move |conn| {
            conn.query_row(
                &format!(
                    "SELECT {RUN_COLUMNS} FROM workflow_runs WHERE parent_run_id = ?1 AND parent_seq = ?2"
                ),
                params![parent_run_id.to_string(), parent_seq as i64],
                run_row,
            )
            .optional()
        })
        .await
    }

    async fn list_workflow_runs(
        &self,
        topic_id: Uuid,
    ) -> Result<Vec<WorkflowRunRecord>, StorageError> {
        self.with_conn(move |conn| { let mut stmt = conn.prepare(&format!("SELECT {RUN_COLUMNS} FROM workflow_runs WHERE topic_id = ?1 ORDER BY created_at DESC"))?; stmt.query_map([topic_id.to_string()], run_row)?.collect() }).await
    }
    async fn try_transition_workflow_run_state(
        &self,
        id: Uuid,
        from: &str,
        to: &str,
    ) -> Result<bool, StorageError> {
        let from = from.to_string();
        let to = to.to_string();
        let now = Utc::now().to_rfc3339();
        self.with_conn(move |conn| {
            // A terminal target stamps its completion here rather than in a
            // second write, so a claimed cancellation needs no follow-up to
            // be a finished run. A run set going again leaves behind the
            // account of having stopped for good, and who had read of it:
            // the ending it comes to is news.
            let tx = conn.unchecked_transaction()?;
            let count = tx.execute(
                "UPDATE workflow_runs SET state=?3, wake_at=NULL, timer_wake_at=NULL, \
                 terminal_account_json=CASE WHEN ?3='running' THEN NULL \
                     ELSE terminal_account_json END, \
                 completed_at=CASE WHEN ?3 IN ('completed', 'failed', 'cancelled') \
                     THEN ?4 ELSE NULL END \
                 WHERE id=?1 AND state=?2",
                params![id.to_string(), from, to, now],
            )?;
            if count > 0 && to == "running" {
                tx.execute(
                    "DELETE FROM workflow_run_acknowledgements WHERE run_id=?1",
                    [id.to_string()],
                )?;
            }
            tx.commit()?;
            Ok(count > 0)
        })
        .await
    }

    async fn set_workflow_run_parked(
        &self,
        id: Uuid,
        wake_at: DateTime<Utc>,
    ) -> Result<(), StorageError> {
        self.with_conn(move |conn| {
            conn.execute(
                "UPDATE workflow_runs SET state='parked', wake_at=?2, timer_wake_at=?2, completed_at=NULL WHERE id=?1",
                params![id.to_string(), wake_at.to_rfc3339()],
            )?;
            Ok(())
        })
        .await
    }

    async fn park_waiting_workflow_run(
        &self,
        id: Uuid,
        timer: Option<DateTime<Utc>>,
        kinds: &[String],
        holds: &[Uuid],
    ) -> Result<Option<DateTime<Utc>>, StorageError> {
        let wake_at = timer.unwrap_or_else(|| Utc::now() + chrono::Duration::days(36500));
        let kinds = serde_json::to_string(kinds)
            .map_err(|error| StorageError::QueryFailed(error.to_string()))?;
        let holds = serde_json::to_string(holds)
            .map_err(|error| StorageError::QueryFailed(error.to_string()))?;
        self.with_conn(move |conn| {
            let changed = conn.execute(
                "UPDATE workflow_runs SET state='parked', wake_at=?2, timer_wake_at=?3, completed_at=NULL
                 WHERE id=?1 AND state='running'
                   AND NOT EXISTS (
                     SELECT 1 FROM workflow_run_events
                     WHERE run_id=?1 AND delivered_at IS NULL
                       AND kind IN (SELECT value FROM json_each(?4))
                   ) AND NOT EXISTS (
                     SELECT value FROM json_each(?5)
                     EXCEPT SELECT id FROM workflow_run_holds WHERE run_id=?1 AND state='open'
                   )",
                params![id.to_string(), wake_at.to_rfc3339(), timer.map(|t| t.to_rfc3339()), kinds, holds],
            )?;
            Ok((changed == 1).then_some(wake_at))
        })
        .await
    }

    async fn list_due_parked_workflow_runs(
        &self,
        now: DateTime<Utc>,
    ) -> Result<Vec<WorkflowRunRecord>, StorageError> {
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {RUN_COLUMNS} FROM workflow_runs \
                 WHERE state = 'parked' AND wake_at <= ?1 ORDER BY wake_at ASC"
            ))?;
            stmt.query_map([now.to_rfc3339()], run_row)?.collect()
        })
        .await
    }

    async fn list_parked_workflow_runs(&self) -> Result<Vec<WorkflowRunRecord>, StorageError> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {RUN_COLUMNS} FROM workflow_runs WHERE state = 'parked' ORDER BY wake_at ASC"
            ))?;
            stmt.query_map([], run_row)?.collect()
        })
        .await
    }

    async fn list_interrupted_workflow_runs(&self) -> Result<Vec<WorkflowRunRecord>, StorageError> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {RUN_COLUMNS} FROM workflow_runs \
                 WHERE state = 'interrupted' ORDER BY created_at ASC"
            ))?;
            stmt.query_map([], run_row)?.collect()
        })
        .await
    }

    async fn update_workflow_run_state(
        &self,
        id: Uuid,
        state: &str,
        final_output: Option<serde_json::Value>,
        handover: Option<serde_json::Value>,
        error_message: Option<&str>,
    ) -> Result<(), StorageError> {
        let state = state.to_string();
        let output = final_output
            .map(|v| serde_json::to_string(&v))
            .transpose()
            .map_err(|e| StorageError::QueryFailed(e.to_string()))?;
        let handover = handover
            .map(|value| serde_json::to_string(&value))
            .transpose()
            .map_err(|error| StorageError::QueryFailed(error.to_string()))?;
        let error = error_message.map(str::to_string);
        let now = Utc::now().to_rfc3339();
        self.with_conn(move |conn| {
            let tx = conn.unchecked_transaction()?;
            let changed = tx.execute("UPDATE workflow_runs SET state=?2, final_output_json=?3, handover_json=?4, error_message=?5, wake_at=NULL, timer_wake_at=NULL, completed_at=CASE WHEN ?2='running' THEN NULL ELSE ?6 END WHERE id=?1 AND (?2 NOT IN ('completed', 'failed', 'cancelled') OR state NOT IN ('completed', 'failed', 'cancelled'))", params![id.to_string(),state,output,handover,error,now])?;
            if changed > 0 && matches!(state.as_str(), "completed" | "failed" | "cancelled") {
                tx.execute("UPDATE workflow_run_holds SET state='closed' WHERE run_id=?1 AND state='open'", [id.to_string()])?;
            }
            tx.commit()?;
            Ok(())
        }).await
    }
    async fn set_workflow_run_terminal_account(
        &self,
        id: Uuid,
        account: serde_json::Value,
    ) -> Result<(), StorageError> {
        let account = serde_json::to_string(&account)
            .map_err(|error| StorageError::QueryFailed(error.to_string()))?;
        self.with_conn(move |conn| {
            let tx = conn.unchecked_transaction()?;
            let run_id = id.to_string();
            let changed = tx.execute(
                "UPDATE workflow_runs SET terminal_account_json=?2
                 WHERE id=?1 AND (terminal_account_json IS NULL OR state='running')
                   AND (json_extract(?2,'$.ending.ending') IS NOT 'interrupted_without_resume'
                        OR state IN ('parked', 'interrupted'))",
                params![run_id, account],
            )?;
            if changed == 1 {
                close_finished_worker_questions(&tx, Some(&run_id))?;
            }
            tx.commit()?;
            Ok(())
        })
        .await
    }
    async fn try_finalise_workflow_run(
        &self,
        id: Uuid,
        finalisation: WorkflowRunFinalisation,
    ) -> Result<Option<Vec<WorkflowJournalRecord>>, StorageError> {
        self.with_conn(move |conn| {
            let tx = conn.unchecked_transaction()?;
            let run_id = id.to_string();
            let now = Utc::now().to_rfc3339();
            let claimed = tx.execute(
                "UPDATE workflow_runs
                 SET state=?2, terminal_account_json=?3, final_output_json=?4,
                     handover_json=?5, error_message=?6, wake_at=NULL, timer_wake_at=NULL,
                     completed_at=?7
                 WHERE id=?1 AND state=?8",
                params![
                    run_id,
                    finalisation.state,
                    finalisation.account.to_string(),
                    finalisation.output.map(|value| value.to_string()),
                    finalisation.handover.map(|value| value.to_string()),
                    finalisation.error,
                    now,
                    finalisation.expected_state,
                ],
            )? == 1;
            if !claimed {
                return Ok(Ok(None));
            }
            close_finished_worker_questions(&tx, Some(&run_id))?;
            tx.execute("UPDATE workflow_run_holds SET state='closed' WHERE run_id=?1 AND state='open'", [&run_id])?;
            let (count, mut order): (i64, i64) = tx.query_row(
                "SELECT COUNT(*), COALESCE(MAX(completed_order), 0) FROM workflow_journal WHERE run_id=?1",
                [&run_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            if count as usize != finalisation.journal_len || order as u64 != finalisation.journal_last_completion {
                return Ok(Err(StorageError::QueryFailed(
                    "workflow journal changed before finalisation".into(),
                )));
            }
            let mut entries = Vec::new();
            if let Some(mut settlement) = finalisation.cut_short {
                let started = {
                    let mut statement = tx.prepare(
                        "SELECT id FROM workflow_journal
                         WHERE run_id=?1 AND status='started' AND kind!='terminal_budget' ORDER BY seq",
                    )?;
                    statement
                        .query_map([&run_id], |row| uuid(row.get(0)?))?
                        .collect::<Result<Vec<_>, _>>()?
                };
                let termination = settlement.termination.to_string();
                for entry_id in started {
                    order += 1;
                    let metadata = settlement.metadata.remove(&entry_id).map(|value| value.to_string());
                    tx.execute(
                        "UPDATE workflow_journal
                         SET status='failed', error_message=?2, completed_order=?3, completed_at=?4,
                             termination_json=?5, terminal_metadata_json=COALESCE(?6, terminal_metadata_json)
                         WHERE id=?1",
                        params![entry_id.to_string(), settlement.error, order, now, termination, metadata],
                    )?;
                    entries.push(entry_id);
                }
                for turn_id in settlement.turns {
                    super::provider_round::interrupt_open_rounds(
                        &tx,
                        turn_id,
                        &now,
                        &settlement.open_round_outcome.to_string(),
                    )?;
                }
            }
            for (closure, result) in finalisation.held_worker_closures {
                let id = Uuid::new_v4();
                order += 1;
                tx.execute(
                    "INSERT INTO workflow_journal (id, run_id, seq, completed_order, kind, status,
                        args_hash, request_json, result_json, started_at, completed_at)
                     VALUES (?1, ?2, ?3, ?4, 'worker', 'completed', ?5, ?6, ?7, ?8, ?8)",
                    params![id.to_string(), run_id, closure.seq as i64, order, closure.args_hash,
                        closure.request.to_string(), result.to_string(), now],
                )?;
                entries.push(id);
            }
            let intent = finalisation.budget_intent;
            let previous = tx.query_row(
                "SELECT id, args_hash FROM workflow_journal WHERE run_id=?1 AND kind='terminal_budget'",
                [&run_id],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            ).optional()?;
            let budget_id = match previous {
                Some((_, hash)) if hash != intent.args_hash => {
                    return Ok(Err(StorageError::QueryFailed(
                        "terminal budget intent does not match".into(),
                    )));
                }
                Some((id, _)) => uuid(id)?,
                None => {
                    let id = Uuid::new_v4();
                    tx.execute(
                        "INSERT INTO workflow_journal (id, run_id, seq, kind, status, args_hash, request_json, started_at)
                         VALUES (?1, ?2, ?3, 'terminal_budget', 'started', ?4, ?5, ?6)",
                        params![id.to_string(), run_id, intent.seq as i64, intent.args_hash, intent.request.to_string(), now],
                    )?;
                    id
                }
            };
            tx.execute(
                "UPDATE workflow_journal
                 SET status='completed', result_json=?2, completed_order=?3, completed_at=?4,
                     error_message=NULL, termination_json=NULL
                 WHERE id=?1",
                params![budget_id.to_string(), finalisation.budget_reading.to_string(), order + 1, now],
            )?;
            entries.push(budget_id);
            for event in finalisation.audit_events {
                super::audit::insert_audit_event(&tx, event)?;
            }
            let entries = entries.into_iter().map(|id| tx.query_row(
                &format!("SELECT {JOURNAL_COLUMNS} FROM workflow_journal WHERE id=?1"),
                [id.to_string()],
                journal_row,
            )).collect::<Result<Vec<_>, _>>()?;
            tx.commit()?;
            Ok(Ok(Some(entries)))
        })
        .await?
    }

    async fn record_gateway_interruption(
        &self,
        detected_at: DateTime<Utc>,
    ) -> Result<GatewayInterruptionCounts, StorageError> {
        let stamp = detected_at.to_rfc3339();
        self.with_conn(move |conn| {
            let tx = conn.unchecked_transaction()?;
            let mut counts = GatewayInterruptionCounts::default();
            for (state, run_state) in [("running", "running"), ("parked", "parked")] {
                let entry = serde_json::json!({ "detected_at": stamp, "run_state": run_state });
                let appended = tx.execute(
                    "UPDATE workflow_runs SET interruptions_json = json_insert(interruptions_json, '$[#]', json(?2)) WHERE state = ?1",
                    params![state, entry.to_string()],
                )? as u64;
                match state {
                    "running" => counts.running_interrupted = appended,
                    _ => counts.parked = appended,
                }
            }
            tx.execute(
                "UPDATE workflow_runs SET state='interrupted', completed_at=NULL WHERE state='running'",
                [],
            )?;
            tx.commit()?;
            Ok(counts)
        })
        .await
    }

    async fn create_workflow_run_event(
        &self,
        event: NewWorkflowRunEvent,
    ) -> Result<WorkflowRunEventRecord, StorageError> {
        self.with_conn(move |conn| insert_run_event(conn, event))
            .await
    }

    async fn post_external_workflow_run_event(
        &self,
        event: NewWorkflowRunEvent,
        question_seq: Option<u64>,
    ) -> Result<Option<(WorkflowRunEventRecord, bool)>, StorageError> {
        self.with_conn(move |conn| {
            let tx = conn.unchecked_transaction()?;
            let id = event.run_id.to_string();
            let state: Option<String> = tx
                .query_row(
                    &format!(
                        "SELECT r.state FROM workflow_runs r WHERE r.id=?1 AND NOT {NEVER_GOES_ON}"
                    ),
                    [&id],
                    |row| row.get(0),
                )
                .optional()?;
            let Some("running" | "parked" | "interrupted") = state.as_deref() else {
                return Ok(None);
            };
            if let Some(seq) = question_seq {
                let query = format!(
                    "SELECT EXISTS(SELECT 1 FROM {} AND q.seq=?2
                       AND json_extract(q.payload_json,'$.nonce')=?3
                       AND NOT EXISTS (
                          SELECT 1 FROM workflow_runs r WHERE r.id=q.run_id AND {NEVER_GOES_ON}
                       ))",
                    open_event_questions(true)
                );
                let available: bool = tx.query_row(
                    &query,
                    params![id, seq as i64, event.payload["nonce"].as_str()],
                    |row| row.get(0),
                )?;
                if !available {
                    return Ok(None);
                }
            }
            let record = insert_run_event(&tx, event)?;
            let woken = tx.execute(
                "UPDATE workflow_runs SET wake_at=?2 WHERE id=?1 AND state='parked'",
                params![id, Utc::now().to_rfc3339()],
            )?;
            tx.commit()?;
            Ok(Some((record, woken == 1)))
        })
        .await
    }

    async fn list_pending_workflow_run_events(
        &self,
        run_id: Uuid,
    ) -> Result<Vec<WorkflowRunEventRecord>, StorageError> {
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {RUN_EVENT_COLUMNS} FROM workflow_run_events \
                 WHERE run_id = ?1 AND delivered_at IS NULL ORDER BY seq ASC"
            ))?;
            stmt.query_map([run_id.to_string()], run_event_row)?
                .collect()
        })
        .await
    }

    async fn list_workflow_run_events(
        &self,
        run_id: Uuid,
    ) -> Result<Vec<WorkflowRunEventRecord>, StorageError> {
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {RUN_EVENT_COLUMNS} FROM workflow_run_events \
                 WHERE run_id = ?1 ORDER BY seq ASC"
            ))?;
            stmt.query_map([run_id.to_string()], run_event_row)?
                .collect()
        })
        .await
    }

    async fn mark_workflow_run_events_delivered(
        &self,
        run_id: Uuid,
        up_to_seq: u64,
        delivered_wake_seq: u64,
    ) -> Result<u64, StorageError> {
        let now = Utc::now();
        self.with_conn(move |conn| {
            let count = conn.execute(
                "UPDATE workflow_run_events SET delivered_wake_seq = ?3, delivered_at = ?4 \
                 WHERE run_id = ?1 AND seq <= ?2 AND delivered_at IS NULL AND kind <> ?5",
                params![
                    run_id.to_string(),
                    up_to_seq as i64,
                    delivered_wake_seq as i64,
                    now.to_rfc3339(),
                    // Work somebody asked for is taken up one by one, never
                    // cleared along with a batch the script has judged.
                    BOARD_SPECIALIST_REQUESTED_EVENT
                ],
            )?;
            Ok(count as u64)
        })
        .await
    }

    async fn mark_workflow_run_event_delivered(
        &self,
        run_id: Uuid,
        event_seq: u64,
        delivered_wake_seq: u64,
    ) -> Result<bool, StorageError> {
        let now = Utc::now();
        self.with_conn(move |conn| {
            let changed = conn.execute(
                "UPDATE workflow_run_events SET delivered_wake_seq = ?3, delivered_at = ?4 \
                 WHERE run_id = ?1 AND seq = ?2 AND delivered_at IS NULL",
                params![
                    run_id.to_string(),
                    event_seq as i64,
                    delivered_wake_seq as i64,
                    now.to_rfc3339()
                ],
            )?;
            Ok(changed == 1)
        })
        .await
    }

    async fn create_workflow_run_hold(
        &self,
        hold: NewWorkflowRunHold,
    ) -> Result<WorkflowRunHoldRecord, StorageError> {
        let id = Uuid::new_v4();
        let now = Utc::now();
        let verdicts = serde_json::to_string(&hold.verdicts)
            .map_err(|e| StorageError::QueryFailed(e.to_string()))?;
        self.with_conn(move |conn| {
            // Seq assignment and the idempotency key live in one statement,
            // as they do for a posted event: a replayed raise inserts
            // nothing and reads back the decision the original run opened.
            conn.execute(
                "INSERT INTO workflow_run_holds (id, run_id, journal_entry_id, seq, content, verdicts_json, state, raised_at) \
                 VALUES (?1, ?2, ?3, (SELECT COALESCE(MAX(seq), 0) + 1 FROM workflow_run_holds WHERE run_id = ?2), ?4, ?5, 'open', ?6) \
                 ON CONFLICT(journal_entry_id) DO NOTHING",
                params![
                    id.to_string(),
                    hold.run_id.to_string(),
                    hold.journal_entry_id.to_string(),
                    hold.content,
                    verdicts,
                    now.to_rfc3339()
                ],
            )?;
            conn.query_row(
                &format!(
                    "SELECT {RUN_HOLD_COLUMNS} FROM workflow_run_holds WHERE journal_entry_id = ?1"
                ),
                [hold.journal_entry_id.to_string()],
                run_hold_row,
            )
        })
        .await
    }

    async fn get_workflow_run_hold(
        &self,
        id: Uuid,
    ) -> Result<Option<WorkflowRunHoldRecord>, StorageError> {
        self.with_conn(move |conn| {
            conn.query_row(
                &format!("SELECT {RUN_HOLD_COLUMNS} FROM workflow_run_holds WHERE id = ?1"),
                [id.to_string()],
                run_hold_row,
            )
            .optional()
        })
        .await
    }

    async fn list_workflow_run_holds(
        &self,
        run_id: Uuid,
    ) -> Result<Vec<WorkflowRunHoldRecord>, StorageError> {
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {RUN_HOLD_COLUMNS} FROM workflow_run_holds \
                 WHERE run_id = ?1 ORDER BY seq ASC"
            ))?;
            stmt.query_map([run_id.to_string()], run_hold_row)?
                .collect()
        })
        .await
    }

    async fn list_open_workflow_run_holds(
        &self,
        topic_id: Uuid,
    ) -> Result<Vec<WorkflowRunHoldRecord>, StorageError> {
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {} FROM workflow_run_holds h \
                 JOIN workflow_runs r ON r.id = h.run_id \
                 WHERE r.topic_id = ?1 AND h.state = 'open' AND NOT {NEVER_GOES_ON} \
                 ORDER BY h.raised_at ASC",
                RUN_HOLD_COLUMNS
                    .split(", ")
                    .map(|column| format!("h.{column}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ))?;
            stmt.query_map([topic_id.to_string()], run_hold_row)?
                .collect()
        })
        .await
    }

    async fn close_open_workflow_run_holds(&self, run_id: Uuid) -> Result<u64, StorageError> {
        self.with_conn(move |conn| {
            let changed = conn.execute(
                "UPDATE workflow_run_holds SET state = 'closed' WHERE run_id = ?1 AND state = 'open'",
                [run_id.to_string()],
            )?;
            Ok(changed as u64)
        })
        .await
    }

    async fn answer_workflow_run_hold(
        &self,
        id: Uuid,
        answer: WorkflowRunHoldAnswer,
    ) -> Result<WorkflowHoldSettlement, StorageError> {
        let now = Utc::now();
        self.with_conn(move |conn| {
            let tx = conn.unchecked_transaction()?;
            // Only an open hold on a run that can still resume settles.
            // A second answerer arriving behind the first changes nothing
            // and is told it lost; so does an answer that arrives after the
            // run went terminal, so cancellation and answer have one winner
            // rather than a verdict attributed to a run that cannot take it.
            let changed = tx.execute(
                &format!(
                    "UPDATE workflow_run_holds \
                 SET state = 'answered', verdict = ?2, answer_surface = ?3, answer_agent_id = ?4, \
                     answer_session_id = ?5, answer_turn_id = ?6, answered_at = ?7, \
                     answer_note = ?8 \
                 WHERE id = ?1 AND state = 'open' AND EXISTS (\
                     SELECT 1 FROM workflow_runs r \
                     WHERE r.id = workflow_run_holds.run_id \
                       AND NOT {NEVER_GOES_ON}\
                 )"
                ),
                params![
                    id.to_string(),
                    answer.verdict,
                    answer.surface,
                    answer.agent_id,
                    answer.session_id.map(|id| id.to_string()),
                    answer.turn_id.map(|id| id.to_string()),
                    now.to_rfc3339(),
                    answer.note,
                ],
            )?;
            if changed != 1 {
                return Ok(WorkflowHoldSettlement::default());
            }
            // The verdict and the run's wake commit together: a parked run
            // whose decision has been made is due in the same instant it is
            // answered, so no crash can strand an answered hold on a run
            // still sleeping on its distant wake time.
            let woken = tx.execute(
                "UPDATE workflow_runs SET wake_at=?2 \
                 WHERE id=(SELECT run_id FROM workflow_run_holds WHERE id=?1) \
                   AND state='parked'",
                params![id.to_string(), now.to_rfc3339()],
            )?;
            tx.commit()?;
            Ok(WorkflowHoldSettlement {
                settled: true,
                wake_provisioned: woken == 1,
            })
        })
        .await
    }

    async fn create_workflow_run_hold_rejection(
        &self,
        rejection: NewWorkflowRunHoldRejection,
    ) -> Result<Option<WorkflowRunHoldRejectionRecord>, StorageError> {
        let id = Uuid::new_v4();
        let now = Utc::now();
        self.with_conn(move |conn| {
            let inserted = conn.execute(
                &format!("INSERT INTO workflow_run_hold_rejections (id, hold_id, attempted_verdict, feedback, source_surface, source_agent_id, source_session_id, source_turn_id, rejected_at) \
                 SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9 \
                 WHERE EXISTS (\
                     SELECT 1 FROM workflow_run_holds \
                     JOIN workflow_runs r ON r.id = workflow_run_holds.run_id \
                     WHERE workflow_run_holds.id = ?2 \
                       AND workflow_run_holds.state = 'open' \
                       AND NOT {NEVER_GOES_ON}\
                 )"),
                params![
                    id.to_string(),
                    rejection.hold_id.to_string(),
                    rejection.attempted_verdict,
                    rejection.feedback,
                    rejection.source_surface,
                    rejection.source_agent_id,
                    rejection.source_session_id.map(|id| id.to_string()),
                    rejection.source_turn_id.map(|id| id.to_string()),
                    now.to_rfc3339()
                ],
            )?;
            if inserted == 0 {
                return Ok(None);
            }
            conn.query_row(
                &format!(
                    "SELECT {RUN_HOLD_REJECTION_COLUMNS} FROM workflow_run_hold_rejections WHERE id = ?1"
                ),
                [id.to_string()],
                run_hold_rejection_row,
            )
            .map(Some)
        })
        .await
    }

    async fn list_workflow_run_hold_rejections(
        &self,
        hold_id: Uuid,
    ) -> Result<Vec<WorkflowRunHoldRejectionRecord>, StorageError> {
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {RUN_HOLD_REJECTION_COLUMNS} FROM workflow_run_hold_rejections \
                 WHERE hold_id = ?1 ORDER BY rejected_at ASC, id ASC"
            ))?;
            stmt.query_map([hold_id.to_string()], run_hold_rejection_row)?
                .collect()
        })
        .await
    }

    async fn create_workflow_journal_intent(
        &self,
        intent: NewWorkflowJournalIntent,
    ) -> Result<WorkflowJournalRecord, StorageError> {
        let id = Uuid::new_v4();
        let now = Utc::now();
        let request = serde_json::to_string(&intent.request)
            .map_err(|e| StorageError::QueryFailed(e.to_string()))?;
        self.with_conn(move |conn| { conn.execute("INSERT INTO workflow_journal (id, run_id, seq, kind, status, args_hash, request_json, effect_kind, idempotency_key, target_kind, started_at) VALUES (?1, ?2, ?3, ?4, 'started', ?5, ?6, ?7, ?8, ?9, ?10)", params![id.to_string(),intent.run_id.to_string(),intent.seq as i64,intent.kind,intent.args_hash,request,intent.effect_kind,intent.idempotency_key.map(|v|v.to_string()),intent.target_kind,now.to_rfc3339()])?; conn.query_row(&format!("SELECT {JOURNAL_COLUMNS} FROM workflow_journal WHERE id=?1"),[id.to_string()],journal_row) }).await
    }

    async fn create_failed_workflow_journal_entry(
        &self,
        intent: NewWorkflowJournalIntent,
        error_message: &str,
    ) -> Result<WorkflowJournalRecord, StorageError> {
        let id = Uuid::new_v4();
        let now = Utc::now();
        let request = serde_json::to_string(&intent.request)
            .map_err(|e| StorageError::QueryFailed(e.to_string()))?;
        let error_message = error_message.to_string();
        self.with_conn(move |conn| { let tx=conn.unchecked_transaction()?; let order:i64=tx.query_row("SELECT COALESCE(MAX(completed_order),0)+1 FROM workflow_journal WHERE run_id=?1",[intent.run_id.to_string()],|row|row.get(0))?; tx.execute("INSERT INTO workflow_journal (id, run_id, seq, completed_order, kind, status, args_hash, request_json, error_message, effect_kind, idempotency_key, target_kind, started_at, completed_at) VALUES (?1, ?2, ?3, ?4, ?5, 'failed', ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?12)", params![id.to_string(),intent.run_id.to_string(),intent.seq as i64,order,intent.kind,intent.args_hash,request,error_message,intent.effect_kind,intent.idempotency_key.map(|v|v.to_string()),intent.target_kind,now.to_rfc3339()])?; tx.commit()?; conn.query_row(&format!("SELECT {JOURNAL_COLUMNS} FROM workflow_journal WHERE id=?1"),[id.to_string()],journal_row) }).await
    }

    async fn complete_workflow_journal_entry(
        &self,
        id: Uuid,
        result: serde_json::Value,
    ) -> Result<WorkflowJournalRecord, StorageError> {
        self.with_conn(move |conn| {
            let tx = conn.unchecked_transaction()?;
            let entry = complete_entry(&tx, id, result)?;
            tx.commit()?;
            Ok(entry)
        })
        .await
    }

    async fn set_workflow_journal_terminal_metadata(
        &self,
        id: Uuid,
        metadata: serde_json::Value,
    ) -> Result<WorkflowJournalRecord, StorageError> {
        let metadata = serde_json::to_string(&metadata)
            .map_err(|error| StorageError::QueryFailed(error.to_string()))?;
        self.with_conn(move |connection| {
            connection.execute(
                "UPDATE workflow_journal SET terminal_metadata_json = ?2 WHERE id = ?1",
                params![id.to_string(), metadata],
            )?;
            connection.query_row(
                &format!("SELECT {JOURNAL_COLUMNS} FROM workflow_journal WHERE id = ?1"),
                [id.to_string()],
                journal_row,
            )
        })
        .await
    }

    async fn withdraw_ended_worker_questions(&self, run_id: Uuid) -> Result<u64, StorageError> {
        self.with_conn(move |conn| {
            close_finished_worker_questions(conn, Some(&run_id.to_string()))
                .map(|closed| closed as u64)
        })
        .await
    }

    async fn complete_heard_workflow_entry(
        &self,
        id: Uuid,
        result: serde_json::Value,
        unheard: Vec<u64>,
        from: u64,
    ) -> Result<WorkflowJournalRecord, StorageError> {
        self.with_conn(move |conn| {
            let tx = conn.unchecked_transaction()?;
            let entry = complete_entry(&tx, id, result)?;
            order_answer(&tx, &entry.run_id.to_string(), entry.seq, &unheard, from)?;
            tx.commit()?;
            Ok(entry)
        })
        .await
    }

    async fn order_workflow_answer(
        &self,
        run_id: Uuid,
        seq: u64,
        unheard: Vec<u64>,
        from: u64,
    ) -> Result<(), StorageError> {
        self.with_conn(move |conn| {
            let tx = conn.unchecked_transaction()?;
            order_answer(&tx, &run_id.to_string(), seq, &unheard, from)?;
            tx.commit()
        })
        .await
    }

    async fn fail_workflow_journal_entry_with_details(
        &self,
        id: Uuid,
        error_message: &str,
        request: Option<serde_json::Value>,
        terminal_metadata: Option<serde_json::Value>,
    ) -> Result<WorkflowJournalRecord, StorageError> {
        let request = request
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(|error| StorageError::QueryFailed(error.to_string()))?;
        let terminal_metadata = terminal_metadata
            .map(|metadata| serde_json::to_string(&metadata))
            .transpose()
            .map_err(|error| StorageError::QueryFailed(error.to_string()))?;
        let error_message = error_message.to_string();
        let now = Utc::now();
        self.with_conn(move |conn| {
            let tx = conn.unchecked_transaction()?;
            let run_id: String = tx.query_row(
                "SELECT run_id FROM workflow_journal WHERE id=?1",
                [id.to_string()],
                |row| row.get(0),
            )?;
            let order: i64 = tx.query_row(
                "SELECT COALESCE(MAX(completed_order),0)+1 FROM workflow_journal WHERE run_id=?1",
                [&run_id],
                |row| row.get(0),
            )?;
            tx.execute(
                "UPDATE workflow_journal SET status='failed', error_message=?2, completed_order=?3, \
                 completed_at=?4, request_json=COALESCE(?5, request_json), \
                 terminal_metadata_json=CASE WHEN ?6 IS NULL THEN terminal_metadata_json \
                     ELSE json_patch(COALESCE(terminal_metadata_json, '{}'), ?6) END WHERE id=?1",
                params![id.to_string(), error_message, order, now.to_rfc3339(), request, terminal_metadata],
            )?;
            close_finished_worker_questions(&tx, Some(&run_id))?;
            tx.commit()?;
            conn.query_row(
                &format!("SELECT {JOURNAL_COLUMNS} FROM workflow_journal WHERE id=?1"),
                [id.to_string()],
                journal_row,
            )
        })
        .await
    }

    async fn record_workflow_call_dispatch(
        &self,
        id: Uuid,
        dispatch: serde_json::Value,
    ) -> Result<(), StorageError> {
        let dispatch = serde_json::to_string(&dispatch)
            .map_err(|e| StorageError::QueryFailed(e.to_string()))?;
        let updated = self
            .with_conn(move |conn| {
                conn.execute(
                    "UPDATE workflow_journal SET dispatch_json=?2 WHERE id=?1",
                    params![id.to_string(), dispatch],
                )
            })
            .await?;
        // An update that matches nothing means the entry this record belongs
        // to is not there. Reporting success would leave the caller believing
        // the account was written.
        if updated == 0 {
            return Err(StorageError::NotFound {
                entity: "workflow journal entry".to_string(),
                id: id.to_string(),
            });
        }
        Ok(())
    }

    async fn open_workflow_call_attempt(
        &self,
        id: Uuid,
        attempt: serde_json::Value,
    ) -> Result<Vec<serde_json::Value>, StorageError> {
        self.with_conn(move |conn| {
            let tx = conn.unchecked_transaction()?;
            let Some(earlier) = read_call_attempts(&tx, id)? else {
                return Ok(None);
            };
            let mut attempts = earlier.clone();
            attempts.push(attempt);
            write_call_attempts(&tx, id, &attempts)?;
            tx.commit()?;
            Ok(Some(earlier))
        })
        .await?
        .ok_or_else(|| StorageError::NotFound {
            entity: "workflow journal entry".to_string(),
            id: id.to_string(),
        })
    }

    async fn resolve_workflow_call_attempt(
        &self,
        id: Uuid,
        resolution: serde_json::Value,
    ) -> Result<(), StorageError> {
        self.with_conn(move |conn| {
            let tx = conn.unchecked_transaction()?;
            let Some(mut attempts) = read_call_attempts(&tx, id)? else {
                return Ok(None);
            };
            // The open attempt is the latest one no turn has resolved. The
            // resolution merges over it, so the cause and opening time the
            // run wrote stay beside what the turn resolved.
            let Some(open) = attempts.iter().rposition(|attempt| {
                attempt
                    .get("turn_id")
                    .is_none_or(serde_json::Value::is_null)
            }) else {
                return Ok(Some(Err(StorageError::QueryFailed(format!(
                    "workflow journal entry {id} has no open attempt to resolve"
                )))));
            };
            if let (serde_json::Value::Object(target), serde_json::Value::Object(fields)) =
                (&mut attempts[open], resolution)
            {
                target.extend(fields);
            }
            write_call_attempts(&tx, id, &attempts)?;
            tx.commit()?;
            Ok(Some(Ok(())))
        })
        .await?
        .ok_or_else(|| StorageError::NotFound {
            entity: "workflow journal entry".to_string(),
            id: id.to_string(),
        })?
    }

    async fn list_workflow_journal(
        &self,
        run_id: Uuid,
    ) -> Result<Vec<WorkflowJournalRecord>, StorageError> {
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {JOURNAL_COLUMNS} FROM workflow_journal WHERE run_id=?1 ORDER BY seq"
            ))?;
            stmt.query_map([run_id.to_string()], journal_row)?.collect()
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{NewAuditEvent, NewTopic, TopicStore};

    fn finalisation(journal_len: usize, run_id: Uuid) -> WorkflowRunFinalisation {
        WorkflowRunFinalisation {
            expected_state: "running",
            state: "cancelled",
            output: None,
            handover: None,
            error: None,
            account: serde_json::json!({}),
            cut_short: None,
            held_worker_closures: Vec::new(),
            journal_len,
            journal_last_completion: 0,
            budget_intent: NewWorkflowJournalIntent {
                run_id,
                seq: i64::MAX as u64,
                kind: "terminal_budget".into(),
                args_hash: "terminal".into(),
                request: serde_json::json!({ "budget": "terminal" }),
                effect_kind: None,
                idempotency_key: None,
                target_kind: None,
            },
            budget_reading: serde_json::json!({ "spent": 0 }),
            audit_events: vec![NewAuditEvent {
                id: Uuid::new_v4().to_string(),
                session_id: None,
                entity_kind: "workflow_run".into(),
                entity_id: run_id.to_string(),
                event_kind: "cancelled".into(),
                summary: "Workflow run cancelled".into(),
                metadata: serde_json::json!({}),
            }],
        }
    }

    async fn ending_events(storage: &SqliteStorage, run_id: Uuid) -> usize {
        crate::AuditStore::list_audit_events_filtered(
            storage,
            crate::AuditEventFilter {
                entity_kind: Some("workflow_run".into()),
                entity_id: Some(run_id.to_string()),
                event_kind: Some("cancelled".into()),
                limit: 10,
                ..Default::default()
            },
        )
        .await
        .expect("audit events")
        .len()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_run_s_ending_and_its_audit_events_are_written_together_or_not_at_all() {
        let storage = SqliteStorage::in_memory().expect("storage");
        let topic = crate::TopicStore::general_scope(&storage)
            .await
            .expect("topic");
        let run = storage
            .create_workflow_run(crate::fixtures::new_workflow_run(topic.id))
            .await
            .expect("run");

        // The journal changed since the ending was assembled: nothing of it
        // is written, its audit event included.
        let refused = storage
            .try_finalise_workflow_run(run.id, finalisation(1, run.id))
            .await;
        assert!(refused.is_err());
        let unchanged = storage.get_workflow_run(run.id).await.unwrap().unwrap();
        assert_eq!(unchanged.state, "running");
        assert_eq!(ending_events(&storage, run.id).await, 0);

        let settled = storage
            .try_finalise_workflow_run(run.id, finalisation(0, run.id))
            .await
            .expect("finalise");
        assert!(settled.is_some());
        let ended = storage.get_workflow_run(run.id).await.unwrap().unwrap();
        assert_eq!(ended.state, "cancelled");
        assert_eq!(ending_events(&storage, run.id).await, 1);

        // A second ending loses its claim and writes no second event.
        let lost = storage
            .try_finalise_workflow_run(run.id, finalisation(0, run.id))
            .await
            .expect("finalise again");
        assert!(lost.is_none());
        assert_eq!(ending_events(&storage, run.id).await, 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn run_accounts_ending_receipts_are_bounded_durable_and_scoped() {
        let storage = SqliteStorage::in_memory().expect("storage");
        let topic = crate::TopicStore::general_scope(&storage)
            .await
            .expect("topic");
        let other = storage
            .create(crate::NewTopic {
                name: "other".into(),
                slug: "other".parse().expect("slug"),
            })
            .await
            .expect("other topic");
        for _ in 0..103 {
            let run = storage
                .create_workflow_run(crate::fixtures::new_workflow_run(topic.id))
                .await
                .expect("run");
            storage
                .update_workflow_run_state(run.id, "completed", None, None, None)
                .await
                .expect("finish");
        }
        let foreign = storage
            .create_workflow_run(crate::fixtures::new_workflow_run(other.id))
            .await
            .expect("foreign");
        storage
            .update_workflow_run_state(foreign.id, "failed", None, None, None)
            .await
            .expect("finish foreign");
        let page = storage
            .list_unacknowledged_workflow_runs(topic.id, "lead", 100)
            .await
            .expect("page");
        assert_eq!(page.len(), 100, "the caller's limit bounds the page");
        assert!(page.iter().all(|run| run.topic_id == topic.id));
        let acknowledged = page.iter().map(|run| run.id).collect::<Vec<_>>();
        storage
            .acknowledge_workflow_runs(topic.id, "lead", &acknowledged)
            .await
            .expect("acknowledge");
        storage
            .acknowledge_workflow_runs(topic.id, "lead", &acknowledged)
            .await
            .expect("repeat acknowledgement");
        let remaining = storage
            .list_unacknowledged_workflow_runs(topic.id, "lead", 100)
            .await
            .expect("next page");
        assert_eq!(
            remaining.len(),
            3,
            "acknowledgements are durable and deduplicated"
        );
        assert!(remaining.iter().all(|run| !acknowledged.contains(&run.id)));
        assert_eq!(
            storage
                .list_unacknowledged_workflow_runs(topic.id, "schedule", 100)
                .await
                .expect("other consumer")
                .len(),
            100
        );
        storage
            .acknowledge_workflow_runs(topic.id, "lead", &[foreign.id])
            .await
            .expect("cross-topic acknowledgement");
        assert_eq!(
            storage
                .list_unacknowledged_workflow_runs(other.id, "lead", 100)
                .await
                .expect("foreign still owed")
                .len(),
            1
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn list_parked_workflow_runs_returns_only_parked_runs_across_topics() {
        let storage = SqliteStorage::in_memory().expect("storage");
        let first_topic = storage
            .create(NewTopic {
                name: "first workflow topic".into(),
                slug: "first-workflow-topic".parse().expect("slug"),
            })
            .await
            .expect("first topic");
        let second_topic = storage
            .create(NewTopic {
                name: "second workflow topic".into(),
                slug: "second-workflow-topic".parse().expect("slug"),
            })
            .await
            .expect("second topic");
        let new_run = |topic_id| NewWorkflowRun {
            ..crate::fixtures::new_workflow_run(topic_id)
        };

        let parked_first = storage
            .create_workflow_run(new_run(first_topic.id))
            .await
            .expect("first parked run");
        storage
            .set_workflow_run_parked(parked_first.id, Utc::now() + chrono::Duration::hours(2))
            .await
            .expect("park first run");
        let running = storage
            .create_workflow_run(new_run(first_topic.id))
            .await
            .expect("running run");
        let parked_second = storage
            .create_workflow_run(new_run(second_topic.id))
            .await
            .expect("second parked run");
        storage
            .set_workflow_run_parked(parked_second.id, Utc::now() + chrono::Duration::hours(1))
            .await
            .expect("park second run");

        let parked = storage
            .list_parked_workflow_runs()
            .await
            .expect("list parked runs");
        assert_eq!(
            parked.iter().map(|run| run.id).collect::<Vec<_>>(),
            vec![parked_second.id, parked_first.id],
            "the lister includes parked runs from every topic in wake order"
        );
        assert!(
            parked.iter().all(|run| run.state == "parked"),
            "the lister excludes non-parked runs"
        );
        assert!(
            !parked.iter().any(|run| run.id == running.id),
            "running workflows are not recovery owners"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_hold_is_keyed_to_its_raise_and_stops_being_parkable_once_answered() {
        let storage = SqliteStorage::in_memory().expect("storage");
        let topic = storage
            .create(NewTopic {
                name: "hold-store".into(),
                slug: "hold-store".parse().expect("slug"),
            })
            .await
            .expect("topic");
        let run = storage
            .create_workflow_run(NewWorkflowRun {
                ..crate::fixtures::new_workflow_run(topic.id)
            })
            .await
            .expect("run");
        let entry = storage
            .create_workflow_journal_intent(NewWorkflowJournalIntent {
                run_id: run.id,
                seq: 0,
                kind: "hold".into(),
                args_hash: "hash".into(),
                request: serde_json::json!({"action": "raise"}),
                effect_kind: None,
                idempotency_key: None,
                target_kind: None,
            })
            .await
            .expect("raise intent");
        let new_hold = || NewWorkflowRunHold {
            run_id: run.id,
            journal_entry_id: entry.id,
            content: "Ship the release?".into(),
            verdicts: vec!["ship".into(), "hold".into()],
        };
        let hold = storage
            .create_workflow_run_hold(new_hold())
            .await
            .expect("open the hold");
        let redone = storage
            .create_workflow_run_hold(new_hold())
            .await
            .expect("redo the raise");
        assert_eq!(
            redone.id, hold.id,
            "a redone raise reads its own decision back instead of opening a second one"
        );

        assert!(
            storage
                .park_waiting_workflow_run(run.id, None, &[], &[hold.id])
                .await
                .expect("park on the open hold")
                .is_some(),
            "a run waiting on an open hold parks"
        );
        storage
            .update_workflow_run_state(run.id, "running", None, None, None)
            .await
            .expect("resume");
        assert!(
            storage
                .answer_workflow_run_hold(
                    hold.id,
                    WorkflowRunHoldAnswer {
                        verdict: "ship".into(),
                        note: None,
                        surface: "agent".into(),
                        agent_id: Some("decider".into()),
                        session_id: Some(Uuid::new_v4()),
                        turn_id: Some(Uuid::new_v4()),
                    },
                )
                .await
                .expect("answer the hold")
                .settled,
            "the first answer wins"
        );
        assert!(
            storage
                .park_waiting_workflow_run(run.id, None, &[], &[hold.id])
                .await
                .expect("park attempt after the answer")
                .is_none(),
            "an answer that wins the race is never slept past"
        );
        assert!(
            !storage
                .answer_workflow_run_hold(
                    hold.id,
                    WorkflowRunHoldAnswer {
                        verdict: "hold".into(),
                        note: None,
                        surface: "agent".into(),
                        agent_id: Some("latecomer".into()),
                        session_id: None,
                        turn_id: None,
                    },
                )
                .await
                .expect("second answer")
                .settled,
            "a hold takes one verdict, not the last one offered"
        );
        let answered = storage
            .get_workflow_run_hold(hold.id)
            .await
            .expect("read")
            .expect("hold");
        assert_eq!(answered.verdict.as_deref(), Some("ship"));
        assert_eq!(answered.state, "answered");
        assert!(
            storage
                .list_open_workflow_run_holds(topic.id)
                .await
                .expect("open holds")
                .is_empty(),
            "an answered hold leaves the decider's list"
        );
    }

    /// A script can ask by event and then by decision, or the other way
    /// about, and the person reading the list answers the first first.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_run_s_open_questions_are_listed_as_they_were_asked() {
        let storage = SqliteStorage::in_memory().expect("storage");
        let topic = storage
            .create(NewTopic {
                name: "asked-in-order".into(),
                slug: "asked-in-order".parse().expect("slug"),
            })
            .await
            .expect("topic");
        let run = storage
            .create_workflow_run(crate::fixtures::new_workflow_run(topic.id))
            .await
            .expect("run")
            .id;
        let call = async |seq: u64, kind: &str| {
            let entry = storage
                .create_workflow_journal_intent(NewWorkflowJournalIntent {
                    run_id: run,
                    seq,
                    kind: kind.into(),
                    args_hash: "hash".into(),
                    request: serde_json::json!({}),
                    effect_kind: None,
                    idempotency_key: None,
                    target_kind: None,
                })
                .await
                .expect("a journal entry")
                .id;
            if kind == "event" {
                storage
                    .complete_workflow_journal_entry(entry, serde_json::Value::Null)
                    .await
                    .expect("the event is posted");
            }
            entry
        };
        let by_event = async |seq: u64, nonce: &str, content: &str| {
            storage
                .create_workflow_run_event(NewWorkflowRunEvent {
                    run_id: run,
                    journal_entry_id: call(seq, "event").await,
                    kind: "decision.needed".into(),
                    payload: serde_json::json!({
                        "nonce": nonce, "content": content, "options": ["land", "park"],
                    }),
                    source_surface: "script".into(),
                    source_agent_id: None,
                    source_session_id: None,
                    source_turn_id: None,
                })
                .await
                .expect("a question asked by event");
        };
        let by_hold = async |seq: u64, content: &str| {
            storage
                .create_workflow_run_hold(NewWorkflowRunHold {
                    run_id: run,
                    journal_entry_id: call(seq, "hold").await,
                    content: content.into(),
                    verdicts: vec!["ship".into(), "wait".into()],
                })
                .await
                .expect("a decision");
        };

        by_event(1, "first", "Land the first change?").await;
        by_hold(2, "Ship the release?").await;
        by_event(3, "third", "Land the third change?").await;
        by_hold(4, "Tell the others?").await;

        let asked = storage
            .open_workflow_questions(run)
            .await
            .expect("questions");
        let said: Vec<_> = asked
            .iter()
            .map(|question| question.content.as_str().expect("its words"))
            .collect();
        assert_eq!(
            said,
            [
                "Land the first change?",
                "Ship the release?",
                "Land the third change?",
                "Tell the others?"
            ]
        );
        assert_eq!(asked[0].verdicts, ["land", "park"]);
        assert_eq!(asked[1].verdicts, ["ship", "wait"]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn answering_a_parked_run_s_hold_makes_it_due_in_the_same_write() {
        let storage = SqliteStorage::in_memory().expect("storage");
        let topic = storage
            .create(NewTopic {
                name: "hold-wake".into(),
                slug: "hold-wake".parse().expect("slug"),
            })
            .await
            .expect("topic");
        let run = storage
            .create_workflow_run(NewWorkflowRun {
                ..crate::fixtures::new_workflow_run(topic.id)
            })
            .await
            .expect("run");
        let entry = storage
            .create_workflow_journal_intent(NewWorkflowJournalIntent {
                run_id: run.id,
                seq: 0,
                kind: "hold".into(),
                args_hash: "hash".into(),
                request: serde_json::json!({"action": "raise"}),
                effect_kind: None,
                idempotency_key: None,
                target_kind: None,
            })
            .await
            .expect("raise intent");
        let hold = storage
            .create_workflow_run_hold(NewWorkflowRunHold {
                run_id: run.id,
                journal_entry_id: entry.id,
                content: "Ship the release?".into(),
                verdicts: vec!["ship".into(), "hold".into()],
            })
            .await
            .expect("open the hold");
        assert!(
            storage
                .park_waiting_workflow_run(run.id, None, &[], &[hold.id])
                .await
                .expect("park on the open hold")
                .is_some(),
            "the run sleeps until its decision is made"
        );

        let settlement = storage
            .answer_workflow_run_hold(
                hold.id,
                WorkflowRunHoldAnswer {
                    verdict: "ship".into(),
                    note: None,
                    surface: "agent".into(),
                    agent_id: Some("decider".into()),
                    session_id: Some(Uuid::new_v4()),
                    turn_id: Some(Uuid::new_v4()),
                },
            )
            .await
            .expect("answer the hold");
        assert!(settlement.settled);
        assert!(
            settlement.wake_provisioned,
            "settling a parked run's decision is also what makes it due"
        );
        let due = storage
            .list_due_parked_workflow_runs(Utc::now())
            .await
            .expect("due runs");
        assert!(
            due.iter().any(|owed| owed.id == run.id),
            "no crash can leave an answered hold on a run still sleeping: the same write owes the relaunch"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_answer_arriving_after_the_run_went_terminal_loses() {
        let storage = SqliteStorage::in_memory().expect("storage");
        let topic = storage
            .create(NewTopic {
                name: "hold-cancel".into(),
                slug: "hold-cancel".parse().expect("slug"),
            })
            .await
            .expect("topic");
        let run = storage
            .create_workflow_run(NewWorkflowRun {
                ..crate::fixtures::new_workflow_run(topic.id)
            })
            .await
            .expect("run");
        let entry = storage
            .create_workflow_journal_intent(NewWorkflowJournalIntent {
                run_id: run.id,
                seq: 0,
                kind: "hold".into(),
                args_hash: "hash".into(),
                request: serde_json::json!({"action": "raise"}),
                effect_kind: None,
                idempotency_key: None,
                target_kind: None,
            })
            .await
            .expect("raise intent");
        let hold = storage
            .create_workflow_run_hold(NewWorkflowRunHold {
                run_id: run.id,
                journal_entry_id: entry.id,
                content: "Ship the release?".into(),
                verdicts: vec!["ship".into(), "hold".into()],
            })
            .await
            .expect("open the hold");

        // The cancellation lands between an answerer's read of the run and
        // its write of the verdict.
        storage
            .update_workflow_run_state(run.id, "cancelled", None, None, None)
            .await
            .expect("cancel the waiting run");

        assert!(
            !storage
                .answer_workflow_run_hold(
                    hold.id,
                    WorkflowRunHoldAnswer {
                        verdict: "ship".into(),
                        note: None,
                        surface: "agent".into(),
                        agent_id: Some("latecomer".into()),
                        session_id: Some(Uuid::new_v4()),
                        turn_id: Some(Uuid::new_v4()),
                    },
                )
                .await
                .expect("late answer")
                .settled,
            "cancellation and answer have one winner, and cancellation got there first"
        );
        let unanswered = storage
            .get_workflow_run_hold(hold.id)
            .await
            .expect("read")
            .expect("hold");
        assert_eq!(
            unanswered.state, "closed",
            "a run that cannot resume is never given a verdict"
        );
        assert!(unanswered.verdict.is_none());
        assert!(unanswered.answer_agent_id.is_none());
        assert!(
            storage
                .list_open_workflow_run_holds(topic.id)
                .await
                .expect("list")
                .is_empty(),
            "terminal runs must leave the open-hold listing"
        );
        storage
            .update_workflow_run_state(run.id, "completed", None, None, None)
            .await
            .expect("late completion");
        assert_eq!(
            storage
                .get_workflow_run(run.id)
                .await
                .expect("read")
                .expect("run")
                .state,
            "cancelled",
            "the first terminal state wins"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn script_versions_append_and_runs_survive_reopen_shape() {
        let storage = SqliteStorage::in_memory().expect("storage");
        let topic = storage
            .create(NewTopic {
                name: "workflow-test".into(),
                slug: "workflow-test".parse().expect("slug"),
            })
            .await
            .expect("topic");
        let (script, first) = storage
            .create_workflow_script(NewWorkflowScript {
                topic_id: topic.id,
                name: "publish".into(),
                description: "reviewed delivery".into(),
                source: "return 1".into(),
                delivery_grant: None,
                captured_sources_grant: Default::default(),
                authoring_session_id: None,
                limits_handed_on: None,
                held_by: None,
            })
            .await
            .expect("script");
        let second = storage
            .update_workflow_script(
                script.id,
                UpdateWorkflowScript {
                    source: Some("return 2".into()),
                    ..UpdateWorkflowScript::BY_A_PERSON
                },
            )
            .await
            .expect("version")
            .head;
        assert_eq!(first.version, 1);
        assert_eq!(second.version, 2);
        let run = storage
            .create_workflow_run(NewWorkflowRun {
                script_version_id: Some(second.id),
                source: None,
                source_hash: "hash".into(),
                args: serde_json::json!({}),
                engine_version: "engine-under-test".into(),
                ..crate::fixtures::new_workflow_run(topic.id)
            })
            .await
            .expect("run");
        assert_eq!(run.script_id, Some(script.id));
        assert_eq!(run.script_name.as_deref(), Some("publish"));
        assert_eq!(run.script_version, Some(2));

        let inline_id = Uuid::new_v4();
        let inline = storage
            .create_workflow_run(NewWorkflowRun {
                inline_workflow_id: Some(inline_id),
                inline_workflow_name: Some("compiled-workflow".into()),
                inline_workflow_version: Some(3),
                source: Some("return 3".into()),
                source_hash: "inline-hash".into(),
                args: serde_json::json!({}),
                engine_version: "engine-under-test".into(),
                ..crate::fixtures::new_workflow_run(topic.id)
            })
            .await
            .expect("inline workflow run");
        let inline = storage
            .get_workflow_run(inline.id)
            .await
            .expect("inline run query")
            .expect("inline run");
        assert_eq!(inline.script_version_id, None);
        assert_eq!(inline.script_id, Some(inline_id));
        assert_eq!(inline.script_name.as_deref(), Some("compiled-workflow"));
        assert_eq!(inline.script_version, Some(3));
        assert_eq!(inline.source.as_deref(), Some("return 3"));
        assert_eq!(inline.source_hash, "inline-hash");
        storage
            .record_gateway_interruption(Utc::now())
            .await
            .expect("recover");
        assert_eq!(
            storage
                .get_workflow_run(run.id)
                .await
                .expect("get")
                .expect("present")
                .state,
            "interrupted"
        );

        let first = storage
            .create_workflow_journal_intent(NewWorkflowJournalIntent {
                run_id: run.id,
                seq: 0,
                kind: "agent_call".into(),
                args_hash: "a".into(),
                request: serde_json::json!({}),
                effect_kind: None,
                idempotency_key: None,
                target_kind: None,
            })
            .await
            .expect("intent");
        let second = storage
            .create_workflow_journal_intent(NewWorkflowJournalIntent {
                run_id: run.id,
                seq: 1,
                kind: "effect".into(),
                args_hash: "b".into(),
                request: serde_json::json!({}),
                effect_kind: Some("idempotency_key".into()),
                idempotency_key: Some(Uuid::new_v4()),
                target_kind: Some("webhook".into()),
            })
            .await
            .expect("effect intent");
        let second = storage
            .complete_workflow_journal_entry(second.id, serde_json::json!({"delivered":true}))
            .await
            .expect("second completion");
        let first = storage
            .complete_workflow_journal_entry(first.id, serde_json::json!({"output":"draft"}))
            .await
            .expect("first completion");
        assert_eq!(second.completed_order, Some(1));
        assert_eq!(first.completed_order, Some(2));

        let refusal = storage
            .create_failed_workflow_journal_entry(
                NewWorkflowJournalIntent {
                    run_id: run.id,
                    seq: 2,
                    kind: "agent_call".into(),
                    args_hash: "c".into(),
                    request: serde_json::json!({}),
                    effect_kind: None,
                    idempotency_key: None,
                    target_kind: None,
                },
                "BudgetExceededError: agent call limit reached",
            )
            .await
            .expect("terminal refusal");
        assert_eq!(refusal.status, "failed");
        assert_eq!(refusal.completed_order, Some(3));
        assert_eq!(
            refusal.error_message.as_deref(),
            Some("BudgetExceededError: agent call limit reached")
        );
        assert!(refusal.completed_at.is_some());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn run_events_assign_dense_seqs_and_deliver_idempotently() {
        let storage = SqliteStorage::in_memory().expect("storage");
        let topic = storage
            .create(NewTopic {
                name: "events-test".into(),
                slug: "events-test".parse().expect("slug"),
            })
            .await
            .expect("topic");
        let run = storage
            .create_workflow_run(NewWorkflowRun {
                source_hash: "hash".into(),
                args: serde_json::json!({}),
                engine_version: "engine-under-test".into(),
                ..crate::fixtures::new_workflow_run(topic.id)
            })
            .await
            .expect("run");

        let journal_ids = [Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4()];
        for (index, journal_entry_id) in journal_ids.iter().enumerate() {
            let event = storage
                .create_workflow_run_event(NewWorkflowRunEvent {
                    run_id: run.id,
                    journal_entry_id: *journal_entry_id,
                    kind: format!("worker.{index}.completion"),
                    payload: serde_json::json!({"worker": index}),
                    source_surface: "script".into(),
                    source_agent_id: None,
                    source_session_id: None,
                    source_turn_id: None,
                })
                .await
                .expect("event");
            assert_eq!(event.seq, index as u64 + 1, "seqs are dense per run");
        }

        // A replayed post (same journal entry) returns the existing row
        // rather than a duplicate with a fresh seq.
        let replayed = storage
            .create_workflow_run_event(NewWorkflowRunEvent {
                run_id: run.id,
                journal_entry_id: journal_ids[1],
                kind: "worker.1.completion".into(),
                payload: serde_json::json!({"worker": 1}),
                source_surface: "script".into(),
                source_agent_id: None,
                source_session_id: None,
                source_turn_id: None,
            })
            .await
            .expect("replayed post");
        assert_eq!(replayed.seq, 2);
        assert_eq!(
            storage
                .list_pending_workflow_run_events(run.id)
                .await
                .expect("pending")
                .len(),
            3
        );

        // An await stamps only the event it returned, preserving earlier
        // pending events of other kinds for their own later awaits.
        assert!(
            storage
                .mark_workflow_run_event_delivered(run.id, 2, 6)
                .await
                .expect("deliver one")
        );
        let pending = storage
            .list_pending_workflow_run_events(run.id)
            .await
            .expect("pending after one");
        assert_eq!(
            pending.iter().map(|event| event.seq).collect::<Vec<_>>(),
            [1, 3]
        );

        // Explicit batch delivery still stamps through the read seq;
        // already-delivered rows are untouched, so a re-run stamps nothing.
        let stamped = storage
            .mark_workflow_run_events_delivered(run.id, 2, 7)
            .await
            .expect("deliver");
        assert_eq!(stamped, 1);
        let pending = storage
            .list_pending_workflow_run_events(run.id)
            .await
            .expect("pending after");
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].seq, 3);
        assert_eq!(
            storage
                .mark_workflow_run_events_delivered(run.id, 2, 9)
                .await
                .expect("re-deliver"),
            0
        );
        let all = storage
            .list_workflow_run_events(run.id)
            .await
            .expect("all events");
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].delivered_wake_seq, Some(7));
        assert_eq!(all[1].delivered_wake_seq, Some(6));
        assert!(all[2].delivered_at.is_none());

        // The event-wait park is a compare-and-swap over run state and the
        // matching queue predicate. A post that wins this ordering prevents
        // the distant park; an unrelated pending kind does not.
        assert!(
            storage
                .park_waiting_workflow_run(run.id, None, &["worker.2.completion".into()], &[])
                .await
                .expect("matching event blocks park")
                .is_none()
        );
        assert_eq!(
            storage
                .get_workflow_run(run.id)
                .await
                .unwrap()
                .unwrap()
                .state,
            "running"
        );
        assert!(
            storage
                .park_waiting_workflow_run(run.id, None, &["operator.decision".into()], &[])
                .await
                .expect("unrelated event permits park")
                .is_some()
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_dispatch_record_for_an_absent_entry_is_an_error_not_a_silent_success() {
        let storage = SqliteStorage::in_memory().expect("storage");

        let error = storage
            .record_workflow_call_dispatch(Uuid::new_v4(), serde_json::json!({"prompt": "go"}))
            .await
            .expect_err("a dispatch record with no entry to attach to must fail");
        assert!(
            matches!(error, StorageError::NotFound { .. }),
            "expected the missing entry to be reported, got {error:?}"
        );

        let error = storage
            .open_workflow_call_attempt(
                Uuid::new_v4(),
                serde_json::json!({"cause": {"cause": "first"}, "opened_at": "2026-10-17T00:00:00Z"}),
            )
            .await
            .expect_err("an attempt record with no entry to attach to must fail");
        assert!(
            matches!(error, StorageError::NotFound { .. }),
            "expected the missing entry to be reported, got {error:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_boot_records_the_interruption_on_running_and_parked_runs_alike() {
        let storage = SqliteStorage::in_memory().expect("storage");
        let topic = storage.general_scope().await.expect("topic");
        let make = || NewWorkflowRun {
            source_hash: "hash".into(),
            args: serde_json::json!({}),
            ..crate::fixtures::new_workflow_run(topic.id)
        };
        let running = storage.create_workflow_run(make()).await.expect("running");
        let parked = storage.create_workflow_run(make()).await.expect("parked");
        storage
            .set_workflow_run_parked(parked.id, Utc::now() + chrono::Duration::hours(1))
            .await
            .expect("park");
        let done = storage.create_workflow_run(make()).await.expect("done");
        storage
            .update_workflow_run_state(done.id, "completed", None, None, None)
            .await
            .expect("complete");

        let detected_at = Utc::now();
        let counts = storage
            .record_gateway_interruption(detected_at)
            .await
            .expect("record");
        assert_eq!(
            counts,
            GatewayInterruptionCounts {
                running_interrupted: 1,
                parked: 1
            }
        );
        let running = storage.get_workflow_run(running.id).await.unwrap().unwrap();
        assert_eq!(running.state, "interrupted");
        assert_eq!(
            running.interruptions,
            vec![
                serde_json::json!({ "detected_at": detected_at.to_rfc3339(), "run_state": "running" })
            ]
        );
        let parked = storage.get_workflow_run(parked.id).await.unwrap().unwrap();
        assert_eq!(parked.state, "parked", "a parked run stays parked");
        assert_eq!(parked.interruptions[0]["run_state"], "parked");
        let done = storage.get_workflow_run(done.id).await.unwrap().unwrap();
        assert!(
            done.interruptions.is_empty(),
            "an ended run was not interrupted"
        );

        // A second boot appends; the first entry stays.
        storage
            .record_gateway_interruption(Utc::now())
            .await
            .expect("record again");
        let parked = storage.get_workflow_run(parked.id).await.unwrap().unwrap();
        assert_eq!(parked.interruptions.len(), 2);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_second_attempt_is_appended_beside_the_first_not_over_it() {
        let storage = SqliteStorage::in_memory().expect("storage");
        let topic = storage.general_scope().await.expect("topic");
        let run = storage
            .create_workflow_run(NewWorkflowRun {
                source_hash: "hash".into(),
                args: serde_json::json!({}),
                ..crate::fixtures::new_workflow_run(topic.id)
            })
            .await
            .expect("run");
        let entry = storage
            .create_workflow_journal_intent(NewWorkflowJournalIntent {
                run_id: run.id,
                seq: 0,
                kind: "agent_call".into(),
                args_hash: "a".into(),
                request: serde_json::json!({}),
                effect_kind: None,
                idempotency_key: None,
                target_kind: None,
            })
            .await
            .expect("intent");

        // An attempt is opened with its cause and resolved by its turn; a
        // resolution with nothing open is refused, since no run opened it.
        // The records are shaped as the gateway writes them
        // (`swage_protocol::client::workflow::WorkflowAgentCallResolution`):
        // the store keeps them opaque, and a sibling test reading them back
        // through the contract needs that shape.
        let turn_one = Uuid::new_v4();
        let turn_two = Uuid::new_v4();
        let opened = |cause: &str, opened_at: &str| {
            serde_json::json!({
                "cause": { "cause": cause },
                "opened_at": opened_at,
                "model": null,
                "effort": null,
                "session_id": null,
                "thread_id": null,
                "turn_id": null,
            })
        };
        let resolved = |turn: Uuid| {
            serde_json::json!({
                "model": "m",
                "effort": null,
                "session_id": null,
                "thread_id": null,
                "turn_id": turn,
            })
        };
        let unopened = storage
            .resolve_workflow_call_attempt(entry.id, resolved(Uuid::new_v4()))
            .await
            .expect_err("nothing open");
        assert!(
            unopened.to_string().contains("no open attempt"),
            "{unopened}"
        );
        let before_first = storage
            .open_workflow_call_attempt(entry.id, opened("first", "2026-10-17T00:00:00Z"))
            .await
            .expect("open first");
        assert!(
            before_first.is_empty(),
            "the first attempt had none before it"
        );
        storage
            .resolve_workflow_call_attempt(entry.id, resolved(turn_one))
            .await
            .expect("first attempt");
        let before_second = storage
            .open_workflow_call_attempt(
                entry.id,
                opened("after_interruption", "2026-10-17T00:01:00Z"),
            )
            .await
            .expect("open second");
        let mut first_resolved = opened("first", "2026-10-17T00:00:00Z");
        first_resolved["model"] = serde_json::json!("m");
        first_resolved["turn_id"] = serde_json::json!(turn_one);
        assert_eq!(
            before_second,
            vec![first_resolved.clone()],
            "the re-dispatch is told which attempts it supersedes as it opens"
        );
        storage
            .resolve_workflow_call_attempt(entry.id, resolved(turn_two))
            .await
            .expect("second attempt");

        let stored = storage
            .list_workflow_journal(run.id)
            .await
            .expect("journal")
            .into_iter()
            .find(|stored| stored.id == entry.id)
            .expect("entry")
            .dispatch_attempts
            .expect("attempts");
        let mut second_resolved = opened("after_interruption", "2026-10-17T00:01:00Z");
        second_resolved["model"] = serde_json::json!("m");
        second_resolved["turn_id"] = serde_json::json!(turn_two);
        assert_eq!(
            stored,
            serde_json::json!([first_resolved, second_resolved]),
            "both attempts stay in the record, oldest first, each with its cause"
        );
    }
}
