//! Gateway policy adapter for Codex App Server turns.

use std::collections::HashMap;
use std::{path::Path, sync::Arc, time::Instant};

use serde_json::{Value, json};
use swage_agent::event::SchemaValidationError;
use swage_agent::model_call::{ModelCallSteps, ModelReply, ReplyCalls};
use swage_agent::{
    AgentConfig, AgentError, AgentEvent, OutboundMessage,
    extraction::{extract_json_values, mask_reply_secrets},
};
use swage_codex::{AppServerClient, ClientError, ContentItem, DynamicToolSpec, ToolCallResponse};
use swage_core::{ChatMessage, EffortControl, FinishReason, ResolvedEffort, Role, StorageError};
use swage_protocol::client::turn::TurnServingModel;
use swage_storage::{
    model::{AppendMessage, NewAuditEvent, NewToolCall, ThreadState, TurnEnding, TurnState},
    store::Storage,
};
use swage_tool::{
    dispatch::ToolDispatcher,
    permission::{PermissionCheckResult, PermissionConfig, check_permission},
};
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::state::AppState;
use swage_protocol::client::permission::PermissionPreset;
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

#[derive(Clone)]
pub struct CodexTurnRequest {
    pub session_id: Uuid,
    pub thread_id: Uuid,
    pub turn_id: Uuid,
    pub agent_id: String,
    pub model: String,
    pub provider_id: Option<String>,
    pub effort: Option<ResolvedEffort>,
    pub user_message: String,
    pub assembled_context: Vec<ChatMessage>,
    pub agent_config: AgentConfig,
    pub permissions: PermissionConfig,
    pub dispatcher: Arc<ToolDispatcher>,
    pub event_tx: mpsc::UnboundedSender<AgentEvent>,
    pub cancellation: CancellationToken,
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

    async fn wait_for_required_step_failure(&self) -> String {
        match &self.step_failures {
            Some(policy) => policy.wait_for_failure().await,
            None => std::future::pending().await,
        }
    }
}

fn settle_provider_round(
    request: &CodexTurnRequest,
    round: usize,
    outcome: swage_agent::ProviderRoundOutcome,
) {
    let _ = request.event_tx.send(AgentEvent::ProviderRoundSettled {
        turn_id: request.turn_id,
        round,
        outcome,
    });
}

