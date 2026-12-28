//! A plugin's tool as the dispatcher sees it, and the host its handler
//! reaches through.
//!
//! `PluginTool` is an ordinary `Tool`: the dispatcher looks it up, checks the
//! session's permissions, validates its parameters and records its call like
//! any built-in's. Its `execute` hands the call to the plugin's isolate — or
//! to the session's brokered process, started on this first call where the
//! turn places it — and supplies the host for that one call: a `callTool`
//! from the plugin runs
//! through the turn's own dispatcher — the same registry, permissions and
//! execution strategy the model's calls meet — as a nested call recorded
//! beneath the plugin's, so an effect a plugin raises is gated exactly as
//! one the model raised.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;
use swage_core::ToolError;
use swage_plugin::{HostCallFailure, InvocationContext, PluginError, PluginHost, ToolDeclaration};
use swage_protocol::plugin::ConversationPosition;
use swage_python::NestedToolHost;
use swage_tool::context::{ToolContext, serialise_tool_context};
use uuid::Uuid;

use super::call_interruption;
use super::completion::{self, CompletionCaller};
use super::invocation::InvocationLifetime;
use crate::tool::Tool;
use crate::tool::nested_tool_runtime::NestedToolRuntime;

pub struct PluginTool {
    plugin: String,
    revision: u32,
    declaration: ToolDeclaration,
    /// Whether the plugin holds the `tools` grant, so a call needs the
    /// turn's dispatcher to answer it.
    calls_tools: bool,
    execution: super::Execution,
    conversation_position: Option<ConversationPosition>,
}

impl PluginTool {
    pub fn new(
        plugin: String,
        revision: u32,
        declaration: ToolDeclaration,
        calls_tools: bool,
        execution: super::Execution,
    ) -> Self {
        Self {
            plugin,
            revision,
            declaration,
            calls_tools,
            execution,
            conversation_position: None,
        }
    }

    pub fn plugin(&self) -> &str {
        &self.plugin
    }
}

/// The offered declaration and the revision admitted for this turn.
pub(super) struct BoundTool {
    declaration: ToolDeclaration,
    binding: super::function::FunctionBinding,
    conversation_position: Option<ConversationPosition>,
}

impl PluginTool {
    pub(super) fn bound(
        self,
        binding: super::function::FunctionBinding,
        conversation_position: Option<ConversationPosition>,
    ) -> BoundTool {
        BoundTool {
            declaration: self.declaration,
            binding,
            conversation_position,
        }
    }
}

#[async_trait]
impl Tool for BoundTool {
    fn name(&self) -> &str {
        &self.declaration.name
    }

    fn description(&self) -> &str {
        &self.declaration.description
    }

    fn parameters(&self) -> Value {
        self.declaration.parameters.clone()
    }

    fn approval_action_argument(&self) -> Option<&str> {
        self.declaration.action_argument.as_deref()
    }

    fn requires_device_execution(&self) -> bool {
        true
    }

    async fn execute(&self, params: Value, ctx: &dyn ToolContext) -> Result<Value, ToolError> {
        let gateway = super::super::tool::require_gateway_context(
            ctx,
            self.name(),
            "a plugin tool runs inside a gateway turn",
        )?;
        let mut tool = gateway
            .app_state()
            .and_then(|state| self.binding.tool(&state.plugins))
            .ok_or_else(|| ToolError::ExecutionFailed {
                name: self.name().to_owned(),
                message: "The offered tool is unavailable. Try again on the next turn.".to_owned(),
            })?;
        tool.conversation_position = self.conversation_position;
        tool.execute(params, ctx).await
    }
}

#[async_trait]
impl Tool for PluginTool {
    fn name(&self) -> &str {
        &self.declaration.name
    }

    fn description(&self) -> &str {
        &self.declaration.description
    }

    fn parameters(&self) -> Value {
        self.declaration.parameters.clone()
    }

    /// The argument the plugin's manifest names as saying what a call does,
    /// so that a plugin's tool is asked about as a built-in of the same
    /// shape is: one action at a time where the manifest declares one, and
    /// as a whole where it declares none.
    fn approval_action_argument(&self) -> Option<&str> {
        self.declaration.action_argument.as_deref()
    }

    /// The isolate lives in the gateway process, so the call never goes to
    /// the sandbox child; what the handler asks of the session runs where
    /// that tool would. A session bound to a remote device sends every tool
    /// to the device before this flag is read — the device model's rule,
    /// which this wrapper does not change.
    fn requires_device_execution(&self) -> bool {
        true
    }

