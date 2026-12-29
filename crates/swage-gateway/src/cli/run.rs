//! Handler for the `swage run` subcommand.
//!
//! Creates a fresh conversation, streams one prompt through the gateway, and
//! writes the assistant's live response to stdout.

use std::io::{self, BufRead, IsTerminal, Write};
use std::path::Path;
use std::time::Duration;

use swage_client::error::ClientError;
use swage_client::http::GatewayClient;
use swage_client::websocket::GatewayTurnFollower;
use swage_protocol::client::{
    question::QuestionOwner,
    turn::{SubmitTurnRequest, TurnPollResponse, TurnStateView},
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

fn run_error(action: &str, error: impl std::fmt::Display) -> ClientError {
    ClientError::RunFailed {
        reason: format!("failed to {action}: {error}"),
    }
}

async fn read_message(args: &RunArgs, client: &GatewayClient) -> Result<String, ClientError> {
    if let Some(audio_input) = &args.audio_input {
        let audio_bytes = tokio::fs::read(audio_input)
            .await
            .map_err(|source| run_error(&format!("read audio input {audio_input}"), source))?;
        let capabilities = client.voice_capabilities().await?;
        if !capabilities.transcription {
            return Err(ClientError::RunFailed {
                reason: capabilities.unavailable_reason.map_or_else(
                    || "gateway runtime does not support voice transcription".to_string(),
                    |reason| format!("voice transcription unavailable: {reason}"),
                ),
            });
        }
        let response = client
            .transcribe_audio(audio_bytes, &args.audio_mime_type)
            .await?;
        let trimmed = response.text.trim();
        if trimmed.is_empty() {
            return Err(ClientError::RunFailed {
                reason: "voice transcription returned empty text".to_string(),
            });
        }
        return Ok(trimmed.to_string());
    }

    // A prompt reaches the model as typed, its indentation included.
    if let Some(message) = &args.message
        && !message.trim().is_empty()
    {
        return Ok(message.clone());
    }

    tokio::task::spawn_blocking(|| read_prompt(io::stdin().lock()))
        .await
        .map_err(|error| run_error("read stdin", error))?
}

fn read_prompt(mut input: impl BufRead) -> Result<String, ClientError> {
    let mut stdin_bytes = String::new();
    input
        .read_line(&mut stdin_bytes)
        .map_err(|error| run_error("read stdin", error))?;
    let line = stdin_bytes
        .strip_suffix('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .unwrap_or(&stdin_bytes);
    if line.trim().is_empty() {
        return Err(ClientError::RunFailed {
            reason: "run command requires a prompt argument or non-empty stdin".to_string(),
        });
    }

    Ok(line.to_string())
}

/// Run one prompt through the gateway and stream the reply to stdout.
pub async fn run(args: &RunArgs) -> Result<(), ClientError> {
    run_with_pairings(args, &swage_client::pairing::token_path()).await
}

/// `run`, keeping this client's pairings in the file at `pairings`.
async fn run_with_pairings(args: &RunArgs, pairings: &Path) -> Result<(), ClientError> {
    let url = resolve_gateway_url(args);
    crate::old_servers::allow_configured_on_this_machine(&url);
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
                .map_err(|source| run_error("write pairing prompt", source))?;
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
            .map_err(|error| run_error("read pairing code", error))?
            .map_err(|source| run_error("read pairing code", source))?
        };
        client.pair_and_remember(code.trim(), path).await?;
    }
    let message = read_message(args, &client).await?;
    let conversation = client
        .create_conversation_with_model(args.model.as_deref())
        .await?;
    let (mut follower, turn_id) = GatewayTurnFollower::connect(&url, client.token()).await?;
    let submission = follower
        .send_submission(SubmitTurnRequest {
            conversation_id: conversation.id,
            thread_id: None,
            message,
            attachments: Vec::new(),
            output_schema: None,
            compaction_focus: None,
            model: args.model.clone(),
            retry_of: None,
        })
        .await;

    let mut stdout = io::stdout();
    let mut full_output = String::new();
    let mut incomplete_reason = None;
    let mut outcome = None;
    let mut accepted = false;

    if submission.is_ok() {
        while let Ok(Some(event)) = follower.next_event().await {
            match event {
                TurnFollowEvent::Accepted {
                    turn_id: accepted_id,
                    ..
                } if accepted_id == turn_id => accepted = true,
                TurnFollowEvent::Token { content } => {
                    full_output.push_str(&content);
                    write!(stdout, "{content}")
                        .map_err(|error| run_error("write stdout", error))?;
                    stdout
                        .flush()
                        .map_err(|source| run_error("write stdout", source))?;
                }
                TurnFollowEvent::Ended { outcome: ended } => {
                    outcome = Some(ended);
                    break;
                }
                TurnFollowEvent::NotAccepted { error } => {
                    return Err(ClientError::RunFailed {
                        reason: error.message,
                    });
                }
                TurnFollowEvent::RecordLost { message } => {
                    return Err(ClientError::RunFailed { reason: message });
                }
                TurnFollowEvent::Incomplete { reason } => incomplete_reason = Some(reason),
                TurnFollowEvent::ApprovalRequired { approval } => {
                    if let Ok(approvals) = pending_approvals(&client).await
                        && approvals.iter().any(|current| {
                            current.id == approval.id
                                && current.owner == QuestionOwner::Turn(turn_id)
                        })
                    {
                        return Err(approval_required(&url, conversation.id, &approval));
                    }
                }
                TurnFollowEvent::Started
                | TurnFollowEvent::Requeued
                | TurnFollowEvent::ApprovalSettled { .. } => {}
                TurnFollowEvent::Ready { .. } | TurnFollowEvent::Accepted { .. } => break,
            }
        }
    }

    let outcome = match outcome {
        Some(outcome) => outcome,
        None => poll_after_disconnect(&client, &url, conversation.id, turn_id, accepted).await?,
    };

    if let Some(reply) = outcome.assistant_response
        && let Some(suffix) = reply.strip_prefix(&full_output)
    {
        write!(stdout, "{suffix}").map_err(|error| run_error("write stdout", error))?;
        full_output = reply;
    }
    if !full_output.is_empty() {
        writeln!(stdout).map_err(|error| run_error("write stdout", error))?;
    }
    stdout
        .flush()
        .map_err(|source| run_error("write stdout", source))?;
    match outcome.state {
        TurnStateView::Completed => write_audio_output(args, &client, &full_output).await,
        TurnStateView::Incomplete => Err(ClientError::RunFailed {
            reason: match incomplete_reason.as_deref() {
                Some("content_filter") => "The provider's content filter stopped the reply.",
                Some("length" | "max_tokens") => "The reply reached the provider's output limit.",
                _ => "The provider stopped the reply early.",
            }
            .into(),
        }),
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

async fn poll_after_disconnect(
    client: &GatewayClient,
    url: &str,
    conversation_id: uuid::Uuid,
    turn_id: uuid::Uuid,
    mut accepted: bool,
) -> Result<TurnPollResponse, ClientError> {
    let mut retries = 0;
    loop {
        match client.poll_turn(turn_id).await {
            Ok(outcome) if outcome.state.has_ended() => return Ok(outcome),
            Ok(outcome) => {
                accepted = true;
                retries = 0;
                if outcome.state == TurnStateView::AwaitingApproval
                    && let Ok(approvals) = pending_approvals(client).await
                    && let Some(approval) = approvals
                        .into_iter()
                        .find(|approval| approval.owner == QuestionOwner::Turn(turn_id))
                {
                    return Err(approval_required(url, conversation_id, &approval));
                }
            }
            Err(error) => {
                let retryable = matches!(
                    &error,
                    ClientError::ConnectionFailed { .. }
                        | ClientError::RequestFailed { .. }
                        | ClientError::Gateway {
                            code: swage_client::error::ErrorCode::NotFound
                                | swage_client::error::ErrorCode::InternalError,
                            ..
                        }
                );
                retries += 1;
                if !retryable || retries >= 20 {
                    let status = if accepted {
                        "Could not read the accepted turn"
                    } else {
                        "Could not confirm whether the submission was accepted"
                    };
                    return Err(ClientError::RunFailed {
                        reason: format!(
                            "{status}. Conversation {conversation_id}, turn {turn_id}. {error}"
                        ),
                    });
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

async fn pending_approvals(
    client: &GatewayClient,
) -> Result<Vec<swage_protocol::hosting::ApprovalSummary>, ClientError> {
    let response = serde_json::from_value::<swage_protocol::hosting::ApprovalListResponse>(
        client.list_approvals(None).await?,
    )
    .map_err(|source| ClientError::Deserialisation {
        address: client.base_url().to_string(),
        source,
    })?;
    let now = chrono::Utc::now();
    Ok(response
        .approvals
        .into_iter()
        .filter(|approval| {
            approval
                .timeout_at
                .as_deref()
                .and_then(|time| chrono::DateTime::parse_from_rfc3339(time).ok())
                .is_none_or(|deadline| deadline > now)
        })
        .collect())
}

fn approval_required(
    url: &str,
    conversation_id: uuid::Uuid,
    approval: &swage_protocol::hosting::ApprovalSummary,
) -> ClientError {
    ClientError::RunFailed {
        reason: format!(
            "{}\nOpen {}/conversations/{} in Swage to review and answer.",
            approval_question(
                &approval.prompt,
                approval.tool_name.as_deref(),
                approval.tool_arguments.as_ref()
            ),
            url.trim_end_matches('/'),
            conversation_id
        ),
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
        return Err(ClientError::RunFailed {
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
        tokio::fs::create_dir_all(parent).await.map_err(|source| {
            run_error(
                &format!("create audio directory {}", parent.display()),
                source,
            )
        })?;
    }

    tokio::fs::write(output_path, response.audio_bytes)
        .await
        .map_err(|source| run_error(&format!("write audio output {output_path}"), source))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_args() -> RunArgs {
        RunArgs {
            pairing_code: None,
            url: Some("http://example.invalid:1234".into()),
            audio_input: None,
            audio_output: None,
            audio_mime_type: "audio/wav".into(),
            voice: None,
            model: None,
            audio_format: "wav".into(),
            message: Some("hello".into()),
        }
    }

    #[test]
    fn prompt_read_errors_name_stdin() {
        let failure = read_prompt(&[0xff][..]).unwrap_err();
        assert!(matches!(failure, ClientError::RunFailed { .. }));
        assert!(failure.to_string().contains("read stdin"));
        assert_eq!(
            read_prompt(&b"  prompt  \r\nnext"[..]).unwrap(),
            "  prompt  "
        );
    }

    #[tokio::test]
    async fn empty_audio_text_is_a_run_failure() {
        use axum::{
            Json, Router,
            routing::{get, post},
        };
        let app = Router::new()
            .route(
                "/api/voice/capabilities",
                get(|| async { Json(serde_json::json!({"transcription":true,"synthesis":true})) }),
            )
            .route(
                "/api/voice/transcriptions",
                post(|| async { Json(serde_json::json!({"text":"  "})) }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = GatewayClient::new(&format!("http://{}", listener.local_addr().unwrap()));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let audio = tempfile::NamedTempFile::new().unwrap();
        let mut args = run_args();
        args.audio_input = Some(audio.path().display().to_string());
        args.audio_output = args.audio_input.clone();
        let transcription = read_message(&args, &client).await.unwrap_err();
        let synthesis = write_audio_output(&args, &client, " ").await.unwrap_err();
        server.abort();
        assert!(
            matches!(transcription, ClientError::RunFailed { reason } if reason.contains("transcription returned empty"))
        );
        assert!(
            matches!(synthesis, ClientError::RunFailed { reason } if reason.contains("empty assistant output"))
        );
    }

    #[test]
    fn explicit_url_takes_precedence() {
        let args = run_args();
        assert_eq!(resolve_gateway_url(&args), "http://example.invalid:1234");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_activates_the_named_skill_and_never_waits_for_approval() {
        use std::{sync::Arc, time::Duration};

        use swage_core::StreamChunk;
        use swage_storage::SqliteStorage;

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
        ]);
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let mut config = swage_config::ResolvedConfig::default();
        config.runtime.tools.permissions.require_approval =
            vec![swage_config::model::RequireApprovalEntry::Simple(
                "echo".into(),
            )];
        let home = tempfile::tempdir().unwrap();
        let skill = home.path().join("skills/cli-test");
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(
            skill.join("SKILL.md"),
            "---\ndescription: A CLI fixture\n---\n\nSkill activation fixture marker.",
        )
        .unwrap();
        let state = crate::state::AppState::new_with_config_root(
            storage.clone(),
            storage.clone(),
            Arc::new(provider),
            config,
            crate::tool::ToolDispatcher::allow_all(vec![
                Arc::new(echo_tool()) as Arc<dyn crate::tool::Tool>
            ]),
            None,
            home.path().to_path_buf(),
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
            message: Some("/cli-test Use echo".into()),
        };
        let pairings = home.path().join("client-pairings.json");
        let result =
            tokio::time::timeout(Duration::from_secs(10), run_with_pairings(&args, &pairings))
                .await
                .expect("unattended run must settle without an answer");
        assert!(result.is_ok(), "{result:?}");
        use swage_storage::store::ApprovalStore;
        assert_eq!(storage.list_all_pending().await.unwrap().len(), 1);
        {
            let requests = captured.lock().unwrap();
            let rendered = format!("{:?}", requests[0].messages);
            assert!(
                rendered.contains("Skill activation fixture marker"),
                "{rendered}"
            );
            assert!(rendered.contains("/cli-test Use echo"), "{rendered}");
        }
        server.abort();
        let _ = server.await;
    }

    #[tokio::test]
    async fn polling_recovers_after_transport_and_store_errors() {
        use axum::{Json, Router, body::Body, response::IntoResponse, routing::get};
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        let turn_id = uuid::Uuid::new_v4();
        let polls = Arc::new(AtomicUsize::new(0));
        let app = Router::new().route(
            "/api/turns/{turn_id}",
            get({
                let polls = polls.clone();
                move || {
                    let polls = polls.clone();
                    async move {
                        let attempt = polls.fetch_add(1, Ordering::Relaxed);
                        if attempt == 1 {
                            return (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                                Json(serde_json::json!({"code":"internal_error","message":"store busy"}))).into_response();
                        }
                        if attempt == 0 {
                            let failed_body = futures::stream::once(async {
                                Err::<String, _>(io::Error::other("the connection was lost"))
                            });
                            return Body::from_stream(failed_body).into_response();
                        }
                        Json(TurnPollResponse {
                            turn_id,
                            state: TurnStateView::Completed,
                            ..Default::default()
                        })
                        .into_response()
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let outcome = tokio::time::timeout(
            Duration::from_secs(5),
            poll_after_disconnect(
                &GatewayClient::new(&url),
                &url,
                uuid::Uuid::new_v4(),
                turn_id,
                false,
            ),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(outcome.turn_id, turn_id);
        assert_eq!(polls.load(Ordering::Relaxed), 3);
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
