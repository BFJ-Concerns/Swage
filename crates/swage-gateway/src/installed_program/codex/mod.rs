//! Codex, driven over the App Server protocol it speaks to editors.
//!
//! One process of it serves every turn, kept by [`swage_codex`], on the home
//! folder and sign-in the provider names for it. Each conversation is a
//! thread of that process. Codex's own tools for commands and files cannot
//! all be told to stand down, so what the session allows is put to it as its
//! sandbox and its approval policy ([`confinement`]), and what it asks leave
//! for comes to the turn ([`requests`]).

mod calls;
mod confinement;
mod items;
mod limits;
mod requests;
mod steering;
mod turns;
mod whole_machine;
mod work;

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use futures::stream::FuturesUnordered;
use serde_json::{Value, json};
use swage_agent::context::TurnExecutionContext;
use swage_agent::{AgentError, HostedTurn};
use swage_codex::{
    AppServerClient, ClientError, DynamicToolSpec, ServerEvent, SupervisorError, ThreadEvent,
    ThreadEvents,
};
use swage_protocol::client::provider_signin::{
    ProviderAccount, ProviderAccountKind, ProviderSignInState, ProviderSignInStatus, SignInMethod,
    StartProviderSignInRequest, StartProviderSignInResponse,
};
use swage_protocol::client::settings::{DiscoveredModel, ListedCapabilities};
use tokio::sync::{Mutex, mpsc, watch};

use self::calls::{By, Call, ModelCalls};
use self::confinement::{APPROVALS_REVIEWER, Confinement, PROFILE};
use self::turns::{CodexTurns, GoesOn, NotStarted, why};
use self::work::Work;
use super::process::Launcher;
use super::program::{Failure, Heard, Program, Task, Worker, count};
use super::requests::{COMMAND_TOOL, Caller, EDIT_TOOL, WRITE_TOOL};
use super::{CallsOf, ProgramTurn, account, record_audit};
use crate::completion_record::turn_cost::TurnCosts;
use crate::state::{AppState, codex_app_server};
use crate::turn::GrantedReach;

/// Holds an access token that Codex uses in place of its sign-in.
const ACCESS_TOKEN_VARIABLE: &str = "CODEX_ACCESS_TOKEN";

/// How long a turn that is ending waits to be told that what it cut off has
/// stopped. What Codex has not said by then is recorded as not known.
const STOP_HEARD: Duration = Duration::from_secs(2);

/// How long Codex has, as the gateway shuts down, to answer that it stopped
/// before the record says that it may go on. The gateway is gone soon after.
const SHUTDOWN_HEARD: Duration = Duration::from_millis(150);

/// How long a turn Codex has not said it began is followed once the turn it
/// was for has ended.
const LATE_START: Duration = Duration::from_secs(10 * 60);

/// The process that serves Codex's turns, started as the provider says now. A
/// command or folder changed since the last one was started takes effect
/// here, once the tokens Codex keeps in the folder are among the values kept
/// out of records.
async fn client(state: &AppState) -> Result<AppServerClient, Failure> {
    conceal_access_token(state.installed_programs.as_ref());
    let wanted = codex_app_server(&state.active_config(), &state.config_root);
    let supervisor = &state.codex_supervisor;
    if supervisor.differs_from(&wanted).await {
        state
            .secret_manager
            .register_codex_auth_store(&wanted.state_dir)
            .await
            .map_err(|error| {
                Failure::NotReady(format!("its folder could not be taken up: {error}"))
            })?;
        state.secret_manager.refresh_registered_values().await;
        supervisor.reconfigure(wanted).await;
    }
    let running = supervisor
        .ensure_running()
        .await
        .map_err(|error| match error {
            SupervisorError::Folder { .. } => Failure::NotReady(error.to_string()),
            error => Failure::NotStarted(error.to_string()),
        })?;
    Ok(running.client)
}

/// Keep the access token Codex takes from the gateway's environment, where it
/// has one there, out of all that is shown and recorded.
fn conceal_access_token(launcher: &dyn Launcher) {
    if let Some(token) = launcher.variable(ACCESS_TOKEN_VARIABLE) {
        launcher.conceal(&token.to_string_lossy());
    }
}

/// [`client`], for what the person asks of Codex outside a turn.
async fn answering(state: &AppState) -> Result<AppServerClient, String> {
    let client = client(state).await;
    client.map_err(|failure| {
        account::without_keys(state, account::unanswered(Program::Codex, failure))
    })
}

