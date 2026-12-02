//! A plugin's control on an assistant reply, invoked by the person from the
//! conversation.
//!
//! The control is resolved against the plugin revision serving in the
//! reply's topic, given the stored reply, the person's optional text and
//! the plugin's settings, and run in the plugin's isolate. A tool the
//! handler calls runs on the reply's session through a dispatcher built for
//! that session as a turn's is — the same registry, permissions, sandbox and
//! file-write checks the model's calls meet — so the action is governed as
//! the plugin's tool calls are. The action owns its effects. The stored
//! reply identifies the thread those effects may read.
//!
//! Each invocation leaves one audit event of the session — the plugin,
//! revision, control and reply, the text, every tool call the handler made
//! with its outcome, and the handler's result or failure — so what the
//! control did is reconstructable from the local record.

mod action;
use action::{ActionAnswer, ActionQuestion};
pub(crate) use action::{ActionPythonHost, ReplyAction};

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;
use swage_core::Role;
use swage_plugin::{
    HostCallFailure, InvocationContext, PluginError, PluginHost,
    runtime::reply_control::ReplyControlInput,
};
use swage_protocol::client::plugin::{InvokeReplyControlRequest, ReplyControlResult};
use swage_protocol::client::question::QuestionSubject;
use swage_protocol::device::{SerializableToolContext, ToolOutputLocation};
use swage_storage::model::NewAuditEvent;
use swage_storage::store::ThreadStore;
use uuid::Uuid;

use super::PluginServiceError;
use crate::state::AppState;
use crate::tool_executor::GatewayToolContext;

/// Why a reply control was not run, or did not succeed.
#[derive(Debug, thiserror::Error)]
pub enum ReplyControlError {
    #[error("no {0} '{1}'")]
    NotFound(&'static str, String),
    /// The request does not fit the reply or the control; nothing ran.
    #[error("{0}")]
    Refused(String),
    /// The plugin serving now is not the revision the person saw.
    #[error("{0}")]
    Stale(String),
    /// The handler ran and failed; the failure is recorded.
    #[error("{0}")]
    Failed(String),
    /// The gateway could not read or record what it needed.
    #[error("{0}")]
    Internal(String),
}

impl From<PluginServiceError> for ReplyControlError {
    fn from(error: PluginServiceError) -> Self {
        match error {
            PluginServiceError::NotFound(name) => Self::NotFound("plugin", name),
            PluginServiceError::Refused(message) => Self::Refused(message),
            PluginServiceError::Stale(message) => Self::Stale(message),
            PluginServiceError::Storage(error) => Self::Internal(error.to_string()),
            PluginServiceError::Unrecorded(message) => Self::Internal(message),
        }
    }
}

/// The addressed control on the addressed reply.
pub struct ReplyControlCall<'a> {
    pub session_id: Uuid,
    pub message_id: Uuid,
    pub plugin: &'a str,
    pub control: &'a str,
    pub request: InvokeReplyControlRequest,
}

