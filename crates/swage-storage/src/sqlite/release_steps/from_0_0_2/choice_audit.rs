//! The carry writes before the gateway has populated the store's masking
//! set. Read the release's active values once, only for an actual rewrite.
//! If any cannot be read, withhold the names rather than guess what is safe.

use rusqlite::{Connection, params};
use serde_json::{Value, json};
use swage_core::secret_masking::{REDACTED_SECRET, mask_record_text};

use super::{Chosen, DataRoot, Failure};
use crate::sqlite::secret::ManagedSecretEncryptor;

#[derive(Default)]
pub(super) struct Audit {
    values: std::cell::OnceCell<Option<Vec<String>>>,
}

impl Audit {
    pub(super) fn record(
        &self,
        conn: &Connection,
        root: &dyn DataRoot,
        saved: &Chosen,
        key: Option<&str>,
        summary: &str,
    ) -> Result<(), Failure> {
        let values = self.values.get_or_init(|| registered_values(conn, root));
        let mask = |name: &str| {
            let Some(values) = values else {
                return REDACTED_SECRET.to_owned();
            };
            let mut text = name.to_owned();
            mask_record_text(&mut text, values);
            text
        };
        // These two releases have identical schemas. The store cannot say
        // which release last wrote the choice.
        let metadata = json!({
            "source_schema": "0.0.2",
            "saved_choice": mask(&saved.choice),
            "model_key": key.map(mask),
            "queued_id": saved.queued,
        });
        conn.execute(
            "INSERT INTO audit_events
                (id, session_id, entity_kind, entity_id, event_kind, summary, metadata_json, created_at)
             VALUES (?1, ?2, 'session', ?2, 'model_choice_carried', ?3, ?4, ?5)",
            params![
                uuid::Uuid::new_v4().to_string(),
                saved.session,
                summary,
                metadata.to_string(),
                chrono::Utc::now().to_rfc3339(),
            ],
        )?;
        Ok(())
    }
}

// The release kept file and environment references beside the encrypted
// values. Read managed values after the step has carried their key sources.
fn registered_values(conn: &Connection, root: &dyn DataRoot) -> Option<Vec<String>> {
    let mut statement = conn
        .prepare(
            "SELECT backend_kind, external_reference, metadata_json,
                algorithm, key_source, nonce_b64, ciphertext_b64
         FROM secrets LEFT JOIN managed_secret_values ON secret_id = secrets.id
         WHERE status = 'active'",
        )
        .ok()?;
    let mut rows = statement.query([]).ok()?;
    let mut values = Vec::new();
    while let Some(row) = rows.next().ok()? {
        let value = match row.get::<_, String>(0).ok()?.as_str() {
            "managed" => {
                let key = root.managed_secret_key().ok()??;
                ManagedSecretEncryptor::from_encoded(&key)
                    .ok()?
                    .decrypt_value(
                        &row.get::<_, String>(3).ok()?,
                        &row.get::<_, String>(4).ok()?,
                        &row.get::<_, String>(5).ok()?,
                        &row.get::<_, String>(6).ok()?,
                    )
                    .ok()?
            }
            "env" => std::env::var(row.get::<_, String>(1).ok()?).ok()?,
            "file" => {
                let path = row.get::<_, String>(1).ok()?;
                if !std::fs::metadata(&path).ok()?.is_file() {
                    return None;
                }
                let contents = std::fs::read_to_string(path).ok()?;
                let metadata =
                    serde_json::from_str::<Value>(&row.get::<_, String>(2).ok()?).ok()?;
                match &metadata["json_pointer"] {
                    Value::Null => contents.trim().to_owned(),
                    Value::String(pointer) if pointer.starts_with('/') => {
                        let document = serde_json::from_str::<Value>(&contents).ok()?;
                        match document.pointer(pointer)? {
                            Value::String(text) => text.clone(),
                            other => other.to_string(),
                        }
                    }
                    _ => return None,
                }
            }
            _ => return None,
        };
        if !value.is_empty() {
            values.push(value);
        }
    }
    Some(values)
}
