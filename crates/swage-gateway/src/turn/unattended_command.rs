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

use serde_json::{Value, json};
use swage_core::{PermissionDeniedReason, ToolError};
use swage_protocol::client::permission::PermissionChoice;
use swage_protocol::client::question::QuestionPlace;
use swage_protocol::client::resource::{LackedResource, RefusedBecause, Resource, Standing};
use swage_protocol::device::{SerializableToolContext, ToolOutputLocation};
use swage_tool::call_stop::CallStop;
use swage_tool::run_access::NEEDS;

use super::access::{TurnAccess, tool_named};
use super::configuration::resolve_turn_tool_root;
use super::workspace::{WaitingFolders, worker_placement_within};
use super::{
    AgentConfig, AppState, Arc, BuildAuditOwner, BuildAuditSubject, CancellationToken,
    GatewayDispatcherRequest, GatewayError, HandedOn, HandedWork, TrustedWorkspacePolicy, Uuid,
    build_agent_config_for_topic_workspace, build_gateway_dispatcher_for_unattended_execution,
    load_active_skills_for_agent, load_agent_config, mpsc, reauthorise_worker_placement_for_turn,
    resolve_swage_root, resolve_turn_config_within, shutdown_sandbox_guard,
    worker_placement_metadata_present,
};
use crate::question::SessionAnswers;
use crate::tool_executor::GatewayToolContext;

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
    /// What it needs that its agent does not have, by name.
    pub(crate) needs: &'a [String],
    /// The schedule whose script it is, for what the person allowed it.
    pub(crate) schedule_id: Uuid,
    /// The run of it the command is part of, for the audit trail.
    pub(crate) schedule_run: Uuid,
    /// The work it is part of, whose limits hold it.
    pub(crate) work: &'a HandedWork,
    /// What it is, as the audit trail says it.
    pub(crate) called: &'static str,
}

impl UnattendedCommand<'_> {
    /// Whose record what is done for the command belongs to.
    fn audited_to(&self, session_id: Option<Uuid>) -> BuildAuditOwner {
        BuildAuditOwner {
            session_id,
            subject: BuildAuditSubject::ScheduleRun(self.schedule_run),
        }
    }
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
    /// How freely the place runs of itself; none for a session that has not
    /// settled it yet.
    own: Option<PermissionChoice>,
    handed_on: Option<HandedOn>,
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
        own,
        handed_on,
    } = resolve(state, place, &command).await?;
    let session_id = session.as_ref().map(|session| session.id);
    // Reviewed as a call the person attends is, so that one waiting for a yes
    // comes back as the question instead of running.
    agent_config.approval_prompts_enabled = true;

    // Nothing listens: the command's record is its caller's to keep.
    let (ws_tx, _) = mpsc::unbounded_channel();
    let build = Box::pin(crate::model_calls::checking_for(
        session_id
            .into_iter()
            .chain(command.work.behind.requested().iter().copied()),
        Box::pin(build_gateway_dispatcher_for_unattended_execution(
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
                handed_on,
            },
            command.called,
            command.audited_to(session_id),
        )),
    ))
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
        if !command.needs.is_empty() {
            arguments[NEEDS] = json!(command.needs);
        }
        // A yes to something for the schedule's runs is no yes to a change.
        let waits_for = match (config.ask_before_changes, own) {
            (false, _) => WaitsFor::AYes,
            (true, Some(own)) if own.ask_before_changes => WaitsFor::EachChange,
            (true, _) => WaitsFor::EachChangeOfItsMaker,
        };
        let call_stop = CallStop::default();
        let context = GatewayToolContext::new(
            &SerializableToolContext {
                file_reader: None,
                write_limits: None,
                agent_id: agent_config.agent_id.clone(),
                session_id: folder.to_string(),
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
            },
            ws_tx,
            Arc::clone(&state.storage),
        )
        .with_app_state(Some(state.clone()))
        .for_schedule_run(command.schedule_run)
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
            Some(Err(error)) => CommandEnding::NotRun(refusal_words(&error, waits_for)),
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

