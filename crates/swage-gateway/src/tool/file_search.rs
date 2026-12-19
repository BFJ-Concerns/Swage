//! File search tool — searches file contents by pattern within the workspace.
//!
//! Walks the directory tree, skipping hidden directories, node_modules, target,
//! and .git. Returns matching lines in "path:line_number: content" format,
//! truncated if the total output exceeds the configured size limit. Binary
//! files are recognised from their leading bytes and never read in full.

use std::io::{self, Cursor, Read};
use std::path::{Path, PathBuf};

use super::call_limits;
use async_trait::async_trait;
use serde_json::{Value, json};
use swage_core::ToolError;
use swage_protocol::client::question::LocationAccess;
use swage_tool::context::ToolContext;

use super::{
    file_discovery::{
        FileGlob, SearchControl, file_glob, glob_schema, in_scope, matches_glob, run_search,
        walk_files,
    },
    output_window::{OutputWindow, optional_offset_bytes},
};
use crate::tool::Tool;
use crate::tool::workspace::{
    closed_places, location_approval_error, read_text_sample, resolve_context_path,
};

// ---------------------------------------------------------------------------
// Implementation
// ---------------------------------------------------------------------------

pub struct FileSearchTool {
    pub max_output_bytes: usize,
}

#[async_trait]
impl Tool for FileSearchTool {
    fn effect(&self, _params: &Value) -> swage_tool::session_policy::CallEffect {
        swage_tool::session_policy::CallEffect::Observe
    }

    fn name(&self) -> &str {
        "file_search"
    }

    fn display_hints(&self) -> swage_tool::tool::ToolDisplayHints {
        swage_tool::tool::ToolDisplayHints {
            summary_param: Some("pattern"),
        }
    }

    fn description(&self) -> &str {
        "Find a literal substring in one text file or a directory tree. Return matching \
         lines with paths and line numbers, or one path per matching file with `files_only`. \
         Use `glob` to filter names and `file_list` to find files by name alone. \
         Skip binary files, hidden directories and build and dependency directories such as \
         `target` and `node_modules`. A cut result gives a `follow_up` call. \
         `partial` means some paths could not be read or time ran out. Narrow `path` or `glob` to retry."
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
                "glob": glob_schema("Omit to search files of every name."),
                "case_sensitive": {
                    "type":"boolean",
                    "description":"Match the exact case of the text. Defaults to ignoring case."
                },
                "files_only": {
                    "type":"boolean",
                    "description":"Return each matching path once. Omit or set false for matching lines."
                },
                "pattern": {
                    "type": "string",
                    "description": "The text to find, matched wherever it occurs within a line."
                },
                "path": {
                    "type": "string",
                    "description": "The file or directory to search: relative to the session's working directory, or absolute for one elsewhere the session has been allowed to reach. Omit to search the working directory."
                },
                "offset_bytes": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "Where to carry on a cut result: its `next_offset_bytes`, with all search options unchanged."
                }
            },
            "required": ["pattern"], "additionalProperties": false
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
        let pattern_arg =
            params["pattern"]
                .as_str()
                .ok_or_else(|| ToolError::InvalidParameters {
                    name: self.name().to_owned(),
                    message: "Missing required argument: pattern".to_owned(),
                })?;
        let case_sensitive = params["case_sensitive"].as_bool().unwrap_or(false);
        let files_only = params["files_only"].as_bool().unwrap_or(false);
        let pattern = if case_sensitive {
            pattern_arg.to_owned()
        } else {
            pattern_arg.to_lowercase()
        };
        let offset_bytes = optional_offset_bytes(&params, self.name())?;

        // Optional subdirectory — default to workspace root.
        let path_arg = params["path"].as_str().unwrap_or(".");
        let glob = file_glob(&params, self.name())?;
        let resolved = resolve_context_path(ctx, path_arg).map_err(|_| {
            location_approval_error(self.name(), ctx, path_arg, LocationAccess::Read, true)
        })?;

        let cap = call_limits::page_size(&params, self.name(), self.max_output_bytes)?;
        if cap == 0 {
            return Err(ToolError::InvalidParameters {
                name: self.name().into(),
                message: "max_output_bytes must be positive".into(),
            });
        }
        let empty = format!("No matches found for pattern: {pattern_arg}");
        let query = SearchQuery {
            pattern,
            case_sensitive,
            files_only,
            glob,
            working_directory: ctx.working_directory().to_owned(),
        };
        let closed = closed_places(ctx, &resolved.root);
        let timeout = call_limits::timeout(&params, self.name(), call_limits::DISCOVERY_TIMEOUT)?;
        let window = run_search(
            timeout,
            OutputWindow::new(offset_bytes, cap),
            move |control, window| {
                search_tree(
                    &resolved.path,
                    &resolved.root,
                    &closed,
                    &query,
                    window,
                    control,
                )
            },
        )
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

#[derive(Default)]
struct SearchQuery {
    pattern: String,
    case_sensitive: bool,
    files_only: bool,
    glob: Option<FileGlob>,
    working_directory: PathBuf,
}

