//! Gateway policy adapter for Codex App Server turns.

mod confinement;
mod requests;
mod turns;
mod work;

use std::collections::HashSet;
use std::sync::Arc;

use serde_json::{Value, json};
use swage_agent::event::SchemaValidationError;
use swage_agent::model_call::{ModelCallSteps, ModelReply, ReplyCalls};
use swage_agent::{
    AgentError, AgentEvent, HostedTurn, OutboundMessage, extraction::extract_json_values,
};
use swage_codex::{
    AppServerClient, ClientError, DynamicToolSpec, ServerEvent, ThreadEvent, ThreadEvents,
};
use swage_core::{ChatMessage, EffortControl, FinishReason, ResolvedEffort, Role, StorageError};
use swage_protocol::client::turn::TurnServingModel;
use swage_storage::{
    model::{AppendMessage, NewAuditEvent, ThreadState, TurnEnding, TurnState},
    store::Storage,
};
use swage_tool::dispatch::ToolDispatcher;
use tokio::sync::mpsc;
use uuid::Uuid;

use self::confinement::{APPROVALS_REVIEWER, Confinement, PROFILE};
use self::turns::{CodexTurns, ToldCall};
use self::work::{Piece, Work};
use crate::completion_record::turn_cost;
use crate::state::AppState;
use swage_protocol::client::provider_signin::{
    ProviderAccount, ProviderSignInState, ProviderSignInStatus, SignInMethod,
    StartProviderSignInRequest, StartProviderSignInResponse,
};

pub async fn sign_in_state(state: &AppState) -> Result<ProviderSignInState, String> {
    let response = state
        .codex_supervisor
        .client()
        .await
        .map_err(|error| error.to_string())?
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
    Ok(match account {
        Some(account) => ProviderSignInState {
            status: ProviderSignInStatus::SignedIn,
            account: Some(ProviderAccount {
                email: account
                    .get("email")
                    .and_then(Value::as_str)
                    .map(ToString::to_string),
                plan: account
                    .get("planType")
                    .and_then(Value::as_str)
                    .map(ToString::to_string),
            }),
        },
        None => ProviderSignInState {
            status: ProviderSignInStatus::SignedOut,
            account: None,
        },
    })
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
    let response = state
        .codex_supervisor
        .client()
        .await
        .map_err(|error| error.to_string())?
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
    state
        .codex_supervisor
        .client()
        .await
        .map_err(|error| error.to_string())?
        .request("account/logout", json!({}))
        .await
        .map_err(|error| error.to_string())?;
    Ok(ProviderSignInState {
        status: ProviderSignInStatus::SignedOut,
        account: None,
    })
}

pub struct CodexTurnRequest {
    /// The turn Codex runs the model of: its tools, questions, reply and
    /// record.
    pub turn: HostedTurn,
    /// What the session's commands may reach on this machine, or none where
    /// they run on another.
    pub(crate) reach: Option<Arc<dyn crate::turn::GrantedReach>>,
    pub model: String,
    pub provider_id: Option<String>,
    pub effort: Option<ResolvedEffort>,
    pub user_message: String,
    /// The steps served around the model call: before it once, over the
    /// context the thread is handed, and after each completed round, whose
    /// text is held while any step is served there.
    pub model_call_steps: Option<Arc<dyn ModelCallSteps>>,
    pub(crate) step_failures: Option<Arc<crate::turn_graph::steps::StepFailurePolicy>>,
    /// How the turn's failure is worded where it is recorded.
    pub(crate) failure_wording: crate::turn::TurnFailureWording,
}

fn codex_effort(control: EffortControl) -> Option<String> {
    match control {
        EffortControl::Level { level } => Some(level.as_str().to_string()),
        // A switch-only control is never served to Codex
        // (`Protocol::carries_effort`).
        EffortControl::Disabled
        | EffortControl::Enabled
        | EffortControl::Budget { .. }
        | EffortControl::Omitted => None,
    }
}

fn add_codex_effort(provider_request: &mut Value, effort: Option<&ResolvedEffort>) {
    if let Some(effort) = effort.and_then(|effort| codex_effort(effort.control)) {
        provider_request["effort"] = Value::String(effort);
    }
}

impl CodexTurnRequest {
    fn required_step_error(&self) -> Result<(), AgentError> {
        match self
            .step_failures
            .as_deref()
            .and_then(crate::turn_graph::steps::StepFailurePolicy::stopped)
        {
            Some(reason) => Err(AgentError::RequiredStepFailed(reason.to_owned())),
            None => Ok(()),
        }
    }

    fn turn_id(&self) -> Uuid {
        self.turn.execution().turn_id
    }

    fn thread_id(&self) -> Uuid {
        self.turn.execution().thread_id
    }

    /// What Codex may do by itself, as the record stands now.
    async fn confinement(&self) -> Result<Confinement, AgentError> {
        let reach = match &self.reach {
            Some(reach) => Some(reach.reach().await.map_err(|error| {
                AgentError::InvalidConfig(format!(
                    "what Codex may reach in this session could not be settled: {error}"
                ))
            })?),
            None => None,
        };
        Confinement::of(&self.turn, reach.as_ref())
    }

    /// Refuse to go on under `started` where the record no longer grants all
    /// of it. Codex cannot be given a narrower sandbox while its turn runs. A
    /// wider one it is given at its next turn.
    async fn check_still_granted(&self, started: &Confinement) -> Result<(), AgentError> {
        if started.opens_more_than(&self.confinement().await?) {
            return Err(AgentError::AccessWithdrawn);
        }
        Ok(())
    }

    /// Whether steps rewrite a round's text once it is whole.
    fn serves_after(&self) -> bool {
        self.model_call_steps
            .as_ref()
            .is_some_and(|steps| steps.serves_after())
    }

    fn settle_round(&self, round: usize, outcome: swage_agent::ProviderRoundOutcome) {
        self.turn.send(AgentEvent::ProviderRoundSettled {
            turn_id: self.turn_id(),
            round,
            outcome,
        });
    }

    /// Make a request the turn's record shows as its round `round`, which
    /// stays open where the request is answered.
    async fn ask_codex(
        &self,
        client: &AppServerClient,
        round: usize,
        method: &str,
        params: Value,
    ) -> Result<Value, AgentError> {
        self.turn.send(AgentEvent::ProviderRequestPrepared {
            turn_id: self.turn_id(),
            round,
            request: json!({"method":method,"params":params}),
        });
        client.request(method, params).await.map_err(|error| {
            let error = provider_error(error.to_string());
            self.settle_round(
                round,
                swage_agent::ProviderRoundOutcome::Failed {
                    message: error.to_string(),
                },
            );
            error
        })
    }
}

/// The reply as far as it has got.
struct ReplySoFar<'a> {
    turn: &'a HostedTurn,
    /// The safe text of attempts whose shape was refused. A turn that ends
    /// without an accepted reply keeps it; a completed one shows only the
    /// accepted attempt.
    refused: String,
    /// The current attempt's text as Codex sent it.
    current: String,
    /// Whether steps have yet to rewrite `current`, which until then is not
    /// the person's to see. Any other text is shown as it arrives.
    awaits_steps: bool,
    /// Whether the whole reply is on the record already.
    recorded: bool,
}

impl ReplySoFar<'_> {
    fn push(&mut self, text: &str) {
        self.current.push_str(text);
        if !self.awaits_steps {
            self.turn.show(text);
        }
    }

    /// Take `text` for the current attempt's, as the steps after it left it.
    fn settle(&mut self, text: String) {
        self.current = text;
        self.awaits_steps = false;
        self.turn.show(&self.current);
    }

    /// Give up on the current attempt, keeping its text.
    fn refuse_attempt(&mut self, safe: &str) {
        self.refused.push_str(safe);
        self.current.clear();
    }

    /// What a turn ending here keeps of the reply.
    fn kept(&self) -> Option<String> {
        if self.recorded {
            return None;
        }
        let mut kept = self.refused.clone();
        if !self.awaits_steps {
            kept.push_str(&self.turn.safe_reply(&self.current));
        }
        Some(kept)
    }
}

/// Why a Codex turn failed, as the person is told it, and the event that
/// tells it.
fn failure_account(
    failure_wording: &crate::turn::TurnFailureWording,
    error: &AgentError,
    schema_failure: Option<AgentEvent>,
) -> (String, AgentEvent) {
    let failed = schema_failure.unwrap_or_else(|| AgentEvent::Error {
        message: error.to_string(),
        provider_failure: matches!(error, AgentError::ProviderFailed(_)),
    });
    let explanation = swage_agent::FailureExplanation::explain(failure_wording, &failed)
        .unwrap_or_else(|| error.to_string());
    (explanation, failed)
}

/// Run the turn on Codex. A turn that ends short of its reply is ended here
/// and nowhere else, whatever ended it: its ending, the reply it had reached
/// and the calls it was making go into the record in one write.
pub async fn run_turn(
    state: AppState,
    request: CodexTurnRequest,
) -> Result<OutboundMessage, AgentError> {
    let turn = &request.turn;
    let mut reply = ReplySoFar {
        turn,
        refused: String::new(),
        current: String::new(),
        awaits_steps: request.serves_after(),
        recorded: false,
    };
    let mut schema_failure = None;
    let mut codex_turns = CodexTurns::default();
    let mut work = Work::default();
    let mut events = None;
    let result = Box::pin(run_model(
        &state,
        &request,
        &mut reply,
        &mut events,
        &mut codex_turns,
        &mut work,
        &mut schema_failure,
    ))
    .await;
    // However the turn ended short, its record says what was cut off.
    record_unfinished(&state, turn, &mut work).await;
    let Err(error) = &result else {
        stop_codex(&state, &request, &mut codex_turns, events).await;
        return result;
    };
    turn.stop();
    let shutdown = || state.turn_interruption.get().cloned();
    let mut failed = None;
    let ending = match error {
        AgentError::Cancelled => match shutdown() {
            Some(reason) => TurnEnding::ShutDown(reason),
            None => TurnEnding::Cancelled,
        },
        AgentError::ApprovalTimedOut | AgentError::ToolQuestionTimedOut => {
            TurnEnding::Interrupted(error.to_string())
        }
        _ => {
            let (explanation, event) =
                failure_account(&request.failure_wording, error, schema_failure);
            failed = Some(event);
            // Seal the turn's ending before writing it so an acknowledged
            // Stop keeps its cancellation and a failure is published only
            // after it lands durably.
            match state
                .turn_ownership
                .session(turn.execution().session_id)
                .conclude_failure(request.turn_id(), &explanation)
                .await
            {
                TurnState::Cancelled => TurnEnding::Cancelled,
                TurnState::Interrupted => TurnEnding::ShutDown(
                    shutdown().unwrap_or_else(|| crate::shutdown::TURN_SHUTDOWN_REASON.to_owned()),
                ),
                _ => TurnEnding::Failed(explanation),
            }
        }
    };
    let ended = turn.end_short(reply.kept().as_deref(), ending).await;
    if let Some(failed) = failed.filter(|_| ended == Some(TurnState::Failed)) {
        turn.send(failed);
    }
    // The ending is written before Codex is asked to stop: a shutdown does
    // not wait on its answer.
    stop_codex(&state, &request, &mut codex_turns, events).await;
    result
}

/// Stop what Codex still has going for the turn, and record what it told of
/// its model calls until it had stopped.
async fn stop_codex(
    state: &AppState,
    request: &CodexTurnRequest,
    codex_turns: &mut CodexTurns,
    events: Option<ThreadEvents>,
) {
    let Some(mut events) = events else {
        return;
    };
    let mut told = Vec::new();
    let mut hear = |event, events: &ThreadEvents| match event {
        ThreadEvent::Notification(notification) => told.push(notification),
        // Refused at once: Codex may be waiting on it to stop.
        ThreadEvent::Request(incoming) => events.refuse(incoming),
    };
    {
        let stopping = codex_turns.stop();
        tokio::pin!(stopping);
        loop {
            tokio::select! {
                () = &mut stopping => break,
                Some(event) = events.recv() => hear(event, &events),
            }
        }
    }
    while let Some(event) = events.unread() {
        hear(event, &events);
    }
    for notification in told {
        codex_turns.note(&notification);
        record_told_call(state, request, codex_turns, &notification).await;
    }
    if codex_turns.agent_cut_short() {
        turn_cost::call_untold(request.turn_id());
    }
}

/// Take in what has arrived from Codex and not been read: an agent it
/// started just now is one of the turn's, and what it did and used just now
/// is recorded.
async fn record_unread(
    state: &AppState,
    request: &CodexTurnRequest,
    events: &mut ThreadEvents,
    codex_turns: &mut CodexTurns,
    work: &mut Work,
) {
    while let Some(event) = events.unread() {
        match event {
            ThreadEvent::Notification(notification) => {
                codex_turns.note(&notification);
                if codex_turns.include(&notification.params)
                    && let Some(piece) = work.note(&notification)
                {
                    record_piece(state, &request.turn, &piece).await;
                }
                record_told_call(state, request, codex_turns, &notification).await;
            }
            ThreadEvent::Request(incoming) => events.refuse(incoming),
        }
    }
}

/// Start the turn's Codex thread, or resume the one its conversation has,
/// and say which model Codex reports for it.
///
/// A thread keeps the tools and settings it started with while Codex has it
/// loaded, so one that started with others is left behind for a new one,
/// which is handed the conversation whole. So is one started by an app server
/// that has since stopped: only starting a thread asks for its raw events,
/// and without them what its sandbox stopped is in no record ([`work`]).
async fn open_thread(
    state: &AppState,
    request: &CodexTurnRequest,
    client: &AppServerClient,
    developer_instructions: String,
    confinement: &Confinement,
) -> Result<(String, Option<TurnServingModel>), AgentError> {
    let tools = dynamic_tools(&request.turn);
    let setup_json = json!({"tools": tools, "config": confinement.config}).to_string();
    let stored_thread_id = state
        .storage
        .get_codex_thread_id(request.thread_id())
        .await?;
    let stored_setup_json = state
        .storage
        .get_codex_thread_setup_json(request.thread_id())
        .await?;
    let opened = swage_agent::ProviderRoundOutcome::Responded { tool_calls: 0 };
    if let Some(thread_id) = stored_thread_id
        .filter(|id| stored_setup_json.as_deref() == Some(&setup_json) && client.has_started(id))
    {
        let params = json!({
            "threadId": thread_id,
            "config": confinement.config,
            "permissions": PROFILE,
            "developerInstructions": developer_instructions,
            "approvalPolicy": confinement.approval_policy,
            "approvalsReviewer": APPROVALS_REVIEWER,
        });
        let response = request
            .ask_codex(client, 0, "thread/resume", params)
            .await?;
        request.settle_round(0, opened);
        check_confined(&response)?;
        return Ok((thread_id, reported_model(request, &response)));
    }
    let params = json!({
        "model": request.model,
        "config": confinement.config,
        "permissions": PROFILE,
        "approvalPolicy": confinement.approval_policy,
        "approvalsReviewer": APPROVALS_REVIEWER,
        "cwd": request.turn.config().working_directory,
        "developerInstructions": developer_instructions,
        "ephemeral": false,
        "experimentalRawEvents": true,
        "dynamicTools": tools,
    });
    let response = request.ask_codex(client, 0, "thread/start", params).await?;
    request.settle_round(0, opened);
    check_confined(&response)?;
    let thread_id = response
        .pointer("/thread/id")
        .or_else(|| response.get("threadId"))
        .and_then(Value::as_str)
        .ok_or_else(|| provider_error("thread/start response omitted the thread id"))?
        .to_string();
    client.note_started(&thread_id);
    // A thread without a setup is never resumed, so whichever of these writes
    // is the last to land, no thread is taken for one of another setup.
    state
        .storage
        .set_codex_thread_setup_json(request.thread_id(), None)
        .await?;
    state
        .storage
        .set_codex_thread_id(request.thread_id(), Some(&thread_id))
        .await?;
    state
        .storage
        .set_codex_thread_setup_json(request.thread_id(), Some(&setup_json))
        .await?;
    Ok((thread_id, reported_model(request, &response)))
}

/// Refuse a thread Codex does not say runs under the session's permission
/// profile: a Codex that knows no profiles would run it under its own
/// defaults.
fn check_confined(opened: &Value) -> Result<(), AgentError> {
    if opened.pointer("/activePermissionProfile/id") == Some(&PROFILE.into()) {
        return Ok(());
    }
    Err(provider_error(
        "the installed Codex did not take the session's permissions, so its turn was not started. Update Codex",
    ))
}

