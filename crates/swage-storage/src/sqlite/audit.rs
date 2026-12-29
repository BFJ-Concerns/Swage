use async_trait::async_trait;
use chrono::{DateTime, Utc};
use rusqlite::{OptionalExtension, params};
use uuid::Uuid;

use swage_core::StorageError;
use swage_protocol::hosting::PromptCacheVerdict;

use super::record_content::{self, Record};
use crate::model::{
    AuditEvent, AuditEventFilter, INSTALLED_PROGRAM_TURN_EVENT, ModelCallFilter, ModelCallPage,
    ModelCallRecord, ModelCallTotals, NewAuditEvent, NewModelCall, ProgramTurnCalls,
    PromptCacheObservation,
};
use crate::sqlite::SqliteStorage;
use crate::store::AuditStore;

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

const EVENT_COLUMNS: &str = "id, session_id, entity_kind, entity_id, event_kind, summary,
    metadata_json, created_at, shared_bytes";

fn row_to_audit_event(
    conn: &rusqlite::Connection,
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<AuditEvent> {
    let session_id: Option<String> = row.get(1)?;
    let created_at: String = row.get(7)?;

    let id: String = row.get(0)?;
    let metadata_json: String = match row.get(8)? {
        Some(size) => Record::Event(&id).read(conn, size)?,
        None => row.get(6)?,
    };
    let mut metadata = serde_json::from_str(&metadata_json).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(6, rusqlite::types::Type::Text, Box::new(error))
    })?;
    super::audit_payloads::restore(conn, &id, &mut metadata)?;
    Ok(AuditEvent {
        id,
        session_id: session_id.as_deref().map(parse_uuid).transpose()?,
        entity_kind: row.get(2)?,
        entity_id: row.get(3)?,
        event_kind: row.get(4)?,
        summary: row.get(5)?,
        metadata,
        created_at: parse_dt(&created_at)?,
    })
}

/// Record an audit event: mask its metadata, keep each large inline payload
/// once, and read the stored event back as every reader sees it. Call it
/// inside a transaction, so the event and its payloads are written together.
pub(super) fn insert_audit_event(
    conn: &rusqlite::Connection,
    event: NewAuditEvent,
) -> rusqlite::Result<AuditEvent> {
    insert_audit_event_at(conn, event, Utc::now())
}

/// [`insert_audit_event`] stamped `created_at`, for an event recording a
/// change whose own record carries that time.
pub(super) fn insert_audit_event_at(
    conn: &rusqlite::Connection,
    event: NewAuditEvent,
    created_at: DateTime<Utc>,
) -> rusqlite::Result<AuditEvent> {
    let packed = super::audit_payloads::pack(conn, &event.metadata)?;
    let shared = matches!(
        event.event_kind.as_str(),
        "turn_graph_step" | "provider_call_leaving"
    ) && packed.metadata_json.len() >= record_content::MIN_BYTES;
    let keys = shared
        .then(|| record_content::search_keys(conn, &packed.metadata_json))
        .transpose()?;
    conn.execute(
        &format!(
            "INSERT INTO audit_events ({EVENT_COLUMNS})
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)"
        ),
        params![
            event.id,
            event.session_id.map(|id| id.to_string()),
            event.entity_kind,
            event.entity_id,
            event.event_kind,
            event.summary,
            keys.as_ref().unwrap_or(&packed.metadata_json),
            created_at.to_rfc3339(),
            shared.then_some(packed.metadata_json.len() as i64),
        ],
    )?;
    if shared {
        Record::Event(&event.id).store(conn, &packed.metadata_json)?;
    }
    super::audit_payloads::store(conn, &event.id, &packed)?;
    conn.query_row(
        &format!("SELECT {EVENT_COLUMNS} FROM audit_events WHERE id = ?1"),
        [&event.id],
        |row| row_to_audit_event(conn, row),
    )
}

/// What the last `event_kind` event of `surface_id` whose metadata names `id`
/// at `named_at` says was removed. `None` where there is no such event, or
/// where it does not hold the whole of what went, as one 0.3.0 wrote does
/// not.
pub(super) fn last_removal<T: serde::de::DeserializeOwned>(
    conn: &rusqlite::Connection,
    surface_id: Uuid,
    event_kind: &str,
    named_at: &str,
    id: Uuid,
) -> rusqlite::Result<Option<T>> {
    let event = conn
        .query_row(
            &format!(
                "SELECT {EVENT_COLUMNS}
                 FROM audit_events
                 WHERE entity_kind = 'surface' AND entity_id = ?1 AND event_kind = ?2
                   AND json_extract(metadata_json, ?3) = ?4
                 ORDER BY created_at DESC, rowid DESC LIMIT 1"
            ),
            params![surface_id.to_string(), event_kind, named_at, id.to_string()],
            |row| row_to_audit_event(conn, row),
        )
        .optional()?;
    Ok(event.and_then(|event| serde_json::from_value(event.metadata).ok()))
}

/// The columns of `model_calls` a list reads, in the order
/// [`row_to_model_call`] takes them.
const MODEL_CALL_COLUMNS: &str = "event_id, session_id, ended_at, turn_id, purpose, model, outcome,
    input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, cache_write_long_tokens,
    cache_verdict, cost_usd, duration_ms, sent";

fn row_to_model_call(row: &rusqlite::Row<'_>) -> rusqlite::Result<ModelCallRecord> {
    let session_id: Option<String> = row.get(1)?;
    let ended_at: String = row.get(2)?;
    let turn_id: Option<String> = row.get(3)?;
    let cache_verdict: Option<String> = row.get(12)?;
    let count = |column: usize| -> rusqlite::Result<Option<u64>> {
        Ok(row
            .get::<_, Option<i64>>(column)?
            .and_then(|count| u64::try_from(count).ok()))
    };
    Ok(ModelCallRecord {
        id: row.get(0)?,
        ended_at: parse_dt(&ended_at)?,
        session_id: session_id.as_deref().map(parse_uuid).transpose()?,
        call: NewModelCall {
            // A turn id that is not one is left out and the call still
            // listed, as is a verdict this build does not know: both can
            // come from a record an earlier release wrote.
            turn_id: turn_id.and_then(|id| id.parse().ok()),
            purpose: row.get(4)?,
            model: row.get(5)?,
            outcome: row.get(6)?,
            input_tokens: count(7)?,
            output_tokens: count(8)?,
            cache_read_tokens: count(9)?,
            cache_write_tokens: count(10)?,
            cache_write_long_tokens: count(11)?,
            cache_verdict: cache_verdict.and_then(|verdict| parse_verdict(&verdict).ok()),
            cost_usd: row.get(13)?,
            duration_ms: count(14)?,
            sent: row.get(15)?,
        },
    })
}

/// The read of the turns that ran in an installed program among those of
/// `sessions` sessions, by program, with what each program reported.
///
/// A turn started again leaves a second event of its own, and is still one
/// turn. What the program reported of a turn is its rows in the record of
/// prompt-cache use, which is where a program's calls are kept, and the
/// turn's own token counts. The events are reached by session and kind
/// (`idx_audit_events_session_kind`), so a session's other events, which
/// can be thousands, are not read.
///
/// A turn that ran in a conversation outside `sessions` is among them where
/// one of theirs set it going, as its listed calls are. It is found by the
/// links kept for that (`session_call_links.sql`), and its event by the turn
/// (`idx_audit_events_entity`): in that order, which the `CROSS JOIN` holds
/// SQLite to, since the other way round reads the events of every turn.
fn program_turn_calls_sql(sessions: usize) -> String {
    // `told` is each turn with what the program reported of its calls, a
    // call it reported no usage for left out. A call the gateway made in
    // such a turn, as a plugin's or a judge's is, has its row among the
    // turn's too, and is a listed call and none of the program's. A turn's
    // own count of what
    // its model wrote is taken only where its count of what the model read
    // is that of those calls: a count kept of one call of several would be
    // read as the turn's otherwise.
    let ids = (1..=sessions)
        .map(|n| format!("?{n}"))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "WITH found(turn_id, program, provider_id) AS (
             SELECT entity_id,
                    json_extract(metadata_json, '$.program'),
                    json_extract(metadata_json, '$.provider_id')
               FROM audit_events
              WHERE session_id IN ({ids})
                AND event_kind = '{INSTALLED_PROGRAM_TURN_EVENT}'
             UNION ALL
             SELECT event.entity_id,
                    json_extract(event.metadata_json, '$.program'),
                    json_extract(event.metadata_json, '$.provider_id')
               FROM call_links AS link
              CROSS JOIN audit_events AS event
                 ON event.entity_kind = 'turn'
                AND event.entity_id = link.child
                AND event.event_kind = '{INSTALLED_PROGRAM_TURN_EVENT}'
              WHERE link.parent IN ({ids}) AND link.kind = 'turn'
         ),
         ran(turn_id, program, provider_id) AS (
             SELECT turn_id, MAX(program), MAX(provider_id) FROM found GROUP BY turn_id
         ),
         told(turn_id, program, provider_id, calls, input, cache_read, cache_write) AS (
             SELECT ran.turn_id, ran.program, ran.provider_id,
                    COUNT(reported.input_tokens), SUM(reported.input_tokens),
                    SUM(reported.cache_read_tokens), SUM(reported.cache_write_tokens)
               FROM ran
               LEFT JOIN prompt_cache_observations AS reported
                      ON reported.turn_id = ran.turn_id
                     AND NOT EXISTS (SELECT 1 FROM model_calls AS listed
                                      WHERE listed.event_id = reported.call_id)
              GROUP BY ran.turn_id
         )
         SELECT told.program, told.provider_id, COUNT(*), SUM(told.calls), SUM(told.input),
                SUM(turns.output_tokens), COUNT(turns.output_tokens),
                SUM(told.cache_read), SUM(told.cache_write)
           FROM told
           LEFT JOIN turns ON turns.id = told.turn_id AND turns.input_tokens = told.input
          GROUP BY told.program, told.provider_id
          ORDER BY told.program, told.provider_id"
    )
}