pub async fn sign_in_state(state: &AppState) -> Result<ProviderSignInState, String> {
    let client = answering(state).await?;
    let secrets = Arc::clone(&state.secret_manager);
    // Only the caller's wait ends at the timeout or when Settings closes.
    // Follow the token file through the actual reply or disconnection.
    let limit = client.time_limit();
    secrets.hold_codex_tokens().await;
    let checking = tokio::spawn(async move {
        let _renewing = secrets.renewing_codex_tokens();
        let response = client
            .request_until_answered("account/read", json!({"refreshToken":true}))
            .await;
        secrets.hold_codex_tokens().await;
        response
    });
    let response = match tokio::time::timeout(limit, checking).await {
        Ok(result) => {
            result.map_err(|_| "Could not finish checking the Codex sign-in.".to_owned())?
        }
        Err(_) => Err(ClientError::Timeout {
            method: "account/read".to_owned(),
        }),
    };
    let response = match response {
        Ok(response) => response,
        Err(ClientError::Rpc { message, .. }) if is_authentication_error(&message) => {
            return Ok(ProviderSignInState {
                status: ProviderSignInStatus::Expired,
                account: None,
            });
        }
        Err(error) => return Err(account::without_keys(state, error.to_string())),
    };
    let account = response.get("account").filter(|value| !value.is_null());
    Ok(ProviderSignInState {
        status: if account.is_some() {
            ProviderSignInStatus::SignedIn
        } else {
            ProviderSignInStatus::SignedOut
        },
        account: account.map(|value| {
            let mut details = account_billed(value);
            let secrets = state.storage.registered_secret_values();
            secrets.mask_option(&mut details.email);
            secrets.mask_option(&mut details.plan);
            secrets.mask_option(&mut details.named);
            details
        }),
    })
}

/// What Codex's turns are billed to, from what it says it is signed in with.
/// An access token in `CODEX_ACCESS_TOKEN` stands in for its sign-in where the
/// gateway is started with one, and a key such as `OPENAI_API_KEY` is used for
/// nothing.
fn account_billed(account: &Value) -> ProviderAccount {
    let text = |key: &str| account[key].as_str().map(str::to_owned);
    let (kind, named) = match account["type"].as_str() {
        Some("chatgpt") => (ProviderAccountKind::Subscription, text("workspaceName")),
        Some("apiKey") => (ProviderAccountKind::ApiKey, None),
        Some("amazonBedrock") => (ProviderAccountKind::AmazonBedrock, None),
        Some("gcp") => (ProviderAccountKind::GoogleCloud, None),
        other => (ProviderAccountKind::OwnSetup, other.map(str::to_owned)),
    };
    ProviderAccount {
        kind,
        email: text("email"),
        plan: text("planType"),
        named,
    }
}

/// Every model Codex offers.
pub(super) async fn models(state: &AppState) -> Result<Vec<DiscoveredModel>, String> {
    let response = answering(state)
        .await?
        .request("model/list", json!({}))
        .await
        .map_err(|error| error.to_string())?;
    let models = response
        .get("data")
        .or_else(|| response.get("models"))
        .and_then(Value::as_array)
        .ok_or("the Codex App Server answered without a list of models")?;
    Ok(models
        .iter()
        .filter_map(|model| {
            Some(DiscoveredModel {
                id: model["id"].as_str()?.to_owned(),
                listed: ListedCapabilities {
                    name: model["displayName"].as_str().map(str::to_owned),
                    context_window: count(model, "contextWindow"),
                    ..ListedCapabilities::default()
                },
            })
        })
        .collect())
}

fn is_authentication_error(message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    message.contains("unauthorised")
        || message.contains("unauthorized")
        || message.contains("authentication")
        || message.contains("not logged in")
}

pub async fn start_sign_in(
    state: &AppState,
    request: StartProviderSignInRequest,
) -> Result<StartProviderSignInResponse, String> {
    let login_type = match request.method {
        SignInMethod::Browser => "chatgpt",
        SignInMethod::DeviceCode => "chatgptDeviceCode",
    };
    let client = answering(state).await?;
    let response = client
        .request("account/login/start", json!({"type":login_type}))
        .await
        .map_err(|error| account::without_keys(state, error.to_string()))?;
    let login_id = response
        .get("loginId")
        .and_then(Value::as_str)
        .ok_or("sign-in response omitted loginId")?
        .to_string();
    // Only this process can finish it.
    client.note_sign_in(&login_id);
    match request.method {
        SignInMethod::Browser => Ok(StartProviderSignInResponse::Browser {
            auth_url: response
                .get("authUrl")
                .and_then(Value::as_str)
                .ok_or("sign-in response omitted authUrl")?
                .to_string(),
            login_id,
        }),
        SignInMethod::DeviceCode => Ok(StartProviderSignInResponse::DeviceCode {
            verification_url: response
                .get("verificationUrl")
                .and_then(Value::as_str)
                .ok_or("sign-in response omitted verificationUrl")?
                .to_string(),
            user_code: response
                .get("userCode")
                .and_then(Value::as_str)
                .ok_or("sign-in response omitted userCode")?
                .to_string(),
            login_id,
        }),
    }
}

pub async fn sign_out(state: &AppState) -> Result<ProviderSignInState, String> {
    answering(state)
        .await?
        .request("account/logout", json!({}))
        .await
        .map_err(|error| account::without_keys(state, error.to_string()))?;
    Ok(ProviderSignInState {
        status: ProviderSignInStatus::SignedOut,
        account: None,
    })
}

/// Codex at a turn's work.
pub(super) struct Codex<'a> {
    state: &'a AppState,
    turn: &'a HostedTurn,
    /// What the turn's model calls are recorded under.
    calls: CallsOf,
    /// What the session's commands may reach on this machine, or none where
    /// they run on another.
    reach: Option<Arc<dyn GrantedReach>>,
    /// What Codex may do by itself, settled as the turn began: its sandbox
    /// cannot be changed while one of its turns runs.
    confinement: Arc<Confinement>,
    limits: limits::Limits,
    grants: watch::Receiver<u64>,
    /// The change of the grants the confinement was last found to allow for.
    judged: AtomicU64,
    turns: CodexTurns,
    /// The thread the turn works on, once one is open.
    thread: Mutex<Option<Thread>>,
    /// Whether the end of the turn has waited for Codex to stop, which it
    /// does once.
    waited: AtomicBool,
}

