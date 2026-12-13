//! Per-call time budgets and smaller inline pages.
use std::time::Duration;

use serde_json::{Value, json};
use swage_core::ToolError;

pub(super) use swage_sandbox::{DISCOVERY_TIMEOUT, tool_timeout as timeout};
pub(super) const WEB_TIMEOUT: Duration = Duration::from_secs(120);
use swage_sandbox::MAX_TOOL_TIMEOUT_SECS as MAX_SECONDS;

pub(super) fn timeout_schema(default: Option<Duration>) -> Value {
    let default = default.map_or_else(
        || "the configured Python limit".to_owned(),
        |limit| format!("{} seconds", limit.as_secs()),
    );
    json!({"type":"integer","minimum":1,"maximum":MAX_SECONDS,
        "description":format!("Time budget for this call in whole seconds, from 1 to {MAX_SECONDS}. Omit for {default}.")})
}

pub(super) fn page_schema() -> Value {
    json!({"type":"integer","minimum":1,
        "description":"Request a smaller page in UTF-8 bytes. Defaults to the configured limit and cannot raise it."})
}

pub(super) fn page_size(params: &Value, tool: &str, limit: usize) -> Result<usize, ToolError> {
    let Some(value) = params.get("max_output_bytes") else {
        return Ok(limit);
    };
    value
        .as_u64()
        .and_then(|n| usize::try_from(n).ok())
        .filter(|n| *n > 0)
        .map(|n| n.min(limit))
        .ok_or_else(|| ToolError::InvalidParameters {
            name: tool.into(),
            message: "max_output_bytes must be a positive integer".into(),
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn call_limits_preserve_defaults_and_only_lower_page_sizes() {
        assert_eq!(
            timeout(&json!({}), "test", DISCOVERY_TIMEOUT)
                .unwrap()
                .as_secs(),
            300
        );
        assert_eq!(
            timeout(&json!({"timeout_secs":3600}), "test", WEB_TIMEOUT)
                .unwrap()
                .as_secs(),
            3600
        );
        for invalid in [json!(0), json!(-1), json!(3601), json!(1.5)] {
            assert!(timeout(&json!({"timeout_secs":invalid}), "test", WEB_TIMEOUT).is_err());
        }
        assert_eq!(
            page_size(&json!({"max_output_bytes":999}), "test", 10).unwrap(),
            10
        );
        assert_eq!(
            page_size(&json!({"max_output_bytes":5}), "test", 10).unwrap(),
            5
        );
    }
}
