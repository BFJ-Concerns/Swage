//! PythonExecuteTool — the `python_execute` tool backed by child workers, run
//! under the calling turn's sandbox where it has one.

use std::sync::Arc;

use super::call_limits;
use async_trait::async_trait;
use serde_json::Value;

use swage_core::ToolError;
use swage_python::{PythonWorkerError, PythonWorkerRuntime, WorkerBoundary, WorkerPool};

use crate::tool_executor::PythonBoundary;
use swage_storage::store::Storage;
use swage_tool::context::ToolContext;

use super::Tool;
use super::program_output::{Capture, Printout};
use crate::plugin::reply_control::ActionPythonHost;
use crate::tool::nested_tool_runtime::NestedToolRuntime;
use crate::tool_executor::ToolInvocation;

pub struct PythonExecuteTool {
    /// The runtime and pool that run programs, or why Python cannot run on
    /// this host — the tool is offered either way, and refuses each call
    /// with the reason.
    engine: Result<PythonEngine, String>,
    storage: Arc<dyn Storage>,
}

struct PythonEngine {
    runtime: Arc<PythonWorkerRuntime>,
    pool: Arc<WorkerPool>,
}

impl PythonExecuteTool {
    pub fn new(
        runtime: Arc<PythonWorkerRuntime>,
        pool: Arc<WorkerPool>,
        storage: Arc<dyn Storage>,
    ) -> Self {
        Self {
            engine: Ok(PythonEngine { runtime, pool }),
            storage,
        }
    }

    /// The tool on a host where Python cannot run, for `reason`.
    pub fn unavailable(reason: String, storage: Arc<dyn Storage>) -> Self {
        Self {
            engine: Err(reason),
            storage,
        }
    }
}

#[async_trait]
impl Tool for PythonExecuteTool {
    fn effect(&self, _params: &Value) -> swage_tool::session_policy::CallEffect {
        swage_tool::session_policy::CallEffect::Run
    }

    fn name(&self) -> &str {
        "python_execute"
    }

    fn description(&self) -> &str {
        "Run a Python program and return what it printed, as `output`. It is for \
         computation: arithmetic, parsing, working over data, anything a few lines of code \
         settle more surely than reasoning does. Each call is a new interpreter, so nothing \
         defined in one call exists in the next, and only what the program prints comes \
         back. The standard library can be imported and third-party packages cannot.\n\n\
         `success` says whether the program ran to its end. A program that raises returns \
         `success` false with its `traceback`, and `output` still holds what it printed before \
         the exception. A program still running at the call's time limit, or stopped before it \
         finishes, is ended with every process it started, and what it had printed comes back \
         marked `partial`, with `timed_out` set where the limit ended it. A stopped program \
         has only a moment to answer, and where that passes first its result carries none of \
         its printout. `partial` also marks a printout that could not all be collected, with \
         `output_incomplete` saying why. Whatever a failed or unfinished program changed \
         stays changed, so read `output` for how far it got before running it again. \
         Use `timeout_secs` for a longer run; time the program spends waiting on a tool it \
         called is not counted.\n\n\
         Printed output too long to return whole is cut and marked `truncated`, and \
         `stdout_artifact_path`, when present, names the file holding all of it. Where that \
         file is text, `follow_up` is the `file_read` call that carries on from the cut: use \
         it for the rest, and do not run the program again to get it. A saved printout with \
         no `follow_up` is not plain text: it holds bytes that are not UTF-8 or a NUL byte, \
         or is not text as `file_read` judges one. It is saved as the bytes the program wrote and stays at its path for a \
         `shell` command to examine. A printout holding bytes that are not UTF-8 shows them \
         replaced in `output` and is marked `stdout_not_utf8`, however short it is; its exact \
         bytes are saved at `stdout_artifact_path`.\n\n\
         The program starts in the session's working directory \
         and runs as a `shell` command would: unless the operator has lifted the sandbox, it \
         can change files only in the session's own folders and those named in `needs`, and it \
         reaches the network only as far as the operator lets sandboxed commands reach it. A command \
         it starts can fetch a stored login with `swage-login NAME`, as `shell` describes, and \
         `refused` in the result says which login was not given and why. The \
         `swage` module, already in scope, calls the session's other tools from inside the \
         program. Each of its functions makes one call to the tool it is named for and returns \
         that tool's result object, the same fields a direct call gives: \
         `swage.read_file(path)`, `swage.write_file(path, content)`, \
         `swage.edit_files(changes)`, `swage.list_files(path=\".\")`, \
         `swage.search_files(pattern, path=\".\")`, `swage.shell(command, timeout_secs=None)`, \
         `swage.fetch_url(url)` and `swage.web_search(query)`. Each also takes its tool's \
         optional arguments as keyword arguments of the same names, `justification` among \
         them where the tool has one. They take no `needs`: name what the program's tool calls \
         need in this call's own `needs`, which gives it to them too, except that `unconfined`, \
         and a login that waits for the person's yes, are for the program and the commands it \
         starts itself and not for a command it runs with `swage.shell`. A tool call that \
         fails raises `swage.ToolError`. Its \
         `result` holds what the tool returned with the failure, which for a `shell` command \
         that failed or was cut off is the command's result with the output it had written, \
         and is `None` where the tool returned nothing. Where one tool call is all that is \
         wanted, calling the tool directly is simpler."
    }

