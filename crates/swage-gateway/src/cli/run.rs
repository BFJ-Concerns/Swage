//! Handler for the `swage run` subcommand.
//!
//! Creates a fresh conversation, streams one prompt through the gateway, and
//! writes the assistant's live response to stdout.

use std::io::{self, BufRead, IsTerminal, Write};
use std::path::Path;

use swage_client::error::ClientError;
use swage_client::http::GatewayClient;
use swage_client::websocket::{ClientEvent, GatewayWebSocket, ServerEvent};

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
    #[cfg(target_os = "linux")]
    if (args.url.is_none()
        || crate::startup::placement_supervisor::launch::InstalledGateway::provisioned()
            .map_err(|source| ClientError::MetadataIo { source })?)
        && let Some(installation) = super::installed::select(None, None).await?
    {
        let origin = super::installed::origin(&installation);
        if args.url.as_ref().is_none_or(|url| {
            swage_client::pairing::origin(url).is_ok_and(|requested| requested == origin)
        }) {
            let store = super::installed::pairings(&installation)?;
            let mut client = match store.client_if_paired(&origin)? {
                Some(client) => client,
                None => GatewayClient::new_direct(&origin)?,
            };
            let code = match &args.pairing_code {
                Some(code) => Some(code.trim().to_owned()),
                None if client.operator_token().is_none() => Some(
                    store
                        .issue_local_code(&installation.data_directory)
                        .await?
                        .pairing_code,
                ),
                None => None,
            };
            if let Some(code) = code {
                client.pair_at_installation(&code, &store).await?;
            }
            return run_paired(args, client).await;
        }
    }
    #[cfg(target_os = "linux")]
    if let Some(gateway) = super::isolated::select().await?
        && args.url.as_ref().is_none_or(|url| {
            swage_client::pairing::origin(url).is_ok_and(|requested| requested == gateway.origin)
        })
    {
        let store = &gateway.slot.pairings;
        let mut client = match store.client_if_paired(&gateway.origin)? {
            Some(client) => client,
            None => gateway.client()?,
        };
        if let Some(code) = &args.pairing_code {
            client.pair_at_installation(code.trim(), store).await?;
        } else if client.operator_token().is_none() {
            let code = store.issue_local_code(&gateway.slot.root).await?;
            client
                .pair_at_installation(&code.pairing_code, store)
                .await?;
        }
        return run_paired(args, client).await;
    }
    let url = resolve_gateway_url(args);
    if swage_client::pairing::isolated_endpoint(&url).is_some() {
        return Err(ClientError::GatewayNotRunning {
            reason: "this isolated origin has no live keeper for the selected data root".into(),
        });
    }
    let path = swage_client::pairing::token_path();
    use swage_client::pairing::operator::{OperatorPairings, state_home};

    let paired = match state_home().and_then(|state| OperatorPairings::open(&state)) {
        Ok(store) => store.client_if_paired(&url)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(ClientError::OperatorPairing(error)),
    };
    let mut client = match paired {
        Some(client) => client,
        None => GatewayClient::with_saved_pairing(&url, &path)?,
    };
    let access = client.access_status().await?;
    let pairs = args.pairing_code.is_some()
        || (access.gated
            && !access.admitted
            && access.mode == swage_protocol::client::access::AccessGateMode::Token);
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
        client.pair_and_remember(code.trim(), &path).await?;
    }
    run_paired(args, client).await
}

async fn run_paired(args: &RunArgs, client: GatewayClient) -> Result<(), ClientError> {
    let message = read_message(args, &client).await?;
    let conversation = client
        .create_conversation_with_model(args.model.as_deref())
        .await?;
    let mut ws = GatewayWebSocket::connect_to(&client, conversation.id).await?;

    ws.send(ClientEvent::SendMessage {
        client_id: None,
        content: message,
        attachments: Vec::new(),
        thread_id: None,
        selected_model_id: args.model.clone(),
    })
    .await?;

    let mut stdout = io::stdout();
    let mut saw_output = false;
    let mut full_output = String::new();

    loop {
        match ws.next_event().await? {
            Some(ServerEvent::Token { content }) => {
                saw_output = true;
                full_output.push_str(&content);
                print!("{content}");
                stdout
                    .flush()
                    .map_err(|source| ClientError::MetadataIo { source })?;
            }
            Some(ServerEvent::TurnComplete { .. }) => {
                if saw_output {
                    println!();
                }
                write_audio_output(args, &client, &full_output).await?;
                stdout
                    .flush()
                    .map_err(|source| ClientError::MetadataIo { source })?;
                return Ok(());
            }
            Some(
                ServerEvent::Error { message, .. }
                | ServerEvent::TurnFailed { message, .. }
                | ServerEvent::TurnInterrupted { message, .. },
            ) => {
                return Err(ClientError::RunFailed { reason: message });
            }
            Some(ServerEvent::Cancelled { .. }) => {
                return Err(ClientError::RunFailed {
                    reason: "turn was cancelled before completion".to_string(),
                });
            }
            Some(ServerEvent::Shutdown { reason }) => {
                return Err(ClientError::GatewayNotRunning {
                    reason: format!("gateway shut down before the run completed: {reason}"),
                });
            }
            Some(_) => {}
            None => {
                return Err(ClientError::WebSocketFailed {
                    address: client.base_url().to_owned(),
                    message: "gateway closed the stream before the run completed".to_string(),
                });
            }
        }
    }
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
}
