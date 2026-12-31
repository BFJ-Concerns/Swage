use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    ContextSnapshotStore, NewThread, NewTurn, ReportEntry, ReportList, ReportUpdate, SecretStore,
    SessionStore, SqliteStorage, ThreadStore, TopicStore, TurnState, TurnStore,
    fixtures::new_session,
};

async fn turn(store: &SqliteStorage) -> Uuid {
    let topic = store.general_scope().await.unwrap().id;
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
    store
        .create_turn(NewTurn {
            thread_id: thread.id,
            agent_id: session.agent_id,
            state: TurnState::Processing,
            user_input: None,
            parent_turn_id: None,
        })
        .await
        .unwrap()
        .id
}

async fn report(store: &SqliteStorage, turn: Uuid) -> Value {
    serde_json::from_str(&store.get_snapshot(turn).await.unwrap().unwrap()).unwrap()
}

fn entry(list: ReportList, position: usize, value: Value) -> ReportEntry {
    ReportEntry {
        list,
        position,
        value,
    }
}

fn entries(entries: Vec<ReportEntry>) -> ReportUpdate {
    ReportUpdate {
        entries,
        ..Default::default()
    }
}

/// An attempt that sent a conversation long enough to be stored in parts.
fn attempt(round: usize, outcome: &str) -> Value {
    let said: Vec<String> = (0..600).map(|i| format!("Message {i} of many.")).collect();
    json!({
        "id": format!("attempt-{round}"), "round": round, "attempt": 1,
        "provider": "anthropic", "model_id": "m", "route_id": "direct", "destination": null,
        "request": {"body": {"messages": said, "round": round}},
        "started_at_ms": 1, "ended_at_ms": null, "outcome": outcome, "error": null,
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn a_report_brought_up_to_date_reads_as_one_written_whole() {
    let store = SqliteStorage::in_memory().unwrap();
    let turn = turn(&store).await;
    // The assembly had already compacted once.
    let assembled = json!({
        "assembly_name": "default", "loaded_skills": ["notes"], "provider_attempts": [],
        "compaction_applied": [{"element": "memory", "messages_removed": 0}],
        "provider_visible": {"effort": {"requested": "high"}},
    });
    store
        .store_snapshot(turn, &assembled.to_string())
        .await
        .unwrap();
    let mut expected = assembled;
    for update in [
        entries(vec![entry(
            ReportList::Requests,
            0,
            json!({"round": 1, "request": {"preview": true}}),
        )]),
        entries(vec![
            entry(ReportList::Attempts, 0, attempt(1, "running")),
            entry(
                ReportList::Requests,
                0,
                json!({"round": 1, "attempt_id": "attempt-1", "request": {"sent": true}}),
            ),
        ]),
        entries(vec![entry(
            ReportList::Attempts,
            0,
            attempt(1, "succeeded"),
        )]),
        entries(vec![
            entry(ReportList::Responses, 0, json!({"round": 1, "witness": {}})),
            entry(ReportList::Attempts, 1, attempt(2, "running")),
            entry(
                ReportList::Compactions,
                1,
                json!({"element": "history", "messages_removed": 4}),
            ),
        ]),
        ReportUpdate {
            base: Some(json!({
                "assembly_name": "default", "loaded_skills": ["notes"], "provider_attempts": [],
                "compaction_applied": [{"element": "memory", "messages_removed": 0}],
                "provider_visible": {
                    "effort": {"requested": "low"},
                    "requests": [],
                    "capture_errors": [{"round": 2, "kind": "secret_redaction_unavailable"}],
                },
            })),
            ..Default::default()
        },
        ReportUpdate {
            shortened: vec![(ReportList::Attempts, 1)],
            ..Default::default()
        },
    ] {
        update.clone().apply(&mut expected);
        store.update_snapshot(turn, update).await.unwrap();
        assert_eq!(report(&store, turn).await, expected);
    }
    assert_eq!(
        store.loaded_skills(&[turn]).await.unwrap()[&turn],
        ["notes"]
    );
    let compacted: bool = store
        .with_conn(|conn| {
            conn.query_row(
                "SELECT history_compacted FROM turns WHERE id = ?1",
                [turn.to_string()],
                |row| row.get(0),
            )
        })
        .await
        .unwrap();
    assert!(compacted);

    // Written whole again, nothing of the earlier entries is left over.
    store.store_snapshot(turn, "{}").await.unwrap();
    assert_eq!(report(&store, turn).await, json!({}));
}

#[tokio::test(flavor = "multi_thread")]
async fn writing_a_request_costs_no_more_after_many_than_after_a_few() {
    let store = SqliteStorage::in_memory().unwrap();
    let turn = turn(&store).await;
    store.store_snapshot(turn, "{}").await.unwrap();
    let mut rows_written = Vec::new();
    for round in 0..40 {
        let before = changes(&store).await;
        for outcome in ["running", "succeeded"] {
            store
                .update_snapshot(
                    turn,
                    entries(vec![entry(
                        ReportList::Attempts,
                        round,
                        attempt(round, outcome),
                    )]),
                )
                .await
                .unwrap();
        }
        rows_written.push(changes(&store).await - before);
    }
    let few = rows_written[2..6].iter().max().unwrap();
    let many = rows_written[36..].iter().max().unwrap();
    assert!(many <= &(few + 2), "{rows_written:?}");
}

async fn changes(store: &SqliteStorage) -> i64 {
    store
        .with_conn(|conn| conn.query_row("SELECT total_changes()", [], |row| row.get(0)))
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn an_entry_that_is_missing_is_an_error_and_no_shorter_report() {
    for damage in [
        "DELETE FROM context_report_entries WHERE position = 0",
        "DELETE FROM record_parts WHERE byte_offset = 0",
    ] {
        let store = SqliteStorage::in_memory().unwrap();
        let turn = turn(&store).await;
        store.store_snapshot(turn, "{}").await.unwrap();
        for round in 0..2 {
            let written = entry(ReportList::Attempts, round, attempt(round, "succeeded"));
            store
                .update_snapshot(turn, entries(vec![written]))
                .await
                .unwrap();
        }
        store
            .with_conn(|conn| conn.execute(damage, []))
            .await
            .unwrap();
        assert!(store.get_snapshot(turn).await.is_err(), "{damage}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_entry_is_masked_before_it_is_stored_and_goes_with_its_turn() {
    const VALUE: &str = "secret-token-777";
    let store = SqliteStorage::in_memory().unwrap();
    let turn = turn(&store).await;
    store.registered_secret_values().replace(vec![VALUE.into()]);
    store.store_snapshot(turn, "{}").await.unwrap();
    let mut long = attempt(1, "failed");
    long["request"]["body"]["messages"][300] = json!(format!("use {VALUE} here"));
    long["error"] = json!(format!("refused {VALUE}"));
    let update = entries(vec![
        entry(ReportList::Attempts, 0, long),
        entry(
            ReportList::Reasoning,
            0,
            json!({"round": 1, "content": VALUE, "details": {"signature": VALUE}}),
        ),
        entry(
            ReportList::Compactions,
            0,
            json!({"element": "history", "calls": [{"stage": "summary", "report": VALUE}]}),
        ),
    ]);
    store.update_snapshot(turn, update).await.unwrap();
    // What is stored has to be masked, whatever is registered when it is read.
    store.registered_secret_values().replace(Vec::new());
    let stored = report(&store, turn).await;
    assert!(!stored.to_string().contains(VALUE));
    assert_eq!(stored["provider_attempts"][0]["outcome"], "failed");
    assert_eq!(
        stored["provider_attempts"][0]["request"]["body"]["messages"][300],
        "use [REDACTED_SECRET] here"
    );

    store
        .with_conn(|conn| {
            conn.execute("DELETE FROM turns WHERE id = ?1", [turn.to_string()])?;
            let left: i64 = conn.query_row(
                "SELECT (SELECT count(*) FROM context_report_entries)
                      + (SELECT count(*) FROM record_documents)
                      + (SELECT count(*) FROM record_chunks)",
                [],
                |row| row.get(0),
            )?;
            assert_eq!(left, 0);
            Ok(())
        })
        .await
        .unwrap();
}
