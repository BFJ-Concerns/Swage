use std::sync::Arc;

use serde_json::{Value, json};
use swage_protocol::client::context::{
    CompactionRecord, ProviderAttemptOutcome, ProviderAttemptRecord,
};
use swage_storage::{ContextSnapshotStore, SecretStore, SqliteStorage};
use uuid::Uuid;

use super::TurnReport;
use crate::state::AppState;
use crate::test_support::{make_state_with_storage_and_root, snapshot_turn};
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

    /// Whether the report's rows hold `text`, in any form it is stored in.
    async fn rows_hold(&self, text: &str) -> bool {
        self.storage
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

    /// Write, with `value` registered as a secret while the write waits for
    /// the store.
    async fn write_while_registering(&mut self, value: &str) {
        let (holding, held) = tokio::sync::oneshot::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let storage = Arc::clone(&self.storage);
        let holder = tokio::spawn(async move {
            storage
                .with_conn(move |_| {
                    holding.send(()).unwrap();
                    released.recv().unwrap();
                    Ok(())
                })
                .await
        });
        held.await.unwrap();
        let mut write = std::pin::pin!(self.report.store(self.storage.as_ref(), self.turn));
        assert!(futures::poll!(write.as_mut()).is_pending());
        self.storage.registered_secret_values().keep_given(value);
        release.send(()).unwrap();
        write.await.unwrap();
        holder.await.unwrap().unwrap();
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