struct Thread {
    client: AppServerClient,
    id: String,
    /// What Codex said of the thread as it opened it.
    opened: Value,
    events: ThreadEvents,
    work: Work,
    steering: steering::Steering,
    /// What the turn's own model has said since it was last asked something.
    said: Option<Said>,
    /// The model calls Codex has told of.
    calls: ModelCalls,
    /// What Codex said of turns nobody knows of while it had yet to say
    /// whether it began one: they may be that one's, and are known for it
    /// once it says so.
    held: Vec<Arrived>,
    /// Whether Codex has been asked to stop, as far as its events have been
    /// taken in.
    stop_asked: bool,
    /// What has ended since then. Codex tells of what it stopped as of what
    /// failed by itself, so how each ended is known once it is known whether
    /// it stopped.
    ended_since: Vec<Heard>,
    /// Whether the turn has been told that an agent was cut off.
    said_cut_off: bool,
}

/// Something Codex said, and whether it had been asked to stop by then.
struct Arrived {
    notification: ServerEvent,
    since_stop: bool,
}

impl Thread {
    /// Take in everything Codex has said and nobody has heard yet, now that
    /// the turn answers it nothing more, and `tell` what that says of its
    /// work.
    fn catch_up(&mut self, turns: &CodexTurns, tell: &mut dyn FnMut(Heard)) {
        self.take_held(turns, tell);
        while let Some(event) = self.events.unread() {
            self.take(event, turns, tell);
        }
        self.take_held(turns, tell);
    }

    /// Take in one thing Codex said, as [`Self::catch_up`] does.
    fn take(&mut self, event: ThreadEvent, turns: &CodexTurns, tell: &mut dyn FnMut(Heard)) {
        // Asked first: a start answered meanwhile makes a turn known that was
        // not when this was looked at.
        let awaits_a_start = turns.awaits_a_start();
        self.take_held(turns, tell);
        match event {
            ThreadEvent::Notification(notification) => {
                turns.note(&notification);
                let ours = turns.include(&notification.params);
                let arrived = Arrived {
                    notification,
                    since_stop: self.stop_asked,
                };
                if awaits_a_start && !ours {
                    self.held.push(arrived);
                } else {
                    // How the turn ended is no news: it is being stopped, or
                    // has ended.
                    let _ = self.note(&arrived, turns, tell);
                }
            }
            ThreadEvent::Request(request) => self.client.refuse_stray(request),
            ThreadEvent::StopAsked => self.stop_asked = true,
        }
    }

    fn take_held(&mut self, turns: &CodexTurns, tell: &mut dyn FnMut(Heard)) {
        if turns.awaits_a_start() {
            return;
        }
        for arrived in std::mem::take(&mut self.held) {
            let _ = self.note(&arrived, turns, tell);
        }
    }

    /// Note what Codex said, where it is of one of these turns, and give how
    /// the one last asked for ended where it says that. An agent Codex
    /// started just now is stopped with the rest.
    fn note(
        &mut self,
        arrived: &Arrived,
        turns: &CodexTurns,
        tell: &mut dyn FnMut(Heard),
    ) -> Option<Result<(), Failure>> {
        let Arrived {
            notification,
            since_stop,
        } = arrived;
        turns.note(notification);
        let call = self.calls.note(notification, turns, *since_stop);
        let params = &notification.params;
        if !turns.include(params) {
            tracing::debug!(method = %notification.method, "ignoring a Codex notification of another turn");
            return None;
        }
        // Whichever of its agents did it.
        let told = self.work.note(notification);
        match told.and_then(|told| items::heard(&told, &self.id)) {
            Some(ended @ Heard::Did { .. }) if *since_stop => self.ended_since.push(ended),
            Some(Heard::Began(call)) if turns.is_asked_for(params) => {
                if let Some(said) = &mut self.said {
                    said.requested(Some(&call.id), tell);
                }
                tell(Heard::Began(call));
            }
            Some(heard) => tell(heard),
            None => {}
        }
        let mut replied = None;
        if let Some(Call { usage, by }) = call {
            match by {
                By::Agent { model } => tell(Heard::AgentCall { model, usage }),
                By::Reply => {
                    replied = Some(Heard::ModelCall {
                        usage,
                        finished: true,
                    });
                }
            }
        }
        let said = self.said.as_mut()?;
        if let Some(replied) = replied {
            said.served(tell);
            tell(replied);
        }
        if !turns.is_asked_for(params) {
            return None;
        }
        self.steering.note(notification, tell);
        said.hear(&notification.method, params, tell)
    }

    /// Take what has ended since Codex was asked to stop, as it is known to
    /// have ended.
    fn take_ended(&mut self, turns: &CodexTurns) -> Vec<Heard> {
        let ended = std::mem::take(&mut self.ended_since).into_iter();
        let ended = ended.map(|heard| {
            let stopped = matches!(&heard, Heard::Did { item, .. }
                if is_stopped(&item["codex_thread_id"], turns));
            items::ended_as_stopped(heard, stopped)
        });
        ended.collect()
    }

