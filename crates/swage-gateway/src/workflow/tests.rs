use std::sync::Arc;

use axum::extract::State;
use serde_json::Value;
use swage_protocol::client::workflow::StartWorkflowRunRequest;
use swage_storage::{
    CitationStore, NewSourceObservation, ObservationOrigin, ObservationStore, OrientationCardStore,
    SqliteStorage, Storage, TopicStore, WorkflowStore,
};
use uuid::Uuid;

use crate::error::{Json, Path};
use crate::state::AppState;
use crate::test_support::NamedTool;
use crate::workflow::start::{source_hash, start_saved_run};
use crate::workflow::test_support::{research_sweep_id, scripted_text_output, wait_for_terminal};

#[tokio::test(flavor = "multi_thread")]
async fn research_sweep_executes_its_gather_organise_and_synthesis_contract() {
    let _swage_home = crate::test_support::SwageHomeGuard::new();
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let deduplicated = storage
        .record_observation(NewSourceObservation {
            topic_id: topic.id,
            origin: ObservationOrigin {
                url: Some("https://example.test/landed".into()),
                local_path: None,
            },
            retrieved_at: chrono::Utc::now(),
            body_sha256: source_hash(RESEARCH_SWEEP_QUOTE),
            body_bytes: RESEARCH_SWEEP_QUOTE.len() as u64,
            media_type: "text/plain".into(),
            capture_scope: None,
        })
        .await
        .expect("seed deduplicated source");
    let provider = Arc::new(ResearchSweepRecordingProvider {
        requests: std::sync::Mutex::new(Vec::new()),
        observation_id: std::sync::Mutex::new(None),
    });
    let placeholder_tool_names = [
        "web_search",
        "browser_navigate",
        "browser_snapshot",
        "knowledge_curate",
    ];
    let mut tools = placeholder_tool_names
        .into_iter()
        .map(|name| Arc::new(NamedTool::new(name)) as Arc<dyn crate::tool::Tool>)
        .collect::<Vec<_>>();
    tools.extend([
        // The fetch the gatherer captures through: it retains the body
        // and names it the way url_fetch does, without the network.
        Arc::new(RetainingFetchStub) as Arc<dyn crate::tool::Tool>,
        Arc::new(crate::tool::knowledge::KnowledgeRecordTool) as Arc<dyn crate::tool::Tool>,
        Arc::new(crate::tool::knowledge::KnowledgeSearchTool) as Arc<dyn crate::tool::Tool>,
        Arc::new(crate::tool::knowledge::KnowledgeCiteTool) as Arc<dyn crate::tool::Tool>,
        Arc::new(crate::tool::knowledge::KnowledgeCurateOrientationTool)
            as Arc<dyn crate::tool::Tool>,
    ]);
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::clone(&provider) as Arc<dyn swage_provider::LlmProvider>,
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(tools),
        None,
    );

    let Json(started) = start_saved_run(
        State(state.clone()),
        Path(research_sweep_id(topic.id)),
        Json(StartWorkflowRunRequest {
            args: serde_json::json!({
                "subject": "contract evidence",
                "purpose": "prove the shipped sweep contract"
            }),
            budget: None,
        }),
    )
    .await
    .expect("start research sweep with valid arguments");
    wait_for_terminal(&state, started.id).await;

    let run = storage
        .get_workflow_run(started.id)
        .await
        .expect("run query")
        .expect("research sweep run");
    assert_eq!(run.state, "completed", "run error: {:?}", run.error_message);
    let output = run.final_output.expect("terminal research report");
    // The gatherer for the comparison source claimed a recording the
    // knowledge base does not hold: the store decides, and the report
    // says both what the gatherer claimed and what the store shows.
    assert_eq!(output["failed_sources"].as_array().map(Vec::len), Some(1));
    assert_eq!(
        output["failed_sources"][0]["url"],
        "https://example.test/failed"
    );
    let failure_reason = output["failed_sources"][0]["reason"]
        .as_str()
        .expect("failed source carries its reason");
    assert!(
        failure_reason.contains("holds no observation for this source"),
        "{failure_reason}"
    );
    assert!(failure_reason.ends_with("unreachable"), "{failure_reason}");
    assert_eq!(
        output["withheld_claims"],
        serde_json::json!([{
            "claim": "The comparison is conclusive.",
            "reason": "The comparison source was unreachable."
        }])
    );
    assert_eq!(output["organised"]["orientation_cards"], 1);
    let citation_id = output["findings"][0]["citation_id"]
        .as_str()
        .and_then(|id| Uuid::parse_str(id).ok())
        .expect("terminal finding carries a citation id returned by knowledge_cite");
    // Each finding carries its own trail — the accepted quote, the cited
    // observation and the source's origin — so a reader follows the claim
    // to its evidence without a backend lookup.
    assert_eq!(output["findings"][0]["quote"], RESEARCH_SWEEP_QUOTE);
    assert_eq!(
        output["findings"][0]["source"],
        "https://example.test/landed"
    );

    let observations = storage
        .list_observations_by_topic(topic.id)
        .await
        .expect("persisted observations");
    assert_eq!(observations.len(), 1);
    assert_eq!(observations[0].id, deduplicated.id);
    assert_eq!(
        observations[0].origin.url.as_deref(),
        Some("https://example.test/landed")
    );
    let cards = storage
        .find_orientation_cards(topic.id, None, 10)
        .await
        .expect("persisted orientation cards");
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0].observation_ids, vec![observations[0].id]);
    let citation = storage
        .get_citation(citation_id)
        .await
        .expect("citation query")
        .expect("persisted citation");
    assert_eq!(citation.observation_id, observations[0].id);
    assert_eq!(citation.quoted_text, RESEARCH_SWEEP_QUOTE);
    assert_eq!(
        output["findings"][0]["observation_id"],
        citation.observation_id.to_string()
    );

    let requests = provider.requests.lock().expect("requests");
    // Scope, gather (fetch, record, report) ×2 sources, organise ×2, synthesise ×2.
    assert_eq!(requests.len(), 9);
    let request_text = |request: &swage_core::CompletionRequest| {
        request
            .messages
            .iter()
            .map(swage_core::ChatMessage::text_content)
            .collect::<Vec<_>>()
            .join("\n")
    };
    let organiser = requests
        .iter()
        .find(|request| request_text(request).contains("Organise them into"))
        .expect("organiser request");
    let organiser_text = request_text(organiser);
    assert!(organiser_text.contains(&observations[0].id.to_string()));
    assert!(!organiser_text.contains("https://example.test/failed"));

    let synthesist = requests
        .iter()
        .find(|request| request_text(request).contains("Deliver research findings"))
        .expect("synthesist request");
    let synthesist_tools = synthesist
        .tool_definitions
        .iter()
        .map(|definition| definition["name"].as_str().expect("tool name"))
        .collect::<Vec<_>>();
    assert_eq!(synthesist_tools, vec!["knowledge_cite", "knowledge_search"]);
    assert!(
        request_text(synthesist)
            .contains("Put the claim in findings only after knowledge_cite accepts")
    );
}