async fn run_model(
    state: &AppState,
    request: &CodexTurnRequest,
    reply: &mut ReplySoFar<'_>,
    listening: &mut Option<ThreadEvents>,
    codex_turns: &mut CodexTurns,
    work: &mut Work,
    schema_failure: &mut Option<AgentEvent>,
) -> Result<OutboundMessage, AgentError> {
    let turn = &request.turn;
    let turn_id = request.turn_id();
    let client = state
        .codex_supervisor
        .ensure_running()
        .await
        .map_err(|error| provider_error(format!("Codex App Server unavailable: {error}")))?
        .client;

    state
        .storage
        .update_turn_state(turn_id, TurnState::Processing)
        .await?;
    state
        .storage
        .update_state(request.thread_id(), ThreadState::Processing)
        .await?;
    turn.send(AgentEvent::TurnStarted { turn_id });

    // Codex is handed the turn's context once, when its thread starts or
    // resumes, and makes its own rounds inside it: the steps before the
    // model call see that context once, as round 1.
    let context = match request.model_call_steps.as_ref() {
        Some(steps) => tokio::select! {
            biased;
            () = turn.stopped() => return Err(AgentError::Cancelled),
            context = steps.before(1, turn.context().to_vec()) => context,
        },
        None => turn.context().to_vec(),
    };
    request.required_step_error()?;
    // Listened to before the grants are read, so that no change is missed.
    let mut grants = state.sandbox_grants.changes();
    let confinement = request.confinement().await?;
    let (codex_thread_id, thread_model) = open_thread(
        state,
        request,
        &client,
        render_context(&context),
        &confinement,
    )
    .await?;
    let events = listening.insert(client.subscribe_thread(&codex_thread_id));

    let config = turn.config();
    let validator = config
        .output_schema
        .as_ref()
        .map(swage_core::json_schema_validator)
        .transpose()
        .map_err(|error| AgentError::InvalidConfig(format!("invalid output schema: {error}")))?;
    let mut last_serving_model = None;
    let mut structured_output = None;
    // What every model call of the turn took together, while Codex has
    // reported the usage of each.
    let mut usage = Some(CallsUsage::default());
    let mut tool_count = 0u32;
    for attempt in 0..=config.max_output_retries {
        reply.awaits_steps = request.serves_after();
        let round = attempt as usize + 1;
        let mut attempt_usage: Option<CallsUsage> = None;
        // Whether Codex has told of a model call of this attempt.
        let mut attempt_told = false;
        let mut attempt_tool_count = 0u32;
        let mut serving_model = thread_model.clone();
        // A retry corrects the shape of the previous answer. The user request
        // and every tool call it already made stay in the retained thread, so
        // resubmitting it here would repeat its side effects.
        let input = if attempt == 0 {
            request.user_message.clone()
        } else {
            "Your previous response did not match the required output schema. Respond again with only valid JSON that matches the output schema.".to_string()
        };
        let mut params = json!({
            "threadId": codex_thread_id,
            "input": [{"type":"text", "text":input}],
            "approvalPolicy": confinement.approval_policy,
            "approvalsReviewer": APPROVALS_REVIEWER,
            "cwd": config.working_directory,
            "outputSchema": config.output_schema,
        });
        add_codex_effort(&mut params, request.effort.as_ref());
        if turn.is_stopped() {
            return Err(AgentError::Cancelled);
        }
        let response = request
            .ask_codex(&client, round, "turn/start", params)
            .await?;
        let Some(codex_turn_id) = response
            .pointer("/turn/id")
            .or_else(|| response.get("turnId"))
            .and_then(Value::as_str)
            .map(ToString::to_string)
        else {
            let error = provider_error("turn/start response omitted the turn id");
            request.settle_round(
                round,
                swage_agent::ProviderRoundOutcome::Failed {
                    message: error.to_string(),
                },
            );
            return Err(error);
        };
        let thread_serves = serving_model.as_ref().map(|model| model.model_id.clone());
        codex_turns.started(&client, &codex_thread_id, &codex_turn_id, thread_serves);
        // The thread also carries what is left of an earlier turn on it, and
        // its events come with those of the agents Codex started for this
        // one, whose requests are this turn's and whose words are not.
        let is_this_turn = |params: &Value| {
            params["threadId"] == codex_thread_id.as_str()
                && params
                    .get("turnId")
                    .or_else(|| params.pointer("/turn/id"))
                    .is_some_and(|id| id == codex_turn_id.as_str())
        };
        let mut record_output_model = |model: &Option<TurnServingModel>| {
            if let Some(model) = model
                && last_serving_model.as_ref() != Some(model)
            {
                last_serving_model = Some(model.clone());
                turn.send(AgentEvent::RuntimeModelServed {
                    turn_id,
                    model: model.clone(),
                });
            }
        };
        let mut pending_reasoning = String::new();
        // The messages whose text has arrived piece by piece.
        let mut streamed_messages = HashSet::<String>::new();

        let (asked, asks) = mpsc::unbounded_channel();
        let serving = requests::serve(state, &client, turn, request.reach.as_deref(), asks);
        tokio::pin!(serving);
        let mut served = None;
        let outcome = loop {
            let event = tokio::select! {
                biased;
                () = turn.stopped() => break Err(AgentError::Cancelled),
                Ok(()) = grants.changed() => {
                    let Err(error) = request.check_still_granted(&confinement).await else {
                        continue;
                    };
                    // Before anything else of the turn is seen to: Codex is
                    // still acting on what was withdrawn.
                    codex_turns.stop().await;
                    break Err(error);
                }
                result = &mut serving => {
                    served = Some(());
                    break result;
                }
                event = events.recv() => event,
            };
            let notification = match event {
                Some(ThreadEvent::Notification(notification)) => notification,
                Some(ThreadEvent::Request(incoming)) => {
                    if !codex_turns.include(&incoming.params) {
                        client.refuse_stray(incoming);
                        continue;
                    }
                    if incoming.method == "item/tool/call" {
                        if is_this_turn(&incoming.params) {
                            record_output_model(&serving_model);
                        }
                        tool_count += 1;
                        attempt_tool_count += 1;
                    }
                    // The item was announced before the request about it.
                    let item = work.asked_about(&incoming.params);
                    let _ = asked.send(requests::Asked {
                        request: incoming,
                        round,
                        item,
                    });
                    continue;
                }
                None => break Err(provider_error("Codex stopped before it finished the turn")),
            };
            codex_turns.note(&notification);
            let told_call = record_told_call(state, request, codex_turns, &notification).await;
            let params = &notification.params;
            if !codex_turns.include(params) {
                tracing::debug!(method = %notification.method, "ignoring a Codex notification of another turn");
                continue;
            }
            // What Codex did for the turn is in its record, whichever of its
            // agents did it.
            if let Some(piece) = work.note(&notification) {
                record_piece(state, turn, &piece).await;
            }
            if !is_this_turn(params) {
                continue;
            }
            match notification.method.as_str() {
                "model/rerouted" => reroute(&mut serving_model, params),
                "item/agentMessage/delta" => {
                    if let Some(delta) = params["delta"].as_str() {
                        record_output_model(&serving_model);
                        streamed_messages
                            .insert(params["itemId"].as_str().unwrap_or_default().to_owned());
                        reply.push(delta);
                    }
                }
                "item/reasoning/summaryTextDelta" | "item/reasoning/textDelta" => {
                    if let Some(delta) = params["delta"].as_str() {
                        record_output_model(&serving_model);
                        pending_reasoning.push_str(delta);
                    }
                }
                "item/completed" => {
                    let item = &params["item"];
                    if item["type"] == "agentMessage"
                        && !streamed_messages.contains(item["id"].as_str().unwrap_or_default())
                        && let Some(text) = item["text"].as_str()
                    {
                        record_output_model(&serving_model);
                        reply.push(text);
                    }
                }
                "thread/tokenUsage/updated" if told_call => {
                    // Each notification is of one model call: an attempt
                    // that calls a tool makes several, and took what they
                    // took together.
                    let call = last_call(params).and_then(CallsUsage::of_call);
                    attempt_usage = if attempt_told {
                        attempt_usage
                            .zip(call)
                            .map(|(calls, call)| calls.with(call))
                    } else {
                        call
                    };
                    attempt_told = true;
                }
                "turn/completed" => {
                    if params.pointer("/turn/status").and_then(Value::as_str) != Some("completed") {
                        break Err(provider_error(
                            params
                                .pointer("/turn/error/message")
                                .and_then(Value::as_str)
                                .unwrap_or("Codex turn failed"),
                        ));
                    }
                    record_output_model(&serving_model);
                    break Ok(());
                }
                // Noted with the rest of Codex's work above.
                "item/started"
                | "item/updated"
                | "item/fileChange/patchUpdated"
                | "rawResponseItem/completed" => {}
                method => tracing::debug!(%method, "ignoring unsupported Codex notification"),
            }
        };
        // What is still being served is seen to its end: heard out where the
        // round completed, and stopped where the turn is ending.
        if outcome.is_err() {
            turn.stop();
        }
        drop(asked);
        let outcome = match served {
            Some(()) => outcome,
            None => {
                let rest = serving.await;
                outcome.and(rest)
            }
        };
        if outcome.is_err() {
            record_unread(state, request, events, codex_turns, work).await;
        }
        if !pending_reasoning.is_empty() {
            turn.send(AgentEvent::ProviderReasoningCaptured {
                turn_id,
                round,
                content: pending_reasoning,
                details: None,
            });
        }
        request.settle_round(
            round,
            match &outcome {
                Ok(()) => swage_agent::ProviderRoundOutcome::Responded {
                    tool_calls: attempt_tool_count,
                },
                Err(error @ AgentError::ProviderFailed(_)) => {
                    swage_agent::ProviderRoundOutcome::Failed {
                        message: error.to_string(),
                    }
                }
                Err(_) => swage_agent::ProviderRoundOutcome::Interrupted,
            },
        );
        outcome?;
        request.required_step_error()?;
        if let Some(steps) = request
            .model_call_steps
            .as_ref()
            .filter(|steps| steps.serves_after())
        {
            // The round's calls ran inside it, so the reply reaches the steps
            // closed; Codex's own thread keeps the model's words.
            let whole = ModelReply {
                text: std::mem::take(&mut reply.current),
                tool_calls: Vec::new(),
                finish_reason: FinishReason::Stop,
            };
            tokio::select! {
                biased;
                () = turn.stopped() => return Err(AgentError::Cancelled),
                settled = steps.after(round, whole, ReplyCalls::Closed) => {
                    reply.settle(settled.text);
                }
            }
            request.required_step_error()?;
        }

        usage = usage
            .zip(attempt_usage)
            .map(|(turn, attempt)| turn.with(attempt));

        let Some(validator) = validator.as_ref() else {
            break;
        };
        if let Some(value) = extract_json_values(&reply.current)
            .into_iter()
            .rfind(|value| validator.validate(value).is_ok())
        {
            structured_output = Some(value);
            break;
        }
        let refused = turn.safe_reply(&reply.current);
        reply.refuse_attempt(&refused);
        let errors = vec![SchemaValidationError {
            path: String::new(),
            message: "Codex output did not match the required JSON schema".into(),
        }];
        if attempt == config.max_output_retries {
            if let Some(usage) = usage {
                record_usage(state, turn_id, usage.input, usage.output).await?;
            }
            let attempts = attempt + 1;
            *schema_failure = Some(AgentEvent::OutputSchemaFailed {
                turn_id,
                attempts,
                errors,
            });
            return Err(AgentError::OutputSchemaFailed {
                attempts,
                final_reply: refused,
            });
        }
        turn.send(AgentEvent::OutputSchemaRetry {
            turn_id,
            attempt: attempt + 1,
            max_retries: config.max_output_retries,
            errors,
        });
    }
    // Before the turn reads as completed: what is still going is stopped
    // with it, and its total is no more than Codex has told.
    record_unread(state, request, events, codex_turns, work).await;
    record_unfinished(state, turn, work).await;
    if codex_turns.agent_cut_short() {
        turn_cost::call_untold(turn_id);
    }
    let response = turn.safe_reply(&reply.current);
    state.storage.update_response(turn_id, &response).await?;
    state
        .storage
        .append_message(AppendMessage {
            client_id: None,
            thread_id: request.thread_id(),
            attachments: Vec::new(),
            turn_id: Some(turn_id),
            role: Role::Assistant,
            origin: swage_storage::MessageOrigin::Assistant,
            delivered: false,
            content: response.clone(),
            agent_id: config.agent_id.clone(),
        })
        .await?;
    reply.recorded = true;
    if let Some(usage) = usage {
        record_usage(state, turn_id, usage.input, usage.output).await?;
    }
    // The structured result is kept before the turn reads as completed.
    if let Some(structured) = structured_output.as_ref() {
        state
            .storage
            .update_structured_output(turn_id, structured)
            .await?;
    }
    state
        .storage
        .update_turn_state(turn_id, TurnState::Completed)
        .await?;
    state
        .storage
        .update_state(request.thread_id(), ThreadState::Idle)
        .await?;
    turn.send(AgentEvent::TurnCompleted {
        incomplete_reason: None,
        incomplete_account: None,
        turn_id,
        input_tokens: usage.map(|usage| usage.input),
        output_tokens: usage.map(|usage| usage.output),
        // Codex reports what its cache served and wrote, and nothing of
        // how long a write is kept.
        cached_input: swage_protocol::client::runtime_settings::CachedInput {
            read: usage.map_or(0, |usage| usage.cached),
            written: usage.map_or(0, |usage| usage.cache_written),
            written_for_longer: 0,
        },
        tool_calls_count: tool_count,
        structured_output: structured_output.clone(),
    });
    Ok(OutboundMessage {
        incomplete_reason: None,
        response,
        turn_id,
        input_tokens: usage.map_or(0, |usage| usage.input),
        output_tokens: usage.map_or(0, |usage| usage.output),
        tool_calls_count: tool_count,
        structured_output,
    })
}

/// Take in that Codex moved the turn to another model.
fn reroute(serving: &mut Option<TurnServingModel>, params: &Value) {
    if let Some(model) = serving
        && let Some(target) = params["toModel"].as_str()
    {
        model.model_id = target.to_owned();
    }
}

/// What Codex reported of the model call it last made.
fn last_call(params: &Value) -> Option<&Value> {
    params
        .pointer("/tokenUsage/last")
        .or_else(|| params.get("last"))
}

/// What model calls took together, as Codex reported each of them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct CallsUsage {
    /// Everything the calls read, what Codex's prompt cache served included.
    input: u32,
    output: u32,
    /// Of `input`, what the prompt cache served.
    cached: u32,
    /// Of `input`, what was written to the prompt cache.
    cache_written: u32,
}

impl CallsUsage {
    /// One call's usage from `last`, what Codex reported of its last model
    /// call; `None` where it gave no count of what the call read or wrote.
    fn of_call(last: &Value) -> Option<Self> {
        let count = |key: &str| u32::try_from(last.get(key)?.as_u64()?).ok();
        Some(Self {
            input: count("inputTokens")?,
            output: count("outputTokens")?,
            cached: count("cachedInputTokens").unwrap_or(0),
            cache_written: count("cacheWriteInputTokens").unwrap_or(0),
        })
    }

    fn with(self, more: Self) -> Self {
        Self {
            input: self.input.saturating_add(more.input),
            output: self.output.saturating_add(more.output),
            cached: self.cached.saturating_add(more.cached),
            cache_written: self.cache_written.saturating_add(more.cache_written),
        }
    }
}

async fn record_usage(
    state: &AppState,
    turn_id: Uuid,
    input_tokens: u32,
    output_tokens: u32,
) -> Result<(), AgentError> {
    state
        .storage
        .update_tokens(turn_id, i64::from(input_tokens), i64::from(output_tokens))
        .await?;
    Ok(())
}

/// The session's tools Codex's model may call. One that asks first is
/// offered: the turn asks when it is called.
fn dynamic_tools(turn: &HostedTurn) -> Vec<DynamicToolSpec> {
    turn.dispatcher()
        .map(ToolDispatcher::tool_definitions)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|definition| {
            Some(DynamicToolSpec::function(
                definition.get("name")?.as_str()?.to_string(),
                definition.get("description")?.as_str()?.to_string(),
                definition.get("parameters")?.clone(),
            ))
        })
        .collect()
}

fn render_context(messages: &[ChatMessage]) -> String {
    messages
        .iter()
        .map(|message| format!("{:?}: {}", message.role(), message.text_content()))
        .collect::<Vec<_>>()
        .join("\n\n")
}

async fn record_audit(
    storage: &Arc<dyn Storage>,
    session_id: Uuid,
    turn_id: Uuid,
    event_kind: &str,
    summary: &str,
    metadata: Value,
) -> Result<(), StorageError> {
    storage
        .create_audit_event(NewAuditEvent {
            id: Uuid::new_v4().to_string(),
            session_id: Some(session_id),
            entity_kind: "turn".to_string(),
            entity_id: turn_id.to_string(),
            event_kind: event_kind.to_string(),
            summary: summary.to_string(),
            metadata,
        })
        .await
        .map(|_| ())
}

/// Record a piece of Codex's work.
async fn record_piece(state: &AppState, turn: &HostedTurn, piece: &Piece) {
    let summary = piece.summary();
    let recorded = record_audit(
        &state.storage,
        turn.execution().session_id,
        turn.execution().turn_id,
        "codex_item",
        summary,
        json!({
            "codex_thread_id":piece.thread_id,
            "codex_turn_id":piece.turn_id,
            "item":piece.item,
        }),
    )
    .await;
    if let Err(error) = recorded {
        tracing::warn!(%error, summary, "failed to record a piece of Codex's work");
    }
}

/// Record what Codex has started for the turn and not finished.
async fn record_unfinished(state: &AppState, turn: &HostedTurn, work: &mut Work) {
    for piece in work.take_unfinished() {
        record_piece(state, turn, &piece).await;
    }
}

fn reported_model(request: &CodexTurnRequest, response: &Value) -> Option<TurnServingModel> {
    Some(TurnServingModel {
        model_id: response["model"].as_str()?.to_owned(),
        provider: response["modelProvider"].as_str()?.to_owned(),
        provider_id: request.provider_id.clone(),
    })
}

fn provider_error(message: impl Into<String>) -> AgentError {
    AgentError::ProviderFailed(swage_core::ProviderError::InvalidResponse(message.into()))
}

/// Record the model call `notification` tells of, where it tells of one that
/// a Codex turn doing this turn's work made, and say whether it does.
async fn record_told_call(
    state: &AppState,
    request: &CodexTurnRequest,
    codex_turns: &mut CodexTurns,
    notification: &ServerEvent,
) -> bool {
    let Some(call) = codex_turns.told_call(notification) else {
        return false;
    };
    record_call(state, request, call).await;
    true
}

/// Record one model call Codex made inside a turn, in the turn's cost and
/// the record of prompt-cache use, from the usage it reported for the call.
/// Codex sends its requests itself, so the call is judged by its own report
/// alone, and has no `completion` event for its record to name.
async fn record_call(state: &AppState, request: &CodexTurnRequest, call: ToldCall<'_>) {
    let usage = call.usage;
    let count = |key: &str| {
        usage?
            .get(key)
            .and_then(Value::as_u64)
            .and_then(|count| u32::try_from(count).ok())
    };
    let input_tokens = count("inputTokens");
    let output_tokens = count("outputTokens");
    let reported = swage_core::TokenUsage::new(input_tokens.unwrap_or(0), 0).with_cache(
        count("cachedInputTokens"),
        count("cacheWriteInputTokens"),
        None,
    );
    let judgement = crate::prompt_cache::Judgement::alone(&reported);
    let observation = swage_storage::PromptCacheObservation {
        call_id: Uuid::new_v4(),
        observed_at: chrono::Utc::now(),
        provider_id: request
            .provider_id
            .clone()
            .unwrap_or_else(|| "codex".to_owned()),
        // An agent can run on another model than the turn's, so where Codex
        // names none for it, its model is not known and has no price.
        model: call.model.unwrap_or_else(|| {
            if call.by_agent {
                String::new()
            } else {
                request.model.clone()
            }
        }),
        session_id: Some(request.turn.execution().session_id),
        turn_id: Some(request.turn_id()),
        input_tokens,
        cache_read_tokens: reported.cache_read_input_tokens,
        cache_write_tokens: reported.cache_write_input_tokens,
        cache_write_long_tokens: None,
        output_tokens,
        verdict: judgement.verdict,
        changed_at: None,
        wait_ms: None,
        expected_tokens: None,
        stated_lifetime_seconds: None,
    };
    // The figures Codex gives for the reply leave out its agents' calls.
    let part = if call.by_agent {
        turn_cost::Part::Beside
    } else {
        turn_cost::Part::Program
    };
    // Codex tells of a call once it has ended.
    crate::model_calls::record_program_call(state, observation, part, true).await;
}
#[cfg(test)]
mod tests {
    use super::requests::path_within;
    use super::*;
    use std::path::Path;
    use swage_agent::AgentConfig;
    use swage_agent::approval::{AnswerScope, ApprovalDecisionValue};
    use swage_core::Effort;
    use swage_protocol::client::permission::PermissionPreset;
    use swage_storage::store::{AuditStore, ToolCallStore};
    use swage_storage::{NewTurn, SessionStore, ThreadStore, TurnStore};
    use swage_tool::permission::{PermissionConfig, RequireApprovalEntry};
    use swage_tool::session_policy::{SessionPolicy, TurnAttendance, TurnCallPolicy};
    use swage_tool::tool::Tool;
    use tokio_util::sync::CancellationToken;

    use crate::test_support::NamedTool;

    fn permissions(allow: &[&str], approval: &[&str]) -> PermissionConfig {
        PermissionConfig {
            allow: allow.iter().map(|value| (*value).to_string()).collect(),
            deny: Vec::new(),
            bundles: Default::default(),
            require_approval: approval
                .iter()
                .map(|value| RequireApprovalEntry {
                    tool_name: (*value).to_string(),
                    timeout_secs: None,
                    timeout_policy: None,
                })
                .collect(),
        }
    }

    /// A session's tools that stand for what Codex does itself.
    fn own_action_tools() -> [Arc<dyn Tool>; 3] {
        ["shell", "file_edit", "file_write"]
            .map(|name| Arc::new(NamedTool::new(name)) as Arc<dyn Tool>)
    }

    /// A dispatcher over `tools` with the grants given, for a session under
    /// `preset` that asks for the sandbox and has it.
    fn dispatcher_for(
        tools: impl IntoIterator<Item = Arc<dyn Tool>>,
        permissions: PermissionConfig,
        preset: PermissionPreset,
        attendance: TurnAttendance,
    ) -> ToolDispatcher {
        ToolDispatcher::new(
            Arc::clone(ToolDispatcher::allow_all(tools).registry()),
            permissions,
            Arc::new(swage_tool::rate_limit::RateLimiter::new()),
            swage_tool::rate_limit::RateLimitConfig::default(),
            Arc::new(swage_safety::LeakDetector::default()),
            false,
        )
        .with_call_policy(TurnCallPolicy {
            session: SessionPolicy {
                preset,
                sandbox_enabled: true,
                skip_questions: false,
                allow_unanswered_unattended: false,
            },
            attendance,
            sandboxed: true,
        })
    }

    fn workspace_config() -> AgentConfig {
        AgentConfig::new("gateway").with_workspace("/work", vec!["/work".into()])
    }

    /// What the commands of a session working in `/work` may reach.
    fn workspace_reach() -> swage_sandbox::SandboxConfig {
        swage_sandbox::SandboxConfig::builder()
            .working_directory("/work")
            .write_path("/work")
            .build()
            .unwrap()
    }

    /// What the record grants, and what it grants once the person has been
    /// asked something.
    struct Granted {
        reach: swage_sandbox::SandboxConfig,
        once_asked: Option<swage_sandbox::SandboxConfig>,
        asked: Arc<std::sync::atomic::AtomicBool>,
    }

    #[async_trait::async_trait]
    impl crate::turn::GrantedReach for Granted {
        async fn reach(&self) -> Result<swage_sandbox::SandboxConfig, swage_core::SandboxError> {
            let asked = self.asked.load(std::sync::atomic::Ordering::SeqCst);
            let once_asked = self.once_asked.as_ref().filter(|_| asked);
            Ok(once_asked.unwrap_or(&self.reach).clone())
        }
    }

    /// A turn run against a scripted App Server.
    struct Scripted {
        scenario: Value,
        dispatcher: ToolDispatcher,
        config: AgentConfig,
        reach: swage_sandbox::SandboxConfig,
        reach_once_asked: Option<swage_sandbox::SandboxConfig>,
        effort: Option<ResolvedEffort>,
        fail_audit_writes: bool,
        cancellation: CancellationToken,
        model_call_steps: Option<Arc<dyn ModelCallSteps>>,
        step_failures: Option<Arc<crate::turn_graph::steps::StepFailurePolicy>>,
        /// What the person answers each question with, in turn. A question
        /// past the last is left open.
        answers: Vec<(ApprovalDecisionValue, AnswerScope)>,
        /// Stop the turn once a question is open that nobody answers.
        stops_at_an_open_question: bool,
        /// Say that the record's grants changed when a question opens, before
        /// it is answered.
        grants_change_at_a_question: bool,
        /// The Codex thread the conversation has, and what it was started
        /// with.
        kept_thread: Option<(String, String)>,
        /// Whether the app server serving the turn is the one that started
        /// the kept thread.
        same_server: bool,
        /// What the turn's models cost.
        price: Option<swage_config::ModelPricing>,
    }

    struct Ran {
        result: Result<OutboundMessage, AgentError>,
        frames: Vec<Value>,
        storage: Arc<crate::test_support::MockStorage>,
        events: Vec<AgentEvent>,
    }