/// A count as its column keeps it: SQLite's integers are signed, and a
/// count too large for one is not kept.
fn stored_count(count: Option<u64>) -> Option<i64> {
    count.and_then(|count| i64::try_from(count).ok())
}

/// Keep, beside the `completion` event `event`, what a list of model calls
/// shows of its call. Call it in the transaction that records the event.
fn insert_model_call(
    conn: &rusqlite::Connection,
    event: &AuditEvent,
    call: &NewModelCall,
) -> rusqlite::Result<()> {
    conn.execute(
        &format!(
            "INSERT INTO model_calls ({MODEL_CALL_COLUMNS})
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)"
        ),
        params![
            event.id,
            event.session_id.map(|id| id.to_string()),
            fixed_width_time(event.created_at),
            call.turn_id.map(|id| id.to_string()),
            call.purpose,
            call.model,
            call.outcome,
            stored_count(call.input_tokens),
            stored_count(call.output_tokens),
            stored_count(call.cache_read_tokens),
            stored_count(call.cache_write_tokens),
            stored_count(call.cache_write_long_tokens),
            call.cache_verdict.map(verdict_text),
            call.cost_usd,
            stored_count(call.duration_ms),
            call.sent,
        ],
    )
    .map(drop)
}

fn verdict_text(verdict: PromptCacheVerdict) -> &'static str {
    match verdict {
        PromptCacheVerdict::Served => "served",
        PromptCacheVerdict::Missed => "missed",
        PromptCacheVerdict::Lapsed => "lapsed",
        PromptCacheVerdict::Changed => "changed",
        PromptCacheVerdict::PartlyServed => "partly_served",
        PromptCacheVerdict::NothingToRead => "nothing_to_read",
        PromptCacheVerdict::Unreported => "unreported",
    }
}

fn parse_verdict(text: &str) -> rusqlite::Result<PromptCacheVerdict> {
    Ok(match text {
        "served" => PromptCacheVerdict::Served,
        "missed" => PromptCacheVerdict::Missed,
        "lapsed" => PromptCacheVerdict::Lapsed,
        "changed" => PromptCacheVerdict::Changed,
        "partly_served" => PromptCacheVerdict::PartlyServed,
        "nothing_to_read" => PromptCacheVerdict::NothingToRead,
        "unreported" => PromptCacheVerdict::Unreported,
        other => {
            return Err(rusqlite::Error::FromSqlConversionFailure(
                9,
                rusqlite::types::Type::Text,
                format!("unknown prompt-cache verdict {other:?}").into(),
            ));
        }
    })
}

/// A time as the observations and the model calls are kept under: fixed
/// width in UTC, so that its text orders as the times do.
fn fixed_width_time(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(chrono::SecondsFormat::Micros, true)
}

/// The columns of `prompt_cache_observations`, in the order
/// [`row_to_prompt_cache_observation`] takes them.
const PROMPT_CACHE_COLUMNS: &str = "call_id, observed_at, provider_id, model, session_id, turn_id,
    input_tokens, cache_read_tokens, cache_write_tokens, cache_write_long_tokens, verdict,
    changed_at, wait_ms, expected_tokens, stated_lifetime_seconds, output_tokens";

fn row_to_prompt_cache_observation(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<PromptCacheObservation> {
    let call_id: String = row.get(0)?;
    let observed_at: String = row.get(1)?;
    let session_id: Option<String> = row.get(4)?;
    let turn_id: Option<String> = row.get(5)?;
    let verdict: String = row.get(10)?;
    let wait_ms: Option<i64> = row.get(12)?;
    let stated_lifetime: Option<i64> = row.get(14)?;
    Ok(PromptCacheObservation {
        call_id: parse_uuid(&call_id)?,
        observed_at: parse_dt(&observed_at)?,
        provider_id: row.get(2)?,
        model: row.get(3)?,
        session_id: session_id.as_deref().map(parse_uuid).transpose()?,
        turn_id: turn_id.as_deref().map(parse_uuid).transpose()?,
        input_tokens: row.get(6)?,
        cache_read_tokens: row.get(7)?,
        cache_write_tokens: row.get(8)?,
        cache_write_long_tokens: row.get(9)?,
        verdict: parse_verdict(&verdict)?,
        changed_at: row.get(11)?,
        wait_ms: wait_ms.map(|wait| wait.max(0) as u64),
        expected_tokens: row.get(13)?,
        stated_lifetime_seconds: stated_lifetime.map(|lifetime| lifetime.max(0) as u64),
        output_tokens: row.get(15)?,
    })
}

fn insert_prompt_cache_observation(
    conn: &rusqlite::Connection,
    observation: &PromptCacheObservation,
) -> rusqlite::Result<()> {
    conn.execute(
        &format!(
            "INSERT INTO prompt_cache_observations ({PROMPT_CACHE_COLUMNS})
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)"
        ),
        params![
            observation.call_id.to_string(),
            fixed_width_time(observation.observed_at),
            observation.provider_id,
            observation.model,
            observation.session_id.map(|id| id.to_string()),
            observation.turn_id.map(|id| id.to_string()),
            observation.input_tokens,
            observation.cache_read_tokens,
            observation.cache_write_tokens,
            observation.cache_write_long_tokens,
            verdict_text(observation.verdict),
            observation.changed_at,
            stored_count(observation.wait_ms),
            observation.expected_tokens,
            stored_count(observation.stated_lifetime_seconds),
            observation.output_tokens,
        ],
    )
    .map(drop)
}

#[async_trait]
impl AuditStore for SqliteStorage {
    async fn record_prompt_cache_observation(
        &self,
        observation: PromptCacheObservation,
    ) -> Result<(), StorageError> {
        self.with_conn(move |conn| insert_prompt_cache_observation(conn, &observation))
            .await
    }

