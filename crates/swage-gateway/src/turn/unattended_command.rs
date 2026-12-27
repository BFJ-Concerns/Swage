//! One shell command run as an agent would run it, with no turn and no model
//! behind it: what a schedule's script is.
//!
//! Nothing here decides what the command may do. The configuration, the
//! folder, the sandbox, the hooks and the permissions are resolved where a
//! turn of the same agent resolves them, and the command goes to the
//! dispatcher as that agent's own `shell` call. What the person allowed the
//! schedule's runs is allowed its script. The command has no conversation to
//! put a question in and no agent to repeat a call, so one that needs a yes
//! nobody has given does not run, and says what to ask for.

use std::path::PathBuf;

use serde_json::{Value, json};
use swage_core::{PermissionDeniedReason, ToolError};
use swage_protocol::client::permission::PermissionPreset;
use swage_protocol::client::question::{QuestionKind, QuestionPlace};
use swage_protocol::client::resource::Resource;
use swage_protocol::device::{SerializableToolContext, ToolOutputLocation};
use swage_tool::call_stop::CallStop;

use super::configuration::worker_placement_path;
use super::{
    AgentConfig, AppState, Arc, BuildAuditOwner, BuildAuditSubject, CancellationToken,
    GatewayDispatcherRequest, GatewayError, ResolvedToolRoot, Uuid,
    build_agent_config_for_topic_workspace, build_gateway_dispatcher_for_unattended_execution,
    load_active_skills_for_agent, load_agent_config, mpsc, reauthorise_worker_placement_for_turn,
    resolve_swage_root, resolve_turn_admission_config, shutdown_sandbox_guard,
};
use crate::question::SessionAnswers;
use crate::tool_executor::GatewayToolContext;
use crate::work_behind::Behind;

/// Where a command runs, and whose it is.
pub(crate) enum CommandPlace {
    /// In a conversation, as its agent and under its own permissions.
    Session(Uuid),
    /// In a topic with no conversation, as one of its agents. `folder` names
    /// the managed folder that stands in for a conversation's own: the
    /// command's working folder where the topic has no workspace, and the
    /// same one each time for the same id.
    Topic {
        topic_id: Uuid,
        agent_id: String,
        folder: Uuid,
    },
}

pub(crate) struct UnattendedCommand<'a> {
    /// The command, as `sh` reads it.
    pub(crate) command: &'a str,
    /// How long it may run; the agent's own shell limit where absent.
    pub(crate) timeout_secs: Option<u64>,
    /// What the audit trail names as having asked for it.
    pub(crate) asked_for_by: BuildAuditSubject,
    /// The work it is part of, whose permission presets hold it.
    pub(crate) behind: &'a Behind,
    /// The schedule whose script it is, for what the person allowed it.
    pub(crate) schedule_id: Uuid,
    /// What it is, as the audit trail says it.
    pub(crate) called: &'static str,
}

/// How a command came to its end.
#[derive(Debug)]
pub(crate) enum CommandEnding {
    /// It ran: the result the `shell` tool gave.
    Ran(Value),
    /// None of it ran, or nothing is known of how it ended, and why.
    NotRun(String),
    /// It was stopped and left no result.
    Stopped,
}

/// Everything resolved for a place before its command is built.
struct Resolved {
    topic: swage_storage::model::Topic,
    session: Option<swage_storage::Session>,
    /// What the call carries as its session's id: the conversation's own, or
    /// the id its managed folder is named by.
    folder: Uuid,
    config: swage_config::ResolvedConfig,
    agent_config: AgentConfig,
    /// Whose answers the command has.
    place: QuestionPlace,
}