    impl Ran {
        async fn turn(&self) -> swage_storage::Turn {
            let db = self.storage.db.lock().await;
            db.turns.values().next().expect("the scripted turn").clone()
        }

        fn questions(&self) -> Vec<(String, Value)> {
            self.events
                .iter()
                .filter_map(|event| match event {
                    AgentEvent::ApprovalRequired {
                        tool_name,
                        tool_arguments,
                        ..
                    } => Some((
                        tool_name.clone().unwrap_or_default(),
                        tool_arguments.clone().unwrap_or_default(),
                    )),
                    _ => None,
                })
                .collect()
        }

        fn shown(&self) -> String {
            self.events
                .iter()
                .filter_map(|event| match event {
                    AgentEvent::Token { content } => Some(content.as_str()),
                    _ => None,
                })
                .collect()
        }
    }

    impl Scripted {
        fn new(scenario: Value) -> Self {
            Self {
                scenario,
                dispatcher: ToolDispatcher::allow_all(Vec::<Arc<dyn Tool>>::new()),
                config: workspace_config(),
                reach: workspace_reach(),
                reach_once_asked: None,
                effort: None,
                fail_audit_writes: false,
                cancellation: CancellationToken::new(),
                model_call_steps: None,
                step_failures: None,
                answers: Vec::new(),
                stops_at_an_open_question: false,
                grants_change_at_a_question: false,
                kept_thread: None,
                same_server: true,
                price: None,
            }
        }

