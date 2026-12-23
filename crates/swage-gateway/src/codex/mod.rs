//! Gateway policy adapter for Codex App Server turns.

mod requests;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use serde_json::{Value, json};
use swage_agent::event::SchemaValidationError;
use swage_agent::model_call::{ModelCallSteps, ModelReply, ReplyCalls};
use swage_agent::{
    AgentError, AgentEvent, HostedReply, HostedTurn, OutboundMessage,
    extraction::extract_json_values,
};
use swage_codex::{AppServerClient, ClientError, DynamicToolSpec, ThreadEvent};
use swage_core::{ChatMessage, EffortControl, FinishReason, ResolvedEffort, Role, StorageError};
use swage_protocol::client::turn::TurnServingModel;
use swage_storage::{
    model::{AppendMessage, NewAuditEvent, ThreadState, TurnEnding, TurnState},
    store::Storage,
};
use swage_tool::dispatch::ToolDispatcher;
use tokio::sync::mpsc;
use uuid::Uuid;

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
    views: HostedReply<'a>,
    /// The safe text of attempts whose shape was refused. A turn that ends
    /// without an accepted reply keeps it; a completed one shows only the
    /// accepted attempt.
    refused: String,
    /// The current attempt's text as Codex sent it.
    current: String,
    /// Whether steps have yet to rewrite `current`, which until then is not
    /// the person's to see.
    awaits_steps: bool,
    /// Whether the whole reply is on the record already.
    recorded: bool,
}

impl ReplySoFar<'_> {
    fn push(&mut self, text: &str) {
        self.current.push_str(text);
        self.views.push(text);
    }

    /// Give up on the current attempt, keeping its text.
    fn refuse_attempt(&mut self, safe: &str) {
        self.refused.push_str(safe);
        self.current.clear();
    }

    /// What a turn ending here keeps of the reply.
    fn kept(&self, turn: &HostedTurn) -> Option<String> {
        if self.recorded {
            return None;
        }
        let mut kept = self.refused.clone();
        if !self.awaits_steps {
            kept.push_str(&turn.safe_reply(&self.current));
        }
        Some(kept)
    }
}

