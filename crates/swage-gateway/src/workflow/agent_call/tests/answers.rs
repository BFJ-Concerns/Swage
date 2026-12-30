use super::{
    AgentCallRequest, AppState, Arc, Path, ScriptedRecordingProvider, SqliteStorage, State,
    TopicStore, Uuid, WorkflowStore, get_run, scripted_state, scripted_text_output,
    send_worker_call, spawn_worker_call_host, workflow_journey,
};

async fn asking_worker() -> (
    AppState,
    swage_storage::WorkflowRunRecord,
    Arc<ScriptedRecordingProvider>,
) {
    let storage = Arc::new(SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    let run = storage
        .create_workflow_run(swage_storage::fixtures::new_workflow_run(topic.id))
        .await
        .unwrap();
    let (state, provider) = with_echo(
        &storage,
        vec![
            ask("workflow-echo"),
            scripted_text_output("Waiting for permission"),
            scripted_text_output("Result after the decision"),
        ],
    );
    (state, run, provider)
}

fn ask(id: &str) -> Vec<swage_core::StreamChunk> {
    vec![
        swage_core::StreamChunk::ToolUse {
            call_id: id.into(),
            name: "echo".into(),
            arguments: serde_json::json!({ "text": "workflow" }),
        },
        swage_core::StreamChunk::Done {
            finish_reason: None,
        },
    ]
}

fn with_echo(
    storage: &Arc<SqliteStorage>,
    outputs: Vec<Vec<swage_core::StreamChunk>>,
) -> (AppState, Arc<ScriptedRecordingProvider>) {
    let (state, provider) = scripted_state(storage, outputs);
    state.replace_runtime(
        crate::fixtures::sandboxed_config_with_approvals(vec![
            swage_config::model::RequireApprovalEntry::Simple("echo".into()),
        ]),
        state.active_provider(),
        crate::tool::ToolDispatcher::allow_all(vec![
            Arc::new(crate::test_support::echo_tool()) as Arc<dyn crate::tool::Tool>
        ]),
    );
    (state, provider)
}

fn request() -> AgentCallRequest {
    AgentCallRequest {
        agent: Some("gateway".into()),
        ..swage_workflow::fixtures::agent_call_request("Use echo".into())
    }
}

async fn open_question(state: &AppState, run: Uuid) -> swage_storage::ApprovalRequest {
    loop {
        let questions = state.storage.list_all_pending().await.unwrap();
        if let Some(question) = questions.first() {
            assert_eq!(question.tool_name.as_deref(), Some("echo"));
            let turn = question.place.as_ref().unwrap().turn_id.unwrap();
            if state
                .storage
                .get_turn(turn)
                .await
                .unwrap()
                .is_some_and(|turn| turn.state == swage_storage::TurnState::Completed)
            {
                let calls = state.storage.list_tool_calls_by_turn(turn).await.unwrap();
                assert_eq!(calls[0].status.as_deref(), Some("waiting"));
                let detail = get_run(State(state.clone()), Path(run)).await.unwrap().0;
                assert_eq!(
                    detail.journal[0]
                        .agent_call
                        .as_ref()
                        .unwrap()
                        .waiting_for_permission,
                    Some(true)
                );
                return question.clone();
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_script_gets_the_workers_reply_after_either_answer() {
    workflow_journey(async {
        for decision in ["approved", "rejected"] {
            let (state, run, provider) = asking_worker().await;
            let (tx, host) = spawn_worker_call_host(state.clone(), &run);
            let call = tokio::spawn(async move { send_worker_call(&tx, request(), None).await });
            let question = open_question(&state, run.id).await;
            assert!(!call.is_finished());
            assert_eq!(provider.requests.lock().unwrap().len(), 2);
            let approved = decision == "approved";
            if approved {
                provider
                    .outputs
                    .lock()
                    .unwrap()
                    .push_front(ask("echo-after-approval"));
            }
            crate::approval_scope::decide_approval(
                &state,
                &question,
                serde_json::from_value(serde_json::json!({"decision":decision,"scope":"once"}))
                    .unwrap(),
            )
            .await
            .unwrap();
            let result = call.await.unwrap().unwrap();
            host.await.unwrap();
            assert_eq!(result.output, "Result after the decision");
            assert_eq!(result.session_id, Some(question.place.unwrap().session_id));
            let calls = state
                .storage
                .list_tool_calls_by_turn(result.turn_id.unwrap())
                .await
                .unwrap();
            if approved {
                assert_eq!(calls.len(), 1);
                assert_eq!(calls[0].status.as_deref(), Some("success"));
            } else {
                assert!(calls.is_empty());
            }
            assert_eq!(
                provider.requests.lock().unwrap().len(),
                if approved { 4 } else { 3 }
            );
            assert!(state.storage.list_all_pending().await.unwrap().is_empty());
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restart_keeps_the_workers_question_until_stop_closes_it() {
    use super::{
        CancellationToken, HostCommand, Mutex, cancel_run, launch_existing_run, wait_for_terminal,
    };
    use crate::workflow::test_support::wait_for_active_workflow_run_release;
    use swage_storage::ApprovalState;
    use tokio::sync::oneshot;

    workflow_journey(async {
        let (state, run, provider) = asking_worker().await;
        let (tx, host) = spawn_worker_call_host(state.clone(), &run);
        let stop = CancellationToken::new();
        let (reply, receive) = oneshot::channel();
        tx.send(HostCommand::Agent {
            request: request(),
            resolved_working_directory: None,
            cancellation: stop.clone(),
            reply,
        })
        .unwrap();
        let question = open_question(&state, run.id).await;
        stop.cancel();
        drop(tx);
        host.await.unwrap();
        assert!(receive.await.unwrap().is_err());
        assert_eq!(
            state.storage.list_all_pending().await.unwrap()[0].id,
            question.id
        );

        // A new engine sees only the durable records of the first one.
        let journal = state.storage.list_workflow_journal(run.id).await.unwrap();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let park = CancellationToken::new();
        let host = tokio::spawn(super::run_host_commands(
            state.clone(),
            run.id,
            run.topic_id,
            vec![],
            vec![],
            None,
            None,
            super::WorkflowBudget::default(),
            journal,
            Arc::default(),
            Arc::default(),
            Arc::new(Mutex::new(std::collections::HashMap::new())),
            park,
            super::PARK_TIMER_THRESHOLD_MS,
            rx,
        ));
        let call = tokio::spawn(async move { send_worker_call(&tx, request(), None).await });
        crate::approval_scope::decide_approval(
            &state,
            &question,
            serde_json::from_value(serde_json::json!({"decision":"rejected"})).unwrap(),
        )
        .await
        .unwrap();
        let reply = call.await.unwrap().unwrap();
        host.await.unwrap();
        assert_eq!(reply.session_id, Some(question.place.unwrap().session_id));
        assert_eq!(provider.requests.lock().unwrap().len(), 3);

        let (state, run, _) = asking_worker().await;
        launch_existing_run(
            state.clone(),
            run.clone(),
            "return await agent('Use echo', {agent:'gateway'});".into(),
            None,
        )
        .await
        .unwrap();
        let question = open_question(&state, run.id).await;
        cancel_run(
            State(state.clone()),
            crate::config_change::RouteCaller::default(),
            Path(run.id),
        )
        .await
        .unwrap();
        wait_for_terminal(&state, run.id).await;
        wait_for_active_workflow_run_release(&state, run.id).await;
        let closed = state
            .storage
            .get_approval(question.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(closed.state, ApprovalState::Expired);
        assert!(closed.offered.is_empty());
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn two_questions_survive_restart_and_leave_room_for_other_work() {
    use super::{
        Json, StartInlineWorkflowRunRequest, WorkflowBudget, start_inline_run,
        wait_for_provider_requests, wait_for_run_state,
    };
    use crate::workflow::{
        resumption::resume_owed_workflow_runs,
        test_support::{grant_workspace, seed_git_repo, wait_for_active_workflow_run_release},
    };
    use swage_storage::ApprovalStore;

    let root = tempfile::tempdir().unwrap();
    let db = root.path().join("work.db");
    let repo = root.path().join("repo");
    seed_git_repo(&repo);
    let workers = root.path().join("workers");
    let (id, questions, edit) = {
        let storage = Arc::new(SqliteStorage::open(&db).unwrap());
        let topic = storage.general_scope().await.unwrap();
        grant_workspace(&storage, topic.id, &repo).await;
        let (state, provider) = with_echo(
            &storage,
            vec![
                ask("one"),
                scripted_text_output("Waiting for one"),
                ask("two"),
                scripted_text_output("Waiting for two"),
                scripted_text_output("Independent result"),
            ],
        );
        let state = state.with_worktree_root(&workers);
        let Json(started) = start_inline_run(
            State(state.clone()),
            Path(topic.id),
            Json(StartInlineWorkflowRunRequest {
                source: r#"const replies = await Promise.all(["First", "Second", "Other"].map(
                (prompt, index) => agent(prompt, index === 0
                    ? {agent:"gateway", cwd:args.repo, isolation:"worktree"}
                    : {agent:"gateway"})));
                return replies.sort();"#
                    .into(),
                args: serde_json::json!({"repo":repo}),
                budget: Some(WorkflowBudget {
                    max_concurrent_agent_calls: Some(1),
                    ..Default::default()
                }),
            }),
        )
        .await
        .unwrap();
        wait_for_provider_requests(&provider, 5).await;
        tokio::time::timeout(crate::test_support::HANG_BOUND, async {
            loop {
                let journal = storage.list_workflow_journal(started.id).await.unwrap();
                if journal
                    .iter()
                    .any(|entry| entry.kind == "agent_call" && entry.status == "completed")
                {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let questions = storage.list_all_pending().await.unwrap();
        assert_eq!(questions.len(), 2);
        assert_eq!(provider.requests.lock().unwrap().len(), 5);
        let checkouts = state.worktree_host.list_owner(started.id).await;
        assert_eq!(checkouts.len(), 1);
        let edit = checkouts[0].path.join("seed");
        std::fs::write(&edit, "unfinished draft").unwrap();
        crate::shutdown::shutdown_active_turns(&state).await;
        wait_for_active_workflow_run_release(&state, started.id).await;
        state.worktree_host.shutdown(state.storage.as_ref()).await;
        assert_eq!(std::fs::read_to_string(&edit).unwrap(), "unfinished draft");
        (started.id, questions, edit)
    };

    let storage = Arc::new(SqliteStorage::open(&db).unwrap());
    storage
        .record_gateway_interruption(chrono::Utc::now())
        .await
        .unwrap();
    crate::shutdown::recover_expired_approvals(storage.as_ref())
        .await
        .unwrap();
    let (state, provider) = with_echo(
        &storage,
        vec![
            scripted_text_output("First answer"),
            scripted_text_output("Second answer"),
        ],
    );
    let state = state.with_worktree_root(&workers);
    let claims = state.worktree_recovery_claims().await.unwrap();
    state.worktree_host.recover(&claims).await.unwrap();
    assert_eq!(resume_owed_workflow_runs(&state).await, 1);
    let pending = storage.list_all_pending().await.unwrap();
    assert_eq!(pending.len(), 2);
    for (question, decision) in questions.iter().zip(["approved", "rejected"]) {
        let current = pending.iter().find(|item| item.id == question.id).unwrap();
        crate::approval_scope::decide_approval(
            &state,
            current,
            serde_json::from_value(serde_json::json!({"decision":decision,"scope":"once"}))
                .unwrap(),
        )
        .await
        .unwrap();
    }
    let run = wait_for_run_state(&storage, id, "completed").await;
    assert_eq!(
        run.final_output.unwrap(),
        serde_json::json!(["First answer", "Independent result", "Second answer"])
    );
    assert_eq!(provider.requests.lock().unwrap().len(), 2);
    assert!(storage.list_all_pending().await.unwrap().is_empty());
    assert_eq!(std::fs::read_to_string(edit).unwrap(), "unfinished draft");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_script_withdraws_a_sibling_workers_question_without_an_answer() {
    use super::{Json, launch_existing_run, wait_for_terminal};
    use crate::workflow::run_event::post_run_event;
    use swage_protocol::client::workflow::PostWorkflowRunEventRequest;
    use swage_storage::ApprovalState;

    workflow_journey(async {
        for (failure, reason, rounds) in [
            (
                "throw new Error('report abandoned');",
                "report abandoned",
                2,
            ),
            (
                r#"await agent("Other work", {agent:"gateway", maxAttempts:1});"#,
                "other worker failed",
                3,
            ),
        ] {
            let (state, run, provider) = asking_worker().await;
            let source = format!(
                r#"
                await Promise.all([
                    agent("Use echo", {{agent:"gateway"}}),
                    (async () => {{
                        await awaitEvent({{kinds:["operator.decision"]}});
                        {failure}
                    }})()
                ]);
            "#
            );
            launch_existing_run(state.clone(), run.clone(), source, None)
                .await
                .unwrap();
            let question = open_question(&state, run.id).await;
            provider
                .outputs
                .lock()
                .unwrap()
                .push_front(vec![swage_core::StreamChunk::Error {
                    message: "other worker failed".into(),
                }]);
            post_run_event(
                State(state.clone()),
                crate::config_change::RouteCaller::default(),
                Path(run.id),
                Json(PostWorkflowRunEventRequest {
                    kind: "operator.decision".into(),
                    payload: serde_json::Value::Null,
                }),
            )
            .await
            .unwrap();
            wait_for_terminal(&state, run.id).await;
            let ended = state
                .storage
                .get_workflow_run(run.id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(ended.state, "failed");
            assert!(
                ended
                    .error_message
                    .as_deref()
                    .is_some_and(|e| e.contains(reason)),
                "{:?}",
                ended.error_message
            );
            let closed = state
                .storage
                .get_approval(question.id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(closed.state, ApprovalState::Expired);
            assert!(closed.offered.is_empty());
            assert_eq!(provider.requests.lock().unwrap().len(), rounds);
        }
    })
    .await;
}