    async fn list_prompt_cache_observations(
        &self,
        since: DateTime<Utc>,
    ) -> Result<Vec<PromptCacheObservation>, StorageError> {
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {PROMPT_CACHE_COLUMNS}
                 FROM prompt_cache_observations
                 WHERE observed_at >= ?1
                 ORDER BY observed_at, rowid"
            ))?;
            let rows =
                stmt.query_map([fixed_width_time(since)], row_to_prompt_cache_observation)?;
            rows.collect()
        })
        .await
    }

    async fn create_audit_event(&self, event: NewAuditEvent) -> Result<AuditEvent, StorageError> {
        self.with_conn(move |conn| {
            let tx = conn.unchecked_transaction()?;
            let event = insert_audit_event(&tx, event)?;
            tx.commit()?;
            Ok(event)
        })
        .await
    }

    async fn create_audit_events(
        &self,
        events: Vec<NewAuditEvent>,
    ) -> Result<Vec<AuditEvent>, StorageError> {
        self.with_conn(move |conn| {
            let tx = conn.unchecked_transaction()?;
            let events = events
                .into_iter()
                .map(|event| insert_audit_event(&tx, event))
                .collect::<Result<Vec<_>, _>>()?;
            tx.commit()?;
            Ok(events)
        })
        .await
    }

    async fn list_audit_events(&self) -> Result<Vec<AuditEvent>, StorageError> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {EVENT_COLUMNS}
                 FROM audit_events
                 ORDER BY julianday(created_at) DESC, rowid DESC"
            ))?;
            let rows = stmt.query_map([], |row| row_to_audit_event(conn, row))?;
            rows.collect()
        })
        .await
    }

    async fn list_audit_events_by_session(
        &self,
        session_id: Uuid,
    ) -> Result<Vec<AuditEvent>, StorageError> {
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {EVENT_COLUMNS}
                 FROM audit_events
                 WHERE session_id = ?1
                 ORDER BY julianday(created_at) DESC, rowid DESC"
            ))?;
            let rows = stmt.query_map(params![session_id.to_string()], |row| {
                row_to_audit_event(conn, row)
            })?;
            rows.collect()
        })
        .await
    }

    async fn record_model_call(
        &self,
        mut completion: NewAuditEvent,
        call: NewModelCall,
        prompt_cache: Option<PromptCacheObservation>,
        mut beside: Vec<NewAuditEvent>,
    ) -> Result<(), StorageError> {
        self.with_conn(move |conn| {
            let tx = conn.unchecked_transaction()?;
            // A schedule or workflow can outlive a session even while
            // its check is in flight. Recheck shared ownership in the
            // transaction so a stale link cannot lose the whole call.
            let cause = crate::model::MODEL_CALL_CAUSE_EVENT;
            if beside.iter().any(|event| event.event_kind == cause) {
                let mut stored = tx.prepare("SELECT 1 FROM sessions WHERE id = ?")?;
                let mut surviving = Vec::new();
                for session in completion.session_id.into_iter().chain(
                    beside
                        .iter()
                        .filter(|event| event.event_kind == cause)
                        .filter_map(|event| event.session_id),
                ) {
                    if stored.exists([session.to_string()])? {
                        surviving.push(session);
                    }
                }
                let Some((&owner, others)) = surviving.split_first() else {
                    // The deletion of the last cause removes this call too.
                    return Ok(());
                };
                beside.retain_mut(|event| {
                    if event.event_kind == cause {
                        return event.session_id.is_some_and(|id| others.contains(&id));
                    }
                    if event.session_id == completion.session_id {
                        event.session_id = Some(owner);
                    }
                    true
                });
                completion.session_id = Some(owner);
            }
            let event = insert_audit_event(&tx, completion)?;
            insert_model_call(&tx, &event, &call)?;
            if let Some(mut observation) = prompt_cache {
                // Under the session the call is filed under, where the one it
                // was made in has gone.
                observation.session_id = observation.session_id.and(event.session_id);
                insert_prompt_cache_observation(&tx, &observation)?;
            }
            for event in beside {
                insert_audit_event(&tx, event)?;
            }
            tx.commit()
        })
        .await
    }

    async fn list_model_calls(
        &self,
        filter: ModelCallFilter,
    ) -> Result<ModelCallPage, StorageError> {
        self.with_conn(move |conn| {
            let mut scope: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
            let mut predicates = Vec::new();
            match &filter.sessions {
                Some(sessions) if sessions.is_empty() => return Ok(ModelCallPage::default()),
                Some(sessions) => {
                    scope.extend(
                        sessions.iter().map(|session| {
                            Box::new(session.to_string()) as Box<dyn rusqlite::ToSql>
                        }),
                    );
                    let ids = (1..=sessions.len())
                        .map(|n| format!("?{n}"))
                        .collect::<Vec<_>>()
                        .join(", ");
                    predicates.push(format!("session_id IN ({ids})"));
                    let cause = crate::model::MODEL_CALL_CAUSE_EVENT;
                    // A continuation shares its turn's calls, never the
                    // host's other turns. Several firings may share a turn.
                    let links = format!(
                        "SELECT entity_id FROM audit_events
                        WHERE session_id IN ({ids}) AND event_kind = '{cause}'
                        UNION ALL
                        SELECT calls.event_id FROM call_links AS link
                        JOIN turn_calls AS calls ON calls.turn_id = link.child
                        WHERE link.parent IN ({ids}) AND link.kind = 'turn'"
                    );
                    // Keep the common case on the session index. An OR here
                    // forces SQLite to sort a session's entire call history.
                    if conn
                        .prepare(&links)?
                        .exists(rusqlite::params_from_iter(scope.iter().map(|v| v.as_ref())))?
                    {
                        // IN deduplicates links and excluding direct owners
                        // makes the two sides disjoint before paging or totals.
                        predicates.push(format!(
                            "event_id IN ({links}) AND session_id NOT IN ({ids})"
                        ));
                    }
                }
                None => predicates.push("session_id IS NULL".to_owned()),
            }
            // Put ORDER BY on the compound query itself so SQLite can
            // merge the two reads and stop as soon as the page is full.
            let select = |columns: &str, cursor: &str| {
                predicates
                    .iter()
                    .map(|predicate| {
                        format!("SELECT {columns} FROM model_calls WHERE {predicate} {cursor}")
                    })
                    .collect::<Vec<_>>()
                    .join(" UNION ALL ")
            };
            let counts = select(
                "input_tokens, output_tokens, cache_read_tokens, cache_write_tokens",
                "",
            );
            let totals = conn.query_row(
                &format!(
                    "SELECT COUNT(*),
                            SUM(input_tokens),
                            SUM(output_tokens),
                            SUM(cache_read_tokens),
                            SUM(cache_write_tokens)
                     FROM ({counts})"
                ),
                rusqlite::params_from_iter(scope.iter().map(|value| value.as_ref())),
                |row| {
                    let count = |column: usize| -> rusqlite::Result<u64> {
                        Ok(u64::try_from(row.get::<_, i64>(column)?).unwrap_or(0))
                    };
                    let sum = |column: usize| -> rusqlite::Result<Option<u64>> {
                        Ok(row
                            .get::<_, Option<i64>>(column)?
                            .and_then(|value| u64::try_from(value).ok()))
                    };
                    Ok(ModelCallTotals {
                        calls: count(0)?,
                        input_tokens: sum(1)?,
                        output_tokens: sum(2)?,
                        cache_read_tokens: sum(3)?,
                        cache_write_tokens: sum(4)?,
                    })
                },
            )?;
            let mut values = scope;
            let mut cursor = "";
            if let Some(before) = filter.before {
                // Calls that ended in the same microsecond keep the order
                // they were recorded in.
                cursor = "AND (ended_at < :stamp OR (ended_at = :stamp AND rowid < \
                              (SELECT rowid FROM model_calls WHERE event_id = :before)))";
                values.push(Box::new(fixed_width_time(before.created_at)));
                values.push(Box::new(before.id));
            }
            values.push(Box::new(i64::try_from(filter.limit).unwrap_or(i64::MAX)));
            let page = select(&format!("{MODEL_CALL_COLUMNS}, rowid AS position"), cursor);
            let mut stmt = conn.prepare(&format!(
                "{page} ORDER BY ended_at DESC, position DESC LIMIT ?"
            ))?;
            let calls = stmt
                .query_map(
                    rusqlite::params_from_iter(values.iter().map(|value| value.as_ref())),
                    row_to_model_call,
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(ModelCallPage { calls, totals })
        })
        .await
    }

    async fn list_calls_of_unsettled_turns(&self) -> Result<Vec<NewModelCall>, StorageError> {
        self.with_conn(|conn| {
            // A call an installed program told of is on record by its use of
            // the prompt cache alone.
            conn.prepare(&format!(
                "WITH unsettled AS (
                     SELECT id FROM turns
                     WHERE NOT cost_settled AND cost_microcents IS NULL
                       AND state NOT IN ('pending', 'processing', 'awaiting_approval', 'delegating')
                 )
                 SELECT {MODEL_CALL_COLUMNS} FROM model_calls
                  WHERE turn_id IN (SELECT id FROM unsettled)
                 UNION ALL
                 SELECT told.call_id, told.session_id, told.observed_at, told.turn_id, NULL,
                        told.model, 'reported', told.input_tokens, told.output_tokens,
                        told.cache_read_tokens, told.cache_write_tokens,
                        told.cache_write_long_tokens, told.verdict, NULL, NULL, TRUE
                   FROM prompt_cache_observations AS told
                  WHERE told.turn_id IN (SELECT id FROM unsettled)
                    AND NOT EXISTS (SELECT 1 FROM model_calls AS listed
                                     WHERE listed.event_id = told.call_id)"
            ))?
            .query_map([], |row| Ok(row_to_model_call(row)?.call))?
            .collect()
        })
        .await
    }

    async fn list_program_turn_calls(
        &self,
        sessions: Vec<Uuid>,
    ) -> Result<Vec<ProgramTurnCalls>, StorageError> {
        if sessions.is_empty() {
            return Ok(Vec::new());
        }
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(&program_turn_calls_sql(sessions.len()))?;
            let count = |row: &rusqlite::Row<'_>, column: usize| -> rusqlite::Result<Option<u64>> {
                Ok(row
                    .get::<_, Option<i64>>(column)?
                    .and_then(|count| u64::try_from(count).ok()))
            };
            stmt.query_map(
                rusqlite::params_from_iter(sessions.iter().map(Uuid::to_string)),
                |row| {
                    Ok(ProgramTurnCalls {
                        program: row.get(0)?,
                        provider_id: row.get(1)?,
                        turns: count(row, 2)?.unwrap_or(0),
                        reported_calls: count(row, 3)?.unwrap_or(0),
                        input_tokens: count(row, 4)?,
                        output_tokens: count(row, 5)?,
                        output_turns: count(row, 6)?.unwrap_or(0),
                        cache_read_tokens: count(row, 7)?,
                        cache_write_tokens: count(row, 8)?,
                    })
                },
            )?
            .collect()
        })
        .await
    }

    async fn list_audit_events_filtered(
        &self,
        filter: AuditEventFilter,
    ) -> Result<Vec<AuditEvent>, StorageError> {
        self.with_conn(move |conn| {
            // Each present filter is one predicate; the parameters are bound
            // positionally in the order the predicates were appended.
            let mut predicates: Vec<&str> = Vec::new();
            let mut values: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
            if let Some(session_id) = filter.session_id {
                predicates.push("session_id = ?");
                values.push(Box::new(session_id.to_string()));
            }
            if let Some(session_id) = filter.involving_session {
                // Each alternative has an index of its own.
                predicates.push(
                    "(session_id = ? \
                      OR json_extract(metadata_json, '$.agent_session_id') = ? \
                      OR json_extract(metadata_json, '$.acted_on_session_id') = ? \
                      OR (entity_kind IN ('conversation', 'session', 'session_effort', \
                                          'session_permission_preset') \
                          AND entity_id = ?))",
                );
                for _ in 0..4 {
                    values.push(Box::new(session_id.to_string()));
                }
            }
            if let Some(turn_id) = filter.turn_id {
                predicates.push("json_extract(metadata_json, '$.turn_id') = ?");
                values.push(Box::new(turn_id.to_string()));
            }
            if let Some(entity_kind) = filter.entity_kind {
                predicates.push("entity_kind = ?");
                values.push(Box::new(entity_kind));
            }
            if let Some(entity_id) = filter.entity_id {
                predicates.push("entity_id = ?");
                values.push(Box::new(entity_id));
            }
            if let Some(prefix) = filter.entity_id_prefix {
                predicates.push("instr(entity_id, ?) = 1");
                values.push(Box::new(prefix));
            }
            if let Some(event_kind) = filter.event_kind {
                predicates.push("event_kind = ?");
                values.push(Box::new(event_kind));
            }
            if !filter.event_kinds.is_empty() {
                predicates.push("event_kind IN (SELECT value FROM json_each(?))");
                values.push(Box::new(serde_json::json!(filter.event_kinds).to_string()));
            }
            if let Some(before) = filter.before {
                // Break timestamp ties by insertion order. The cursor names
                // the last event, whose rowid determines the next page. Rows are
                // stamped by two producers in two spellings (the gateway's
                // RFC 3339 with an offset, the triggers' `…Z`), so the
                // comparison is on the parsed instant, never the text.
                predicates.push(
                    "(julianday(created_at) < julianday(?) \
                      OR (julianday(created_at) = julianday(?) AND rowid < \
                          (SELECT rowid FROM audit_events WHERE id = ?)))",
                );
                let stamp = before.created_at.to_rfc3339();
                values.push(Box::new(stamp.clone()));
                values.push(Box::new(stamp));
                values.push(Box::new(before.id));
            }
            values.push(Box::new(i64::try_from(filter.limit).unwrap_or(i64::MAX)));
            let where_clause = if predicates.is_empty() {
                String::new()
            } else {
                format!("WHERE {}", predicates.join(" AND "))
            };
            let mut stmt = conn.prepare(&format!(
                "SELECT {EVENT_COLUMNS}
                 FROM audit_events
                 {where_clause}
                 ORDER BY julianday(created_at) DESC, rowid DESC
                 LIMIT ?"
            ))?;
            let rows = stmt.query_map(
                rusqlite::params_from_iter(values.iter().map(|value| value.as_ref())),
                |row| row_to_audit_event(conn, row),
            )?;
            rows.collect()
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use chrono::Utc;

    use crate::fixtures::new_model_call as call;
    use crate::sqlite::SqliteStorage;
    use crate::store::{
        ApprovalStore, AuditStore, SessionStore, ThreadStore, TopicStore, TurnStore,
    };
    use crate::{ApprovalState, AuditCursor, AuditEventFilter, NewAuditEvent};
    use crate::{
        INSTALLED_PROGRAM_TURN_EVENT, ModelCallFilter, ModelCallPage, ModelCallTotals,
        NewModelCall, ProgramTurnCalls, PromptCacheObservation,
    };
    use crate::{NewApprovalRequest, NewSession, NewThread, NewTurn, TurnState};
    use swage_core::ApprovalTimeoutPolicy;
    use swage_protocol::hosting::PromptCacheVerdict;

    /// A registered value that also appears in the store's own typed columns
    /// — the year in every timestamp, a word in an event kind — masks the
    /// event's summary and metadata but leaves those columns readable.
    #[tokio::test(flavor = "multi_thread")]
    async fn audit_events_keep_typed_columns_when_secrets_collide() {
        use crate::store::SecretStore;

        let storage = SqliteStorage::in_memory().unwrap();
        let year = Utc::now().format("%Y").to_string();
        storage.registered_secret_values().replace(vec![
            year.clone(),
            "completed".into(),
            "turn".into(),
        ]);

        let created = storage
            .create_audit_event(NewAuditEvent {
                id: "typed-columns".into(),
                session_id: None,
                entity_kind: "turn".into(),
                entity_id: "t".into(),
                event_kind: "step_completed".into(),
                summary: format!("completed in {year}"),
                metadata: serde_json::json!({"outcome": "completed"}),
            })
            .await
            .unwrap();

        assert_eq!(created.entity_kind, "turn");
        assert_eq!(created.event_kind, "step_completed");
        assert_eq!(created.summary, "[REDACTED_SECRET] in [REDACTED_SECRET]");
        assert_eq!(created.metadata["outcome"], "[REDACTED_SECRET]");
        let listed = storage.list_audit_events().await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].created_at, created.created_at);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_audit_record_masks_shared_encodings_before_it_is_read_back() {
        use crate::store::SecretStore;
        use swage_core::secret_masking::REDACTED_SECRET;

        let storage = SqliteStorage::in_memory().unwrap();
        storage.registered_secret_values().replace(vec![
            "a password/value".into(),
            "private-token".into(),
            r#"{"key":"private"}"#.into(),
        ]);
        storage
            .create_audit_event(NewAuditEvent {
                id: "encoded-audit".into(),
                session_id: None,
                entity_kind: "example".into(),
                entity_id: "test".into(),
                event_kind: "example_uploaded".into(),
                summary: r#"Sent { "key": "private" } to the example service"#.into(),
                metadata: serde_json::json!({
                    "detail": "Open https://example.test/?key=a%252Bpassword%252Fvalue",
                    "encoded_json": "%7B%22token%22%3A%22%5Cu0070rivate-token%22%7D",
                    "count": 3,
                }),
            })
            .await
            .unwrap();

        let events = storage.list_audit_events().await.unwrap();
        assert_eq!(
            events[0].summary,
            "Sent [REDACTED_SECRET] to the example service"
        );
        assert_eq!(
            events[0].metadata,
            serde_json::json!({
                "detail": REDACTED_SECRET,
                "encoded_json": REDACTED_SECRET,
                "count": 3,
            })
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn audit_event_records_approval_state_transition() {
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
                state: TurnState::AwaitingApproval,
                user_input: Some("approve".into()),
                parent_turn_id: None,
            })
            .await
            .unwrap();
        let approval = storage
            .create_approval(NewApprovalRequest {
                alternatives: Vec::new(),
                owner: swage_protocol::client::question::QuestionOwner::Turn(turn.id),
                agent_id: "gateway".into(),
                subject: swage_protocol::client::question::QuestionSubject::ToolCall {
                    tool: "shell".into(),
                    action: None,
                },
                offered: vec![swage_protocol::client::question::AnswerScope::Once],
                tool_name: Some("shell".into()),
                tool_arguments: None,
                hook_name: None,
                prompt: "approve".into(),
                context: None,
                timeout_at: Some(Utc::now()),
                timeout_policy: ApprovalTimeoutPolicy::Reject,
                place: None,
            })
            .await
            .unwrap();

        storage
            .update_approval_state(approval.id, ApprovalState::Approved, Some("ok"))
            .await
            .unwrap();

        let events = storage
            .list_audit_events_by_session(session.id)
            .await
            .unwrap();
        assert!(
            events.iter().any(|event| {
                event.entity_kind == "approval"
                    && event.entity_id == approval.id.to_string()
                    && event.summary.contains("pending -> approved")
            }),
            "expected approval transition audit event, got: {events:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_record_is_read_by_session_entity_and_kind_in_bounded_pages() {
        let storage = SqliteStorage::in_memory().unwrap();
        let topic = storage.general_scope().await.unwrap();
        let session_a = storage
            .create_session(crate::fixtures::new_session(topic.id))
            .await
            .unwrap();
        let session_b = storage
            .create_session(crate::fixtures::new_session(topic.id))
            .await
            .unwrap();
        let event = |id: &str,
                     session: Option<uuid::Uuid>,
                     entity_kind: &str,
                     entity_id: &str,
                     kind: &str| {
            NewAuditEvent {
                id: id.into(),
                session_id: session,
                entity_kind: entity_kind.into(),
                entity_id: entity_id.into(),
                event_kind: kind.into(),
                summary: format!("{kind} on {entity_kind} {entity_id}"),
                metadata: serde_json::json!({ "id": id }),
            }
        };
        for new in [
            event("e1", Some(session_a.id), "turn", "t-1", "state_transition"),
            event(
                "e2",
                Some(session_a.id),
                "surface",
                "s-1",
                "surface_module_written",
            ),
            event(
                "e3",
                Some(session_b.id),
                "surface",
                "s-1",
                "surface_module_written",
            ),
            event("e4", None, "settings", "global", "configuration_change"),
        ] {
            storage.create_audit_event(new).await.unwrap();
        }
        let ids = |events: &[crate::AuditEvent]| {
            events
                .iter()
                .map(|event| event.id.clone())
                .collect::<Vec<_>>()
        };

        let by_kind = storage
            .list_audit_events_filtered(AuditEventFilter {
                event_kind: Some("surface_module_written".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(ids(&by_kind), vec!["e3", "e2"], "newest first, by kind");

        let by_entity_and_session = storage
            .list_audit_events_filtered(AuditEventFilter {
                session_id: Some(session_a.id),
                entity_kind: Some("surface".into()),
                entity_id: Some("s-1".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(ids(&by_entity_and_session), vec!["e2"], "filters combine");

        let turn_id = uuid::Uuid::new_v4();
        for (id, turn) in [("t1", turn_id), ("t2", uuid::Uuid::new_v4())] {
            storage
                .create_audit_event(NewAuditEvent {
                    metadata: serde_json::json!({ "turn_id": turn }),
                    ..event(id, None, "plugin", "guard", "of_a_turn")
                })
                .await
                .unwrap();
        }
        let by_turn = storage
            .list_audit_events_filtered(AuditEventFilter {
                turn_id: Some(turn_id),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(ids(&by_turn), vec!["t1"]);
        let plan = storage
            .with_conn(|conn| {
                conn.query_row(
                    "EXPLAIN QUERY PLAN SELECT id FROM audit_events
                     WHERE json_extract(metadata_json, '$.turn_id') = 'x' AND event_kind = 'y'",
                    [],
                    |row| row.get::<_, String>(3),
                )
            })
            .await
            .unwrap();
        assert!(plan.contains("idx_audit_events_turn"), "{plan}");
        storage
            .with_conn(|conn| {
                conn.execute(
                    "DELETE FROM audit_events WHERE event_kind = 'of_a_turn'",
                    [],
                )
            })
            .await
            .unwrap();

        let first_page = storage
            .list_audit_events_filtered(AuditEventFilter {
                limit: 2,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(ids(&first_page), vec!["e4", "e3"]);
        let second_page = storage
            .list_audit_events_filtered(AuditEventFilter {
                limit: 2,
                before: Some(AuditCursor {
                    created_at: first_page[1].created_at,
                    id: first_page[1].id.clone(),
                }),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(
            ids(&second_page),
            vec!["e2", "e1"],
            "the cursor resumes after the exact event, whatever its timestamp shares"
        );
        assert!(
            second_page.iter().all(|event| event.id != first_page[1].id),
            "the boundary event is on one page only"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn audits_with_the_same_timestamp_page_in_insertion_order() {
        let storage = SqliteStorage::in_memory().unwrap();
        storage
            .with_conn(|conn| {
                let stamp = Utc::now();
                for id in ["z-earlier", "a-later"] {
                    super::insert_audit_event_at(
                        conn,
                        NewAuditEvent {
                            id: id.into(),
                            session_id: None,
                            entity_kind: "plugin".into(),
                            entity_id: "placed-wrapper".into(),
                            event_kind: "decision".into(),
                            summary: "Wrapper decision".into(),
                            metadata: serde_json::json!({}),
                        },
                        stamp,
                    )?;
                }
                Ok(())
            })
            .await
            .unwrap();
        let mut filter = AuditEventFilter {
            limit: 1,
            ..Default::default()
        };
        let page = storage
            .list_audit_events_filtered(filter.clone())
            .await
            .unwrap();
        assert_eq!(page[0].id, "a-later");
        filter.before = Some(AuditCursor {
            id: page[0].id.clone(),
            created_at: page[0].created_at,
        });
        let page = storage.list_audit_events_filtered(filter).await.unwrap();
        assert_eq!(page[0].id, "z-earlier");
    }

    /// The gateway stamps rows in RFC 3339 with an offset; the storage
    /// triggers stamp theirs as `…Z`. The page order and the cursor must read
    /// both as instants, or a trigger's row vanishes at a page boundary.
    #[tokio::test(flavor = "multi_thread")]
    async fn pages_are_ordered_by_instant_across_the_two_timestamp_spellings() {
        let storage = SqliteStorage::in_memory().unwrap();
        storage
            .create_audit_event(NewAuditEvent {
                id: "gateway-stamped".into(),
                session_id: None,
                entity_kind: "turn".into(),
                entity_id: "t".into(),
                event_kind: "state_transition".into(),
                summary: "gateway".into(),
                metadata: serde_json::json!({}),
            })
            .await
            .unwrap();
        // A row as a trigger writes it, one second later, in the trigger's spelling.
        storage
            .with_conn(|conn| {
                conn.execute(
                    "INSERT INTO audit_events (id, session_id, entity_kind, entity_id, event_kind, summary, metadata_json, created_at)
                     VALUES ('trigger-stamped', NULL, 'turn', 't', 'state_transition', 'trigger', '{}',
                             strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '+1 second'))",
                    [],
                )?;
                Ok(())
            })
            .await
            .unwrap();

        let first = storage
            .list_audit_events_filtered(AuditEventFilter {
                limit: 1,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(
            first[0].id, "trigger-stamped",
            "the later instant comes first, whatever its spelling"
        );
        let next = storage
            .list_audit_events_filtered(AuditEventFilter {
                limit: 1,
                before: Some(AuditCursor {
                    created_at: first[0].created_at,
                    id: first[0].id.clone(),
                }),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(
            next[0].id, "gateway-stamped",
            "the cursor crosses the spelling boundary"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn create_audit_event_round_trips_without_secret_value() {
        let storage = SqliteStorage::in_memory().unwrap();
        let event = storage
            .create_audit_event(NewAuditEvent {
                id: "secret-audit".into(),
                session_id: None,
                entity_kind: "secret".into(),
                entity_id: "secret-1".into(),
                event_kind: "access_failed".into(),
                summary: "secret access failed".into(),
                metadata: serde_json::json!({
                    "reason": "revoked",
                    "reference": "secret://managed/secret-1"
                }),
            })
            .await
            .unwrap();
        assert_eq!(event.entity_kind, "secret");
        let listed = storage.list_audit_events().await.unwrap();
        assert!(
            listed
                .iter()
                .any(|candidate| candidate.id == "secret-audit")
        );
        assert!(
            listed.iter().all(
                |candidate| candidate.metadata.to_string().contains("secret-1")
                    || !candidate.metadata.to_string().contains("sk-live-secret")
            ),
            "audit metadata should not leak raw secret values: {listed:?}"
        );
    }

    /// An observation is read back as it was kept, and a read from a time
    /// leaves out what was observed before it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_prompt_cache_observation_is_read_back_from_its_time() {
        use swage_protocol::hosting::PromptCacheVerdict;
        let storage = SqliteStorage::in_memory().unwrap();
        let earlier = Utc::now() - chrono::Duration::hours(2);
        let observation = |at, verdict| crate::PromptCacheObservation {
            call_id: uuid::Uuid::new_v4(),
            observed_at: at,
            provider_id: "anthropic".into(),
            model: "claude-opus-5-5".into(),
            session_id: None,
            turn_id: Some(uuid::Uuid::new_v4()),
            input_tokens: Some(12_000),
            cache_read_tokens: Some(11_000),
            cache_write_tokens: Some(900),
            cache_write_long_tokens: Some(900),
            output_tokens: Some(50),
            verdict,
            changed_at: Some("message 4".into()),
            wait_ms: Some(61_000),
            expected_tokens: Some(11_100),
            stated_lifetime_seconds: Some(3600),
        };
        let old = observation(earlier, PromptCacheVerdict::Changed);
        let recent = crate::PromptCacheObservation {
            input_tokens: None,
            ..observation(Utc::now(), PromptCacheVerdict::PartlyServed)
        };
        storage
            .record_prompt_cache_observation(old.clone())
            .await
            .unwrap();
        storage
            .record_prompt_cache_observation(recent.clone())
            .await
            .unwrap();

        let all = storage
            .list_prompt_cache_observations(earlier - chrono::Duration::seconds(1))
            .await
            .unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].verdict, PromptCacheVerdict::Changed);
        assert_eq!(all[0].changed_at.as_deref(), Some("message 4"));
        // Kept to the microsecond.
        assert_eq!(
            all[1],
            crate::PromptCacheObservation {
                observed_at: all[1].observed_at,
                ..recent.clone()
            }
        );
        assert_eq!(
            all[1].observed_at.timestamp_micros(),
            recent.observed_at.timestamp_micros()
        );
        assert_eq!(all[1].cache_read_tokens, Some(11_000));
        assert_eq!(all[1].stated_lifetime_seconds, Some(3600));

        let since_an_hour = storage
            .list_prompt_cache_observations(Utc::now() - chrono::Duration::hours(1))
            .await
            .unwrap();
        assert_eq!(since_an_hour.len(), 1);
        assert_eq!(since_an_hour[0].call_id, recent.call_id);
    }

    fn completion(id: &str, session: Option<uuid::Uuid>) -> NewAuditEvent {
        NewAuditEvent {
            id: id.into(),
            session_id: session,
            entity_kind: "completion".into(),
            entity_id: id.into(),
            event_kind: "completion".into(),
            summary: format!("completion {id}"),
            // What a call was sent and returned, which no list reads.
            metadata: serde_json::json!({ "request": { "body": "everything the call was sent" } }),
        }
    }

    async fn session(storage: &SqliteStorage) -> uuid::Uuid {
        let topic = storage.general_scope().await.unwrap();
        storage
            .create_session(crate::fixtures::new_session(topic.id))
            .await
            .unwrap()
            .id
    }

    /// A list of model calls holds what was recorded beside the
    /// `completion` events of the sessions asked for, or of none, newest
    /// first and in pages, with what every call the read covers came to.
    #[tokio::test(flavor = "multi_thread")]
    async fn model_calls_are_listed_by_session_in_pages_with_their_totals() {
        let storage = SqliteStorage::in_memory().unwrap();
        let conversation = session(&storage).await;
        let delegated = session(&storage).await;
        let other = session(&storage).await;
        let turn = uuid::Uuid::new_v4();
        for (id, session, call) in [
            (
                "reply",
                Some(conversation),
                NewModelCall {
                    turn_id: Some(turn),
                    purpose: Some("reply".into()),
                    input_tokens: Some(1000),
                    output_tokens: Some(50),
                    cache_read_tokens: Some(900),
                    cache_write_tokens: Some(100),
                    cache_write_long_tokens: Some(40),
                    cache_verdict: Some(PromptCacheVerdict::Served),
                    cost_usd: Some(0.25),
                    duration_ms: Some(1200),
                    ..call("fixture-model", "asked for tools")
                },
            ),
            // A call nobody named a purpose for, whose provider reported
            // no usage.
            (
                "unnamed",
                Some(delegated),
                NewModelCall {
                    duration_ms: Some(7),
                    ..call("other-model", "failed")
                },
            ),
            (
                "summary",
                Some(conversation),
                NewModelCall {
                    purpose: Some("conversation_summary".into()),
                    input_tokens: Some(300),
                    output_tokens: Some(20),
                    ..call("fixture-model", "finished")
                },
            ),
            ("elsewhere", Some(other), call("fixture-model", "finished")),
            (
                "no-session",
                None,
                NewModelCall {
                    purpose: Some("schedule_check".into()),
                    input_tokens: Some(10),
                    output_tokens: Some(1),
                    ..call("fixture-model", "finished")
                },
            ),
        ] {
            storage
                .record_model_call(completion(id, session), call, None, Vec::new())
                .await
                .unwrap();
        }
        // An event that is no model call is in no list of them.
        storage
            .create_audit_event(NewAuditEvent {
                event_kind: "supplied_reasoning_left_out".into(),
                ..completion("left-out", Some(conversation))
            })
            .await
            .unwrap();

        let caused = ModelCallFilter {
            sessions: Some(vec![conversation, delegated]),
            before: None,
            limit: 2,
        };
        let first = storage.list_model_calls(caused.clone()).await.unwrap();
        let ids = |page: &ModelCallPage| -> Vec<String> {
            page.calls.iter().map(|call| call.id.clone()).collect()
        };
        assert_eq!(ids(&first), ["summary", "unnamed"]);
        assert_eq!(
            first.totals,
            ModelCallTotals {
                calls: 3,
                input_tokens: Some(1300),
                output_tokens: Some(70),
                cache_read_tokens: Some(900),
                cache_write_tokens: Some(100),
            }
        );
        let unnamed = &first.calls[1];
        assert_eq!(unnamed.session_id, Some(delegated));
        assert_eq!(
            unnamed.call,
            NewModelCall {
                duration_ms: Some(7),
                ..call("other-model", "failed")
            }
        );

        let last = first.calls.last().unwrap();
        let second = storage
            .list_model_calls(ModelCallFilter {
                before: Some(AuditCursor {
                    created_at: last.ended_at,
                    id: last.id.clone(),
                }),
                ..caused
            })
            .await
            .unwrap();
        assert_eq!(ids(&second), ["reply"]);
        assert_eq!(second.totals, first.totals, "the totals cover every page");
        let reply = &second.calls[0];
        assert_eq!(reply.session_id, Some(conversation));
        assert_eq!(reply.call.turn_id, Some(turn));
        assert_eq!(reply.call.purpose.as_deref(), Some("reply"));
        assert_eq!(reply.call.cache_write_long_tokens, Some(40));
        assert_eq!(reply.call.cache_verdict, Some(PromptCacheVerdict::Served));
        assert_eq!(reply.call.cost_usd, Some(0.25));
        // The call ended when its event was recorded.
        let event = storage
            .list_audit_events_by_session(conversation)
            .await
            .unwrap()
            .into_iter()
            .find(|event| event.id == "reply")
            .unwrap();
        assert_eq!(
            reply.ended_at.timestamp_micros(),
            event.created_at.timestamp_micros()
        );

        let of_no_session = storage
            .list_model_calls(ModelCallFilter {
                sessions: None,
                before: None,
                limit: 10,
            })
            .await
            .unwrap();
        assert_eq!(ids(&of_no_session), ["no-session"]);
        assert_eq!(of_no_session.totals.calls, 1);

        let of_no_sessions = storage
            .list_model_calls(ModelCallFilter {
                sessions: Some(Vec::new()),
                before: None,
                limit: 10,
            })
            .await
            .unwrap();
        assert_eq!(of_no_sessions, ModelCallPage::default());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn model_calls_of_a_continuation_include_only_the_turn_it_started() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("store.db");
        let storage = SqliteStorage::open(&path).unwrap();
        let runner = session(&storage).await;
        let creator = session(&storage).await;
        let host = session(&storage).await;
        let turn = uuid::Uuid::new_v4();
        for parent in [runner, creator] {
            storage
                .create_audit_event(NewAuditEvent {
                    id: uuid::Uuid::new_v4().to_string(),
                    session_id: Some(host),
                    entity_kind: "turn".into(),
                    entity_id: turn.to_string(),
                    event_kind: "work_behind".into(),
                    summary: "Fired".into(),
                    metadata: serde_json::json!({"sessions":[parent]}),
                })
                .await
                .unwrap();
        }
        for (id, turn_id) in [
            ("before", Some(uuid::Uuid::new_v4())),
            ("summary", Some(turn)),
            ("reply", Some(turn)),
            ("after", None),
        ] {
            storage
                .record_model_call(
                    completion(id, Some(host)),
                    NewModelCall {
                        turn_id,
                        input_tokens: Some(5),
                        ..call("fixture", "finished")
                    },
                    None,
                    vec![],
                )
                .await
                .unwrap();
        }
        let query = |sessions| ModelCallFilter {
            sessions: Some(sessions),
            before: None,
            limit: 1,
        };
        let first = storage.list_model_calls(query(vec![runner])).await.unwrap();
        assert_eq!(first.totals.calls, 2);
        assert_eq!(first.totals.input_tokens, Some(10));
        assert_eq!(first.calls[0].id, "reply");
        assert_eq!(first.calls[0].session_id, Some(host));
        assert_eq!(
            storage
                .list_sessions_set_going_by(runner)
                .await
                .unwrap()
                .len(),
            1
        );
        drop(storage);
        let storage = SqliteStorage::open(&path).unwrap();
        let next = storage
            .list_model_calls(ModelCallFilter {
                before: Some(AuditCursor {
                    created_at: first.calls[0].ended_at,
                    id: "reply".into(),
                }),
                ..query(vec![runner, creator])
            })
            .await
            .unwrap();
        assert_eq!(next.calls[0].id, "summary");
        assert_eq!(next.totals, first.totals);
        assert_eq!(
            storage
                .list_model_calls(query(vec![host, runner]))
                .await
                .unwrap()
                .totals
                .calls,
            4
        );
        storage.delete_session(runner).await.unwrap();
        assert_eq!(
            storage
                .list_model_calls(query(vec![creator]))
                .await
                .unwrap()
                .totals,
            first.totals
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn shared_model_calls_keep_the_surviving_cause_if_another_disappears_in_flight() {
        let storage = SqliteStorage::in_memory().unwrap();
        let survivor = session(&storage).await;
        let gone = session(&storage).await;
        storage.delete_session(gone).await.unwrap();
        for (owner, other) in [(survivor, gone), (gone, survivor)] {
            let id = uuid::Uuid::new_v4();
            storage
                .record_model_call(
                    completion(&id.to_string(), Some(owner)),
                    call("check", "finished"),
                    None,
                    vec![NewAuditEvent::model_call_cause(id, other)],
                )
                .await
                .unwrap();
        }
        let page = storage
            .list_model_calls(ModelCallFilter {
                sessions: Some(vec![survivor]),
                before: None,
                limit: 10,
            })
            .await
            .unwrap();
        assert_eq!(page.calls.len(), 2);
        assert!(
            page.calls
                .iter()
                .all(|call| call.session_id == Some(survivor))
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn shared_model_calls_survive_each_owner_and_count_once() {
        let storage = SqliteStorage::in_memory().unwrap();
        let runner = session(&storage).await;
        let creator = session(&storage).await;
        let editor = session(&storage).await;
        let id = uuid::Uuid::new_v4();
        storage
            .record_model_call(
                completion(&id.to_string(), Some(runner)),
                NewModelCall {
                    input_tokens: Some(15),
                    ..call("check", "finished")
                },
                None,
                vec![
                    NewAuditEvent::model_call_cause(id, creator),
                    NewAuditEvent::model_call_cause(id, editor),
                ],
            )
            .await
            .unwrap();
        storage
            .record_model_call(
                completion("private", Some(runner)),
                call("other", "finished"),
                None,
                vec![],
            )
            .await
            .unwrap();
        let scope = |sessions| ModelCallFilter {
            sessions: Some(sessions),
            before: None,
            limit: 1,
        };
        let both = storage
            .list_model_calls(scope(vec![runner, creator, editor]))
            .await
            .unwrap();
        assert_eq!(both.totals.calls, 2);
        assert_eq!(both.totals.input_tokens, Some(15));
        let next = storage
            .list_model_calls(ModelCallFilter {
                before: Some(AuditCursor {
                    created_at: both.calls[0].ended_at,
                    id: both.calls[0].id.clone(),
                }),
                ..scope(vec![runner, creator, editor])
            })
            .await
            .unwrap();
        assert_eq!(next.calls[0].id, id.to_string());
        assert_eq!(next.totals, both.totals);
        for cause in [creator, editor] {
            let page = storage.list_model_calls(scope(vec![cause])).await.unwrap();
            assert_eq!(page.totals.calls, 1);
            assert_eq!(page.calls[0].id, id.to_string());
        }
        for owner in [runner, creator.min(editor)] {
            storage.delete_session(owner).await.unwrap();
            let page = storage
                .list_model_calls(scope(vec![creator.max(editor)]))
                .await
                .unwrap();
            assert_eq!(page.totals.calls, 1);
            let successor = page.calls[0].session_id.unwrap();
            assert_ne!(successor, owner);
            assert!(
                storage
                    .list_audit_events_by_session(successor)
                    .await
                    .unwrap()
                    .iter()
                    .any(|event| event.id == id.to_string())
            );
        }
        storage.delete_session(creator.max(editor)).await.unwrap();
        assert!(
            storage
                .list_audit_events()
                .await
                .unwrap()
                .iter()
                .all(|event| event.entity_id != id.to_string())
        );
    }

    /// A call and the events of its account are kept together or not at
    /// all, and what a list shows of a call goes when its session does.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_model_call_is_recorded_with_its_events_and_leaves_with_its_session() {
        let storage = SqliteStorage::in_memory().unwrap();
        let conversation = session(&storage).await;
        let of_conversation = || ModelCallFilter {
            sessions: Some(vec![conversation]),
            before: None,
            limit: 10,
        };

        let cache_use = || crate::PromptCacheObservation {
            call_id: uuid::Uuid::new_v4(),
            observed_at: Utc::now(),
            provider_id: "plan".into(),
            model: "fixture-model".into(),
            session_id: Some(conversation),
            turn_id: None,
            input_tokens: Some(100),
            cache_read_tokens: Some(80),
            cache_write_tokens: None,
            cache_write_long_tokens: None,
            output_tokens: Some(5),
            verdict: PromptCacheVerdict::Served,
            changed_at: None,
            wait_ms: None,
            expected_tokens: None,
            stated_lifetime_seconds: None,
        };
        let cache_uses = async || {
            storage
                .list_prompt_cache_observations(Utc::now() - chrono::Duration::hours(1))
                .await
                .unwrap()
                .len()
        };

        let refused = storage
            .record_model_call(
                completion("kept-whole", Some(conversation)),
                call("fixture-model", "finished"),
                Some(cache_use()),
                // An event under a session that is not stored is refused.
                vec![NewAuditEvent {
                    event_kind: "supplied_reasoning_left_out".into(),
                    ..completion("beside", Some(uuid::Uuid::new_v4()))
                }],
            )
            .await;
        assert!(refused.is_err());
        assert!(
            storage
                .list_audit_events_by_session(conversation)
                .await
                .unwrap()
                .is_empty(),
            "the completion is not kept without the event beside it"
        );
        assert_eq!(
            storage
                .list_model_calls(of_conversation())
                .await
                .unwrap()
                .totals
                .calls,
            0
        );
        assert_eq!(cache_uses().await, 0);

        storage
            .record_model_call(
                completion("kept-whole", Some(conversation)),
                call("fixture-model", "finished"),
                Some(cache_use()),
                vec![NewAuditEvent {
                    event_kind: "supplied_reasoning_left_out".into(),
                    ..completion("beside", Some(conversation))
                }],
            )
            .await
            .unwrap();
        assert_eq!(
            storage
                .list_audit_events_by_session(conversation)
                .await
                .unwrap()
                .len(),
            2
        );
        assert_eq!(
            storage
                .list_model_calls(of_conversation())
                .await
                .unwrap()
                .totals
                .calls,
            1
        );
        assert_eq!(cache_uses().await, 1);

        assert!(storage.delete_session(conversation).await.unwrap());
        let left: i64 = storage
            .with_conn(|conn| {
                conn.query_row("SELECT COUNT(*) FROM model_calls", [], |row| row.get(0))
            })
            .await
            .unwrap();
        assert_eq!(left, 0);
    }

    /// The turns that ran in an installed program are counted by program,
    /// each turn once, with what the program reported of its calls; a turn
    /// of another session, and a call the gateway made, are not among them.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_installed_programs_turns_are_listed_with_what_it_reported() {
        let storage = SqliteStorage::in_memory().unwrap();
        let conversation = session(&storage).await;
        let other = session(&storage).await;
        let ran = |session: uuid::Uuid, turn: uuid::Uuid, program: &str| NewAuditEvent {
            id: uuid::Uuid::new_v4().to_string(),
            session_id: Some(session),
            entity_kind: "turn".into(),
            entity_id: turn.to_string(),
            event_kind: INSTALLED_PROGRAM_TURN_EVENT.into(),
            summary: format!("The turn ran in {program}"),
            metadata: serde_json::json!({ "program": program, "provider_id": "plan" }),
        };
        let reported =
            |turn: uuid::Uuid, input: Option<u32>, read: Option<u32>| PromptCacheObservation {
                call_id: uuid::Uuid::new_v4(),
                observed_at: Utc::now(),
                provider_id: "plan".into(),
                model: "program-model".into(),
                session_id: Some(conversation),
                turn_id: Some(turn),
                input_tokens: input,
                cache_read_tokens: read,
                cache_write_tokens: None,
                cache_write_long_tokens: None,
                output_tokens: Some(50),
                verdict: PromptCacheVerdict::Unreported,
                changed_at: None,
                wait_ms: None,
                expected_tokens: None,
                stated_lifetime_seconds: None,
            };
        let thread = ThreadStore::create(
            &storage,
            NewThread {
                session_id: conversation,
                agent_id: "gateway".into(),
            },
        )
        .await
        .unwrap();
        let mut turns = Vec::new();
        for _ in 0..3 {
            let turn = storage
                .create_turn(NewTurn {
                    thread_id: thread.id,
                    agent_id: "gateway".into(),
                    state: TurnState::Completed,
                    user_input: Some("go".into()),
                    parent_turn_id: None,
                })
                .await
                .unwrap();
            turns.push(turn.id);
        }
        let [first, second, silent] = turns[..] else {
            unreachable!()
        };
        // The first turn's count is of its three calls together. The
        // second's is of the last of its calls alone, as a count kept before
        // a turn's calls were added up is.
        storage.update_tokens(first, 60_000, 300).await.unwrap();
        storage.update_tokens(second, 2000, 12).await.unwrap();
        for event in [
            ran(conversation, first, "Codex"),
            // Started again: still one turn.
            ran(conversation, first, "Codex"),
            ran(conversation, second, "Codex"),
            // A turn whose program reported nothing of it.
            ran(conversation, silent, "Claude Code"),
            ran(other, uuid::Uuid::new_v4(), "Antigravity"),
        ] {
            storage.create_audit_event(event).await.unwrap();
        }
        for observation in [
            PromptCacheObservation {
                cache_write_tokens: Some(400),
                ..reported(first, Some(10_000), Some(9000))
            },
            reported(first, Some(20_000), Some(19_000)),
            reported(first, Some(30_000), Some(29_000)),
            reported(second, Some(1000), None),
            reported(second, Some(2000), Some(800)),
            // A call the program made and reported no usage of.
            reported(second, None, None),
        ] {
            storage
                .record_prompt_cache_observation(observation)
                .await
                .unwrap();
        }
        // A call the gateway made in the program's turn, with its own
        // record of prompt-cache use under that turn: a listed call, and
        // none of the program's.
        let the_gateways_own = uuid::Uuid::new_v4();
        storage
            .record_model_call(
                completion(&the_gateways_own.to_string(), Some(conversation)),
                call("fixture-model", "finished"),
                None,
                Vec::new(),
            )
            .await
            .unwrap();
        storage
            .record_prompt_cache_observation(PromptCacheObservation {
                call_id: the_gateways_own,
                cache_write_tokens: Some(7000),
                ..reported(first, Some(5000), Some(4000))
            })
            .await
            .unwrap();

        let listed = storage
            .list_program_turn_calls(vec![conversation])
            .await
            .unwrap();

        assert_eq!(
            listed,
            [
                ProgramTurnCalls {
                    program: Some("Claude Code".into()),
                    provider_id: Some("plan".into()),
                    turns: 1,
                    ..Default::default()
                },
                ProgramTurnCalls {
                    program: Some("Codex".into()),
                    provider_id: Some("plan".into()),
                    turns: 2,
                    reported_calls: 5,
                    input_tokens: Some(63_000),
                    output_tokens: Some(300),
                    output_turns: 1,
                    cache_read_tokens: Some(57_800),
                    cache_write_tokens: Some(400),
                },
            ]
        );
        assert!(
            storage
                .list_program_turn_calls(Vec::new())
                .await
                .unwrap()
                .is_empty()
        );
    }

    /// A turn that another conversation's work set going in a program is that
    /// conversation's too, as a listed call of it would be. The turns the
    /// continued conversation ran for itself are not.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_program_turn_set_going_elsewhere_is_counted_for_the_work_that_set_it_going() {
        let storage = SqliteStorage::in_memory().unwrap();
        let sender = session(&storage).await;
        let continued = session(&storage).await;
        let (set_going, its_own) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
        let event = |turn: uuid::Uuid, kind: &str, metadata| NewAuditEvent {
            id: uuid::Uuid::new_v4().to_string(),
            session_id: Some(continued),
            entity_kind: "turn".into(),
            entity_id: turn.to_string(),
            event_kind: kind.into(),
            summary: String::new(),
            metadata,
        };
        storage
            .create_audit_event(event(
                set_going,
                "work_behind",
                serde_json::json!({ "sessions": [sender] }),
            ))
            .await
            .unwrap();
        for turn in [set_going, its_own] {
            storage
                .create_audit_event(event(
                    turn,
                    INSTALLED_PROGRAM_TURN_EVENT,
                    serde_json::json!({ "program": "Codex", "provider_id": "plan" }),
                ))
                .await
                .unwrap();
        }
        for (sessions, turns) in [
            (vec![sender], 1),
            (vec![continued], 2),
            (vec![sender, continued], 2),
        ] {
            let listed = storage.list_program_turn_calls(sessions).await.unwrap();
            assert_eq!(
                listed.iter().map(|program| program.turns).sum::<u64>(),
                turns
            );
        }
    }

    /// Neither read behind a list of model calls walks a session's events:
    /// the calls are read from what is kept beside their events, and the
    /// turns an installed program ran are reached by session and kind.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_list_of_model_calls_reads_no_event_it_does_not_show() {
        let storage = SqliteStorage::in_memory().unwrap();
        let plan = |sql: String, sessions: usize| {
            let storage = &storage;
            async move {
                storage
                    .with_conn(move |conn| {
                        let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
                        let session = uuid::Uuid::new_v4().to_string();
                        stmt.query_map(
                            rusqlite::params_from_iter(std::iter::repeat_n(session, sessions)),
                            |row| row.get::<_, String>(3),
                        )?
                        .collect::<rusqlite::Result<Vec<String>>>()
                    })
                    .await
                    .unwrap()
            }
        };

        let programs = plan(super::program_turn_calls_sql(3), 3).await;
        let events: Vec<&String> = programs
            .iter()
            .filter(|step| step.contains("audit_events"))
            .collect();
        assert!(!events.is_empty(), "{programs:?}");
        for step in events {
            assert!(
                step.contains("idx_audit_events_session_kind (session_id=? AND event_kind=?)")
                    || step.contains("idx_audit_events_entity (entity_kind=? AND entity_id=?)"),
                "{programs:?}"
            );
        }
        // What is scanned is the turns found, never a table.
        for step in &programs {
            assert!(
                ["SCAN found", "SCAN ran", "SCAN told"].contains(&step.as_str())
                    || !step.starts_with("SCAN"),
                "{programs:?}"
            );
        }

        let calls = plan(
            format!(
                "SELECT {} FROM model_calls WHERE session_id IN (?, ?) \
                 ORDER BY ended_at DESC, rowid DESC LIMIT 100",
                super::MODEL_CALL_COLUMNS
            ),
            2,
        )
        .await;
        for step in &calls {
            assert!(!step.contains("audit_events"), "{calls:?}");
            assert!(!step.starts_with("SCAN"), "{calls:?}");
        }
    }
}