    async fn execute(&self, params: Value, ctx: &dyn ToolContext) -> Result<Value, ToolError> {
        let failed = |message: String| ToolError::ExecutionFailed {
            name: self.name().to_owned(),
            message,
        };
        let gateway_ctx = super::super::tool::require_gateway_context(
            ctx,
            self.name(),
            "a plugin tool runs inside a gateway turn",
        )?;
        let call_id = ctx
            .call_id()
            .ok_or_else(|| failed("a plugin tool call needs a tool call ID".to_owned()))?
            .to_owned();
        let nested = if self.calls_tools {
            let turn_id = ctx
                .turn_id()
                .ok_or_else(|| failed("a plugin tool call needs its turn".to_owned()))?;
            let dispatcher = gateway_ctx.session_dispatcher().ok_or_else(|| {
                failed(
                    "the session's tool dispatcher is not reachable from this call, so the plugin's tool calls cannot be gated"
                        .to_owned(),
                )
            })?;
            Some(
                NestedToolRuntime::new(
                    Arc::clone(dispatcher),
                    gateway_ctx.ws_tx().clone(),
                    Arc::clone(gateway_ctx.storage()),
                    turn_id,
                    call_id.clone(),
                    serialise_tool_context(ctx),
                )
                .with_app_state(gateway_ctx.app_state().cloned())
                .with_questions(ctx.questions())
                .with_call_progress(ctx.call_progress().cloned()),
            )
        } else {
            None
        };
        let state = gateway_ctx.app_state().ok_or_else(|| {
            failed("the installed plugins are not reachable from this call".to_owned())
        })?;
        let lifetime = Arc::new(
            state
                .plugin_invocations
                .begin(&self.plugin, self.revision, ctx.session_id().parse().ok())
                .map_err(|error| failed(error.message))?,
        );
        let _stop_on_drop = lifetime.cancel_on_drop();
        let host = Arc::new(GatewayPluginHost {
            nested,
            state: state.clone(),
            lifetime: Arc::clone(&lifetime),
            progress: ctx.call_progress().cloned(),
            completion_config: gateway_ctx.plugin_completion_config().cloned(),
            caller: CompletionCaller {
                causes: Vec::new(),
                kind: "tool",
                name: self.name().to_owned(),
                turn_id: ctx.turn_id(),
                parent_call_id: Some(call_id.clone()),
            },
        });
        let context = InvocationContext {
            session_id: ctx.session_id().to_owned(),
            agent_id: ctx.agent_id().to_owned(),
            call_id: Some(call_id.clone()),
            working_directory: ctx.working_directory().display().to_string(),
            conversation_position: self.conversation_position,
            reply_request: None,
        };
        let started = chrono::Utc::now();
        let outcome = match &self.execution {
            super::Execution::Isolate(runtime) => {
                runtime
                    .invoke_tool(&self.declaration.name, &params, &context, host)
                    .await
            }
            super::Execution::Process(plugin) => {
                // The process runs where the turn places it; without a
                // placement there is no boundary to run it under.
                let placement = gateway_ctx.process_placement().ok_or_else(|| {
                    failed(
                        "the turn's process placement is not reachable from this call, so the plugin's process cannot be started"
                            .to_owned(),
                    )
                })?;
                let launcher = super::process::GatewayProcessLauncher::new(Arc::clone(placement));
                plugin
                    .invoke_tool(&self.declaration.name, &params, &context, host, &launcher)
                    .await
            }
        };
        let _ = lifetime.finish().await;
        match outcome {
            Ok(value) => Ok(value),
            Err(PluginError::Terminated(termination)) => {
                super::record_termination(
                    gateway_ctx.storage().as_ref(),
                    ctx.session_id().parse::<Uuid>().ok(),
                    &self.plugin,
                    self.name(),
                    termination.reason(),
                    serde_json::json!({ "tool": self.name(), "call_id": call_id }),
                )
                .await;
                Err(failed(call_interruption::terminated(termination)))
            }
            // The handler ran and said it failed. Where the turn's proxy
            // turned it away from a host the call names, the program was
            // told so in words it rarely passes on ("403 Forbidden"), so
            // the failure says what a command's result says of the same
            // refusal (`crate::tool::sandbox_refusal`).
            Err(PluginError::Script(message)) => {
                let refused = match ctx.turn_id() {
                    Some(turn_id) => {
                        crate::egress::hosts_refused_since(
                            gateway_ctx.storage().as_ref(),
                            turn_id,
                            started,
                        )
                        .await
                    }
                    None => Vec::new(),
                };
                match crate::tool::sandbox_refusal::of_hosts_named(&params, &message, refused) {
                    Some(refusals) => Err(failed(format!(
                        "{message}. Swage refused the connection it made: {refusals}"
                    ))
                    .after_execution()),
                    None => Err(failed(message)),
                }
            }
            Err(error) => Err(failed(error.to_string())),
        }
    }
}

/// The most of one progress message that is kept: a line or two against the
/// call, not a second result.
const MAX_PROGRESS_CHARS: usize = 300;

/// The host for one plugin call: the session's tools through the turn's
/// dispatcher, and the gateway's log.
struct GatewayPluginHost {
    nested: Option<NestedToolRuntime>,
    state: crate::state::AppState,
    lifetime: Arc<InvocationLifetime>,
    /// Where the call says what it has done so far, as any tool's call does.
    progress: Option<swage_tool::context::CallProgress>,
    completion_config: Option<Arc<swage_config::ResolvedConfig>>,
    caller: CompletionCaller,
}