const RESEARCH_SWEEP_QUOTE: &str = "The landed source supports the purpose.";

/// A url_fetch stand-in for the contract test: no network, but the
/// three moves a capture depends on — the body retained as a tool-output
/// file, the file and media type named in the result, and the capture
/// hint pointing at this call.
struct RetainingFetchStub;

#[async_trait::async_trait]
impl crate::tool::Tool for RetainingFetchStub {
    fn name(&self) -> &str {
        "url_fetch"
    }

    fn description(&self) -> &str {
        "Fetch a URL (contract stand-in)."
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": { "url": { "type": "string" } },
            "required": ["url"]
        })
    }

    fn requires_device_execution(&self) -> bool {
        true
    }

    async fn execute(
        &self,
        params: serde_json::Value,
        ctx: &dyn swage_tool::context::ToolContext,
    ) -> Result<serde_json::Value, swage_core::ToolError> {
        use tokio::io::AsyncWriteExt;
        let path = crate::tool::workspace::tool_output_artifact_path(ctx, "raw-body.txt");
        let mut file = crate::tool::workspace::create_tool_output_artifact(ctx, &path.absolute)
            .await
            .map_err(|error| swage_core::ToolError::ExecutionFailed {
                name: "url_fetch".into(),
                message: error.to_string(),
            })?;
        file.write_all(RESEARCH_SWEEP_QUOTE.as_bytes())
            .await
            .map_err(|error| swage_core::ToolError::ExecutionFailed {
                name: "url_fetch".into(),
                message: error.to_string(),
            })?;
        file.flush().await.ok();
        let turn_id = ctx
            .turn_id()
            .expect("the fetch runs inside a recorded turn");
        let call_id = ctx.call_id().expect("the fetch runs as a recorded call");
        Ok(serde_json::json!({
            "output": RESEARCH_SWEEP_QUOTE,
            "raw_body_artifact_path": path.reported,
            "media_type": "text/plain",
            "capture": {
                "tool": "knowledge_record",
                "arguments": {
                    "fetch_call": swage_core::tool_result_reference(&turn_id.to_string(), call_id, None),
                },
            },
            "url": params["url"],
        }))
    }
}

/// Matches responses to stage prompts so concurrent gather calls cannot
/// consume one another's scripted outcome.
struct ResearchSweepRecordingProvider {
    requests: std::sync::Mutex<Vec<swage_core::CompletionRequest>>,
    observation_id: std::sync::Mutex<Option<Uuid>>,
}

#[async_trait::async_trait]
impl swage_provider::LlmProvider for ResearchSweepRecordingProvider {
    fn model_id(&self) -> &str {
        "research-sweep-scripted-model"
    }

    async fn complete(
        &self,
        _request: swage_core::CompletionRequest,
    ) -> Result<swage_core::CompletionResponse, swage_core::ProviderError> {
        unimplemented!("workflow calls use streaming")
    }

    async fn complete_with_tools(
        &self,
        _request: swage_core::ToolCompletionRequest,
    ) -> Result<swage_core::ToolCompletionResponse, swage_core::ProviderError> {
        unimplemented!("workflow calls use streaming")
    }

