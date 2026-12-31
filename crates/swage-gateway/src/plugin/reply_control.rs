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
mod fresh_reply;
pub(crate) use action::{ActionPythonHost, ReplyAction};

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;
use swage_core::{GatewayError, Role};
use swage_plugin::{HostCallFailure, InvocationContext, PluginError, PluginHost};
use swage_protocol::client::plugin::{
    InvokeOfferedReplyControlRequest, InvokeReplyControlRequest, OfferedReplyControl,
    ReplyControlOffers, ReplyControlOutcome,
};
use swage_protocol::client::question::ReplyActionRef;
use swage_protocol::device::{SerializableToolContext, ToolOutputLocation};
use swage_protocol::plugin::ReplyControlRequest;
use swage_protocol::plugin::isolate::ReplyControlInput;
use swage_storage::model::NewAuditEvent;
use swage_storage::store::ThreadStore;
use uuid::Uuid;

use super::{
    Execution, PluginService, PluginServiceError, ReplyControlTarget,
    function::{Function, FunctionBinding, FunctionKind, FunctionSelection},
};
use crate::config_change::RouteCaller;
use crate::state::AppState;
use crate::tool_executor::GatewayToolContext;
use crate::turn::{HandedOn, HandedWork};

/// The audit event that keeps a control's start, before its handler can act.
const STARTED_EVENT_KIND: &str = "plugin_reply_control_started";

/// The audit event that accounts for a control once it has ended, whose id is
/// the invocation's.
pub(crate) const INVOKED_EVENT_KIND: &str = "plugin_reply_control_invoked";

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
            PluginServiceError::TopicNotFound(topic) => Self::NotFound("topic", topic.to_string()),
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

impl ControlAdmission<'_> {
    /// The operation the control was run by, by its route's `operation_id`.
    fn operation(&self) -> &'static str {
        match self {
            Self::Private { .. } => "invoke_reply_control",
            Self::Offered { .. } => "invoke_offered_reply_control",
        }
    }
}

enum ControlAdmission<'a> {
    Private {
        plugin: &'a str,
        control: &'a str,
        revision: u32,
    },
    Offered {
        function: &'a str,
        binding: Uuid,
    },
}

async fn load_session(
    state: &AppState,
    id: Uuid,
) -> Result<swage_storage::Session, ReplyControlError> {
    state
        .storage
        .get_session(id)
        .await
        .map_err(|error| ReplyControlError::Internal(error.to_string()))?
        .ok_or_else(|| ReplyControlError::NotFound("conversation", id.to_string()))
}

fn function_id(function: &Function) -> String {
    match &function.private_to {
        Some(plugin) => format!("{plugin}/{}", function.name),
        None => function.kind.location(&function.name),
    }
}

impl FunctionBinding {
    fn reply_control(&self, plugins: &PluginService) -> Option<ReplyControlTarget> {
        self.resolve(plugins, |function, manifest, execution| {
            let Execution::Isolate(runtime) = execution else {
                return None;
            };
            let declaration = manifest
                .provides
                .reply_controls
                .iter()
                .find(|control| control.name == function.name)?;
            Some(ReplyControlTarget {
                revision: self.revision,
                declaration: declaration.clone(),
                runtime: Arc::clone(runtime),
                calls_tools: manifest.grants(swage_plugin::HostGrant::Tools),
            })
        })
    }

    fn reply_token(&self, plugins: &PluginService, session_id: Uuid, function: &str) -> Uuid {
        let identity = format!("{function}\0{}\0{}", self.owner, self.revision);
        crate::synthetic_id::synthetic_id(&plugins.reply_binding_key, session_id, &identity)
    }
}

pub async fn list_offered(
    state: &AppState,
    session_id: Uuid,
) -> Result<ReplyControlOffers, ReplyControlError> {
    let session = load_session(state, session_id).await?;
    let functions = state.plugins.scoped_functions(Some(session.topic_id));
    let mut controls = Vec::new();
    let candidates: Vec<_> = functions
        .functions()
        .filter(|function| function.kind == FunctionKind::ReplyControl)
        .cloned()
        .collect();
    if candidates.is_empty() {
        return Ok(ReplyControlOffers { controls });
    }
    let SessionConfig { config, .. } =
        session_config(state, &session, &HandedWork::BY_THE_PERSON).await?;
    for function in &candidates {
        if let Ok(FunctionSelection::Plugin(binding)) = functions
            .select(
                &state.plugins,
                state.storage.as_ref(),
                &config.experimentation,
                function,
                Some(session_id),
                None,
            )
            .await
            && let Some(target) = binding.reply_control(&state.plugins)
        {
            let function = function_id(function);
            controls.push(OfferedReplyControl {
                binding: binding.reply_token(&state.plugins, session_id, &function),
                function,
                control: target.declaration,
            });
        }
    }
    Ok(ReplyControlOffers { controls })
}

/// Invoke a package-private control on a stored assistant reply.
pub async fn invoke(
    state: &AppState,
    caller: &RouteCaller,
    call: ReplyControlCall<'_>,
) -> Result<ReplyControlOutcome, ReplyControlError> {
    invoke_control(
        state,
        caller,
        call.session_id,
        call.message_id,
        ControlAdmission::Private {
            plugin: call.plugin,
            control: call.control,
            revision: call.request.revision,
        },
        call.request.text,
    )
    .await
}

pub async fn invoke_offered(
    state: &AppState,
    caller: &RouteCaller,
    session_id: Uuid,
    message_id: Uuid,
    function: &str,
    request: InvokeOfferedReplyControlRequest,
) -> Result<ReplyControlOutcome, ReplyControlError> {
    invoke_control(
        state,
        caller,
        session_id,
        message_id,
        ControlAdmission::Offered {
            function,
            binding: request.binding,
        },
        request.text,
    )
    .await
}

