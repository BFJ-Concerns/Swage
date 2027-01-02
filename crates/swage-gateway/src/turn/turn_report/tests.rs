use std::sync::Arc;

use serde_json::{Value, json};
use swage_protocol::client::context::{
    CompactionRecord, ProviderAttemptOutcome, ProviderAttemptRecord,
};
use swage_storage::{ContextSnapshotStore, SecretStore, SqliteStorage, TurnStore};
use uuid::Uuid;

use super::TurnReport;
use crate::state::AppState;
use crate::test_support::{
    HeldStore, Started, make_state_with_storage_and_root, recover, save_login, snapshot_turn,
};
use crate::turn::{
    AgentEvent, ProviderSnapshotCapturePath, apply_provider_snapshot_event,
    projection::append_compaction_record,
};

struct Running {
    storage: Arc<SqliteStorage>,
    state: AppState,
    turn: Uuid,
    report: TurnReport,
}

/// Whether the reports' rows hold `text`, in any form it is stored in.
async fn rows_hold(storage: &SqliteStorage, text: &str) -> bool {
    storage
        .with_conn(|conn| {
            conn.query_row(
                "SELECT EXISTS (SELECT 1 FROM context_snapshots
                                WHERE instr(report_json, ?1))
                     OR EXISTS (SELECT 1 FROM context_report_entries
                                WHERE instr(entry_json, ?1))
                     OR EXISTS (SELECT 1 FROM record_chunks
                                WHERE instr(content, CAST(?1 AS BLOB)))",
                [text],
                |row| row.get(0),
            )
        })
        .await
        .unwrap()
}

/// A turn whose report has been written as it was assembled.
async fn running(assembled: Value) -> Running {
    let storage = Arc::new(SqliteStorage::in_memory().unwrap());
    let (state, session) =
        make_state_with_storage_and_root(vec![], Arc::clone(&storage), None).await;
    let turn = snapshot_turn(&state, session).await;
    let mut report = TurnReport::new(assembled);
    report.store(storage.as_ref(), turn).await.unwrap();
    Running {
        storage,
        state,
        turn,
        report,
    }
}

impl Running {
    async fn stored(&self) -> Value {
        let stored = self.storage.get_snapshot(self.turn).await;
        serde_json::from_str(&stored.unwrap().unwrap()).unwrap()
    }

    async fn rows_hold(&self, text: &str) -> bool {
        rows_hold(&self.storage, text).await
    }

    /// Write, with `value` registered as a secret while the write waits for
    /// the store.
    async fn write_while_registering(&mut self, value: &str) {
        let held = HeldStore::hold(&self.storage).await;
        let mut write = std::pin::pin!(self.report.store(self.storage.as_ref(), self.turn));
        assert!(futures::poll!(write.as_mut()).is_pending());
        self.storage.registered_secret_values().keep_given(value);
        drop(held);
        write.await.unwrap();
    }

    async fn write(&mut self) {
        self.report
            .store(self.storage.as_ref(), self.turn)
            .await
            .unwrap();
    }

    async fn record(&mut self, event: AgentEvent) {
        let path = ProviderSnapshotCapturePath::Ordinary;
        apply_provider_snapshot_event(&self.state, &mut self.report, event, path).await;
        self.write().await;
    }

