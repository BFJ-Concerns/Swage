//! Shell execution tool — runs commands in the topic's workspace directory.

use std::io;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use swage_core::ToolError;
use swage_sandbox::{MAX_SHELL_TIMEOUT_SECS, shell_timeout};
use swage_tool::context::ToolContext;
use swage_tool::tool::AboutOtherTools;
use tokio::process::{Child, Command};

use super::Tool;
use super::lone_command::Stretch;
use super::program_output::{Capture, report_page, report_streams};
use crate::programs::{self, ProgramLinks};

/// Executes shell commands in the turn workspace.
///
/// Commands run via `sh -c` with CWD set to the active ToolContext directory.
/// The two streams share `max_output_bytes`; the process group stops on timeout
/// or when execution is cancelled.
pub struct ShellTool {
    pub timeout: Duration,
    pub max_output_bytes: usize,
    pub environment: ShellEnvironment,
}

impl ShellTool {
    pub fn new(settings: &swage_config::ToolConfig, environment: ShellEnvironment) -> Self {
        Self {
            timeout: Duration::from_secs(settings.shell_timeout_secs),
            max_output_bytes: settings.max_output_bytes,
            environment,
        }
    }
}

/// What a command's environment is built from.
#[derive(Debug, Clone)]
pub enum ShellEnvironment {
    /// The process's own: inside a sandbox child, whose environment is
    /// already the constructed one the host gave it, and in a device
    /// process, which runs on the person's own machine and holds none of the
    /// gateway's secrets.
    Inherited,
    /// The constructed environment (`swage_sandbox::constructed_environment`),
    /// wherever the tool runs in the gateway, whose own environment holds
    /// what no command is given.
    Constructed,
}

pub(super) fn shell_command<'a>(params: &'a Value, name: &str) -> Result<&'a str, ToolError> {
    params["command"]
        .as_str()
        .filter(|command| !command.trim().is_empty())
        .ok_or_else(|| ToolError::InvalidParameters {
            name: name.to_owned(),
            message: "Missing or empty 'command' argument".to_owned(),
        })
}

/// The arguments with which a shell reads what a call of `tool` with
/// `arguments` would, up to `cap` bytes of it: the part of a saved file that
/// `file_read` starts at an offset.
pub(super) fn reading_as(tool: &str, arguments: &Value, cap: usize) -> Option<Value> {
    if tool != "file_read" {
        return None;
    }
    let mut from = 0;
    let mut path = None;
    let mut length = cap as u64;
    for (name, value) in arguments.as_object()? {
        match name.as_str() {
            "path" => path = value.as_str(),
            "offset_bytes" => from = value.as_u64()?,
            "max_output_bytes" => length = length.min(value.as_u64()?),
            _ => return None,
        }
    }
    let path = path?;
    // A file page must retain its own continuation. Only a kept stream
    // receives that treatment from a shell. A plain path also serves as
    // a request for the name to suggest after an edit fails.
    if arguments.get("offset_bytes").is_some() && !super::lone_command::is_saved_output(path) {
        return None;
    }
    let command = Stretch {
        path: path.to_owned(),
        from,
        length,
    }
    .command()?;
    Some(json!({ "command": command }))
}

#[async_trait]
impl Tool for ShellTool {
    fn continuation_fields(&self) -> &[&str] {
        &["stdout_follow_up", "stderr_follow_up", "follow_up"]
    }

    fn stands_in_for(&self, tool: &str, arguments: &Value) -> Option<Value> {
        reading_as(tool, arguments, self.max_output_bytes)
    }

    fn effect(&self, _params: &Value) -> swage_tool::session_policy::CallEffect {
        swage_tool::session_policy::CallEffect::Run
    }

    fn name(&self) -> &str {
        "shell"
    }

    fn display_hints(&self) -> swage_tool::tool::ToolDisplayHints {
        swage_tool::tool::ToolDisplayHints {
            summary_param: Some("command"),
        }
    }

    fn description(&self) -> &str {
        "Run a command with `sh -c` in the session's working directory. Each call is a \
         fresh shell, with nobody to type at it. Find files and search in them with `rg` \
         (ripgrep), which every shell here has, and use the other ordinary commands as you \
         need them. Read a file you know with `file_read`. Change one with `file_edit` or \
         `file_write`, where the shell's quoting cannot spoil the text.\n\n\
         Unless the person has lifted the sandbox, the command writes only in the \
         session's own folders and those named in `needs`, reads the rest of the machine, \
         and reaches the network as far as the settings allow. Private places, such as \
         keys, stored logins and Swage's own data, look empty or missing to it, so do not \
         conclude that they are. Naming the home folder opens for writing only what \
         programs keep there: the files directly in it and the folders whose names start \
         with a dot. Name any other folder in it by itself.\n\n\
         `output` holds stdout, then stderr under `stderr:`. Check `success`, and where it \
         is false `diagnostic`, which says what ended the command. One ended at its time \
         limit (`timed_out`), or stopped before it finished, comes back `partial`, with \
         what it had written where that could be collected. Whatever it changed stays \
         changed, so check that before you run it again. A stream too long to return \
         shows its beginning and its end, with a line between them that says how much was \
         left out, and one that is not UTF-8 shows the wrong bytes replaced. Where it \
         could be saved, `stdout_artifact_path` or `stderr_artifact_path` names the file \
         that holds all of it that was collected. To read what was left out, make the \
         call in `stdout_follow_up` or `stderr_follow_up` as it is given, with the tool \
         and the arguments it names: it starts where the shown beginning stops, and the \
         result of each part gives the call for the next. Do not run the command again to \
         see its output, and do not work out a place to read from yourself. Where a \
         stream was cut and the result gives no such call, it was not kept as text you \
         can read back, so narrow the command if it is safe to run again.\n\n\
         A program can fetch a stored login as it runs. `swage-login NAME` prints the \
         password, token or key, or the one-time code valid now, and `swage-login \
         --username NAME` the user name kept with it. NAME is the name `login` lists, with \
         its `login:`, in quotes where it holds a space. Have the program call it, as its \
         password command or as `$(swage-login NAME)`, so that no copy is written to a \
         file. A value it prints is blanked before you read it. The fetch asks nobody, so \
         name a login that waits for the person's yes in the `needs` of the command that \
         fetches it. A login kept for one website is given to no program. `swage-login` \
         works on the machine Swage runs on alone, until your turn ends, and a program \
         left running after its command may be refused.\n\n\
         `refused` in a result means that Swage, and not the machine, kept something from \
         the command, whatever the output blames, and `about_refused` says what to do \
         next. A refused login is there only if the program passes on the error \
         `swage-login` wrote."
    }

