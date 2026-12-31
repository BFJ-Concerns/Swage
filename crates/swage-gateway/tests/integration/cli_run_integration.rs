#![allow(clippy::unwrap_used)]

use std::io::Write;
use std::net::SocketAddr;
use std::pin::Pin;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;

use swage_client::{
    http::GatewayClient,
    websocket::{ClientEvent, GatewayTurnFollower, GatewayWebSocket, ServerEvent},
};
use swage_core::{
    CompletionRequest, CompletionResponse, ProviderError, StreamChunk, ToolCompletionRequest,
    ToolCompletionResponse,
};
use swage_gateway::{server::build_router, state::AppState};
use swage_provider::{
    LlmProvider, SpeechRequest, SpeechResponse, TranscriptionRequest, TranscriptionResponse,
    VoiceCapabilities, VoiceProvider,
};
use swage_storage::SqliteStorage;

use crate::support::{LiveTestGateway, start_live_server};

struct MockProvider {
    chunks: std::sync::Mutex<Vec<StreamChunk>>,
}

impl MockProvider {
    fn new(chunks: Vec<StreamChunk>) -> Self {
        Self {
            chunks: std::sync::Mutex::new(chunks),
        }
    }
}

#[async_trait]
impl LlmProvider for MockProvider {
    fn model_id(&self) -> &str {
        "cli-run-mock"
    }

    async fn complete(
        &self,
        _request: CompletionRequest,
    ) -> Result<CompletionResponse, ProviderError> {
        unreachable!("cli run integration uses streaming only")
    }

    async fn complete_with_tools(
        &self,
        _request: ToolCompletionRequest,
    ) -> Result<ToolCompletionResponse, ProviderError> {
        unreachable!("cli run integration uses streaming only")
    }

    fn stream(
        &self,
        _request: CompletionRequest,
    ) -> Pin<Box<dyn futures::Stream<Item = StreamChunk> + Send>> {
        let chunks = std::mem::take(&mut *self.chunks.lock().unwrap());
        Box::pin(futures::stream::iter(chunks))
    }
}

struct MockVoiceProvider;

#[async_trait]
impl VoiceProvider for MockVoiceProvider {
    fn capabilities(&self) -> VoiceCapabilities {
        VoiceCapabilities {
            transcription: true,
            synthesis: true,
            default_voice: Some("nova".to_string()),
            supported_voices: vec!["nova".to_string()],
            unavailable_reason: None,
        }
    }

    async fn transcribe(
        &self,
        request: TranscriptionRequest,
    ) -> Result<TranscriptionResponse, ProviderError> {
        assert_eq!(request.mime_type, "audio/wav");
        Ok(TranscriptionResponse {
            text: String::from_utf8(request.audio_bytes).unwrap(),
        })
    }

    async fn synthesise(&self, request: SpeechRequest) -> Result<SpeechResponse, ProviderError> {
        Ok(SpeechResponse {
            audio_bytes: format!(
                "voice={} format={} text={}",
                request.voice.unwrap_or_else(|| "nova".to_string()),
                request.format.unwrap_or_else(|| "wav".to_string()),
                request.text
            )
            .into_bytes(),
            mime_type: "audio/wav".to_string(),
            voice: "nova".to_string(),
        })
    }
}

async fn start_test_server(
    provider: impl LlmProvider + 'static,
    voice_provider: Option<Arc<dyn VoiceProvider>>,
) -> SocketAddr {
    let storage = Arc::new(SqliteStorage::in_memory().unwrap());
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(provider),
        swage_config::ResolvedConfig::default(),
        swage_gateway::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    if let Some(voice_provider) = voice_provider {
        state.replace_voice_provider(voice_provider);
    }
    let router: Router = build_router(state);

    start_live_server(router).await.0
}

const ADMISSION_REFUSAL: &str = "Inbound guard refused this prompt";

#[derive(Clone, Default)]
struct RefusingInboundHook {
    entered: tokio_util::sync::CancellationToken,
    proceed: tokio_util::sync::CancellationToken,
}

#[async_trait]
impl swage_hook::Hook for RefusingInboundHook {
    fn name(&self) -> &str {
        "refusing-inbound"
    }

