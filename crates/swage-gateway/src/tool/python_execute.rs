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
    /// this host, which a call is refused with.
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
    fn continuation_fields(&self) -> &[&str] {
        &["follow_up"]
    }

    fn effect(&self, _params: &Value) -> swage_tool::session_policy::CallEffect {
        swage_tool::session_policy::CallEffect::Run
    }

    fn name(&self) -> &str {
        "python_execute"
    }

    fn cannot_work_here(&self) -> Option<String> {
        self.engine.as_ref().err().cloned()
    }

    fn description(&self) -> &str {
        "Run a Python program and return what it prints, as `output`: for arithmetic, \
         parsing, working over data, and work that takes several tool calls in one \
         program. Where one tool call is all that is wanted, make it directly. Each call \
         is a new interpreter in the session's working directory, with the standard \
         library and no third-party packages.\n\n\
         `success` is false where the program raised, with its `traceback`. One ended at \
         its time limit (`timed_out`), or stopped before it finished, comes back \
         `partial`, with what it had printed where that could be collected. Whatever it \
         changed stays changed, so read how far it got before you run it again. A printout \
         too long to return shows its beginning and is marked `truncated`, and one that is \
         not UTF-8 shows the wrong bytes replaced. Where it could be saved, \
         `stdout_artifact_path` names the file that holds all of it that was collected. \
         To read on, make the call in `follow_up` as it is given, with the tool and the \
         arguments it names: it carries on from where `output` stops, and the result of \
         each part gives the call for the next. Do not \
         run the program again to see its printout, and do not work out a place to read \
         from yourself. Where the printout was cut and the result gives no `follow_up`, \
         it was not kept as text you can read back, so print less if the program is safe \
         to run again.\n\n\
         The program is held to what a `shell` command is: unless the person has lifted \
         the sandbox, it writes only in the session's own folders and those named in \
         `needs`, and reaches the network as far as the settings allow. A command it \
         starts can fetch a stored login with `swage-login NAME`, as `shell` describes.\n\n\
         The `swage` module, already in scope, calls the session's other tools: \
         `swage.read_file(path)`, `swage.write_file(path, content)`, \
         `swage.edit_files(changes)`, `swage.web_search(query)`, \
         `swage.shell(command, timeout_secs=None)` and `swage.fetch_url(url)`. Each returns the result \
         object a direct call gives and takes that tool's optional arguments by name, \
         except `needs`. Name what those calls need in this call's own `needs`, which \
         covers them too, but for `unconfined` and a login that waits for the person's \
         yes: those reach the program and the commands it starts itself, and not \
         `swage.shell`. A tool call that fails raises `swage.ToolError`, whose `result` \
         holds what the tool returned, or `None`."
    }

    fn about_other_tools(&self) -> &[swage_tool::tool::AboutOtherTools] {
        &[swage_tool::tool::AboutOtherTools {
            tools: &["web_search"],
            text: " `swage.web_search(query)`,",
        }]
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
                    "description": "The program's source. Only what it prints comes back."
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
