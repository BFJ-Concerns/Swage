//! Handler for the `swage run` subcommand.
//!
//! Creates a fresh conversation, streams one prompt through the gateway, and
//! writes the assistant's live response to stdout.

use std::io::{self, BufRead, IsTerminal, Write};
use std::path::Path;

use swage_client::error::ClientError;
use swage_client::http::GatewayClient;
use swage_client::websocket::GatewayTurnFollower;
use swage_protocol::client::{
    turn::{SubmitTurnRequest, TurnStateView},
    turn_follow::TurnFollowEvent,
};

use super::RunArgs;

/// Resolve the gateway URL from `--url`, runtime metadata, or the default.
pub fn resolve_gateway_url(args: &RunArgs) -> String {
    match &args.url {
        Some(url) => url.clone(),
        None => match GatewayClient::from_runtime() {
            Ok(client) => client.base_url().to_string(),
            Err(_) => "http://127.0.0.1:3000".to_string(),
        },
    }
}

async fn read_message(args: &RunArgs, client: &GatewayClient) -> Result<String, ClientError> {
    if let Some(audio_input) = &args.audio_input {
        let audio_bytes = tokio::fs::read(audio_input)
            .await
            .map_err(|source| ClientError::MetadataIo { source })?;
        let capabilities = client.voice_capabilities().await?;
        if !capabilities.transcription {
            return Err(ClientError::GatewayNotRunning {
                reason: "gateway runtime does not support voice transcription".to_string(),
            });
        }
        let response = client
            .transcribe_audio(audio_bytes, &args.audio_mime_type)
            .await?;
        let trimmed = response.text.trim();
        if trimmed.is_empty() {
            return Err(ClientError::GatewayNotRunning {
                reason: "voice transcription returned empty text".to_string(),
            });
        }
        return Ok(trimmed.to_string());
    }

    if let Some(message) = &args.message {
        let trimmed = message.trim();
        if !trimmed.is_empty() {
            return Ok(trimmed.to_string());
        }
    }

    let stdin_bytes = tokio::task::spawn_blocking(|| {
        let mut buffer = String::new();
        io::stdin().read_line(&mut buffer)?;
        Ok::<_, io::Error>(buffer)
    })
    .await
    .map_err(|join_error| ClientError::GatewayNotRunning {
        reason: format!("failed to read stdin: {join_error}"),
    })?
    .map_err(|source| ClientError::MetadataIo { source })?;

    let trimmed = stdin_bytes.trim();
    if trimmed.is_empty() {
        return Err(ClientError::RunFailed {
            reason: "run command requires a prompt argument or non-empty stdin".to_string(),
        });
    }

    Ok(trimmed.to_string())
}

/// Run one prompt through the gateway and stream the reply to stdout.
pub async fn run(args: &RunArgs) -> Result<(), ClientError> {
    run_with_pairings(args, &swage_client::pairing::token_path()).await
}