/// Invoke a plugin's reply control on a stored assistant reply of the
/// session, and record what it did.
pub async fn invoke(
    state: &AppState,
    call: ReplyControlCall<'_>,
) -> Result<ReplyControlResult, ReplyControlError> {
    let internal = |error: swage_core::StorageError| ReplyControlError::Internal(error.to_string());
    let session = state
        .storage
        .get_session(call.session_id)
        .await
        .map_err(internal)?
        .ok_or_else(|| ReplyControlError::NotFound("conversation", call.session_id.to_string()))?;
    let message_missing =
        || ReplyControlError::NotFound("message in this conversation", call.message_id.to_string());
    let message = state
        .storage
        .get_message(call.message_id)
        .await
        .map_err(internal)?
        .ok_or_else(message_missing)?;
    let thread = ThreadStore::get(state.storage.as_ref(), message.thread_id)
        .await
        .map_err(internal)?
        .ok_or_else(message_missing)?;
    if thread.session_id != session.id {
        return Err(message_missing());
    }
    if message.role != Role::Assistant {
        return Err(ReplyControlError::Refused(
            "a reply control acts on an assistant reply".to_owned(),
        ));
    }
    let target = state.plugins.reply_control(
        call.plugin,
        call.control,
        call.request.revision,
        Some(session.topic_id),
    )?;
    let text = call.request.text.filter(|text| !text.trim().is_empty());
    if text.is_some() && target.declaration.text_label.is_none() {
        return Err(ReplyControlError::Refused(format!(
            "reply control '{}' takes no text",
            call.control
        )));
    }

    let scope = SessionScope::resolve(state, &session).await?;
    let action = Arc::new(ReplyAction::new(
        call.plugin,
        &message,
        crate::question::session_question_place(session.id, &scope.topic),
    ));
    let invocation_id = action.reference.invocation_id;
    let context = InvocationContext {
        session_id: session.id.to_string(),
        agent_id: session.agent_id.clone(),
        call_id: Some(invocation_id.to_string()),
        working_directory: scope.agent_config.working_directory.display().to_string(),
    };
    let host = Arc::new(ReplyControlHost {
        plugin: call.plugin.to_owned(),
        calls_tools: target.calls_tools,
        state: state.clone(),
        session: session.clone(),
        scope,
        action: Arc::clone(&action),
        session_tools: tokio::sync::Mutex::new(None),
    });
    // The invocation is on the record before the plugin can act, so an
    // action cut short — a gateway stopped mid-way — still left a trace.
    state
        .storage
        .create_audit_event(NewAuditEvent {
            id: Uuid::new_v4().to_string(),
            session_id: Some(session.id),
            entity_kind: "plugin".to_owned(),
            entity_id: call.plugin.to_owned(),
            event_kind: "plugin_reply_control_started".to_owned(),
            summary: format!(
                "Reply control {} of plugin {} started on a reply",
                call.control, call.plugin
            ),
            metadata: serde_json::json!({
                "invocation_id": invocation_id,
                "revision": target.revision,
                "control": call.control,
                "message_id": action.reference.message_id,
                "thread_id": action.thread_id,
                "reply_turn_id": action.reply_turn_id,
                "text": text,
            }),
        })
        .await
        .map_err(|error| {
            ReplyControlError::Internal(format!(
                "reply control '{}' was not run: its start could not be recorded ({error})",
                call.control
            ))
        })?;
    let input = ReplyControlInput {
        message_id: message.id,
        content: message.content.clone(),
        text: text.clone(),
    };
    let plugin = call.plugin.to_owned();
    let control = call.control.to_owned();
    let state = state.clone();
    let session_id = session.id;
    // The action runs to its end and its account is written on a task of
    // its own: a person who leaves the page while the action waits on their
    // answer, or a dropped request, leaves the action and its record whole.
    tokio::spawn(async move {
        let outcome = target
            .runtime
            .invoke_reply_control(
                &target.declaration,
                &input,
                &context,
                Arc::clone(&host) as Arc<dyn PluginHost>,
            )
            .await;
        host.release().await;

        if let Err(PluginError::Terminated(termination)) = &outcome {
            super::record_termination(
                state.storage.as_ref(),
                Some(session_id),
                &plugin,
                &format!("reply control {control}"),
                termination.reason(),
                serde_json::json!({ "control": control, "invocation_id": invocation_id }),
            )
            .await;
        }
        let tool_calls = action.take_calls();
        let interruption = action.interruption();
        let (outcome_name, detail) = match (&interruption, &outcome) {
            (Some(reason), _) => ("interrupted", serde_json::json!({ "error": reason })),
            (None, Ok(result)) => (
                "succeeded",
                serde_json::json!({ "message": result.message }),
            ),
            (None, Err(error)) => ("failed", serde_json::json!({ "error": error.to_string() })),
        };
        let mut metadata = serde_json::json!({
            "invocation_id": invocation_id,
            "revision": target.revision,
            "control": control,
            "message_id": action.reference.message_id,
            "thread_id": action.thread_id,
            "reply_turn_id": action.reply_turn_id,
            "text": text,
            "outcome": outcome_name,
            "tool_calls": tool_calls,
        });
        if let (Value::Object(metadata), Value::Object(detail)) = (&mut metadata, detail) {
            metadata.extend(detail);
        }
        let recorded = state
            .storage
            .create_audit_event(NewAuditEvent {
                id: invocation_id.to_string(),
                session_id: Some(session_id),
                entity_kind: "plugin".to_owned(),
                entity_id: plugin.clone(),
                event_kind: "plugin_reply_control_invoked".to_owned(),
                summary: format!(
                    "Reply control {} of plugin {} {outcome_name} on a reply",
                    control, plugin
                ),
                metadata,
            })
            .await;
        if let Err(error) = recorded {
            return Err(ReplyControlError::Internal(format!(
                "reply control '{}' {outcome_name} but recording it failed ({error}); \
                 what it did stands without a record",
                control
            )));
        }
        if let Some(reason) = interruption {
            return Err(ReplyControlError::Failed(reason));
        }
        match outcome {
            Ok(result) => Ok(result),
            Err(PluginError::Terminated(termination)) => Err(ReplyControlError::Failed(format!(
                "{termination}; the plugin starts afresh on its next call"
            ))),
            Err(error) => Err(ReplyControlError::Failed(error.to_string())),
        }
    })
    .await
    .map_err(|error| ReplyControlError::Internal(format!("the reply control stopped: {error}")))?
}

/// Where the reply's session works: its topic, the configuration a turn of
/// it runs under, and the agent configuration with its workspace.
struct SessionScope {
    topic: swage_storage::model::Topic,
    config: swage_config::ResolvedConfig,
    agent_config: swage_agent::AgentConfig,
}

impl SessionScope {
    async fn resolve(
        state: &AppState,
        session: &swage_storage::model::Session,
    ) -> Result<Self, ReplyControlError> {
        let topic = state
            .topic_store
            .get(session.topic_id)
            .await
            .map_err(|error| ReplyControlError::Internal(error.to_string()))?
            .ok_or_else(|| ReplyControlError::NotFound("topic", session.topic_id.to_string()))?;
        // The configuration a turn of the session runs under: the file
        // layers, the session agent's stored definition, and every bound a
        // dispatching context placed on it, so a control's calls are held to
        // the grants and denials the session's own calls meet.
        let (config, _) =
            crate::turn::resolve_turn_admission_config(state, &topic.location(), session)
                .await
                .map_err(|error| ReplyControlError::Internal(error.to_string()))?;
        let (agent_config, _) = crate::turn::build_agent_config_for_topic_workspace(
            state,
            session.agent_id.clone(),
            &config,
            None,
            &topic,
            session.id,
            session.active_workspace_attachment_id,
        )
        .await;
        Ok(Self {
            topic,
            config,
            agent_config,
        })
    }
}

/// The session's tools as a reply control reaches them: the dispatcher a
/// turn of the session would be given, and the context its calls run under.
struct SessionTools {
    build: crate::turn::GatewayDispatcherBuild,
    context: GatewayToolContext,
}

