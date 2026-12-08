//! Gateway-specific tool execution strategies.
//!
//! Two strategies live here:
//!
//! - **`SandboxedExecutor`** — routes tool calls through a bubblewrap sandbox.
//! - **`GatewayExecutionStrategy`** — wraps an optional inner strategy and
//!   upgrades the tool context for host-side tools so storage and WebSocket
//!   access are explicit rather than task-local.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;
use tokio::sync::mpsc;

use swage_config::ResolvedConfig;
use swage_core::{SandboxError, ToolError};
use swage_sandbox::Sandbox;
use swage_storage::store::Storage;
use swage_tool::context::{SerializableToolContext, ToolContext, serialise_tool_context};
use swage_tool::dispatch::{ToolDispatcher, ToolExecutionStrategy};
use swage_tool::tool::Tool;

use crate::device::RegisteredDevice;
use crate::plugin::reply_control::ReplyAction;
use crate::secret::SecretManager;
use crate::state::AppState;
use crate::websocket::ServerEvent;

/// Where a turn's Python runs: the boundary its shell commands run under,
/// with the turn's sandbox whose policy at each call that call's worker
/// takes.
#[derive(Clone)]
pub(crate) enum PythonBoundary {
    /// On the host with no boundary: the turn's sandbox is switched off.
    Host,
    /// Inside bubblewrap under the turn's policy.
    Sandboxed(Arc<crate::turn::TurnSandbox>),
    /// On the host under the turn's policy, as Landlock rules where the
    /// kernel has Landlock and unconfined where it has not: the permitted
    /// fallback where bubblewrap cannot run.
    Governed(Arc<crate::turn::TurnSandbox>),
}

#[derive(Clone)]
pub struct PythonExecution {
    pub(crate) boundary: PythonBoundary,
    pub egress: Option<swage_sandbox::EgressSetup>,
    /// Nested calls covered by the model turn's Python approval use this
    /// dispatcher. Reply-action children use the session dispatcher and
    /// record their parent call with the action.
    pub dispatcher: Arc<swage_tool::dispatch::ToolDispatcher>,
    // Keep the private IPC service alive through nested calls and workers.
    pub credentials: Arc<crate::git_credential::CredentialServer>,
}

/// Who owns the effect and its child calls. The host supplies this at
/// dispatch. A plugin's script cannot select a different owner.
#[derive(Clone)]
pub(crate) enum ToolInvocation {
    Turn(uuid::Uuid),
    ReplyAction(Arc<ReplyAction>),
}

/// A call's record and the call as raised under it.
#[derive(Debug, Clone)]
pub(crate) struct RaisedCall {
    pub id: uuid::Uuid,
    pub tool: String,
    pub arguments: serde_json::Value,
}

#[derive(Clone)]
pub struct GatewayToolContext {
    questions: Option<Arc<dyn swage_tool::question::AskQuestion>>,
    /// The policy the turn's dispatcher decides this call under, for a tool
    /// that decides its own reach — a browser destination — the same way.
    call_policy: Option<swage_tool::session_policy::TurnCallPolicy>,
    admission: Option<Arc<crate::session_authority::Admission>>,
    invocation: Option<ToolInvocation>,
    base: SerializableToolContext,
    pub(crate) python_execution: Option<PythonExecution>,
    ws_tx: mpsc::UnboundedSender<ServerEvent>,
    storage: Arc<dyn Storage>,
    /// The full gateway state, present when the tool runs inside a live host
    /// turn. Absent on the lighter construction paths (some tests build a
    /// context from storage alone). Tools whose work reaches beyond storage —
    /// the schedule tools, which drive the gateway's schedule service — read
    /// it and fail cleanly when it is missing.
    app_state: Option<AppState>,
    /// The session's dispatcher for calls a host-side tool makes on the
    /// session's behalf: the turn's registry, permissions and execution
    /// strategy, so a nested call meets the gates the model's own would.
    session_dispatcher: Option<Arc<ToolDispatcher>>,
    /// Where the turn places a process started on the session's behalf (a
    /// plugin's brokered process): the sandbox its commands run in, or
    /// none where the turn runs without one.
    process_placement: Option<Arc<crate::plugin::process::ProcessPlacement>>,
    plugin_completion_config: Option<Arc<ResolvedConfig>>,
    /// Where the dispatcher reports what this context's call was handed to
    /// execution as (`swage_tool::admission`): set for a call a host-side
    /// tool makes on the session's behalf, which settles its own record.
    /// A context built around another call's context starts without one,
    /// so a wrapper never reports for the call it wraps.
    call_admission: Option<swage_tool::admission::Admission>,
    /// The record of the call this context serves, as raised, where the
    /// call settles its own record: what the call is handed to execution
    /// as is written onto it at the handover ([`Self::record_handover`]).
    /// Not carried into a context built around this one.
    call_record: Option<RaisedCall>,
    /// The values of registered secrets this call's parameters named by
    /// reference, as resolved for it: a tool that shows its work, as a
    /// browser does in screenshots, keeps them out of what it records.
    resolved_secrets: Vec<String>,
    /// Whether this context serves a call a host-side tool makes on the
    /// session's behalf. Such a call's native file changes are checked
    /// against the gateway's attachments where it executes, on the call as
    /// the dispatcher's hook left it, since a sandbox receives only a wire
    /// context. Not carried into a context built around this one.
    on_session_behalf: bool,
}

