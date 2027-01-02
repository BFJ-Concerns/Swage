use std::sync::Arc;
use std::sync::atomic::AtomicUsize;

use axum::extract::State;
use serde_json::Value;
use swage_protocol::client::workflow::{
    PostWorkflowRunEventRequest, PostWorkflowRunEventResponse, StartInlineWorkflowRunRequest,
    WorkflowRunState,
};
use swage_storage::{
    NewWorkflowJournalIntent, NewWorkflowRunEvent, SqliteStorage, Storage, TopicStore,
    WorkflowStore,
};
use swage_workflow::{AwaitEventRequest, EventDelivery, journal_args_hash};
use tokio::sync::oneshot;
use uuid::Uuid;

use super::{complete_events_delivery, post_run_event};

use crate::error::{Json, Path};
use crate::state::AppState;
use crate::workflow::host::HostCommand;
use crate::workflow::resumption::resume_workflow_run_record;
use crate::workflow::start::start_inline_run;
use crate::workflow::test_support::{
    ScriptedGateProvider, event_gate_fixture, spawn_event_loop, wait_for_run_state,
};

#[tokio::test(flavor = "multi_thread")]
async fn operator_event_wakes_awaiting_run_and_replay_returns_recorded_answer() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(crate::test_support::MockProvider::new(vec![])),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind gateway listener");
    let address = listener.local_addr().expect("gateway address");
    let server = tokio::spawn({
        let state = state.clone();
        async move {
            axum::serve(listener, crate::server::build_router(state))
                .await
                .expect("serve gateway router");
        }
    });
    let events_url = |run_id| format!("http://{address}/api/workflow-runs/{run_id}/events");
    let client = reqwest::Client::new();
    let source = r#"
        const answer = await awaitEvent({ kinds: ["operator.decision"] });
        return { verdict: answer.payload.verdict, source: answer.source.surface };
    "#;
    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source: source.into(),
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start awaiting run");
    wait_for_run_state(&storage, started.id, "parked").await;

    let invalid = client
        .post(events_url(started.id))
        .json(&PostWorkflowRunEventRequest {
            kind: "not namespaced".into(),
            payload: Value::Null,
        })
        .send()
        .await
        .expect("send invalid operator post");
    assert_eq!(invalid.status().as_u16(), 422);
    assert_eq!(
        invalid
            .json::<Value>()
            .await
            .expect("decode invalid operator response")["code"],
        "validation_error"
    );

    let unrelated = client
        .post(events_url(started.id))
        .json(&PostWorkflowRunEventRequest {
            kind: "extension.future-kind".into(),
            payload: serde_json::json!({"online": true}),
        })
        .send()
        .await
        .expect("send unrelated operator post")
        .error_for_status()
        .expect("unrelated operator post status")
        .json::<PostWorkflowRunEventResponse>()
        .await
        .expect("decode unrelated operator response");
    assert!(unrelated.wake_provisioned);
    wait_for_run_state(&storage, started.id, "parked").await;

    let response = client
        .post(events_url(started.id))
        .json(&PostWorkflowRunEventRequest {
            kind: " operator.decision ".into(),
            payload: serde_json::json!({"nonce": "n-1", "verdict": "accept"}),
        })
        .send()
        .await
        .expect("send operator post")
        .error_for_status()
        .expect("operator post status")
        .json::<PostWorkflowRunEventResponse>()
        .await
        .expect("decode operator response");
    assert!(response.wake_provisioned);
    assert_eq!(response.event.kind, "operator.decision");
    let completed = wait_for_run_state(&storage, started.id, "completed").await;
    assert_eq!(
        completed.final_output,
        Some(serde_json::json!({"verdict": "accept", "source": "operator"}))
    );

    let events = storage
        .list_workflow_run_events(started.id)
        .await
        .expect("events");
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].kind, "extension.future-kind");
    assert_eq!(events[1].kind, "operator.decision");
    assert!(
        events
            .iter()
            .all(|event| event.source_surface == "operator")
    );
    assert!(events[0].delivered_at.is_none());
    assert!(events[1].delivered_at.is_some());
    let journal = storage
        .list_workflow_journal(started.id)
        .await
        .expect("journal");
    let await_event = journal
        .iter()
        .find(|entry| entry.kind == "await_event")
        .expect("await-event journal entry");
    assert_eq!(await_event.status, "completed");

    storage
        .update_workflow_run_state(started.id, "interrupted", None, None, None)
        .await
        .expect("replay state");
    let replayed = resume_workflow_run_record(
        state.clone(),
        storage.get_workflow_run(started.id).await.unwrap().unwrap(),
    )
    .await
    .expect("replay run");
    assert_eq!(replayed.state, WorkflowRunState::Running);
    let replayed = wait_for_run_state(&storage, started.id, "completed").await;
    assert_eq!(replayed.final_output, completed.final_output);
    assert_eq!(
        storage
            .list_workflow_run_events(started.id)
            .await
            .unwrap()
            .len(),
        2
    );
    server.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_question_settles_only_itself_across_replay() {
    // A script that asks by event, takes the answer that echoes its nonce, and
    // settles that question alone.
    let source = r#"
        const ask = async (nonce) => {
            const request = await postEvent("decision.needed", { nonce, options: ["accept"] });
            while (true) {
                const { payload } = await awaitEvent({ kinds: ["decision.answer"] });
                if (payload.nonce !== nonce || payload.verdict !== "accept") continue;
                if (payload.note != null && typeof payload.note !== "string") continue;
                await deliverEvents({ event_seq: request.seq });
                return payload.nonce;
            }
        };
        await postEvent("worker.progress", { message: "keep pending" });
        await postEvent("decision.needed", { nonce: "parallel", options: ["accept"] });
        return [await ask("first-1"), await ask("second-2")];
    "#;
    // The run has several independent waits for parking and resumption.
    tokio::time::timeout(
        std::time::Duration::from_secs(180),
        Box::pin(async {
            let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
            let topic = storage.general_scope().await.expect("topic");
            let make_state = || {
                AppState::for_test(
                    Arc::clone(&storage) as Arc<dyn Storage>,
                    Arc::clone(&storage) as Arc<dyn TopicStore>,
                    Arc::new(crate::test_support::MockProvider::new(vec![])),
                    swage_config::ResolvedConfig::default(),
                    crate::tool::ToolDispatcher::allow_all(vec![]),
                    None,
                )
            };
            let state = make_state();
            let Json(started) = start_inline_run(
                State(state.clone()),
                Path(topic.id),
                Json(StartInlineWorkflowRunRequest {
                    source: source.into(),
                    args: Value::Null,
                    budget: None,
                }),
            )
            .await
            .expect("start hold fixture");
            wait_for_run_state(&storage, started.id, "parked").await;
            for payload in [
                serde_json::json!({"nonce": "stale", "verdict": "accept"}),
                serde_json::json!({"nonce": "first-1", "verdict": "unknown"}),
                serde_json::json!({"nonce": "first-1", "verdict": "accept", "note": 17}),
            ] {
                Box::pin(post_run_event(
                    State(state.clone()),
                    crate::config_change::RouteCaller::default(),
                    Path(started.id),
                    Json(PostWorkflowRunEventRequest {
                        kind: "decision.answer".into(),
                        payload,
                    }),
                ))
                .await
                .expect("invalid answer");
                wait_for_run_state(&storage, started.id, "parked").await;
                let pending = storage
                    .list_pending_workflow_run_events(started.id)
                    .await
                    .unwrap();
                assert_eq!(
                    pending.len(),
                    3,
                    "invalid answer must not resolve the request"
                );
                assert!(
                    pending
                        .iter()
                        .any(|event| event.payload["nonce"] == "first-1")
                );
            }
            Box::pin(post_run_event(
                State(state.clone()),
                crate::config_change::RouteCaller::default(),
                Path(started.id),
                Json(PostWorkflowRunEventRequest {
                    kind: "decision.answer".into(),
                    payload: serde_json::json!({"nonce": "first-1", "verdict": "accept"}),
                }),
            ))
            .await
            .expect("first answer");
            wait_for_run_state(&storage, started.id, "parked").await;
            let pending = storage
                .list_pending_workflow_run_events(started.id)
                .await
                .unwrap();
            assert_eq!(pending.len(), 3);
            assert!(
                !pending
                    .iter()
                    .any(|event| event.payload["nonce"] == "first-1")
            );
            assert!(
                pending
                    .iter()
                    .any(|event| event.payload["nonce"] == "second-2")
            );

            // A fresh gateway reconstructs the parked run from its stored journal.
            drop(state);
            storage
                .update_workflow_run_state(started.id, "interrupted", None, None, None)
                .await
                .unwrap();
            let state = make_state();
            resume_workflow_run_record(
                state.clone(),
                storage.get_workflow_run(started.id).await.unwrap().unwrap(),
            )
            .await
            .expect("resume on fresh gateway state");
            wait_for_run_state(&storage, started.id, "parked").await;
            Box::pin(post_run_event(
                State(state.clone()),
                crate::config_change::RouteCaller::default(),
                Path(started.id),
                Json(PostWorkflowRunEventRequest {
                    kind: "decision.answer".into(),
                    payload: serde_json::json!({"nonce": "second-2", "verdict": "accept"}),
                }),
            ))
            .await
            .expect("second answer");
            let completed = wait_for_run_state(&storage, started.id, "completed").await;
            assert_eq!(
                completed.final_output,
                Some(serde_json::json!(["first-1", "second-2"]))
            );
            let pending = storage
                .list_pending_workflow_run_events(started.id)
                .await
                .unwrap();
            assert_eq!(pending.len(), 2);
            assert_eq!(pending[0].kind, "worker.progress");
            assert_eq!(pending[1].payload["nonce"], "parallel");
            let events = storage.list_workflow_run_events(started.id).await.unwrap();
            assert_eq!(
                events.len(),
                9,
                "replay does not duplicate requests or erase audit history"
            );
        }),
    )
    .await
    .expect("questions settle within test deadline");
}

