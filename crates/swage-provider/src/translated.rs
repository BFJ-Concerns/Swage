//! A provider for an endpoint whose request shape no built-in adapter covers.
//!
//! The endpoint takes one JSON document per generation round and answers
//! with one JSON document. A [`EndpointTranslator`] the embedder supplies —
//! an installed plugin's adapter, in the gateway — turns Swage's request
//! into the endpoint's body and the endpoint's answer back into ordered
//! output. This provider owns everything around those two translations:
//! the address, the credential, the HTTP exchange, cancellation (dropping
//! the stream drops the request), the record of the body actually sent and
//! the usage and ending the turn accounts with.

use std::pin::Pin;
use std::sync::Arc;

use async_trait::async_trait;
use futures::Stream;
use reqwest::header::{AUTHORIZATION, HeaderValue};
use serde_json::Value;
use swage_core::{
    CompletionRequest, CompletionResponse, ProviderAttemptDestination, ProviderContentBlockWitness,
    ProviderError, ProviderResponseWitness, StreamChunk, ToolCall, ToolCompletionRequest,
    ToolCompletionResponse,
};
use swage_protocol::client::provider_account::{HandedOverPost, TranslatedRequestEnvelope};
use swage_protocol::plugin::provider::{ProviderOutput, ProviderReply};

use crate::http::{build_provider_client, map_keyed_http_error, provider_read_bound};
use crate::provider::{
    CallObservation, CallReport, LlmProvider, ModelOutputWitness, ProviderConfig,
    spawn_stream_forwarder,
};

/// Resolves the adapter that serves a generation round.
#[async_trait]
pub trait EndpointTranslator: Send + Sync {
    /// Names the adapter in the provider's records.
    fn label(&self) -> &str;

    /// The route when it can be stated before admitting a round.
    fn completion_path_hint(&self) -> Option<String>;

    async fn bind(self: Arc<Self>) -> Result<Arc<dyn EndpointRound>, ProviderError>;
}

/// The route and translations for one exchange.
#[async_trait]
pub trait EndpointRound: Send + Sync {
    fn completion_path(&self) -> &str;

    /// The endpoint's body for `request`. Prepared once per attempt: the
    /// body this returns is the one sent and the one recorded. An adapter
    /// that may not serve this request refuses here, before anything is
    /// sent.
    async fn prepare(
        &self,
        default_model: &str,
        request: &CompletionRequest,
    ) -> Result<Value, ProviderError>;

    /// What the endpoint's answer says: ordered output, the ending, usage.
    async fn read_reply(&self, answer: &Value) -> Result<ProviderReply, ProviderError>;
}

/// A provider whose request and reply an [`EndpointTranslator`] translates.
pub struct TranslatedProvider {
    config: ProviderConfig,
    translator: Arc<dyn EndpointTranslator>,
}

/// One exchange's answer, read through the translator.
struct Exchange {
    reply: ProviderReply,
    http_status: u16,
    request_id: Option<String>,
}

impl TranslatedProvider {
    pub fn new(config: ProviderConfig, translator: Arc<dyn EndpointTranslator>) -> Self {
        Self { config, translator }
    }

    /// `request` as the adapter is handed it: reasoning a step supplied
    /// stays on its message only where the model accepts supplied
    /// reasoning, tool-result images keep their bytes only where it reads
    /// images, no user message is marked as delivered material, and the
    /// adapter decides how to send what stays.
    fn for_model(config: &ProviderConfig, mut request: CompletionRequest) -> CompletionRequest {
        let stripped = match config.messages_for_model(&request.messages) {
            std::borrow::Cow::Owned(messages) => Some(messages),
            std::borrow::Cow::Borrowed(_) => None,
        };
        if let Some(messages) = stripped {
            request.messages = messages;
        }
        request
    }

    fn model_for(&self, request: &CompletionRequest) -> String {
        request
            .model
            .clone()
            .unwrap_or_else(|| self.config.model.clone())
    }

    fn prepare_post(
        config: &ProviderConfig,
        label: &str,
        url: &str,
        body: &Value,
    ) -> Result<reqwest::RequestBuilder, ProviderError> {
        let client = build_provider_client(
            config.provider_id_or(label),
            url,
            config.call_wrapper(),
            |builder| provider_read_bound(builder, true),
            reqwest::redirect::Policy::default,
        )?;
        let mut post = client.post(url).json(body);
        if let Some(key) = &config.api_key
            && let Ok(value) = HeaderValue::from_str(&format!("Bearer {}", key.expose_secret()))
        {
            post = post.header(AUTHORIZATION, value);
        }
        Ok(post)
    }