/// Search the tree under `root`, staying within `workspace_root` and out of
/// every `closed` place: a private place the workspace root does not open.
fn search_tree(
    root: &Path,
    workspace_root: &Path,
    closed: &[PathBuf],
    query: &SearchQuery,
    window: &mut OutputWindow,
    control: &SearchControl,
) -> Result<(), String> {
    control.check()?;
    let path_error = |error: io::Error| format!("Cannot search {}: {error}", root.display());
    let canonical = root.canonicalize().map_err(path_error)?;
    if !in_scope(&canonical, workspace_root, closed) {
        return Err(format!(
            "Search path is outside the workspace: {}",
            root.display()
        ));
    }
    let metadata = canonical.metadata().map_err(path_error)?;
    if metadata.is_file() {
        if query
            .glob
            .as_ref()
            .is_some_and(|g| !matches_glob(g, Path::new(root.file_name().unwrap_or_default())))
        {
            return Ok(());
        }
        return match search_file(root, &canonical, query, window, control)? {
            FileSearchOutcome::Searched => Ok(()),
            FileSearchOutcome::NotText => Err(format!("Not a UTF-8 text file: {}", root.display())),
            FileSearchOutcome::Unreadable(error) => Err(path_error(error)),
        };
    }
    if !metadata.is_dir() {
        return Err(format!(
            "Search path is not a file or directory: {}",
            root.display()
        ));
    }
    // A continuation needs the exact byte count before each file to
    // retain only the requested slice. Never allocate up to a caller's
    // arbitrary offset in each reader.
    if window.offset == 0 {
        return search_directory(root, workspace_root, closed, query, window, control);
    }
    walk_files(
        root,
        workspace_root,
        closed,
        query.glob.as_ref(),
        control,
        |path| {
            search_candidate(path, workspace_root, closed, query, window, control)?;
            control.publish(window);
            Ok(())
        },
    )
}

fn search_candidate(
    path: &Path,
    workspace_root: &Path,
    closed: &[PathBuf],
    query: &SearchQuery,
    window: &mut OutputWindow,
    control: &SearchControl,
) -> Result<(), String> {
    control.check()?;
    // A queued path may have changed since the directory was read.
    match path.canonicalize() {
        Ok(target) if in_scope(&target, workspace_root, closed) => {
            if let FileSearchOutcome::Unreadable(error) =
                search_file(path, &target, query, window, control)?
            {
                control.skipped(path, error);
            }
        }
        Ok(_) => (),
        Err(error) => control.skipped(path, error),
    }
    Ok(())
}

/// Readers work independently, but the collector consumes replies
/// in walk order. Bounding the queue bounds both open handles and retained
/// pages, even if the first file is slow.
fn search_directory(
    root: &Path,
    workspace_root: &Path,
    closed: &[PathBuf],
    query: &SearchQuery,
    window: &mut OutputWindow,
    control: &SearchControl,
) -> Result<(), String> {
    use std::{
        sync::{Mutex, mpsc},
        thread,
    };
    struct Job {
        path: PathBuf,
        reply: mpsc::Sender<Result<OutputWindow, String>>,
    }

    let readers = thread::available_parallelism().map_or(1, |n| n.get().min(8));
    let limit = window.limit;
    let (jobs, work) = mpsc::sync_channel::<Job>(readers);
    let work = &Mutex::new(work);
    let (order, replies) =
        mpsc::sync_channel::<mpsc::Receiver<Result<OutputWindow, String>>>(readers * 2);
    thread::scope(move |scope| {
        for _ in 0..readers {
            thread::Builder::new()
                .spawn_scoped(scope, move || {
                    loop {
                        let job = work.lock().expect("file queue").recv();
                        let Ok(Job { path, reply }) = job else {
                            break;
                        };
                        let mut page = OutputWindow::new(0, limit);
                        let result = search_candidate(
                            &path,
                            workspace_root,
                            closed,
                            query,
                            &mut page,
                            control,
                        )
                        .map(|()| page);
                        // The collector can leave on a deadline. Drain already
                        // queued work so a blocked sender can also observe it.
                        let _ = reply.send(result);
                    }
                })
                .map_err(|e| e.to_string())?;
        }
        let collector = thread::Builder::new()
            .spawn_scoped(scope, move || {
                for reply in replies {
                    let page = reply.recv().map_err(|e| e.to_string())??;
                    if page.matches > 0 {
                        window.entry(&page.output);
                        window.total_bytes += page.total_bytes - page.output.len();
                        window.matches += page.matches - 1;
                        control.publish(window);
                    }
                }
                Ok::<_, String>(())
            })
            .map_err(|e| e.to_string())?;
        let walked = walk_files(
            root,
            workspace_root,
            closed,
            query.glob.as_ref(),
            control,
            |path| {
                let (reply, result) = mpsc::channel();
                order.send(result).map_err(|e| e.to_string())?;
                jobs.send(Job {
                    path: path.to_owned(),
                    reply,
                })
                .map_err(|e| e.to_string())
            },
        );
        drop(order);
        drop(jobs);
        collector
            .join()
            .map_err(|_| "File search collector panicked".to_owned())??;
        walked
    })
}

enum FileSearchOutcome {
    Searched,
    NotText,
    Unreadable(io::Error),
}

fn search_file(
    path: &Path,
    canonical: &Path,
    query: &SearchQuery,
    window: &mut OutputWindow,
    control: &SearchControl,
) -> Result<FileSearchOutcome, String> {
    let file = match super::workspace::open_for_read(canonical) {
        Ok(file) => file,
        Err(error) => return Ok(FileSearchOutcome::Unreadable(error)),
    };
    let rel = path
        .strip_prefix(&query.working_directory)
        .unwrap_or(path)
        .to_string_lossy();
    search_stream(file, &rel, query, window, control)
}