    fn stream(
        &self,
        request: swage_core::CompletionRequest,
    ) -> std::pin::Pin<Box<dyn futures::Stream<Item = swage_core::StreamChunk> + Send>> {
        let text = request
            .messages
            .iter()
            .map(swage_core::ChatMessage::text_content)
            .collect::<Vec<_>>()
            .join("\n");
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
        let output = if text.contains("You are scoping a research sweep.") {
            scripted_text_output(
                r#"{"sources":[{"url":"https://example.test/landed","why":"primary evidence"},{"url":"https://example.test/failed","why":"comparison"}]}"#,
            )
        } else if text.contains("Source: https://example.test/landed") {
            match (tool_result("fetch-landed"), tool_result("record-landed")) {
                (_, Some(result)) => {
                    let observation_id = result["observation_id"]
                        .as_str()
                        .and_then(|id| Uuid::parse_str(id).ok())
                        .expect("record observation id");
                    assert_eq!(
                        result["citable"], true,
                        "a capture bound to the fetch is citable"
                    );
                    *self.observation_id.lock().expect("observation id") = Some(observation_id);
                    scripted_text_output(&format!(
                        r#"{{"url":"https://example.test/landed","recorded":true,"observation_id":"{observation_id}","note":"recorded"}}"#,
                    ))
                }
                // The fetch is in hand: capture it through the reference
                // its result names, and nothing else.
                (Some(fetched), None) => vec![
                    swage_core::StreamChunk::ToolUse {
                        call_id: "record-landed".into(),
                        name: "knowledge_record".into(),
                        arguments: serde_json::json!({
                            "fetch_call": fetched["capture"]["arguments"]["fetch_call"],
                        }),
                    },
                    swage_core::StreamChunk::Done {
                        finish_reason: None,
                    },
                ],
                (None, None) => vec![
                    swage_core::StreamChunk::ToolUse {
                        call_id: "fetch-landed".into(),
                        name: "url_fetch".into(),
                        arguments: serde_json::json!({ "url": "https://example.test/landed" }),
                    },
                    swage_core::StreamChunk::Done {
                        finish_reason: None,
                    },
                ],
            }
        } else if text.contains("Source: https://example.test/failed") {
            scripted_text_output(
                r#"{"url":"https://example.test/failed","recorded":true,"observation_id":"00000000-0000-0000-0000-000000000001","note":"unreachable"}"#,
            )
        } else if text.contains("Organise them into the topic's knowledge base.") {
            match tool_result("orient-landed") {
                Some(_) => scripted_text_output(
                    r#"{"orientation_cards":1,"assertions":0,"note":"Added an evidence signpost."}"#,
                ),
                None => {
                    let observation_id = self
                        .observation_id
                        .lock()
                        .expect("observation id")
                        .expect("organiser receives the gatherer's recorded observation");
                    vec![
                        swage_core::StreamChunk::ToolUse {
                            call_id: "orient-landed".into(),
                            name: "knowledge_curate_orientation".into(),
                            arguments: serde_json::json!({
                                "operation": "author",
                                "title": "Landed contract evidence",
                                "content": "The landed source is evidence for the sweep purpose.",
                                "observation_ids": [observation_id],
                            }),
                        },
                        swage_core::StreamChunk::Done {
                            finish_reason: None,
                        },
                    ]
                }
            }
        } else if text.contains("Deliver research findings.") {
            match tool_result("cite-landed") {
                Some(result) => scripted_text_output(&format!(
                    r#"{{"findings":[{{"claim":"The landed source supports the purpose.","citation_id":"{}","quote":"{}","observation_id":"{}","source":"https://example.test/landed"}}],"withheld":[{{"claim":"The comparison is conclusive.","reason":"The comparison source was unreachable."}}]}}"#,
                    result["citation_id"].as_str().expect("citation id"),
                    result["quote"].as_str().expect("accepted quote"),
                    result["observation_id"]
                        .as_str()
                        .expect("cited observation"),
                )),
                None => {
                    let observation_id = self
                        .observation_id
                        .lock()
                        .expect("observation id")
                        .expect("synthesist receives the landed observation");
                    vec![
                        swage_core::StreamChunk::ToolUse {
                            call_id: "search-landed".into(),
                            name: "knowledge_search".into(),
                            arguments: serde_json::json!({"query": "landed source supports"}),
                        },
                        swage_core::StreamChunk::ToolUse {
                            call_id: "cite-landed".into(),
                            name: "knowledge_cite".into(),
                            arguments: serde_json::json!({
                                "observation_id": observation_id,
                                "version": 1,
                                "quote": RESEARCH_SWEEP_QUOTE,
                            }),
                        },
                        swage_core::StreamChunk::Done {
                            finish_reason: None,
                        },
                    ]
                }
            }
        } else {
            panic!("unexpected research sweep request: {text}")
        };
        self.requests.lock().expect("requests").push(request);
        Box::pin(futures::stream::iter(output))
    }
}