    fn about_other_tools(&self) -> &[AboutOtherTools] {
        &[
            AboutOtherTools {
                tools: &["file_read"],
                text: " Read a file you know with `file_read`.",
            },
            AboutOtherTools {
                tools: &["file_edit", "file_write"],
                text: " Change one with `file_edit` or `file_write`, where the shell's \
                    quoting cannot spoil the text.",
            },
        ]
    }

    fn execution_outcome(
        &self,
        result: &Value,
    ) -> swage_protocol::client::conversation::ToolExecution {
        super::program_outcome(result)
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "command": {
                    "type": "string",
                    "description": "Shell source for `sh`. Standard input is empty unless redirected."
                },
                "timeout_secs": super::call_limits::timeout_schema(Some(self.timeout)),
                (swage_tool::run_access::NEEDS): swage_tool::run_access::needs_schema()
            },
            "additionalProperties": false,
            "required": ["command"]
        })
    }

    fn validate_call(&self, params: &Value) -> Result<(), ToolError> {
        shell_command(params, self.name())?;
        shell_timeout(params, self.timeout).map(|_| ())
    }

    async fn execute(&self, params: Value, ctx: &dyn ToolContext) -> Result<Value, ToolError> {
        let command = shell_command(&params, self.name())?;
        let timeout = shell_timeout(&params, self.timeout)?;
        let page = super::lone_command::Stretch::saved_page(command, self.max_output_bytes);
        let command = page.as_ref().map_or(command, |page| page.command.as_str());
        let mut process = Command::new("sh");
        if let ShellEnvironment::Constructed = self.environment {
            swage_sandbox::construct_environment(
                &mut process,
                swage_sandbox::CommandPlacement::Host,
            );
        }
        process
            .envs(ctx.program_environment().iter().cloned())
            .envs(ctx.call_environment().iter().cloned())
            .arg("-c")
            .arg(command)
            .current_dir(ctx.working_directory())
            .stdin(std::process::Stdio::null());
        let _search = with_search(&mut process);
        run_process(
            process,
            self.name(),
            timeout,
            self.max_output_bytes,
            ctx,
            page,
        )
        .await
    }
}

/// Put ripgrep on the path of `process` where it finds none, for as long as
/// what is returned is kept.
fn with_search(process: &mut Command) -> Option<ProgramLinks> {
    let given = process
        .as_std()
        .get_envs()
        .find(|(name, _)| *name == "PATH")
        .map(|(_, path)| path.map(|path| path.to_string_lossy().into_owned()));
    let path = given.unwrap_or_else(|| std::env::var("PATH").ok());
    if programs::has_own_search(path.as_deref()) {
        return None;
    }
    // The shell is worth having without it.
    let links = ProgramLinks::search()
        .inspect_err(|error| tracing::warn!(%error, "commands run without ripgrep"))
        .ok()?;
    process.env("PATH", links.ahead_of(path.as_deref()));
    Some(links)
}

/// Both shells have the same Stop, timeout and output contract.
/// The caller sets up the command's environment, input and working directory.
pub(super) async fn run_process(
    mut process: Command,
    name: &str,
    timeout: Duration,
    cap: usize,
    ctx: &dyn ToolContext,
    page: Option<super::lone_command::SavedPage>,
) -> Result<Value, ToolError> {
    let mut attended = super::attend_program(ctx, name)?;

    process
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    // Descendants inherit this group, so dropping the executing future
    // can stop the command's whole process tree rather than just `sh`.
    process.as_std_mut().process_group(0);
    let mut child = process.spawn().map_err(|e| {
        ToolError::ExecutionFailed {
            name: name.to_owned(),
            message: format!(
                "Could not start {name} in {}: {e}",
                ctx.working_directory().display()
            ),
        }
        .before_execution()
    })?;
    let mut process_group = match ShellProcessGroup::new(&child) {
        Ok(group) => group,
        Err(error) => {
            // The command is not let run without its watcher; the shell
            // is unreaped, so its group id is still its own.
            if let Some(id) = child.id() {
                unsafe { libc::kill(-(id as libc::pid_t), libc::SIGKILL) };
            }
            let _ = child.wait().await;
            return Err(ToolError::ExecutionFailed {
                name: name.to_owned(),
                message: format!("Failed to start the command's watcher: {error}"),
            });
        }
    };

    let mut stdout = match &page {
        Some(page) => Capture::leading(page.wanted, "stdout.txt"),
        None => Capture::sharing(cap, "stdout.txt"),
    };
    let mut stderr = Capture::sharing(cap, "stderr.txt");
    let out = child.stdout.take().expect("stdout was piped");
    let err = child.stderr.take().expect("stderr was piped");
    let mut output_incomplete = None;
    let end = {
        let stopped = super::program_stop(&mut attended);
        tokio::pin!(stopped);
        // Keep both read buffers off the calling tool's future.
        let mut reads =
            Box::pin(async { tokio::try_join!(stdout.read(ctx, out), stderr.read(ctx, err),) });
        // Keep the group leader unreaped while the pipes are open. EOF
        // alone does not imply exit, so both waits share one deadline.
        // Where the command's exit and a Stop or the time limit are
        // ready together, the exit is reported: the command finished.
        // Between a Stop and the time limit, the Stop is.
        let mut drained = false;
        let end = tokio::select! {
            biased;
            result = async {
                let read = (&mut reads).await;
                drained = true;
                if let Err(error) = read {
                    output_incomplete =
                        Some(format!("Reading the command's output failed: {error}"));
                    return Err(error);
                }
                child.wait().await
            } => match result {
                Ok(status) => CommandEnd::Exited(status),
                Err(error) => CommandEnd::Failed(error),
            },
            by = &mut stopped => CommandEnd::Stopped(by),
            () = tokio::time::sleep(timeout) => CommandEnd::TimedOut,
        };
        if matches!(end, CommandEnd::Exited(_)) {
            process_group.disarm();
        } else {
            kill_child(&mut child, &mut process_group).await;
            if !drained {
                // An escaped descendant can hold a pipe open. Leave
                // half the Stop budget for saving and sending the reply.
                let finish = |by: tokio::time::Instant| {
                    let now = tokio::time::Instant::now();
                    now + by.saturating_duration_since(now) / 2
                };
                let deadline = match end {
                    CommandEnd::Stopped(by) => finish(by),
                    _ => tokio::time::Instant::now() + Duration::from_secs(1),
                };
                let collected = tokio::select! {
                    biased;
                    collected = tokio::time::timeout_at(deadline, &mut reads) => collected,
                    by = &mut stopped, if !matches!(end, CommandEnd::Stopped(_)) => {
                        tokio::time::timeout_at(finish(by), reads).await
                    }
                };
                output_incomplete = match collected {
                        Ok(Ok(_)) => None,
                        Ok(Err(error)) => Some(format!("Reading the command's output failed: {error}")),
                        Err(_) => Some(
                            "Something the command started outside its process group still held its output open, so what was written after the command ended was not collected."
                                .to_owned(),
                        ),
                    };
            }
        }
        end
    };
    let mut result = command_result(end, timeout, ctx, stdout.is_empty() && stderr.is_empty());
    if let Some(reason) = output_incomplete {
        result["partial"] = json!(true);
        result["output_incomplete"] = json!(reason);
    }
    if let Some(page) = page {
        report_page(ctx, page, stdout, stderr, cap, &mut result).await;
    } else {
        report_streams(ctx, stdout, stderr, cap, &mut result).await;
    }
    if let Some(stop) = attended {
        stop.answered();
    }
    Ok(result)
}

