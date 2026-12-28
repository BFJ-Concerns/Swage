//! Starting the runtime a turn executes on, and the effort it runs at.
//!
//! Placed here because it has one responsibility a reader can hold without
//! the coordinator: turning what the coordinator resolved into a running
//! agent — the Codex app-server for a Codex-protocol model, another maker's
//! installed program for a model it serves, the native agent otherwise — at
//! the effort the turn asks for, clamped to what the effective model
//! accepts, with the resolution written into the turn's audit snapshot and
//! the agent-call attempt recorded before any runtime may execute. Every
//! runtime emits into the one projection loop
//! (turn/projection.rs); what happens after the runtime finishes stays the
//! coordinator's.

use swage_storage::TurnState;
use tokio::task::JoinHandle;

use super::{
    AgentBuilder, AgentConfig, AgentError, AgentEvent, AppState, Arc, CancellationToken,
    ChatMessage, GatewayDelegationHandler, GatewayError, SandboxGuard, ServerEvent, ToolDispatcher,
    TurnRequest, Uuid, WorkflowAttemptResolution, build_approval_registrar, mpsc,
    record_agent_call_attempt_before_execution, record_effort_snapshot, record_failed_state,
    record_output_limit_snapshot, resolve_model_catalogue_entry, shutdown_sandbox_guard,
};
use crate::installed_program::program::Program;
use swage_agent::OutboundMessage;

/// Catalogue declaration (the entry's own, else its provider listing's),
/// then the documented capability of its serving protocol. A runtime
/// provider can answer for an unconfigured entry.
pub(crate) fn effort_capability_for_model(
    config: &swage_config::ResolvedConfig,
    catalogue_entry: &str,
    provider: Option<&dyn swage_provider::LlmProvider>,
) -> swage_core::EffortCapability {
    let entry = config.models.entries.get(catalogue_entry);
    let model = entry.map_or(catalogue_entry, |entry| &entry.model_id);
    match entry.and_then(|entry| {
        config
            .providers
            .entries
            .get(&entry.provider_id)
            .map(|endpoint| (endpoint, entry))
    }) {
        Some((endpoint, entry)) => entry.served_effort(&endpoint.protocol),
        None => {
            let documented = provider.and_then(|provider| provider.effort_capability(model));
            entry
                .and_then(|entry| entry.declared_effort(documented.as_ref()))
                .or(documented)
                .unwrap_or(swage_core::EffortCapability::None)
        }
    }
}

/// The effort a turn on `config`'s selected model would be served at when it
/// asks for `requested`.
pub(crate) fn served_effort(
    config: &swage_config::ResolvedConfig,
    requested: swage_core::Effort,
) -> swage_core::ResolvedEffort {
    resolve_turn_effort(config, &config.models.default, None, requested)
}

/// Resolve `requested` against the effort capability of `catalogue_entry`
/// (`effort_capability_for_model`), naming the request fields the control
/// goes in where the model names its own. A control that sends nothing
/// names no fields.
pub(crate) fn resolve_turn_effort(
    config: &swage_config::ResolvedConfig,
    catalogue_entry: &str,
    provider: Option<&dyn swage_provider::LlmProvider>,
    requested: swage_core::Effort,
) -> swage_core::ResolvedEffort {
    let resolved = swage_core::resolve_effort(
        requested,
        &effort_capability_for_model(config, catalogue_entry, provider),
    );
    let sends_a_control = !matches!(
        resolved.control,
        swage_core::EffortControl::Omitted | swage_core::EffortControl::Budget { .. }
    );
    let parameters = sends_a_control
        .then(|| {
            let entry = config.models.entries.get(catalogue_entry)?;
            let endpoint = config.providers.entries.get(&entry.provider_id)?;
            entry.effort_parameters(&endpoint.protocol)
        })
        .flatten()
        .map(Box::new);
    swage_core::ResolvedEffort {
        parameters,
        ..resolved
    }
}

/// The output limit a turn's request carries: the caller's own value (a
/// generation preset's `max_tokens`), else the catalogue entry's declaration,
/// else what its provider's listing declares, else the provider adapter's
/// account of the documented limit for the effective model; `None` where no
/// source declares one, and the adapter chooses what to send on the wire.
pub(crate) fn output_limit_for_model(
    caller: Option<u32>,
    config: &swage_config::ResolvedConfig,
    catalogue_entry: &str,
    provider: &dyn swage_provider::LlmProvider,
) -> Option<swage_core::ResolvedOutputLimit> {
    let model = config.models.entries.get(catalogue_entry);
    model_output_limit(
        caller,
        model,
        provider.output_limit(model.map_or(catalogue_entry, |model| &model.model_id)),
    )
}