impl GatewayToolContext {
    pub fn new(
        ctx: &dyn ToolContext,
        ws_tx: mpsc::UnboundedSender<ServerEvent>,
        storage: Arc<dyn Storage>,
    ) -> Self {
        Self {
            questions: ctx.questions(),
            call_policy: None,
            admission: None,
            invocation: ctx
                .as_any()
                .downcast_ref::<Self>()
                .and_then(|host| host.invocation.clone())
                .or_else(|| ctx.turn_id().map(ToolInvocation::Turn)),
            base: serialise_tool_context(ctx),
            python_execution: None,
            ws_tx,
            storage,
            app_state: None,
            session_dispatcher: None,
            process_placement: None,
            plugin_completion_config: None,
            call_admission: None,
            call_record: None,
            resolved_secrets: Vec::new(),
            on_session_behalf: false,
        }
    }

    /// Whether `value` is a registered secret's value that this call's
    /// parameters named by reference.
    pub(crate) fn is_resolved_secret(&self, value: &str) -> bool {
        self.resolved_secrets.iter().any(|secret| secret == value)
    }

    /// Mark this context as serving a call made on the session's behalf.
    pub(crate) fn on_session_behalf(mut self) -> Self {
        self.on_session_behalf = true;
        self
    }

    /// Report what this context's call is handed to execution as into
    /// `admission`.
    pub(crate) fn with_call_admission(
        mut self,
        admission: swage_tool::admission::Admission,
    ) -> Self {
        self.call_admission = Some(admission);
        self
    }

    /// Write what this context's call is handed to execution as onto
    /// `record`, the call's own record as raised.
    pub(crate) fn with_call_record(mut self, record: RaisedCall) -> Self {
        self.call_record = Some(record);
        self
    }

    /// Write onto the call's record what the dispatcher handed to execution
    /// in place of the call raised, so a settlement that never hears from
    /// the call — its turn stopped while it ran — still says what it ran as.
    /// A call handed over as raised has nothing to write.
    pub(crate) async fn record_handover(&self) {
        let (Some(admission), Some(raised)) = (&self.call_admission, &self.call_record) else {
            return;
        };
        let Some(admitted) = admission.admitted().filter(|admitted| {
            admitted.tool != raised.tool || admitted.arguments != raised.arguments
        }) else {
            return;
        };
        if let Err(error) = self
            .storage
            .record_tool_call_handover(raised.id, Some(admitted))
            .await
        {
            tracing::warn!(%error, record_id = %raised.id, "could not record what a call was handed over as");
        }
    }

    /// Decide this call's reach under the turn's call policy.
    pub fn with_call_policy(
        mut self,
        policy: Option<swage_tool::session_policy::TurnCallPolicy>,
    ) -> Self {
        self.call_policy = policy;
        self
    }

    /// The policy the turn decides this call under; absent outside a turn.
    pub fn call_policy(&self) -> Option<swage_tool::session_policy::TurnCallPolicy> {
        self.call_policy
    }

    pub(crate) fn admission(&self) -> Option<&Arc<crate::session_authority::Admission>> {
        self.admission.as_ref()
    }

    /// Carry the question gate of the call this context is built for — a
    /// nested call raises its questions through the call that runs it.
    pub fn with_questions(
        mut self,
        questions: Option<Arc<dyn swage_tool::question::AskQuestion>>,
    ) -> Self {
        self.questions = questions;
        self
    }

    pub(crate) fn for_reply_action(mut self, action: Arc<ReplyAction>) -> Self {
        self.invocation = Some(ToolInvocation::ReplyAction(action));
        self.base.turn_id = None;
        self
    }

    pub(crate) fn invocation(&self) -> Option<&ToolInvocation> {
        self.invocation.as_ref()
    }

    pub(crate) fn with_call_id(mut self, id: String) -> Self {
        self.base.call_id = Some(id);
        self
    }

    pub(crate) fn with_allowed_path(mut self, path: std::path::PathBuf) -> Self {
        self.base.allowed_paths.push(path);
        self
    }

    /// Attach where the turn places processes started on the session's
    /// behalf.
    pub fn with_process_placement(
        mut self,
        placement: Option<Arc<crate::plugin::process::ProcessPlacement>>,
    ) -> Self {
        self.process_placement = placement;
        self
    }

    /// Where the turn places processes started on the session's behalf,
    /// when this context was built inside a turn.
    pub fn process_placement(&self) -> Option<&Arc<crate::plugin::process::ProcessPlacement>> {
        self.process_placement.as_ref()
    }

    /// Attach the live gateway state to a context. Used on the host turn path
    /// so host-side tools can reach services beyond storage.
    pub fn with_app_state(mut self, app_state: Option<AppState>) -> Self {
        self.app_state = app_state;
        self
    }