enum CommandEnd {
    Exited(std::process::ExitStatus),
    TimedOut,
    Stopped(tokio::time::Instant),
    Failed(io::Error),
}

/// Keep status separate from the program's own text. Callers parse
/// `output` and a signal or a deadline has no shell exit code.
fn command_result(
    end: CommandEnd,
    timeout: Duration,
    ctx: &dyn ToolContext,
    silent: bool,
) -> Value {
    let mut result = json!({"exit_code": null, "success": false});
    if !matches!(end, CommandEnd::Exited(_)) {
        result["partial"] = json!(true);
    }
    let mut diagnostic = match end {
        CommandEnd::Exited(status) => {
            result["exit_code"] = json!(status.code());
            if status.success() {
                result["success"] = json!(true);
                return result;
            }
            if let Some(signal) = status.signal() {
                result["signal"] = json!(signal);
                result["partial"] = json!(true);
            }
            match status.code() {
                Some(126) => "Exit 126 usually means the command could not be executed. Check its permissions and interpreter.".into(),
                Some(127) => "Exit 127 usually means a command was not found. Check the program name and PATH in this shell.".into(),
                Some(code) => format!("Command exited with code {code}."),
                None => format!("Command ended by {status}."),
            }
        }
        CommandEnd::Stopped(_) => {
            result["stopped"] = json!(true);
            "Command stopped before it finished.".to_owned()
        }
        CommandEnd::Failed(error) => format!("Failed to collect command result: {error}."),
        CommandEnd::TimedOut => {
            let seconds = timeout.as_secs_f64();
            result["timed_out"] = json!(true);
            result["timeout_secs"] = if timeout.subsec_nanos() == 0 {
                json!(timeout.as_secs())
            } else {
                json!(seconds)
            };
            let next = if timeout < Duration::from_secs(MAX_SHELL_TIMEOUT_SECS) {
                format!("For longer work, set timeout_secs up to {MAX_SHELL_TIMEOUT_SECS}.")
            } else {
                "Split longer work into smaller steps.".into()
            };
            format!(
                "Command timed out after {seconds}s. Check for partial changes before repeating. {next}"
            )
        }
    };
    if silent {
        diagnostic.push_str(" No output was captured.");
    }
    result["diagnostic"] = Value::String(diagnostic);
    result["working_directory"] = json!(ctx.working_directory().to_string_lossy());
    result
}

/// The shell is its group's leader. A live child keeps its pid reserved until
/// reaped, so signalling that group from Drop cannot target a reused pid.
///
/// Drop runs only while the gateway does, so each group also has a watcher:
/// a separate `sh`, outside the group, reading a pipe whose write end only
/// the gateway holds. Settling the group writes a line and the watcher exits;
/// a gateway that dies without settling it closes the pipe, and the watcher
/// kills the group, so the command's whole tree ends with the gateway.
struct ShellProcessGroup {
    id: libc::pid_t,
    armed: bool,
    watcher: Option<std::io::PipeWriter>,
}

