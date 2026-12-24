use aes_gcm_siv::{
    Aes256GcmSiv, Nonce,
    aead::{Aead, KeyInit},
};
use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use chrono::{DateTime, Utc};
use rusqlite::{Connection, params};
use sha2::{Digest, Sha384};
use std::fmt::Write as _;
use uuid::Uuid;

use swage_core::StorageError;

use crate::model::{
    AGENT_OWNER, NewSecretRecord, PERSON_OWNER, SecretChangeMaker, SecretRecord, SecretRotation,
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
    })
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

#[async_trait]
impl SecretStore for SqliteStorage {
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

    async fn create_secret(&self, secret: NewSecretRecord) -> Result<SecretRecord, StorageError> {
        self.with_conn(move |conn| {
            conn.execute_batch("BEGIN IMMEDIATE")?;
            let result = create_secret_record(conn, secret);
            match result {
                Ok(record) => {
                    conn.execute_batch("COMMIT")?;
                    Ok(record)
                }
                Err(error) => {
                    let _ = conn.execute_batch("ROLLBACK");
                    Err(error)
                }
            }
        })
        .await
    }

    async fn list_secrets(&self) -> Result<Vec<SecretRecord>, StorageError> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, name, material_kind, owner_kind, backend_kind, scope_kind, scope_id,
                        reference, external_reference, metadata_json, status, created_at, updated_at, revoked_at
                 FROM secrets
                 ORDER BY created_at DESC, id DESC",
            )?;
            let rows = stmt.query_map([], row_to_secret)?;
            rows.collect()
        })
        .await
    }

    async fn get_secret(&self, id: Uuid) -> Result<Option<SecretRecord>, StorageError> {
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT id, name, material_kind, owner_kind, backend_kind, scope_kind, scope_id,
                        reference, external_reference, metadata_json, status, created_at, updated_at, revoked_at
                 FROM secrets
                 WHERE id = ?1",
            )?;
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
            conn.execute_batch("BEGIN IMMEDIATE")?;
            let result = (|| -> Result<SecretRecord, rusqlite::Error> {
                conn.execute(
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
                if conn.changes() == 0 {
                    return Err(rusqlite::Error::QueryReturnedNoRows);
                }

                if let Some(value) = rotation.value.as_deref() {
                    store_managed_secret_value(conn, id, value, &now_str)?;
                    if !maker.by_agent {
                        make_the_persons(conn, id, maker)?;
                    }
                }

                let mut stmt = conn.prepare(
                    "SELECT id, name, material_kind, owner_kind, backend_kind, scope_kind, scope_id,
                            reference, external_reference, metadata_json, status, created_at, updated_at, revoked_at
                     FROM secrets
                     WHERE id = ?1",
                )?;
                stmt.query_row(params![id.to_string()], row_to_secret)
            })();
            match result {
                Ok(record) => {
                    conn.execute_batch("COMMIT")?;
                    Ok(record)
                }
                Err(error) => {
                    let _ = conn.execute_batch("ROLLBACK");
                    Err(error)
                }
            }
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
            let mut stmt = conn.prepare(
                "SELECT id, name, material_kind, owner_kind, backend_kind, scope_kind, scope_id,
                        reference, external_reference, metadata_json, status, created_at, updated_at, revoked_at
                 FROM secrets
                 WHERE id = ?1",
            )?;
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
            let mut stmt = conn.prepare(
                "SELECT id, name, material_kind, owner_kind, backend_kind, scope_kind, scope_id,
                        reference, external_reference, metadata_json, status, created_at, updated_at, revoked_at
                 FROM secrets
                 WHERE id = ?1",
            )?;
            stmt.query_row(params![id.to_string()], row_to_secret)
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
}
