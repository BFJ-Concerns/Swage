//! File read tool — reads file contents within the workspace.
//!
//! Validates the requested path against the workspace root before reading,
//! rejects binary files, and truncates output that exceeds the configured limit.

use super::call_limits;
use super::cut_edges::{AROUND, TextCut, note_cut};
use super::output_window::optional_offset_bytes;
use async_trait::async_trait;
use serde_json::{Value, json};
use swage_core::ToolError;
use swage_core::secret_masking::whole_characters;
use swage_protocol::client::question::LocationAccess;
use swage_tool::context::ToolContext;

use crate::tool::Tool;
use crate::tool::workspace::{
    binary_size_description, location_approval_error, read_text_sample, resolve_context_path,
};

// ---------------------------------------------------------------------------
// Implementation
// ---------------------------------------------------------------------------

pub struct FileReadTool {
    pub max_output_bytes: usize,
}

#[async_trait]
impl Tool for FileReadTool {
    fn continuation_fields(&self) -> &[&str] {
        &["follow_up"]
    }

    fn name(&self) -> &str {
        "file_read"
    }
    fn fixed_effect(&self) -> swage_tool::session_policy::CallEffect {
        swage_tool::session_policy::CallEffect::Observe
    }

    fn display_hints(&self) -> swage_tool::tool::ToolDisplayHints {
        swage_tool::tool::ToolDisplayHints {
            summary_param: Some("path"),
        }
    }

    fn description(&self) -> &str {
        "Read a text file as `output`. Use `start_line` and `line_count` for a passage around a \
         search hit. A result longer than the \
         installation's output limit comes back cut at that limit and marked `truncated`, \
         with the file's size in `total_bytes` and the place to carry on from in \
         `next_offset_bytes`; use `follow_up` to continue the same selection. A file that \
         does not exist fails saying so, and a binary file is refused, not shown. Reading \
         changes nothing."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "max_output_bytes": call_limits::page_schema(),
                "path": {
                    "type": "string",
                    "description": format!(
                        "The file to read: {} Where reading the file waits for the person's yes, the call itself asks them.",
                        super::workspace::FILE_PATH_FORMS,
                    )
                },
                "start_line": {
                    "type":"integer", "minimum":1,
                    "description":"First line to read, counting from 1. Omit to start at the beginning. Use either this or offset_bytes."
                },
                "line_count": {
                    "type":"integer", "minimum":1,
                    "description":"Maximum number of lines to read from the starting point, including a partial first line. Omit to read to the end."
                },
                "offset_bytes": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "Where in the file to start, counted in bytes: the `next_offset_bytes` of the result being continued. Omit to read from the beginning."
                },
                "justification": {
                    "type": "string",
                    "description": swage_agent::JUSTIFICATION_DESCRIPTION
                }
            },
            "required": ["path"], "additionalProperties": false
        })
    }

    fn requires_device_execution(&self) -> bool {
        true
    }

    fn validate_call(&self, params: &Value) -> Result<(), ToolError> {
        call_limits::page_size(params, self.name(), self.max_output_bytes)?;
        ReadSelection::parse(params).map(|_| ())
    }

    async fn execute(&self, params: Value, ctx: &dyn ToolContext) -> Result<Value, ToolError> {
        let path_str = params["path"]
            .as_str()
            .ok_or_else(|| ToolError::InvalidParameters {
                name: self.name().to_owned(),
                message: "Missing required argument: path".to_owned(),
            })?
            .to_string();
        let selection = ReadSelection::parse(&params)?;

        let resolved = resolve_context_path(ctx, &path_str).map_err(|_| {
            location_approval_error(self.name(), ctx, &path_str, LocationAccess::Read, false)
        })?;

        let max_bytes = call_limits::page_size(&params, self.name(), self.max_output_bytes)?;
        let requested_size = params.get("max_output_bytes").cloned();
        tokio::task::spawn_blocking(move || {
            let file = super::workspace::open_for_read(&resolved.path).map_err(|error| {
                ToolError::ExecutionFailed {
                    name: "file_read".into(),
                    message: match error.kind() {
                        std::io::ErrorKind::NotFound => format!("File not found: {path_str}"),
                        std::io::ErrorKind::PermissionDenied => {
                            format!("Permission denied: {path_str}")
                        }
                        _ => format!("Failed to read {path_str}: {error}"),
                    },
                }
                .after_execution()
            })?;
            let len = file
                .metadata()
                .map_err(|error| {
                    ToolError::ExecutionFailed {
                        name: "file_read".into(),
                        message: format!("Failed to inspect {path_str}: {error}"),
                    }
                    .after_execution()
                })?
                .len();
            // Window validation follows file inspection, so a bad offset
            // discovered here was rejected after the tool ran.
            let mut result = read_window(file, len, &path_str, selection, max_bytes)?;
            if let Some(size) = requested_size
                && let Some(follow) = result.get_mut("follow_up")
            {
                follow["arguments"]["max_output_bytes"] = size;
            }
            Ok(result)
        })
        .await
        .map_err(|error| ToolError::ExecutionFailed {
            name: self.name().into(),
            message: error.to_string(),
        })?
    }
}