/// The rule [`output_limit_for_model`] applies, given the provider
/// adapter's answer for the model (`adapter`): the caller's own value,
/// else `model`'s declaration, else its listing's, else the adapter's.
/// Whatever reports the limit a model is served with reads it here.
pub(crate) fn model_output_limit(
    caller: Option<u32>,
    model: Option<&swage_config::ModelEndpointConfig>,
    adapter: Option<u32>,
) -> Option<swage_core::ResolvedOutputLimit> {
    let declared = model
        .and_then(swage_config::ModelEndpointConfig::output_limit_in_force)
        .map(|limit| swage_core::ResolvedOutputLimit {
            tokens: limit.value,
            source: match limit.source {
                swage_config::CapabilitySource::Listing => swage_core::OutputLimitSource::Listing,
                _ => swage_core::OutputLimitSource::Catalogue,
            },
        });
    swage_core::resolve_output_limit(caller, declared, adapter)
}

/// Resolve the output limit a turn's requests carry
/// ([`output_limit_for_model`], from `agent_config`'s own `max_tokens`)
/// and set it as the request's own `max_tokens`, except where it is the
/// adapter's account of the model: the adapter sends that itself to a
/// request that names no limit, and keeps a lower limit the endpoint later
/// states, which a request naming its own would stop it learning.
pub(crate) fn settle_output_limit(
    config: &swage_config::ResolvedConfig,
    provider: &dyn swage_provider::LlmProvider,
    agent_config: &mut swage_agent::AgentConfig,
) -> Option<swage_core::ResolvedOutputLimit> {
    let limit = output_limit_for_model(
        agent_config.max_tokens,
        config,
        &config.models.default,
        provider,
    )?;
    if limit.source != swage_core::OutputLimitSource::Adapter {
        agent_config.max_tokens = Some(limit.tokens);
    }
    Some(limit)
}

/// Where the model a turn under `config` is served by takes no tools, the
/// answer saying so and where it comes from; such a turn, delegated or not,
/// is offered no tools, and its context names none.
pub(crate) fn tools_withheld(
    config: &swage_config::ResolvedConfig,
) -> Option<swage_protocol::plugin::isolate::ModelAnswer> {
    config
        .session_model()
        .map(|model| model.supports_tools)
        .filter(|supports_tools| !supports_tools.answer)
}

/// The tools a turn offers its model: those the agent has, or none where
/// the model takes no tools. A turn on such a model runs without them, and
/// its snapshot records that they were withheld, and why.
fn tools_offered(
    config: &swage_config::ResolvedConfig,
    dispatcher: ToolDispatcher,
    report_json: &mut serde_json::Value,
) -> ToolDispatcher {
    match tools_withheld(config) {
        Some(supports_tools) => {
            super::record_tools_withheld_snapshot(report_json, &supports_tools);
            ToolDispatcher::allow_all(Vec::new())
        }
        None => dispatcher,
    }
}

/// The effort a turn asks for: the caller's override, else the session's
/// recorded effort, else the selected (or default) model's default effort.
pub(crate) fn requested_effort(
    effort_override: Option<swage_core::Effort>,
    session_metadata: Option<&serde_json::Value>,
    selected_model_id: Option<&str>,
    config: &swage_config::ResolvedConfig,
) -> Result<Option<swage_core::Effort>, GatewayError> {
    if let Some(effort) = effort_override {
        return Ok(Some(effort));
    }
    if let Some(effort) = session_metadata.and_then(|metadata| metadata.get("effort")) {
        return serde_json::from_value(effort.clone()).map_err(|error| {
            GatewayError::ConfigError(format!("session effort is invalid: {error}"))
        });
    }
    Ok(
        match selected_model_id.filter(|model_id| !model_id.trim().is_empty()) {
            Some(model_id) => resolve_model_catalogue_entry(&config.models, model_id)
                .and_then(|(_, model)| config.model_default_effort(model)),
            None => config
                .models
                .entries
                .get(&config.models.default)
                .and_then(|model| config.model_default_effort(model)),
        }
        .map(|default| default.value),
    )
}

