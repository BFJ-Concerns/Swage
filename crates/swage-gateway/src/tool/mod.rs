//! Tool system — re-exports from swage-tool and built-in tool implementations.
//!
//! The Tool trait and ToolRegistry are now defined in swage-tool. This module
//! re-exports them so the rest of the gateway can import from `crate::tool`
//! without updating every import site.

pub mod administrator;
pub mod agent_definition;
pub mod browser;
mod call_limits;
pub(crate) mod cut_edges;
pub mod delegate_control;
pub mod docs_read;
mod exact_text_replacement;
pub mod file_edit;
pub mod file_read;
pub mod file_write;
pub mod hold;
pub mod knowledge;
pub mod login;
pub(crate) mod lone_command;
pub mod looking_shell;
pub mod material;
pub mod memory;
pub mod model_list;
pub mod model_provider;
pub mod nested_tool_runtime;
mod output_window;
mod pdf;
mod picture;
pub mod plugin_package;
pub mod plugin_settings;
pub(crate) mod program_output;
pub mod python_execute;
pub mod reading_definitions;
mod record_read;
pub mod reference_read;
pub mod resource;
pub(crate) mod result_images;
pub mod run_event;
pub(crate) mod sandbox_refusal;
pub mod schedule;
pub mod security_settings;
pub mod session_effort;
pub mod session_variable;
pub mod shell;
pub mod skill_activate;
pub mod surface;
pub mod task_definition;
pub mod tool_result_read;
pub(crate) mod tools_question;
pub mod url_fetch;
pub mod web_search;
pub mod workflow_definitions;
pub mod workflow_list;
pub mod workflow_run;
pub mod workflow_run_account;
pub mod workflow_run_status;
pub mod workflow_save;
pub mod workflows;
pub mod workspace;

// Re-export the canonical Tool trait, ToolRegistry, and ToolDispatcher from swage-tool.
// These replace the local definitions that previously lived in this file.
pub use swage_tool::dispatch::ToolDispatcher;
pub use swage_tool::registry::ToolRegistry;
pub use swage_tool::tool::Tool;

/// A reply to Stop carries output but cannot confirm completion. A timeout
/// or a capture error can also yield partial output without a Stop.
fn program_outcome(
    result: &serde_json::Value,
) -> swage_protocol::client::conversation::ToolExecution {
    use swage_protocol::client::conversation::ToolExecution;
    if result["stopped"] == true {
        ToolExecution::cancelled(true)
    } else if result["success"] == false {
        ToolExecution::failed()
    } else {
        ToolExecution::succeeded()
    }
}

fn attend_program(
    ctx: &dyn swage_tool::context::ToolContext,
    name: &str,
) -> Result<Option<swage_tool::call_stop::AttendedStop>, swage_core::ToolError> {
    // Attended from before the command starts, so a stop raised while it
    // starts is answered; one raised already starts nothing.
    let mut attended = ctx.call_stop().map(|stop| stop.attend());
    if let Some(stop) = attended.as_mut()
        && futures::FutureExt::now_or_never(stop.raised()).is_some()
    {
        return Err(stop.cut_off(swage_tool::call_stop::CutOff::NotStarted, name));
    }

    Ok(attended)
}

/// The stretch a description says of a saved file, for an agent that has the
/// tool it names.
const FILE_READ_OPENS_IT: swage_tool::tool::AboutOtherTools = swage_tool::tool::AboutOtherTools {
    tools: &["file_read"],
    text: ", which `file_read` opens",
};

async fn program_stop(
    stop: &mut Option<swage_tool::call_stop::AttendedStop>,
) -> tokio::time::Instant {
    match stop {
        Some(stop) => stop.raised().await,
        None => std::future::pending().await,
    }
}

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
    configuration_failure(name, error.code(), error.to_string())
}

