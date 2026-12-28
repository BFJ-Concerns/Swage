//! UTF-8 byte windows for streamed tool output and continuation calls.
use serde_json::{Value, json};
use swage_core::ToolError;

use super::cut_edges::{AROUND, TextCut, note_cut};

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
    pub(super) matches: usize,
    pub(super) offset: usize,
    pub(super) limit: usize,
    pub(super) boundary: bool,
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
            matches: 0,
            offset,
            limit,
            boundary: offset == 0,
            before: String::new(),
            after: String::new(),
        }
    }

    /// Stand where `other` does in the stream, with none of its slice.
    pub(super) fn follow(&mut self, other: &Self) {
        self.total_bytes = other.total_bytes;
        self.matches = other.matches;
        self.boundary = other.boundary;
        self.before.clone_from(&other.before);
        self.after.clone_from(&other.after);
    }

    /// Take in the beginning of a stream that `page` holds, as one entry.
    pub(super) fn page_entry(&mut self, page: &Self) {
        self.entry(&page.output);
        self.matches += page.matches - 1;
        // A page that left something out is itself as long as this slice.
        if page.total_bytes > page.output.len() {
            self.total_bytes += page.total_bytes - page.output.len();
            self.push_after(&page.after);
        }
    }

    fn push_after(&mut self, text: &str) {
        let room = AROUND.saturating_sub(self.after.len());
        self.after.push_str(&text[..text.floor_char_boundary(room)]);
    }

    /// A line retains only its own slice; earlier results never need copying.
    pub(super) fn commit_line(&mut self, line: &Self) {
        let matches = self.matches + 1;
        self.output.push_str(&line.output);
        self.follow(line);
        self.matches = matches;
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

    pub(super) fn entry(&mut self, text: &str) {
        if self.matches > 0 {
            self.push("\n");
        }
        self.push(text);
        self.matches += 1;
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
        if !self.before.is_empty() || !self.after.is_empty() {
            let goes_on = self.after.len() + 3 >= AROUND;
            note_cut(
                &mut result,
                TextCut::Page {
                    before: self.before,
                    after: self.after,
                    goes_on,
                },
            );
        }
        if self.offset > 0 || next < self.total_bytes {
            result["offset_bytes"] = json!(self.offset);
            result["total_bytes"] = json!(self.total_bytes);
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
