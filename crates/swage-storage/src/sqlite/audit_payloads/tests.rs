use base64::{Engine as _, engine::general_purpose::STANDARD};
use chrono::{Duration, Utc};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    AuditEventFilter, AuditStore, DeliveryStore, NewAuditEvent, NewDeliveryRecord, SecretStore,
    SessionStore, SqliteStorage, TopicStore, fixtures::new_session,
};

use super::MIN_PAYLOAD_BYTES;

fn event(id: &str, session_id: Option<Uuid>, metadata: Value) -> NewAuditEvent {
    NewAuditEvent {
        id: id.into(),
        session_id,
        entity_kind: "test".into(),
        entity_id: "subject".into(),
        event_kind: "capture".into(),
        summary: "recorded a payload".into(),
        metadata,
    }
}

async fn counts(storage: &SqliteStorage) -> (i64, i64) {
    storage.with_conn(|conn| {
        conn.query_row(
            "SELECT (SELECT count(*) FROM audit_payloads), (SELECT count(*) FROM audit_payload_refs)",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
    }).await.unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn audit_payloads_round_trip_and_trigger_events_stay_inline() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("audit.sqlite");
    let storage = SqliteStorage::open(&path).unwrap();
    let topic = storage.general_scope().await.unwrap();
    let session_id = storage
        .create_session(new_session(topic.id))
        .await
        .unwrap()
        .id;
    let bytes = vec![42; MIN_PAYLOAD_BYTES];
    let encoded = STANDARD.encode(&bytes);
    let png = format!("data:image/png;base64,{encoded}");
    let other = format!(
        "DATA:application/octet-stream;name=example;BASE64,{}",
        encoded.trim_end_matches('='),
    );
    let embedded = format!("π ({other}) and `{png}`.");
    // A URL inside a string of serialised JSON that escapes its slashes.
    let escaped = format!(
        "{{\"image\":\"data:image\\/png;base64,{}\"}}",
        encoded.trim_end_matches('='),
    );
    let metadata = json!({
        "a/~": [png, null, embedded, escaped],
        "lookalike": {"digest": "user-supplied", "byte_offset": 5, "media_type": "image/png"},
    });
    let written = storage
        .create_audit_event(event("one", Some(session_id), metadata.clone()))
        .await
        .unwrap();
    assert_eq!(written.metadata, metadata);
    storage
        .create_delivery_record(NewDeliveryRecord {
            session_id: Some(session_id),
            run_id: None,
            turn_id: None,
            target: json!({}),
            content: other.clone(),
            status: "sent".into(),
            error: None,
        })
        .await
        .unwrap();
    drop(storage);

    let storage = SqliteStorage::open(&path).unwrap();
    assert_eq!(counts(&storage).await, (1, 4));
    let delivery: String = storage
        .with_conn(|conn| {
            conn.query_row(
                "SELECT metadata_json FROM audit_events WHERE event_kind = 'delivery_recorded'",
                [],
                |row| row.get(0),
            )
        })
        .await
        .unwrap();
    assert!(
        delivery.contains(&other),
        "trigger-written events stay inline"
    );
    storage
        .with_conn(move |conn| {
            let (digest, base64, size): (String, String, i64) = conn.query_row(
                "SELECT digest, base64, size FROM audit_payloads",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )?;
            assert_eq!(
                digest,
                "fa348f8e8bdec968196a69ee608e4844220726ebfc003ba533594f8d5f1be16e"
            );
            assert_eq!(base64, encoded.trim_end_matches('='));
            assert_eq!(usize::try_from(size).unwrap(), MIN_PAYLOAD_BYTES);
            let stored: String = conn.query_row(
                "SELECT metadata_json FROM audit_events WHERE id = 'one'",
                [],
                |row| row.get(0),
            )?;
            assert!(!stored.contains(&base64));
            let mut statement = conn.prepare(
                "SELECT DISTINCT media_type FROM audit_payload_refs ORDER BY media_type",
            )?;
            let types = statement
                .query_map([], |row| row.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            assert_eq!(types, ["application/octet-stream", "image/png"]);
            Ok(())
        })
        .await
        .unwrap();

    for events in [
        storage.list_audit_events().await.unwrap(),
        storage
            .list_audit_events_by_session(session_id)
            .await
            .unwrap(),
        storage
            .list_audit_events_filtered(AuditEventFilter {
                session_id: Some(session_id),
                limit: 10,
                ..Default::default()
            })
            .await
            .unwrap(),
    ] {
        assert_eq!(events.len(), 2);
        assert_eq!(
            events
                .iter()
                .find(|event| event.id == "one")
                .unwrap()
                .metadata,
            metadata
        );
        assert_eq!(
            events
                .iter()
                .find(|event| event.event_kind == "delivery_recorded")
                .unwrap()
                .metadata["content"],
            other,
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn audit_payloads_keep_small_and_malformed_values_inline_and_mask_before_hashing() {
    let storage = SqliteStorage::in_memory().unwrap();
    let small = STANDARD.encode(vec![42; MIN_PAYLOAD_BYTES - 1]);
    // One base64 character past a whole group of four cannot decode.
    let malformed = STANDARD.encode(vec![165; MIN_PAYLOAD_BYTES + 2]) + "A";
    let secret = "AAAABBBB";
    // A registered value appearing literally inside an otherwise valid base64 body.
    let encoded = secret.repeat(MIN_PAYLOAD_BYTES.div_ceil(6));
    storage
        .registered_secret_values()
        .replace(vec![secret.into()]);
    let plain = STANDARD.encode(vec![7; MIN_PAYLOAD_BYTES]);
    let metadata = json!({
        "small": format!("data:text/plain;base64,{small}"),
        "bad": format!("data:image/png;base64,{malformed}"),
        "unencoded": format!("data:text/plain;charset=utf-8,{plain}"),
        "masked": format!("data:image/png;base64,{encoded}"),
    });
    let created = storage
        .create_audit_event(event("masked", None, metadata.clone()))
        .await
        .unwrap();
    assert_eq!(created.metadata["small"], metadata["small"]);
    assert_eq!(created.metadata["bad"], metadata["bad"]);
    assert_eq!(created.metadata["unencoded"], metadata["unencoded"]);
    let masked = created.metadata["masked"].as_str().unwrap();
    assert!(masked.contains("[REDACTED_SECRET]"));
    assert!(!masked.contains(secret));
    assert_eq!(counts(&storage).await, (0, 0));
    let raw: String = storage
        .with_conn(|conn| {
            conn.query_row(
                "SELECT metadata_json FROM audit_events WHERE id = 'masked'",
                [],
                |row| row.get(0),
            )
        })
        .await
        .unwrap();
    assert!(!raw.contains(secret));
}

#[tokio::test(flavor = "multi_thread")]
async fn audit_payloads_survive_archive_and_are_pruned_at_the_last_event_deletion() {
    let storage = SqliteStorage::in_memory().unwrap();
    let topic = storage.general_scope().await.unwrap();
    let first = storage.create_session(new_session(topic.id)).await.unwrap();
    let second = storage.create_session(new_session(topic.id)).await.unwrap();
    let shared = format!(
        "data:;base64,{}",
        STANDARD.encode(vec![1; MIN_PAYLOAD_BYTES])
    );
    let exclusive = format!(
        "data:;base64,{}",
        STANDARD.encode(vec![2; MIN_PAYLOAD_BYTES])
    );
    let several = json!([shared, exclusive, shared]);
    let written = storage
        .create_audit_event(event("one", Some(first.id), several.clone()))
        .await
        .unwrap();
    assert_eq!(written.metadata, several);
    storage
        .create_audit_event(event("two", Some(second.id), json!(shared)))
        .await
        .unwrap();
    assert_eq!(counts(&storage).await, (2, 4));
    assert_eq!(
        storage
            .list_audit_events_by_session(first.id)
            .await
            .unwrap()[0]
            .metadata,
        several
    );
    assert_eq!(
        storage
            .archive_inactive_sessions(Utc::now() + Duration::days(1), &[])
            .await
            .unwrap()
            .len(),
        2
    );
    assert_eq!(counts(&storage).await, (2, 4));

    assert!(storage.delete_session(first.id).await.unwrap());
    assert_eq!(counts(&storage).await, (1, 1));
    let surviving = storage
        .list_audit_events_by_session(second.id)
        .await
        .unwrap();
    assert_eq!(surviving[0].metadata, shared);
    storage
        .with_conn(|conn| conn.execute("DELETE FROM audit_events WHERE id = 'two'", []))
        .await
        .unwrap();
    assert_eq!(counts(&storage).await, (0, 0));
}

#[tokio::test(flavor = "multi_thread")]
async fn audit_payloads_roll_back_when_the_event_cannot_be_read_back() {
    let storage = SqliteStorage::in_memory().unwrap();
    // The writes succeed; reading the event back then fails on a reference
    // whose position lies outside its string.
    storage
        .with_conn(|conn| {
            conn.execute_batch(
                "CREATE TEMP TRIGGER misplace_payload_reference AFTER INSERT ON audit_payload_refs
                 BEGIN UPDATE audit_payload_refs SET byte_offset = 999999
                     WHERE event_id = NEW.event_id; END;",
            )
        })
        .await
        .unwrap();
    let data = format!(
        "data:;base64,{}",
        STANDARD.encode(vec![1; MIN_PAYLOAD_BYTES])
    );
    let error = storage
        .create_audit_event(event("refused", None, json!(data)))
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("invalid audit payload position"),
        "{error}"
    );
    assert!(storage.list_audit_events().await.unwrap().is_empty());
    assert_eq!(counts(&storage).await, (0, 0));
}

#[tokio::test(flavor = "multi_thread")]
async fn audit_payloads_refuse_to_return_incomplete_metadata() {
    let storage = SqliteStorage::in_memory().unwrap();
    let payload = format!(
        "data:;base64,{}",
        STANDARD.encode(vec![1; MIN_PAYLOAD_BYTES])
    );
    storage
        .create_audit_event(event("one", None, json!(payload)))
        .await
        .unwrap();
    assert_eq!(
        storage.list_audit_events().await.unwrap()[0].metadata,
        json!(payload)
    );
    storage
        .with_conn(|conn| {
            conn.execute_batch(
                "PRAGMA foreign_keys=OFF;
             DELETE FROM audit_payloads;
             PRAGMA foreign_keys=ON;",
            )
        })
        .await
        .unwrap();
    assert_eq!(counts(&storage).await, (0, 1));
    // The reference's payload column reads as NULL where a body is required.
    let error = storage.list_audit_events().await.unwrap_err();
    assert!(
        error.to_string().contains("Invalid column type Null"),
        "{error}"
    );
}

/// Taking a body out must not join the text around it into a registered
/// value, which the column's masking would then rewrite under the offsets.
#[tokio::test(flavor = "multi_thread")]
async fn audit_payloads_stay_inline_when_packing_would_expose_a_registered_value() {
    let storage = SqliteStorage::in_memory().unwrap();
    storage
        .registered_secret_values()
        .replace(vec![";base64,!end".into()]);
    let metadata = json!(format!(
        "data:;base64,{}!end",
        STANDARD.encode(vec![1; MIN_PAYLOAD_BYTES])
    ));
    let created = storage
        .create_audit_event(event("joined", None, metadata.clone()))
        .await
        .unwrap();
    assert_eq!(created.metadata, metadata);
    assert_eq!(counts(&storage).await, (0, 0));
}

/// A tool call's settlement event is written by a schema trigger: its result
/// stays inline whole, image included, and the column's masking still
/// covers the values the trigger copies from the call's typed columns.
#[tokio::test(flavor = "multi_thread")]
async fn tool_call_settlement_events_keep_their_result_inline_and_masked() {
    use crate::{NewToolCall, NewTurn, ToolCallStore, TurnState, TurnStore};

    let storage = SqliteStorage::in_memory().unwrap();
    let topic = storage.general_scope().await.unwrap();
    let session = storage.create_session(new_session(topic.id)).await.unwrap();
    let thread_id = Uuid::new_v4();
    storage
        .with_conn(move |conn| {
            conn.execute(
                "INSERT INTO threads (id, session_id, agent_id, created_at, updated_at)
                 VALUES (?1, ?2, 'test-agent', ?3, ?3)",
                rusqlite::params![
                    thread_id.to_string(),
                    session.id.to_string(),
                    Utc::now().to_rfc3339()
                ],
            )
        })
        .await
        .unwrap();
    let turn = storage
        .create_turn(NewTurn {
            thread_id,
            agent_id: "test-agent".into(),
            state: TurnState::Pending,
            user_input: None,
            parent_turn_id: None,
        })
        .await
        .unwrap();
    let call = storage
        .create_tool_call(NewToolCall {
            execution: None,
            turn_id: turn.id,
            agent_id: "test-agent".into(),
            call_id: "toolu_image".into(),
            tool: "screenshot".into(),
            arguments: "{}".into(),
            result: None,
            model_result: None,
            status: None,
            duration_ms: None,
            truncated: false,
            total_bytes: None,
            provider_round: 1,
            position: 0,
            parent_call_id: None,
            display_summary: None,
        })
        .await
        .unwrap();
    // The call's status column keeps the value; the audit copy does not.
    storage
        .registered_secret_values()
        .replace(vec!["success".into()]);
    let image = format!(
        "data:image/png;base64,{}",
        STANDARD.encode(vec![9; MIN_PAYLOAD_BYTES])
    );
    storage
        .update_tool_call_result(
            call.id, &image, &image, "success", 5, false, None, None, None,
        )
        .await
        .unwrap();

    let settled = storage
        .list_audit_events_by_session(session.id)
        .await
        .unwrap()
        .into_iter()
        .find(|event| event.entity_kind == "tool_call")
        .unwrap();
    assert_eq!(settled.metadata["result"], image);
    assert_eq!(settled.metadata["status"], "[REDACTED_SECRET]");
    assert_eq!(counts(&storage).await, (0, 0));
}

/// Packing still happens while registered values are active, and the masking
/// of metadata around a payload leaves its reference usable.
#[tokio::test(flavor = "multi_thread")]
async fn audit_payloads_pack_while_registered_values_are_masked_around_them() {
    let storage = SqliteStorage::in_memory().unwrap();
    storage
        .registered_secret_values()
        .replace(vec!["hunter2".into()]);
    let url = format!(
        "data:image/png;base64,{}",
        STANDARD.encode(vec![3; MIN_PAYLOAD_BYTES])
    );
    let created = storage
        .create_audit_event(event(
            "packed",
            None,
            json!({"note": "password hunter2", "image": format!("before {url} after hunter2")}),
        ))
        .await
        .unwrap();
    assert_eq!(
        created.metadata,
        json!({
            "note": "password [REDACTED_SECRET]",
            "image": format!("before {url} after [REDACTED_SECRET]"),
        })
    );
    assert_eq!(counts(&storage).await, (1, 1));
}

/// Scalar metadata is masked as the JSON value it is, so it stays readable.
#[tokio::test(flavor = "multi_thread")]
async fn audit_events_mask_scalar_metadata_as_values() {
    let storage = SqliteStorage::in_memory().unwrap();
    storage
        .registered_secret_values()
        .replace(vec!["123456".into(), r#"{"token": "sample"}"#.into()]);
    let number = storage
        .create_audit_event(event("number", None, json!(123_456)))
        .await
        .unwrap();
    assert_eq!(number.metadata, json!("[REDACTED_SECRET]"));
    let document = storage
        .create_audit_event(event("document", None, json!(r#"{"token":"sample"}"#)))
        .await
        .unwrap();
    // The string still holds a document: the marker, as a JSON string.
    assert_eq!(document.metadata, json!(r#""[REDACTED_SECRET]""#));
    let unrelated = storage
        .create_audit_event(event("unrelated", None, json!(654_321)))
        .await
        .unwrap();
    assert_eq!(unrelated.metadata, json!(654_321));
    assert_eq!(storage.list_audit_events().await.unwrap().len(), 3);
}

/// An escaped media type must be hidden in both the event and its
/// payload reference. Reassembling the URL must keep the body intact.
#[tokio::test(flavor = "multi_thread")]
async fn audit_payload_media_types_are_masked() {
    let storage = SqliteStorage::in_memory().unwrap();
    storage
        .registered_secret_values()
        .replace(vec!["prefix/token".into()]);
    let body = STANDARD.encode(vec![4; MIN_PAYLOAD_BYTES]);
    let metadata = json!(format!("report: data:prefix\\/token;base64,{body}"));
    let created = storage
        .create_audit_event(event("typed", None, metadata))
        .await
        .unwrap();
    let masked = json!(format!("report: data:[REDACTED_SECRET];base64,{body}"));
    assert_eq!(created.metadata, masked);
    storage.registered_secret_values().replace(Vec::new());
    assert_eq!(
        storage.list_audit_events().await.unwrap()[0].metadata,
        masked
    );
    let media_type: String = storage
        .with_conn(|conn| {
            conn.query_row("SELECT media_type FROM audit_payload_refs", [], |row| {
                row.get(0)
            })
        })
        .await
        .unwrap();
    assert_eq!(media_type, "[REDACTED_SECRET]");
}

/// Text holding many `data:` prefixes and no payload is read in one pass and
/// kept as it is.
#[tokio::test(flavor = "multi_thread")]
async fn audit_payloads_keep_repeated_unfinished_prefixes_inline() {
    let storage = SqliteStorage::in_memory().unwrap();
    let metadata = json!("data:".repeat(100_000));
    let created = storage
        .create_audit_event(event("prefixes", None, metadata.clone()))
        .await
        .unwrap();
    assert_eq!(created.metadata, metadata);
    assert_eq!(counts(&storage).await, (0, 0));
}

/// A body that is not taken out can end in the `data` of the next URL's
/// scheme, and that next URL is still packed.
#[tokio::test(flavor = "multi_thread")]
async fn audit_payloads_pack_a_url_that_follows_a_rejected_body() {
    let storage = SqliteStorage::in_memory().unwrap();
    let image = format!(
        "data:image/png;base64,{}",
        STANDARD.encode(vec![5; MIN_PAYLOAD_BYTES])
    );
    // Too short, empty, and long but not decodable.
    let rejected = [
        "data:text/plain;base64,QUJD".to_owned(),
        "data:;base64,".to_owned(),
        format!(
            "data:text/plain;base64,{}",
            "A".repeat(MIN_PAYLOAD_BYTES * 2 + 1)
        ),
    ];
    for (index, prefix) in rejected.iter().enumerate() {
        let metadata = json!(format!("{prefix}{image}"));
        let created = storage
            .create_audit_event(event(&format!("after-{index}"), None, metadata.clone()))
            .await
            .unwrap();
        assert_eq!(created.metadata, metadata);
        assert_eq!(counts(&storage).await, (1, index as i64 + 1), "{prefix}");
    }
}