/// End a stopped turn in one write with the reply the person was shown
/// so far: cancelled by a person's Stop, or interrupted with shutdown's
/// reason when the gateway is stopping.
async fn settle_cancelled_turn(
    state: &AppState,
    request: &CodexTurnRequest,
    shown: &str,
) -> Result<(), AgentError> {
    let ending = match state.turn_interruption.get() {
        Some(reason) => TurnEnding::ShutDown(reason.clone()),
        None => TurnEnding::Cancelled,
    };
    let reply = (!shown.is_empty()).then(|| assistant_reply(request, shown));
    state
        .storage
        .end_turn(
            request.thread_id,
            request.turn_id,
            reply,
            Vec::new(),
            ending,
        )
        .await?;
    Ok(())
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

pub async fn run_turn(
    state: AppState,
    request: CodexTurnRequest,
) -> Result<OutboundMessage, AgentError> {
    let turn_id = request.turn_id;
    let thread_id = request.thread_id;
    let session_id = request.session_id;
    let event_tx = request.event_tx.clone();
    let failure_wording = request.failure_wording.clone();
    let mut schema_failure = None;
    let result = run_turn_inner(state.clone(), request, &mut schema_failure).await;
    if let Err(error) = &result
        && !matches!(error, AgentError::Cancelled)
    {
        let (explanation, failed) = failure_account(&failure_wording, error, schema_failure);
        // Seal the turn's ending before writing it so an acknowledged Stop
        // keeps its cancellation and a failure is published only after it
        // lands durably, with its reason, calls and idle thread in one write.
        let concluded = state
            .turn_ownership
            .session(session_id)
            .conclude_failure(turn_id, &explanation)
            .await;
        let ending = match concluded {
            TurnState::Cancelled => TurnEnding::Cancelled,
            TurnState::Interrupted => TurnEnding::ShutDown(
                state
                    .turn_interruption
                    .get()
                    .cloned()
                    .unwrap_or_else(|| crate::shutdown::TURN_SHUTDOWN_REASON.to_owned()),
            ),
            _ => TurnEnding::Failed(explanation),
        };
        let recorded = match state
            .storage
            .end_turn(thread_id, turn_id, None, Vec::new(), ending)
            .await
        {
            Ok(TurnState::Failed) => true,
            Ok(_) => false,
            Err(storage_error) => {
                tracing::warn!(%turn_id, error = %storage_error, "failed to record Codex turn ending");
                false
            }
        };
        if recorded {
            let _ = event_tx.send(failed);
        }
    }
    result
}

async fn run_turn_inner(
    state: AppState,
    request: CodexTurnRequest,
    schema_failure: &mut Option<AgentEvent>,
) -> Result<OutboundMessage, AgentError> {
    let handle = state
        .codex_supervisor
        .ensure_running()
        .await
        .map_err(|error| {
            AgentError::ProviderFailed(swage_core::ProviderError::InvalidResponse(format!(
                "Codex App Server unavailable: {error}"
            )))
        })?;
    let client = handle.client;
    let mut notifications = client.subscribe();
    let mut server_requests = client.subscribe_requests();

    state
        .storage
        .update_turn_state(request.turn_id, TurnState::Processing)
        .await?;
    state
        .storage
        .update_state(request.thread_id, ThreadState::Processing)
        .await?;
    let _ = request.event_tx.send(AgentEvent::TurnStarted {
        turn_id: request.turn_id,
    });

    let holds_round_text = request
        .model_call_steps
        .as_ref()
        .is_some_and(|steps| steps.serves_after());
    let tools = dynamic_tools(&request.dispatcher, &request.permissions);
    let tools_json = serde_json::to_string(&tools).unwrap_or_default();
    // Codex is handed the turn's context once, when its thread starts or
    // resumes, and makes its own rounds inside it: the steps before the
    // model call see that context once, as round 1.
    let context = match request.model_call_steps.as_ref() {
        Some(steps) => tokio::select! {
            biased;
            () = request.cancellation.cancelled() => {
                settle_cancelled_turn(&state, &request, "").await?;
                return Err(AgentError::Cancelled);
            }
            context = steps.before(1, request.assembled_context.clone()) => context,
        },
        None => request.assembled_context.clone(),
    };
    request.required_step_error()?;
    let developer_instructions = render_context(&context);
    let stored_thread_id = state.storage.get_codex_thread_id(request.thread_id).await?;
    let stored_tools_json = state
        .storage
        .get_codex_tools_json(request.thread_id)
        .await?;
    let preset = request.agent_config.permission_preset;
    let (codex_thread_id, thread_model) =
        match stored_thread_id.filter(|_| stored_tools_json.as_deref() == Some(&tools_json)) {
            Some(thread_id) => {
                let resume_request = json!({
                    "threadId": thread_id,
                    "developerInstructions": developer_instructions,
                });
                let _ = request.event_tx.send(AgentEvent::ProviderRequestPrepared {
                    turn_id: request.turn_id,
                    round: 0,
                    request: json!({"method":"thread/resume","params":resume_request}),
                });
                let response = match client.request("thread/resume", resume_request).await {
                    Ok(response) => {
                        settle_provider_round(
                            &request,
                            0,
                            swage_agent::ProviderRoundOutcome::Responded { tool_calls: 0 },
                        );
                        response
                    }
                    Err(error) => {
                        let error = provider_error(error);
                        settle_provider_round(
                            &request,
                            0,
                            swage_agent::ProviderRoundOutcome::Failed {
                                message: error.to_string(),
                            },
                        );
                        return Err(error);
                    }
                };
                (thread_id, reported_model(&request, &response))
            }
            None => {
                let start_request = json!({
                    "model": request.model,
                    "sandbox": sandbox_mode(&request.permissions, preset),
                    "approvalPolicy": "on-request",
                    "cwd": request.agent_config.working_directory,
                    "developerInstructions": developer_instructions,
                    "ephemeral": false,
                    "dynamicTools": tools,
                });
                let _ = request.event_tx.send(AgentEvent::ProviderRequestPrepared {
                    turn_id: request.turn_id,
                    round: 0,
                    request: json!({"method":"thread/start","params":start_request}),
                });
                let response = match client.request("thread/start", start_request).await {
                    Ok(response) => {
                        settle_provider_round(
                            &request,
                            0,
                            swage_agent::ProviderRoundOutcome::Responded { tool_calls: 0 },
                        );
                        response
                    }
                    Err(error) => {
                        let error = provider_error(error);
                        settle_provider_round(
                            &request,
                            0,
                            swage_agent::ProviderRoundOutcome::Failed {
                                message: error.to_string(),
                            },
                        );
                        return Err(error);
                    }
                };
                let thread_id = response
                    .pointer("/thread/id")
                    .or_else(|| response.get("threadId"))
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        AgentError::ProviderFailed(swage_core::ProviderError::InvalidResponse(
                            "thread/start response omitted the thread id".to_string(),
                        ))
                    })?
                    .to_string();
                state
                    .storage
                    .set_codex_thread_id(request.thread_id, Some(&thread_id))
                    .await?;
                state
                    .storage
                    .set_codex_tools_json(request.thread_id, Some(&tools_json))
                    .await?;
                (thread_id, reported_model(&request, &response))
            }
        };

    let mut last_serving_model = None;
    let sandbox_policy = sandbox_policy(
        &request.permissions,
        preset,
        &request.agent_config.allowed_paths,
    );
    let validator = request
        .agent_config
        .output_schema
        .as_ref()
        .map(swage_core::json_schema_validator)
        .transpose()
        .map_err(|error| AgentError::InvalidConfig(format!("invalid output schema: {error}")))?;
    let mut structured_output = None;
    let mut response_text = String::new();
    let mut input_tokens = 0u32;
    let mut output_tokens = 0u32;
    let mut usage_complete = true;
    let mut tool_count = 0u32;
    for attempt in 0..=request.agent_config.max_output_retries {
        response_text.clear();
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
        let mut provider_request = json!({
            "threadId": codex_thread_id,
            "input": [{"type":"text", "text":input}],
            "sandboxPolicy": sandbox_policy,
            "approvalPolicy": "on-request",
            "cwd": request.agent_config.working_directory,
            "outputSchema": request.agent_config.output_schema,
        });
        add_codex_effort(&mut provider_request, request.effort.as_ref());
        let _ = request.event_tx.send(AgentEvent::ProviderRequestPrepared {
            turn_id: request.turn_id,
            round,
            request: json!({"method":"turn/start","params":provider_request.clone()}),
        });
        let turn_response = match client.request("turn/start", provider_request).await {
            Ok(response) => response,
            Err(error) => {
                let error = provider_error(error);
                settle_provider_round(
                    &request,
                    round,
                    swage_agent::ProviderRoundOutcome::Failed {
                        message: error.to_string(),
                    },
                );
                return Err(error);
            }
        };
        let codex_turn_id = turn_response
            .pointer("/turn/id")
            .or_else(|| turn_response.get("turnId"))
            .and_then(Value::as_str)
            .map(ToString::to_string);
        let belongs_to_turn = |params: &Value| {
            params["threadId"]
                .as_str()
                .is_none_or(|id| id == codex_thread_id)
                && params["turnId"]
                    .as_str()
                    .or_else(|| params.pointer("/turn/id").and_then(Value::as_str))
                    .is_none_or(|id| Some(id) == codex_turn_id.as_deref())
        };
        let mut record_output_model = |params: &Value, model: &Option<TurnServingModel>| {
            if belongs_to_turn(params)
                && let Some(model) = model
                && last_serving_model.as_ref() != Some(model)
            {
                last_serving_model = Some(model.clone());
                let _ = request.event_tx.send(AgentEvent::RuntimeModelServed {
                    turn_id: request.turn_id,
                    model: model.clone(),
                });
            }
        };
        let mut active_items = HashMap::<String, Value>::new();
        let mut tool_tasks = JoinSet::new();
        let mut step_failure = None;
        let mut pending_reasoning = String::new();
        let flush_reasoning = |pending: &mut String| {
            if !pending.is_empty() {
                let _ = request
                    .event_tx
                    .send(AgentEvent::ProviderReasoningCaptured {
                        turn_id: request.turn_id,
                        round,
                        content: std::mem::take(pending),
                        details: None,
                    });
            }
        };

        loop {
            tokio::select! {
                // Drain buffered requests and notifications before reporting
                // transport closure: the server may deliver a turn's terminal
                // notification and close in the same instant, and that outcome
                // must win over the close.
                biased;
                () = request.cancellation.cancelled() => {
                    // The ending is written before the app server is asked to
                    // interrupt: a shutdown does not wait on its answer. A
                    // call still running stops first, so its record is
                    // settled by the ending and not after it.
                    tool_tasks.abort_all();
                    while tool_tasks.join_next().await.is_some() {}
                    flush_reasoning(&mut pending_reasoning);
                    let shown = if holds_round_text { "" } else { response_text.as_str() };
                    settle_cancelled_turn(&state, &request, shown).await?;
                    if let Some(turn_id) = codex_turn_id.as_deref() {
                        let _ = client.request("turn/interrupt", json!({"threadId":codex_thread_id,"turnId":turn_id})).await;
                    }
                    settle_provider_round(
                        &request,
                        round,
                        swage_agent::ProviderRoundOutcome::Interrupted,
                    );
                    return Err(AgentError::Cancelled);
                }
                reason = request.wait_for_required_step_failure() => {
                    if let Some(turn_id) = codex_turn_id.as_deref() {
                        let _ = client.request("turn/interrupt", json!({"threadId":codex_thread_id,"turnId":turn_id})).await;
                    }
                    flush_reasoning(&mut pending_reasoning);
                    settle_provider_round(&request, round, swage_agent::ProviderRoundOutcome::Interrupted);
                    step_failure = Some(AgentError::RequiredStepFailed(reason));
                    break;
                }
                incoming = server_requests.recv() => {
                    let incoming = match incoming {
                        Ok(incoming) => incoming,
                        Err(_) => {
                            let error = AgentError::ProviderFailed(swage_core::ProviderError::InvalidResponse(
                                "Codex App Server transport closed mid-turn".to_string(),
                            ));
                            flush_reasoning(&mut pending_reasoning);
                            settle_provider_round(
                                &request,
                                round,
                                swage_agent::ProviderRoundOutcome::Failed { message: error.to_string() },
                            );
                            return Err(error);
                        }
                    };
                    if incoming.method == "item/tool/call" {
                        record_output_model(&incoming.params, &serving_model);
                        tool_count += 1;
                        attempt_tool_count += 1;
                        let tool_state = state.clone();
                        let tool_client = client.clone();
                        let tool_request = request.clone();
                        let position = tool_count;
                        let provider_round = i32::try_from(round).unwrap_or(i32::MAX);
                        tool_tasks.spawn(async move {
                            handle_tool_call(
                                &tool_state,
                                &tool_client,
                                &tool_request,
                                incoming,
                                position,
                                provider_round,
                            )
                            .await;
                        });
                    } else {
                        handle_approval(&state, &client, &request, incoming, &active_items).await;
                    }
                }
                incoming = notifications.recv() => {
                    let incoming = match incoming {
                        Ok(incoming) => incoming,
                        Err(_) => {
                            let error = AgentError::ProviderFailed(swage_core::ProviderError::InvalidResponse(
                                "Codex App Server transport closed mid-turn".to_string(),
                            ));
                            flush_reasoning(&mut pending_reasoning);
                            settle_provider_round(
                                &request,
                                round,
                                swage_agent::ProviderRoundOutcome::Failed { message: error.to_string() },
                            );
                            return Err(error);
                        }
                    };
                    match incoming.method.as_str() {
                        "model/rerouted" => {
                            if belongs_to_turn(&incoming.params)
                                && let Some(model) = &mut serving_model
                                && let Some(target) = incoming.params["toModel"].as_str()
                            {
                                model.model_id = target.to_owned();
                            }
                        }
                        "item/started" | "item/updated" => {
                            let item = incoming.params.get("item").cloned().unwrap_or_else(|| incoming.params.clone());
                            if let Some(id) = item.get("id").and_then(Value::as_str) {
                                active_items.insert(id.to_string(), item);
                            }
                        }
                        "item/agentMessage/delta" => {
                            if let Some(delta) = incoming.params.get("delta").and_then(Value::as_str) {
                                record_output_model(&incoming.params, &serving_model);
                                response_text.push_str(delta);
                                if !holds_round_text {
                                    let _ = request.event_tx.send(AgentEvent::Token { content: delta.to_string() });
                                }
                            }
                        }
                        "item/reasoning/summaryTextDelta" | "item/reasoning/textDelta" => {
                            if let Some(delta) = incoming.params.get("delta").and_then(Value::as_str) {
                                record_output_model(&incoming.params, &serving_model);
                                pending_reasoning.push_str(delta);
                            }
                        }
                        "item/completed" => {
                            let item = incoming.params.get("item").cloned().unwrap_or_else(|| incoming.params.clone());
                            if item.get("type").and_then(Value::as_str) == Some("agentMessage")
                                && response_text.is_empty()
                                && let Some(text) = item.get("text").and_then(Value::as_str)
                            {
                                record_output_model(&incoming.params, &serving_model);
                                response_text = text.to_string();
                                if !holds_round_text {
                                    let _ = request.event_tx.send(AgentEvent::Token { content: text.to_string() });
                                }
                            }
                            let _ = record_audit(&state.storage, request.session_id, request.turn_id, "codex_item", item.get("type").and_then(Value::as_str).unwrap_or("item"), json!({
                                "codex_thread_id":codex_thread_id,
                                "codex_turn_id":codex_turn_id,
                                "item":item,
                            })).await;
                        }
                        "thread/tokenUsage/updated" => {
                            let last = incoming.params.pointer("/tokenUsage/last").or_else(|| incoming.params.get("last"));
                            record_cache_use(&state, &request, last, serving_model.as_ref()).await;
                            attempt_cache_recorded = true;
                            attempt_usage = last.and_then(|last| {
                                let input = last
                                    .get("inputTokens")
                                    .and_then(Value::as_u64)
                                    .and_then(|value| u32::try_from(value).ok())?;
                                let output = last
                                    .get("outputTokens")
                                    .and_then(Value::as_u64)
                                    .and_then(|value| u32::try_from(value).ok())?;
                                Some((input, output))
                            }).or(attempt_usage);
                        }
                        "turn/completed" => {
                            flush_reasoning(&mut pending_reasoning);
                            let status = incoming.params.pointer("/turn/status").and_then(Value::as_str).unwrap_or("failed");
                            if status != "completed" {
                                let message = incoming.params.pointer("/turn/error/message").and_then(Value::as_str).unwrap_or("Codex turn failed");
                                let error = AgentError::ProviderFailed(swage_core::ProviderError::InvalidResponse(message.to_string()));
                                settle_provider_round(
                                    &request,
                                    round,
                                    swage_agent::ProviderRoundOutcome::Failed { message: error.to_string() },
                                );
                                return Err(error);
                            }
                            record_output_model(&incoming.params, &serving_model);
                            // A turn that answered made a model call, whose
                            // usage Codex did not report.
                            if !attempt_cache_recorded {
                                record_cache_use(&state, &request, None, serving_model.as_ref()).await;
                            }
                            settle_provider_round(
                                &request,
                                round,
                                swage_agent::ProviderRoundOutcome::Responded { tool_calls: attempt_tool_count },
                            );
                            break;
                        }
                        _ => tracing::debug!(method = %incoming.method, "ignoring unsupported Codex notification"),
                    }
                }
                () = client.closed() => {
                    flush_reasoning(&mut pending_reasoning);
                    let error = AgentError::ProviderFailed(swage_core::ProviderError::InvalidResponse(
                        "Codex App Server transport closed mid-turn".to_string(),
                    ));
                    settle_provider_round(
                        &request,
                        round,
                        swage_agent::ProviderRoundOutcome::Failed { message: error.to_string() },
                    );
                    return Err(error);
                }
            }
        }

        while let Some(result) = tool_tasks.join_next().await {
            if let Err(error) = result {
                tracing::warn!(%error, "Codex dynamic-tool dispatch task panicked");
            }
        }

        if let Some(error) = step_failure {
            // The reply shown so far is kept in the failed ending's write.
            let reply = (!holds_round_text && !response_text.trim().is_empty())
                .then(|| assistant_reply(&request, &response_text));
            let (explanation, _) = failure_account(&request.failure_wording, &error, None);
            state
                .storage
                .end_turn(
                    request.thread_id,
                    request.turn_id,
                    reply,
                    Vec::new(),
                    TurnEnding::Failed(explanation),
                )
                .await?;
            return Err(error);
        }
        request.required_step_error()?;
        if let Some(steps) = request
            .model_call_steps
            .as_ref()
            .filter(|steps| steps.serves_after())
        {
            // The round's calls ran inside it, so the reply reaches the steps
            // closed; Codex's own thread keeps the model's words.
            let reply = ModelReply {
                text: std::mem::take(&mut response_text),
                tool_calls: Vec::new(),
                finish_reason: FinishReason::Stop,
            };
            tokio::select! {
                biased;
                () = request.cancellation.cancelled() => {
                    // The round's text went to the steps unshown.
                    settle_cancelled_turn(&state, &request, "").await?;
                    return Err(AgentError::Cancelled);
                }
                reply = steps.after(round, reply, ReplyCalls::Closed) => {
                    response_text = reply.text;
                }
            }
            request.required_step_error()?;
            if !response_text.is_empty() {
                let _ = request.event_tx.send(AgentEvent::Token {
                    content: response_text.clone(),
                });
            }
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
        if let Some(value) = extract_json_values(&response_text)
            .into_iter()
            .rfind(|value| validator.validate(value).is_ok())
        {
            structured_output = Some(value);
            break;
        }
        if attempt == request.agent_config.max_output_retries {
            let secrets = state.storage.registered_secret_values().current();
            response_text = mask_reply_secrets(&response_text, &secrets);
            let errors = vec![SchemaValidationError {
                path: String::new(),
                message: "Codex output did not match the required JSON schema".into(),
            }];
            state
                .storage
                .update_response(request.turn_id, &response_text)
                .await?;
            if usage_complete {
                state
                    .storage
                    .update_tokens(
                        request.turn_id,
                        i64::from(input_tokens),
                        i64::from(output_tokens),
                    )
                    .await?;
            }
            state
                .storage
                .append_message(AppendMessage {
                    client_id: None,
                    thread_id: request.thread_id,
                    attachments: Vec::new(),
                    turn_id: Some(request.turn_id),
                    role: Role::Assistant,
                    origin: swage_storage::MessageOrigin::Assistant,
                    delivered: false,
                    content: response_text.clone(),
                    agent_id: request.agent_id.clone(),
                })
                .await?;
            let attempts = attempt + 1;
            *schema_failure = Some(AgentEvent::OutputSchemaFailed {
                turn_id: request.turn_id,
                attempts,
                errors,
            });
            return Err(AgentError::OutputSchemaFailed {
                attempts,
                final_reply: response_text,
            });
        }
        let _ = request.event_tx.send(AgentEvent::OutputSchemaRetry {
            turn_id: request.turn_id,
            attempt: attempt + 1,
            max_retries: request.agent_config.max_output_retries,
            errors: vec![SchemaValidationError {
                path: String::new(),
                message: "Codex output did not match the required JSON schema".into(),
            }],
        });
    }
    record_reply(&state, &request, &response_text).await?;
    if usage_complete {
        state
            .storage
            .update_tokens(
                request.turn_id,
                i64::from(input_tokens),
                i64::from(output_tokens),
            )
            .await?;
    }
    // The structured result is kept before the turn reads as completed.
    if let Some(structured) = structured_output.as_ref() {
        state
            .storage
            .update_structured_output(request.turn_id, structured)
            .await?;
    }
    state
        .storage
        .update_turn_state(request.turn_id, TurnState::Completed)
        .await?;
    state
        .storage
        .update_state(request.thread_id, ThreadState::Idle)
        .await?;
    let _ = request.event_tx.send(AgentEvent::TurnCompleted {
        incomplete_reason: None,
        incomplete_account: None,
        turn_id: request.turn_id,
        input_tokens: usage_complete.then_some(input_tokens),
        output_tokens: usage_complete.then_some(output_tokens),
        tool_calls_count: tool_count,
        structured_output: structured_output.clone(),
    });
    Ok(OutboundMessage {
        incomplete_reason: None,
        response: response_text,
        turn_id: request.turn_id,
        input_tokens,
        output_tokens,
        tool_calls_count: tool_count,
        structured_output,
    })
}