/// Run a control on a reply. An agent's stands in for the person's
/// ([`crate::stand_in`]): before the control can act, it is recorded as that
/// agent's, and the agent's work is kept with it
/// ([`crate::work_behind`]), so whatever the control starts is known for
/// whose it is however the control ends and whoever is still waiting on it.
async fn invoke_control(
    state: &AppState,
    caller: &RouteCaller,
    session_id: Uuid,
    message_id: Uuid,
    admission: ControlAdmission<'_>,
    text: Option<String>,
) -> Result<ReplyControlOutcome, ReplyControlError> {
    let internal = |error: swage_core::StorageError| ReplyControlError::Internal(error.to_string());
    let authority_stop = tokio_util::sync::CancellationToken::new();
    let authority = state
        .session_authority
        .admit(session_id, authority_stop.clone())
        .await;
    let session = load_session(state, session_id).await?;
    let message_missing =
        || ReplyControlError::NotFound("message in this conversation", message_id.to_string());
    let message = state
        .storage
        .get_message(message_id)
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
    // What an agent runs in another conversation is held to what the agent
    // had, the fresh reply the control asks for included.
    let work = HandedWork {
        limits: caller.limits().await,
        behind: crate::work_behind::of_caller(state, caller)
            .await
            .map_err(|error| ReplyControlError::Internal(error.to_string()))?,
    };
    let (settled, browser) = session_config_with_browser(state, &session, &work).await?;
    let scope = SessionScope::build(state, &session, settled, browser).await;
    let operation = admission.operation();
    let (plugin, target) = match admission {
        ControlAdmission::Private {
            plugin,
            control,
            revision,
        } => (
            plugin.to_owned(),
            state
                .plugins
                .reply_control(plugin, control, revision, Some(session.topic_id))?,
        ),
        ControlAdmission::Offered { function, binding } => {
            let stale = || {
                ReplyControlError::Stale(
                "This reply control is no longer available as offered. Reload the conversation and try again.".to_owned(),
            )
            };
            let functions = state.plugins.scoped_functions(Some(session.topic_id));
            let candidate = functions
                .functions()
                .find(|candidate| {
                    candidate.kind == FunctionKind::ReplyControl
                        && function_id(candidate) == function
                })
                .ok_or_else(stale)?;
            let selected = functions
                .select(
                    &state.plugins,
                    state.storage.as_ref(),
                    &scope.config.experimentation,
                    candidate,
                    Some(session_id),
                    None,
                )
                .await?
                .into_plugin()
                .ok_or_else(stale)?;
            if selected.reply_token(&state.plugins, session_id, function) != binding {
                return Err(stale());
            }
            let target = selected.reply_control(&state.plugins).ok_or_else(stale)?;
            (selected.owner, target)
        }
    };
    let text = text.filter(|text| !text.trim().is_empty());
    if text.is_some() && target.declaration.text_label.is_none() {
        return Err(ReplyControlError::Refused(format!(
            "reply control '{}' takes no text",
            target.declaration.name
        )));
    }

    let conversation_position = if matches!(
        session.origin,
        swage_storage::SessionOrigin::MemoryCuration { .. }
    ) {
        None
    } else {
        Some(
            state
                .storage
                .conversation_position(message.thread_id, message.turn_id, Some(message.position))
                .await
                .map_err(internal)?,
        )
    };
    let action = Arc::new(ReplyAction::new(
        state
            .plugin_invocations
            .begin(&plugin, target.revision, Some(session.id))
            .map_err(|error| ReplyControlError::Refused(error.message))?,
        &message,
        &target.declaration.label,
        scope.agent_config.question_place.clone(),
        scope.config.runtime.hitl.clone(),
        scope.handed_on.clone(),
    ));
    let invocation_id = action.reference.invocation_id;
    let caller = caller.clone();
    let context = InvocationContext {
        session_id: session.id.to_string(),
        agent_id: session.agent_id.clone(),
        call_id: Some(invocation_id.to_string()),
        working_directory: scope.agent_config.working_directory.display().to_string(),
        conversation_position,
        reply_request: None,
    };
    let host = Arc::new(ReplyControlHost {
        calls_tools: target.calls_tools,
        completion_caller: super::completion::CompletionCaller {
            causes: work.behind.requested().to_vec(),
            kind: "reply_control",
            name: target.declaration.name.clone(),
            turn_id: None,
            parent_call_id: None,
        },
        state: state.clone(),
        session: session.clone(),
        scope,
        action: Arc::clone(&action),
        conversation_position,
        session_tools: tokio::sync::Mutex::new(None),
        model_refused: std::sync::atomic::AtomicBool::new(false),
    });
    let input = ReplyControlInput {
        message_id: message.id,
        content: message.content.clone(),
        text: text.clone(),
    };
    let control = target.declaration.name.clone();
    let state = state.clone();
    let session_id = session.id;
    let reply = message;
    // The action runs to its end and its account is written on a task of
    // its own: a person who leaves the page while the action waits on their
    // answer, or a dropped request, leaves the action and its record whole.
    // An agent's request is dropped only where the agent is stopped, and
    // what it set going in another conversation is stopped with it.
    let agent_stopped = tokio_util::sync::CancellationToken::new();
    let _stops_with_agent = caller.agent().map(|_| agent_stopped.clone().drop_guard());
    tokio::spawn(async move {
        let _admission = authority;
        // The invocation is on the record before the plugin can act, so an
        // action cut short — a gateway stopped mid-way — still left a trace.
        state
            .storage
            .create_audit_event(NewAuditEvent {
                id: Uuid::new_v4().to_string(),
                session_id: Some(session_id),
                entity_kind: "plugin".to_owned(),
                entity_id: plugin.clone(),
                event_kind: STARTED_EVENT_KIND.to_owned(),
                summary: format!(
                    "Reply control {} of plugin {} started on a reply",
                    control, plugin
                ),
                metadata: serde_json::json!({
                    "invocation_id": invocation_id,
                    "revision": target.revision,
                    "control": control,
                    "message_id": action.reference.message_id,
                    "thread_id": action.thread_id,
                    "reply_turn_id": action.reply_turn_id,
                    "conversation_position": conversation_position,
                    "text": text,
                }),
            })
            .await
            .map_err(|error| {
                ReplyControlError::Internal(format!(
                    "reply control '{}' was not run: its start could not be recorded ({error})",
                    control
                ))
            })?;
        record_agents(
            &state,
            &caller,
            operation,
            &work.behind,
            &action.reference,
            session_id,
            &plugin,
            &control,
        )
        .await?;
        let run = target.runtime.invoke_reply_control(
            &target.declaration,
            &input,
            &context,
            Arc::clone(&host) as Arc<dyn PluginHost>,
        );
        tokio::pin!(run);
        let outcome = tokio::select! {
            biased;
            () = authority_stop.cancelled() => {
                action.lifetime.interrupt("the session permission preset changed".to_owned());
                run.await
            }
            () = agent_stopped.cancelled() => {
                action.lifetime.interrupt("the agent that ran it was stopped".to_owned());
                run.await
            }
            outcome = &mut run => outcome,
        };
        let interruption = action.lifetime.finish().await;
        let interruption = match &outcome {
            Err(PluginError::Terminated(swage_plugin::Termination::Retired)) => {
                Some(super::call_interruption::REMOVED)
            }
            _ => interruption,
        };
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
        // A fresh reply starts only after a handler that finished whole.
        let fresh_reply = match (&interruption, &outcome) {
            (None, Ok(result)) => match &result.fresh_reply {
                Some(asked) => {
                    let request = ReplyControlRequest {
                        plugin: plugin.clone(),
                        control: control.clone(),
                        reply: reply.id,
                        text: text.clone(),
                        data: asked.data.clone(),
                    };
                    Some(fresh_reply::start(&state, &session, &reply, request, asked, &work).await)
                }
                None => None,
            },
            _ => None,
        };
        let (outcome_name, detail) = match (&interruption, &outcome) {
            (Some(reason), _) => ("interrupted", serde_json::json!({ "error": reason })),
            (None, Ok(result)) => (
                // The person is shown a failure when the reply the handler
                // asked for could not start, and the record says the same.
                if matches!(fresh_reply, Some(Err(_))) {
                    "fresh_reply_not_started"
                } else {
                    "succeeded"
                },
                serde_json::json!({
                    "message": result.message,
                    "fresh_reply": result.fresh_reply.as_ref().map(|asked| {
                        match &fresh_reply {
                            Some(Ok(started)) => serde_json::json!({
                                "data": asked.data,
                                "thread_id": started.branch.child_thread_id,
                                "turn_id": started.turn_id,
                            }),
                            _ => serde_json::json!({
                                "data": asked.data,
                                "not_started": fresh_reply
                                    .as_ref()
                                    .and_then(|started| started.as_ref().err()),
                            }),
                        }
                    }),
                }),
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
        if let (None, Ok(result)) = (&interruption, &outcome)
            && let Some(asked) = &result.fresh_reply
            && !asked.on_step_failure.is_empty()
        {
            metadata["fresh_reply"]["on_step_failure"] = serde_json::json!(asked.on_step_failure);
        }
        let recorded = state
            .storage
            .create_audit_event(NewAuditEvent {
                id: invocation_id.to_string(),
                session_id: Some(session_id),
                entity_kind: "plugin".to_owned(),
                entity_id: plugin.clone(),
                event_kind: INVOKED_EVENT_KIND.to_owned(),
                summary: format!(
                    "Reply control {} of plugin {} {} on a reply",
                    control,
                    plugin,
                    outcome_account(outcome_name)
                ),
                metadata,
            })
            .await;
        if let Err(error) = recorded {
            return Err(ReplyControlError::Internal(format!(
                "reply control '{}' {} but recording it failed ({error}); \
                 what it did stands without a record",
                control,
                outcome_account(outcome_name)
            )));
        }
        if let Some(reason) = interruption {
            return Err(ReplyControlError::Failed(reason.to_owned()));
        }
        match outcome {
            Ok(result) => match fresh_reply {
                None => Ok(ReplyControlOutcome {
                    message: result.message,
                    started_reply: None,
                }),
                Some(Ok(started)) => Ok(ReplyControlOutcome {
                    message: result.message,
                    started_reply: Some(started),
                }),
                Some(Err(reason)) => Err(ReplyControlError::Failed(format!(
                    "{}\n\nThe fresh reply it asked for was not started: {reason}.",
                    result.message
                ))),
            },
            Err(PluginError::Terminated(termination)) => Err(ReplyControlError::Failed(
                super::call_interruption::terminated(termination),
            )),
            Err(error) => Err(match host.model_refusal() {
                Some(refusal) => ReplyControlError::Refused(refusal.to_owned()),
                None => ReplyControlError::Failed(error.to_string()),
            }),
        }
    })
    .await
    .map_err(|error| ReplyControlError::Internal(format!("the reply control stopped: {error}")))?
}

/// Record the ending of each reply control an agent ran that the gateway
/// stopped under, or whose ending could not be recorded: it is not running
/// now, and without an ending it would count for ever as behind whatever its
/// conversation does ([`crate::work_behind`]). Called at startup, before any
/// control can run. Answers with how many there were.
pub(crate) async fn end_unfinished(state: &AppState) -> Result<usize, swage_core::StorageError> {
    let of_kind = |entity_kind: Option<&str>, session_id, event_kind: &str| {
        state
            .storage
            .list_audit_events_filtered(swage_storage::AuditEventFilter {
                entity_kind: entity_kind.map(str::to_owned),
                session_id,
                event_kind: Some(event_kind.to_owned()),
                limit: usize::MAX,
                ..Default::default()
            })
    };
    // A conversation's records are read once however many controls it ran.
    let mut begun: HashMap<Option<Uuid>, Vec<String>> = HashMap::new();
    for event in of_kind(
        Some(crate::work_behind::REPLY_CONTROL),
        None,
        crate::work_behind::EVENT_KIND,
    )
    .await?
    {
        begun
            .entry(event.session_id)
            .or_default()
            .push(event.entity_id);
    }
    let mut ended = 0;
    for (session_id, mut unfinished) in begun {
        let finished: HashSet<String> = of_kind(None, session_id, INVOKED_EVENT_KIND)
            .await?
            .into_iter()
            .map(|event| event.id)
            .collect();
        unfinished.retain(|id| !finished.contains(id));
        if unfinished.is_empty() {
            continue;
        }
        for started in of_kind(None, session_id, STARTED_EVENT_KIND).await? {
            let Some(id) = started.metadata["invocation_id"]
                .as_str()
                .filter(|id| unfinished.iter().any(|unfinished| unfinished == id))
                .map(str::to_owned)
            else {
                continue;
            };
            let mut metadata = started.metadata;
            metadata["outcome"] = "interrupted".into();
            metadata["error"] =
                "the gateway stopped before the control's ending was recorded".into();
            state
                .storage
                .create_audit_event(NewAuditEvent {
                    id,
                    session_id,
                    entity_kind: "plugin".to_owned(),
                    entity_id: started.entity_id.clone(),
                    event_kind: INVOKED_EVENT_KIND.to_owned(),
                    summary: format!(
                        "Reply control {} of plugin {} interrupted on a reply",
                        metadata["control"].as_str().unwrap_or_default(),
                        started.entity_id
                    ),
                    metadata,
                })
                .await?;
            ended += 1;
        }
    }
    Ok(ended)
}

/// Record a control an agent is about to run as that agent's, with its work.
/// Nothing is recorded for the person.
async fn record_agents(
    state: &AppState,
    caller: &RouteCaller,
    operation: &'static str,
    work: &crate::work_behind::Behind,
    invocation: &ReplyActionRef,
    session_id: Uuid,
    plugin: &str,
    control: &str,
) -> Result<(), ReplyControlError> {
    let not_run = |error: String| {
        ReplyControlError::Internal(format!(
            "reply control '{control}' was not run: whose work it is could not be recorded \
             ({error})"
        ))
    };
    crate::work_behind::keep(
        state,
        Some(session_id),
        crate::work_behind::REPLY_CONTROL,
        invocation.invocation_id,
        work,
    )
    .await
    .map_err(|error| not_run(error.to_string()))?;
    crate::stand_in::record(
        state,
        caller,
        crate::stand_in::Act {
            session_id: Some(session_id),
            outlasts_session: false,
            entity_kind: "message",
            entity_id: invocation.message_id.to_string(),
            action: operation,
            summary: format!(
                "{} ran the reply control {plugin}/{control}",
                caller.author()
            ),
            detail: serde_json::json!({
                "control": format!("{plugin}/{control}"),
                "invocation_id": invocation.invocation_id,
            }),
        },
    )
    .await
    .map_err(|error| not_run(error.message().to_owned()))
}

/// A control's recorded outcome as the audit summary and a failed record's
/// error tell it.
fn outcome_account(outcome_name: &str) -> &str {
    match outcome_name {
        "fresh_reply_not_started" => "finished without starting the fresh reply it asked for",
        other => other,
    }
}

/// Where the reply's session works: its topic, the configuration a turn of
/// it runs under, and the agent configuration with its workspace.
struct SessionScope {
    browser: Arc<crate::browser::BrowserTurn>,
    topic: swage_storage::model::Topic,
    config: swage_config::ResolvedConfig,
    /// Why the conversation has no model to answer a completion, when its
    /// model has gone: a control that calls none still runs.
    model_refusal: Option<String>,
    agent_config: swage_agent::AgentConfig,
    handed_on: Option<HandedOn>,
}

/// The configuration a turn of the session runs under, and why its model
/// cannot serve a completion when it cannot.
struct SessionConfig {
    topic: swage_storage::Topic,
    config: swage_config::ResolvedConfig,
    model_refusal: Option<String>,
    schedule_id: Option<Uuid>,
    /// The limits of the agent that runs the control, where one does.
    handed_on: Option<HandedOn>,
}

/// A failure to settle the session's configuration as the caller sees it:
/// a configuration the person can mend is a refusal, not a server fault.
fn configuration_error(error: GatewayError) -> ReplyControlError {
    match error {
        GatewayError::ValidationError(message) | GatewayError::ConfigError(message) => {
            ReplyControlError::Refused(message)
        }
        other => ReplyControlError::Internal(other.to_string()),
    }
}

async fn session_config(
    state: &AppState,
    session: &swage_storage::Session,
    work: &HandedWork,
) -> Result<SessionConfig, ReplyControlError> {
    let topic = state
        .topic_store
        .get(session.topic_id)
        .await
        .map_err(|error| ReplyControlError::Internal(error.to_string()))?
        .ok_or_else(|| ReplyControlError::NotFound("topic", session.topic_id.to_string()))?;
    // The configuration a turn of the session runs under: the file
    // layers, the session agent's stored definition, and every bound a
    // dispatching context placed on it, so a control's calls are held to
    // the grants and denials the session's own calls meet. One an agent runs
    // is held to that agent's limits too.
    let (mut config, _, handed_on) =
        crate::turn::resolve_turn_config_within(state, &topic.location(), session, None, work)
            .await
            .map_err(configuration_error)?;
    crate::turn::restore_session_model(state, &mut config, session)
        .await
        .map_err(configuration_error)?;
    // A conversation whose model has gone keeps that model as its default,
    // so nothing the control does falls back to another model; only a
    // completion it asks for is refused.
    let (config, model_refusal) = match crate::turn::conversation_model_config(
        config.clone(),
        session,
        crate::turn::ModelUse::ReplyControl,
    ) {
        Ok(config) => (config, None),
        Err(GatewayError::ValidationError(refusal)) => (
            crate::turn::effective_session_config(config, session.selected_model_id.as_deref()),
            Some(refusal),
        ),
        Err(error) => return Err(configuration_error(error)),
    };
    Ok(SessionConfig {
        schedule_id: work.behind.schedule_id,
        topic,
        config,
        model_refusal,
        handed_on,
    })
}

async fn session_config_with_browser(
    state: &AppState,
    session: &swage_storage::Session,
    work: &HandedWork,
) -> Result<(SessionConfig, Arc<crate::browser::BrowserTurn>), ReplyControlError> {
    let _settings = state.config_updates.lock().await;
    let settled = session_config(state, session, work).await?;
    let browser = state
        .browser_runtime
        .for_turn(session.id.to_string(), &settled.config)
        .await
        .map_err(|error| ReplyControlError::Internal(error.to_string()))?;
    Ok((settled, Arc::new(browser)))
}

impl SessionScope {
    #[cfg(test)]
    async fn resolve(
        state: &AppState,
        session: &swage_storage::Session,
    ) -> Result<Self, ReplyControlError> {
        let (settled, browser) =
            session_config_with_browser(state, session, &HandedWork::BY_THE_PERSON).await?;
        Ok(Self::build(state, session, settled, browser).await)
    }

    async fn build(
        state: &AppState,
        session: &swage_storage::Session,
        settled: SessionConfig,
        browser: Arc<crate::browser::BrowserTurn>,
    ) -> Self {
        let SessionConfig {
            schedule_id,
            topic,
            config,
            model_refusal,
            handed_on,
        } = settled;
        let place = crate::question::session_question_place(session, &topic, schedule_id);
        let (mut agent_config, _) = crate::turn::build_agent_config_for_topic_workspace(
            state,
            session.agent_id.clone(),
            &config,
            session.metadata.as_ref(),
            &topic,
            session.id,
            session.active_workspace_attachment_id,
            &crate::question::SessionAnswers::load_at(state, &place).await,
            handed_on.as_ref(),
        )
        .await;
        agent_config.question_place = place;
        Self {
            browser,
            topic,
            config,
            model_refusal,
            agent_config,
            handed_on,
        }
    }
}

/// The session's tools as a reply control reaches them: the dispatcher a
/// turn of the session would be given, and the context its calls run under.
struct SessionTools {
    build: crate::turn::GatewayDispatcherBuild,
    context: GatewayToolContext,
}

/// The host a reply control's handler runs under: the reply session's
/// tools, built on the first call, the session's model under the plugin's
/// grant, and the log.
struct ReplyControlHost {
    calls_tools: bool,
    completion_caller: super::completion::CompletionCaller,
    state: AppState,
    session: swage_storage::model::Session,
    scope: SessionScope,
    action: Arc<ReplyAction>,
    /// The target reply's position, which a plugin tool reached through a
    /// tool the control calls (a `python_execute` program's nested call)
    /// sees as well.
    conversation_position: Option<swage_protocol::plugin::ConversationPosition>,
    session_tools: tokio::sync::Mutex<Option<SessionTools>>,
    /// Set when a call on the conversation's model was refused, so a
    /// handler that fails on that refusal is answered as a refusal the
    /// person can mend rather than as the control's fault.
    model_refused: std::sync::atomic::AtomicBool,
}

impl ReplyControlHost {
    /// Why the control's call on the conversation's model was refused, when
    /// it made one that was.
    fn model_refusal(&self) -> Option<&str> {
        self.model_refused
            .load(std::sync::atomic::Ordering::Relaxed)
            .then_some(self.scope.model_refusal.as_deref())
            .flatten()
    }

    /// Refuse a call on the conversation's model when the model has gone.
    fn conversation_model_offered(&self) -> Result<(), HostCallFailure> {
        let Some(refusal) = &self.scope.model_refusal else {
            return Ok(());
        };
        self.model_refused
            .store(true, std::sync::atomic::Ordering::Relaxed);
        Err(HostCallFailure {
            name: "HostUnavailableError".into(),
            message: refusal.clone(),
        })
    }

    /// Build the session's dispatcher as a turn of the session would have
    /// it, under the session's own topic, agent and workspace.
    async fn session_tools(&self) -> Result<SessionTools, String> {
        let state = &self.state;
        let SessionScope {
            browser,
            topic,
            config,
            agent_config,
            handed_on,
            ..
        } = &self.scope;
        // Model-turn tool events have no place in the reply's finished stream.
        let (ws_tx, _) = tokio::sync::mpsc::unbounded_channel();
        // No `tool_call` hook: that point sees the model's calls, and a
        // plugin's own call waiting on a hook served by the same isolate
        // would wait on itself.
        let build = crate::turn::build_gateway_dispatcher(
            state,
            crate::turn::GatewayDispatcherRequest {
                place: Some(&agent_config.question_place),
                admission: None,
                tool_surface: None,
                browser: Some(Arc::clone(browser)),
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
                conversation_position: self.conversation_position,
                handed_on: handed_on.clone(),
            },
        )
        .await
        .map_err(|error| error.to_string())?;
        // The session's active skills, as a turn of the session would
        // load them, so a control's calls read their folders as the
        // session's own calls do.
        match crate::turn::load_active_skills_for_agent(
            state,
            self.session.id,
            &topic.location(),
            &agent_config.agent_id,
            Some(crate::turn::resolve_swage_root(state)),
            &config.declared_skills,
            &[],
        )
        .await
        {
            Ok(skills) => build.set_active_skills(state, &skills),
            Err(error) => {
                crate::turn::shutdown_sandbox_guard(
                    &build.sandbox_guard,
                    "failed to shut down a reply control's sandbox",
                )
                .await;
                return Err(error);
            }
        }
        if let Err(error) = crate::turn::record_build_audit(
            state,
            &build.isolation,
            "plugin reply control",
            crate::turn::BuildAuditOwner::session(self.session.id),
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
            file_reader: None,
            write_limits: None,
            agent_id: agent_config.agent_id.clone(),
            session_id: self.session.id.to_string(),
            working_directory: agent_config.working_directory.clone(),
            allowed_paths: agent_config.standing_paths(),
            tool_output_directory: agent_config
                .tool_output_directory
                .clone()
                .map(|directory| ToolOutputLocation { directory }),
            user_info: None,
            call_id: None,
            tool_call_record_id: None,
            turn_id: None,
            result_images_carried: None,
        };
        let context = GatewayToolContext::new(&context, ws_tx, Arc::clone(&state.storage))
            .with_app_state(Some(state.clone()))
            .for_reply_action(Arc::clone(&self.action))
            .with_questions(Some(Arc::new(action::ReplyActionQuestions {
                state: state.clone(),
                action: Arc::clone(&self.action),
                agent_id: agent_config.agent_id.clone(),
            })));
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
        admission: swage_tool::admission::Admission,
        stop: swage_tool::call_stop::CallStop,
        name: &str,
        arguments: &Value,
    ) -> Result<swage_tool::output::ToolOutput, action::DispatchFailure> {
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
            ).into());
        }
        if !self.calls_tools {
            return Err(refuse(
                "HostCapabilityError",
                "this plugin was not granted 'tools'".to_owned(),
            )
            .into());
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
        self.action
            .dispatch_asking(
                &self.state,
                &tools.build.dispatcher,
                tools
                    .context
                    .clone()
                    .with_call_id(call_id)
                    .with_call_admission(admission)
                    .with_call_stop(stop),
                name,
                arguments.clone(),
                None,
            )
            .await
    }
}