impl ShellProcessGroup {
    fn new(child: &Child) -> io::Result<Self> {
        let id = child.id().expect("a spawned shell has a process id") as libc::pid_t;
        let (reader, writer) = std::io::pipe()?;
        let mut watcher = Command::new("sh");
        watcher
            .arg("-c")
            .arg(r#"IFS= read -r settled || kill -s KILL -- "-$1""#)
            .arg("sh")
            .arg(id.to_string())
            .env_clear()
            .current_dir("/")
            .stdin(std::process::Stdio::from(reader))
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        // Its own group, so a command signalling its group leaves it be.
        watcher.as_std_mut().process_group(0);
        watcher.spawn()?;
        Ok(Self {
            id,
            armed: true,
            watcher: Some(writer),
        })
    }

    fn stop(&mut self) {
        if self.armed {
            // The group id is positive and belongs to the shell we spawned.
            unsafe { libc::kill(-self.id, libc::SIGKILL) };
            self.armed = false;
        }
        self.settle_watcher();
    }

    fn disarm(&mut self) {
        self.armed = false;
        self.settle_watcher();
    }

    fn settle_watcher(&mut self) {
        if let Some(mut watcher) = self.watcher.take() {
            use std::io::Write as _;
            let _ = watcher.write_all(b"settled\n");
        }
    }
}

impl Drop for ShellProcessGroup {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Kill the command's process group, then reap its shell.
async fn kill_child(child: &mut Child, process_group: &mut ShellProcessGroup) {
    process_group.stop();
    // Reap to avoid zombies.
    let _ = child.wait().await;
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::super::program_output::share_output_limit;
    use super::*;
    use swage_tool::context::MockToolContext;

    fn tool(timeout_secs: u64) -> ShellTool {
        ShellTool {
            timeout: Duration::from_secs(timeout_secs),
            max_output_bytes: 1024 * 1024, // 1 MiB default
            environment: ShellEnvironment::Inherited,
        }
    }

    fn ctx() -> MockToolContext {
        MockToolContext::new("agent-test", "sess-test")
    }

    // Run the command under the same collector as both shells. Supply
    // exactly the window a saved read gets, including the private prefix.
    async fn saved_page(script: &str, cap: usize, timeout: Duration) -> Value {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx_in_dir_with_ids(&dir);
        let command = format!("tail -c +5 -- .swage/tool-output/stdout.txt | head -c {cap}");
        let page = Stretch::saved_page(&command, cap).unwrap();
        let mut process = Command::new("sh");
        process.arg("-c").arg(script);
        run_process(process, "shell", timeout, cap, &ctx, Some(page))
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn saved_page_with_warning_keeps_the_read_and_moves_the_cut_clear_of_a_secret() {
        let mut result = saved_page(
            "printf 'skipreading secret-key more'; printf warn >&2",
            16,
            Duration::from_secs(5),
        )
        .await;
        assert_eq!(result["success"], true);
        assert!(
            result["output"].as_str().unwrap().starts_with("reading "),
            "{result}"
        );
        super::super::cut_edges::settle(&mut result, &["secret-key".into()]);
        assert_eq!(result["output"], "reading \nstderr: warn");
        assert_eq!(result["follow_up"]["arguments"]["offset_bytes"], 12);
        assert_eq!(result["total_bytes"], 27);
    }

    #[tokio::test]
    async fn saved_page_in_a_script_keeps_its_own_error_labels() {
        let result = saved_page(
            "printf 'skipstderr: ordinary text'",
            64,
            Duration::from_secs(5),
        )
        .await;
        assert_eq!(
            super::super::program_output::split_streams(&result),
            ("stderr: ordinary text", "")
        );
    }

    #[tokio::test]
    async fn saved_page_interrupted_inside_a_character_resumes_at_that_character() {
        let mut result = saved_page(
            r"printf 'skipone\342\202'; sleep 10",
            32,
            Duration::from_millis(500),
        )
        .await;
        assert_eq!(result["timed_out"], true);
        assert_eq!(result["partial"], true);
        super::super::cut_edges::settle(&mut result, &["unrelated".into()]);
        assert_eq!(result["output"], "one");
        assert_eq!(result["follow_up"]["arguments"]["offset_bytes"], 7);
        assert!(result["total_bytes"].is_null());
    }

    #[tokio::test]
    async fn stopped_saved_page_hides_a_partial_secret_before_the_warning() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = swage_agent::context::AgentToolContext::new("agent", "session", dir.path());
        let page = Stretch::saved_page(
            "tail -c +5 -- .swage/tool-output/stdout.txt | head -c 32",
            32,
        )
        .unwrap();
        let mut process = Command::new("sh");
        process
            .current_dir(dir.path())
            .arg("-c")
            .arg("printf 'skipreport QZJK'; printf note >&2; touch ready; sleep 30");
        let stop = async {
            while !dir.path().join("ready").exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            ctx.stop.raise();
        };
        let call = run_process(
            process,
            "shell_read_only",
            Duration::from_secs(10),
            32,
            &ctx,
            Some(page),
        );
        let (result, raised) =
            tokio::join!(call, tokio::time::timeout(Duration::from_secs(5), stop));
        raised.unwrap();
        let mut result = result.unwrap();
        assert_eq!(result["stopped"], true);
        super::super::cut_edges::settle(&mut result, &["QZJKVWXY".into()]);
        assert_eq!(result["output"], "report \nstderr: note");
        assert_eq!(result["next_offset_bytes"], 11);
    }

    #[tokio::test]
    async fn saved_page_and_long_warning_have_independent_continuations() {
        let result = saved_page(
            "printf 'skipabcdefghijklmnop'; printf 'warning: incomplete' >&2",
            12,
            Duration::from_secs(5),
        )
        .await;
        let (out, err) = super::super::program_output::split_streams(&result);
        assert_eq!(out, "abcdef\n");
        assert!(err.starts_with("war") && err.ends_with("ete"), "{err}");
        assert_eq!(result["next_offset_bytes"], 10);
        assert_eq!(result["follow_up"]["arguments"]["offset_bytes"], 10);
        assert_eq!(result["stderr_follow_up"]["arguments"]["offset_bytes"], 3);
    }

    fn spawn_group_leader(command: &str) -> Child {
        let mut process = Command::new("sh");
        process.arg("-c").arg(command).kill_on_drop(true);
        process.as_std_mut().process_group(0);
        process.spawn().unwrap()
    }

    /// A gateway that dies closes its end of the watcher's pipe without a
    /// word: the watcher then ends the command's group.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_command_ends_when_its_watcher_loses_the_gateway() {
        let mut child = spawn_group_leader("sleep 300");
        let mut group = ShellProcessGroup::new(&child).unwrap();
        group.armed = false;
        drop(group.watcher.take());
        let status = tokio::time::timeout(Duration::from_secs(5), child.wait())
            .await
            .expect("the watcher ended the command")
            .unwrap();
        assert_eq!(
            std::os::unix::process::ExitStatusExt::signal(&status),
            Some(libc::SIGKILL)
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_settled_command_is_left_to_its_watcher_alone() {
        let mut child = spawn_group_leader("sleep 300");
        let mut group = ShellProcessGroup::new(&child).unwrap();
        group.disarm();
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(
            child.try_wait().unwrap().is_none(),
            "a settled command was killed"
        );
        child.kill().await.unwrap();
    }

    /// A command the gateway runs is given the constructed environment: the
    /// secret store's key and a variable nothing names stay with the
    /// gateway, a listed name is passed through.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_gateway_command_gets_the_constructed_environment() {
        let mut environment = crate::test_support::ProcessEnvGuard::lock().await;
        environment.set_var(swage_storage::MANAGED_SECRET_KEY_ENV, "store-key-kept-out");
        environment.set_var("SWAGE_TEST_UNNAMED_VARIABLE", "kept-out");
        environment.set_var("SWAGE_TEST_PASSED_VARIABLE", "passed");
        let tool = ShellTool {
            timeout: Duration::from_secs(5),
            max_output_bytes: 1024 * 1024,
            environment: ShellEnvironment::Constructed,
        };
        swage_sandbox::configure_environment_passthrough(vec!["SWAGE_TEST_PASSED_VARIABLE".into()]);
        let result = tool
            .execute(json!({"command": "env"}), &ctx())
            .await
            .unwrap();
        let output = result["output"].as_str().unwrap();
        assert!(
            output.contains("SWAGE_TEST_PASSED_VARIABLE=passed"),
            "{output}"
        );
        assert!(!output.contains("kept-out"), "{output}");
        assert!(output.contains("PATH="), "{output}");
    }

    fn ctx_in_dir_with_ids(dir: &tempfile::TempDir) -> MockToolContext {
        let mut ctx = MockToolContext::new("agent-test", "sess-test");
        ctx.working_directory = dir.path().to_path_buf();
        ctx.turn_id = Some(uuid::Uuid::parse_str("00000000-0000-0000-0000-000000000123").unwrap());
        ctx.call_id = Some("call/with topics".to_string());
        ctx
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn echo_hello_returns_output() {
        let t = tool(5);
        let result = t.execute(json!({"command": "echo hello"}), &ctx()).await;
        let val = result.expect("echo should succeed");
        assert_eq!(val["output"].as_str().unwrap().trim(), "hello");
        assert_eq!(val["exit_code"], json!(0));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn nonzero_exit_returns_exit_code() {
        let t = tool(5);
        // `false` always exits with code 1.
        let result = t.execute(json!({"command": "false"}), &ctx()).await;
        let val = result.expect("non-zero exit should still return tool data");
        assert_eq!(val["output"], json!(""));
        assert_eq!(val["exit_code"], json!(1));
        assert!(val["diagnostic"].as_str().unwrap().contains("No output"));
    }

    #[tokio::test]
    async fn signal_and_missing_program_have_distinct_diagnostics() {
        let shell = tool(5);
        let killed = shell
            .execute(json!({"command": "kill -TERM $$"}), &ctx())
            .await
            .unwrap();
        assert_eq!(killed["signal"], libc::SIGTERM);
        assert_eq!(killed["partial"], true);
        assert!(killed["exit_code"].is_null());
        assert!(killed["diagnostic"].as_str().unwrap().contains("signal"));
        let missing = shell
            .execute(json!({"command": "swage_test_missing_program"}), &ctx())
            .await
            .unwrap();
        assert_eq!(missing["exit_code"], 127);
        assert!(
            missing["output"]
                .as_str()
                .unwrap()
                .contains("swage_test_missing_program")
        );
        assert!(missing["diagnostic"].as_str().unwrap().contains("PATH"));
    }

    #[test]
    fn timeout_contract_rejects_invalid_overrides_and_unknown_arguments() {
        let shell = tool(300);
        let schema = shell.parameters();
        let validate =
            |args: Value| swage_tool::validation::validate_tool_schema("shell", &schema, &args);
        assert!(validate(json!({"command": "true"})).is_ok());
        for seconds in [1, 3600] {
            assert!(validate(json!({"command": "true", "timeout_secs": seconds})).is_ok());
        }
        for bad in [
            json!(0),
            json!(-1),
            json!(3601),
            json!(1.5),
            json!("60"),
            Value::Null,
        ] {
            let args = json!({"command": "true", "timeout_secs": bad});
            assert!(validate(args.clone()).is_err());
            assert!(shell.validate_call(&args).is_err());
        }
        assert!(validate(json!({"command": "true", "timeout_ms": 10})).is_err());
        assert!(shell.validate_call(&json!({"command": "  "})).is_err());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn dropping_shell_execution_stops_its_child_process() {
        let workspace = tempfile::tempdir().expect("workspace");
        let context = ctx_in_dir_with_ids(&workspace);
        let ready = workspace.path().join("ready");
        let child_marker = workspace.path().join("child_finished");
        let command = "sh -c 'sleep 2; touch child_finished' & touch ready; wait";
        let execution = tokio::spawn(async move {
            tool(10)
                .execute(json!({ "command": command }), &context)
                .await
        });

        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while !ready.exists() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "shell never started"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        execution.abort();
        let _ = execution.await;
        tokio::time::sleep(Duration::from_millis(2300)).await;
        assert!(
            !child_marker.exists(),
            "the shell's child continued after execution was dropped"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stderr_output_included_for_nonzero_exit() {
        let t = tool(5);
        let result = t
            .execute(json!({"command": "echo errout >&2; exit 1"}), &ctx())
            .await;
        let val = result.expect("non-zero exit should still return tool data");
        let output = val["output"].as_str().unwrap();
        assert!(
            output.contains("errout"),
            "stderr should appear in output: {output:?}"
        );
        assert_eq!(val["exit_code"], json!(1));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn missing_command_returns_invalid_params() {
        let t = tool(5);
        let result = t.execute(json!({}), &ctx()).await;
        assert!(matches!(
            result.unwrap_err(),
            ToolError::InvalidParameters { .. }
        ));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn timeout_preserves_partial_streams_and_the_truncated_file() {
        let dir = tempfile::tempdir().unwrap();
        let context = ctx_in_dir_with_ids(&dir);
        let shell = ShellTool {
            timeout: Duration::from_millis(300),
            max_output_bytes: 10,
            ..tool(5)
        };
        let result = shell
            .execute(
                json!({"command": "printf 1234567890; printf err >&2; sleep 10"}),
                &context,
            )
            .await
            .unwrap();
        assert_eq!(result["timed_out"], true);
        assert_eq!(
            shell.execution_outcome(&result),
            swage_protocol::client::conversation::ToolExecution::failed()
        );
        assert_eq!(result["partial"], true);
        assert_eq!(result["success"], false);
        assert!(result["exit_code"].is_null());
        assert!(
            result["output"]
                .as_str()
                .unwrap()
                .ends_with("890\nstderr: err"),
            "{result}"
        );
        let path = result["stdout_follow_up"]["arguments"]["path"]
            .as_str()
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join(path)).unwrap(),
            "1234567890"
        );
    }

    #[tokio::test]
    async fn per_call_override_can_extend_the_default() {
        let shell = ShellTool {
            timeout: Duration::from_millis(10),
            ..tool(5)
        };
        let result = shell
            .execute(
                json!({"command": "sleep 0.1; printf finished", "timeout_secs": 2}),
                &ctx(),
            )
            .await
            .unwrap();
        assert_eq!(result["output"], "finished");
        assert_eq!(result["success"], true);
    }

    #[tokio::test]
    async fn unavailable_artifact_storage_does_not_lose_the_command_result() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".swage"), "occupied").unwrap();
        let shell = ShellTool {
            max_output_bytes: 8,
            ..tool(5)
        };
        let result = shell
            .execute(
                json!({"command": "printf 123456789; printf err >&2; exit 2"}),
                &ctx_in_dir_with_ids(&dir),
            )
            .await
            .unwrap();
        assert_eq!(result["exit_code"], 2);
        assert_eq!(result["partial"], true);
        assert!(result["stdout_artifact_error"].is_string());
        assert!(result.get("stdout_artifact_path").is_none());
        assert!(
            result["output"]
                .as_str()
                .unwrap()
                .ends_with("89\nstderr: err")
        );
    }

    /// A short stream that is not UTF-8 and cannot be saved is marked
    /// partial: its bytes were replaced and are kept nowhere.
    #[tokio::test]
    async fn a_short_stream_that_is_not_utf8_and_cannot_be_saved_is_partial() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".swage"), "occupied").unwrap();
        let result = tool(5)
            .execute(
                json!({"command": "printf 'abcde\\377'; printf '\\377' >&2; exit 2"}),
                &ctx_in_dir_with_ids(&dir),
            )
            .await
            .unwrap();
        assert_eq!(result["partial"], true, "{result}");
        for stream in ["stdout", "stderr"] {
            assert_eq!(result[format!("{stream}_not_utf8")], true, "{result}");
            assert!(result[format!("{stream}_artifact_error")].is_string());
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn timeout_stops_command_after_both_output_streams_close() {
        let workspace = tempfile::tempdir().expect("workspace");
        let context = ctx_in_dir_with_ids(&workspace);
        let t = ShellTool {
            timeout: Duration::from_millis(200),
            max_output_bytes: 1024 * 1024,
            environment: ShellEnvironment::Inherited,
        };
        let result = tokio::time::timeout(
            Duration::from_secs(1),
            t.execute(
                json!({"command": "echo $$ > shell.pid; exec 1>&- 2>&-; sh -c 'echo $$ > descendant.pid; sleep 2; touch finished' & wait"}),
                &context,
            ),
        )
        .await
        .expect("closing output streams must not bypass the shell deadline");
        let result = result.expect("timeout returns the captured streams");
        assert_eq!(result["timed_out"], true);
        assert_eq!(result["partial"], true);
        assert!(
            result["diagnostic"]
                .as_str()
                .unwrap()
                .contains("timed out after 0.2s")
        );
        let pid: libc::pid_t = std::fs::read_to_string(workspace.path().join("shell.pid"))
            .expect("the actual shell must record its PID")
            .trim()
            .parse()
            .unwrap();
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1, "the shell must stop");
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ESRCH)
        );
        assert!(
            workspace.path().join("descendant.pid").exists(),
            "the descendant must actually start before the deadline"
        );
        tokio::time::sleep(Duration::from_millis(2100)).await;
        assert!(
            !workspace.path().join("finished").exists(),
            "the command's descendants must stop at the deadline"
        );
        let next = t
            .execute(json!({"command": "printf fresh"}), &context)
            .await;
        assert_eq!(
            next.expect("the next shell call must work")["output"],
            "fresh"
        );
    }

