#![allow(clippy::unwrap_used)]

use std::{
    pin::Pin,
    sync::{Arc, Mutex},
    time::Duration,
};

use serde_json::{Value, json};
use swage_core::{
    CompletionRequest, CompletionResponse, ProviderError, StreamChunk, ToolCompletionRequest,
    ToolCompletionResponse,
};
use swage_gateway::{server::build_router, state::AppState};
use swage_provider::LlmProvider;
use swage_storage::{
    NewWorkspaceAttachment, SessionStore, SqliteStorage, Storage, TopicStore, WorkflowStore,
    WorkspaceAttachmentStore,
};
use tokio::net::TcpListener;
use tokio::process::Command;
use uuid::Uuid;

use crate::support::{ProcessEnvGuard, journey, scratch_tempdir};

struct PlacementProvider;

#[async_trait::async_trait]
impl LlmProvider for PlacementProvider {
    fn model_id(&self) -> &str {
        "placement-scripted"
    }

    async fn complete(&self, _: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        unreachable!("workflow calls stream")
    }

    async fn complete_with_tools(
        &self,
        _: ToolCompletionRequest,
    ) -> Result<ToolCompletionResponse, ProviderError> {
        unreachable!("workflow calls stream")
    }

    fn stream(
        &self,
        _: CompletionRequest,
    ) -> Pin<Box<dyn futures::Stream<Item = StreamChunk> + Send>> {
        Box::pin(futures::stream::iter([
            StreamChunk::Delta {
                content: "placed worker completed".into(),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ]))
    }
}

async fn git(repo: &std::path::Path, args: &[&str]) {
    assert!(
        Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .status()
            .await
            .unwrap()
            .success(),
        "git {args:?}"
    );
}

struct ResearchSweepProvider {
    stage_prompts: Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl LlmProvider for ResearchSweepProvider {
    fn model_id(&self) -> &str {
        "research-sweep-scripted"
    }

    async fn complete(&self, _: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        unreachable!("workflow calls stream")
    }

    async fn complete_with_tools(
        &self,
        _: ToolCompletionRequest,
    ) -> Result<ToolCompletionResponse, ProviderError> {
        unreachable!("workflow calls stream")
    }

    fn stream(
        &self,
        request: CompletionRequest,
    ) -> Pin<Box<dyn futures::Stream<Item = StreamChunk> + Send>> {
        let prompt = request
            .messages
            .iter()
            .map(swage_core::ChatMessage::text_content)
            .collect::<Vec<_>>()
            .join("\n");
        self.stage_prompts.lock().unwrap().push(prompt.clone());
        let tool_result = |call_id: &str| {
            request
                .messages
                .iter()
                .find_map(|message| {
                    if message.tool_call_id() == Some(call_id) {
                        return Some(message.text_content());
                    }
                    message.tool_replay().and_then(|parts| {
                        parts.iter().find_map(|part| match part {
                            swage_core::ToolReplayPart::ToolResult {
                                call_id: result_call_id,
                                content,
                                ..
                            } if result_call_id == call_id => Some(content.clone()),
                            _ => None,
                        })
                    })
                })
                .and_then(|content| serde_json::from_str::<Value>(&content).ok())
        };
        let text_output = |content: String| {
            vec![
                StreamChunk::Delta { content },
                StreamChunk::Done {
                    finish_reason: None,
                },
            ]
        };
        let landed_id = Uuid::from_u128(1);
        let output = if prompt.contains("You are scoping a research sweep.") {
            text_output(r#"{"sources":[{"url":"https://example.test/landed","why":"primary"},{"url":"https://example.test/failed","why":"comparison"}]}"#.to_owned())
        } else if prompt.contains("Source: https://example.test/landed") {
            match tool_result("record-landed") {
                Some(result) => text_output(format!(
                    r#"{{"url":"https://example.test/landed","recorded":true,"observation_id":"{}","note":"recorded"}}"#,
                    result["observation_id"].as_str().unwrap()
                )),
                None => vec![
                    StreamChunk::ToolUse {
                        call_id: "record-landed".into(),
                        name: "knowledge_record".into(),
                        arguments: json!({
                            "url": "https://example.test/landed",
                            "content": "The landed source supports the purpose.",
                            "extracted_text": "The landed source supports the purpose.",
                        }),
                    },
                    StreamChunk::Done {
                        finish_reason: None,
                    },
                ],
            }
        } else if prompt.contains("Source: https://example.test/failed") {
            text_output(r#"{"url":"https://example.test/failed","recorded":false,"observation_id":null,"note":"unreachable"}"#.to_owned())
        } else if prompt.contains("Organise them into the topic's knowledge base.") {
            text_output(
                r#"{"orientation_cards":0,"assertions":0,"note":"Nothing further to organise."}"#
                    .to_owned(),
            )
        } else if prompt.contains("Deliver research findings.") {
            text_output(format!(
                r#"{{"findings":[{{"claim":"The landed source supports the purpose.","citation_id":"{landed_id}","quote":"The landed source supports the purpose.","observation_id":"{landed_id}","source":"https://example.test/landed"}}],"withheld":[{{"claim":"The comparison is conclusive.","reason":"The comparison source was unreachable."}}]}}"#
            ))
        } else {
            panic!("unexpected research-sweep stage: {prompt}");
        };
        Box::pin(futures::stream::iter(output))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn saved_workflow_runs_through_the_gateway_engine_and_persists_its_final_output() {
    let root = scratch_tempdir();
    let mut environment = ProcessEnvGuard::new();
    environment.set_swage_home(root.path());
    let repo = root.path().join("placement-repo");
    tokio::fs::create_dir(&repo).await.unwrap();
    git(&repo, &["init"]).await;
    git(&repo, &["config", "user.email", "test@example.invalid"]).await;
    git(&repo, &["config", "user.name", "Test"]).await;
    tokio::fs::write(repo.join("seed"), "seed").await.unwrap();
    git(&repo, &["add", "seed"]).await;
    git(&repo, &["commit", "-m", "seed"]).await;
    let storage = Arc::new(SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    storage
        .create_workspace_attachment(NewWorkspaceAttachment {
            topic_id: topic.id,
            label: "placement repository".into(),
            path: repo.to_string_lossy().into_owned(),
            permissions: vec!["read".into(), "write".into()],
            is_trusted: true,
        })
        .await
        .unwrap();
    let state = AppState::new_with_config_root(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(PlacementProvider),
        swage_config::ResolvedConfig::default(),
        swage_gateway::tool::ToolDispatcher::allow_all(vec![]),
        None,
        root.path().to_path_buf(),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, build_router(state)).await.unwrap();
    });
    let base = format!("http://{address}");
    let client = reqwest::Client::new();
    let cwd = serde_json::to_string(&repo.to_string_lossy()).unwrap();
    let source = format!(
        r#"await agent("exercise placement listing", {{ cwd: {cwd}, isolation: "worktree", maxAttempts: 1 }});
        const placements = await workerPlacements();
        return {{ placements }};"#
    );
    let script: Value = client.post(format!("{base}/api/topics/{}/workflow-scripts", topic.id)).json(&json!({"name":"final-output","description":"engine output","source":source,"delivery_grant":null})).send().await.unwrap().error_for_status().unwrap().json().await.unwrap();
    let started: Value = client
        .post(format!(
            "{base}/api/workflow-scripts/{}/runs",
            script["id"].as_str().unwrap()
        ))
        .json(&json!({"args":null,"budget":null}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let run_id = started["id"].as_str().unwrap();
    let detail = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let detail: Value = client
                .get(format!("{base}/api/workflow-runs/{run_id}"))
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json()
                .await
                .unwrap();
            if detail["run"]["state"] == "completed" {
                break detail;
            }
            assert_ne!(detail["run"]["state"], "failed", "{detail:?}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let paths = detail["run"]["final_output"]["placements"]["paths"]
        .as_array()
        .unwrap();
    assert_eq!(paths.len(), 1, "the listing must retain the placed worker");
    assert!(
        paths[0]
            .as_str()
            .unwrap()
            .contains(&format!("worker-worktrees/{run_id}/worker-0")),
        "the final output must carry the engine's provisioned placement: {paths:?}"
    );
    server.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn shipped_research_sweep_runs_valid_arguments_through_each_staged_role() {
    let storage = Arc::new(SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    let provider = Arc::new(ResearchSweepProvider {
        stage_prompts: Mutex::new(vec![]),
    });
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::clone(&provider) as Arc<dyn LlmProvider>,
        swage_config::ResolvedConfig::default(),
        swage_gateway::tool::ToolDispatcher::allow_all(vec![Arc::new(
            swage_gateway::tool::knowledge::KnowledgeRecordTool,
        )
            as Arc<dyn swage_gateway::tool::Tool>]),
        None,
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, build_router(state)).await.unwrap();
    });
    let base = format!("http://{address}");
    let client = reqwest::Client::new();
    let scripts: Value = client
        .get(format!("{base}/api/topics/{}/workflow-scripts", topic.id))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let script_id = scripts["scripts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|script| script["name"] == "research-sweep")
        .unwrap()["id"]
        .as_str()
        .unwrap();
    let started: Value = client.post(format!("{base}/api/workflow-scripts/{script_id}/runs")).json(&json!({"args":{"subject":"contract evidence","purpose":"prove the staged research contract"},"budget":null})).send().await.unwrap().error_for_status().unwrap().json().await.unwrap();
    let run_id: Uuid = serde_json::from_value(started["id"].clone()).unwrap();
    // Observe the durable state before exercising the detail route. Reading
    // the full journal on each poll competes with the workers writing it.
    let detail: Value = journey(async {
        loop {
            let run = storage
                .get_workflow_run(run_id)
                .await
                .expect("read research sweep run")
                .expect("research sweep run exists");
            if run.state != "running" {
                assert_eq!(run.state, "completed", "research sweep run: {run:?}");
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        client
            .get(format!("{base}/api/workflow-runs/{run_id}"))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap()
    })
    .await;
    assert_eq!(detail["run"]["state"], "completed");
    assert_eq!(
        detail["run"]["final_output"]["subject"],
        "contract evidence"
    );
    assert_eq!(
        detail["run"]["final_output"]["failed_sources"][0]["url"],
        "https://example.test/failed"
    );
    let prompts = provider.stage_prompts.lock().unwrap().clone();
    assert!(
        prompts
            .iter()
            .any(|prompt| prompt.contains("scoping a research sweep"))
    );
    assert!(
        prompts
            .iter()
            .any(|prompt| prompt.contains("Gather one source"))
    );
    assert!(
        prompts
            .iter()
            .any(|prompt| prompt.contains("Organise them"))
    );
    assert!(
        prompts
            .iter()
            .any(|prompt| prompt.contains("Deliver research findings"))
    );
    // The subject names the sweep for every worker. The purpose steers the
    // stages that choose and judge material — scoping and synthesis; gather
    // workers receive the per-source contribution the scout derived from it,
    // and the organiser curates the corpus purpose-agnostically.
    for (stage_marker, carries_purpose) in [
        ("You are scoping a research sweep.", true),
        ("Gather one source", false),
        ("Organise them into the topic's knowledge base.", false),
        ("Deliver research findings.", true),
    ] {
        let stage_prompts = prompts
            .iter()
            .filter(|prompt| prompt.contains(stage_marker))
            .collect::<Vec<_>>();
        assert!(
            !stage_prompts.is_empty(),
            "{stage_marker} must dispatch at least one staged worker"
        );
        for prompt in stage_prompts {
            assert!(
                prompt.contains("contract evidence"),
                "{stage_marker} must receive the submitted subject: {prompt}"
            );
            if carries_purpose {
                assert!(
                    prompt.contains("prove the staged research contract"),
                    "{stage_marker} must receive the submitted purpose: {prompt}"
                );
            }
        }
    }

    let journal = storage.list_workflow_journal(run_id).await.unwrap();
    let stage_contracts = [
        (
            "You are scoping a research sweep.",
            vec![
                "web_search",
                "url_fetch",
                "browser_navigate",
                "browser_snapshot",
            ],
            swage_config::RESERVED_WORKFLOW_AGENT_ID,
        ),
        (
            "Gather one source",
            vec![
                "web_search",
                "url_fetch",
                "browser_navigate",
                "browser_snapshot",
                "knowledge_record",
            ],
            swage_config::RESERVED_WORKFLOW_AGENT_ID,
        ),
        (
            "Organise them into the topic's knowledge base.",
            vec![
                "knowledge_orient",
                "knowledge_search",
                "knowledge_curate",
                "knowledge_curate_orientation",
            ],
            swage_config::RESERVED_WORKFLOW_AGENT_ID,
        ),
        (
            "Deliver research findings",
            vec!["knowledge_search", "knowledge_cite"],
            swage_config::RESERVED_WORKFLOW_AGENT_ID,
        ),
    ];
    for (marker, expected_tools, expected_agent_id) in stage_contracts {
        let entries = journal
            .iter()
            .filter(|entry| {
                entry.kind == "agent_call"
                    && entry.request["prompt"]
                        .as_str()
                        .is_some_and(|prompt| prompt.contains(marker))
            })
            .collect::<Vec<_>>();
        assert!(!entries.is_empty(), "journalled {marker} dispatch");
        for entry in entries {
            let session_id = entry.result.as_ref().unwrap()["session_id"]
                .as_str()
                .unwrap()
                .parse()
                .unwrap();
            let session = storage.get_session(session_id).await.unwrap().unwrap();
            assert_eq!(
                session
                    .dispatch_bounds
                    .tools
                    .as_ref()
                    .expect("stored tool grant"),
                &expected_tools,
                "{marker} must retain its exact dispatched tool grant; journal: {entry:?}; session: {session:?}"
            );
            assert_eq!(
                session.agent_id, expected_agent_id,
                "{marker} dispatches as a bare workflow worker — the sweep's roles are dispatches inside the script, never picker-visible definitions"
            );
        }
    }
    server.abort();
}