#[async_trait]
impl PluginHost for ReplyControlHost {
    async fn call_tool(&self, name: &str, arguments: Value) -> Result<Value, HostCallFailure> {
        self.action
            .call(
                &self.state.storage,
                None,
                name,
                &arguments,
                |id, admission, stop| self.dispatch_tool(id, admission, stop, name, &arguments),
            )
            .await
    }

    async fn complete(&self, request: Value) -> Result<Value, HostCallFailure> {
        // A completion that names its own model needs none of the
        // conversation's.
        if request.get("model").is_none_or(Value::is_null) {
            self.conversation_model_offered()?;
        }
        super::completion::complete(
            &self.state,
            Arc::new(self.scope.config.clone()),
            &self.action.lifetime,
            &self.completion_caller,
            None,
            request,
        )
        .await
    }

    async fn model(
        &self,
    ) -> Result<swage_protocol::plugin::isolate::SessionModel, HostCallFailure> {
        self.conversation_model_offered()?;
        self.scope
            .config
            .session_model()
            .ok_or_else(|| HostCallFailure {
                name: "HostUnavailableError".into(),
                message: "the conversation's model is not a configured catalogue model".into(),
            })
    }

    async fn read_secret(&self, name: &str) -> Result<String, HostCallFailure> {
        super::secrets::read_secret(&self.state.storage, &self.action.lifetime, name).await
    }