    /// [`Self::take_ended`], with what the end of the turn cut off and Codex
    /// has told no end of, and whether an agent was.
    fn take_rest(&mut self, turns: &CodexTurns) -> Vec<Heard> {
        let mut rest = self.take_ended(turns);
        let cut_off = self.work.take_unfinished();
        rest.extend(
            cut_off
                .iter()
                .map(|piece| items::cut_off(piece, &self.id, is_stopped(&piece.thread_id, turns))),
        );
        self.tell_of_a_cut_off(turns, &mut |heard| rest.push(heard));
        rest
    }

    /// Tell the turn, once, where an agent has been cut off, now that all
    /// that Codex has said is taken in.
    fn tell_of_a_cut_off(&mut self, turns: &CodexTurns, tell: &mut dyn FnMut(Heard)) {
        if turns.any_agent_cut_off() && !std::mem::replace(&mut self.said_cut_off, true) {
            tell(Heard::AgentCutOff);
        }
    }
}

/// Whether Codex has said that nothing goes on on `thread_id`.
fn is_stopped(thread_id: &Value, turns: &CodexTurns) -> bool {
    let thread_id = thread_id.as_str();
    thread_id.is_some_and(|thread_id| turns.are_stopped_on(thread_id))
}

/// Stop what goes on of `turns`, with whatever Codex starts meanwhile: what
/// it says is heard while it is being stopped, so an agent it has just
/// started is stopped at once too. Gives what goes on all the same, and
/// `tell`s what Codex told by then as it is heard: Swage may be gone before
/// Codex has stopped.
async fn stop_all(
    turns: &CodexTurns,
    thread: Option<&mut Thread>,
    tell: &mut (dyn FnMut(Heard) + Send),
) -> GoesOn {
    let Some(thread) = thread else {
        return turns.stop().await;
    };
    loop {
        {
            let mut stopping = turns.stop_apart();
            loop {
                tokio::select! {
                    _ = &mut stopping => break,
                    Some(event) = thread.events.recv() => {
                        thread.take(event, turns, tell);
                        thread.catch_up(turns, tell);
                        thread.tell_of_a_cut_off(turns, tell);
                    }
                }
            }
        }
        thread.catch_up(turns, tell);
        if !turns.any_unasked() {
            return turns.goes_on();
        }
    }
}

/// Take in all that Codex has told of a turn it may still go on with, for the
/// record of the turn it was for: nobody may be left to hear the rest.
fn take_for_the_record(
    turns: &CodexTurns,
    thread: Option<&mut Thread>,
    tell: &mut dyn FnMut(Heard),
) {
    if let Some(thread) = thread {
        thread.catch_up(turns, tell);
        for heard in thread.take_rest(turns) {
            tell(heard);
        }
    }
}

/// See to a turn that Codex had not said it began when the turn it was for
/// ended. Once Codex says so, it is stopped with whatever it started, and the
/// record of the turn it was for says what it did. `on_record` is what that
/// record says goes on.
async fn follow_late_start(
    state: AppState,
    mut calls: CallsOf,
    turns: CodexTurns,
    mut thread: Option<Thread>,
    on_record: GoesOn,
) {
    let execution = calls.execution;
    // What the turn it was for cost is not settled before this is.
    let _costs = TurnCosts::of(execution.turn_id);
    let (told, mut late) = mpsc::unbounded_channel();
    // As each is told: Swage may be gone before Codex has stopped.
    let recording = async {
        while let Some(heard) = late.recv().await {
            let heard = calls.keep(&state, heard).await;
            let Some((kind, item)) = heard.and_then(super::kept_as) else {
                continue;
            };
            let item = json!({ "program": "Codex", "item": item });
            let recorded = record_audit(
                &state.storage,
                &execution,
                "installed_program_item",
                &kind,
                item,
            );
            if let Err(error) = recorded.await {
                tracing::warn!(%error, "failed to record what Codex did after its turn ended");
            }
        }
    };
    let seeing_to_it = async {
        let mut tell = |heard| {
            let _ = told.send(heard);
        };
        let following = async {
            loop {
                turns.no_start_awaited().await;
                turns.ask_again_of_what_had_not_begun();
                stop_all(&turns, thread.as_mut(), &mut tell).await;
                if !turns.may_yet_start() {
                    return;
                }
            }
        };
        tokio::select! {
            biased;
            () = following => {}
            () = state.turn_endings_sealed.cancelled() => {}
            () = tokio::time::sleep(LATE_START) => {}
        }
        take_for_the_record(&turns, thread.as_mut(), &mut tell);
        drop(told);
        turns.goes_on()
    };
    let (goes_on, ()) = tokio::join!(seeing_to_it, recording);
    record_what_goes_on(&state, &execution, &on_record, &goes_on).await;
}

