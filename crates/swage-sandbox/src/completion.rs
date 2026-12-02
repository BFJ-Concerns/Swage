//! The sandbox surface's completion payloads, read and written as the core
//! request and response types each side of the IPC works in.
//!
//! The agent writes a `CompletionRequest` as an `LlmRequest` and reads the
//! host's `LlmResponse` back as the response its caller asked for; the host
//! reads the `LlmRequest` as a `CompletionRequest` and writes what its
//! provider answered as an `LlmResponse`. Every field either side's types
//! hold crosses intact: unreported usage stays absent rather than zero, and
//! the model that served the request is named when the host knows it.

use swage_core::{
    ChatMessage, CompletionRequest, CompletionResponse, SandboxError, TokenUsage,
    ToolCompletionResponse,
};
use swage_protocol::sandbox::{LlmRequest, LlmResponse};

/// What the host's provider answered: a plain completion, or one that may
/// carry tool calls when the request offered tools.
#[derive(Debug, Clone)]
pub enum HostCompletion {
    Text(CompletionResponse),
    Tools(ToolCompletionResponse),
}

impl From<CompletionResponse> for HostCompletion {
    fn from(response: CompletionResponse) -> Self {
        Self::Text(response)
    }
}

impl From<ToolCompletionResponse> for HostCompletion {
    fn from(response: ToolCompletionResponse) -> Self {
        Self::Tools(response)
    }
}

/// The request as the agent sends it, under `request_id`.
pub fn request_payload(
    request_id: String,
    request: CompletionRequest,
) -> Result<LlmRequest, SandboxError> {
    let messages = request
        .messages
        .iter()
        .map(serde_json::to_value)
        .collect::<Result<_, _>>()
        .map_err(|error| SandboxError::IpcError {
            message: format!("a completion message could not be written: {error}"),
        })?;
    Ok(LlmRequest {
        request_id,
        messages,
        model: request.model,
        effort: request.effort,
        max_tokens: request.max_tokens,
        temperature: request.temperature,
        stop_sequences: request.stop_sequences,
        metadata: request.metadata,
        tool_definitions: request.tool_definitions,
    })
}

/// The request as the host's provider takes it, with its `request_id`.
pub fn completion_request(
    request: LlmRequest,
) -> Result<(String, CompletionRequest), SandboxError> {
    let messages = request
        .messages
        .into_iter()
        .map(serde_json::from_value::<ChatMessage>)
        .collect::<Result<_, _>>()
        .map_err(|error| SandboxError::IpcError {
            message: format!("a completion message does not read: {error}"),
        })?;
    Ok((
        request.request_id,
        CompletionRequest {
            messages,
            model: request.model,
            effort: request.effort,
            max_tokens: request.max_tokens,
            temperature: request.temperature,
            stop_sequences: request.stop_sequences,
            metadata: request.metadata,
            tool_definitions: request.tool_definitions,
        },
    ))
}

/// What the provider answered, as the host replies under `request_id`.
pub fn response_payload(request_id: String, completion: HostCompletion) -> LlmResponse {
    let usage = |reported: bool, input_tokens, output_tokens| {
        reported.then_some(TokenUsage {
            input_tokens,
            output_tokens,
        })
    };
    match completion {
        HostCompletion::Text(response) => LlmResponse {
            request_id,
            usage: usage(
                response.usage_reported,
                response.input_tokens,
                response.output_tokens,
            ),
            model: response.model,
            content: response.content,
            tool_calls: Vec::new(),
            finish_reason: response.finish_reason,
            provider_stop_reason: response.provider_stop_reason,
            cost: response.cost,
        },
        HostCompletion::Tools(response) => LlmResponse {
            request_id,
            usage: usage(
                response.usage_reported,
                response.input_tokens,
                response.output_tokens,
            ),
            model: response.model,
            content: response.content,
            tool_calls: response.tool_calls,
            finish_reason: response.finish_reason,
            provider_stop_reason: None,
            cost: response.cost,
        },
    }
}

/// The host's reply as a plain completion.
pub fn completion_response(response: LlmResponse) -> CompletionResponse {
    let usage = response.usage.clone();
    CompletionResponse {
        content: response.content,
        usage_reported: usage.is_some(),
        input_tokens: usage.as_ref().map_or(0, |usage| usage.input_tokens),
        output_tokens: usage.as_ref().map_or(0, |usage| usage.output_tokens),
        finish_reason: response.finish_reason,
        provider_stop_reason: response.provider_stop_reason,
        cost: response.cost,
        model: response.model,
    }
}

/// The host's reply as a completion that may carry tool calls.
pub fn tool_completion_response(response: LlmResponse) -> ToolCompletionResponse {
    let usage = response.usage.clone();
    ToolCompletionResponse {
        content: response.content,
        usage_reported: usage.is_some(),
        input_tokens: usage.as_ref().map_or(0, |usage| usage.input_tokens),
        output_tokens: usage.as_ref().map_or(0, |usage| usage.output_tokens),
        finish_reason: response.finish_reason,
        cost: response.cost,
        tool_calls: response.tool_calls,
        model: response.model,
    }
}