    /// One request, from its preview to the end of its answer, with what
    /// `check` finds after each write.
    async fn round(&mut self, round: usize, said: &str, check: impl AsyncFn(&Running)) {
        let turn_id = self.turn;
        let request = json!({"body": {"messages": vec![said; round]}});
        self.record(AgentEvent::ProviderRequestPrepared {
            turn_id,
            round,
            at: chrono::Utc::now(),
            request: request.clone(),
        })
        .await;
        check(self).await;
        let mut attempt = ProviderAttemptRecord {
            id: format!("attempt-{round}"),
            round,
            attempt: 1,
            provider: "openai".into(),
            provider_id: None,
            model_id: "model".into(),
            contributed_output: false,
            contributed_reply: false,
            reply_undecided: false,
            route_id: "direct".into(),
            destination: None,
            request: Some(request),
            started_at_ms: 1,
            ended_at_ms: None,
            outcome: ProviderAttemptOutcome::Outstanding,
            usage: None,
            error: None,
        };
        for ended in [false, true] {
            if ended {
                attempt.ended_at_ms = Some(2);
                attempt.outcome = ProviderAttemptOutcome::Succeeded;
            }
            let record = attempt.clone();
            self.record(AgentEvent::ProviderAttempt { turn_id, record })
                .await;
            check(self).await;
        }
        for content in ["Thinking", " more"] {
            self.record(AgentEvent::ProviderReasoningCaptured {
                turn_id,
                round,
                content: content.into(),
                details: None,
            })
            .await;
            check(self).await;
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_store_holds_the_whole_report_after_every_write_of_a_turn() {
    let compacted = CompactionRecord {
        element: "history".into(),
        requested_strategy: "trim".into(),
        actual_strategy: "trim".into(),
        messages_removed: 2,
        tokens_before: 9,
        tokens_after: 3,
        source_message_range: None,
        budget: None,
        failure_reason: None,
        focus: None,
        calls: Vec::new(),
        diagnosis: None,
        duration_ms: None,
    };
    // The assembly had compacted once before the turn's first request.
    let mut turn = running(json!({
        "assembly_name": "default",
        "compaction_applied": [compacted],
        "provider_visible": {"effort": {"requested": "high"}},
    }))
    .await;
    let whole = async |turn: &Running| assert_eq!(turn.stored().await, *turn.report.value());
    for round in 1..=3 {
        turn.round(round, "what was said", whole).await;
        append_compaction_record(&turn.state, &mut turn.report, compacted.clone()).await;
        turn.write().await;
        whole(&turn).await;
    }
    let stored = turn.stored().await;
    for list in [
        &stored["provider_attempts"],
        &stored["provider_visible"]["requests"],
        &stored["provider_visible"]["reasoning"],
    ] {
        assert_eq!(list.as_array().unwrap().len(), 3);
    }
    assert_eq!(stored["compaction_applied"].as_array().unwrap().len(), 4);

    // Read back, as by a recorder that did not write it, it goes on the same.
    turn.report = TurnReport::read_back(stored);
    turn.round(4, "what was said", whole).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_value_stored_as_a_secret_during_a_turn_leaves_the_requests_already_written() {
    const VALUE: &str = "token-given-in-the-middle";
    let mut turn = running(json!({"assembly_name": "default"})).await;
    turn.round(1, VALUE, async |_| {}).await;
    assert!(turn.stored().await.to_string().contains(VALUE));

    turn.storage.registered_secret_values().keep_given(VALUE);
    turn.round(2, "anything", async |_| {}).await;

    let stored = turn.stored().await;
    assert!(!stored.to_string().contains(VALUE));
    assert_eq!(
        stored["provider_attempts"][0]["request"]["body"]["messages"][0],
        "[REDACTED_SECRET]"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_value_stored_as_a_secret_during_the_last_write_leaves_the_whole_report() {
    const VALUE: &str = "token-given-at-the-end";
    let mut turn = running(json!({"assembly_name": VALUE})).await;
    // Long enough for a request to be stored in parts as well as in its row.
    turn.round(1, VALUE, async |_| {}).await;
    turn.round(2, &format!("{VALUE} ").repeat(400), async |_| {})
        .await;
    assert!(turn.rows_hold(VALUE).await);

    turn.report.push(
        swage_storage::ReportList::Requests,
        json!({"round": 3, "request": {"body": {"messages": [VALUE]}}}),
    );
    turn.write_while_registering(VALUE).await;

    assert!(!turn.rows_hold(VALUE).await);
    let stored = turn.stored().await;
    assert_eq!(stored["assembly_name"], "[REDACTED_SECRET]");
    assert_eq!(
        stored["provider_attempts"][0]["request"]["body"]["messages"],
        json!(["[REDACTED_SECRET]"])
    );
    let requests = stored["provider_visible"]["requests"].as_array().unwrap();
    assert_eq!(requests.len(), 3);
    assert_eq!(
        requests[2]["request"]["body"]["messages"],
        json!(["[REDACTED_SECRET]"])
    );
    assert_eq!(stored["provider_attempts"][1]["outcome"], "succeeded");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_late_request_costs_what_an_early_one_did_though_a_secret_came_between() {
    const VALUE: &str = "token-given-in-the-middle";
    let mut turn = running(json!({"assembly_name": "default"})).await;
    let mut written = Vec::new();
    for round in 1..=12 {
        if round == 6 {
            let values = turn.storage.registered_secret_values();
            values.keep_given(VALUE);
        }
        let before = rows_changed(&turn).await;
        turn.round(round, VALUE, async |_| {}).await;
        written.push(rows_changed(&turn).await - before);
    }
    assert!(written[5] > written[4], "{written:?}");
    assert_eq!(written[11], written[4], "{written:?}");
}

async fn rows_changed(turn: &Running) -> i64 {
    turn.storage
        .with_conn(|conn| conn.query_row("SELECT total_changes()", [], |row| row.get(0)))
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn what_a_failed_write_left_out_goes_with_the_next() {
    let storage = Arc::new(crate::test_support::MockStorage::new());
    let (state, session) =
        make_state_with_storage_and_root(vec![], Arc::clone(&storage), None).await;
    let turn = snapshot_turn(&state, session).await;
    let mut report = TurnReport::new(json!({"assembly_name": "default"}));
    storage.fail_snapshot_writes();
    assert!(report.store(storage.as_ref(), turn).await.is_err());
    report.push(
        swage_storage::ReportList::Requests,
        json!({"round": 1, "request": {}}),
    );
    assert!(report.store(storage.as_ref(), turn).await.is_err());

    storage.allow_snapshot_writes();
    report.store(storage.as_ref(), turn).await.unwrap();
    let stored = storage.get_snapshot(turn).await;
    let stored: Value = serde_json::from_str(&stored.unwrap().unwrap()).unwrap();
    assert_eq!(stored, *report.value());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_store_that_only_replaces_whole_reports_masks_one_when_nothing_else_changed() {
    const VALUE: &str = "token-given-after-the-last-request";
    let storage = Arc::new(crate::test_support::MockStorage::new());
    let (state, session) =
        make_state_with_storage_and_root(vec![], Arc::clone(&storage), None).await;
    let turn = snapshot_turn(&state, session).await;
    let mut report = TurnReport::new(json!({"assembly_name": VALUE}));
    report.store(storage.as_ref(), turn).await.unwrap();
    storage.registered_secret_values().keep_given(VALUE);

    report.store(storage.as_ref(), turn).await.unwrap();
    let stored = storage.get_snapshot(turn).await.unwrap().unwrap();
    assert_eq!(stored, r#"{"assembly_name":"[REDACTED_SECRET]"}"#);
}

/// Neither the crash nor a start at which the password store stays locked
/// ends what is owed to the report.
#[tokio::test(flavor = "multi_thread")]
async fn a_report_cut_off_by_a_crash_is_masked_once_the_password_store_opens() {
    const VALUE: &str = "token-kept-in-the-persons-own-store";
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("swage.db");
    let opened = root.path().join("opened");
    let turn = {
        let storage = Arc::new(SqliteStorage::open(&path).unwrap());
        let (state, session) =
            make_state_with_storage_and_root(vec![], Arc::clone(&storage), None).await;
        let turn = snapshot_turn(&state, session).await;
        let mut report = TurnReport::new(json!({"assembly_name": "default"}));
        report.push(
            swage_storage::ReportList::Requests,
            json!({"round": 1, "request": {"body": {"messages": [VALUE]}}}),
        );
        report.store(storage.as_ref(), turn).await.unwrap();
        // The command waits, as one does that asks for a store to be unlocked.
        let read = format!(
            "while [ ! -e '{}' ]; do sleep 0.02; done; echo {VALUE}",
            opened.display()
        );
        let login = json!({
            "name": "mail", "material_kind": "password", "owner_kind": "user",
            "backend_kind": "command", "scope_kind": "global", "external_reference": read,
        });
        std::fs::write(&opened, "").unwrap();
        state
            .secret_manager
            .create_secret(serde_json::from_value(login).unwrap())
            .await
            .unwrap();
        state.secret_manager.read_other_stores().await;
        assert!(storage.registered_secret_values().holds_any(VALUE));
        turn
    };
    std::fs::remove_file(&opened).unwrap();

    for opens in [false, true] {
        let gateway = Started::on(&path).await;
        let ended = gateway.storage.get_turn(turn).await.unwrap().unwrap();
        assert!(ended.state.is_terminal());
        assert!(!gateway.reading.is_finished(), "the start waited for it");
        assert!(!gateway.finishing.is_finished());
        assert!(rows_hold(&gateway.storage, VALUE).await);
        if !opens {
            gateway.stop().await;
            continue;
        }
        std::fs::write(&opened, "").unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(10), gateway.finishing)
            .await
            .expect("the report is masked when the store opens")
            .unwrap();
        assert!(!rows_hold(&gateway.storage, VALUE).await);
        let left = gateway.storage.unfinished_snapshots().await.unwrap();
        assert!(left.is_empty());
    }
    let storage = SqliteStorage::open(&path).unwrap();
    let stored = storage.get_snapshot(turn).await.unwrap().unwrap();
    let stored: Value = serde_json::from_str(&stored).unwrap();
    assert_eq!(
        stored["provider_visible"]["requests"][0]["request"]["body"]["messages"],
        json!(["[REDACTED_SECRET]"])
    );
}

/// Settling a password-store login whose value adds nothing to the masked set
/// (too short to mask, or revoked while locked) still finishes waiting reports.
#[tokio::test(flavor = "multi_thread")]
async fn settling_an_unread_login_without_changing_masked_values_finishes_waiting_reports() {
    for outcome in ["short-value", "revoked"] {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("swage.db");
        let opened = root.path().join("opened");
        let (turn, login_id) = {
            let storage = Arc::new(SqliteStorage::open(&path).unwrap());
            let (state, session) =
                make_state_with_storage_and_root(vec![], Arc::clone(&storage), None).await;
            let turn = snapshot_turn(&state, session).await;
            let mut report = TurnReport::new(json!({"assembly_name": "default"}));
            report.store(storage.as_ref(), turn).await.unwrap();
            let read = if outcome == "short-value" {
                format!(
                    "while [ ! -e '{}' ]; do sleep 0.02; done; echo 123",
                    opened.display()
                )
            } else {
                "exit 1".to_owned()
            };
            let login = json!({
                "name": "pin", "material_kind": "password", "owner_kind": "user",
                "backend_kind": "command", "scope_kind": "global", "external_reference": read,
            });
            let created = state
                .secret_manager
                .create_secret(serde_json::from_value(login).unwrap())
                .await
                .unwrap();
            (turn, created.id)
        };

        let mut gateway = Started::on(&path).await;
        if outcome == "short-value" {
            assert!(!gateway.finishing.is_finished());
            std::fs::write(&opened, "").unwrap();
        } else {
            tokio::time::timeout(std::time::Duration::from_secs(5), &mut gateway.reading)
                .await
                .expect("a failing locked command ends promptly")
                .unwrap();
            assert!(!gateway.finishing.is_finished());
            gateway.secrets.revoke_secret(login_id).await.unwrap();
        }
        tokio::time::timeout(std::time::Duration::from_secs(10), gateway.finishing)
            .await
            .expect("waiting reports finish once the login settles")
            .unwrap();
        assert!(
            gateway
                .storage
                .unfinished_snapshots()
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            gateway
                .storage
                .get_turn(turn)
                .await
                .unwrap()
                .unwrap()
                .state
                .is_terminal()
        );
    }
}

/// One after the other, a start ends the turns the last gateway left running
/// and masks their reports, and it can be stopped before any of that.
#[tokio::test(flavor = "multi_thread")]
async fn a_start_stopped_part_way_leaves_the_rest_of_the_reports_to_the_next() {
    const VALUE: &str = "token-saved-before-the-crash";
    let root = tempfile::tempdir().unwrap();
    let crashed = Arc::new(SqliteStorage::open(&root.path().join("crashed.db")).unwrap());
    let (state, session) =
        make_state_with_storage_and_root(vec![], Arc::clone(&crashed), None).await;
    let mut turns = Vec::new();
    // The gateway died before the last write of two turns that had ended, and
    // in a third.
    for ended in [true, true, false] {
        let turn = snapshot_turn(&state, session).await;
        let mut report = TurnReport::new(json!({"assembly_name": "default"}));
        report.push(
            swage_storage::ReportList::Requests,
            json!({"round": 1, "request": {"body": {"messages": [VALUE]}}}),
        );
        report.store(crashed.as_ref(), turn).await.unwrap();
        if ended {
            crashed
                .update_turn_state(turn, swage_storage::TurnState::Completed)
                .await
                .unwrap();
        }
        turns.push(turn);
    }
    save_login(&state, VALUE).await;

    // The login is read before the reports are first looked at, or after.
    for read_first in [true, false] {
        let mut stopped_between = false;
        for writes in 0.. {
            let path = root.path().join(format!("{read_first}-{writes}.db"));
            let copy = path.to_str().unwrap().to_owned();
            crashed
                .with_conn(|conn| conn.execute("VACUUM INTO ?1", [copy]))
                .await
                .unwrap();
            let storage = Arc::new(SqliteStorage::open(&path).unwrap());
            let (state, _) =
                make_state_with_storage_and_root(vec![], Arc::clone(&storage), None).await;
            let mut starting = Box::pin(async {
                if read_first {
                    state.secret_manager.read_other_stores().await;
                }
                let left = recover(&state).await;
                if !read_first {
                    state.secret_manager.read_other_stores().await;
                }
                left.finish().await;
            });
            let mut held = HeldStore::hold(&storage).await;
            let finished = held.let_through(writes, &mut starting).await;
            drop(starting);
            drop(held);

            let marked = storage.unfinished_snapshots().await.unwrap();
            for turn in &turns {
                let stored = storage.get_snapshot(*turn).await.unwrap().unwrap();
                assert!(
                    marked.contains(turn) || !stored.contains(VALUE),
                    "stopped after {writes} writes"
                );
            }
            stopped_between |= !marked.is_empty() && marked.len() < turns.len();

            let storage = Started::on(&path).await.settled().await;
            assert!(!rows_hold(&storage, VALUE).await);
            for turn in &turns {
                let ended = storage.get_turn(*turn).await.unwrap().unwrap();
                assert!(ended.state.is_terminal());
                let stored = storage.get_snapshot(*turn).await.unwrap().unwrap();
                let stored: Value = serde_json::from_str(&stored).unwrap();
                assert_eq!(
                    stored["provider_visible"]["requests"][0]["request"]["body"]["messages"],
                    json!(["[REDACTED_SECRET]"])
                );
            }
            if finished {
                assert!(marked.is_empty());
                break;
            }
        }
        assert!(stopped_between, "no stop came between two of the reports");
    }
}