    /// Attach the session's dispatcher for nested calls.
    pub fn with_session_dispatcher(mut self, dispatcher: Option<Arc<ToolDispatcher>>) -> Self {
        self.session_dispatcher = dispatcher;
        self
    }

    /// The session's dispatcher, when this context was built inside a turn
    /// whose build supplied one.
    pub fn session_dispatcher(&self) -> Option<&Arc<ToolDispatcher>> {
        self.session_dispatcher.as_ref()
    }

    pub(crate) fn plugin_completion_config(&self) -> Option<&Arc<ResolvedConfig>> {
        self.plugin_completion_config.as_ref()
    }

    pub fn ws_tx(&self) -> &mpsc::UnboundedSender<ServerEvent> {
        &self.ws_tx
    }

    pub fn storage(&self) -> &Arc<dyn Storage> {
        &self.storage
    }

    /// The live gateway state, when this context was built inside a host turn.
    pub fn app_state(&self) -> Option<&AppState> {
        self.app_state.as_ref()
    }
}

impl ToolContext for GatewayToolContext {
    fn questions(&self) -> Option<Arc<dyn swage_tool::question::AskQuestion>> {
        self.questions.clone()
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn agent_id(&self) -> &str {
        self.base.agent_id()
    }

    fn session_id(&self) -> &str {
        self.base.session_id()
    }

    fn working_directory(&self) -> &std::path::Path {
        self.base.working_directory()
    }

    fn allowed_paths(&self) -> &[std::path::PathBuf] {
        self.base.allowed_paths()
    }

    fn tool_output_directory(&self) -> Option<&std::path::Path> {
        self.base.tool_output_directory()
    }

    fn user_info(&self) -> Option<&swage_tool::context::UserInfo> {
        self.base.user_info()
    }

    fn call_id(&self) -> Option<&str> {
        self.base.call_id()
    }

    fn turn_id(&self) -> Option<uuid::Uuid> {
        self.base.turn_id()
    }

    fn admitted_to_execution(&self, tool: &str, arguments: &serde_json::Value) {
        if let Some(admission) = &self.call_admission {
            admission.admit(tool, arguments);
        }
    }
}

/// Routes tool execution through a bubblewrap sandbox.
///
/// The sandbox looks up and runs the tool by name internally, so the `tool`
/// parameter from the strategy interface is unused. The ToolDispatcher's other
/// pipeline stages (permission check, rate limit, schema validation, leak
/// detection) still run before reaching this strategy.
pub struct SandboxedExecutor {
    sandbox: Arc<dyn Sandbox>,
}

impl SandboxedExecutor {
    /// Wrap a sandbox instance for use as a tool execution strategy.
    pub fn new(sandbox: Arc<dyn Sandbox>) -> Self {
        Self { sandbox }
    }
}

#[async_trait]
impl ToolExecutionStrategy for SandboxedExecutor {
    async fn execute(
        &self,
        _tool: &dyn Tool,
        tool_name: &str,
        params: &Value,
        _ctx: &dyn ToolContext,
    ) -> Result<Value, ToolError> {
        match self.sandbox.execute_tool(tool_name, params.clone()).await {
            Ok(result) => match result.error {
                // The sandboxed tool itself reported a failure.
                Some(message) => Err(ToolError::ExecutionFailed {
                    name: tool_name.to_owned(),
                    message,
                }),
                None => Ok(result.output),
            },
            Err(SandboxError::IpcError { message }) => Err(ToolError::ExecutionFailed {
                name: tool_name.to_owned(),
                message: format!("sandbox communication error: {message}"),
            }),
            Err(other) => Err(ToolError::ExecutionFailed {
                name: tool_name.to_owned(),
                message: other.to_string(),
            }),
        }
    }
}

// ---------------------------------------------------------------------------
// GatewayExecutionStrategy — explicit host context + optional sandbox
// ---------------------------------------------------------------------------

/// Composite execution strategy for the gateway turn loop.
///
/// Intercepts tools that require host execution to provide an explicit context
/// wrapper carrying the per-turn WebSocket sender and storage. Other tools
/// delegate unchanged to the optional inner strategy (typically
/// `SandboxedExecutor`) or direct execution.
pub struct GatewayExecutionStrategy {
    /// Optional inner strategy — e.g. `SandboxedExecutor` when sandbox is enabled.
    inner: Option<Arc<dyn ToolExecutionStrategy>>,
    python_execution: Option<PythonExecution>,
    /// WebSocket sender for sub-tool lifecycle events inside Python.
    ws_tx: mpsc::UnboundedSender<ServerEvent>,
    /// Resolved device for the current turn.
    device: Option<RegisteredDevice>,
    /// Canonical secret resolution surface.
    secret_manager: Arc<SecretManager>,
    /// Durable storage surfaced to authorised host-side tools.
    storage: Arc<dyn Storage>,
    /// The live gateway state, surfaced to host-side tools that reach beyond
    /// storage. Present on the real turn path; `None` where a strategy is
    /// built without a full state (tests exercising the strategy directly).
    app_state: Option<AppState>,
    /// The dispatcher a host-side tool uses for calls it makes on the
    /// session's behalf: the same registry and permissions as the turn's
    /// own dispatcher, over a strategy of this shape. Set by the turn's
    /// build; `None` where no nested call can be gated, which refuses it.
    session_dispatcher: Option<Arc<ToolDispatcher>>,
    /// Where this turn places processes started on the session's behalf.
    process_placement: Option<Arc<crate::plugin::process::ProcessPlacement>>,
    /// The policy the dispatcher this strategy serves decides its calls
    /// under, handed to each call's context.
    call_policy: Option<swage_tool::session_policy::TurnCallPolicy>,
    admission: Option<Arc<crate::session_authority::Admission>>,
    plugin_completion_config: Option<Arc<ResolvedConfig>>,
}

impl GatewayExecutionStrategy {
    pub fn new(
        inner: Option<Arc<dyn ToolExecutionStrategy>>,
        ws_tx: mpsc::UnboundedSender<ServerEvent>,
        device: Option<RegisteredDevice>,
        secret_manager: Arc<SecretManager>,
        storage: Arc<dyn Storage>,
        app_state: Option<AppState>,
    ) -> Self {
        Self {
            inner,
            python_execution: None,
            ws_tx,
            device,
            secret_manager,
            storage,
            app_state,
            session_dispatcher: None,
            process_placement: None,
            call_policy: None,
            admission: None,
            plugin_completion_config: None,
        }
    }