/// The host a reply control's handler runs under: the reply session's
/// tools, built on the first call, the gateway's model under the plugin's
/// grant, and the log.
struct ReplyControlHost {
    plugin: String,
    calls_tools: bool,
    state: AppState,
    session: swage_storage::model::Session,
    scope: SessionScope,
    action: Arc<ReplyAction>,
    session_tools: tokio::sync::Mutex<Option<SessionTools>>,
}

impl ReplyControlHost {
    /// Build the session's dispatcher as a turn of the session would have
    /// it, under the session's own topic, agent and workspace.
    async fn session_tools(&self) -> Result<SessionTools, String> {
        let state = &self.state;
        let SessionScope {
            topic,
            config,
            agent_config,
        } = &self.scope;
        // Model-turn tool events have no place in the reply's finished stream.
        let (ws_tx, _) = tokio::sync::mpsc::unbounded_channel();
        // No `tool_call` hook: that point sees the model's calls, and a
        // plugin's own call waiting on a hook served by the same isolate
        // would wait on itself.
        let build = crate::turn::build_gateway_dispatcher(
            state,
            crate::turn::GatewayDispatcherRequest {
                config,
                agent_config,
                session_metadata: self.session.metadata.as_ref(),
                topic_id: Some(topic.id),
                active_workspace_attachment_id: self.session.active_workspace_attachment_id,
                ws_tx: ws_tx.clone(),
                session_id: Some(self.session.id),
                // The sandbox and egress builders attribute this ID to a model
                // turn. Call ownership travels on the gateway tool context.
                turn_id: None,
                call_hook: None,
            },
        )
        .await
        .map_err(|error| error.to_string())?;
        if let Err(error) = crate::turn::record_build_audit(
            state,
            &build.isolation,
            "plugin reply control",
            Some(self.session.id),
            None,
            crate::turn::BuildScopes {
                topic_id: Some(topic.id),
                agent_id: &agent_config.agent_id,
            },
        )
        .await
        {
            crate::turn::shutdown_sandbox_guard(
                &build.sandbox_guard,
                "failed to shut down a reply control's sandbox",
            )
            .await;
            return Err(error.to_string());
        }
        let context = SerializableToolContext {
            agent_id: agent_config.agent_id.clone(),
            session_id: self.session.id.to_string(),
            working_directory: agent_config.working_directory.clone(),
            allowed_paths: agent_config.allowed_paths.clone(),
            tool_output_directory: agent_config
                .tool_output_directory
                .clone()
                .map(|directory| ToolOutputLocation { directory }),
            user_info: None,
            call_id: None,
            turn_id: None,
        };
        let context = GatewayToolContext::new(&context, ws_tx, Arc::clone(&state.storage))
            .with_app_state(Some(state.clone()))
            .for_reply_action(Arc::clone(&self.action));
        Ok(SessionTools { build, context })
    }

    /// Stop the sandbox the session's tools ran in, where they were built.
    async fn release(&self) {
        if let Some(tools) = self.session_tools.lock().await.take() {
            crate::turn::shutdown_sandbox_guard(
                &tools.build.sandbox_guard,
                "failed to shut down a reply control's sandbox",
            )
            .await;
        }
    }

