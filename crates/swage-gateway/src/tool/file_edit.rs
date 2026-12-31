//! File edit tool - applies guarded surgical edits to text files.
//!
//! Edits are validated against the current file contents before any writes are
//! made. Absolute paths are supported through the same location-approval flow as
//! the other file tools; relative paths resolve from the current workspace.

use std::collections::HashSet;
use std::ops::Range;
use std::path::PathBuf;

use async_trait::async_trait;
use serde_json::{Value, json};
use swage_core::ToolError;
use swage_protocol::client::question::LocationAccess;
use swage_tool::context::ToolContext;

use super::reading_definitions as wording;
use crate::tool::Tool;
use crate::tool::exact_text_replacement::{
    ReplacementError, in_the_endings_of, plain_line_endings, replace_every_text, replace_exact_text,
};
use crate::tool::workspace::{
    FileContent, WholeWrite, WriteOpening, binary_size_description, location_approval_error,
    open_beneath_for_write, read_file_content, require_workspace_write_access,
    resolve_context_path_to_change, write_whole,
};

// ---------------------------------------------------------------------------
// Public tool
// ---------------------------------------------------------------------------

pub struct FileEditTool;

/// The gateway knows the turn's permissions even when a paired machine
/// does the edit. It sends only the name to use in a recovery hint.
pub(crate) fn reader<'a>(ctx: &'a dyn ToolContext, params: &Value) -> Option<&'a str> {
    if let Some(remote) = ctx
        .as_any()
        .downcast_ref::<swage_tool::context::SerializableToolContext>()
    {
        return remote.file_reader.as_deref();
    }
    let dispatcher = ctx
        .as_any()
        .downcast_ref::<crate::tool_executor::GatewayToolContext>()?
        .session_dispatcher()?;
    dispatcher
        .continuation("file_read", &json!({"path": params["changes"][0]["path"]}))
        .map(|(name, _)| name)
        .filter(|name| *name != swage_tool::permission::LISTING_SHELL)
}

#[async_trait]
impl Tool for FileEditTool {
    fn name(&self) -> &str {
        "file_edit"
    }

    fn display_hints(&self) -> swage_tool::tool::ToolDisplayHints {
        swage_tool::tool::ToolDisplayHints {
            summary_param: Some("/changes/0/path"),
        }
    }