/// Run `command` at `place` until it ends or `stop` is cancelled. An error
/// is one met before the command could be handed over.
pub(crate) async fn run_unattended_command(
    state: &AppState,
    place: CommandPlace,
    command: UnattendedCommand<'_>,
    stop: &CancellationToken,
) -> Result<CommandEnding, GatewayError> {
    // Admitted before the session is read, so a change to what the session
    // may do either is read here or stops the command.
    let admission = match &place {
        CommandPlace::Session(session_id) => Some(
            state
                .session_authority
                .admit(*session_id, stop.clone())
                .await,
        ),
        CommandPlace::Topic { .. } => None,
    };
    let Resolved {
        topic,
        session,
        folder,
        config,
        mut agent_config,
        place,
    } = resolve(state, place, &command).await?;
    let session_id = session.as_ref().map(|session| session.id);
    // Reviewed as a call the person attends is, so that one waiting for a yes
    // comes back as the question instead of running.
    agent_config.approval_prompts_enabled = true;

    // Nothing listens: the command's record is its caller's to keep.
    let (ws_tx, _) = mpsc::unbounded_channel();
    let build = crate::model_calls::checking_for(
        session_id
            .into_iter()
            .chain(command.behind.requested().iter().copied()),
        build_gateway_dispatcher_for_unattended_execution(
            state,
            GatewayDispatcherRequest {
                place: Some(&place),
                admission: admission.clone(),
                tool_surface: None,
                browser: None,
                config: &config,
                agent_config: &agent_config,
                session_metadata: session
                    .as_ref()
                    .and_then(|session| session.metadata.as_ref()),
                topic_id: Some(topic.id),
                active_workspace_attachment_id: session
                    .as_ref()
                    .and_then(|session| session.active_workspace_attachment_id),
                ws_tx: ws_tx.clone(),
                session_id,
                turn_id: None,
                call_hook: None,
                conversation_position: None,
            },
            command.called,
            BuildAuditOwner {
                session_id,
                subject: command.asked_for_by,
            },
        ),
    )
    .await?;

    let ending: Result<CommandEnding, GatewayError> = async {
        if let Some(session_id) = session_id {
            let skills = load_active_skills_for_agent(
                state,
                session_id,
                &topic.location(),
                &agent_config.agent_id,
                Some(resolve_swage_root(state)),
                &config.declared_skills,
                &[],
            )
            .await
            .map_err(GatewayError::ConfigError)?;
            build.set_active_skills(state, &skills);
        }
        if stop.is_cancelled() {
            return Ok(CommandEnding::Stopped);
        }
        let mut arguments = json!({ "command": command.command });
        if let Some(seconds) = command.timeout_secs {
            arguments["timeout_secs"] = json!(seconds);
        }
        let call_stop = CallStop::default();
        let context = GatewayToolContext::new(
            &SerializableToolContext {
                agent_id: agent_config.agent_id.clone(),
                session_id: folder.to_string(),
                working_directory: agent_config.working_directory.clone(),
                allowed_paths: agent_config.allowed_paths.clone(),
                tool_output_directory: agent_config
                    .tool_output_directory
                    .clone()
                    .map(|directory| ToolOutputLocation { directory }),
                user_info: None,
                call_id: None,
                tool_call_record_id: None,
                turn_id: None,
            },
            ws_tx,
            Arc::clone(&state.storage),
        )
        .with_app_state(Some(state.clone()))
        .with_call_id(Uuid::new_v4().to_string())
        .with_call_stop(call_stop.clone());

        let dispatch = crate::tool::nested_tool_runtime::dispatch_on_behalf(
            &build.dispatcher,
            "shell",
            arguments,
            &context,
        );
        tokio::pin!(dispatch);
        let answer = tokio::select! {
            biased;
            answer = &mut dispatch => Some(answer),
            () = stop.cancelled() => match call_stop.raise() {
                Some(due) => tokio::time::timeout_at(due, &mut dispatch).await.ok(),
                None => None,
            },
        };
        Ok(match answer {
            Some(Ok(output)) => CommandEnding::Ran(output.result),
            Some(Err(_)) | None if stop.is_cancelled() => CommandEnding::Stopped,
            Some(Err(error)) => CommandEnding::NotRun(refusal_words(&error)),
            None => CommandEnding::Stopped,
        })
    }
    .await;
    shutdown_sandbox_guard(
        &build.sandbox_guard,
        "failed to shut down an unattended command's sandbox",
    )
    .await;
    ending
}