    /// A process that left the command's group and still holds its output
    /// at the time limit leaves the output marked incomplete, with why.
    #[tokio::test(flavor = "multi_thread")]
    async fn output_held_by_an_escaped_process_is_marked_incomplete() {
        let workspace = tempfile::tempdir().expect("workspace");
        let context = ctx_in_dir_with_ids(&workspace);
        let t = ShellTool {
            timeout: Duration::from_millis(300),
            ..tool(1)
        };
        let result = t
            .execute(
                json!({"command": "printf before; setsid sh -c 'echo $$ > escaped.pid; exec sleep 5' & wait"}),
                &context,
            )
            .await
            .unwrap();
        if let Ok(pid) = std::fs::read_to_string(workspace.path().join("escaped.pid")) {
            unsafe { libc::kill(pid.trim().parse().unwrap(), libc::SIGKILL) };
        }
        assert_eq!(result["timed_out"], true);
        assert_eq!(result["partial"], true);
        assert!(result["output"].as_str().unwrap().starts_with("before"));
        assert!(
            result["output_incomplete"]
                .as_str()
                .is_some_and(|reason| reason.contains("outside its process group")),
            "{result}"
        );
    }

    /// A short stream that is not UTF-8 is returned with its bytes
    /// replaced, said to be so, and saved as the bytes written.
    #[tokio::test]
    async fn a_short_stream_that_is_not_utf8_is_saved_exactly() {
        let dir = tempfile::tempdir().unwrap();
        let result = tool(5)
            .execute(
                json!({"command": "printf 'a\\377'; printf 'b\\376' >&2; exit 1"}),
                &ctx_in_dir_with_ids(&dir),
            )
            .await
            .unwrap();
        assert_eq!(result["exit_code"], 1);
        for (stream, bytes) in [("stdout", b"a\xff"), ("stderr", b"b\xfe")] {
            assert_eq!(result[format!("{stream}_not_utf8")], true, "{result}");
            let path = result[format!("{stream}_artifact_path")].as_str().unwrap();
            assert_eq!(std::fs::read(dir.path().join(path)).unwrap(), bytes);
        }
    }

