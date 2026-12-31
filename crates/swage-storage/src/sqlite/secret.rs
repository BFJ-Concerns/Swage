use aes_gcm_siv::{
    Aes256GcmSiv, Nonce,
    aead::{Aead, KeyInit},
};
use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha384};
use std::fmt::Write as _;
use uuid::Uuid;

use swage_core::StorageError;
use swage_protocol::client::question::QuestionSubject;
use swage_protocol::client::resource::ResourceItem;
use swage_protocol::hosting::{SecretProblem, SecretProblemKind};

use crate::model::{
    AGENT_OWNER, KeptUntil, LoginAnswer, LoginDetails, LoginRequest, LoginRequestState,
    NewAuditEvent, NewLoginRequest, NewSecretRecord, PERSON_OWNER, SecretChangeMaker, SecretRecord,
    SecretRotation, StoredRememberedAnswer,
};
use crate::sqlite::SqliteStorage;
use crate::store::SecretStore;

pub const MANAGED_SECRET_KEY_ENV: &str = "SWAGE_MANAGED_SECRET_KEY";
const MANAGED_SECRET_ALGORITHM: &str = "aes256-gcm-siv-v1";

pub use swage_protocol::hosting::ManagedSecretEncryptionDiagnostics;

#[derive(Clone)]
pub(super) struct ManagedSecretEncryptor {
    cipher: Aes256GcmSiv,
    key_source: String,
}

#[derive(Debug, Clone)]
struct EncryptedManagedSecretValue {
    algorithm: String,
    key_source: String,
    nonce_b64: String,
    ciphertext_b64: String,
}

pub fn managed_secret_encryption_diagnostics() -> ManagedSecretEncryptionDiagnostics {
    match ManagedSecretEncryptor::from_env() {
        Ok(encryptor) => ManagedSecretEncryptionDiagnostics {
            status: "ready".into(),
            detail: format!(
                "managed secrets are encrypted at rest with {MANAGED_SECRET_ALGORITHM}"
            ),
            key_source: Some(encryptor.key_source),
        },
        Err(StorageError::QueryFailed(message)) if message.contains("is not configured") => {
            ManagedSecretEncryptionDiagnostics {
                status: "missing".into(),
                detail: message,
                key_source: None,
            }
        }
        Err(StorageError::QueryFailed(message)) => ManagedSecretEncryptionDiagnostics {
            status: "invalid".into(),
            detail: message,
            key_source: None,
        },
        Err(error) => ManagedSecretEncryptionDiagnostics {
            status: "invalid".into(),
            detail: error.to_string(),
            key_source: None,
        },
    }
}

impl ManagedSecretEncryptor {
    fn from_env() -> Result<Self, StorageError> {
        let encoded = std::env::var(MANAGED_SECRET_KEY_ENV).map_err(|_| {
            StorageError::QueryFailed(format!(
                "managed secret encryption key is not configured; set {MANAGED_SECRET_KEY_ENV} to a base64-encoded 32-byte key"
            ))
        })?;
        Self::from_encoded(&encoded)
    }

    pub(super) fn from_encoded(encoded: &str) -> Result<Self, StorageError> {
        let bytes = BASE64.decode(encoded.trim()).map_err(|error| {
            StorageError::QueryFailed(format!(
                "managed secret encryption key in {MANAGED_SECRET_KEY_ENV} is invalid base64: {error}"
            ))
        })?;
        if bytes.len() != 32 {
            return Err(StorageError::QueryFailed(format!(
                "managed secret encryption key in {MANAGED_SECRET_KEY_ENV} must decode to exactly 32 bytes"
            )));
        }
        let cipher = Aes256GcmSiv::new_from_slice(&bytes).map_err(|error| {
            StorageError::QueryFailed(format!(
                "managed secret encryption key in {MANAGED_SECRET_KEY_ENV} is invalid: {error}"
            ))
        })?;
        Ok(Self {
            cipher,
            key_source: key_source_of(&bytes),
        })
    }

    fn encrypt_value(&self, plaintext: &str) -> Result<EncryptedManagedSecretValue, StorageError> {
        let mut nonce_bytes = [0_u8; 12];
        rand::fill(&mut nonce_bytes);
        let nonce = Nonce::from(nonce_bytes);
        let ciphertext = self
            .cipher
            .encrypt(&nonce, plaintext.as_bytes())
            .map_err(|error| {
                StorageError::QueryFailed(format!(
                    "managed secret encryption failed with {MANAGED_SECRET_ALGORITHM}: {error}"
                ))
            })?;
        Ok(EncryptedManagedSecretValue {
            algorithm: MANAGED_SECRET_ALGORITHM.into(),
            key_source: self.key_source.clone(),
            nonce_b64: BASE64.encode(nonce_bytes),
            ciphertext_b64: BASE64.encode(ciphertext),
        })
    }

    pub(super) fn decrypt_value(
        &self,
        algorithm: &str,
        key_source: &str,
        nonce_b64: &str,
        ciphertext_b64: &str,
    ) -> Result<String, StorageError> {
        if algorithm != MANAGED_SECRET_ALGORITHM {
            return Err(StorageError::QueryFailed(format!(
                "managed secret encryption algorithm '{algorithm}' is not supported"
            )));
        }
        // A row whose key could not be confirmed when its store was carried
        // forward is decrypted with the current key, which the cipher's
        // authentication accepts or refuses.
        let unconfirmed = key_source.strip_prefix(UNCONFIRMED_KEY_SOURCE);
        if unconfirmed.is_none() && key_source != self.key_source {
            return Err(StorageError::QueryFailed(format!(
                "managed secret encryption key mismatch: row expects '{key_source}' but current key is '{}'",
                self.key_source
            )));
        }
        let nonce = BASE64.decode(nonce_b64).map_err(|error| {
            StorageError::QueryFailed(format!("managed secret nonce is invalid base64: {error}"))
        })?;
        let nonce = <&Nonce>::try_from(nonce.as_slice()).map_err(|_| {
            StorageError::QueryFailed("managed secret nonce must decode to exactly 12 bytes".into())
        })?;
        let ciphertext = BASE64.decode(ciphertext_b64).map_err(|error| {
            StorageError::QueryFailed(format!(
                "managed secret ciphertext is invalid base64: {error}"
            ))
        })?;
        let plaintext = self
            .cipher
            .decrypt(nonce, ciphertext.as_ref())
            .map_err(|error| match unconfirmed {
                Some(release_key_source) => StorageError::QueryFailed(format!(
                    "managed secret encryption key mismatch: the row was stored under '{release_key_source}', which could not be confirmed when the store was carried forward, and the current key '{}' does not decrypt it",
                    self.key_source
                )),
                None => StorageError::QueryFailed(format!(
                    "managed secret decryption failed with {MANAGED_SECRET_ALGORITHM}: {error}"
                )),
            })?;
        String::from_utf8(plaintext).map_err(|error| {
            StorageError::QueryFailed(format!(
                "managed secret plaintext is not valid UTF-8: {error}"
            ))
        })
    }
}

/// The prefix of a `key_source` whose key could not be confirmed when the
/// store was carried forward from a release that fingerprinted keys
/// differently; the release's `key_source` follows it. Such a row is read
/// with whatever key is current, and only where the cipher authenticates it.
pub(super) const UNCONFIRMED_KEY_SOURCE: &str = "unconfirmed:";

/// The `key_source` a managed secret encrypted with `key` records: where the
/// key is read from and its fingerprint, the opening eight bytes of its
/// SHA-384 digest in lowercase hex. A row is decrypted only where its
/// `key_source` is the current key's, so the fingerprint is a decision about
/// a secret and is SHA-384.
pub(super) fn key_source_of(key: &[u8]) -> String {
    let fingerprint = Sha384::digest(key)[..8]
        .iter()
        .fold(String::new(), |mut output, byte| {
            let _ = write!(output, "{byte:02x}");
            output
        });
    format!("env:{MANAGED_SECRET_KEY_ENV}:{fingerprint}")
}

fn managed_secret_encryptor() -> Result<ManagedSecretEncryptor, StorageError> {
    ManagedSecretEncryptor::from_env()
}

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

/// The columns [`row_to_secret`] reads, in the order it reads them.
const SECRET_COLUMNS: &str = "id, name, material_kind, owner_kind, backend_kind, scope_kind, \
     scope_id, reference, external_reference, metadata_json, status, created_at, updated_at, \
     revoked_at, purpose, username, agents_json, waits_for_yes, kept_until_kind, kept_until, \
     last_used_at, times_marked, ended_at";