/// What the runs of the schedule `schedule_id` may use at `place` as things
/// stand, before any of them has begun.
pub(crate) async fn access_at(
    state: &AppState,
    place: CommandPlace,
    schedule_id: Uuid,
    work: &HandedWork,
) -> Result<TurnAccess, GatewayError> {
    let Configured {
        topic,
        session,
        agent_id,
        config,
        handed_on,
        ..
    } = configure(state, place, work).await?;
    let place = asked_at(session.as_ref(), &topic, &agent_id, schedule_id);
    Ok(TurnAccess::before_it_begins(
        state,
        config,
        agent_id,
        (topic.id, session.as_ref()),
        place,
        handed_on,
    ))
}

/// Where what an agent does there for the schedule `schedule_id` asks.
fn asked_at(
    session: Option<&swage_storage::Session>,
    topic: &swage_storage::model::Topic,
    agent_id: &str,
    schedule_id: Uuid,
) -> QuestionPlace {
    let schedule = Some(schedule_id);
    match session {
        Some(session) => crate::question::session_question_place(session, topic, schedule),
        None => crate::question::place_without_session(schedule, topic, agent_id, None),
    }
}

/// How an agent runs at a place, held to the limits of its work.
struct Configured {
    topic: swage_storage::model::Topic,
    session: Option<swage_storage::Session>,
    agent_id: String,
    folder: Uuid,
    /// How freely the place runs of itself; none for a session that has not
    /// settled it yet.
    own: Option<PermissionChoice>,
    config: swage_config::ResolvedConfig,
    handed_on: Option<HandedOn>,
}