/// Have the record say what Codex did not stop and may still be at work, or
/// that nothing does after all, where that is not `on_record` already.
async fn record_what_goes_on(
    state: &AppState,
    execution: &TurnExecutionContext,
    on_record: &GoesOn,
    goes_on: &GoesOn,
) {
    if goes_on == on_record {
        return;
    }
    let (kind, summary) = if goes_on.is_empty() {
        (
            "installed_program_stopped",
            "Codex has stopped the work it had not stopped before",
        )
    } else {
        (
            "installed_program_not_stopped",
            "Codex did not say that it had stopped work it was asked to stop",
        )
    };
    let recorded = record_audit(
        &state.storage,
        execution,
        kind,
        summary,
        json!({
            "program": "Codex",
            "turns": goes_on.turns,
            "commands_on_threads": goes_on.commands_on,
            "may_have_started_a_turn": goes_on.may_have_started,
        }),
    )
    .await;
    if let Err(error) = recorded {
        tracing::warn!(%error, "failed to record whether Codex stopped");
    }
}

async fn confinement(
    turn: &HostedTurn,
    reach: Option<&dyn GrantedReach>,
) -> Result<Confinement, AgentError> {
    let sandbox = match reach {
        Some(reach) => Some(reach.reach().await.map_err(|error| {
            AgentError::InvalidConfig(format!(
                "what Codex may reach in this session could not be settled: {error}"
            ))
        })?),
        None => None,
    };
    let mut waiting = Vec::new();
    if let Some(reach) = reach {
        let access = reach.access();
        for tool in [COMMAND_TOOL, EDIT_TOOL, WRITE_TOOL] {
            if access.granted_tool_waits(tool).await {
                waiting.push(tool);
            }
        }
    }
    Confinement::of(turn, sandbox.as_ref(), |tool| waiting.contains(&tool))
}

/// Codex's own failures, in the turn's terms.
fn failure(message: String) -> Failure {
    if is_authentication_error(&message) {
        Failure::SignedOut
    } else {
        Failure::Failed(message)
    }
}

/// Refuse a thread Codex does not say runs under the session's permission
/// profile: a Codex that knows no profiles would run it under its own
/// defaults.
fn check_confined(opened: &Value) -> Result<(), Failure> {
    if opened.pointer("/activePermissionProfile/id") == Some(&PROFILE.into()) {
        return Ok(());
    }
    Err(Failure::Failed(
        "the installed Codex did not take the session's permissions, so its turn was not started. Update Codex"
            .to_owned(),
    ))
}

/// The session's tools Codex's model may call. One that asks first is
/// offered: the turn asks when it is called.
fn dynamic_tools(tools: &[Value]) -> Vec<DynamicToolSpec> {
    tools
        .iter()
        .filter_map(|definition| {
            Some(DynamicToolSpec::function(
                definition.get("name")?.as_str()?.to_string(),
                definition.get("description")?.as_str()?.to_string(),
                definition.get("parameters")?.clone(),
            ))
        })
        .collect()
}

impl<'a> Codex<'a> {
    pub(super) async fn of(
        state: &'a AppState,
        request: &'a ProgramTurn,
    ) -> Result<Self, AgentError> {
        // Read before the grants are, so that no change is missed.
        let grants = state.sandbox_grants.changes();
        let judged = AtomicU64::new(*grants.borrow());
        let confinement = Arc::new(confinement(&request.turn, request.reach.as_deref()).await?);
        Ok(Self {
            state,
            turn: &request.turn,
            calls: CallsOf::the(request),
            reach: request.reach.clone(),
            limits: limits::Limits::new(Arc::clone(&confinement)),
            confinement,
            grants,
            judged,
            turns: CodexTurns::new(state.storage.registered_secret_values()),
            thread: Mutex::default(),
            waited: AtomicBool::new(false),
        })
    }

    /// Resume the thread the task goes on with, or start one.
    ///
    /// A thread keeps the tools and settings it started with while Codex has
    /// it loaded, which is why it is gone on with only where they still
    /// match ([`Worker::opens_with`]). Only starting a thread asks for its
    /// raw events, and without them what its sandbox stopped is in no record
    /// ([`work`]), which is why one is gone on with only where the process
    /// that started it still runs ([`Worker::still_has`]).
    async fn open(&self, task: &Task<'_>) -> Result<Thread, Failure> {
        let client = client(self.state).await?;
        let mut params = json!({
            "config": self.confinement.config,
            "permissions": PROFILE,
            "approvalPolicy": self.confinement.approval_policy,
            "approvalsReviewer": APPROVALS_REVIEWER,
        });
        let method = match task.conversation {
            Some(conversation) => {
                params["threadId"] = conversation.into();
                "thread/resume"
            }
            None => {
                params["model"] = task.model.into();
                params["cwd"] = json!(task.directory);
                params["ephemeral"] = false.into();
                params["dynamicTools"] = json!(dynamic_tools(task.tools));
                params["experimentalRawEvents"] = true.into();
                "thread/start"
            }
        };
        let opened = client
            .request(method, params)
            .await
            .map_err(|error| failure(why(error)))?;
        check_confined(&opened)?;
        let id = task
            .conversation
            .or_else(|| {
                opened
                    .pointer("/thread/id")
                    .or_else(|| opened.get("threadId"))?
                    .as_str()
            })
            .ok_or_else(|| Failure::Failed("it named no conversation".to_owned()))?
            .to_owned();
        if task.conversation.is_none() {
            client.note_started(&id, opened.clone());
        }
        let events = client.subscribe_thread(&id);
        let calls = ModelCalls::on(&id, task.conversation.is_none());
        Ok(Thread {
            client,
            id,
            opened,
            events,
            work: Work::default(),
            steering: steering::Steering::default(),
            said: None,
            calls,
            held: Vec::new(),
            stop_asked: false,
            ended_since: Vec::new(),
            said_cut_off: false,
        })
    }