/// `run`, keeping this client's pairings in the file at `pairings`.
async fn run_with_pairings(args: &RunArgs, pairings: &Path) -> Result<(), ClientError> {
    let url = resolve_gateway_url(args);
    let path = pairings;
    let mut client = GatewayClient::with_saved_pairing(&url, path)?;
    let access = client.access_status().await?;
    // A code given on the command line pairs whenever the gate applies, so
    // the client stays paired when warn is tightened back to token; only
    // the token mode asks for one.
    let pairs = access.gated
        && !access.admitted
        && (args.pairing_code.is_some()
            || access.mode == swage_protocol::client::access::AccessGateMode::Token);
    if pairs {
        let code = if let Some(code) = &args.pairing_code {
            code.clone()
        } else {
            eprint!(
                "Pair this client: run `swage gateway pair` on the gateway's machine, then enter its code: "
            );
            io::stderr()
                .flush()
                .map_err(|source| ClientError::MetadataIo { source })?;
            tokio::task::spawn_blocking(|| {
                let mut code = String::new();
                if io::stdin().is_terminal() {
                    io::stdin().read_line(&mut code)?;
                } else {
                    let terminal = std::fs::File::open("/dev/tty").map_err(|_| {
                        io::Error::other("pairing requires a terminal; supply --pairing-code to pair this client")
                    })?;
                    io::BufReader::new(terminal).read_line(&mut code)?;
                }
                Ok::<_, io::Error>(code.trim().to_owned())
            })
            .await
            .map_err(|error| ClientError::MetadataIo {
                source: io::Error::other(error),
            })?
            .map_err(|source| ClientError::MetadataIo { source })?
        };
        client.pair_and_remember(code.trim(), path).await?;
    }
    let message = read_message(args, &client).await?;
    let conversation = client
        .create_conversation_with_model(args.model.as_deref())
        .await?;
    let mut follower = GatewayTurnFollower::submit(
        &url,
        client.token(),
        SubmitTurnRequest {
            conversation_id: conversation.id,
            thread_id: None,
            message,
            attachments: Vec::new(),
            output_schema: None,
            compaction_focus: None,
            model: args.model.clone(),
        },
    )
    .await?;

    let mut stdout = io::stdout();
    let mut full_output = String::new();
    let mut accepted = None;

    let outcome = loop {
        match follower.next_event().await {
            Ok(Some(TurnFollowEvent::Accepted { turn_id, .. })) => accepted = Some(turn_id),
            Ok(Some(TurnFollowEvent::Token { content })) => {
                full_output.push_str(&content);
                print!("{content}");
                stdout
                    .flush()
                    .map_err(|source| ClientError::MetadataIo { source })?;
            }
            Ok(Some(TurnFollowEvent::Ended { outcome })) => break outcome,
            Ok(Some(TurnFollowEvent::NotAccepted { error })) => {
                return Err(ClientError::RunFailed {
                    reason: error.message,
                });
            }
            Ok(Some(TurnFollowEvent::ApprovalRequired { approval })) => {
                return Err(ClientError::RunFailed {
                    reason: format!(
                        "{}\nOpen {}/conversations/{} in Swage to review and answer.",
                        approval_question(
                            &approval.prompt,
                            approval.tool_name.as_deref(),
                            approval.tool_arguments.as_ref()
                        ),
                        url.trim_end_matches('/'),
                        conversation.id
                    ),
                });
            }
            Ok(Some(TurnFollowEvent::Started | TurnFollowEvent::ApprovalSettled { .. })) => {}
            interrupted => {
                let Some(turn_id) = accepted else {
                    return Err(interrupted.err().unwrap_or_else(|| {
                        ClientError::WebSocketFailed {
                            address: url,
                            message:
                                "gateway closed the stream before acknowledging the submission"
                                    .into(),
                        }
                    }));
                };
                break loop {
                    let outcome = client.poll_turn(turn_id).await?;
                    if outcome.state.has_ended() {
                        break outcome;
                    }
                    if outcome.state == TurnStateView::AwaitingApproval {
                        return Err(ClientError::RunFailed {
                            reason: format!(
                                "Approval required. Open {}/conversations/{} in Swage to review and answer.",
                                url.trim_end_matches('/'),
                                conversation.id,
                            ),
                        });
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                };
            }
        }
    };

    if let Some(reply) = outcome.assistant_response
        && let Some(suffix) = reply.strip_prefix(&full_output)
    {
        print!("{suffix}");
        full_output = reply;
    }
    if !full_output.is_empty() {
        println!();
    }
    stdout
        .flush()
        .map_err(|source| ClientError::MetadataIo { source })?;
    match outcome.state {
        TurnStateView::Completed | TurnStateView::Incomplete => {
            write_audio_output(args, &client, &full_output).await
        }
        TurnStateView::Cancelled => Err(ClientError::RunFailed {
            reason: outcome
                .failure_message
                .unwrap_or_else(|| "turn was cancelled before completion".into()),
        }),
        state => Err(ClientError::RunFailed {
            reason: outcome
                .failure_message
                .unwrap_or_else(|| format!("turn ended as {state}")),
        }),
    }
}

/// The question a person at the terminal is asked: the gateway's prompt, and
/// the call it is about with the arguments it was made with, so the person
/// can tell which command or request waits on them.
fn approval_question(
    prompt: &str,
    tool_name: Option<&str>,
    tool_arguments: Option<&serde_json::Value>,
) -> String {
    let mut question = format!("Approval required: {prompt}");
    if let Some(tool) = tool_name {
        question.push_str(&format!("\n  Call: {tool}"));
        if let Some(arguments) = tool_arguments {
            question.push_str(&format!(" {arguments}"));
        }
    }
    question
}

async fn write_audio_output(
    args: &RunArgs,
    client: &GatewayClient,
    assistant_text: &str,
) -> Result<(), ClientError> {
    let Some(output_path) = &args.audio_output else {
        return Ok(());
    };
    if assistant_text.trim().is_empty() {
        return Err(ClientError::GatewayNotRunning {
            reason: "cannot synthesise empty assistant output".to_string(),
        });
    }

    let response = client
        .synthesise_speech(
            assistant_text,
            args.voice.as_deref(),
            Some(&args.audio_format),
        )
        .await?;

    if let Some(parent) = Path::new(output_path).parent()
        && !parent.as_os_str().is_empty()
    {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|source| ClientError::MetadataIo { source })?;
    }

    tokio::fs::write(output_path, response.audio_bytes)
        .await
        .map_err(|source| ClientError::MetadataIo { source })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use swage_client::websocket::{ClientEvent, GatewayWebSocket, ServerEvent};

    #[test]
    fn explicit_url_takes_precedence() {
        let args = RunArgs {
            pairing_code: None,
            url: Some("http://example.invalid:1234".into()),
            audio_input: None,
            audio_output: None,
            audio_mime_type: "audio/wav".into(),
            voice: None,
            model: None,
            audio_format: "wav".into(),
            message: Some("hello".into()),
        };

        assert_eq!(resolve_gateway_url(&args), "http://example.invalid:1234");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_reports_an_approval_and_a_sibling_send_drains_after_the_answer() {
        use std::{sync::Arc, time::Duration};

        use swage_core::StreamChunk;
        use swage_protocol::client::{question::AnswerScope, turn::MessageAttachment};
        use swage_storage::{
            NewThread, SqliteStorage,
            store::{ThreadStore, TurnStore},
        };

        use crate::test_support::{CapturingMultiRoundProvider, echo_tool};

        let (provider, captured) = CapturingMultiRoundProvider::new(vec![
            vec![
                StreamChunk::ToolUse {
                    call_id: "cli-echo".into(),
                    name: "echo".into(),
                    arguments: serde_json::json!({"text":"hello"}),
                },
                StreamChunk::Done {
                    finish_reason: None,
                },
            ],
            vec![
                StreamChunk::Delta {
                    content: "Done.".into(),
                },
                StreamChunk::Done {
                    finish_reason: None,
                },
            ],
            vec![
                StreamChunk::Delta {
                    content: "I see the image.".into(),
                },
                StreamChunk::Done {
                    finish_reason: None,
                },
            ],
        ]);
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let mut config = swage_config::ResolvedConfig::default();
        config.runtime.tools.permissions.require_approval =
            vec![swage_config::model::RequireApprovalEntry::Simple(
                "echo".into(),
            )];
        let state = crate::state::AppState::for_test(
            storage.clone(),
            storage.clone(),
            Arc::new(provider),
            config,
            crate::tool::ToolDispatcher::allow_all(vec![
                Arc::new(echo_tool()) as Arc<dyn crate::tool::Tool>
            ]),
            None,
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::serve(listener, crate::server::build_router(state))
                .await
                .unwrap();
        });
        let args = RunArgs {
            pairing_code: None,
            url: Some(url.clone()),
            audio_input: None,
            audio_output: None,
            audio_mime_type: "audio/wav".into(),
            voice: None,
            model: None,
            audio_format: "wav".into(),
            message: Some("Use echo".into()),
        };
        // A home of the test's own: the runner's pairings stay unread.
        let home = tempfile::tempdir().unwrap();
        let pairings = home.path().join("client-pairings.json");
        let failure =
            tokio::time::timeout(Duration::from_secs(10), run_with_pairings(&args, &pairings))
                .await
                .expect("the CLI reports a question without reading stdin")
                .unwrap_err();
        let ClientError::RunFailed { reason } = failure else {
            panic!("expected an approval failure, got {failure}");
        };
        let (question, conversation) = reason
            .split_once(&format!("\nOpen {url}/conversations/"))
            .unwrap();
        assert!(question.starts_with("Approval required: "));
        assert!(
            question.ends_with(r#"Call: echo {"text":"hello"}"#),
            "{question}"
        );
        let id = conversation
            .split_whitespace()
            .next()
            .unwrap()
            .parse()
            .unwrap();

        tokio::time::timeout(Duration::from_secs(10), async {
            let mut socket = GatewayWebSocket::connect_with_token(&url, id, None)
                .await
                .unwrap();
            let (approval_id, first_turn) = loop {
                match socket.next_event().await.unwrap().unwrap() {
                    ServerEvent::ApprovalRequired {
                        approval_id,
                        owner: swage_protocol::client::question::QuestionOwner::Turn(turn_id),
                        ..
                    } => break (approval_id, turn_id),
                    ServerEvent::Error { code, message } => panic!("{code}: {message}"),
                    _ => {}
                }
            };
            let sibling = ThreadStore::create(
                storage.as_ref(),
                NewThread {
                    session_id: id,
                    agent_id: "gateway".into(),
                },
            )
            .await
            .unwrap();
            let image = MessageAttachment::ImageUrl {
                url: "https://example.test/cat.png".into(),
            };
            socket
                .send(ClientEvent::SendMessage {
                    client_id: None,
                    content: "What is in this image?".into(),
                    attachments: vec![image.clone()],
                    thread_id: Some(sibling.id),
                    selected_model_id: None,
                })
                .await
                .unwrap();
            loop {
                if let ServerEvent::MessageQueued { queued, .. } =
                    socket.next_event().await.unwrap().unwrap()
                {
                    assert_eq!(queued.thread_id, sibling.id);
                    assert_eq!(queued.attachments, vec![image]);
                    break;
                }
            }

            socket
                .send(ClientEvent::ApprovalDecision {
                    approval_id,
                    decision: "approved".into(),
                    scope: AnswerScope::Once,
                    reason: None,
                })
                .await
                .unwrap();
            loop {
                match socket.next_event().await.unwrap().unwrap() {
                    ServerEvent::TurnComplete { turn_id, .. } if turn_id != first_turn => {
                        let turn = storage.get_turn(turn_id).await.unwrap().unwrap();
                        assert_eq!(turn.thread_id, sibling.id);
                        break;
                    }
                    ServerEvent::QueueDrained { .. } => {
                        assert!(
                            storage
                                .get_turn(first_turn)
                                .await
                                .unwrap()
                                .unwrap()
                                .state
                                .is_terminal()
                        );
                    }
                    ServerEvent::TurnFailed { message, .. }
                    | ServerEvent::Error { message, .. } => panic!("{message}"),
                    _ => {}
                }
            }
        })
        .await
        .expect("the question remains answerable after the CLI exits");
        let image_reached_provider = captured
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .messages
            .iter()
            .flat_map(|message| message.content())
            .any(|part| matches!(
                part,
                swage_core::ContentPart::ImageUrl { url } if url == "https://example.test/cat.png"
            ));
        assert!(image_reached_provider);
        server.abort();
        let _ = server.await;
    }

    #[test]
    fn a_question_names_the_call_and_its_arguments() {
        let arguments = serde_json::json!({"command": "rm -rf build"});
        assert_eq!(
            approval_question(
                "Run without the sandbox: shell",
                Some("shell"),
                Some(&arguments)
            ),
            "Approval required: Run without the sandbox: shell\n  Call: shell {\"command\":\"rm -rf build\"}"
        );
        assert_eq!(
            approval_question("Allow writing to /srv/data?", None, None),
            "Approval required: Allow writing to /srv/data?"
        );
    }
}
