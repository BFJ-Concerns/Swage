//! Wire-format message types for the IPC protocol.
//!
//! Every message carries a `kind` discriminator. Request-response pairs are
//! correlated by `request_id`. Lifecycle signals have no request ID.

use serde::{Deserialize, Serialize};
use serde_json::Value;
pub use swage_protocol::sandbox::{LlmRequest, LlmResponse};

// ---------------------------------------------------------------------------
// Supporting types
// ---------------------------------------------------------------------------

/// Category of IPC error for diagnostics and recovery routing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCategory {
    /// Malformed message or unexpected sequence.
    Protocol,
    /// Operation exceeded its deadline.
    Timeout,
    /// Upstream LLM provider returned an error.
    Provider,
    /// Tool execution failed in the agent process.
    ToolExecution,
    /// Transport-level failure (socket closed, broken pipe).
    Connection,
}

// ---------------------------------------------------------------------------
// Top-level message enum
// ---------------------------------------------------------------------------

/// All messages exchanged between the host and the sandboxed agent process.
///
/// Serialised as newline-delimited JSON with a `"kind"` discriminator field.
/// Request-response pairs share a `request_id` for correlation across async
/// boundaries. Lifecycle signals carry no `request_id`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum IpcMessage {
    // --- Tool dispatch (host → agent → host) --------------------------------
    /// Host dispatches a tool invocation to the agent.
    ToolCallRequest {
        request_id: String,
        tool_name: String,
        parameters: Value,
    },

    /// Agent returns the outcome of a tool invocation.
    ToolCallResult {
        request_id: String,
        output: Value,
        /// Wall-clock execution time in milliseconds.
        duration_ms: u64,
        /// Present when the tool execution itself failed.
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },

    /// Host abandons an in-flight tool invocation — its turn was cancelled.
    ///
    /// The agent drops the running execution, which stops any processes it
    /// started, and answers with a `ToolCallResult` carrying an error. A
    /// cancel naming a call that already finished is ignored.
    ToolCallCancel { request_id: String },

    // --- LLM proxying (agent → host → agent) --------------------------------
    /// Agent requests an LLM completion through the host (credentials stay
    /// in the host process; the agent never sees API keys). The payload is
    /// the sandbox surface's canonical request.
    LlmRequest(LlmRequest),

    /// Host returns the provider's completion to the agent, carrying the
    /// agent's `request_id`.
    LlmResponse(LlmResponse),

    // --- Lifecycle signals --------------------------------------------------
    /// Agent signals that it has initialised and is ready to receive requests.
    Ready,

    /// Host requests a graceful shutdown.
    Shutdown,

    /// Agent acknowledges the shutdown request before exiting.
    ShutdownAck,

    // --- Error reporting ----------------------------------------------------
    /// Either side reports a protocol or execution error.
    ///
    /// `request_id` is absent for connection-level errors that cannot be
    /// correlated with a specific in-flight request.
    ErrorMessage {
        #[serde(skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        category: ErrorCategory,
        description: String,
    },
}

// ---------------------------------------------------------------------------
// Protocol-level request/response structs
//
// These carry the data extracted from IpcMessage variants. Using dedicated
// structs (rather than matching on the enum everywhere) gives the host,
// agent, and LLM handler a stable, typed API independent of wire framing.
// ---------------------------------------------------------------------------

/// Return value of `HostConnection::send_tool_call` and the corresponding
/// data received by the agent on a `ToolCallResult` message.
#[derive(Debug, Clone)]
pub struct ToolCallResult {
    /// JSON value returned by the tool (null on error).
    pub output: Value,
    /// Wall-clock execution time in milliseconds.
    pub duration_ms: u64,
    /// Present when the tool execution itself failed.
    pub error: Option<String>,
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::{ErrorCategory, IpcMessage, LlmRequest, LlmResponse};

    // --- ErrorCategory roundtrip ---

    #[test]
    fn error_category_roundtrip() {
        for (variant, expected_json) in [
            (ErrorCategory::Protocol, "\"protocol\""),
            (ErrorCategory::Timeout, "\"timeout\""),
            (ErrorCategory::Provider, "\"provider\""),
            (ErrorCategory::ToolExecution, "\"tool_execution\""),
            (ErrorCategory::Connection, "\"connection\""),
        ] {
            let json = serde_json::to_string(&variant).unwrap();
            assert_eq!(json, expected_json);
            let decoded: ErrorCategory = serde_json::from_str(&json).unwrap();
            // Re-serialise to confirm symmetric roundtrip.
            assert_eq!(serde_json::to_string(&decoded).unwrap(), expected_json);
        }
    }