/// Streams UTF-8 and matching lines with bounded retention, committing a file's
/// results only after all its bytes have proved readable as text.
fn search_stream(
    mut source: impl Read,
    rel: &str,
    query: &SearchQuery,
    window: &mut OutputWindow,
    control: &SearchControl,
) -> Result<FileSearchOutcome, String> {
    control.check()?;
    let sample = match read_text_sample(&mut source) {
        Ok(Some(sample)) => sample,
        Ok(None) => return Ok(FileSearchOutcome::NotText),
        Err(error) => return Ok(FileSearchOutcome::Unreadable(error)),
    };
    let mut source = Cursor::new(sample).chain(source);
    let mut file_window = OutputWindow::new(window.offset, window.limit);
    file_window.total_bytes = window.total_bytes;
    file_window.matches = window.matches;
    file_window.boundary = window.boundary;
    let mut line_window = OutputWindow::new(window.offset, window.limit);
    let mut line_number = 1;
    let mut line_started = false;
    let mut matcher = None;
    let mut pending_cr = false;
    let mut pending = Vec::with_capacity(8196);
    let mut chunk = [0u8; 8192];
    loop {
        control.check()?;
        let n = match source.read(&mut chunk) {
            Ok(n) => n,
            Err(error) => return Ok(FileSearchOutcome::Unreadable(error)),
        };
        pending.extend_from_slice(&chunk[..n]);
        let valid = match std::str::from_utf8(&pending) {
            Ok(text) => text.len(),
            Err(error) if error.error_len().is_none() && n != 0 => error.valid_up_to(),
            Err(_) => return Ok(FileSearchOutcome::NotText),
        };
        let text = std::str::from_utf8(&pending[..valid]).expect("validated prefix");
        for piece in text.split_inclusive('\n') {
            // Keep validating the rest of a matching file before returning its name.
            if query.files_only && file_window.matches > window.matches {
                break;
            }
            let complete = piece.ends_with('\n');
            let line = piece.strip_suffix('\n').unwrap_or(piece);
            let body = line.strip_suffix('\r').unwrap_or(line);
            if !line_started && complete {
                // Most lines need neither streaming match state nor a provisional result.
                let hit = if query.case_sensitive {
                    body.contains(&query.pattern)
                } else {
                    body.to_lowercase().contains(&query.pattern)
                };
                if hit {
                    if query.files_only {
                        file_window.entry(rel);
                    } else {
                        file_window.entry(&format!("{rel}:{line_number}: "));
                        file_window.push(body);
                    }
                }
                line_number += 1;
                continue;
            }
            let matcher = matcher
                .get_or_insert_with(|| LineMatcher::new(&query.pattern, query.case_sensitive));
            if !line_started {
                line_window.output.clear();
                line_window.total_bytes = file_window.total_bytes;
                line_window.boundary = file_window.boundary;
                if file_window.matches > 0 {
                    line_window.push("\n");
                }
                line_window.push(&format!("{rel}:{line_number}: "));
                line_started = true;
            }
            if pending_cr && piece != "\n" {
                line_window.push("\r");
                matcher.push('\r');
            }
            pending_cr = !complete && line.ends_with('\r');
            line_window.push(body);
            for ch in body.chars() {
                matcher.push(ch);
            }
            if complete {
                if matcher.matched() {
                    if query.files_only {
                        file_window.entry(rel);
                    } else {
                        file_window.commit_line(&line_window);
                    }
                }
                line_number += 1;
                line_started = false;
                matcher.reset();
            }
        }
        pending.drain(..valid);
        if n == 0 {
            break;
        }
    }
    if line_started && let Some(matcher) = &mut matcher {
        if pending_cr {
            line_window.push("\r");
            matcher.push('\r');
        }
        if matcher.matched() {
            if query.files_only {
                file_window.entry(rel);
            } else {
                file_window.commit_line(&line_window);
            }
        }
    }
    window.output.push_str(&file_window.output);
    window.matches = file_window.matches;
    window.total_bytes = file_window.total_bytes;
    window.boundary = file_window.boundary;
    Ok(FileSearchOutcome::Searched)
}

#[cfg(test)]
fn search_into(
    source: impl Read,
    rel: &str,
    pattern: &str,
    window: &mut OutputWindow,
    control: &SearchControl,
) -> Result<FileSearchOutcome, String> {
    search_stream(
        source,
        rel,
        &SearchQuery {
            pattern: pattern.into(),
            ..Default::default()
        },
        window,
        control,
    )
}

#[derive(Clone)]
struct MatchState {
    position: usize,
    matched: bool,
}

impl MatchState {
    fn push(&mut self, ch: char, needle: &[char], prefix: &[usize]) {
        if self.matched {
            return;
        }
        while self.position > 0 && needle[self.position] != ch {
            self.position = prefix[self.position - 1];
        }
        if needle[self.position] == ch {
            self.position += 1;
        }
        if self.position == needle.len() {
            self.matched = true;
        }
    }
}

/// Matches the same lowercase stream as `str::to_lowercase`, without retaining
/// a line. A sigma after a cased character needs lookahead through arbitrarily
/// many case-ignorable characters: advance both possible match states until a
/// cased character, a boundary or line end selects the correct one.
struct LineMatcher {
    case_sensitive: bool,
    needle: Vec<char>,
    prefix: Vec<usize>,
    current: MatchState,
    final_sigma: Option<MatchState>,
    preceding_cased: bool,
}

impl LineMatcher {
    fn new(pattern: &str, case_sensitive: bool) -> Self {
        let needle: Vec<char> = pattern.chars().collect();
        let mut prefix = vec![0; needle.len()];
        for i in 1..needle.len() {
            let mut j = prefix[i - 1];
            while j > 0 && needle[i] != needle[j] {
                j = prefix[j - 1];
            }
            if needle[i] == needle[j] {
                j += 1;
            }
            prefix[i] = j;
        }
        Self {
            case_sensitive,
            current: MatchState {
                position: 0,
                matched: needle.is_empty(),
            },
            needle,
            prefix,
            final_sigma: None,
            preceding_cased: false,
        }
    }

