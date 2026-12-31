use async_trait::async_trait;
use chrono::{DateTime, Utc};
use rusqlite::{OptionalExtension, params};
use serde_json::{Map, Value};
use uuid::Uuid;

use swage_core::{Effort, StorageError, secret_masking::mask_record_text};

use crate::DelegatedSelection;
use crate::model::{
    NewSession, Session, SessionActivity, SessionListing, SessionOrigin, SessionRuntime,
    SessionTurnActivity,
};
use crate::sqlite::SqliteStorage;
use crate::store::SessionStore;
use swage_protocol::client::permission::{PermissionChoice, PermissionPreset};

/// The session columns every read selects, in `row_to_session` order.
/// Table-qualified so the activity join can add its own `created_at`.
const SESSION_COLUMNS: &str = "sessions.id, sessions.topic_id, sessions.agent_id, \
    sessions.metadata_json, sessions.selected_model_id, \
    sessions.active_workspace_attachment_id, sessions.created_at, sessions.updated_at, \
    sessions.origin_kind, sessions.origin_source_id, sessions.archived_at, \
    sessions.permission_preset, sessions.dispatch_bounds_json, sessions.delegated_selection_json, \
    sessions.unmatched_model_choice, sessions.ask_before_changes";

pub(super) fn preset_column(preset: PermissionPreset) -> String {
    match serde_json::to_value(preset) {
        Ok(serde_json::Value::String(name)) => name,
        _ => unreachable!("a preset serialises as its name"),
    }
}

// ---------------------------------------------------------------------------
// Row mapping
// ---------------------------------------------------------------------------

pub(crate) fn row_to_session(row: &rusqlite::Row<'_>) -> rusqlite::Result<Session> {
    let id: String = row.get(0)?;
    let topic_id: String = row.get(1)?;
    let agent_id: String = row.get(2)?;
    let metadata_json: Option<String> = row.get(3)?;
    let selected_model_id: Option<String> = row.get(4)?;
    let active_workspace_attachment_id: Option<String> = row.get(5)?;
    let created: String = row.get(6)?;
    let updated: String = row.get(7)?;
    let origin_kind: String = row.get(8)?;
    let origin_source_id: Option<String> = row.get(9)?;
    let archived_at: Option<String> = row.get(10)?;
    let permission_preset: Option<String> = row.get(11)?;
    let dispatch_bounds = parse_json_column(&row.get::<_, String>(12)?, 12)?;
    let delegated_selection = row
        .get::<_, Option<String>>(13)?
        .map(|json| parse_json_column(&json, 13))
        .transpose()?;

    let origin = SessionOrigin::from_columns(
        &origin_kind,
        origin_source_id.as_deref().map(parse_uuid).transpose()?,
    )
    .map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(8, rusqlite::types::Type::Text, error.into())
    })?;

    Ok(Session {
        id: parse_uuid(&id)?,
        topic_id: parse_uuid(&topic_id)?,
        agent_id,
        origin,
        dispatch_bounds,
        delegated_selection,
        metadata: metadata_json
            .map(|json| parse_json_column(&json, 3))
            .transpose()?,
        selected_model_id,
        unmatched_model_choice: row.get(14)?,
        active_workspace_attachment_id: active_workspace_attachment_id
            .as_deref()
            .map(parse_uuid)
            .transpose()?,
        archived_at: archived_at.as_deref().map(parse_dt).transpose()?,
        permission_preset: permission_preset
            .map(|preset| {
                serde_json::from_value(serde_json::Value::String(preset)).map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(
                        11,
                        rusqlite::types::Type::Text,
                        Box::new(error),
                    )
                })
            })
            .transpose()?,
        ask_before_changes: row.get(15)?,
        created_at: parse_dt(&created)?,
        updated_at: parse_dt(&updated)?,
    })
}

/// A session row joined with its message and turn activity.
fn row_to_session_activity(row: &rusqlite::Row<'_>) -> rusqlite::Result<SessionActivity> {
    let session = row_to_session(row)?;
    let last_activity: String = row.get(16)?;
    let latest_message: Option<String> = row.get(17)?;
    let has_interrupted_turn: bool = row.get(18)?;
    let read_turn = |id_column: usize, state_column: usize| {
        row.get::<_, Option<String>>(id_column)?
            .map(|id| {
                let state: String = row.get(state_column)?;
                Ok::<_, rusqlite::Error>(SessionTurnActivity {
                    id: parse_uuid(&id)?,
                    state: state.parse().map_err(|error: String| {
                        rusqlite::Error::FromSqlConversionFailure(
                            state_column,
                            rusqlite::types::Type::Text,
                            error.into(),
                        )
                    })?,
                })
            })
            .transpose()
    };
    let has_processing_turn = row.get(21)?;
    Ok(SessionActivity {
        latest_turn: read_turn(19, 20)?,
        active_turn: if has_processing_turn {
            read_turn(22, 23)?
        } else {
            None
        },
        has_processing_turn,
        last_activity: parse_dt(&last_activity)?,
        latest_message,
        opening_message: row.get(24)?,
        has_interrupted_turn,
        session,
    })
}

/// The activity columns appended to `SESSION_COLUMNS` for the recent list:
/// the latest user-or-assistant message's time and text (creation time and
/// no text for a session with none), plus the latest turn and session-wide
/// interrupted and processing flags.
/// Tool, system and platform messages, and assistant rows containing only tool
/// effects, are excluded so the list reflects what a person or the agent said.
const SESSION_ACTIVITY_COLUMNS: &str = "
    COALESCE(latest.created_at, sessions.created_at) AS last_activity,
    latest.content AS latest_message,
    COALESCE(turn_activity.has_interrupted_turn, 0) AS has_interrupted_turn,
    turn_activity.id AS latest_turn_id,
    turn_activity.state AS latest_turn_state,
    COALESCE(turn_activity.has_processing_turn, 0) AS has_processing_turn,
    turn_activity.active_turn_id,
    turn_activity.active_turn_state";

// Search needs just the label, without ranking messages and turns
// across every session for each conversation on the page.
const OPENING_MESSAGE: &str = "(
        SELECT COALESCE(messages.person_text, messages.content)
        FROM threads JOIN messages ON messages.thread_id = threads.id
        WHERE threads.session_id = sessions.id
          AND messages.origin = 'user'
          AND messages.content != ''
        ORDER BY messages.created_at, threads.created_at, messages.position
        LIMIT 1
    ) AS opening_message";

const PREVIEW_ELIGIBLE: &str = "messages.role IN ('user', 'assistant')
          AND messages.origin != 'platform'
          AND messages.content != ''";
const PREVIEW_ORDER: &str = "messages.created_at DESC, messages.position DESC";

// Equal-time turns resolve to the one recorded last.
fn session_activity_join() -> String {
    format!("
    LEFT JOIN (
        SELECT threads.session_id, messages.created_at,
               COALESCE(messages.person_text, messages.content) AS content,
               ROW_NUMBER() OVER (
                   PARTITION BY threads.session_id
                   ORDER BY {PREVIEW_ORDER}
               ) AS recency
        FROM messages
        JOIN threads ON threads.id = messages.thread_id
        WHERE {PREVIEW_ELIGIBLE}
    ) AS latest ON latest.session_id = sessions.id AND latest.recency = 1
    LEFT JOIN (
        SELECT threads.session_id, turns.id, turns.state,
               FIRST_VALUE(turns.id) OVER active_first AS active_turn_id,
               FIRST_VALUE(turns.state) OVER active_first AS active_turn_state,
               MAX(turns.state = 'interrupted') OVER (
                   PARTITION BY threads.session_id
               ) AS has_interrupted_turn,
               MAX(turns.state IN ('pending', 'processing', 'delegating', 'awaiting_approval')) OVER (
                   PARTITION BY threads.session_id
               ) AS has_processing_turn,
               ROW_NUMBER() OVER (
                   PARTITION BY threads.session_id
                   ORDER BY turns.created_at DESC, turns.rowid DESC
               ) AS recency
        FROM turns
        JOIN threads ON threads.id = turns.thread_id
        WHERE turns.state != 'branch_prefix'
        WINDOW active_first AS (
            PARTITION BY threads.session_id
            ORDER BY (turns.state IN ('pending', 'processing', 'delegating', 'awaiting_approval')) DESC,
                     turns.created_at DESC, turns.rowid DESC
        )
    ) AS turn_activity ON turn_activity.session_id = sessions.id AND turn_activity.recency = 1")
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

fn parse_json_column<T: serde::de::DeserializeOwned>(
    json: &str,
    column: usize,
) -> rusqlite::Result<T> {
    serde_json::from_str(json).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(column, rusqlite::types::Type::Text, error.into())
    })
}