    /// Send the prepared request and read the answer through the translator.
    /// `sent` is told that the request left, as
    /// `call_wrapper::send_observed` tells it.
    async fn exchange(
        config: &ProviderConfig,
        label: &str,
        round: &dyn EndpointRound,
        post: reqwest::RequestBuilder,
        sent: impl crate::call_wrapper::Departing,
    ) -> Result<Exchange, ProviderError> {
        let response = crate::call_wrapper::send_observed(
            swage_protocol::plugin::provider_call::ProviderCallPurpose::Round,
            config.call_wrapper(),
            config.provider_id_or(label),
            &config.base_url,
            post,
            sent,
        )
        .await?;
        let http_status = response.status().as_u16();
        let request_id = crate::http::reply_request_id(&response, &config.base_url);
        if !response.status().is_success() {
            let retry_after = response
                .headers()
                .get("retry-after")
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.parse::<u64>().ok());
            let text = crate::http::failure_text(response, &config.base_url).await?;
            return Err(map_keyed_http_error(
                config.provider_id_or(label),
                http_status,
                text,
                retry_after,
                config.api_key.as_deref(),
            ));
        }
        let answer: Value = crate::http::reply_json(response, &config.base_url, |error| {
            ProviderError::ProviderAnomaly(format!("the endpoint's answer was not JSON: {error}"))
        })
        .await?;
        crate::http::check_reply_key(&answer, config.provider_id_or(label))?;
        let reply = round.read_reply(&answer).await?;
        Ok(Exchange {
            reply,
            http_status,
            request_id,
        })
    }

    /// One whole completion, for the callers that do not stream. The body is
    /// reported as it is sent and the usage as it is read, before the reply
    /// is judged, so a call that fails still accounts for both.
    async fn complete_once(
        &self,
        request: CompletionRequest,
        report: &CallReport<'_>,
    ) -> Result<ProviderReply, ProviderError> {
        let request = Self::for_model(&self.config, request);
        let round = Arc::clone(&self.translator).bind().await?;
        let label = self.translator.label();
        let url = join_route(&self.config.base_url, round.completion_path());
        let model = self.model_for(&request);
        let body = round.prepare(&model, &request).await?;
        let post = Self::prepare_post(&self.config, label, &url, &body)?;
        let document = request_document(label, &model, body, &request.messages);
        let Exchange { reply, .. } = Self::exchange(
            &self.config,
            label,
            round.as_ref(),
            post,
            |rewritten: Option<bytes::Bytes>| {
                report(CallObservation::RequestSent {
                    model: model.clone(),
                    request: crate::call_wrapper::as_sent(document, rewritten.as_ref()),
                });
            },
        )
        .await?;
        if let Some(usage) = &reply.usage {
            report(CallObservation::Usage(usage.clone()));
        }
        reject_empty_reply(&reply)?;
        Ok(reply)
    }
}

/// How a stream's failure names this protocol.
const ADAPTED_ENDPOINT: &str = "adapted endpoint";

/// The record's account of a request: the shape every adapter's snapshot
/// takes, with `body` the endpoint's own document.
fn request_document(
    label: &str,
    model: &str,
    body: Value,
    messages: &[swage_core::ChatMessage],
) -> Value {
    // A translator may encode or omit a post. Record the handover separately
    // from the endpoint body, without copying the private content.
    let mut board_handover = Vec::new();
    for message in messages
        .iter()
        .filter(|m| m.role() == swage_core::Role::User)
    {
        // The adapter receives tool results as replay parts on user
        // messages. Never mistake quoted words in a result for a delivery.
        if let Some(parts) = message.tool_replay() {
            for part in parts {
                if let swage_core::ToolReplayPart::ToolResult {
                    content,
                    is_error: false,
                    ..
                } = part
                {
                    let read = swage_core::board_post::read_ids(content).into_iter();
                    board_handover.extend(read.map(|post_id| HandedOverPost {
                        post_id,
                        shown_chars: None,
                    }));
                }
            }
        } else {
            for part in message.content() {
                if let swage_core::ContentPart::Text { text } = part {
                    let given = swage_core::board_post::deliveries(text).into_iter();
                    board_handover.extend(given.map(|(post_id, shown)| HandedOverPost {
                        post_id,
                        shown_chars: Some(shown as u64),
                    }));
                }
            }
        }
    }
    serde_json::to_value(TranslatedRequestEnvelope {
        board_handover,
        provider: label.to_owned(),
        model_id: model.to_owned(),
        stream: false,
        body,
    })
    .expect("translated request envelope serialises")
}

