use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    ContextSnapshotStore, NewThread, NewTurn, ReportEntry, ReportList, ReportUpdate, SecretStore,
    SessionStore, SqliteStorage, ThreadStore, TopicStore, TurnState, TurnStore,
    fixtures::new_session, model::TurnEnding,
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

const LATE: &str = "token-registered-late";

/// A turn whose report holds [`LATE`] where it was assembled, in an entry
/// short enough for its row and in one stored in parts.
async fn turn_holding_a_value(store: &SqliteStorage) -> Uuid {
    let turn = turn(store).await;
    let assembled = json!({"assembly_name": LATE});
    store
        .store_snapshot(turn, &assembled.to_string())
        .await
        .unwrap();
    let mut long = attempt(1, "succeeded");
    long["request"]["body"]["messages"][300] = json!(LATE);
    let update = entries(vec![
        entry(ReportList::Attempts, 0, long),
        entry(
            ReportList::Requests,
            0,
            json!({"round": 1, "request": {"messages": [LATE]}}),
        ),
    ]);
    store.update_snapshot(turn, update).await.unwrap();
    assert_eq!(rows_holding(store, LATE).await, 3);
    turn
}

/// How many of the reports' rows hold `text`, in any form it is stored in.
async fn rows_holding(store: &SqliteStorage, text: &str) -> i64 {
    store
        .with_conn(|conn| {
            conn.query_row(
                "SELECT (SELECT count(*) FROM context_snapshots WHERE instr(report_json, ?1))
                      + (SELECT count(*) FROM context_report_entries WHERE instr(entry_json, ?1))
                      + (SELECT count(*) FROM record_chunks
                         WHERE instr(content, CAST(?1 AS BLOB)))",
                [text],
                |row| row.get(0),
            )
        })
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_value_registered_since_leaves_all_that_is_stored_with_the_next_write_or_not_at_all() {
    let store = SqliteStorage::in_memory().unwrap();
    let turn = turn_holding_a_value(&store).await;
    let last = || {
        let request = json!({"round": 2, "request": {"messages": [LATE, "the last"]}});
        entries(vec![entry(ReportList::Requests, 1, request)])
    };
    store.registered_secret_values().keep_given(LATE);

    // The write is cut off at its last row, after the earlier ones.
    store
        .with_conn(|conn| {
            conn.execute_batch(
                "CREATE TEMP TRIGGER cut_off BEFORE INSERT ON main.context_report_entries
                 WHEN NEW.position = 1 BEGIN SELECT RAISE(ABORT, 'cut off'); END",
            )
        })
        .await
        .unwrap();
    assert!(store.update_snapshot(turn, last()).await.is_err());
    assert_eq!(rows_holding(&store, LATE).await, 3);
    assert_eq!(rows_holding(&store, "the last").await, 0);

    store
        .with_conn(|conn| conn.execute_batch("DROP TRIGGER cut_off"))
        .await
        .unwrap();
    store.update_snapshot(turn, last()).await.unwrap();
    assert_eq!(rows_holding(&store, LATE).await, 0);
    let stored = report(&store, turn).await;
    assert_eq!(stored["assembly_name"], "[REDACTED_SECRET]");
    assert_eq!(stored["provider_attempts"][0]["outcome"], "succeeded");
    assert_eq!(
        stored["provider_visible"]["requests"][1]["request"]["messages"],
        json!(["[REDACTED_SECRET]", "the last"])
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_turn_found_ended_has_its_report_masked_whatever_ended_it() {
    for ending in 0..5 {
        let store = SqliteStorage::in_memory().unwrap();
        let turn = turn_holding_a_value(&store).await;
        store.registered_secret_values().keep_given(LATE);
        match ending {
            0 => store.update_turn_state(turn, TurnState::Completed).await,
            1 => {
                store
                    .end_turn_with_reason(turn, TurnState::Incomplete, "cut short")
                    .await
            }
            2 => store.force_turn_failure(turn, "record lost").await,
            3 => store.interrupt_turn_for_shutdown(turn, "stopped").await,
            _ => {
                let thread = store.get_turn(turn).await.unwrap().unwrap().thread_id;
                let ending = TurnEnding::ShutDown("stopped".into());
                store
                    .end_turn(thread, turn, None, Vec::new(), ending)
                    .await
                    .map(drop)
            }
        }
        .unwrap();

        let ended = store.get_turn(turn).await.unwrap().unwrap().state;
        assert!(ended.is_terminal(), "{ending}");
        assert_eq!(rows_holding(&store, LATE).await, 0, "{ending}");
        let stored = report(&store, turn).await;
        assert_eq!(stored["provider_attempts"][0]["outcome"], "succeeded");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_turn_the_gateway_died_under_is_masked_as_the_next_one_ends_it() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("swage.db");
    let turn = {
        let store = SqliteStorage::open(&path).unwrap();
        turn_holding_a_value(&store).await
    };
    let store = SqliteStorage::open(&path).unwrap();
    store.registered_secret_values().keep_given(LATE);
    let thread = store.get_turn(turn).await.unwrap().unwrap().thread_id;
    let ending = TurnEnding::ShutDown("stopped".into());
    store
        .end_turn(thread, turn, None, Vec::new(), ending)
        .await
        .unwrap();
    assert_eq!(rows_holding(&store, LATE).await, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_report_that_cannot_be_read_does_not_keep_its_turn_from_ending() {
    let store = SqliteStorage::in_memory().unwrap();
    let turn = turn_holding_a_value(&store).await;
    store.registered_secret_values().keep_given(LATE);
    store
        .with_conn(|conn| conn.execute("DELETE FROM record_parts WHERE byte_offset = 0", []))
        .await
        .unwrap();
    store
        .update_turn_state(turn, TurnState::Completed)
        .await
        .unwrap();
    let ended = store.get_turn(turn).await.unwrap().unwrap();
    assert_eq!(ended.state, TurnState::Completed);
}

/// Two values reach the registry, the second while a write is taking the
/// first out, from a part of the report that has already been looked at.
#[tokio::test(flavor = "multi_thread")]
async fn a_value_registered_while_a_report_is_masked_is_out_of_it_once_written() {
    const SECOND: &str = "another-value-given-since";
    for write in ["an ending", "an update", "the whole report"] {
        let store = SqliteStorage::in_memory().unwrap();
        let turn = turn_holding_a_value(&store).await;
        let base = json!({"assembly_name": SECOND});
        let update = ReportUpdate {
            base: Some(base.clone()),
            ..Default::default()
        };
        store.update_snapshot(turn, update).await.unwrap();
        let values = store.registered_secret_values();
        store
            .with_conn(move |conn| {
                conn.create_scalar_function(
                    "register_second",
                    0,
                    rusqlite::functions::FunctionFlags::SQLITE_UTF8,
                    move |_| {
                        values.keep_given(SECOND);
                        Ok(1)
                    },
                )?;
                conn.execute_batch(
                    "CREATE TEMP TRIGGER during_masking AFTER UPDATE ON main.context_report_entries
                     BEGIN SELECT register_second(); END;
                     CREATE TEMP TRIGGER during_writing AFTER INSERT ON main.context_snapshots
                     BEGIN SELECT register_second(); END;",
                )
            })
            .await
            .unwrap();
        store.registered_secret_values().keep_given(LATE);

        match write {
            "an ending" => store.update_turn_state(turn, TurnState::Completed).await,
            "an update" => store.update_snapshot(turn, ReportUpdate::default()).await,
            _ => store.store_snapshot(turn, &base.to_string()).await,
        }
        .unwrap();

        assert!(store.registered_secret_values().holds_any(SECOND));
        assert_eq!(rows_holding(&store, SECOND).await, 0, "{write}");
        assert_eq!(rows_holding(&store, LATE).await, 0, "{write}");
        let stored = report(&store, turn).await;
        assert_eq!(stored["assembly_name"], "[REDACTED_SECRET]", "{write}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_report_is_unfinished_until_the_last_write_of_its_ended_turn() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("swage.db");
    let store = SqliteStorage::open(&path).unwrap();
    let turn = turn_holding_a_value(&store).await;
    let nothing = ReportUpdate::default;
    assert_eq!(store.unfinished_snapshots().await.unwrap(), [turn]);

    // Its ending is still to be written, and a crash can come before that.
    store.finish_snapshot(turn, nothing()).await.unwrap();
    assert_eq!(store.unfinished_snapshots().await.unwrap(), [turn]);
    store
        .update_turn_state(turn, TurnState::Completed)
        .await
        .unwrap();
    drop(store);

    let store = SqliteStorage::open(&path).unwrap();
    assert_eq!(store.unfinished_snapshots().await.unwrap(), [turn]);
    store.registered_secret_values().keep_given(LATE);
    store.update_snapshot(turn, nothing()).await.unwrap();
    assert_eq!(rows_holding(&store, LATE).await, 0);
    assert_eq!(store.unfinished_snapshots().await.unwrap(), [turn]);
    store.finish_snapshot(turn, nothing()).await.unwrap();
    assert!(store.unfinished_snapshots().await.unwrap().is_empty());
}