    async fn dispatch_tool(
        &self,
        call_id: String,
        name: &str,
        arguments: &Value,
    ) -> Result<swage_tool::output::ToolOutput, HostCallFailure> {
        let refuse = |name: &str, message: String| HostCallFailure {
            name: name.to_owned(),
            message,
        };
        if self.state.plugins.provides_tool(name) {
            return Err(refuse(
                "HostCapabilityError",
                format!(
                    "'{name}' is a plugin's tool; a plugin's tools are the model's to call, not another plugin's"
                ),
            ));
        }
        if !self.calls_tools {
            return Err(refuse(
                "HostCapabilityError",
                "this plugin was not granted 'tools'".to_owned(),
            ));
        }
        let mut tools = self.session_tools.lock().await;
        if tools.is_none() {
            *tools = Some(self.session_tools().await.map_err(|reason| {
                refuse(
                    "HostUnavailableError",
                    format!("the conversation's tools could not be prepared: {reason}"),
                )
            })?);
        }
        let tools = tools.as_ref().expect("built above");
        let mut context = tools.context.clone().with_call_id(call_id);
        let mut name = name.to_owned();
        let mut arguments = arguments.clone();
        let mut tool_allowed = false;
        let mut locations_allowed = Vec::new();
        // Each gate the call meets is asked about in the reply's
        // conversation as the action's own question, as a turn's gates are:
        // the tool where it needs approval, then a location outside what
        // the session may reach. The call runs once every gate is allowed.
        let dispatched = loop {
            let dispatched = if tool_allowed {
                crate::tool::nested_tool_runtime::dispatch_approved_on_behalf(
                    &tools.build.dispatcher,
                    &name,
                    arguments.clone(),
                    &context,
                )
                .await
            } else {
                crate::tool::nested_tool_runtime::dispatch_on_behalf(
                    &tools.build.dispatcher,
                    &name,
                    arguments.clone(),
                    &context,
                )
                .await
            };
            let (subject, prompt, timeout_secs, timeout_policy) = match dispatched {
                Err(swage_core::ToolError::RequiresApproval {
                    name: gated_name,
                    arguments: gated_arguments,
                    timeout_secs,
                    timeout_policy,
                }) if !tool_allowed => {
                    // The approval is of the call as the gates saw it.
                    name = gated_name;
                    arguments = gated_arguments;
                    let subject = QuestionSubject::ToolCall { tool: name.clone() };
                    let prompt = format!("Plugin {} asks to run tool: {name}", self.plugin);
                    (subject, prompt, timeout_secs, timeout_policy)
                }
                Err(swage_core::ToolError::RequiresLocationApproval {
                    path,
                    access,
                    holds,
                    timeout_secs,
                    timeout_policy,
                    ..
                }) if !locations_allowed.contains(&path) => {
                    let prompt = match holds {
                        Some(holds) => format!(
                            "Plugin {} asks to {access} location: {path}\n\n{holds}",
                            self.plugin
                        ),
                        None => format!("Plugin {} asks to {access} location: {path}", self.plugin),
                    };
                    let subject = QuestionSubject::Location {
                        path: path.clone(),
                        access,
                    };
                    locations_allowed.push(path);
                    (subject, prompt, timeout_secs, timeout_policy)
                }
                other => break other,
            };
            let hitl = &self.scope.config.hitl;
            let timer = timeout_secs
                .map(std::time::Duration::from_secs)
                .or_else(|| hitl.timer_for(subject.kind()).map(|timer| timer.after))
                .map(|after| swage_core::QuestionTimer {
                    after,
                    policy: timeout_policy
                        .clone()
                        .unwrap_or_else(|| hitl.policy_for(subject.kind())),
                });
            let location = match &subject {
                QuestionSubject::Location { path, .. } => Some(std::path::PathBuf::from(path)),
                _ => None,
            };
            let answer = self
                .action
                .ask(
                    &self.state,
                    ActionQuestion {
                        agent_id: &self.scope.agent_config.agent_id,
                        subject,
                        tool_name: Some(name.clone()),
                        tool_arguments: Some(arguments.clone()),
                        prompt,
                        timer,
                    },
                )
                .await
                .map_err(|error| {
                    refuse(
                        "HostUnavailableError",
                        format!("'{name}' was not run: its question could not be asked ({error})"),
                    )
                })?;
            match answer {
                ActionAnswer::Allowed => match location {
                    Some(path) => context = context.with_allowed_path(path),
                    None => tool_allowed = true,
                },
                ActionAnswer::Refused(reason) => {
                    return Err(refuse(
                        "ToolError",
                        format!("'{name}' was not run: {reason}"),
                    ));
                }
            }
        };
        dispatched.map_err(|error| refuse("ToolError", error.to_string()))
    }
}

#[async_trait]
impl PluginHost for ReplyControlHost {
    async fn call_tool(&self, name: &str, arguments: Value) -> Result<Value, HostCallFailure> {
        self.action
            .call(self.state.storage.as_ref(), None, name, &arguments, |id| {
                self.dispatch_tool(id, name, &arguments)
            })
            .await
    }

    async fn complete(&self, request: Value) -> Result<Value, HostCallFailure> {
        super::slot::complete_via_provider(
            &self.state,
            &self.plugin,
            Some(self.session.id),
            request,
        )
        .await
    }

    fn log(&self, message: &str) {
        tracing::info!(plugin = %self.plugin, "{message}");
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::tool::ToolDispatcher;
    use swage_protocol::client::conversation::MessageOrigin;
    use swage_protocol::client::plugin::{PluginSettingValue, PluginSettingsSectionValues};
    use swage_storage::SqliteStorage;
    use swage_storage::model::{NewMessage, NewThread};
    use swage_storage::store::{AuditStore, MessageStore, SessionStore, Storage, TopicStore};

    /// The notes package as the plugin documentation gives it.
    const NOTES_MANIFEST: &str = r#"
        name = "reply-notes"
        version = "1.0.0"
        description = "Collect replies in a notes file."
        script = "plugin.js"
        grants = ["tools"]

        [[provides.reply_controls]]
        name = "save_note"
        label = "Save to notes"
        text_label = "Note (optional)"

        [[provides.reply_controls]]
        name = "count"
        label = "Count characters"

        [[provides.settings_sections]]
        name = "notes"
        label = "Reply notes"
        [provides.settings_sections.fields.destination]
        label = "Notes file"
        default = "reply-notes.md"
    "#;

    const NOTES_SCRIPT: &str = r#"
        swage.provide.replyControl("save_note", async ({ content, text }, { settings }) => {
          const entry = text ? content + "\n" + text : content;
          const result = await swage.callTool("file_write", {
            path: settings.notes.destination,
            content: entry + "\n\n",
            append: true,
            justification: "Append the selected reply to the configured notes file.",
          });
          return { message: result.output };
        });
        swage.provide.replyControl("count", ({ content }) => ({ message: String(content.length) }));
    "#;

    pub(super) struct Fixture {
        _dir: tempfile::TempDir,
        pub(super) plugin: &'static str,
        pub(super) state: AppState,
        pub(super) storage: Arc<SqliteStorage>,
        pub(super) session_id: Uuid,
        pub(super) reply_id: Uuid,
        pub(super) request_id: Uuid,
        pub(super) workspace: std::path::PathBuf,
    }

    /// A conversation whose person runs `file_write` without approvals.
    async fn fixture() -> Fixture {
        fixture_for_agent(swage_storage::fixtures::FIXTURE_AGENT_ID, |_| async {}).await
    }

    /// A conversation whose session runs as `agent_id`, with `prepare` run
    /// on the store before the session exists, and the notes plugin
    /// installed and enabled.
    pub(super) async fn fixture_for_agent<F, Fut>(agent_id: &str, prepare: F) -> Fixture
    where
        F: FnOnce(Arc<SqliteStorage>) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        let mut config = swage_config::ResolvedConfig::default();
        config.tools.permissions.require_approval.clear();
        fixture_with(agent_id, config, prepare).await
    }