    /// A stream whose collection is cut short part-way through a character
    /// is not UTF-8 either: its bytes are saved and it is said to be so.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_character_cut_off_by_the_drain_deadline_is_saved_exactly() {
        let workspace = tempfile::tempdir().expect("workspace");
        let context = ctx_in_dir_with_ids(&workspace);
        let t = ShellTool {
            timeout: Duration::from_millis(300),
            ..tool(1)
        };
        let result = t
            .execute(
                json!({"command": "printf '\\342'; setsid sh -c 'echo $$ > escaped.pid; exec sleep 5' & wait"}),
                &context,
            )
            .await
            .unwrap();
        if let Ok(pid) = std::fs::read_to_string(workspace.path().join("escaped.pid")) {
            unsafe { libc::kill(pid.trim().parse().unwrap(), libc::SIGKILL) };
        }
        assert!(result["output_incomplete"].is_string(), "{result}");
        assert_eq!(result["stdout_not_utf8"], true, "{result}");
        let path = result["stdout_artifact_path"].as_str().unwrap();
        assert_eq!(std::fs::read(workspace.path().join(path)).unwrap(), b"\xe2");
    }

    /// A call stopped before its command starts starts none of it.
    #[tokio::test]
    async fn a_call_stopped_before_its_command_starts_runs_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = swage_agent::context::AgentToolContext::new("agent", "session", dir.path());
        let _attending = ctx.stop.attend();
        ctx.stop.raise();
        let error = tool(5)
            .execute(json!({"command": "touch ran"}), &ctx)
            .await
            .expect_err("a stopped call answers that it was cut off");
        assert!(error.to_string().contains("stopped"), "{error}");
        assert!(
            !dir.path().join("ran").exists(),
            "the command ran after the stop"
        );
    }

    /// A command whose output was all collected has no such mark.
    #[tokio::test]
    async fn a_collected_output_is_not_marked_incomplete() {
        let shell = tool(1);
        let result = shell
            .execute(json!({"command": "printf done; sleep 5"}), &ctx())
            .await
            .unwrap();
        assert_eq!(result["timed_out"], true);
        assert!(result.get("output_incomplete").is_none(), "{result}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn large_output_truncated() {
        let t = ShellTool {
            timeout: Duration::from_secs(5),
            // Small cap to trigger truncation.
            max_output_bytes: 10,
            environment: ShellEnvironment::Inherited,
        };
        let result = t
            .execute(
                json!({"command": "printf start; printf '%0.s0123456789' $(seq 1 99); printf ' final'"}),
                &ctx(),
            )
            .await;
        let val = result.expect("command should succeed");
        let output = val["output"].as_str().unwrap();
        assert_eq!(val["exit_code"], json!(0));
        let (head, tail) = output
            .split_once("\n[stdout cut here: 991 of 1001 bytes left out]\n")
            .expect("stdout cut marker");
        assert!(head.starts_with("start"), "{output}");
        assert!(tail.ends_with("final"), "{output}");
        assert_eq!(head.len() + tail.len(), 10);
        assert_eq!(val["truncated"], json!(true));
        assert_eq!(val["total_bytes"], json!(1001));
        assert_eq!(val["stdout_truncated"], json!(true));
        assert_eq!(val["stdout_total_bytes"], json!(1001));
    }

    /// A command that fills the limit on stdout and then fails keeps its
    /// error: stderr is within its share, so it is reported whole, and
    /// stdout is the stream flagged as cut, with its file.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_full_stdout_does_not_push_a_short_stderr_out_of_the_output() {
        let dir = tempfile::tempdir().expect("temp dir");
        let ctx = ctx_in_dir_with_ids(&dir);
        let t = ShellTool {
            timeout: Duration::from_secs(5),
            max_output_bytes: 40,
            environment: ShellEnvironment::Inherited,
        };

        let val = t
            .execute(
                json!({"command": "printf '%0.s1234567890' $(seq 1 10); echo 'build failed' >&2; exit 1"}),
                &ctx,
            )
            .await
            .expect("command should return its output");

        let output = val["output"].as_str().unwrap();
        assert!(output.ends_with("stderr: build failed\n"), "{output}");
        assert!(val.get("stderr_truncated").is_none(), "{val}");
        assert_eq!(val["stdout_truncated"], json!(true));
        let artifact_path = val["stdout_artifact_path"]
            .as_str()
            .expect("the cut stream keeps its file");
        assert_eq!(
            std::fs::read_to_string(dir.path().join(artifact_path)).expect("stdout file"),
            "1234567890".repeat(10)
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stderr_starts_on_its_own_line_after_unterminated_stdout() {
        let result = tool(5)
            .execute(
                json!({"command": "printf done; printf warning >&2"}),
                &ctx(),
            )
            .await
            .unwrap();
        assert_eq!(result["output"], "done\nstderr: warning");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn two_cut_streams_keep_their_final_diagnostics() {
        let tool = ShellTool {
            timeout: Duration::from_secs(5),
            max_output_bytes: 100,
            environment: ShellEnvironment::Inherited,
        };
        let result = tool
            .execute(
                json!({"command": "printf '%045dERROR!' 0; printf '%045dFAILED' 0 >&2; exit 1"}),
                &ctx(),
            )
            .await
            .expect("the command should return both streams");

        let output = result["output"].as_str().expect("shell output");
        assert_eq!(result["exit_code"], 1);
        assert_eq!(result["stdout_truncated"], true);
        assert_eq!(result["stderr_truncated"], true);
        assert!(output.contains("ERROR!\nstderr:"), "{output}");
        assert!(output.ends_with("FAILED"), "{output}");
    }

    #[test]
    fn two_long_streams_take_half_the_limit_each() {
        assert_eq!(share_output_limit(3, 4, 10), (3, 4));
        assert_eq!(share_output_limit(100, 2, 10), (8, 2));
        assert_eq!(share_output_limit(2, 100, 10), (2, 8));
        assert_eq!(share_output_limit(100, 100, 11), (6, 5));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_saved_read_uses_the_available_machine_without_another_question() {
        use crate::tool::{
            ToolDispatcher,
            looking_shell::{LookingShellTool, Sees},
        };
        use std::sync::Arc;
        use swage_protocol::client::permission::PermissionPreset;
        use swage_tool::session_policy::{SessionPolicy, TurnAttendance, TurnCallPolicy};

        for (sandboxed, asks, has_reader, expected) in [
            (false, false, true, "shell_read_only"),
            (true, true, true, "shell_read_only"),
            (false, false, false, "shell"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let ctx = ctx_in_dir_with_ids(&dir);
            let settings = swage_config::ToolConfig {
                max_output_bytes: 4,
                ..Default::default()
            };
            let tools: Vec<Arc<dyn Tool>> = vec![
                Arc::new(ShellTool::new(&settings, ShellEnvironment::Inherited)),
                Arc::new(LookingShellTool::new(Sees::Contents, &settings)),
            ];
            let d = ToolDispatcher::allow_all(tools)
                .with_advertisement_filter(Arc::new(move |t| has_reader || t.name() == "shell"))
                .with_call_policy(TurnCallPolicy {
                    session: SessionPolicy {
                        preset: PermissionPreset::Workspace,
                        ask_before_changes: asks,
                        sandbox_enabled: true,
                        skip_questions: false,
                        allow_unanswered_unattended: false,
                    },
                    attendance: TurnAttendance::Attended,
                    sandboxed,
                });
            let first = d
                .dispatch_approved(
                    "shell",
                    json!({"command":"printf abcdefghij"}),
                    &ctx,
                    "agent",
                )
                .await
                .unwrap()
                .result;
            assert_eq!(first["stdout_follow_up"]["tool"], expected);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_shell_alone_can_follow_each_character_of_a_saved_stream() {
        use std::sync::Arc;
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx_in_dir_with_ids(&dir);
        let d = crate::tool::ToolDispatcher::allow_all([Arc::new(ShellTool {
            timeout: Duration::from_secs(5),
            max_output_bytes: 1,
            environment: ShellEnvironment::Inherited,
        }) as Arc<dyn Tool>]);
        let source = "A🍎ü金Z";
        let first = d
            .dispatch(
                "shell",
                json!({"command": format!("printf '{source}'")}),
                &ctx,
                "agent",
            )
            .await
            .unwrap()
            .result;
        assert!(first["output"].as_str().unwrap().starts_with('A'));
        let mut next = first["stdout_follow_up"].clone();
        for character in source.chars().skip(1) {
            assert_eq!(next["tool"], "shell");
            let page = d
                .dispatch("shell", next["arguments"].clone(), &ctx, "agent")
                .await
                .unwrap()
                .result;
            assert_eq!(page["output"], character.to_string());
            next = page["follow_up"].clone();
        }
        assert!(next.is_null());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn truncated_stdout_writes_full_artifact_and_follow_up() {
        let dir = tempfile::tempdir().expect("temp dir");
        let ctx = ctx_in_dir_with_ids(&dir);
        let t = ShellTool {
            timeout: Duration::from_secs(5),
            max_output_bytes: 10,
            environment: ShellEnvironment::Inherited,
        };

        let val = t
            .execute(
                json!({"command": "printf '%0.s1234567890' $(seq 1 10)"}),
                &ctx,
            )
            .await
            .expect("command should succeed");

        let artifact_path = val["stdout_artifact_path"]
            .as_str()
            .expect("truncated stdout should expose an artifact path");
        assert_eq!(
            val["stdout_follow_up"]["arguments"]["path"],
            json!(artifact_path)
        );
        assert!(
            artifact_path.contains("call_with_topics"),
            "call_id should be path-safe: {artifact_path}"
        );

        let full = std::fs::read_to_string(dir.path().join(artifact_path))
            .expect("stdout artifact should be readable");
        assert_eq!(
            full.len(),
            val["stdout_total_bytes"].as_u64().unwrap() as usize
        );
        assert_eq!(full, "1234567890".repeat(10));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn large_stderr_reports_stream_truncation_metadata() {
        let t = ShellTool {
            timeout: Duration::from_secs(5),
            max_output_bytes: 10,
            environment: ShellEnvironment::Inherited,
        };
        let result = t
            .execute(
                json!({"command": "{ printf start; printf '%0.s0123456789' $(seq 1 500); printf ' error'; } >&2; exit 1"}),
                &ctx(),
            )
            .await;
        let val = result.expect("command should return captured stderr");
        let output = val["output"].as_str().unwrap();
        assert_eq!(val["exit_code"], json!(1));
        let (head, tail) = output
            .strip_prefix("stderr: ")
            .expect("stderr label")
            .split_once("\n[stderr cut here: 5001 of 5011 bytes left out]\n")
            .expect("stderr cut marker");
        assert!(head.starts_with("start"), "{output}");
        assert!(tail.ends_with("error"), "{output}");
        assert_eq!(head.len() + tail.len(), 10);
        assert_eq!(val["truncated"], json!(true));
        assert_eq!(val["stderr_truncated"], json!(true));
        assert!(val["stderr_total_bytes"].as_u64().unwrap() > 10);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn truncated_stderr_writes_full_artifact_and_follow_up() {
        let dir = tempfile::tempdir().expect("temp dir");
        let ctx = ctx_in_dir_with_ids(&dir);
        let t = ShellTool {
            timeout: Duration::from_secs(5),
            max_output_bytes: 10,
            environment: ShellEnvironment::Inherited,
        };

        let val = t
            .execute(
                json!({"command": "printf '%0.sERR' $(seq 1 20) >&2; exit 1"}),
                &ctx,
            )
            .await
            .expect("command should return captured stderr");

        let artifact_path = val["stderr_artifact_path"]
            .as_str()
            .expect("truncated stderr should expose an artifact path");
        assert_eq!(
            val["stderr_follow_up"]["arguments"]["path"],
            json!(artifact_path)
        );

        let full = std::fs::read_to_string(dir.path().join(artifact_path))
            .expect("stderr artifact should be readable");
        assert_eq!(
            full.len(),
            val["stderr_total_bytes"].as_u64().unwrap() as usize
        );
        assert_eq!(full, "ERR".repeat(20));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn cwd_is_workspace_root() {
        let dir = tempfile::tempdir().expect("temp dir");
        let mut ctx = MockToolContext::new("agent-test", "sess-test");
        ctx.working_directory = dir.path().to_path_buf();
        let t = ShellTool {
            timeout: Duration::from_secs(5),
            max_output_bytes: 1024 * 1024,
            environment: ShellEnvironment::Inherited,
        };
        // `pwd` should print the workspace root (canonicalised).
        let result = t.execute(json!({"command": "pwd"}), &ctx).await;
        let val = result.expect("pwd should succeed");
        let canonical = dir.path().canonicalize().unwrap();
        let output = val["output"].as_str().unwrap().trim();
        assert_eq!(val["exit_code"], json!(0));
        assert!(
            output.contains(canonical.to_str().unwrap())
                || canonical.to_str().unwrap().contains(output),
            "pwd output {output:?} should match workspace {canonical:?}"
        );
    }
}

#[cfg(test)]
mod regression_tests {
    use super::*;
    #[tokio::test]
    async fn regression_output_uses_runtime_directory_and_reads_back() {
        use swage_tool::context::{MockToolContext, ToolOutputLocation, serialise_tool_context};
        let workspace = tempfile::tempdir().unwrap();
        let runtime = tempfile::tempdir().unwrap();
        std::fs::write(workspace.path().join("notes"), "reference").unwrap();
        let mut base = MockToolContext::new("agent", "session");
        base.working_directory = workspace.path().into();
        let mut ctx = serialise_tool_context(&base);
        ctx.tool_output_directory = Some(ToolOutputLocation {
            directory: runtime.path().into(),
        });
        let result = ShellTool {
            timeout: Duration::from_secs(5),
            max_output_bytes: 16,
            environment: ShellEnvironment::Inherited,
        }
        .execute(json!({"command":"ls -la; seq 1 100"}), &ctx)
        .await
        .unwrap();
        let path = result["stdout_artifact_path"].as_str().unwrap();
        assert!(
            std::path::Path::new(path).starts_with(runtime.path()),
            "{result}"
        );
        assert!(!workspace.path().join(".swage").exists());
        let read = crate::tool::file_read::FileReadTool {
            max_output_bytes: 10000,
        }
        .execute(result["stdout_follow_up"]["arguments"].clone(), &ctx)
        .await
        .unwrap();
        assert!(read["output"].as_str().unwrap().contains("100\n"), "{read}");
    }
}