#[derive(Default)]
struct ReadSelection {
    offset: usize,
    start_line: Option<usize>,
    line_count: Option<usize>,
}

impl ReadSelection {
    fn parse(params: &Value) -> Result<Self, ToolError> {
        let invalid = |message: String| ToolError::InvalidParameters {
            name: "file_read".into(),
            message,
        };
        let positive = |name: &str| {
            params
                .get(name)
                .map(|value| {
                    value
                        .as_u64()
                        .and_then(|n| usize::try_from(n).ok())
                        .filter(|&n| n > 0)
                        .ok_or_else(|| invalid(format!("{name} must be a positive integer")))
                })
                .transpose()
        };
        let start_line = positive("start_line")?;
        if start_line.is_some() && params.get("offset_bytes").is_some() {
            return Err(invalid("Choose either start_line or offset_bytes".into()));
        }
        Ok(Self {
            offset: optional_offset_bytes(params, "file_read")?,
            start_line,
            line_count: positive("line_count")?,
        })
    }
}

fn read_window(
    mut source: impl std::io::Read + std::io::Seek,
    total_bytes: u64,
    path: &str,
    selection: ReadSelection,
    max_bytes: usize,
) -> Result<Value, ToolError> {
    use std::io::{Read, SeekFrom};
    let failure = |message| {
        ToolError::ExecutionFailed {
            name: "file_read".into(),
            message,
        }
        .after_execution()
    };
    let invalid = || {
        ToolError::InvalidParameters {
            name: "file_read".into(),
            message: "offset_bytes must be within the file".into(),
        }
        .after_execution()
    };
    let sample = match read_text_sample(&mut source).map_err(|e| failure(e.to_string()))? {
        Some(sample) => sample,
        None => {
            return Err(ToolError::InvalidParameters {
                name: "file_read".into(),
                message: format!(
                    "File appears to be binary ({}). Cannot display binary content",
                    binary_size_description((total_bytes > 0).then_some(total_bytes))
                ),
            }
            .after_execution());
        }
    };
    let known_total = if total_bytes == 0 && !sample.is_empty() {
        None
    } else {
        Some(total_bytes)
    };
    let mut offset = selection.offset;
    if let Some(line) = selection.start_line.filter(|&line| line > 1) {
        use std::io::{BufRead, BufReader};
        source
            .seek(SeekFrom::Start(0))
            .map_err(|e| failure(e.to_string()))?;
        let mut reader = BufReader::new(&mut source);
        for _ in 1..line {
            let skipped = reader
                .skip_until(b'\n')
                .map_err(|e| failure(e.to_string()))?;
            if skipped == 0 {
                break;
            }
            offset += skipped;
        }
        if reader
            .fill_buf()
            .map_err(|e| failure(e.to_string()))?
            .is_empty()
        {
            return Err(ToolError::InvalidParameters {
                name: "file_read".into(),
                message: format!("start_line {line} is beyond the end of {path}"),
            }
            .after_execution());
        }
    }
    if known_total.is_some_and(|total| offset as u64 > total) {
        return Err(invalid());
    }
    let before = offset.min(AROUND);
    source
        .seek(SeekFrom::Start((offset - before) as u64))
        .map_err(|e| failure(e.to_string()))?;
    let mut around = Vec::with_capacity(before + max_bytes.min(8192));
    let wanted = window_size(max_bytes, before);
    source
        .take(wanted as u64)
        .read_to_end(&mut around)
        .map_err(|e| failure(e.to_string()))?;
    Ok(page(
        Window {
            bytes: &around,
            goes_on: around.len() == wanted,
            stdout: false,
        },
        path,
        offset,
        max_bytes,
        selection.line_count,
        known_total,
    ))
}

/// Always read past the first character, even on a one-byte budget.
pub(super) fn window_size(limit: usize, before: usize) -> usize {
    limit
        .saturating_add(3)
        .max(5)
        .saturating_add(before + AROUND)
}