#[async_trait]
impl PluginHost for GatewayPluginHost {
    async fn call_tool(&self, name: &str, arguments: Value) -> Result<Value, HostCallFailure> {
        if self.state.plugins.provides_tool(name) {
            return Err(HostCallFailure {
                name: "HostCapabilityError".to_owned(),
                message: format!(
                    "'{name}' is a plugin's tool; a plugin's tools are the model's to call, not another plugin's"
                ),
            });
        }
        let Some(nested) = &self.nested else {
            return Err(HostCallFailure {
                name: "HostCapabilityError".to_owned(),
                message: "this plugin was not granted 'tools'".to_owned(),
            });
        };
        // A host call can run on a task the invocation's end does not
        // abort (a process plugin's), so the call is dropped here once the
        // invocation stops: a Stop then cuts it short, and it settles with
        // what it had done, rather than running on past its turn.
        let stop = self.lifetime.execution_token();
        tokio::select! {
            biased;
            () = stop.cancelled() => Err(super::invocation::interrupted(
                "the plugin call was interrupted",
            )),
            result = nested.dispatch_tool(name, arguments) => {
                result.map_err(|error| HostCallFailure {
                    name: "ToolError".to_owned(),
                    message: error.message,
                })
            }
        }
    }

    async fn complete(&self, request: Value) -> Result<Value, HostCallFailure> {
        let config = self
            .completion_config
            .as_ref()
            .ok_or_else(|| HostCallFailure {
                name: "HostUnavailableError".to_owned(),
                message: "the conversation's model configuration is unavailable".to_owned(),
            })?;
        completion::complete(
            &self.state,
            Arc::clone(config),
            &self.lifetime,
            &self.caller,
            None,
            request,
        )
        .await
    }

    async fn model(
        &self,
    ) -> Result<swage_protocol::plugin::isolate::SessionModel, HostCallFailure> {
        self.completion_config
            .as_deref()
            .and_then(swage_config::ResolvedConfig::session_model)
            .ok_or_else(|| HostCallFailure {
                name: "HostUnavailableError".to_owned(),
                message: "the conversation's model is not a configured catalogue model".to_owned(),
            })
    }

    async fn read_secret(&self, name: &str) -> Result<String, HostCallFailure> {
        super::secrets::read_secret(&self.state.storage, &self.lifetime, name).await
    }

    fn progress(&self, message: &str) -> Result<(), HostCallFailure> {
        let Some(progress) = &self.progress else {
            return Ok(());
        };
        // Masked and scanned whole, before it is cut: whatever reads the
        // report masks it again, and could not know the front of a secret
        // the cut had split. The scan needs no session tools, so a plugin
        // that may call none is scanned alike.
        let mut message = message.trim().to_owned();
        self.state
            .storage
            .registered_secret_values()
            .mask(&mut message);
        message = crate::tool::redact_credential_patterns(&message);
        if !message.is_empty() {
            progress.report(message.chars().take(MAX_PROGRESS_CHARS).collect::<String>());
        }
        Ok(())
    }

    fn log(&self, message: &str) {
        tracing::info!(plugin = %self.lifetime.plugin, "{message}");
    }

