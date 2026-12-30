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
    let (state, provider) = scripted_state(
        &storage,
        vec![
            vec![
                swage_core::StreamChunk::ToolUse {
                    call_id: "workflow-echo".into(),
                    name: "echo".into(),
                    arguments: serde_json::json!({ "text": "workflow" }),
                },
                swage_core::StreamChunk::Done {
                    finish_reason: None,
                },
            ],
            scripted_text_output("Waiting for permission"),
            scripted_text_output("Result after the decision"),
        ],
    );
    state.replace_runtime(
        crate::fixtures::sandboxed_config_with_approvals(vec![
            swage_config::model::RequireApprovalEntry::Simple("echo".into()),
        ]),
        state.active_provider(),
        crate::tool::ToolDispatcher::allow_all(vec![Arc::new(crate::test_support::echo_tool())]),
    );
    (state, run, provider)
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
                provider.outputs.lock().unwrap().push_front(vec![
                    swage_core::StreamChunk::ToolUse {
                        call_id: "echo-after-approval".into(),
                        name: "echo".into(),
                        arguments: serde_json::json!({ "text": "workflow" }),
                    },
                    swage_core::StreamChunk::Done {
                        finish_reason: None,
                    },
                ]);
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