/// The maker's program the selected model's turns run in, and the provider
/// entry that names it.
fn installed_program(
    config: &swage_config::ResolvedConfig,
) -> Option<(&str, &swage_config::ProviderEndpointConfig, Program)> {
    let model = config.models.default_model()?;
    let provider = config.providers.entries.get(&model.provider_id)?;
    let program = Program::of(&provider.protocol)?;
    Some((&model.provider_id, provider, program))
}

/// The installed program the selected model's turns run in, as a person
/// knows it, with the provider it is configured as: Codex, or another
/// maker's program. `None` where the gateway makes the turn's model calls
/// itself.
fn program_the_turn_runs_in(
    config: &swage_config::ResolvedConfig,
) -> Option<(&'static str, Option<&str>)> {
    if config.default_provider_protocol() == swage_config::Protocol::Codex {
        let provider = config.models.default_model();
        return Some(("Codex", provider.map(|model| model.provider_id.as_str())));
    }
    installed_program(config).map(|(provider_id, _, program)| (program.name(), Some(provider_id)))
}

/// What the coordinator resolved for starting the turn's runtime: borrowed
/// where the coordinator keeps using a value afterwards, owned where the
/// runtime takes it over.
pub(super) struct RuntimeLaunch<'a> {
    pub(super) config: &'a swage_config::ResolvedConfig,
    pub(super) is_codex_turn: bool,
    pub(super) session_id: Uuid,
    pub(super) thread_id: Uuid,
    pub(super) prepared_turn_id: Uuid,
    pub(super) topic_id: Uuid,
    pub(super) model_name: &'a str,
    pub(super) failure_wording: &'a super::projection::TurnFailureWording,
    pub(super) requested_effort: Option<swage_core::Effort>,
    pub(super) agent_call_scope: Option<Uuid>,
    pub(super) sandbox_guard: &'a Option<SandboxGuard>,
    /// What the session's commands may reach on this machine, or none where
    /// a remote device runs them.
    pub(super) reach: Option<Arc<dyn super::GrantedReach>>,
    pub(super) report_json: &'a mut serde_json::Value,
    pub(super) ws_tx: &'a mpsc::UnboundedSender<ServerEvent>,
    pub(super) user_message: String,
    pub(super) assembled_messages: Vec<ChatMessage>,
    /// What writes the summary when the runtime compacts the context, when
    /// the turn's captured graph carries the succession step.
    pub(super) compaction_summariser:
        Option<Arc<dyn swage_agent::compaction::CompactionSummariser>>,
    /// What the runtime restates of the changes told in the conversation
    /// when it compacts the context.
    pub(super) standing_changes: Option<Arc<dyn swage_agent::compaction::StandingChanges>>,
    /// The steps after each model call, when the turn's captured graph
    /// adds any.
    pub(super) model_call_steps: Option<Arc<dyn swage_agent::model_call::ModelCallSteps>>,
    pub(super) step_failures: Option<Arc<crate::turn_graph::steps::StepFailurePolicy>>,
    pub(super) agent_config: AgentConfig,
    pub(super) dispatcher: ToolDispatcher,
    pub(super) compaction_focus: Option<String>,
    pub(super) event_tx: mpsc::UnboundedSender<AgentEvent>,
    pub(super) cancel_token: CancellationToken,
    /// Withdraws the turn's provider calls ahead of `cancel_token`.
    pub(super) provider_withdrawal: CancellationToken,
    pub(super) admission: Arc<crate::session_authority::Admission>,
}