    fn description(&self) -> &str {
        "Change parts of existing text files and leave the rest of each as it is. Every edit \
         quotes the text it replaces as the file now holds it, so an edit written against \
         text that has since changed fails instead of landing somewhere else. `replace` \
         swaps one exact passage, `replace_section` rewrites a Markdown section found by its \
         heading, and `append_to_section` adds to the end of one. One call can edit several \
         files, and all of its edits are checked before any file is written: an edit whose \
         text is not found or is found more than once, or whose heading is missing or \
         repeated, fails the call with nothing changed, and the failure says which. \
         `file_write` creates a file or replaces one whole. The result gives, for each file, \
         the edits applied and its size in bytes before and after.\n\n\
         A path says which file to edit and does not open its folder, since a path is easily \
         mistaken. For a file outside the folders you have, name its folder in `needs` as well."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "justification": {
                    "type": "string",
                    "description": swage_agent::JUSTIFICATION_DESCRIPTION
                },
                (swage_tool::run_access::NEEDS): swage_tool::run_access::needs_schema(),
                "changes": {
                    "type": "array",
                    "description": "The files to change, each listed once with all of its edits.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "path": {
                                "type": "string",
                                "description": format!(
                                    "The file to edit, which must exist: {} {}",
                                    super::workspace::FILE_PATH_FORMS,
                                    super::workspace::FILE_WRITE_DEVICE_HOME,
                                )
                            },
                            "edits": {
                                "type": "array",
                                "description": "The edits to this file, applied in order, each to the text the one before it left.",
                                "items": {
                                    "type": "object",
                                    "properties": {
                                        "type": {
                                            "type": "string",
                                            "enum": ["replace", "replace_section", "append_to_section"],
                                            "description": "`replace` swaps the passage `old_text` quotes for `new_text`. `replace_section` rewrites the Markdown section under `heading`. `append_to_section` adds `new_text` to the end of that section."
                                        },
                                        "old_text": {
                                            "type": "string",
                                            "description": "The text as the file holds it now, character for character. Line endings alone need no care: a line break here matches the file's own kind, and those in `new_text` are written as that kind. For `replace`, the passage to change, with enough of its surroundings to occur exactly once unless `replace_all` is set. For the two section edits, the whole current section, with or without its heading line: it shows that the section has not changed since it was read."
                                        },
                                        "new_text": {
                                            "type": "string",
                                            "description": "What takes its place. For `replace`, the new passage, which may be empty to delete the old one. For `replace_section`, the new section; given without a heading line it becomes the body under the existing heading. For `append_to_section`, the text to add after the section's last line."
                                        },
                                        "heading": {
                                            "type": "string",
                                            "description": "For the two section edits, and required by them: the section's heading text as it stands in the file, without its leading `#` marks. It must be the only heading in the file with that text. A section runs to the next heading of the same or a higher level, so it includes its subsections."
                                        },
                                        "replace_all": {
                                            "type": "boolean",
                                            "description": "For `replace` only. True replaces every occurrence of `old_text`; left out or false, `old_text` must occur exactly once."
                                        }
                                    },
                                    "required": ["type", "old_text", "new_text"],
                                    "additionalProperties": false
                                }
                            }
                        },
                        "required": ["path", "edits"],
                        "additionalProperties": false
                    }
                }
            },
            "required": ["changes"],
            "additionalProperties": false
        })
    }

    fn requires_device_execution(&self) -> bool {
        true
    }

    async fn execute(&self, params: Value, ctx: &dyn ToolContext) -> Result<Value, ToolError> {
        validate_object_keys(&params, &["changes", "justification"], self.name())?;
        let changes = parse_changes(&params, ctx, self.name())?;
        let read_with = reader(ctx, &params);
        let mut prepared = Vec::with_capacity(changes.len());

        for change in &changes {
            require_workspace_write_access(ctx, &change.resolved_path, self.name()).await?;
            let bytes = match read_file_content(&change.resolved_path)
                .await
                .map_err(|error| {
                    read_error(self.name(), &change.requested_path, error).after_execution()
                })? {
                FileContent::Text(bytes) => bytes,
                FileContent::Binary { len } => {
                    return Err(ToolError::ExecutionFailed {
                        name: self.name().to_string(),
                        message: format!(
                            "File appears to be binary ({}): {}",
                            binary_size_description(len),
                            change.requested_path
                        ),
                    }
                    .after_execution());
                }
            };
            let original = String::from_utf8(bytes).map_err(|_| {
                ToolError::ExecutionFailed {
                    name: self.name().to_string(),
                    message: format!("File is not valid UTF-8: {}", change.requested_path),
                }
                .after_execution()
            })?;

            let original_byte_count = original.len();
            let mut content = original;
            let mut replacements = 0usize;
            for (index, edit) in change.edits.iter().enumerate() {
                let applied =
                    apply_edit(&content, edit, read_with).map_err(|error| match error {
                        ToolError::ExecutionFailed { name, message } => {
                            ToolError::ExecutionFailed {
                                name,
                                message: format!(
                                    "{} (edit {}): {message} No files were changed.",
                                    change.requested_path,
                                    index + 1
                                ),
                            }
                            .after_execution()
                        }
                        other => other,
                    })?;
                replacements += applied.replacements;
                content = applied.content;
            }

            let new_byte_count = content.len();
            prepared.push(PreparedFileEdit {
                requested_path: change.requested_path.clone(),
                root: change.root.clone(),
                resolved_path: change.resolved_path.clone(),
                content,
                edit_count: change.edits.len(),
                replacement_count: replacements,
                original_byte_count,
                new_byte_count,
            });
        }

        // Every file is opened and checked before any is changed; then all
        // are written together, which a Stop does not cut short.
        let mut writes = Vec::with_capacity(prepared.len());
        #[cfg(unix)]
        let mut targets = HashSet::new();
        for file in &mut prepared {
            let failed = |error| write_error(self.name(), &file.requested_path, error);
            let (root, path) = (file.root.clone(), file.resolved_path.clone());
            let opened = tokio::task::spawn_blocking(move || {
                open_beneath_for_write(&root, &path, WriteOpening::Existing)
            })
            .await
            .unwrap_or_else(|error| Err(std::io::Error::other(error)))
            .map_err(failed)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                let metadata = opened.metadata().map_err(failed)?;
                super::workspace::require_open_file_not_placement(ctx, &metadata)
                    .map_err(failed)?;
                if !targets.insert((metadata.dev(), metadata.ino())) {
                    return Err(invalid(
                        self.name(),
                        format!(
                            "{} names a file already in this call. Combine its edits under one path. No files were changed.",
                            file.requested_path
                        ),
                    )
                    .after_execution());
                }
            }
            writes.push(WholeWrite {
                file: opened,
                contents: std::mem::take(&mut file.content).into_bytes(),
                replace: true,
            });
        }
        write_whole(writes).await.map_err(|(index, error)| {
            write_error(self.name(), &prepared[index].requested_path, error)
        })?;

        let files = prepared
            .iter()
            .map(|file| {
                json!({
                    "path": file.requested_path,
                    "edits": file.edit_count,
                    "replacements": file.replacement_count,
                    "old_bytes": file.original_byte_count,
                    "new_bytes": file.new_byte_count,
                })
            })
            .collect::<Vec<_>>();
        let file_count = files.len();
        let edit_count = prepared.iter().map(|file| file.edit_count).sum::<usize>();

        Ok(json!({
            "output": format!("Applied {edit_count} edit(s) to {file_count} file(s)"),
            "files": files,
        }))
    }
}