    fn execution_outcome(
        &self,
        result: &Value,
    ) -> swage_protocol::client::conversation::ToolExecution {
        super::program_outcome(result)
    }

    fn parameters(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "timeout_secs": call_limits::timeout_schema(None),
                "code": {
                    "type": "string",
                    "description": "The program's source. It prints whatever should come back."
                },
                (swage_tool::run_access::NEEDS): swage_tool::run_access::needs_schema()
            },
            "required": ["code"]
        })
    }

    fn requires_device_execution(&self) -> bool {
        true
    }

    fn validate_call(&self, params: &Value) -> Result<(), ToolError> {
        call_limits::timeout(params, self.name(), std::time::Duration::ZERO)?;
        Ok(())
    }

    async fn execute(&self, params: Value, ctx: &dyn ToolContext) -> Result<Value, ToolError> {
        let code = params
            .get("code")
            .and_then(|value| value.as_str())
            .ok_or_else(|| ToolError::InvalidParameters {
                name: self.name().to_owned(),
                message: "Missing required argument: 'code'".to_owned(),
            })?
            .to_string();

        let engine = self.engine.as_ref().map_err(|reason| {
            ToolError::ExecutionFailed {
                name: self.name().to_owned(),
                message: format!("Python cannot run on this host: {reason}"),
            }
            .before_execution()
        })?;

        let parent_call_id = ctx.call_id().ok_or_else(|| ToolError::ExecutionFailed {
            name: self.name().to_owned(),
            message: "python_execute requires a tool call ID".to_string(),
        })?;
        let gateway_ctx = super::require_gateway_context(
            ctx,
            self.name(),
            "python_execute requires gateway execution context",
        )?;

        let execution =
            gateway_ctx
                .python_execution
                .as_ref()
                .ok_or_else(|| ToolError::ExecutionFailed {
                    name: self.name().into(),
                    message: "Python execution requires the calling turn's policy".into(),
                })?;
        // The program's own calls belong to whatever ran it: a model turn
        // records them as its nested tool calls, a reply action as calls in
        // its own account under this one.
        let nested_host: Box<dyn swage_python::NestedToolHost> = match gateway_ctx.invocation() {
            Some(ToolInvocation::ReplyAction(action)) => Box::new(ActionPythonHost {
                stops: Default::default(),
                action: Arc::clone(action),
                dispatcher: Arc::clone(&execution.dispatcher),
                context: gateway_ctx.clone(),
                parent_call_id: parent_call_id.to_string(),
                storage: Arc::clone(&self.storage),
            }),
            Some(ToolInvocation::Turn(turn_id)) => Box::new(NestedToolRuntime::for_call(
                gateway_ctx,
                Arc::clone(&execution.dispatcher),
                *turn_id,
                parent_call_id.to_string(),
            )),
            Some(ToolInvocation::ScheduleRun(_)) | None => {
                return Err(ToolError::ExecutionFailed {
                    name: self.name().to_owned(),
                    message: "python_execute runs within a turn or a reply action".to_string(),
                });
            }
        };

        // The policy the turn's commands run under at this call, held to
        // the call's end: the host services it names live as long as it
        // does.
        let turn_policy = |sandbox: &Arc<crate::turn::TurnSandbox>| {
            let sandbox = Arc::clone(sandbox);
            async move {
                sandbox
                    .policy()
                    .await
                    .map_err(|error| ToolError::ExecutionFailed {
                        name: "python_execute".to_owned(),
                        message: error.to_string(),
                    })
            }
        };
        let (policy, governed) = match &execution.boundary {
            PythonBoundary::Host => (None, false),
            PythonBoundary::Sandboxed(sandbox) => (turn_policy(sandbox).await?, false),
            PythonBoundary::Governed(sandbox) => (turn_policy(sandbox).await?, true),
        };
        let timeout = call_limits::timeout(&params, self.name(), execution.timeout)?;
        let boundary = match (&policy, governed) {
            (None, _) => WorkerBoundary::Host,
            (Some(policy), false) => WorkerBoundary::Sandboxed(policy.sandbox().clone()),
            (Some(policy), true) => WorkerBoundary::Governed(policy.sandbox().clone()),
        };
        let mut lease = engine
            .pool
            .acquire_for_turn(boundary, execution.egress.clone())
            .await
            .map_err(|error| ToolError::ExecutionFailed {
                name: self.name().to_owned(),
                message: error.to_string(),
            })?;

        // The sandbox's policy has the first of these already.
        let mut environment = match &policy {
            None => ctx.program_environment().to_vec(),
            Some(_) => Vec::new(),
        };
        environment.extend_from_slice(ctx.call_environment());
        lease.worker_mut().set_program_environment(&environment);

        let mut attended = ctx.call_stop().map(|stop| stop.attend());
        let mut printout = Printout {
            ctx,
            capture: Capture::leading(execution.max_output_bytes, "python-stdout.txt"),
        };
        let result = engine
            .runtime
            .execute_python_with_timeout(
                lease.worker_mut(),
                &code,
                ctx.working_directory(),
                nested_host.as_ref(),
                timeout,
                super::program_stop(&mut attended),
                &mut printout,
            )
            .await;
        // The worker has already ended; this returns its place to the pool.
        lease.mark_spent().await;

        let result = result.map_err(|error| ToolError::ExecutionFailed {
            name: self.name().to_owned(),
            message: error.to_string(),
        })?;

        let answer =
            program_result(ctx, printout.capture, result, execution.max_output_bytes).await;
        if let Some(stop) = attended {
            stop.answered();
        }
        Ok(answer)
    }
}