/// Start the runtime the turn executes on — the Codex app-server, another
/// maker's installed program or the native agent — with the call attempt
/// recorded before any may execute. Each emits its `AgentEvent`s on
/// `event_tx`; the handle resolves when the runtime finishes.
pub(super) async fn launch_turn_runtime(
    state: &AppState,
    launch: RuntimeLaunch<'_>,
) -> Result<JoinHandle<Result<OutboundMessage, AgentError>>, GatewayError> {
    let RuntimeLaunch {
        config,
        is_codex_turn,
        session_id,
        thread_id,
        prepared_turn_id,
        topic_id,
        model_name,
        failure_wording,
        requested_effort,
        agent_call_scope,
        sandbox_guard,
        reach,
        report_json,
        ws_tx,
        user_message,
        assembled_messages,
        compaction_summariser,
        standing_changes,
        model_call_steps,
        step_failures,
        agent_config,
        dispatcher,
        compaction_focus,
        event_tx,
        cancel_token,
        provider_withdrawal,
        admission,
    } = launch;
    let dispatcher = tools_offered(config, dispatcher, report_json);
    let provider = crate::startup::selected_model_provider(state, config).await;
    let mut agent_config = agent_config;
    let runs_installed_program = config.default_provider_protocol().runs_installed_program();
    if !runs_installed_program {
        // The output limit is resolved once, here, against the effective
        // model, and its source is written into the turn's audit snapshot.
        // An installed program sets its own.
        if let Some(resolved) = settle_output_limit(config, provider.as_ref(), &mut agent_config) {
            record_output_limit_snapshot(report_json, resolved);
        }
    }
    let mut agent_builder = AgentBuilder::new()
        .config(agent_config)
        .provider(Arc::clone(&provider))
        .storage(state.storage.clone())
        .tool_dispatcher(dispatcher)
        .approval_registrar(build_approval_registrar(state.approval_channels.clone()))
        .request_judge(Arc::new(crate::request_judge::GatewayRequestJudge::new(
            state.clone(),
        )))
        .delegation_handler(Arc::new(
            GatewayDelegationHandler::new(state.clone()).with_stop(admission.authority_stop()),
        ))
        .failure_explanation(Arc::new(failure_wording.clone()))
        .interruption(Arc::clone(&state.turn_interruption))
        .restart_completing_turn(Arc::clone(&state.restart_completing_turn))
        .context_transfer_config(config.runtime.communication.context_transfer.clone());
    if let Some(hook_registry) = state.hook_registry.clone() {
        agent_builder = agent_builder.hook_registry(hook_registry);
    }
    if let Some(summariser) = compaction_summariser {
        agent_builder = agent_builder.compaction_summariser(summariser);
    }
    if let Some(changes) = standing_changes {
        agent_builder = agent_builder.standing_changes(changes);
    }
    if let Some(steps) = model_call_steps.clone() {
        agent_builder = agent_builder.model_call_steps(steps);
    }
    if let Some(policy) = &step_failures {
        agent_builder = agent_builder.required_step_failure(policy.stop_reason());
    }
    let agent = match agent_builder.build() {
        Ok(agent) => agent,
        Err(error) => {
            tracing::error!(%error, "failed to build agent for turn");
            let message = error.to_string();

            shutdown_sandbox_guard(
                sandbox_guard,
                "failed to shut down turn sandbox after agent construction error",
            )
            .await;
            if record_failed_state(state, session_id, prepared_turn_id, &message).await?
                == TurnState::Failed
            {
                let _ = ws_tx.send(ServerEvent::Error {
                    code: "agent_construction_error".into(),
                    message: message.clone(),
                });
            }
            return Err(GatewayError::WebSocketError(format!(
                "agent construction failed: {error}"
            )));
        }
    };
    // The intent is resolved once, here, against the effective model's
    // declared capability; adapters express the resolved control. The
    // outcome is written into the turn's audit snapshot so a clamp or an
    // unsupported `off` is reconstructable from the record.
    let effort = requested_effort.map(|requested| {
        resolve_turn_effort(
            config,
            &config.models.default,
            (!runs_installed_program).then_some(provider.as_ref()),
            requested,
        )
    });
    if let Some(resolved) = effort.as_ref() {
        record_effort_snapshot(report_json, resolved);
    }
    // The dispatch record names what the call *asked* for; what the
    // turn actually resolved is only known here, so it is written over
    // the attempt the run opened for this turn rather than into the
    // dispatch record. Each turn resolves its own attempt, so a call
    // replay re-dispatched keeps the interrupted attempt beside the one
    // that follows it.
    let resolution = WorkflowAttemptResolution {
        model: Some(model_name.to_owned()),
        effort: effort
            .as_ref()
            .and_then(swage_core::ResolvedEffort::served_level),
        session_id: Some(session_id),
        thread_id: Some(thread_id),
        turn_id: Some(prepared_turn_id),
    };
    record_agent_call_attempt_before_execution(
        state,
        session_id,
        prepared_turn_id,
        agent_call_scope,
        &resolution,
        sandbox_guard,
    )
    .await?;
    let execution = swage_agent::context::TurnExecutionContext {
        session_id,
        thread_id,
        turn_id: prepared_turn_id,
        topic_id: Some(topic_id),
    };
    // A program sends its own requests to its model, so no model call of
    // the turn will be recorded: the record says the turn ran in one.
    if let Some((program, provider_id)) = program_the_turn_runs_in(config) {
        crate::model_calls::record_installed_program_turn(
            state,
            session_id,
            prepared_turn_id,
            program,
            provider_id,
        )
        .await;
    }
    let work = swage_provider::live_work::LiveWork::current().unwrap_or_default();
    let handle = if is_codex_turn {
        let codex_request = crate::codex::CodexTurnRequest {
            turn: swage_agent::HostedTurn::new(
                agent,
                execution,
                assembled_messages,
                event_tx,
                cancel_token,
            ),
            reach,
            model: model_name.to_owned(),
            provider_id: config
                .models
                .default_model()
                .map(|model| model.provider_id.clone()),
            effort,
            user_message,
            model_call_steps,
            step_failures,
            failure_wording: failure_wording.clone(),
        };
        let codex_state = state.clone();
        tokio::spawn(work.within(async move {
            let _admission = admission;
            Box::pin(crate::codex::run_turn(codex_state, codex_request)).await
        }))
    } else if let Some((provider_id, provider, program)) = installed_program(config) {
        let program_turn = crate::installed_program::ProgramTurn {
            turn: swage_agent::HostedTurn::new(
                agent,
                execution,
                assembled_messages,
                event_tx,
                cancel_token,
            ),
            reach,
            program,
            command: crate::installed_program::account::command(program, provider),
            launcher: Arc::new(crate::installed_program::process::Installed),
            model: model_name.to_owned(),
            provider_id: provider_id.to_owned(),
            effort,
            user_message,
            model_call_steps,
            step_failures,
            failure_wording: failure_wording.clone(),
        };
        let program_state = state.clone();
        tokio::spawn(work.within(async move {
            let _admission = admission;
            Box::pin(crate::installed_program::run_turn(
                program_state,
                program_turn,
            ))
            .await
        }))
    } else {
        let turn_request = TurnRequest {
            execution,
            user_message,
            assembled_context: assembled_messages,
            compaction_focus,
            parent_turn_id: None,
            existing_turn_id: Some(prepared_turn_id),
            effort,
            cancellation_token: cancel_token,
            provider_withdrawal: Some(provider_withdrawal),
        };
        tokio::spawn(work.within(async move {
            let _admission = admission;
            agent.process_turn_streaming(turn_request, event_tx).await
        }))
    };
    Ok(handle)
}