fn row_to_secret(row: &rusqlite::Row<'_>) -> rusqlite::Result<SecretRecord> {
    let id: String = row.get(0)?;
    let metadata_json: String = row.get(9)?;
    let created_at: String = row.get(11)?;
    let updated_at: String = row.get(12)?;
    let revoked_at: Option<String> = row.get(13)?;
    Ok(SecretRecord {
        id: parse_uuid(&id)?,
        name: row.get(1)?,
        material_kind: row.get(2)?,
        owner_kind: row.get(3)?,
        backend_kind: row.get(4)?,
        scope_kind: row.get(5)?,
        scope_id: row.get(6)?,
        reference: row.get(7)?,
        external_reference: row.get(8)?,
        metadata: serde_json::from_str(&metadata_json).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                9,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?,
        status: row.get(10)?,
        created_at: parse_dt(&created_at)?,
        updated_at: parse_dt(&updated_at)?,
        revoked_at: revoked_at.as_deref().map(parse_dt).transpose()?,
        details: LoginDetails {
            purpose: row.get(14)?,
            username: row.get(15)?,
            agents: row
                .get::<_, Option<String>>(16)?
                .map(|agents| serde_json::from_str(&agents))
                .transpose()
                .map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(
                        16,
                        rusqlite::types::Type::Text,
                        Box::new(error),
                    )
                })?,
            waits_for_yes: row.get(17)?,
            kept_until: kept_until(row.get(18)?, row.get(19)?)?,
        },
        last_used_at: row
            .get::<_, Option<String>>(20)?
            .as_deref()
            .map(parse_dt)
            .transpose()?,
        times_marked: row.get(21)?,
        ended_at: row
            .get::<_, Option<String>>(22)?
            .as_deref()
            .map(parse_dt)
            .transpose()?,
    })
}

/// How long a secret is kept, from its two columns.
fn kept_until(kind: Option<String>, until: Option<String>) -> rusqlite::Result<Option<KeptUntil>> {
    let (Some(kind), Some(until)) = (kind, until) else {
        return Ok(None);
    };
    Ok(Some(match kind.as_str() {
        "date" => KeptUntil::Date {
            at: parse_dt(&until)?,
        },
        "conversation" => KeptUntil::Conversation {
            session_id: parse_uuid(&until)?,
        },
        "schedule" => KeptUntil::Schedule {
            schedule_id: parse_uuid(&until)?,
        },
        other => {
            return Err(rusqlite::Error::FromSqlConversionFailure(
                18,
                rusqlite::types::Type::Text,
                format!("unknown kind of end '{other}'").into(),
            ));
        }
    }))
}

/// The two columns that say how long a secret is kept.
fn kept_until_columns(kept_until: Option<&KeptUntil>) -> (Option<&'static str>, Option<String>) {
    match kept_until {
        None => (None, None),
        Some(KeptUntil::Date { at }) => (Some("date"), Some(at.to_rfc3339())),
        Some(KeptUntil::Conversation { session_id }) => {
            (Some("conversation"), Some(session_id.to_string()))
        }
        Some(KeptUntil::Schedule { schedule_id }) => {
            (Some("schedule"), Some(schedule_id.to_string()))
        }
    }
}

/// Whether what a row of `secrets` is kept for is over at `?1`. A schedule is
/// marked completed as it fires for the last time, a moment before that run is
/// recorded. Until the run is, it has a minute to be.
const KEPT_FOR_WHAT_IS_OVER: &str = "
    (kept_until_kind = 'date' AND julianday(kept_until) <= julianday(?1))
    OR (kept_until_kind = 'conversation' AND NOT EXISTS (
            SELECT 1 FROM sessions
            WHERE sessions.id = secrets.kept_until AND archived_at IS NULL))
    OR (kept_until_kind = 'schedule' AND NOT EXISTS (
            SELECT 1 FROM schedules
            WHERE schedules.id = secrets.kept_until
              AND (schedules.status <> 'completed'
                   OR EXISTS (
                    SELECT 1 FROM schedule_runs
                    WHERE schedule_runs.schedule_id = schedules.id
                      AND schedule_runs.state IN ('pending', 'running'))
                   OR (julianday(schedules.last_run_at) > julianday(?1) - 1.0 / 1440
                       AND NOT EXISTS (
                        SELECT 1 FROM schedule_runs
                        WHERE schedule_runs.schedule_id = schedules.id
                          AND julianday(schedule_runs.created_at)
                              >= julianday(schedules.last_run_at))))))";

/// Keep which secrets have reached their end. Called before anything that sets
/// what one was kept for going again, such as reopening its conversation, so
/// that the end stands.
pub(super) fn keep_ends_reached(conn: &Connection, now: DateTime<Utc>) -> rusqlite::Result<()> {
    let now = now.to_rfc3339();
    let reached = format!("ended_at IS NULL AND ({KEPT_FOR_WHAT_IS_OVER})");
    // Asked for each login a program fetches, where there is seldom one to keep.
    let any: bool = conn.query_row(
        &format!("SELECT EXISTS (SELECT 1 FROM secrets WHERE {reached})"),
        params![now],
        |row| row.get(0),
    )?;
    if any {
        conn.execute(
            &format!("UPDATE secrets SET ended_at = ?1 WHERE {reached}"),
            params![now],
        )?;
    }
    Ok(())
}

fn has_ended(conn: &Connection, id: Uuid) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT ended_at IS NOT NULL FROM secrets WHERE id = ?1",
        params![id.to_string()],
        |row| row.get(0),
    )
}

/// A write the store will not make, in words for the person.
fn refused(why: &str) -> rusqlite::Error {
    rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CONSTRAINT),
        Some(why.to_owned()),
    )
}

/// Whether `subject` is using the secret `id`, for a call or on a website.
fn is_about(subject: &QuestionSubject, id: Uuid) -> bool {
    match subject {
        QuestionSubject::Secret { secret_id, .. } => *secret_id == id,
        QuestionSubject::Resource { resource } => resource.item.login_id() == Some(id),
        _ => false,
    }
}

/// Each remembered yes to using the secret `id`.
fn answers_about(
    conn: &Connection,
    id: Uuid,
) -> Result<Vec<StoredRememberedAnswer>, rusqlite::Error> {
    let mut answers = super::approval::every_remembered_answer(conn)?;
    answers.retain(|stored| is_about(&stored.answer.subject, id));
    Ok(answers)
}

/// End every yes given to using the secret `id`: the remembered ones, and one
/// given for one time.
fn forget_answers_about(conn: &Connection, id: Uuid, source: &str) -> rusqlite::Result<()> {
    for stored in answers_about(conn, id)? {
        super::approval::forget_remembered_answer(conn, &stored, source, None)?;
    }
    super::approval::end_answers(conn, |question| {
        question
            .allows()
            .iter()
            .any(|allowed| is_about(allowed, id))
    })
}

/// Show each remembered yes to the secret `id` under the name it has now. Two
/// given under different names for the same place are then one, so the second
/// is forgotten.
fn rename_in_answers(
    conn: &Connection,
    id: Uuid,
    now_called: &str,
    source: &str,
) -> rusqlite::Result<()> {
    for stored in answers_about(conn, id)? {
        let mut subject = stored.answer.subject.clone();
        match &mut subject {
            QuestionSubject::Secret { name, .. } => *name = now_called.to_owned(),
            QuestionSubject::Resource { resource } => match &mut resource.item {
                ResourceItem::Login { name, .. } => *name = now_called.to_owned(),
                ResourceItem::AdministratorCommand { call } => {
                    call.login = Some(now_called.to_owned())
                }
                _ => {}
            },
            _ => continue,
        }
        if !super::approval::store_answers_subject(conn, stored.id, &subject)? {
            super::approval::forget_remembered_answer(conn, &stored, source, None)?;
        }
    }
    Ok(())
}

/// Write what is kept with a secret, under the name it is listed as. An end
/// that was reached stands until another is given.
fn store_details(
    conn: &Connection,
    id: Uuid,
    name: &str,
    details: &LoginDetails,
    changed_at: DateTime<Utc>,
) -> rusqlite::Result<()> {
    let agents = details
        .agents
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
    let (kept_until_kind, kept_until) = kept_until_columns(details.kept_until.as_ref());
    conn.execute(
        "UPDATE secrets
         SET name = ?2, purpose = ?3, username = ?4, agents_json = ?5, waits_for_yes = ?6,
             times_marked = times_marked + (?6 AND NOT waits_for_yes),
             ended_at = CASE WHEN kept_until_kind IS ?7 AND kept_until IS ?8 THEN ended_at END,
             kept_until_kind = ?7, kept_until = ?8, updated_at = ?9
         WHERE id = ?1",
        params![
            id.to_string(),
            name,
            details.purpose,
            details.username,
            agents,
            details.waits_for_yes,
            kept_until_kind,
            kept_until,
            changed_at.to_rfc3339(),
        ],
    )?;
    if conn.changes() == 0 {
        return Err(rusqlite::Error::QueryReturnedNoRows);
    }
    Ok(())
}

/// Keep `at` as when the secret `id` was last used, unless a later use is
/// kept already.
pub(super) fn keep_last_use(
    conn: &Connection,
    id: Uuid,
    at: DateTime<Utc>,
) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE secrets SET last_used_at = ?2
         WHERE id = ?1 AND (last_used_at IS NULL OR julianday(last_used_at) < julianday(?2))",
        params![id.to_string(), at.to_rfc3339()],
    )?;
    Ok(())
}

const LOGIN_REQUEST_COLUMNS: &str = "id, session_id, turn_id, agent_id, name, purpose, \
     material_kind, username, site, state, secret_id, created_at, settled_at";