    /// Have the thread's model answer the prompt. Everything a turn has of
    /// its own goes with it, since the thread keeps what it began with: the
    /// model and the instructions of a conversation can both have changed.
    /// Codex adds the instructions to the thread only where they have.
    fn begin(&self, task: &Task<'_>, thread: &mut Thread) -> turns::Starting {
        let effort = task.effort.map(|effort| Value::from(effort.as_str()));
        // The level Codex is set up to give the thread's model. What it says
        // of a thread it goes on with is the level of the turn before.
        let set_up = thread
            .client
            .started_with(&thread.id)
            .filter(|started| started["model"] == task.model)
            .map(|started| started["reasoningEffort"].clone());
        let mut params = json!({
            "threadId": thread.id,
            "input": [{"type": "text", "text": task.prompt}],
            "approvalPolicy": self.confinement.approval_policy,
            "approvalsReviewer": APPROVALS_REVIEWER,
            "cwd": task.directory,
            "outputSchema": task.output_schema,
            "model": task.model,
            "collaborationMode": {
                "mode": "default",
                "settings": {
                    "model": task.model,
                    // This one outranks the turn's own `effort`, and stays
                    // with the thread until another is given: none has Codex
                    // give the model its own.
                    "reasoning_effort": effort.clone().or(set_up),
                    "developer_instructions": (!task.instructions.is_empty())
                        .then_some(task.instructions),
                },
            },
        });
        if let Some(effort) = effort {
            params["effort"] = effort;
        }
        thread.steering.begin(self.turn, &mut params);
        self.turns.start(&thread.client, &thread.id, params)
    }

    /// The error that ends the turn, where the session has lost something
    /// Codex still holds. Dropped before it has judged a change, it leaves
    /// the change to whoever asks next.
    async fn lost_access(&self) -> Option<AgentError> {
        let change = *self.grants.borrow();
        if self.judged.load(Ordering::SeqCst) == change {
            return None;
        }
        match confinement(self.turn, self.reach.as_deref()).await {
            Ok(now) if !self.confinement.opens_more_than(&now) => {
                self.judged.store(change, Ordering::SeqCst);
                None
            }
            Ok(_) => Some(AgentError::AccessWithdrawn),
            Err(error) => Some(error),
        }
    }

    async fn work(&self, task: &Task<'_>, thread: &mut Thread) -> Result<(), Failure> {
        let stopping = self.turns.stopped_if_dropped();
        let done = self.work_to_the_end(task, thread).await;
        stopping.ended_by_itself();
        if done.is_ok() {
            for heard in thread.take_ended(&self.turns) {
                task.hear(heard);
            }
        }
        done
    }

    async fn work_to_the_end(&self, task: &Task<'_>, thread: &mut Thread) -> Result<(), Failure> {
        let starting = self.begin(task, thread);
        thread.said = Some(Said::on(&thread.opened, task));
        let begun = tokio::time::timeout(thread.client.time_limit(), starting);
        let turn_id = match begun.await.unwrap_or_else(|_| {
            Err(NotStarted::Unsure(
                "it did not say in time whether it had begun".to_owned(),
            ))
        }) {
            Ok(id) => id,
            Err(NotStarted::Refused(why)) => return Err(failure(why)),
            Err(NotStarted::Unsure(why)) => {
                // Codex may be at work on it, so it is not to be asked again.
                task.hear(Heard::TookUp);
                return Err(Failure::Failed(why));
            }
        };
        task.hear(Heard::TookUp);
        // Dropped with the rest once the turn's own model is done: an agent
        // it started may still be waiting for leave, which nobody then needs
        // to give.
        let mut answers = FuturesUnordered::new();
        let mut offers = std::pin::pin!(task.offers());
        loop {
            let event = tokio::select! {
                Some(()) = answers.next() => continue,
                event = thread.events.recv() => event,
                Some(candidate) = offers.next(), if thread.steering.ready && !self.turn.is_closing() => {
                    let id = candidate.offer.origin.message_id();
                    if !self.turn.is_closing() && let Some(answer) = thread.steering.send(&thread.client, &thread.id, &turn_id, candidate) {
                        task.hear(Heard::InputSent(id));
                        answers.push(answer);
                    }
                    continue;
                }
            };
            match event {
                None => {
                    return Err(Failure::Failed("it stopped before finishing".to_owned()));
                }
                Some(ThreadEvent::Request(request)) => {
                    if !self.turns.include(&request.params) {
                        thread.client.refuse_stray(request);
                        continue;
                    }
                    // What the turn did not ask for is an agent's of Codex's.
                    let by = if self.turns.is_asked_for(&request.params) {
                        Caller::Turn
                    } else {
                        Caller::Helper
                    };
                    if request.method == "item/tool/call"
                        && by == Caller::Turn
                        && let Some(said) = &mut thread.said
                    {
                        let tell = &mut |heard| task.hear(heard);
                        said.served(tell);
                        said.requested(request.params["callId"].as_str(), tell);
                    }
                    // The item was announced before the request about it.
                    let item = thread.work.asked_about(&request.params);
                    answers.push(requests::ask(
                        task,
                        &thread.client,
                        &self.limits,
                        request,
                        by,
                        item.as_ref(),
                    ));
                }
                Some(ThreadEvent::StopAsked) => thread.stop_asked = true,
                Some(ThreadEvent::Notification(notification)) => {
                    let arrived = Arrived {
                        notification,
                        since_stop: thread.stop_asked,
                    };
                    let tell = &mut |heard| task.hear(heard);
                    let ended = thread.note(&arrived, &self.turns, tell);
                    let said = &arrived.notification;
                    if self.turns.include(&said.params)
                        && let Some(command) = self.limits.note(said)
                        && !arrived.since_stop
                    {
                        let reach = self.reach.as_deref();
                        limits::explain(&thread.client, self.turn, reach, &self.limits, &command)
                            .await;
                    }
                    if let Some(ended) = ended {
                        return ended;
                    }
                }
            }
        }
    }
}

