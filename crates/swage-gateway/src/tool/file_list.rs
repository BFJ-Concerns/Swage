//! File list tool — lists directory contents within the workspace.
//!
//! Returns entries sorted with directories first, then files, each
//! alphabetically. Validates the target path stays within the workspace root.

use super::call_limits;
use async_trait::async_trait;
use serde_json::{Value, json};
use swage_core::ToolError;
use swage_protocol::client::question::LocationAccess;
use swage_tool::context::ToolContext;

use crate::tool::Tool;
use crate::tool::workspace::{location_approval_error, resolve_context_path};

// ---------------------------------------------------------------------------
// Implementation
// ---------------------------------------------------------------------------

use super::{
    file_discovery::{SearchControl, file_glob, glob_schema, run_search, walk_files},
    output_window::{OutputWindow, optional_offset_bytes},
    workspace::closed_places,
};

pub struct FileListTool {
    pub max_output_bytes: usize,
}

#[async_trait]
impl Tool for FileListTool {
    fn effect(&self, _params: &Value) -> swage_tool::session_policy::CallEffect {
        swage_tool::session_policy::CallEffect::Observe
    }

    fn name(&self) -> &str {
        "file_list"
    }

    fn display_hints(&self) -> swage_tool::tool::ToolDisplayHints {
        swage_tool::tool::ToolDisplayHints {
            summary_param: Some("path"),
        }
    }

    fn description(&self) -> &str {
        "List one directory, with subdirectories first, file sizes in bytes and links labelled. \
         With `glob`, return matching file paths recursively, skipping hidden, dependency and \
         build directories as `file_search` does. Use `file_search` to match contents. \
         A cut listing gives a `follow_up` call for the next part. \
         `partial` means some entries could not be inspected or time ran out."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "max_output_bytes": call_limits::page_schema(),
                "timeout_secs": call_limits::timeout_schema(Some(call_limits::DISCOVERY_TIMEOUT)),
                "justification": {
                    "type": "string",
                    "description": swage_agent::JUSTIFICATION_DESCRIPTION
                },
                "glob": glob_schema(
                    "Omit to list the entries directly in `path`, subdirectories among them, \
                     without descending."
                ),
                "offset_bytes": {"type":"integer", "minimum":0, "description":"Use the previous listing’s next_offset_bytes with the same path and glob. Omit to start at the beginning."},
                "path": {
                    "type": "string",
                    "description": "The directory to list: relative to the session's working directory, or absolute for one elsewhere the session has been allowed to reach. Defaults to the working directory."
                }
            },
            "additionalProperties": false
        })
    }

    fn requires_device_execution(&self) -> bool {
        true
    }

    fn validate_call(&self, params: &Value) -> Result<(), ToolError> {
        call_limits::page_size(params, self.name(), self.max_output_bytes)?;
        call_limits::timeout(params, self.name(), call_limits::DISCOVERY_TIMEOUT)?;
        file_glob(params, self.name())?;
        optional_offset_bytes(params, self.name())?;
        Ok(())
    }

    async fn execute(&self, params: Value, ctx: &dyn ToolContext) -> Result<Value, ToolError> {
        let path = params["path"].as_str().unwrap_or(".");
        let glob = file_glob(&params, self.name())?;
        let offset = optional_offset_bytes(&params, self.name())?;
        let resolved = resolve_context_path(ctx, path).map_err(|_| {
            location_approval_error(self.name(), ctx, path, LocationAccess::Read, true)
        })?;
        let working_directory = ctx.working_directory().to_owned();
        let closed = closed_places(ctx, &resolved.root);
        let empty = if glob.is_some() {
            format!("No matching files under {path}")
        } else {
            format!("(empty directory: {path})")
        };
        let window = OutputWindow::new(
            offset,
            call_limits::page_size(&params, self.name(), self.max_output_bytes)?,
        );
        let timeout = call_limits::timeout(&params, self.name(), call_limits::DISCOVERY_TIMEOUT)?;
        let requested = path.to_owned();
        let window = run_search(timeout, window, move |control, window| {
            if let Some(glob) = glob {
                walk_files(
                    &resolved.path,
                    &resolved.root,
                    &closed,
                    Some(&glob),
                    control,
                    |path, _| {
                        window.entry(
                            &path
                                .strip_prefix(&working_directory)
                                .unwrap_or(path)
                                .to_string_lossy(),
                        );
                        control.publish(window);
                        Ok(())
                    },
                )?;
            } else {
                list_directory(&resolved.path, &requested, control, window)?;
            }
            Ok(())
        })
        .await
        .map_err(|message| {
            ToolError::ExecutionFailed {
                name: self.name().into(),
                message,
            }
            .after_execution()
        })?;
        window.result(self.name(), params, empty)
    }
}

