pub mod agent_definition;
pub mod agent_message;
pub mod approval;
pub mod attachment;
pub mod audit;
mod audit_payloads;
mod carry;
pub mod channel_link;
pub mod channel_queue;
pub mod citation;
pub mod context_snapshot;
pub mod curation_assertion;
pub mod delivery;
pub mod device;
pub mod material;
pub mod message;
pub mod observation;
pub mod orientation_card;
pub mod plugin;
mod prepared;
pub mod provider_round;
mod record_content;
mod record_masking;
mod release_steps;
pub mod schedule;
mod schema;
pub mod secret;
pub mod session;
pub(super) mod session_question;
pub mod session_variable;
pub mod skill_activation;
pub mod skill_switch;
mod standing;
pub mod surface;
pub mod surface_annotation;
pub mod task_definition;
pub mod thread;
pub mod tool_call;
pub mod topic;
pub mod turn;
pub mod turn_graph;
mod turn_opening;
pub mod turn_queue;
pub mod workflow;
pub mod workspace_attachment;

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use parking_lot::Mutex;
use rusqlite::{Connection, ErrorCode};
use swage_core::StorageError;

pub use prepared::{CommittedStore, PreparedStore};
pub use release_steps::{DataRoot, SkillBundleDigests};
use schema::ensure_schema;
pub use schema::schema_fingerprint;
use standing::Standing;

/// Search words independently, keeping punctuation and operators out of
/// FTS5's query grammar. A NUL would end the query before its closing quote.
fn quoted_search_terms(query: &str) -> Vec<String> {
    query
        .split_whitespace()
        .map(|term| format!("\"{}\"", term.replace('\0', " ").replace('"', "\"\"")))
        .collect()
}

/// SQLite-backed storage with WAL mode and async-safe connection access.
pub struct SqliteStorage {
    conn: Mutex<Connection>,
    /// Wakes tasks waiting for `conn` without reserving a FIFO slot for an
    /// unpolled future.
    conn_available: tokio::sync::Notify,
    /// Every registered secret value, masked out of each conversation record
    /// this store writes. The secret store keeps it current.
    secret_values: swage_core::RegisteredSecretValues,
    /// Set only while `store_snapshot` holds `conn` after pre-masking the
    /// snapshot outside the connection lock with the current secret set.
    skip_context_snapshot_trigger: Arc<AtomicBool>,
}

/// Drops the SQLite connection lock before waking waiting tasks, even on panic.
struct ConnGuard<'a> {
    conn: Option<parking_lot::MutexGuard<'a, Connection>>,
    available: &'a tokio::sync::Notify,
}

impl Drop for ConnGuard<'_> {
    fn drop(&mut self) {
        drop(self.conn.take());
        self.available.notify_waiters();
    }
}

/// Create `path` readable and writable by the account alone, when it does
/// not exist yet; an existing file keeps its permissions.
#[cfg(unix)]
fn create_private_file(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
    {
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error),
    }
}