    // --- IpcMessage: "kind" discriminator in JSON ---

    #[test]
    fn ipc_message_kind_discriminator() {
        let msg = IpcMessage::Ready;
        let json: Value = serde_json::to_value(&msg).unwrap();
        assert_eq!(
            json["kind"], "ready",
            "lifecycle signals must carry 'kind' field"
        );
    }

    // --- ToolCallRequest roundtrip ---

    #[test]
    fn tool_call_request_roundtrip() {
        let msg = IpcMessage::ToolCallRequest {
            request_id: "req-1".into(),
            tool_name: "echo".into(),
            parameters: json!({"text": "hello"}),
        };
        let serialised = serde_json::to_value(&msg).unwrap();
        assert_eq!(serialised["kind"], "tool_call_request");
        assert_eq!(serialised["request_id"], "req-1");
        assert_eq!(serialised["tool_name"], "echo");
        assert_eq!(serialised["parameters"], json!({"text": "hello"}));

        let roundtripped: IpcMessage = serde_json::from_value(serialised).unwrap();
        match roundtripped {
            IpcMessage::ToolCallRequest {
                request_id,
                tool_name,
                parameters,
            } => {
                assert_eq!(request_id, "req-1");
                assert_eq!(tool_name, "echo");
                assert_eq!(parameters, json!({"text": "hello"}));
            }
            other => panic!("expected ToolCallRequest, got {other:?}"),
        }
    }

    // --- ToolCallCancel roundtrip ---

    #[test]
    fn tool_call_cancel_roundtrip() {
        let msg = IpcMessage::ToolCallCancel {
            request_id: "req-1".into(),
        };
        let serialised = serde_json::to_value(&msg).unwrap();
        assert_eq!(serialised["kind"], "tool_call_cancel");
        assert_eq!(serialised["request_id"], "req-1");

        match serde_json::from_value(serialised).unwrap() {
            IpcMessage::ToolCallCancel { request_id } => assert_eq!(request_id, "req-1"),
            other => panic!("expected ToolCallCancel, got {other:?}"),
        }
    }

    // --- ToolCallResult roundtrip (with and without error) ---

    #[test]
    fn tool_call_result_roundtrip_success() {
        let msg = IpcMessage::ToolCallResult {
            request_id: "req-1".into(),
            output: json!("hello"),
            duration_ms: 42,
            error: None,
        };
        let serialised = serde_json::to_value(&msg).unwrap();
        assert_eq!(serialised["kind"], "tool_call_result");
        assert_eq!(serialised["duration_ms"], 42);
        // skip_serializing_if means the field is absent when None.
        assert!(
            serialised.get("error").is_none(),
            "absent error should not appear in the wire format"
        );

        let roundtripped: IpcMessage = serde_json::from_value(serialised).unwrap();
        match roundtripped {
            IpcMessage::ToolCallResult { error, .. } => assert!(error.is_none()),
            other => panic!("expected ToolCallResult, got {other:?}"),
        }
    }

    #[test]
    fn tool_call_result_roundtrip_error() {
        let msg = IpcMessage::ToolCallResult {
            request_id: "req-2".into(),
            output: Value::Null,
            duration_ms: 5,
            error: Some("tool not found".into()),
        };
        let serialised = serde_json::to_value(&msg).unwrap();
        assert_eq!(serialised["error"], "tool not found");

        let roundtripped: IpcMessage = serde_json::from_value(serialised).unwrap();
        match roundtripped {
            IpcMessage::ToolCallResult { error, .. } => {
                assert_eq!(error.unwrap(), "tool not found");
            }
            other => panic!("expected ToolCallResult, got {other:?}"),
        }
    }

    // --- LlmRequest roundtrip ---

    #[test]
    fn llm_request_roundtrip() {
        let msg = IpcMessage::LlmRequest(LlmRequest {
            request_id: "llm-1".into(),
            messages: vec![json!({"role": "user"})],
            model: Some("claude-3".into()),
            effort: None,
            max_tokens: Some(512),
            temperature: Some(0.7),
            stop_sequences: Some(vec!["END".into()]),
            metadata: Some(json!({"user": "u-1"})),
            tool_definitions: vec![json!({"name": "read_file"})],
        });
        let serialised = serde_json::to_value(&msg).unwrap();
        assert_eq!(serialised["kind"], "llm_request");
        assert_eq!(serialised["model"], "claude-3");
        assert_eq!(serialised["stop_sequences"], json!(["END"]));

        let roundtripped: IpcMessage = serde_json::from_value(serialised).unwrap();
        match roundtripped {
            IpcMessage::LlmRequest(request) => {
                assert_eq!(request.request_id, "llm-1");
                assert_eq!(request.max_tokens, Some(512));
                assert_eq!(request.metadata, Some(json!({"user": "u-1"})));
                assert_eq!(request.tool_definitions, vec![json!({"name": "read_file"})]);
            }
            other => panic!("expected LlmRequest, got {other:?}"),
        }
    }

