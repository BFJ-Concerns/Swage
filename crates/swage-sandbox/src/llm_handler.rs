//! Host-side LLM request handler.
//!
//! Receives LLM completion requests from the sandboxed agent via IPC and
//! dispatches them through the host's provider chain. The handler reads the
//! sandbox surface's request as a swage-core `CompletionRequest` and writes
//! what the provider answered as the surface's reply (`crate::completion`).

use std::future::Future;
use std::pin::Pin;

use swage_core::{CompletionRequest, SandboxError};

use crate::completion::{HostCompletion, completion_request, response_payload};
use crate::ipc::message::{LlmRequest, LlmResponse};

// ---------------------------------------------------------------------------
// Type aliases
// ---------------------------------------------------------------------------

/// Boxed future returned by the completion function.
type CompleteFuture = Pin<Box<dyn Future<Output = Result<HostCompletion, SandboxError>> + Send>>;

/// Type-erased completion function stored on the handler.
type CompleteFn = Box<dyn Fn(CompletionRequest) -> CompleteFuture + Send + Sync>;

// ---------------------------------------------------------------------------
// HostLlmHandler
// ---------------------------------------------------------------------------

/// Host-side dispatcher for IPC LLM requests.
///
/// Reads each incoming `LlmRequest` as a `CompletionRequest`, calls the
/// provider function, and replies with the same `request_id`. The function
/// answers with a plain `CompletionResponse` or, where the request offered
/// tools, a `ToolCompletionResponse`; either reply carries the serving
/// model, usage (absent where unreported), finish and stop reasons and cost.
///
/// The constructor is generic over the provider function so callers can pass
/// closures directly — the concrete `HostLlmHandler` type is not generic,
/// making it easy to store inside sandbox implementations.
pub struct HostLlmHandler {
    complete_fn: CompleteFn,
}

impl HostLlmHandler {
    /// Create a handler wrapping the given async completion function.
    ///
    /// The function is called for every incoming LLM request. Provider errors
    /// are forwarded as `SandboxError::IpcError` to the calling sandbox.
    pub fn new<F, Fut, R>(complete_fn: F) -> Self
    where
        F: Fn(CompletionRequest) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<R, SandboxError>> + Send + 'static,
        R: Into<HostCompletion>,
    {
        Self {
            complete_fn: Box::new(move |req| {
                let response = complete_fn(req);
                Box::pin(async move { response.await.map(Into::into) })
            }),
        }
    }