async fn record_reply(
    state: &AppState,
    request: &CodexTurnRequest,
    text: &str,
) -> Result<(), AgentError> {
    state.storage.update_response(request.turn_id, text).await?;
    state
        .storage
        .append_message(assistant_reply(request, text))
        .await?;
    Ok(())
}

fn assistant_reply(request: &CodexTurnRequest, text: &str) -> AppendMessage {
    AppendMessage {
        client_id: None,
        thread_id: request.thread_id,
        attachments: Vec::new(),
        turn_id: Some(request.turn_id),
        role: Role::Assistant,
        origin: swage_storage::MessageOrigin::Assistant,
        delivered: false,
        content: text.into(),
        agent_id: request.agent_id.clone(),
    }
}

fn dynamic_tools(
    dispatcher: &ToolDispatcher,
    permissions: &PermissionConfig,
) -> Vec<DynamicToolSpec> {
    dispatcher
        .tool_definitions()
        .into_iter()
        .filter(|definition| {
            definition
                .get("name")
                .and_then(Value::as_str)
                .is_some_and(|name| {
                    matches!(
                        check_permission(permissions, name),
                        Ok(PermissionCheckResult::Allowed)
                    )
                })
        })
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

/// Codex writes only where the session's preset allows changes and a
/// write-capable tool is granted without asking, within the workspace.
fn sandbox_mode(permissions: &PermissionConfig, preset: PermissionPreset) -> &'static str {
    let writes = permits(permissions, "shell")
        || permits(permissions, "file_write")
        || permits(permissions, "file_edit");
    match preset {
        PermissionPreset::ReadOnly => "read-only",
        _ if !writes => "read-only",
        PermissionPreset::Workspace | PermissionPreset::Unrestricted => "workspace-write",
    }
}