    fn reset(&mut self) {
        self.current = MatchState {
            position: 0,
            matched: self.needle.is_empty(),
        };
        self.final_sigma = None;
        self.preceding_cased = false;
    }

    fn matched(&self) -> bool {
        self.final_sigma.as_ref().unwrap_or(&self.current).matched
    }

    fn push(&mut self, ch: char) {
        if self.current.matched && self.final_sigma.as_ref().is_none_or(|state| state.matched) {
            return;
        }
        if self.case_sensitive {
            self.current.push(ch, &self.needle, &self.prefix);
            return;
        }
        let (ignorable, cased) = case_context(ch);
        if !ignorable
            && let Some(final_sigma) = self.final_sigma.take()
            && !cased
        {
            self.current = final_sigma;
        }
        if ch == 'Σ' && self.preceding_cased {
            let mut final_sigma = self.current.clone();
            final_sigma.push('ς', &self.needle, &self.prefix);
            self.current.push('σ', &self.needle, &self.prefix);
            self.final_sigma = Some(final_sigma);
        } else {
            for lower in ch.to_lowercase() {
                self.current.push(lower, &self.needle, &self.prefix);
                if let Some(final_sigma) = &mut self.final_sigma {
                    final_sigma.push(lower, &self.needle, &self.prefix);
                }
            }
        }
        if !ignorable {
            self.preceding_cased = cased;
        }
    }
}

/// Classifies sigma context with the same Unicode version as pattern lowering.
/// The stable char API does not expose Case_Ignorable. Two fixed-size lowercase
/// probes distinguish a cased follower from an ignorable one: in `AΣx`, sigma
/// is non-final only for a non-ignorable cased x; appending A also makes it
/// non-final when x is ignorable. For a character that is both, ignorable takes precedence.
fn case_context(ch: char) -> (bool, bool) {
    if ch.is_ascii() {
        return (
            matches!(ch, '\'' | '.' | ':' | '^' | '`'),
            ch.is_ascii_alphabetic(),
        );
    }
    let mut probe = [0; 8];
    probe[..3].copy_from_slice("AΣ".as_bytes());
    let end = 3 + ch.encode_utf8(&mut probe[3..7]).len();
    let has_cased_follower = |bytes: &[u8]| {
        std::str::from_utf8(bytes)
            .expect("UTF-8 case probe")
            .to_lowercase()
            .chars()
            .nth(1)
            == Some('σ')
    };
    if has_cased_follower(&probe[..end]) {
        return (false, true);
    }
    probe[end] = b'A';
    (has_cased_follower(&probe[..=end]), false)
}