    async fn execute(&self, event: &swage_hook::HookEvent) -> swage_hook::HookOutcome {
        if !matches!(event, swage_hook::HookEvent::BeforeInbound { .. }) {
            return swage_hook::HookOutcome::Continue;
        }
        self.entered.cancel();
        self.proceed.cancelled().await;
        swage_hook::HookOutcome::Block(ADMISSION_REFUSAL.into())
    }
}

async fn admission_gateway() -> (LiveTestGateway, AppState, RefusingInboundHook) {
    let root = tempfile::tempdir().unwrap();
    let storage = Arc::new(SqliteStorage::in_memory().unwrap());
    let hook = RefusingInboundHook::default();
    let mut hooks = swage_hook::HookRegistry::new();
    hooks.register(swage_hook::HookRegistration::new(Arc::new(hook.clone())));
    let state = AppState::new_with_config_root(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        storage,
        Arc::new(MockProvider::new(vec![])),
        swage_config::ResolvedConfig::default(),
        swage_gateway::tool::ToolDispatcher::allow_all(vec![]),
        Some(Arc::new(hooks)),
        root.path().to_path_buf(),
    );
    let gateway = LiveTestGateway::start(build_router(state.clone()), root).await;
    (gateway, state, hook)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_exits_with_the_recorded_admission_refusal() {
    let (gateway, state, hook) = admission_gateway().await;
    let url = format!("http://{}", gateway.address);
    let client = GatewayClient::new(&url);
    let child = tokio::process::Command::new(env!("CARGO_BIN_EXE_swage"))
        .args(["run", "--url", &url, "Refuse this prompt"])
        .env("SWAGE_HOME", &state.config_root)
        .kill_on_drop(true)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let message = tokio::time::timeout(Duration::from_secs(15), async {
        hook.entered.cancelled().await;
        let conversations = client.list_conversations().await.unwrap();
        let [conversation] = conversations.as_slice() else {
            panic!("expected one CLI conversation");
        };
        // The CLI has already submitted and is still following. A view can
        // connect now and release the same barrier without taking its stream.
        let mut view = GatewayWebSocket::connect(&url, conversation.id)
            .await
            .unwrap();
        // It is told the turn runs and sent it from its opening.
        let ServerEvent::Attached {
            running_turn_id: Some(running),
            ..
        } = view.next_event().await.unwrap().unwrap()
        else {
            panic!("the view attaches while the CLI's turn runs");
        };
        assert!(matches!(
            view.next_event().await.unwrap().unwrap(),
            ServerEvent::TurnReplayStarted { turn_id } if turn_id == running
        ));
        assert!(matches!(
            view.next_event().await.unwrap().unwrap(),
            ServerEvent::TurnStarted { turn_id, .. } if turn_id == running
        ));
        hook.proceed.cancel();

        loop {
            if let ServerEvent::TurnFailed {
                turn_id, message, ..
            } = view.next_event().await.unwrap().unwrap()
            {
                let turn = client.poll_turn(turn_id).await.unwrap();
                assert_eq!(turn.state.as_str(), "failed");
                assert_eq!(turn.failure_message.as_deref(), Some(message.as_str()));
                assert!(message.contains(ADMISSION_REFUSAL), "{message}");
                break message;
            }
        }
    })
    .await
    .expect("the gateway should record and emit the admission refusal");

    let output = tokio::time::timeout(Duration::from_secs(5), child.wait_with_output())
        .await
        .expect("the CLI waited after the gateway recorded and emitted TurnFailed")
        .unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains(&message), "{stderr}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_during_admission_announces_the_recorded_cancellation() {
    let (gateway, state, hook) = admission_gateway().await;
    let url = format!("http://{}", gateway.address);
    let client = GatewayClient::new(&url);
    tokio::time::timeout(Duration::from_secs(15), async {
        let conversation = client.create_conversation().await.unwrap();
        let mut ws = GatewayWebSocket::connect(&url, conversation.id)
            .await
            .unwrap();
        ws.send(ClientEvent::SendMessage {
            interrupt_turn_id: None,
            steer_turn_id: None,
            queue_only: false,
            client_id: None,
            retry_of: None,
            content: "Stop this prompt".into(),
            attachments: vec![],
            thread_id: None,
            selected_model_id: None,
            answering_approval_id: None,
            no_question_shown: false,
        })
        .await
        .unwrap();
        hook.entered.cancelled().await;
        let stopped = reqwest::Client::new()
            .post(format!(
                "{url}/api/conversations/{}/cancel",
                conversation.id
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(stopped.status(), reqwest::StatusCode::NO_CONTENT);
        hook.proceed.cancel();

        loop {
            let event = ws.next_event().await.unwrap().unwrap();
            let turn_id = match event {
                ServerEvent::Cancelled { turn_id } | ServerEvent::TurnFailed { turn_id, .. } => {
                    turn_id
                }
                _ => continue,
            };
            let turn = client.poll_turn(turn_id).await.unwrap();
            assert_eq!(turn.state.as_str(), "cancelled");
            assert!(
                matches!(event, ServerEvent::Cancelled { .. }),
                "recorded cancellation was announced as {event:?}"
            );
            let local = state.storage.get_turn(turn_id).await.unwrap().unwrap();
            assert!(
                local.user_input.is_none(),
                "the stopped raw input was never admitted"
            );
            break;
        }
    })
    .await
    .expect("the stopped turn should publish its terminal event");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_during_queued_admission_restores_the_same_request_ahead_of_later_input() {
    use swage_protocol::client::{
        turn::{SubmitTurnRequest, TurnStateView},
        turn_follow::TurnFollowEvent,
    };
    let (gateway, state, hook) = admission_gateway().await;
    let url = format!("http://{}", gateway.address);
    let client = GatewayClient::new(&url);
    tokio::time::timeout(Duration::from_secs(15), async {
        let conversation = client.create_conversation().await.unwrap();
        state
            .occupy_session(conversation.id, tokio_util::sync::CancellationToken::new())
            .await;
        let mut follower = GatewayTurnFollower::submit(
            &url,
            None,
            SubmitTurnRequest {
                conversation_id: conversation.id,
                thread_id: None,
                message: "first".into(),
                attachments: Vec::new(),
                output_schema: None,
                compaction_focus: None,
                model: None,
                retry_of: None,
            },
        )
        .await
        .unwrap();
        let Some(TurnFollowEvent::Accepted {
            turn_id,
            state: TurnStateView::Queued,
            ..
        }) = follower.next_event().await.unwrap()
        else {
            panic!("the followed request should be queued")
        };
        let mut view = GatewayWebSocket::connect(&url, conversation.id)
            .await
            .unwrap();
        // A Subscribe reply witnesses the browser's listener registration
        // before the fixture lets the queue start.
        view.subscribe(Vec::new()).await.unwrap();
        loop {
            if matches!(
                view.next_event().await.unwrap().unwrap(),
                ServerEvent::Subscribed { .. }
            ) {
                break;
            }
        }
        state.vacate_session(conversation.id).await;
        swage_gateway::turn_queue::spawn_drain(state.clone(), conversation.id);
        tokio::time::timeout(Duration::from_secs(5), hook.entered.cancelled())
            .await
            .expect("the queued turn reaches its inbound hook");
        let later = client
            .submit_turn(conversation.id, None, "second", None)
            .await
            .unwrap();
        assert_eq!(later.status, TurnStateView::Queued);
        swage_gateway::turn::cancel_turn(&state, conversation.id)
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let ServerEvent::QueueRestored { inputs, .. } =
                    view.next_event().await.unwrap().unwrap()
                {
                    assert_eq!(inputs[0].id, turn_id);
                    break;
                }
            }
        })
        .await
        .expect("the browser sees the restored queue");
        assert_eq!(
            client.poll_turn(turn_id).await.unwrap().state,
            TurnStateView::Queued
        );
        let queued = state
            .storage
            .list_queued_turn_inputs(conversation.id)
            .await
            .unwrap();
        assert_eq!(
            queued.iter().map(|input| input.id).collect::<Vec<_>>(),
            [turn_id, later.turn_id]
        );
        assert!(state.storage.get_turn(turn_id).await.unwrap().is_none());
        assert!(
            matches!(
                follower.next_event().await.unwrap(),
                Some(TurnFollowEvent::Requeued)
            ),
            "a provisional attempt returned to the queue without starting"
        );
        let deleted = reqwest::Client::new()
            .delete(format!("{url}/api/conversations/{}", conversation.id))
            .send()
            .await
            .unwrap();
        assert_eq!(deleted.status(), reqwest::StatusCode::OK);
        assert_eq!(
            client.poll_turn(turn_id).await.unwrap().state,
            TurnStateView::Discarded
        );
        tokio::time::timeout(Duration::from_secs(5), async {
            let Some(TurnFollowEvent::Ended { outcome }) = follower.next_event().await.unwrap()
            else {
                panic!("a discarded submission ends without starting");
            };
            assert_eq!(outcome.state, TurnStateView::Discarded);
        })
        .await
        .expect("the follower sees the discarded request");
    })
    .await
    .expect("the restored and then discarded request should stay pollable");
}

#[tokio::test(flavor = "multi_thread")]
async fn run_command_streams_response_from_argument_prompt() {
    let addr = start_test_server(
        MockProvider::new(vec![
            StreamChunk::Delta {
                content: "hello".into(),
            },
            StreamChunk::Delta {
                content: " cli".into(),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ]),
        None,
    )
    .await;

    let output = Command::new(env!("CARGO_BIN_EXE_swage"))
        .args(["run", "--url", &format!("http://{addr}"), "Say hello"])
        .output()
        .expect("run command should execute");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout), "hello cli\n");
}

