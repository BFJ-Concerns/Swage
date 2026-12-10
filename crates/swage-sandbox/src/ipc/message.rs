//! Tool dispatch result and the protocol messages used by the transport.

use serde_json::Value;
pub use swage_protocol::sandbox::{ErrorCategory, IpcMessage};

/// Return value of `HostConnection::send_tool_call` and the corresponding
/// data the host receives from the child in a `ToolCallResult` message.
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

    use super::{ErrorCategory, IpcMessage};

    // --- ErrorCategory roundtrip ---

    #[test]
    fn error_category_roundtrip() {
        for (variant, expected_json) in [
            (ErrorCategory::Protocol, "\"protocol\""),
            (ErrorCategory::ToolExecution, "\"tool_execution\""),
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

    #[test]
    fn unsupported_message_kind_fails_to_decode() {
        let result = serde_json::from_value::<IpcMessage>(json!({
            "kind": "llm_request",
            "request_id": "llm-1"
        }));
        assert!(result.is_err());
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
            category: ErrorCategory::ToolExecution,
            description: "tool failed".into(),
        };
        let serialised = serde_json::to_value(&msg).unwrap();
        assert_eq!(serialised["kind"], "error_message");
        assert_eq!(serialised["category"], "tool_execution");
        assert_eq!(serialised["description"], "tool failed");

        let roundtripped: IpcMessage = serde_json::from_value(serialised).unwrap();
        match roundtripped {
            IpcMessage::ErrorMessage {
                request_id,
                description,
                ..
            } => {
                assert_eq!(request_id.unwrap(), "req-1");
                assert_eq!(description, "tool failed");
            }
            other => panic!("expected ErrorMessage, got {other:?}"),
        }
    }

    #[test]
    fn error_message_no_request_id() {
        // Errors that cannot be correlated with a request omit request_id.
        let msg = IpcMessage::ErrorMessage {
            request_id: None,
            category: ErrorCategory::Protocol,
            description: "unexpected message".into(),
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