    /// Hand host-side tools a dispatcher for the session's own calls.
    pub fn with_session_dispatcher(mut self, dispatcher: Arc<ToolDispatcher>) -> Self {
        self.session_dispatcher = Some(dispatcher);
        self
    }

    /// Where this turn places processes started on the session's behalf.
    pub fn with_process_placement(
        mut self,
        placement: Arc<crate::plugin::process::ProcessPlacement>,
    ) -> Self {
        self.process_placement = Some(placement);
        self
    }

    /// The configuration selected for this execution, including any turn
    /// model override, supplies the default for a plugin's completion.
    pub(crate) fn with_plugin_completion_config(mut self, config: Arc<ResolvedConfig>) -> Self {
        self.plugin_completion_config = Some(config);
        self
    }

    pub fn with_python_execution(mut self, execution: PythonExecution) -> Self {
        self.python_execution = Some(execution);
        self
    }

    pub(crate) fn with_admission(
        mut self,
        admission: Option<Arc<crate::session_authority::Admission>>,
    ) -> Self {
        self.admission = admission;
        self
    }

    /// The policy the dispatcher this strategy serves decides its calls
    /// under.
    pub fn with_call_policy(mut self, policy: swage_tool::session_policy::TurnCallPolicy) -> Self {
        self.call_policy = Some(policy);
        self
    }
}

#[async_trait]
impl ToolExecutionStrategy for GatewayExecutionStrategy {
    fn check_admission(&self, tool_name: &str) -> Result<(), ToolError> {
        if self
            .admission
            .as_ref()
            .is_some_and(|admission| admission.is_superseded())
        {
            return Err(ToolError::ExecutionFailed {
                name: tool_name.into(),
                message:
                    "The permission preset changed. Start a new turn to make another tool call."
                        .into(),
            }
            .before_execution());
        }
        Ok(())
    }