#[cfg(not(unix))]
fn create_private_file(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

impl SqliteStorage {
    /// Open a file-backed database that stands on its own, with no data
    /// root about it: build the schema into a new one, carry forward one
    /// with the schema of a release this build carries from, and refuse any
    /// other whose schema is not this build's, before a byte of it is
    /// written. A store whose carrying asks something of its data root is
    /// refused, and left as it was, with the question it could not answer.
    /// A database this creates is readable by the account alone; SQLite
    /// gives its journal files the database's permissions.
    ///
    /// The caller holds the store's data root: no other process opens or
    /// carries the store while this runs.
    pub fn open(path: &Path) -> Result<Self, StorageError> {
        Self::open_in_data_root(path, &release_steps::NoDataRoot)
    }

    /// Open a store using the data root as its previous release left it.
    pub fn open_in_data_root(path: &Path, data_root: &dyn DataRoot) -> Result<Self, StorageError> {
        Self::open_among(path, release_steps::CARRIED, data_root)
    }

    fn open_among(
        path: &Path,
        carried: &'static [release_steps::Release],
        data_root: &dyn DataRoot,
    ) -> Result<Self, StorageError> {
        PreparedStore::among(path, carried, data_root, |_| {})?
            .commit()?
            .open()
    }

    /// Bring the store at `path` to this build's form without opening it for
    /// use: carry it forward where its schema is a carried release's, and
    /// return the release that introduced that schema. A new store gets
    /// this build's schema. An unrecognised schema is refused
    /// with no byte written, as [`Self::open`] refuses it. The caller holds
    /// the store's data root, as for [`Self::open`], and `data_root` answers
    /// what carrying asks of it, as for [`Self::open_in_data_root`].
    pub fn carry_forward(
        path: &Path,
        data_root: &dyn DataRoot,
    ) -> Result<Option<&'static str>, StorageError> {
        Ok(Self::prepare_in_data_root(path, data_root, |_| {})?
            .commit()?
            .carried_from())
    }

    /// Classify the store at `path` by schema without writing to the database.
    /// A carryable schema returns the release that introduced it. An empty
    /// or current store returns `None`. Reading recovery state can use a
    /// temporary copy beside the database. Carrying can still fail if the
    /// store or its configuration cannot supply what a step needs.
    pub fn check_known(path: &Path) -> Result<Option<&'static str>, StorageError> {
        Ok(match standing::read(path, release_steps::CARRIED)? {
            Standing::ReleaseSchema(release) => Some(release_steps::CARRIED[release].version),
            Standing::Empty | Standing::Current => None,
        })
    }

    /// Whether a carry of the store at `path` may be under way: a file is
    /// beside it under a name a carry gives the files it builds. One a carry
    /// cut off left reads the same until the store is next opened.
    pub fn carry_in_progress(path: &Path) -> bool {
        carry::in_progress(path)
    }

    /// The releases whose stores [`Self::open`] carries forward, oldest
    /// first: each carried release, followed by those that shipped its
    /// schema unchanged.
    pub fn carried_releases() -> impl Iterator<Item = &'static str> {
        release_steps::CARRIED.iter().flat_map(|release| {
            std::iter::once(release.version).chain(
                release_steps::SCHEMA_UNCHANGED
                    .iter()
                    .filter(move |unchanged| unchanged.schema_of == release.version)
                    .map(|unchanged| unchanged.version),
            )
        })
    }

    /// Open an in-memory database. Primarily used in tests.
    pub fn in_memory() -> Result<Self, StorageError> {
        let conn = Connection::open_in_memory()
            .map_err(|e| StorageError::ConnectionFailed(e.to_string()))?;
        Self::configure_and_open(conn)
    }

    /// Configure connection pragmas, build or check the schema, and wrap in Self.
    fn configure_and_open(conn: Connection) -> Result<Self, StorageError> {
        // WAL mode: concurrent reads with a single writer, better crash safety.
        conn.execute_batch("PRAGMA journal_mode=WAL;")
            .map_err(|e| StorageError::ConnectionFailed(e.to_string()))?;

        // Enforce foreign key constraints (SQLite disables them by default).
        conn.execute_batch("PRAGMA foreign_keys=ON;")
            .map_err(|e| StorageError::ConnectionFailed(e.to_string()))?;

        // Avoid immediate "database is locked" errors on busy writes.
        conn.busy_timeout(std::time::Duration::from_secs(5))
            .map_err(|e| StorageError::ConnectionFailed(e.to_string()))?;

        ensure_schema(&conn)?;
        // The reverse links live only on this connection. Triggers keep
        // them in step with writes without changing the stored schema.
        conn.execute_batch(include_str!("session_call_links.sql"))
            .map_err(map_rusqlite_error)?;
        let secret_values = swage_core::RegisteredSecretValues::default();
        let skip_context_snapshot_trigger = Arc::new(AtomicBool::new(false));
        record_masking::install(&conn, &secret_values, &skip_context_snapshot_trigger)
            .map_err(|e| StorageError::ConnectionFailed(e.to_string()))?;

        Ok(Self {
            conn: Mutex::new(conn),
            conn_available: tokio::sync::Notify::new(),
            secret_values,
            skip_context_snapshot_trigger,
        })
    }

    /// The registered values this store masks out of what it records.
    pub(crate) fn mask(&self, text: &mut String) {
        self.secret_values.mask(text);
    }

    /// [`Self::mask`] over an optional text.
    pub(crate) fn mask_option(&self, text: &mut Option<String>) {
        self.secret_values.mask_option(text);
    }

    /// [`Self::mask`] over the strings of a JSON document, keys included.
    pub(crate) fn mask_json(&self, value: &mut serde_json::Value) {
        swage_core::secret_masking::mask_json_strings(value, &self.secret_values.current());
    }

    /// Acquire the connection lock and run a blocking closure.
    ///
    /// `block_in_place` moves the current task to a blocking thread for the
    /// duration of the closure, preventing the async executor from stalling
    /// while SQLite holds a lock.
    ///
    /// Uses `try_lock` with a broadcast `Notify` rather than a FIFO async
    /// mutex so a future polled once and then left unpolled (for example on an
    /// unselected `tokio::select!` branch) never holds a permit and stalls
    /// other store operations, while contended polls still yield cleanly.
    pub fn with_conn<F, T>(
        &self,
        f: F,
    ) -> impl std::future::Future<Output = Result<T, StorageError>>
    where
        F: FnOnce(&Connection) -> Result<T, rusqlite::Error>,
    {
        let mut f = Some(f);
        async move {
            tokio::task::coop::consume_budget().await;
            loop {
                let notified = self.conn_available.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if let Some(guard) = self.conn.try_lock() {
                    let release = ConnGuard {
                        conn: Some(guard),
                        available: &self.conn_available,
                    };
                    let conn = release.conn.as_ref().expect("guard holds connection");
                    let f = f.take().expect("with_conn polled after completion");
                    return tokio::task::block_in_place(|| f(conn)).map_err(map_rusqlite_error);
                }
                notified.await;
            }
        }
    }
}

