//! UTF-8 byte windows for streamed tool output and continuation calls.
use serde_json::{Value, json};
use swage_core::ToolError;
use swage_tool::context::ToolContext;
use tokio::io::AsyncWriteExt;

use super::cut_edges::{AROUND, TextCut, note_cut};
use super::workspace::{create_pending_tool_output_artifact, tool_output_artifact_path};

pub(super) fn optional_offset_bytes(params: &Value, tool_name: &str) -> Result<usize, ToolError> {
    match params.get("offset_bytes") {
        Some(Value::Number(number)) => {
            let offset = number
                .as_u64()
                .ok_or_else(|| ToolError::InvalidParameters {
                    name: tool_name.to_owned(),
                    message: "offset_bytes must be a non-negative integer".to_owned(),
                })?;
            usize::try_from(offset).map_err(|_| ToolError::InvalidParameters {
                name: tool_name.to_owned(),
                message: "offset_bytes is too large for this platform".to_owned(),
            })
        }
        Some(Value::Null) | None => Ok(0),
        Some(_) => Err(ToolError::InvalidParameters {
            name: tool_name.to_owned(),
            message: "offset_bytes must be a non-negative integer".to_owned(),
        }),
    }
}

/// A bounded slice of the result stream, with counts independent of retention.
pub(super) struct OutputWindow {
    pub(super) output: String,
    pub(super) total_bytes: usize,
    pub(super) offset: usize,
    pub(super) limit: usize,
    pub(super) boundary: bool,
    /// Whether the text itself was broken off where it ends here.
    pub(super) broken_off: bool,
    /// What stands in the stream just before and just behind the slice
    /// ([`AROUND`] at most of each).
    before: String,
    after: String,
}

impl OutputWindow {
    pub(super) fn new(offset: usize, limit: usize) -> Self {
        Self {
            output: String::new(),
            total_bytes: 0,
            offset,
            limit,
            boundary: offset == 0,
            broken_off: false,
            before: String::new(),
            after: String::new(),
        }
    }

    fn push_after(&mut self, text: &str) {
        let room = AROUND.saturating_sub(self.after.len());
        self.after.push_str(&text[..text.floor_char_boundary(room)]);
    }

    pub(super) fn push(&mut self, text: &str) {
        let before = self.total_bytes;
        self.total_bytes += text.len();
        let start = self.offset.saturating_sub(before);
        if before <= self.offset && text.is_char_boundary(start) {
            self.boundary = true;
        }
        let end = self
            .offset
            .saturating_add(self.limit)
            .saturating_sub(before);
        if start > 0 {
            let to = text.floor_char_boundary(start);
            let near = text.ceil_char_boundary(start.saturating_sub(AROUND).min(to));
            self.before.push_str(&text[near..to]);
        }
        if start >= text.len() || end <= start || !self.boundary {
            if start == 0 {
                self.push_after(text);
            }
            return;
        }
        let mut end = text.floor_char_boundary(end);
        if end == start && before + start == self.offset {
            end = text.ceil_char_boundary(start + 1);
        }
        self.output.push_str(&text[start..end]);
        self.push_after(&text[end..]);
    }

    pub(super) fn result(
        self,
        tool: &str,
        mut args: Value,
        empty: String,
    ) -> Result<Value, ToolError> {
        if self.limit == 0 {
            return Err(ToolError::InvalidParameters {
                name: tool.into(),
                message: "max_output_bytes must be positive".into(),
            });
        }
        if !self.boundary || self.offset > self.total_bytes {
            return Err(ToolError::InvalidParameters {
                name: tool.into(),
                message: "offset_bytes must be a valid UTF-8 byte boundary within the result"
                    .into(),
            }
            .after_execution());
        }
        if self.total_bytes == 0 {
            return Ok(json!({"output":empty}));
        }
        let next = self.offset + self.output.len();
        let mut result = json!({"output": self.output});
        if !self.before.is_empty() || !self.after.is_empty() || self.broken_off {
            let goes_on = self.broken_off || self.after.len() + 3 >= AROUND;
            note_cut(
                &mut result,
                TextCut::Page {
                    stdout_bytes: None,
                    before: self.before,
                    after: self.after,
                    goes_on,
                    replacement_widths: Vec::new(),
                },
            );
        }
        if self.offset > 0 || next < self.total_bytes {
            result["offset_bytes"] = json!(self.offset);
            result["total_bytes"] = json!(self.total_bytes);
        }
        if self.broken_off {
            result["truncated"] = json!(true);
        }
        if next < self.total_bytes {
            args.as_object_mut()
                .expect("tool arguments")
                .remove("justification");
            args["offset_bytes"] = json!(next);
            result["truncated"] = json!(true);
            result["next_offset_bytes"] = json!(next);
            result["follow_up"] = json!({"tool": tool, "arguments": args});
        }
        Ok(result)
    }
}

