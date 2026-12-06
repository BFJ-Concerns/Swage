use std::pin::Pin;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
};
use serde_json::{Value, json};
use swage_config::ResolvedConfig;
use swage_core::{
    ChatMessage, CompletionRequest, CompletionResponse, FinishReason, ProviderError, Role,
    StreamChunk, ToolCompletionRequest, ToolCompletionResponse,
};
use swage_protocol::client::{
    settings::CompactionThresholdConfig,
    turn_graph::{
        RevisionActivation, StepFiller, StepPosition, TurnGraph, TurnGraphRevision, TurnSlot,
    },
};
use swage_provider::LlmProvider;
use swage_storage::{
    AgentDefinitionStore, AgentMessageStore, AuditStore, ContextSnapshotStore, MessageStore,
    SessionStore, ThreadStore, TopicStore, TurnStore,
    model::{AppendMessage, MessageOrigin, NewThread},
};
use tokio::sync::{Mutex, Notify, mpsc};
use tower::ServiceExt;
use uuid::Uuid;

use crate::{state::AppState, turn::tests::CapturingMultiRoundProvider};

struct SummaryProvider {
    conversation: CapturingMultiRoundProvider,
    first: AtomicBool,
    reached_summary: Notify,
    finish_summary: Notify,
}

#[async_trait::async_trait]
impl LlmProvider for SummaryProvider {
    fn model_id(&self) -> &str {
        self.conversation.model_id()
    }

    async fn complete(
        &self,
        request: CompletionRequest,
    ) -> Result<CompletionResponse, ProviderError> {
        assert_eq!(request.messages.last().unwrap().text_content(), "prepared");
        if !self.first.swap(true, Ordering::SeqCst) {
            self.reached_summary.notify_one();
            self.finish_summary.notified().await;
        }
        Ok(CompletionResponse {
            content: "prepared → summarised".into(),
            input_tokens: 1,
            output_tokens: 1,
            usage_reported: true,
            finish_reason: FinishReason::Stop,
            provider_stop_reason: None,
            cost: None,
            model: None,
        })
    }

    async fn complete_with_tools(
        &self,
        _: ToolCompletionRequest,
    ) -> Result<ToolCompletionResponse, ProviderError> {
        unreachable!("the scripted turn uses no tools")
    }

    fn stream(
        &self,
        request: CompletionRequest,
    ) -> Pin<Box<dyn futures::Stream<Item = StreamChunk> + Send>> {
        self.conversation.stream(request)
    }
}

async fn request(
    router: &Router,
    method: &str,
    path: &str,
    body: Value,
    status: StatusCode,
) -> Value {
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let response_status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 2_000_000)
        .await
        .unwrap();
    let result = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(response_status, status, "{path}: {result}");
    result
}

async fn propose(router: &Router, graph: &TurnGraph) -> TurnGraphRevision {
    serde_json::from_value(
        request(
            router,
            "POST",
            "/api/turn-graph/revisions",
            json!({"graph": graph}),
            StatusCode::OK,
        )
        .await,
    )
    .unwrap()
}

async fn assert_succession(
    storage: &swage_storage::SqliteStorage,
    session_id: Uuid,
    revision: u32,
) {
    let thread = storage.list_by_session(session_id).await.unwrap().remove(0);
    let turn = storage
        .list_turns_by_thread(thread.id)
        .await
        .unwrap()
        .remove(0);
    let report: Value =
        serde_json::from_str(&storage.get_snapshot(turn.id).await.unwrap().unwrap()).unwrap();
    assert_eq!(report["turn_graph"]["revision"], revision);
    assert_eq!(
        report["turn_graph"]["succession"]["served"], "plugin summary-fixture",
        "{report}"
    );
    let events = storage
        .list_audit_events_by_session(session_id)
        .await
        .unwrap();
    let mut completed = events
        .iter()
        .filter(|event| event.event_kind == "turn_graph_step")
        .collect::<Vec<_>>();
    completed.sort_by(|a, b| a.entity_id.cmp(&b.entity_id));
    assert_eq!(
        completed
            .iter()
            .map(|event| event.entity_id.as_str())
            .collect::<Vec<_>>(),
        ["add_title", "finish_notes", "prepare_notes", "succession"],
    );
    let final_step = completed
        .iter()
        .find(|event| event.entity_id == "finish_notes")
        .unwrap();
    assert_eq!(
        final_step.metadata["result"]["summary"],
        "prepared → summarised → titled → finished"
    );
    for event in completed {
        assert_eq!(event.metadata["outcome"], "completed");
        assert_eq!(event.metadata["revision"], revision);
        assert_eq!(event.metadata["turn_id"], json!(turn.id));
    }
    let completion = events
        .iter()
        .find(|event| event.event_kind == "plugin_completion")
        .unwrap();
    assert_eq!(completion.metadata["function"], "succession");
    assert_eq!(completion.metadata["turn_id"], json!(turn.id));
    assert!(completion.metadata["invocation_id"].is_string());
}