#[cfg(test)]
fn search_text(source: impl Read, rel: &str, pattern: &str) -> Option<Vec<String>> {
    let mut window = OutputWindow::new(0, usize::MAX);
    let control = SearchControl::new(std::time::Duration::from_secs(30), OutputWindow::new(0, 0));
    search_into(source, rel, pattern, &mut window, &control).unwrap();
    (window.matches > 0).then(|| window.output.lines().map(str::to_owned).collect())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use swage_tool::context::MockToolContext;
    use tempfile::TempDir;

    fn tool(dir: &TempDir) -> FileSearchTool {
        let _ = dir;
        FileSearchTool {
            max_output_bytes: 1_000_000,
        }
    }

    fn tool_with_limit(dir: &TempDir, limit: usize) -> FileSearchTool {
        let _ = dir;
        FileSearchTool {
            max_output_bytes: limit,
        }
    }

    fn ctx(dir: &TempDir) -> MockToolContext {
        let mut ctx = MockToolContext::new("agent-test", "sess-test");
        ctx.working_directory = dir.path().to_path_buf();
        ctx
    }

    #[tokio::test]
    async fn finds_match_in_file() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("notes.txt"), b"Hello world\nfoo bar\n").unwrap();
        let val = tool(&dir)
            .execute(json!({ "pattern": "hello" }), &ctx(&dir))
            .await
            .unwrap();
        let output = val["output"].as_str().unwrap();
        assert!(output.contains("notes.txt"), "got: {output}");
        assert!(output.contains(":1:"), "got: {output}");
    }

    #[tokio::test]
    async fn case_insensitive_search() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("a.txt"), b"UPPERCASE match here\n").unwrap();
        let val = tool(&dir)
            .execute(json!({ "pattern": "uppercase" }), &ctx(&dir))
            .await
            .unwrap();
        let output = val["output"].as_str().unwrap();
        assert!(output.contains("a.txt"), "got: {output}");
    }

    #[tokio::test]
    async fn no_match_returns_message_not_error() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("a.txt"), b"nothing relevant\n").unwrap();
        let val = tool(&dir)
            .execute(json!({ "pattern": "xyzzy_no_match" }), &ctx(&dir))
            .await
            .unwrap();
        assert!(val["output"].as_str().unwrap().contains("No matches"));
    }

    #[tokio::test]
    async fn searches_multiple_files() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("a.txt"), b"foo in a\n").unwrap();
        std::fs::write(dir.path().join("b.txt"), b"foo in b\n").unwrap();
        let val = tool(&dir)
            .execute(json!({ "pattern": "foo" }), &ctx(&dir))
            .await
            .unwrap();
        let output = val["output"].as_str().unwrap();
        assert!(output.contains("a.txt"), "got: {output}");
        assert!(output.contains("b.txt"), "got: {output}");
    }

    #[tokio::test]
    async fn scoped_path_restricts_search() {
        let dir = TempDir::new().unwrap();
        let sub = dir.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(sub.join("inside.txt"), b"target pattern\n").unwrap();
        std::fs::write(dir.path().join("outside.txt"), b"target pattern\n").unwrap();

        let val = tool(&dir)
            .execute(json!({ "pattern": "target", "path": "sub" }), &ctx(&dir))
            .await
            .unwrap();
        let output = val["output"].as_str().unwrap();
        assert!(output.contains("inside.txt"), "got: {output}");
        // The outside file should not appear in a scoped search.
        assert!(!output.contains("outside.txt"), "got: {output}");
    }

    #[tokio::test]
    async fn a_file_path_searches_that_file() {
        let dir = TempDir::new().unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        std::fs::write(dir.path().join("sub/notes.txt"), b"first\ntarget here\n").unwrap();
        std::fs::write(dir.path().join("sub/other.txt"), b"target too\n").unwrap();
        let val = tool(&dir)
            .execute(
                json!({ "pattern": "target", "path": "sub/notes.txt" }),
                &ctx(&dir),
            )
            .await
            .unwrap();
        assert_eq!(val["output"], "sub/notes.txt:2: target here");
    }

    #[tokio::test]
    async fn continuation_advances_when_a_character_is_wider_than_the_budget() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("x"), "match 😀\nmatch again\n").unwrap();
        let tool = tool_with_limit(&dir, 3);
        let ctx = ctx(&dir);
        let mut arguments = json!({"path": "x", "pattern": "match"});
        let mut offset = 0;
        let mut output = String::new();
        loop {
            let result = tool.execute(arguments, &ctx).await.unwrap();
            output.push_str(result["output"].as_str().unwrap());
            let Some(next) = result["next_offset_bytes"].as_u64() else {
                break;
            };
            assert!(next > offset, "continuation stalled: {result}");
            assert_eq!(next as usize, output.len());
            offset = next;
            arguments = result["follow_up"]["arguments"].clone();
        }
        assert_eq!(output, "x:1: match 😀\nx:2: match again");
    }

    #[tokio::test]
    async fn explicitly_named_files_report_missing_and_non_text_paths() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("binary.bin"), b"\0needle").unwrap();
        for (path, expected) in [
            ("absent.txt", "Cannot search"),
            ("binary.bin", "Not a UTF-8 text file"),
        ] {
            let error = tool(&dir)
                .execute(json!({"path": path, "pattern": "needle"}), &ctx(&dir))
                .await
                .unwrap_err()
                .to_string();
            assert!(error.contains(expected) && error.contains(path), "{error}");
        }
    }

    /// A directory the search was asked for that cannot be read fails with
    /// the reason; one inside it that cannot be read makes the result partial.
    #[tokio::test]
    async fn a_requested_directory_that_cannot_be_read_fails() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let closed = dir.path().join("closed");
        std::fs::create_dir(&closed).unwrap();
        std::fs::write(closed.join("notes.txt"), "needle").unwrap();
        std::fs::write(dir.path().join("open.txt"), "needle").unwrap();
        std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read_dir(&closed).is_ok() {
            // Running with the privilege to read any directory: nothing to see.
            std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o755)).unwrap();
            return;
        }

        let requested = tool(&dir)
            .execute(json!({"path": "closed", "pattern": "needle"}), &ctx(&dir))
            .await;
        let walked = tool(&dir)
            .execute(json!({"pattern": "needle"}), &ctx(&dir))
            .await;
        std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o755)).unwrap();

        let error = requested.unwrap_err().to_string();
        assert!(
            error.contains("Cannot search") && error.contains("closed"),
            "{error}"
        );
        let walked = walked.unwrap();
        assert_eq!(walked["partial"], true);
        assert_eq!(walked["skipped"], 1);
        assert!(walked["first_error"].as_str().unwrap().contains("closed"));
        let output = walked["output"].as_str().unwrap();
        assert!(output.contains("open.txt"), "{output}");
    }

    #[tokio::test]
    async fn skips_binary_files() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("binary.bin"), b"\x00\x01\x02pattern\x03").unwrap();
        let val = tool(&dir)
            .execute(json!({ "pattern": "pattern" }), &ctx(&dir))
            .await
            .unwrap();
        assert!(!val["output"].as_str().unwrap().contains("binary.bin"));
    }

    /// An endless stream of NUL bytes, standing in for a binary file too large
    /// to hold in memory. Reading more than a mebibyte of it fails the test.
    struct EndlessBinary {
        consumed: usize,
    }

    impl Read for EndlessBinary {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            assert!(
                self.consumed < 1 << 20,
                "binary content was read past its classification sample"
            );
            buf.fill(0);
            self.consumed += buf.len();
            Ok(buf.len())
        }
    }

    #[test]
    fn binary_content_is_not_read_past_its_sample() {
        let source = EndlessBinary { consumed: 0 };
        assert_eq!(search_text(source, "model.gguf", "pattern"), None);
    }

    #[tokio::test]
    async fn finds_matches_across_and_past_the_classification_sample() {
        let dir = TempDir::new().unwrap();
        let mut content = "a".repeat(8188);
        content.push_str(" needle one\n");
        content.push_str(&"filler\n".repeat(2000));
        content.push_str("needle two\n");
        std::fs::write(dir.path().join("long.txt"), content).unwrap();

        let val = tool(&dir)
            .execute(json!({ "pattern": "needle" }), &ctx(&dir))
            .await
            .unwrap();
        let output = val["output"].as_str().unwrap();
        assert!(output.starts_with("long.txt:1: aaa"), "got: {output}");
        assert!(output.contains(" needle one\n"), "got: {output}");
        assert!(
            output.ends_with("\nlong.txt:2002: needle two"),
            "got: {output}"
        );
    }

    #[tokio::test]
    async fn skips_non_utf8_file_even_after_a_match() {
        let dir = TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("latin1.txt"),
            b"needle first\ncaf\xe9 later\n",
        )
        .unwrap();
        let val = tool(&dir)
            .execute(json!({ "pattern": "needle" }), &ctx(&dir))
            .await
            .unwrap();
        assert!(
            val["output"].as_str().unwrap().contains("No matches"),
            "got: {}",
            val["output"]
        );
    }

    #[tokio::test]
    async fn truncates_large_results() {
        let dir = TempDir::new().unwrap();
        let content: String = (1..=50).map(|i| format!("match line {i}\n")).collect();
        std::fs::write(dir.path().join("big.txt"), content.as_bytes()).unwrap();
        let val = tool_with_limit(&dir, 50)
            .execute(json!({ "pattern": "match" }), &ctx(&dir))
            .await
            .unwrap();
        let output = val["output"].as_str().unwrap();
        assert!(
            output.len() <= 50,
            "output should be truncated: len={}",
            output.len()
        );
        assert_eq!(val["truncated"], json!(true));
        assert!(val["total_bytes"].as_u64().unwrap() > 50);
    }

    #[tokio::test]
    async fn truncated_search_returns_follow_up_offset() {
        let dir = TempDir::new().unwrap();
        let content: String = (1..=20).map(|i| format!("match line {i}\n")).collect();
        std::fs::write(dir.path().join("big.txt"), content.as_bytes()).unwrap();

        let val = tool_with_limit(&dir, 40)
            .execute(json!({ "pattern": "match", "path": "." }), &ctx(&dir))
            .await
            .unwrap();

        assert_eq!(val["truncated"], json!(true));
        assert_eq!(val["offset_bytes"], json!(0));
        let next_offset = val["next_offset_bytes"]
            .as_u64()
            .expect("truncated search should include next offset");
        assert!(next_offset > 0);
        assert_eq!(val["follow_up"]["tool"], json!("file_search"));
        assert_eq!(val["follow_up"]["arguments"]["pattern"], json!("match"));
        assert_eq!(val["follow_up"]["arguments"]["path"], json!("."));
        assert_eq!(
            val["follow_up"]["arguments"]["offset_bytes"],
            json!(next_offset)
        );
    }

    #[tokio::test]
    async fn offset_search_continues_from_prior_truncation() {
        let dir = TempDir::new().unwrap();
        let content: String = (1..=20).map(|i| format!("match line {i}\n")).collect();
        std::fs::write(dir.path().join("big.txt"), content.as_bytes()).unwrap();

        let first = tool_with_limit(&dir, 40)
            .execute(json!({ "pattern": "match" }), &ctx(&dir))
            .await
            .unwrap();
        let next_offset = first["next_offset_bytes"]
            .as_u64()
            .expect("first surface should be truncated");

        let second = tool_with_limit(&dir, 40)
            .execute(
                json!({ "pattern": "match", "offset_bytes": next_offset }),
                &ctx(&dir),
            )
            .await
            .unwrap();

        assert_ne!(first["output"], second["output"]);
        assert_eq!(second["offset_bytes"], json!(next_offset));
        assert_eq!(second["total_bytes"], first["total_bytes"]);
    }

    #[tokio::test]
    async fn offset_beyond_the_result_is_rejected_after_searching() {
        use swage_protocol::client::conversation::{ToolExecution, ToolOutcome};

        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("test.txt"), "match this").unwrap();
        for pattern in ["match", "unmatched"] {
            let error = tool(&dir)
                .execute(json!({"pattern": pattern, "offset_bytes": 100}), &ctx(&dir))
                .await
                .unwrap_err()
                .execution_uncertain();
            assert_eq!(
                error.execution(),
                ToolExecution {
                    outcome: ToolOutcome::Rejected,
                    ..ToolExecution::failed()
                }
            );
            let message = swage_agent::agent::format_tool_error_for_model(&error);
            assert!(message.contains("operation ran before its result was rejected"));
        }
    }

    #[tokio::test]
    async fn rejects_path_outside_workspace() {
        let dir = TempDir::new().unwrap();
        let err = tool(&dir)
            .execute(json!({ "pattern": "x", "path": "../../etc" }), &ctx(&dir))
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
}

