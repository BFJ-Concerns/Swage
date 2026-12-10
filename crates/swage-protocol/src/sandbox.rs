//! Host–child messages and launch policy for the tool sandbox.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use crate::hosting::sandbox::SandboxPolicy;

/// Environment variable containing a JSON-encoded [`SandboxPolicy`].
pub const SANDBOX_CONFIG_ENV: &str = "SWAGE_SANDBOX_CONFIG_JSON";

/// Diagnostic category of a child error. The host reports its description
/// without choosing a recovery action based on the category.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCategory {
    /// Malformed message or unexpected sequence.
    Protocol,
    /// The child could not dispatch the requested tool.
    ToolExecution,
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
        /// Present when execution failed or the call was cancelled.
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },

    /// Host stops waiting for an in-flight tool invocation.
    ///
    /// The agent drops the running execution, which stops any processes it
    /// started, and answers with a `ToolCallResult` carrying an error. A
    /// cancel naming a call that already finished is ignored.
    ToolCallCancel { request_id: String },

    // --- Lifecycle signals --------------------------------------------------
    /// Agent signals that it has initialised and is ready to receive requests.
    Ready,

    /// Host requests a graceful shutdown.
    Shutdown,

    /// Agent acknowledges the shutdown request before exiting.
    ShutdownAck,

    // --- Error reporting ----------------------------------------------------
    /// Child reports a protocol or dispatch error to the host.
    ///
    /// `request_id` identifies the call when the error answers one.
    /// The child reports a protocol error if the host sends this frame,
    /// and any running call continues.
    ErrorMessage {
        #[serde(skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        category: ErrorCategory,
        description: String,
    },
}

/// The sandbox boundary uses JSON messages on the IPC socket and a separate
/// JSON policy value in `SWAGE_SANDBOX_CONFIG_JSON`.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct SandboxSurface {
    /// One message on the NDJSON socket.
    ipc_message: IpcMessage,
    /// Value decoded from the launch environment.
    launch_policy: SandboxPolicy,
}