fn serialise_optional<T: serde::Serialize>(
    value: Option<&T>,
) -> Result<Option<String>, StorageError> {
    value
        .map(serde_json::to_string)
        .transpose()
        .map_err(|error| StorageError::QueryFailed(error.to_string()))
}

pub(super) fn mask_delegated_selection(json: &mut String, secrets: &[String]) {
    if secrets.is_empty() {
        return;
    }
    if let Ok(mut selection) = serde_json::from_str::<DelegatedSelection>(json) {
        selection.mask_content(secrets);
        *json = serde_json::to_string(&selection).expect("delegated selection serialises");
    } else {
        mask_record_text(json, secrets);
    }
}

/// Keep the recognised effort in the host-managed session envelope while
/// masking the opaque metadata beside it.
pub(super) fn mask_metadata(json: &mut String, secrets: &[String]) {
    if secrets.is_empty() {
        return;
    }
    let Ok(mut fields) = serde_json::from_str::<Map<String, Value>>(json) else {
        mask_record_text(json, secrets);
        return;
    };
    let effort = fields
        .get("effort")
        .and_then(|value| serde_json::from_value::<Effort>(value.clone()).ok());
    let whole_record_is_secret = effort.is_some()
        && secrets.iter().any(|secret| {
            secret.trim_start().starts_with('{')
                && serde_json::from_str::<Map<String, Value>>(secret)
                    .is_ok_and(|document| document == fields)
        });
    if effort.is_some() {
        fields.remove("effort");
    }
    if whole_record_is_secret {
        fields.clear();
    } else {
        let mut opaque = serde_json::to_string(&fields).expect("session metadata serialises");
        if !mask_record_text(&mut opaque, secrets) {
            return;
        }
        // A whole opaque document can be masked as a scalar. The enclosing
        // session record remains an object so later updates work.
        fields = serde_json::from_str(&opaque).unwrap_or_default();
    }
    if let Some(effort) = effort {
        fields.insert("effort".into(), Value::String(effort.as_str().into()));
    }
    *json = Value::Object(fields).to_string();
}

// ---------------------------------------------------------------------------
// SessionStore
// ---------------------------------------------------------------------------

fn insert_session(
    conn: &rusqlite::Connection,
    session: &NewSession,
    metadata_json: Option<String>,
    dispatch_bounds_json: String,
    selection_json: Option<String>,
    selected_model_id: Option<String>,
) -> rusqlite::Result<Session> {
    let id = Uuid::new_v4();
    let now = Utc::now();
    let now_str = now.to_rfc3339();

    conn.execute(
        "INSERT INTO sessions (id, topic_id, agent_id, metadata_json, active_workspace_attachment_id, created_at, updated_at, origin_kind, origin_source_id, dispatch_bounds_json, delegated_selection_json, selected_model_id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6, ?7, ?8, ?9, ?10, ?11)",
        params![
            id.to_string(),
            session.topic_id.to_string(),
            &session.agent_id,
            &metadata_json,
            session
                .active_workspace_attachment_id
                .map(|id| id.to_string()),
            &now_str,
            session.origin.kind(),
            session.origin.source_id().map(|id| id.to_string()),
            dispatch_bounds_json,
            selection_json,
            selected_model_id,
        ],
    )?;

    conn.query_row(
        &format!("SELECT {SESSION_COLUMNS} FROM sessions WHERE id = ?1"),
        [id.to_string()],
        row_to_session,
    )
}

/// The JSON path of one top-level metadata key, refused unless the key is a
/// plain identifier that needs no quoting in the path.
fn metadata_key_path(key: &str) -> Result<String, StorageError> {
    if key.is_empty() || !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return Err(StorageError::QueryFailed(format!(
            "metadata key '{key}' is not a plain identifier"
        )));
    }
    Ok(format!("$.{key}"))
}

impl SqliteStorage {
    /// The session a metadata write left, or not-found where the write
    /// touched no row.
    async fn session_after_metadata_write(
        &self,
        id: Uuid,
        affected: usize,
    ) -> Result<Session, StorageError> {
        let not_found = || StorageError::NotFound {
            entity: "session".into(),
            id: id.to_string(),
        };
        if affected == 0 {
            return Err(not_found());
        }
        self.get_session(id).await?.ok_or_else(not_found)
    }
}

#[async_trait]
impl SessionStore for SqliteStorage {
    async fn create_session_with_runtime(
        &self,
        session: NewSession,
        runtime: SessionRuntime,
    ) -> Result<Session, StorageError> {
        let dispatch_bounds_json = serde_json::to_string(&runtime.dispatch_bounds)
            .map_err(|error| StorageError::QueryFailed(error.to_string()))?;
        let selection_json = serialise_optional(runtime.delegated_selection.as_ref())?;
        let metadata_json = serialise_optional(session.metadata.as_ref())?;
        self.with_conn(|conn| {
            insert_session(
                conn,
                &session,
                metadata_json,
                dispatch_bounds_json,
                selection_json,
                None,
            )
        })
        .await
    }

    async fn create_conversation_session(
        &self,
        session: NewSession,
        selected_model_id: Option<String>,
    ) -> Result<Session, StorageError> {
        let dispatch_bounds_json = serde_json::to_string(&crate::SessionDispatchBounds::default())
            .map_err(|error| StorageError::QueryFailed(error.to_string()))?;
        let metadata_json = serialise_optional(session.metadata.as_ref())?;
        self.with_conn(|conn| {
            let tx = conn.unchecked_transaction()?;
            let inserted = insert_session(
                &tx,
                &session,
                metadata_json,
                dispatch_bounds_json,
                None,
                selected_model_id,
            )?;
            super::thread::insert_thread(
                &tx,
                crate::NewThread {
                    session_id: inserted.id,
                    agent_id: session.agent_id,
                },
            )?;
            tx.commit()?;
            Ok(inserted)
        })
        .await
    }

    async fn get_session(&self, id: Uuid) -> Result<Option<Session>, StorageError> {
        self.with_conn(|conn| {
            conn.query_row(
                &format!("SELECT {SESSION_COLUMNS} FROM sessions WHERE id = ?1"),
                params![id.to_string()],
                row_to_session,
            )
            .optional()
        })
        .await
    }