fn row_to_login_request(row: &rusqlite::Row<'_>) -> rusqlite::Result<LoginRequest> {
    let optional_id = |column: usize| -> rusqlite::Result<Option<Uuid>> {
        row.get::<_, Option<String>>(column)?
            .as_deref()
            .map(parse_uuid)
            .transpose()
    };
    Ok(LoginRequest {
        id: parse_uuid(&row.get::<_, String>(0)?)?,
        session_id: parse_uuid(&row.get::<_, String>(1)?)?,
        turn_id: optional_id(2)?,
        agent_id: row.get(3)?,
        name: row.get(4)?,
        purpose: row.get(5)?,
        material_kind: row.get(6)?,
        username: row.get(7)?,
        site: row.get(8)?,
        state: row
            .get::<_, String>(9)?
            .parse::<LoginRequestState>()
            .map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    9,
                    rusqlite::types::Type::Text,
                    error.into(),
                )
            })?,
        secret_id: optional_id(10)?,
        created_at: parse_dt(&row.get::<_, String>(11)?)?,
        settled_at: row
            .get::<_, Option<String>>(12)?
            .as_deref()
            .map(parse_dt)
            .transpose()?,
    })
}

fn store_managed_secret_value(
    conn: &Connection,
    id: Uuid,
    plaintext: &str,
    now_str: &str,
) -> Result<(), rusqlite::Error> {
    let encrypted = managed_secret_encryptor()
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?
        .encrypt_value(plaintext)
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
    conn.execute(
        "INSERT INTO managed_secret_values (
            secret_id, algorithm, key_source, nonce_b64, ciphertext_b64, updated_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(secret_id) DO UPDATE SET
            algorithm = excluded.algorithm,
            key_source = excluded.key_source,
            nonce_b64 = excluded.nonce_b64,
            ciphertext_b64 = excluded.ciphertext_b64,
            updated_at = excluded.updated_at",
        params![
            id.to_string(),
            encrypted.algorithm,
            encrypted.key_source,
            encrypted.nonce_b64,
            encrypted.ciphertext_b64,
            now_str,
        ],
    )?;
    Ok(())
}

fn create_secret_record(
    conn: &Connection,
    secret: NewSecretRecord,
) -> rusqlite::Result<SecretRecord> {
    let now = Utc::now();
    let now_str = now.to_rfc3339();
    let metadata_json = serde_json::to_string(&secret.metadata)
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
    let reference = format!("secret://{}/{}", secret.backend_kind, secret.id);

    conn.execute(
        "INSERT INTO secrets (
            id, name, material_kind, owner_kind, backend_kind, scope_kind, scope_id,
            reference, external_reference, metadata_json, status, created_at, updated_at, revoked_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 'active', ?11, ?12, NULL)",
        params![
            secret.id.to_string(),
            secret.name,
            secret.material_kind,
            secret.owner_kind,
            secret.backend_kind,
            secret.scope_kind,
            secret.scope_id,
            reference,
            secret.external_reference,
            metadata_json,
            now_str,
            now_str,
        ],
    )?;

    store_details(conn, secret.id, &secret.name, &secret.details, now)?;
    if let Some(value) = secret.value.as_deref() {
        store_managed_secret_value(conn, secret.id, value, &now_str)?;
    }

    Ok(SecretRecord {
        id: secret.id,
        name: secret.name,
        material_kind: secret.material_kind,
        owner_kind: secret.owner_kind,
        backend_kind: secret.backend_kind.clone(),
        scope_kind: secret.scope_kind,
        scope_id: secret.scope_id,
        reference,
        external_reference: secret.external_reference,
        metadata: secret.metadata,
        status: "active".to_string(),
        created_at: now,
        updated_at: now,
        revoked_at: None,
        times_marked: u32::from(secret.details.waits_for_yes),
        details: secret.details,
        ended_at: None,
        last_used_at: None,
    })
}

fn login_request(conn: &Connection, id: Uuid) -> rusqlite::Result<Option<LoginRequest>> {
    conn.query_row(
        &format!("SELECT {LOGIN_REQUEST_COLUMNS} FROM login_requests WHERE id = ?1"),
        params![id.to_string()],
        row_to_login_request,
    )
    .optional()
}

/// Keep the answer, its audit record and the work still to queue together.
/// The caller commits the login or grant only if this answer won.
fn answer(
    conn: &Connection,
    id: Uuid,
    login: Option<&SecretRecord>,
    grant: Option<NewAuditEvent>,
) -> rusqlite::Result<Option<LoginRequest>> {
    let Some(mut request) =
        login_request(conn, id)?.filter(|request| request.state == LoginRequestState::Waiting)
    else {
        return Ok(None);
    };
    let now = Utc::now();
    let name = if let Some(login) = login {
        keep_ends_reached(conn, now)?;
        if !conn
            .prepare(
                "SELECT 1 FROM secrets WHERE id = ?1 AND updated_at = ?2
             AND status = 'active' AND ended_at IS NULL",
            )?
            .exists(params![login.id.to_string(), login.updated_at.to_rfc3339()])?
        {
            return Ok(None);
        }
        let mut details = login.details.clone();
        if let Some(agents) = &mut details.agents
            && !agents.contains(&request.agent_id)
        {
            let Some(event) = grant else { return Ok(None) };
            agents.push(request.agent_id.clone());
            store_details(conn, login.id, &login.name, &details, now)?;
            super::audit::insert_audit_event(conn, event)?;
        }
        request.state = LoginRequestState::Stored;
        request.secret_id = Some(login.id);
        &login.name
    } else {
        request.state = LoginRequestState::Declined;
        &request.name
    };
    request.settled_at = Some(now);
    conn.execute(
        "UPDATE login_requests SET state = ?2, secret_id = ?3, settled_at = ?4,
         pending_name = ?5 WHERE id = ?1",
        params![
            id.to_string(),
            request.state.as_str(),
            request.secret_id.map(|secret| secret.to_string()),
            now.to_rfc3339(),
            name,
        ],
    )?;
    let stored_as = request.secret_id.map(|_| name.as_str());
    super::audit::insert_audit_event(conn, NewAuditEvent::login_request(&request, stored_as))?;
    Ok(Some(request))
}

/// Record an agent's secret as the person's, who has just given it a value,
/// and take back each grant an agent made of it.
fn make_the_persons(
    conn: &Connection,
    id: Uuid,
    maker: SecretChangeMaker<'_>,
) -> Result<(), rusqlite::Error> {
    conn.execute(
        "UPDATE secrets SET owner_kind = ?2 WHERE id = ?1 AND owner_kind = ?3",
        params![id.to_string(), PERSON_OWNER, AGENT_OWNER],
    )?;
    if conn.changes() > 0 {
        super::plugin::take_back_agents_grants(conn, id, maker)?;
    }
    Ok(())
}

// Publishing the pointer and changing the owner and grants are one write.
// A failed write leaves only the proposed entry detached. A committed one
// detaches the previous entry, even if the gateway stops before cleanup.
const DETACHED: &str = "NOT EXISTS (
    SELECT 1 FROM secrets
    WHERE secrets.id = password_store_notices.secret_id
      AND json_extract(metadata_json, '$.kept_with.notice_id') = password_store_notices.id
)";