/// Where a result says its whole text was saved.
pub(super) const TEXT_ARTIFACT_FIELD: &str = "text_artifact_path";

/// The window of `text` a call of `tool` with `params` asked for. Where it
/// does not reach the end, the whole of `text` is saved beside the call's
/// other output as `filename`, and `file_read` goes on in that: asking for the
/// text again could bring another. Where it cannot be saved it is asked for
/// again all the same.
pub(super) async fn page_of_saved(
    ctx: &dyn ToolContext,
    tool: &str,
    params: &Value,
    window: OutputWindow,
    text: &str,
    filename: &str,
    empty: String,
) -> Result<Value, ToolError> {
    let mut result = window.result(tool, params.clone(), empty)?;
    // `file_read` takes a text that holds a NUL for a binary file.
    if result.get("follow_up").is_none() || text.contains('\0') {
        return Ok(result);
    }
    let artifact = tool_output_artifact_path(ctx, filename);
    let saved = async {
        let (mut file, pending) =
            create_pending_tool_output_artifact(ctx, &artifact.absolute).await?;
        file.write_all(text.as_bytes()).await?;
        file.flush().await?;
        Ok::<_, std::io::Error>(pending)
    };
    match saved.await {
        Ok(pending) => {
            result[TEXT_ARTIFACT_FIELD] = json!(artifact.reported);
            go_on_in_file(&mut result, &artifact.reported, params);
            swage_tool::output::keep_with_result(
                ctx,
                &format!("/{TEXT_ARTIFACT_FIELD}"),
                &artifact.reported,
                move || pending.commit(),
            );
        }
        Err(error) => {
            tracing::warn!(%error, tool, "a cut answer could not be saved whole");
        }
    }
    Ok(result)
}

/// Have a cut `result` of a call with `params` go on in the file at `path`,
/// which holds its text from the first byte.
pub(super) fn go_on_in_file(result: &mut Value, path: &str, params: &Value) {
    let mut arguments = json!({"path": path, "offset_bytes": result["next_offset_bytes"]});
    if let Some(size) = params.get("max_output_bytes") {
        arguments["max_output_bytes"] = size.clone();
    }
    result["follow_up"] = json!({"tool": "file_read", "arguments": arguments});
}

/// `params` with the place `next` goes on from, for a tool that makes its
/// request again. `places` are the arguments that name a place in what it
/// fetched.
pub(super) fn from_place(params: &Value, next: &Value, places: &[&str]) -> Option<Value> {
    let mut again = params.clone();
    let arguments = again.as_object_mut()?;
    for &place in places {
        arguments.remove(place);
        if let Some(value) = next["arguments"].get(place) {
            arguments.insert(place.into(), value.clone());
        }
    }
    Some(again)
}

/// Page an already decoded text with the same boundaries as streamed output.
/// Only the identifying arguments and the page request travel to the next call.
pub(super) fn text_page(
    content: &str,
    limit: usize,
    tool: &str,
    params: &Value,
    mut arguments: Value,
) -> Result<Value, ToolError> {
    let offset = optional_offset_bytes(params, tool)?;
    let size = super::call_limits::page_size(params, tool, limit)?;
    if let Some(requested) = params.get("max_output_bytes") {
        arguments["max_output_bytes"] = requested.clone();
    }
    let mut window = OutputWindow::new(offset, size);
    window.push(content);
    window.result(tool, arguments, String::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_pages_preserve_a_small_request_and_always_advance() {
        let page = text_page(
            "😀x",
            10,
            "docs_read",
            &json!({"max_output_bytes":1}),
            json!({}),
        )
        .unwrap();
        assert_eq!(page["output"], "😀");
        assert_eq!(page["next_offset_bytes"], 4);
        assert_eq!(page["follow_up"]["arguments"]["max_output_bytes"], 1);
        assert!(text_page("abcdef", 0, "docs_read", &json!({}), json!({})).is_err());
    }
}