#[tokio::test(flavor = "multi_thread")]
async fn exact_event_acknowledgement_recovers_after_stamp_before_journal_settlement() {
    let provider = Arc::new(ScriptedGateProvider {
        replies: std::sync::Mutex::new(std::collections::VecDeque::new()),
        calls: AtomicUsize::new(0),
    });
    let (storage, state, run) = event_gate_fixture(provider).await;
    let event = storage
        .create_workflow_run_event(NewWorkflowRunEvent {
            run_id: run.id,
            journal_entry_id: Uuid::new_v4(),
            kind: "decision.needed".into(),
            payload: serde_json::json!({"nonce": "first"}),
            source_surface: "script".into(),
            source_agent_id: None,
            source_session_id: None,
            source_turn_id: None,
        })
        .await
        .unwrap();
    let request = serde_json::json!({"action": "deliver", "event_seq": event.seq});
    let intent = state
        .create_workflow_journal_intent(NewWorkflowJournalIntent {
            run_id: run.id,
            seq: 0,
            kind: "event".into(),
            args_hash: journal_args_hash(&request),
            request,
            effect_kind: None,
            idempotency_key: None,
            target_kind: None,
        })
        .await
        .unwrap();
    storage
        .mark_workflow_run_event_delivered(run.id, event.seq, 0)
        .await
        .unwrap();
    let result = complete_events_delivery(
        &state,
        run.id,
        intent.id,
        0,
        &EventDelivery::One {
            event_seq: event.seq,
        },
    )
    .await
    .expect("recover started acknowledgement");
    assert_eq!(result, serde_json::json!({"delivered": 1}));
    let journal = storage.list_workflow_journal(run.id).await.unwrap();
    assert_eq!(journal[0].status, "completed");
    assert_eq!(journal[0].result, Some(result));
}