/// A Codex turn under way, as `turn/interrupt` names it.
struct CodexTurn {
    thread_id: String,
    turn_id: String,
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
    let awaits_steps = request.serves_after();
    let mut reply = ReplySoFar {
        views: turn.reply(awaits_steps || turn.config().output_schema.is_some()),
        refused: String::new(),
        current: String::new(),
        awaits_steps,
        recorded: false,
    };
    let mut schema_failure = None;
    let mut under_way = None;
    let result = run_model(
        &state,
        &request,
        &mut reply,
        &mut under_way,
        &mut schema_failure,
    )
    .await;
    let Err(error) = &result else {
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
    let kept = reply.kept(turn);
    let ended = turn
        .end_short(kept.as_deref(), ending, &mut reply.views)
        .await;
    if let Some(failed) = failed.filter(|_| ended == Some(TurnState::Failed)) {
        turn.send(failed);
    }
    // The ending is written before Codex is asked to interrupt: a shutdown
    // does not wait on its answer.
    if let Some((client, CodexTurn { thread_id, turn_id })) = under_way
        && let Err(error) = client
            .request(
                "turn/interrupt",
                json!({"threadId":thread_id,"turnId":turn_id}),
            )
            .await
    {
        tracing::debug!(%error, "Codex could not be asked to interrupt its turn");
    }
    result
}

/// Start the turn's Codex thread, or resume the one its conversation has,
/// and say which model Codex reports for it.
async fn open_thread(
    state: &AppState,
    request: &CodexTurnRequest,
    client: &AppServerClient,
    developer_instructions: String,
    confinement: &Confinement,
) -> Result<(String, Option<TurnServingModel>), AgentError> {
    let tools = dynamic_tools(&request.turn);
    let tools_json = serde_json::to_string(&tools).unwrap_or_default();
    let stored_thread_id = state
        .storage
        .get_codex_thread_id(request.thread_id())
        .await?;
    let stored_tools_json = state
        .storage
        .get_codex_tools_json(request.thread_id())
        .await?;
    let opened = swage_agent::ProviderRoundOutcome::Responded { tool_calls: 0 };
    if let Some(thread_id) =
        stored_thread_id.filter(|_| stored_tools_json.as_deref() == Some(&tools_json))
    {
        let params = json!({
            "threadId": thread_id,
            "developerInstructions": developer_instructions,
            "approvalPolicy": confinement.approval_policy,
            "approvalsReviewer": APPROVALS_REVIEWER,
        });
        let response = request
            .ask_codex(client, 0, "thread/resume", params)
            .await?;
        request.settle_round(0, opened);
        return Ok((thread_id, reported_model(request, &response)));
    }
    let params = json!({
        "model": request.model,
        "sandbox": confinement.sandbox_mode(),
        "approvalPolicy": confinement.approval_policy,
        "approvalsReviewer": APPROVALS_REVIEWER,
        "cwd": request.turn.config().working_directory,
        "developerInstructions": developer_instructions,
        "ephemeral": false,
        "dynamicTools": tools,
    });
    let response = request.ask_codex(client, 0, "thread/start", params).await?;
    request.settle_round(0, opened);
    let thread_id = response
        .pointer("/thread/id")
        .or_else(|| response.get("threadId"))
        .and_then(Value::as_str)
        .ok_or_else(|| provider_error("thread/start response omitted the thread id"))?
        .to_string();
    state
        .storage
        .set_codex_thread_id(request.thread_id(), Some(&thread_id))
        .await?;
    state
        .storage
        .set_codex_tools_json(request.thread_id(), Some(&tools_json))
        .await?;
    Ok((thread_id, reported_model(request, &response)))
}

async fn run_model(
    state: &AppState,
    request: &CodexTurnRequest,
    reply: &mut ReplySoFar<'_>,
    under_way: &mut Option<(AppServerClient, CodexTurn)>,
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
    let confinement = Confinement::of(turn);
    let (codex_thread_id, thread_model) = open_thread(
        state,
        request,
        &client,
        render_context(&context),
        &confinement,
    )
    .await?;
    let mut events = client.subscribe_thread(&codex_thread_id);

    let config = turn.config();
    let validator = config
        .output_schema
        .as_ref()
        .map(swage_core::json_schema_validator)
        .transpose()
        .map_err(|error| AgentError::InvalidConfig(format!("invalid output schema: {error}")))?;
    let mut last_serving_model = None;
    let mut structured_output = None;
    let mut input_tokens = 0u32;
    let mut output_tokens = 0u32;
    let mut usage_complete = true;
    let mut tool_count = 0u32;
    // Items by the thread that has them and their id. A request names the
    // item it is about, which was announced before it.
    let mut items = HashMap::<(String, String), Value>::new();
    for attempt in 0..=config.max_output_retries {
        reply.awaits_steps = request.serves_after();
        let round = attempt as usize + 1;
        let mut attempt_usage = None;
        // Whether a model call of this attempt has had its use of the
        // prompt cache recorded.
        let mut attempt_cache_recorded = false;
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
            "sandboxPolicy": confinement.sandbox_policy(&config.allowed_paths),
            "approvalPolicy": confinement.approval_policy,
            "approvalsReviewer": APPROVALS_REVIEWER,
            "cwd": config.working_directory,
            "outputSchema": config.output_schema,
        });
        add_codex_effort(&mut params, request.effort.as_ref());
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
        *under_way = Some((
            client.clone(),
            CodexTurn {
                thread_id: codex_thread_id.clone(),
                turn_id: codex_turn_id.clone(),
            },
        ));
        // The thread also carries what is left of an earlier turn on it, and
        // the turns of threads this one started.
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
        let serving = requests::serve(state, &client, turn, asks);
        tokio::pin!(serving);
        let mut served = None;
        let outcome = loop {
            let event = tokio::select! {
                biased;
                () = turn.stopped() => break Err(AgentError::Cancelled),
                result = &mut serving => {
                    served = Some(());
                    break result;
                }
                event = events.recv() => event,
            };
            let notification = match event {
                Some(ThreadEvent::Notification(notification)) => notification,
                Some(ThreadEvent::Request(incoming)) => {
                    if incoming.method == "item/tool/call" {
                        if is_this_turn(&incoming.params) {
                            record_output_model(&serving_model);
                        }
                        tool_count += 1;
                        attempt_tool_count += 1;
                    }
                    let item = item_key(&incoming.params, "/itemId")
                        .and_then(|key| items.get(&key))
                        .cloned();
                    let _ = asked.send(requests::Asked {
                        request: incoming,
                        round,
                        item,
                    });
                    continue;
                }
                None => {
                    *under_way = None;
                    break Err(provider_error("Codex App Server transport closed mid-turn"));
                }
            };
            let params = &notification.params;
            match notification.method.as_str() {
                "item/started" | "item/updated" => {
                    if let Some(key) = item_key(params, "/item/id") {
                        items.insert(key, params["item"].clone());
                    }
                    continue;
                }
                "item/fileChange/patchUpdated" => {
                    if let Some(item) =
                        item_key(params, "/itemId").and_then(|key| items.get_mut(&key))
                    {
                        item["changes"] = params["changes"].clone();
                    }
                    continue;
                }
                _ => {}
            }
            if !is_this_turn(params) {
                tracing::debug!(method = %notification.method, "ignoring a Codex notification of another turn");
                continue;
            }
            match notification.method.as_str() {
                "model/rerouted" => {
                    if let Some(model) = &mut serving_model
                        && let Some(target) = params["toModel"].as_str()
                    {
                        model.model_id = target.to_owned();
                    }
                }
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
                    let _ = record_audit(
                        &state.storage,
                        turn.execution().session_id,
                        turn_id,
                        "codex_item",
                        item["type"].as_str().unwrap_or("item"),
                        json!({
                            "codex_thread_id":codex_thread_id,
                            "codex_turn_id":codex_turn_id,
                            "item":item,
                        }),
                    )
                    .await;
                }
                "thread/tokenUsage/updated" => {
                    let last = params
                        .pointer("/tokenUsage/last")
                        .or_else(|| params.get("last"));
                    record_cache_use(state, request, last, serving_model.as_ref()).await;
                    attempt_cache_recorded = true;
                    attempt_usage = last
                        .and_then(|last| {
                            let count = |key: &str| u32::try_from(last.get(key)?.as_u64()?).ok();
                            Some((count("inputTokens")?, count("outputTokens")?))
                        })
                        .or(attempt_usage);
                }
                "turn/completed" => {
                    *under_way = None;
                    if params.pointer("/turn/status").and_then(Value::as_str) != Some("completed") {
                        break Err(provider_error(
                            params
                                .pointer("/turn/error/message")
                                .and_then(Value::as_str)
                                .unwrap_or("Codex turn failed"),
                        ));
                    }
                    record_output_model(&serving_model);
                    // A turn that answered made a model call, whose usage
                    // Codex did not report.
                    if !attempt_cache_recorded {
                        record_cache_use(state, request, None, serving_model.as_ref()).await;
                    }
                    break Ok(());
                }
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
                    reply.current = settled.text;
                }
            }
            reply.awaits_steps = false;
            request.required_step_error()?;
        }

        match attempt_usage {
            Some((attempt_input_tokens, attempt_output_tokens)) => {
                input_tokens = input_tokens.saturating_add(attempt_input_tokens);
                output_tokens = output_tokens.saturating_add(attempt_output_tokens);
            }
            None => usage_complete = false,
        }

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
            if usage_complete {
                record_usage(state, turn_id, input_tokens, output_tokens).await?;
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
    reply.views.finish(&response);
    if usage_complete {
        record_usage(state, turn_id, input_tokens, output_tokens).await?;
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
        input_tokens: usage_complete.then_some(input_tokens),
        output_tokens: usage_complete.then_some(output_tokens),
        tool_calls_count: tool_count,
        structured_output: structured_output.clone(),
    });
    Ok(OutboundMessage {
        incomplete_reason: None,
        response,
        turn_id,
        input_tokens,
        output_tokens,
        tool_calls_count: tool_count,
        structured_output,
    })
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