// ---------------------------------------------------------------------------
// Parsing
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct FileChange {
    requested_path: String,
    /// The permitted place the path was resolved against.
    root: PathBuf,
    resolved_path: PathBuf,
    edits: Vec<FileEditOperation>,
}

#[derive(Debug)]
enum FileEditOperation {
    Replace {
        old_text: String,
        new_text: String,
        replace_all: bool,
    },
    ReplaceSection {
        heading: String,
        old_text: String,
        new_text: String,
    },
    AppendToSection {
        heading: String,
        old_text: String,
        new_text: String,
    },
}

#[derive(Debug)]
struct PreparedFileEdit {
    requested_path: String,
    /// The permitted place the path was resolved against.
    root: PathBuf,
    resolved_path: PathBuf,
    content: String,
    edit_count: usize,
    replacement_count: usize,
    original_byte_count: usize,
    new_byte_count: usize,
}

struct AppliedEdit {
    content: String,
    replacements: usize,
}

/// Parse the target identically for execution and gateway attachment preflight.
pub(super) fn parse_change_path<'a>(
    change: &'a Value,
    tool_name: &str,
) -> Result<&'a str, ToolError> {
    change
        .get("path")
        .and_then(Value::as_str)
        .filter(|path| !path.is_empty())
        .ok_or_else(|| invalid(tool_name, "change.path must be a non-empty string"))
}

fn parse_changes(
    params: &Value,
    ctx: &dyn ToolContext,
    tool_name: &str,
) -> Result<Vec<FileChange>, ToolError> {
    let changes = params
        .get("changes")
        .and_then(Value::as_array)
        .filter(|changes| !changes.is_empty())
        .ok_or_else(|| invalid(tool_name, "changes must be a non-empty array"))?;
    let mut seen_paths = HashSet::new();
    let mut parsed = Vec::with_capacity(changes.len());

    for change in changes {
        validate_object_keys(change, &["path", "edits"], tool_name)?;
        let requested_path = parse_change_path(change, tool_name)?.to_owned();
        let resolved = resolve_context_path_to_change(ctx, &requested_path).map_err(|_| {
            location_approval_error(
                tool_name,
                ctx,
                &requested_path,
                LocationAccess::Write,
                false,
            )
        })?;
        if !seen_paths.insert(resolved.path.clone()) {
            return Err(invalid(
                tool_name,
                format!(
                    "path '{}' appears more than once; combine edits for a file into one edits array",
                    requested_path
                ),
            ));
        }
        let edits = change
            .get("edits")
            .and_then(Value::as_array)
            .filter(|edits| !edits.is_empty())
            .ok_or_else(|| invalid(tool_name, "change.edits must be a non-empty array"))?
            .iter()
            .map(|edit| parse_edit_operation(edit, tool_name))
            .collect::<Result<Vec<_>, _>>()?;

        parsed.push(FileChange {
            requested_path,
            root: resolved.root,
            resolved_path: resolved.path,
            edits,
        });
    }

    Ok(parsed)
}

fn parse_edit_operation(edit: &Value, tool_name: &str) -> Result<FileEditOperation, ToolError> {
    validate_object_keys(
        edit,
        &["type", "old_text", "new_text", "heading", "replace_all"],
        tool_name,
    )?;
    let edit_type = edit.get("type").and_then(Value::as_str).ok_or_else(|| {
        invalid(
            tool_name,
            "edit.type must be replace, replace_section, or append_to_section",
        )
    })?;
    let old_text = edit
        .get("old_text")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid(tool_name, "edit.old_text must be a string"))?
        .to_string();
    let new_text = edit
        .get("new_text")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid(tool_name, "edit.new_text must be a string"))?
        .to_string();

    match edit_type {
        "replace" => {
            // Empty text stands nowhere in particular. A section can be
            // empty, and its edits say so with empty text.
            if old_text.is_empty() {
                return Err(invalid(
                    tool_name,
                    "edit.old_text must be a non-empty string",
                ));
            }
            let replace_all = edit
                .get("replace_all")
                .map(|value| {
                    value.as_bool().ok_or_else(|| {
                        invalid(tool_name, "edit.replace_all must be a boolean when present")
                    })
                })
                .transpose()?
                .unwrap_or(false);
            // A model filling in every field of the shape sends `heading: ""` here; that names no
            // section, so it reads as the field left out.
            if edit
                .get("heading")
                .is_some_and(|heading| heading.as_str().is_none_or(|text| !text.trim().is_empty()))
            {
                return Err(invalid(
                    tool_name,
                    "edit.heading is only valid for section edits",
                ));
            }
            Ok(FileEditOperation::Replace {
                old_text,
                new_text,
                replace_all,
            })
        }
        "replace_section" => {
            reject_replace_all_for_section(edit, tool_name)?;
            Ok(FileEditOperation::ReplaceSection {
                heading: parse_required_heading(edit, tool_name)?,
                old_text,
                new_text,
            })
        }
        "append_to_section" => {
            reject_replace_all_for_section(edit, tool_name)?;
            Ok(FileEditOperation::AppendToSection {
                heading: parse_required_heading(edit, tool_name)?,
                old_text,
                new_text,
            })
        }
        other => Err(invalid(
            tool_name,
            format!(
                "edit.type must be replace, replace_section, or append_to_section, got '{other}'"
            ),
        )),
    }
}