    /// Dispatch an IPC `LlmRequest` to the provider and return its reply.
    pub async fn handle_request(&self, request: LlmRequest) -> Result<LlmResponse, SandboxError> {
        let (request_id, completion_req) = completion_request(request)?;
        let completion = (self.complete_fn)(completion_req).await?;
        Ok(response_payload(request_id, completion))
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use serde_json::json;
    use swage_core::{
        CompletionResponse, FinishReason, SandboxError, ToolCall, ToolCompletionResponse,
    };

    use super::HostLlmHandler;
    use crate::ipc::message::{LlmRequest, LlmResponse};

    fn minimal_request() -> LlmRequest {
        LlmRequest {
            request_id: "test-req".into(),
            messages: vec![],
            model: None,
            effort: None,
            max_tokens: Some(100),
            temperature: None,
            stop_sequences: None,
            metadata: None,
            tool_definitions: vec![],
        }
    }

    // --- handle_request: happy path ---

    #[tokio::test]
    async fn handle_request_dispatches_to_provider_and_returns_response() {
        let provider = |_req: swage_core::CompletionRequest| async {
            Ok::<_, SandboxError>(CompletionResponse {
                content: "42".into(),
                input_tokens: 8,
                output_tokens: 3,
                usage_reported: true,
                finish_reason: FinishReason::Stop,
                provider_stop_reason: None,
                cost: None,
                model: None,
            })
        };

        let handler = HostLlmHandler::new(provider);
        let response: LlmResponse = handler.handle_request(minimal_request()).await.unwrap();

        assert_eq!(response.request_id, "test-req");
        assert_eq!(response.content, "42");
        assert_eq!(response.usage.as_ref().unwrap().input_tokens, 8);
        assert_eq!(response.usage.as_ref().unwrap().output_tokens, 3);
        assert!(matches!(response.finish_reason, FinishReason::Stop));
    }

    // --- handle_request: token usage and finish_reason are preserved ---

    #[tokio::test]
    async fn handle_request_preserves_token_usage_and_finish_reason() {
        let provider = |_req: swage_core::CompletionRequest| async {
            Ok::<_, SandboxError>(CompletionResponse {
                content: "long answer".into(),
                input_tokens: 100,
                output_tokens: 50,
                usage_reported: true,
                finish_reason: FinishReason::Length,
                provider_stop_reason: None,
                cost: Some(0.002),
                model: None,
            })
        };

        let handler = HostLlmHandler::new(provider);
        let response = handler.handle_request(minimal_request()).await.unwrap();

        assert_eq!(response.usage.as_ref().unwrap().input_tokens, 100);
        assert_eq!(response.usage.as_ref().unwrap().output_tokens, 50);
        assert_eq!(response.cost, Some(0.002));
        assert!(matches!(response.finish_reason, FinishReason::Length));
    }

    // --- handle_request: unreported usage stays unreported ---

    #[tokio::test]
    async fn handle_request_keeps_unreported_usage_absent() {
        let provider = |_req: swage_core::CompletionRequest| async {
            Ok::<_, SandboxError>(CompletionResponse {
                content: "answer".into(),
                input_tokens: 0,
                output_tokens: 0,
                usage_reported: false,
                finish_reason: FinishReason::Stop,
                provider_stop_reason: None,
                cost: None,
                model: None,
            })
        };

        let handler = HostLlmHandler::new(provider);
        let response = handler.handle_request(minimal_request()).await.unwrap();

        assert_eq!(response.usage, None);
    }

    // --- handle_request: request_id is echoed in the response ---

    #[tokio::test]
    async fn handle_request_echoes_request_id() {
        let provider = |_req: swage_core::CompletionRequest| async {
            Ok::<_, SandboxError>(CompletionResponse {
                content: "hi".into(),
                input_tokens: 1,
                output_tokens: 1,
                usage_reported: true,
                finish_reason: FinishReason::Stop,
                provider_stop_reason: None,
                cost: None,
                model: None,
            })
        };

        let handler = HostLlmHandler::new(provider);
        let mut req = minimal_request();
        req.request_id = "correlation-id-xyz".into();

        let response = handler.handle_request(req).await.unwrap();
        assert_eq!(response.request_id, "correlation-id-xyz");
    }

    // --- handle_request: provider error is forwarded ---

    #[tokio::test]
    async fn handle_request_forwards_provider_errors() {
        let provider = |_req: swage_core::CompletionRequest| async {
            Err::<CompletionResponse, SandboxError>(SandboxError::IpcError {
                message: "provider unavailable".into(),
            })
        };

        let handler = HostLlmHandler::new(provider);
        let result = handler.handle_request(minimal_request()).await;

        assert!(result.is_err());
        match result.unwrap_err() {
            SandboxError::IpcError { message } => {
                assert!(
                    message.contains("provider unavailable"),
                    "error message should contain provider error, got: {message}"
                );
            }
            other => panic!("expected IpcError, got {other:?}"),
        }
    }

    // --- handle_request: messages and model are forwarded to provider ---

    #[tokio::test]
    async fn handle_request_forwards_messages_and_model_to_provider() {
        use swage_core::{ChatMessage, ContentPart, Role};

        let received =
            std::sync::Arc::new(std::sync::Mutex::new(None::<swage_core::CompletionRequest>));
        let received_clone = received.clone();

        let provider = move |req: swage_core::CompletionRequest| {
            *received_clone.lock().unwrap() = Some(req);
            async {
                Ok::<_, SandboxError>(CompletionResponse {
                    content: "ok".into(),
                    input_tokens: 1,
                    output_tokens: 1,
                    usage_reported: true,
                    finish_reason: FinishReason::Stop,
                    provider_stop_reason: None,
                    cost: None,
                    model: None,
                })
            }
        };

        let handler = HostLlmHandler::new(provider);
        let mut req = minimal_request();
        let message = ChatMessage::new_parts(
            Role::User,
            vec![ContentPart::Text {
                text: "hello".into(),
            }],
        );
        req.messages = vec![serde_json::to_value(&message).unwrap()];
        req.model = Some("claude-3".into());
        req.stop_sequences = Some(vec!["END".into()]);
        req.metadata = Some(json!({"user": "u-1"}));
        req.tool_definitions = vec![json!({"name": "read_file"})];

        handler.handle_request(req).await.unwrap();

        let captured = received.lock().unwrap();
        let captured = captured.as_ref().unwrap();
        assert_eq!(captured.messages.len(), 1);
        assert_eq!(captured.model.as_deref(), Some("claude-3"));
        assert_eq!(captured.max_tokens, Some(100));
        assert_eq!(captured.stop_sequences, Some(vec!["END".to_owned()]));
        assert_eq!(captured.metadata, Some(json!({"user": "u-1"})));
        assert_eq!(
            captured.tool_definitions,
            vec![json!({"name": "read_file"})]
        );
    }

    // --- handle_request: the serving model and tool calls reach the agent ---

    #[tokio::test]
    async fn handle_request_names_the_serving_model_and_carries_tool_calls() {
        let provider = |_req: swage_core::CompletionRequest| async {
            Ok::<_, SandboxError>(ToolCompletionResponse {
                content: String::new(),
                input_tokens: 5,
                output_tokens: 2,
                usage_reported: true,
                finish_reason: FinishReason::ToolUse,
                cost: None,
                tool_calls: vec![ToolCall {
                    call_id: "call-1".into(),
                    name: "read_file".into(),
                    arguments: json!({"path": "a.txt"}),
                }],
                model: Some("fallback-model".into()),
            })
        };

        let handler = HostLlmHandler::new(provider);
        let response = handler.handle_request(minimal_request()).await.unwrap();

        assert_eq!(response.model.as_deref(), Some("fallback-model"));
        assert_eq!(response.tool_calls.len(), 1);
        assert_eq!(response.tool_calls[0].name, "read_file");
        assert!(matches!(response.finish_reason, FinishReason::ToolUse));
    }

    // --- handle_request: a message that does not read is refused ---

    #[tokio::test]
    async fn handle_request_refuses_a_message_that_does_not_read() {
        let handler = HostLlmHandler::new(|_req: swage_core::CompletionRequest| async {
            Ok::<_, SandboxError>(CompletionResponse {
                content: String::new(),
                input_tokens: 0,
                output_tokens: 0,
                usage_reported: false,
                finish_reason: FinishReason::Stop,
                provider_stop_reason: None,
                cost: None,
                model: None,
            })
        });
        let mut req = minimal_request();
        req.messages = vec![json!({"not": "a message"})];

        assert!(matches!(
            handler.handle_request(req).await,
            Err(SandboxError::IpcError { .. })
        ));
    }
}