/// The JSON in a column that may be NULL.
fn optional_json(
    row: &rusqlite::Row<'_>,
    column: usize,
) -> rusqlite::Result<Option<serde_json::Value>> {
    row.get::<_, Option<String>>(column)?
        .map(|text| serde_json::from_str(&text))
        .transpose()
        .map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                column,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })
}

/// A value as [`optional_json`] reads it back.
fn json_text(value: Option<&serde_json::Value>) -> Option<String> {
    value.map(serde_json::Value::to_string)
}

fn map_rusqlite_error(error: rusqlite::Error) -> StorageError {
    match error {
        rusqlite::Error::SqliteFailure(inner, message)
            if matches!(inner.code, ErrorCode::ConstraintViolation) =>
        {
            StorageError::ConstraintViolation(message.unwrap_or_else(|| inner.to_string()))
        }
        other => StorageError::QueryFailed(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A task can begin one operation on the store and, before that one has
    /// had its turn, wait for another. Neither holds the other up, nor anyone
    /// else.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_operation_left_waiting_does_not_hold_up_the_next() {
        let storage = std::sync::Arc::new(SqliteStorage::in_memory().unwrap());
        let (is_held, held) = tokio::sync::oneshot::channel();
        let busy = tokio::spawn({
            let storage = std::sync::Arc::clone(&storage);
            async move {
                storage
                    .with_conn(move |_| {
                        let _ = is_held.send(());
                        std::thread::sleep(std::time::Duration::from_millis(200));
                        Ok(())
                    })
                    .await
            }
        });
        held.await.unwrap();

        let mut begun = std::pin::pin!(storage.with_conn(|_| Ok(())));
        std::future::poll_fn(|cx| {
            let _ = begun.as_mut().poll(cx);
            std::task::Poll::Ready(())
        })
        .await;
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            storage.with_conn(|_| Ok(())),
        )
        .await
        .expect("the store is free once the work that held it is done")
        .unwrap();
        busy.await.unwrap().unwrap();
    }

    /// Every value scanned for in a test: a registered value must rest in
    /// no column of any row, whichever writer recorded it.
    async fn rows_holding(storage: &SqliteStorage, needle: &str) -> Vec<String> {
        let needle = needle.to_owned();
        storage
            .with_conn(move |conn| {
                let mut tables = conn.prepare(
                    "SELECT name FROM sqlite_schema WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
                )?;
                let tables: Vec<String> = tables
                    .query_map([], |row| row.get(0))?
                    .collect::<Result<_, _>>()?;
                let mut found = Vec::new();
                for table in tables {
                    let mut columns = conn.prepare(&format!("SELECT name FROM pragma_table_info('{table}')"))?;
                    let columns: Vec<String> = columns
                        .query_map([], |row| row.get(0))?
                        .collect::<Result<_, _>>()?;
                    for column in columns {
                        let count: i64 = conn.query_row(
                            &format!("SELECT COUNT(*) FROM \"{table}\" WHERE instr(CAST(\"{column}\" AS TEXT), ?1) > 0"),
                            [&needle],
                            |row| row.get(0),
                        )?;
                        if count > 0 {
                            found.push(format!("{table}.{column}"));
                        }
                    }
                }
                Ok(found)
            })
            .await
            .unwrap()
    }

    /// The store's own keys are never rewritten: a short registered value
    /// that happens to occur inside a generated key leaves the key, and every
    /// reference to it, as it was, and the store reports it as a key. Text
    /// anyone wrote is masked whatever its fields are called, so a value
    /// under an `id`-named field of a record, or inside an object under one,
    /// is masked like any other.
    #[tokio::test(flavor = "multi_thread")]
    async fn keys_stay_whole_and_key_named_fields_of_a_record_are_masked() {
        use crate::store::SecretStore;

        let storage = SqliteStorage::in_memory().unwrap();
        storage
            .registered_secret_values()
            .replace(vec!["4821".into()]);
        let (id, description) = storage
            .with_conn(|conn| {
                conn.execute(
                    r#"INSERT INTO topics (id, name, description, slug, created_at, updated_at)
                     VALUES ('0f4821aa', 'pin topic',
                             '{"secret_id":"4821","session":{"id":"s-4821"},"note":"ok"}',
                             'pin', 'now', 'now')"#,
                    [],
                )?;
                conn.query_row(
                    "SELECT id, description FROM topics WHERE slug = 'pin'",
                    [],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
                )
            })
            .await
            .unwrap();
        assert_eq!(id, "0f4821aa");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&description).unwrap(),
            serde_json::json!({
                "secret_id": "[REDACTED_SECRET]",
                "session": { "id": "s-[REDACTED_SECRET]" },
                "note": "ok",
            })
        );
        let keys = storage
            .stored_keys_among(vec!["0f4821aa".into(), "s-4821".into()])
            .await
            .unwrap();
        assert_eq!(
            keys,
            std::collections::HashSet::from(["0f4821aa".to_string()])
        );
    }

    /// A record that is a JSON column stays readable when a registered value
    /// is the whole of it, or a number in it, or a description that looks
    /// like a document: the audit trail still lists its events.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_masked_json_record_is_still_read_back() {
        use crate::model::NewAuditEvent;
        use crate::store::{AuditStore, SecretStore};

        let storage = SqliteStorage::in_memory().unwrap();
        let metadata = serde_json::json!({ "reference": "secret://managed/a", "kind": "created" });
        storage
            .registered_secret_values()
            .replace(vec![metadata.to_string(), "73918264".into()]);
        for (entity_id, metadata) in [
            ("whole", metadata.clone()),
            ("number", serde_json::json!({ "pin": 73_918_264 })),
        ] {
            storage
                .create_audit_event(NewAuditEvent {
                    id: uuid::Uuid::new_v4().to_string(),
                    session_id: None,
                    entity_kind: "secret".into(),
                    entity_id: entity_id.into(),
                    event_kind: "revoked".into(),
                    summary: "secret revoked".into(),
                    metadata,
                })
                .await
                .unwrap();
        }
        storage
            .with_conn(|conn| {
                conn.execute(
                    "UPDATE topics SET description = ?1 WHERE is_general = 1",
                    [r#"{"pin":73918264}"#],
                )
            })
            .await
            .unwrap();

        let events = storage.list_audit_events().await.unwrap();
        let metadata_of = |id: &str| {
            events
                .iter()
                .find(|event| event.entity_id == id)
                .map(|event| event.metadata.clone())
                .unwrap()
        };
        assert_eq!(metadata_of("whole"), serde_json::json!("[REDACTED_SECRET]"));
        assert_eq!(
            metadata_of("number"),
            serde_json::json!({ "pin": "[REDACTED_SECRET]" })
        );
        assert!(rows_holding(&storage, "73918264").await.is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_registered_value_rests_in_no_conversation_record() {
        use crate::model::*;
        use crate::store::*;

        let storage = SqliteStorage::in_memory().unwrap();
        let secret = r#"zq7-"registered"-value"#;
        storage
            .registered_secret_values()
            .replace(vec![secret.to_string()]);
        let text = format!("the key is {secret}, keep it");
        let json = serde_json::json!({ "cmd": format!("echo {secret}") });

        let topic = storage.general_scope().await.unwrap();
        let session = storage
            .create_session(crate::fixtures::new_session(topic.id))
            .await
            .unwrap();
        let thread = ThreadStore::create(
            &storage,
            NewThread {
                session_id: session.id,
                agent_id: crate::fixtures::FIXTURE_AGENT_ID.into(),
            },
        )
        .await
        .unwrap();
        let turn = storage
            .create_turn(NewTurn {
                thread_id: thread.id,
                agent_id: crate::fixtures::FIXTURE_AGENT_ID.into(),
                state: TurnState::Pending,
                user_input: Some(text.clone()),
                parent_turn_id: None,
            })
            .await
            .unwrap();
        assert_eq!(
            turn.user_input.as_deref(),
            Some("the key is [REDACTED_SECRET], keep it"),
            "the record handed back is the masked one"
        );
        storage
            .append_message(AppendMessage {
                turn_id: Some(turn.id),
                agent_id: crate::fixtures::FIXTURE_AGENT_ID.into(),
                ..crate::fixtures::append_message(thread.id, swage_core::Role::User, text.clone())
            })
            .await
            .unwrap();
        storage.update_response(turn.id, &text).await.unwrap();
        storage
            .record_turn_failure_message(turn.id, &text)
            .await
            .unwrap();
        storage
            .update_structured_output(turn.id, &json)
            .await
            .unwrap();
        storage
            .store_snapshot(turn.id, &json.to_string())
            .await
            .unwrap();
        let call = storage
            .create_tool_call(NewToolCall {
                execution: None,
                turn_id: turn.id,
                agent_id: crate::fixtures::FIXTURE_AGENT_ID.into(),
                call_id: "call-1".into(),
                tool: "shell".into(),
                arguments: json.to_string(),
                result: None,
                model_result: None,
                status: None,
                duration_ms: None,
                truncated: false,
                total_bytes: None,
                provider_round: 1,
                position: 0,
                parent_call_id: None,
                display_summary: Some(text.clone()),
            })
            .await
            .unwrap();
        storage
            .update_tool_call_result(
                call.id,
                &serde_json::json!({ "output": text }).to_string(),
                &text,
                "success",
                1,
                false,
                None,
                None,
                None,
            )
            .await
            .unwrap();
        storage
            .create_approval(NewApprovalRequest {
                alternatives: Vec::new(),
                owner: swage_protocol::client::question::QuestionOwner::Turn(turn.id),
                agent_id: crate::fixtures::FIXTURE_AGENT_ID.into(),
                subject: swage_protocol::client::question::QuestionSubject::ToolCall {
                    tool: "shell".into(),
                    action: None,
                },
                offered: vec![swage_protocol::client::question::AnswerScope::Once],
                tool_name: Some("shell".into()),
                tool_arguments: Some(json.clone()),
                hook_name: None,
                prompt: text.clone(),
                context: Some(json.clone()),
                timeout_at: Some(chrono::Utc::now() + chrono::Duration::seconds(30)),
                timeout_policy: swage_core::ApprovalTimeoutPolicy::Reject,
                place: None,
            })
            .await
            .unwrap();
        storage
            .enqueue_turn_input(NewQueuedTurnInput {
                own_turn: false,
                requested_model: None,
                turn_options: None,
                skill_names: Vec::new(),
                delivery_targets: Vec::new(),
                client_id: None,
                attended: true,
                session_id: session.id,
                thread_id: thread.id,
                origin: MessageOrigin::User,
                content: text.clone(),
                attachments: Vec::new(),
                schedule_run_id: None,
                channel_message_ids: Vec::new(),
                limits_handed_on: None,
            })
            .await
            .unwrap();

        // Writers that mask nothing themselves: the audit trail, a topic's
        // description, and a raw write as any later writer might make.
        storage
            .create_audit_event(NewAuditEvent {
                id: uuid::Uuid::new_v4().to_string(),
                session_id: Some(session.id),
                entity_kind: "settings".into(),
                entity_id: "providers".into(),
                event_kind: "updated".into(),
                summary: text.clone(),
                metadata: serde_json::json!({ "display_name": secret, "count": 123_456 }),
            })
            .await
            .unwrap();
        let raw = text.clone();
        storage
            .with_conn(move |conn| {
                conn.execute(
                    "UPDATE topics SET description = ?1 WHERE is_general = 1",
                    [&raw],
                )?;
                conn.execute(
                    "INSERT INTO topics (id, name, description, slug, created_at, updated_at)
                     VALUES ('t2', ?1, ?1, 't2', 'now', 'now')",
                    [&raw],
                )
            })
            .await
            .unwrap();

        let escaped = serde_json::to_string(secret).unwrap();
        let escaped = &escaped[1..escaped.len() - 1];
        assert_eq!(rows_holding(&storage, secret).await, Vec::<String>::new());
        assert_eq!(rows_holding(&storage, escaped).await, Vec::<String>::new());
        assert!(
            !rows_holding(&storage, swage_core::REDACTED_SECRET)
                .await
                .is_empty()
        );
        let metadata: String = storage
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT metadata_json FROM audit_events WHERE entity_id = 'providers'",
                    [],
                    |row| row.get(0),
                )
            })
            .await
            .unwrap();
        let metadata: serde_json::Value = serde_json::from_str(&metadata).unwrap();
        assert_eq!(metadata["display_name"], "[REDACTED_SECRET]");
        assert_eq!(
            metadata["count"], 123_456,
            "the record stays the document it was"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn conversation_enums_and_dates_survive_a_colliding_secret() {
        use crate::model::{AppendMessage, MessageOrigin, NewThread, NewTurn, TurnState};
        use crate::store::*;

        let storage = SqliteStorage::in_memory().unwrap();
        let topic = storage.general_scope().await.unwrap();
        storage.registered_secret_values().replace(
            ["direct", "idle", "pending", "completed", "user", "20"]
                .map(str::to_owned)
                .to_vec(),
        );
        let session = storage
            .create_session(crate::fixtures::new_session(topic.id))
            .await
            .unwrap();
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
        storage
            .append_message(AppendMessage {
                turn_id: Some(turn.id),
                agent_id: session.agent_id,
                ..crate::fixtures::append_message(
                    thread.id,
                    swage_core::Role::User,
                    "user completed",
                )
            })
            .await
            .unwrap();
        storage
            .update_turn_state(turn.id, TurnState::Completed)
            .await
            .unwrap();

        let stored = storage.get_session(session.id).await.unwrap().unwrap();
        assert_eq!(stored.origin, crate::model::SessionOrigin::Direct);
        assert_eq!(stored.created_at, session.created_at);
        let stored = ThreadStore::get(&storage, thread.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.state, crate::model::ThreadState::Idle);
        let stored = storage.get_turn(turn.id).await.unwrap().unwrap();
        assert_eq!(stored.state, TurnState::Completed);
        let messages = storage.list_messages_by_thread(thread.id).await.unwrap();
        assert_eq!(messages[0].role, swage_core::Role::User);
        assert_eq!(messages[0].origin, MessageOrigin::User);
        assert_eq!(messages[0].content, "[REDACTED_SECRET] [REDACTED_SECRET]");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn in_memory_opens_and_builds_the_schema() {
        let storage = SqliteStorage::in_memory().expect("in_memory should succeed");

        // Schema should be present — query the topics table.
        storage
            .with_conn(|conn| {
                conn.query_row("SELECT COUNT(*) FROM topics", [], |r| r.get::<_, i64>(0))
            })
            .await
            .expect("topics table should exist once the schema is built");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn open_file_backed_db() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("test.db");

        SqliteStorage::open(&path).expect("open should succeed");
        assert!(path.exists(), "database file should be created");
    }

    /// A database the store creates, and the journal beside it, are the
    /// account's alone.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_created_database_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("private.db");
        let _storage = SqliteStorage::open(&path).expect("open");
        for file in [path.clone(), dir.path().join("private.db-wal")] {
            let mode = std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "{}", file.display());
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_store_this_build_made_reopens() {
        // A second open finds the definitions it built and accepts them.
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("idempotent.db");

        SqliteStorage::open(&path).expect("first open");
        SqliteStorage::open(&path).expect("second open — the schema is already built");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn general_scope_seeded() {
        let storage = SqliteStorage::in_memory().expect("in_memory should succeed");

        let count: i64 = storage
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM topics WHERE is_general = 1",
                    [],
                    |r| r.get(0),
                )
            })
            .await
            .expect("query should succeed");

        assert_eq!(count, 1, "exactly one general scope should be seeded");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn wal_mode_active() {
        let storage = SqliteStorage::in_memory().expect("in_memory should succeed");

        let mode: String = storage
            .with_conn(|conn| conn.query_row("PRAGMA journal_mode", [], |r| r.get(0)))
            .await
            .expect("pragma query should succeed");

        // In-memory databases report "memory" even after WAL pragma — WAL requires
        // a file. Verify the pragma executes without error; file-backed tests check
        // the actual "wal" value.
        assert!(
            mode == "wal" || mode == "memory",
            "unexpected journal mode: {mode}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn wal_mode_on_file_db() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("wal.db");
        let storage = SqliteStorage::open(&path).expect("open should succeed");

        let mode: String = storage
            .with_conn(|conn| conn.query_row("PRAGMA journal_mode", [], |r| r.get(0)))
            .await
            .expect("pragma query should succeed");

        assert_eq!(mode, "wal", "file-backed DB should use WAL journal mode");
    }
}