async fn configure(
    state: &AppState,
    place: CommandPlace,
    work: &HandedWork,
) -> Result<Configured, GatewayError> {
    match place {
        CommandPlace::Session(session_id) => {
            let mut session = state
                .storage
                .get_session(session_id)
                .await?
                .ok_or(GatewayError::ConversationNotFound { id: session_id })?;
            reauthorise_worker_placement_for_turn(state, &mut session).await?;
            let topic = topic(state, session.topic_id).await?;
            let (config, _, handed_on) =
                resolve_turn_config_within(state, &topic.location(), &session, None, work).await?;
            Ok(Configured {
                topic,
                agent_id: session.agent_id.clone(),
                folder: session.id,
                // As for a turn, the first use of a session settles its preset.
                own: session.permission_choice(),
                session: Some(session),
                config,
                handed_on,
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
            let own = Some(config.permission_choice());
            let handed_on = work.take_up(state, None, &mut config).await?;
            Ok(Configured {
                topic,
                session: None,
                agent_id,
                folder,
                own,
                config,
                handed_on,
            })
        }
    }
}

async fn resolve(
    state: &AppState,
    place: CommandPlace,
    command: &UnattendedCommand<'_>,
) -> Result<Resolved, GatewayError> {
    let Configured {
        topic,
        mut session,
        agent_id,
        folder,
        own,
        config,
        handed_on,
    } = configure(state, place, command.work).await?;
    let place = asked_at(session.as_ref(), &topic, &agent_id, command.schedule_id);
    if let Some(own) = own {
        let audited_to = command.audited_to(session.as_ref().map(|session| session.id));
        record_held(state, audited_to, own, &config).await?;
    }
    let (mut agent_config, _) = build_agent_config_for_topic_workspace(
        state,
        agent_id,
        &config,
        session
            .as_ref()
            .and_then(|session| session.metadata.as_ref()),
        &topic,
        folder,
        session
            .as_ref()
            .and_then(|session| session.active_workspace_attachment_id),
        &SessionAnswers::load_at(state, &place).await,
        handed_on.as_ref(),
    )
    .await;
    if let Some(session) = &mut session
        && worker_placement_metadata_present(session.metadata.as_ref())
    {
        // Its directory, or its own folder where the work may not have
        // that, and never a folder of the topic's.
        let placement = worker_placement_within(
            session.metadata.as_mut(),
            handed_on.as_ref(),
            // A placed worker takes no folder from a yes.
            &WaitingFolders::of(&config, []),
        );
        let (root, _) = resolve_turn_tool_root(
            &state.config_root,
            &TrustedWorkspacePolicy::default(),
            &topic.location(),
            session,
            placement,
        );
        agent_config = super::configuration::place_worker(agent_config, &root);
    }
    Ok(Resolved {
        topic,
        session,
        folder,
        config,
        agent_config,
        place,
        own,
        handed_on,
    })
}

/// Record that a command runs under less than its place does, where it does.
async fn record_held(
    state: &AppState,
    owner: BuildAuditOwner,
    own: PermissionChoice,
    config: &swage_config::ResolvedConfig,
) -> Result<(), GatewayError> {
    crate::permission_preset::record_held(state, owner, own, config.permission_choice()).await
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

/// Why a script did not run that waits for a yes to `act`, which is asked for
/// by `name`.
fn needs_a_yes(act: &str, name: &str) -> String {
    format!(
        "Its agent has to ask you before it may {act}, and you have not allowed this schedule \
         that. Ask an agent to say that the schedule's runs need `{name}`, then say yes to the \
         question Swage puts to you."
    )
}

/// What a script waits for that its agent has to ask to run.
#[derive(Clone, Copy)]
enum WaitsFor {
    /// A yes to the shell, which can be given to the schedule beforehand.
    AYes,
    /// A yes to each change as it is made, by how its agent runs.
    EachChange,
    /// The same, by how whoever made the schedule ran.
    EachChangeOfItsMaker,
}

fn has_to_ask_to_run(waits_for: WaitsFor) -> String {
    const NEVER: &str = "It can't run while its agent has to ask before each change: nobody is \
                         asked during a script, and a yes given beforehand does not count.";
    match waits_for {
        WaitsFor::AYes => needs_a_yes("run a command", &tool_named("shell").to_string()),
        WaitsFor::EachChange => format!(
            "{NEVER} To let it run, untick “Ask me before it changes anything” where the agent works."
        ),
        WaitsFor::EachChangeOfItsMaker => format!(
            "{NEVER} That comes from the conversation the schedule was made in. To let it run, \
             untick “Ask me before it changes anything” there, then edit the schedule yourself."
        ),
    }
}

const NOT_ALLOWED: &str = "Its agent is not allowed to run commands.";
/// Why a command did not run, for the person whose command it was.
fn refusal_words(error: &ToolError, waits_for: WaitsFor) -> String {
    match error {
        ToolError::ExecutionUncertain { source }
        | ToolError::BeforeExecution { source }
        | ToolError::AfterExecution { source } => refusal_words(source, waits_for),
        ToolError::RequiresApproval { .. } => has_to_ask_to_run(waits_for),
        ToolError::RequiresLocationApproval { request } => {
            let place = Resource::folder(request.path.clone(), request.access);
            needs_a_yes(&format!("reach {}", request.path), &place.to_string())
        }
        ToolError::PermissionDenied {
            reason: PermissionDeniedReason::NotAllowed | PermissionDeniedReason::ExplicitlyDenied,
            ..
        } => NOT_ALLOWED.into(),
        ToolError::ResourceRefused { refusal, .. } => {
            let shell = tool_named("shell").to_string();
            match refusal.lacks.iter().find(|lacked| lacked.name == shell) {
                Some(lacked) if lacked.standing == Standing::MustAsk => {
                    has_to_ask_to_run(waits_for)
                }
                Some(_) => NOT_ALLOWED.into(),
                None => refusal
                    .lacks
                    .iter()
                    .map(need_words)
                    .collect::<Vec<_>>()
                    .join(" "),
            }
        }
        ToolError::NotFound { .. } => "Its agent has no shell to run it in.".into(),
        ToolError::Refused { reason, .. } => match reason {
            Some(reason) => format!("It was refused before it ran: {reason}"),
            None => "It was refused before it ran.".into(),
        },
        other => format!("It could not be run: {other}"),
    }
}

/// Why what a command named among its needs could not be had, so that none of
/// the command ran.
fn need_words(lacked: &LackedResource) -> String {
    let name = &lacked.name;
    match (lacked.because, lacked.standing) {
        (Some(RefusedBecause::NotFound), _) => {
            format!("It needs {name}, and there is nothing here by that name.")
        }
        (Some(RefusedBecause::NotOffered), _) => {
            format!("It needs {name}, which cannot be had by naming it.")
        }
        (_, Standing::MustAsk) => needs_a_yes(&format!("have {name}"), name),
        _ => format!("It needs {name}, which its agent is not allowed."),
    }
}