    fn invocation_stop(&self) -> Option<tokio_util::sync::CancellationToken> {
        Some(self.lifetime.execution_token())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::AppState;
    use crate::tool::ToolDispatcher;
    use crate::tool_executor::GatewayExecutionStrategy;
    use swage_plugin::PluginManifest;
    use swage_safety::LeakDetector;
    use swage_storage::SqliteStorage;
    use swage_storage::model::{NewThread, NewTurn, TurnState};
    use swage_storage::store::{SessionStore, Storage, ThreadStore, TopicStore, TurnStore};
    use swage_tool::context::MockToolContext;
    use swage_tool::dispatch::ToolExecutionStrategy;
    use swage_tool::permission::PermissionConfig;
    use swage_tool::rate_limit::{RateLimitConfig, RateLimiter};
    use swage_tool::registry::ToolRegistry;

    /// A session tool that reports it ran.
    struct Named(&'static str);

    #[async_trait]
    impl Tool for Named {
        fn name(&self) -> &str {
            self.0
        }
        fn description(&self) -> &str {
            "a session tool"
        }
        fn parameters(&self) -> Value {
            serde_json::json!({ "type": "object" })
        }
        async fn execute(&self, _: Value, _: &dyn ToolContext) -> Result<Value, ToolError> {
            Ok(serde_json::json!({ "ran": self.0 }))
        }
    }

    /// A turn to record the nested calls beneath: topic, session, thread, turn.
    async fn turn_in_a_session(storage: &SqliteStorage) -> (Uuid, Uuid) {
        let topic = storage.general_scope().await.unwrap();
        let session = storage
            .create_session(swage_storage::fixtures::new_session(topic.id))
            .await
            .unwrap();
        let thread = ThreadStore::create(
            storage,
            NewThread {
                session_id: session.id,
                agent_id: session.agent_id.clone(),
            },
        )
        .await
        .unwrap();
        let turn = storage
            .create_turn(NewTurn {
                thread_id: thread.id,
                agent_id: session.agent_id.clone(),
                state: TurnState::Processing,
                user_input: None,
                parent_turn_id: None,
            })
            .await
            .unwrap();
        (session.id, turn.id)
    }

    /// A plugin's host call can run on a task its invocation's end does not
    /// abort, as a process plugin's does. A Stop that ends the invocation
    /// still cuts the nested call short, which settles with what it had
    /// done, and the plugin's own account names it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_stopped_invocation_cuts_its_nested_call_short_with_what_it_had_done() {
        /// Reports what it did, then runs until dropped.
        struct Reports(Arc<tokio::sync::Notify>);

        #[async_trait]
        impl Tool for Reports {
            fn name(&self) -> &str {
                "browser_act"
            }
            fn description(&self) -> &str {
                "reports, then runs until stopped (test double)"
            }
            fn parameters(&self) -> Value {
                serde_json::json!({ "type": "object" })
            }
            async fn execute(&self, _: Value, ctx: &dyn ToolContext) -> Result<Value, ToolError> {
                ctx.call_progress()
                    .expect("a nested call reports its progress")
                    .report("clicked link \"Review destination\"");
                self.0.notify_one();
                std::future::pending().await
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let (session_id, turn_id) = turn_in_a_session(&storage).await;
        let state = AppState::new_with_config_root(
            Arc::clone(&storage) as Arc<dyn Storage>,
            Arc::clone(&storage) as Arc<dyn TopicStore>,
            Arc::new(crate::test_support::MockProvider::new(Vec::new())),
            swage_config::ResolvedConfig::default(),
            ToolDispatcher::allow_all(Vec::new()),
            None,
            dir.path().to_path_buf(),
        );
        let started = Arc::new(tokio::sync::Notify::new());
        let (ws_tx, _ws_rx) = tokio::sync::mpsc::unbounded_channel();
        let dispatcher = ToolDispatcher::allow_all(vec![
            Arc::new(Reports(Arc::clone(&started))) as Arc<dyn Tool>
        ])
        .with_execution_strategy(Arc::new(GatewayExecutionStrategy::new(
            None,
            ws_tx.clone(),
            None,
            Arc::new(crate::secret::SecretManager::new(
                Arc::clone(&storage) as Arc<dyn Storage>
            )),
            Arc::clone(&storage) as Arc<dyn Storage>,
            None,
        )));
        let mut ctx = MockToolContext::new("agent-a", session_id.to_string());
        ctx.call_id = Some("call-plugin".into());
        ctx.turn_id = Some(turn_id);
        let parent = swage_tool::context::CallProgress::default();
        let nested = NestedToolRuntime::new(
            Arc::new(dispatcher),
            ws_tx,
            Arc::clone(&storage) as Arc<dyn Storage>,
            turn_id,
            "call-plugin".into(),
            serialise_tool_context(&ctx),
        )
        .with_call_progress(Some(parent.clone()));
        let lifetime = Arc::new(
            state
                .plugin_invocations
                .begin("probe", 1, Some(session_id))
                .unwrap(),
        );
        let stop_on_drop = lifetime.cancel_on_drop();
        let host = GatewayPluginHost {
            nested: Some(nested),
            state: state.clone(),
            lifetime: Arc::clone(&lifetime),
            progress: None,
            completion_config: None,
            caller: CompletionCaller {
                causes: Vec::new(),
                kind: "tool",
                name: "probe".into(),
                turn_id: Some(turn_id),
                parent_call_id: Some("call-plugin".into()),
            },
        };
        // The host call runs on a task nothing aborts.
        let call = tokio::spawn(async move {
            host.call_tool("browser_act", serde_json::json!({ "action": "click" }))
                .await
        });
        started.notified().await;
        // The plugin's tool call is dropped by the Stop.
        drop(stop_on_drop);
        let answered = tokio::time::timeout(std::time::Duration::from_secs(5), call)
            .await
            .expect("the host call ends with its invocation")
            .unwrap();
        let error = answered.expect_err("a stopped call is interrupted");
        assert_eq!(error.name, "InterruptedError");
        assert!(
            parent
                .nested_calls_settled(std::time::Duration::from_secs(5))
                .await
        );

        let calls =
            swage_storage::store::ToolCallStore::list_tool_calls_by_turn(storage.as_ref(), turn_id)
                .await
                .unwrap();
        let [record] = calls.as_slice() else {
            panic!("one nested call: {calls:?}");
        };
        assert_eq!(
            record.result.as_deref(),
            Some(
                swage_storage::store::cut_short_result(
                    swage_storage::store::CANCELLED_TOOL_RESULT,
                    Some("clicked link \"Review destination\""),
                )
                .as_str()
            )
        );
        assert_eq!(
            parent.cut_short_account().as_deref(),
            Some("browser_act clicked link \"Review destination\"")
        );
    }

    /// A stored secret where the message is cut leaves none of itself in
    /// what is shown, whether a script or a process plugin sent the message:
    /// both reach this host. So does a credential Swage does not hold, for a
    /// plugin that may call no tools as for any other.
    #[tokio::test]
    async fn a_secret_the_cut_would_split_is_masked_out_of_a_progress_message() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let state = AppState::new_with_config_root(
            Arc::clone(&storage) as Arc<dyn Storage>,
            Arc::clone(&storage) as Arc<dyn TopicStore>,
            Arc::new(crate::test_support::MockProvider::new(Vec::new())),
            swage_config::ResolvedConfig::default(),
            ToolDispatcher::allow_all(Vec::new()),
            None,
            dir.path().to_path_buf(),
        );
        let secret = "QWERTY-UIOP-ASDF-GHJK";
        state
            .storage
            .registered_secret_values()
            .replace(vec![secret.into()]);
        let progress = swage_tool::context::CallProgress::default();
        let host = GatewayPluginHost {
            nested: None,
            lifetime: Arc::new(state.plugin_invocations.begin("probe", 1, None).unwrap()),
            state,
            progress: Some(progress.clone()),
            completion_config: None,
            caller: CompletionCaller {
                causes: Vec::new(),
                kind: "tool",
                name: "probe".into(),
                turn_id: None,
                parent_call_id: None,
            },
        };
        let unheld = "sk-proj-abc123def456ghi789jklmnopqrstuvwxyz1234567890ABCDEFGHIJ";
        for (secret, front) in [(secret, &secret[..1]), (unheld, "sk-")] {
            for before in (MAX_PROGRESS_CHARS - secret.len())..=MAX_PROGRESS_CHARS {
                host.progress(&format!("{} {secret} and on", ".".repeat(before)))
                    .unwrap();
                let shown = progress.account().expect("the message is kept");
                assert!(shown.chars().count() <= MAX_PROGRESS_CHARS);
                assert!(!shown.contains(front), "{before}: {shown}");
            }
        }
    }

    /// The effect boundary end to end: a plugin's `callTool` runs through
    /// the session dispatcher the turn carries, so the session's deny list
    /// applies to it, and another plugin's tool is refused before dispatch.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_plugin_call_through_the_session_dispatcher_meets_the_session_gates() {
        use swage_protocol::client::{
            permission::PermissionPreset,
            question::{AnswerScope, QuestionSubject},
        };
        use swage_tool::{
            question::{AskQuestion, QuestionError, ToolQuestion},
            session_policy::{SessionPolicy, TurnAttendance, TurnCallPolicy},
        };

        #[derive(Default)]
        struct Answers {
            subjects: std::sync::Mutex<Vec<QuestionSubject>>,
            hold: std::sync::atomic::AtomicBool,
            waiting: tokio::sync::Notify,
        }

        #[async_trait]
        impl AskQuestion for Answers {
            async fn ask(&self, question: ToolQuestion) -> Result<AnswerScope, QuestionError> {
                self.subjects.lock().unwrap().push(question.subject);
                if self.hold.load(std::sync::atomic::Ordering::Relaxed) {
                    self.waiting.notify_one();
                    return std::future::pending().await;
                }
                Ok(AnswerScope::Once)
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let (session_id, turn_id) = turn_in_a_session(&storage).await;
        let state = AppState::new_with_config_root(
            Arc::clone(&storage) as Arc<dyn Storage>,
            Arc::clone(&storage) as Arc<dyn TopicStore>,
            Arc::new(crate::test_support::MockProvider::new(Vec::new())),
            swage_config::ResolvedConfig::default(),
            ToolDispatcher::allow_all(Vec::new()),
            None,
            dir.path().to_path_buf(),
        );

        // Another plugin, installed, so its tool is one a plugin may not call.
        let other = dir.path().join("other");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(
            other.join("plugin.toml"),
            r#"
            name = "other"
            version = "1"
            description = "Another plugin."
            script = "plugin.js"
            [[provides.tools]]
            name = "other_tool"
            description = "The other plugin's tool."
            parameters = { type = "object" }
            "#,
        )
        .unwrap();
        std::fs::write(
            other.join("plugin.js"),
            r#"swage.provide.tool("other_tool", () => 1);"#,
        )
        .unwrap();
        state
            .plugins
            .install(&other, &[], None)
            .await
            .expect("installs");

        let manifest = PluginManifest::parse(
            r#"
            name = "probe"
            version = "1"
            description = "Probes the boundary."
            script = "plugin.js"
            grants = ["tools"]
            [[provides.tools]]
            name = "probe"
            description = "Probe."
            parameters = { type = "object" }
            "#,
        )
        .unwrap();
        let runtime = swage_plugin::PluginRuntime::start(
            manifest.clone(),
            r#"swage.provide.tool("probe", async () => {
                swage.progress("  Asking the shell  ");
                swage.progress("");
                const ran = await swage.callTool("probe_shell", {});
                let denied = null;
                try { await swage.callTool("probe_denied", {}); } catch (error) { denied = error.name + ": " + error.message; }
                let other = null;
                try { await swage.callTool("other_tool", {}); } catch (error) { other = error.name + ": " + error.message; }
                return { ran, denied, other };
            });"#
            .to_owned(),
        )
        .await
        .expect("starts");
        let probe = PluginTool::new(
            "probe".into(),
            1,
            manifest.provides.tools[0].clone(),
            true,
            super::super::Execution::Isolate(Arc::clone(&runtime)),
        );

        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(Named("probe_shell"))).unwrap();
        registry.register(Arc::new(Named("probe_denied"))).unwrap();
        for tool in state.plugins.tools() {
            registry.register(tool).unwrap();
        }
        let permissions = PermissionConfig {
            allow: vec!["*".into()],
            deny: vec!["probe_denied".into()],
            require_approval: vec![swage_tool::permission::RequireApprovalEntry {
                tool_name: "probe_shell".into(),
                timeout_secs: None,
                timeout_policy: None,
            }],
            ..PermissionConfig::default()
        };
        let (ws_tx, _ws_rx) = tokio::sync::mpsc::unbounded_channel();
        let secret_manager = Arc::new(crate::secret::SecretManager::new(
            Arc::clone(&storage) as Arc<dyn Storage>
        ));
        let session_dispatcher = Arc::new(
            ToolDispatcher::new(
                Arc::new(registry),
                permissions,
                Arc::new(RateLimiter::new()),
                RateLimitConfig::default(),
                Arc::new(LeakDetector::default()),
                false,
            )
            .with_call_policy(TurnCallPolicy {
                session: SessionPolicy {
                    preset: PermissionPreset::Workspace,
                    sandbox_enabled: false,
                    skip_questions: false,
                    allow_unanswered_unattended: false,
                },
                attendance: TurnAttendance::Attended,
                sandboxed: false,
            })
            .with_execution_strategy(Arc::new(GatewayExecutionStrategy::new(
                None,
                ws_tx.clone(),
                None,
                Arc::clone(&secret_manager),
                Arc::clone(&storage) as Arc<dyn Storage>,
                Some(state.clone()),
            ))),
        );
        let turn_strategy = GatewayExecutionStrategy::new(
            None,
            ws_tx,
            None,
            secret_manager,
            Arc::clone(&storage) as Arc<dyn Storage>,
            Some(state.clone()),
        )
        .with_session_dispatcher(session_dispatcher);
        let mut ctx = MockToolContext::new("agent-a", session_id.to_string());
        ctx.call_id = Some("call-probe".into());
        ctx.turn_id = Some(turn_id);

        let answers = Arc::new(Answers::default());
        let progress = swage_tool::context::CallProgress::default();
        let ctx = crate::tool_executor::GatewayToolContext::new(
            &ctx,
            tokio::sync::mpsc::unbounded_channel().0,
            Arc::clone(&storage) as Arc<dyn Storage>,
        )
        .with_questions(Some(Arc::clone(&answers) as Arc<dyn AskQuestion>))
        .with_call_progress(progress.clone());

        let result = turn_strategy
            .execute(&probe, "probe", &serde_json::json!({}), &ctx)
            .await
            .expect("the plugin's call is served");
        assert_eq!(
            progress.cut_short_account().as_deref(),
            Some("Asking the shell"),
            "what the handler said stands as the call's progress"
        );
        assert_eq!(result["ran"], serde_json::json!({ "ran": "probe_shell" }));
        assert_eq!(
            *answers.subjects.lock().unwrap(),
            [QuestionSubject::ToolCall {
                tool: "probe_shell".into(),
                action: None,
            }]
        );
        let denied = result["denied"]
            .as_str()
            .expect("the denied call is a catchable error");
        assert!(denied.contains("probe_denied"), "{denied}");
        let other = result["other"]
            .as_str()
            .expect("another plugin's tool is refused");
        assert!(other.contains("another plugin's"), "{other}");

        // If the isolate is retired during a call, the tool result tells
        // the model the plugin was removed.
        use tokio::time::{Duration, timeout};
        answers
            .hold
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let input = serde_json::json!({});
        let call = turn_strategy.execute(&probe, "probe", &input, &ctx);
        let retire = async {
            answers.waiting.notified().await;
            runtime.stop().await;
        };
        let (result, ()) = timeout(Duration::from_secs(10), async {
            tokio::join!(call, retire)
        })
        .await
        .expect("retirement interrupts the pending host call");
        let error = result.expect_err("the retired isolate cannot finish the call");
        assert!(
            error
                .to_string()
                .contains(super::super::call_interruption::REMOVED),
            "{error:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_tool_keeps_each_completion_it_catches_with_its_invocation() {
        use swage_storage::AuditStore;
        use tokio::{
            net::TcpListener,
            time::{Duration, timeout},
        };

        let dir = tempfile::tempdir().unwrap();
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let (session_id, turn_id) = turn_in_a_session(&storage).await;
        let state = AppState::new_with_config_root(
            Arc::clone(&storage) as Arc<dyn Storage>,
            Arc::clone(&storage) as Arc<dyn TopicStore>,
            Arc::new(crate::test_support::MockProvider::with_failing_completions(
                Vec::new(),
            )),
            swage_config::ResolvedConfig::default(),
            ToolDispatcher::allow_all(Vec::new()),
            None,
            dir.path().to_path_buf(),
        );
        let manifest = PluginManifest::parse(
            r#"
            name = "probe"
            version = "1"
            description = "Probes the model grant."
            script = "plugin.js"
            grants = ["model"]
            [[provides.tools]]
            name = "compose"
            description = "Compose."
            parameters = { type = "object" }
            "#,
        )
        .unwrap();
        let runtime = swage_plugin::PluginRuntime::start(
            manifest.clone(),
            r#"swage.provide.tool("compose", async ({ hold }) => {
                const messages = [{ role: "user", content: "Write a heading" }];
                const attempt = async (request) =>
                    swage.complete(request).catch((error) => error.name);
                if (hold) return await attempt({ messages });
                return [await attempt({ messages }), await attempt({ messages, max_tokens: "32" })];
            });"#
                .to_owned(),
        )
        .await
        .unwrap();
        let tool = PluginTool::new(
            "probe".into(),
            1,
            manifest.provides.tools[0].clone(),
            false,
            super::super::Execution::Isolate(runtime),
        );
        let (ws_tx, _ws_rx) = tokio::sync::mpsc::unbounded_channel();
        let strategy = GatewayExecutionStrategy::new(
            None,
            ws_tx,
            None,
            state.secret_manager.clone(),
            storage.clone(),
            Some(state.clone()),
        )
        .with_plugin_completion_config(Arc::new(state.active_config()));
        let mut ctx = MockToolContext::new("agent-a", session_id.to_string());
        ctx.call_id = Some("call-compose".into());
        ctx.turn_id = Some(turn_id);
        let result = strategy
            .execute(&tool, "compose", &serde_json::json!({}), &ctx)
            .await
            .expect("the handler catches both failures");
        let events: Vec<_> = storage
            .list_audit_events_by_session(session_id)
            .await
            .unwrap()
            .into_iter()
            .filter(|event| event.event_kind == "plugin_completion")
            .collect();
        assert_eq!(
            events.len(),
            2,
            "both caught attempts have an account, handler returned {result}"
        );
        assert_eq!(result, serde_json::json!(["ProviderError", "TypeError"]));
        assert_ne!(events[0].id, events[1].id);
        assert!(events[0].metadata["invocation_id"].is_string());
        assert_eq!(
            events[0].metadata["invocation_id"],
            events[1].metadata["invocation_id"]
        );
        for event in events {
            assert_eq!(event.metadata["call_id"], event.id);
            assert_eq!(event.metadata["function"], "compose");
            assert_eq!(event.metadata["function_kind"], "tool");
            assert_eq!(event.metadata["parent_call_id"], "call-compose");
            assert_eq!(event.metadata["turn_id"], turn_id.to_string());
            assert_eq!(event.metadata["outcome"], "failed");
        }