/// Join a relative route onto the configured base URL with one slash.
fn join_route(base_url: &str, path: &str) -> String {
    format!("{}/{}", base_url.trim_end_matches('/'), path)
}

/// The ordered chunks a reply streams as: output, then the witness, usage
/// and ending, with the same refusal of an empty completion every adapter
/// applies.
fn reply_chunks(exchange: Exchange) -> Vec<StreamChunk> {
    let Exchange {
        reply,
        http_status,
        request_id,
    } = exchange;
    let mut output = ModelOutputWitness::default();
    let mut chunks = Vec::new();
    let mut blocks: Vec<ProviderContentBlockWitness> = Vec::new();
    let mut count = |block_type: &str, bytes: usize| {
        let bytes = u64::try_from(bytes).unwrap_or(u64::MAX);
        match blocks
            .iter_mut()
            .find(|block| block.block_type == block_type)
        {
            Some(block) => {
                block.count += 1;
                block.bytes += bytes;
            }
            None => blocks.push(ProviderContentBlockWitness {
                block_type: block_type.to_owned(),
                count: 1,
                bytes,
            }),
        }
    };
    for piece in reply.output {
        let chunk = match piece {
            ProviderOutput::Text { content } => {
                count("text", content.len());
                StreamChunk::Delta { content }
            }
            ProviderOutput::Reasoning { content, details } => {
                count("reasoning", content.len());
                StreamChunk::Reasoning { content, details }
            }
            ProviderOutput::ToolCall(ToolCall {
                call_id,
                name,
                arguments,
            }) => {
                count("tool_call", arguments.to_string().len());
                StreamChunk::ToolUse {
                    call_id,
                    name,
                    arguments,
                }
            }
        };
        chunks.extend(output.observe(chunk));
    }
    chunks.push(StreamChunk::ProviderResponseWitness(
        ProviderResponseWitness {
            http_status,
            request_id,
            model: None,
            terminal_event: None,
            stop_reason: reply.provider_stop_reason,
            usage: reply.usage.clone(),
            content_blocks: blocks,
        },
    ));
    if let Some(usage) = reply.usage {
        chunks.push(StreamChunk::Usage(usage));
    }
    chunks.extend(output.observe(StreamChunk::Done {
        finish_reason: Some(reply.finish_reason),
    }));
    if !output.completed {
        chunks.push(output.anomaly(ADAPTED_ENDPOINT));
    }
    chunks
}

/// Refuse a reply with no model output and no cause for having none, for a
/// caller that does not stream, as a streamed round classifies it.
fn reject_empty_reply(reply: &ProviderReply) -> Result<(), ProviderError> {
    let mut output = ModelOutputWitness::default();
    for piece in &reply.output {
        let chunk = match piece {
            ProviderOutput::Text { content } => StreamChunk::Delta {
                content: content.clone(),
            },
            ProviderOutput::ToolCall(call) => StreamChunk::ToolUse {
                call_id: call.call_id.clone(),
                name: call.name.clone(),
                arguments: Value::Null,
            },
            ProviderOutput::Reasoning { .. } => continue,
        };
        output.observe(chunk);
    }
    output.observe(StreamChunk::Done {
        finish_reason: Some(reply.finish_reason.clone()),
    });
    output.failure(ADAPTED_ENDPOINT).map_or(Ok(()), Err)
}

fn text_of(output: &[ProviderOutput]) -> String {
    output
        .iter()
        .filter_map(|piece| match piece {
            ProviderOutput::Text { content } => Some(content.as_str()),
            _ => None,
        })
        .collect()
}

#[async_trait]
impl LlmProvider for TranslatedProvider {
    fn model_id(&self) -> &str {
        &self.config.model
    }

    /// The body is the adapter's to prepare, as the attempt starts; until
    /// then the record names the adapter and model and holds no body.
    /// Each attempt states the body it sent with `ProviderRequestSent`.
    fn provider_request_snapshot(&self, request: &CompletionRequest, _stream: bool) -> Value {
        request_document(
            self.translator.label(),
            &self.model_for(request),
            Value::Null,
            &[],
        )
    }