#[tokio::test(flavor = "multi_thread")]
async fn sequential_same_kind_awaits_each_receive_one_queued_event() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(crate::test_support::MockProvider::new(vec![])),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source: r#"
                await awaitEvent({ kinds: ["control.start"] });
                const first = await awaitEvent({ kinds: ["operator.decision"] });
                const second = await awaitEvent({ kinds: ["operator.decision"] });
                return {
                    seqs: [first.seq, second.seq],
                    verdicts: [first.payload.verdict, second.payload.verdict],
                };
            "#
            .into(),
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start awaiting run");
    wait_for_run_state(&storage, started.id, "parked").await;

    let Json(_) = Box::pin(post_run_event(
        State(state.clone()),
        crate::config_change::RouteCaller::default(),
        Path(started.id),
        Json(PostWorkflowRunEventRequest {
            kind: "operator.decision".into(),
            payload: serde_json::json!({"verdict": "first"}),
        }),
    ))
    .await
    .expect("queue first same-kind answer");
    wait_for_run_state(&storage, started.id, "parked").await;
    let Json(_) = Box::pin(post_run_event(
        State(state.clone()),
        crate::config_change::RouteCaller::default(),
        Path(started.id),
        Json(PostWorkflowRunEventRequest {
            kind: "operator.decision".into(),
            payload: serde_json::json!({"verdict": "second"}),
        }),
    ))
    .await
    .expect("queue second same-kind answer");
    wait_for_run_state(&storage, started.id, "parked").await;
    let Json(_) = Box::pin(post_run_event(
        State(state),
        crate::config_change::RouteCaller::default(),
        Path(started.id),
        Json(PostWorkflowRunEventRequest {
            kind: "control.start".into(),
            payload: Value::Null,
        }),
    ))
    .await
    .expect("release queued awaits");

    let completed = wait_for_run_state(&storage, started.id, "completed").await;
    assert_eq!(
        completed.final_output,
        Some(serde_json::json!({
            "seqs": [1, 2],
            "verdicts": ["first", "second"],
        }))
    );
    let events = storage
        .list_workflow_run_events(started.id)
        .await
        .expect("events");
    assert_eq!(events.len(), 3);
    assert!(events.iter().all(|event| event.delivered_at.is_some()));
    assert_ne!(events[0].delivered_wake_seq, events[1].delivered_wake_seq);
    assert_eq!(events[0].delivered_wake_seq, Some(1));
    assert_eq!(events[1].delivered_wake_seq, Some(2));
}