    /// As [`fixture_for_agent`], under `config` with its sandbox off.
    pub(super) async fn fixture_with<F, Fut>(
        agent_id: &str,
        config: swage_config::ResolvedConfig,
        prepare: F,
    ) -> Fixture
    where
        F: FnOnce(Arc<SqliteStorage>) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        fixture_with_package(
            agent_id,
            config,
            Package {
                name: "reply-notes",
                manifest: NOTES_MANIFEST,
                script: NOTES_SCRIPT,
                tools: Vec::new(),
            },
            |storage| prepare(Arc::clone(storage)),
        )
        .await
    }

    /// A plugin package a fixture installs, and the gateway tools the
    /// conversation has besides the plugins'.
    pub(super) struct Package {
        pub(super) name: &'static str,
        pub(super) manifest: &'static str,
        pub(super) script: &'static str,
        pub(super) tools: Vec<Arc<dyn crate::tool::Tool>>,
    }

    /// A conversation whose session runs as `agent_id` under `config` with
    /// its sandbox off, with `package` installed and enabled.
    pub(super) async fn fixture_with_package<F, Fut>(
        agent_id: &str,
        mut config: swage_config::ResolvedConfig,
        package: Package,
        prepare: F,
    ) -> Fixture
    where
        F: FnOnce(&Arc<SqliteStorage>) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        let dir = tempfile::tempdir().unwrap();
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        config.sandbox.enabled = false;
        let state = AppState::new_with_config_root(
            Arc::clone(&storage) as Arc<dyn Storage>,
            Arc::clone(&storage) as Arc<dyn TopicStore>,
            Arc::new(crate::turn::tests::MockProvider::new(Vec::new())),
            config,
            ToolDispatcher::allow_all(package.tools),
            None,
            dir.path().to_path_buf(),
        );
        crate::plugin::refresh_tool_dispatcher(&state);
        prepare(&storage).await;
        let topic = storage.general_scope().await.unwrap();
        let session = storage
            .create_session(swage_storage::model::NewSession {
                agent_id: agent_id.to_owned(),
                ..swage_storage::fixtures::new_session(topic.id)
            })
            .await
            .unwrap();
        let thread = ThreadStore::create(
            storage.as_ref(),
            NewThread {
                session_id: session.id,
                agent_id: session.agent_id.clone(),
            },
        )
        .await
        .unwrap();
        let message = |role, origin, content: &str, position| NewMessage {
            thread_id: thread.id,
            turn_id: None,
            role,
            origin,
            delivered: false,
            content: content.to_owned(),
            attachments: Vec::new(),
            position,
            agent_id: session.agent_id.clone(),
        };
        let request = storage
            .create_message(message(Role::User, MessageOrigin::User, "Say hello.", 0))
            .await
            .unwrap();
        let reply = storage
            .create_message(message(
                Role::Assistant,
                MessageOrigin::Assistant,
                "Hello there.",
                1,
            ))
            .await
            .unwrap();
        let source = dir.path().join(package.name);
        std::fs::create_dir_all(&source).unwrap();
        std::fs::write(source.join("plugin.toml"), package.manifest).unwrap();
        std::fs::write(source.join("plugin.js"), package.script).unwrap();
        state
            .plugins
            .install(&source, &crate::plugin::built_in_tool_names(&state), None)
            .await
            .expect("installs");
        state
            .plugins
            .set_enablement(package.name, None, true, None)
            .await
            .unwrap();
        crate::plugin::refresh_tool_dispatcher(&state);
        let workspace = SessionScope::resolve(&state, &session)
            .await
            .unwrap()
            .agent_config
            .working_directory;
        Fixture {
            _dir: dir,
            plugin: package.name,
            state,
            storage,
            session_id: session.id,
            reply_id: reply.id,
            request_id: request.id,
            workspace,
        }
    }

    /// The next question the conversation is asked, as its listeners see it.
    pub(super) async fn next_question(
        listened: &mut tokio::sync::mpsc::UnboundedReceiver<crate::websocket::ServerEvent>,
    ) -> (
        Uuid,
        swage_protocol::client::question::QuestionOwner,
        QuestionSubject,
        Option<String>,
    ) {
        loop {
            let event = tokio::time::timeout(std::time::Duration::from_secs(10), listened.recv())
                .await
                .expect("the question reaches the conversation")
                .expect("listening");
            if let crate::websocket::ServerEvent::ApprovalRequired {
                approval_id,
                owner,
                subject,
                tool_name,
                ..
            } = event
            {
                return (approval_id, owner, subject, tool_name);
            }
        }
    }

    /// Answers the question `approval_id` as the person would.
    pub(super) async fn answer_question(
        fixture: &Fixture,
        approval_id: Uuid,
        decision: swage_protocol::client::approval::ApprovalDecisionValue,
        scope: swage_protocol::client::question::AnswerScope,
    ) {
        use swage_storage::ApprovalStore;
        let approval = fixture
            .storage
            .get_approval(approval_id)
            .await
            .unwrap()
            .unwrap();
        crate::approval_scope::decide_approval(
            &fixture.state,
            &approval,
            swage_protocol::client::approval::ApprovalDecision {
                decision,
                scope,
                reason: None,
            },
        )
        .await
        .expect("the answer is taken");
    }

    /// Saves `destination` as the notes plugin's notes file.
    async fn save_destination(fixture: &Fixture, destination: &str) {
        fixture
            .state
            .plugins
            .save_settings_section(
                "reply-notes",
                "notes",
                PluginSettingsSectionValues {
                    revision: 1,
                    values: BTreeMap::from([(
                        "destination".to_owned(),
                        PluginSettingValue::Text(destination.to_owned()),
                    )]),
                },
            )
            .await
            .unwrap();
    }

    fn call<'a>(
        fixture: &Fixture,
        message_id: Uuid,
        control: &'a str,
        revision: u32,
        text: Option<&str>,
    ) -> ReplyControlCall<'a> {
        call_for(fixture, message_id, control, revision, text)
    }

    pub(super) fn call_for<'a>(
        fixture: &Fixture,
        message_id: Uuid,
        control: &'a str,
        revision: u32,
        text: Option<&str>,
    ) -> ReplyControlCall<'a> {
        ReplyControlCall {
            session_id: fixture.session_id,
            message_id,
            plugin: fixture.plugin,
            control,
            request: InvokeReplyControlRequest {
                revision,
                text: text.map(str::to_owned),
            },
        }
    }

    async fn invocations(fixture: &Fixture) -> Vec<swage_storage::model::AuditEvent> {
        fixture
            .storage
            .list_audit_events()
            .await
            .unwrap()
            .into_iter()
            .filter(|event| event.event_kind == "plugin_reply_control_invoked")
            .collect()
    }

    /// The documented consumer end to end: the saved destination reaches the
    /// handler, its write runs through the session's tools into the
    /// session's workspace, and the invocation is recorded with its call.
    #[tokio::test(flavor = "multi_thread")]
    async fn save_to_notes_appends_the_reply_to_the_saved_destination_and_is_recorded() {
        let fixture = fixture().await;
        let saved = fixture
            .state
            .plugins
            .save_settings_section(
                "reply-notes",
                "notes",
                PluginSettingsSectionValues {
                    revision: 1,
                    values: BTreeMap::from([(
                        "destination".to_owned(),
                        PluginSettingValue::Text("kept.md".to_owned()),
                    )]),
                },
            )
            .await
            .expect("saves");
        assert_eq!(saved.revision, 1);

        let result = invoke(
            &fixture.state,
            call(
                &fixture,
                fixture.reply_id,
                "save_note",
                1,
                Some("worth keeping"),
            ),
        )
        .await
        .expect("the control runs");
        assert!(!result.message.is_empty());
        let written = std::fs::read_to_string(fixture.workspace.join("kept.md")).unwrap();
        assert_eq!(written, "Hello there.\nworth keeping\n\n");

        let events = invocations(&fixture).await;
        assert_eq!(events.len(), 1);
        let event = &events[0];
        assert_eq!(event.session_id, Some(fixture.session_id));
        assert_eq!(event.entity_id, "reply-notes");
        assert_eq!(event.metadata["outcome"], "succeeded");
        assert_eq!(event.metadata["control"], "save_note");
        assert_eq!(event.metadata["revision"], 1);
        assert_eq!(event.metadata["message_id"], fixture.reply_id.to_string());
        assert_eq!(event.metadata["text"], "worth keeping");
        assert_eq!(event.metadata["message"], result.message);
        assert_eq!(event.metadata["tool_calls"][0]["tool"], "file_write");
        assert_eq!(event.metadata["tool_calls"][0]["status"], "success");
        assert_eq!(
            event.metadata["tool_calls"][0]["arguments"]["path"],
            "kept.md"
        );

        // The start and the call were on the record before they took effect.
        let all = fixture.storage.list_audit_events().await.unwrap();
        let of_kind = |kind: &str| {
            all.iter()
                .filter(|event| event.event_kind == kind)
                .collect::<Vec<_>>()
        };
        let started = of_kind("plugin_reply_control_started");
        assert_eq!(started.len(), 1);
        assert_eq!(
            started[0].metadata["invocation_id"],
            event.metadata["invocation_id"]
        );
        assert_eq!(started[0].metadata["text"], "worth keeping");
        let intents = of_kind("plugin_reply_control_call");
        assert_eq!(intents.len(), 1);
        assert_eq!(intents[0].metadata["tool"], "file_write");
        assert_eq!(intents[0].metadata["arguments"]["path"], "kept.md");
        assert_eq!(
            intents[0].metadata["call_id"],
            event.metadata["tool_calls"][0]["call_id"]
        );

        let settings_saved = fixture
            .storage
            .list_audit_events()
            .await
            .unwrap()
            .into_iter()
            .find(|event| {
                event.event_kind == "configuration_change" && event.entity_kind == "plugin_settings"
            })
            .expect("the save is recorded");
        assert_eq!(settings_saved.entity_kind, "plugin_settings");
        assert_eq!(settings_saved.entity_id, "reply-notes/notes");
        let prior = &settings_saved.metadata["prior_state"];
        let new = &settings_saved.metadata["new_state"];
        assert_eq!(prior["values"], "defaults");
        assert_eq!(prior["label"], "Reply notes");
        assert_eq!(prior["fields"]["destination"]["label"], "Notes file");
        assert_eq!(prior["fields"]["destination"]["value"], "reply-notes.md");
        assert_eq!(new["values"], "saved");
        assert_eq!(new["fields"]["destination"]["value"], "kept.md");
    }

    /// A handler's failure is recorded as the invocation's outcome, with the
    /// refused call, and reaches the caller as a failure.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_refused_call_fails_the_control_and_is_recorded() {
        let fixture = fixture().await;
        save_destination(&fixture, "/etc/swage-reply-notes.md").await;
        let (events, mut listened) = tokio::sync::mpsc::unbounded_channel();
        fixture
            .state
            .listen_to_session(fixture.session_id, events)
            .await;
        let state = fixture.state.clone();
        let call = call(&fixture, fixture.reply_id, "save_note", 1, None);
        let pressed = tokio::spawn(async move { invoke(&state, call).await });
        let (approval_id, _, _, _) = next_question(&mut listened).await;
        answer_question(
            &fixture,
            approval_id,
            swage_protocol::client::approval::ApprovalDecisionValue::Rejected,
            swage_protocol::client::question::AnswerScope::Once,
        )
        .await;
        let error = pressed
            .await
            .unwrap()
            .expect_err("a location the person declines is refused");
        assert!(matches!(error, ReplyControlError::Failed(_)), "{error}");
        assert!(!std::path::Path::new("/etc/swage-reply-notes.md").exists());
        let events = invocations(&fixture).await;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].metadata["outcome"], "failed");
        assert_eq!(events[0].metadata["tool_calls"][0]["status"], "error");
        assert!(events[0].metadata["error"].as_str().is_some());
    }

    /// A call reaching a location outside the session asks the person
    /// about the location, as a turn's call would, after asking about the
    /// tool itself where it needs approval: allowing the tool for the
    /// conversation answers for no location. The call runs once both are
    /// allowed.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_location_outside_the_session_is_asked_about_and_reached_once_allowed() {
        let fixture = fixture_with(
            swage_storage::fixtures::FIXTURE_AGENT_ID,
            swage_config::ResolvedConfig::default(),
            |_| async {},
        )
        .await;
        let outside = tempfile::tempdir().unwrap();
        let destination = outside.path().join("notes.md");
        save_destination(&fixture, destination.to_str().unwrap()).await;
        let (events, mut listened) = tokio::sync::mpsc::unbounded_channel();
        fixture
            .state
            .listen_to_session(fixture.session_id, events)
            .await;
        let state = fixture.state.clone();
        let call = call(&fixture, fixture.reply_id, "save_note", 1, None);
        let pressed = tokio::spawn(async move { invoke(&state, call).await });
        let (approval_id, _, subject, _) = next_question(&mut listened).await;
        assert!(
            matches!(&subject, QuestionSubject::ToolCall { tool } if tool == "file_write"),
            "{subject:?}"
        );
        answer_question(
            &fixture,
            approval_id,
            swage_protocol::client::approval::ApprovalDecisionValue::Approved,
            swage_protocol::client::question::AnswerScope::Session,
        )
        .await;
        let (approval_id, owner, subject, tool_name) = next_question(&mut listened).await;
        assert!(
            matches!(
                owner,
                swage_protocol::client::question::QuestionOwner::ReplyAction(_)
            ),
            "{owner:?}"
        );
        let QuestionSubject::Location { path, .. } = &subject else {
            panic!("the question is about the location: {subject:?}");
        };
        assert!(
            destination.starts_with(path),
            "{path} covers {}",
            destination.display()
        );
        assert_eq!(tool_name.as_deref(), Some("file_write"));
        assert!(
            !destination.exists(),
            "nothing is written before the answer"
        );
        answer_question(
            &fixture,
            approval_id,
            swage_protocol::client::approval::ApprovalDecisionValue::Approved,
            swage_protocol::client::question::AnswerScope::Once,
        )
        .await;
        pressed
            .await
            .unwrap()
            .expect("the allowed location is reached");
        assert!(
            std::fs::read_to_string(&destination)
                .unwrap()
                .contains("Hello there.")
        );
    }

    /// What does not fit the reply or the control is refused before the
    /// plugin runs, and nothing is recorded as an invocation.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_control_that_does_not_fit_is_refused_before_it_runs() {
        let fixture = fixture().await;
        let refused =
            |result: Result<ReplyControlResult, ReplyControlError>| result.expect_err("refused");
        assert!(matches!(
            refused(
                invoke(
                    &fixture.state,
                    call(&fixture, fixture.request_id, "count", 1, None)
                )
                .await
            ),
            ReplyControlError::Refused(_)
        ));
        assert!(matches!(
            refused(
                invoke(
                    &fixture.state,
                    call(&fixture, fixture.reply_id, "count", 1, Some("x"))
                )
                .await
            ),
            ReplyControlError::Refused(_)
        ));
        assert!(matches!(
            refused(
                invoke(
                    &fixture.state,
                    call(&fixture, fixture.reply_id, "count", 2, None)
                )
                .await
            ),
            ReplyControlError::Stale(_)
        ));
        assert!(matches!(
            refused(
                invoke(
                    &fixture.state,
                    call(&fixture, fixture.reply_id, "missing", 1, None)
                )
                .await
            ),
            ReplyControlError::Refused(_)
        ));
        assert!(matches!(
            refused(
                invoke(
                    &fixture.state,
                    call(&fixture, Uuid::new_v4(), "count", 1, None)
                )
                .await
            ),
            ReplyControlError::NotFound(..)
        ));
        let topic = fixture.storage.general_scope().await.unwrap();
        fixture
            .state
            .plugins
            .set_enablement("reply-notes", Some(topic.id), false, None)
            .await
            .unwrap();
        assert!(matches!(
            refused(
                invoke(
                    &fixture.state,
                    call(&fixture, fixture.reply_id, "count", 1, None)
                )
                .await
            ),
            ReplyControlError::Refused(_)
        ));
        assert!(invocations(&fixture).await.is_empty());

        fixture
            .state
            .plugins
            .set_enablement("reply-notes", Some(topic.id), true, None)
            .await
            .unwrap();
        let counted = invoke(
            &fixture.state,
            call(&fixture, fixture.reply_id, "count", 1, None),
        )
        .await
        .expect("runs");
        assert_eq!(counted.message, "12");
    }
}