async fn resolve(
    state: &AppState,
    place: CommandPlace,
    command: &UnattendedCommand<'_>,
) -> Result<Resolved, GatewayError> {
    match place {
        CommandPlace::Session(session_id) => {
            let mut session = state
                .storage
                .get_session(session_id)
                .await?
                .ok_or(GatewayError::ConversationNotFound { id: session_id })?;
            reauthorise_worker_placement_for_turn(state, &mut session).await?;
            let topic = topic(state, session.topic_id).await?;
            let (config, _) = resolve_turn_admission_config(
                state,
                &topic.location(),
                &session,
                None,
                command.behind,
            )
            .await?;
            // As for a turn, the first use of a session settles its preset.
            if let Some(own) = session.permission_preset {
                record_if_held(state, Some(session.id), command, own, &config).await?;
            }
            let place = QuestionPlace {
                schedule_id: Some(command.schedule_id),
                ..crate::question::question_place(state, session.id).await?
            };
            let (mut agent_config, _) = build_agent_config_for_topic_workspace(
                state,
                session.agent_id.clone(),
                &config,
                session.metadata.as_ref(),
                &topic,
                session.id,
                session.active_workspace_attachment_id,
                &SessionAnswers::load_at(state, &place).await,
            )
            .await;
            if let Some(path) = worker_placement_path(session.metadata.as_ref()) {
                agent_config = in_placement(agent_config, path);
            }
            Ok(Resolved {
                topic,
                folder: session.id,
                session: Some(session),
                config,
                agent_config,
                place,
            })
        }
        CommandPlace::Topic {
            topic_id,
            agent_id,
            folder,
        } => {
            let topic = topic(state, topic_id).await?;
            let mut config =
                load_agent_config(state, &topic.location(), &agent_id, topic_id, None).await?;
            let own = config.permission_preset;
            config.permission_preset =
                crate::permission_preset::for_session_opened_by(state, own, command.behind).await?;
            record_if_held(state, None, command, own, &config).await?;
            let place = QuestionPlace {
                schedule_id: Some(command.schedule_id),
                ..crate::question::place_without_session(state, None, &topic, &agent_id, None)
                    .await?
            };
            let answers = SessionAnswers::load_at(state, &place).await;
            let (agent_config, _) = build_agent_config_for_topic_workspace(
                state, agent_id, &config, None, &topic, folder, None, &answers,
            )
            .await;
            Ok(Resolved {
                topic,
                session: None,
                folder,
                config,
                agent_config,
                place,
            })
        }
    }
}

/// Record that `command` runs under a narrower preset than its place's own.
async fn record_if_held(
    state: &AppState,
    session_id: Option<Uuid>,
    command: &UnattendedCommand<'_>,
    own: PermissionPreset,
    config: &swage_config::ResolvedConfig,
) -> Result<(), GatewayError> {
    if own == config.permission_preset {
        return Ok(());
    }
    let owner = BuildAuditOwner {
        session_id,
        subject: command.asked_for_by,
    };
    crate::permission_preset::record_held(state, owner, own, config.permission_preset).await
}

async fn topic(
    state: &AppState,
    topic_id: Uuid,
) -> Result<swage_storage::model::Topic, GatewayError> {
    state
        .topic_store
        .get(topic_id)
        .await?
        .ok_or(GatewayError::TopicNotFound { id: topic_id })
}

/// A placed worker's directory is its whole filesystem authority, as it is
/// for the worker's turns.
fn in_placement(agent_config: AgentConfig, path: PathBuf) -> AgentConfig {
    let root = ResolvedToolRoot::worker_placement(path);
    let mut agent_config =
        agent_config.with_tool_root(&root.path, vec![root.path.clone()], root.source);
    agent_config
        .remembered_answers
        .retain(|subject| subject.kind() != QuestionKind::Location);
    agent_config
}

/// Why a script did not run that waits for a yes to `act`, which is asked for
/// by `name`.
fn needs_a_yes(act: &str, name: &str) -> String {
    format!(
        "Its agent has to ask you before it may {act}, and you have not allowed this schedule \
         that. Ask an agent to say that the schedule's runs need `{name}`, then say yes to the \
         question Swage puts to you."
    )
}

/// Why a command did not run, for the person whose command it was.
fn refusal_words(error: &ToolError) -> String {
    match error {
        ToolError::ExecutionUncertain { source }
        | ToolError::BeforeExecution { source }
        | ToolError::AfterExecution { source } => refusal_words(source),
        ToolError::RequiresApproval { .. } => needs_a_yes("run a command", "tool:shell"),
        ToolError::RequiresLocationApproval { request } => {
            let place = Resource::folder(request.path.clone(), request.access);
            needs_a_yes(&format!("reach {}", request.path), &place.to_string())
        }
        ToolError::PermissionDenied { reason, .. } => match reason {
            PermissionDeniedReason::ReadOnlySession => {
                "Its agent may only read here, and a command can change things.".into()
            }
            PermissionDeniedReason::NotAllowed | PermissionDeniedReason::ExplicitlyDenied => {
                "Its agent is not allowed to run commands.".into()
            }
        },
        ToolError::NotFound { .. } => "Its agent has no shell to run it in.".into(),
        ToolError::Refused { reason, .. } => match reason {
            Some(reason) => format!("It was refused before it ran: {reason}"),
            None => "It was refused before it ran.".into(),
        },
        other => format!("It could not be run: {other}"),
    }
}