        async fn run(self) -> Ran {
            let storage = Arc::new(crate::test_support::MockStorage::new());
            let (mut state, session_id) =
                crate::test_support::make_state_with_storage(Vec::new(), Arc::clone(&storage))
                    .await;
            if let Some(price) = self.price {
                let mut config = state.active_config();
                for model in ["fake-codex", "fallback"] {
                    let models = &mut config.runtime.pricing.models;
                    models.insert(model.into(), price.clone());
                }
                let provider = state.active_provider();
                state.replace_runtime(config, provider, ToolDispatcher::allow_all(vec![]));
            }
            let thread = state
                .storage
                .list_by_session(session_id)
                .await
                .unwrap()
                .into_iter()
                .next()
                .unwrap();
            let turn = state
                .storage
                .create_turn(NewTurn {
                    thread_id: thread.id,
                    agent_id: "gateway".to_string(),
                    state: TurnState::Pending,
                    user_input: Some("scripted turn".to_string()),
                    parent_turn_id: None,
                })
                .await
                .unwrap();
            if let Some((codex_thread, setup)) = &self.kept_thread {
                let threads = &state.storage;
                threads
                    .set_codex_thread_id(thread.id, Some(codex_thread))
                    .await
                    .unwrap();
                threads
                    .set_codex_thread_setup_json(thread.id, Some(setup))
                    .await
                    .unwrap();
            }
            if self.fail_audit_writes {
                storage.fail_audit_writes();
            }
            let (client_side, server_side) = tokio::io::duplex(64 * 1024);
            let (client_read, client_write) = tokio::io::split(client_side);
            let (server_read, server_write) = tokio::io::split(server_side);
            let client =
                AppServerClient::new(client_write, client_read, std::time::Duration::from_secs(2));
            if let Some((codex_thread, _)) = self.kept_thread.as_ref().filter(|_| self.same_server)
            {
                client.note_started(codex_thread);
            }
            state.codex_supervisor = swage_codex::AppServerSupervisor::with_client(
                swage_codex::AppServerConfig::codex("/tmp/swage-codex-scenario".into()),
                client,
            );
            let scenario = self.scenario;
            let mut server = tokio::spawn(async move {
                swage_codex::fake::run_scenario(
                    &scenario,
                    tokio::io::BufReader::new(server_read),
                    server_write,
                )
                .await
            });
            let (event_tx, mut events) = mpsc::unbounded_channel();
            let failure_wording = crate::turn::TurnFailureWording::new("fake-codex", None);
            let mut agent = swage_agent::AgentBuilder::new()
                .config(self.config)
                .provider(Arc::new(swage_provider::UnsupportedLlmProvider::new(
                    "Codex runs the model",
                )))
                .storage(state.storage.clone())
                .tool_dispatcher(self.dispatcher)
                .approval_registrar(crate::turn::build_approval_registrar(
                    state.approval_channels.clone(),
                ))
                .interruption(Arc::clone(&state.turn_interruption));
            if let Some(policy) = &self.step_failures {
                agent = agent.required_step_failure(policy.stop_reason());
            }
            let asked = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let request = CodexTurnRequest {
                turn: HostedTurn::new(
                    agent.build().expect("the turn's agent"),
                    swage_agent::context::TurnExecutionContext {
                        session_id,
                        thread_id: thread.id,
                        turn_id: turn.id,
                        topic_id: None,
                    },
                    Vec::new(),
                    event_tx,
                    self.cancellation.clone(),
                ),
                reach: Some(Arc::new(Granted {
                    reach: self.reach,
                    once_asked: self.reach_once_asked,
                    asked: Arc::clone(&asked),
                })),
                model: "fake-codex".to_string(),
                provider_id: Some("test-codex".into()),
                effort: self.effort,
                user_message: "scripted turn".to_string(),
                model_call_steps: self.model_call_steps,
                step_failures: self.step_failures,
                failure_wording,
            };
            // As the turn's coordinator does before it hands the turn over.
            let costs = crate::completion_record::turn_cost::TurnCosts::watch(&state, turn.id);
            crate::completion_record::turn_cost::reply_unrecorded(turn.id);
            let person_state = state.clone();
            let mut answers = self.answers.into_iter();
            let stops = self.stops_at_an_open_question;
            let grants_change = self.grants_change_at_a_question;
            let cancellation = self.cancellation;
            let person = tokio::spawn(async move {
                let mut seen = Vec::new();
                while let Some(event) = events.recv().await {
                    if let AgentEvent::TurnCompleted {
                        turn_id,
                        input_tokens,
                        output_tokens,
                        ..
                    } = &event
                    {
                        // As the turn's context does once it is told this.
                        let took = input_tokens.zip(*output_tokens);
                        let took = took.map(|(read, wrote)| i64::from(read) + i64::from(wrote));
                        let prices = person_state.active_config().runtime.pricing;
                        turn_cost::completed(*turn_id, &prices, None, took).await;
                    }
                    if let AgentEvent::ApprovalRequired { approval_id, .. } = &event {
                        asked.store(true, std::sync::atomic::Ordering::SeqCst);
                        if grants_change {
                            person_state.sandbox_grants.changed();
                        }
                        if let Some((decision, scope)) = answers.next() {
                            let approval = person_state
                                .storage
                                .get_approval(*approval_id)
                                .await
                                .unwrap()
                                .expect("the question is recorded before it is asked");
                            crate::approval_scope::decide_approval(
                                &person_state,
                                &approval,
                                swage_agent::ApprovalDecision {
                                    decision,
                                    scope,
                                    reason: None,
                                },
                                &[],
                            )
                            .await
                            .unwrap_or_else(|_| panic!("the answer is taken"));
                        } else if stops {
                            cancellation.cancel();
                        }
                    }
                    seen.push(event);
                }
                seen
            });
            let result = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                Box::pin(run_turn(state, request)),
            )
            .await
            .expect("scripted turn timed out");
            drop(costs);
            let frames = match tokio::time::timeout(
                std::time::Duration::from_millis(100),
                &mut server,
            )
            .await
            {
                Ok(server) => server
                    .expect("scenario task panicked")
                    .expect("scenario mismatch"),
                Err(_elapsed) if result.is_ok() => {
                    server.abort();
                    Vec::new()
                }
                Err(elapsed) => {
                    panic!("scenario server did not finish ({elapsed}); turn result: {result:?}")
                }
            };
            Ran {
                result,
                frames,
                storage,
                events: person.await.expect("the person's side"),
            }
        }
    }

    async fn run_scripted_turn(
        scenario: Value,
        dispatcher: ToolDispatcher,
    ) -> (
        Result<OutboundMessage, AgentError>,
        Vec<Value>,
        Arc<crate::test_support::MockStorage>,
        Vec<AgentEvent>,
    ) {
        run_scripted_turn_inner(
            scenario,
            dispatcher,
            None,
            workspace_config(),
            CancellationToken::new(),
            None,
            None,
        )
        .await
    }

    async fn run_scripted_turn_inner(
        scenario: Value,
        dispatcher: ToolDispatcher,
        effort: Option<ResolvedEffort>,
        config: AgentConfig,
        cancellation: CancellationToken,
        model_call_steps: Option<Arc<dyn ModelCallSteps>>,
        step_failures: Option<Arc<crate::turn_graph::steps::StepFailurePolicy>>,
    ) -> (
        Result<OutboundMessage, AgentError>,
        Vec<Value>,
        Arc<crate::test_support::MockStorage>,
        Vec<AgentEvent>,
    ) {
        let Ran {
            result,
            frames,
            storage,
            events,
        } = Scripted {
            dispatcher,
            config,
            effort,
            cancellation,
            model_call_steps,
            step_failures,
            ..Scripted::new(scenario)
        }
        .run()
        .await;
        (result, frames, storage, events)
    }

    async fn run_scripted_turn_with_effort(
        scenario: Value,
        dispatcher: ToolDispatcher,
        effort: Option<ResolvedEffort>,
    ) -> (
        Result<OutboundMessage, AgentError>,
        Vec<Value>,
        Arc<crate::test_support::MockStorage>,
        Vec<AgentEvent>,
    ) {
        run_scripted_turn_inner(
            scenario,
            dispatcher,
            effort,
            workspace_config(),
            CancellationToken::new(),
            None,
            None,
        )
        .await
    }

    async fn run_scripted_turn_with_config(
        scenario: Value,
        dispatcher: ToolDispatcher,
        config: AgentConfig,
    ) -> (
        Result<OutboundMessage, AgentError>,
        Vec<Value>,
        Arc<crate::test_support::MockStorage>,
        Vec<AgentEvent>,
    ) {
        run_scripted_turn_inner(
            scenario,
            dispatcher,
            None,
            config,
            CancellationToken::new(),
            None,
            None,
        )
        .await
    }

    async fn run_scripted_turn_with_schema(
        scenario: Value,
        schema: Value,
    ) -> Result<OutboundMessage, AgentError> {
        run_scripted_turn_with_config(
            scenario,
            ToolDispatcher::allow_all(Vec::<Arc<dyn Tool>>::new()),
            workspace_config().with_output_schema(schema, 0),
        )
        .await
        .0
    }

    fn successful_turn_notifications() -> Vec<Value> {
        vec![
            json!({"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"delta":"done"}}),
            json!({"jsonrpc":"2.0","method":"turn/completed","params":{"turn":{"id":"fake-turn","status":"completed","error":null}}}),
        ]
    }

    #[tokio::test]
    async fn codex_serving_models_follow_the_reported_reroute() {
        let mut turn = vec![
            json!({"jsonrpc":"2.0","id":"$request_id","result":{"turn":{"id":"fake-turn"}}}),
            json!({"jsonrpc":"2.0","method":"model/rerouted","params":{
                "threadId":"fake-thread","turnId":"other-turn","toModel":"wrong-turn"
            }}),
            json!({"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"delta":"opening"}}),
            json!({"jsonrpc":"2.0","method":"model/rerouted","params":{
                "threadId":"fake-thread","turnId":"fake-turn","toModel":"fallback"
            }}),
        ];
        turn.extend(successful_turn_notifications());
        let scenario = json!({"keepOpen":true,"steps":[
            {
                "receive":{"method":"thread/start"},
                "send":[{"jsonrpc":"2.0","id":"$request_id","result":{
                    "thread":{"id":"fake-thread"},"model":"original","modelProvider":"serving-backend"
                }}]
            },
            {"receive":{"method":"turn/start"},"send":turn}
        ]});
        let (result, _, _, events) = run_scripted_turn_inner(
            scenario,
            ToolDispatcher::allow_all(vec![]),
            None,
            AgentConfig::new("gateway").with_workspace("/work", vec!["/work".into()]),
            CancellationToken::new(),
            None,
            None,
        )
        .await;
        result.unwrap();
        let models: Vec<_> = events
            .into_iter()
            .filter_map(|event| match event {
                AgentEvent::RuntimeModelServed { model, .. } => Some(model),
                _ => None,
            })
            .collect();
        assert_eq!(
            models,
            ["original", "fallback"].map(|model_id| TurnServingModel {
                model_id: model_id.into(),
                provider: "serving-backend".into(),
                provider_id: Some("test-codex".into()),
            })
        );
    }

    /// Rewrites each reply's text to a fixed answer and records what it saw.
    struct RewriteReply {
        seen: std::sync::Mutex<Vec<(usize, ModelReply, ReplyCalls)>>,
    }

    #[async_trait::async_trait]
    impl ModelCallSteps for RewriteReply {
        async fn before(&self, _round: usize, messages: Vec<ChatMessage>) -> Vec<ChatMessage> {
            messages
        }

        fn serves_after(&self) -> bool {
            true
        }

        async fn after(&self, round: usize, reply: ModelReply, calls: ReplyCalls) -> ModelReply {
            self.seen
                .lock()
                .unwrap()
                .push((round, reply.clone(), calls));
            ModelReply {
                text: "{\"answer\":\"edited\"}".into(),
                ..reply
            }
        }
    }

    /// Adds a note to the context and records each round it saw; serves
    /// nothing after the call.
    struct NoteContext {
        rounds: std::sync::Mutex<Vec<usize>>,
    }

    #[async_trait::async_trait]
    impl ModelCallSteps for NoteContext {
        async fn before(&self, round: usize, mut messages: Vec<ChatMessage>) -> Vec<ChatMessage> {
            self.rounds.lock().unwrap().push(round);
            messages.push(ChatMessage::new(Role::System, "Keep to the brief."));
            messages
        }

        fn serves_after(&self) -> bool {
            false
        }

        async fn after(&self, _round: usize, reply: ModelReply, _calls: ReplyCalls) -> ModelReply {
            unreachable!("no step is served after the call: {reply:?}")
        }
    }

    #[tokio::test]
    async fn a_step_before_the_model_call_edits_the_context_a_codex_thread_is_handed() {
        let mut turn =
            vec![json!({"jsonrpc":"2.0","id":"$request_id","result":{"turn":{"id":"fake-turn"}}})];
        turn.extend(successful_turn_notifications());
        let scenario = json!({"keepOpen":true,"steps":[
            {
                "receive":{"method":"thread/start"},
                "send":[{"jsonrpc":"2.0","id":"$request_id","result":{"thread":{"id":"fake-thread"}}}]
            },
            {"receive":{"method":"turn/start"},"send":turn}
        ]});
        let steps = Arc::new(NoteContext {
            rounds: std::sync::Mutex::new(Vec::new()),
        });
        let (result, _, _, events) = run_scripted_turn_inner(
            scenario,
            ToolDispatcher::allow_all(Vec::<Arc<dyn Tool>>::new()),
            None,
            AgentConfig::new("gateway").with_workspace("/work", vec!["/work".into()]),
            CancellationToken::new(),
            Some(steps.clone() as Arc<dyn ModelCallSteps>),
            None,
        )
        .await;
        assert_eq!(result.expect("the turn completes").response, "done");

        assert_eq!(*steps.rounds.lock().unwrap(), [1], "one visit, as round 1");
        let start = events
            .iter()
            .find_map(|event| match event {
                AgentEvent::ProviderRequestPrepared { request, .. }
                    if request["method"] == "thread/start" =>
                {
                    Some(request.clone())
                }
                _ => None,
            })
            .expect("the thread/start request");
        assert!(
            start["params"]["developerInstructions"]
                .as_str()
                .unwrap()
                .contains("Keep to the brief."),
            "{start}"
        );
        let tokens: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                AgentEvent::Token { content } => Some(content.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            tokens,
            ["done"],
            "nothing is held without a step after the call"
        );
    }

    #[tokio::test]
    async fn steps_after_the_model_call_edit_a_codex_round_before_it_is_checked_or_shown() {
        let scenario = json!({"keepOpen":true,"steps":[
            {
                "receive":{"method":"thread/start"},
                "send":[{"jsonrpc":"2.0","id":"$request_id","result":{"thread":{"id":"fake-thread"}}}]
            },
            {
                "receive":{"method":"turn/start"},
                "send":[
                    {"jsonrpc":"2.0","id":"$request_id","result":{"turn":{"id":"fake-turn"}}},
                    {"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"delta":"not "}},
                    {"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"delta":"json"}},
                    {"jsonrpc":"2.0","method":"turn/completed","params":{"turn":{"id":"fake-turn","status":"completed","error":null}}}
                ]
            }
        ]});
        let steps = Arc::new(RewriteReply {
            seen: std::sync::Mutex::new(Vec::new()),
        });
        let (result, _, storage, events) = run_scripted_turn_inner(
            scenario,
            ToolDispatcher::allow_all(Vec::<Arc<dyn Tool>>::new()),
            None,
            AgentConfig::new("gateway")
                .with_workspace("/work", vec!["/work".into()])
                .with_output_schema(
                    json!({
                        "type": "object",
                        "properties": {"answer": {"type": "string"}},
                        "required": ["answer"]
                    }),
                    0,
                ),
            CancellationToken::new(),
            Some(steps.clone() as Arc<dyn ModelCallSteps>),
            None,
        )
        .await;
        let result = result.expect("the edited reply satisfies the schema");

        assert_eq!(result.response, "{\"answer\":\"edited\"}");
        assert_eq!(result.structured_output, Some(json!({"answer": "edited"})));
        let seen = steps.seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].0, 1);
        assert_eq!(seen[0].1.text, "not json");
        assert_eq!(seen[0].2, ReplyCalls::Closed);
        let tokens: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                AgentEvent::Token { content } => Some(content.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            tokens,
            ["{\"answer\":\"edited\"}"],
            "the held round is sent once, as edited"
        );
        let sessions = storage.list_sessions_by_agent_id("gateway").await.unwrap();
        let threads = storage.list_by_session(sessions[0].id).await.unwrap();
        let turns = storage.list_turns_by_thread(threads[0].id).await.unwrap();
        assert_eq!(
            turns[0].assistant_response.as_deref(),
            Some("{\"answer\":\"edited\"}")
        );
    }

    #[tokio::test]
    async fn codex_output_schema_uses_the_last_valid_json_value() {
        let scenario = json!({"keepOpen":true,"steps":[
            {
                "receive":{"method":"thread/start"},
                "send":[{"jsonrpc":"2.0","id":"$request_id","result":{"thread":{"id":"fake-thread"}}}]
            },
            {
                "receive":{"method":"turn/start"},
                "send":[
                    {"jsonrpc":"2.0","id":"$request_id","result":{"turn":{"id":"fake-turn"}}},
                    {"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"delta":"Draft:\n```json\n{\"answer\":\"draft\"}\n```\nFinal: {\"answer\":\"done\"}"}},
                    {"jsonrpc":"2.0","method":"turn/completed","params":{"turn":{"id":"fake-turn","status":"completed","error":null}}}
                ]
            }
        ]});
        let result = run_scripted_turn_with_schema(
            scenario,
            json!({
                "type": "object",
                "properties": {"answer": {"type": "string"}},
                "required": ["answer"],
                "additionalProperties": false
            }),
        )
        .await
        .expect("the final schema-valid Codex value should win");

        assert_eq!(result.structured_output, Some(json!({"answer": "done"})));
    }

    #[tokio::test]
    async fn resolved_codex_levels_and_clamps_reach_the_turn_start_request() {
        for (requested, expected) in [
            (Effort::Low, "low"),
            (Effort::Medium, "medium"),
            (Effort::High, "high"),
            (Effort::Xhigh, "xhigh"),
            (Effort::Max, "xhigh"),
            (Effort::Off, "low"),
        ] {
            let resolved = swage_core::resolve_effort(
                requested,
                &swage_config::effort_control::codex_effort_capability("gpt-5.3-codex")
                    .expect("documented Codex model"),
            );
            let notifications = successful_turn_notifications();
            let scenario = json!({"keepOpen":true,"steps":[
                {
                    "receive":{"method":"thread/start"},
                    "send":[{"jsonrpc":"2.0","id":"$request_id","result":{"thread":{"id":"fake-thread"}}}]
                },
                {
                    "receive":{"method":"turn/start","params":{"effort":expected}},
                    "send":[
                        {"jsonrpc":"2.0","id":"$request_id","result":{"turn":{"id":"fake-turn"}}},
                        notifications[0].clone(),
                        notifications[1].clone()
                    ]
                }
            ]});
            let result = run_scripted_turn_with_effort(
                scenario,
                ToolDispatcher::allow_all(Vec::<Arc<dyn Tool>>::new()),
                Some(resolved),
            )
            .await
            .0;
            assert_eq!(
                result.expect("scripted Codex turn succeeds").response,
                "done"
            );
        }
    }

    #[tokio::test]
    async fn codex_omits_non_named_resolved_controls() {
        for (control_name, control) in [
            ("omitted", EffortControl::Omitted),
            ("budget", EffortControl::Budget { tokens: 512 }),
            ("disabled", EffortControl::Disabled),
        ] {
            let notifications = successful_turn_notifications();
            let scenario = json!({"keepOpen":true,"steps":[
                {
                    "receive":{"method":"thread/start"},
                    "send":[{"jsonrpc":"2.0","id":"$request_id","result":{"thread":{"id":"fake-thread"}}}]
                },
                {
                    "receive":{"method":"turn/start"},
                    "send":[
                        {"jsonrpc":"2.0","id":"$request_id","result":{"turn":{"id":"fake-turn"}}},
                        notifications[0].clone(),
                        notifications[1].clone()
                    ]
                }
            ]});
            let resolved = ResolvedEffort {
                requested: Effort::Minimal,
                control,
                clamped_to: None,
                note: None,
                parameters: None,
            };
            let (result, _, _, events) = run_scripted_turn_with_effort(
                scenario,
                ToolDispatcher::allow_all(Vec::<Arc<dyn Tool>>::new()),
                Some(resolved),
            )
            .await;
            assert_eq!(
                result.expect("scripted Codex turn succeeds").response,
                "done"
            );
            let turn_start = events
                .iter()
                .find_map(|event| match event {
                    AgentEvent::ProviderRequestPrepared { request, .. } => request
                        .get("params")
                        .filter(|_| request["method"] == "turn/start"),
                    _ => None,
                })
                .expect("production turn/start request was sent");
            assert!(
                turn_start.get("effort").is_none(),
                "a resolved {control_name} control is absent from the production turn/start request"
            );
        }
    }

    #[tokio::test]
    async fn scripted_malformed_frame_does_not_corrupt_the_turn_stream() {
        let notifications = successful_turn_notifications();
        let scenario = json!({"keepOpen":true,"steps":[
            {
                "receive":{"method":"thread/start"},
                "send":[{"jsonrpc":"2.0","id":"$request_id","result":{"thread":{"id":"fake-thread"}}}]
            },
            {
                "receive":{"method":"turn/start"},
                "send":[
                    {"jsonrpc":"2.0","id":"$request_id","result":{"turn":{"id":"fake-turn"}}},
                    {"raw":"malformed frame"},
                    notifications[0].clone(),
                    notifications[1].clone()
                ]
            }
        ]});
        let dispatcher = ToolDispatcher::allow_all(Vec::<Arc<dyn Tool>>::new());

        let (result, _, _, _) = run_scripted_turn(scenario, dispatcher).await;
        assert_eq!(
            result
                .expect("valid frames after malformed input win")
                .response,
            "done"
        );
    }

    /// A turn in which Codex calls its model several times, as one that
    /// uses a tool does, took what those calls took together, and its cost
    /// is given what Codex's cache served and wrote of all of them.
    #[tokio::test]
    async fn a_turn_of_several_model_calls_took_what_they_took_together() {
        let call = |input: u32, cached: u32, written: u32| {
            json!({"jsonrpc":"2.0","method":"thread/tokenUsage/updated","params":{"tokenUsage":{
                "last":{"inputTokens":input,"cachedInputTokens":cached,
                        "cacheWriteInputTokens":written,"outputTokens":100},
                "total":{"inputTokens":1,"cachedInputTokens":1,"cacheWriteInputTokens":1,
                         "outputTokens":1}
            }}})
        };
        let notifications = successful_turn_notifications();
        let scenario = json!({"keepOpen":true,"steps":[
            {
                "receive":{"method":"thread/start"},
                "send":[{"jsonrpc":"2.0","id":"$request_id","result":{"thread":{"id":"fake-thread"}}}]
            },
            {
                "receive":{"method":"turn/start"},
                "send":[
                    {"jsonrpc":"2.0","id":"$request_id","result":{"turn":{"id":"fake-turn"}}},
                    call(10_000, 7000, 2000),
                    call(20_000, 15_000, 4000),
                    call(30_000, 23_000, 6000),
                    notifications[0].clone(),
                    notifications[1].clone()
                ]
            }
        ]});
        let dispatcher = ToolDispatcher::allow_all(Vec::<Arc<dyn Tool>>::new());

        let (result, _, storage, events) = run_scripted_turn(scenario, dispatcher).await;

        let output = result.expect("turn");
        assert_eq!((output.input_tokens, output.output_tokens), (60_000, 300));
        let db = storage.db.lock().await;
        let turn = db.turns.get(&output.turn_id).expect("turn");
        assert_eq!(
            (turn.input_tokens, turn.output_tokens),
            (Some(60_000), Some(300))
        );
        let reported: Vec<_> = db
            .prompt_cache_observations
            .iter()
            .map(|call| {
                (
                    call.input_tokens,
                    call.cache_read_tokens,
                    call.cache_write_tokens,
                )
            })
            .collect();
        assert_eq!(
            reported,
            [
                (Some(10_000), Some(7000), Some(2000)),
                (Some(20_000), Some(15_000), Some(4000)),
                (Some(30_000), Some(23_000), Some(6000)),
            ]
        );
        let completed: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                AgentEvent::TurnCompleted {
                    input_tokens,
                    output_tokens,
                    cached_input,
                    ..
                } => Some((*input_tokens, *output_tokens, *cached_input)),
                _ => None,
            })
            .collect();
        assert_eq!(
            completed,
            [(
                Some(60_000),
                Some(300),
                swage_protocol::client::runtime_settings::CachedInput {
                    read: 45_000,
                    written: 12_000,
                    written_for_longer: 0,
                }
            )]
        );
    }

    #[tokio::test]
    async fn incomplete_codex_usage_notifications_do_not_persist_known_usage() {
        for (case, usage_params) in [
            ("missing last", json!({})),
            (
                "partial last",
                json!({"tokenUsage":{"last":{"inputTokens":4}}}),
            ),
            (
                "unparseable last",
                json!({"tokenUsage":{"last":{"inputTokens":"four","outputTokens":2}}}),
            ),
            (
                "overflowing last",
                json!({"tokenUsage":{"last":{"inputTokens":4_294_967_296_u64,"outputTokens":2}}}),
            ),
        ] {
            let notifications = successful_turn_notifications();
            let scenario = json!({"keepOpen":true,"steps":[
                {
                    "receive":{"method":"thread/start"},
                    "send":[{"jsonrpc":"2.0","id":"$request_id","result":{"thread":{"id":"fake-thread"}}}]
                },
                {
                    "receive":{"method":"turn/start"},
                    "send":[
                        {"jsonrpc":"2.0","id":"$request_id","result":{"turn":{"id":"fake-turn"}}},
                        {"jsonrpc":"2.0","method":"thread/tokenUsage/updated","params":usage_params},
                        notifications[0].clone(),
                        notifications[1].clone()
                    ]
                }
            ]});
            let dispatcher = ToolDispatcher::allow_all(Vec::<Arc<dyn Tool>>::new());

            let (result, _, storage, _) = run_scripted_turn(scenario, dispatcher).await;
            result.unwrap_or_else(|error| panic!("{case} turn failed: {error}"));
            let db = storage.db.lock().await;
            let turn = db.turns.values().next().expect("scripted turn");
            assert_eq!(
                (turn.input_tokens, turn.output_tokens),
                (None, None),
                "{case} must remain unavailable instead of fabricating known usage"
            );
            // The call is still recorded, as saying nothing of its cache.
            let verdicts: Vec<_> = db
                .prompt_cache_observations
                .iter()
                .map(|observation| observation.verdict)
                .collect();
            assert_eq!(
                verdicts,
                [swage_protocol::hosting::PromptCacheVerdict::Unreported],
                "{case}"
            );
        }
    }

    /// A turn that answered without any usage notification made a model
    /// call all the same, recorded as saying nothing of its cache.
    #[tokio::test]
    async fn a_codex_turn_without_usage_records_its_call_as_unreported() {
        let notifications = successful_turn_notifications();
        let scenario = json!({"keepOpen":true,"steps":[
            {
                "receive":{"method":"thread/start"},
                "send":[{"jsonrpc":"2.0","id":"$request_id","result":{"thread":{"id":"fake-thread"}}}]
            },
            {
                "receive":{"method":"turn/start"},
                "send":[
                    {"jsonrpc":"2.0","id":"$request_id","result":{"turn":{"id":"fake-turn"}}},
                    notifications[0].clone(),
                    notifications[1].clone()
                ]
            }
        ]});
        let dispatcher = ToolDispatcher::allow_all(Vec::<Arc<dyn Tool>>::new());

        let (result, _, storage, _) = run_scripted_turn(scenario, dispatcher).await;
        let output = result.expect("the turn completes");
        let observations = storage.db.lock().await.prompt_cache_observations.clone();
        assert_eq!(observations.len(), 1);
        assert_eq!(
            observations[0].verdict,
            swage_protocol::hosting::PromptCacheVerdict::Unreported
        );
        assert_eq!(observations[0].input_tokens, None);
        assert_eq!(observations[0].turn_id, Some(output.turn_id));
    }

    /// A turn stopped before its first round gives Codex none to work on.
    #[tokio::test]
    async fn a_turn_stopped_while_its_thread_opens_starts_no_round() {
        let cancellation = CancellationToken::new();
        cancellation.cancel();
        let ran = Scripted {
            cancellation,
            ..Scripted::new(json!({"steps":[opening()]}))
        }
        .run()
        .await;
        assert!(matches!(ran.result, Err(AgentError::Cancelled)));
        assert_eq!(ran.frames.len(), 1, "{:?}", ran.frames);
        assert_eq!(ran.turn().await.state, TurnState::Cancelled);
    }

    /// A Stop after the person was shown part of the reply keeps that part
    /// with the cancelled ending.
    #[tokio::test]
    async fn a_stopped_codex_turn_keeps_the_reply_it_showed() {
        let scenario = json!({"steps":[
            {
                "receive":{"method":"thread/start"},
                "send":[{"jsonrpc":"2.0","id":"$request_id","result":{"thread":{"id":"fake-thread"}}}]
            },
            {
                "receive":{"method":"turn/start"},
                "send":[
                    {"jsonrpc":"2.0","id":"$request_id","result":{"turn":{"id":"fake-turn"}}},
                    {"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"delta":"half a reply"}}
                ]
            },
            {
                "receive":{"method":"turn/interrupt"},
                "send":[{"jsonrpc":"2.0","id":"$request_id","result":{}}]
            }
        ]});
        let cancellation = CancellationToken::new();
        let stopping = cancellation.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            stopping.cancel();
        });
        let (result, _, storage, events) = run_scripted_turn_inner(
            scenario,
            ToolDispatcher::allow_all(Vec::<Arc<dyn Tool>>::new()),
            None,
            AgentConfig::new("gateway").with_workspace("/work", vec!["/work".into()]),
            cancellation,
            None,
            None,
        )
        .await;

        assert!(matches!(result, Err(AgentError::Cancelled)), "{result:?}");
        assert!(events.iter().any(
            |event| matches!(event, AgentEvent::Token { content } if content == "half a reply")
        ));
        assert!(events.iter().any(|event| matches!(
            event,
            AgentEvent::ProviderRoundSettled {
                round: 1,
                outcome: swage_agent::ProviderRoundOutcome::Interrupted,
                ..
            }
        )));
        let sessions = storage.list_sessions_by_agent_id("gateway").await.unwrap();
        let threads = storage.list_by_session(sessions[0].id).await.unwrap();
        let turn = storage.list_turns_by_thread(threads[0].id).await.unwrap()[0].clone();
        assert_eq!(turn.state, TurnState::Cancelled);
        assert_eq!(turn.assistant_response.as_deref(), Some("half a reply"));
        let messages = swage_storage::store::MessageStore::list_messages_by_thread(
            storage.as_ref(),
            threads[0].id,
        )
        .await
        .unwrap();
        assert!(
            messages
                .iter()
                .any(|message| message.role == Role::Assistant && message.content == "half a reply"),
            "{messages:?}"
        );
        assert_eq!(threads[0].state, ThreadState::Idle);
    }

    #[tokio::test]
    async fn scripted_schema_exhaustion_retries_to_the_configured_bound_and_fails_the_turn() {
        let invalid_turn = |turn_id: &str| {
            vec![
                json!({"jsonrpc":"2.0","id":"$request_id","result":{"turn":{"id":turn_id}}}),
                json!({"jsonrpc":"2.0","method":"item/reasoning/textDelta","params":{"delta":"reasoning"}}),
                json!({"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"delta":"not json"}}),
                json!({"jsonrpc":"2.0","method":"turn/completed","params":{"turn":{"id":turn_id,"status":"completed"}}}),
            ]
        };
        let scenario = json!({"steps":[
            {
                "receive":{"method":"thread/start"},
                "send":[{"jsonrpc":"2.0","id":"$request_id","result":{"thread":{"id":"fake-thread"}}}]
            },
            {"receive":{"method":"turn/start","params":{"input":[{"type":"text","text":"scripted turn"}]}},"send":invalid_turn("first")},
            {"receive":{"method":"turn/start","params":{"input":[{"type":"text","text":"Your previous response did not match the required output schema. Respond again with only valid JSON that matches the output schema."}]}},"send":invalid_turn("second")}
        ]});
        let config = AgentConfig::new("gateway")
            .with_workspace("/work", vec!["/work".into()])
            .with_output_schema(json!({"type":"object","required":["result"]}), 1);
        let dispatcher = ToolDispatcher::allow_all(Vec::<Arc<dyn Tool>>::new());

        let (result, _, storage, events) =
            run_scripted_turn_with_config(scenario, dispatcher, config).await;

        assert!(matches!(
            result,
            Err(AgentError::OutputSchemaFailed { attempts: 2, .. })
        ));
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(
                    event,
                    AgentEvent::ProviderRequestPrepared { request, .. }
                        if request["method"] == "turn/start"
                ))
                .count(),
            2,
            "the initial request plus one configured retry must reach Codex"
        );
        assert!(events.iter().any(|event| matches!(
            event,
            AgentEvent::OutputSchemaRetry {
                attempt: 1,
                max_retries: 1,
                ..
            }
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            AgentEvent::OutputSchemaFailed {
                attempts: 2,
                errors,
                ..
            } if errors.len() == 1
        )));
        let terminal = storage.terminal_writes();
        assert!(terminal.iter().any(|write| {
            write.state == TurnState::Failed
                && write
                    .failure_message
                    .as_deref()
                    .is_some_and(|reason| reason.contains("did not match the required JSON schema"))
        }));
        let turns = storage.db.lock().await.turns.clone();
        let turn = turns
            .values()
            .next()
            .expect("schema-exhausted turn is retained");
        assert_eq!(turn.state, TurnState::Failed);
        assert_eq!(
            turn.assistant_response.as_deref(),
            Some("not jsonnot json"),
            "a turn that ends without an accepted reply keeps its attempts"
        );
        assert_eq!(turn.structured_output, None);
        assert_eq!(
            events
                .iter()
                .filter_map(|event| match event {
                    AgentEvent::ProviderReasoningCaptured { round, .. } => Some(*round),
                    _ => None,
                })
                .collect::<Vec<_>>(),
            vec![1, 2],
            "reasoning must remain attributed to the provider turn that emitted it"
        );
    }

    #[tokio::test]
    async fn scripted_schema_retry_accumulates_usage_from_each_attempt() {
        let scenario = json!({"keepOpen":true,"steps":[
            {
                "receive":{"method":"thread/start"},
                "send":[{"jsonrpc":"2.0","id":"$request_id","result":{"thread":{"id":"fake-thread"}}}]
            },
            {
                "receive":{"method":"turn/start","params":{"input":[{"type":"text","text":"scripted turn"}]}},
                "send":[
                    {"jsonrpc":"2.0","id":"$request_id","result":{"turn":{"id":"first"}}},
                    {"jsonrpc":"2.0","method":"thread/tokenUsage/updated","params":{"tokenUsage":{"last":{"inputTokens":10,"outputTokens":3}}}},
                    {"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"delta":"not json"}},
                    {"jsonrpc":"2.0","method":"turn/completed","params":{"turn":{"id":"first","status":"completed"}}}
                ]
            },
            {
                "receive":{"method":"turn/start","params":{"input":[{"type":"text","text":"Your previous response did not match the required output schema. Respond again with only valid JSON that matches the output schema."}]}},
                "send":[
                    {"jsonrpc":"2.0","id":"$request_id","result":{"turn":{"id":"second"}}},
                    {"jsonrpc":"2.0","method":"thread/tokenUsage/updated","params":{"tokenUsage":{"last":{"inputTokens":20,"cachedInputTokens":10,"outputTokens":4}}}},
                    {"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"delta":r#"{"result":true}"#}},
                    {"jsonrpc":"2.0","method":"turn/completed","params":{"turn":{"id":"second","status":"completed"}}}
                ]
            }
        ]});
        let config = AgentConfig::new("gateway")
            .with_workspace("/work", vec!["/work".into()])
            .with_output_schema(json!({"type":"object","required":["result"]}), 1);

        let (result, _, storage, _) = run_scripted_turn_with_config(
            scenario,
            ToolDispatcher::allow_all(Vec::<Arc<dyn Tool>>::new()),
            config,
        )
        .await;

        let output = result.expect("a valid retry completes the turn");
        assert_eq!(output.response, r#"{"result":true}"#);
        assert_eq!(output.structured_output, Some(json!({"result": true})));
        assert_eq!((output.input_tokens, output.output_tokens), (30, 7));
        let turn = storage
            .db
            .lock()
            .await
            .turns
            .get(&output.turn_id)
            .cloned()
            .expect("completed turn is retained");
        assert_eq!((turn.input_tokens, turn.output_tokens), (Some(30), Some(7)));
        // Each model call's use of the prompt cache is recorded, from what
        // Codex reported of it.
        let observations = storage.db.lock().await.prompt_cache_observations.clone();
        let cache_use: Vec<_> = observations
            .iter()
            .map(|observation| {
                (
                    observation.input_tokens,
                    observation.cache_read_tokens,
                    observation.verdict,
                    observation.turn_id,
                )
            })
            .collect();
        assert_eq!(
            cache_use,
            [
                (
                    Some(10),
                    None,
                    swage_protocol::hosting::PromptCacheVerdict::Unreported,
                    Some(output.turn_id)
                ),
                (
                    Some(20),
                    Some(10),
                    swage_protocol::hosting::PromptCacheVerdict::Served,
                    Some(output.turn_id)
                ),
            ]
        );
    }

    #[tokio::test]
    async fn scripted_mid_turn_server_death_fails_the_turn() {
        let scenario = json!({"steps":[
            {
                "receive":{"method":"thread/start"},
                "send":[{"jsonrpc":"2.0","id":"$request_id","result":{"thread":{"id":"fake-thread"}}}]
            },
            {
                "receive":{"method":"turn/start"},
                "send":[
                    {"jsonrpc":"2.0","id":"$request_id","result":{"turn":{"id":"fake-turn"}}},
                    {"jsonrpc":"2.0","method":"turn/started","params":{"turn":{"id":"fake-turn","status":"inProgress"}}}
                ],
                "close":true
            }
        ]});
        let dispatcher = ToolDispatcher::allow_all(Vec::<Arc<dyn Tool>>::new());

        let (result, _, _, _) = run_scripted_turn(scenario, dispatcher).await;
        assert!(
            result
                .expect_err("child death must fail the turn")
                .to_string()
                .contains("Codex stopped before it finished")
        );
    }

    #[tokio::test]
    async fn failed_turn_completion_is_cleaned_up_once() {
        let scenario = json!({"steps":[
            {
                "receive":{"method":"thread/start"},
                "send":[{"jsonrpc":"2.0","id":"$request_id","result":{"thread":{"id":"fake-thread"}}}]
            },
            {
                "receive":{"method":"turn/start"},
                "send":[
                    {"jsonrpc":"2.0","id":"$request_id","result":{"turn":{"id":"fake-turn"}}},
                    {"jsonrpc":"2.0","method":"turn/completed","params":{"turn":{"id":"fake-turn","status":"failed","error":{"message":"scripted failure"}}}}
                ]
            }
        ]});
        let dispatcher = ToolDispatcher::allow_all(Vec::<Arc<dyn Tool>>::new());

        let (result, _, storage, events) = run_scripted_turn(scenario, dispatcher).await;

        assert!(
            result
                .expect_err("failed completion must fail the turn")
                .to_string()
                .contains("scripted failure")
        );
        assert_eq!(
            storage.turn_state_write_calls(),
            2,
            "one processing write and one failed write must complete the lifecycle"
        );
        assert_eq!(
            storage.idle_thread_state_write_calls(),
            1,
            "a failed Codex turn must return its thread to idle exactly once"
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, AgentEvent::Error { .. }))
                .count(),
            1,
            "a failed Codex turn must emit exactly one error event"
        );
        assert!(
            events.iter().any(|event| matches!(
                event,
                AgentEvent::ProviderRoundSettled {
                    round: 0,
                    outcome: swage_agent::ProviderRoundOutcome::Responded { tool_calls: 0 },
                    ..
                }
            )),
            "the completed thread-start request must settle before the turn fails"
        );
        assert!(
            events.iter().any(|event| matches!(
                event,
                AgentEvent::ProviderRoundSettled {
                    round: 1,
                    outcome: swage_agent::ProviderRoundOutcome::Failed { .. },
                    ..
                }
            )),
            "a failed Codex completion must settle its turn request as failed"
        );
    }

    /// A tool that notes the call record its context names, and either
    /// answers or runs until it is stopped.
    struct RecordNotingTool {
        seen: Arc<std::sync::Mutex<Vec<Option<uuid::Uuid>>>>,
        hangs: bool,
    }

    #[async_trait::async_trait]
    impl Tool for RecordNotingTool {
        fn name(&self) -> &str {
            "file_read"
        }

        fn description(&self) -> &str {
            "Test tool"
        }

        fn parameters(&self) -> Value {
            json!({ "type": "object" })
        }

        async fn execute(
            &self,
            _: Value,
            ctx: &dyn swage_tool::context::ToolContext,
        ) -> Result<Value, swage_core::ToolError> {
            self.seen.lock().unwrap().push(ctx.tool_call_record_id());
            if self.hangs {
                std::future::pending::<()>().await;
            }
            Ok(json!("read"))
        }
    }

    /// Stops the turn as it runs, once Codex has had the time to say more.
    struct StopsTheTurn(CancellationToken);

    #[async_trait::async_trait]
    impl Tool for StopsTheTurn {
        fn name(&self) -> &str {
            "file_read"
        }

        fn description(&self) -> &str {
            "Test tool"
        }

        fn parameters(&self) -> Value {
            json!({ "type": "object" })
        }

        async fn execute(
            &self,
            _: Value,
            _: &dyn swage_tool::context::ToolContext,
        ) -> Result<Value, swage_core::ToolError> {
            // Holds the turn up with this, so that what Codex says meanwhile
            // is waiting for it.
            std::thread::sleep(std::time::Duration::from_millis(300));
            self.0.cancel();
            std::future::pending().await
        }
    }

    /// What Codex reported of its calls is in a stopped turn's cost, what was
    /// still waiting to be read as the turn stopped included, each call at
    /// the price of the model that served it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_stopped_codex_turn_is_charged_for_the_calls_still_waiting_to_be_read() {
        // Codex gives a thread's last count again as it interrupts a turn.
        let again = |mut told: Value| {
            told["params"]["tokenUsage"]["total"] = json!({"totalTokens":9});
            told
        };
        let took = |turn: &str, input: u32| took("fake-thread", turn, input);
        let [turn_starts, agent_starts] = agent_starts();
        let scenario = json!({"steps":[
            {
                "receive":{"method":"thread/start"},
                "send":[{"jsonrpc":"2.0","id":"$request_id","result":{
                    "thread":{"id":"fake-thread"},"model":"fake-codex","modelProvider":"openai"
                }}]
            },
            {
                "receive":{"method":"turn/start"},
                "send":[
                    {"jsonrpc":"2.0","id":"$request_id","result":{"turn":{"id":"fake-turn"}}},
                    {"jsonrpc":"2.0","id":"tool-1","method":"item/tool/call","params":{"tool":"file_read","callId":"call-1","arguments":{}}},
                    took("fake-turn", 10),
                    took("fake-turn", 200),
                    took("an-earlier-turn", 5000),
                    {"jsonrpc":"2.0","method":"model/rerouted","params":{
                        "threadId":"fake-thread","turnId":"fake-turn","toModel":"fallback"
                    }},
                    again(took("fake-turn", 400)),
                    turn_starts,
                    agent_starts,
                    took_agent(7000),
                    agent_runs_on("fallback"),
                    again(took_agent(30))
                ]
            },
            {
                "receive":{"method":"turn/interrupt"},
                "send":[
                    again(took("fake-turn", 400)),
                    again(took_agent(30)),
                    {"jsonrpc":"2.0","id":"$request_id","result":{}}
                ]
            },
            {
                "receive":{"method":"turn/interrupt"},
                "send":[took_agent(50), {"jsonrpc":"2.0","id":"$request_id","result":{}}]
            }
        ]});
        let cancellation = CancellationToken::new();
        let ran = Scripted {
            dispatcher: ToolDispatcher::allow_all([
                Arc::new(StopsTheTurn(cancellation.clone())) as Arc<dyn Tool>
            ]),
            cancellation,
            price: Some(a_microcent_a_token()),
            ..Scripted::new(scenario)
        }
        .run()
        .await;
        assert!(
            matches!(ran.result, Err(AgentError::Cancelled)),
            "{:?}",
            ran.result
        );
        let calls = ran.told_calls().await;
        let calls: Vec<_> = calls
            .iter()
            .map(|(model, input)| (model.as_str(), *input))
            .collect();
        assert_eq!(
            calls,
            [
                ("fake-codex", Some(10)),
                ("fake-codex", Some(200)),
                ("fallback", Some(400)),
                // An agent's, before Codex had said what it runs on.
                ("", Some(7000)),
                ("fallback", Some(30)),
                // Told as Codex was being stopped.
                ("fallback", Some(50)),
            ]
        );
        let known = 13 + 203 + 403 + 33 + 53;
        assert_eq!(ran.cost().await, (Some(known), None));
    }

    fn a_microcent_a_token() -> swage_config::ModelPricing {
        swage_config::ModelPricing {
            input_price_per_mtok: 1_000_000,
            output_price_per_mtok: 1_000_000,
            ..Default::default()
        }
    }

    /// Codex reports a model call that read `input` tokens and wrote 3.
    fn took(thread: &str, turn: &str, input: u32) -> Value {
        json!({"jsonrpc":"2.0","method":"thread/tokenUsage/updated","params":{
            "threadId":thread,"turnId":turn,
            "tokenUsage":{"last":{"inputTokens":input,"outputTokens":3}}
        }})
    }

    fn took_agent(input: u32) -> Value {
        took("agent-thread", "agent-turn", input)
    }

    /// Codex begins the turn, and an agent it started begins work for it.
    fn agent_starts() -> [Value; 2] {
        [("fake-thread", "fake-turn"), ("agent-thread", "agent-turn")].map(|(thread, turn)| {
            json!({"jsonrpc":"2.0","method":"turn/started","params":{
                "threadId":thread,"turn":{"id":turn,"rootTurnId":"fake-turn"}
            }})
        })
    }

    /// The thread that started the agent says which model it was given.
    fn agent_runs_on(model: &str) -> Value {
        json!({"jsonrpc":"2.0","method":"item/completed","params":{"item":{
            "id":"a","type":"subAgentActivity","kind":"started","agentPath":"/root/a",
            "agentThreadId":"agent-thread","model":model
        }}})
    }

    fn agent_ends(status: &str) -> Value {
        json!({"jsonrpc":"2.0","method":"turn/completed","params":{
            "threadId":"agent-thread","turn":{"id":"agent-turn","status":status}
        }})
    }

    impl Ran {
        /// The model and input of each call Codex told of, as kept for a
        /// restart.
        async fn told_calls(&self) -> Vec<(String, Option<u32>)> {
            let db = self.storage.db.lock().await;
            db.prompt_cache_observations
                .iter()
                .map(|call| (call.model.clone(), call.input_tokens))
                .collect()
        }

        /// What is known of the turn's cost, and its total where that is all.
        async fn cost(&self) -> (Option<i64>, Option<i64>) {
            let written = std::time::Duration::from_secs(5);
            crate::completion_record::completion_records_written(written).await;
            let turn = self.turn().await;
            (turn.known_cost_microcents, turn.cost_microcents)
        }
    }

    /// The calls of the agents Codex starts for a turn are in the turn's
    /// cost. It is a total only where every one is known to be told and
    /// priced.
    #[tokio::test]
    async fn a_completed_codex_turn_is_charged_for_the_agents_codex_started() {
        let rerouted = || {
            json!({"jsonrpc":"2.0","method":"model/rerouted","params":{
                "threadId":"agent-thread","turnId":"agent-turn","toModel":"fallback"
            }})
        };
        let asks_for = json!({"jsonrpc":"2.0","method":"item/completed","params":{"item":{
            "id":"s","type":"collabAgentToolCall","tool":"spawnAgent","status":"completed",
            "receiverThreadIds":["agent-thread"],"model":"fallback"
        }}});
        // The turn's own call read 10 tokens and wrote 3.
        let cases = [
            (
                "finished, on a model Codex named",
                vec![
                    agent_runs_on("fallback"),
                    took_agent(7000),
                    took_agent(20),
                    agent_ends("completed"),
                ],
                (13 + 7003 + 23, true),
            ),
            (
                "moved to another model",
                vec![
                    agent_runs_on("no-price"),
                    rerouted(),
                    took_agent(7000),
                    agent_ends("completed"),
                ],
                (13 + 7003, true),
            ),
            (
                "on a model Codex did not name",
                vec![took_agent(7000), agent_ends("completed")],
                (13, false),
            ),
            (
                "on a model asked for, which it need not have been given",
                vec![asks_for, took_agent(7000), agent_ends("completed")],
                (13, false),
            ),
            (
                "on a model without a price",
                vec![
                    agent_runs_on("no-price"),
                    took_agent(7000),
                    agent_ends("completed"),
                ],
                (13, false),
            ),
            (
                "finished with nothing told of its calls",
                vec![agent_runs_on("fallback"), agent_ends("completed")],
                (13, false),
            ),
            (
                "failed",
                vec![
                    agent_runs_on("fallback"),
                    took_agent(7000),
                    agent_ends("failed"),
                ],
                (13 + 7003, false),
            ),
            (
                "still at work as the turn ends",
                vec![agent_runs_on("fallback"), took_agent(7000)],
                (13 + 7003, false),
            ),
        ];
        for (agent, told, (known, whole)) in cases {
            let mut events = agent_starts().to_vec();
            events.extend(told);
            events.push(took("fake-thread", "fake-turn", 10));
            events.extend(successful_turn_notifications());
            let ran = Scripted {
                price: Some(a_microcent_a_token()),
                ..Scripted::new(json!({"keepOpen":true,"steps":[opening(), turn_sending(events)]}))
            }
            .run()
            .await;
            let reply = ran.result.as_ref().expect("the turn completes");
            assert_eq!(
                (reply.input_tokens, reply.output_tokens),
                (10, 3),
                "{agent}"
            );
            let total = whole.then_some(known);
            assert_eq!(ran.cost().await, (Some(known), total), "{agent}");
        }
    }

    /// An agent that has not yet been heard of as the reply ends is heard as
    /// Codex is stopped, and what it asks for then does not hold that up.
    #[tokio::test]
    async fn an_agent_heard_of_as_codex_is_stopped_is_in_the_turn_s_cost() {
        let first_call = |mut told: Value| {
            let usage = &mut told["params"]["tokenUsage"];
            usage["total"] = usage["last"].clone();
            told
        };
        // The last count of an agent that worked for earlier turns, and has
        // yet to ask its model anything in this one.
        let mut earlier = took("old-agent", "old-agent-turn", 500);
        earlier["params"]["tokenUsage"]["total"] = json!({"totalTokens":9000});
        let mut old_agent = agent_starts()[1].clone();
        old_agent["params"]["threadId"] = "old-agent".into();
        old_agent["params"]["turn"]["id"] = "old-agent-turn".into();
        let mut events = agent_starts().to_vec();
        events.push(took("fake-thread", "fake-turn", 10));
        events.extend(successful_turn_notifications());
        let ran = Scripted {
            price: Some(a_microcent_a_token()),
            ..Scripted::new(json!({"keepOpen":true,"steps":[
                opening(),
                turn_sending(events),
                {
                    "receive":{"method":"turn/interrupt"},
                    "send":[
                        agent_runs_on("fallback"),
                        first_call(took_agent(7000)),
                        old_agent,
                        {"jsonrpc":"2.0","method":"item/completed","params":{"item":{
                            "type":"subAgentActivity","agentThreadId":"old-agent","model":"fallback"
                        }}},
                        earlier,
                        {"jsonrpc":"2.0","id":"late","method":"item/tool/call","params":{
                            "threadId":"agent-thread","turnId":"agent-turn",
                            "tool":"file_read","callId":"late","arguments":{}
                        }}
                    ]
                },
                {
                    "receive":{"id":"late","error":{"code":-32601}},
                    "send":[agent_ends("interrupted")]
                }
            ]}))
        }
        .run()
        .await;
        assert!(ran.result.is_ok(), "{:?}", ran.result);
        assert_eq!(ran.cost().await, (Some(13 + 7003), None));
    }

    /// Two calls sharing a call id each run under their own record, which
    /// their context names.
    #[tokio::test]
    async fn codex_calls_sharing_an_id_each_run_under_their_own_record() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let dispatcher = ToolDispatcher::allow_all([Arc::new(RecordNotingTool {
            seen: Arc::clone(&seen),
            hangs: false,
        }) as Arc<dyn Tool>]);
        let call = |id: &str| json!({"jsonrpc":"2.0","id":id,"method":"item/tool/call","params":{"tool":"file_read","callId":"same","arguments":{}}});
        let scenario = json!({"keepOpen":true,"steps":[
            {
                "receive":{"method":"thread/start"},
                "send":[{"jsonrpc":"2.0","id":"$request_id","result":{"thread":{"id":"fake-thread"}}}]
            },
            {
                "receive":{"method":"turn/start"},
                "send":[
                    {"jsonrpc":"2.0","id":"$request_id","result":{"turn":{"id":"fake-turn"}}},
                    call("tool-1")
                ]
            },
            {"receive":{"id":"tool-1"},"send":[call("tool-2")]},
            {"receive":{"id":"tool-2"},"send":successful_turn_notifications()}
        ]});

        let (result, _, storage, _) = run_scripted_turn(scenario, dispatcher).await;
        result.expect("scripted tool turn succeeds");

        let sessions = storage.list_sessions_by_agent_id("gateway").await.unwrap();
        let threads = storage.list_by_session(sessions[0].id).await.unwrap();
        let turn = storage.list_turns_by_thread(threads[0].id).await.unwrap()[0].clone();
        let records: Vec<_> = storage
            .list_tool_calls_by_turn(turn.id)
            .await
            .unwrap()
            .into_iter()
            .map(|call| Some(call.id))
            .collect();
        let seen = seen.lock().unwrap().clone();
        assert_eq!(records.len(), 2);
        assert_ne!(records[0], records[1]);
        assert_eq!(seen, records);
    }

    /// A Stop that cuts off a running call keeps the call's record, settled
    /// with the turn's ending.
    #[tokio::test]
    async fn a_stopped_codex_turn_keeps_the_call_it_cut_off() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let dispatcher = ToolDispatcher::allow_all([Arc::new(RecordNotingTool {
            seen: Arc::clone(&seen),
            hangs: true,
        }) as Arc<dyn Tool>]);
        let scenario = json!({"steps":[
            {
                "receive":{"method":"thread/start"},
                "send":[{"jsonrpc":"2.0","id":"$request_id","result":{"thread":{"id":"fake-thread"}}}]
            },
            {
                "receive":{"method":"turn/start"},
                "send":[
                    {"jsonrpc":"2.0","id":"$request_id","result":{"turn":{"id":"fake-turn"}}},
                    {"jsonrpc":"2.0","id":"tool-1","method":"item/tool/call","params":{"tool":"file_read","callId":"call-1","arguments":{}}}
                ]
            },
            {
                "receive":{"method":"turn/interrupt"},
                "send":[{"jsonrpc":"2.0","id":"$request_id","result":{}}]
            }
        ]});
        let cancellation = CancellationToken::new();
        let stopping = cancellation.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            stopping.cancel();
        });
        let (result, _, storage, _) = run_scripted_turn_inner(
            scenario,
            dispatcher,
            None,
            AgentConfig::new("gateway").with_workspace("/work", vec!["/work".into()]),
            cancellation,
            None,
            None,
        )
        .await;

        assert!(matches!(result, Err(AgentError::Cancelled)), "{result:?}");
        assert_eq!(seen.lock().unwrap().len(), 1, "the call was running");
        let sessions = storage.list_sessions_by_agent_id("gateway").await.unwrap();
        let threads = storage.list_by_session(sessions[0].id).await.unwrap();
        let turn = storage.list_turns_by_thread(threads[0].id).await.unwrap()[0].clone();
        assert_eq!(turn.state, TurnState::Cancelled);
        let calls = storage.list_tool_calls_by_turn(turn.id).await.unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(
            calls[0].status.as_deref(),
            Some(swage_storage::store::CANCELLED_TOOL_STATUS)
        );
    }

    #[tokio::test]
    async fn scripted_tool_call_offers_dispatcher_definitions_and_returns_result() {
        let dispatcher =
            ToolDispatcher::allow_all([Arc::new(NamedTool::echoing("file_read")) as Arc<dyn Tool>]);
        let expected_tools = json!([{
            "type":"function",
            "name":"file_read",
            "description":"Test tool",
            "inputSchema":{"type":"object"}
        }]);
        let success_notifications = successful_turn_notifications();
        let scenario = json!({"keepOpen":true,"steps":[
            {
                "receive":{"method":"thread/start","params":{"dynamicTools":expected_tools}},
                "send":[{"jsonrpc":"2.0","id":"$request_id","result":{"thread":{"id":"fake-thread"}}}]
            },
            {
                "receive":{"method":"turn/start"},
                "send":[
                    {"jsonrpc":"2.0","id":"$request_id","result":{"turn":{"id":"fake-turn"}}},
                    {"jsonrpc":"2.0","id":"tool-request","method":"item/tool/call","params":{"tool":"file_read","callId":"call-1","arguments":{"path":"probe.txt"}}}
                ]
            },
            {
                "receiveExact":true,
                "receive":{"jsonrpc":"2.0","id":"tool-request","result":{"success":true,"contentItems":[{"type":"inputText","text":"{\"path\":\"probe.txt\"}"}]}},
                "send":success_notifications
            }
        ]});

        let (result, _, _, _) = run_scripted_turn(scenario, dispatcher).await;
        let output = result.expect("scripted tool turn succeeds");
        assert_eq!(output.response, "done");
        assert_eq!(output.tool_calls_count, 1);
    }

    struct StopOnTool(Arc<crate::turn_graph::steps::StepFailurePolicy>);

    #[async_trait::async_trait]
    impl swage_tool::dispatch::ToolCallHook for StopOnTool {
        async fn before_dispatch(
            &self,
            _: &str,
            _: Value,
            _: &dyn swage_tool::context::ToolContext,
        ) -> swage_tool::dispatch::CallHookDecision {
            self.0.stop("The prerequisite for this call failed.".into());
            swage_tool::dispatch::CallHookDecision::Veto(None)
        }
    }

    #[tokio::test]
    async fn step_failure_interrupts_a_codex_round_without_sending_the_fallback() {
        use swage_protocol::client::turn_graph::{
            StepFailureAction, StepFiller, StepPosition, TurnGraph, TurnSlot, TurnStep,
        };
        let call = json!({"jsonrpc":"2.0","id":"tool-request","method":"item/tool/call","params":{"tool":"file_read","callId":"call-1","arguments":{}}});
        for request in [call, command_request("command", "make")] {
            let mut graph = TurnGraph::shipped();
            let body = graph
                .steps
                .iter()
                .position(|step| step.slot == TurnSlot::ToolDispatch)
                .unwrap();
            graph.steps.insert(
                body,
                TurnStep {
                    id: "prepare_call".into(),
                    slot: TurnSlot::ToolDispatch,
                    position: StepPosition::Before,
                    filler: StepFiller::Plugin {
                        name: "prepare".into(),
                    },
                    placed_by: None,
                },
            );
            let policy = crate::turn_graph::steps::StepFailurePlan::validate(
                Arc::new(crate::turn_graph::ActiveGraph { revision: 1, graph }),
                [("prepare_call".into(), StepFailureAction::Stop)].into(),
            )
            .unwrap()
            .unwrap()
            .into_policy();
            let dispatcher = ToolDispatcher::allow_all([
                Arc::new(NamedTool::echoing("file_read")) as Arc<dyn Tool>
            ])
            .with_call_hook(Arc::new(StopOnTool(policy.clone())));
            let scenario = json!({"steps":[
                {
                    "receive":{"method":"thread/start"},
                    "send":[{"jsonrpc":"2.0","id":"$request_id","result":{"thread":{"id":"fake-thread"}}}]
                },
                {
                    "receive":{"method":"turn/start"},
                    "send":[
                        {"jsonrpc":"2.0","id":"$request_id","result":{"turn":{"id":"fake-turn"}}},
                        request
                    ]
                },
                {
                    "receive":{"method":"turn/interrupt","params":{"threadId":"fake-thread","turnId":"fake-turn"}},
                    "send":[{"jsonrpc":"2.0","id":"$request_id","result":{}}]
                }
            ]});
            let (result, _, storage, events) = run_scripted_turn_inner(
                scenario,
                dispatcher,
                None,
                AgentConfig::new("gateway").with_workspace("/work", vec!["/work".into()]),
                CancellationToken::new(),
                None,
                Some(policy),
            )
            .await;
            assert!(
                matches!(result, Err(AgentError::RequiredStepFailed(message)) if message == "The prerequisite for this call failed.")
            );
            let sessions = storage.list_sessions_by_agent_id("gateway").await.unwrap();
            let threads = storage.list_by_session(sessions[0].id).await.unwrap();
            let turns = storage.list_turns_by_thread(threads[0].id).await.unwrap();
            assert_eq!(turns[0].state, TurnState::Failed);
            assert_eq!(
            events.iter().any(
                |event| matches!(event, AgentEvent::ToolEnd { call_id, .. } if call_id == "call-1")
            ),
            request["method"] == "item/tool/call"
        );
            assert!(
                !events
                    .iter()
                    .any(|event| matches!(event, AgentEvent::TurnCompleted { .. }))
            );
        }
    }

    /// A hook over the session's tool calls has its say on a command Codex
    /// asks to run itself, before anyone is asked about it.
    #[tokio::test]
    async fn a_command_a_call_hook_refuses_is_declined_unasked() {
        struct Refuses;
        #[async_trait::async_trait]
        impl swage_tool::dispatch::ToolCallHook for Refuses {
            async fn before_dispatch(
                &self,
                tool: &str,
                arguments: Value,
                _: &dyn swage_tool::context::ToolContext,
            ) -> swage_tool::dispatch::CallHookDecision {
                assert_eq!((tool, &arguments["command"]), ("shell", &json!("make")));
                swage_tool::dispatch::CallHookDecision::Veto(Some("not on a Friday".into()))
            }
        }
        let ran = Scripted {
            dispatcher: attended_workspace(asked_about()).with_call_hook(Arc::new(Refuses)),
            ..Scripted::new(json!({"keepOpen":true,"steps":[
                opening(),
                turn_sending([command_request("command", "make")]),
                answered("command", "decline", successful_turn_notifications()),
            ]}))
        }
        .run()
        .await;
        assert!(ran.questions().is_empty());
        let recorded = ran.storage.list_audit_events().await.unwrap();
        assert!(recorded.iter().any(|event| {
            event.event_kind == "codex_approval" && event.summary.contains("not on a Friday")
        }));
        assert_eq!(ran.result.expect("the turn completes").response, "done");
    }

    #[tokio::test]
    async fn scripted_schema_retry_records_tool_calls_in_their_provider_round() {
        let dispatcher =
            ToolDispatcher::allow_all([Arc::new(NamedTool::echoing("file_read")) as Arc<dyn Tool>]);
        let tool_request = |id: &str, call_id: &str| json!({"jsonrpc":"2.0","id":id,"method":"item/tool/call","params":{"tool":"file_read","callId":call_id,"arguments":{"path":"probe.txt"}}});
        let tool_response = |id: &str| json!({"jsonrpc":"2.0","id":id,"result":{"success":true,"contentItems":[{"type":"inputText","text":"{\"path\":\"probe.txt\"}"}]}});
        let scenario = json!({"keepOpen":true,"steps":[
            {
                "receive":{"method":"thread/start"},
                "send":[{"jsonrpc":"2.0","id":"$request_id","result":{"thread":{"id":"fake-thread"}}}]
            },
            {
                "receive":{"method":"turn/start","params":{"input":[{"type":"text","text":"scripted turn"}]}},
                "send":[
                    {"jsonrpc":"2.0","id":"$request_id","result":{"turn":{"id":"first"}}},
                    tool_request("tool-first", "call-first")
                ]
            },
            {
                "receiveExact":true,
                "receive":tool_response("tool-first"),
                "send":[
                    {"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"delta":"not json"}},
                    {"jsonrpc":"2.0","method":"turn/completed","params":{"turn":{"id":"first","status":"completed"}}}
                ]
            },
            {
                "receive":{"method":"turn/start","params":{"input":[{"type":"text","text":"Your previous response did not match the required output schema. Respond again with only valid JSON that matches the output schema."}]}},
                "send":[
                    {"jsonrpc":"2.0","id":"$request_id","result":{"turn":{"id":"second"}}},
                    tool_request("tool-second", "call-second")
                ]
            },
            {
                "receiveExact":true,
                "receive":tool_response("tool-second"),
                "send":[
                    {"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"delta":r#"{"result":true}"#}},
                    {"jsonrpc":"2.0","method":"turn/completed","params":{"turn":{"id":"second","status":"completed"}}}
                ]
            }
        ]});
        let config = AgentConfig::new("gateway")
            .with_workspace("/work", vec!["/work".into()])
            .with_output_schema(json!({"type":"object","required":["result"]}), 1);

        let (result, _, storage, _) =
            run_scripted_turn_with_config(scenario, dispatcher, config).await;

        result.expect("a valid retry completes the turn");
        let calls = storage.db.lock().await.tool_calls.clone();
        assert_eq!(calls.len(), 2);
        assert_eq!(
            calls
                .iter()
                .map(|call| (call.call_id.as_str(), call.provider_round))
                .collect::<Vec<_>>(),
            vec![("call-first", 1), ("call-second", 2)]
        );
    }

    #[tokio::test]
    async fn scripted_approvals_enforce_grants_network_and_unknown_deny() {
        let final_notifications = successful_turn_notifications();
        let scenario = json!({"keepOpen":true,"steps":[
            {
                "receive":{"method":"thread/start"},
                "send":[{"jsonrpc":"2.0","id":"$request_id","result":{"thread":{"id":"fake-thread"}}}]
            },
            {
                "receive":{"method":"turn/start"},
                "send":[
                    {"jsonrpc":"2.0","id":"$request_id","result":{"turn":{"id":"fake-turn"}}},
                    {"jsonrpc":"2.0","id":"in-grant","method":"item/commandExecution/requestApproval","params":{"cwd":"/work"}}
                ]
            },
            {
                "receiveExact":true,
                "receive":{"jsonrpc":"2.0","id":"in-grant","result":{"decision":"accept"}},
                "send":[
                    {"jsonrpc":"2.0","method":"item/started","params":{"item":{"id":"outside-edit","type":"fileChange","changes":[{"path":"/outside/file"}]}}},
                    {"jsonrpc":"2.0","id":"out-of-grant","method":"item/fileChange/requestApproval","params":{"itemId":"outside-edit"}}
                ]
            },
            {
                "receiveExact":true,
                "receive":{"jsonrpc":"2.0","id":"out-of-grant","result":{"decision":"decline"}},
                "send":[{"jsonrpc":"2.0","id":"network","method":"item/commandExecution/requestApproval","params":{"cwd":"/work","networkApprovalContext":{"host":"example.test"}}}]
            },
            {
                "receiveExact":true,
                "receive":{"jsonrpc":"2.0","id":"network","result":{"decision":"decline"}},
                "send":[{"jsonrpc":"2.0","id":"unknown","method":"item/unknown/requestApproval","params":{}}]
            },
            {
                "receiveExact":true,
                "receive":{"jsonrpc":"2.0","id":"unknown","error":{"code":-32601,"message":"request kind is outside the granted envelope"}},
                "send":final_notifications
            }
        ]});
        let dispatcher = ToolDispatcher::allow_all(own_action_tools());

        let (result, _, _, _) = run_scripted_turn(scenario, dispatcher).await;
        assert_eq!(result.expect("approval scenario succeeds").response, "done");
    }

    /// A read-only session declines every command and file change Codex
    /// asks to make, inside the grants or not.
    #[tokio::test]
    async fn a_read_only_session_declines_codex_mutation_approvals() {
        let final_notifications = successful_turn_notifications();
        let scenario = json!({"keepOpen":true,"steps":[
            {
                "receive":{"method":"thread/start"},
                "send":[{"jsonrpc":"2.0","id":"$request_id","result":{"thread":{"id":"fake-thread"}}}]
            },
            {
                "receive":{"method":"turn/start"},
                "send":[
                    {"jsonrpc":"2.0","id":"$request_id","result":{"turn":{"id":"fake-turn"}}},
                    {"jsonrpc":"2.0","id":"command","method":"item/commandExecution/requestApproval","params":{"cwd":"/work"}}
                ]
            },
            {
                "receiveExact":true,
                "receive":{"jsonrpc":"2.0","id":"command","result":{"decision":"decline"}},
                "send":[
                    {"jsonrpc":"2.0","method":"item/started","params":{"item":{"id":"inside-edit","type":"fileChange","changes":[{"path":"/work/file"}]}}},
                    {"jsonrpc":"2.0","id":"edit","method":"item/fileChange/requestApproval","params":{"itemId":"inside-edit"}}
                ]
            },
            {
                "receiveExact":true,
                "receive":{"jsonrpc":"2.0","id":"edit","result":{"decision":"decline"}},
                "send":final_notifications
            }
        ]});
        let ran = Scripted {
            dispatcher: dispatcher_for(
                own_action_tools(),
                permissions(&["*"], &[]),
                PermissionPreset::ReadOnly,
                TurnAttendance::Attended,
            ),
            config: AgentConfig {
                permission_preset: PermissionPreset::ReadOnly,
                ..workspace_config()
            },
            ..Scripted::new(scenario)
        }
        .run()
        .await;
        assert!(ran.questions().is_empty(), "nobody is asked");
        assert_eq!(
            ran.result.expect("read-only scenario succeeds").response,
            "done"
        );
    }

    #[tokio::test]
    async fn scripted_approval_denies_when_the_audit_write_fails() {
        let final_notifications = successful_turn_notifications();
        let scenario = json!({"keepOpen":true,"steps":[
            {
                "receive":{"method":"thread/start"},
                "send":[{"jsonrpc":"2.0","id":"$request_id","result":{"thread":{"id":"fake-thread"}}}]
            },
            {
                "receive":{"method":"turn/start"},
                "send":[
                    {"jsonrpc":"2.0","id":"$request_id","result":{"turn":{"id":"fake-turn"}}},
                    {"jsonrpc":"2.0","id":"approval","method":"item/commandExecution/requestApproval","params":{"cwd":"/work"}}
                ]
            },
            {
                "receiveExact":true,
                "receive":{"jsonrpc":"2.0","id":"approval","result":{"decision":"decline"}},
                "send":final_notifications
            }
        ]});
        let dispatcher = ToolDispatcher::allow_all(own_action_tools());

        let ran = Scripted {
            dispatcher,
            fail_audit_writes: true,
            ..Scripted::new(scenario)
        }
        .run()
        .await;
        assert_eq!(
            ran.result
                .expect("audit failure must deny without breaking the turn")
                .response,
            "done"
        );
    }

    async fn hosted_turn(
        tools: impl IntoIterator<Item = Arc<dyn Tool>>,
        permissions: PermissionConfig,
        preset: PermissionPreset,
        attendance: TurnAttendance,
    ) -> HostedTurn {
        let agent = swage_agent::AgentBuilder::new()
            .config(AgentConfig {
                permission_preset: preset,
                ..workspace_config()
            })
            .provider(Arc::new(swage_provider::UnsupportedLlmProvider::new(
                "Codex runs the model",
            )))
            .storage(Arc::new(crate::test_support::MockStorage::new()) as Arc<dyn Storage>)
            .tool_dispatcher(dispatcher_for(tools, permissions, preset, attendance))
            .build()
            .expect("the turn's agent");
        HostedTurn::new(
            agent,
            swage_agent::context::TurnExecutionContext {
                session_id: Uuid::new_v4(),
                thread_id: Uuid::new_v4(),
                turn_id: Uuid::new_v4(),
                topic_id: None,
            },
            Vec::new(),
            mpsc::unbounded_channel().0,
            CancellationToken::new(),
        )
    }

    /// Which of its own actions Codex has, whether it may write unasked and
    /// what it asks about follow the grants, the preset and who can answer.
    /// A grant for one of the actions is a grant for that one alone.
    #[tokio::test]
    async fn codex_is_confined_and_asks_as_the_session_does() {
        use PermissionPreset::{ReadOnly, Unrestricted, Workspace};
        use TurnAttendance::{Attended, Unattended};
        const COMMANDS: (bool, &str, &str) = (true, "write", "on-request");
        const COMMANDS_THAT_ONLY_READ: (bool, &str, &str) = (true, "read", "on-request");
        const COMMANDS_ASKED_ABOUT: (bool, &str, &str) = (true, "write", "untrusted");
        const PATCHES_AT_MOST: (bool, &str, &str) = (false, "read", "on-request");
        let every = ["shell", "file_edit", "file_write"];
        for (granted, asked, preset, attendance, expected) in [
            (&["*"][..], &[][..], Workspace, Attended, COMMANDS),
            (&["*"], &[], Workspace, Unattended, COMMANDS),
            (&["*"], &every, Workspace, Attended, COMMANDS_ASKED_ABOUT),
            (
                &["*"],
                &["shell"],
                Workspace,
                Attended,
                COMMANDS_ASKED_ABOUT,
            ),
            (
                &["*"],
                &["file_edit"],
                Workspace,
                Attended,
                COMMANDS_ASKED_ABOUT,
            ),
            // Nobody to ask: what would be asked about runs confined.
            (&["*"], &every, Workspace, Unattended, COMMANDS),
            (&["*"], &every, Unrestricted, Attended, COMMANDS),
            (&["*"], &every, ReadOnly, Attended, PATCHES_AT_MOST),
            (&["*"], &[], ReadOnly, Unattended, PATCHES_AT_MOST),
            // One action granted, the others not.
            (&["file_write"], &[], Workspace, Attended, PATCHES_AT_MOST),
            (&["file_write"], &[], Workspace, Unattended, PATCHES_AT_MOST),
            (&["file_edit"], &[], Workspace, Attended, PATCHES_AT_MOST),
            (
                &["file_edit"],
                &[],
                Unrestricted,
                Unattended,
                PATCHES_AT_MOST,
            ),
            (&["file_edit"], &every, Workspace, Attended, PATCHES_AT_MOST),
            (
                &["shell"],
                &[],
                Workspace,
                Attended,
                COMMANDS_THAT_ONLY_READ,
            ),
            (
                &["shell"],
                &[],
                Workspace,
                Unattended,
                COMMANDS_THAT_ONLY_READ,
            ),
            (
                &["shell"],
                &every,
                Workspace,
                Attended,
                COMMANDS_ASKED_ABOUT,
            ),
            (
                &["shell", "file_edit"],
                &[],
                Workspace,
                Attended,
                COMMANDS_THAT_ONLY_READ,
            ),
            // None of them.
            (&["file_read"], &[], Workspace, Attended, PATCHES_AT_MOST),
            (
                &["file_read"],
                &every,
                Unrestricted,
                Attended,
                PATCHES_AT_MOST,
            ),
        ] {
            let case = format!("{granted:?} asking {asked:?} under {preset:?}, {attendance:?}");
            let turn = hosted_turn(
                own_action_tools(),
                permissions(granted, asked),
                preset,
                attendance,
            )
            .await;
            let confinement = Confinement::of(&turn, Some(&workspace_reach())).unwrap();
            let settings = &confinement.config;
            let profile = &settings["permissions"][PROFILE];
            assert_eq!(
                (
                    settings["features"]["shell_tool"].as_bool().unwrap(),
                    profile["filesystem"]["/work"].as_str().unwrap(),
                    confinement.approval_policy,
                ),
                expected,
                "{case}"
            );
            assert_eq!(settings["default_permissions"], PROFILE, "{case}");
            assert_eq!(profile["network"]["enabled"], false, "{case}");
        }
    }

    /// Codex works on this machine, so a session whose tools run on another
    /// gives it nothing to do itself.
    #[tokio::test]
    async fn codex_has_no_actions_of_its_own_where_the_session_works_elsewhere() {
        let turn = hosted_turn(
            own_action_tools(),
            permissions(&["*"], &[]),
            PermissionPreset::Workspace,
            TurnAttendance::Attended,
        )
        .await;
        let confinement = Confinement::of(&turn, None).unwrap();
        assert_eq!(confinement.config["features"]["shell_tool"], false);
        assert_eq!(confinement.config["features"]["view_image"], false);
        assert_eq!(
            confinement.config["permissions"][PROFILE]["filesystem"],
            json!({":root":"read"})
        );
    }

    /// Codex's sandbox opens and closes the places the session's own does:
    /// the deepest place decides, and what is held read-only stays so
    /// however it was also granted.
    #[tokio::test]
    async fn codex_s_sandbox_is_the_session_s_reach() {
        let reach = swage_sandbox::SandboxConfig::builder()
            .working_directory("/work")
            .write_path("/work")
            .write_path("/work/both")
            .write_path("/home/me/private/open")
            .read_only_path("/work/reference")
            .read_only_path("/work/both")
            .masked_path("/home/me/private")
            .build()
            .unwrap();
        let turn = hosted_turn(
            own_action_tools(),
            permissions(&["*"], &[]),
            PermissionPreset::Workspace,
            TurnAttendance::Attended,
        )
        .await;
        let confinement = Confinement::of(&turn, Some(&reach)).unwrap();
        assert_eq!(
            confinement.config["permissions"][PROFILE]["filesystem"],
            json!({
                ":root":"read",
                "/work":"write",
                "/work/reference":"read",
                "/work/both":"read",
                "/home/me/private":"deny",
                "/home/me/private/open":"write",
            })
        );
        for (path, writable) in [
            ("/work/a", true),
            ("/work/reference/a", false),
            ("/work/both/a", false),
            ("/home/me/private/a", false),
            ("/home/me/private/open/a", true),
            ("/elsewhere/a", false),
        ] {
            assert_eq!(
                super::confinement::may_write(&reach, Path::new(path)),
                writable,
                "{path}"
            );
        }
    }

    /// Codex cannot start its sandbox where one hidden place is named inside
    /// another, or a single file as writable, and opens nothing inside a
    /// hidden place but for writing. What it is told leaves those out and
    /// hides all that the session's commands are not shown.
    #[tokio::test]
    async fn codex_s_sandbox_starts_with_private_places_inside_one_another() {
        let home = tempfile::tempdir().unwrap();
        let login = home.path().join(".netrc");
        std::fs::write(&login, "machine").unwrap();
        let mut reach = swage_sandbox::SandboxConfig::builder()
            .working_directory("/home/me/data/work")
            .write_path("/home/me/data/work")
            .write_path(&login)
            .read_only_path("/home/me/.ssh/config")
            .read_only_path("/home/me/data/skills")
            .masked_path("/home/me/.aws")
            .masked_path("/home/me/.aws/credentials")
            .masked_path("/home/me/.ssh")
            .masked_path("/home/me/data")
            .masked_path("/home/me/data/skills/private")
            .masked_path("/home/me/data/work/private")
            .masked_path(&login)
            .build()
            .unwrap();
        reach.substituted_files = vec![swage_sandbox::SubstitutedFile {
            path: "/home/me/.ssh/included".into(),
            source: "/elsewhere".into(),
        }];
        let turn = hosted_turn(
            own_action_tools(),
            permissions(&["*"], &[]),
            PermissionPreset::Workspace,
            TurnAttendance::Attended,
        )
        .await;
        let confinement = Confinement::of(&turn, Some(&reach)).unwrap();
        let mut expected = json!({
            ":root":"read",
            "/home/me/.aws":"deny",
            "/home/me/.ssh":"deny",
            "/home/me/data":"deny",
            "/home/me/data/work":"write",
            "/home/me/data/work/private":"deny",
        });
        expected[login.to_str().unwrap()] = json!("read");
        assert_eq!(
            confinement.config["permissions"][PROFILE]["filesystem"],
            expected
        );
    }

    /// Codex's commands are given the variables the session's own are, not
    /// the gateway's.
    #[tokio::test]
    async fn codex_s_commands_are_not_given_the_gateway_s_environment() {
        let turn = hosted_turn(
            own_action_tools(),
            permissions(&["*"], &[]),
            PermissionPreset::Workspace,
            TurnAttendance::Attended,
        )
        .await;
        let confinement = Confinement::of(&turn, Some(&workspace_reach())).unwrap();
        let given = confinement.config["shell_environment_policy"]["include_only"]
            .as_array()
            .unwrap();
        assert!(given.contains(&json!("PATH")));
        assert!(
            !given.contains(&json!("CARGO_MANIFEST_DIR")),
            "a variable of this process that no command of the session is given"
        );
    }

    #[tokio::test]
    async fn a_tool_that_asks_first_is_offered_to_codex() {
        let turn = hosted_turn(
            ["file_read", "authenticated_post", "ungranted"]
                .map(|name| Arc::new(NamedTool::new(name)) as Arc<dyn Tool>),
            permissions(
                &["file_read", "authenticated_post"],
                &["authenticated_post"],
            ),
            PermissionPreset::Workspace,
            TurnAttendance::Attended,
        )
        .await;
        let mut names = dynamic_tools(&turn)
            .into_iter()
            .map(|tool| tool.name)
            .collect::<Vec<_>>();
        names.sort();
        assert_eq!(names, ["authenticated_post", "file_read"]);
    }

    #[test]
    fn paths_outside_the_workspace_are_rejected() {
        assert!(path_within(Path::new("/work/file"), &["/work".into()]).is_some());
        assert!(path_within(Path::new("/elsewhere/file"), &["/work".into()]).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn paths_beneath_a_symlinked_parent_outside_the_workspace_are_rejected() {
        use std::os::unix::fs::symlink;

        let workspace = tempfile::tempdir().expect("create workspace");
        let outside = tempfile::tempdir().expect("create outside directory");
        symlink(outside.path(), workspace.path().join("escape")).expect("create escape symlink");

        assert!(
            path_within(
                &workspace.path().join("escape/new-file.txt"),
                &[workspace.path().to_path_buf()],
            )
            .is_none()
        );
    }

    /// The grants of a session that asks about each of Codex's own actions.
    fn asked_about() -> PermissionConfig {
        permissions(&["*"], &["shell", "file_write", "file_edit"])
    }

    fn attended_workspace(permissions: PermissionConfig) -> ToolDispatcher {
        dispatcher_for(
            own_action_tools(),
            permissions,
            PermissionPreset::Workspace,
            TurnAttendance::Attended,
        )
    }

    fn opening() -> Value {
        json!({
            "receive":{"method":"thread/start"},
            "send":[{"jsonrpc":"2.0","id":"$request_id","result":{"thread":{"id":"fake-thread"}}}]
        })
    }

    /// The turn starts, and Codex then sends `events`.
    fn turn_sending(events: impl IntoIterator<Item = Value>) -> Value {
        let mut send =
            vec![json!({"jsonrpc":"2.0","id":"$request_id","result":{"turn":{"id":"fake-turn"}}})];
        send.extend(events);
        json!({"receive":{"method":"turn/start","params":{"approvalsReviewer":"user"}},"send":send})
    }

    /// `turn`, started under the approval policy `policy`.
    fn under(policy: &str, mut turn: Value) -> Value {
        turn["receive"]["params"]["approvalPolicy"] = policy.into();
        turn
    }

    fn command_request(id: &str, command: &str) -> Value {
        json!({"jsonrpc":"2.0","id":id,"method":"item/commandExecution/requestApproval","params":{
            "itemId":format!("item-{id}"),"command":command,"cwd":"/work","reason":"to finish the job"
        }})
    }

    fn answered(id: &str, decision: &str, then: Vec<Value>) -> Value {
        json!({
            "receiveExact":true,
            "receive":{"jsonrpc":"2.0","id":id,"result":{"decision":decision}},
            "send":then
        })
    }

    fn interrupted() -> Value {
        json!({
            "receive":{"method":"turn/interrupt","params":{"threadId":"fake-thread","turnId":"fake-turn"}},
            "send":[{"jsonrpc":"2.0","id":"$request_id","result":{}}]
        })
    }

    /// Where the session asks about them, Codex's own command and patch are
    /// each put to the person, and Codex goes on by the answer.
    #[tokio::test]
    async fn codex_s_command_and_patch_go_on_by_the_person_s_answers() {
        for (answer, decision) in [
            (ApprovalDecisionValue::Approved, "accept"),
            (ApprovalDecisionValue::Rejected, "decline"),
        ] {
            let changes = json!([{"path":"/work/notes.md","kind":{"type":"update","move_path":null},"diff":"@@"}]);
            let ran = Scripted {
                dispatcher: attended_workspace(asked_about()),
                answers: vec![(answer, AnswerScope::Once); 2],
                ..Scripted::new(json!({"keepOpen":true,"steps":[
                    {
                        "receive":{"method":"thread/start","params":{
                            "approvalPolicy":"untrusted","approvalsReviewer":"user","permissions":PROFILE,
                            "config":{"permissions":{PROFILE:{"filesystem":{"/work":"write"}}}}
                        }},
                        "send":opening()["send"]
                    },
                    under("untrusted", turn_sending([command_request("command", "make")])),
                    answered("command", decision, vec![
                        json!({"jsonrpc":"2.0","method":"item/started","params":{"item":{"id":"patch","type":"fileChange","changes":changes}}}),
                        json!({"jsonrpc":"2.0","id":"change","method":"item/fileChange/requestApproval","params":{"itemId":"patch"}}),
                    ]),
                    answered("change", decision, successful_turn_notifications()),
                ]}))
            }
            .run()
            .await;
            assert_eq!(
                ran.result.as_ref().expect("the turn completes").response,
                "done"
            );
            assert_eq!(
                ran.questions(),
                [
                    (
                        "shell".to_owned(),
                        json!({"command":"make","cwd":"/work","justification":"to finish the job"})
                    ),
                    ("file_edit".to_owned(), json!({"changes":changes})),
                ]
            );
            let recorded: Vec<_> = ran
                .storage
                .list_audit_events()
                .await
                .unwrap()
                .into_iter()
                .filter(|event| event.event_kind == "codex_approval")
                .map(|event| event.metadata["decision"].clone())
                .collect();
            assert_eq!(recorded, [decision, decision]);
        }
    }

    /// An answer the person asked to be remembered covers the next command,
    /// and is about the shell: a patch is still asked about.
    #[tokio::test]
    async fn a_remembered_answer_covers_codex_s_next_command_and_not_its_patch() {
        let ran = Scripted {
            dispatcher: attended_workspace(asked_about()),
            answers: vec![
                (ApprovalDecisionValue::Approved, AnswerScope::Session),
                (ApprovalDecisionValue::Rejected, AnswerScope::Once),
            ],
            ..Scripted::new(json!({"keepOpen":true,"steps":[
                opening(),
                turn_sending([command_request("first", "ls")]),
                answered("first", "accept", vec![command_request("second", "make")]),
                answered("second", "accept", vec![
                    json!({"jsonrpc":"2.0","method":"item/started","params":{"item":{"id":"patch","type":"fileChange","changes":[{"path":"/work/new","kind":{"type":"add"},"diff":""}]}}}),
                    json!({"jsonrpc":"2.0","id":"change","method":"item/fileChange/requestApproval","params":{"itemId":"patch"}}),
                ]),
                answered("change", "decline", successful_turn_notifications()),
            ]}))
        }
        .run()
        .await;
        ran.result.as_ref().expect("the turn completes");
        let asked: Vec<_> = ran.questions().into_iter().map(|(tool, _)| tool).collect();
        assert_eq!(asked, ["shell", "file_write"]);
    }

    /// Commands that arrive together are asked about one after another, in
    /// the order Codex asked, while its events go on being read.
    #[tokio::test]
    async fn questions_that_arrive_together_are_put_one_at_a_time() {
        let mut together = vec![
            command_request("first", "one"),
            command_request("second", "two"),
        ];
        together.push(
            json!({"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"delta":"working, "}}),
        );
        let ran = Scripted {
            dispatcher: attended_workspace(asked_about()),
            answers: vec![
                (ApprovalDecisionValue::Approved, AnswerScope::Once),
                (ApprovalDecisionValue::Rejected, AnswerScope::Once),
            ],
            ..Scripted::new(json!({"keepOpen":true,"steps":[
                opening(),
                turn_sending(together),
                answered("first", "accept", vec![]),
                answered("second", "decline", successful_turn_notifications()),
            ]}))
        }
        .run()
        .await;
        assert_eq!(
            ran.result.expect("the turn completes").response,
            "working, done"
        );
    }

    /// Nobody is asked in an unattended turn: Codex works inside its sandbox
    /// on the session's grants, and is refused leave to work outside it.
    #[tokio::test]
    async fn an_unattended_turn_refuses_codex_leave_to_work_outside_its_sandbox() {
        let ran = Scripted {
            dispatcher: dispatcher_for(
                own_action_tools(),
                asked_about(),
                PermissionPreset::Workspace,
                TurnAttendance::Unattended,
            ),
            config: AgentConfig {
                approval_prompts_enabled: false,
                ..workspace_config()
            },
            ..Scripted::new(json!({"keepOpen":true,"steps":[
                {
                    "receive":{"method":"thread/start","params":{
                        "approvalPolicy":"on-request","permissions":PROFILE,
                        "config":{"permissions":{PROFILE:{"filesystem":{"/work":"write"}}}}
                    }},
                    "send":opening()["send"]
                },
                under("on-request", turn_sending([command_request("command", "make")])),
                answered("command", "decline", successful_turn_notifications()),
            ]}))
        }
        .run()
        .await;
        assert!(ran.questions().is_empty());
        assert_eq!(ran.result.expect("the turn completes").response, "done");
    }

    /// A change is declined unasked where any path it touches, a moved
    /// file's new place included, lies outside the workspace or somewhere
    /// in it the session may only read, or where the paths are not known.
    #[tokio::test]
    async fn a_patch_reaching_where_the_session_may_not_write_is_declined_unasked() {
        let inside = json!({"path":"/work/a","kind":{"type":"update"}});
        let patch = |id: &str, change: Value| {
            vec![
                json!({"jsonrpc":"2.0","method":"item/started","params":{"item":{"id":id,"type":"fileChange","changes":[change]}}}),
                json!({"jsonrpc":"2.0","id":id,"method":"item/fileChange/requestApproval","params":{"itemId":id}}),
            ]
        };
        let ran = Scripted {
            dispatcher: attended_workspace(asked_about()),
            reach: swage_sandbox::SandboxConfig {
                read_only_paths: vec!["/work/reference".into()],
                ..workspace_reach()
            },
            ..Scripted::new(json!({"keepOpen":true,"steps":[
                opening(),
                turn_sending(patch("outside", json!({"path":"/elsewhere/a","kind":{"type":"update"}}))),
                answered("outside", "decline", patch("moved", json!({
                    "path":"/work/a","kind":{"type":"update","move_path":"/elsewhere/a"}
                }))),
                answered("moved", "decline", patch("reference", json!({
                    "path":"/work/reference/a","kind":{"type":"update"}
                }))),
                answered("reference", "decline", patch("into-reference", json!({
                    "path":"/work/a","kind":{"type":"update","move_path":"/work/reference/a"}
                }))),
                // A patch is judged whole and as it was last told.
                answered("into-reference", "decline", vec![
                    json!({"jsonrpc":"2.0","method":"item/started","params":{"item":{"id":"grown","type":"fileChange","changes":[inside]}}}),
                    json!({"jsonrpc":"2.0","method":"item/fileChange/patchUpdated","params":{"itemId":"grown","changes":[inside, {"path":"/work/reference/a","kind":{"type":"update"}}]}}),
                    json!({"jsonrpc":"2.0","id":"grown","method":"item/fileChange/requestApproval","params":{"itemId":"grown"}}),
                ]),
                answered("grown", "decline", vec![
                    json!({"jsonrpc":"2.0","method":"item/started","params":{"item":{"id":"root","type":"fileChange","changes":[inside]}}}),
                    json!({"jsonrpc":"2.0","id":"root","method":"item/fileChange/requestApproval","params":{"itemId":"root","grantRoot":"/work/reference"}}),
                ]),
                answered("root", "decline", vec![
                    json!({"jsonrpc":"2.0","id":"unknown","method":"item/fileChange/requestApproval","params":{"itemId":"never-announced"}}),
                ]),
                answered("unknown", "decline", successful_turn_notifications()),
            ]}))
        }
        .run()
        .await;
        assert!(ran.questions().is_empty());
        assert_eq!(ran.result.expect("the turn completes").response, "done");
    }

    /// Codex asks leave for `changes` in one request, and is answered
    /// `decision`.
    fn patch_answered(changes: &Value, decision: &str) -> Value {
        json!({"keepOpen":true,"steps":[
            opening(),
            turn_sending([
                json!({"jsonrpc":"2.0","method":"item/started","params":{"item":{"id":"patch","type":"fileChange","changes":changes}}}),
                json!({"jsonrpc":"2.0","id":"change","method":"item/fileChange/requestApproval","params":{"itemId":"patch"}}),
            ]),
            answered("change", decision, successful_turn_notifications()),
        ]})
    }

    /// Codex applies a patch whole, so one that edits a file and also
    /// creates, deletes or moves one needs the leave of both file tools, and
    /// each is asked about its own part.
    #[tokio::test]
    async fn a_patch_needs_leave_for_everything_in_it() {
        const EDIT: &str = "file_edit";
        const WRITE: &str = "file_write";
        let edit = json!({"path":"/work/a","kind":{"type":"update","move_path":null},"diff":"@@ -1 +1 @@\n-old\n+new\n"});
        let add = json!({"path":"/work/n","kind":{"type":"add"},"diff":"hi\n"});
        let delete = json!({"path":"/work/b","kind":{"type":"delete"},"diff":"old\n"});
        let moved = json!({"path":"/work/b","kind":{"type":"update","move_path":"/work/c"},"diff":"\n\nMoved to: /work/c"});
        let moved_and_edited = json!({"path":"/work/b","kind":{"type":"update","move_path":"/work/c"},"diff":"@@ -1 +1 @@\n-old\n+new\n\n\nMoved to: /work/c"});
        let two_tools: Vec<(Value, Value, Value)> = [&add, &delete, &moved]
            .into_iter()
            .flat_map(|write| {
                [json!([edit, write]), json!([write, edit])]
                    .map(|patch| (patch, json!([edit]), json!([write])))
            })
            .chain([(
                json!([moved_and_edited]),
                json!([moved_and_edited]),
                json!([moved_and_edited]),
            )])
            .collect();
        let approved = ApprovalDecisionValue::Approved;
        let rejected = ApprovalDecisionValue::Rejected;
        for (patch, edits, writes) in two_tools {
            for (granted, asked, answers, decision, questions) in [
                // One tool refused refuses the patch, and nobody is asked
                // about the other.
                (&[WRITE][..], &[][..], vec![], "decline", vec![]),
                (&[WRITE], &[WRITE], vec![], "decline", vec![]),
                (&[EDIT], &[], vec![], "decline", vec![]),
                (&[EDIT], &[EDIT], vec![], "decline", vec![]),
                (&[EDIT, WRITE], &[], vec![], "accept", vec![]),
                (
                    &[EDIT, WRITE],
                    &[EDIT],
                    vec![approved],
                    "accept",
                    vec![(EDIT, &edits)],
                ),
                (
                    &[EDIT, WRITE],
                    &[EDIT],
                    vec![rejected],
                    "decline",
                    vec![(EDIT, &edits)],
                ),
                (
                    &[EDIT, WRITE],
                    &[WRITE],
                    vec![rejected],
                    "decline",
                    vec![(WRITE, &writes)],
                ),
                (
                    &[EDIT, WRITE],
                    &[EDIT, WRITE],
                    vec![approved, approved],
                    "accept",
                    vec![(EDIT, &edits), (WRITE, &writes)],
                ),
                (
                    &[EDIT, WRITE],
                    &[EDIT, WRITE],
                    vec![approved, rejected],
                    "decline",
                    vec![(EDIT, &edits), (WRITE, &writes)],
                ),
                (
                    &[EDIT, WRITE],
                    &[EDIT, WRITE],
                    vec![rejected],
                    "decline",
                    vec![(EDIT, &edits)],
                ),
            ] {
                let case =
                    format!("{patch} with {granted:?} asking {asked:?}, answered {answers:?}");
                let ran = Scripted {
                    dispatcher: attended_workspace(permissions(granted, asked)),
                    answers: answers
                        .into_iter()
                        .map(|answer| (answer, AnswerScope::Once))
                        .collect(),
                    ..Scripted::new(patch_answered(&patch, decision))
                }
                .run()
                .await;
                assert_eq!(ran.result.as_ref().expect(&case).response, "done", "{case}");
                let questions: Vec<_> = questions
                    .into_iter()
                    .map(|(tool, changes)| (tool.to_owned(), json!({"changes":changes})))
                    .collect();
                assert_eq!(ran.questions(), questions, "{case}");
                let recorded = ran.storage.list_audit_events().await.unwrap();
                let answer = recorded
                    .iter()
                    .find(|event| event.event_kind == "codex_approval")
                    .expect(&case);
                assert_eq!(answer.metadata["decision"], decision, "{case}");
                assert_eq!(
                    answer.metadata["reviewed_as"],
                    json!([
                        {"tool":EDIT,"arguments":{"changes":edits}},
                        {"tool":WRITE,"arguments":{"changes":writes}},
                    ]),
                    "{case}"
                );
            }
        }
        // A patch of one kind is one tool's.
        for (patch, tool) in [
            (json!([edit]), EDIT),
            (json!([add]), WRITE),
            (json!([delete]), WRITE),
            (json!([moved]), WRITE),
            (json!([add, delete, moved]), WRITE),
        ] {
            let other = if tool == EDIT { WRITE } else { EDIT };
            for (granted, decision) in [(tool, "accept"), (other, "decline")] {
                let ran = Scripted {
                    dispatcher: attended_workspace(permissions(&[granted], &[])),
                    ..Scripted::new(patch_answered(&patch, decision))
                }
                .run()
                .await;
                ran.result
                    .unwrap_or_else(|error| panic!("{patch} with {granted}: {error}"));
            }
        }
    }

    /// Access to a folder that is withdrawn while the person considers a
    /// change to it holds: their leave does not outlast it.
    #[tokio::test]
    async fn a_patch_allowed_after_its_folder_became_read_only_is_declined() {
        let changes = json!([{"path":"/work/a","kind":{"type":"update"},"diff":"@@"}]);
        let ran = Scripted {
            dispatcher: attended_workspace(asked_about()),
            answers: vec![(ApprovalDecisionValue::Approved, AnswerScope::Once)],
            reach_once_asked: Some(swage_sandbox::SandboxConfig {
                read_only_paths: vec!["/work".into()],
                ..workspace_reach()
            }),
            ..Scripted::new(patch_answered(&changes, "decline"))
        }
        .run()
        .await;
        assert_eq!(ran.questions().len(), 1);
        assert_eq!(ran.result.expect("the turn completes").response, "done");
    }

    /// A grant withdrawn while Codex works stops it, since its sandbox stays
    /// as open as it started. One that leaves what it has goes unnoticed.
    #[tokio::test]
    async fn a_grant_withdrawn_mid_turn_stops_codex() {
        let changes = json!([{"path":"/work/a","kind":{"type":"update"},"diff":"@@"}]);
        let ran = Scripted {
            dispatcher: attended_workspace(asked_about()),
            grants_change_at_a_question: true,
            reach_once_asked: Some(swage_sandbox::SandboxConfig {
                read_only_paths: vec!["/work/kept".into()],
                ..workspace_reach()
            }),
            ..Scripted::new(json!({"steps":[
                opening(),
                turn_sending([
                    json!({"jsonrpc":"2.0","method":"item/started","params":{"item":{"id":"patch","type":"fileChange","changes":changes}}}),
                    json!({"jsonrpc":"2.0","id":"change","method":"item/fileChange/requestApproval","params":{"itemId":"patch"}}),
                ]),
                interrupted(),
            ]}))
        }
        .run()
        .await;
        assert!(matches!(ran.result, Err(AgentError::AccessWithdrawn)));
        assert_eq!(ran.turn().await.state, TurnState::Failed);

        let ran = Scripted {
            dispatcher: attended_workspace(asked_about()),
            grants_change_at_a_question: true,
            answers: vec![(ApprovalDecisionValue::Approved, AnswerScope::Once)],
            reach_once_asked: Some(swage_sandbox::SandboxConfig {
                write_paths: vec!["/work".into(), "/more".into()],
                ..workspace_reach()
            }),
            ..Scripted::new(patch_answered(&changes, "accept"))
        }
        .run()
        .await;
        assert_eq!(ran.result.expect("the turn completes").response, "done");
    }

    /// A turn Codex did not stop when it was asked to is asked again as the
    /// turn ends.
    #[tokio::test]
    async fn an_interrupt_codex_refuses_is_asked_again() {
        let changes = json!([{"path":"/work/a","kind":{"type":"update"},"diff":"@@"}]);
        let ran = Scripted {
            dispatcher: attended_workspace(asked_about()),
            grants_change_at_a_question: true,
            reach_once_asked: Some(swage_sandbox::SandboxConfig {
                read_only_paths: vec!["/work/kept".into()],
                ..workspace_reach()
            }),
            ..Scripted::new(json!({"steps":[
                opening(),
                turn_sending([
                    json!({"jsonrpc":"2.0","method":"item/started","params":{"item":{"id":"patch","type":"fileChange","changes":changes}}}),
                    json!({"jsonrpc":"2.0","id":"change","method":"item/fileChange/requestApproval","params":{"itemId":"patch"}}),
                ]),
                {
                    "receive":{"method":"turn/interrupt"},
                    "send":[{"jsonrpc":"2.0","id":"$request_id","error":{"code":-32603,"message":"busy"}}]
                },
                {
                    "receive":{"method":"thread/backgroundTerminals/clean"},
                    "send":[{"jsonrpc":"2.0","id":"$request_id","result":{}}]
                },
                interrupted(),
            ]}))
        }
        .run()
        .await;
        assert!(matches!(ran.result, Err(AgentError::AccessWithdrawn)));
        let interrupts = ran
            .frames
            .iter()
            .filter(|frame| frame["method"] == "turn/interrupt");
        assert_eq!(interrupts.count(), 2, "{:?}", ran.frames);
    }

    /// A change that names no file is of files not known.
    #[tokio::test]
    async fn a_patch_with_a_change_that_names_no_file_is_declined_unasked() {
        let changes = json!([{"path":"/work/a","kind":{"type":"update"},"diff":"@@"},{"kind":{"type":"add"},"diff":""}]);
        let ran = Scripted {
            dispatcher: attended_workspace(asked_about()),
            ..Scripted::new(patch_answered(&changes, "decline"))
        }
        .run()
        .await;
        assert!(ran.questions().is_empty());
        assert_eq!(ran.result.expect("the turn completes").response, "done");
    }

    /// A Stop while a question is open ends the turn cancelled, withdraws the
    /// question and gives Codex no answer to go on from.
    #[tokio::test]
    async fn a_stop_while_codex_waits_on_the_person_withdraws_the_question() {
        let ran = Scripted {
            dispatcher: attended_workspace(asked_about()),
            stops_at_an_open_question: true,
            ..Scripted::new(json!({"steps":[
                opening(),
                turn_sending([command_request("command", "make")]),
                interrupted(),
            ]}))
        }
        .run()
        .await;
        assert!(matches!(ran.result, Err(AgentError::Cancelled)));
        assert_eq!(ran.turn().await.state, TurnState::Cancelled);
        let approvals: Vec<_> = {
            let db = ran.storage.db.lock().await;
            db.approvals
                .values()
                .map(|approval| approval.state.clone())
                .collect()
        };
        assert_eq!(approvals, [swage_storage::model::ApprovalState::Expired]);
    }

    /// A Stop that comes while a change is being judged is not followed by
    /// leave to make it, though nothing stood in the change's way.
    #[tokio::test]
    async fn a_stop_while_a_change_is_judged_gives_no_leave() {
        struct Stops(CancellationToken);
        #[async_trait::async_trait]
        impl swage_tool::dispatch::ToolCallHook for Stops {
            async fn before_dispatch(
                &self,
                _: &str,
                arguments: Value,
                _: &dyn swage_tool::context::ToolContext,
            ) -> swage_tool::dispatch::CallHookDecision {
                self.0.cancel();
                swage_tool::dispatch::CallHookDecision::Continue(arguments)
            }
        }
        let cancellation = CancellationToken::new();
        let changes = json!([{"path":"/work/a","kind":{"type":"update"},"diff":"@@"}]);
        let ran = Scripted {
            dispatcher: attended_workspace(permissions(&["*"], &[]))
                .with_call_hook(Arc::new(Stops(cancellation.clone()))),
            cancellation,
            ..Scripted::new(json!({"steps":[
                opening(),
                turn_sending([
                    json!({"jsonrpc":"2.0","method":"item/started","params":{"item":{"id":"patch","type":"fileChange","changes":changes}}}),
                    json!({"jsonrpc":"2.0","id":"change","method":"item/fileChange/requestApproval","params":{"itemId":"patch"}}),
                ]),
                interrupted(),
            ]}))
        }
        .run()
        .await;
        assert!(matches!(ran.result, Err(AgentError::Cancelled)));
        assert_eq!(ran.frames.len(), 3, "{:?}", ran.frames);
        assert_eq!(ran.turn().await.state, TurnState::Cancelled);
    }

    /// A question nobody answers in time ends the turn where its timer says
    /// so, and Codex is told to stop.
    #[tokio::test]
    async fn a_question_whose_timer_ends_the_turn_interrupts_codex() {
        let mut permissions = asked_about();
        permissions.require_approval[0].timeout_secs = Some(0);
        permissions.require_approval[0].timeout_policy =
            Some(swage_core::ApprovalTimeoutPolicy::Interrupt);
        let ran = Scripted {
            dispatcher: attended_workspace(permissions),
            ..Scripted::new(json!({"steps":[
                opening(),
                turn_sending([command_request("command", "make")]),
                interrupted(),
            ]}))
        }
        .run()
        .await;
        assert!(matches!(ran.result, Err(AgentError::ApprovalTimedOut)));
        assert_eq!(ran.turn().await.state, TurnState::Interrupted);
    }

    /// What other turns send on the same server or the same thread is not
    /// this turn's: not their text, nor their ending.
    #[tokio::test]
    async fn another_turn_s_text_and_ending_are_not_taken_for_this_turn_s() {
        let of = |thread: &str, turn: &str, method: &str, extra: Value| {
            let mut params = extra;
            params["threadId"] = thread.into();
            if method == "turn/completed" {
                params["turn"] = json!({"id":turn,"status":"completed"});
            } else {
                params["turnId"] = turn.into();
            }
            json!({"jsonrpc":"2.0","method":method,"params":params})
        };
        let mut events = Vec::new();
        for (thread, turn) in [
            ("other-thread", "other-turn"),
            ("fake-thread", "earlier-turn"),
        ] {
            events.extend([
                of(
                    thread,
                    turn,
                    "item/agentMessage/delta",
                    json!({"delta":"not this turn's"}),
                ),
                of(
                    thread,
                    turn,
                    "item/completed",
                    json!({"item":{"id":"x","type":"agentMessage","text":"nor this"}}),
                ),
                of(thread, turn, "turn/completed", json!({})),
            ]);
        }
        events.extend(successful_turn_notifications());
        let ran = Scripted::new(json!({"keepOpen":true,"steps":[opening(), turn_sending(events)]}))
            .run()
            .await;
        assert_eq!(ran.shown(), "done");
        assert_eq!(ran.result.expect("the turn completes").response, "done");
    }

    /// What another turn asks for on this turn's thread is refused: no
    /// question is put for it, no tool runs, and nothing it said of its own
    /// work is taken for what this turn asks about.
    #[tokio::test]
    async fn another_turn_s_requests_are_not_served_by_this_turn() {
        let changes = json!([{"path":"/work/a","kind":{"type":"update"},"diff":"@@"}]);
        let request = |id: &str, turn: Value, method: &str, extra: Value| {
            let mut params = extra;
            params["turnId"] = turn;
            json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})
        };
        let refused = |id: &str| json!({"receive":{"id":id,"error":{"code":-32601}}});
        let ran = Scripted {
            dispatcher: attended_workspace(asked_about()),
            ..Scripted::new(json!({"keepOpen":true,"steps":[
                opening(),
                turn_sending([
                    request("command", json!("earlier-turn"), "item/commandExecution/requestApproval",
                        json!({"itemId":"c","command":"make","cwd":"/work"})),
                    json!({"jsonrpc":"2.0","method":"item/started","params":{
                        "turnId":"earlier-turn","item":{"id":"patch","type":"fileChange","changes":changes}
                    }}),
                    request("change", json!("earlier-turn"), "item/fileChange/requestApproval",
                        json!({"itemId":"patch"})),
                    request("call", json!("earlier-turn"), "item/tool/call",
                        json!({"callId":"t","tool":"file_edit","arguments":{}})),
                    request("no-turn", Value::Null, "item/commandExecution/requestApproval",
                        json!({"itemId":"n","command":"make","cwd":"/work"})),
                    // This turn's, about an item only the earlier one showed.
                    json!({"jsonrpc":"2.0","id":"unshown","method":"item/fileChange/requestApproval",
                        "params":{"itemId":"patch"}}),
                ]),
                refused("command"),
                refused("change"),
                refused("call"),
                refused("no-turn"),
                answered("unshown", "decline", successful_turn_notifications()),
            ]}))
        }
        .run()
        .await;
        assert!(ran.questions().is_empty());
        let done = ran.result.as_ref().expect("the turn completes");
        assert_eq!(done.tool_calls_count, 0);
        let answers = ran.storage.list_audit_events().await.unwrap();
        assert_eq!(
            answers
                .iter()
                .filter(|event| event.event_kind == "codex_approval")
                .count(),
            1,
            "only this turn's own request is in its record"
        );
    }

    /// An agent Codex starts for the turn works on a thread of its own: its
    /// command is this turn's to ask about, its words are not the reply, and
    /// what it still has going when the turn ends is stopped.
    #[tokio::test]
    async fn an_agent_codex_starts_asks_through_the_turn_and_ends_with_it() {
        let started = |thread: &str, turn: &str| {
            json!({"jsonrpc":"2.0","method":"turn/started","params":{
                "threadId":thread,"turn":{"id":turn,"rootTurnId":"fake-turn"}
            }})
        };
        let mut finishing = vec![
            json!({"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{
                "threadId":"agent-thread","turnId":"agent-turn","delta":"to the lead"
            }}),
            json!({"jsonrpc":"2.0","method":"item/completed","params":{
                "threadId":"agent-thread","turnId":"agent-turn","item":{"id":"c","type":"commandExecution"}
            }}),
        ];
        finishing.extend(successful_turn_notifications());
        let asked_to = |method: &str, params: Value| {
            json!({
                "receive":{"method":method,"params":params},
                "send":[{"jsonrpc":"2.0","id":"$request_id","result":{}}]
            })
        };
        let ran = Scripted {
            dispatcher: attended_workspace(asked_about()),
            answers: vec![(ApprovalDecisionValue::Approved, AnswerScope::Once)],
            ..Scripted::new(json!({"steps":[
                opening(),
                turn_sending([
                    started("fake-thread", "fake-turn"),
                    started("agent-thread", "agent-turn"),
                    json!({"jsonrpc":"2.0","id":"command","method":"item/commandExecution/requestApproval","params":{
                        "threadId":"agent-thread","turnId":"agent-turn","itemId":"c","command":"make","cwd":"/work"
                    }}),
                ]),
                answered("command", "accept", finishing),
                asked_to("turn/interrupt", json!({"threadId":"agent-thread","turnId":"agent-turn"})),
                asked_to("thread/backgroundTerminals/clean", json!({"threadId":"agent-thread"})),
                asked_to("thread/backgroundTerminals/clean", json!({"threadId":"fake-thread"})),
            ]}))
        }
        .run()
        .await;
        assert_eq!(
            ran.questions(),
            [("shell".to_owned(), json!({"command":"make","cwd":"/work"}))]
        );
        assert_eq!(
            ran.result.as_ref().expect("the turn completes").response,
            "done"
        );
        assert_eq!(ran.frames.len(), 6, "{:?}", ran.frames);
        let recorded = ran.storage.list_audit_events().await.unwrap();
        assert!(recorded.iter().any(|event| {
            event.event_kind == "codex_item"
                && event.summary == "commandExecution"
                && event.metadata["codex_thread_id"] == "agent-thread"
        }));
    }

    /// Codex announces no item for a command its sandbox stopped. The call
    /// and its answer are recorded once, beside the items Codex announces.
    #[tokio::test]
    async fn a_command_codex_s_sandbox_stopped_is_in_the_turn_s_record() {
        let raw = |item: Value| json!({"jsonrpc":"2.0","method":"rawResponseItem/completed","params":{"item":item}});
        let call = |id: &str, cmd: &str| {
            raw(
                json!({"type":"function_call","name":"exec_command","call_id":id,
                "arguments":json!({"cmd":cmd}).to_string()}),
            )
        };
        let answer = |id: &str, output: &str| {
            raw(json!({"type":"function_call_output","call_id":id,"output":output}))
        };
        let item = |method: &str| {
            json!({"jsonrpc":"2.0","method":method,"params":{
                "item":{"id":"ran","type":"commandExecution","command":"ls"}
            }})
        };
        let mut events = vec![
            call("ran", "ls"),
            item("item/started"),
            item("item/completed"),
            answer("ran", "a"),
            call("stopped", "cat /home/me/.ssh/id"),
            answer("stopped", "Permission denied"),
        ];
        events.extend(successful_turn_notifications());
        let ran = Scripted::new(json!({"steps":[opening(), turn_sending(events)]}))
            .run()
            .await;
        ran.result.as_ref().expect("the turn completes");
        let recorded = ran.storage.list_audit_events().await.unwrap();
        let recorded: Vec<_> = recorded
            .iter()
            .filter(|event| event.event_kind == "codex_item")
            .collect();
        let named = |name: &str| {
            let mut events = recorded.iter().filter(|event| event.summary == name);
            let event = events.next().expect("the command is recorded");
            assert!(events.next().is_none(), "{name} is recorded once");
            event.metadata["item"].clone()
        };
        assert_eq!(named("commandExecution")["command"], "ls");
        let stopped = named("exec_command");
        assert_eq!(stopped["arguments"], r#"{"cmd":"cat /home/me/.ssh/id"}"#);
        assert_eq!(stopped["output"], "Permission denied");
    }

    fn started_command(id: &str) -> Value {
        json!({"jsonrpc":"2.0","method":"item/started","params":{
            "item":{"id":id,"type":"commandExecution","command":id,"status":"inProgress"}
        }})
    }

    /// The commands in the turn's record, as they were when recorded.
    async fn recorded_commands(ran: &Ran) -> Vec<Value> {
        let recorded = ran.storage.list_audit_events().await.unwrap();
        recorded
            .into_iter()
            .filter(|event| event.summary == "commandExecution")
            .map(|event| event.metadata["item"].clone())
            .collect()
    }

    /// Codex says no more of a command that is still running when its turn
    /// completes, so the turn's record has it as it was left.
    #[tokio::test]
    async fn a_command_left_running_is_in_a_completed_turn_s_record() {
        let mut events = vec![
            started_command("make serve"),
            json!({"jsonrpc":"2.0","method":"rawResponseItem/completed","params":{"item":{
                "type":"function_call_output","call_id":"make serve","output":"still running"
            }}}),
        ];
        events.extend(successful_turn_notifications());
        let ran = Scripted::new(json!({"steps":[opening(), turn_sending(events)]}))
            .run()
            .await;
        ran.result.as_ref().expect("the turn completes");
        let commands = recorded_commands(&ran).await;
        assert_eq!(commands.len(), 1, "{commands:?}");
        assert_eq!(commands[0]["status"], "inProgress");
        assert_eq!(commands[0]["output"], "still running");
    }

    /// However a turn ends short, the command it cut off is in its record.
    #[tokio::test]
    async fn a_command_cut_off_with_its_turn_is_in_the_turn_s_record() {
        let failed = json!({"jsonrpc":"2.0","method":"turn/completed","params":{
            "turn":{"id":"fake-turn","status":"failed","error":{"message":"overloaded"}}
        }});
        let ran = Scripted::new(json!({"steps":[
            opening(),
            turn_sending([started_command("make"), failed]),
        ]}))
        .run()
        .await;
        ran.result.as_ref().expect_err("the turn fails");
        assert_eq!(recorded_commands(&ran).await.len(), 1);

        let ran = Scripted {
            dispatcher: attended_workspace(asked_about()),
            stops_at_an_open_question: true,
            ..Scripted::new(json!({"steps":[
                opening(),
                turn_sending([started_command("make"), command_request("command", "ls")]),
                interrupted(),
            ]}))
        }
        .run()
        .await;
        assert!(matches!(ran.result, Err(AgentError::Cancelled)));
        assert_eq!(recorded_commands(&ran).await.len(), 1);
    }

    /// A conversation goes on with its Codex thread while the thread's tools
    /// and settings are what the session now gives. One started under other
    /// grants is left for a new one, since Codex keeps what a loaded thread
    /// started with.
    #[tokio::test]
    async fn a_thread_started_under_other_grants_is_not_resumed() {
        let run = |opening: Value, kept_thread, read_only_paths, same_server| {
            Scripted {
                same_server,
                dispatcher: attended_workspace(permissions(&["*"], &[])),
                reach: swage_sandbox::SandboxConfig {
                    read_only_paths,
                    ..workspace_reach()
                },
                kept_thread,
                ..Scripted::new(json!({"keepOpen":true,"steps":[
                    opening,
                    turn_sending(successful_turn_notifications()),
                ]}))
            }
            .run()
        };
        let first = run(opening(), None, Vec::new(), true).await;
        first.result.as_ref().expect("the first turn completes");
        let setup = {
            let db = first.storage.db.lock().await;
            db.codex_thread_setup_json.values().next().cloned().unwrap()
        };
        let kept = Some(("fake-thread".to_owned(), setup));

        let resumed = json!({
            "receive":{"method":"thread/resume","params":{
                "threadId":"fake-thread","permissions":PROFILE,
                "config":{"permissions":{PROFILE:{"filesystem":{"/work":"write"}}}}
            }},
            "send":opening()["send"]
        });
        let same = run(resumed, kept.clone(), Vec::new(), true).await;
        same.result.as_ref().expect("the thread is resumed");

        let narrowed = json!({
            "receive":{"method":"thread/start","params":{
                "config":{"permissions":{PROFILE:{"filesystem":{"/work":"write","/work/reference":"read"}}}}
            }},
            "send":opening()["send"]
        });
        let reference = vec!["/work/reference".into()];
        let changed = run(narrowed, kept.clone(), reference, true).await;
        changed.result.as_ref().expect("a new thread is started");

        // Nor is one an app server that has since stopped had started.
        let raw = json!({
            "receive":{"method":"thread/start","params":{"experimentalRawEvents":true}},
            "send":opening()["send"]
        });
        let restarted = run(raw, kept, Vec::new(), false).await;
        restarted.result.as_ref().expect("a new thread is started");
    }

    /// A Codex that does not say its thread runs under the session's
    /// permissions is given nothing to do.
    #[tokio::test]
    async fn a_codex_that_does_not_take_the_session_s_permissions_is_given_no_turn() {
        let ran = Scripted::new(json!({"steps":[{
            "receive":{"method":"thread/start"},
            "send":[{"jsonrpc":"2.0","id":"$request_id","result":{
                "thread":{"id":"fake-thread"},"activePermissionProfile":null
            }}]
        }]}))
        .run()
        .await;
        let refused = ran.result.expect_err("no turn is started").to_string();
        assert!(
            refused.contains("did not take the session's permissions"),
            "{refused}"
        );
        assert_eq!(ran.frames.len(), 1);
    }

    /// The text a person was shown before Codex failed is kept with the
    /// failure, and so is a message Codex sent whole after one it streamed.
    #[tokio::test]
    async fn a_failed_codex_turn_keeps_the_reply_it_showed() {
        let ran = Scripted::new(json!({"steps":[
            opening(),
            turn_sending([
                json!({"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"itemId":"one","delta":"half "}}),
                json!({"jsonrpc":"2.0","method":"item/completed","params":{"item":{"id":"one","type":"agentMessage","text":"half "}}}),
                json!({"jsonrpc":"2.0","method":"item/completed","params":{"item":{"id":"two","type":"agentMessage","text":"a reply"}}}),
                json!({"jsonrpc":"2.0","method":"turn/completed","params":{"turn":{"id":"fake-turn","status":"failed","error":{"message":"overloaded"}}}}),
            ]),
        ]}))
        .run()
        .await;
        assert!(ran.result.is_err());
        assert_eq!(ran.shown(), "half a reply");
        let turn = ran.turn().await;
        assert_eq!(turn.state, TurnState::Failed);
        assert_eq!(turn.assistant_response.as_deref(), Some("half a reply"));
    }

    fn schema_config() -> AgentConfig {
        workspace_config().with_output_schema(json!({"type":"object","required":["result"]}), 1)
    }

    /// Views are shown each attempt as it is written, and told where the
    /// reply starts again; the accepted attempt alone is kept. A turn stopped
    /// in a retry keeps the text of the attempts it made.
    #[tokio::test]
    async fn a_reply_retried_against_its_schema_keeps_only_the_accepted_attempt() {
        let attempt = |turn: &str, text: &str| {
            vec![
                json!({"jsonrpc":"2.0","id":"$request_id","result":{"turn":{"id":turn}}}),
                json!({"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"delta":text}}),
            ]
        };
        let ended = |turn: &str| json!({"jsonrpc":"2.0","method":"turn/completed","params":{"turn":{"id":turn,"status":"completed"}}});
        let refused = {
            let mut send = attempt("first", "not json");
            send.push(ended("first"));
            json!({"receive":{"method":"turn/start"},"send":send})
        };
        let accepted = {
            let mut send = attempt("second", r#"{"result":true}"#);
            send.push(ended("second"));
            json!({"receive":{"method":"turn/start"},"send":send})
        };
        let ran = Scripted {
            config: schema_config(),
            ..Scripted::new(json!({"keepOpen":true,"steps":[opening(), refused, accepted]}))
        }
        .run()
        .await;
        ran.result.as_ref().expect("the retry is accepted");
        let written: Vec<_> = ran
            .events
            .iter()
            .filter_map(|event| match event {
                AgentEvent::Token { content } => Some(content.as_str()),
                AgentEvent::OutputSchemaRetry { .. } => Some("retry"),
                _ => None,
            })
            .collect();
        assert_eq!(written, ["not json", "retry", r#"{"result":true}"#]);
        assert_eq!(
            ran.turn().await.assistant_response.as_deref(),
            Some(r#"{"result":true}"#)
        );

        let mut asking = attempt("second", "still ");
        asking.push(command_request("command", "make"));
        let ran = Scripted {
            config: schema_config(),
            dispatcher: attended_workspace(asked_about()),
            stops_at_an_open_question: true,
            ..Scripted::new(json!({"steps":[
                opening(),
                refused,
                {"receive":{"method":"turn/start"},"send":asking},
                {"receive":{"method":"turn/interrupt","params":{"turnId":"second"}},"send":[{"jsonrpc":"2.0","id":"$request_id","result":{}}]},
            ]}))
        }
        .run()
        .await;
        assert!(matches!(ran.result, Err(AgentError::Cancelled)));
        assert_eq!(
            ran.turn().await.assistant_response.as_deref(),
            Some("not jsonstill ")
        );
        assert_eq!(ran.shown(), "not jsonstill ");
    }
}
