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

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

/// Only completed entries are shared. Never hold the lock across filesystem
/// calls: a stalled mount must not prevent the caller collecting the page.
pub(super) struct SearchResults {
    window: OutputWindow,
    skipped: usize,
    first_error: Option<String>,
    timed_out: bool,
}

impl SearchResults {
    fn new(window: OutputWindow) -> Self {
        Self {
            window,
            skipped: 0,
            first_error: None,
            timed_out: false,
        }
    }

    pub(super) fn result(self, tool: &str, args: Value, empty: String) -> Result<Value, ToolError> {
        if self.skipped == 0 && !self.timed_out {
            return self.window.result(tool, args, empty);
        }
        // An incomplete walk may not have reached a previous page's offset.
        // It cannot establish that the offset is invalid.
        let mut result = if self.window.offset > self.window.total_bytes {
            json!({"output": ""})
        } else {
            self.window.result(tool, args, String::new())?
        };
        result["partial"] = json!(true);
        if self.timed_out {
            result["timed_out"] = json!(true);
            result["warning"] = json!(DEADLINE_MESSAGE);
        }
        if let Some(error) = self.first_error {
            result["skipped"] = json!(self.skipped);
            result["first_error"] = json!(error);
        }
        Ok(result)
    }
}

#[derive(Clone)]
pub(super) struct SearchControl {
    cancelled: Arc<AtomicBool>,
    deadline: Instant,
    results: Arc<Mutex<SearchResults>>,
}

const DEADLINE_MESSAGE: &str =
    "File discovery deadline exceeded. Narrow path or glob, or raise timeout_secs up to 3600.";

impl SearchControl {
    pub(super) fn new(timeout: Duration, window: OutputWindow) -> Self {
        Self {
            cancelled: Arc::new(AtomicBool::new(false)),
            deadline: Instant::now() + timeout,
            results: Arc::new(Mutex::new(SearchResults::new(window))),
        }
    }

    pub(super) fn check(&self) -> Result<(), String> {
        if self.cancelled.load(Ordering::Relaxed) {
            Err("File search cancelled".into())
        } else if Instant::now() >= self.deadline {
            Err(DEADLINE_MESSAGE.into())
        } else {
            Ok(())
        }
    }

    pub(super) fn skipped(&self, path: &Path, error: std::io::Error) {
        let mut results = self.results.lock().expect("search results");
        results.skipped += 1;
        results
            .first_error
            .get_or_insert_with(|| format!("{}: {error}", path.display()));
    }

    /// The caller can recover this prefix even while the next read blocks.
    pub(super) fn publish(&self, window: &OutputWindow) {
        let mut results = self.results.lock().expect("search results");
        let page = &mut results.window;
        page.output.push_str(&window.output[page.output.len()..]);
        page.total_bytes = window.total_bytes;
        page.matches = window.matches;
        page.boundary = window.boundary;
    }
}

struct CancelSearch(SearchControl);
impl Drop for CancelSearch {
    fn drop(&mut self) {
        self.0.cancelled.store(true, Ordering::Relaxed);
    }
}