/// A configuration service's failure as its tool reports it. A request the
/// service refused changed nothing and is told as refused; any other
/// failure leaves open whether the change was made.
fn configuration_failure(
    name: &str,
    code: swage_protocol::client::error::ErrorCode,
    message: String,
) -> swage_core::ToolError {
    use swage_protocol::client::error::ErrorCode;

    match code {
        ErrorCode::ValidationError
        | ErrorCode::NotFound
        | ErrorCode::Conflict
        | ErrorCode::Forbidden
        | ErrorCode::MalformedBody => invalid_configuration_call(name, message),
        _ => swage_core::ToolError::ExecutionFailed {
            name: name.into(),
            message,
        },
    }
}

#[cfg(test)]
mod action_validation_tests {
    use serde_json::{Value, json};
    use swage_tool::validation::validate_tool_schema;

    use super::*;

    #[test]
    fn builtin_action_schemas_report_the_selected_branch_failure() {
        let browser_act = browser::browser_tools(None)
            .into_iter()
            .find(|tool| tool.name() == "browser_act")
            .expect("browser_act is registered");
        let cases: &[(&dyn Tool, Value, &str)] = &[
            (
                &plugin_package::PluginPackageTool,
                json!({"action": "install"}),
                "source_path",
            ),
            (
                &plugin_package::PluginPackageTool,
                json!({"action": "enable"}),
                "plugin",
            ),
            (
                &plugin_package::PluginPackageTool,
                json!({"action": "disable", "scope": "topic"}),
                "plugin",
            ),
            (
                &plugin_settings::PluginSettingsTool,
                json!({"action": "read"}),
                "plugin",
            ),
            (
                &plugin_settings::PluginSettingsTool,
                json!({"action": "read", "plugin": "demo"}),
                "section",
            ),
            (
                &plugin_settings::PluginSettingsTool,
                json!({"action": "save", "plugin": "demo", "section": "format"}),
                "revision",
            ),
            (
                &plugin_settings::PluginSettingsTool,
                json!({"action": "save", "plugin": "demo", "section": "format", "revision": 1}),
                "values",
            ),
            (
                &model_provider::ModelProviderTool,
                json!({"action": "update", "model": "demo"}),
                "provider",
            ),
            (
                &model_provider::ModelProviderTool,
                json!({"action": "update", "provider": "demo"}),
                "model",
            ),
            (browser_act.as_ref(), json!({"action": "click"}), "ref"),
            (
                browser_act.as_ref(),
                json!({"action": "type", "ref": "s1e1"}),
                "text",
            ),
            (
                browser_act.as_ref(),
                json!({"action": "select", "ref": "s1e1"}),
                "option",
            ),
        ];
        for (tool, args, field) in cases {
            let error = validate_tool_schema(tool.name(), &tool.parameters(), args)
                .expect_err("missing argument")
                .to_string();
            assert!(
                error.contains(&format!("\"{field}\" is a required property")),
                "{} {args}: {error}",
                tool.name()
            );
        }

        let tool = security_settings::SecuritySettingsTool;
        let schema = tool.parameters();
        let missing_scope = validate_tool_schema(tool.name(), &schema, &json!({"action": "save"}))
            .expect_err("save needs a scope")
            .to_string();
        assert!(
            missing_scope.contains("missing required field 'scope'"),
            "{missing_scope}"
        );
        let settings: [(&dyn Tool, Value, &[&str]); 3] = [
            (
                &tool,
                json!({"action": "save", "scope": "install"}),
                &["sandbox_enabled", "permission_preset"],
            ),
            (
                browser_act.as_ref(),
                json!({"action": "scroll"}),
                &["direction", "ref"],
            ),
            (
                &model_provider::ModelProviderTool,
                json!({"action": "update", "provider": "demo", "model": "demo"}),
                &["default_effort", "reasoning_replay"],
            ),
        ];
        for (tool, args, alternatives) in settings {
            let error = validate_tool_schema(tool.name(), &tool.parameters(), &args)
                .expect_err("the branch needs one of several arguments")
                .to_string();
            for field in alternatives {
                assert!(
                    error.contains(&format!("\"{field}\"")),
                    "{} {args}: {error}",
                    tool.name()
                );
            }
            assert!(error.contains(" or "), "{error}");
        }
        validate_tool_schema(
            tool.name(),
            &schema,
            &json!({"action": "save", "scope": "install", "sandbox_enabled": true}),
        )
        .expect("a single setting is enough");
    }
}