    fn provider_request_destination(
        &self,
        _request: &CompletionRequest,
        _stream: bool,
    ) -> Option<ProviderAttemptDestination> {
        let path = self.translator.completion_path_hint()?;
        let url = join_route(&self.config.base_url, &path);
        crate::http::destination_at(&url, &self.config.base_url)
    }

    async fn complete(
        &self,
        request: CompletionRequest,
    ) -> Result<CompletionResponse, ProviderError> {
        self.complete_reporting(request, &|_| {}).await
    }

    async fn complete_with_tools(
        &self,
        request: ToolCompletionRequest,
    ) -> Result<ToolCompletionResponse, ProviderError> {
        self.complete_with_tools_reporting(request, &|_| {}).await
    }

    async fn complete_reporting(
        &self,
        request: CompletionRequest,
        report: &CallReport<'_>,
    ) -> Result<CompletionResponse, ProviderError> {
        let reply = self.complete_once(request, report).await?;
        Ok(CompletionResponse {
            content: text_of(&reply.output),
            usage: reply.usage,
            finish_reason: reply.finish_reason,
            provider_stop_reason: reply.provider_stop_reason,
            cost: None,
            model: None,
            upstream: None,
        })
    }

    async fn complete_with_tools_reporting(
        &self,
        request: ToolCompletionRequest,
        report: &CallReport<'_>,
    ) -> Result<ToolCompletionResponse, ProviderError> {
        let reply = self
            .complete_once(
                CompletionRequest {
                    messages: request.messages,
                    model: request.model,
                    effort: None,
                    max_tokens: request.max_tokens,
                    temperature: request.temperature,
                    stop_sequences: request.stop_sequences,
                    metadata: request.metadata,
                    tool_definitions: request.tool_definitions,
                },
                report,
            )
            .await?;
        let content = text_of(&reply.output);
        let tool_calls = reply
            .output
            .into_iter()
            .filter_map(|piece| match piece {
                ProviderOutput::ToolCall(call) => Some(call),
                _ => None,
            })
            .collect();
        Ok(ToolCompletionResponse {
            content,
            usage: reply.usage,
            finish_reason: reply.finish_reason,
            cost: None,
            tool_calls,
            model: None,
            upstream: None,
        })
    }

    fn stream(
        &self,
        request: CompletionRequest,
    ) -> Pin<Box<dyn Stream<Item = StreamChunk> + Send>> {
        let config = self.config.clone();
        let request = Self::for_model(&config, request);
        let translator = Arc::clone(&self.translator);
        let model = self.model_for(&request);
        let label = translator.label().to_owned();
        spawn_stream_forwarder(move |tx| async move {
            let departure = crate::call_wrapper::StreamDeparture::default();
            let fail = |error: ProviderError| {
                departure.fail(
                    &tx,
                    match error {
                        ProviderError::ProviderAnomaly(message) => {
                            StreamChunk::ProviderAnomaly { message }
                        }
                        error => crate::http::failure_chunk(error),
                    },
                );
            };
            let round = match translator.bind().await {
                Ok(round) => round,
                Err(error) => return fail(error),
            };
            let url = join_route(&config.base_url, round.completion_path());
            let body = match round.prepare(&model, &request).await {
                Ok(body) => body,
                Err(error) => return fail(error),
            };
            let post = match Self::prepare_post(&config, &label, &url, &body) {
                Ok(post) => post,
                Err(error) => return fail(error),
            };
            let document = request_document(&label, &model, body, &request.messages);
            let left = crate::call_wrapper::Marked {
                request: crate::call_wrapper::StreamDeparture::held(&tx),
                left: {
                    let tx = tx.clone();
                    let address = config.base_url.clone();
                    let departure = departure.clone();
                    move |rewritten: Option<bytes::Bytes>| {
                        departure.left();
                        let _ = tx.send(StreamChunk::ProviderRequestSent {
                            request: crate::call_wrapper::as_sent(document, rewritten.as_ref()),
                            destination: crate::http::destination_at(&url, &address),
                        });
                    }
                },
            };
            match Self::exchange(&config, &label, round.as_ref(), post, left).await {
                Ok(exchange) => {
                    for chunk in reply_chunks(exchange) {
                        if tx.send(chunk).is_err() {
                            return;
                        }
                    }
                }
                Err(error) => fail(error),
            }
        })
    }
}

#[cfg(test)]
mod tests;
