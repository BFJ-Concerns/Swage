//! Tool system — re-exports from swage-tool and built-in tool implementations.
//!
//! The Tool trait and ToolRegistry are now defined in swage-tool. This module
//! re-exports them so the rest of the gateway can import from `crate::tool`
//! without updating every import site.

pub mod agent_definition;
pub mod browser;
pub mod docs_read;
mod exact_text_replacement;
pub mod file_edit;
pub mod file_list;
pub mod file_read;
pub mod file_search;
pub mod file_write;
pub mod hold;
pub mod knowledge;
pub mod material;
pub mod memory;
pub mod model_list;
pub mod model_provider;
pub mod nested_tool_runtime;
pub mod plugin_package;
pub mod plugin_settings;
pub mod python_execute;
pub(crate) mod result_images;
pub mod run_event;
pub mod schedule;
pub mod security_settings;
pub mod session_permission_preset;
pub mod session_variable;
pub mod shell;
pub mod surface;
pub mod task_definition;
pub mod tool_result_read;
pub mod topic;
pub mod url_fetch;
pub mod web_search;
pub mod workflow_list;
pub mod workflow_run;
pub mod workflow_run_account;
pub mod workflow_run_status;
pub mod workflow_save;
pub mod workspace;

// Re-export the canonical Tool trait, ToolRegistry, and ToolDispatcher from swage-tool.
// These replace the local definitions that previously lived in this file.
pub use swage_tool::dispatch::ToolDispatcher;
pub use swage_tool::registry::ToolRegistry;
pub use swage_tool::tool::Tool;

/// Apply the same built-in patterns when settling a result and verifying its
/// stored digest for replay.
pub(crate) fn redact_credential_patterns(text: &str) -> String {
    use std::sync::LazyLock;
    use swage_safety::LeakDetector;

    static DETECTOR: LazyLock<LeakDetector> = LazyLock::new(LeakDetector::default);
    DETECTOR.scan(text)
}

/// How a call spoke of one field of a stored thing: left it out, set it to
/// null, or gave a value. An update needs all three — an omitted field
/// keeps its stored value, a null clears an optional one. As a request
/// field it takes `#[serde(default)]`, which stands for the omission.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) enum Given<T> {
    #[default]
    Absent,
    Cleared,
    Value(T),
}

impl<T> Given<T> {
    pub(crate) fn into_option(self) -> Option<T> {
        match self {
            Given::Value(value) => Some(value),
            Given::Absent | Given::Cleared => None,
        }
    }
}

impl<'de, T: serde::Deserialize<'de>> serde::Deserialize<'de> for Given<T> {
    /// Serde calls this only for a field the call gave, so null is `Cleared`.
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(match Option::<T>::deserialize(deserializer)? {
            Some(value) => Given::Value(value),
            None => Given::Cleared,
        })
    }
}

/// Resolve the gateway-owned state required by host tools while preserving the
/// caller's tool name and user-facing failure wording.
pub(crate) fn require_gateway_state<'ctx>(
    context: &'ctx dyn swage_tool::context::ToolContext,
    tool: &str,
    message: impl Into<String>,
) -> Result<&'ctx crate::state::AppState, swage_core::ToolError> {
    use crate::tool_executor::GatewayToolContext;

    context
        .as_any()
        .downcast_ref::<GatewayToolContext>()
        .and_then(GatewayToolContext::app_state)
        .ok_or_else(|| swage_core::ToolError::ExecutionFailed {
            name: tool.to_owned(),
            message: message.into(),
        })
}

/// Resolve the host execution context for tools that need its storage or turn
/// metadata rather than the application state itself.
pub(crate) fn require_gateway_context<'ctx>(
    context: &'ctx dyn swage_tool::context::ToolContext,
    tool: &str,
    message: impl Into<String>,
) -> Result<&'ctx crate::tool_executor::GatewayToolContext, swage_core::ToolError> {
    context
        .as_any()
        .downcast_ref::<crate::tool_executor::GatewayToolContext>()
        .ok_or_else(|| swage_core::ToolError::ExecutionFailed {
            name: tool.to_owned(),
            message: message.into(),
        })
}

fn invalid_configuration_call(name: &str, message: String) -> swage_core::ToolError {
    swage_core::ToolError::InvalidParameters {
        name: name.into(),
        message,
    }
    .before_execution()
}

fn configuration_call_error(name: &str, error: crate::error::ApiError) -> swage_core::ToolError {
    use swage_protocol::client::error::ErrorCode;

    match error.code() {
        ErrorCode::ValidationError | ErrorCode::NotFound | ErrorCode::Conflict => {
            invalid_configuration_call(name, error.to_string())
        }
        _ => swage_core::ToolError::ExecutionFailed {
            name: name.into(),
            message: error.to_string(),
        },
    }
}