fn list_directory(
    path: &std::path::Path,
    requested: &str,
    control: &SearchControl,
    window: &mut OutputWindow,
) -> Result<(), String> {
    let failed = |e: std::io::Error| match e.kind() {
        std::io::ErrorKind::NotFound => format!("Directory not found: {requested}"),
        std::io::ErrorKind::NotADirectory => format!("Not a directory: {requested}"),
        _ => format!("Cannot list {requested}: {e}"),
    };
    let mut lines = Vec::new();
    for entry in std::fs::read_dir(path).map_err(failed)? {
        control.check()?;
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                control.skipped(path, error);
                continue;
            }
        };
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let metadata = match entry.metadata() {
            Ok(metadata) => metadata,
            Err(error) => {
                control.skipped(&entry.path(), error);
                continue;
            }
        };
        lines.push(if metadata.is_dir() {
            format!("dir/  {name}")
        } else if metadata.is_symlink() {
            format!("link  {name}")
        } else {
            format!("file  {name}  ({} bytes)", metadata.len())
        });
    }
    lines.sort_unstable();
    for line in lines {
        window.entry(&line);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use swage_tool::context::MockToolContext;
    use tempfile::TempDir;

    fn tool(dir: &TempDir) -> FileListTool {
        let _ = dir;
        FileListTool {
            max_output_bytes: 100_000,
        }
    }

    fn ctx(dir: &TempDir) -> MockToolContext {
        let mut ctx = MockToolContext::new("agent-test", "sess-test");
        ctx.working_directory = dir.path().to_path_buf();
        ctx
    }

    #[tokio::test]
    async fn lists_files_and_dirs() {
        let dir = TempDir::new().unwrap();
        std::fs::create_dir(dir.path().join("subdir")).unwrap();
        std::fs::write(dir.path().join("file.txt"), b"hello").unwrap();

        let val = tool(&dir)
            .execute(json!({ "path": "." }), &ctx(&dir))
            .await
            .unwrap();
        let output = val["output"].as_str().unwrap();
        assert!(output.contains("subdir"), "got: {output}");
        assert!(output.contains("file.txt"), "got: {output}");
    }

    #[tokio::test]
    async fn dirs_sorted_before_files() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("aaa.txt"), b"").unwrap();
        std::fs::create_dir(dir.path().join("zzz")).unwrap();

        let val = tool(&dir)
            .execute(json!({ "path": "." }), &ctx(&dir))
            .await
            .unwrap();
        let output = val["output"].as_str().unwrap();
        let dir_pos = output.find("zzz").unwrap();
        let file_pos = output.find("aaa.txt").unwrap();
        assert!(dir_pos < file_pos, "dirs should precede files");
    }

    #[tokio::test]
    async fn includes_file_sizes() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("data.txt"), b"12345").unwrap();

        let val = tool(&dir)
            .execute(json!({ "path": "." }), &ctx(&dir))
            .await
            .unwrap();
        assert!(val["output"].as_str().unwrap().contains("5 bytes"));
    }

    #[tokio::test]
    async fn empty_directory() {
        let dir = TempDir::new().unwrap();
        let sub = dir.path().join("empty");
        std::fs::create_dir(&sub).unwrap();

        let val = tool(&dir)
            .execute(json!({ "path": "empty" }), &ctx(&dir))
            .await
            .unwrap();
        assert!(val["output"].as_str().unwrap().contains("empty"));
    }

    #[tokio::test]
    async fn rejects_path_outside_workspace() {
        let dir = TempDir::new().unwrap();
        let err = tool(&dir)
            .execute(json!({ "path": "../../etc" }), &ctx(&dir))
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                ToolError::RequiresLocationApproval {
                    access: LocationAccess::Read,
                    ..
                }
            ),
            "got: {err}"
        );
    }

    #[tokio::test]
    async fn error_on_missing_directory() {
        let dir = TempDir::new().unwrap();
        let err = tool(&dir)
            .execute(json!({ "path": "nonexistent" }), &ctx(&dir))
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("not found") || err.to_string().contains("No such"),
            "got: {err}"
        );
    }

    #[tokio::test]
    async fn error_on_file_not_directory() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("file.txt"), b"").unwrap();
        let err = tool(&dir)
            .execute(json!({ "path": "file.txt" }), &ctx(&dir))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Not a directory"), "got: {err}");
    }
}