    async fn execute(
        &self,
        tool: &dyn Tool,
        tool_name: &str,
        params: &Value,
        ctx: &dyn ToolContext,
    ) -> Result<Value, ToolError> {
        let (resolved_params, resolved_secrets) = if tool.device_secret_keys().is_empty() {
            (params.clone(), Vec::new())
        } else {
            resolve_secret_params(
                params,
                tool.device_secret_keys(),
                &self.secret_manager,
                ctx.session_id().parse().ok(),
            )
            .await?
        };
        self.check_admission(tool_name)?;
        let mut gateway_ctx =
            GatewayToolContext::new(ctx, self.ws_tx.clone(), Arc::clone(&self.storage))
                .with_app_state(self.app_state.clone())
                .with_session_dispatcher(self.session_dispatcher.clone())
                .with_process_placement(self.process_placement.clone())
                .with_call_policy(self.call_policy);
        gateway_ctx.admission = self.admission.clone();
        gateway_ctx.resolved_secrets = resolved_secrets;
        gateway_ctx.python_execution = self.python_execution.clone();
        gateway_ctx.plugin_completion_config = self.plugin_completion_config.clone();
        crate::turn::refresh_attachment_roots(
            &self.storage,
            ctx.session_id(),
            &mut gateway_ctx.base.allowed_paths,
        )
        .await;

        // The call has passed every gate and is handed to execution here: a
        // caller that settles its own record has the handover written onto
        // it before any work starts.
        if let Some(caller) = ctx.as_any().downcast_ref::<GatewayToolContext>() {
            caller.record_handover().await;
        }

        if let Some(device) = self
            .device
            .as_ref()
            .filter(|host| host.kind != crate::device::DeviceKind::Local)
        {
            crate::tool::workspace::require_native_file_write_access(
                tool_name,
                &resolved_params,
                &gateway_ctx,
                true,
            )
            .await?;
            self.check_admission(tool_name)?;
            let state = self
                .app_state
                .as_ref()
                .ok_or_else(|| ToolError::ExecutionFailed {
                    name: tool_name.to_string(),
                    message: "device execution needs the live gateway state".to_string(),
                })?;
            ctx.mark_execution_started();
            // Gateway runtime storage is not a path on the paired machine.
            let mut device_ctx = serialise_tool_context(ctx);
            device_ctx.tool_output_directory = None;
            return crate::device::execute_on_remote_device(
                state,
                device,
                tool_name,
                &resolved_params,
                &device_ctx,
            )
            .await;
        }

        // A call made on the session's behalf may run in a sandbox, whose
        // wire context carries no attachment authority, so its native file
        // changes are checked here: after the hook and every gate, on the
        // invocation about to run.
        if ctx
            .as_any()
            .downcast_ref::<GatewayToolContext>()
            .is_some_and(|caller| caller.on_session_behalf)
        {
            crate::tool::workspace::require_native_file_write_access(
                tool_name,
                &resolved_params,
                &gateway_ctx,
                false,
            )
            .await
            .map_err(ToolError::before_execution)?;
        }

        if tool.requires_device_execution() {
            ctx.mark_execution_started();
            tool.execute(resolved_params, &gateway_ctx)
                .await
                .map_err(ToolError::execution_uncertain)
        } else {
            // Secret-aware tools run on the host so raw values never enter sandbox IPC.
            if !tool.device_secret_keys().is_empty() {
                ctx.mark_execution_started();
                return tool
                    .execute(resolved_params, &gateway_ctx)
                    .await
                    .map_err(ToolError::execution_uncertain);
            }
            match &self.inner {
                Some(strategy) => {
                    ctx.mark_execution_started();
                    strategy
                        .execute(tool, tool_name, &resolved_params, &gateway_ctx)
                        .await
                }
                None => {
                    ctx.mark_execution_started();
                    tool.execute(resolved_params, &gateway_ctx)
                        .await
                        .map_err(ToolError::execution_uncertain)
                }
            }
        }
    }
}

async fn resolve_secret_params(
    params: &Value,
    keys: &[&str],
    secret_manager: &SecretManager,
    session_id: Option<uuid::Uuid>,
) -> Result<(Value, Vec<String>), ToolError> {
    let mut resolved = params.clone();
    let mut secrets = Vec::new();
    let Some(object) = resolved.as_object_mut() else {
        return Ok((resolved, secrets));
    };
    for key in keys {
        let Some(value) = object.get_mut(*key) else {
            continue;
        };
        let Some(reference) = value.as_str() else {
            continue;
        };
        if !reference.starts_with("secret://") {
            continue;
        }
        let secret = secret_manager
            .resolve_for_session(reference, session_id)
            .await
            .map_err(|error| ToolError::ExecutionFailed {
                name: "secret_resolution".into(),
                message: error.to_string(),
            })?;
        secrets.push(secret.value.clone());
        *value = Value::String(secret.value);
    }
    Ok((resolved, secrets))
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    use serde_json::json;
    use swage_sandbox::ToolCallResult;
    use swage_storage::SqliteStorage;
    use swage_tool::context::MockToolContext;
    use swage_tool::dispatch::ToolExecutionStrategy;
    use tokio::sync::Mutex;

    // -- Mock sandbox ---------------------------------------------------------

    /// Canned responses for the mock sandbox.
    enum MockResponse {
        Success(Value),
        ToolError(String),
        IpcError(String),
        Unavailable(String),
    }

    struct MockSandbox {
        /// The response to return from execute_tool.
        response: Mutex<MockResponse>,
        /// Records the (tool_name, params) from the last call.
        last_call: Mutex<Option<(String, Value)>>,
    }

    impl MockSandbox {
        fn new(response: MockResponse) -> Self {
            Self {
                response: Mutex::new(response),
                last_call: Mutex::new(None),
            }
        }
    }

    #[async_trait]
    impl Sandbox for MockSandbox {
        async fn spawn_agent(&mut self) -> Result<(), SandboxError> {
            Ok(())
        }

        async fn execute_tool(
            &self,
            tool_name: &str,
            params: Value,
        ) -> Result<ToolCallResult, SandboxError> {
            *self.last_call.lock().await = Some((tool_name.to_owned(), params.clone()));

            match &*self.response.lock().await {
                MockResponse::Success(output) => Ok(ToolCallResult {
                    output: output.clone(),
                    duration_ms: 0,
                    error: None,
                }),
                MockResponse::ToolError(msg) => Ok(ToolCallResult {
                    output: Value::Null,
                    duration_ms: 0,
                    error: Some(msg.clone()),
                }),
                MockResponse::IpcError(msg) => Err(SandboxError::IpcError {
                    message: msg.clone(),
                }),
                MockResponse::Unavailable(msg) => Err(SandboxError::Unavailable {
                    message: msg.clone(),
                }),
            }
        }

        async fn shutdown(&self) -> Result<(), SandboxError> {
            Ok(())
        }
    }

    // -- Dummy tool (unused by sandbox path, but required by the trait) --------

    struct DummyTool;

    #[async_trait]
    impl Tool for DummyTool {
        fn name(&self) -> &str {
            "dummy"
        }
        fn description(&self) -> &str {
            "unused"
        }
        fn parameters(&self) -> Value {
            json!({"type": "object"})
        }
        async fn execute(
            &self,
            _params: Value,
            _ctx: &dyn ToolContext,
        ) -> Result<Value, ToolError> {
            panic!("sandbox path should never call tool.execute() directly")
        }
    }

    struct ObservingTool {
        output: Value,
        requires_device_execution: bool,
        last_execution: Mutex<Option<ObservedExecution>>,
    }

    type ObservedExecution = (bool, Option<String>, Option<uuid::Uuid>);

    impl ObservingTool {
        fn new(output: Value) -> Self {
            Self {
                output,
                requires_device_execution: false,
                last_execution: Mutex::new(None),
            }
        }

        fn host_only(output: Value) -> Self {
            Self {
                output,
                requires_device_execution: true,
                last_execution: Mutex::new(None),
            }
        }
    }

    #[async_trait]
    impl Tool for ObservingTool {
        fn name(&self) -> &str {
            "observing"
        }

        fn description(&self) -> &str {
            "observes its execution context"
        }

        fn parameters(&self) -> Value {
            json!({"type": "object"})
        }

        fn requires_device_execution(&self) -> bool {
            self.requires_device_execution
        }

        async fn execute(&self, _params: Value, ctx: &dyn ToolContext) -> Result<Value, ToolError> {
            *self.last_execution.lock().await = Some((
                ctx.as_any().is::<GatewayToolContext>(),
                ctx.call_id().map(ToOwned::to_owned),
                ctx.turn_id(),
            ));
            Ok(self.output.clone())
        }
    }

    struct SecretAwareTool;

    #[async_trait]
    impl Tool for SecretAwareTool {
        fn name(&self) -> &str {
            "secret_aware"
        }

        fn description(&self) -> &str {
            "returns a host-injected secret"
        }

        fn parameters(&self) -> Value {
            json!({
                "type": "object",
                "properties": {
                    "secret": { "type": "string" }
                },
                "required": ["secret"]
            })
        }

        fn device_secret_keys(&self) -> &[&str] {
            &["secret"]
        }

        async fn execute(&self, params: Value, _ctx: &dyn ToolContext) -> Result<Value, ToolError> {
            Ok(json!({"secret": params["secret"].as_str().unwrap_or_default()}))
        }
    }

    struct RecordingStrategy {
        output: Value,
        last_call: Mutex<Option<(String, bool)>>,
    }

    impl RecordingStrategy {
        fn new(output: Value) -> Self {
            Self {
                output,
                last_call: Mutex::new(None),
            }
        }
    }

    #[async_trait]
    impl ToolExecutionStrategy for RecordingStrategy {
        async fn execute(
            &self,
            _tool: &dyn Tool,
            tool_name: &str,
            _params: &Value,
            ctx: &dyn ToolContext,
        ) -> Result<Value, ToolError> {
            *self.last_call.lock().await = Some((
                tool_name.to_string(),
                ctx.as_any().is::<GatewayToolContext>(),
            ));
            Ok(self.output.clone())
        }
    }

    fn ctx() -> MockToolContext {
        MockToolContext::new("agent-test", "sess-test")
    }

    // -- Tests ----------------------------------------------------------------

    #[tokio::test]
    async fn routes_call_through_sandbox_and_returns_output() {
        let sandbox = Arc::new(MockSandbox::new(MockResponse::Success(
            json!({"result": "ok"}),
        )));
        let executor = SandboxedExecutor::new(sandbox.clone());

        let result = executor
            .execute(&DummyTool, "echo", &json!({"text": "hi"}), &ctx())
            .await
            .expect("should succeed");

        assert_eq!(result, json!({"result": "ok"}));

        // Verify the sandbox received the correct tool name and params.
        let last = sandbox.last_call.lock().await;
        let (name, params) = last.as_ref().expect("sandbox should have been called");
        assert_eq!(name, "echo");
        assert_eq!(params, &json!({"text": "hi"}));
    }

    #[tokio::test]
    async fn invalid_arguments_are_rejected_before_dispatch_reaches_the_executor() {
        use crate::tool::file_write::FileWriteTool;
        use crate::tool::shell::{ShellEnvironment, ShellTool};
        use crate::tool::url_fetch::UrlFetchTool;
        use swage_protocol::client::conversation::ToolExecution;
        use swage_tool::dispatch::ToolDispatcher;

        let sandbox = Arc::new(MockSandbox::new(MockResponse::Success(json!({}))));
        let shell: Arc<dyn Tool> = Arc::new(ShellTool {
            timeout: std::time::Duration::from_secs(5),
            max_output_bytes: 1024,
            environment: ShellEnvironment::Inherited,
        });
        let dispatcher = ToolDispatcher::allow_all([
            shell,
            Arc::new(FileWriteTool),
            Arc::new(UrlFetchTool::default()),
        ])
        .with_execution_strategy(Arc::new(SandboxedExecutor::new(sandbox.clone())));

        for (tool, params, detail) in [
            (
                "shell",
                json!({"command": ""}),
                "Missing or empty 'command' argument",
            ),
            (
                "file_write",
                json!({"path": "notes.md", "content": "text", "append": "yes"}),
                "append",
            ),
            ("url_fetch", json!({"url": "ftp://example.test"}), "ftp"),
        ] {
            let error = dispatcher
                .dispatch(tool, params, &ctx(), "agent-test")
                .await
                .unwrap_err();
            assert_eq!(error.execution(), ToolExecution::refused());
            let rendered = swage_agent::agent::format_tool_error_for_model(&error);
            assert!(
                rendered.starts_with(&format!("Tool error: invalid parameters for `{tool}`")),
                "{rendered}"
            );
            assert!(rendered.contains(detail), "{rendered}");
        }
        assert!(sandbox.last_call.lock().await.is_none());
    }

    #[tokio::test]
    async fn tool_error_maps_to_execution_failed() {
        let sandbox = Arc::new(MockSandbox::new(MockResponse::ToolError(
            "division by zero".to_string(),
        )));
        let executor = SandboxedExecutor::new(sandbox);

        let err = executor
            .execute(&DummyTool, "calc", &json!({}), &ctx())
            .await
            .expect_err("tool error should propagate");

        assert!(matches!(err, ToolError::ExecutionFailed { .. }));
        assert!(err.to_string().contains("division by zero"));
    }

    #[tokio::test]
    async fn ipc_error_maps_with_prefix() {
        let sandbox = Arc::new(MockSandbox::new(MockResponse::IpcError(
            "pipe broken".to_string(),
        )));
        let executor = SandboxedExecutor::new(sandbox);

        let err = executor
            .execute(&DummyTool, "shell", &json!({}), &ctx())
            .await
            .expect_err("IPC error should propagate");

        assert!(matches!(err, ToolError::ExecutionFailed { .. }));
        assert!(
            err.to_string()
                .contains("sandbox communication error: pipe broken"),
            "expected prefixed message, got: {err}",
        );
    }

    #[tokio::test]
    async fn other_sandbox_error_maps_to_execution_failed() {
        let sandbox = Arc::new(MockSandbox::new(MockResponse::Unavailable(
            "bwrap not installed".to_string(),
        )));
        let executor = SandboxedExecutor::new(sandbox);

        let err = executor
            .execute(&DummyTool, "shell", &json!({}), &ctx())
            .await
            .expect_err("unavailable error should propagate");

        assert!(matches!(err, ToolError::ExecutionFailed { .. }));
        assert!(err.to_string().contains("bwrap not installed"));
    }

    #[tokio::test]
    async fn gateway_strategy_executes_device_required_tools_with_gateway_context() {
        let (ws_tx, _ws_rx) = mpsc::unbounded_channel();
        let inner = Arc::new(RecordingStrategy::new(json!({"via": "strategy"})));
        let storage: Arc<dyn swage_storage::store::Storage> =
            Arc::new(SqliteStorage::in_memory().unwrap());
        let secret_manager = Arc::new(crate::secret::SecretManager::new(Arc::clone(&storage)));
        let executor = GatewayExecutionStrategy::new(
            Some(inner.clone()),
            ws_tx,
            None,
            secret_manager,
            storage,
            None,
        );
        let tool = ObservingTool::host_only(json!({"via": "tool"}));
        let turn_id =
            uuid::Uuid::parse_str("00000000-0000-0000-0000-000000000123").expect("valid UUID");
        let mut tool_ctx = ctx();
        tool_ctx.call_id = Some("call-123".to_string());
        tool_ctx.turn_id = Some(turn_id);

        let result = executor
            .execute(
                &tool,
                "device_required",
                &json!({"code": "print(1)"}),
                &tool_ctx,
            )
            .await
            .expect("host-required tool should run on the host");

        assert_eq!(result, json!({"via": "tool"}));
        assert!(
            inner.last_call.lock().await.is_none(),
            "host-required tool should bypass the inner strategy",
        );

        let observed = tool
            .last_execution
            .lock()
            .await
            .clone()
            .expect("tool should have been executed");
        assert!(
            observed.0,
            "host-required tool should receive GatewayToolContext"
        );
        assert_eq!(observed.1.as_deref(), Some("call-123"));
        assert_eq!(observed.2, Some(turn_id));
    }

    /// A folder attached to the session's topic after the turn fixed its
    /// roots is the turn's to read at its next call. A location the person
    /// allowed that is also an untrusted attachment's folder stays allowed.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_file_tool_follows_the_attachments_as_they_stand_at_each_call() {
        use swage_storage::store::TopicStore;

        let (ws_tx, _ws_rx) = mpsc::unbounded_channel();
        let sqlite = Arc::new(SqliteStorage::in_memory().unwrap());
        let storage: Arc<dyn swage_storage::store::Storage> = sqlite.clone();
        let secret_manager = Arc::new(crate::secret::SecretManager::new(Arc::clone(&storage)));
        let executor = GatewayExecutionStrategy::new(
            None,
            ws_tx,
            None,
            secret_manager,
            Arc::clone(&storage),
            None,
        );
        let topic = sqlite.general_scope().await.unwrap();
        let session = storage
            .create_session(swage_storage::fixtures::new_session(topic.id))
            .await
            .unwrap();
        let scratch = tempfile::tempdir().unwrap();
        let attached = tempfile::tempdir().unwrap();
        let folder = attached.path().canonicalize().unwrap();
        std::fs::write(folder.join("notes.txt"), "attached mid-turn").unwrap();
        let mut ctx = MockToolContext::new("agent", session.id.to_string());
        ctx.working_directory = scratch.path().to_path_buf();
        let tool = crate::tool::file_read::FileReadTool {
            max_output_bytes: 1_000,
        };
        let path = folder.join("notes.txt").to_string_lossy().into_owned();
        let read = async |ctx: &MockToolContext| {
            executor
                .execute(&tool, "file_read", &json!({ "path": path }), ctx)
                .await
        };

        let attachment = storage
            .create_workspace_attachment(swage_storage::NewWorkspaceAttachment {
                topic_id: topic.id,
                label: "attached".into(),
                path: folder.to_string_lossy().into_owned(),
                permissions: vec!["read".into()],
                is_trusted: true,
            })
            .await
            .unwrap();
        let output = read(&ctx).await.expect("the attached folder is readable");
        assert_eq!(output["output"], "attached mid-turn");

        storage
            .set_workspace_trust(attachment.id, false)
            .await
            .unwrap();
        assert!(
            matches!(
                read(&ctx).await,
                Err(ToolError::RequiresLocationApproval { .. })
            ),
            "an untrusted folder is not added"
        );
        ctx.allowed_paths = vec![folder.clone()];
        let output = read(&ctx)
            .await
            .expect("the person's answer for the folder still holds");
        assert_eq!(output["output"], "attached mid-turn");
    }