/// Printed text cannot be taken back, so a reply that a hook may rewrite or an
/// output schema refuse is sent to a follower once, as it was recorded.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_follower_is_sent_a_reply_that_may_be_replaced_once_as_recorded() {
    use swage_protocol::client::{turn::SubmitTurnRequest, turn_follow::TurnFollowEvent};
    let schema = serde_json::json!({"type": "object"});
    let mut configured = swage_config::ResolvedConfig::default();
    configured.output.schema = Some(schema.clone());
    let mut hooks = swage_hook::HookRegistry::new();
    hooks.register(swage_hook::HookRegistration::new(Arc::new(
        crate::rewritten_reply_integration::RewriteReply,
    )));
    let plain = swage_config::ResolvedConfig::default;
    let written = r#"{"name": "Alice"}"#;
    for (config, requested, hooks, recorded) in [
        (plain(), None, Some(Arc::new(hooks)), "Rewritten reply."),
        (configured, None, None, written),
        (plain(), Some(schema), None, written),
    ] {
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let state = AppState::for_test(
            storage.clone(),
            storage,
            Arc::new(MockProvider::new(vec![
                StreamChunk::Delta {
                    content: written[..8].into(),
                },
                StreamChunk::Delta {
                    content: written[8..].into(),
                },
                StreamChunk::Done {
                    finish_reason: None,
                },
            ])),
            config,
            swage_gateway::tool::ToolDispatcher::allow_all(vec![]),
            hooks,
        );
        let addr = start_live_server(build_router(state)).await.0;
        let url = format!("http://{addr}");
        let conversation = GatewayClient::new(&url)
            .create_conversation()
            .await
            .unwrap();
        let sent = tokio::time::timeout(Duration::from_secs(15), async {
            let mut follower = GatewayTurnFollower::submit(
                &url,
                None,
                SubmitTurnRequest {
                    conversation_id: conversation.id,
                    thread_id: None,
                    message: "Reply".into(),
                    attachments: Vec::new(),
                    output_schema: requested,
                    compaction_focus: None,
                    model: None,
                    retry_of: None,
                },
            )
            .await
            .unwrap();
            let mut sent = Vec::new();
            loop {
                match follower.next_event().await.unwrap() {
                    Some(TurnFollowEvent::Token { content }) => sent.push(content),
                    Some(TurnFollowEvent::Ended { .. }) => break sent,
                    Some(_) => {}
                    None => panic!("the stream closed before the turn ended"),
                }
            }
        })
        .await
        .expect("the followed turn ends");
        assert_eq!(sent, [recorded]);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_command_reports_why_an_incomplete_reply_stopped() {
    let root = crate::support::scratch_tempdir();
    for (finish, notice) in [
        (swage_core::FinishReason::Length, "provider's output limit"),
        (
            swage_core::FinishReason::ContentFilter,
            "provider's content filter",
        ),
    ] {
        let addr = start_test_server(
            MockProvider::new(vec![
                StreamChunk::Delta {
                    content: "partial reply".into(),
                },
                StreamChunk::Done {
                    finish_reason: Some(finish),
                },
            ]),
            None,
        )
        .await;
        let output = tokio::time::timeout(
            Duration::from_secs(10),
            tokio::process::Command::new(env!("CARGO_BIN_EXE_swage"))
                .args(["run", "--url", &format!("http://{addr}"), "Reply"])
                .env("SWAGE_HOME", root.path())
                .kill_on_drop(true)
                .output(),
        )
        .await
        .unwrap()
        .unwrap();

        assert!(!output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stdout), "partial reply\n");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(notice), "{stderr}");
    }
}