#[cfg(test)]
mod effort_tests;
#[cfg(test)]
mod provider_route_tests;

#[cfg(test)]
mod program_tests {
    use super::program_the_turn_runs_in;

    fn config_on(protocol: swage_config::Protocol) -> swage_config::ResolvedConfig {
        let mut config = swage_config::ResolvedConfig::default();
        config.providers.entries.insert(
            "plan".into(),
            swage_config::ProviderEndpointConfig {
                adapter: None,
                display_name: None,
                worker_staleness_threshold_ms: None,
                protocol,
                api_key_secret_ref: None,
                api_key_env: None,
                base_url: None,
                command: None,
                state_dir: None,
                plaintext_credentials: Default::default(),
                api: None,
            },
        );
        config.providers.default = "plan".into();
        config.models.entries.insert(
            "chosen".into(),
            swage_config::ModelEndpointConfig {
                provider_id: "plan".into(),
                model_id: "upstream".into(),
                ..Default::default()
            },
        );
        config.models.default = "chosen".into();
        config
    }

    /// A turn on a provider that runs an installed program is known by
    /// that program's name and its provider; a turn the gateway calls a
    /// model for is in no program.
    #[test]
    fn a_turn_is_known_by_the_installed_program_its_provider_runs() {
        use swage_config::Protocol;

        for (protocol, program) in [
            (Protocol::Codex, "Codex"),
            (Protocol::Antigravity, "Antigravity"),
            (Protocol::ClaudeSubscription, "Claude Code"),
        ] {
            assert_eq!(
                program_the_turn_runs_in(&config_on(protocol)),
                Some((program, Some("plan")))
            );
        }
        for protocol in [Protocol::OpenAi, Protocol::Anthropic, Protocol::Plugin] {
            assert_eq!(program_the_turn_runs_in(&config_on(protocol)), None);
        }
    }
}
