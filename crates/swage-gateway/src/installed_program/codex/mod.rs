//! Codex, driven over the App Server protocol it speaks to editors.
//!
//! One process of it serves every turn, kept by [`swage_codex`], on the home
//! folder and sign-in the provider names for it. Each conversation is a
//! thread of that process. Codex's own tools for commands and files cannot
//! all be told to stand down, so what the session allows is put to it as its
//! sandbox and its approval policy ([`confinement`]), and what it asks leave
//! for comes to the turn ([`requests`]).

mod confinement;
mod items;
mod requests;
mod turns;
mod work;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use futures::stream::FuturesUnordered;
use serde_json::{Value, json};
use swage_agent::{AgentError, HostedTurn};
use swage_codex::{AppServerClient, ClientError, DynamicToolSpec, ThreadEvent, ThreadEvents};
use swage_protocol::client::provider_signin::{
    ProviderAccount, ProviderAccountKind, ProviderSignInState, ProviderSignInStatus, SignInMethod,
    StartProviderSignInRequest, StartProviderSignInResponse,
};
use swage_protocol::client::settings::{DiscoveredModel, ListedCapabilities};
use tokio::sync::{Mutex, watch};

use self::confinement::{APPROVALS_REVIEWER, Confinement, PROFILE};
use self::turns::{CodexTurns, GoesOn, NotStarted, why};
use self::work::Work;
use super::program::{CallUsage, Failure, Heard, Task, Worker, count};
use super::{ProgramTurn, record_audit};
use crate::state::{AppState, codex_app_server};
use crate::turn::GrantedReach;

/// How long a turn that is ending waits to be told that what it cut off has
/// stopped. What Codex has not said by then is recorded as not known.
const STOP_HEARD: Duration = Duration::from_secs(2);

/// The process that serves Codex's turns, started as the provider says now. A
/// command or folder changed since the last one was started takes effect
/// here, once the tokens Codex keeps in the folder are among the values kept
/// out of records.
async fn client(state: &AppState) -> Result<AppServerClient, String> {
    let wanted = codex_app_server(&state.active_config(), &state.config_root);
    let supervisor = &state.codex_supervisor;
    if supervisor.differs_from(&wanted).await {
        state
            .secret_manager
            .register_codex_auth_store(&wanted.state_dir)
            .await
            .map_err(|error| format!("its folder could not be taken up: {error}"))?;
        state.secret_manager.refresh_registered_values().await;
        supervisor.reconfigure(wanted).await;
    }
    let running = supervisor
        .ensure_running()
        .await
        .map_err(|error| error.to_string())?;
    Ok(running.client)
}