fn sandbox_policy(
    permissions: &PermissionConfig,
    preset: PermissionPreset,
    roots: &[std::path::PathBuf],
) -> Value {
    match sandbox_mode(permissions, preset) {
        "workspace-write" => {
            json!({"type":"workspaceWrite","writableRoots":roots,"networkAccess":false,"excludeSlashTmp":true,"excludeTmpdirEnvVar":true})
        }
        _ => json!({"type":"readOnly","networkAccess":false}),
    }
}

fn permits(permissions: &PermissionConfig, tool: &str) -> bool {
    matches!(
        check_permission(permissions, tool),
        Ok(PermissionCheckResult::Allowed)
    )
}

async fn handle_tool_call(
    state: &AppState,
    client: &AppServerClient,
    request: &CodexTurnRequest,
    incoming: swage_codex::ServerRequest,
    position: u32,
    provider_round: i32,
) {
    let tool = incoming
        .params
        .get("tool")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let call_id = incoming
        .params
        .get("callId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let arguments = incoming
        .params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let display_summary = request.dispatcher.display_summary(&tool, &arguments);
    let _ = request.event_tx.send(AgentEvent::ToolStart {
        call_id: call_id.clone(),
        tool_name: tool.clone(),
        arguments: arguments.clone(),
        display_summary: display_summary.clone(),
    });
    // The call's record opens before it runs, so a stop that cuts it off
    // still finds it, and what it keeps names this record, not the
    // model's call id alone. A call whose record cannot open does not run.
    let record = match state
        .storage
        .create_tool_call(NewToolCall {
            execution: None,
            turn_id: request.turn_id,
            agent_id: request.agent_id.clone(),
            call_id: call_id.clone(),
            tool: tool.clone(),
            arguments: arguments.to_string(),
            result: None,
            model_result: None,
            status: None,
            duration_ms: None,
            truncated: false,
            total_bytes: None,
            provider_round,
            position: i32::try_from(position.saturating_sub(1)).unwrap_or(i32::MAX),
            parent_call_id: None,
            display_summary,
        })
        .await
    {
        Ok(record) => record,
        Err(error) => {
            let reason = format!("tool '{tool}' record could not be opened: {error}");
            let _ = request.event_tx.send(AgentEvent::RecordIntegrityLost {
                turn_id: request.turn_id,
                reason: reason.clone(),
            });
            let execution = swage_protocol::client::conversation::ToolExecution::refused();
            let _ = request.event_tx.send(AgentEvent::ToolEnd {
                admitted_as: None,
                execution: Some(execution),
                call_id,
                tool_name: tool,
                result: Value::String(reason.clone()),
                status: "error".to_string(),
                duration_ms: Some(0),
            });
            if request.required_step_error().is_ok() {
                let response = ToolCallResponse {
                    success: false,
                    content_items: vec![ContentItem::text(reason)],
                };
                let _ = client
                    .respond(
                        incoming.id,
                        serde_json::to_value(response).unwrap_or(Value::Null),
                    )
                    .await;
            }
            return;
        }
    };
    let started = Instant::now();
    let mut context = swage_agent::context::AgentToolContext::new(
        request.agent_id.clone(),
        request.session_id.to_string(),
        request.agent_config.working_directory.clone(),
    )
    .with_call_id(call_id.clone())
    .with_turn_id(request.turn_id)
    .with_thread_id(request.thread_id);
    context.allowed_paths = request.agent_config.allowed_paths.clone();
    context.tool_call_record_id = Some(record.id);
    let result = request
        .dispatcher
        .dispatch(&tool, arguments.clone(), &context, &request.agent_id)
        .await;
    let duration_ms = i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX);
    let (response, result_json, status, execution) = match result {
        Ok(output) => {
            let text = serde_json::to_string(&output.result).unwrap_or_else(|_| "null".to_string());
            (
                ToolCallResponse {
                    success: output.execution.outcome
                        == swage_protocol::client::conversation::ToolOutcome::Succeeded,
                    content_items: vec![ContentItem::text(text)],
                },
                output.result,
                if output.execution.outcome
                    == swage_protocol::client::conversation::ToolOutcome::Succeeded
                {
                    "success"
                } else {
                    "error"
                },
                output.execution,
            )
        }
        Err(error) => {
            let text = error.to_string();
            (
                ToolCallResponse {
                    success: false,
                    content_items: vec![ContentItem::text(text.clone())],
                },
                Value::String(text),
                "error",
                error.execution(),
            )
        }
    };
    if let Err(error) = state
        .storage
        .update_tool_call_result(
            record.id,
            &result_json.to_string(),
            &result_json.to_string(),
            status,
            duration_ms,
            false,
            None,
            Some(execution),
            None,
        )
        .await
    {
        let _ = request.event_tx.send(AgentEvent::RecordIntegrityLost {
            turn_id: request.turn_id,
            reason: format!("tool '{tool}' record could not be settled: {error}"),
        });
    }
    let _ = request.event_tx.send(AgentEvent::ToolEnd {
        admitted_as: None,
        execution: Some(execution),
        call_id,
        tool_name: tool,
        result: result_json,
        status: status.to_string(),
        duration_ms: u64::try_from(duration_ms).ok(),
    });
    // The runtime interrupts the turn when a required step fails. Giving it
    // the fallback tool result here could start another provider round.
    if request.required_step_error().is_ok() {
        let _ = client
            .respond(
                incoming.id,
                serde_json::to_value(response).unwrap_or(Value::Null),
            )
            .await;
    }
}

