//! Messages exchanged over the tool sandbox's host–child IPC connection.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Category of IPC error for diagnostics and recovery routing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCategory {
    /// Malformed message or unexpected sequence.
    Protocol,
    /// Operation exceeded its deadline.
    Timeout,
    /// A model request was refused.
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
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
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

    /// Recognised so the host can reject the request by ID while a tool runs.
    LlmRequest { request_id: String },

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
