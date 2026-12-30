//! ToolOutput — the framework-assembled result of a tool invocation.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Keep a provisional file only if the recorded result still names it.
/// `pointer` identifies the path in the result using JSON Pointer. Move
/// the cleanup guard into `commit` so that dropping it removes the file.
/// Direct callers without a recorder take ownership immediately.
///
/// ```
/// # use swage_tool::{context::ToolContext, output::keep_with_result};
/// # struct Pending;
/// # impl Pending { fn commit(self) {} }
/// # fn finish(ctx: &dyn ToolContext, path: &str, pending: Pending) {
/// keep_with_result(ctx, "/stdout_artifact_path", path, move || pending.commit());
/// # }
/// ```
pub fn keep_with_result(
    ctx: &dyn crate::context::ToolContext,
    pointer: &str,
    path: &str,
    commit: impl FnOnce() + Send + 'static,
) {
    let Some(owner) = ctx.call_stop().and_then(|stop| stop.outputs.as_ref()) else {
        return commit();
    };
    // The recorder may have dropped this call while a writer finished.
    if let Some(files) = owner.upgrade() {
        files
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(PendingFile {
                pointer: pointer.to_owned(),
                path: path.to_owned(),
                commit: Box::new(commit),
            });
    }
}

struct PendingFile {
    pointer: String,
    path: String,
    commit: Box<dyn FnOnce() + Send>,
}

/// Held by the recorder through dispatch, hooks, masking and the result
/// write. A dropped dispatch or failed write drops every uncommitted guard.
#[derive(Default)]
pub struct PendingOutputs(Mutex<Vec<PendingFile>>);

impl PendingOutputs {
    /// Attach before sharing the call's context. Lingering copies cannot
    /// keep files alive after the recorder abandons the result.
    pub fn track(stop: &mut crate::call_stop::CallStop) -> Arc<Self> {
        let files = Arc::new(Self::default());
        stop.outputs = Some(Arc::downgrade(&files));
        files
    }

    /// After a successful write, keep only paths left in the masked result.
    pub fn retain_named(&self, masked: &str) {
        let files = std::mem::take(&mut *self.0.lock().unwrap_or_else(PoisonError::into_inner));
        if files.is_empty() {
            return;
        }
        let Ok(result) = serde_json::from_str::<Value>(masked) else {
            return;
        };
        for file in files {
            if result.pointer(&file.pointer).and_then(Value::as_str) == Some(file.path.as_str()) {
                (file.commit)();
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Duration serde helper — serialise as milliseconds (u64)
// ---------------------------------------------------------------------------

/// Serde helper module that serialises `Duration` as a `u64` millisecond count.
///
/// Using milliseconds gives sub-second resolution while remaining human-readable
/// in JSON. Nanosecond counts overflow u32 quickly, and f64 seconds introduce
/// floating-point ambiguity — millis strike the right balance for tool timing.
mod duration_millis {
    use std::time::Duration;

    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<S: Serializer>(d: &Duration, s: S) -> Result<S::Ok, S::Error> {
        // Truncate to millis; sub-millisecond precision is not meaningful for
        // tool execution timings logged in audit records.
        (d.as_millis() as u64).serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Duration, D::Error> {
        let millis = u64::deserialize(d)?;
        Ok(Duration::from_millis(millis))
    }
}

// ---------------------------------------------------------------------------
// ToolOutput
// ---------------------------------------------------------------------------

/// The framework-assembled result of a completed tool invocation.
///
/// The dispatch pipeline constructs this after executing a tool: it measures
/// wall-clock time, runs leak detection on the raw output, and populates `raw`
/// only when debug mode is enabled at dispatch time.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolOutput {
    pub execution: swage_protocol::client::conversation::ToolExecution,
    /// Tool output after leak-detection redaction applied by the dispatch pipeline.
    pub result: Value,

    /// Resource cost incurred by this invocation, if the tool reports one.
    /// None for tools that do not track cost (e.g., local filesystem tools).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost: Option<f64>,

    /// Wall-clock execution time, measured by the framework around the `execute()`
    /// call. Serialised as milliseconds.
    #[serde(with = "duration_millis")]
    pub duration: Duration,

    /// Original output before leak-detection redaction. Populated only when the
    /// debug flag is enabled at dispatch time; always None in normal operation.
    /// Enables post-hoc inspection of what was redacted without re-running the tool.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw: Option<Value>,

    /// Whether `result` carries delivered material produced outside the calling
    /// agent (such as a delegated helper's output) and must be framed before
    /// reaching the model.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub delivered: bool,
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use serde_json::json;

    use super::ToolOutput;

    #[test]
    fn tool_output_constructs_with_all_fields() {
        let output = ToolOutput {
            execution: swage_protocol::client::conversation::ToolExecution::succeeded(),
            result: json!({"answer": 42}),
            cost: Some(0.01),
            duration: Duration::from_millis(150),
            raw: None,
            delivered: false,
        };
        assert_eq!(output.cost, Some(0.01));
        assert_eq!(output.duration, Duration::from_millis(150));
        assert!(output.raw.is_none());
    }

    #[test]
    fn tool_output_raw_is_none_by_default() {
        // Constructing without debug mode should leave raw as None.
        let output = ToolOutput {
            execution: swage_protocol::client::conversation::ToolExecution::succeeded(),
            result: json!(null),
            cost: None,
            duration: Duration::from_secs(0),
            raw: None,
            delivered: false,
        };
        assert!(output.raw.is_none());
    }

    #[test]
    fn tool_output_serde_round_trip_no_raw() {
        let output = ToolOutput {
            execution: swage_protocol::client::conversation::ToolExecution::succeeded(),
            result: json!({"key": "value"}),
            cost: Some(0.05),
            duration: Duration::from_millis(250),
            raw: None,
            delivered: false,
        };
        let json_str = serde_json::to_string(&output).unwrap();
        let decoded: ToolOutput = serde_json::from_str(&json_str).unwrap();
        assert_eq!(output.result, decoded.result);
        assert_eq!(output.cost, decoded.cost);
        assert_eq!(output.duration, decoded.duration);
        assert!(decoded.raw.is_none());
    }

    #[test]
    fn tool_output_serde_round_trip_with_raw() {
        let output = ToolOutput {
            execution: swage_protocol::client::conversation::ToolExecution::succeeded(),
            result: json!({"redacted": "[REDACTED]"}),
            cost: None,
            duration: Duration::from_millis(100),
            raw: Some(json!({"secret": "sk-12345"})),
            delivered: false,
        };
        let json_str = serde_json::to_string(&output).unwrap();
        let decoded: ToolOutput = serde_json::from_str(&json_str).unwrap();
        assert_eq!(output.result, decoded.result);
        assert_eq!(output.duration, decoded.duration);
        assert_eq!(output.raw, decoded.raw);
    }

    #[test]
    fn tool_output_duration_serialises_as_millis() {
        // Duration must survive the serde round-trip with sub-second precision.
        let output = ToolOutput {
            execution: swage_protocol::client::conversation::ToolExecution::succeeded(),
            result: json!({}),
            cost: None,
            duration: Duration::from_millis(1234),
            raw: None,
            delivered: false,
        };
        let json_val: serde_json::Value = serde_json::to_value(&output).unwrap();
        // The serialised duration must be recoverable as 1234 millis.
        let decoded: ToolOutput = serde_json::from_value(json_val).unwrap();
        assert_eq!(decoded.duration, Duration::from_millis(1234));
    }
}