pub(super) struct Window<'a> {
    pub bytes: &'a [u8],
    /// The window filled or the read ended before reaching EOF.
    pub goes_on: bool,
    pub stdout: bool,
}

/// Decode the same byte window whether a file handle or a confined
/// command read it. The bytes either side are for masking at both cuts.
pub(super) fn page(
    window: Window<'_>,
    path: &str,
    mut offset: usize,
    max_bytes: usize,
    line_count: Option<usize>,
    known_total: Option<u64>,
) -> Value {
    let before = offset.min(AROUND);
    let around = window.bytes;
    let mut begins = before.min(around.len());
    // A place inside a character is read from the start of it: neither half
    // is part of any text, and so of no stored value.
    let into = (1..=begins.min(3)).find(|back| {
        let ahead = &around[begins - back..];
        let first = ahead[..ahead.len().min(4)].utf8_chunks().next();
        first
            .and_then(|chunk| chunk.valid().chars().next())
            .is_some_and(|character| character.len_utf8() > *back)
    });
    if let Some(into) = into {
        begins -= into;
        offset -= into;
    }
    let (before, bytes) = around.split_at(begins);

    // Keep page offsets in source bytes even when decoding malformed text.
    let mut output = String::new();
    let mut consumed = 0;
    let mut remaining_lines = line_count;
    'window: for chunk in bytes.utf8_chunks() {
        let invalid = (!chunk.invalid().is_empty()).then_some(('\u{fffd}', chunk.invalid().len()));
        for (ch, source_width) in chunk
            .valid()
            .chars()
            .map(|ch| (ch, ch.len_utf8()))
            .chain(invalid)
        {
            // A non-empty window always advances by at least one character.
            if !output.is_empty() && output.len() + ch.len_utf8() > max_bytes {
                break 'window;
            }
            output.push(ch);
            consumed += source_width;
            if ch == '\n'
                && let Some(lines) = &mut remaining_lines
            {
                *lines -= 1;
                if *lines == 0 {
                    break 'window;
                }
            }
        }
    }
    let next = offset + consumed;
    let has_more =
        remaining_lines != Some(0) && (bytes.len() > consumed || (window.goes_on && consumed > 0));
    let mut result = json!({"output": output});
    let left = &bytes[consumed..];
    let after = whole_characters(&left[..left.len().min(AROUND)]);
    if !before.is_empty() || !left.is_empty() || window.goes_on {
        note_cut(
            &mut result,
            TextCut::Page {
                stdout_bytes: window.stdout.then_some(output.len()),
                replacement_widths: super::cut_edges::replacement_widths(&[
                    &bytes[..consumed],
                    after,
                ]),
                before: String::from_utf8_lossy(before).into_owned(),
                after: String::from_utf8_lossy(after).into_owned(),
                goes_on: window.goes_on || after.len() < left.len(),
            },
        );
    }
    if offset > 0 || has_more {
        result["offset_bytes"] = json!(offset);
        result["total_bytes"] = json!(known_total);
    }
    if has_more {
        result["truncated"] = json!(true);
        result["next_offset_bytes"] = json!(next);
        let mut arguments = json!({"path": path, "offset_bytes": next});
        if let Some(lines) = remaining_lines {
            arguments["line_count"] = json!(lines);
        }
        result["follow_up"] = json!({"tool": "file_read", "arguments": arguments});
    }
    result
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use swage_tool::context::MockToolContext;
    use tempfile::TempDir;

    fn tool(dir: &TempDir) -> FileReadTool {
        let _ = dir;
        FileReadTool {
            max_output_bytes: 1_000_000,
        }
    }

    fn tool_with_limit(dir: &TempDir, limit: usize) -> FileReadTool {
        let _ = dir;
        FileReadTool {
            max_output_bytes: limit,
        }
    }

    fn ctx(dir: &TempDir) -> MockToolContext {
        let mut ctx = MockToolContext::new("agent-test", "sess-test");
        ctx.working_directory = dir.path().to_path_buf();
        ctx
    }

    #[tokio::test]
    async fn line_selection_validates_before_io_and_reports_missing_lines_after_reading() {
        let dir = TempDir::new().unwrap();
        let tool = tool_with_limit(&dir, 1);
        for args in [
            json!({"start_line":0}),
            json!({"line_count":0}),
            json!({"start_line":1,"offset_bytes":0}),
        ] {
            assert!(tool.validate_call(&args).is_err());
        }
        std::fs::write(dir.path().join("notes"), "").unwrap();
        let empty = tool
            .execute(
                json!({"path":"notes","start_line":1,"line_count":1}),
                &ctx(&dir),
            )
            .await
            .unwrap();
        assert_eq!(empty, json!({"output":""}));
        assert!(
            tool.execute(json!({"path":"notes","start_line":2}), &ctx(&dir))
                .await
                .is_err()
        );
        std::fs::write(dir.path().join("notes"), "😀a\n").unwrap();
        let first = tool
            .execute(json!({"path":"notes","start_line":1}), &ctx(&dir))
            .await
            .unwrap();
        assert_eq!(first["next_offset_bytes"], 4);
        let err = tool
            .execute(json!({"path":"notes","start_line":2}), &ctx(&dir))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("beyond the end"));
    }

    #[tokio::test]
    async fn reads_text_file() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("hello.txt"), b"Hello, world!").unwrap();
        let val = tool(&dir)
            .execute(json!({ "path": "hello.txt" }), &ctx(&dir))
            .await
            .unwrap();
        assert_eq!(val["output"], "Hello, world!");
        assert!(
            val.get("total_bytes").is_none(),
            "small first-surface reads should keep their old shape: {val:?}"
        );
        assert!(
            val.get("follow_up").is_none(),
            "small first-surface reads should not invent follow-up metadata: {val:?}"
        );
    }

    #[tokio::test]
    async fn reads_mostly_ascii_text_with_legacy_encoding() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("note.txt"), b"Meet at the caf\xe9.\n").unwrap();
        let result = tool(&dir)
            .execute(json!({ "path": "note.txt" }), &ctx(&dir))
            .await
            .unwrap();
        assert_eq!(result["output"], "Meet at the caf\u{fffd}.\n");
    }

    #[tokio::test]
    async fn rejects_path_outside_workspace() {
        let dir = TempDir::new().unwrap();
        let err = tool(&dir)
            .execute(json!({ "path": "../../../etc/passwd" }), &ctx(&dir))
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                ToolError::RequiresLocationApproval { ref request } if request.access == LocationAccess::Read
            ),
            "got: {err}"
        );
    }

    #[tokio::test]
    async fn returns_error_for_missing_file() {
        let dir = TempDir::new().unwrap();
        let err = tool(&dir)
            .execute(json!({ "path": "nonexistent.txt" }), &ctx(&dir))
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("not found") || err.to_string().contains("No such"),
            "got: {err}"
        );
        assert_eq!(
            err.execution_uncertain().execution(),
            swage_protocol::client::conversation::ToolExecution::failed()
        );
    }

    #[tokio::test]
    async fn detects_binary_file() {
        use swage_protocol::client::conversation::{ToolExecution, ToolOutcome};

        let dir = TempDir::new().unwrap();
        // Write a file with null bytes — reliably detected as binary.
        std::fs::write(dir.path().join("data.bin"), b"\x00\x01\x02\x03").unwrap();
        let err = tool(&dir)
            .execute(json!({ "path": "data.bin" }), &ctx(&dir))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("binary"), "got: {err}");
        let err = err.execution_uncertain();
        assert_eq!(
            err.execution(),
            ToolExecution {
                outcome: ToolOutcome::Rejected,
                ..ToolExecution::failed()
            }
        );
        let rendered = swage_agent::agent::format_tool_error_for_model(&err);
        assert!(rendered.contains("operation ran before its result was rejected"));
        assert!(
            rendered.contains("Cannot display binary content.")
                && !rendered.contains("Cannot display binary content.."),
            "got: {rendered}"
        );
    }

    #[tokio::test]
    async fn truncates_large_file() {
        let dir = TempDir::new().unwrap();
        let content = "abcdefghij".repeat(10); // 100 bytes
        std::fs::write(dir.path().join("big.txt"), content.as_bytes()).unwrap();
        let val = tool_with_limit(&dir, 20)
            .execute(json!({ "path": "big.txt" }), &ctx(&dir))
            .await
            .unwrap();
        assert!(val["output"].as_str().unwrap().len() <= 20);
        assert_eq!(val["truncated"], json!(true));
        assert_eq!(val["total_bytes"], json!(100));
    }

    #[tokio::test]
    async fn truncated_file_read_returns_follow_up_offset() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("big.txt"), b"abcdefghij").unwrap();

        let val = tool_with_limit(&dir, 4)
            .execute(json!({ "path": "big.txt" }), &ctx(&dir))
            .await
            .unwrap();

        assert_eq!(val["output"], json!("abcd"));
        assert_eq!(val["truncated"], json!(true));
        assert_eq!(val["total_bytes"], json!(10));
        assert_eq!(val["offset_bytes"], json!(0));
        assert_eq!(val["next_offset_bytes"], json!(4));
        assert_eq!(val["follow_up"]["tool"], json!("file_read"));
        assert_eq!(val["follow_up"]["arguments"]["path"], json!("big.txt"));
        assert_eq!(val["follow_up"]["arguments"]["offset_bytes"], json!(4));
    }

    #[tokio::test]
    async fn offset_reads_continue_from_prior_truncation() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("big.txt"), b"abcdefghij").unwrap();

        let val = tool_with_limit(&dir, 4)
            .execute(json!({ "path": "big.txt", "offset_bytes": 4 }), &ctx(&dir))
            .await
            .unwrap();

        assert_eq!(val["output"], json!("efgh"));
        assert_eq!(val["truncated"], json!(true));
        assert_eq!(val["total_bytes"], json!(10));
        assert_eq!(val["offset_bytes"], json!(4));
        assert_eq!(val["next_offset_bytes"], json!(8));
    }

    #[tokio::test]
    async fn returns_error_for_missing_path_argument() {
        let dir = TempDir::new().unwrap();
        let err = tool(&dir).execute(json!({}), &ctx(&dir)).await.unwrap_err();
        assert!(matches!(err, ToolError::InvalidParameters { .. }));
    }
    #[tokio::test]
    async fn dispatch_records_rejection_after_reading_the_file() {
        use swage_protocol::client::conversation::{
            ToolCompletion, ToolExecutionStage, ToolOutcome,
        };
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("text.txt"), "settlement text").unwrap();
        let dispatcher = crate::tool::ToolDispatcher::allow_all(vec![
            std::sync::Arc::new(tool(&dir)) as std::sync::Arc<dyn Tool>,
        ]);
        for approved in [false, true] {
            let params = json!({"path":"text.txt", "offset_bytes":100});
            let error = if approved {
                dispatcher
                    .dispatch_approved("file_read", params, &ctx(&dir), "agent")
                    .await
            } else {
                dispatcher
                    .dispatch("file_read", params, &ctx(&dir), "agent")
                    .await
            }
            .unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("offset_bytes must be within the file"),
                "expected a post-read offset rejection: {error}"
            );
            let execution = error.execution();
            assert_eq!(execution.outcome, ToolOutcome::Rejected);
            assert_eq!(execution.stage, ToolExecutionStage::Finished);
            assert_eq!(execution.completion, ToolCompletion::Confirmed);
            let rendered = swage_agent::agent::format_tool_error_for_model(&error);
            assert!(rendered.contains("offset_bytes must be within the file"));
            assert!(rendered.contains("Correct the arguments and retry"));
            assert!(
                rendered.contains("operation ran before its result was rejected"),
                "post-read rejection must disclose execution: {rendered}"
            );
        }
    }
}