async fn handle_approval(
    state: &AppState,
    client: &AppServerClient,
    request: &CodexTurnRequest,
    incoming: swage_codex::ServerRequest,
    active_items: &HashMap<String, Value>,
) {
    let read_only = !request.agent_config.permission_preset.allows_changes();
    let (decision, reason, response) = match incoming.method.as_str() {
        // A read-only session changes nothing, whatever it is granted.
        "item/commandExecution/requestApproval" | "item/fileChange/requestApproval"
            if read_only =>
        {
            (
                "decline",
                "the session is read-only",
                json!({"decision":"decline"}),
            )
        }
        "item/commandExecution/requestApproval" => {
            let cwd_allowed = incoming
                .params
                .get("cwd")
                .and_then(Value::as_str)
                .is_none_or(|cwd| {
                    path_allowed(Path::new(cwd), &request.agent_config.allowed_paths)
                });
            let network = incoming
                .params
                .get("networkApprovalContext")
                .is_some_and(|value| !value.is_null());
            if permits(&request.permissions, "shell") && cwd_allowed && !network {
                (
                    "accept",
                    "shell allowed inside workspace",
                    json!({"decision":"accept"}),
                )
            } else {
                (
                    "decline",
                    "outside the shell, path, or network grant envelope",
                    json!({"decision":"decline"}),
                )
            }
        }
        "item/fileChange/requestApproval" => {
            let item = incoming
                .params
                .get("itemId")
                .and_then(Value::as_str)
                .and_then(|id| active_items.get(id));
            let paths = item
                .and_then(|item| item.get("changes"))
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|change| {
                    change
                        .get("path")
                        .or_else(|| change.get("filePath"))
                        .and_then(Value::as_str)
                })
                .collect::<Vec<_>>();
            let paths_allowed = !paths.is_empty()
                && paths
                    .iter()
                    .all(|path| path_allowed(Path::new(path), &request.agent_config.allowed_paths));
            if (permits(&request.permissions, "file_write")
                || permits(&request.permissions, "file_edit"))
                && paths_allowed
            {
                (
                    "accept",
                    "file mutation allowed inside writable roots",
                    json!({"decision":"accept"}),
                )
            } else {
                (
                    "decline",
                    "outside the file mutation grant envelope",
                    json!({"decision":"decline"}),
                )
            }
        }
        "item/permissions/requestApproval" => (
            "decline",
            "sandbox widening is never granted mid-turn",
            json!({"permissions":{"fileSystem":null,"network":null},"scope":"turn"}),
        ),
        _ => {
            let _ = record_audit(
                &state.storage,
                request.session_id,
                request.turn_id,
                "codex_approval",
                "unknown request kind denied",
                json!({
                    "request_kind":incoming.method,
                    "request":incoming.params,
                    "decision":"json_rpc_error",
                    "reason":"unknown request kind",
                }),
            )
            .await;
            let _ = client
                .respond_error(
                    incoming.id,
                    -32601,
                    "request kind is outside the granted envelope",
                )
                .await;
            return;
        }
    };
    let audit_result = record_audit(
        &state.storage,
        request.session_id,
        request.turn_id,
        "codex_approval",
        reason,
        json!({
            "request_kind":incoming.method,
            "request":incoming.params,
            "decision":decision,
            "reason":reason,
        }),
    )
    .await;
    // Approval without a durable audit record would make the harness path
    // less strict than native dispatch. Storage failure therefore narrows any
    // computed outcome to a denial; an already-denied request stays denied.
    let response = if audit_result.is_ok() {
        response
    } else {
        json!({"decision":"decline"})
    };
    let _ = client.respond(incoming.id, response).await;
}