#[tokio::test(flavor = "multi_thread")]
async fn replay_recovers_event_claimed_before_await_journal_completion() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(crate::test_support::MockProvider::new(vec![])),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source: r#"
                const answer = await awaitEvent({ kinds: ["operator.decision"] });
                return { seq: answer.seq, verdict: answer.payload.verdict };
            "#
            .into(),
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start awaiting run");
    wait_for_run_state(&storage, started.id, "parked").await;

    let journal = storage
        .list_workflow_journal(started.id)
        .await
        .expect("started await journal");
    assert_eq!(journal.len(), 1);
    assert_eq!(journal[0].status, "started");
    let event = storage
        .create_workflow_run_event(NewWorkflowRunEvent {
            run_id: started.id,
            journal_entry_id: Uuid::new_v4(),
            kind: "operator.decision".into(),
            payload: serde_json::json!({"verdict": "accept"}),
            source_surface: "operator".into(),
            source_agent_id: None,
            source_session_id: None,
            source_turn_id: None,
        })
        .await
        .expect("persist event");
    assert!(
        storage
            .mark_workflow_run_event_delivered(started.id, event.seq, journal[0].seq)
            .await
            .expect("simulate delivery before crash")
    );
    storage
        .update_workflow_run_state(started.id, "interrupted", None, None, None)
        .await
        .expect("simulate process interruption");

    let replayed = resume_workflow_run_record(
        state,
        storage
            .get_workflow_run(started.id)
            .await
            .expect("get interrupted run")
            .expect("interrupted run"),
    )
    .await
    .expect("resume interrupted run");
    assert_eq!(replayed.state, WorkflowRunState::Running);
    let completed = wait_for_run_state(&storage, started.id, "completed").await;
    assert_eq!(
        completed.final_output,
        Some(serde_json::json!({"seq": event.seq, "verdict": "accept"}))
    );
    let journal = storage
        .list_workflow_journal(started.id)
        .await
        .expect("recovered await journal");
    assert_eq!(journal[0].status, "completed");
    assert_eq!(journal[0].result.as_ref().unwrap()["seq"], event.seq);
    assert!(
        storage
            .list_pending_workflow_run_events(started.id)
            .await
            .expect("pending events")
            .is_empty()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn script_event_operations_reject_invalid_kinds_without_journalling_them() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(crate::test_support::MockProvider::new(vec![])),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let Json(started) = start_inline_run(
        State(state),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source: r#"
                let postError;
                let awaitError;
                try { await postEvent("", null); }
                catch (error) { postError = error.message; }
                try { await awaitEvent({ kinds: ["operator..decision"] }); }
                catch (error) { awaitError = error.message; }
                return { postError, awaitError };
            "#
            .into(),
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start invalid-kind run");

    let completed = wait_for_run_state(&storage, started.id, "completed").await;
    let output = completed.final_output.expect("invalid-kind output");
    assert!(
        output["postError"]
            .as_str()
            .is_some_and(|error| error.contains("non-empty namespaced name"))
    );
    assert!(
        output["awaitError"]
            .as_str()
            .is_some_and(|error| error.contains("non-empty namespaced name"))
    );
    assert!(
        storage
            .list_workflow_journal(started.id)
            .await
            .expect("invalid-kind journal")
            .iter()
            .all(|entry| entry.kind == "terminal_budget")
    );
    assert!(
        storage
            .list_workflow_run_events(started.id)
            .await
            .expect("invalid-kind events")
            .is_empty()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn await_event_consumes_match_that_arrives_during_park_cas() {
    let provider = Arc::new(ScriptedGateProvider {
        replies: std::sync::Mutex::new(std::collections::VecDeque::new()),
        calls: AtomicUsize::new(0),
    });
    let (storage, state, run) = event_gate_fixture(provider).await;
    storage
        .with_conn(|conn| {
            conn.execute_batch(&format!(
                "CREATE TEMP TRIGGER insert_event_before_await_park \
                 BEFORE UPDATE OF state ON workflow_runs \
                 WHEN OLD.id = '{}' AND OLD.state = 'running' AND NEW.state = 'parked' \
                 BEGIN \
                   INSERT INTO workflow_run_events (id, run_id, journal_entry_id, seq, kind, payload_json, source_surface, posted_at) \
                   VALUES (lower(hex(randomblob(16))), OLD.id, lower(hex(randomblob(16))), \
                     (SELECT COALESCE(MAX(seq), 0) + 1 FROM workflow_run_events WHERE run_id = OLD.id), \
                     'operator.decision', '{{\"verdict\":\"accept\"}}', 'operator', '2026-08-20T00:00:00Z'); \
                   SELECT RAISE(IGNORE); \
                 END;",
                run.id
            ))
        })
        .await
        .expect("install read-to-park race trigger");
    let (tx, task) = spawn_event_loop(state, run.id, run.topic_id, vec![]);

    let (reply, receive) = oneshot::channel();
    tx.send(HostCommand::AwaitEvent {
        cancellation: tokio_util::sync::CancellationToken::new(),
        request: AwaitEventRequest {
            kinds: vec!["operator.decision".into()],
        },
        reply,
    })
    .expect("await event");
    let answer = receive
        .await
        .expect("await reply")
        .expect("race winner is consumed");

    assert_eq!(answer["payload"]["verdict"], "accept");
    assert_eq!(answer["source"]["surface"], "operator");
    let events = storage
        .list_workflow_run_events(run.id)
        .await
        .expect("events");
    assert_eq!(events.len(), 1);
    assert!(events[0].delivered_at.is_some());
    drop(tx);
    task.await.expect("host loop");
}

#[tokio::test(flavor = "multi_thread")]
async fn parking_never_keeps_an_external_event_without_its_wake() {
    let (state, storage) = crate::workflow::test_support::workflow_test_state();
    let topic = storage.general_scope().await.expect("topic");
    let Json(run) = start_inline_run(
        State(state.clone()),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source: r#"return await awaitEvent({ kinds: ["operator.decision"] });"#.into(),
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start");
    wait_for_run_state(&storage, run.id, "parked").await;
    storage
        .with_conn(|conn| {
            conn.execute_batch(
                "CREATE TEMP TRIGGER refuse_wake BEFORE UPDATE OF wake_at ON workflow_runs
         BEGIN SELECT RAISE(ABORT, 'wake write failed'); END;",
            )
        })
        .await
        .expect("refuse the wake");
    let request = PostWorkflowRunEventRequest {
        kind: "operator.decision".into(),
        payload: serde_json::json!("ship"),
    };
    assert!(
        post_run_event(
            State(state),
            crate::config_change::RouteCaller::default(),
            Path(run.id),
            Json(request)
        )
        .await
        .is_err()
    );
    assert!(
        storage
            .list_workflow_run_events(run.id)
            .await
            .expect("events")
            .is_empty()
    );
}
