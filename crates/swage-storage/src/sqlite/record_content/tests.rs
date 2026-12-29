use std::fmt::Write as _;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    AuditEventFilter, AuditStore, ContextSnapshotStore, NewAuditEvent, NewThread, NewTurn,
    SecretStore, SessionStore, SqliteStorage, ThreadStore, TopicStore, TurnState, TurnStore,
    fixtures::new_session,
};

async fn conversation(store: &SqliteStorage, topic: Uuid) -> (Uuid, Uuid) {
    let session = store.create_session(new_session(topic)).await.unwrap();
    let thread = ThreadStore::create(
        store,
        NewThread {
            session_id: session.id,
            agent_id: session.agent_id.clone(),
        },
    )
    .await
    .unwrap();
    let turn = store
        .create_turn(NewTurn {
            thread_id: thread.id,
            agent_id: session.agent_id,
            state: TurnState::Completed,
            user_input: None,
            parent_turn_id: None,
        })
        .await
        .unwrap();
    (session.id, turn.id)
}

fn event(session: Uuid, kind: &str, metadata: Value) -> NewAuditEvent {
    NewAuditEvent {
        id: Uuid::new_v4().to_string(),
        session_id: Some(session),
        entity_kind: if kind == "turn_graph_step" {
            "turn_graph"
        } else {
            "provider_attempt"
        }
        .into(),
        entity_id: Uuid::new_v4().to_string(),
        event_kind: kind.into(),
        summary: "recorded".into(),
        metadata,
    }
}

// Live space counts both the contents and everything needed to find them.
async fn live_bytes(store: &SqliteStorage) -> i64 {
    store
        .with_conn(|conn| {
            conn.query_row(
                "SELECT (page_count - freelist_count) * page_size
                 FROM pragma_page_count, pragma_freelist_count, pragma_page_size",
                [],
                |row| row.get(0),
            )
        })
        .await
        .unwrap()
}

fn history() -> String {
    let mut text = String::new();
    for i in 0..8000 {
        write!(text, "Message {i} — answer {}. ", i * 13).unwrap();
    }
    text
}

