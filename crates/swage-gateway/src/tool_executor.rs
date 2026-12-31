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
use swage_protocol::client::question::{AlsoOpens, LocationAccess, QuestionSubject};
use swage_protocol::client::resource::ResourceItem;
use swage_sandbox::Sandbox;
use swage_storage::{SecretRecord, store::Storage};
use swage_tool::approval_subject::{ReviewedVersion, VersionReview};
use swage_tool::context::{SerializableToolContext, ToolContext, serialise_tool_context};
use swage_tool::dispatch::{ToolDispatcher, ToolExecutionStrategy};
use swage_tool::permission::PermissionCheckResult;
use swage_tool::tool::{SecretDestination, Tool};

use crate::device::RegisteredDevice;
use crate::plugin::reply_control::ReplyAction;
use crate::secret::SecretManager;
use crate::state::AppState;
use crate::tool::tools_question::{self, DefinedTools};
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
    pub(crate) timeout: std::time::Duration,
    pub(crate) max_output_bytes: usize,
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
    /// The script a schedule's run starts with.
    ScheduleRun(uuid::Uuid),
}

#[derive(Clone)]
pub struct GatewayToolContext {
    pub(crate) skill_files: crate::skill::TurnSkillFiles,
    questions: Option<Arc<dyn swage_tool::question::AskQuestion>>,
    /// The policy the turn's dispatcher decides this call under, for a tool
    /// that decides its own reach — a browser destination — the same way.
    call_policy: Option<swage_tool::session_policy::TurnCallPolicy>,
    /// The turn's admission, held so that a change of the session's authority
    /// waits for this call to end.
    _admission: Option<Arc<crate::session_authority::Admission>>,
    invocation: Option<ToolInvocation>,
    base: SerializableToolContext,
    /// The folders the session has as this call is made, which `base` leaves
    /// out so that a call made under this one asks again.
    pub(crate) folders: crate::turn::SessionFolders,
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
    /// What the turn this call belongs to may use, for a tool that opens
    /// something of its own to the run, as a site, or that hands on work.
    pub(crate) access: Option<Arc<crate::turn::TurnAccess>>,
    /// The places outside the turn's own that it took or was allowed, each
    /// open to the file tools for the access it was given for.
    pub(crate) taken_places: Vec<(std::path::PathBuf, LocationAccess)>,
    plugin_completion_config: Option<Arc<ResolvedConfig>>,
    /// Where the dispatcher reports what this context's call was handed to
    /// execution as (`swage_tool::admission`): set for a call a host-side
    /// tool makes on the session's behalf, which settles its own record.
    /// A context built around another call's context starts without one,
    /// so a wrapper never reports for the call it wraps.
    call_admission: Option<swage_tool::admission::Admission>,
    /// What the person was told this context's call changes, and said yes to
    /// (`swage_tool::admission::Admission::allowed_change`).
    pub(crate) allowed_change: Option<Value>,
    /// The stop of the call this context serves (`swage_tool::call_stop`),
    /// set where an execution strategy builds the context for the call it
    /// was handed, so the strategy or the tool it runs the call with can
    /// answer the turn's stop. A context built around another call's
    /// context starts without one: a nested call never answers that call's
    /// stop, and has one of its own only where its caller gives it one
    /// ([`Self::with_call_stop`]).
    call_stop: Option<swage_tool::call_stop::CallStop>,
    /// What a program this call starts on the host fetches logins with
    /// (`crate::login`).
    program_environment: Vec<(String, String)>,
    /// What the programs of this call show that they are its own with.
    call_environment: Vec<(String, String)>,
    /// What the turn may use, where this context was built inside one.
    turn_access: Option<Arc<crate::turn::TurnAccess>>,
    /// The registered secret this call's parameters named by reference, as
    /// resolved for it: a tool that shows its work, as a browser does in
    /// screenshots, keeps the value out of what it records.
    resolved_secret: Option<SecretForSite>,
    /// The dispatcher of a call a host-side tool makes on the
    /// session's behalf. Such a call's native file changes are checked
    /// against the gateway's attachments where it executes, on the call as
    /// the dispatcher's hook left it, since a sandbox receives only a wire
    /// context. Also used to describe the grants the caller has.
    calling_dispatcher: Option<Arc<ToolDispatcher>>,
    /// Where the call reports what it has done, shared with the context
    /// the agent settles the call from.
    call_progress: Option<swage_tool::context::CallProgress>,
}

/// A registered secret's value as resolved for one call, and the one site
/// (an origin) the call may hand it to.
#[derive(Clone)]
pub(crate) struct SecretForSite {
    value: String,
    pub(crate) site: String,
}

impl GatewayToolContext {
    pub fn new(
        ctx: &dyn ToolContext,
        ws_tx: mpsc::UnboundedSender<ServerEvent>,
        storage: Arc<dyn Storage>,
    ) -> Self {
        Self {
            skill_files: Default::default(),
            questions: ctx.questions(),
            call_policy: None,
            _admission: None,
            invocation: ctx
                .as_any()
                .downcast_ref::<Self>()
                .and_then(|host| host.invocation.clone())
                .or_else(|| ctx.turn_id().map(ToolInvocation::Turn)),
            base: serialise_tool_context(ctx),
            folders: ctx
                .as_any()
                .downcast_ref::<Self>()
                .map(|host| host.folders.clone())
                .unwrap_or_default(),
            python_execution: None,
            ws_tx,
            storage,
            app_state: None,
            session_dispatcher: None,
            process_placement: None,
            access: None,
            taken_places: Vec::new(),
            plugin_completion_config: None,
            call_admission: None,
            allowed_change: None,
            call_stop: None,
            program_environment: Vec::new(),
            call_environment: Vec::new(),
            turn_access: None,
            resolved_secret: None,
            calling_dispatcher: ctx
                .as_any()
                .downcast_ref::<Self>()
                .and_then(|parent| parent.calling_dispatcher.clone()),
            call_progress: ctx.call_progress().cloned(),
        }
    }

    /// The registered secret `value` was resolved from, where this call's
    /// parameters named one by reference.
    pub(crate) fn resolved_secret(&self, value: &str) -> Option<&SecretForSite> {
        self.resolved_secret
            .as_ref()
            .filter(|secret| secret.value == value)
    }

    /// Report what this context's call does into `progress`, for a call
    /// whose caller registered it there.
    pub(crate) fn with_call_progress(
        mut self,
        progress: swage_tool::context::CallProgress,
    ) -> Self {
        self.call_progress = Some(progress);
        self
    }

    /// Serve a call whose stop is `stop`: a nested call its running call
    /// stops out of its own time to answer (`swage_tool::call_stop`).
    pub(crate) fn with_call_stop(mut self, stop: swage_tool::call_stop::CallStop) -> Self {
        self.call_stop = Some(stop);
        self
    }

    /// Mark this context as serving a call made on the session's behalf.
    pub(crate) fn on_session_behalf(mut self, dispatcher: Arc<ToolDispatcher>) -> Self {
        self.calling_dispatcher = Some(dispatcher);
        self
    }

    /// A nested call can describe the grants of its own caller without
    /// being given the ability to dispatch further calls.
    pub(crate) fn tool_grants(&self) -> Option<&ToolDispatcher> {
        self.calling_dispatcher
            .as_deref()
            .or(self.session_dispatcher.as_deref())
    }