#[cfg(test)]
mod permission_tests {
    use super::tests::{
        Fixture, answer_question, call_for, fixture_for_agent, fixture_with, next_question,
    };
    use super::*;
    use swage_storage::model::NewAgentDefinition;
    use swage_storage::store::AgentDefinitionStore;

    /// The session agent's stored definition narrows a control's calls as
    /// it narrows the session's own: a tool it denies is refused, and
    /// nothing is written.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_tool_the_session_agent_denies_is_refused_to_the_control() {
        let fixture = fixture_for_agent("reader", |storage| async move {
            storage
                .upsert_agent_definition(NewAgentDefinition {
                    id: "reader".into(),
                    topic_id: None,
                    display_name: "Reader".into(),
                    description: "Reads, never writes.".into(),
                    instructions: String::new(),
                    model_id: None,
                    tool_permissions: Some(serde_json::json!({
                        "allow": ["*"],
                        "deny": ["file_write"],
                        "bundles": {},
                    })),
                    skills: Vec::new(),
                    output_schema: None,
                    output_max_retries: None,
                })
                .await
                .unwrap();
        })
        .await;
        let error = invoke(
            &fixture.state,
            call_for(&fixture, fixture.reply_id, "save_note", 1, None),
        )
        .await
        .expect_err("the denied write is refused");
        assert!(matches!(error, ReplyControlError::Failed(_)), "{error}");
        assert!(!fixture.workspace.join("reply-notes.md").exists());
    }

    /// A call the configuration puts to the person for approval is asked
    /// in the reply's conversation as the action's own question: pressing
    /// the control answers for no tool. A refusal runs nothing; an answer
    /// remembered for the conversation runs the call now and later ones
    /// without asking.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_call_that_needs_approval_asks_the_person_and_waits_for_the_answer() {
        use swage_protocol::client::approval::ApprovalDecisionValue;
        use swage_protocol::client::question::{AnswerScope, QuestionOwner};
        use swage_storage::{ApprovalStore, AuditStore};

        let fixture = fixture_with(
            swage_storage::fixtures::FIXTURE_AGENT_ID,
            swage_config::ResolvedConfig::default(),
            |_| async {},
        )
        .await;
        let (events, mut listened) = tokio::sync::mpsc::unbounded_channel();
        fixture
            .state
            .listen_to_session(fixture.session_id, events)
            .await;
        let press = |state: AppState, fixture_call: ReplyControlCall<'static>| {
            tokio::spawn(async move { invoke(&state, fixture_call).await })
        };
        let owned_call = |fixture: &Fixture| ReplyControlCall {
            session_id: fixture.session_id,
            message_id: fixture.reply_id,
            plugin: fixture.plugin,
            control: "save_note",
            request: InvokeReplyControlRequest {
                revision: 1,
                text: None,
            },
        };
        // Declined: nothing runs, and the action fails saying why.
        let pressed = press(fixture.state.clone(), owned_call(&fixture));
        let (approval_id, owner, _, tool_name) = next_question(&mut listened).await;
        assert_eq!(tool_name.as_deref(), Some("file_write"));
        let QuestionOwner::ReplyAction(action) = owner else {
            panic!("the question is the reply action's, not a turn's: {owner:?}");
        };
        assert_eq!(action.message_id, fixture.reply_id);
        let approval = fixture
            .storage
            .get_approval(approval_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(approval.owner, owner);
        answer_question(
            &fixture,
            approval_id,
            ApprovalDecisionValue::Rejected,
            AnswerScope::Once,
        )
        .await;
        let error = pressed
            .await
            .unwrap()
            .expect_err("a declined write fails the control");
        assert!(
            matches!(&error, ReplyControlError::Failed(message) if message.contains("declined")),
            "{error}"
        );
        assert!(!fixture.workspace.join("reply-notes.md").exists());

        // Allowed for the conversation: the write runs, and the next press
        // asks nothing.
        let pressed = press(fixture.state.clone(), owned_call(&fixture));
        let (approval_id, _, _, _) = next_question(&mut listened).await;
        answer_question(
            &fixture,
            approval_id,
            ApprovalDecisionValue::Approved,
            AnswerScope::Session,
        )
        .await;
        pressed.await.unwrap().expect("the allowed write runs");
        assert!(fixture.workspace.join("reply-notes.md").exists());
        invoke(&fixture.state, owned_call(&fixture))
            .await
            .expect("the remembered answer covers the next press");
        assert!(
            fixture.storage.list_all_pending().await.unwrap().is_empty(),
            "no further question was asked"
        );

        // Each question is on the record in the conversation, with its owner.
        let asked: Vec<_> = fixture
            .storage
            .list_audit_events()
            .await
            .unwrap()
            .into_iter()
            .filter(|event| event.event_kind == "question_asked")
            .collect();
        assert_eq!(asked.len(), 2);
        assert!(
            asked
                .iter()
                .all(|event| event.session_id == Some(fixture.session_id)
                    && event.metadata["reply_message_id"] == fixture.reply_id.to_string())
        );
    }
}

#[cfg(test)]
mod action_tests;