#[tokio::test(flavor = "multi_thread")]
async fn installed_succession_steps_follow_the_turns_captured_revision() {
    let root = tempfile::tempdir().unwrap();
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    let (conversation, captured) = CapturingMultiRoundProvider::new(vec![
        vec![
            StreamChunk::Delta {
                content: "Done.".into()
            },
            StreamChunk::Done {
                finish_reason: Some(FinishReason::Stop)
            },
        ];
        2
    ]);
    let provider = Arc::new(SummaryProvider {
        conversation,
        first: AtomicBool::new(false),
        reached_summary: Notify::new(),
        finish_summary: Notify::new(),
    });
    let mut config = ResolvedConfig::default();
    config.sandbox.enabled = false;
    config.runtime.context.compaction_threshold = Some(CompactionThresholdConfig::Tokens(4_000));
    let state = AppState::new_with_config_root(
        storage.clone(),
        storage.clone(),
        provider.clone(),
        config,
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
        root.path().to_owned(),
    );
    state.turn_graph.load().await.unwrap();
    let router = crate::server::build_router(state.clone());

    let path = root.path().join("summary-fixture");
    std::fs::create_dir(&path).unwrap();
    std::fs::write(
        path.join("plugin.toml"),
        r#"
        name = "summary-fixture"
        version = "1"
        description = "Exercises succession steps."
        script = "plugin.js"
        grants = ["model"]
        [[provides.slots]]
        name = "prepare_notes"
        [[provides.slots]]
        name = "succession"
        [[provides.slots]]
        name = "add_title"
    "#,
    )
    .unwrap();
    std::fs::write(
        path.join("plugin.js"),
        r#"
        swage.provide.slot("prepare_notes", (input) => ({
            ...input, messages: [...input.messages, {role: "user", content: "prepared"}]
        }));
        swage.provide.slot("succession", async (input) => ({
            summary: (await swage.complete(input)).content
        }));
        swage.provide.slot("add_title", ({summary}) => ({summary: summary + " → titled"}));
    "#,
    )
    .unwrap();
    request(
        &router,
        "POST",
        "/api/plugins",
        json!({"source_path": path}),
        StatusCode::OK,
    )
    .await;
    request(
        &router,
        "PUT",
        "/api/plugins/summary-fixture/enablement",
        json!({"enabled": true}),
        StatusCode::OK,
    )
    .await;
    request(
        &router,
        "POST",
        &format!("/api/topics/{}/workflow-scripts", topic.id),
        json!({
            "name": "finish-notes",
            "description": "Finish the notes.",
            "source": "return {summary: args.summary + ' → finished'};",
        }),
        StatusCode::OK,
    )
    .await;

    let mut graph = TurnGraph::shipped();
    for step in &mut graph.steps {
        step.filler = StepFiller::Builtin;
    }
    let baseline = propose(&router, &graph).await;
    assert_eq!(baseline.activation, RevisionActivation::Active);
    let index = graph
        .steps
        .iter()
        .position(|step| step.slot == TurnSlot::Succession)
        .unwrap();
    let steps: Vec<_> = serde_json::from_value(json!([
        {"id":"prepare_notes","slot":"succession","position":"before","filler":{"kind":"plugin","name":"summary-fixture"}},
        {"id":"succession","slot":"succession","filler":{"kind":"plugin","name":"summary-fixture"}},
        {"id":"add_title","slot":"succession","position":"after","filler":{"kind":"plugin","name":"summary-fixture"}},
        {"id":"finish_notes","slot":"succession","position":"after","filler":{"kind":"workflow","name":"finish-notes"}}
    ])).unwrap();
    graph.steps.splice(index..=index, steps);
    let edited = propose(&router, &graph).await;
    assert_eq!(edited.activation, RevisionActivation::Active, "{edited:?}");
    let diff = request(
        &router,
        "GET",
        &format!(
            "/api/turn-graph/diff/{}/{}",
            baseline.revision, edited.revision
        ),
        Value::Null,
        StatusCode::OK,
    )
    .await;
    assert_eq!(diff["steps_added"].as_array().unwrap().len(), 3);
    assert_eq!(diff["steps_refilled"][0]["id"], "succession");

    let mut refused = graph.clone();
    refused.steps[index].id = "missing_handler".into();
    let refused = propose(&router, &refused).await;
    assert_eq!(refused.activation, RevisionActivation::Failed);
    assert!(refused.failure.unwrap().contains("missing_handler"));
    // A shadow can compare a bare succession body. Added steps would change
    // the inputs or outputs the live and shadow paths compare.
    for position in [StepPosition::Before, StepPosition::After] {
        let mut shadowed = graph.clone();
        shadowed.steps.retain(|step| {
            step.slot != TurnSlot::Succession
                || matches!(step.position, StepPosition::Body)
                || step.position == position
        });
        shadowed.branches = serde_json::from_value(json!([{
            "id": "comparison",
            "from": "succession",
            "steps": [{ "id": "shadow", "slot": "succession", "filler": { "kind": "builtin" } }]
        }]))
        .unwrap();
        let refused = propose(&router, &shadowed).await;
        assert_eq!(
            refused.activation,
            RevisionActivation::Failed,
            "{refused:?}"
        );
        assert!(refused.failure.unwrap().contains("before or after steps"));
    }
    let listed = request(
        &router,
        "GET",
        "/api/turn-graph",
        Value::Null,
        StatusCode::OK,
    )
    .await;
    assert_eq!(listed["active"], edited.revision);

    let session = storage
        .create_session(swage_storage::fixtures::new_session(topic.id))
        .await
        .unwrap();
    let thread = ThreadStore::create(
        &*storage,
        NewThread {
            session_id: session.id,
            agent_id: session.agent_id.clone(),
        },
    )
    .await
    .unwrap();
    let long_history = "older conversation ".repeat(3_500);
    storage
        .append_message(AppendMessage {
            client_id: None,
            thread_id: thread.id,
            attachments: vec![],
            turn_id: None,
            client_id: None,
            role: Role::User,
            origin: MessageOrigin::User,
            delivered: false,
            content: long_history.clone(),
            agent_id: session.agent_id,
        })
        .await
        .unwrap();
    let session_id = session.id;
    let ordinary = tokio::spawn(async move {
        let (tx, _rx) = mpsc::unbounded_channel();
        crate::turn::process_turn(
            &state,
            session_id,
            None,
            crate::turn::TurnInput::from("Continue."),
            tx,
            Arc::new(Mutex::new(crate::subscription::SubscriptionState::new(
                true,
            ))),
            None,
        )
        .await
        .unwrap();
    });
    tokio::time::timeout(Duration::from_secs(15), provider.reached_summary.notified())
        .await
        .unwrap();
    graph.steps.retain(|step| step.slot != TurnSlot::Succession);
    let removed = propose(&router, &graph).await;
    assert_eq!(
        removed.activation,
        RevisionActivation::Active,
        "{removed:?}"
    );
    provider.finish_summary.notify_one();
    ordinary.await.unwrap();
    assert_succession(&storage, session_id, edited.revision).await;

    let restored = request(
        &router,
        "POST",
        &format!("/api/turn-graph/revisions/{}/activate", edited.revision),
        Value::Null,
        StatusCode::OK,
    )
    .await;
    assert_eq!(restored["activation"], "active");

    storage
        .upsert_agent_definition(swage_storage::NewAgentDefinition {
            id: "child".into(),
            topic_id: Some(topic.id),
            display_name: "Child".into(),
            description: String::new(),
            instructions: String::new(),
            model_id: None,
            tool_permissions: None,
            skills: Vec::new(),
            output_schema: None,
            output_max_retries: None,
        })
        .await
        .unwrap();
    let message = request(
        &router,
        "POST",
        "/api/messages",
        json!({
            "sender_agent_id": "sender",
            "recipient_agent_id": "child",
            "kind": "delegate",
            "topic_id": topic.id,
            "payload": {
                "task": "Continue delegated work.",
                "context": [ChatMessage::new(Role::User, long_history)],
            },
        }),
        StatusCode::CREATED,
    )
    .await;
    let message_id = serde_json::from_value(message["id"].clone()).unwrap();
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let record = storage
                .get_agent_message(message_id)
                .await
                .unwrap()
                .unwrap();
            match record.status {
                swage_core::MessageStatus::Delivered => break,
                swage_core::MessageStatus::Failed => panic!("{:?}", record.failure_reason),
                _ => tokio::time::sleep(Duration::from_millis(20)).await,
            }
        }
    })
    .await
    .unwrap();
    let child = storage
        .list_sessions_by_agent_id("child")
        .await
        .unwrap()
        .remove(0);
    assert_succession(&storage, child.id, edited.revision).await;

    let requests = captured.lock().unwrap();
    assert_eq!(requests.len(), 2);
    for (request, pending) in requests
        .iter()
        .zip(["Continue.", "Continue delegated work."])
    {
        assert!(request.messages.iter().any(|m| {
            m.text_content()
                .contains("prepared → summarised → titled → finished")
        }));
        assert!(
            request
                .messages
                .last()
                .unwrap()
                .text_content()
                .contains(pending)
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn saved_succession_workflows_receive_the_callers_catalogue_key() {
    use swage_storage::WorkflowStore;

    let root = tempfile::tempdir().unwrap();
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    let (provider, captured) = CapturingMultiRoundProvider::new(vec![vec![
        StreamChunk::Delta {
            content: "Done.".into(),
        },
        StreamChunk::Done {
            finish_reason: Some(FinishReason::Stop),
        },
    ]]);
    let key = "chosen";
    let mut config = ResolvedConfig::default();
    config.models.default = key.into();
    config.set_default_model_id("upstream-id".into());
    config.sandbox.enabled = false;
    config.runtime.context.compaction_threshold = Some(CompactionThresholdConfig::Tokens(4_000));
    let state = AppState::new_with_config_root(
        storage.clone(),
        storage.clone(),
        Arc::new(provider),
        crate::test_support::with_mock_provider_entries(config),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
        root.path().to_owned(),
    );
    state.turn_graph.load().await.unwrap();
    let router = crate::server::build_router(state.clone());
    request(
        &router,
        "POST",
        &format!("/api/topics/{}/workflow-scripts", topic.id),
        json!({
            "name": "saved-summary",
            "description": "Summarise the conversation.",
            "source": r#"
                export const meta = {
                    modelRoles: {"summary":{"defaultModel":"missing", "overrideFrom":"/model"}}
                };
                return {summary: "Summary by " + workerModel("summary")};
            "#,
        }),
        StatusCode::OK,
    )
    .await;
    request(
        &router,
        "POST",
        &format!("/api/topics/{}/workflow-scripts", topic.id),
        json!({
            "name": "prepare-summary",
            "description": "Prepare the messages for the summary.",
            "source": r#"
                export const meta = {
                    modelRoles: {"summary":{"defaultModel":"missing", "overrideFrom":"/model"}}
                };
                workerModel("summary");
                return args;
            "#,
        }),
        StatusCode::OK,
    )
    .await;
    let mut graph = TurnGraph::shipped();
    for step in &mut graph.steps {
        step.filler = if step.slot == TurnSlot::Succession {
            StepFiller::Workflow {
                name: "saved-summary".into(),
            }
        } else {
            StepFiller::Builtin
        };
    }
    let body = graph
        .steps
        .iter()
        .position(|step| step.slot == TurnSlot::Succession)
        .unwrap();
    graph.steps.insert(
        body,
        serde_json::from_value(json!({
            "id": "prepare_summary", "slot": "succession", "position": "before",
            "filler": {"kind": "workflow", "name": "prepare-summary"}
        }))
        .unwrap(),
    );
    assert_eq!(
        propose(&router, &graph).await.activation,
        RevisionActivation::Active
    );
    let session = storage
        .create_session(swage_storage::fixtures::new_session(topic.id))
        .await
        .unwrap();
    let thread = ThreadStore::create(
        &*storage,
        NewThread {
            session_id: session.id,
            agent_id: session.agent_id.clone(),
        },
    )
    .await
    .unwrap();
    storage
        .append_message(AppendMessage {
            client_id: None,
            thread_id: thread.id,
            attachments: vec![],
            turn_id: None,
            role: Role::User,
            origin: MessageOrigin::User,
            delivered: false,
            content: "older conversation ".repeat(3_500),
            agent_id: session.agent_id,
        })
        .await
        .unwrap();
    let (tx, _rx) = mpsc::unbounded_channel();
    crate::turn::process_turn(
        &state,
        session.id,
        None,
        crate::turn::TurnInput::from("Continue."),
        tx,
        Arc::new(Mutex::new(crate::subscription::SubscriptionState::new(
            true,
        ))),
        None,
    )
    .await
    .unwrap();

    let runs = storage.list_workflow_runs(topic.id).await.unwrap();
    assert_eq!(runs.len(), 2);
    for run in runs {
        assert_eq!(run.state, "completed");
        assert_eq!(run.args["model"], key);
        assert_eq!(run.models.inherited.as_deref(), Some(key));
        assert_eq!(run.models.roles["summary"], key);
    }
    let requests = captured.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert!(
        requests[0]
            .messages
            .iter()
            .any(|message| message.text_content().contains("Summary by chosen"))
    );
}
