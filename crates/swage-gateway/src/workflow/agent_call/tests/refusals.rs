use super::*;
use crate::workflow::resumption::resume_owed_workflow_runs;
use swage_protocol::client::workflow::{WorkflowJournalEntryStatus, WorkflowProviderRoundOutcome};

fn gateway(
    storage: &Arc<SqliteStorage>,
    provider: Arc<dyn swage_provider::LlmProvider>,
    config: swage_config::ResolvedConfig,
    root: &std::path::Path,
) -> AppState {
    AppState::new_with_config_root(
        storage.clone(),
        storage.clone(),
        provider,
        config,
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
        root.to_path_buf(),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workflow_refusals_appear_as_call_outcomes_in_gateway_detail() {
    let (state, _, provider, topic) =
        fallback_test_state(vec![scripted_text_output("served")]).await;
    let api = WorkflowTestApi::start(state.clone()).await;
    let started = api
        .start_inline(
            topic,
            StartInlineWorkflowRunRequest {
                source: r#"
            const refused = async (options) => {
                try { await agent("refused", options); }
                catch (error) { return error.name; }
                throw new Error("unexpected admission");
            };
            const missing = await refused({ agent: "not-installed", label: "Missing agent" });
            const served = await agent("serve this", { model: "pinned" });
            const limited = await refused({ model: "pinned", label: "Over call limit" });
            return { missing, served, limited };
        "#
                .into(),
                args: Value::Null,
                budget: Some(WorkflowBudget {
                    max_agent_calls: Some(1),
                    ..Default::default()
                }),
            },
        )
        .await;
    wait_for_terminal(&state, started.id).await;

    let detail = api.detail(started.id).await;
    assert_eq!(
        detail.run.final_output,
        Some(serde_json::json!({
            "missing": "AgentCallError", "served": "served", "limited": "BudgetExceededError",
        }))
    );
    assert_eq!(provider.requests.lock().expect("requests").len(), 1);
    let calls = detail
        .journal
        .iter()
        .filter(|entry| entry.kind == WorkflowJournalEntryKind::AgentCall)
        .collect::<Vec<_>>();
    assert_eq!(calls.len(), 3);
    let workers = detail
        .run
        .terminal_account
        .expect("terminal account")
        .workers;
    assert_eq!(workers.done.len(), 1);
    let worker_details = calls
        .iter()
        .map(|entry| entry.agent_call.is_some())
        .collect::<Vec<_>>();
    assert_eq!(
        (
            worker_details,
            workers
                .failed
                .iter()
                .map(|worker| worker.journal_entry_id)
                .collect::<Vec<_>>()
        ),
        (vec![false, true, false], vec![]),
        "refusals keep the call outcome without manufacturing a worker"
    );
    for entry in [calls[0], calls[2]] {
        assert_eq!(entry.status, WorkflowJournalEntryStatus::Failed);
        assert!(entry.error_message.is_some());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workflow_refusals_replay_after_a_missing_model_is_installed() {
    Box::pin(assert_catalogue_refusal_replays(
        serde_json::json!({"model": "new-model"}),
        "unknown model 'new-model'",
    ))
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workflow_refusals_replay_after_a_missing_task_is_installed() {
    Box::pin(assert_catalogue_refusal_replays(
        serde_json::json!({"task": "new-task"}),
        "no task definition 'new-task'",
    ))
    .await;
}

async fn assert_catalogue_refusal_replays(options: Value, reason: &str) {
    let root = crate::test_support::SwageHomeGuard::new();
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic").id;
    let provider = Arc::new(ScriptedRecordingProvider {
        outputs: std::sync::Mutex::new(vec![scripted_text_output("recorded fallback")].into()),
        requests: std::sync::Mutex::new(Vec::new()),
    });
    let mut config = fallback_test_config();
    let state = gateway(&storage, provider.clone(), config.clone(), root.path());
    let api = WorkflowTestApi::start(state.clone()).await;
    let started = api.start_inline(topic, StartInlineWorkflowRunRequest {
        source: format!(r#"
            try {{ await agent("catalogue target", {options}); }}
            catch (error) {{
                if (error.name !== "AgentCallError" || !error.message.includes({reason:?})) throw error;
                return {{refusal: error.message, fallback: await agent("fallback", {{model: "pinned"}})}};
            }}
            throw new Error("unexpected admission");
        "#),
        args: Value::Null,
        budget: Some(WorkflowBudget { max_agent_calls: Some(1), ..Default::default() }),
    }).await;
    wait_for_terminal(&state, started.id).await;
    let before = api.detail(started.id).await;
    assert!(
        before.run.final_output.is_some(),
        "{:?}",
        before.run.error_message
    );

    storage
        .upsert_task_definition(swage_storage::NewTaskDefinition {
            id: "new-task".into(),
            instructions: "Review the result.".into(),
            model_id: None,
            tool_permissions: None,
            output_schema: None,
            output_max_retries: None,
        })
        .await
        .expect("install task");
    config
        .models
        .entries
        .insert("new-model".into(), config.models.entries["pinned"].clone());
    storage
        .update_workflow_run_state(started.id, "interrupted", None, None, None)
        .await
        .expect("replay completed calls from the interrupted run");
    let restarted = gateway(&storage, provider.clone(), config, root.path());
    assert_eq!(resume_owed_workflow_runs(&restarted).await, 1);
    wait_for_terminal(&restarted, started.id).await;
    let resumed = WorkflowTestApi::start(restarted)
        .await
        .detail(started.id)
        .await;
    assert_eq!(
        resumed.run.final_output, before.run.final_output,
        "{:?}",
        resumed.run.error_message
    );
    assert_eq!(provider.requests.lock().expect("requests").len(), 1);
    let calls = |detail: &swage_protocol::client::workflow::WorkflowRunDetailResponse| {
        detail
            .journal
            .iter()
            .filter(|entry| entry.kind == WorkflowJournalEntryKind::AgentCall)
            .map(|entry| (entry.id, entry.seq))
            .collect::<Vec<_>>()
    };
    assert_eq!(calls(&resumed), calls(&before));
    assert_eq!(
        calls(&resumed)
            .iter()
            .map(|&(_, seq)| seq)
            .collect::<Vec<_>>(),
        [0, 1]
    );
}

async fn start_interrupted_workflow(
    storage: &Arc<SqliteStorage>,
    root: &std::path::Path,
    source: &str,
    budget: WorkflowBudget,
    observe: impl AsyncFnOnce(&WorkflowTestApi, Uuid),
) -> (SqliteStorage, Uuid, Uuid) {
    let pending = Arc::new(Notify::new());
    let state = gateway(
        storage,
        Arc::new(PendingWithoutEvidenceProvider {
            pending: pending.clone(),
        }),
        fallback_test_config(),
        root,
    );
    let topic = storage.general_scope().await.expect("topic").id;
    let api = WorkflowTestApi::start(state.clone()).await;
    let run = api
        .start_inline(
            topic,
            StartInlineWorkflowRunRequest {
                source: source.into(),
                args: Value::Null,
                budget: Some(budget),
            },
        )
        .await;
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        pending.notified().await;
        observe(&api, run.id).await;
    })
    .await
    .expect("workflow reached its interruption point");
    // Reopen the exact database image left at the interruption point.
    // Taking it before shutdown lets the old runtime drain without
    // settling anything in the journal the new gateway will read.
    let snapshot = root.join("interrupted.sqlite");
    storage
        .with_conn(|conn| {
            conn.execute(
                "VACUUM INTO ?1",
                [snapshot.to_str().expect("snapshot path")],
            )
        })
        .await
        .expect("snapshot the running gateway");
    state.workflow_shutdown.cancel();
    let recovered = SqliteStorage::open(&snapshot).expect("open interrupted gateway storage");
    (recovered, topic, run.id)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workflow_refusals_preserve_parallel_positions_through_gateway_recovery() {
    let root = crate::test_support::SwageHomeGuard::new();
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let (recovered, _, run) =
        start_interrupted_workflow(
            &storage,
            root.path(),
            r#"
            const results = await Promise.all([
                agent("first", { model: "pinned" }),
                agent("second", { model: "pinned" }),
                agent("refused", { agent: "absent", label: "Refused" }).catch(error => error.name),
            ]);
            return await agent(JSON.stringify(results), { model: "pinned" });
        "#,
            WorkflowBudget {
                max_concurrent_agent_calls: Some(1),
                max_agent_calls: Some(3),
                ..Default::default()
            },
            async |api, run| loop {
                if api.detail(run).await.journal.iter().any(|entry| {
                    entry.seq == 2 && entry.status == WorkflowJournalEntryStatus::Failed
                }) {
                    break;
                }
                tokio::task::yield_now().await;
            },
        )
        .await;
    let storage = Arc::new(recovered);
    let before = storage
        .list_workflow_journal(run)
        .await
        .expect("interrupted journal");
    assert_eq!(before.len(), 2);
    assert_eq!(before[0].status, "started", "{:?}", before[0].error_message);
    assert!(before[0].seq < 2);
    assert_eq!((before[1].seq, before[1].status.as_str()), (2, "failed"));
    assert_eq!(
        storage
            .record_gateway_interruption(chrono::Utc::now())
            .await
            .expect("boot recovery")
            .running_interrupted,
        1
    );
    let provider = Arc::new(ScriptedRecordingProvider {
        outputs: std::sync::Mutex::new(vec![scripted_text_output("served"); 3].into()),
        requests: std::sync::Mutex::new(Vec::new()),
    });
    let state = gateway(
        &storage,
        provider.clone(),
        fallback_test_config(),
        root.path(),
    );
    assert_eq!(resume_owed_workflow_runs(&state).await, 1);
    wait_for_terminal(&state, run).await;

    let resumed = WorkflowTestApi::start(state).await.detail(run).await;
    assert_eq!(
        resumed.run.final_output,
        Some(Value::String("served".into())),
        "{:?}",
        resumed.run.error_message
    );
    let requests = provider.requests.lock().expect("requests");
    assert_eq!(requests.len(), 3);
    assert!(requests[2].messages.iter().any(|message| {
        message
            .text_content()
            .contains(r#"["served","served","AgentCallError"]"#)
    }));
    let calls = resumed
        .journal
        .iter()
        .filter(|entry| entry.kind == WorkflowJournalEntryKind::AgentCall)
        .collect::<Vec<_>>();
    assert_eq!(
        calls.iter().map(|entry| entry.seq).collect::<Vec<_>>(),
        [0, 1, 2, 3]
    );
    assert_eq!(calls[before[0].seq as usize].id, before[0].id);
    assert_eq!(calls[2].id, before[1].id);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workflow_refusals_settle_the_interrupted_position_if_its_agent_is_deleted() {
    let root = crate::test_support::SwageHomeGuard::new();
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let (recovered, topic, run) = {
        let topic = storage.general_scope().await.expect("topic").id;
        storage
            .upsert_agent_definition(swage_storage::NewAgentDefinition {
                light_work: false,
                id: "removable".into(),
                topic_id: Some(topic),
                display_name: "Removable".into(),
                description: String::new(),
                instructions: String::new(),
                model_id: None,
                tool_permissions: None,
                skills: Vec::new(),
                output_schema: None,
                output_max_retries: None,
            })
            .await
            .expect("install named agent");
        start_interrupted_workflow(
            &storage, root.path(), r#"
                try { return await agent("started", { agent: "removable", model: "pinned" }); }
                catch (error) {
                    if (error.name !== "AgentCallError" || !error.message.includes("no agent definition named 'removable'")) throw error;
                    return await agent("fallback", { model: "pinned" });
                }
            "#,
            WorkflowBudget { max_agent_calls: Some(1), ..Default::default() },
            async |api, run| loop {
                let detail = api.detail(run).await;
                if only_agent_call(&detail).provider_rounds.iter().flatten().any(|round| {
                    matches!(round.outcome, WorkflowProviderRoundOutcome::Outstanding)
                }) {
                    break;
                }
                tokio::task::yield_now().await;
            },
        ).await
    };
    let storage = Arc::new(recovered);
    let before = storage
        .list_workflow_journal(run)
        .await
        .expect("interrupted journal");
    assert_eq!(before.len(), 1);
    assert_eq!(before[0].status, "started", "{:?}", before[0].error_message);
    assert!(before[0].dispatch_attempts.is_some());
    storage
        .delete_agent_definition("removable", Some(topic))
        .await
        .expect("delete agent");
    assert_eq!(
        storage
            .record_gateway_interruption(chrono::Utc::now())
            .await
            .expect("boot recovery")
            .running_interrupted,
        1
    );
    let provider = Arc::new(ScriptedRecordingProvider {
        outputs: std::sync::Mutex::new(vec![scripted_text_output("fallback served")].into()),
        requests: std::sync::Mutex::new(Vec::new()),
    });
    let state = gateway(
        &storage,
        provider.clone(),
        fallback_test_config(),
        root.path(),
    );
    assert_eq!(resume_owed_workflow_runs(&state).await, 1);
    wait_for_terminal(&state, run).await;
    let resumed = WorkflowTestApi::start(state).await.detail(run).await;
    assert_eq!(resumed.run.topic_id, topic);
    assert_eq!(
        resumed.run.final_output,
        Some(Value::String("fallback served".into())),
        "{:?}",
        resumed.run.error_message
    );
    let after = storage
        .list_workflow_journal(run)
        .await
        .expect("resumed journal");
    assert_eq!(
        (after[0].seq, after[0].id, after[0].status.as_str()),
        (0, before[0].id, "failed")
    );
    assert_eq!(after[0].dispatch_attempts, before[0].dispatch_attempts);
    assert_eq!((after[1].seq, after[1].status.as_str()), (1, "completed"));
    let interrupted_worker = resumed.journal[0]
        .agent_call
        .as_ref()
        .expect("the interrupted attempt remains visible");
    assert_eq!(
        interrupted_worker.termination,
        WorkflowWorkerTermination::Unsettled
    );
    assert!(
        interrupted_worker
            .provider_rounds
            .as_ref()
            .expect("provider rounds")
            .iter()
            .any(|round| matches!(round.outcome, WorkflowProviderRoundOutcome::Interrupted))
    );
    let workers = resumed
        .run
        .terminal_account
        .expect("terminal account")
        .workers;
    assert!(workers.failed.is_empty());
    assert_eq!(workers.unsettled[0].journal_entry_id, before[0].id);
    assert_eq!(workers.done.len(), 1);
    assert_eq!(provider.requests.lock().expect("requests").len(), 1);
}
