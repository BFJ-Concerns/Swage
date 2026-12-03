//! PythonExecuteTool — the `python_execute` tool backed by child workers, run
//! under the calling turn's sandbox where it has one.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;

use swage_core::ToolError;
use swage_python::{PythonWorkerRuntime, WorkerBoundary, WorkerPool};

use crate::tool_executor::PythonBoundary;
use swage_storage::store::Storage;
use swage_tool::context::{ToolContext, serialise_tool_context};

use super::Tool;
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
         back. The standard library can be imported and third-party packages cannot. An \
         exception fails the call with its traceback, and so does running past the \
         installation's time limit. The program starts in the session's working directory \
         and runs as a `shell` command would: unless the operator has lifted the sandbox, it \
         can change files under the working directory and little outside it, and it reaches \
         the network only as far as the operator lets sandboxed commands reach it. The \
         `swage` module, already in scope, calls the session's other tools from inside the \
         program. Each of its functions makes one call to the tool it is named for and returns \
         that tool's result object, the same fields a direct call gives: \
         `swage.read_file(path)`, `swage.write_file(path, content)`, \
         `swage.edit_files(changes)`, `swage.list_files(path)`, \
         `swage.search_files(pattern, path)`, `swage.shell(command)`, \
         `swage.fetch_url(url)` and `swage.web_search(query)`. A tool call that fails raises \
         `swage.ToolError`. Where one tool call is all that is wanted, calling the tool \
         directly is simpler."
    }

    fn parameters(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "code": {
                    "type": "string",
                    "description": "The program's source. It prints whatever should come back."
                }
            },
            "required": ["code"]
        })
    }

    fn requires_device_execution(&self) -> bool {
        true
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

        let engine = self
            .engine
            .as_ref()
            .map_err(|reason| ToolError::ExecutionFailed {
                name: self.name().to_owned(),
                message: format!("Python cannot run on this host: {reason}"),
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
                action: Arc::clone(action),
                dispatcher: Arc::clone(&execution.dispatcher),
                context: gateway_ctx.clone(),
                parent_call_id: parent_call_id.to_string(),
                storage: Arc::clone(&self.storage),
            }),
            Some(ToolInvocation::Turn(turn_id)) => Box::new(
                NestedToolRuntime::new(
                    Arc::clone(&execution.dispatcher),
                    gateway_ctx.ws_tx().clone(),
                    Arc::clone(&self.storage),
                    *turn_id,
                    parent_call_id.to_string(),
                    serialise_tool_context(ctx),
                )
                .with_app_state(gateway_ctx.app_state().cloned())
                .with_questions(ctx.questions()),
            ),
            None => {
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
        let boundary = match &execution.boundary {
            PythonBoundary::Host => WorkerBoundary::Host,
            PythonBoundary::Sandboxed(sandbox) => match turn_policy(sandbox).await? {
                Some(policy) => WorkerBoundary::Sandboxed(policy.sandbox().clone()),
                None => WorkerBoundary::Host,
            },
            PythonBoundary::Governed(sandbox) => match turn_policy(sandbox).await? {
                Some(policy) => WorkerBoundary::Governed(policy.sandbox().clone()),
                None => WorkerBoundary::Host,
            },
            #[cfg(target_os = "linux")]
            PythonBoundary::Leased(turn) => {
                let placement = turn.worker_placement(ctx).await.map_err(|error| {
                    ToolError::ExecutionFailed {
                        name: self.name().to_owned(),
                        message: error.to_string(),
                    }
                    .before_execution()
                })?;
                WorkerBoundary::Leased(Arc::new(placement))
            }
        };
        #[cfg(target_os = "linux")]
        let supervised = matches!(&boundary, WorkerBoundary::Leased(_));
        #[cfg(not(target_os = "linux"))]
        let supervised = false;
        let mut lease = engine
            .pool
            .acquire_for_turn(boundary, execution.egress.clone())
            .await
            .map_err(|error| {
                let failure = ToolError::ExecutionFailed {
                    name: self.name().to_owned(),
                    message: error.to_string(),
                };
                if supervised {
                    failure.before_execution()
                } else {
                    failure
                }
            })?;

        ctx.mark_execution_started();
        let result = engine
            .runtime
            .execute_python(
                lease.worker_mut(),
                &code,
                ctx.working_directory(),
                nested_host.as_ref(),
            )
            .await;
        lease.mark_spent().await;

        let result = result.map_err(|error| ToolError::ExecutionFailed {
            name: self.name().to_owned(),
            message: error.to_string(),
        })?;

        if let Some(traceback) = result.traceback {
            return Err(ToolError::ExecutionFailed {
                name: self.name().to_owned(),
                message: traceback,
            });
        }

        Ok(serde_json::json!({ "output": result.stdout }))
    }
}