    pub(crate) fn called_by_program(&self) -> bool {
        self.calling_dispatcher.is_some()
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

    pub(crate) fn for_schedule_run(mut self, run_id: uuid::Uuid) -> Self {
        self.invocation = Some(ToolInvocation::ScheduleRun(run_id));
        self
    }

    /// What the turn this call belongs to may use.
    pub(crate) fn access(&self) -> Option<&Arc<crate::turn::TurnAccess>> {
        self.access.as_ref()
    }

    /// Where this call asks, including the schedule of the work that made it.
    pub(crate) fn answer_place(
        &self,
        session_id: uuid::Uuid,
    ) -> Option<swage_protocol::client::question::QuestionPlace> {
        self.access.as_ref()?.answer_place(Some(session_id))
    }

    /// The limits the call's work came with, where another run handed it on.
    pub(crate) fn handed_on(&self) -> Option<&crate::turn::HandedOn> {
        self.access.as_ref()?.handed_on()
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

    /// What the turn may use, when this context was built inside one.
    pub(crate) fn turn_access(&self) -> Option<&Arc<crate::turn::TurnAccess>> {
        self.turn_access.as_ref()
    }

    /// Give a context built outside a turn what its caller may use.
    #[cfg(test)]
    pub(crate) fn of_turn(mut self, access: crate::turn::TurnAccess) -> Self {
        let access = Arc::new(access);
        self.turn_access = Some(Arc::clone(&access));
        self.access = Some(access);
        self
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

    fn result_images_carried(&self) -> Option<usize> {
        self.base.result_images_carried()
    }

    fn user_info(&self) -> Option<&swage_tool::context::UserInfo> {
        self.base.user_info()
    }

    fn call_id(&self) -> Option<&str> {
        self.base.call_id()
    }

    fn tool_call_record_id(&self) -> Option<uuid::Uuid> {
        self.base.tool_call_record_id()
    }

    fn turn_id(&self) -> Option<uuid::Uuid> {
        self.base.turn_id()
    }

    fn call_admission(&self) -> Option<&swage_tool::admission::Admission> {
        self.call_admission.as_ref()
    }

    fn call_progress(&self) -> Option<&swage_tool::context::CallProgress> {
        self.call_progress.as_ref()
    }

    fn call_stop(&self) -> Option<&swage_tool::call_stop::CallStop> {
        self.call_stop.as_ref()
    }

    fn program_environment(&self) -> &[(String, String)] {
        &self.program_environment
    }

    fn call_environment(&self) -> &[(String, String)] {
        &self.call_environment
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
        ctx: &dyn ToolContext,
    ) -> Result<Value, ToolError> {
        match self
            .sandbox
            .execute_tool_in_call(
                tool_name,
                params.clone(),
                ctx.call_stop(),
                ctx.call_environment(),
            )
            .await
        {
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
    skill_files: crate::skill::TurnSkillFiles,
    /// What the turn may use: asked before a call that names something it
    /// needs, and after a command that was stopped at something.
    access: Option<Arc<crate::turn::TurnAccess>>,
    /// Optional inner strategy — e.g. `SandboxedExecutor` when sandbox is enabled.
    inner: Option<Arc<dyn ToolExecutionStrategy>>,
    python_execution: Option<PythonExecution>,
    /// WebSocket sender for sub-tool lifecycle events inside Python.
    ws_tx: mpsc::UnboundedSender<ServerEvent>,
    /// Resolved device for the current turn.
    device: Option<RegisteredDevice>,
    /// Whether the turn works in a folder it was given, which can be taken
    /// away while it runs.
    works_in_given_folder: bool,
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
    /// The sandbox the turn's commands run in, for a result to say what of
    /// this machine it kept from the command.
    turn_sandbox: Option<Arc<crate::turn::TurnSandbox>>,
    /// The policy the dispatcher this strategy serves decides its calls
    /// under, handed to each call's context.
    call_policy: Option<swage_tool::session_policy::TurnCallPolicy>,
    admission: Option<Arc<crate::session_authority::Admission>>,
    plugin_completion_config: Option<Arc<ResolvedConfig>>,
}

impl GatewayExecutionStrategy {
    pub(crate) fn with_skill_files(mut self, files: crate::skill::TurnSkillFiles) -> Self {
        self.skill_files = files;
        self
    }

    pub(crate) fn with_access(mut self, access: Arc<crate::turn::TurnAccess>) -> Self {
        self.access = Some(access);
        self
    }

    pub fn new(
        inner: Option<Arc<dyn ToolExecutionStrategy>>,
        ws_tx: mpsc::UnboundedSender<ServerEvent>,
        device: Option<RegisteredDevice>,
        secret_manager: Arc<SecretManager>,
        storage: Arc<dyn Storage>,
        app_state: Option<AppState>,
    ) -> Self {
        Self {
            skill_files: Default::default(),
            access: None,
            inner,
            python_execution: None,
            ws_tx,
            device,
            works_in_given_folder: false,
            secret_manager,
            storage,
            app_state,
            session_dispatcher: None,
            process_placement: None,
            turn_sandbox: None,
            call_policy: None,
            admission: None,
            plugin_completion_config: None,
        }
    }

    /// Close the turn's working folder to its calls once the person takes
    /// it away, where `source` says that it was theirs to give.
    pub(crate) fn with_working_folder_from(
        mut self,
        source: Option<swage_agent::config::ToolRootSource>,
    ) -> Self {
        use swage_agent::config::ToolRootSource;
        self.works_in_given_folder = match source {
            Some(ToolRootSource::AttachedWorkspace | ToolRootSource::WorkerPlacement) => true,
            Some(ToolRootSource::ManagedScratch) | None => false,
        };
        self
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

    pub(crate) fn with_turn_sandbox(mut self, sandbox: Arc<crate::turn::TurnSandbox>) -> Self {
        self.turn_sandbox = Some(sandbox);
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

impl GatewayExecutionStrategy {
    /// The context a call under this strategy runs with in the gateway.
    fn gateway_context(&self, ctx: &dyn ToolContext) -> GatewayToolContext {
        let mut gateway_ctx =
            GatewayToolContext::new(ctx, self.ws_tx.clone(), Arc::clone(&self.storage))
                .with_app_state(self.app_state.clone())
                .with_session_dispatcher(self.session_dispatcher.clone())
                .with_process_placement(self.process_placement.clone())
                .with_call_policy(self.call_policy);
        gateway_ctx.skill_files = self.skill_files.clone();
        gateway_ctx.access = self.access.clone();
        gateway_ctx._admission = self.admission.clone();
        gateway_ctx.call_stop = ctx.call_stop().cloned();
        gateway_ctx.turn_access = self.access.clone();
        gateway_ctx.python_execution = self.python_execution.clone();
        gateway_ctx.plugin_completion_config = self.plugin_completion_config.clone();
        gateway_ctx
    }

    /// The context in which what a call needs is decided, which knows what
    /// the person has allowed the call.
    fn naming_context(&self, ctx: &dyn ToolContext) -> GatewayToolContext {
        let mut naming = self.gateway_context(ctx);
        naming.call_admission = ctx.call_admission().cloned();
        naming
    }

    /// The schedule a call belongs to, where it runs for a schedule.
    async fn schedule_id_for_context(
        &self,
        state: &AppState,
        session_id: uuid::Uuid,
        turn_id: Option<uuid::Uuid>,
    ) -> Option<uuid::Uuid> {
        if let Some(id) = self
            .access
            .as_ref()
            .and_then(|access| access.answer_place(Some(session_id)))
            .and_then(|place| place.schedule_id)
        {
            return Some(id);
        }
        crate::question::turn_question_place(state, session_id, turn_id)
            .await
            .ok()
            .and_then(|place| place.schedule_id)
    }

    /// The resources `call` names in `needs` and, for a file tool on this
    /// host, the places it would find shut.
    async fn collect_needs(
        &self,
        tool: &dyn Tool,
        params: &Value,
        ctx: &dyn ToolContext,
        access: &crate::turn::TurnAccess,
    ) -> Result<Vec<swage_protocol::client::resource::Resource>, ToolError> {
        let mut unnamed = params.clone();
        let mut needs = swage_tool::run_access::take_needs(tool, &mut unnamed)?;
        let here = self.remote_device().is_none();
        if here && crate::tool::workspace::asks_for_its_places(tool.name()) {
            needs.extend(crate::tool::workspace::places_shut_to(
                tool.name(),
                &unnamed,
                access.held().await.as_ref(),
                access.opened_since(ctx.allowed_paths()),
                &self.file_access_context(ctx).await,
            ));
        }
        Ok(needs)
    }

    /// Check that everything `call` names alongside `tool` can be settled and
    /// had, refusing impossible or malformed `needs` before the person is
    /// asked to approve a call that cannot run.
    async fn check_needs_before_review(
        &self,
        tool: &dyn Tool,
        params: &Value,
        ctx: &dyn ToolContext,
        access: &crate::turn::TurnAccess,
    ) -> Result<(), ToolError> {
        let needs = self.collect_needs(tool, params, ctx, access).await?;
        let naming = self.naming_context(ctx);
        let call = crate::turn::NamingCall {
            tool,
            arguments: params,
            ctx: &naming,
            here: self.remote_device().is_none(),
        };
        access.check_for_review(&needs, call).await
    }

    /// Validate everything `call` names alongside `tool` and have the question
    /// whether the call may have `tool` say what else the call would ask for.
    /// Malformed or impossible `needs` are refused here so the person is never
    /// asked to approve a call that cannot run.
    async fn tell_what_else_it_needs(
        &self,
        tool: &dyn Tool,
        params: &Value,
        ctx: &dyn ToolContext,
        access: &crate::turn::TurnAccess,
    ) -> Result<(), ToolError> {
        let needs = self.collect_needs(tool, params, ctx, access).await?;
        let naming = self.naming_context(ctx);
        let call = crate::turn::NamingCall {
            tool,
            arguments: params,
            ctx: &naming,
            here: self.remote_device().is_none(),
        };
        if let Some(waiting) = access.waiting_among(&needs, call).await {
            if let Some(admission) = ctx.call_admission() {
                admission.tell(waiting);
            }
            return Ok(());
        }
        access.check_for_review(&needs, call).await
    }
}

#[async_trait]
impl ToolExecutionStrategy for GatewayExecutionStrategy {
    fn model_answered(&self, content: &str) {
        self.skill_files.model_answered(content);
    }

    fn conversation_compacted(&self, messages: &[swage_core::ChatMessage]) {
        self.skill_files.conversation_compacted(messages);
    }

    /// A call that would hand a secret to a site is asked about as that,
    /// and one the secret's scope does not cover is refused with nobody
    /// asked. So is one that would attach a folder by a path leading to
    /// another, since the question names the path the call gives, and one
    /// that would act in the person's place on the agent's own work, which no
    /// answer allows. A call naming something it cannot have alongside the
    /// tool is refused here before the person is asked to approve a call that
    /// cannot run. One that would change the tools of a task or an agent is
    /// asked about as a change of limits, with the tools it would leave them,
    /// so that the tool need not ask again as it runs. A sandboxed call of a
    /// skill is asked about as the skill.
    async fn review_subject(
        &self,
        tool: &dyn Tool,
        params: &Value,
        ctx: &dyn ToolContext,
    ) -> Result<Option<QuestionSubject>, ToolError> {
        if let Some(secret) = self.secret_use(tool, params, ctx).await? {
            if let Some(access) = &self.access {
                let call = crate::turn::NamingCall {
                    tool,
                    arguments: params,
                    ctx,
                    here: self.remote_device().is_none(),
                };
                access.refuse_sign_in(&secret.record, call).await?;
            }
            return Ok(Some(secret.subject()));
        }
        if let Some(message) =
            crate::tool::resource::refusal_of_a_linked_folder(tool.name(), params)
        {
            return Err(ToolError::InvalidParameters {
                name: tool.name().to_owned(),
                message,
            });
        }
        if let Some(state) = &self.app_state {
            if matches!(tool.name(), "workflow_control" | "workflow_inspect") {
                crate::tool::workflows::check_before_review(state, tool.name(), params, ctx)
                    .await?;
            } else {
                crate::tool::resource::refuse_own_work(state, tool.name(), params, ctx).await?;
            }
            let changed =
                tools_question::changed_by(state, ctx.session_id(), tool.name(), params).await?;
            if let Some(admission) = ctx.call_admission() {
                // A topic name can refer to a different row by the time
                // the answer arrives. Keep its identity with the question.
                let change = if tool.name() == crate::tool::agent_definition::NAME
                    && matches!(
                        params["action"].as_str(),
                        Some("set_default" | "clear_default")
                    )
                    && let Some(name) = params["topic"].as_str()
                {
                    let topic = crate::tool::agent_definition::named_topic(state, name).await?;
                    Some(serde_json::json!({"topic_id":topic.id}))
                } else {
                    changed.as_ref().map(DefinedTools::as_change)
                };
                admission.bind_change(change);
            }
            if changed.is_some() {
                return Ok(Some(QuestionSubject::for_resource(
                    &swage_protocol::client::resource::Resource::the_limits(),
                )));
            }
        }
        if let Some(access) = &self.access {
            self.check_needs_before_review(tool, params, ctx, access)
                .await?;
        }
        let Some(state) = self
            .app_state
            .as_ref()
            .filter(|_| self.call_policy.is_some_and(|policy| policy.sandboxed))
        else {
            return Ok(None);
        };
        Ok(self
            .skill_files
            .review_subject(state, ctx.session_id(), tool.name(), params)
            .await)
    }

    async fn inspect_version(
        &self,
        review: &dyn VersionReview,
        params: &Value,
        ctx: &dyn ToolContext,
    ) -> Result<Option<ReviewedVersion>, ToolError> {
        if ctx.as_any().is::<GatewayToolContext>() {
            return review.inspect(params, ctx).await;
        }
        review
            .inspect(params, &self.file_access_context(ctx).await)
            .await
    }

    async fn approval_note(
        &self,
        tool: &dyn Tool,
        params: &Value,
        ctx: &dyn ToolContext,
    ) -> Option<String> {
        if let Ok(Some(secret)) = self.secret_use(tool, params, ctx).await {
            return Some(secret.note());
        }
        // A context the gateway already built — a nested call's — carries
        // what the note reads as it is.
        if ctx.as_any().is::<GatewayToolContext>() {
            return tool.approval_note(params, ctx).await;
        }
        // The note reads the places the call would run with, folders
        // attached during the turn included, as `execute` does.
        let gateway_ctx = self.file_access_context(ctx).await;
        tool.approval_note(params, &gateway_ctx).await
    }

    /// What the call names that it needs, and for a file tool the places it
    /// would find shut as it runs.
    async fn also_opens(
        &self,
        tool: &dyn Tool,
        params: &Value,
        ctx: &dyn ToolContext,
    ) -> Vec<AlsoOpens> {
        let Some(access) = &self.access else {
            return Vec::new();
        };
        let Ok(needs) = self.collect_needs(tool, params, ctx, access).await else {
            return Vec::new();
        };
        let call = crate::turn::NamingCall {
            tool,
            arguments: params,
            ctx: &self.naming_context(ctx),
            here: self.remote_device().is_none(),
        };
        // What the call is refused is said as it runs.
        access.waiting_among(&needs, call).await.unwrap_or_default()
    }

    async fn answers_in_force(&self) -> Option<Vec<QuestionSubject>> {
        match &self.access {
            Some(access) => Some(access.answers_in_force().await),
            None => None,
        }
    }

    async fn use_answer(
        &self,
        subject: &QuestionSubject,
        call: Option<(String, Value)>,
        also_opens: &[AlsoOpens],
        expected_change_digest: Option<&str>,
        ctx: &dyn ToolContext,
    ) -> Option<swage_tool::question::TakenYes> {
        let (Some(state), Ok(session_id)) = (&self.app_state, ctx.session_id().parse()) else {
            return None;
        };
        let turn_id = ctx.turn_id();
        let schedule_id = self
            .schedule_id_for_context(state, session_id, turn_id)
            .await;
        crate::question::waiting::use_answer_for_change(
            state,
            session_id,
            turn_id,
            schedule_id,
            subject,
            call,
            also_opens,
            expected_change_digest,
        )
        .await
        .unwrap_or_else(|error| {
            tracing::warn!(%session_id, %error, "cannot read the answers given earlier; the person is asked");
            None
        })
    }

    async fn give_back_answers(&self, answers: Vec<uuid::Uuid>, ctx: &dyn ToolContext) {
        if let Err(error) = self.storage.give_back_answers(answers).await {
            tracing::warn!(session_id = %ctx.session_id(), %error, "an answer taken for a call that did not run could not be given back; the person is asked again");
        }
    }

    async fn question_waits(
        &self,
        subject: &QuestionSubject,
        call: Option<&(String, Value)>,
        expected_change_digest: Option<&str>,
        ctx: &dyn ToolContext,
    ) -> bool {
        let (Some(state), Ok(session_id)) = (&self.app_state, ctx.session_id().parse()) else {
            return false;
        };
        let schedule_id = self
            .schedule_id_for_context(state, session_id, ctx.turn_id())
            .await;
        crate::question::waiting::is_open(
            state,
            session_id,
            schedule_id,
            subject,
            call,
            expected_change_digest,
        )
        .await
        .unwrap_or_else(|error| {
            tracing::warn!(%session_id, %error, "cannot read the questions the person has; they are asked again");
            false
        })
    }

    async fn question_in_words(
        &self,
        subject: &QuestionSubject,
        call: Option<&(String, Value)>,
        asked: String,
        context: &mut Option<Value>,
        ctx: &dyn ToolContext,
    ) -> String {
        let (Some(state), Ok(session_id)) = (&self.app_state, ctx.session_id().parse()) else {
            return asked;
        };
        let schedule_id = self
            .schedule_id_for_context(state, session_id, ctx.turn_id())
            .await;
        // Read the schedule once and bind both the prompt wording and the
        // context's `schedule_work` digest from that exact reading so a
        // concurrent edit between formatting and storing can never pair an
        // old description with a newer digest.
        let schedule = match schedule_id {
            Some(id) => state.storage.get_schedule(id).await.ok().flatten(),
            None => None,
        };
        if let Some(schedule) = schedule.as_ref() {
            *context = swage_storage::model::with_schedule_work(context.take(), schedule);
        }
        crate::question::wording::in_words_for_schedule(
            state,
            session_id,
            ctx.agent_id(),
            schedule.as_ref(),
            subject,
            call,
            asked,
        )
        .await
    }

    async fn leave_question(
        &self,
        question: swage_tool::question::ToolQuestion,
        ctx: &dyn ToolContext,
    ) -> swage_tool::question::QuestionError {
        let unavailable = swage_tool::question::QuestionError::Unavailable;
        let (Some(state), Ok(session_id)) = (&self.app_state, ctx.session_id().parse()) else {
            return unavailable;
        };
        crate::question::waiting::leave(state, session_id, ctx.agent_id(), ctx.turn_id(), question)
            .await
            .unwrap_or_else(|error| {
                tracing::warn!(%session_id, %error, "cannot leave a question with the person");
                unavailable
            })
    }

    async fn explain_call_error(
        &self,
        view: &ToolDispatcher,
        ctx: &dyn ToolContext,
        error: &mut ToolError,
    ) {
        if let Some(state) = &self.app_state {
            crate::turn::discovery::explain_call_error(view, state, ctx, error).await;
        }
    }

    async fn discovery_access(&self) -> Option<swage_tool::run_access::RunAccess> {
        Some(self.access.as_ref()?.now().await)
    }

    async fn have_tool(
        &self,
        tool: &dyn Tool,
        params: &Value,
        ctx: &dyn ToolContext,
        reviewed: bool,
        refusal: ToolError,
    ) -> Result<PermissionCheckResult, ToolError> {
        let Some(access) = &self.access else {
            return Err(refusal);
        };
        let key = swage_tool::operation::permission_name(tool.name(), params)?;
        if access.tool_standing(key).await != swage_protocol::client::resource::Standing::CannotHave
        {
            if !reviewed {
                self.tell_what_else_it_needs(tool, params, ctx, access)
                    .await?;
            } else {
                self.check_needs_before_review(tool, params, ctx, access)
                    .await?;
            }
        }
        let call = crate::turn::NamingCall {
            tool,
            arguments: params,
            ctx: &self.naming_context(ctx),
            // The turn has a tool, on whichever machine a call of it runs.
            here: true,
        };
        access.review_for_dispatch(reviewed, call).await
    }

    async fn have_granted_tool(
        &self,
        tool: &dyn Tool,
        params: &Value,
        ctx: &dyn ToolContext,
        reviewed: bool,
    ) -> Result<PermissionCheckResult, ToolError> {
        let Some(access) = &self.access else {
            return Ok(PermissionCheckResult::Allowed);
        };
        let key = swage_tool::operation::permission_name(tool.name(), params)?;
        if !access.granted_tool_waits(key).await {
            return Ok(PermissionCheckResult::Allowed);
        }
        if !reviewed {
            self.tell_what_else_it_needs(tool, params, ctx, access)
                .await?;
        }
        let call = crate::turn::NamingCall {
            tool,
            arguments: params,
            ctx: &self.naming_context(ctx),
            here: true,
        };
        access.review_for_dispatch(reviewed, call).await
    }

    fn tools_taken(&self) -> Vec<String> {
        self.access
            .as_ref()
            .map(|access| access.taken_tools())
            .unwrap_or_default()
    }

    /// Have what the call names that it needs, run it, then save among its
    /// tool output a copy of each image its result returns, read with the
    /// call's own file access, so the result names each image by its copy
    /// (`swage_tool::result_images`).
    async fn execute(
        &self,
        tool: &dyn Tool,
        tool_name: &str,
        params: &Value,
        ctx: &dyn ToolContext,
    ) -> Result<Value, ToolError> {
        let mut params = params.clone();
        let arguments = params.clone();
        let needs = swage_tool::run_access::take_needs(tool, &mut params)
            .map_err(ToolError::before_execution)?;
        let naming_ctx = self.naming_context(ctx);
        let call = crate::turn::NamingCall {
            tool,
            arguments: &arguments,
            ctx: &naming_ctx,
            here: self.remote_device().is_none(),
        };
        let mut of_this_call = None;
        if let Some(access) = &self.access {
            access.running_in(ctx);
            of_this_call = Some(access.obtain(&needs, call).await?);
            // A one-call approval never enters the turn's holdings. The
            // reader must still be visible for its own next-page call.
            access.note_tool_named(call.grant()?);
        } else if !needs.is_empty() {
            return Err(ToolError::ExecutionFailed {
                name: tool_name.to_owned(),
                message: "nothing can be named to a call made outside a turn".into(),
            }
            .before_execution());
        }
        // What the call was given is among the places its context reaches.
        let mut gateway_ctx = self.file_access_context(ctx).await;
        gateway_ctx.allowed_change = ctx
            .call_admission()
            .and_then(|admission| admission.allowed_change());
        // This is the same call, including when a nested dispatch resumes.
        // A child starts with a fresh context and an admission of its own.
        gateway_ctx.call_admission = ctx.call_admission().cloned();
        // Leaving the sandbox is for the call that names it. The next one is
        // held again.
        let unconfined = needs
            .iter()
            .any(|named| named.item == ResourceItem::Unconfined);
        if unconfined && let Some(python) = &mut gateway_ctx.python_execution {
            python.boundary = PythonBoundary::Host;
        }
        // A program run on this machine can ask for a login.
        let runs_programs = self.access.as_ref().filter(|_| {
            self.remote_device().is_none()
                && tool.effect(&params) == swage_tool::session_policy::CallEffect::Run
        });
        if let Some(access) = runs_programs {
            gateway_ctx.program_environment = access.login_environment();
            gateway_ctx.call_environment = of_this_call
                .iter()
                .map(|logins| logins.environment())
                .collect();
        }
        let started = chrono::Utc::now();
        let mut result = loop {
            let open = match (&self.access, call.here) {
                (Some(access), true) => {
                    access
                        .check_writes(ctx.allowed_paths(), tool_name, &params, &gateway_ctx)
                        .await
                }
                _ => Ok(()),
            };
            let ran = match open {
                Ok(()) => {
                    self.run_call(tool, tool_name, &params, ctx, &mut gateway_ctx, unconfined)
                        .await
                }
                Err(shut) => Err(shut.before_execution()),
            };
            let refused = match ran {
                Err(ToolError::RequiresLocationApproval { request }) => request,
                settled => break settled?,
            };
            let (Some(access), true) = (&self.access, call.here) else {
                return Err(ToolError::RequiresLocationApproval { request: refused });
            };
            // The tool found the place shut before it did anything, so the
            // call has not run, whatever is decided about it.
            if let Some(stop) = ctx.call_stop() {
                stop.report_execution(swage_tool::call_stop::CutOff::NotStarted.execution());
            }
            if let Some(admission) = ctx.call_admission() {
                admission.withdraw().await;
            }
            match access.reach_place(&refused, call).await? {
                // One that is open and that the tool still cannot use is not
                // Swage's to open.
                Some(place) if gateway_ctx.taken_places.contains(&place) => {
                    return Err(ToolError::ExecutionFailed {
                        name: tool_name.to_owned(),
                        message: format!("{} cannot be used", refused.path),
                    }
                    .before_execution());
                }
                Some(place) => gateway_ctx.taken_places.push(place),
                None => {
                    return Err(ToolError::RequiresLocationApproval { request: refused });
                }
            }
            if let Some(admission) = ctx.call_admission() {
                admission.hand_over(tool_name, &arguments).await?;
            }
        };
        self.storage
            .registered_secret_values()
            .with_current(|values| crate::tool::cut_edges::settle(&mut result, values));
        let logins_call = of_this_call.map(|logins| logins.id());
        if let Some(access) = runs_programs {
            if !unconfined {
                let kept = match &self.turn_sandbox {
                    Some(sandbox) => {
                        crate::tool::sandbox_refusal::explain(
                            &params,
                            &mut result,
                            sandbox,
                            started,
                        )
                        .await
                    }
                    None => Vec::new(),
                };
                if self.call_policy.is_some_and(|policy| policy.sandboxed) {
                    access.explain(call, kept, &mut result).await;
                }
            }
            if let Some(call) = logins_call {
                access.explain_logins(call, tool, &mut result).await;
            }
        }
        crate::tool::result_images::save_result_images(
            &mut result,
            &gateway_ctx,
            self.call_place(),
            crate::tool::result_images::SavedBy::Call,
        )
        .await;
        Ok(result)
    }

    /// Save an image a step after the call added to its result as one the
    /// tool returned is saved, read with the same file access.
    async fn settle_hooked_result(
        &self,
        result: &mut Value,
        ctx: &dyn ToolContext,
        step: Option<uuid::Uuid>,
    ) {
        if result
            .get(swage_tool::result_images::RESULT_IMAGES_FIELD)
            .is_none_or(|images| !images.is_array())
        {
            return;
        }
        let gateway_ctx = self.file_access_context(ctx).await;
        crate::tool::result_images::save_result_images(
            result,
            &gateway_ctx,
            self.call_place(),
            crate::tool::result_images::SavedBy::Hook(step),
        )
        .await;
    }
}

impl GatewayExecutionStrategy {
    /// The context a call runs with in the gateway, the folders its session
    /// has as the call is made and those opened to the turn by a yes or by
    /// naming them among the places it may reach.
    async fn file_access_context(&self, ctx: &dyn ToolContext) -> GatewayToolContext {
        let mut gateway_ctx = self.gateway_context(ctx);
        gateway_ctx.folders = crate::turn::session_folders(
            &self.storage,
            self.app_state.as_ref(),
            ctx.session_id(),
            self.works_in_given_folder.then(|| ctx.working_directory()),
        )
        .await;
        if let Some(access) = &self.access {
            gateway_ctx.taken_places = access
                .settle_places(
                    &mut gateway_ctx.base.allowed_paths,
                    &mut gateway_ctx.folders.roots,
                )
                .await;
        }
        // A process started for the call runs where a command would now.
        if let Some(sandbox) = &self.turn_sandbox {
            gateway_ctx.process_placement = match sandbox.process_placement().await {
                Ok(placement) => Some(Arc::new(placement)),
                Err(error) => {
                    tracing::warn!(%error, "no process can be started for this call");
                    None
                }
            };
        }
        gateway_ctx
    }

    /// Where a call this strategy runs takes place.
    fn call_place(&self) -> crate::tool::result_images::CallPlace {
        if self.remote_device().is_some() {
            crate::tool::result_images::CallPlace::RemoteDevice
        } else {
            crate::tool::result_images::CallPlace::Gateway
        }
    }

    /// The paired device this strategy sends its calls to, where that is
    /// not the gateway's own machine.
    fn remote_device(&self) -> Option<&RegisteredDevice> {
        self.device
            .as_ref()
            .filter(|host| host.kind != crate::device::DeviceKind::Local)
    }

    /// Run the call under `gateway_ctx`, the context it runs with in the
    /// gateway, with the folders its session has now; on the host where it is
    /// `unconfined`.
    async fn run_call(
        &self,
        tool: &dyn Tool,
        tool_name: &str,
        params: &Value,
        ctx: &dyn ToolContext,
        gateway_ctx: &mut GatewayToolContext,
        unconfined: bool,
    ) -> Result<Value, ToolError> {
        let mut resolved_params = params.clone();
        let review = ctx
            .call_admission()
            .and_then(|admission| admission.review());
        // Only a gateway tool receives this call's admission. Neither a
        // device nor a sandbox can check it over the execution protocol.
        if matches!(review, Some(QuestionSubject::ToolVersion { .. }))
            && (self.remote_device().is_some() || !tool.requires_device_execution())
        {
            return Err(ToolError::Refused {
                name: tool_name.to_owned(),
                reason: None,
            });
        }
        let secret = self.secret_use(tool, params, ctx).await?;
        if matches!(review, Some(QuestionSubject::Secret { .. }))
            && review != secret.as_ref().map(SecretUse::subject)
        {
            return Err(ToolError::ExecutionFailed {
                name: tool_name.into(),
                message: "the page is no longer on the site this secret was allowed on, so the secret was not used. Look at the page again before retrying".into(),
            }
            .before_execution());
        }
        if let Some(secret) = secret {
            let call = crate::turn::NamingCall {
                tool,
                arguments: params,
                ctx,
                here: self.remote_device().is_none(),
            };
            let entry = secret.subject();
            let allowed = match &self.access {
                Some(access) => {
                    access
                        .sign_in_with(&secret.record, &entry, secret.question(), call)
                        .await?
                }
                None => None,
            };
            still_wanted(ctx).await?;
            let resolved = self
                .secret_manager
                .resolve_for_site(
                    &secret.record.reference,
                    ctx.session_id().parse().ok(),
                    &secret.destination.site,
                )
                .await
                .map_err(secret_refusal)?;
            let value = resolved.value;
            if let Some(access) = &self.access {
                access
                    .finish_sign_in(&resolved.record, &entry, allowed, call)
                    .await?;
                access.keep_masked(&resolved.record, &value);
            }
            self.secret_manager
                .record_given(
                    &resolved.record,
                    ctx.session_id().parse().ok(),
                    crate::secret::Given::Value,
                    serde_json::json!({
                        "site": secret.destination.site,
                        "observed_at": resolved.observed_at,
                    }),
                )
                .await
                .map_err(secret_refusal)?;
            resolved_params[secret.key.as_str()] = Value::String(value.clone());
            gateway_ctx.resolved_secret = Some(SecretForSite {
                value,
                site: secret.destination.site,
            });
        }
        if let Some(review @ QuestionSubject::Skill { .. }) = &review {
            let state = self.app_state.as_ref().ok_or_else(|| {
                ToolError::ExecutionFailed {
                    name: tool_name.into(),
                    message: "The reviewed skill is unavailable.".into(),
                }
                .before_execution()
            })?;
            self.skill_files
                .prepare_execution(
                    state,
                    ctx.session_id(),
                    tool_name,
                    &mut resolved_params,
                    review,
                )
                .await?;
        }
        let gateway_ctx = &*gateway_ctx;

        if let Some(device) = self.remote_device() {
            crate::tool::workspace::require_native_file_write_access(
                tool_name,
                &resolved_params,
                gateway_ctx,
                true,
            )
            .await?;
            let state = self
                .app_state
                .as_ref()
                .ok_or_else(|| ToolError::ExecutionFailed {
                    name: tool_name.to_string(),
                    message: "device execution needs the live gateway state".to_string(),
                })?;
            // A place the person allowed in answer to a question stays open
            // there too.
            if gateway_ctx.folders.working_folder_withdrawn
                && !ctx
                    .allowed_paths()
                    .iter()
                    .any(|allowed| ctx.working_directory().starts_with(allowed))
            {
                return Err(ToolError::ExecutionFailed {
                    name: tool_name.to_string(),
                    message: format!(
                        "{} is no longer open to this session, so nothing was run in it",
                        ctx.working_directory().display()
                    ),
                }
                .before_execution());
            }
            // The device cannot mount a worker's folder read-only for a
            // command. Native file calls can be checked individually above.
            if gateway_ctx.folders.read_only_placement.is_some()
                && self
                    .call_policy
                    .is_some_and(|policy| policy.session.requests_sandbox())
                && tool.effect(&resolved_params) == swage_tool::session_policy::CallEffect::Run
            {
                return Err(ToolError::ExecutionFailed {
                    name: tool_name.to_string(),
                    message: format!(
                        "This worker may only read {}. The paired machine cannot enforce that for commands, so nothing was run.",
                        ctx.working_directory().display()
                    ),
                }
                .before_execution());
            }
            still_wanted(ctx).await?;
            ctx.mark_execution_started();
            // Gateway runtime storage is not a path on the paired machine.
            let mut device_ctx = serialise_tool_context(ctx);
            device_ctx.tool_output_directory = None;
            if tool_name == "file_edit" {
                device_ctx.file_reader =
                    crate::tool::file_edit::reader(gateway_ctx, &resolved_params)
                        .map(str::to_owned);
            }
            device_ctx.allowed_paths.extend(
                crate::turn::paths_within_device_workspaces(
                    &gateway_ctx.folders.roots,
                    &device.workspace_roots,
                )
                .filter(|path| !ctx.allowed_paths().contains(path))
                .cloned(),
            );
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
            .is_some_and(GatewayToolContext::called_by_program)
        {
            crate::tool::workspace::require_native_file_write_access(
                tool_name,
                &resolved_params,
                gateway_ctx,
                false,
            )
            .await
            .map_err(ToolError::before_execution)?;
        }

        still_wanted(ctx).await?;
        // Secret-aware tools stay on the host so raw values never enter
        // sandbox IPC. Only a handover to another worker starts at dispatch.
        if !tool.requires_device_execution()
            && tool.device_secret_keys().is_empty()
            && !unconfined
            && let Some(strategy) = &self.inner
        {
            ctx.mark_execution_started();
            return strategy
                .execute(tool, tool_name, &resolved_params, gateway_ctx)
                .await;
        }
        swage_tool::dispatch::execute_direct(tool, resolved_params, gateway_ctx).await
    }
}

/// Whether the call may still start, asked after what making it ready waits
/// on: a sign-in the person allows, a place it names, a folder's access.
async fn still_wanted(ctx: &dyn ToolContext) -> Result<(), ToolError> {
    match ctx.call_admission() {
        Some(admission) => admission.still_wanted().await,
        None => Ok(()),
    }
}

/// A secret a call names by reference, where its scope covers the site the
/// call would hand it to.
struct SecretUse {
    /// The parameter holding the reference.
    key: String,
    record: SecretRecord,
    destination: SecretDestination,
}

impl SecretUse {
    /// The question a review of the call asks.
    fn subject(&self) -> QuestionSubject {
        QuestionSubject::Secret {
            secret_id: self.record.id,
            name: self.record.name.clone(),
            site: self.destination.site.clone(),
        }
    }

    /// That question by itself, where nothing else reviews the call.
    fn question(&self) -> String {
        format!(
            "Enter the secret “{}” on {}?\n\n{}",
            self.record.name,
            self.destination.site,
            self.note()
        )
    }

    /// What the person reads beneath that question.
    fn note(&self) -> String {
        format!(
            "This enters the secret “{}” in the page at {}. The site {} then has its value.",
            self.record.name, self.destination.address, self.destination.site
        )
    }
}

fn secret_refusal(error: swage_core::GatewayError) -> ToolError {
    ToolError::ExecutionFailed {
        name: "secret_resolution".into(),
        message: error.to_string(),
    }
    .before_execution()
}

impl GatewayExecutionStrategy {
    /// The secret a call of `tool` with `params` names by reference and the
    /// site it goes to, without reading the secret's value; `None` where the
    /// call names none. An error refuses the call: the secret may not go
    /// there, or the tool cannot say where it would.
    async fn secret_use(
        &self,
        tool: &dyn Tool,
        params: &Value,
        ctx: &dyn ToolContext,
    ) -> Result<Option<SecretUse>, ToolError> {
        let mut named = tool.device_secret_keys().iter().filter_map(|key| {
            let reference = params.get(*key)?.as_str()?;
            reference
                .starts_with("secret://")
                .then_some((*key, reference))
        });
        let Some((key, reference)) = named.next() else {
            return Ok(None);
        };
        // A person is asked about one secret, so a call hands over one.
        if named.next().is_some() {
            return Err(ToolError::ExecutionFailed {
                name: tool.name().into(),
                message: "one call uses one secret; use each in a call of its own".into(),
            }
            .before_execution());
        }
        let destination = tool.secret_destination(params, ctx).await?;
        let record = self
            .secret_manager
            .secret_for_site(reference, ctx.session_id().parse().ok(), &destination.site)
            .await
            .map_err(secret_refusal)?;
        Ok(Some(SecretUse {
            key: key.to_string(),
            record,
            destination,
        }))
    }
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

    /// The host's context for a call keeps the call's record, so a
    /// reference the tool gives to its own result names that call.
    #[test]
    fn a_host_context_keeps_the_record_of_its_call() {
        let record_id = uuid::Uuid::new_v4();
        let raised = swage_tool::context::SerializableToolContext {
            tool_call_record_id: Some(record_id),
            call_id: Some("fetch-1".into()),
            turn_id: Some(uuid::Uuid::new_v4()),
            ..swage_tool::context::serialise_tool_context(&MockToolContext::new("agent", "s"))
        };
        let (ws_tx, _ws_rx) = mpsc::unbounded_channel();
        let host = GatewayToolContext::new(
            &raised,
            ws_tx,
            Arc::new(SqliteStorage::in_memory().unwrap()),
        );
        assert_eq!(host.tool_call_record_id(), Some(record_id));
        assert_eq!(
            swage_tool::context::serialise_tool_context(&host).tool_call_record_id,
            Some(record_id)
        );
    }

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

        async fn execute_tool_in_call(
            &self,
            tool_name: &str,
            params: Value,
            _stop: Option<&swage_tool::call_stop::CallStop>,
            _environment: &[(String, String)],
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

    /// A tool that takes secrets, on the page `at` gives; it names no
    /// destination where that is `None`.
    #[derive(Default)]
    struct SecretAwareTool {
        at: std::sync::Mutex<Option<&'static str>>,
        ran: std::sync::atomic::AtomicBool,
    }

    impl SecretAwareTool {
        fn on(address: &'static str) -> Self {
            let tool = Self::default();
            tool.go_to(address);
            tool
        }

        fn go_to(&self, address: &'static str) {
            *self.at.lock().unwrap() = Some(address);
        }

        fn ran(&self) -> bool {
            self.ran.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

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
                    "secret": { "type": "string" },
                    "other": { "type": "string" }
                },
                "required": ["secret"]
            })
        }

        fn device_secret_keys(&self) -> &[&str] {
            &["secret", "other"]
        }

        async fn secret_destination(
            &self,
            _params: &Value,
            _ctx: &dyn ToolContext,
        ) -> Result<SecretDestination, ToolError> {
            let address = self.at.lock().unwrap().ok_or(ToolError::ExecutionFailed {
                name: "secret_aware".into(),
                message: "no page is open".into(),
            })?;
            let url = url::Url::parse(address).unwrap();
            Ok(SecretDestination {
                site: url.origin().ascii_serialization(),
                address: address.into(),
            })
        }

        async fn execute(&self, params: Value, _ctx: &dyn ToolContext) -> Result<Value, ToolError> {
            self.ran.store(true, std::sync::atomic::Ordering::SeqCst);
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

    /// A folder taken away is closed to the calls sent to a paired machine
    /// as well: nothing more is run in it there, unless the person also
    /// allowed the place in answer to a question.
    #[tokio::test(flavor = "multi_thread")]
    async fn nothing_is_sent_to_a_device_to_run_in_a_folder_taken_away() {
        let (state, session_id) = crate::test_support::make_state_with_session(vec![]).await;
        let topic_id = state
            .storage
            .get_session(session_id)
            .await
            .unwrap()
            .unwrap()
            .topic_id;
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path().canonicalize().unwrap();
        let attachment = state
            .storage
            .create_workspace_attachment(swage_storage::NewWorkspaceAttachment {
                topic_id,
                label: "attached".into(),
                path: root.to_string_lossy().into_owned(),
                permissions: vec!["read".into()],
                is_trusted: true,
            })
            .await
            .unwrap();
        let (ws_tx, _ws_rx) = mpsc::unbounded_channel();
        let executor = GatewayExecutionStrategy::new(
            None,
            ws_tx,
            Some(RegisteredDevice {
                device_id: "laptop".into(),
                label: None,
                kind: crate::device::DeviceKind::AttachedDevice,
                shared_token_secret_ref: None,
                workspace_root: root.clone(),
                workspace_roots: vec![root.clone()],
                capabilities: vec!["observing".into()],
                registered_at: chrono::Utc::now(),
            }),
            Arc::clone(&state.secret_manager),
            Arc::clone(&state.storage),
            Some(state.clone()),
        )
        .with_working_folder_from(Some(swage_agent::config::ToolRootSource::AttachedWorkspace));
        let mut ctx = MockToolContext::new("agent", session_id.to_string());
        ctx.working_directory = root;
        let tool = ObservingTool::new(json!({}));
        let run = async |ctx: &MockToolContext| {
            executor.execute(&tool, "observing", &json!({}), ctx).await
        };
        let received = crate::device::tests::operations_received(&state, "laptop", async {
            run(&ctx).await.unwrap();
            state
                .storage
                .set_workspace_trust(attachment.id, false)
                .await
                .unwrap();
            let refused = run(&ctx).await.unwrap_err();
            assert_eq!(
                refused.execution(),
                swage_protocol::client::conversation::ToolExecution::refused()
            );
            ctx.allowed_paths = vec![ctx.working_directory.clone()];
            run(&ctx).await.unwrap();
        })
        .await;
        assert_eq!(received.len(), 2);
    }

    /// A tool that returns no more images than the model is sent has to know
    /// how many that is on a paired machine as well.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_paired_machine_is_told_how_many_images_the_model_is_sent() {
        let (state, session_id) = crate::test_support::make_state_with_session(vec![]).await;
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path().canonicalize().unwrap();
        let (ws_tx, _ws_rx) = mpsc::unbounded_channel();
        let executor = GatewayExecutionStrategy::new(
            None,
            ws_tx,
            Some(RegisteredDevice {
                device_id: "laptop".into(),
                label: None,
                kind: crate::device::DeviceKind::AttachedDevice,
                shared_token_secret_ref: None,
                workspace_root: root.clone(),
                workspace_roots: vec![root.clone()],
                capabilities: vec!["observing".into()],
                registered_at: chrono::Utc::now(),
            }),
            Arc::clone(&state.secret_manager),
            Arc::clone(&state.storage),
            Some(state.clone()),
        );
        let mut ctx =
            swage_agent::context::AgentToolContext::new("agent", session_id.to_string(), root);
        ctx.result_images_carried = Some(2);
        let received = crate::device::tests::operations_received(&state, "laptop", async {
            executor
                .execute(
                    &ObservingTool::new(json!({})),
                    "observing",
                    &json!({}),
                    &ctx,
                )
                .await
                .unwrap();
        })
        .await;
        assert_eq!(received[0].1.result_images_carried(), Some(2));
    }

    /// A tool that names an image file has it read once, as the call's own
    /// file access reaches it, folders attached during the turn included,
    /// and copied among its tool output; the result names the copy, which
    /// keeps what the tool returned when the file it came from changes. A
    /// file the call cannot reach is not read, and the entry says why.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_named_image_is_copied_as_the_call_reaches_it() {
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
        let elsewhere = tempfile::tempdir().unwrap();
        let folder = attached.path().canonicalize().unwrap();
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x02\0\0\0\x03".to_vec();
        png.extend([0; 8]);
        std::fs::write(folder.join("shot.png"), &png).unwrap();
        std::fs::write(elsewhere.path().join("shot.png"), &png).unwrap();
        storage
            .create_workspace_attachment(swage_storage::NewWorkspaceAttachment {
                topic_id: topic.id,
                label: "attached".into(),
                path: folder.to_string_lossy().into_owned(),
                permissions: vec!["read".into()],
                is_trusted: true,
            })
            .await
            .unwrap();
        let mut ctx = MockToolContext::new("agent", session.id.to_string());
        ctx.working_directory = scratch.path().to_path_buf();
        ctx.call_id = Some("call-1".into());
        let tool = ObservingTool::new(json!({"images": [
            {"path": folder.join("shot.png")},
            {"path": elsewhere.path().join("shot.png")},
        ]}));

        let result = executor
            .execute(&tool, "observing", &json!({}), &ctx)
            .await
            .unwrap();

        let copy = result["images"][0]["path"].as_str().expect("copied");
        assert!(
            copy.starts_with(
                &scratch
                    .path()
                    .join(".swage/tool-output")
                    .to_string_lossy()
                    .into_owned()
            ) && copy.ends_with("/call-1/image-0.png"),
            "{copy}"
        );
        assert_eq!(result["images"][0]["media_type"], "image/png");
        assert_eq!(
            (
                &result["images"][0]["width"],
                &result["images"][0]["height"]
            ),
            (&json!(2), &json!(3))
        );
        std::fs::write(folder.join("shot.png"), b"changed").unwrap();
        assert_eq!(std::fs::read(copy).unwrap(), png);
        assert!(
            result["images"][1]["not_attached"]
                .as_str()
                .is_some_and(|reason| reason.contains("outside")),
            "{}",
            result["images"][1]
        );
    }

    /// A step after the call that adds images to its result.
    struct AddingImagesHook(Value);

    #[async_trait]
    impl swage_tool::dispatch::ToolCallHook for AddingImagesHook {
        async fn before_dispatch(
            &self,
            _tool_name: &str,
            params: Value,
            _ctx: &dyn ToolContext,
        ) -> swage_tool::dispatch::CallHookDecision {
            swage_tool::dispatch::CallHookDecision::Continue(params)
        }

        async fn after_dispatch(
            &self,
            _tool_name: &str,
            mut output: swage_tool::output::ToolOutput,
            _ctx: &dyn ToolContext,
            _strategy: Option<&dyn ToolExecutionStrategy>,
        ) -> swage_tool::output::ToolOutput {
            let images = output.result["images"].as_array_mut().unwrap();
            images.extend(self.0.as_array().unwrap().iter().cloned());
            output
        }
    }

    /// An image a step after the call adds to its result, inline or by a
    /// file the call can read, is saved among the call's tool output and
    /// named by its copy, as one the tool returned is; the tool's own image
    /// keeps the copy it was given, and a file the call cannot reach is not
    /// read.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_image_a_step_adds_is_saved_as_one_the_tool_returned() {
        use base64::Engine as _;
        let (ws_tx, _ws_rx) = mpsc::unbounded_channel();
        let sqlite = Arc::new(SqliteStorage::in_memory().unwrap());
        let storage: Arc<dyn swage_storage::store::Storage> = sqlite.clone();
        let secret_manager = Arc::new(crate::secret::SecretManager::new(Arc::clone(&storage)));
        let strategy = Arc::new(GatewayExecutionStrategy::new(
            None,
            ws_tx,
            None,
            secret_manager,
            Arc::clone(&storage),
            None,
        ));
        let scratch = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x02\0\0\0\x03".to_vec();
        png.extend([0; 8]);
        std::fs::write(scratch.path().join("drawn.png"), &png).unwrap();
        std::fs::write(elsewhere.path().join("drawn.png"), &png).unwrap();
        let data = base64::engine::general_purpose::STANDARD.encode(&png);
        let tool = Arc::new(ObservingTool::new(json!({"images": [{"data": data}]})));
        let dispatcher = ToolDispatcher::allow_all(vec![tool as Arc<dyn Tool>])
            .with_execution_strategy(strategy)
            .with_call_hook(Arc::new(AddingImagesHook(json!([
                {"data": data},
                {"path": "drawn.png"},
                {"path": elsewhere.path().join("drawn.png")},
            ]))));
        let mut ctx = MockToolContext::new("agent", uuid::Uuid::new_v4().to_string());
        ctx.working_directory = scratch.path().to_path_buf();
        ctx.call_id = Some("call-1".into());

        let output = dispatcher
            .dispatch("observing", json!({}), &ctx, "agent")
            .await
            .unwrap();

        let images = output.result["images"].as_array().unwrap();
        let output_dir = scratch.path().join(".swage/tool-output/adhoc/call-1");
        for (index, name) in [
            (0, "image-0.png"),
            (1, "step-image-1.png"),
            (2, "step-image-2.png"),
        ] {
            let copy = output_dir.join(name);
            assert_eq!(
                images[index]["path"],
                copy.to_string_lossy().as_ref(),
                "{index}"
            );
            assert_eq!(images[index]["media_type"], "image/png");
            assert!(images[index].get("data").is_none());
            assert_eq!(std::fs::read(&copy).unwrap(), png);
        }
        assert!(
            images[3]["not_attached"]
                .as_str()
                .is_some_and(|reason| reason.contains("outside")),
            "{}",
            images[3]
        );
        let mut result = output.result.clone();
        assert_eq!(
            swage_tool::result_images::settled_result_images(&mut result).len(),
            3,
            "every saved image is one a later request reads"
        );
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
                material_kind: "password".into(),
                owner_kind: "operator".into(),
                backend_kind: "managed".into(),
                scope_kind: "global".into(),
                scope_id: None,
                metadata: None,
                value: Some("host-only-secret".into()),
                external_reference: None,
                details: Default::default(),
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
                &SecretAwareTool::on("https://example.org/login"),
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

    /// A call's context with an admission of its own, as the agent loop
    /// raises one.
    struct RaisedCall {
        call: MockToolContext,
        admission: swage_tool::admission::Admission,
    }

    impl RaisedCall {
        fn new() -> Self {
            Self {
                call: ctx(),
                admission: Default::default(),
            }
        }
    }

    impl ToolContext for RaisedCall {
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }

        fn agent_id(&self) -> &str {
            self.call.agent_id()
        }

        fn session_id(&self) -> &str {
            self.call.session_id()
        }

        fn working_directory(&self) -> &std::path::Path {
            self.call.working_directory()
        }

        fn allowed_paths(&self) -> &[std::path::PathBuf] {
            self.call.allowed_paths()
        }

        fn user_info(&self) -> Option<&swage_tool::context::UserInfo> {
            self.call.user_info()
        }

        fn call_admission(&self) -> Option<&swage_tool::admission::Admission> {
            Some(&self.admission)
        }
    }

    /// A dispatcher that asks a person about each call of the
    /// secret-taking `tool`, and the secrets it resolves from.
    fn asking_dispatcher(
        tool: Arc<SecretAwareTool>,
    ) -> (ToolDispatcher, Arc<crate::secret::SecretManager>) {
        let (ws_tx, _ws_rx) = mpsc::unbounded_channel();
        let storage: Arc<dyn swage_storage::store::Storage> =
            Arc::new(SqliteStorage::in_memory().unwrap());
        let secrets = Arc::new(crate::secret::SecretManager::new(Arc::clone(&storage)));
        let strategy =
            GatewayExecutionStrategy::new(None, ws_tx, None, Arc::clone(&secrets), storage, None);
        let open = ToolDispatcher::allow_all([tool as Arc<dyn Tool>]);
        let mut permissions = open.permissions().clone();
        permissions.require_approval = vec![swage_tool::permission::RequireApprovalEntry {
            tool_name: "secret_aware".into(),
            timeout_secs: None,
            timeout_policy: None,
        }];
        let dispatcher = ToolDispatcher::new(
            Arc::clone(open.registry()),
            permissions,
            Arc::new(swage_tool::rate_limit::RateLimiter::new()),
            Default::default(),
            Arc::new(swage_safety::LeakDetector::default()),
            false,
        )
        .with_execution_strategy(Arc::new(strategy));
        (dispatcher, secrets)
    }

    async fn stored(
        secrets: &crate::secret::SecretManager,
        name: &str,
        material_kind: &str,
        owner_kind: &str,
    ) -> swage_protocol::hosting::SecretResponse {
        secrets
            .create_secret(crate::secret::CreateSecretRequest {
                name: name.into(),
                material_kind: material_kind.into(),
                owner_kind: owner_kind.into(),
                backend_kind: "managed".into(),
                scope_kind: "global".into(),
                scope_id: None,
                metadata: None,
                value: Some(format!("the value of {name}")),
                external_reference: None,
                details: Default::default(),
            })
            .await
            .unwrap()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_providers_key_is_refused_to_a_page_with_nobody_asked() {
        let _key = crate::secret::tests::with_secret_env().await;
        let tool = Arc::new(SecretAwareTool::on("https://example.org/login"));
        let (dispatcher, secrets) = asking_dispatcher(Arc::clone(&tool));
        // As Settings keeps a key a person pastes.
        let key = stored(
            &secrets,
            "provider:main:api-key",
            "provider_key",
            "provider",
        )
        .await;
        let arguments = json!({"secret": key.reference});

        let refused = dispatcher
            .dispatch("secret_aware", arguments.clone(), &RaisedCall::new(), "a")
            .await
            .expect_err("the key is not for a website");
        assert!(
            !matches!(refused, ToolError::RequiresApproval { .. })
                && refused.to_string().contains("a model provider's key")
                && refused.to_string().contains("https://example.org"),
            "{refused}"
        );
        // An answer already given lets it through no more than a review does.
        dispatcher
            .dispatch_approved("secret_aware", arguments, &RaisedCall::new(), "a")
            .await
            .expect_err("no approval widens the key's scope");
        assert!(!tool.ran());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_person_is_asked_about_the_secret_and_the_page_and_the_answer_holds_there() {
        let _key = crate::secret::tests::with_secret_env().await;
        let tool = Arc::new(SecretAwareTool::on("https://example.org/login"));
        let (dispatcher, secrets) = asking_dispatcher(Arc::clone(&tool));
        let password = stored(&secrets, "Library card", "password", "operator").await;
        let arguments = json!({"secret": password.reference});
        let call = RaisedCall::new();

        let paused = dispatcher
            .dispatch("secret_aware", arguments.clone(), &call, "a")
            .await
            .expect_err("a person is asked");
        let ToolError::RequiresApproval { call: paused } = paused else {
            panic!("the call waits for an answer: {paused}");
        };
        assert_eq!(
            paused.subject,
            QuestionSubject::Secret {
                secret_id: password.id,
                name: "Library card".into(),
                site: "https://example.org".into(),
            }
        );
        let prompt = dispatcher
            .approval_prompt("secret_aware", None, &arguments, &call)
            .await;
        assert!(
            prompt.contains("“Library card”") && prompt.contains("https://example.org/login"),
            "{prompt}"
        );

        tool.go_to("https://elsewhere.example/login");
        let moved = dispatcher
            .dispatch_approved("secret_aware", arguments.clone(), &call, "a")
            .await
            .expect_err("the page moved to another site while the person was asked");
        assert!(
            moved.to_string().contains("no longer on the site"),
            "{moved}"
        );
        assert!(!tool.ran());

        tool.go_to("https://example.org/login/next");
        let entered = dispatcher
            .dispatch_approved("secret_aware", arguments, &call, "a")
            .await
            .expect("the same site is what was allowed");
        assert!(tool.ran(), "{entered:?}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_call_that_names_no_page_or_two_secrets_uses_none() {
        let _key = crate::secret::tests::with_secret_env().await;
        let tool = Arc::new(SecretAwareTool::default());
        let (dispatcher, secrets) = asking_dispatcher(Arc::clone(&tool));
        let password = stored(&secrets, "Library card", "password", "operator").await;
        let one = json!({"secret": password.reference});
        let two = json!({"secret": password.reference, "other": password.reference});

        let nowhere = dispatcher
            .dispatch_approved("secret_aware", one, &RaisedCall::new(), "a")
            .await
            .expect_err("no page is open");
        assert!(nowhere.to_string().contains("no page is open"), "{nowhere}");
        tool.go_to("https://example.org/login");
        let both = dispatcher
            .dispatch_approved("secret_aware", two, &RaisedCall::new(), "a")
            .await
            .expect_err("one question names one secret");
        assert!(both.to_string().contains("one secret"), "{both}");
        assert!(!tool.ran());
    }
}