#[cfg(test)]
mod regression_tests {
    use super::*;
    fn control() -> SearchControl {
        SearchControl::new(std::time::Duration::from_secs(2), OutputWindow::new(0, 0))
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn regression_search_confines_symlinks_and_stops_cycles() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("inside"), "needle").unwrap();
        std::fs::write(outside.path().join("outside"), "needle").unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("escape")).unwrap();
        std::os::unix::fs::symlink(
            outside.path().join("outside"),
            dir.path().join("file-escape"),
        )
        .unwrap();
        std::os::unix::fs::symlink(dir.path(), dir.path().join("cycle")).unwrap();
        let mut ctx = swage_tool::context::MockToolContext::new("agent", "session");
        ctx.working_directory = dir.path().into();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            FileSearchTool {
                max_output_bytes: 1000,
            }
            .execute(json!({"pattern":"needle"}), &ctx),
        )
        .await;
        assert!(result.is_ok(), "search did not stop at symlink cycle");
        assert_eq!(result.unwrap().unwrap()["output"], "inside:1: needle");
    }
    #[test]
    fn regression_search_large_file_after_window_fills() {
        const LIMIT: usize = 100_000;
        const LINES: usize = 2_000;
        let first_line = "needle ".repeat(14_286);
        let text = format!("{first_line}\n{}needle tail\n", "x\n".repeat(LINES));
        let mut window = OutputWindow::new(0, LIMIT);
        let control = SearchControl::new(
            std::time::Duration::from_secs(86_400),
            OutputWindow::new(0, 0),
        );

        search_into(
            text.as_bytes(),
            "large.txt",
            "needle",
            &mut window,
            &control,
        )
        .unwrap();
        let expected = format!(
            "large.txt:1: {first_line}\nlarge.txt:{}: needle tail",
            LINES + 2
        );
        assert_eq!(window.output, expected[..LIMIT]);
        assert_eq!(window.total_bytes, expected.len());
        assert_eq!(window.matches, 2, "search must still find the tail match");
    }

    #[test]
    fn regression_search_retains_window_counts_and_rejects_invalid_files() {
        let text = "needle\n".repeat(10_000);
        let mut window = OutputWindow::new(100, 37);
        search_into(text.as_bytes(), "notes", "needle", &mut window, &control()).unwrap();
        let expected = (1..=10_000)
            .map(|n| format!("notes:{n}: needle"))
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(window.output, expected[100..137]);
        assert_eq!(window.matches, 10_000);
        assert_eq!(window.total_bytes, expected.len());
        let mut invalid = text.into_bytes();
        invalid.push(0xff);
        search_into(
            invalid.as_slice(),
            "invalid",
            "needle",
            &mut window,
            &control(),
        )
        .unwrap();
        assert_eq!(
            window.matches, 10_000,
            "invalid file committed provisional matches"
        );
        struct SampleOnly {
            consumed: usize,
        }
        impl Read for SampleOnly {
            fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
                assert!(
                    self.consumed + buffer.len() <= 8192,
                    "binary search read past its classification sample"
                );
                buffer.fill(0);
                self.consumed += buffer.len();
                Ok(buffer.len())
            }
        }
        let mut binary = OutputWindow::new(0, 37);
        search_into(
            SampleOnly { consumed: 0 },
            "binary",
            "needle",
            &mut binary,
            &control(),
        )
        .unwrap();
        assert_eq!(binary.matches, 0);
    }
    #[test]
    fn regression_search_preserves_crlf_unicode_and_byte_offsets() {
        let mut window = OutputWindow::new(0, 100);
        search_into(
            "CAFÉ needle\r\nother needle\n".as_bytes(),
            "notes",
            "café",
            &mut window,
            &control(),
        )
        .unwrap();
        assert_eq!(window.output, "notes:1: CAFÉ needle");
    }
    #[tokio::test]
    async fn regression_search_deadline_is_enforced() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("notes"), "needle").unwrap();
        let path = dir.path().to_path_buf();
        let result = run_search(
            std::time::Duration::ZERO,
            OutputWindow::new(0, 100),
            move |control, window| {
                search_tree(
                    &path,
                    &path,
                    &[],
                    &SearchQuery {
                        pattern: "needle".into(),
                        ..Default::default()
                    },
                    window,
                    control,
                )
            },
        )
        .await;
        let page = result
            .unwrap()
            .result("file_search", serde_json::json!({}), "No matches".into())
            .unwrap();
        assert_eq!(page["partial"], true);
        assert_eq!(page["timed_out"], true);
        assert_eq!(page["output"], "");
    }
    #[tokio::test]
    async fn regression_search_cancellation_reaches_worker() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        struct SlowText {
            reads: usize,
            started: Arc<AtomicBool>,
        }
        impl Read for SlowText {
            fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
                self.started.store(true, Ordering::Release);
                if self.reads == 256 {
                    return Ok(0);
                }
                self.reads += 1;
                std::thread::sleep(std::time::Duration::from_millis(1));
                buffer.fill(b'a');
                Ok(buffer.len())
            }
        }
        let started = Arc::new(AtomicBool::new(false));
        let reader = SlowText {
            reads: 0,
            started: started.clone(),
        };
        let (settled, result) = tokio::sync::oneshot::channel();
        let execution = tokio::spawn(run_search(
            std::time::Duration::from_secs(2),
            OutputWindow::new(0, 32),
            move |control, window| {
                let outcome = search_into(reader, "notes", "needle", window, control);
                let _ = settled.send(outcome);
                Ok(())
            },
        ));
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while !started.load(Ordering::Acquire) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        execution.abort();
        let _ = execution.await;
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(1), result).await;
        assert!(
            outcome.is_ok(),
            "search worker continued after its caller was dropped"
        );
        assert!(
            outcome
                .unwrap()
                .unwrap()
                .is_err_and(|error| error.contains("cancelled")),
            "worker did not observe cancellation"
        );
    }
    #[tokio::test]
    async fn regression_search_preserves_contextual_unicode_lowercase() {
        let dir = tempfile::tempdir().unwrap();
        let words = [
            "ΟΣ",
            "ΟΣΑ",
            "Ο\u{301}Σ",
            "ΟΣ\u{301}",
            "ΟΣ\u{301}Α",
            "Σ",
            "AΣ'A",
            "AΣ' ",
            "ǅΣ",
            "ªΣ",
            "ΟΣ\u{345} ",
            "ΟΣ\u{200d}Α",
            "ΟΣ.Α",
            "ΟΣ:Α",
            "ΟΣ^Α",
            "ΟΣ`Α",
            "ΟΣ!Α",
            "ΟΣΣ",
            "ΟΣ\u{1ad0}Α",
            "ΟΣ\u{a7ce}",
        ];
        let text = words
            .map(|word| format!("padding padding padding padding {word}"))
            .join("\n");
        std::fs::write(dir.path().join("notes"), &text).unwrap();
        let mut ctx = swage_tool::context::MockToolContext::new("agent", "session");
        ctx.working_directory = dir.path().into();
        for pattern in [
            "ΟΣ",
            "ΟΣΑ",
            "Σ",
            "Ο\u{301}Σ",
            "AΣ'A",
            "ΟΣ\u{345}",
            "ΟΣ!Α",
            "ΟΣΣ",
            "ΟΣ\u{1ad0}Α",
            "ΟΣ\u{a7ce}",
        ] {
            let lower = pattern.to_lowercase();
            let expected = text
                .lines()
                .enumerate()
                .filter(|(_, line)| line.to_lowercase().contains(&lower))
                .map(|(i, line)| format!("notes:{}: {line}", i + 1))
                .collect::<Vec<_>>()
                .join("\n");
            assert!(
                !expected.is_empty(),
                "case has no reference matches: {pattern}"
            );
            let result = FileSearchTool {
                max_output_bytes: 10_000,
            }
            .execute(json!({"pattern":pattern}), &ctx)
            .await
            .unwrap();
            assert_eq!(
                result["output"], expected,
                "whole-line lowercase changed for {pattern}"
            );
        }
    }

    #[test]
    fn regression_search_context_spans_chunks_without_retaining_the_line() {
        let prefix = "p".repeat(8189);
        let marks = "\u{301}".repeat(12_000);
        let text = format!("{prefix}ΟΣ{marks}!\n{prefix}ΟΣ{marks}A\n");
        for pattern in ["ος", "οσ"] {
            let expected = text
                .lines()
                .enumerate()
                .filter(|(_, line)| line.to_lowercase().contains(pattern))
                .map(|(i, line)| format!("notes:{}: {line}", i + 1))
                .collect::<Vec<_>>()
                .join("\n");
            let mut window = OutputWindow::new(0, 19);
            search_into(text.as_bytes(), "notes", pattern, &mut window, &control()).unwrap();
            assert_eq!(
                window.matches, 1,
                "context across chunks changed matches for {pattern}"
            );
            assert_eq!(window.total_bytes, expected.len());
            assert_eq!(window.output, expected[..19]);
        }
    }

    #[tokio::test]
    async fn regression_existing_search_rejects_utf8_error_beyond_sample() {
        let dir = tempfile::tempdir().unwrap();
        let mut bytes = b"needle\n".repeat(2000);
        bytes.push(0xff);
        std::fs::write(dir.path().join("notes"), bytes).unwrap();
        let mut ctx = swage_tool::context::MockToolContext::new("agent", "session");
        ctx.working_directory = dir.path().into();
        let result = FileSearchTool {
            max_output_bytes: 100,
        }
        .execute(json!({"pattern":"needle"}), &ctx)
        .await
        .unwrap();
        assert!(
            result["output"].as_str().unwrap().contains("No matches"),
            "{result}"
        );
    }
}