#[async_trait]
impl SecretStore for SqliteStorage {
    async fn record_password_store_notice(
        &self,
        login: Uuid,
        notice: SecretProblem,
    ) -> Result<(), StorageError> {
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO password_store_notices (id, secret_id, name, detail)
                 VALUES (?1, ?2, ?3, ?4)",
                params![
                    notice.secret_id.to_string(),
                    login.to_string(),
                    notice.name,
                    notice.detail,
                ],
            )?;
            Ok(())
        })
        .await
    }

    async fn password_store_notices(&self) -> Result<Vec<(Uuid, SecretProblem)>, StorageError> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT secret_id, id, name, detail FROM password_store_notices WHERE {DETACHED}"
            ))?;
            let rows = stmt.query_map([], |row| {
                Ok((
                    parse_uuid(&row.get::<_, String>(0)?)?,
                    SecretProblem {
                        secret_id: parse_uuid(&row.get::<_, String>(1)?)?,
                        name: row.get(2)?,
                        kind: SecretProblemKind::LeftInOwnStore,
                        detail: row.get(3)?,
                    },
                ))
            })?;
            rows.collect()
        })
        .await
    }

    async fn clear_password_store_notice(&self, id: Uuid) -> Result<(), StorageError> {
        self.with_conn(move |conn| {
            conn.execute(
                &format!("DELETE FROM password_store_notices WHERE id = ?1 AND {DETACHED}"),
                params![id.to_string()],
            )?;
            if conn.changes() == 0 {
                return Err(rusqlite::Error::QueryReturnedNoRows);
            }
            Ok(())
        })
        .await
    }

    fn registered_secret_values(&self) -> swage_core::RegisteredSecretValues {
        self.secret_values.clone()
    }

    async fn stored_keys_among(
        &self,
        candidates: Vec<String>,
    ) -> Result<std::collections::HashSet<String>, StorageError> {
        self.with_conn(move |conn| {
            let mut keys = std::collections::HashSet::new();
            for candidate in candidates {
                if super::record_masking::is_stored_key(conn, &candidate)? {
                    keys.insert(candidate);
                }
            }
            Ok(keys)
        })
        .await
    }

    async fn create_secret_answering(
        &self,
        secret: NewSecretRecord,
        request: LoginAnswer,
    ) -> Result<Option<SecretRecord>, StorageError> {
        self.with_conn(move |conn| {
            let tx = conn.unchecked_transaction()?;
            if request == LoginAnswer::Separate {
                let mut stmt = tx.prepare(&format!(
                    "SELECT {LOGIN_REQUEST_COLUMNS} FROM login_requests WHERE state = 'waiting'"
                ))?;
                for waiting in stmt.query_map([], row_to_login_request)? {
                    if secret.would_answer(&waiting?) {
                        return Ok(None);
                    }
                }
            }
            let record = create_secret_record(&tx, secret)?;
            // Its end can come while the person's own store is unlocked.
            keep_ends_reached(&tx, Utc::now())?;
            if has_ended(&tx, record.id)? {
                return Ok(None);
            }
            if let LoginAnswer::Requested(id) = request
                && answer(&tx, id, Some(&record), None)?.is_none()
            {
                return Ok(None);
            }
            tx.commit()?;
            Ok(Some(record))
        })
        .await
    }

    async fn list_secrets(&self) -> Result<Vec<SecretRecord>, StorageError> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {SECRET_COLUMNS} FROM secrets ORDER BY created_at DESC, id DESC"
            ))?;
            let rows = stmt.query_map([], row_to_secret)?;
            rows.collect()
        })
        .await
    }

    async fn get_secret(&self, id: Uuid) -> Result<Option<SecretRecord>, StorageError> {
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {SECRET_COLUMNS} FROM secrets WHERE id = ?1"
            ))?;
            let mut rows = stmt.query(params![id.to_string()])?;
            match rows.next()? {
                Some(row) => row_to_secret(row).map(Some),
                None => Ok(None),
            }
        })
        .await
    }

    async fn rotate_secret(
        &self,
        id: Uuid,
        rotation: SecretRotation,
        maker: SecretChangeMaker<'_>,
    ) -> Result<SecretRecord, StorageError> {
        self.with_conn(move |conn| {
            let now = Utc::now();
            let now_str = now.to_rfc3339();
            let metadata_json = serde_json::to_string(&rotation.metadata)
                .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
            let transaction = conn.unchecked_transaction()?;
            transaction.execute(
                "UPDATE secrets
                 SET external_reference = ?2, metadata_json = ?3, updated_at = ?4
                 WHERE id = ?1",
                params![
                    id.to_string(),
                    rotation.external_reference,
                    metadata_json,
                    now_str,
                ],
            )?;
            if transaction.changes() == 0 {
                return Err(rusqlite::Error::QueryReturnedNoRows);
            }
            // Its end can come while the person's own store is unlocked.
            keep_ends_reached(&transaction, now)?;
            if has_ended(&transaction, id)? {
                return Err(refused(
                    "The login reached its end before the new value was saved, so nothing was \
                     replaced. Give it a later end first.",
                ));
            }
            if let Some(value) = rotation.value.as_deref() {
                store_managed_secret_value(&transaction, id, value, &now_str)?;
            }
            if (rotation.value.is_some() || rotation.value_replaced_elsewhere) && !maker.by_agent {
                make_the_persons(&transaction, id, maker)?;
            }
            let record = transaction.query_row(
                &format!("SELECT {SECRET_COLUMNS} FROM secrets WHERE id = ?1"),
                params![id.to_string()],
                row_to_secret,
            )?;
            transaction.commit()?;
            Ok(record)
        })
        .await
    }

    async fn revoke_secret(&self, id: Uuid) -> Result<SecretRecord, StorageError> {
        self.with_conn(move |conn| {
            let now = Utc::now();
            let now_str = now.to_rfc3339();
            conn.execute(
                "UPDATE secrets
                 SET status = 'revoked', updated_at = ?2, revoked_at = ?2
                 WHERE id = ?1",
                params![id.to_string(), now_str],
            )?;
            if conn.changes() == 0 {
                return Err(rusqlite::Error::QueryReturnedNoRows);
            }
            let mut stmt = conn.prepare(&format!(
                "SELECT {SECRET_COLUMNS} FROM secrets WHERE id = ?1"
            ))?;
            stmt.query_row(params![id.to_string()], row_to_secret)
        })
        .await
    }

    async fn restore_secret(&self, id: Uuid) -> Result<SecretRecord, StorageError> {
        self.with_conn(move |conn| {
            let now = Utc::now();
            let now_str = now.to_rfc3339();
            conn.execute(
                "UPDATE secrets
                 SET status = 'active', updated_at = ?2, revoked_at = NULL
                 WHERE id = ?1",
                params![id.to_string(), now_str],
            )?;
            if conn.changes() == 0 {
                return Err(rusqlite::Error::QueryReturnedNoRows);
            }
            let mut stmt = conn.prepare(&format!(
                "SELECT {SECRET_COLUMNS} FROM secrets WHERE id = ?1"
            ))?;
            stmt.query_row(params![id.to_string()], row_to_secret)
        })
        .await
    }

    async fn set_secret_details_if_current(
        &self,
        id: Uuid,
        name: String,
        details: LoginDetails,
        maker: SecretChangeMaker<'_>,
        version: Option<DateTime<Utc>>,
    ) -> Result<SecretRecord, StorageError> {
        self.with_conn(move |conn| {
            let transaction = conn.unchecked_transaction()?;
            keep_ends_reached(&transaction, Utc::now())?;
            let secret = |conn: &Connection| {
                conn.query_row(
                    &format!("SELECT {SECRET_COLUMNS} FROM secrets WHERE id = ?1"),
                    params![id.to_string()],
                    row_to_secret,
                )
            };
            let before = secret(&transaction)?;
            if version.is_some_and(|version| version != before.updated_at) {
                return Err(refused(
                    "This login changed while you were editing it. Check the latest details and \
                     try again.",
                ));
            }
            store_details(&transaction, id, &name, &details, Utc::now())?;
            let after = secret(&transaction)?;
            if after.times_marked != before.times_marked {
                forget_answers_about(&transaction, id, maker.source)?;
            } else if after.name != before.name {
                rename_in_answers(&transaction, id, &after.name, maker.source)?;
            }
            transaction.commit()?;
            Ok(after)
        })
        .await
    }

    async fn remove_secret(
        &self,
        id: Uuid,
        maker: SecretChangeMaker<'_>,
        event: NewAuditEvent,
    ) -> Result<(), StorageError> {
        self.with_conn(move |conn| {
            let transaction = conn.unchecked_transaction()?;
            super::plugin::take_back_every_grant(&transaction, id, maker)?;
            forget_answers_about(&transaction, id, maker.source)?;
            // Said outright and not left to the foreign key, so that the value
            // goes whether or not the connection enforces one.
            transaction.execute(
                "DELETE FROM managed_secret_values WHERE secret_id = ?1",
                params![id.to_string()],
            )?;
            transaction.execute("DELETE FROM secrets WHERE id = ?1", params![id.to_string()])?;
            if transaction.changes() == 0 {
                return Err(rusqlite::Error::QueryReturnedNoRows);
            }
            super::audit::insert_audit_event(&transaction, event)?;
            transaction.commit()
        })
        .await
    }

    async fn ended_secrets(&self, now: DateTime<Utc>) -> Result<Vec<SecretRecord>, StorageError> {
        self.with_conn(move |conn| {
            keep_ends_reached(conn, now)?;
            let mut stmt = conn.prepare(&format!(
                "SELECT {SECRET_COLUMNS} FROM secrets WHERE ended_at IS NOT NULL"
            ))?;
            let rows = stmt.query_map([], row_to_secret)?;
            rows.collect()
        })
        .await
    }

    async fn is_over(&self, end: KeptUntil, now: DateTime<Utc>) -> Result<bool, StorageError> {
        self.with_conn(move |conn| {
            let (kind, until) = kept_until_columns(Some(&end));
            conn.query_row(
                &format!(
                    "SELECT {KEPT_FOR_WHAT_IS_OVER}
                     FROM (SELECT ?2 AS kept_until_kind, ?3 AS kept_until) AS secrets"
                ),
                params![now.to_rfc3339(), kind, until],
                |row| row.get(0),
            )
        })
        .await
    }

    async fn record_secret_use(&self, id: Uuid, at: DateTime<Utc>) -> Result<(), StorageError> {
        self.with_conn(move |conn| keep_last_use(conn, id, at))
            .await
    }

    async fn create_login_request(
        &self,
        mut request: NewLoginRequest,
        replaces: Option<Uuid>,
    ) -> Result<(LoginRequest, bool), StorageError> {
        let id = Uuid::new_v4();
        self.with_conn(move |conn| {
            let tx = conn.unchecked_transaction()?;
            if let Some(previous) = replaces {
                tx.execute(
                    "DELETE FROM login_requests WHERE id = ?1 AND state = 'waiting'
                     AND session_id = ?2 AND agent_id = ?3",
                    params![
                        previous.to_string(),
                        request.session_id.to_string(),
                        request.agent_id
                    ],
                )?;
            }
            // Two calls can ask at once, and the person is to have one box.
            let asked_already = {
                let mut waiting = tx.prepare(&format!(
                    "SELECT {LOGIN_REQUEST_COLUMNS} FROM login_requests
                     WHERE state = 'waiting' AND session_id = ?1 AND agent_id = ?2"
                ))?;
                waiting
                    .query_map(
                        params![request.session_id.to_string(), request.agent_id],
                        row_to_login_request,
                    )?
                    .collect::<rusqlite::Result<Vec<_>>>()?
                    .into_iter()
                    .find(|waiting| waiting.asks_for(&request.name))
            };
            let schedule_ids = serde_json::to_string(&request.schedule_ids)
                .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
            let schedule_routing = serde_json::to_string(&request.schedule_routing)
                .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
            if let Some(waiting) = &asked_already
                && request.puts_right(waiting)
            {
                // Under a new id, so that what was entered for the first
                // cannot answer this one.
                tx.execute(
                    "DELETE FROM login_requests WHERE id = ?1",
                    [waiting.id.to_string()],
                )?;
                request.username = request.username.or_else(|| waiting.username.clone());
            } else if let Some(waiting) = asked_already {
                tx.execute(
                    "UPDATE login_requests
                     SET turn_id = ?2, schedule_ids_json = ?3, schedule_routing_json = ?4
                     WHERE id = ?1",
                    params![
                        waiting.id.to_string(),
                        request.turn_id.map(|turn| turn.to_string()),
                        schedule_ids,
                        schedule_routing,
                    ],
                )?;
                let taken_over =
                    login_request(&tx, waiting.id)?.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
                tx.commit()?;
                return Ok((taken_over, false));
            }
            tx.execute(
                "INSERT INTO login_requests (
                    id, session_id, turn_id, agent_id, name, purpose, material_kind, username,
                    site, schedule_ids_json, schedule_routing_json, state, created_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 'waiting', ?12)",
                params![
                    id.to_string(),
                    request.session_id.to_string(),
                    request.turn_id.map(|turn| turn.to_string()),
                    request.agent_id,
                    request.name,
                    request.purpose,
                    request.material_kind,
                    request.username,
                    request.site,
                    schedule_ids,
                    schedule_routing,
                    Utc::now().to_rfc3339(),
                ],
            )?;
            let saved = login_request(&tx, id)?.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
            tx.commit()?;
            Ok((saved, true))
        })
        .await
    }

    async fn get_login_request(&self, id: Uuid) -> Result<Option<LoginRequest>, StorageError> {
        self.with_conn(move |conn| login_request(conn, id)).await
    }

    async fn login_request_schedules(&self, id: Uuid) -> Result<Vec<Uuid>, StorageError> {
        self.with_conn(move |conn| {
            let stored: String = conn.query_row(
                "SELECT schedule_ids_json FROM login_requests WHERE id = ?1",
                params![id.to_string()],
                |row| row.get(0),
            )?;
            serde_json::from_str(&stored).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    0,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })
        })
        .await
    }

    async fn login_request_schedule_routing(
        &self,
        id: Uuid,
    ) -> Result<Option<Vec<crate::model::ResumedScheduleRouting>>, StorageError> {
        self.with_conn(move |conn| {
            let stored: Option<String> = conn.query_row(
                "SELECT schedule_routing_json FROM login_requests WHERE id = ?1",
                params![id.to_string()],
                |row| row.get(0),
            )?;
            stored
                .map(|json| {
                    serde_json::from_str(&json).map_err(|error| {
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

    async fn waiting_login_requests(
        &self,
        session_id: Option<Uuid>,
    ) -> Result<Vec<LoginRequest>, StorageError> {
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {LOGIN_REQUEST_COLUMNS} FROM login_requests
                 WHERE state = 'waiting' AND (?1 IS NULL OR session_id = ?1)
                 ORDER BY created_at, id"
            ))?;
            let session_id = session_id.map(|session| session.to_string());
            let rows = stmt.query_map(params![session_id], row_to_login_request)?;
            rows.collect()
        })
        .await
    }

    async fn settle_login_request(
        &self,
        id: Uuid,
        login: Option<&SecretRecord>,
        grant: Option<NewAuditEvent>,
    ) -> Result<Option<LoginRequest>, StorageError> {
        self.with_conn(move |conn| {
            let tx = conn.unchecked_transaction()?;
            let settled = answer(&tx, id, login, grant)?;
            tx.commit()?;
            Ok(settled)
        })
        .await
    }

    async fn pending_login_answers(&self) -> Result<Vec<(LoginRequest, String)>, StorageError> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {LOGIN_REQUEST_COLUMNS}, pending_name FROM login_requests
                 WHERE pending_name IS NOT NULL ORDER BY settled_at, id"
            ))?;
            let rows = stmt.query_map([], |row| {
                Ok((row_to_login_request(row)?, row.get("pending_name")?))
            })?;
            rows.collect()
        })
        .await
    }

    async fn finish_login_answer(&self, id: Uuid) -> Result<(), StorageError> {
        self.with_conn(move |conn| {
            conn.execute(
                "UPDATE login_requests SET pending_name = NULL WHERE id = ?1",
                [id.to_string()],
            )?;
            Ok(())
        })
        .await
    }

    async fn get_managed_secret_value(&self, id: Uuid) -> Result<Option<String>, StorageError> {
        self.with_conn(move |conn| {
            let encryptor = managed_secret_encryptor()
                .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
            let mut stmt = conn.prepare(
                "SELECT algorithm, key_source, nonce_b64, ciphertext_b64
                 FROM managed_secret_values
                 WHERE secret_id = ?1",
            )?;
            let mut rows = stmt.query(params![id.to_string()])?;
            match rows.next()? {
                Some(row) => {
                    let algorithm: String = row.get(0)?;
                    let key_source: String = row.get(1)?;
                    let nonce_b64: String = row.get(2)?;
                    let ciphertext_b64: String = row.get(3)?;
                    let value = encryptor
                        .decrypt_value(&algorithm, &key_source, &nonce_b64, &ciphertext_b64)
                        .map_err(|error| {
                            rusqlite::Error::FromSqlConversionFailure(
                                3,
                                rusqlite::types::Type::Text,
                                Box::new(error),
                            )
                        })?;
                    Ok(Some(value))
                }
                None => Ok(None),
            }
        })
        .await
    }
}