/// An item by its thread and its own id, which `id_path` finds in `params`.
fn item_key(params: &Value, id_path: &str) -> Option<(String, String)> {
    Some((
        params["threadId"].as_str()?.to_owned(),
        params.pointer(id_path)?.as_str()?.to_owned(),
    ))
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

/// Requests for leave come to the turn, which asks the person. Codex's own
/// default for some accounts has a model of its choosing answer them.
const APPROVALS_REVIEWER: &str = "user";

/// What Codex may do by itself this turn, and what it asks about.
struct Confinement {
    /// Whether its commands and patches may write in the workspace: where the
    /// session's preset allows changes and a tool that makes them is granted,
    /// asked about or not.
    writes: bool,
    approval_policy: &'static str,
}

impl Confinement {
    fn of(turn: &HostedTurn) -> Self {
        let own_actions = [
            requests::COMMAND_TOOL,
            requests::EDIT_TOOL,
            requests::WRITE_TOOL,
        ];
        let dispatcher = turn.dispatcher();
        let offered = dispatcher.map(ToolDispatcher::offered_tools);
        let writes = turn.config().permission_preset.allows_changes()
            && offered
                .is_some_and(|offered| own_actions.iter().any(|tool| offered.contains(*tool)));
        // Codex asks about everything it would do, or only about leaving its
        // sandbox. It cannot be told to ask about commands and not patches,
        // so where the session asks about either it asks about both, and
        // what the session has no question about is allowed as it asks.
        let asks = dispatcher.is_some_and(|dispatcher| {
            dispatcher
                .enforced_approvals()
                .iter()
                .any(|asked| own_actions.contains(&asked.tool_name.as_str()))
        });
        Self {
            writes,
            approval_policy: if writes && asks {
                "untrusted"
            } else {
                "on-request"
            },
        }
    }

    fn sandbox_mode(&self) -> &'static str {
        if self.writes {
            "workspace-write"
        } else {
            "read-only"
        }
    }

    fn sandbox_policy(&self, roots: &[std::path::PathBuf]) -> Value {
        if self.writes {
            json!({"type":"workspaceWrite","writableRoots":roots,"networkAccess":false,"excludeSlashTmp":true,"excludeTmpdirEnvVar":true})
        } else {
            json!({"type":"readOnly","networkAccess":false})
        }
    }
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

/// Record the prompt cache's part in one model call Codex made inside a
/// turn, from the usage it reported for the call (`usage`, its `last`
/// usage; `None` where it reported none). Codex sends its requests itself,
/// so the call is judged by its own report alone, and has no `completion`
/// event for its record to name.
async fn record_cache_use(
    state: &AppState,
    request: &CodexTurnRequest,
    usage: Option<&Value>,
    serving: Option<&TurnServingModel>,
) {
    let count = |key: &str| {
        usage?
            .get(key)
            .and_then(Value::as_u64)
            .and_then(|count| u32::try_from(count).ok())
    };
    let input_tokens = count("inputTokens");
    let reported = swage_core::TokenUsage::new(input_tokens.unwrap_or(0), 0).with_cache(
        count("cachedInputTokens"),
        None,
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
        model: serving.map_or_else(|| request.model.clone(), |model| model.model_id.clone()),
        session_id: Some(request.turn.execution().session_id),
        turn_id: Some(request.turn_id()),
        input_tokens,
        cache_read_tokens: reported.cache_read_input_tokens,
        cache_write_tokens: None,
        cache_write_long_tokens: None,
        verdict: judgement.verdict,
        changed_at: None,
        wait_ms: None,
        expected_tokens: None,
        stated_lifetime_seconds: None,
    };
    if let Err(error) = state
        .storage
        .record_prompt_cache_observation(observation)
        .await
    {
        tracing::warn!(%error, "failed to record a Codex call's use of its prompt cache");
    }
}
#[cfg(test)]
mod tests {
    use super::requests::path_allowed;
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

    /// A turn run against a scripted App Server.
    struct Scripted {
        scenario: Value,
        dispatcher: ToolDispatcher,
        config: AgentConfig,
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
                effort: None,
                fail_audit_writes: false,
                cancellation: CancellationToken::new(),
                model_call_steps: None,
                step_failures: None,
                answers: Vec::new(),
                stops_at_an_open_question: false,
            }
        }

        async fn run(self) -> Ran {
            let storage = Arc::new(crate::test_support::MockStorage::new());
            let (mut state, session_id) =
                crate::test_support::make_state_with_storage(Vec::new(), Arc::clone(&storage))
                    .await;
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
            if self.fail_audit_writes {
                storage.fail_audit_writes();
            }
            let (client_side, server_side) = tokio::io::duplex(64 * 1024);
            let (client_read, client_write) = tokio::io::split(client_side);
            let (server_read, server_write) = tokio::io::split(server_side);
            let client =
                AppServerClient::new(client_write, client_read, std::time::Duration::from_secs(2));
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
                model: "fake-codex".to_string(),
                provider_id: Some("test-codex".into()),
                effort: self.effort,
                user_message: "scripted turn".to_string(),
                model_call_steps: self.model_call_steps,
                step_failures: self.step_failures,
                failure_wording,
            };
            let person_state = state.clone();
            let mut answers = self.answers.into_iter();
            let stops = self.stops_at_an_open_question;
            let cancellation = self.cancellation;
            let person = tokio::spawn(async move {
                let mut seen = Vec::new();
                while let Some(event) = events.recv().await {
                    if let AgentEvent::ApprovalRequired { approval_id, .. } = &event {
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

    async fn run_cancelled_scripted_turn(
        scenario: Value,
    ) -> (Result<OutboundMessage, AgentError>, Vec<AgentEvent>) {
        let cancellation = CancellationToken::new();
        cancellation.cancel();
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
        let sessions = storage.list_sessions_by_agent_id("gateway").await.unwrap();
        let threads = storage.list_by_session(sessions[0].id).await.unwrap();
        let turns = storage.list_turns_by_thread(threads[0].id).await.unwrap();
        assert_eq!(
            turns[0].state.to_string(),
            "cancelled",
            "provider cancellation must persist the turn's cancelled state"
        );
        (result, events)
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

    #[tokio::test]
    async fn scripted_mid_turn_cancellation_interrupts_the_provider_round() {
        let scenario = json!({"steps":[
            {
                "receive":{"method":"thread/start"},
                "send":[{"jsonrpc":"2.0","id":"$request_id","result":{"thread":{"id":"fake-thread"}}}]
            },
            {
                "receive":{"method":"turn/start"},
                "send":[{"jsonrpc":"2.0","id":"$request_id","result":{"turn":{"id":"fake-turn"}}}]
            },
            {
                "receive":{"method":"turn/interrupt"},
                "send":[{"jsonrpc":"2.0","id":"$request_id","result":{}}]
            }
        ]});

        let (result, events) = run_cancelled_scripted_turn(scenario).await;

        assert!(matches!(result, Err(AgentError::Cancelled)));
        assert!(events.iter().any(|event| matches!(
            event,
            AgentEvent::ProviderRoundSettled {
                round: 1,
                outcome: swage_agent::ProviderRoundOutcome::Interrupted,
                ..
            }
        )));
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
                .contains("transport closed")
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
        let dispatcher =
            ToolDispatcher::allow_all([Arc::new(NamedTool::echoing("file_read")) as Arc<dyn Tool>])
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
                    {"jsonrpc":"2.0","id":"tool-request","method":"item/tool/call","params":{"tool":"file_read","callId":"call-1","arguments":{}}}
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
        assert!(events.iter().any(
            |event| matches!(event, AgentEvent::ToolEnd { call_id, .. } if call_id == "call-1")
        ));
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, AgentEvent::TurnCompleted { .. }))
        );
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

    /// What Codex may do by itself, and whether it asks about it, follow the
    /// grants, the preset and who can answer.
    #[tokio::test]
    async fn codex_is_confined_and_asks_as_the_session_does() {
        use PermissionPreset::{ReadOnly, Unrestricted, Workspace};
        use TurnAttendance::{Attended, Unattended};
        let gated = ["shell", "file_edit"];
        for (case, granted, asked, preset, attendance, sandbox, policy) in [
            (
                "no grant to write",
                &["file_read"][..],
                &[][..],
                Workspace,
                Attended,
                "readOnly",
                "on-request",
            ),
            (
                "gated but not granted",
                &["file_read"],
                &gated,
                Workspace,
                Attended,
                "readOnly",
                "on-request",
            ),
            (
                "granted outright",
                &["file_write"],
                &[],
                Workspace,
                Attended,
                "workspaceWrite",
                "on-request",
            ),
            (
                "granted and asked about",
                &["*"],
                &gated,
                Workspace,
                Attended,
                "workspaceWrite",
                "untrusted",
            ),
            (
                "nobody to ask",
                &["*"],
                &gated,
                Workspace,
                Unattended,
                "workspaceWrite",
                "on-request",
            ),
            (
                "read-only",
                &["*"],
                &gated,
                ReadOnly,
                Attended,
                "readOnly",
                "on-request",
            ),
            (
                "unrestricted",
                &["*"],
                &gated,
                Unrestricted,
                Attended,
                "workspaceWrite",
                "on-request",
            ),
            (
                "unrestricted without a grant",
                &["file_read"],
                &[],
                Unrestricted,
                Attended,
                "readOnly",
                "on-request",
            ),
        ] {
            let turn = hosted_turn(
                own_action_tools(),
                permissions(granted, asked),
                preset,
                attendance,
            )
            .await;
            let confinement = Confinement::of(&turn);
            let written = confinement.sandbox_policy(&["/work".into()]);
            assert_eq!(written["type"], sandbox, "{case}");
            assert_eq!(written["networkAccess"], false, "{case}");
            assert_eq!(confinement.approval_policy, policy, "{case}");
            if sandbox == "workspaceWrite" {
                assert_eq!(written["writableRoots"], json!(["/work"]), "{case}");
                assert_eq!(written["excludeSlashTmp"], true, "{case}");
                assert_eq!(written["excludeTmpdirEnvVar"], true, "{case}");
            }
        }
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
        assert!(path_allowed(Path::new("/work/file"), &["/work".into()]));
        assert!(!path_allowed(
            Path::new("/elsewhere/file"),
            &["/work".into()]
        ));
    }

    #[cfg(unix)]
    #[test]
    fn paths_beneath_a_symlinked_parent_outside_the_workspace_are_rejected() {
        use std::os::unix::fs::symlink;

        let workspace = tempfile::tempdir().expect("create workspace");
        let outside = tempfile::tempdir().expect("create outside directory");
        symlink(outside.path(), workspace.path().join("escape")).expect("create escape symlink");

        assert!(!path_allowed(
            &workspace.path().join("escape/new-file.txt"),
            &[workspace.path().to_path_buf()],
        ));
    }

    /// The grants of a session under the default approval list.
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
        json!({"receive":{"method":"turn/start"},"send":send})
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

    /// Under the default approval list Codex's own command and patch are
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
                            "approvalPolicy":"untrusted","approvalsReviewer":"user","sandbox":"workspace-write"
                        }},
                        "send":opening()["send"]
                    },
                    turn_sending([command_request("command", "make")]),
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
                    "receive":{"method":"thread/start","params":{"approvalPolicy":"on-request","sandbox":"workspace-write"}},
                    "send":opening()["send"]
                },
                turn_sending([command_request("command", "make")]),
                answered("command", "decline", successful_turn_notifications()),
            ]}))
        }
        .run()
        .await;
        assert!(ran.questions().is_empty());
        assert_eq!(ran.result.expect("the turn completes").response, "done");
    }

    /// A change is declined unasked where any path it touches, a moved
    /// file's new place included, lies outside the workspace, or where the
    /// paths are not known.
    #[tokio::test]
    async fn a_patch_reaching_outside_the_workspace_is_declined_unasked() {
        let patch = |id: &str, change: Value| {
            vec![
                json!({"jsonrpc":"2.0","method":"item/started","params":{"item":{"id":id,"type":"fileChange","changes":[change]}}}),
                json!({"jsonrpc":"2.0","id":id,"method":"item/fileChange/requestApproval","params":{"itemId":id}}),
            ]
        };
        let ran = Scripted {
            dispatcher: attended_workspace(asked_about()),
            ..Scripted::new(json!({"keepOpen":true,"steps":[
                opening(),
                turn_sending(patch("outside", json!({"path":"/elsewhere/a","kind":{"type":"update"}}))),
                answered("outside", "decline", patch("moved", json!({
                    "path":"/work/a","kind":{"type":"update","move_path":"/elsewhere/a"}
                }))),
                answered("moved", "decline", vec![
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

    /// Views are shown the accepted attempt alone; a turn stopped in a retry
    /// keeps the text of the attempts it made.
    #[tokio::test]
    async fn a_reply_retried_against_its_schema_shows_only_the_accepted_attempt() {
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
        assert_eq!(ran.shown(), r#"{"result":true}"#);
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
