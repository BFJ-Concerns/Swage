//! Shared listing and content search. The walker never opens file contents.
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use swage_core::ToolError;

/// Directories to skip during the tree walk — they are either generated output
/// or version control internals that rarely contain useful search targets.
const SKIP_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    ".svn",
    "__pycache__",
    ".venv",
    "venv",
];

use super::output_window::OutputWindow;

#[derive(Clone)]
pub(super) struct SearchControl {
    pub(super) cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>,
    pub(super) deadline: std::time::Instant,
}

const DEADLINE_MESSAGE: &str =
    "File discovery deadline exceeded. Narrow path or glob, or raise timeout_secs up to 3600.";

impl SearchControl {
    pub(super) fn check(&self) -> Result<(), String> {
        if self.cancelled.load(std::sync::atomic::Ordering::Relaxed) {
            Err("File search cancelled".into())
        } else if std::time::Instant::now() >= self.deadline {
            Err(DEADLINE_MESSAGE.into())
        } else {
            Ok(())
        }
    }
}

struct CancelSearch(SearchControl);
impl Drop for CancelSearch {
    fn drop(&mut self) {
        self.0
            .cancelled
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

pub(super) async fn run_search<F>(
    timeout: std::time::Duration,
    operation: F,
) -> Result<OutputWindow, String>
where
    F: FnOnce(SearchControl) -> Result<OutputWindow, String> + Send + 'static,
{
    let control = SearchControl {
        cancelled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        deadline: std::time::Instant::now() + timeout,
    };
    let _cancel = CancelSearch(control.clone());
    // A blocked filesystem call cannot check the flag until it returns.
    // Stop waiting at the deadline and let the worker observe cancellation.
    let worker = tokio::task::spawn_blocking(move || operation(control));
    tokio::time::timeout(timeout, worker)
        .await
        .map_err(|_| DEADLINE_MESSAGE.to_owned())?
        .map_err(|error| error.to_string())?
}

/// What a `glob` argument selects, in the words the model reads. It states
/// the rules [`file_glob`] and [`matches_glob`] apply, so a change to either
/// is a change to this text.
const GLOB_MATCHING: &str = "Selects files by name. A pattern without `/` is compared with each \
     file's name, at any depth beneath `path`. A pattern containing `/` is compared with the \
     file's path relative to `path`; begin a name pattern with `./` to match only files \
     directly in `path`. `*` and `?` match within one name, `**` matches across directories, \
     and letter case must match.";

/// The schema of a tool's `glob` parameter. How a pattern matches is the same
/// for every tool and is stated once, above. What a call without a glob does
/// differs from tool to tool, so each passes its own sentence for that as
/// `when_omitted`, written for the model.
pub(super) fn glob_schema(when_omitted: &str) -> Value {
    json!({"type":"string", "description": format!("{GLOB_MATCHING} {when_omitted}")})
}

pub(super) struct FileGlob {
    pattern: glob::Pattern,
    relative: bool,
}

pub(super) fn file_glob(params: &Value, tool: &str) -> Result<Option<FileGlob>, ToolError> {
    let Some(pattern) = params["glob"].as_str() else {
        return Ok(None);
    };
    let invalid = |message: String| ToolError::InvalidParameters {
        name: tool.into(),
        message,
    };
    let relative = pattern.contains('/');
    let pattern = pattern.strip_prefix("./").unwrap_or(pattern);
    if pattern.is_empty()
        || Path::new(pattern).is_absolute()
        || pattern.split('/').any(|part| part == "..")
    {
        return Err(invalid(
            "Give a non-empty glob relative to path, without ..".into(),
        ));
    }
    if pattern.split('{').skip(1).any(|part| {
        part.split_once('}')
            .is_some_and(|(choices, _)| choices.contains(','))
    }) {
        return Err(invalid(
            "Brace alternatives are unsupported. Use one glob per call.".into(),
        ));
    }
    glob::Pattern::new(pattern)
        .map(|pattern| Some(FileGlob { pattern, relative }))
        .map_err(|error| invalid(format!("Invalid glob: {error}")))
}

pub(super) fn matches_glob(glob: &FileGlob, relative: &Path) -> bool {
    let name = if glob.relative {
        relative
    } else {
        Path::new(relative.file_name().unwrap_or_default())
    };
    glob.pattern.matches_path_with(
        name,
        glob::MatchOptions {
            require_literal_separator: true,
            ..glob::MatchOptions::new()
        },
    )
}

/// Stable depth-first order makes byte continuations repeatable. Check the
/// canonical target of every link before exposing a name or opening a file.
pub(super) fn walk_files(
    root: &Path,
    workspace_root: &Path,
    closed: &[PathBuf],
    glob: Option<&FileGlob>,
    control: &SearchControl,
    mut visit: impl FnMut(&Path, &Path) -> Result<(), String>,
) -> Result<(), String> {
    let mut visited = std::collections::HashSet::new();
    let mut stack = vec![root.to_owned()];
    while let Some(path) = stack.pop() {
        control.check()?;
        let requested = path == root;
        let inspect = || -> std::io::Result<_> {
            let canonical = path.canonicalize()?;
            let metadata = canonical.metadata()?;
            Ok((canonical, metadata))
        };
        let (canonical, metadata) = match inspect() {
            Ok(pair) => pair,
            Err(e) if requested => return Err(format!("Cannot search {}: {e}", root.display())),
            Err(_) => continue,
        };
        if !canonical.starts_with(workspace_root)
            || closed.iter().any(|place| canonical.starts_with(place))
        {
            if requested {
                return Err(format!(
                    "Search path is outside the workspace: {}",
                    root.display()
                ));
            }
            continue;
        }
        if metadata.is_file() && !requested {
            let relative = path
                .strip_prefix(root)
                .expect("entry beneath requested directory");
            if glob.is_none_or(|pattern| matches_glob(pattern, relative)) {
                visit(&path, &canonical)?;
            }
            continue;
        }
        if !metadata.is_dir() {
            if requested {
                return Err(format!("Not a directory: {}", root.display()));
            }
            continue;
        }
        // A name anchored with ./ cannot match descendants.
        if !requested && glob.is_some_and(|g| g.relative && !g.pattern.as_str().contains('/')) {
            continue;
        }
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if (!requested && (name.starts_with('.') || SKIP_DIRS.contains(&name)))
            || !visited.insert(canonical.clone())
        {
            continue;
        }
        let entries = match std::fs::read_dir(&canonical) {
            Ok(entries) => entries,
            Err(e) if requested => return Err(format!("Cannot search {}: {e}", root.display())),
            Err(_) => continue,
        };
        let start = stack.len();
        for entry in entries {
            control.check()?;
            let entry = entry.map_err(|e| format!("Cannot list {}: {e}", path.display()))?;
            stack.push(path.join(entry.file_name()));
        }
        stack[start..].sort_unstable_by(|a, b| b.cmp(a));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::tool::{
        Tool, ToolDispatcher, file_list::FileListTool, file_read::FileReadTool,
        file_search::FileSearchTool,
    };
    use serde_json::json;
    use std::{fs, sync::Arc};
    use swage_tool::context::MockToolContext;

    #[tokio::test]
    async fn discover_search_and_read_a_range_through_dispatch() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let outside = tempfile::tempdir().unwrap();
        let mut ctx = MockToolContext::new("agent", "session");
        ctx.working_directory = root.to_owned();
        for path in ["src/deep", "src/target", "src/.cache", "src/node_modules"] {
            fs::create_dir_all(root.join(path)).unwrap();
            fs::write(
                root.join(path).join("café.rs"),
                "first\nFind 😀\r\nHere\nFind again",
            )
            .unwrap();
        }
        fs::write(root.join("src/wrong.rs"), "find").unwrap();
        fs::write(root.join("src/test.txt"), "Find").unwrap();
        fs::write(outside.path().join("outside.rs"), "Find").unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(outside.path(), root.join("src/escape")).unwrap();
            std::os::unix::fs::symlink(root, root.join("src/deep/loop")).unwrap();
        }
        let dispatcher = ToolDispatcher::allow_all(vec![
            Arc::new(FileListTool {
                max_output_bytes: 3,
            }) as Arc<dyn Tool>,
            Arc::new(FileSearchTool {
                max_output_bytes: 3,
            }),
            Arc::new(FileReadTool {
                max_output_bytes: 3,
            }),
        ]);
        let definitions = dispatcher.tool_definitions();
        for (tool, mut args, expected) in [
            (
                "file_list",
                json!({"path":"src","glob":"**/*.rs"}),
                "src/deep/café.rs\nsrc/wrong.rs",
            ),
            (
                "file_list",
                json!({"glob":"src/deep/*.rs"}),
                "src/deep/café.rs",
            ),
            (
                "file_search",
                json!({"pattern":"Find","glob":"*.rs","case_sensitive":true,"files_only":true}),
                "src/deep/café.rs",
            ),
            (
                "file_search",
                json!({"pattern":"find","glob":"café.rs"}),
                "src/deep/café.rs:2: Find 😀\nsrc/deep/café.rs:4: Find again",
            ),
            (
                "file_list",
                json!({"path":"src","glob":"./*.rs"}),
                "src/wrong.rs",
            ),
            (
                "file_search",
                json!({"path":"src","pattern":"find","glob":"./*.rs"}),
                "src/wrong.rs:1: find",
            ),
            (
                "file_read",
                json!({"path":"src/deep/café.rs","start_line":2,"line_count":2}),
                "Find 😀\r\nHere\n",
            ),
        ] {
            let definition = definitions.iter().find(|d| d["name"] == tool).unwrap();
            for key in args.as_object().unwrap().keys() {
                assert!(
                    definition["parameters"]["properties"][key].is_object(),
                    "{key} missing from {tool}"
                );
            }
            let mut output = String::new();
            loop {
                let result = dispatcher
                    .dispatch(tool, args, &ctx, "agent")
                    .await
                    .unwrap()
                    .result;
                let part = result["output"].as_str().unwrap();
                assert!(!part.is_empty() && part.len() <= 4, "{result}");
                output.push_str(part);
                assert!(expected.starts_with(&output), "{tool}: {output:?}");
                if result.get("follow_up").is_none() {
                    break;
                }
                assert_eq!(result["follow_up"]["tool"], tool);
                args = result["follow_up"]["arguments"].clone();
            }
            assert_eq!(output, expected);
        }
    }

    #[tokio::test]
    async fn ordinary_listing_pages_in_group_order_and_links_keep_their_name() {
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = MockToolContext::new("agent", "session");
        ctx.working_directory = dir.path().into();
        fs::create_dir(dir.path().join("z")).unwrap();
        fs::write(dir.path().join("é"), "abc").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("missing", dir.path().join("link")).unwrap();
        let list = FileListTool {
            max_output_bytes: 1,
        };
        let mut args = json!({});
        let mut output = String::new();
        loop {
            let result = list.execute(args, &ctx).await.unwrap();
            output.push_str(result["output"].as_str().unwrap());
            if result.get("follow_up").is_none() {
                break;
            }
            assert_eq!(result["next_offset_bytes"], output.len());
            args = result["follow_up"]["arguments"].clone();
        }
        assert_eq!(
            output,
            if cfg!(unix) {
                "dir/  z\nfile  é  (3 bytes)\nlink  link"
            } else {
                "dir/  z\nfile  é  (3 bytes)"
            }
        );
        assert!(list.validate_call(&json!({"glob":"*.{rs,md}"})).is_err());
        assert!(list.validate_call(&json!({"glob":"["})).is_err());
        assert!(list.validate_call(&json!({"glob":"../*"})).is_err());
    }
}