/// A machine with no certificate store still runs a prompt through a
/// plain-HTTP gateway, and an HTTPS one fails with the cause in words.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn run_command_works_without_a_certificate_store() {
    let addr = start_test_server(
        MockProvider::new(vec![
            StreamChunk::Delta {
                content: "no store".into(),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ]),
        None,
    )
    .await;
    let root = crate::support::scratch_tempdir();
    let ca_dir = root.path().join("empty-ca");
    std::fs::create_dir(&ca_dir).unwrap();
    let run = |url: &str| {
        Command::new(env!("CARGO_BIN_EXE_swage"))
            .args(["run", "--url", url, "Say hello"])
            .env("SWAGE_HOME", root.path())
            .env("SSL_CERT_DIR", &ca_dir)
            .env("SSL_CERT_FILE", ca_dir.join("no-certificates.pem"))
            .stdin(Stdio::null())
            .output()
            .expect("run command should execute")
    };

    let output = run(&format!("http://{addr}"));
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout), "no store\n");

    let output = run(&format!("https://{addr}"));
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Cannot make a client for the gateway") && !stderr.contains("panicked"),
        "{stderr}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn run_command_reads_prompt_from_stdin() {
    let addr = start_test_server(
        MockProvider::new(vec![
            StreamChunk::Delta {
                content: "stdin".into(),
            },
            StreamChunk::Delta {
                content: " path".into(),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ]),
        None,
    )
    .await;

    let mut child = Command::new(env!("CARGO_BIN_EXE_swage"))
        .args(["run", "--url", &format!("http://{addr}")])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run command should spawn");

    let mut stdin = child.stdin.take().expect("stdin pipe");
    stdin.write_all(b"Prompt from stdin\n").unwrap();
    drop(stdin);

    let output = child.wait_with_output().expect("wait_with_output");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout), "stdin path\n");
}