    async fn list_by_topic(&self, topic_id: Uuid) -> Result<Vec<Session>, StorageError> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {SESSION_COLUMNS} FROM sessions WHERE topic_id = ?1
                 ORDER BY updated_at DESC"
            ))?;
            let rows = stmt.query_map(params![topic_id.to_string()], row_to_session)?;
            rows.collect()
        })
        .await
    }

    async fn list_sessions_by_agent_id(
        &self,
        agent_id: &str,
    ) -> Result<Vec<Session>, StorageError> {
        let agent_id = agent_id.to_owned();
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {SESSION_COLUMNS} FROM sessions WHERE agent_id = ?1
                 ORDER BY updated_at DESC"
            ))?;
            let rows = stmt.query_map(params![&agent_id], row_to_session)?;
            rows.collect()
        })
        .await
    }

    async fn list_sessions_set_going_by(
        &self,
        session_id: Uuid,
    ) -> Result<Vec<Session>, StorageError> {
        self.with_conn(|conn| {
            // The work is followed down through sessions, schedules and
            // workflow runs alike. Stored lineage (`started_in.sessions`)
            // and `work_behind` audit events keep descendants, fresh
            // schedule sessions and workflow runs reachable even after an
            // intermediate delegated session is deleted.
            let mut stmt = conn.prepare(&format!(
                "WITH RECURSIVE work(kind, id) AS (
                     SELECT 'session', id FROM sessions WHERE id = ?1
                     UNION
                     SELECT 'session', below.id
                       FROM work JOIN sessions AS below
                         ON work.kind = 'session'
                        AND below.origin_source_id = work.id
                        AND below.origin_kind IN ('delegation', 'memory_curation')
                     UNION
                     SELECT links.kind, links.child
                       FROM work JOIN call_links AS links
                         ON work.kind = 'session' AND links.parent = work.id
                        AND links.kind IN ('session', 'run')
                     UNION
                     SELECT 'run', run.id
                       FROM work JOIN workflow_runs AS run
                         ON work.kind = 'session'
                        AND run.dispatching_session_id = work.id
                     UNION
                     SELECT 'run', run.id
                       FROM work JOIN workflow_runs AS run
                         ON work.kind = 'run'
                        AND run.parent_run_id = work.id
                        AND run.dispatching_session_id IS NULL
                     UNION
                     SELECT 'session', worker.id
                       FROM work JOIN sessions AS worker
                         ON work.kind = 'run'
                        AND worker.origin_kind = 'workflow_worker'
                        AND worker.origin_source_id = work.id
                 )
                 SELECT {SESSION_COLUMNS} FROM sessions
                 WHERE sessions.id IN (SELECT id FROM work WHERE kind = 'session')
                 ORDER BY (sessions.id = ?1) DESC, sessions.created_at, sessions.id"
            ))?;
            let rows = stmt.query_map(params![session_id.to_string()], row_to_session)?;
            rows.collect()
        })
        .await
    }

    async fn delete_session(&self, id: Uuid) -> Result<bool, StorageError> {
        self.with_conn(|conn| {
            let tx = conn.unchecked_transaction()?;
            crate::sqlite::turn_queue::record_discarded_api_requests(
                &tx,
                crate::sqlite::turn_queue::QueueRemoval::Conversation,
                id,
            )?;
            super::schedule::before_conversations_deleted(&tx, "SELECT ?1", id, None)?;
            let affected = tx.execute(
                "DELETE FROM sessions WHERE id = ?1",
                params![id.to_string()],
            )?;
            tx.commit()?;
            Ok(affected > 0)
        })
        .await
    }

    async fn update_activity(&self, id: Uuid) -> Result<(), StorageError> {
        self.with_conn(|conn| {
            let now_str = Utc::now().to_rfc3339();
            conn.execute(
                "UPDATE sessions SET updated_at = ?1 WHERE id = ?2",
                params![&now_str, id.to_string()],
            )?;
            Ok(())
        })
        .await
    }

    async fn list_recent_sessions(
        &self,
        listing: SessionListing,
    ) -> Result<Vec<SessionActivity>, StorageError> {
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {SESSION_COLUMNS}, {SESSION_ACTIVITY_COLUMNS}, {OPENING_MESSAGE}
                 FROM sessions {}
                 WHERE (?1 IS NULL OR sessions.topic_id = ?1)
                   AND (?3 OR (sessions.archived_at IS NULL) = (?2 = 0))
                 ORDER BY last_activity DESC, sessions.created_at DESC",
                session_activity_join()
            ))?;
            let rows = stmt.query_map(
                params![
                    listing.topic_id.map(|id| id.to_string()),
                    listing.archived,
                    listing.include_archived
                ],
                row_to_session_activity,
            )?;
            rows.collect()
        })
        .await
    }

    async fn session_opening(&self, id: Uuid) -> Result<Option<String>, StorageError> {
        self.with_conn(move |conn| {
            conn.query_row(
                &format!("SELECT {OPENING_MESSAGE} FROM sessions WHERE sessions.id = ?1"),
                [id.to_string()],
                |row| row.get(0),
            )
            .optional()
            .map(Option::flatten)
        })
        .await
    }

    async fn session_preview(&self, id: Uuid) -> Result<Option<String>, StorageError> {
        self.with_conn(move |conn| {
            conn.query_row(
                &format!(
                    "SELECT COALESCE(messages.person_text, messages.content)
                          FROM threads JOIN messages ON messages.thread_id = threads.id
                          WHERE threads.session_id = ?1 AND {PREVIEW_ELIGIBLE}
                          ORDER BY {PREVIEW_ORDER} LIMIT 1"
                ),
                [id.to_string()],
                |row| row.get(0),
            )
            .optional()
        })
        .await
    }

    async fn get_session_activity(
        &self,
        id: Uuid,
    ) -> Result<Option<SessionActivity>, StorageError> {
        self.with_conn(move |conn| {
            conn.query_row(
                &format!(
                    "SELECT {SESSION_COLUMNS}, {SESSION_ACTIVITY_COLUMNS}, {OPENING_MESSAGE}
                     FROM sessions {}
                     WHERE sessions.id = ?1",
                    session_activity_join()
                ),
                params![id.to_string()],
                row_to_session_activity,
            )
            .optional()
        })
        .await
    }

    async fn archive_inactive_sessions(
        &self,
        inactive_before: DateTime<Utc>,
        exempt: &[Uuid],
    ) -> Result<Vec<Uuid>, StorageError> {
        let exempt: Vec<String> = exempt.iter().map(Uuid::to_string).collect();
        self.with_conn(move |conn| {
            let exempt_json = serde_json::to_string(&exempt)
                .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
            let now_str = Utc::now().to_rfc3339();
            let mut stmt = conn.prepare(&format!(
                "UPDATE sessions SET archived_at = ?1
                 WHERE archived_at IS NULL
                   AND id NOT IN (SELECT value FROM json_each(?2))
                   AND id IN (
                       SELECT sessions.id FROM sessions {}
                       WHERE COALESCE(latest.created_at, sessions.created_at) < ?3
                   )
                 RETURNING id",
                session_activity_join()
            ))?;
            let rows = stmt.query_map(
                params![now_str, exempt_json, inactive_before.to_rfc3339()],
                |row| {
                    let id: String = row.get(0)?;
                    parse_uuid(&id)
                },
            )?;
            rows.collect()
        })
        .await
    }

    async fn unarchive_session(&self, id: Uuid) -> Result<bool, StorageError> {
        self.with_conn(move |conn| {
            let transaction = conn.unchecked_transaction()?;
            super::secret::keep_ends_reached(&transaction, Utc::now())?;
            let affected = transaction.execute(
                "UPDATE sessions SET archived_at = NULL WHERE id = ?1 AND archived_at IS NOT NULL",
                params![id.to_string()],
            )?;
            transaction.commit()?;
            Ok(affected > 0)
        })
        .await
    }

    async fn set_session_metadata_key(
        &self,
        id: Uuid,
        key: &str,
        value: serde_json::Value,
    ) -> Result<Session, StorageError> {
        let path = metadata_key_path(key)?;
        let value_json = serde_json::to_string(&value)
            .map_err(|error| StorageError::QueryFailed(error.to_string()))?;
        let affected = self
            .with_conn(move |conn| {
                let now_str = Utc::now().to_rfc3339();
                conn.execute(
                    "UPDATE sessions
                     SET metadata_json = json_set(COALESCE(metadata_json, '{}'), ?2, json(?3)),
                         updated_at = ?4
                     WHERE id = ?1",
                    params![id.to_string(), path, value_json, now_str],
                )
            })
            .await?;
        self.session_after_metadata_write(id, affected).await
    }

    async fn clear_session_metadata_key(
        &self,
        id: Uuid,
        key: &str,
    ) -> Result<Session, StorageError> {
        let path = metadata_key_path(key)?;
        let affected = self
            .with_conn(move |conn| {
                let now_str = Utc::now().to_rfc3339();
                conn.execute(
                    "UPDATE sessions
                     SET metadata_json = CASE WHEN metadata_json IS NULL THEN NULL
                                              ELSE json_remove(metadata_json, ?2) END,
                         updated_at = ?3
                     WHERE id = ?1",
                    params![id.to_string(), path, now_str],
                )
            })
            .await?;
        self.session_after_metadata_write(id, affected).await
    }

    async fn set_session_metadata(
        &self,
        id: Uuid,
        metadata: Option<serde_json::Value>,
    ) -> Result<Session, StorageError> {
        let metadata_json = serialise_optional(metadata.as_ref())?;
        let affected = self
            .with_conn(move |conn| {
                let now_str = Utc::now().to_rfc3339();
                conn.execute(
                    "UPDATE sessions SET metadata_json = ?2, updated_at = ?3 WHERE id = ?1",
                    params![id.to_string(), metadata_json, now_str],
                )
            })
            .await?;
        if affected == 0 {
            return Err(StorageError::NotFound {
                entity: "session".to_string(),
                id: id.to_string(),
            });
        }
        self.get_session(id)
            .await?
            .ok_or_else(|| StorageError::NotFound {
                entity: "session".to_string(),
                id: id.to_string(),
            })
    }

    async fn set_session_active_workspace(
        &self,
        id: Uuid,
        workspace_id: Option<Uuid>,
    ) -> Result<Session, StorageError> {
        let affected = self
            .with_conn(move |conn| {
                let now_str = Utc::now().to_rfc3339();
                conn.execute(
                    "UPDATE sessions
                     SET active_workspace_attachment_id = ?2, updated_at = ?3
                     WHERE id = ?1",
                    params![
                        id.to_string(),
                        workspace_id.map(|workspace_id| workspace_id.to_string()),
                        now_str
                    ],
                )
            })
            .await?;
        if affected == 0 {
            return Err(StorageError::NotFound {
                entity: "session".to_string(),
                id: id.to_string(),
            });
        }
        self.get_session(id)
            .await?
            .ok_or_else(|| StorageError::NotFound {
                entity: "session".to_string(),
                id: id.to_string(),
            })
    }

    async fn set_session_selected_model(
        &self,
        id: Uuid,
        selected_model_id: Option<String>,
    ) -> Result<Session, StorageError> {
        let affected = self
            .with_conn(move |conn| {
                let now_str = Utc::now().to_rfc3339();
                conn.execute(
                    "UPDATE sessions
                     SET selected_model_id = ?2,
                         unmatched_model_choice = CASE WHEN ?2 IS NULL THEN unmatched_model_choice END,
                         updated_at = ?3
                     WHERE id = ?1",
                    params![id.to_string(), selected_model_id, now_str],
                )
            })
            .await?;
        if affected == 0 {
            return Err(StorageError::NotFound {
                entity: "session".to_string(),
                id: id.to_string(),
            });
        }
        self.get_session(id)
            .await?
            .ok_or_else(|| StorageError::NotFound {
                entity: "session".to_string(),
                id: id.to_string(),
            })
    }

    async fn change_session_model(
        &self,
        id: Uuid,
        model: Option<String>,
        metadata: Vec<(&'static str, Option<Value>)>,
        records: Vec<crate::model::NewAuditEvent>,
    ) -> Result<Session, StorageError> {
        let metadata = metadata
            .into_iter()
            .map(|(key, value)| Ok((metadata_key_path(key)?, value)))
            .collect::<Result<Vec<_>, StorageError>>()?;
        let affected = self
            .with_conn(move |conn| {
                let transaction = conn.unchecked_transaction()?;
                let affected = transaction.execute(
                    "UPDATE sessions
                     SET selected_model_id = ?2, unmatched_model_choice = NULL, updated_at = ?3
                     WHERE id = ?1",
                    params![id.to_string(), model, Utc::now().to_rfc3339()],
                )?;
                if affected == 0 {
                    return Ok(0);
                }
                for (path, value) in metadata {
                    match value {
                        Some(value) => transaction.execute(
                            "UPDATE sessions
                             SET metadata_json = json_set(COALESCE(metadata_json, '{}'), ?2, json(?3))
                             WHERE id = ?1",
                            params![id.to_string(), path, value.to_string()],
                        )?,
                        None => transaction.execute(
                            "UPDATE sessions SET metadata_json = json_remove(metadata_json, ?2)
                             WHERE id = ?1",
                            params![id.to_string(), path],
                        )?,
                    };
                }
                for record in records {
                    crate::sqlite::audit::insert_audit_event(&transaction, record)?;
                }
                transaction.commit()?;
                Ok(affected)
            })
            .await?;
        self.session_after_metadata_write(id, affected).await
    }

    async fn set_session_permission_preset(
        &self,
        id: Uuid,
        choice: PermissionChoice,
    ) -> Result<Session, StorageError> {
        let stored = preset_column(choice.preset);
        let affected = self
            .with_conn(move |conn| {
                conn.execute(
                    "UPDATE sessions SET permission_preset = ?2, ask_before_changes = ?3 \
                     WHERE id = ?1",
                    params![id.to_string(), stored, choice.ask_before_changes],
                )
            })
            .await?;
        if affected == 0 {
            return Err(StorageError::NotFound {
                entity: "session".to_string(),
                id: id.to_string(),
            });
        }
        self.get_session(id)
            .await?
            .ok_or_else(|| StorageError::NotFound {
                entity: "session".to_string(),
                id: id.to_string(),
            })
    }

    async fn initialise_session_permission_preset(
        &self,
        id: Uuid,
        choice: PermissionChoice,
    ) -> Result<Session, StorageError> {
        let stored = preset_column(choice.preset);
        self.with_conn(move |conn| {
            conn.execute(
                "UPDATE sessions SET permission_preset = ?2, ask_before_changes = ?3 \
                     WHERE id = ?1 AND permission_preset IS NULL",
                params![id.to_string(), stored, choice.ask_before_changes],
            )
        })
        .await?;
        self.get_session(id)
            .await?
            .ok_or_else(|| StorageError::NotFound {
                entity: "session".to_string(),
                id: id.to_string(),
            })
    }

    async fn find_session_by_channel_origin(
        &self,
        integration: &str,
        account: &str,
        conversation: &str,
    ) -> Result<Option<Session>, StorageError> {
        let integration = integration.to_string();
        let account = account.to_string();
        let conversation = conversation.to_string();
        self.with_conn(move |conn| {
            conn.query_row(
                &format!(
                    "SELECT {SESSION_COLUMNS} FROM sessions
                     WHERE json_extract(metadata_json, '$.channel_origin.integration') = ?1
                       AND json_extract(metadata_json, '$.channel_origin.account') = ?2
                       AND json_extract(metadata_json, '$.channel_origin.conversation') = ?3
                     ORDER BY updated_at DESC
                     LIMIT 1"
                ),
                params![integration, account, conversation],
                row_to_session,
            )
            .optional()
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use crate::fixtures::new_session;
    use crate::model::{Message, NewMessage, NewThread, NewTopic, NewWorkspaceAttachment};
    use crate::store::{TopicStore, WorkspaceAttachmentStore};
    use swage_core::Role;

    use super::*;

    async fn make_storage_with_topic() -> (SqliteStorage, Uuid) {
        let storage = SqliteStorage::in_memory().unwrap();
        let topic = storage
            .create(NewTopic {
                name: "test".into(),
                slug: "test".into(),
            })
            .await
            .unwrap();
        (storage, topic.id)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn conversation_creation_rolls_back_when_the_root_thread_cannot_be_inserted() {
        let (storage, topic_id) = make_storage_with_topic().await;
        storage
            .with_conn(|conn| {
                conn.execute_batch(
                    "CREATE TRIGGER refuse_thread BEFORE INSERT ON threads
             BEGIN SELECT RAISE(ABORT, 'thread insert refused'); END;",
                )
            })
            .await
            .unwrap();

        assert!(
            storage
                .create_conversation_session(new_session(topic_id), Some("chosen".into()))
                .await
                .is_err()
        );
        assert!(storage.list_by_topic(topic_id).await.unwrap().is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn create_and_get_session() {
        let (storage, topic_id) = make_storage_with_topic().await;
        let session = storage.create_session(new_session(topic_id)).await.unwrap();

        assert_eq!(session.topic_id, topic_id);

        let fetched = storage.get_session(session.id).await.unwrap().unwrap();
        assert_eq!(fetched.id, session.id);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn list_sessions_ordered_by_updated_at_desc() {
        let (storage, topic_id) = make_storage_with_topic().await;

        let s1 = storage.create_session(new_session(topic_id)).await.unwrap();
        // Bump s1 so it has a later updated_at.
        storage.update_activity(s1.id).await.unwrap();
        let s2 = storage.create_session(new_session(topic_id)).await.unwrap();
        storage.update_activity(s2.id).await.unwrap();

        let sessions = storage.list_by_topic(topic_id).await.unwrap();
        assert_eq!(sessions.len(), 2);
        // Most-recently-updated appears first.
        assert!(sessions[0].updated_at >= sessions[1].updated_at);
    }

    async fn say(storage: &SqliteStorage, session_id: Uuid, role: Role, content: &str) -> Message {
        use crate::store::{MessageStore, ThreadStore};
        let thread = match ThreadStore::list_by_session(storage, session_id)
            .await
            .unwrap()
            .into_iter()
            .next()
        {
            Some(thread) => thread,
            None => ThreadStore::create(
                storage,
                NewThread {
                    session_id,
                    agent_id: "test-agent".to_string(),
                },
            )
            .await
            .unwrap(),
        };
        let position = storage
            .list_messages_by_thread(thread.id)
            .await
            .unwrap()
            .len() as i32;
        storage
            .create_message(NewMessage {
                origin: crate::model::MessageOrigin::User,
                agent_id: "test-agent".to_string(),
                ..crate::fixtures::new_message(thread.id, role, content, position)
            })
            .await
            .unwrap()
    }

    /// Move a message's timestamp so a test can stage inactivity without
    /// waiting for it.
    async fn backdate_message(
        storage: &SqliteStorage,
        message_id: Uuid,
        days: i64,
    ) -> DateTime<Utc> {
        let created_at = Utc::now() - chrono::Duration::days(days);
        let stamp = created_at.to_rfc3339();
        storage
            .with_conn(move |conn| {
                conn.execute(
                    "UPDATE messages SET created_at = ?1 WHERE id = ?2",
                    params![stamp, message_id.to_string()],
                )
            })
            .await
            .unwrap();
        created_at
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_session_records_what_opened_it() {
        let (storage, topic_id) = make_storage_with_topic().await;
        let schedule_id = Uuid::new_v4();
        let session = storage
            .create_session(NewSession {
                origin: SessionOrigin::ScheduleRun { schedule_id },
                ..new_session(topic_id)
            })
            .await
            .unwrap();

        let fetched = storage.get_session(session.id).await.unwrap().unwrap();
        assert_eq!(fetched.origin, SessionOrigin::ScheduleRun { schedule_id });
        assert_eq!(fetched.archived_at, None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_curator_session_records_the_conversation_it_curated_or_none() {
        let (storage, topic_id) = make_storage_with_topic().await;
        let attended = Uuid::new_v4();
        for origin in [
            SessionOrigin::MemoryCuration {
                attended_session_id: Some(attended),
            },
            SessionOrigin::MemoryCuration {
                attended_session_id: None,
            },
        ] {
            let session = storage
                .create_session(NewSession {
                    origin: origin.clone(),
                    ..new_session(topic_id)
                })
                .await
                .unwrap();
            let fetched = storage.get_session(session.id).await.unwrap().unwrap();
            assert_eq!(fetched.origin, origin);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_recent_list_reports_the_latest_recorded_turn_across_threads() {
        use crate::model::{NewTurn, TurnState};
        use crate::store::{ThreadStore, TurnStore};
        let (storage, topic_id) = make_storage_with_topic().await;
        let session = storage.create_session(new_session(topic_id)).await.unwrap();
        assert_eq!(
            storage
                .get_session_activity(session.id)
                .await
                .unwrap()
                .unwrap()
                .latest_turn,
            None
        );
        for state in [
            TurnState::Failed,
            TurnState::Interrupted,
            TurnState::Completed,
        ] {
            // Different threads, identical timestamps: insertion order breaks ties.
            let thread = ThreadStore::create(
                &storage,
                NewThread {
                    session_id: session.id,
                    agent_id: "test-agent".into(),
                },
            )
            .await
            .unwrap();
            let turn = storage
                .create_turn(NewTurn {
                    thread_id: thread.id,
                    agent_id: "test-agent".into(),
                    state: state.clone(),
                    user_input: None,
                    parent_turn_id: None,
                })
                .await
                .unwrap();
            storage
                .with_conn(move |conn| {
                    conn.execute(
                        "UPDATE turns SET created_at = '2026-10-01T00:00:00Z' WHERE id = ?1",
                        [turn.id.to_string()],
                    )
                })
                .await
                .unwrap();
            let activity = storage
                .list_recent_sessions(SessionListing::default())
                .await
                .unwrap()
                .remove(0);
            assert_eq!(activity.latest_turn.map(|turn| turn.state), Some(state));
        }
        let activity = storage
            .get_session_activity(session.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            activity.latest_turn.as_ref().map(|turn| turn.state.clone()),
            Some(TurnState::Completed)
        );
        assert!(
            activity.has_interrupted_turn,
            "history remains separate from the latest state"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_recent_list_orders_by_the_latest_user_or_assistant_message() {
        let (storage, topic_id) = make_storage_with_topic().await;
        let quiet = storage.create_session(new_session(topic_id)).await.unwrap();
        let spoken = storage.create_session(new_session(topic_id)).await.unwrap();
        let tooled = storage.create_session(new_session(topic_id)).await.unwrap();
        // The quiet session is newest by creation; the spoken one has a user
        // message; the tooled one only a tool message, which does not count.
        let said = say(&storage, spoken.id, Role::User, "hello").await;
        let said_at = backdate_message(&storage, said.id, 1).await;
        say(&storage, tooled.id, Role::Tool, "{}").await;

        let listing = storage
            .list_recent_sessions(SessionListing::default())
            .await
            .unwrap();
        let ids: Vec<Uuid> = listing.iter().map(|entry| entry.session.id).collect();

        assert_eq!(ids, vec![tooled.id, quiet.id, spoken.id]);
        let spoken_entry = &listing[2];
        assert_eq!(spoken_entry.last_activity, said_at);
        assert_eq!(spoken_entry.latest_message.as_deref(), Some("hello"));
        let tooled_entry = &listing[0];
        assert_eq!(tooled_entry.last_activity, tooled.created_at);
        assert_eq!(tooled_entry.latest_message, None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_turn_created_and_not_yet_begun_reads_as_in_flight() {
        use crate::model::{NewTurn, TurnState};
        use crate::store::{ThreadStore, TurnStore};

        let (storage, topic_id) = make_storage_with_topic().await;
        let session = storage.create_session(new_session(topic_id)).await.unwrap();
        let thread = ThreadStore::create(
            &storage,
            NewThread {
                session_id: session.id,
                agent_id: session.agent_id.clone(),
            },
        )
        .await
        .unwrap();
        let turn = storage
            .create_turn(NewTurn {
                thread_id: thread.id,
                agent_id: session.agent_id.clone(),
                state: TurnState::Pending,
                user_input: None,
                parent_turn_id: None,
            })
            .await
            .unwrap();

        let activity = storage
            .get_session_activity(session.id)
            .await
            .unwrap()
            .unwrap();
        assert!(activity.has_processing_turn);
        assert_eq!(
            activity.active_turn,
            Some(SessionTurnActivity {
                id: turn.id,
                state: TurnState::Pending,
            })
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn session_activity_reads_turn_facts_across_threads_without_mixing_sessions() {
        use crate::model::{NewTurn, TurnState};
        use crate::store::{ThreadStore, TurnStore};

        let (storage, topic_id) = make_storage_with_topic().await;
        let busy = storage.create_session(new_session(topic_id)).await.unwrap();
        let empty = storage.create_session(new_session(topic_id)).await.unwrap();
        let mut turns = Vec::new();
        for state in [
            TurnState::AwaitingApproval,
            TurnState::Interrupted,
            TurnState::Failed,
        ] {
            let thread = ThreadStore::create(
                &storage,
                NewThread {
                    session_id: busy.id,
                    agent_id: busy.agent_id.clone(),
                },
            )
            .await
            .unwrap();
            turns.push(
                storage
                    .create_turn(NewTurn {
                        thread_id: thread.id,
                        agent_id: busy.agent_id.clone(),
                        state,
                        user_input: None,
                        parent_turn_id: None,
                    })
                    .await
                    .unwrap(),
            );
        }
        let latest = turns.last().unwrap();
        let expected = Some(SessionTurnActivity {
            id: latest.id,
            state: TurnState::Failed,
        });
        let listed = storage
            .list_recent_sessions(SessionListing::default())
            .await
            .unwrap();
        let busy_row = listed.iter().find(|row| row.session.id == busy.id).unwrap();
        assert_eq!(busy_row.latest_turn, expected);
        assert!(busy_row.has_processing_turn);
        assert!(busy_row.has_interrupted_turn);
        let empty_row = listed
            .iter()
            .find(|row| row.session.id == empty.id)
            .unwrap();
        assert_eq!(empty_row.latest_turn, None);
        assert!(!empty_row.has_processing_turn);
        assert!(!empty_row.has_interrupted_turn);
        let fetched = storage
            .get_session_activity(busy.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(fetched.latest_turn, expected);
        assert!(fetched.has_processing_turn && fetched.has_interrupted_turn);

        // Equal creation times resolve to the turn recorded last.
        let last_id = latest.id;
        storage
            .with_conn(move |conn| {
                conn.execute(
                    "UPDATE turns SET created_at = '2026-01-01T00:00:00+00:00'",
                    [],
                )?;
                Ok(())
            })
            .await
            .unwrap();
        let tied = storage
            .get_session_activity(busy.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(tied.latest_turn.unwrap().id, last_id);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_recent_list_spans_every_scope_and_narrows_to_one() {
        let (storage, topic_id) = make_storage_with_topic().await;
        let general = storage.general_scope().await.unwrap();
        let in_topic = storage.create_session(new_session(topic_id)).await.unwrap();
        let in_general = storage
            .create_session(new_session(general.id))
            .await
            .unwrap();

        let everywhere = storage
            .list_recent_sessions(SessionListing::default())
            .await
            .unwrap();
        let mut ids: Vec<Uuid> = everywhere.iter().map(|entry| entry.session.id).collect();
        ids.sort();
        let mut expected = vec![in_topic.id, in_general.id];
        expected.sort();
        assert_eq!(ids, expected);

        let narrowed = storage
            .list_recent_sessions(SessionListing {
                topic_id: Some(topic_id),
                archived: false,
                include_archived: false,
            })
            .await
            .unwrap();
        assert_eq!(narrowed.len(), 1);
        assert_eq!(narrowed[0].session.id, in_topic.id);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_activity_listing_can_include_live_and_archived_sessions_together() {
        let (storage, topic_id) = make_storage_with_topic().await;
        let live = storage.create_session(new_session(topic_id)).await.unwrap();
        let archived = storage.create_session(new_session(topic_id)).await.unwrap();
        let archived_id = archived.id;
        storage
            .with_conn(move |conn| {
                conn.execute(
                    "UPDATE sessions SET archived_at = created_at WHERE id = ?1",
                    [archived_id.to_string()],
                )?;
                Ok(())
            })
            .await
            .unwrap();

        let listed = storage
            .list_recent_sessions(SessionListing {
                topic_id: Some(topic_id),
                include_archived: true,
                ..SessionListing::default()
            })
            .await
            .unwrap();
        let ids: std::collections::HashSet<Uuid> = listed
            .into_iter()
            .map(|activity| activity.session.id)
            .collect();
        assert_eq!(ids, std::collections::HashSet::from([live.id, archived_id]));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_archive_sweep_hides_inactive_sessions_and_spares_the_executing_and_the_recent() {
        let (storage, topic_id) = make_storage_with_topic().await;
        let stale = storage.create_session(new_session(topic_id)).await.unwrap();
        let executing = storage.create_session(new_session(topic_id)).await.unwrap();
        let fresh = storage.create_session(new_session(topic_id)).await.unwrap();
        let old = say(&storage, stale.id, Role::Assistant, "long ago").await;
        backdate_message(&storage, old.id, 10).await;
        let old_but_busy = say(&storage, executing.id, Role::Assistant, "long ago too").await;
        backdate_message(&storage, old_but_busy.id, 10).await;
        say(&storage, fresh.id, Role::User, "just now").await;

        let cutoff = Utc::now() - chrono::Duration::days(7);
        let archived = storage
            .archive_inactive_sessions(cutoff, &[executing.id])
            .await
            .unwrap();
        assert_eq!(archived, vec![stale.id]);

        let live: Vec<Uuid> = storage
            .list_recent_sessions(SessionListing::default())
            .await
            .unwrap()
            .into_iter()
            .map(|entry| entry.session.id)
            .collect();
        assert!(live.contains(&executing.id) && live.contains(&fresh.id));
        assert!(!live.contains(&stale.id));

        let hidden = storage
            .list_recent_sessions(SessionListing {
                topic_id: None,
                archived: true,
                include_archived: false,
            })
            .await
            .unwrap();
        assert_eq!(hidden.len(), 1);
        assert_eq!(hidden[0].session.id, stale.id);
        assert!(hidden[0].session.archived_at.is_some());

        // A second sweep finds nothing new; archiving is idempotent.
        assert!(
            storage
                .archive_inactive_sessions(cutoff, &[executing.id])
                .await
                .unwrap()
                .is_empty()
        );
        // Once nothing executes on it, the old session goes too.
        assert_eq!(
            storage
                .archive_inactive_sessions(cutoff, &[])
                .await
                .unwrap(),
            vec![executing.id]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_archived_session_returns_when_unarchived() {
        let (storage, topic_id) = make_storage_with_topic().await;
        let session = storage.create_session(new_session(topic_id)).await.unwrap();
        let old = say(&storage, session.id, Role::User, "long ago").await;
        backdate_message(&storage, old.id, 30).await;
        storage
            .archive_inactive_sessions(Utc::now() - chrono::Duration::days(7), &[])
            .await
            .unwrap();
        assert!(
            storage
                .get_session(session.id)
                .await
                .unwrap()
                .unwrap()
                .archived_at
                .is_some()
        );

        assert!(storage.unarchive_session(session.id).await.unwrap());
        assert!(!storage.unarchive_session(session.id).await.unwrap());
        let fetched = storage
            .get_session_activity(session.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(fetched.session.archived_at, None);
        assert_eq!(fetched.latest_message.as_deref(), Some("long ago"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn delete_session_returns_true_then_false() {
        let (storage, topic_id) = make_storage_with_topic().await;
        let session = storage.create_session(new_session(topic_id)).await.unwrap();

        assert!(storage.delete_session(session.id).await.unwrap());
        assert!(!storage.delete_session(session.id).await.unwrap());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn create_session_stores_agent_id() {
        let (storage, topic_id) = make_storage_with_topic().await;
        let session = storage
            .create_session(NewSession {
                agent_id: "my-agent".to_string(),
                ..new_session(topic_id)
            })
            .await
            .unwrap();

        assert_eq!(session.agent_id, "my-agent");

        let fetched = storage.get_session(session.id).await.unwrap().unwrap();
        assert_eq!(fetched.agent_id, "my-agent");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn create_session_round_trips_metadata() {
        let (storage, topic_id) = make_storage_with_topic().await;
        let metadata = serde_json::json!({
            "host": "embedder",
            "labels": ["demo", "cli"]
        });

        let session = storage
            .create_session(NewSession {
                agent_id: "my-agent".to_string(),
                metadata: Some(metadata.clone()),
                ..new_session(topic_id)
            })
            .await
            .unwrap();

        assert_eq!(session.metadata, Some(metadata.clone()));

        let fetched = storage.get_session(session.id).await.unwrap().unwrap();
        assert_eq!(fetched.metadata, Some(metadata));
    }

    /// A first preset is written only where the session has none, so a
    /// switch made meanwhile is never overwritten by a stale default.
    #[tokio::test(flavor = "multi_thread")]
    async fn initialising_a_preset_keeps_one_already_set() {
        let (storage, topic_id) = make_storage_with_topic().await;
        let session = storage.create_session(new_session(topic_id)).await.unwrap();
        let scope_default = PermissionChoice {
            preset: PermissionPreset::Workspace,
            ask_before_changes: true,
        };
        let first = storage
            .initialise_session_permission_preset(session.id, scope_default)
            .await
            .unwrap();
        assert_eq!(first.permission_choice(), Some(scope_default));
        let switched = PermissionChoice::from(PermissionPreset::Unrestricted);
        storage
            .set_session_permission_preset(session.id, switched)
            .await
            .unwrap();
        let again = storage
            .initialise_session_permission_preset(session.id, scope_default)
            .await
            .unwrap();
        assert_eq!(again.permission_choice(), Some(switched));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn session_writes_keep_typed_effort_and_mask_opaque_metadata() {
        use crate::store::SecretStore;
        use serde_json::json;

        let (storage, topic_id) = make_storage_with_topic().await;
        let whole_record = json!({"effort": "medium", "opaque": "whole-record-canary"});
        storage.registered_secret_values().replace(vec![
            whole_record.to_string(),
            "medium".into(),
            "effort".into(),
            "low".into(),
        ]);

        let created = storage
            .create_session(NewSession {
                metadata: Some(json!({
                    "effort": "medium",
                    "opaque": {"effort": "medium", "value": "before medium after"}
                })),
                ..new_session(topic_id)
            })
            .await
            .unwrap();
        let expected = json!({
            "effort": "medium",
            "opaque": {"[REDACTED_SECRET]": "[REDACTED_SECRET]", "value": "before [REDACTED_SECRET] after"}
        });
        assert_eq!(created.metadata, Some(expected.clone()));
        assert_eq!(
            storage
                .get_session(created.id)
                .await
                .unwrap()
                .unwrap()
                .metadata,
            Some(expected)
        );

        let replaced = storage
            .set_session_metadata(created.id, Some(whole_record))
            .await
            .unwrap();
        assert_eq!(replaced.metadata, Some(json!({"effort": "medium"})));
        let updated = storage
            .set_session_metadata_key(created.id, "effort", json!("low"))
            .await
            .unwrap();
        assert_eq!(updated.metadata, Some(json!({"effort": "low"})));
    }

    /// Clearing one metadata key leaves every other as the row holds it,
    /// and clearing a key the metadata lacks, or metadata the session never
    /// had, leaves the row as it was.
    #[tokio::test(flavor = "multi_thread")]
    async fn clearing_a_metadata_key_leaves_the_others() {
        use serde_json::json;

        let (storage, topic_id) = make_storage_with_topic().await;
        let created = storage
            .create_session(NewSession {
                metadata: Some(json!({"effort": "high", "kept": 1})),
                ..new_session(topic_id)
            })
            .await
            .unwrap();
        let cleared = storage
            .clear_session_metadata_key(created.id, "effort")
            .await
            .unwrap();
        assert_eq!(cleared.metadata, Some(json!({"kept": 1})));
        let again = storage
            .clear_session_metadata_key(created.id, "effort")
            .await
            .unwrap();
        assert_eq!(again.metadata, Some(json!({"kept": 1})));

        let bare = storage.create_session(new_session(topic_id)).await.unwrap();
        let bare = storage
            .clear_session_metadata_key(bare.id, "effort")
            .await
            .unwrap();
        assert_eq!(bare.metadata, None);
        assert!(
            storage
                .clear_session_metadata_key(Uuid::new_v4(), "effort")
                .await
                .is_err()
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn session_masking_preserves_dispatch_bounds_beside_opaque_content() {
        use crate::store::SecretStore;
        use serde_json::json;

        let (storage, topic_id) = make_storage_with_topic().await;
        let bounds = crate::SessionDispatchBounds {
            agent_ids: vec!["parent".into(), "child".into()],
            task_definition_ids: vec!["review".into()],
            task_definition_id: Some("work".into()),
            tools: Some(Vec::new()),
        };
        storage.registered_secret_values().replace(vec![
            "agent_ids".into(),
            "parent".into(),
            "review".into(),
            "work".into(),
        ]);
        let session = storage
            .create_session_with_dispatch_bounds(
                NewSession {
                    metadata: Some(json!({"agent_ids": ["parent"], "detail": "please review"})),
                    ..new_session(topic_id)
                },
                bounds.clone(),
            )
            .await
            .unwrap();
        assert_eq!(session.dispatch_bounds, bounds);
        assert_eq!(
            session.metadata,
            Some(json!({
                "[REDACTED_SECRET]": ["[REDACTED_SECRET]"],
                "detail": "please [REDACTED_SECRET]"
            }))
        );

        let updated = storage
            .set_session_metadata(session.id, Some(json!({"detail": "next work"})))
            .await
            .unwrap();
        assert_eq!(updated.dispatch_bounds, bounds);
        assert_eq!(
            updated.metadata,
            Some(json!({"detail": "next [REDACTED_SECRET]"}))
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn delegated_selection_keeps_runtime_settings_and_masks_its_content() {
        use crate::store::SecretStore;
        use serde_json::json;
        use swage_core::{EffortCapability, EffortControl, ResolvedEffort};

        let (storage, topic_id) = make_storage_with_topic().await;
        storage.registered_secret_values().replace(vec![
            "medium".into(),
            "levels".into(),
            "model".into(),
            "1200".into(),
        ]);
        let session = storage
            .create_session_with_runtime(
                NewSession {
                    metadata: Some(json!({"opaque": {"model": "medium"}})),
                    ..new_session(topic_id)
                },
                SessionRuntime {
                    delegated_selection: Some(DelegatedSelection {
                        provider_scope: None,
                        model_source: None,
                        model_key: "model".into(),
                        model_id: "fixture".into(),
                        model: Some(Box::new(swage_config::ModelEndpointConfig {
                            model_id: "fixture".into(),
                            default_effort: Some(Effort::Medium),
                            capabilities: swage_config::ModelCapabilitiesConfig {
                                effort: Some(EffortCapability::Levels {
                                    levels: vec![Effort::Medium],
                                    can_disable: false,
                                }),
                                ..Default::default()
                            },
                            ..Default::default()
                        })),
                        preset: Some(swage_config::GenerationPresetConfig {
                            max_tokens: Some(1200),
                            temperature: None,
                            stop_sequences: vec!["stop medium".into()],
                            metadata: Some(json!({"model": "medium", "tokens": 1200})),
                        }),
                        effort: Some(ResolvedEffort {
                            requested: Effort::Medium,
                            control: EffortControl::Level {
                                level: Effort::Medium,
                            },
                            clamped_to: None,
                            note: Some("note about medium".into()),
                            parameters: None,
                        }),
                        prompt: None,
                    }),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(
            session.metadata,
            Some(json!({"opaque": {"[REDACTED_SECRET]": "[REDACTED_SECRET]"}}))
        );
        let selection = session.delegated_selection.as_ref().unwrap();
        assert_eq!(selection.model_key, "model");
        let model = selection.model.as_ref().unwrap();
        assert_eq!(model.default_effort, Some(Effort::Medium));
        assert_eq!(
            model.capabilities.effort,
            Some(EffortCapability::Levels {
                levels: vec![Effort::Medium],
                can_disable: false,
            })
        );
        let effort = selection.effort.as_ref().unwrap();
        assert_eq!(
            effort.control,
            EffortControl::Level {
                level: Effort::Medium
            }
        );
        assert_eq!(effort.note.as_deref(), Some("note about [REDACTED_SECRET]"));
        let preset = selection.preset.as_ref().unwrap();
        assert_eq!(preset.max_tokens, Some(1200));
        assert_eq!(preset.stop_sequences, ["stop [REDACTED_SECRET]"]);
        assert_eq!(
            preset.metadata,
            Some(json!({
                "[REDACTED_SECRET]": "[REDACTED_SECRET]", "tokens": "[REDACTED_SECRET]"
            }))
        );

        let updated = storage
            .set_session_metadata(session.id, None)
            .await
            .unwrap();
        assert_eq!(updated.delegated_selection, session.delegated_selection);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn session_active_workspace_round_trips_and_updates() {
        let (storage, topic_id) = make_storage_with_topic().await;
        let workspace = storage
            .create_workspace_attachment(NewWorkspaceAttachment {
                topic_id,
                label: "repo".to_string(),
                path: "/tmp/swage-test-repo".to_string(),
                permissions: vec!["read".to_string(), "write".to_string()],
                is_trusted: true,
            })
            .await
            .unwrap();
        let session = storage
            .create_session(NewSession {
                agent_id: "my-agent".to_string(),
                active_workspace_attachment_id: Some(workspace.id),
                ..new_session(topic_id)
            })
            .await
            .unwrap();

        let fetched = storage.get_session(session.id).await.unwrap().unwrap();
        assert_eq!(fetched.active_workspace_attachment_id, Some(workspace.id));

        let updated = storage
            .set_session_active_workspace(session.id, None)
            .await
            .unwrap();
        assert_eq!(updated.active_workspace_attachment_id, None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn list_by_agent_id_filters_and_orders() {
        let (storage, topic_id) = make_storage_with_topic().await;

        // Create sessions for two different agents.
        let s1 = storage
            .create_session(NewSession {
                agent_id: "alpha".to_string(),
                ..new_session(topic_id)
            })
            .await
            .unwrap();
        let _s2 = storage
            .create_session(NewSession {
                agent_id: "beta".to_string(),
                ..new_session(topic_id)
            })
            .await
            .unwrap();
        let s3 = storage
            .create_session(NewSession {
                agent_id: "alpha".to_string(),
                ..new_session(topic_id)
            })
            .await
            .unwrap();

        // Bump s1 so it's more recently updated than s3.
        storage.update_activity(s1.id).await.unwrap();

        let alpha_sessions = storage.list_sessions_by_agent_id("alpha").await.unwrap();
        assert_eq!(
            alpha_sessions.len(),
            2,
            "should only return alpha's sessions"
        );
        // Most recently updated first.
        assert_eq!(alpha_sessions[0].id, s1.id);
        assert_eq!(alpha_sessions[1].id, s3.id);

        let beta_sessions = storage.list_sessions_by_agent_id("beta").await.unwrap();
        assert_eq!(beta_sessions.len(), 1);

        let none = storage.list_sessions_by_agent_id("gamma").await.unwrap();
        assert!(none.is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn cascade_delete_removes_sessions() {
        // Deleting a session should also remove its turns via ON DELETE CASCADE.
        let (storage, topic_id) = make_storage_with_topic().await;
        let session = storage.create_session(new_session(topic_id)).await.unwrap();
        storage.delete_session(session.id).await.unwrap();

        assert!(storage.get_session(session.id).await.unwrap().is_none());
    }

    /// The work a session set going is followed down through delegation,
    /// memory passes and workflow runs, the runs composed from them
    /// included, and stops at what other sessions set going.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_session_is_listed_with_every_session_its_work_set_going() {
        use crate::store::WorkflowStore;

        let (storage, topic_id) = make_storage_with_topic().await;
        let open = |origin: SessionOrigin| {
            let storage = &storage;
            async move {
                storage
                    .create_session(NewSession {
                        origin,
                        ..new_session(topic_id)
                    })
                    .await
                    .unwrap()
                    .id
            }
        };
        let conversation = open(SessionOrigin::Direct).await;
        let delegated = open(SessionOrigin::Delegation {
            parent_session_id: conversation,
        })
        .await;
        let delegated_again = open(SessionOrigin::Delegation {
            parent_session_id: delegated,
        })
        .await;
        let memory_pass = open(SessionOrigin::MemoryCuration {
            attended_session_id: Some(conversation),
        })
        .await;
        let run = storage
            .create_workflow_run(crate::model::NewWorkflowRun {
                dispatching_session_id: Some(delegated),
                ..crate::fixtures::new_workflow_run(topic_id)
            })
            .await
            .unwrap()
            .id;
        let composed = storage
            .create_workflow_run(crate::model::NewWorkflowRun {
                parent_run_id: Some(run),
                parent_seq: Some(1),
                ..crate::fixtures::new_workflow_run(topic_id)
            })
            .await
            .unwrap()
            .id;
        let worker = open(SessionOrigin::WorkflowWorker { run_id: run }).await;
        let composed_worker = open(SessionOrigin::WorkflowWorker { run_id: composed }).await;
        // Someone else's work, and a run nobody's session dispatched.
        let stranger = open(SessionOrigin::Direct).await;
        let strangers_child = open(SessionOrigin::Delegation {
            parent_session_id: stranger,
        })
        .await;
        let operator_run = storage
            .create_workflow_run(crate::fixtures::new_workflow_run(topic_id))
            .await
            .unwrap()
            .id;
        let operator_worker = open(SessionOrigin::WorkflowWorker {
            run_id: operator_run,
        })
        .await;

        let ids = |sessions: Vec<Session>| -> Vec<Uuid> {
            sessions.into_iter().map(|session| session.id).collect()
        };
        let below = ids(storage
            .list_sessions_set_going_by(conversation)
            .await
            .unwrap());
        assert_eq!(below[0], conversation, "the session itself comes first");
        let mut rest = below[1..].to_vec();
        rest.sort();
        let mut expected = vec![
            delegated,
            delegated_again,
            memory_pass,
            worker,
            composed_worker,
        ];
        expected.sort();
        assert_eq!(rest, expected);
        for other in [stranger, strangers_child, operator_worker] {
            assert!(!below.contains(&other));
        }

        // Part of the way down, only what lies below is listed.
        let mut below_delegated = ids(storage.list_sessions_set_going_by(delegated).await.unwrap());
        assert_eq!(below_delegated.remove(0), delegated);
        below_delegated.sort();
        let mut expected = vec![delegated_again, worker, composed_worker];
        expected.sort();
        assert_eq!(below_delegated, expected);

        assert!(
            storage
                .list_sessions_set_going_by(Uuid::new_v4())
                .await
                .unwrap()
                .is_empty(),
            "a session that is not stored has nothing listed"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn list_sessions_set_going_by_follows_fresh_schedules_and_survives_deleted_delegation() {
        use crate::model::{NewAuditEvent, NewSession, SessionOrigin};
        use crate::store::{AuditStore, WorkflowStore};

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("store.db");
        let storage = SqliteStorage::open(&path).unwrap();
        let topic_id = storage.general_scope().await.unwrap().id;

        let conversation = storage
            .create_session(NewSession {
                origin: SessionOrigin::Direct,
                ..crate::fixtures::new_session(topic_id)
            })
            .await
            .unwrap()
            .id;
        let delegated = storage
            .create_session(NewSession {
                origin: SessionOrigin::Delegation {
                    parent_session_id: conversation,
                },
                metadata: Some(serde_json::json!({
                    "started_in": { "sessions": [conversation] }
                })),
                ..crate::fixtures::new_session(topic_id)
            })
            .await
            .unwrap()
            .id;
        let grandchild = storage
            .create_session(NewSession {
                origin: SessionOrigin::Delegation {
                    parent_session_id: delegated,
                },
                metadata: Some(serde_json::json!({
                    "started_in": { "sessions": [delegated, conversation] }
                })),
                ..crate::fixtures::new_session(topic_id)
            })
            .await
            .unwrap()
            .id;
        // Workflow run dispatched by `delegated`, whose work_behind survives its deletion.
        let run = storage
            .create_workflow_run(crate::model::NewWorkflowRun {
                dispatching_session_id: Some(delegated),
                ..crate::fixtures::new_workflow_run(topic_id)
            })
            .await
            .unwrap()
            .id;
        storage
            .create_audit_event(NewAuditEvent {
                id: Uuid::new_v4().to_string(),
                session_id: None,
                entity_kind: "workflow_run".into(),
                entity_id: run.to_string(),
                event_kind: "work_behind".into(),
                summary: "work behind workflow run".into(),
                metadata: serde_json::json!({
                    "sessions": [delegated, conversation],
                    "runs": [],
                    "whole": true,
                }),
            })
            .await
            .unwrap();
        let worker = storage
            .create_session(NewSession {
                origin: SessionOrigin::WorkflowWorker { run_id: run },
                ..crate::fixtures::new_session(topic_id)
            })
            .await
            .unwrap()
            .id;

        // Fresh session opened by a schedule that `conversation` created or ran.
        let schedule_id = Uuid::new_v4();
        let fresh_schedule_session = storage
            .create_session(NewSession {
                origin: SessionOrigin::ScheduleRun { schedule_id },
                ..crate::fixtures::new_session(topic_id)
            })
            .await
            .unwrap()
            .id;
        storage
            .create_audit_event(NewAuditEvent {
                id: Uuid::new_v4().to_string(),
                session_id: Some(fresh_schedule_session),
                entity_kind: "session".into(),
                entity_id: fresh_schedule_session.to_string(),
                event_kind: "work_behind".into(),
                summary: "work behind fresh schedule session".into(),
                metadata: serde_json::json!({
                    "sessions": [conversation],
                    "runs": [],
                    "whole": true,
                }),
            })
            .await
            .unwrap();

        // A direct conversation an agent opened for the person is not swept in.
        let opened_direct = storage
            .create_session(NewSession {
                origin: SessionOrigin::Direct,
                metadata: Some(serde_json::json!({
                    "opened_in_work": { "sessions": [conversation] }
                })),
                ..crate::fixtures::new_session(topic_id)
            })
            .await
            .unwrap()
            .id;

        // Delete the middle delegated session.
        assert!(storage.delete_session(delegated).await.unwrap());

        let listed: Vec<Uuid> = storage
            .list_sessions_set_going_by(conversation)
            .await
            .unwrap()
            .into_iter()
            .map(|session| session.id)
            .collect();

        drop(storage);
        let reopened = SqliteStorage::open(&path).unwrap();
        let after_restart: Vec<_> = reopened
            .list_sessions_set_going_by(conversation)
            .await
            .unwrap()
            .into_iter()
            .map(|session| session.id)
            .collect();
        assert_eq!(listed, after_restart);
        assert_eq!(listed[0], conversation);
        assert!(
            listed.contains(&grandchild),
            "grandchild survives parent deletion: {listed:?}"
        );
        assert!(
            listed.contains(&worker),
            "worker of deleted delegate's run survives: {listed:?}"
        );
        assert!(
            listed.contains(&fresh_schedule_session),
            "fresh schedule session is listed: {listed:?}"
        );
        assert!(
            !listed.contains(&delegated),
            "deleted session is not listed"
        );
        assert!(
            !listed.contains(&opened_direct),
            "direct conversation opened for the person is not listed"
        );
    }
}
