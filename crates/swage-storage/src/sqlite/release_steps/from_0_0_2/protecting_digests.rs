//! The stored digests 0.0.2 and 0.0.3 took with SHA-256 that protect
//! something, taken again with SHA-384 as the next form checks them.
//!
//! - A tool call's compact replay (`tool_calls.model_result`) records the
//!   digest of the whole model-facing result its preview opens, and a stored
//!   result replaces the preview only where its digest is that one. The
//!   release recorded it as `sha256`; the next form records `sha384`
//!   ([`swage_core::replay_digest`]). Each is taken again from the text it
//!   was taken of, found by its release digest among the call's stored
//!   result, that result with credential patterns masked as the gateway
//!   masks a result before it digests it, and the preview where it is the
//!   whole result. A replay whose text is none of these — one masked by
//!   patterns this build no longer masks alike — is given no digest, so its
//!   whole result is never replayed in place of its preview.
//! - A managed secret's `key_source` names the key it was encrypted with by
//!   a fingerprint of that key, and a row is decrypted only under the key
//!   it names. The step reads the key from the data root, and gives each
//!   row the release fingerprinted with it the next form's fingerprint of
//!   the same key. A row under another key, or any row where the data root
//!   holds no key, is marked unconfirmed with the release's `key_source`
//!   kept after the mark: it is then read with whichever key is current
//!   where the cipher authenticates it, so restoring the right key after the
//!   carry still reads it.
//! - A workflow journal entry's `args_hash` is the hash a replayed call must
//!   match before the entry's recorded result answers it. Each is taken
//!   again from the entry's stored request, or from that request without the
//!   fields the gateway adds when it records an agent call
//!   (`provider_route`, `catalogue_model`, `admission_refused`), whichever
//!   has the release's hash. An entry neither has is given no hash, so a
//!   replay never takes its recorded result.

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use std::sync::LazyLock;

use rusqlite::{Connection, params};
use sha2::{Digest, Sha256};
use swage_core::CompactToolReplay;
use swage_safety::LeakDetector;

use super::super::super::carry::Failure;
use super::super::super::secret::{MANAGED_SECRET_KEY_ENV, UNCONFIRMED_KEY_SOURCE, key_source_of};
use super::super::DataRoot;

/// Take the release's protecting digests again in the next form.
pub(super) fn take_again(conn: &Connection, data_root: &dyn DataRoot) -> Result<(), Failure> {
    take_replay_digests_again(conn)?;
    take_key_fingerprints_again(conn, data_root)?;
    take_journal_hashes_again(conn)
}