#[tokio::test(flavor = "multi_thread")]
async fn run_command_supports_audio_input_and_output() {
    let addr = start_test_server(
        MockProvider::new(vec![
            StreamChunk::Delta {
                content: "spoken".into(),
            },
            StreamChunk::Delta {
                content: " reply".into(),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ]),
        Some(Arc::new(MockVoiceProvider)),
    )
    .await;

    let dir = tempfile::tempdir().unwrap();
    let input_path = dir.path().join("input.wav");
    let output_path = dir.path().join("reply.wav");
    std::fs::write(&input_path, b"Prompt from audio").unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_swage"))
        .args([
            "run",
            "--url",
            &format!("http://{addr}"),
            "--audio-input",
            input_path.to_str().unwrap(),
            "--audio-output",
            output_path.to_str().unwrap(),
            "--voice",
            "nova",
        ])
        .output()
        .expect("run command should execute");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout), "spoken reply\n");
    assert_eq!(
        std::fs::read_to_string(&output_path).unwrap(),
        "voice=nova format=wav text=spoken reply"
    );
}

#[test]
fn run_command_returns_non_zero_when_gateway_is_unreachable() {
    let output = Command::new(env!("CARGO_BIN_EXE_swage"))
        .args(["run", "--url", "http://127.0.0.1:1", "will fail"])
        .output()
        .expect("run command should execute");

    assert!(!output.status.success(), "command should fail");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("Error:"),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn run_command_rejects_audio_input_when_voice_support_is_unavailable() {
    let addr = start_test_server(
        MockProvider::new(vec![StreamChunk::Done {
            finish_reason: None,
        }]),
        None,
    )
    .await;

    let dir = tempfile::tempdir().unwrap();
    let input_path = dir.path().join("input.wav");
    std::fs::write(&input_path, b"Prompt from audio").unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_swage"))
        .args([
            "run",
            "--url",
            &format!("http://{addr}"),
            "--audio-input",
            input_path.to_str().unwrap(),
        ])
        .output()
        .expect("run command should execute");

    assert!(!output.status.success(), "command should fail");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("voice transcription"),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_pairs_once_and_remembers_headers_for_http_and_websocket() {
    use axum::{extract::ConnectInfo, middleware};
    use swage_gateway::access_gate::AccessGate;
    let root = crate::support::scratch_tempdir();
    let client_root = root.path().join("client");
    let storage = Arc::new(SqliteStorage::in_memory().unwrap());
    let provider = Arc::new(MockProvider::new(vec![]));
    let mut config = swage_config::ResolvedConfig::default();
    config.sandbox.enabled = false;
    let mut state = AppState::new_with_config_root(
        storage.clone(),
        storage,
        provider.clone(),
        config,
        swage_gateway::tool::ToolDispatcher::allow_all(vec![]),
        None,
        root.path().join("gateway"),
    );
    std::fs::create_dir_all(&state.config_root).unwrap();
    state.access_gate = Arc::new(AccessGate::for_binding(&state.config_root, "0.0.0.0").unwrap());
    let code = state.access_gate.issue_pairing_code().pairing_code;
    let observed = Arc::new(std::sync::Mutex::new(Vec::new()));
    let capture = observed.clone();
    // The transport is loopback for isolation; exercise the LAN admission path
    // by presenting the same remote peer to both HTTP and upgrade middleware.
    let router = build_router(state).layer(middleware::from_fn(
        move |mut request: axum::extract::Request, next: middleware::Next| {
            let capture = capture.clone();
            async move {
                capture.lock().unwrap().push((
                    request.uri().path().to_string(),
                    request
                        .headers()
                        .get("X-Swage-Token")
                        .and_then(|value| value.to_str().ok())
                        .map(str::to_owned),
                ));
                request.extensions_mut().insert(ConnectInfo(
                    "192.0.2.10:4567".parse::<SocketAddr>().unwrap(),
                ));
                next.run(request).await
            }
        },
    ));
    let address = format!("http://{}", start_live_server(router).await.0);
    for first in [true, false] {
        *provider.chunks.lock().unwrap() = vec![
            StreamChunk::Delta {
                content: "paired".into(),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ];
        let mut command = Command::new(env!("CARGO_BIN_EXE_swage"));
        command
            .env("SWAGE_HOME", &client_root)
            .env("XDG_RUNTIME_DIR", root.path().join("run"))
            .args(["run", "--url", &address]);
        if first {
            command.args(["--pairing-code", &code]);
        }
        let output = command.arg("hello").stdin(Stdio::null()).output().unwrap();
        assert!(
            output.status.success(),
            "CLI run refused: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&output.stdout), "paired\n");
    }
    let requests = observed.lock().unwrap();
    assert_eq!(
        requests
            .iter()
            .filter(|(path, _)| path == "/api/pair")
            .count(),
        1
    );
    for path in [
        "/api/conversations",
        swage_protocol::client::turn_follow::TURN_FOLLOW_PATH,
    ] {
        let request_tokens: Vec<_> = requests
            .iter()
            .filter_map(|(seen, token)| (seen == path).then_some(token))
            .collect();
        assert_eq!(
            request_tokens.len(),
            2,
            "{path} must be reached by both CLI runs"
        );
        assert!(
            request_tokens.iter().all(|token| token.is_some()),
            "each {path} request carries the remembered pairing"
        );
    }
}

/// Run `swage run` unpaired against a gated LAN binding with no terminal,
/// with a fresh pairing code on the command line when `with_code`. Returns
/// the output, the request paths the gateway saw, and whether the client
/// remembered a pairing.
async fn run_unpaired_without_terminal(
    mode: swage_protocol::client::access::AccessGateMode,
    with_code: bool,
) -> (std::process::Output, Vec<String>, bool) {
    use axum::{extract::ConnectInfo, middleware};
    use swage_gateway::access_gate::AccessGate;
    let root = crate::support::scratch_tempdir();
    let storage = Arc::new(SqliteStorage::in_memory().unwrap());
    let mut config = swage_config::ResolvedConfig::default();
    config.sandbox.enabled = false;
    config.server.access = mode;
    let mut state = AppState::new_with_config_root(
        storage.clone(),
        storage,
        Arc::new(MockProvider::new(vec![
            StreamChunk::Delta {
                content: "proceeded".into(),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ])),
        config,
        swage_gateway::tool::ToolDispatcher::allow_all(vec![]),
        None,
        root.path().join("gateway"),
    );
    std::fs::create_dir_all(&state.config_root).unwrap();
    state.access_gate = Arc::new(AccessGate::for_binding(&state.config_root, "0.0.0.0").unwrap());
    let code = with_code.then(|| state.access_gate.issue_pairing_code().pairing_code);
    let paths = Arc::new(std::sync::Mutex::new(Vec::new()));
    let capture = paths.clone();
    let router = build_router(state).layer(middleware::from_fn(
        move |mut request: axum::extract::Request, next: middleware::Next| {
            let capture = capture.clone();
            async move {
                capture
                    .lock()
                    .unwrap()
                    .push(request.uri().path().to_owned());
                request.extensions_mut().insert(ConnectInfo(
                    "192.0.2.10:4567".parse::<SocketAddr>().unwrap(),
                ));
                next.run(request).await
            }
        },
    ));
    let address = format!("http://{}", start_live_server(router).await.0);
    let access: serde_json::Value = reqwest::get(format!("{address}/api/access"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(access["admitted"], false);
    let mut command = Command::new("setsid");
    command
        .arg(env!("CARGO_BIN_EXE_swage"))
        .args(["run", "--url", &address]);
    if let Some(code) = &code {
        command.args(["--pairing-code", code]);
    }
    let mut child = command
        .env("SWAGE_HOME", root.path().join("client"))
        .env("XDG_RUNTIME_DIR", root.path().join("runtime"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"summarise this\n")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    let paths = paths.lock().unwrap().clone();
    let remembered = root.path().join("client/client-pairings.json").exists();
    (output, paths, remembered)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_warn_mode_does_not_require_pairing() {
    let (output, paths, remembered) =
        run_unpaired_without_terminal(swage_protocol::client::access::AccessGateMode::Warn, false)
            .await;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "warn mode must proceed without pairing: {stderr}"
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout), "proceeded\n");
    assert!(!stderr.contains("Pair this client"));
    assert!(!paths.iter().any(|path| path == "/api/pair"));
    assert!(!remembered);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_warn_mode_pairs_with_a_given_code_and_remembers_it() {
    let (output, paths, remembered) =
        run_unpaired_without_terminal(swage_protocol::client::access::AccessGateMode::Warn, true)
            .await;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "warn mode run failed: {stderr}");
    assert_eq!(String::from_utf8_lossy(&output.stdout), "proceeded\n");
    assert_eq!(
        paths.iter().filter(|path| *path == "/api/pair").count(),
        1,
        "a code given while the gate warns must be redeemed"
    );
    assert!(remembered, "the redeemed token must be remembered");
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_token_mode_with_piped_prompt_requires_explicit_pairing_without_terminal() {
    let (output, paths, _) =
        run_unpaired_without_terminal(swage_protocol::client::access::AccessGateMode::Token, false)
            .await;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(
        stderr.contains("--pairing-code"),
        "missing named refusal: {stderr}"
    );
    assert!(
        !paths.iter().any(|path| path == "/api/pair"),
        "prompt must not be submitted as a pairing code"
    );
}