pub async fn sign_in_state(state: &AppState) -> Result<ProviderSignInState, String> {
    let response = client(state)
        .await?
        .request("account/read", json!({"refreshToken":true}))
        .await;
    let response = match response {
        Ok(response) => response,
        Err(ClientError::Rpc { message, .. }) if is_authentication_error(&message) => {
            return Ok(ProviderSignInState {
                status: ProviderSignInStatus::Expired,
                account: None,
            });
        }
        Err(error) => return Err(error.to_string()),
    };
    let account = response.get("account").filter(|value| !value.is_null());
    Ok(ProviderSignInState {
        status: if account.is_some() {
            ProviderSignInStatus::SignedIn
        } else {
            ProviderSignInStatus::SignedOut
        },
        account: account.map(account_billed),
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
    let response = client(state)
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
    let response = client(state)
        .await?
        .request("account/login/start", json!({"type":login_type}))
        .await
        .map_err(|error| error.to_string())?;
    let login_id = response
        .get("loginId")
        .and_then(Value::as_str)
        .ok_or("sign-in response omitted loginId")?
        .to_string();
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
    client(state)
        .await?
        .request("account/logout", json!({}))
        .await
        .map_err(|error| error.to_string())?;
    Ok(ProviderSignInState {
        status: ProviderSignInStatus::SignedOut,
        account: None,
    })
}

/// Codex at a turn's work.
pub(super) struct Codex<'a> {
    state: &'a AppState,
    turn: &'a HostedTurn,
    /// What the session's commands may reach on this machine, or none where
    /// they run on another.
    reach: Option<Arc<dyn GrantedReach>>,
    /// What Codex may do by itself, settled as the turn began: its sandbox
    /// cannot be changed while one of its turns runs.
    confinement: Confinement,
    grants: watch::Receiver<u64>,
    /// The change of the grants the confinement was last found to allow for.
    judged: AtomicU64,
    turns: CodexTurns,
    /// The thread the turn works on, once one is open.
    thread: Mutex<Option<Thread>>,
}

struct Thread {
    client: AppServerClient,
    id: String,
    /// What Codex said of the thread as it opened it.
    opened: Value,
    events: ThreadEvents,
    work: Work,
}

impl Thread {
    /// Take in what Codex has said and nobody has heard yet, now that the
    /// turn answers it nothing more. Gives what it told of its work.
    fn catch_up(&mut self, turns: &CodexTurns) -> Vec<Heard> {
        let mut told = Vec::new();
        while let Some(event) = self.events.unread() {
            match event {
                ThreadEvent::Notification(notification) => {
                    // An agent Codex started just now is stopped with the
                    // rest.
                    turns.note(&notification);
                    if turns.include(&notification.params) {
                        told.extend(self.work.note(&notification).and_then(items::heard));
                    }
                }
                ThreadEvent::Request(request) => self.client.refuse_stray(request),
            }
        }
        told
    }
}

async fn confinement(
    turn: &HostedTurn,
    reach: Option<&dyn GrantedReach>,
) -> Result<Confinement, AgentError> {
    let reach = match reach {
        Some(reach) => Some(reach.reach().await.map_err(|error| {
            AgentError::InvalidConfig(format!(
                "what Codex may reach in this session could not be settled: {error}"
            ))
        })?),
        None => None,
    };
    Confinement::of(turn, reach.as_ref())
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
        let confinement = confinement(&request.turn, request.reach.as_deref()).await?;
        Ok(Self {
            state,
            turn: &request.turn,
            reach: request.reach.clone(),
            confinement,
            grants,
            judged,
            turns: CodexTurns::default(),
            thread: Mutex::default(),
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
        let client = client(self.state).await.map_err(Failure::NotStarted)?;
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
            client.note_started(&id);
        }
        let events = client.subscribe_thread(&id);
        Ok(Thread {
            client,
            id,
            opened,
            events,
            work: Work::default(),
        })
    }

    /// Have the thread's model answer the prompt. Everything a turn has of
    /// its own goes with it, since the thread keeps what it began with: the
    /// model and the instructions of a conversation can both have changed.
    /// Codex adds the instructions to the thread only where they have.
    fn begin(&self, task: &Task<'_>, thread: &Thread) -> turns::Starting {
        let effort = task.effort.map(|effort| Value::from(effort.as_str()));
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
                    // This one outranks the turn's own `effort`, so it holds
                    // the thread's where the turn has none, unless that is
                    // another model's.
                    "reasoning_effort": effort.clone().or_else(|| {
                        (thread.opened["model"] == task.model)
                            .then(|| thread.opened["reasoningEffort"].clone())
                    }),
                    "developer_instructions": (!task.instructions.is_empty())
                        .then_some(task.instructions),
                },
            },
        });
        if let Some(effort) = effort {
            params["effort"] = effort;
        }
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

    /// Stop what goes on of the turn, with whatever Codex starts meanwhile.
    /// Gives what goes on all the same, and adds what Codex told by then to
    /// `told`.
    async fn stop_all(&self, thread: Option<&mut Thread>, told: &mut Vec<Heard>) -> GoesOn {
        let Some(thread) = thread else {
            return self.turns.stop().await;
        };
        loop {
            let goes_on = self.turns.stop().await;
            told.extend(thread.catch_up(&self.turns));
            if !self.turns.any_running() {
                return goes_on;
            }
        }
    }

    async fn work(&self, task: &Task<'_>, thread: &mut Thread) -> Result<(), Failure> {
        let stopping = self.turns.stopped_if_dropped();
        let done = self.work_to_the_end(task, thread).await;
        stopping.ended_by_itself();
        done
    }

    async fn work_to_the_end(&self, task: &Task<'_>, thread: &mut Thread) -> Result<(), Failure> {
        let begun = tokio::time::timeout(thread.client.time_limit(), self.begin(task, thread));
        let turn_id = match begun.await.unwrap_or_else(|_| {
            Err(NotStarted::Unsure(
                "it did not say in time whether it had begun".to_owned(),
            ))
        }) {
            Ok(turn_id) => turn_id,
            Err(NotStarted::Refused(why)) => return Err(failure(why)),
            Err(NotStarted::Unsure(why)) => {
                // Codex may be at work on it, so it is not to be asked again.
                task.hear(Heard::TookUp);
                return Err(Failure::Failed(why));
            }
        };
        task.hear(Heard::TookUp);
        let mut said = Said::on(thread, turn_id);
        // Dropped with the rest once the turn's own model is done: an agent
        // it started may still be waiting for leave, which nobody then needs
        // to give.
        let mut answers = FuturesUnordered::new();
        loop {
            let event = tokio::select! {
                Some(()) = answers.next() => continue,
                event = thread.events.recv() => event,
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
                    if request.method == "item/tool/call" && said.is_this_turn(&request.params) {
                        said.served(task);
                    }
                    // The item was announced before the request about it.
                    let item = thread.work.asked_about(&request.params);
                    answers.push(requests::ask(task, &thread.client, request, item.as_ref()));
                }
                Some(ThreadEvent::Notification(notification)) => {
                    self.turns.note(&notification);
                    let params = &notification.params;
                    if !self.turns.include(params) {
                        tracing::debug!(method = %notification.method, "ignoring a Codex notification of another turn");
                        continue;
                    }
                    // Whichever of its agents did it.
                    if let Some(heard) = thread.work.note(&notification).and_then(items::heard) {
                        task.hear(heard);
                    }
                    if said.is_this_turn(params)
                        && let Some(ended) = said.hear(task, &notification.method, params)
                    {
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
        let mut rest = thread.catch_up(&self.turns);
        let cut_off = thread.work.take_unfinished();
        if !cut_off.is_empty() {
            // A gateway that is shutting down stops Codex itself, and waits
            // for nothing it says.
            let shutting_down = self.state.turn_interruption.get().is_some();
            let mut told = Vec::new();
            if !shutting_down {
                let stopping = self.stop_all(Some(&mut *thread), &mut told);
                let _ = tokio::time::timeout(STOP_HEARD, stopping).await;
            }
            let mut ended = HashMap::new();
            for heard in told {
                match heard {
                    Heard::Did { call, end, item } => {
                        ended.insert(call.id.clone(), Heard::Did { call, end, item });
                    }
                    heard => rest.push(heard),
                }
            }
            rest.extend(cut_off.iter().map(|piece| {
                let stopped = shutting_down
                    || piece
                        .thread_id
                        .as_str()
                        .is_some_and(|thread| self.turns.are_stopped_on(thread));
                let ended = piece.id().and_then(|id| ended.remove(id));
                items::cut_off(piece, ended, stopped)
            }));
            rest.extend(ended.into_values());
        }
        if thread.work.went_unheard() {
            rest.push(Heard::Untold {
                what: "commands_codex_s_sandbox_stopped",
                why: "the installed Codex no longer says what passes between it and its model",
            });
        }
        rest
    }

    async fn leave(&self) -> Vec<Heard> {
        let mut thread = self.thread.lock().await;
        let mut late = Vec::new();
        let goes_on = self.stop_all(thread.as_mut(), &mut late).await;
        if let Some(thread) = thread.as_mut() {
            let cut_off = thread.work.take_unfinished();
            late.extend(cut_off.iter().map(|piece| {
                let thread = piece.thread_id.as_str();
                let stopped = thread.is_some_and(|thread| self.turns.are_stopped_on(thread));
                items::cut_off(piece, None, stopped)
            }));
        }
        if goes_on.is_empty() {
            return late;
        }
        // Nothing more can be done from here, so the record says what may
        // still be at work.
        let recorded = record_audit(
            &self.state.storage,
            self.turn.execution(),
            "installed_program_not_stopped",
            "Codex did not stop work it was asked to stop",
            json!({
                "program": "Codex",
                "turns": goes_on.turns,
                "commands_on_threads": goes_on.commands_on,
                "may_have_started_a_turn": goes_on.may_have_started,
            }),
        )
        .await;
        if let Err(error) = recorded {
            tracing::warn!(%error, "failed to record that Codex did not stop");
        }
        late
    }
}

/// What the turn's own model has said, among all its thread carries: what is
/// left of an earlier turn on it, and what the agents Codex started for this
/// one do, whose words are not the turn's.
struct Said {
    thread_id: String,
    turn_id: String,
    provider: Option<String>,
    /// The model Codex says it was sent on to, in place of the turn's.
    rerouted_to: Option<String>,
    /// Whether Codex has said what any call took.
    counted: bool,
    /// The messages whose text has arrived piece by piece.
    streamed: HashSet<String>,
}

impl Said {
    fn on(thread: &Thread, turn_id: String) -> Self {
        let text = |key: &str| thread.opened[key].as_str().map(str::to_owned);
        Self {
            thread_id: thread.id.clone(),
            turn_id,
            provider: text("modelProvider"),
            rerouted_to: None,
            counted: false,
            streamed: HashSet::new(),
        }
    }

    fn is_this_turn(&self, params: &Value) -> bool {
        params["threadId"] == self.thread_id.as_str()
            && params
                .get("turnId")
                .or_else(|| params.pointer("/turn/id"))
                .is_some_and(|id| id == self.turn_id.as_str())
    }

    /// Something has come of the model, so it has served.
    fn served(&self, task: &Task<'_>) {
        task.hear(Heard::Model {
            // The turn names its model as it starts, so that is the one
            // until Codex says otherwise.
            model: self
                .rerouted_to
                .clone()
                .unwrap_or_else(|| task.model.to_owned()),
            provider: self.provider.clone(),
        });
    }

    /// Take in one notification of this turn, and how the turn ended where
    /// this says it has.
    fn hear(
        &mut self,
        task: &Task<'_>,
        method: &str,
        params: &Value,
    ) -> Option<Result<(), Failure>> {
        let delta = || params["delta"].as_str();
        match method {
            // Nothing is credited to it until something comes of it.
            "model/rerouted" => {
                if let Some(to) = params["toModel"].as_str() {
                    self.rerouted_to = Some(to.to_owned());
                }
            }
            "item/agentMessage/delta" => {
                if let Some(delta) = delta() {
                    self.served(task);
                    let message = params["itemId"].as_str().unwrap_or_default().to_owned();
                    self.streamed.insert(message.clone());
                    task.hear(Heard::Text {
                        message,
                        text: delta.to_owned(),
                    });
                }
            }
            "item/reasoning/summaryTextDelta" | "item/reasoning/textDelta" => {
                if let Some(delta) = delta() {
                    self.served(task);
                    task.hear(Heard::Reasoning(delta.to_owned()));
                }
            }
            "item/completed" => {
                let item = &params["item"];
                let id = item["id"].as_str().unwrap_or_default();
                if item["type"] == "agentMessage"
                    && !self.streamed.contains(id)
                    && let Some(text) = item["text"].as_str()
                {
                    self.served(task);
                    task.hear(Heard::Text {
                        message: id.to_owned(),
                        text: text.to_owned(),
                    });
                }
            }
            // One for each call of the model, as it ends.
            "thread/tokenUsage/updated" => {
                self.served(task);
                self.counted = true;
                task.hear(Heard::ModelCall(
                    params
                        .pointer("/tokenUsage/last")
                        .or_else(|| params.get("last"))
                        .and_then(call_usage),
                ));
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
                // A turn that answered made a call of the model.
                if !self.counted {
                    self.served(task);
                    task.hear(Heard::ModelCall(None));
                }
                return Some(Ok(()));
            }
            // Taken in with the rest of Codex's work.
            "item/started"
            | "item/updated"
            | "item/fileChange/patchUpdated"
            | "rawResponseItem/completed" => {}
            _ => tracing::debug!(%method, "ignoring a Codex notification"),
        }
        None
    }
}

/// Codex counts what the cache held as part of the prompt.
fn call_usage(usage: &Value) -> Option<CallUsage> {
    Some(CallUsage {
        input: count(usage, "inputTokens")?,
        output: count(usage, "outputTokens")?,
        cache_read: count(usage, "cachedInputTokens"),
        cache_write: count(usage, "cacheWriteInputTokens"),
        // It says nothing of how long a write is kept.
        cache_write_long: None,
    })
}

#[cfg(test)]
mod tests;