/// Compare a warm full-tree search with ripgrep on a real checkout. Use a
/// tree without symlinks (ripgrep does not enforce workspace boundaries).
/// SEARCH_ROOT=/path/to/checkout cargo test --release -p swage-gateway --lib workspace_search_latency -- --ignored --nocapture
#[tokio::test]
#[ignore = "requires rg and a representative workspace"]
async fn workspace_search_latency() {
    use std::{process::Command, time::Instant};
    use swage_tool::context::MockToolContext;

    let mut ctx = MockToolContext::new("agent", "session");
    ctx.working_directory = PathBuf::from(
        std::env::var_os("SEARCH_ROOT").expect("set SEARCH_ROOT to the workspace to measure"),
    )
    .canonicalize()
    .unwrap();
    let tool = FileSearchTool {
        max_output_bytes: 65536,
    };
    let pattern = std::env::var("SEARCH_PATTERN").unwrap_or_else(|_| "FileSearchTool".into());
    let mut timings = [Vec::new(), Vec::new()];
    for round in 0..8 {
        let start = Instant::now();
        let result = tool
            .execute(json!({"pattern":pattern}), &ctx)
            .await
            .unwrap();
        let elapsed = start.elapsed();
        assert!(result.get("partial").is_none(), "{result}");
        let start = Instant::now();
        let rg = Command::new("rg")
            .current_dir(&ctx.working_directory)
            .args([
                "--no-config",
                "--hidden",
                "--no-ignore",
                "-g",
                "!.*/",
                "-g",
                "!target/",
                "-g",
                "!node_modules/",
                "-g",
                "!venv/",
                "-g",
                "!__pycache__/",
                "-inF",
                "-e",
                &pattern,
                ".",
            ])
            .output()
            .unwrap();
        let rg_elapsed = start.elapsed();
        assert!(matches!(rg.status.code(), Some(0 | 1)), "{:?}", rg.status);
        if round > 0 {
            timings[0].push(elapsed);
            timings[1].push(rg_elapsed);
        } else {
            eprintln!(
                "file_search output bytes: {}, rg output bytes: {}",
                result["output"].as_str().unwrap().len(),
                rg.stdout.len()
            );
        }
    }
    for (name, mut samples) in ["file_search", "rg"].into_iter().zip(timings) {
        samples.sort();
        eprintln!("{name} median {:?} over {samples:?}", samples[3]);
    }
}