fn path_allowed(path: &Path, roots: &[std::path::PathBuf]) -> bool {
    roots
        .iter()
        .any(|root| crate::tool::workspace::validate_path(root, path).is_ok())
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

fn provider_error(error: swage_codex::ClientError) -> AgentError {
    AgentError::ProviderFailed(swage_core::ProviderError::InvalidResponse(
        error.to_string(),
    ))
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
        session_id: Some(request.session_id),
        turn_id: Some(request.turn_id),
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
    use super::*;
    use swage_core::Effort;
    use swage_storage::store::ToolCallStore;
    use swage_storage::{NewTurn, SessionStore, ThreadStore, TurnStore};
    use swage_tool::permission::RequireApprovalEntry;
    use swage_tool::tool::Tool;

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

    async fn run_scripted_turn(
        scenario: Value,
        dispatcher: ToolDispatcher,
        permissions: PermissionConfig,
    ) -> (
        Result<OutboundMessage, AgentError>,
        Vec<Value>,
        Arc<crate::test_support::MockStorage>,
        Vec<AgentEvent>,
    ) {
        run_scripted_turn_with_effort(scenario, dispatcher, permissions, None).await
    }

    async fn run_scripted_turn_with_effort(
        scenario: Value,
        dispatcher: ToolDispatcher,
        permissions: PermissionConfig,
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
            permissions,
            effort,
            false,
            AgentConfig::new("gateway").with_workspace("/work", vec!["/work".into()]),
            CancellationToken::new(),
            None,
            None,
        )
        .await
    }

    async fn run_scripted_turn_with_audit_failure(
        scenario: Value,
        dispatcher: ToolDispatcher,
        permissions: PermissionConfig,
        fail_audit_writes: bool,
    ) -> (
        Result<OutboundMessage, AgentError>,
        Vec<Value>,
        Arc<crate::test_support::MockStorage>,
        Vec<AgentEvent>,
    ) {
        run_scripted_turn_with_config(
            scenario,
            dispatcher,
            permissions,
            fail_audit_writes,
            AgentConfig::new("gateway").with_workspace("/work", vec!["/work".into()]),
        )
        .await
    }

    async fn run_scripted_turn_with_config(
        scenario: Value,
        dispatcher: ToolDispatcher,
        permissions: PermissionConfig,
        fail_audit_writes: bool,
        agent_config: AgentConfig,
    ) -> (
        Result<OutboundMessage, AgentError>,
        Vec<Value>,
        Arc<crate::test_support::MockStorage>,
        Vec<AgentEvent>,
    ) {
        run_scripted_turn_inner(
            scenario,
            dispatcher,
            permissions,
            None,
            fail_audit_writes,
            agent_config,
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
            permissions(&[], &[]),
            false,
            AgentConfig::new("gateway")
                .with_workspace("/work", vec!["/work".into()])
                .with_output_schema(schema, 0),
        )
        .await
        .0
    }

    async fn run_scripted_turn_inner(
        scenario: Value,
        dispatcher: ToolDispatcher,
        permissions: PermissionConfig,
        effort: Option<ResolvedEffort>,
        fail_audit_writes: bool,
        agent_config: AgentConfig,
        cancellation: CancellationToken,
        model_call_steps: Option<Arc<dyn ModelCallSteps>>,
        step_failures: Option<Arc<crate::turn_graph::steps::StepFailurePolicy>>,
    ) -> (
        Result<OutboundMessage, AgentError>,
        Vec<Value>,
        Arc<crate::test_support::MockStorage>,
        Vec<AgentEvent>,
    ) {
        let storage = Arc::new(crate::test_support::MockStorage::new());
        let (mut state, session_id) =
            crate::test_support::make_state_with_storage(Vec::new(), Arc::clone(&storage)).await;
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
        if fail_audit_writes {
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
        let mut server = tokio::spawn(async move {
            swage_codex::fake::run_scenario(
                &scenario,
                tokio::io::BufReader::new(server_read),
                server_write,
            )
            .await
        });
        let (event_tx, mut events) = mpsc::unbounded_channel();
        let request = CodexTurnRequest {
            session_id,
            thread_id: thread.id,
            turn_id: turn.id,
            agent_id: "gateway".to_string(),
            model: "fake-codex".to_string(),
            provider_id: Some("test-codex".into()),
            effort,
            user_message: "scripted turn".to_string(),
            assembled_context: Vec::new(),
            agent_config,
            permissions,
            dispatcher: Arc::new(dispatcher),
            event_tx,
            cancellation,
            model_call_steps,
            step_failures,
            failure_wording: crate::turn::TurnFailureWording::new("fake-codex", None),
        };
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            Box::pin(run_turn(state, request)),
        )
        .await
        .expect("scripted turn timed out");
        let frames =
            match tokio::time::timeout(std::time::Duration::from_millis(100), &mut server).await {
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
        let events = std::iter::from_fn(|| events.try_recv().ok()).collect();
        (result, frames, storage, events)
    }

    async fn run_cancelled_scripted_turn(
        scenario: Value,
    ) -> (Result<OutboundMessage, AgentError>, Vec<AgentEvent>) {
        let cancellation = CancellationToken::new();
        cancellation.cancel();
        let (result, _, storage, events) = run_scripted_turn_inner(
            scenario,
            ToolDispatcher::allow_all(Vec::<Arc<dyn Tool>>::new()),
            permissions(&[], &[]),
            None,
            false,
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
            permissions(&[], &[]),
            None,
            false,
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
            permissions(&[], &[]),
            None,
            false,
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
            permissions(&[], &[]),
            None,
            false,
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
                permissions(&[], &[]),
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
                permissions(&[], &[]),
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

        let (result, _, _, _) =
            run_scripted_turn(scenario, dispatcher, permissions(&[], &[])).await;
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

            let (result, _, storage, _) =
                run_scripted_turn(scenario, dispatcher, permissions(&[], &[])).await;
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

        let (result, _, storage, _) =
            run_scripted_turn(scenario, dispatcher, permissions(&[], &[])).await;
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
            permissions(&[], &[]),
            None,
            false,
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

        let (result, _, storage, events) = run_scripted_turn_with_config(
            scenario,
            dispatcher,
            permissions(&[], &[]),
            false,
            config,
        )
        .await;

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
        assert_eq!(turn.assistant_response.as_deref(), Some("not json"));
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
            permissions(&[], &[]),
            false,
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

        let (result, _, _, _) =
            run_scripted_turn(scenario, dispatcher, permissions(&[], &[])).await;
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

        let (result, _, storage, events) =
            run_scripted_turn(scenario, dispatcher, permissions(&[], &[])).await;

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

        let (result, _, storage, _) =
            run_scripted_turn(scenario, dispatcher, permissions(&["file_read"], &[])).await;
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
            permissions(&["file_read"], &[]),
            None,
            false,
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

        let (result, _, _, _) =
            run_scripted_turn(scenario, dispatcher, permissions(&["file_read"], &[])).await;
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
            permissions(&["file_read"], &[]),
            None,
            false,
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

        let (result, _, storage, _) = run_scripted_turn_with_config(
            scenario,
            dispatcher,
            permissions(&["file_read"], &[]),
            false,
            config,
        )
        .await;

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
        let dispatcher = ToolDispatcher::allow_all(Vec::<Arc<dyn Tool>>::new());

        let (result, _, _, _) = run_scripted_turn(
            scenario,
            dispatcher,
            permissions(&["shell", "file_edit"], &[]),
        )
        .await;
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
        let mut agent_config =
            AgentConfig::new("gateway").with_workspace("/work", vec!["/work".into()]);
        agent_config.permission_preset = PermissionPreset::ReadOnly;

        let (result, _, _, _) = run_scripted_turn_with_config(
            scenario,
            ToolDispatcher::allow_all(Vec::<Arc<dyn Tool>>::new()),
            permissions(&["shell", "file_edit"], &[]),
            false,
            agent_config,
        )
        .await;
        assert_eq!(
            result.expect("read-only scenario succeeds").response,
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
        let dispatcher = ToolDispatcher::allow_all(Vec::<Arc<dyn Tool>>::new());

        // Boxed: the turn's future carries the dispatcher build, which has
        // grown past the stack budget clippy holds async blocks to.
        let (result, _, _, _) = Box::pin(run_scripted_turn_with_audit_failure(
            scenario,
            dispatcher,
            permissions(&["shell"], &[]),
            true,
        ))
        .await;
        assert_eq!(
            result
                .expect("audit failure must deny without breaking the turn")
                .response,
            "done"
        );
    }

    #[test]
    fn sandbox_defaults_to_read_only_without_mutation_grants() {
        let policy = sandbox_policy(
            &permissions(&["file_read"], &[]),
            PermissionPreset::Workspace,
            &["/work".into()],
        );
        assert_eq!(policy["type"], "readOnly");
        assert_eq!(policy["networkAccess"], false);
    }

    #[test]
    fn workspace_write_never_opens_network_or_tmp() {
        let policy = sandbox_policy(
            &permissions(&["file_write"], &[]),
            PermissionPreset::Workspace,
            &["/work".into()],
        );
        assert_eq!(policy["type"], "workspaceWrite");
        assert_eq!(policy["writableRoots"], json!(["/work"]));
        assert_eq!(policy["networkAccess"], false);
        assert_eq!(policy["excludeSlashTmp"], true);
        assert_eq!(policy["excludeTmpdirEnvVar"], true);
    }

    #[test]
    fn approval_gated_mutation_does_not_widen_sandbox() {
        let policy = sandbox_policy(
            &permissions(&["file_read"], &["file_write"]),
            PermissionPreset::Workspace,
            &["/work".into()],
        );
        assert_eq!(policy["type"], "readOnly");
    }

    #[test]
    fn a_read_only_session_keeps_codex_read_only_whatever_it_is_granted() {
        let policy = sandbox_policy(
            &permissions(&["file_write", "shell"], &[]),
            PermissionPreset::ReadOnly,
            &["/work".into()],
        );
        assert_eq!(policy["type"], "readOnly");
    }

    #[test]
    fn an_unrestricted_session_keeps_codex_writes_inside_the_workspace() {
        let policy = sandbox_policy(
            &permissions(&["shell"], &[]),
            PermissionPreset::Unrestricted,
            &["/work".into()],
        );
        assert_eq!(policy["type"], "workspaceWrite");
        assert_eq!(
            sandbox_mode(
                &permissions(&["shell"], &[]),
                PermissionPreset::Unrestricted
            ),
            "workspace-write"
        );
        let policy = sandbox_policy(
            &permissions(&["file_read"], &[]),
            PermissionPreset::Unrestricted,
            &["/work".into()],
        );
        assert_eq!(policy["type"], "readOnly", "no write grant, no writing");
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

    #[test]
    fn dynamic_tools_exclude_approval_gated_capabilities() {
        let dispatcher = ToolDispatcher::allow_all([
            Arc::new(NamedTool::new("file_read")) as Arc<dyn Tool>,
            Arc::new(NamedTool::new("authenticated_post")) as Arc<dyn Tool>,
        ]);
        let permissions = permissions(&["file_read"], &["authenticated_post"]);
        let names = dynamic_tools(&dispatcher, &permissions)
            .into_iter()
            .map(|tool| tool.name)
            .collect::<Vec<_>>();
        assert_eq!(names, ["file_read"]);
    }
}