#[async_trait]
impl Worker for Codex<'_> {
    fn opens_with(&self) -> Value {
        json!({
            "tools": dynamic_tools(
                &self
                    .turn
                    .dispatcher()
                    .map(swage_tool::dispatch::ToolDispatcher::tool_definitions)
                    .unwrap_or_default(),
            ),
            "config": self.confinement.config,
        })
    }

    fn keeps_by_folder(&self) -> bool {
        false
    }

    async fn still_has(&self, conversation: &str) -> bool {
        match client(self.state).await {
            Ok(client) => client.has_started(conversation),
            Err(_) => false,
        }
    }

    async fn run(&self, task: &Task<'_>) -> Result<(), Failure> {
        let mut thread = self.thread.lock().await;
        // A turn's later prompts go to the thread its first opened, whose
        // events are still being listened to.
        let current = match thread.take() {
            Some(open) if task.conversation == Some(open.id.as_str()) => open,
            _ => self.open(task).await?,
        };
        task.hear(Heard::Conversation(current.id.clone()));
        let current = thread.insert(current);
        // The thread is as open as it was started. Whoever waits beside this
        // for what the session has lost ends the turn ([`Self::holds_too_much`]).
        if self.lost_access().await.is_some() {
            std::future::pending::<()>().await;
        }
        let done = self.work(task, current).await;
        // Stopped for that, Codex says only that it was interrupted.
        if done.is_err() && self.lost_access().await.is_some() {
            std::future::pending::<()>().await;
        }
        done
    }

    async fn holds_too_much(&self) -> AgentError {
        let mut grants = self.grants.clone();
        loop {
            if let Some(lost) = self.lost_access().await {
                // Before anything else of the turn is seen to: Codex is still
                // acting on what was withdrawn.
                self.turns.stop().await;
                return lost;
            }
            let judged = self.judged.load(Ordering::SeqCst);
            if grants.wait_for(|change| *change != judged).await.is_err() {
                std::future::pending::<()>().await;
            }
        }
    }

    async fn rest(&self) -> Vec<Heard> {
        let mut thread = self.thread.lock().await;
        let Some(thread) = thread.as_mut() else {
            return Vec::new();
        };
        let mut rest = Vec::new();
        thread.catch_up(&self.turns, &mut |heard| rest.push(heard));
        if (thread.work.has_unfinished() || self.turns.any_at_work())
            && !self.waited.swap(true, Ordering::Relaxed)
        {
            // A gateway that is shutting down stops Codex itself, and waits
            // for nothing it says.
            let shuts_down = &self.state.turn_endings_sealed;
            let tell = &mut |heard| rest.push(heard);
            let stopping = stop_all(&self.turns, Some(&mut *thread), tell);
            tokio::select! {
                biased;
                () = shuts_down.cancelled() => {}
                _ = tokio::time::timeout(STOP_HEARD, stopping) => {}
            }
            let tell = &mut |heard| rest.push(heard);
            thread.catch_up(&self.turns, tell);
        }
        rest.extend(thread.take_rest(&self.turns));
        if thread.work.went_unheard() {
            rest.push(Heard::Untold {
                what: "commands_codex_s_sandbox_stopped",
                why: "the installed Codex no longer says what passes between it and its model",
            });
        }
        rest
    }

    async fn leave(&self, told: mpsc::UnboundedSender<Heard>) {
        let mut thread = self.thread.lock().await;
        let execution = self.turn.execution();
        let mut tell = |heard| {
            let _ = told.send(heard);
        };
        let mut on_record = GoesOn::default();
        let shuts_down = async {
            self.state.turn_endings_sealed.cancelled().await;
            tokio::time::sleep(SHUTDOWN_HEARD).await;
        };
        let stopped = tokio::select! {
            biased;
            goes_on = stop_all(&self.turns, thread.as_mut(), &mut tell) => Some(goes_on),
            () = shuts_down => None,
        };
        let goes_on = match stopped {
            Some(goes_on) => goes_on,
            None => {
                // The gateway may be gone before Codex answers.
                take_for_the_record(&self.turns, thread.as_mut(), &mut tell);
                on_record = self.turns.goes_on();
                let nothing = GoesOn::default();
                record_what_goes_on(self.state, execution, &nothing, &on_record).await;
                stop_all(&self.turns, thread.as_mut(), &mut tell).await
            }
        };
        if let Some(thread) = thread.as_mut() {
            thread.take_rest(&self.turns).into_iter().for_each(tell);
        }
        record_what_goes_on(self.state, execution, &on_record, &goes_on).await;
        if self.turns.may_yet_start() {
            // A gateway that shuts down waits for what this then records.
            self.state.record_writes.spawn(follow_late_start(
                self.state.clone(),
                self.calls.clone(),
                self.turns.clone(),
                thread.take(),
                goes_on,
            ));
        }
    }
}

