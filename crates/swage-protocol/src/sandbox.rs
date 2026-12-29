//! Host–child messages and launch policy for the tool sandbox.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use crate::hosting::sandbox::SandboxPolicy;

/// Environment variable containing a JSON-encoded [`SandboxPolicy`].
pub const SANDBOX_CONFIG_ENV: &str = "SWAGE_SANDBOX_CONFIG_JSON";

/// Diagnostic category of a child error. Recovery depends on the request ID
/// and which exchange is running.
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
        /// What the programs this call starts have in their environment
        /// beside the sandbox's own.
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        environment: BTreeMap<String, String>,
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

    /// Host asks the child to stop an in-flight tool invocation.
    ///
    /// A tool attending Stop has a bounded time to return its result,
    /// which can include partial output. Otherwise the child drops the
    /// execution and returns a `ToolCallResult` with the error
    /// "tool call cancelled". Processes that left the
    /// execution's process group may survive. The child ignores a cancel
    /// for a call already answered. A host still waiting for the call
    /// takes its reply. A host that abandoned the call discards the reply.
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
    /// An error with the current call's request ID settles that call.
    /// The host discards errors for abandoned calls and rejects replies
    /// with an unrelated ID. An error without an ID reports a fault in
    /// the exchange. A tool that ran and failed returns `ToolCallResult` with
    /// an error. When its result exceeds the IPC frame limit, the child
    /// sends an error with the call's request ID instead. If the host
    /// sends an error frame, the child reports a
    /// protocol error and keeps any running call.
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
    /// Fields the `output` of a tool call's result can hold.
    tool_output: crate::text_cuts::TextAroundCuts,
    /// Value decoded from the launch environment.
    launch_policy: SandboxPolicy,
}