        let endpoint = TcpListener::bind("127.0.0.1:0").await.unwrap();
        state.replace_provider(Arc::new(
            swage_provider::openai::OpenAiProvider::from_config(
                swage_provider::ProviderConfig::keyless(
                    "model",
                    format!("http://{}/v1", endpoint.local_addr().unwrap()),
                ),
            ),
        ));
        ctx.call_id = Some("call-interrupted".into());
        let input = serde_json::json!({"hold": true});
        let (_connection, _) = {
            let running = strategy.execute(&tool, "compose", &input, &ctx);
            tokio::pin!(running);
            timeout(Duration::from_secs(5), async {
                tokio::select! {
                    connection = endpoint.accept() => connection.unwrap(),
                    result = &mut running => panic!("the handler ended before reaching the provider: {result:?}"),
                }
            }).await.unwrap()
        };
        let interrupted = timeout(Duration::from_secs(5), async {
            loop {
                let events = storage.list_audit_events_by_session(session_id).await.unwrap();
                if let Some(event) = events.into_iter().find(|event| {
                    event.event_kind == "plugin_completion"
                        && event.metadata["outcome"] == "interrupted"
                }) {
                    return event;
                }
                tokio::task::yield_now().await;
            }
        }).await.expect("dropping the tool call stops its completion while the endpoint still holds the connection");
        assert_eq!(interrupted.metadata["function"], "compose");
        assert_eq!(interrupted.metadata["parent_call_id"], "call-interrupted");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_tool_reads_the_conversation_s_model() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let (session_id, _) = turn_in_a_session(&storage).await;
        let mut config = swage_config::ResolvedConfig::default();
        config.providers.default = "house".into();
        config.providers.entries.insert(
            "house".into(),
            swage_config::ProviderEndpointConfig {
                protocol: swage_config::Protocol::Anthropic,
                ..Default::default()
            },
        );
        config.models.default = "house-model".into();
        let mut model = swage_config::ModelEndpointConfig {
            provider_id: "house".into(),
            model_id: "house-1".into(),
            ..Default::default()
        };
        model.capabilities.accepts_supplied_reasoning = Some(true);
        model.capabilities.reads_images = Some(false);
        config.models.entries.insert("house-model".into(), model);
        let state = AppState::new_with_config_root(
            Arc::clone(&storage) as Arc<dyn Storage>,
            Arc::clone(&storage) as Arc<dyn TopicStore>,
            Arc::new(crate::test_support::MockProvider::with_failing_completions(
                Vec::new(),
            )),
            config.clone(),
            ToolDispatcher::allow_all(Vec::new()),
            None,
            dir.path().to_path_buf(),
        );
        let manifest = PluginManifest::parse(
            r#"
            name = "probe"
            version = "1"
            description = "Reads the model."
            script = "plugin.js"
            [[provides.tools]]
            name = "inspect"
            description = "Inspect."
            parameters = { type = "object" }
            "#,
        )
        .unwrap();
        let runtime = swage_plugin::PluginRuntime::start(
            manifest.clone(),
            r#"swage.provide.tool("inspect", async () =>
                swage.model().catch((error) => error.name));"#
                .to_owned(),
        )
        .await
        .unwrap();
        let tool = PluginTool::new(
            "probe".into(),
            1,
            manifest.provides.tools[0].clone(),
            false,
            super::super::Execution::Isolate(runtime),
        );
        let strategy = |config: Option<swage_config::ResolvedConfig>| {
            let (ws_tx, _ws_rx) = tokio::sync::mpsc::unbounded_channel();
            let strategy = GatewayExecutionStrategy::new(
                None,
                ws_tx,
                None,
                state.secret_manager.clone(),
                storage.clone(),
                Some(state.clone()),
            );
            match config {
                Some(config) => strategy.with_plugin_completion_config(Arc::new(config)),
                None => strategy,
            }
        };
        let mut ctx = MockToolContext::new("agent-a", session_id.to_string());
        ctx.call_id = Some("call-inspect".into());

        let answer = strategy(Some(config))
            .execute(&tool, "inspect", &serde_json::json!({}), &ctx)
            .await
            .unwrap();
        assert_eq!(answer["model"], "house-model");
        assert_eq!(answer["accepts_supplied_reasoning"]["answer"], true);
        assert_eq!(
            answer["accepts_supplied_reasoning"]["why"],
            "This model's settings say so."
        );
        assert_eq!(answer["drops_earlier_reasoning"]["answer"], false);
        assert_eq!(answer["reads_images"]["answer"], false);
        assert_eq!(
            answer["reads_images"]["why"],
            "This model's settings say so."
        );

        let refused = strategy(None)
            .execute(&tool, "inspect", &serde_json::json!({}), &ctx)
            .await
            .unwrap();
        assert_eq!(refused, "HostUnavailableError");
    }

    /// Without the session dispatcher nothing can gate the plugin's calls,
    /// so a plugin that may call tools is not served at all.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_tools_plugin_is_refused_when_no_session_dispatcher_can_gate_it() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let (session_id, turn_id) = turn_in_a_session(&storage).await;
        let state = AppState::new_with_config_root(
            Arc::clone(&storage) as Arc<dyn Storage>,
            Arc::clone(&storage) as Arc<dyn TopicStore>,
            Arc::new(crate::test_support::MockProvider::new(Vec::new())),
            swage_config::ResolvedConfig::default(),
            ToolDispatcher::allow_all(Vec::new()),
            None,
            dir.path().to_path_buf(),
        );
        let manifest = PluginManifest::parse(
            r#"
            name = "probe"
            version = "1"
            description = "Probes the boundary."
            script = "plugin.js"
            grants = ["tools"]
            [[provides.tools]]
            name = "probe"
            description = "Probe."
            parameters = { type = "object" }
            "#,
        )
        .unwrap();
        let runtime = swage_plugin::PluginRuntime::start(
            manifest.clone(),
            r#"swage.provide.tool("probe", async () => swage.callTool("probe_shell", {}));"#
                .to_owned(),
        )
        .await
        .expect("starts");
        let probe = PluginTool::new(
            "probe".into(),
            1,
            manifest.provides.tools[0].clone(),
            true,
            super::super::Execution::Isolate(runtime),
        );
        let (ws_tx, _ws_rx) = tokio::sync::mpsc::unbounded_channel();
        let strategy = GatewayExecutionStrategy::new(
            None,
            ws_tx,
            None,
            Arc::new(crate::secret::SecretManager::new(
                Arc::clone(&storage) as Arc<dyn Storage>
            )),
            Arc::clone(&storage) as Arc<dyn Storage>,
            Some(state),
        );
        let mut ctx = MockToolContext::new("agent-a", session_id.to_string());
        ctx.call_id = Some("call-probe".into());
        ctx.turn_id = Some(turn_id);
        let error = strategy
            .execute(&probe, "probe", &serde_json::json!({}), &ctx)
            .await
            .expect_err("refused");
        assert!(
            error.to_string().contains("session's tool dispatcher"),
            "{error}"
        );
    }
}