#[tokio::test(flavor = "multi_thread")]
async fn changing_requests_share_their_history_until_the_last_conversation_goes() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("store.db");
    let store = SqliteStorage::open(&path).unwrap();
    let topic = store.general_scope().await.unwrap().id;
    let before = live_bytes(&store).await;
    let text = history();
    let mut records = Vec::new();
    for i in 0..12 {
        let (session, turn) = conversation(&store, topic).await;
        let prefix = "π".repeat(i);
        let report = format!(r#"{{ "prefix": "{prefix}", "history": "{text} {i}" }}"#);
        store.store_snapshot(turn, &report).await.unwrap();
        let step = json!({"turn_id":turn, "input":format!("{prefix}{text}"), "result":format!("{text}{i}")});
        let wire = format!(r#"{{ "id":{i}, "text":"{text}\u0021", "id":{i} }}"#);
        let request = json!({"call_id":i, "body":{"text":format!("{text}!"), "id":i},
            "body_bytes":{"text":wire}});
        for (kind, value) in [
            ("turn_graph_step", &step),
            ("provider_call_leaving", &request),
        ] {
            let written = store
                .create_audit_event(event(session, kind, value.clone()))
                .await
                .unwrap();
            assert_eq!(&written.metadata, value);
        }
        records.push((session, turn, report, step, request));
    }
    // Sixty copies of a history with distinct edges. Even one full copy
    // per conversation would exceed this, with room for indexes and edges.
    let added = live_bytes(&store).await - before;
    assert!(added < 10 * text.len() as i64, "{added} bytes added");
    drop(store);

    let store = SqliteStorage::open(&path).unwrap();
    let (last, turn, report, step, request) = records.pop().unwrap();
    for (session, ..) in records {
        assert!(store.delete_session(session).await.unwrap());
    }
    assert_eq!(store.get_snapshot(turn).await.unwrap().unwrap(), report);
    let reports = store.list_snapshots_by_topic(topic, 20).await.unwrap();
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].report_json, report);
    let steps = store
        .list_audit_events_filtered(AuditEventFilter {
            turn_id: Some(turn),
            event_kind: Some("turn_graph_step".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(steps[0].metadata, step);
    let revised = report.replace("history", "revised");
    store.store_snapshot(turn, &revised).await.unwrap();
    assert_eq!(store.get_snapshot(turn).await.unwrap().unwrap(), revised);
    store.store_snapshot(turn, "{}").await.unwrap();
    assert_eq!(store.get_snapshot(turn).await.unwrap().unwrap(), "{}");
    let events = store.list_audit_events_by_session(last).await.unwrap();
    assert!(events.iter().any(|e| e.metadata == request));
    assert!(store.delete_session(last).await.unwrap());
    assert!(live_bytes(&store).await - before < text.len() as i64 / 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn forgetting_a_secret_cannot_unmask_a_shared_report_or_a_step_with_an_image() {
    let store = SqliteStorage::in_memory().unwrap();
    let topic = store.general_scope().await.unwrap().id;
    let (session, turn) = conversation(&store, topic).await;
    let secret = "secret-token-777";
    let text = format!(
        "{} {secret} {}",
        "before".repeat(6000),
        "after".repeat(7000)
    );
    let masked = text.replace(secret, "[REDACTED_SECRET]");
    store
        .registered_secret_values()
        .replace(vec![secret.into()]);
    store
        .store_snapshot(turn, &json!({"history":text}).to_string())
        .await
        .unwrap();
    let url = format!("data:image/png;base64,{}", STANDARD.encode([7; 8192]));
    store
        .create_audit_event(event(
            session,
            "turn_graph_step",
            json!({
                "input":text, "result":url
            }),
        ))
        .await
        .unwrap();
    store.registered_secret_values().replace(Vec::new());
    let report = store.get_snapshot(turn).await.unwrap().unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&report).unwrap(),
        json!({"history":masked})
    );
    let events = store.list_audit_events_by_session(session).await.unwrap();
    assert!(
        events
            .iter()
            .any(|e| e.metadata == json!({"input":masked,"result":url}))
    );
    store
        .with_conn(|conn| {
            let found: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM record_chunks WHERE instr(content, CAST(?1 AS BLOB)))",
                [secret],
                |row| row.get(0),
            )?;
            assert!(!found);
            Ok(())
        })
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_missing_part_is_an_error_even_if_the_rest_could_be_read() {
    let store = SqliteStorage::in_memory().unwrap();
    let topic = store.general_scope().await.unwrap().id;
    let (session, turn) = conversation(&store, topic).await;
    store
        .store_snapshot(turn, &json!({"history":history()}).to_string())
        .await
        .unwrap();
    store
        .create_audit_event(event(
            session,
            "provider_call_leaving",
            json!({"body_bytes":{"base64":STANDARD.encode(vec![0xff; 32768])}}),
        ))
        .await
        .unwrap();
    store
        .with_conn(|conn| conn.execute("DELETE FROM record_parts WHERE byte_offset = 0", []))
        .await
        .unwrap();
    assert!(store.get_snapshot(turn).await.is_err());
    assert!(store.list_audit_events_by_session(session).await.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn upgrading_shares_earlier_reports_steps_and_requests_and_keeps_their_search_keys() {
    let topic = Uuid::new_v4();
    let session = Uuid::new_v4();
    let turn = Uuid::new_v4();
    let when = "2026-12-01T12:00:00Z";
    let (_root, path) = super::super::release_steps::made_by_release::store(
        "0.4.0",
        &format!(
            "INSERT INTO topics(id,name,slug,is_general,created_at,updated_at)
             VALUES ('{topic}','topic','topic',1,'{when}','{when}');
         INSERT INTO sessions(id,topic_id,agent_id,created_at,updated_at)
             VALUES ('{session}','{topic}','agent','{when}','{when}');
         INSERT INTO threads(id,session_id,agent_id,created_at,updated_at)
             VALUES ('thread','{session}','agent','{when}','{when}');
         INSERT INTO turns(id,thread_id,agent_id,created_at)
             VALUES ('{turn}','thread','agent','{when}');"
        ),
    );
    let history = history();
    let report = format!(r#"{{ "history": "{history}" }}"#);
    let agent = Uuid::new_v4();
    let wire = format!(r#"{{ "history": "{history}\u0021" }}"#);
    let request = json!({"body":{"history":format!("{history}!")},"body_bytes":{"text":wire}});
    let step = json!({"agent_session_id":agent,"turn_id":turn, "input":history, "result":history});
    {
        let old = rusqlite::Connection::open(&path).unwrap();
        old.execute(
            "INSERT INTO context_snapshots VALUES (?1, ?2, ?3)",
            rusqlite::params![turn.to_string(), report, when],
        )
        .unwrap();
        for i in 0..10 {
            for (kind, metadata) in [
                ("turn_graph_step", &step),
                ("provider_call_leaving", &request),
            ] {
                old.execute(
                    "INSERT INTO audit_events VALUES (?1, ?2, 'test', 'test', ?3, '', ?4, ?5)",
                    rusqlite::params![
                        format!("{kind}-{i}"),
                        session.to_string(),
                        kind,
                        metadata.to_string(),
                        when
                    ],
                )
                .unwrap();
            }
        }
    }
    let old_size = path.metadata().unwrap().len();
    let store = SqliteStorage::open(&path).unwrap();
    assert!(path.metadata().unwrap().len() < old_size / 2);
    assert_eq!(store.get_snapshot(turn).await.unwrap().unwrap(), report);
    let steps = store
        .list_audit_events_filtered(AuditEventFilter {
            turn_id: Some(turn),
            involving_session: Some(agent),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(steps.len(), 10);
    assert!(steps.iter().all(|e| e.metadata == step));
    let requests = store
        .list_audit_events_filtered(AuditEventFilter {
            event_kind: Some("provider_call_leaving".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(requests.len(), 10);
    assert!(requests.iter().all(|e| e.metadata == request));
}