fn parse_required_heading(edit: &Value, tool_name: &str) -> Result<String, ToolError> {
    edit.get("heading")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|heading| !heading.is_empty())
        .map(ToOwned::to_owned)
        .ok_or_else(|| invalid(tool_name, "edit.heading must be a non-empty heading"))
}

/// A model that fills in every field of an edit's shape sends `replace_all: false` on a section
/// edit; that asks for nothing, so only a value that would change the edit is refused.
fn reject_replace_all_for_section(edit: &Value, tool_name: &str) -> Result<(), ToolError> {
    if edit
        .get("replace_all")
        .is_some_and(|value| value != &Value::Bool(false))
    {
        return Err(invalid(
            tool_name,
            "edit.replace_all is only valid for type=replace",
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Editing
// ---------------------------------------------------------------------------

fn apply_edit(
    content: &str,
    edit: &FileEditOperation,
    read_with: Option<&str>,
) -> Result<AppliedEdit, ToolError> {
    match edit {
        FileEditOperation::Replace {
            old_text,
            new_text,
            replace_all,
        } => replace_text(content, old_text, new_text, *replace_all, read_with),
        FileEditOperation::ReplaceSection {
            heading,
            old_text,
            new_text,
        } => replace_section(content, heading, old_text, new_text, read_with),
        FileEditOperation::AppendToSection {
            heading,
            old_text,
            new_text,
        } => append_to_section(content, heading, old_text, new_text, read_with),
    }
}

fn replace_text(
    content: &str,
    old_text: &str,
    new_text: &str,
    replace_all: bool,
    read_with: Option<&str>,
) -> Result<AppliedEdit, ToolError> {
    let (content, replacements) = if replace_all {
        replace_every_text(content, old_text, new_text)
    } else {
        replace_exact_text(content, old_text, new_text).map(|content| (content, 1))
    }
    .map_err(|error| ToolError::ExecutionFailed {
        name: FileEditTool.name().to_owned(),
        message: match error {
            ReplacementError::Missing => wording::edit_text_not_found(read_with),
            ReplacementError::Ambiguous(count) => format!(
                "edit.old_text matched {count} places. Use a larger unique old_text or set replace_all=true."
            ),
        },
    })?;
    Ok(AppliedEdit {
        content,
        replacements,
    })
}

fn replace_section(
    content: &str,
    heading: &str,
    old_text: &str,
    new_text: &str,
    read_with: Option<&str>,
) -> Result<AppliedEdit, ToolError> {
    let (start, end) = find_unique_section_range(content, heading, read_with)?;
    let current_section = &content[start..end];
    ensure_current_section_matches_old_text(current_section, heading, old_text, read_with)?;
    let replacement = normalise_section_replacement_for_heading(current_section, heading, new_text);
    Ok(AppliedEdit {
        content: join_section_edit(content, start..end, &replacement),
        replacements: 1,
    })
}

fn append_to_section(
    content: &str,
    heading: &str,
    old_text: &str,
    new_text: &str,
    read_with: Option<&str>,
) -> Result<AppliedEdit, ToolError> {
    let (start, end) = find_unique_section_range(content, heading, read_with)?;
    ensure_current_section_matches_old_text(&content[start..end], heading, old_text, read_with)?;
    let insertion = format!("\n\n{}", normalise_section_text(new_text));
    let written = content[..end].trim_end().len();
    Ok(AppliedEdit {
        content: join_section_edit(content, written..end, &insertion),
        replacements: 1,
    })
}

fn ensure_current_section_matches_old_text(
    current_section: &str,
    heading: &str,
    old_text: &str,
    read_with: Option<&str>,
) -> Result<(), ToolError> {
    let (supplied, current_section) = (
        plain_line_endings(old_text),
        plain_line_endings(current_section),
    );
    let supplied = supplied.trim();
    let full_section = current_section.trim();
    let section_body = current_section
        .split_once('\n')
        .map_or("", |(_, body)| body)
        .trim();

    if supplied == full_section || supplied == section_body {
        return Ok(());
    }

    Err(ToolError::ExecutionFailed {
        name: FileEditTool.name().to_owned(),
        message: wording::edit_section_changed(heading, read_with),
    })
}

fn find_unique_section_range(
    content: &str,
    heading: &str,
    read_with: Option<&str>,
) -> Result<(usize, usize), ToolError> {
    let headings = markdown_heading_ranges(content);
    let matches = headings
        .iter()
        .enumerate()
        .filter(|(_, item)| item.heading == heading)
        .collect::<Vec<_>>();
    if matches.is_empty() {
        return Err(ToolError::ExecutionFailed {
            name: FileEditTool.name().to_owned(),
            message: wording::edit_heading_not_found(heading, read_with),
        });
    }
    if matches.len() > 1 {
        return Err(ToolError::ExecutionFailed {
            name: FileEditTool.name().to_owned(),
            message: format!(
                "heading '{heading}' matched multiple sections. Use a unique heading before editing."
            ),
        });
    }

    let (index, matched) = matches[0];
    let end = headings[index + 1..]
        .iter()
        .find(|candidate| candidate.level <= matched.level)
        .map_or(content.len(), |candidate| candidate.start);
    Ok((matched.start, end))
}

#[derive(Debug)]
struct MarkdownHeadingRange {
    level: usize,
    heading: String,
    start: usize,
}

fn markdown_heading_ranges(content: &str) -> Vec<MarkdownHeadingRange> {
    let mut ranges = Vec::new();
    let mut offset = 0;
    for line in content.split_inclusive('\n') {
        let trimmed = line.trim_start();
        let level = trimmed.chars().take_while(|ch| *ch == '#').count();
        if (1..=6).contains(&level) && trimmed[level..].starts_with(' ') {
            ranges.push(MarkdownHeadingRange {
                level,
                heading: trimmed[level..].trim().to_string(),
                start: offset,
            });
        }
        offset += line.len();
    }
    ranges
}

fn normalise_section_replacement_for_heading(
    current_section: &str,
    heading: &str,
    new_text: &str,
) -> String {
    let replacement = normalise_section_text(new_text);
    if replacement_starts_with_heading(&replacement, heading) {
        replacement
    } else {
        let heading_line = current_section
            .lines()
            .next()
            .unwrap_or_default()
            .trim_end();
        if replacement.is_empty() {
            heading_line.to_string()
        } else {
            format!("{heading_line}\n\n{replacement}")
        }
    }
}

fn replacement_starts_with_heading(markdown: &str, heading: &str) -> bool {
    let Some(first_line) = markdown.lines().next() else {
        return false;
    };
    let trimmed = first_line.trim_start();
    let level = trimmed.chars().take_while(|ch| *ch == '#').count();
    (1..=6).contains(&level)
        && trimmed[level..].starts_with(' ')
        && trimmed[level..].trim() == heading
}

fn normalise_section_text(text: &str) -> String {
    text.trim().to_string()
}

/// `content` with `edited` in place of what stands at `place`, a blank line
/// between it and what follows, and the line endings `place` had.
fn join_section_edit(content: &str, place: Range<usize>, edited: &str) -> String {
    let (before, after) = (&content[..place.start], &content[place.end..]);
    let mut edited = edited.trim_end().to_owned();
    if !after.is_empty() {
        edited.push_str("\n\n");
    }
    let edited = in_the_endings_of(content, &place, &edited);
    format!("{before}{edited}{after}")
}

// ---------------------------------------------------------------------------
// Errors and validation
// ---------------------------------------------------------------------------

fn validate_object_keys(value: &Value, allowed: &[&str], tool_name: &str) -> Result<(), ToolError> {
    let object = value
        .as_object()
        .ok_or_else(|| invalid(tool_name, "expected an object"))?;
    for key in object.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(invalid(tool_name, format!("unknown field '{key}'")));
        }
    }
    Ok(())
}

fn invalid(tool_name: &str, message: impl Into<String>) -> ToolError {
    ToolError::InvalidParameters {
        name: tool_name.to_string(),
        message: message.into(),
    }
}

fn read_error(tool_name: &str, requested_path: &str, error: std::io::Error) -> ToolError {
    let message = match error.kind() {
        std::io::ErrorKind::NotFound => format!("File not found: {requested_path}"),
        std::io::ErrorKind::PermissionDenied => format!("Permission denied: {requested_path}"),
        _ => format!("Failed to read {requested_path}: {error}"),
    };
    ToolError::ExecutionFailed {
        name: tool_name.to_string(),
        message,
    }
}

fn write_error(tool_name: &str, requested_path: &str, error: std::io::Error) -> ToolError {
    let message = match error.kind() {
        std::io::ErrorKind::PermissionDenied => format!("Permission denied: {requested_path}"),
        _ => format!("Failed to write {requested_path}: {error}"),
    };
    ToolError::ExecutionFailed {
        name: tool_name.to_string(),
        message,
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    #[test]
    fn declared_headline_renders_the_call_argument() {
        let tool = FileEditTool;
        assert_eq!(
            swage_tool::tool::display_summary(
                &tool.display_hints(),
                &json!({"changes": [{"path": "notes/a.txt", "edits": []}]})
            )
            .as_deref(),
            Some("notes/a.txt")
        );
    }

    use super::*;
    use tempfile::TempDir;

    fn tool() -> FileEditTool {
        FileEditTool
    }

    fn ctx(dir: &TempDir) -> crate::tool_executor::GatewayToolContext {
        crate::tool::workspace::writable_test_context(dir.path(), vec![])
    }

    fn edit(path: &str, edits: Vec<Value>) -> Value {
        json!({
            "changes": [
                {
                    "path": path,
                    "edits": edits,
                }
            ]
        })
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_edit_points_to_a_reader_that_can_open_the_file() {
        use crate::tool::{
            ToolDispatcher,
            looking_shell::{LookingShellTool, Sees},
        };
        use std::sync::Arc;

        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("plan"), "updated").unwrap();
        for sees in [Sees::Contents, Sees::Names] {
            let d = ToolDispatcher::allow_all([Arc::new(LookingShellTool::new(
                sees,
                &Default::default(),
            )) as Arc<dyn Tool>]);
            let ctx = ctx(&dir).with_session_dispatcher(Some(Arc::new(d)));
            let error = tool()
                .execute(
                    edit(
                        "plan",
                        vec![json!({
                            "type":"replace","old_text":"out of date","new_text":"replacement"
                        })],
                    ),
                    &ctx,
                )
                .await
                .unwrap_err()
                .to_string();
            assert_eq!(
                error.contains("shell_read_only"),
                sees == Sees::Contents,
                "{error}"
            );
            assert!(
                !error.contains("shell_list_only") && !error.contains("file_read"),
                "{error}"
            );
            assert_eq!(
                std::fs::read_to_string(dir.path().join("plan")).unwrap(),
                "updated"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn two_names_for_the_same_file_cannot_overwrite_each_others_edits() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("a"), "old").unwrap();
        std::fs::hard_link(dir.path().join("a"), dir.path().join("b")).unwrap();
        let changes = ["a", "b"].map(|path| {
            json!({
                "path": path, "edits": [{"type": "replace","old_text": "old","new_text": path}]
            })
        });
        let err = tool()
            .execute(json!({"changes":changes}), &ctx(&dir))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Combine its edits"));
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a")).unwrap(),
            "old"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn replaces_unique_text() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("note.txt"), "alpha beta gamma").unwrap();

        let val = tool()
            .execute(
                edit(
                    "note.txt",
                    vec![json!({
                        "type": "replace",
                        "old_text": "beta",
                        "new_text": "delta"
                    })],
                ),
                &ctx(&dir),
            )
            .await
            .unwrap();

        assert_eq!(
            std::fs::read_to_string(dir.path().join("note.txt")).unwrap(),
            "alpha delta gamma"
        );
        assert_eq!(val["files"][0]["replacements"], json!(1));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn replace_all_replaces_every_match() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("note.txt"), "one fish, one dish").unwrap();

        let val = tool()
            .execute(
                edit(
                    "note.txt",
                    vec![json!({
                        "type": "replace",
                        "old_text": "one",
                        "new_text": "two",
                        "replace_all": true
                    })],
                ),
                &ctx(&dir),
            )
            .await
            .unwrap();

        assert_eq!(
            std::fs::read_to_string(dir.path().join("note.txt")).unwrap(),
            "two fish, two dish"
        );
        assert_eq!(val["files"][0]["replacements"], json!(2));
    }

    /// A stretch of white space is text like any other: found exactly, and
    /// in one place.
    #[tokio::test(flavor = "multi_thread")]
    async fn white_space_can_be_replaced() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("note.txt");
        std::fs::write(&path, "one\n\n\n\ntwo\tthree\n").unwrap();
        let replace = async |old: &str, new: &str| {
            tool()
                .execute(
                    edit(
                        "note.txt",
                        vec![json!({"type": "replace", "old_text": old, "new_text": new})],
                    ),
                    &ctx(&dir),
                )
                .await
        };

        replace("\n\n\n\n", "\n\n").await.unwrap();
        replace("\t", " ").await.unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "one\n\ntwo three\n"
        );

        let twice = replace("\n", "").await.unwrap_err();
        assert!(twice.to_string().contains("3 places"), "{twice}");
        assert!(replace("", "x").await.is_err());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "one\n\ntwo three\n"
        );
    }

    /// Plain line endings, as a model writes them, reach a file with
    /// Windows ones, and every line of it still ends as it did.
    #[tokio::test(flavor = "multi_thread")]
    async fn edits_keep_a_files_line_endings() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("note.md");
        std::fs::write(
            &path,
            "# Note\r\n\r\none\r\ntwo\r\n\r\n## Plan\r\n\r\nOld.\r\nPlan.\r\n\r\n## Empty\r\n\r\n## Log\r\n\r\nFirst.\r\n",
        )
        .unwrap();

        tool()
            .execute(
                edit(
                    "note.md",
                    vec![
                        json!({"type": "replace", "old_text": "one\ntwo", "new_text": "1\n2\n3"}),
                        json!({
                            "type": "replace_section", "heading": "Plan",
                            "old_text": "Old.\nPlan.", "new_text": "New.\nPlan."
                        }),
                        json!({
                            "type": "replace_section", "heading": "Empty",
                            "old_text": "", "new_text": "Filled."
                        }),
                        json!({
                            "type": "append_to_section", "heading": "Log",
                            "old_text": "First.", "new_text": "Second.\nThird."
                        }),
                    ],
                ),
                &ctx(&dir),
            )
            .await
            .unwrap();

        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "# Note\r\n\r\n1\r\n2\r\n3\r\n\r\n## Plan\r\n\r\nNew.\r\nPlan.\r\n\r\n## Empty\r\n\r\nFilled.\r\n\r\n## Log\r\n\r\nFirst.\r\n\r\nSecond.\r\nThird."
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn replace_rejects_ambiguous_text_without_replace_all() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("note.txt"), "one fish, one dish").unwrap();

        let err = tool()
            .execute(
                edit(
                    "note.txt",
                    vec![json!({
                        "type": "replace",
                        "old_text": "one",
                        "new_text": "two"
                    })],
                ),
                &ctx(&dir),
            )
            .await
            .unwrap_err();

        assert!(err.to_string().contains("matched 2 places"), "got: {err}");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("note.txt")).unwrap(),
            "one fish, one dish"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn replace_rejects_overlapping_matches() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("note.txt"), "aaa").unwrap();

        let result = tool()
            .execute(
                edit(
                    "note.txt",
                    vec![json!({"type": "replace", "old_text": "aa", "new_text": "b"})],
                ),
                &ctx(&dir),
            )
            .await;

        assert!(
            result.is_err(),
            "overlapping matches must be refused: {result:?}"
        );
        assert!(result.unwrap_err().to_string().contains("matched 2 places"));
        assert_eq!(
            std::fs::read_to_string(dir.path().join("note.txt")).unwrap(),
            "aaa"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn replace_section_requires_current_old_text() {
        let dir = TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("note.md"),
            "# Note\n\n## Plan\n\nOld plan.\n\n## Tail\n\nKeep me.",
        )
        .unwrap();

        let err = tool()
            .execute(
                edit(
                    "note.md",
                    vec![json!({
                        "type": "replace_section",
                        "heading": "Plan",
                        "old_text": "Stale plan.",
                        "new_text": "New plan."
                    })],
                ),
                &ctx(&dir),
            )
            .await
            .unwrap_err();

        assert!(err.to_string().contains("Plan"), "got: {err}");
        assert!(
            std::fs::read_to_string(dir.path().join("note.md"))
                .unwrap()
                .contains("Old plan.")
        );
    }

    /// The edits `gpt-6.2-sol` sends on the Responses API, which fill in every field of the shape.
    #[tokio::test(flavor = "multi_thread")]
    async fn edits_with_every_field_filled_in_apply() {
        let dir = TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("note.md"),
            "colour: red\n\n## Plan\n\nOld plan.",
        )
        .unwrap();

        tool()
            .execute(
                edit(
                    "note.md",
                    vec![
                        json!({
                            "type": "replace",
                            "old_text": "red",
                            "new_text": "blue",
                            "heading": "",
                            "replace_all": false
                        }),
                        json!({
                            "type": "replace_section",
                            "old_text": "Old plan.",
                            "new_text": "New plan.",
                            "heading": "Plan",
                            "replace_all": false
                        }),
                    ],
                ),
                &ctx(&dir),
            )
            .await
            .unwrap();

        assert_eq!(
            std::fs::read_to_string(dir.path().join("note.md")).unwrap(),
            "colour: blue\n\n## Plan\n\nNew plan."
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn replace_refuses_a_heading_that_names_a_section() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("note.md"), "## Plan\n\nOld plan.").unwrap();

        let err = tool()
            .execute(
                edit(
                    "note.md",
                    vec![json!({
                        "type": "replace",
                        "old_text": "Old plan.",
                        "new_text": "New plan.",
                        "heading": "Plan"
                    })],
                ),
                &ctx(&dir),
            )
            .await
            .unwrap_err();

        assert!(
            err.to_string().contains("only valid for section edits"),
            "got: {err}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn replace_section_preserves_heading_for_body_only_replacement() {
        let dir = TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("note.md"),
            "# Note\n\n## Plan\n\nOld plan.\n\n## Tail\n\nKeep me.",
        )
        .unwrap();

        tool()
            .execute(
                edit(
                    "note.md",
                    vec![json!({
                        "type": "replace_section",
                        "heading": "Plan",
                        "old_text": "Old plan.",
                        "new_text": "New plan."
                    })],
                ),
                &ctx(&dir),
            )
            .await
            .unwrap();

        assert_eq!(
            std::fs::read_to_string(dir.path().join("note.md")).unwrap(),
            "# Note\n\n## Plan\n\nNew plan.\n\n## Tail\n\nKeep me."
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn append_to_section_requires_current_old_text() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("note.md"), "# Note\n\n## Plan\n\nOld plan.").unwrap();

        tool()
            .execute(
                edit(
                    "note.md",
                    vec![json!({
                        "type": "append_to_section",
                        "heading": "Plan",
                        "old_text": "Old plan.",
                        "new_text": "Second paragraph."
                    })],
                ),
                &ctx(&dir),
            )
            .await
            .unwrap();

        assert_eq!(
            std::fs::read_to_string(dir.path().join("note.md")).unwrap(),
            "# Note\n\n## Plan\n\nOld plan.\n\nSecond paragraph."
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn invalid_second_file_does_not_write_first_file() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("a.txt"), "old a").unwrap();
        std::fs::write(dir.path().join("b.txt"), "old b").unwrap();

        let err = tool()
            .execute(
                json!({
                    "changes": [
                        {
                            "path": "a.txt",
                            "edits": [{
                                "type": "replace",
                                "old_text": "old a",
                                "new_text": "new a"
                            }]
                        },
                        {
                            "path": "b.txt",
                            "edits": [{
                                "type": "replace",
                                "old_text": "missing",
                                "new_text": "new b"
                            }]
                        }
                    ]
                }),
                &ctx(&dir),
            )
            .await
            .unwrap_err();

        assert!(err.to_string().contains("b.txt"), "{err}");
        assert_eq!(
            err.execution(),
            swage_protocol::client::conversation::ToolExecution::failed()
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
            "old a"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("b.txt")).unwrap(),
            "old b"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn absolute_path_in_allowed_root_can_be_edited() {
        let workspace = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        let path = outside.path().join("note.txt");
        std::fs::write(&path, "outside old").unwrap();

        let context = crate::tool::workspace::writable_test_context(
            workspace.path(),
            vec![outside.path().to_path_buf()],
        );

        tool()
            .execute(
                edit(
                    &path.display().to_string(),
                    vec![json!({
                        "type": "replace",
                        "old_text": "old",
                        "new_text": "new"
                    })],
                ),
                &context,
            )
            .await
            .unwrap();

        assert_eq!(std::fs::read_to_string(path).unwrap(), "outside new");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn absolute_path_outside_allowed_roots_requests_write_approval() {
        let workspace = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        let path = outside.path().join("note.txt");
        std::fs::write(&path, "outside old").unwrap();

        let err = tool()
            .execute(
                edit(
                    &path.display().to_string(),
                    vec![json!({
                        "type": "replace",
                        "old_text": "old",
                        "new_text": "new"
                    })],
                ),
                &ctx(&workspace),
            )
            .await
            .unwrap_err();

        assert!(
            matches!(
                err,
                ToolError::RequiresLocationApproval { ref request } if request.access == LocationAccess::Write
            ),
            "got: {err}"
        );
        assert_eq!(std::fs::read_to_string(path).unwrap(), "outside old");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn rejects_binary_files() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("data.bin"), b"\x00\x01\x02").unwrap();

        let err = tool()
            .execute(
                edit(
                    "data.bin",
                    vec![json!({
                        "type": "replace",
                        "old_text": "x",
                        "new_text": "y"
                    })],
                ),
                &ctx(&dir),
            )
            .await
            .unwrap_err();

        assert!(err.to_string().contains("binary"), "got: {err}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn returns_error_for_missing_changes() {
        let dir = TempDir::new().unwrap();
        let err = tool().execute(json!({}), &ctx(&dir)).await.unwrap_err();
        assert!(matches!(err, ToolError::InvalidParameters { .. }));
        assert!(err.to_string().contains("changes"), "got: {err}");
    }
}