/// A program may change state. Its result says how far it got, and a long
/// printout is continued from the saved file, never by running it again.
async fn program_result(
    ctx: &dyn ToolContext,
    printout: Capture,
    run: swage_python::PythonExecutionResult,
    limit: usize,
) -> Value {
    let mut result = serde_json::json!({});
    if run.interruption.is_some() || run.output_incomplete.is_some() {
        result["partial"] = Value::Bool(true);
    }
    printout.report_leading(ctx, limit, &mut result).await;
    result["success"] = Value::Bool(run.traceback.is_none() && run.interruption.is_none());
    if let Some(traceback) = run.traceback {
        result["traceback"] = Value::String(traceback);
    }
    if let Some(reason) = run.interruption {
        result["diagnostic"] = Value::String(reason.to_string());
        match reason {
            PythonWorkerError::Stopped => result["stopped"] = Value::Bool(true),
            PythonWorkerError::ExecutionTimeout(_) => result["timed_out"] = Value::Bool(true),
            _ => {}
        }
    }
    if let Some(reason) = run.output_incomplete {
        result["output_incomplete"] = Value::String(reason);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use swage_protocol::client::conversation::ToolExecution;

    async fn captured(ctx: &dyn ToolContext, printed: &[u8], limit: usize) -> Capture {
        let mut capture = Capture::leading(limit, "python-stdout.txt");
        capture.read(ctx, printed).await.unwrap();
        capture
    }

    fn context(dir: &tempfile::TempDir) -> swage_tool::context::MockToolContext {
        let mut ctx = swage_tool::context::MockToolContext::new("agent", "session");
        ctx.working_directory = dir.path().into();
        ctx
    }

    #[tokio::test]
    async fn an_interrupted_binary_printout_keeps_the_file_without_a_text_follow_up() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(&dir);
        for (reason, expected, timed_out) in [
            (
                PythonWorkerError::Stopped,
                ToolExecution::cancelled(true),
                false,
            ),
            (
                PythonWorkerError::ExecutionTimeout(1),
                ToolExecution::failed(),
                true,
            ),
            (
                PythonWorkerError::Protocol("closed".into()),
                ToolExecution::failed(),
                false,
            ),
        ] {
            let run = swage_python::PythonExecutionResult {
                interruption: Some(reason),
                ..Default::default()
            };
            let printout = captured(&ctx, b"before\0after", 4).await;
            let page = program_result(&ctx, printout, run, 4).await;
            assert_eq!(super::super::program_outcome(&page), expected);
            assert_eq!(page["partial"], true);
            assert_eq!(page["success"], false);
            assert_eq!(page.get("timed_out").is_some(), timed_out);
            assert_eq!(page["output"], "befo");
            assert!(page.get("follow_up").is_none());
            assert!(page.get("output_incomplete").is_none());
            let path = dir
                .path()
                .join(page["stdout_artifact_path"].as_str().unwrap());
            assert_eq!(std::fs::read(path).unwrap(), b"before\0after");
        }
    }

    /// A printout that is not text is saved as the bytes the program wrote
    /// and offered no text follow-up, whether its first NUL comes after the
    /// sample `file_read` judges a file by, or it holds no NUL and is not
    /// UTF-8.
    #[tokio::test]
    async fn a_printout_that_is_not_text_is_saved_as_written() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(&dir);
        let mut late_nul = vec![b'a'; 20_000];
        late_nul[10_000] = 0;
        let malformed: Vec<u8> = (0..64).flat_map(|_| [0xff, 0xfe, b'x']).collect();
        for printed in [late_nul, malformed] {
            let page = program_result(
                &ctx,
                captured(&ctx, &printed, 16).await,
                swage_python::PythonExecutionResult::default(),
                16,
            )
            .await;
            assert_eq!(page["success"], true);
            assert_eq!(page["truncated"], true);
            assert_eq!(page["total_bytes"], printed.len());
            assert!(page.get("follow_up").is_none(), "{page}");
            let path = dir
                .path()
                .join(page["stdout_artifact_path"].as_str().unwrap());
            assert_eq!(std::fs::read(path).unwrap(), printed);
        }
    }

    /// A short printout that is not UTF-8 is returned with its bytes
    /// replaced, said to be so, and saved as the bytes written; a
    /// character split between two reads is not mistaken for one.
    #[tokio::test]
    async fn a_short_printout_that_is_not_utf8_is_saved_exactly() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(&dir);
        let page = program_result(
            &ctx,
            captured(&ctx, b"ok \xff", 100).await,
            swage_python::PythonExecutionResult::default(),
            100,
        )
        .await;
        assert_eq!(page["output"], "ok \u{fffd}");
        assert_eq!(page["stdout_not_utf8"], true);
        let path = dir
            .path()
            .join(page["stdout_artifact_path"].as_str().unwrap());
        assert_eq!(std::fs::read(path).unwrap(), b"ok \xff");

        let mut split = Capture::leading(100, "python-stdout.txt");
        split
            .read(
                &ctx,
                tokio::io::AsyncReadExt::chain(&b"caf\xc3"[..], &b"\xa9"[..]),
            )
            .await
            .unwrap();
        let page = program_result(
            &ctx,
            split,
            swage_python::PythonExecutionResult::default(),
            100,
        )
        .await;
        assert_eq!(page["output"], "café");
        assert!(page.get("stdout_not_utf8").is_none(), "{page}");
        assert!(page.get("stdout_artifact_path").is_none(), "{page}");

        // A character the printout's end cuts off is not UTF-8 either.
        let page = program_result(
            &ctx,
            captured(&ctx, b"caf\xc3", 100).await,
            swage_python::PythonExecutionResult::default(),
            100,
        )
        .await;
        assert_eq!(page["stdout_not_utf8"], true);
    }

    #[tokio::test]
    async fn printed_output_continues_without_rerunning_the_program() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(&dir);
        let page = program_result(
            &ctx,
            captured(&ctx, "é😀end".as_bytes(), 3).await,
            swage_python::PythonExecutionResult::default(),
            3,
        )
        .await;
        assert_eq!(page["output"], "é");
        assert_eq!(page["follow_up"]["tool"], "file_read");
        let tail = super::super::file_read::FileReadTool {
            max_output_bytes: 100,
        }
        .execute(page["follow_up"]["arguments"].clone(), &ctx)
        .await
        .unwrap();
        assert_eq!(tail["output"], "😀end");
    }

    /// The first character is returned whole where it alone is longer
    /// than the limit.
    #[tokio::test]
    async fn a_limit_inside_the_first_character_returns_that_character() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(&dir);
        let page = program_result(
            &ctx,
            captured(&ctx, "😀end".as_bytes(), 2).await,
            swage_python::PythonExecutionResult::default(),
            2,
        )
        .await;
        assert_eq!(page["output"], "😀");
        assert_eq!(page["follow_up"]["arguments"]["offset_bytes"], 4);
    }

    /// A program that ran to its end with a printout that could not all be
    /// collected says so apart from how the program ended.
    #[tokio::test]
    async fn an_incomplete_printout_is_marked_apart_from_the_programs_end() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(&dir);
        let page = program_result(
            &ctx,
            captured(&ctx, b"partial", 100).await,
            swage_python::PythonExecutionResult {
                output_incomplete: Some("Reading the program's printout failed".into()),
                ..Default::default()
            },
            100,
        )
        .await;
        assert_eq!(page["success"], true);
        assert_eq!(page["partial"], true);
        assert_eq!(
            page["output_incomplete"],
            "Reading the program's printout failed"
        );
        assert!(page.get("stopped").is_none() && page.get("timed_out").is_none());
    }
}