    fn log(&self, message: &str) {
        tracing::info!(plugin = %self.action.lifetime.plugin, "{message}");
    }

    fn invocation_stop(&self) -> Option<tokio_util::sync::CancellationToken> {
        Some(self.action.lifetime.execution_token())
    }
}

#[cfg(test)]
mod completion_tests;
#[cfg(test)]
mod fresh_reply_tests;
#[cfg(test)]
mod secret_tests;
#[cfg(test)]
mod settings_tests;
#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::config_change::ConfigChangeCaller;
    use crate::tool::ToolDispatcher;
    use swage_protocol::client::conversation::MessageOrigin;
    use swage_protocol::client::plugin::{
        PluginSettingValue, PluginSettingsEdit::Set, SavePluginSettingsSection,
    };
    use swage_protocol::client::question::QuestionSubject;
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
        config.runtime.tools.permissions.require_approval.clear();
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
        Box::pin(fixture_with_package(
            agent_id,
            config,
            Package {
                name: "reply-notes",
                manifest: NOTES_MANIFEST,
                script: NOTES_SCRIPT,
                tools: Vec::new(),
            },
            |storage| prepare(Arc::clone(storage)),
        ))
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
    /// its sandbox off and `file_write` on its approval list, so a write
    /// asks the person, with `package` installed and enabled.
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
        config.runtime.tools.permissions.require_approval.push(
            swage_config::RequireApprovalEntry::Simple("file_write".into()),
        );
        let state = AppState::new_with_config_root(
            Arc::clone(&storage) as Arc<dyn Storage>,
            Arc::clone(&storage) as Arc<dyn TopicStore>,
            Arc::new(crate::test_support::MockProvider::new(Vec::new())),
            config,
            ToolDispatcher::allow_all(package.tools),
            None,
            dir.path().to_path_buf(),
        );
        state.replace_tool_dispatcher(crate::startup::build_tool_dispatcher(
            &state.config,
            state.storage.clone(),
        ));
        // As the gateway starts, so that no yes given later is taken for one
        // given before these settings.
        crate::security_settings::record_install_settings_in_force(&state)
            .await
            .unwrap();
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
            origin,
            agent_id: session.agent_id.clone(),
            ..swage_storage::fixtures::new_message(thread.id, role, content, position)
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
    pub(super) async fn remember_tool(fixture: &Fixture, tool: &str) {
        use swage_protocol::client::question::{QuestionSubject, RememberedAnswer, RememberedFor};
        use swage_storage::ApprovalStore;

        fixture
            .storage
            .remember_answer(
                RememberedAnswer {
                    subject: QuestionSubject::ToolCall {
                        tool: tool.to_owned(),
                        action: None,
                    },
                    remembered_for: RememberedFor::Session {
                        session_id: fixture.session_id,
                    },
                    leaves_out: Vec::new(),
                },
                None,
            )
            .await
            .unwrap();
    }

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
                alternative: None,
                decision,
                scope,
                reason: None,
            },
        )
        .await
        .expect("the answer is taken");
    }

    /// Saves `destination` as the notes plugin's notes file.
    #[tokio::test(flavor = "multi_thread")]
    async fn reply_control_routes_offer_one_function_and_recheck_the_selected_revision() {
        use axum::{
            body::{Body, to_bytes},
            http::{Request, StatusCode},
        };
        use tower::ServiceExt;

        let fixture = fixture().await;
        let state = &fixture.state;
        let session = fixture
            .storage
            .get_session(fixture.session_id)
            .await
            .unwrap()
            .unwrap();
        let install =
            |name: &'static str, label: &'static str, message: &'static str| async move {
                let source = tempfile::tempdir().unwrap();
                std::fs::write(
                    source.path().join("plugin.toml"),
                    format!(
                        r#"
                name = "{name}"
                version = "1"
                description = "Reply control fixture."
                script = "plugin.js"
                variant_of = ["reply_controls.clip"]
                [[provides.reply_controls]]
                name = "clip"
                label = "{label}"
            "#
                    ),
                )
                .unwrap();
                std::fs::write(source.path().join("plugin.js"), format!(
                r#"swage.provide.replyControl("clip", () => ({{ message: "{message}" }}));"#,
            )).unwrap();
                state.plugins.install(source.path(), &[], None).await
            };
        install("clipping-a", "Clip", "Clipped A").await.unwrap();
        install("clipping-b", "Clip", "Clipped B").await.unwrap();
        assert!(
            install("clipping-conflict", "Another label", "Refused")
                .await
                .is_err()
        );
        state
            .plugins
            .set_enablement("clipping-a", None, true, None)
            .await
            .unwrap();
        state
            .plugins
            .set_enablement("clipping-b", Some(session.topic_id), true, None)
            .await
            .unwrap();
        state
            .runtime_config
            .write()
            .unwrap()
            .experimentation
            .locations
            .insert(
                "reply_controls.clip".into(),
                swage_config::model::ExperimentLocationConfig {
                    enabled: true,
                    forced_variant: Some("clipping-b".into()),
                },
            );

        let router = crate::server::build_router(state.clone());
        let request = |method, uri: String, body: Body| {
            let router = router.clone();
            async move {
                let response = router
                    .oneshot(
                        Request::builder()
                            .method(method)
                            .uri(uri)
                            .header("content-type", "application/json")
                            .body(body)
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                let status = response.status();
                let bytes = to_bytes(response.into_body(), 128_000).await.unwrap();
                (status, serde_json::from_slice::<Value>(&bytes).unwrap())
            }
        };
        let list_path = format!("/api/conversations/{}/reply-controls", session.id);
        let list = || async {
            let (status, body) = request("GET", list_path.clone(), Body::empty()).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert!(!body.to_string().contains("clipping-b"), "{body}");
            let offers: ReplyControlOffers = serde_json::from_value(body).unwrap();
            offers
                .controls
                .into_iter()
                .filter(|offer| offer.function == "reply_controls.clip")
                .collect::<Vec<_>>()
        };
        let invoke = |binding| {
            request(
                "POST",
                format!(
                    "/api/conversations/{}/messages/{}/reply-controls/reply_controls.clip",
                    session.id, fixture.reply_id,
                ),
                Body::from(serde_json::json!({"binding": binding}).to_string()),
            )
        };
        let (first, concurrent) = tokio::join!(list(), list());
        assert_eq!(first, concurrent);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].control.label, "Clip");
        let (status, body) = invoke(first[0].binding).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["message"], "Clipped B");

        install("clipping-b", "Clip", "Clipped B again")
            .await
            .unwrap();
        assert_eq!(invoke(first[0].binding).await.0, StatusCode::CONFLICT);
        let current = list().await;
        assert_ne!(first[0].binding, current[0].binding);
        let (status, body) = invoke(current[0].binding).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["message"], "Clipped B again");

        state
            .plugins
            .set_enablement("clipping-b", Some(session.topic_id), false, None)
            .await
            .unwrap();
        assert_eq!(invoke(current[0].binding).await.0, StatusCode::CONFLICT);
        assert!(list().await.is_empty());
        let draws: Vec<_> = fixture
            .storage
            .list_audit_events_by_session(session.id)
            .await
            .unwrap()
            .into_iter()
            .filter(|event| {
                event.event_kind == "variant_selected" && event.entity_id == "reply_controls.clip"
            })
            .collect();
        assert_eq!(draws.len(), 1);
        assert_eq!(draws[0].metadata["variant"], "clipping-b");
        let actions = invocations(&fixture).await;
        let clips: Vec<_> = actions
            .iter()
            .filter(|event| event.entity_id == "clipping-b")
            .collect();
        assert_eq!(clips.len(), 2);
        assert!(clips.iter().any(|event| event.metadata["revision"] == 1));
        assert!(clips.iter().any(|event| event.metadata["revision"] == 2));
    }

    async fn save_destination(fixture: &Fixture, destination: &str) {
        fixture
            .state
            .plugins
            .save_settings_section(
                "reply-notes",
                "notes",
                None,
                &swage_config::ResolvedConfig::default(),
                &Default::default(),
                SavePluginSettingsSection {
                    baseline: None,
                    revision: 1,
                    values: Set(BTreeMap::from([(
                        "destination".to_owned(),
                        PluginSettingValue::Text(destination.to_owned()),
                    )])),
                    store_as_sent: Vec::new(),
                },
                ConfigChangeCaller::OPERATOR_HTTP,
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

    #[tokio::test(flavor = "multi_thread")]
    async fn removing_the_plugin_reports_why_a_waiting_reply_control_stopped() {
        use tokio::time::{Duration, timeout};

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
        let state = fixture.state.clone();
        let session_id = fixture.session_id;
        let message_id = fixture.reply_id;
        let invocation = tokio::spawn(async move {
            invoke(
                &state,
                &RouteCaller::default(),
                ReplyControlCall {
                    session_id,
                    message_id,
                    plugin: "reply-notes",
                    control: "save_note",
                    request: InvokeReplyControlRequest {
                        revision: 1,
                        text: None,
                    },
                },
            )
            .await
        });
        let (_, _, _, tool) = next_question(&mut listened).await;
        assert_eq!(tool.as_deref(), Some("file_write"));

        timeout(
            Duration::from_secs(10),
            crate::handlers::plugins::remove_plugin(
                axum::extract::State(fixture.state.clone()),
                crate::config_change::RouteCaller::default(),
                crate::error::Path(fixture.plugin.to_owned()),
            ),
        )
        .await
        .unwrap()
        .unwrap();
        let outcome = timeout(Duration::from_secs(10), invocation)
            .await
            .unwrap()
            .unwrap();
        let wording = super::super::call_interruption::REMOVED;
        assert!(
            matches!(outcome, Err(ReplyControlError::Failed(ref message)) if message == wording),
            "{outcome:?}"
        );
        let audit = invocations(&fixture).await;
        assert_eq!(audit[0].metadata["outcome"], "interrupted");
        assert_eq!(audit[0].metadata["error"], wording);
        assert!(!fixture.workspace.join("reply-notes.md").exists());
    }

    /// The documented consumer end to end: the saved destination reaches the
    /// handler, its write runs through the session's tools into the
    /// session's workspace, and the invocation is recorded with its call.
    #[tokio::test(flavor = "multi_thread")]
    async fn save_to_notes_appends_the_reply_to_the_saved_destination_and_is_recorded() {
        let fixture = fixture().await;
        remember_tool(&fixture, "file_write").await;
        let saved = fixture
            .state
            .plugins
            .save_settings_section(
                "reply-notes",
                "notes",
                None,
                &swage_config::ResolvedConfig::default(),
                &Default::default(),
                SavePluginSettingsSection {
                    baseline: None,
                    revision: 1,
                    values: Set(BTreeMap::from([(
                        "destination".to_owned(),
                        PluginSettingValue::Text("kept.md".to_owned()),
                    )])),
                    store_as_sent: Vec::new(),
                },
                ConfigChangeCaller::OPERATOR_HTTP,
            )
            .await
            .expect("saves");
        assert_eq!(saved.revision, 1);

        let result = invoke(
            &fixture.state,
            &RouteCaller::default(),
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
        let pressed =
            tokio::spawn(async move { invoke(&state, &RouteCaller::default(), call).await });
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
        let pressed =
            tokio::spawn(async move { invoke(&state, &RouteCaller::default(), call).await });
        // One question asks for the write and for where it reaches.
        let (approval_id, owner, subject, tool_name) = next_question(&mut listened).await;
        assert!(
            matches!(
                owner,
                swage_protocol::client::question::QuestionOwner::ReplyAction(_)
            ),
            "{owner:?}"
        );
        assert!(
            matches!(&subject, QuestionSubject::ToolCall { tool, .. } if tool == "file_write"),
            "{subject:?}"
        );
        let asked = swage_storage::ApprovalStore::get_approval(&*fixture.storage, approval_id);
        let prompt = asked.await.unwrap().unwrap().prompt;
        let asks = prompt.split("\n\n").next().unwrap();
        assert!(asks.contains(outside.path().to_str().unwrap()), "{prompt}");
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
            |result: Result<ReplyControlOutcome, ReplyControlError>| result.expect_err("refused");
        assert!(matches!(
            refused(
                invoke(
                    &fixture.state,
                    &RouteCaller::default(),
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
                    &RouteCaller::default(),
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
                    &RouteCaller::default(),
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
                    &RouteCaller::default(),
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
                    &RouteCaller::default(),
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
                    &RouteCaller::default(),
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
            &RouteCaller::default(),
            call(&fixture, fixture.reply_id, "count", 1, None),
        )
        .await
        .expect("runs");
        assert_eq!(counted.message, "12");
    }

    /// A conversation whose model has gone still offers and runs a control
    /// that calls no model.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_control_that_calls_no_model_runs_after_the_model_has_gone() {
        let fixture = fixture().await;
        fixture
            .storage
            .set_session_selected_model(fixture.session_id, Some("gone".into()))
            .await
            .unwrap();

        let offered = list_offered(&fixture.state, fixture.session_id)
            .await
            .expect("controls are offered");
        assert!(!offered.controls.is_empty());
        let counted = invoke(
            &fixture.state,
            &RouteCaller::default(),
            call(&fixture, fixture.reply_id, "count", 1, None),
        )
        .await
        .expect("runs without the model");
        assert_eq!(counted.message, "12");
    }

    #[test]
    fn a_configuration_the_person_can_mend_is_a_refusal() {
        assert!(matches!(
            configuration_error(GatewayError::ValidationError("model".into())),
            ReplyControlError::Refused(_)
        ));
        assert!(matches!(
            configuration_error(GatewayError::ConfigError("scope file".into())),
            ReplyControlError::Refused(_)
        ));
        assert!(matches!(
            configuration_error(GatewayError::RuntimeError("store".into())),
            ReplyControlError::Internal(_)
        ));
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
                    light_work: false,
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
            &RouteCaller::default(),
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
            tokio::spawn(async move { invoke(&state, &RouteCaller::default(), fixture_call).await })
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
        invoke(
            &fixture.state,
            &RouteCaller::default(),
            owned_call(&fixture),
        )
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
                    && event.metadata["owner"]["reply_action"]["message_id"]
                        == fixture.reply_id.to_string())
        );
    }
}

#[cfg(test)]
mod action_tests;