    #[tokio::test]
    async fn gateway_strategy_keeps_non_python_tools_on_inner_strategy() {
        let (ws_tx, _ws_rx) = mpsc::unbounded_channel();
        let inner = Arc::new(RecordingStrategy::new(json!({"via": "strategy"})));
        let storage: Arc<dyn swage_storage::store::Storage> =
            Arc::new(SqliteStorage::in_memory().unwrap());
        let secret_manager = Arc::new(crate::secret::SecretManager::new(Arc::clone(&storage)));
        let executor = GatewayExecutionStrategy::new(
            Some(inner.clone()),
            ws_tx,
            None,
            secret_manager,
            storage,
            None,
        );
        let tool = ObservingTool::new(json!({"via": "tool"}));

        let result = executor
            .execute(&tool, "shell", &json!({"command": "pwd"}), &ctx())
            .await
            .expect("non-python tools should still use the inner strategy");

        assert_eq!(result, json!({"via": "strategy"}));
        assert!(
            tool.last_execution.lock().await.is_none(),
            "tool should not be executed directly when an inner strategy is present",
        );

        let last_call = inner
            .last_call
            .lock()
            .await
            .clone()
            .expect("inner strategy should have been called");
        assert_eq!(last_call.0, "shell");
        assert!(
            last_call.1,
            "gateway tools should receive the gateway execution context",
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn gateway_strategy_resolves_secret_refs_on_host_and_bypasses_inner_strategy() {
        // The managed-secret backend reads its encryption key from the
        // environment; the guard sets it and holds it against the other
        // tests that set it, for as long as this test runs.
        let _key = crate::secret::tests::with_secret_env().await;
        let (ws_tx, _ws_rx) = mpsc::unbounded_channel();
        let inner = Arc::new(RecordingStrategy::new(json!({"via": "strategy"})));
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let secret_manager = Arc::new(crate::secret::SecretManager::new(
            Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>
        ));
        let secret = secret_manager
            .create_secret(crate::secret::CreateSecretRequest {
                name: "Tool secret".into(),
                material_kind: "plugin_secret".into(),
                owner_kind: "service".into(),
                backend_kind: "managed".into(),
                scope_kind: "plugin".into(),
                scope_id: Some("demo".into()),
                metadata: None,
                value: Some("host-only-secret".into()),
                external_reference: None,
            })
            .await
            .unwrap();
        let executor = GatewayExecutionStrategy::new(
            Some(inner.clone()),
            ws_tx,
            None,
            secret_manager,
            storage,
            None,
        );

        let result = executor
            .execute(
                &SecretAwareTool,
                "secret_aware",
                &json!({"secret": secret.reference}),
                &ctx(),
            )
            .await
            .expect("secret-aware tool should resolve on the host");

        assert_eq!(result["secret"], "host-only-secret");
        assert!(
            inner.last_call.lock().await.is_none(),
            "secret-aware tool should bypass the inner strategy so raw secrets do not enter sandbox IPC"
        );
    }
}