#[cfg(test)]
mod tests {

    use super::*;
    use crate::store::SecretStore;
    use serde_json::json;
    use tokio::sync::{Mutex, MutexGuard};

    /// The person, changing a login in Settings.
    const PERSON: SecretChangeMaker = SecretChangeMaker {
        source: "operator_http",
        session_id: None,
        by_agent: false,
    };

    fn removed(id: Uuid) -> NewAuditEvent {
        NewAuditEvent {
            id: Uuid::new_v4().to_string(),
            session_id: None,
            entity_kind: "secret".into(),
            entity_id: id.to_string(),
            event_kind: "removed".into(),
            summary: "Removed a login".into(),
            metadata: json!({}),
        }
    }

    // These tests mutate process-wide environment variables. The guard is
    // intentionally held across awaits so concurrent secret tests cannot race
    // each other while resolving the managed encryption key.
    static MANAGED_SECRET_KEY_LOCK: Mutex<()> = Mutex::const_new(());

    async fn with_managed_secret_key() -> MutexGuard<'static, ()> {
        let guard = MANAGED_SECRET_KEY_LOCK.lock().await;
        unsafe {
            std::env::set_var(MANAGED_SECRET_KEY_ENV, BASE64.encode([7_u8; 32]));
        }
        guard
    }

    fn encryptor_for(key: [u8; 32]) -> ManagedSecretEncryptor {
        ManagedSecretEncryptor {
            cipher: Aes256GcmSiv::new_from_slice(&key).unwrap(),
            key_source: key_source_of(&key),
        }
    }

    /// A row carried forward with its key unconfirmed is read by the key
    /// that encrypted it, whenever that key is current, and by no other.
    #[test]
    fn an_unconfirmed_row_is_read_by_the_key_its_cipher_accepts() {
        let right = encryptor_for([7; 32]);
        let stored = right.encrypt_value("held value").unwrap();
        let unconfirmed =
            format!("{UNCONFIRMED_KEY_SOURCE}env:{MANAGED_SECRET_KEY_ENV}:4bb06f8e4e3a7715");

        let read = |encryptor: &ManagedSecretEncryptor| {
            encryptor.decrypt_value(
                &stored.algorithm,
                &unconfirmed,
                &stored.nonce_b64,
                &stored.ciphertext_b64,
            )
        };
        assert_eq!(read(&right).unwrap(), "held value");
        let refused = read(&encryptor_for([9; 32])).unwrap_err().to_string();
        assert!(
            refused.contains("could not be confirmed") && refused.contains("4bb06f8e4e3a7715"),
            "{refused}"
        );
        assert!(
            right
                .decrypt_value(
                    &stored.algorithm,
                    &format!("env:{MANAGED_SECRET_KEY_ENV}:4bb06f8e4e3a7715"),
                    &stored.nonce_b64,
                    &stored.ciphertext_b64,
                )
                .is_err(),
            "a row naming another key without the mark is still refused"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn secret_round_trips_rotate_and_revoke() {
        let _guard = with_managed_secret_key().await;
        let storage = SqliteStorage::in_memory().unwrap();
        let created = storage
            .create_secret(NewSecretRecord {
                id: Uuid::new_v4(),
                name: "Device token".into(),
                material_kind: "device_credential".into(),
                owner_kind: "service".into(),
                backend_kind: "managed".into(),
                scope_kind: "gateway".into(),
                scope_id: None,
                external_reference: None,
                metadata: json!({"backend": "attached_device"}),
                value: Some("secret-a".into()),
                details: LoginDetails::default(),
            })
            .await
            .unwrap();
        assert_eq!(created.status, "active");
        assert_eq!(
            storage.get_managed_secret_value(created.id).await.unwrap(),
            Some("secret-a".into())
        );

        let rotated = storage
            .rotate_secret(
                created.id,
                SecretRotation {
                    value: Some("secret-b".into()),
                    value_replaced_elsewhere: false,
                    external_reference: None,
                    metadata: json!({"backend": "attached_device", "rotated": true}),
                },
                SecretChangeMaker {
                    source: "operator_http",
                    session_id: None,
                    by_agent: false,
                },
            )
            .await
            .unwrap();
        assert_eq!(rotated.metadata["rotated"], true);
        assert_eq!(
            storage.get_managed_secret_value(created.id).await.unwrap(),
            Some("secret-b".into())
        );

        let revoked = storage.revoke_secret(created.id).await.unwrap();
        assert_eq!(revoked.status, "revoked");

        let restored = storage.restore_secret(created.id).await.unwrap();
        assert_eq!(restored.status, "active");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn managed_secret_values_are_encrypted_at_rest() {
        let _guard = with_managed_secret_key().await;
        let storage = SqliteStorage::in_memory().unwrap();
        let created = storage
            .create_secret(NewSecretRecord {
                id: Uuid::new_v4(),
                name: "Encrypted value".into(),
                material_kind: "provider_key".into(),
                owner_kind: "service".into(),
                backend_kind: "managed".into(),
                scope_kind: "gateway".into(),
                scope_id: None,
                external_reference: None,
                metadata: json!({}),
                value: Some("super-secret-value".into()),
                details: LoginDetails::default(),
            })
            .await
            .unwrap();

        let stored = storage
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT algorithm, key_source, nonce_b64, ciphertext_b64
                     FROM managed_secret_values
                     WHERE secret_id = ?1",
                    params![created.id.to_string()],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, String>(3)?,
                        ))
                    },
                )
            })
            .await
            .unwrap();
        assert_eq!(stored.0, MANAGED_SECRET_ALGORITHM);
        assert!(stored.1.starts_with("env:SWAGE_MANAGED_SECRET_KEY:"));
        assert!(!stored.3.contains("super-secret-value"));
        assert_eq!(
            storage.get_managed_secret_value(created.id).await.unwrap(),
            Some("super-secret-value".into())
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn missing_managed_secret_key_reports_clear_diagnostic() {
        let _guard = MANAGED_SECRET_KEY_LOCK.lock().await;
        unsafe {
            std::env::remove_var(MANAGED_SECRET_KEY_ENV);
        }

        let storage = SqliteStorage::in_memory().unwrap();
        let error = storage
            .create_secret(NewSecretRecord {
                id: Uuid::new_v4(),
                name: "Missing key".into(),
                material_kind: "provider_key".into(),
                owner_kind: "service".into(),
                backend_kind: "managed".into(),
                scope_kind: "gateway".into(),
                scope_id: None,
                external_reference: None,
                metadata: json!({}),
                value: Some("secret-value".into()),
                details: LoginDetails::default(),
            })
            .await
            .unwrap_err();
        let message = error.to_string();
        assert!(
            message.contains(MANAGED_SECRET_KEY_ENV) && message.contains("not configured"),
            "unexpected diagnostic: {message}"
        );
        assert!(storage.list_secrets().await.unwrap().is_empty());
    }

    fn login(name: &str, details: LoginDetails) -> NewSecretRecord {
        NewSecretRecord {
            id: Uuid::new_v4(),
            name: name.into(),
            material_kind: "password".into(),
            owner_kind: "operator".into(),
            backend_kind: "managed".into(),
            scope_kind: "global".into(),
            scope_id: None,
            external_reference: None,
            metadata: json!({}),
            value: Some("a-stored-password".into()),
            details,
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn what_is_kept_with_a_login_is_read_back_changed_and_removed_with_it() {
        let _guard = with_managed_secret_key().await;
        let storage = SqliteStorage::in_memory().unwrap();
        let details = LoginDetails {
            purpose: Some("fetching mail".into()),
            username: Some("ada@example.org".into()),
            agents: Some(vec!["post".into()]),
            waits_for_yes: true,
            kept_until: Some(KeptUntil::Date {
                at: Utc::now() + chrono::Duration::days(1),
            }),
        };
        let stored = storage
            .create_secret(login("mail", details.clone()))
            .await
            .unwrap();
        assert_eq!(stored.details, details);
        assert_eq!(stored.last_used_at, None);

        let noon: DateTime<Utc> = "2026-12-24T12:00:00Z".parse().unwrap();
        let earlier = noon - chrono::Duration::hours(1);
        storage.record_secret_use(stored.id, noon).await.unwrap();
        storage.record_secret_use(stored.id, earlier).await.unwrap();
        let used = storage.get_secret(stored.id).await.unwrap().unwrap();
        assert_eq!(used.last_used_at, Some(noon), "the latest use is kept");

        // No agent at all is not the same as any agent.
        let nobodys = LoginDetails {
            agents: Some(Vec::new()),
            ..LoginDetails::default()
        };
        let changed = storage
            .set_secret_details(stored.id, "post".into(), nobodys.clone(), PERSON)
            .await
            .unwrap();
        assert_eq!(changed.name, "post");
        assert_eq!(changed.details, nobodys);
        assert_eq!(changed.last_used_at, Some(noon));

        storage
            .remove_secret(stored.id, PERSON, removed(stored.id))
            .await
            .unwrap();
        assert!(storage.get_secret(stored.id).await.unwrap().is_none());
        assert_eq!(
            storage.get_managed_secret_value(stored.id).await.unwrap(),
            None
        );
    }

    /// Marking a login ends the yeses given before it, one that its work has
    /// not come back for among them. One about another login stands.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_yes_nothing_has_used_yet_ends_as_its_login_is_marked() {
        use swage_protocol::client::question::{AnswerScope, QuestionOwner};
        use swage_protocol::client::resource::Resource;

        use crate::store::{ApprovalStore, SessionStore, TopicStore};

        let _guard = with_managed_secret_key().await;
        let storage = SqliteStorage::in_memory().unwrap();
        let topic = storage.general_scope().await.unwrap();
        let session = storage
            .create_session(crate::fixtures::new_session(topic.id))
            .await
            .unwrap()
            .id;
        let mut asked = Vec::new();
        let call = ("shell".to_owned(), serde_json::json!({"command": "date"}));
        for name in ["mail", "bank"] {
            let id = storage
                .create_secret(login(name, LoginDetails::default()))
                .await
                .unwrap()
                .id;
            let subject = QuestionSubject::Resource {
                resource: Resource {
                    machine: None,
                    item: ResourceItem::Login {
                        id: Some(id),
                        name: name.into(),
                    },
                },
            };
            let question = storage
                .create_approval(crate::model::NewApprovalRequest {
                    alternatives: Vec::new(),
                    owner: QuestionOwner::Session(session),
                    agent_id: "post".into(),
                    subject: subject.clone(),
                    offered: vec![AnswerScope::Once],
                    tool_name: Some(call.0.clone()),
                    tool_arguments: Some(call.1.clone()),
                    hook_name: None,
                    prompt: format!("Let the agent use {name}?"),
                    context: None,
                    timeout_at: None,
                    timeout_policy: Default::default(),
                    place: None,
                })
                .await
                .unwrap();
            storage
                .decide_session_question(
                    session,
                    question.id,
                    crate::model::SessionQuestionDecision::Allow {
                        alternative: None,
                        scope: AnswerScope::Once,
                        remember: Vec::new(),
                        reason: None,
                    },
                )
                .await
                .unwrap();
            asked.push((id, subject));
        }
        let marked = LoginDetails {
            waits_for_yes: true,
            ..LoginDetails::default()
        };
        storage
            .set_secret_details(asked[0].0, "mail".into(), marked, PERSON)
            .await
            .unwrap();
        let mut taken = Vec::new();
        for (_, subject) in asked {
            let answer = storage
                .use_answer(
                    vec![session],
                    None,
                    None,
                    subject,
                    Some(call.clone()),
                    Vec::new(),
                )
                .await
                .unwrap();
            taken.push(answer.is_some());
        }
        assert_eq!(taken, [false, true]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_login_ends_with_its_date_its_conversation_or_its_schedule() {
        use crate::store::{SessionStore, TopicStore};

        let _guard = with_managed_secret_key().await;
        let storage = SqliteStorage::in_memory().unwrap();
        let topic = storage.general_scope().await.unwrap();
        let session = storage
            .create_session(crate::fixtures::new_session(topic.id))
            .await
            .unwrap();
        let now = Utc::now();
        let hour = chrono::Duration::hours(1);
        for (name, kept_until) in [
            ("always", None),
            ("later", Some(KeptUntil::Date { at: now + hour })),
            ("past", Some(KeptUntil::Date { at: now - hour })),
            (
                "conversation",
                Some(KeptUntil::Conversation {
                    session_id: session.id,
                }),
            ),
            (
                "gone",
                Some(KeptUntil::Schedule {
                    schedule_id: Uuid::new_v4(),
                }),
            ),
        ] {
            // One that has ended already is not stored, so each is given its
            // end afterwards.
            let stored = storage
                .create_secret(login(name, LoginDetails::default()))
                .await
                .unwrap();
            let details = LoginDetails {
                kept_until,
                ..LoginDetails::default()
            };
            storage
                .set_secret_details(stored.id, name.into(), details, PERSON)
                .await
                .unwrap();
        }
        let ended = async || {
            let mut names = storage
                .ended_secrets(now)
                .await
                .unwrap()
                .into_iter()
                .map(|secret| secret.name)
                .collect::<Vec<_>>();
            names.sort();
            names
        };
        assert_eq!(ended().await, ["gone", "past"]);
        storage
            .archive_inactive_sessions(now + hour, &[])
            .await
            .unwrap();
        assert_eq!(ended().await, ["conversation", "gone", "past"]);
        // Its conversation is opened again, which brings no login back.
        assert!(storage.unarchive_session(session.id).await.unwrap());
        assert_eq!(ended().await, ["conversation", "gone", "past"]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_login_kept_for_a_finished_schedule_stays_ended_when_it_is_run_again() {
        use crate::ScheduleStatus;
        use crate::model::{NewScheduleRun, ScheduleRunUpdate};
        use crate::{ScheduleRunState, ScheduleRunTrigger, ScheduleStore, TopicStore};

        let _guard = with_managed_secret_key().await;
        let storage = SqliteStorage::in_memory().unwrap();
        let general = storage.general_scope().await.unwrap();
        let schedule = storage
            .create_schedule(crate::model::NewSchedule {
                id: Uuid::new_v4(),
                message: "send it".into(),
                status: ScheduleStatus::Completed,
                kind: crate::ScheduleKind::OneShot,
                expression: "2026-12-24T12:00:00Z".into(),
                terms: Default::default(),
                session_policy: crate::SessionPolicy::Fresh {
                    topic_id: Some(general.id),
                    agent_id: "default".into(),
                },
                creator: crate::ScheduleCreator::User,
                delivery_routing: serde_json::json!({}),
                gate: None,
                script: None,
                next_run_at: None,
                last_run_at: None,
                limits_handed_on: None,
            })
            .await
            .unwrap();
        let run = |trigger| NewScheduleRun::pending(schedule.id, trigger, None);
        let first = storage
            .create_schedule_run(run(ScheduleRunTrigger::Tick))
            .await
            .unwrap();
        storage
            .create_secret(login(
                "mail",
                LoginDetails {
                    kept_until: Some(KeptUntil::Schedule {
                        schedule_id: schedule.id,
                    }),
                    ..LoginDetails::default()
                },
            ))
            .await
            .unwrap();
        let ended = async || storage.ended_secrets(Utc::now()).await.unwrap().len();
        assert_eq!(ended().await, 0, "its run is at work");
        storage
            .update_schedule_run(
                first.id,
                ScheduleRunUpdate {
                    state: Some(ScheduleRunState::Completed),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        // Nobody looks before the person runs it again by hand.
        storage
            .create_schedule_run(run(ScheduleRunTrigger::Manual))
            .await
            .unwrap();
        assert_eq!(ended().await, 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_login_ends_as_its_schedules_last_run_does() {
        use crate::model::{
            NewSchedule, NewScheduleRun, ScheduleCreator, ScheduleKind, ScheduleRunState,
            ScheduleRunTrigger, ScheduleRunUpdate, ScheduleStatus, SessionPolicy, UpdateSchedule,
        };
        use crate::store::{ScheduleStore, TopicStore};

        let _guard = with_managed_secret_key().await;
        // What is asked of a later moment ends the login for good, so the run
        // that never comes to be recorded has a store of its own.
        for its_run_is_recorded in [false, true] {
            let storage = SqliteStorage::in_memory().unwrap();
            let topic = storage.general_scope().await.unwrap();
            let schedule = storage
                .create_schedule(NewSchedule {
                    id: Uuid::new_v4(),
                    message: "send the report".into(),
                    status: ScheduleStatus::Active,
                    kind: ScheduleKind::OneShot,
                    expression: Utc::now().to_rfc3339(),
                    terms: Default::default(),
                    session_policy: SessionPolicy::Fresh {
                        topic_id: Some(topic.id),
                        agent_id: "gateway".into(),
                    },
                    creator: ScheduleCreator::User,
                    delivery_routing: json!({}),
                    gate: None,
                    script: None,
                    next_run_at: Some(Utc::now()),
                    last_run_at: None,
                    limits_handed_on: None,
                })
                .await
                .unwrap();
            storage
                .create_secret(login(
                    "mail",
                    LoginDetails {
                        kept_until: Some(KeptUntil::Schedule {
                            schedule_id: schedule.id,
                        }),
                        ..LoginDetails::default()
                    },
                ))
                .await
                .unwrap();
            let ended = async |after: i64| {
                let at = Utc::now() + chrono::Duration::seconds(after);
                !storage.ended_secrets(at).await.unwrap().is_empty()
            };
            assert!(!ended(120).await, "the schedule has yet to run");

            storage
                .update_schedule(
                    schedule.id,
                    UpdateSchedule {
                        status: Some(ScheduleStatus::Completed),
                        last_run_at: Some(Some(Utc::now())),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            assert!(!ended(0).await, "its last run is about to be recorded");
            if !its_run_is_recorded {
                assert!(ended(120).await, "and never was");
                continue;
            }

            let run = storage
                .create_schedule_run(NewScheduleRun::pending(
                    schedule.id,
                    ScheduleRunTrigger::Tick,
                    None,
                ))
                .await
                .unwrap();
            assert!(!ended(120).await, "its last run goes on");
            storage
                .update_schedule_run(
                    run.id,
                    ScheduleRunUpdate {
                        state: Some(ScheduleRunState::Completed),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            assert!(ended(0).await, "its last run is over");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_login_past_its_end_takes_no_value() {
        let _guard = with_managed_secret_key().await;
        let storage = SqliteStorage::in_memory().unwrap();
        let until = |at: DateTime<Utc>| LoginDetails {
            kept_until: Some(KeptUntil::Date { at }),
            ..LoginDetails::default()
        };
        let over = Utc::now() - chrono::Duration::seconds(1);
        let late = login("late", until(over));
        let id = late.id;
        let kept = storage
            .create_secret_answering(late, LoginAnswer::Separate)
            .await
            .unwrap();
        assert!(kept.is_none(), "it ended while its value was being kept");
        assert!(storage.get_secret(id).await.unwrap().is_none());

        let stored = storage
            .create_secret(login("mail", LoginDetails::default()))
            .await
            .unwrap();
        storage
            .set_secret_details(stored.id, "mail".into(), until(over), PERSON)
            .await
            .unwrap();
        let refused = storage
            .rotate_secret(
                stored.id,
                SecretRotation {
                    value: Some("another-password".into()),
                    value_replaced_elsewhere: false,
                    external_reference: None,
                    metadata: json!({}),
                },
                PERSON,
            )
            .await
            .unwrap_err();
        assert!(refused.to_string().contains("reached its end"), "{refused}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_edit_made_before_the_login_was_revoked_or_restored_is_refused() {
        let _guard = with_managed_secret_key().await;
        let storage = SqliteStorage::in_memory().unwrap();
        let mut read = storage
            .create_secret(login("mail", LoginDetails::default()))
            .await
            .unwrap();
        for revoke in [true, false] {
            let status = if revoke {
                storage.revoke_secret(read.id).await
            } else {
                storage.restore_secret(read.id).await
            };
            let now = status.unwrap();
            let edit = async |version| {
                storage
                    .set_secret_details_if_current(
                        read.id,
                        "post".into(),
                        LoginDetails::default(),
                        PERSON,
                        Some(version),
                    )
                    .await
            };
            let refused = edit(read.updated_at).await.unwrap_err();
            assert!(refused.to_string().contains("changed while"), "{refused}");
            read = edit(now.updated_at).await.unwrap();
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_login_asked_for_waits_until_it_is_settled_once() {
        use crate::store::{SessionStore, TopicStore};

        let _guard = with_managed_secret_key().await;
        let storage = SqliteStorage::in_memory().unwrap();
        let topic = storage.general_scope().await.unwrap();
        let session = storage
            .create_session(crate::fixtures::new_session(topic.id))
            .await
            .unwrap();
        let ask = |name: &str| NewLoginRequest {
            session_id: session.id,
            turn_id: None,
            agent_id: "post".into(),
            name: name.into(),
            purpose: "fetching mail".into(),
            material_kind: "password".into(),
            username: None,
            site: None,
            schedule_ids: Vec::new(),
            schedule_routing: Vec::new(),
        };
        let (mail, new) = storage
            .create_login_request(ask("mail"), None)
            .await
            .unwrap();
        assert!(new);
        // Two calls that ask at once are one box and one answer.
        assert_eq!(
            storage
                .create_login_request(ask(" Mail "), None)
                .await
                .unwrap(),
            (mail.clone(), false)
        );
        let (bank, _) = storage
            .create_login_request(ask("bank"), None)
            .await
            .unwrap();
        assert_eq!(mail.state, LoginRequestState::Waiting);
        let separate = login("MAIL", LoginDetails::default());
        let id = separate.id;
        assert!(
            storage
                .create_secret_answering(separate, LoginAnswer::Separate)
                .await
                .unwrap()
                .is_none()
        );
        assert!(storage.get_secret(id).await.unwrap().is_none());
        assert_eq!(
            storage
                .waiting_login_requests(Some(session.id))
                .await
                .unwrap(),
            [mail.clone(), bank.clone()]
        );
        assert!(
            storage
                .waiting_login_requests(Some(Uuid::new_v4()))
                .await
                .unwrap()
                .is_empty()
        );

        let stored = storage
            .create_secret(login("mail", LoginDetails::default()))
            .await
            .unwrap();
        let settled = storage
            .settle_login_request(mail.id, Some(&stored), None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(settled.state, LoginRequestState::Stored);
        assert_eq!(settled.secret_id, Some(stored.id));
        assert!(settled.settled_at.is_some());
        assert_eq!(
            storage
                .settle_login_request(mail.id, None, None)
                .await
                .unwrap(),
            None,
            "a second answer changes nothing"
        );
        let declined = storage
            .settle_login_request(bank.id, None, None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(declined.state, LoginRequestState::Declined);
        let record = crate::store::AuditStore::list_audit_events(&storage)
            .await
            .unwrap()
            .into_iter()
            .find(|event| event.event_kind == "login_request_declined")
            .unwrap();
        assert!(record.metadata["stored_as"].is_null(), "{record:?}");
        let late = login("another", LoginDetails::default());
        let id = late.id;
        assert!(
            storage
                .create_secret_answering(late, LoginAnswer::Requested(bank.id))
                .await
                .unwrap()
                .is_none()
        );
        assert!(storage.get_secret(id).await.unwrap().is_none());
        assert_eq!(storage.pending_login_answers().await.unwrap().len(), 2);
        storage.finish_login_answer(mail.id).await.unwrap();
        assert_eq!(
            storage.pending_login_answers().await.unwrap(),
            [(declined, String::from("bank"))]
        );
        assert!(
            storage
                .waiting_login_requests(None)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn forgetting_administrator_commands_after_a_rename_ends_only_the_matching_uses() {
        use crate::model::{NewApprovalRequest, SessionQuestionDecision};
        use crate::store::{ApprovalStore, SessionStore, TopicStore};
        use swage_protocol::client::question::{
            AnswerScope, QuestionOwner, QuestionPlace, RememberedAnswer,
        };
        use swage_protocol::client::resource::{AdministratorCommand, Resource};

        let _guard = with_managed_secret_key().await;
        let storage = SqliteStorage::in_memory().unwrap();
        let topic = storage.general_scope().await.unwrap();
        let session = storage
            .create_session(crate::fixtures::new_session(topic.id))
            .await
            .unwrap();
        let place = QuestionPlace {
            session_id: session.id,
            ..Default::default()
        };
        let other = storage
            .create_secret(login("Other", LoginDetails::default()))
            .await
            .unwrap();
        let lab = storage
            .create_secret(login("Lab", LoginDetails::default()))
            .await
            .unwrap();
        let mut calls = Vec::new();
        for (login, host, arg, wider) in [
            (&lab, "desk", "a", false),
            (&lab, "desk", "a", false),
            (&lab, "desk", "b", false),
            (&lab, "desk", "c", true),
            (&lab, "desk", "d", true),
            (&lab, "server", "a", true),
            (&other, "desk", "a", true),
        ] {
            let command = vec!["/bin/echo".to_owned(), arg.to_owned()];
            let arguments = json!({"machine": host, "login": format!("login:{}", login.name), "command": command});
            let subject = QuestionSubject::for_resource(&Resource::here(
                ResourceItem::AdministratorCommand {
                    call: Box::new(AdministratorCommand {
                        destination: Some(host.into()),
                        login: Some(login.name.clone()),
                        login_id: Some(login.id),
                        times_marked: Some(login.times_marked),
                        command,
                        digest: None,
                        script: None,
                    }),
                },
            ));
            let question = storage
                .create_approval(NewApprovalRequest {
                    owner: QuestionOwner::Session(session.id),
                    agent_id: session.agent_id.clone(),
                    alternatives: subject.alternatives(),
                    offered: subject.offered_scopes(&place),
                    subject: subject.clone(),
                    tool_name: Some("administrator_command".into()),
                    tool_arguments: Some(arguments),
                    hook_name: None,
                    prompt: "Run as administrator?".into(),
                    context: None,
                    timeout_at: None,
                    timeout_policy: Default::default(),
                    place: Some(place.clone()),
                })
                .await
                .unwrap();
            let selected = if wider {
                &question.alternatives[0]
            } else {
                &subject
            };
            let scope = AnswerScope::Session;
            let answer = RememberedAnswer::given(selected.clone(), scope, &place).unwrap();
            storage
                .decide_session_question(
                    session.id,
                    question.id,
                    SessionQuestionDecision::Allow {
                        alternative: wider.then_some(0),
                        scope,
                        remember: vec![answer],
                        reason: None,
                    },
                )
                .await
                .unwrap();
            calls.push((subject, question.tool_name.zip(question.tool_arguments)));
        }

        storage
            .set_secret_details(lab.id, "lab".into(), lab.details, PERSON)
            .await
            .unwrap();
        let kept = storage.remembered_answers(place).await.unwrap();
        assert_eq!(kept.len(), 5);
        for answer in kept {
            let resource = answer.answer.subject.resource().unwrap();
            let ResourceItem::AdministratorCommand { call } = resource.item else {
                panic!("expected an administrator permission");
            };
            if call.login_id == Some(other.id) {
                continue;
            }
            assert_eq!(call.login.as_deref(), Some("lab"));
            if call.destination.as_deref() == Some("desk")
                && (call.allows_any_command() || call.command[1] == "a")
            {
                storage
                    .forget_answer(answer.id, "test", None)
                    .await
                    .unwrap();
            }
        }
        let mut taken = Vec::new();
        for (mut subject, call) in calls {
            // The original spelling in the tool arguments still resolves
            // to this login, now shown by its new name.
            if let QuestionSubject::Resource { resource } = &mut subject
                && let ResourceItem::AdministratorCommand { call } = &mut resource.item
                && call.login_id == Some(lab.id)
            {
                call.login = Some("lab".into());
            }
            let used = storage
                .use_answer(vec![session.id], None, None, subject, call, vec![])
                .await
                .unwrap();
            taken.push(used.is_some());
        }
        assert_eq!(taken, [false, false, true, false, false, true, true]);
    }

    /// A question put before a login was renamed is remembered under the name
    /// it had then, beside an answer that names it as it is now.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_login_can_be_renamed_whatever_names_its_answers_were_given_under() {
        use crate::store::ApprovalStore;
        use swage_protocol::client::question::{RememberedAnswer, RememberedFor};

        let _guard = with_managed_secret_key().await;
        let storage = SqliteStorage::in_memory().unwrap();
        let details = LoginDetails {
            waits_for_yes: true,
            ..LoginDetails::default()
        };
        let stored = storage
            .create_secret(login("mail", details.clone()))
            .await
            .unwrap();
        for name in ["mail", "post"] {
            storage
                .remember_answer(
                    RememberedAnswer {
                        subject: QuestionSubject::Resource {
                            resource: swage_protocol::client::resource::Resource::here(
                                ResourceItem::Login {
                                    name: name.into(),
                                    id: Some(stored.id),
                                },
                            ),
                        },
                        remembered_for: RememberedFor::Everywhere,
                        leaves_out: Vec::new(),
                    },
                    None,
                )
                .await
                .unwrap();
        }
        let changed = LoginDetails {
            purpose: Some("reading the post".into()),
            ..details
        };
        let renamed = storage
            .set_secret_details(stored.id, "letters".into(), changed.clone(), PERSON)
            .await
            .unwrap();
        assert_eq!(
            (renamed.name.as_str(), renamed.details),
            ("letters", changed)
        );
        let answers = storage.every_remembered_answer().await.unwrap();
        assert_eq!(answers.len(), 1, "{answers:?}");
        let QuestionSubject::Resource { resource } = &answers[0].answer.subject else {
            panic!("{answers:?}");
        };
        assert_eq!(resource.to_string(), "login:letters");
    }
}