pub(super) async fn run_search(
    timeout: Duration,
    window: OutputWindow,
    operation: impl FnOnce(&SearchControl, &mut OutputWindow) -> Result<(), String> + Send + 'static,
) -> Result<SearchResults, String> {
    let control = SearchControl::new(timeout, OutputWindow::new(window.offset, window.limit));
    let cancel = CancelSearch(control.clone());
    let worker = tokio::task::spawn_blocking(move || {
        let mut window = window;
        operation(&control, &mut window)?;
        control.publish(&window);
        Ok::<_, String>(())
    });
    let timed_out = match tokio::time::timeout(timeout, worker).await {
        Err(_) => true,
        Ok(joined) => match joined.map_err(|error| error.to_string())? {
            Err(error) if error == DEADLINE_MESSAGE => true,
            Err(error) => return Err(error),
            Ok(()) => false,
        },
    };
    let mut results = cancel.0.results.lock().expect("search results");
    results.timed_out = timed_out;
    Ok(std::mem::replace(
        &mut *results,
        SearchResults::new(OutputWindow::new(0, 0)),
    ))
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

pub(super) fn in_scope(target: &Path, root: &Path, closed: &[PathBuf]) -> bool {
    target.starts_with(root) && !closed.iter().any(|place| target.starts_with(place))
}

/// Stable depth-first order makes byte continuations repeatable. Check the
/// canonical target of every link before exposing a name or opening a file.
pub(super) fn walk_files(
    root: &Path,
    workspace_root: &Path,
    closed: &[PathBuf],
    glob: Option<&FileGlob>,
    control: &SearchControl,
    mut visit: impl FnMut(&Path) -> Result<(), String>,
) -> Result<(), String> {
    let mut visited = std::collections::HashSet::new();
    let mut stack = vec![(root.to_owned(), false)];
    while let Some((path, regular)) = stack.pop() {
        control.check()?;
        let mut visit_file = || {
            let relative = path
                .strip_prefix(root)
                .expect("entry beneath requested directory");
            if glob.is_none_or(|pattern| matches_glob(pattern, relative)) {
                visit(&path)?;
            }
            Ok::<_, String>(())
        };
        if regular {
            visit_file()?;
            continue;
        }
        let requested = path == root;
        let inspect = || -> std::io::Result<_> {
            let canonical = path.canonicalize()?;
            let metadata = canonical.metadata()?;
            Ok((canonical, metadata))
        };
        let (canonical, metadata) = match inspect() {
            Ok(pair) => pair,
            Err(e) if requested => return Err(format!("Cannot search {}: {e}", root.display())),
            Err(error) => {
                control.skipped(&path, error);
                continue;
            }
        };
        if !in_scope(&canonical, workspace_root, closed) {
            if requested {
                return Err(format!(
                    "Search path is outside the workspace: {}",
                    root.display()
                ));
            }
            continue;
        }
        if metadata.is_file() && !requested {
            visit_file()?;
            continue;
        }
        if !metadata.is_dir() {
            if requested {
                return Err(format!("Not a directory: {}", root.display()));
            }
            continue;
        }
        // A single component anchored with ./ only matches direct children
        // unless it is the recursive wildcard itself.
        if !requested
            && glob.is_some_and(|g| {
                let pattern = g.pattern.as_str();
                g.relative && pattern != "**" && !pattern.contains('/')
            })
        {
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
            Err(error) => {
                control.skipped(&path, error);
                continue;
            }
        };
        let start = stack.len();
        for entry in entries {
            control.check()?;
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    control.skipped(&path, error);
                    continue;
                }
            };
            // A regular entry belongs to the canonical directory we just
            // opened. Resolve links here, and recheck files before reading.
            let regular = entry.file_type().is_ok_and(|kind| kind.is_file());
            if regular && !closed.is_empty() && !in_scope(&entry.path(), workspace_root, closed) {
                continue;
            }
            stack.push((path.join(entry.file_name()), regular));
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
    async fn anchored_recursive_wildcard_reaches_nested_files() {
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = MockToolContext::new("agent", "session");
        ctx.working_directory = dir.path().into();
        fs::create_dir(dir.path().join("nested")).unwrap();
        fs::write(dir.path().join("nested/file.rs"), "needle").unwrap();
        let list = FileListTool {
            max_output_bytes: 100,
        };
        let search = FileSearchTool {
            max_output_bytes: 100,
        };
        let names = list.execute(json!({"glob":"./**"}), &ctx).await.unwrap();
        let hits = search
            .execute(json!({"glob":"./**","pattern":"needle"}), &ctx)
            .await
            .unwrap();
        assert_eq!(names["output"], "nested/file.rs");
        assert_eq!(hits["output"], "nested/file.rs:1: needle");
    }

    #[tokio::test]
    async fn ignored_files_remain_searchable_and_pages_keep_walk_order() {
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = MockToolContext::new("agent", "session");
        ctx.working_directory = dir.path().into();
        fs::write(dir.path().join(".gitignore"), "*.rs\n").unwrap();
        let mut expected = Vec::new();
        for n in 0..24 {
            let name = format!("{n:02}.rs");
            let padding = if n == 0 {
                "a".repeat(100_000)
            } else {
                String::new()
            };
            fs::write(dir.path().join(&name), format!("{padding}\n😀 hit\nhit")).unwrap();
            expected.push(format!("{name}:2: 😀 hit\n{name}:3: hit"));
        }
        let expected = expected.join("\n");
        let tool = FileSearchTool {
            max_output_bytes: 1000,
        };
        for size in [10, 73, 1000] {
            let mut args = json!({"pattern":"hit","max_output_bytes":size});
            let mut output = String::new();
            loop {
                let page = tool.execute(args, &ctx).await.unwrap();
                assert!(page.get("partial").is_none());
                output.push_str(page["output"].as_str().unwrap());
                if page.get("follow_up").is_none() {
                    break;
                }
                assert_eq!(page["total_bytes"], expected.len());
                assert_eq!(page["next_offset_bytes"], output.len());
                args = page["follow_up"]["arguments"].clone();
            }
            assert_eq!(output, expected);
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_canonical_directory_excludes_closed_files_even_through_aliases() {
        use super::{Duration, OutputWindow, SearchControl, walk_files};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::create_dir(root.join("folder")).unwrap();
        fs::write(root.join("folder/visible"), "yes").unwrap();
        fs::write(root.join("folder/closed"), "no").unwrap();
        std::os::unix::fs::symlink("folder", root.join("alias")).unwrap();
        std::os::unix::fs::symlink("folder/closed", root.join("link")).unwrap();
        let control = SearchControl::new(Duration::from_secs(5), OutputWindow::new(0, 100));
        let mut paths = Vec::new();
        walk_files(
            &root,
            &root,
            &[root.join("folder/closed")],
            None,
            &control,
            |path| {
                paths.push(path.to_owned());
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(paths, [root.join("alias/visible")]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn incomplete_walks_report_the_gap_with_and_without_hits() {
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = MockToolContext::new("agent", "session");
        ctx.working_directory = dir.path().into();
        fs::write(dir.path().join("seen.rs"), "marker").unwrap();
        std::os::unix::fs::symlink("missing", dir.path().join("broken")).unwrap();
        let list = FileListTool {
            max_output_bytes: 100,
        };
        let search = FileSearchTool {
            max_output_bytes: 100,
        };
        for (page, output) in [
            (
                list.execute(json!({"glob":"*.rs"}), &ctx).await.unwrap(),
                "seen.rs",
            ),
            (
                list.execute(json!({"glob":"*.md"}), &ctx).await.unwrap(),
                "",
            ),
            (
                search
                    .execute(json!({"pattern":"marker"}), &ctx)
                    .await
                    .unwrap(),
                "seen.rs:1: marker",
            ),
            (
                search
                    .execute(json!({"pattern":"absent"}), &ctx)
                    .await
                    .unwrap(),
                "",
            ),
        ] {
            assert_eq!(page["partial"], true, "{page}");
            assert_eq!(page["skipped"], 1);
            assert!(page["first_error"].as_str().unwrap().contains("broken"));
            assert_eq!(page["output"], output);
        }
    }

    #[tokio::test]
    async fn deadline_keeps_published_entries_even_if_a_read_is_still_blocked() {
        use super::{Duration, OutputWindow, run_search};
        let (release, blocked) = std::sync::mpsc::channel();
        let results = run_search(
            Duration::from_millis(200),
            OutputWindow::new(0, 4),
            move |control, window| {
                window.entry("first");
                control.publish(window);
                blocked.recv_timeout(Duration::from_secs(5)).unwrap();
                control.check()
            },
        )
        .await
        .unwrap();
        release.send(()).unwrap();
        let page = results
            .result("file_list", json!({"glob":"*"}), String::new())
            .unwrap();
        assert_eq!(page["output"], "firs");
        assert_eq!(page["partial"], true);
        assert_eq!(page["timed_out"], true);
        assert_eq!(page["follow_up"]["arguments"]["offset_bytes"], 4);
    }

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