#[cfg(test)]
mod regression_tests {
    use super::*;
    use std::io::{Read, Seek, SeekFrom};
    struct Guarded {
        inner: std::io::Cursor<Vec<u8>>,
        consumed: usize,
        allowance: usize,
    }
    impl Read for Guarded {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            assert!(
                self.consumed < self.allowance,
                "read exceeded bounded sample and window"
            );
            let n = self.inner.read(buf)?;
            self.consumed += n;
            Ok(n)
        }
    }
    impl Seek for Guarded {
        fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
            self.inner.seek(pos)
        }
    }
    #[test]
    fn regression_read_retains_only_requested_window() {
        let source = Guarded {
            inner: std::io::Cursor::new(vec![b'x'; 1_000_000]),
            consumed: 0,
            allowance: 8192 + 20 + 2 * AROUND,
        };
        let result = read_window(
            source,
            1_000_000,
            "notes",
            ReadSelection {
                offset: 900_000,
                ..Default::default()
            },
            16,
        )
        .unwrap();
        assert_eq!(result["output"], "x".repeat(16));
        assert_eq!(result["next_offset_bytes"], 900_016);
        assert_eq!(result["total_bytes"], 1_000_000);
    }
    /// The rest of what was read does not travel with a short selection.
    #[test]
    fn a_line_of_a_large_file_makes_a_small_result() {
        let mut file = b"first\n".to_vec();
        file.resize(1_000_000, b'x');
        let result = read_window(
            std::io::Cursor::new(file),
            1_000_000,
            "notes",
            ReadSelection {
                line_count: Some(1),
                ..Default::default()
            },
            500_000,
        )
        .unwrap();
        assert_eq!(result["output"], "first\n");
        assert!(result.to_string().len() < 3 * AROUND);
    }
    #[test]
    fn regression_binary_never_reads_past_sample() {
        let source = Guarded {
            inner: std::io::Cursor::new(vec![0; 20_000]),
            consumed: 0,
            allowance: 8192,
        };
        let error =
            read_window(source, 20_000, "binary", ReadSelection::default(), 16).unwrap_err();
        assert!(error.to_string().contains("20000 bytes"), "{error}");
    }
    #[tokio::test(flavor = "multi_thread")]
    async fn regression_existing_binary_lengths_reach_both_tools() {
        use crate::tool::{file_edit::FileEditTool, workspace::writable_test_context};
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("binary"), vec![0; 20_000]).unwrap();
        let ctx = writable_test_context(dir.path(), vec![]);
        let read = FileReadTool {
            max_output_bytes: 16,
        }
        .execute(json!({"path":"binary"}), &ctx)
        .await
        .unwrap_err();
        let edit = FileEditTool.execute(json!({"changes":[{"path":"binary","edits":[{"type":"replace","old_text":"x","new_text":"y"}]}]}), &ctx).await.unwrap_err();
        assert!(read.to_string().contains("20000 bytes"), "{read}");
        assert!(edit.to_string().contains("20000 bytes"), "{edit}");
    }
    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread")]
    async fn regression_virtual_binary_reports_unknown_length() {
        let ctx = crate::tool::workspace::writable_test_context(
            std::path::Path::new("/proc/self"),
            vec![],
        );
        let read = FileReadTool {
            max_output_bytes: 16,
        }
        .execute(json!({"path":"auxv"}), &ctx)
        .await
        .unwrap_err();
        let edit = crate::tool::file_edit::FileEditTool.execute(json!({"changes":[{"path":"auxv","edits":[{"type":"replace","old_text":"x","new_text":"y"}]}]}), &ctx).await.unwrap_err();
        assert!(read.to_string().contains("unknown byte length"), "{read}");
        assert!(edit.to_string().contains("unknown byte length"), "{edit}");
    }
    #[tokio::test]
    async fn regression_read_utf8_offsets_and_window_boundaries() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("notes"), "aébcdef").unwrap();
        let mut ctx = swage_tool::context::MockToolContext::new("agent", "session");
        ctx.working_directory = dir.path().into();
        let tool = FileReadTool {
            max_output_bytes: 2,
        };
        let result = tool.execute(json!({"path":"notes"}), &ctx).await.unwrap();
        assert_eq!(result["output"], "a");
        assert_eq!(result["next_offset_bytes"], 1);
        let result = tool
            .execute(json!({"path":"notes", "offset_bytes":1}), &ctx)
            .await
            .unwrap();
        assert_eq!(result["output"], "é");
        let result = tool
            .execute(json!({"path":"notes", "offset_bytes":2}), &ctx)
            .await
            .unwrap();
        assert_eq!(result["output"], "é");
        assert_eq!(result["next_offset_bytes"], 3);
    }
}

#[cfg(all(test, target_os = "linux"))]
mod virtual_text_regression {
    use super::*;
    #[tokio::test]
    async fn regression_virtual_text_read_keeps_its_continuation() {
        let root = std::path::Path::new("/proc/sys/kernel");
        let expected = std::fs::read_to_string(root.join("ostype")).unwrap();
        let mut ctx = swage_tool::context::MockToolContext::new("agent", "session");
        ctx.working_directory = root.into();
        let tool = FileReadTool {
            max_output_bytes: 2,
        };
        let first = tool.execute(json!({"path":"ostype"}), &ctx).await.unwrap();
        assert_eq!(
            first["truncated"], true,
            "zero metadata length hid the continuation: {first}"
        );
        let mut text = first["output"].as_str().unwrap().to_string();
        let mut result = first;
        while let Some(arguments) = result
            .get("follow_up")
            .map(|value| value["arguments"].clone())
        {
            result = tool.execute(arguments, &ctx).await.unwrap();
            assert!(
                !result["output"].as_str().unwrap().is_empty(),
                "continuation did not advance: {result}"
            );
            text.push_str(result["output"].as_str().unwrap());
        }
        assert_eq!(text, expected);
    }
}