/// The lowercase hex SHA-256 of `bytes`, as the release took it.
fn release_digest(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The built-in credential patterns, as the gateway masks a tool result with
/// them before it digests the model-facing form.
static DETECTOR: LazyLock<LeakDetector> = LazyLock::new(LeakDetector::default);

/// A tool call whose model replay may be a compact envelope.
struct StoredReplay {
    id: String,
    session: Option<String>,
    result: Option<String>,
    model_result: String,
}

fn take_replay_digests_again(conn: &Connection) -> Result<(), Failure> {
    let mut statement = conn.prepare(
        "SELECT tool_calls.id, threads.session_id, tool_calls.result, tool_calls.model_result
         FROM tool_calls
         LEFT JOIN turns ON turns.id = tool_calls.turn_id
         LEFT JOIN threads ON threads.id = turns.thread_id
         WHERE tool_calls.model_result LIKE '%\"sha256\"%'
         ORDER BY tool_calls.id",
    )?;
    let stored = statement
        .query_map([], |row| {
            Ok(StoredReplay {
                id: row.get(0)?,
                session: row.get(1)?,
                result: row.get(2)?,
                model_result: row.get(3)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;

    let mut taken_again = 0_usize;
    for call in stored {
        // An approval account can precede the single-line envelope.
        let (account, envelope) = match call.model_result.rsplit_once('\n') {
            Some((account, envelope)) => (Some(account), envelope),
            None => (None, call.model_result.as_str()),
        };
        let Ok(serde_json::Value::Object(mut fields)) = serde_json::from_str(envelope) else {
            continue;
        };
        let Some(serde_json::Value::String(released)) = fields.remove("sha256") else {
            continue;
        };
        let truncated = fields
            .get("truncated")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(true);
        let preview = fields
            .get("preview")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);
        let masked = call.result.as_deref().map(|result| DETECTOR.scan(result));
        let whole = [
            call.result.as_deref(),
            masked.as_deref(),
            preview.as_deref().filter(|_| !truncated),
        ];
        let digest = whole
            .into_iter()
            .flatten()
            .find(|text| release_digest(text.as_bytes()) == released)
            .map(swage_core::replay_digest);
        fields.insert(
            "sha384".into(),
            serde_json::Value::String(digest.clone().unwrap_or_default()),
        );
        let Ok(replay) = serde_json::from_value::<CompactToolReplay>(fields.into()) else {
            continue;
        };
        let envelope = replay.to_stable_json();
        let model_result = match account {
            Some(account) => format!("{account}\n{envelope}"),
            None => envelope,
        };
        conn.execute(
            "UPDATE tool_calls SET model_result = ?2 WHERE id = ?1",
            params![call.id, model_result],
        )?;
        if digest.is_some() {
            taken_again += 1;
        } else {
            record(
                conn,
                call.session.as_deref(),
                "tool_call",
                &call.id,
                "replay_digest_carried",
                "the digest of this call's whole result could not be taken again from what the store kept, so its whole result is never replayed in place of its preview",
                serde_json::json!({ "release_sha256": released }),
            )?;
        }
    }
    if taken_again > 0 {
        record(
            conn,
            None,
            "store",
            "tool_calls",
            "replay_digest_carried",
            &format!(
                "{taken_again} tool call replays took their whole result's digest again with SHA-384"
            ),
            serde_json::json!({ "taken_again": taken_again }),
        )?;
    }
    Ok(())
}

fn take_key_fingerprints_again(conn: &Connection, data_root: &dyn DataRoot) -> Result<(), Failure> {
    let mut statement =
        conn.prepare("SELECT secret_id, key_source FROM managed_secret_values ORDER BY secret_id")?;
    let held = statement
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    if held.is_empty() {
        return Ok(());
    }
    // The data root's key, where it holds one that could encrypt a secret.
    let key = data_root
        .managed_secret_key()
        .map_err(Failure)?
        .and_then(|encoded| BASE64.decode(encoded.trim()).ok())
        .filter(|key| key.len() == 32);
    let confirmed = key.as_deref().map(|key| {
        let released = format!(
            "env:{MANAGED_SECRET_KEY_ENV}:{}",
            &release_digest(key)[..16]
        );
        (released, key_source_of(key))
    });

    for (secret, released) in held {
        let (key_source, summary) = match &confirmed {
            Some((of_key, current)) if *of_key == released => (
                current.clone(),
                "the managed secret names its key by the key's SHA-384 fingerprint",
            ),
            _ => (
                format!("{UNCONFIRMED_KEY_SOURCE}{released}"),
                "the data root's key is not the one the managed secret names, so the secret is read with whichever key its cipher accepts",
            ),
        };
        conn.execute(
            "UPDATE managed_secret_values SET key_source = ?2 WHERE secret_id = ?1",
            params![secret, key_source],
        )?;
        record(
            conn,
            None,
            "secret",
            &secret,
            "managed_secret_key_source_carried",
            summary,
            serde_json::json!({ "release_key_source": released, "key_source": key_source }),
        )?;
    }
    Ok(())
}

/// The fields the gateway adds to an agent call's request when it records
/// the entry, after hashing the request the script made.
const RECORDED_AGENT_CALL_FIELDS: [&str; 3] =
    ["provider_route", "catalogue_model", "admission_refused"];

fn take_journal_hashes_again(conn: &Connection) -> Result<(), Failure> {
    let mut statement =
        conn.prepare("SELECT id, args_hash, request_json FROM workflow_journal ORDER BY id")?;
    let entries = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;

    let mut taken_again = 0_usize;
    for (id, released, request) in entries {
        let request: Option<serde_json::Value> = serde_json::from_str(&request).ok();
        let as_made = request.clone().map(|mut request| {
            if let Some(fields) = request.as_object_mut() {
                for field in RECORDED_AGENT_CALL_FIELDS {
                    fields.remove(field);
                }
            }
            request
        });
        let hash = [request, as_made]
            .into_iter()
            .flatten()
            .find(|request| release_digest(&swage_core::canonical_json_bytes(request)) == released)
            .map(|request| swage_core::journal_args_hash(&request));
        conn.execute(
            "UPDATE workflow_journal SET args_hash = ?2 WHERE id = ?1",
            params![id, hash.clone().unwrap_or_default()],
        )?;
        if hash.is_some() {
            taken_again += 1;
        } else {
            record(
                conn,
                None,
                "workflow_journal",
                &id,
                "journal_hash_carried",
                "the hash of this entry's request could not be taken again from what the store kept, so a replay never takes its recorded result",
                serde_json::json!({ "release_args_hash": released }),
            )?;
        }
    }
    if taken_again > 0 {
        record(
            conn,
            None,
            "store",
            "workflow_journal",
            "journal_hash_carried",
            &format!(
                "{taken_again} workflow journal entries took their request's hash again with SHA-384"
            ),
            serde_json::json!({ "taken_again": taken_again }),
        )?;
    }
    Ok(())
}

/// Record what the step decided about the row `entity_id` of `entity_kind`.
fn record(
    conn: &Connection,
    session: Option<&str>,
    entity_kind: &str,
    entity_id: &str,
    event_kind: &str,
    summary: &str,
    metadata: serde_json::Value,
) -> Result<(), Failure> {
    let mut metadata = metadata;
    metadata["carried_from"] = "0.0.2".into();
    conn.execute(
        "INSERT INTO audit_events
             (id, session_id, entity_kind, entity_id, event_kind, summary, metadata_json, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            uuid::Uuid::new_v4().to_string(),
            session,
            entity_kind,
            entity_id,
            event_kind,
            summary,
            metadata.to_string(),
            chrono::Utc::now().to_rfc3339(),
        ],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
    use swage_config::ResolvedConfig;
    use swage_core::ScopeLocation;

    use super::super::super::super::SqliteStorage;
    use super::super::super::{DataRoot, made_by_release};
    use super::release_digest;

    const KEY: [u8; 32] = [7; 32];

    /// A credential in a spelling the built-in patterns mask.
    const SECRET_SPELLING: &str = "sk-ant-api03-abcdefghijklmnopqrstuvwxyz0123456789ABCD";

    /// A data root that offers no model and keeps the managed secret key
    /// `KEY`.
    struct KeepsKey;

    impl DataRoot for KeepsKey {
        fn catalogue_config(&self, _: &ScopeLocation, _: &str) -> Result<ResolvedConfig, String> {
            Ok(ResolvedConfig::default())
        }

        fn managed_secret_key(&self) -> Result<Option<String>, String> {
            Ok(Some(BASE64.encode(KEY)))
        }

        fn skill_bundle_digests(
            &self,
            _: &str,
        ) -> Result<Option<super::super::super::SkillBundleDigests>, String> {
            Ok(None)
        }
    }

    /// A compact replay envelope as the release stored it.
    fn release_envelope(whole: &str, preview: &str, digest_of: &str) -> String {
        serde_json::json!({
            "kind": "tool_result",
            "bytes": whole.len(),
            "sha256": release_digest(digest_of.as_bytes()),
            "truncated": preview.len() < whole.len(),
            "preview": preview,
            "is_error": false,
        })
        .to_string()
    }

    fn rows() -> String {
        let whole = "a".repeat(40);
        let secret_result = format!("{} {SECRET_SPELLING}", "a".repeat(30));
        let masked = super::DETECTOR.scan(&secret_result);
        assert_ne!(
            masked, secret_result,
            "the pattern is one the detector masks"
        );
        let other = format!("{}[REDACTED]", "a".repeat(30));
        let calls = [
            // The stored result is the whole result.
            (
                "from-result",
                whole.clone(),
                release_envelope(&whole, &whole[..10], &whole),
            ),
            // An approval account precedes the envelope.
            (
                "with-account",
                whole.clone(),
                format!(
                    "Approved by the person.\n{}",
                    release_envelope(&whole, &whole[..10], &whole)
                ),
            ),
            // The preview is the whole model-facing result.
            (
                "from-preview",
                "kept apart".into(),
                release_envelope("short", "short", "short"),
            ),
            // The model-facing result is the stored result with a credential masked.
            (
                "masked",
                secret_result.clone(),
                release_envelope(&masked, &masked[..10], &masked),
            ),
            // The model-facing result is no text this build can take from the store.
            (
                "unmatched",
                whole.clone(),
                release_envelope(&other, &other[..10], &other),
            ),
            // Not an envelope at all.
            ("plain", whole.clone(), "a plain result".into()),
        ];
        let mut rows = String::from(
            "INSERT INTO topics (id, name, is_general, slug, created_at, updated_at)
             VALUES ('topic-general', 'general', 1, 'general', '2026-12-01T09:00:00Z', '2026-12-01T09:00:00Z');
             INSERT INTO sessions (id, topic_id, agent_id, created_at, updated_at)
             VALUES ('session-1', 'topic-general', 'agent-1', '2026-12-01T09:01:00Z', '2026-12-01T09:01:00Z');
             INSERT INTO threads (id, session_id, agent_id, created_at, updated_at)
             VALUES ('thread-1', 'session-1', 'agent-1', '2026-12-01T09:01:00Z', '2026-12-01T09:01:00Z');
             INSERT INTO turns (id, thread_id, agent_id, state, created_at)
             VALUES ('turn-1', 'thread-1', 'agent-1', 'completed', '2026-12-01T09:02:00Z');
            ",
        );
        for (position, (id, result, model_result)) in calls.iter().enumerate() {
            rows.push_str(&format!(
                "INSERT INTO tool_calls (id, turn_id, call_id, tool, arguments, agent_id, result, status, model_result, position, created_at)
                 VALUES ('{id}', 'turn-1', 'call-{id}', 'shell', '{{}}', 'agent-1', '{result}', 'success', '{}', {position}, '2026-12-01T09:03:00Z');\n",
                model_result.replace('\'', "''"),
            ));
        }
        let fingerprint = |key: &[u8]| {
            format!(
                "env:SWAGE_MANAGED_SECRET_KEY:{}",
                &release_digest(key)[..16]
            )
        };
        for (id, key_source) in [
            ("under-key", fingerprint(&KEY)),
            ("under-other-key", fingerprint(&[9; 32])),
        ] {
            rows.push_str(&format!(
                "INSERT INTO secrets (id, name, material_kind, owner_kind, backend_kind, scope_kind, reference, metadata_json, status, created_at, updated_at)
                 VALUES ('{id}', '{id}', 'api_key', 'operator', 'managed', 'global', 'secret://{id}', '{{}}', 'active', '2026-12-01T09:00:00Z', '2026-12-01T09:00:00Z');
                 INSERT INTO managed_secret_values (secret_id, algorithm, key_source, nonce_b64, ciphertext_b64, updated_at)
                 VALUES ('{id}', 'aes256-gcm-siv-v1', '{key_source}', 'bm9uY2U=', 'Y2lwaGVy', '2026-12-01T09:00:00Z');\n"
            ));
        }
        rows.push_str(
            "INSERT INTO workflow_runs (id, topic_id, source_hash, args_json, budget_json, state, engine_version, created_at,
                                        dispatch_bound_agent_ids_json, dispatch_bound_task_definition_ids_json, models_json)
             VALUES ('run-1', 'topic-general', 'source', '{}', '{}', 'completed', 'engine', '2026-12-01T09:04:00Z', '[]', '[]', '{}');\n",
        );
        let release_hash = |request: &serde_json::Value| {
            release_digest(&swage_core::canonical_json_bytes(request))
        };
        let as_made = serde_json::json!({"prompt": "draft", "max_attempts": 1});
        let mut as_recorded = as_made.clone();
        as_recorded["provider_route"] = "house".into();
        as_recorded["catalogue_model"] = "house/large".into();
        for (seq, (id, kind, hash, request)) in [
            (
                "as-hashed",
                "timer",
                release_hash(&serde_json::json!({"ms": 5})),
                serde_json::json!({"ms": 5}),
            ),
            (
                "augmented",
                "agent_call",
                release_hash(&as_made),
                as_recorded,
            ),
            (
                "unhashed",
                "timer",
                "test".to_owned(),
                serde_json::json!({"ms": 9}),
            ),
        ]
        .into_iter()
        .enumerate()
        {
            rows.push_str(&format!(
                "INSERT INTO workflow_journal (id, run_id, seq, kind, status, args_hash, request_json, started_at)
                 VALUES ('{id}', 'run-1', {seq}, '{kind}', 'completed', '{hash}', '{request}', '2026-12-01T09:05:00Z');\n"
            ));
        }
        rows
    }

    /// A data root that holds no managed secret key.
    struct HoldsNoKey;

    impl DataRoot for HoldsNoKey {
        fn catalogue_config(&self, _: &ScopeLocation, _: &str) -> Result<ResolvedConfig, String> {
            Ok(ResolvedConfig::default())
        }

        fn managed_secret_key(&self) -> Result<Option<String>, String> {
            Ok(None)
        }

        fn skill_bundle_digests(
            &self,
            _: &str,
        ) -> Result<Option<super::super::super::SkillBundleDigests>, String> {
            Ok(None)
        }
    }

    /// Carried with no key, every secret keeps the release's `key_source`
    /// behind the unconfirmed mark, so the key restored later still reads it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_secret_carried_without_its_key_stays_readable_by_it() {
        let (_directory, path) = made_by_release::store("0.0.2", &rows());

        let storage = SqliteStorage::open_in_data_root(&path, &HoldsNoKey)
            .expect("a 0.0.2 store carries forward and opens");

        let key_sources: Vec<String> = storage
            .with_conn(|conn| {
                conn.prepare("SELECT key_source FROM managed_secret_values ORDER BY secret_id")?
                    .query_map([], |row| row.get(0))?
                    .collect::<Result<Vec<_>, _>>()
            })
            .await
            .unwrap();
        assert_eq!(
            key_sources,
            [&KEY[..], &[9; 32]].map(|key| format!(
                "{}env:SWAGE_MANAGED_SECRET_KEY:{}",
                super::UNCONFIRMED_KEY_SOURCE,
                &release_digest(key)[..16]
            ))
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_release_store_takes_its_protecting_digests_again_with_sha_384() {
        let (_directory, path) = made_by_release::store("0.0.2", &rows());

        let storage = SqliteStorage::open_in_data_root(&path, &KeepsKey)
            .expect("a 0.0.2 store carries forward and opens");

        let (replays, key_sources, journal, recorded) = storage
            .with_conn(|conn| {
                let pairs = |query: &str| {
                    conn.prepare(query)?
                        .query_map([], |row| {
                            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                        })?
                        .collect::<Result<Vec<_>, _>>()
                };
                Ok((
                    pairs("SELECT id, model_result FROM tool_calls ORDER BY id")?,
                    pairs("SELECT secret_id, key_source FROM managed_secret_values ORDER BY secret_id")?,
                    pairs("SELECT id, args_hash FROM workflow_journal ORDER BY seq")?,
                    pairs(
                        "SELECT entity_id, summary FROM audit_events
                         WHERE event_kind IN ('replay_digest_carried', 'managed_secret_key_source_carried',
                                              'journal_hash_carried')
                         ORDER BY entity_id",
                    )?,
                ))
            })
            .await
            .unwrap();

        let digest_of = |id: &str| {
            let stored = &replays.iter().find(|(call, _)| call == id).unwrap().1;
            let envelope = stored.rsplit_once('\n').map_or(stored.as_str(), |(_, e)| e);
            assert!(!envelope.contains("sha256"), "{id}: {envelope}");
            serde_json::from_str::<swage_core::CompactToolReplay>(envelope)
                .unwrap_or_else(|error| panic!("{id}: {error}"))
                .sha384
        };
        let whole = "a".repeat(40);
        assert_eq!(digest_of("from-result"), swage_core::replay_digest(&whole));
        assert_eq!(digest_of("with-account"), swage_core::replay_digest(&whole));
        assert!(
            replays.iter().any(|(call, stored)| call == "with-account"
                && stored.starts_with("Approved by the person.\n")),
            "the account is kept before the envelope"
        );
        assert_eq!(
            digest_of("from-preview"),
            swage_core::replay_digest("short")
        );
        let masked = super::DETECTOR.scan(&format!("{} {SECRET_SPELLING}", "a".repeat(30)));
        assert_eq!(digest_of("masked"), swage_core::replay_digest(&masked));
        assert_eq!(
            digest_of("unmatched"),
            "",
            "no text the store kept has the digest"
        );
        assert!(replays.contains(&("plain".into(), "a plain result".into())));

        let current = super::key_source_of(&KEY);
        assert_eq!(key_sources[0], ("under-key".into(), current));
        assert_eq!(
            key_sources[1].1,
            format!(
                "{}env:SWAGE_MANAGED_SECRET_KEY:{}",
                super::UNCONFIRMED_KEY_SOURCE,
                &release_digest(&[9; 32])[..16]
            ),
            "a row under another key is marked unconfirmed, keeping the release's fingerprint"
        );

        assert_eq!(
            journal,
            [
                (
                    "as-hashed".to_owned(),
                    swage_core::journal_args_hash(&serde_json::json!({"ms": 5}))
                ),
                (
                    "augmented".to_owned(),
                    swage_core::journal_args_hash(
                        &serde_json::json!({"prompt": "draft", "max_attempts": 1})
                    )
                ),
                ("unhashed".to_owned(), String::new()),
            ],
            "each entry's hash is taken again from the request the script made"
        );

        assert_eq!(
            recorded
                .iter()
                .map(|(entity, _)| entity.as_str())
                .collect::<Vec<_>>(),
            [
                "tool_calls",
                "under-key",
                "under-other-key",
                "unhashed",
                "unmatched",
                "workflow_journal"
            ],
            "each row decided, and the count taken again"
        );
    }
}