/// What the turn's own model has said, among all its thread carries: what is
/// left of an earlier turn on it, and what the agents Codex started for this
/// one do, whose words are not the turn's.
struct Said {
    /// The model the turn asked for.
    model: String,
    provider: Option<String>,
    /// The model Codex says it was sent on to, in place of the turn's.
    rerouted_to: Option<String>,
    /// The messages whose text has arrived piece by piece.
    streamed: HashSet<String>,
    requested: HashSet<String>,
    results: super::requests::Results,
    /// How many results the response now arriving had before it. `None`
    /// between two responses.
    preceding: Option<usize>,
}

impl Said {
    /// On a thread that Codex `opened` for this task.
    fn on(opened: &Value, task: &Task<'_>) -> Self {
        Self {
            model: task.model.to_owned(),
            results: task.results.clone(),
            preceding: None,
            requested: HashSet::new(),
            provider: opened["modelProvider"].as_str().map(str::to_owned),
            rerouted_to: None,
            streamed: HashSet::new(),
        }
    }

    /// Codex runs a call as soon as it has arrived, while the response that
    /// made it can still be making others. What one of those gave is in the
    /// input of the next response, which waits for every call of this one.
    fn preceding(&mut self) -> usize {
        *self
            .preceding
            .get_or_insert_with(|| self.results.handed_over())
    }

    // The raw call and the request to run it can both arrive. Count only
    // the first, on this turn's own thread, never a delayed completion.
    fn requested(&mut self, id: Option<&str>, tell: &mut dyn FnMut(Heard)) {
        if let Some(id) = id.filter(|id| !id.is_empty())
            && self.requested.insert(id.to_owned())
        {
            let preceding = self.preceding();
            self.results.read_through(preceding);
            tell(Heard::Called);
        }
    }

    /// Something has come of the model, so it has served.
    fn served(&self, tell: &mut dyn FnMut(Heard)) {
        tell(Heard::Model {
            // The turn names its model as it starts, so that is the one
            // until Codex says otherwise.
            model: self.rerouted_to.as_ref().unwrap_or(&self.model).clone(),
            provider: self.provider.clone(),
        });
    }

    /// Take in one notification of this turn, and how the turn ended where
    /// this says it has.
    fn hear(
        &mut self,
        method: &str,
        params: &Value,
        tell: &mut dyn FnMut(Heard),
    ) -> Option<Result<(), Failure>> {
        let delta = || params["delta"].as_str();
        match method {
            // Nothing is credited to it until something comes of it.
            "model/rerouted" => {
                if let Some(to) = params["toModel"].as_str() {
                    self.rerouted_to = Some(to.to_owned());
                }
            }
            "rawResponseItem/completed"
                if matches!(
                    params["item"]["type"].as_str(),
                    Some("function_call" | "custom_tool_call")
                ) =>
            {
                self.requested(params["item"]["call_id"].as_str(), tell);
            }
            "item/agentMessage/delta" => {
                if let Some(delta) = delta() {
                    self.served(tell);
                    let message = params["itemId"].as_str().unwrap_or_default().to_owned();
                    self.streamed.insert(message.clone());
                    let preceding = self.preceding();
                    self.results.spoken_after(preceding);
                    tell(Heard::Text {
                        message,
                        text: delta.to_owned(),
                    });
                }
            }
            "item/reasoning/summaryTextDelta" | "item/reasoning/textDelta" => {
                if let Some(delta) = delta() {
                    self.served(tell);
                    self.preceding();
                    tell(Heard::Reasoning(delta.to_owned()));
                }
            }
            "item/completed" => {
                let item = &params["item"];
                let id = item["id"].as_str().unwrap_or_default();
                if item["type"] == "agentMessage"
                    && !self.streamed.contains(id)
                    && let Some(text) = item["text"].as_str()
                {
                    self.served(tell);
                    let preceding = self.preceding();
                    self.results.spoken_after(preceding);
                    tell(Heard::Text {
                        message: id.to_owned(),
                        text: text.to_owned(),
                    });
                }
            }
            "turn/completed" => {
                let turn = &params["turn"];
                if turn["status"] != "completed" {
                    let error = &turn["error"];
                    let message = error["message"]
                        .as_str()
                        .unwrap_or("it gave no reason")
                        .to_owned();
                    return Some(Err(if error["codexErrorInfo"] == "unauthorized" {
                        Failure::SignedOut
                    } else {
                        Failure::Failed(message)
                    }));
                }
                return Some(Ok(()));
            }
            "rawResponse/completed" => self.preceding = None,
            // Taken in with the rest of Codex's work, and its model calls.
            "thread/tokenUsage/updated"
            | "item/started"
            | "item/updated"
            | "item/fileChange/patchUpdated"
            | "rawResponseItem/completed" => {}
            _ => tracing::debug!(%method, "ignoring a Codex notification"),
        }
        None
    }
}

#[cfg(test)]
mod tests;