    // --- LlmResponse roundtrip ---

    #[test]
    fn llm_response_roundtrip() {
        let msg = IpcMessage::LlmResponse(LlmResponse {
            request_id: "llm-1".into(),
            model: Some("served-model".into()),
            content: "The answer is 42.".into(),
            tool_calls: vec![],
            finish_reason: swage_core::FinishReason::Stop,
            provider_stop_reason: None,
            usage: Some(swage_core::TokenUsage {
                input_tokens: 10,
                output_tokens: 5,
            }),
            cost: None,
        });
        let serialised = serde_json::to_value(&msg).unwrap();
        assert_eq!(serialised["kind"], "llm_response");
        assert_eq!(serialised["model"], "served-model");
        assert_eq!(serialised["usage"]["input_tokens"], 10);
        assert_eq!(serialised["finish_reason"], "stop");

        let roundtripped: IpcMessage = serde_json::from_value(serialised).unwrap();
        match roundtripped {
            IpcMessage::LlmResponse(response) => {
                assert_eq!(response.content, "The answer is 42.");
                assert_eq!(response.model.as_deref(), Some("served-model"));
                assert_eq!(response.usage.unwrap().output_tokens, 5);
            }
            other => panic!("expected LlmResponse, got {other:?}"),
        }
    }

    // --- Lifecycle signals roundtrip ---

    #[test]
    fn lifecycle_signals_roundtrip() {
        for msg in [
            IpcMessage::Ready,
            IpcMessage::Shutdown,
            IpcMessage::ShutdownAck,
        ] {
            let serialised = serde_json::to_value(&msg).unwrap();
            // Every lifecycle signal serialises to just {"kind": "..."} — no other fields.
            let obj = serialised.as_object().unwrap();
            assert_eq!(
                obj.len(),
                1,
                "lifecycle signals carry only 'kind', got: {obj:?}"
            );
            assert!(obj.contains_key("kind"));

            let roundtripped: IpcMessage = serde_json::from_value(serialised).unwrap();
            let re_serialised = serde_json::to_value(&roundtripped).unwrap();
            let kind = re_serialised["kind"].as_str().unwrap();
            assert!(["ready", "shutdown", "shutdown_ack"].contains(&kind));
        }
    }

    // --- ErrorMessage roundtrip ---

    #[test]
    fn error_message_roundtrip() {
        let msg = IpcMessage::ErrorMessage {
            request_id: Some("req-1".into()),
            category: ErrorCategory::Provider,
            description: "upstream timeout".into(),
        };
        let serialised = serde_json::to_value(&msg).unwrap();
        assert_eq!(serialised["kind"], "error_message");
        assert_eq!(serialised["category"], "provider");
        assert_eq!(serialised["description"], "upstream timeout");

        let roundtripped: IpcMessage = serde_json::from_value(serialised).unwrap();
        match roundtripped {
            IpcMessage::ErrorMessage {
                request_id,
                description,
                ..
            } => {
                assert_eq!(request_id.unwrap(), "req-1");
                assert_eq!(description, "upstream timeout");
            }
            other => panic!("expected ErrorMessage, got {other:?}"),
        }
    }

    #[test]
    fn error_message_no_request_id() {
        // Connection-level errors that cannot be correlated with a request omit request_id.
        let msg = IpcMessage::ErrorMessage {
            request_id: None,
            category: ErrorCategory::Connection,
            description: "socket closed".into(),
        };
        let serialised = serde_json::to_value(&msg).unwrap();
        // skip_serializing_if = None means the field is absent entirely.
        assert!(
            serialised.get("request_id").is_none(),
            "absent request_id should not appear in the wire format"
        );

        let roundtripped: IpcMessage = serde_json::from_value(serialised).unwrap();
        match roundtripped {
            IpcMessage::ErrorMessage { request_id, .. } => assert!(request_id.is_none()),
            other => panic!("expected ErrorMessage, got {other:?}"),
        }
    }
}
