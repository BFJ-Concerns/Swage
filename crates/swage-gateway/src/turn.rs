use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};
use swage_core::ScopeLocation;

use tokio::sync::{Mutex, mpsc};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use std::collections::{BTreeMap, HashMap, HashSet};

use swage_core::{
    ApprovalTimeoutPolicy, ChatMessage, ContentPart, GatewayError, Role, ToolCall, ToolResult,
};
use swage_hook::{HookEvent, HookOutcome, HookRegistry};
use swage_protocol::client::turn::MessageAttachment;
use swage_protocol::client::turn_graph::{TurnGraphAccount, TurnHookAccount};
use swage_protocol::client::workflow::{WorkflowAttemptResolution, WorkflowProviderRoundOutcome};
use swage_provider::attribution::CompletionAttribution;
use swage_storage::model::{
    AppendMessage, ApprovalState, InboundAudit, NewAgentMessage, NewApprovalRequest, NewTurn,
    ToolCallRecord, TurnState,
};

use swage_config::{HierarchyLevel, prompt_rule::PromptRule};
use swage_context::element::ContextElement;
use swage_context::memory::MemoryIndexElement;
use swage_context::prompts::PromptsElement;
use swage_context::skills::{ActiveSkill, SkillsElement};
use swage_context::tokeniser::TiktokenTokeniser;

use swage_agent::{
    AgentBuilder, AgentConfig, AgentError, AgentEvent, DelegationExecutor, DelegationHandler,
    TurnRequest,
};
use swage_safety::LeakDetector;
use swage_sandbox::Sandbox;
use swage_tool::dispatch::ToolDispatcher;
use swage_tool::permission::PermissionConfig;
use swage_tool::permission::RequireApprovalEntry as ToolRequireApprovalEntry;
use swage_tool::rate_limit::{RateLimitConfig, RateLimiter};
use swage_tool::tool::Tool;

use crate::completion_record::turn_cost::TurnCosts;
use crate::heap_future;
use crate::record_durability;
use crate::skill::SkillManager;
use crate::tool_executor::{GatewayExecutionStrategy, SandboxedExecutor};
use swage_provider::live_work::LiveWork;

use crate::{state::AppState, turn_queue::TurnEventReader, websocket::ServerEvent};

pub(crate) use delegation::{
    ActiveHelperSnapshot, ActiveHelpers, ChildTurnEnds, admit_delegation, announce_active_helpers,
};

pub(crate) mod access;
pub(crate) mod changes;
mod configuration;
mod context;
mod context_selection;
mod delegated_model;
mod delegation;
mod detached_delivery;
#[cfg(test)]
pub(crate) use detached_delivery::render_delegation_result;
pub(crate) use detached_delivery::{
    deliver_workflow_arrivals, give_in_answer, results_waiting_for, retry_workflow_notices,
};
pub(crate) mod discovery;
mod dispatcher;
mod dispatcher_settlement;
mod entry_points;
mod handed_on;
mod history;
mod inbound_hooks;
pub(crate) mod live_turn;
mod missing_workspaces;
mod opening;
mod operator_guidance;
pub(crate) mod ownership;
pub(crate) mod projection;
pub(crate) use projection::{TurnFailureWording, is_provider_failure};
mod provider_record;
mod runtime_launch;
mod sandbox_approval;
mod sandbox_policy;
pub(crate) mod steering;
mod succession;
mod turn_input;
pub(crate) mod turn_release;
mod turn_report;
mod unattended_command;
pub(crate) use unattended_command::{
    CommandEnding, CommandPlace, UnattendedCommand, access_at, run_unattended_command,
};
mod workspace;

pub(crate) use access::program::{ProgramAction, Reviewed, resolved, unconfined};
pub(crate) use access::{
    NamingCall, RecordedCall, TurnAccess, answered, home_folder, may_write_here,
};
pub(crate) use configuration::*;
pub(crate) use context::*;
use context_selection::{AssemblySettings, ContextProgram, select_context_assembly};
pub(crate) use delegated_model::ModelStanding;
pub(crate) use delegated_model::{
    ChildModelRequest, MODEL_CATALOGUE_SCOPE_METADATA_KEY, ModelFrom, WORKER_MODEL_METADATA_KEY,
    agent_model_choice, conversation_model, delegated_selection, inherited_selection,
    own_provider_scope, recorded_catalogue_scope, recorded_worker_model, restore_child_model,
    restore_session_model, selected_model_at, settle_child_model,
};
pub(crate) use delegation::*;
use detached_delivery::{DeliveryPoint, deliver_detached_results};
pub(crate) use detached_delivery::{ThreadDeliveries, deliver_waiting_at_startup};
pub(crate) use dispatcher::session_runtime_directory;
pub(crate) use dispatcher::*;
use dispatcher_settlement::{DispatcherSettlement, SettledDispatcher, settle_turn_dispatcher};
pub use entry_points::process_turn;
pub(crate) use entry_points::*;
pub(crate) use handed_on::{HandedOn, HandedWork, Limits};
pub(crate) use inbound_hooks::*;
pub(crate) use live_turn::LiveTurn;
pub(crate) use operator_guidance::*;
use projection::{ProjectedTurn, TurnProjection, project_agent_events};
pub(crate) use provider_record::*;
pub(crate) use runtime_launch::effort_capability_for_model;
use runtime_launch::{RuntimeLaunch, launch_turn_runtime};
pub(crate) use runtime_launch::{
    model_output_limit, requested_effort, resolve_turn_effort, served_effort, settle_output_limit,
};
use sandbox_approval::{
    SandboxDegradationApproval, SandboxDegradationApprovalRequest,
    request_sandbox_degradation_approval,
};
pub(crate) use sandbox_policy::{GrantedReach, SandboxGrants, TurnSandbox};
pub use turn_input::TurnInput;
pub(crate) use turn_input::*;
use turn_release::{
    record_agent_call_attempt_before_execution, record_failed_state, record_failed_turn_on_error,
    record_inbound_refusal, record_terminal_state,
};
pub(crate) use turn_report::TurnReport;
pub(crate) use workspace::*;

pub(crate) use swage_core::DispatchContextComposition;

#[derive(Default)]
pub(crate) struct WorkflowTurnObservations {
    pub(crate) provider_failure: Option<String>,
    pub(crate) schema_exhaustion: Option<String>,
}

pub(crate) type WorkflowTurnObserver = Arc<StdMutex<WorkflowTurnObservations>>;

// Gateway messaging spans three surfaces: REST endpoints for durable messages
// and turn submission, session-scoped WebSocket events for live approval and
// delegation updates, and in-process routing between running agents.

fn map_turn_creation_error(error: swage_core::StorageError, session_id: Uuid) -> GatewayError {
    match error {
        swage_core::StorageError::ConstraintViolation(_) => {
            GatewayError::TurnInProgress { session_id }
        }
        other => GatewayError::Storage(other),
    }
}

/// Who holds the session for the turn the coordinator runs.
pub(crate) enum TurnAuthority {
    /// The coordinator records a new turn and claims the session for it.
    /// Stop and shutdown cancel `cancellation`, a fresh token when none.
    New(Option<CancellationToken>),
    /// A recorded turn nobody has claimed yet; the session is claimed for it
    /// before it is admitted.
    Recorded(Uuid),
    /// The caller claimed the session and started this turn.
    Owned(ownership::OwnedTurn),
    /// The session's queue claimed the session and started this turn on the
    /// messages it held.
    Drained {
        owner: ownership::OwnedTurn,
        batch: Box<swage_storage::DrainedTurnQueue>,
    },
}

impl TurnAuthority {
    fn turn_id(&self) -> Option<Uuid> {
        match self {
            Self::New(_) => None,
            Self::Recorded(turn_id) => Some(*turn_id),
            Self::Owned(owner) | Self::Drained { owner, .. } => Some(owner.id()),
        }
    }
}

pub(crate) use swage_tool::session_policy::TurnAttendance;

// Because process_turn is spawned as a tokio task, it won't inherit the
// HTTP request span. The instrument macro creates a self-contained "turn"
// span so all log entries within the turn share the same turn_id and
// session_id. turn_id is Empty at span creation and recorded once the
// Turn record exists.
#[tracing::instrument(
    name = "turn",
    skip(state, input, reader, authority, composition, compaction_focus, admitted_workflow_model, workflow_observer),
    fields(turn_id = tracing::field::Empty),
)]
#[allow(clippy::too_many_arguments)]
pub(super) async fn process_turn_with_composition_and_focus(
    state: &AppState,
    session_id: Uuid,
    target_thread_id: Option<Uuid>,
    input: TurnInput,
    reader: Option<TurnEventReader>,
    output_schema_override: Option<serde_json::Value>,
    max_output_retries_override: Option<u32>,
    effort_override: Option<swage_core::Effort>,
    authority: TurnAuthority,
    attendance: TurnAttendance,
    composition: DispatchContextComposition,
    agent_call_scope: Option<Uuid>,
    compaction_focus: Option<String>,
    requested_model: Option<String>,
    admitted_workflow_model: Option<Box<crate::turn::WorkflowTurnModel>>,
    workflow_observer: Option<WorkflowTurnObserver>,
    workflow_run_id: Option<Uuid>,
    reuse_persisted_input: bool,
) -> Result<(), GatewayError> {
    // Every path a turn can fail on ends here, so what a failed turn leaves
    // — its explanation, and the message it was asked — is settled once
    // for all of them rather than at each exit.
    let mut prepared_turn_id = authority.turn_id();
    let mut held = None;
    let mut drained = None;
    let authority = match authority {
        TurnAuthority::Owned(owner) => {
            held = Some(owner);
            None
        }
        TurnAuthority::Drained { owner, batch } => {
            held = Some(owner);
            drained = Some(batch);
            None
        }
        // Held before admission, so that a turn refused there hands its
        // session on to the messages waiting behind it, as any other does.
        TurnAuthority::Recorded(turn_id) => {
            let claim = state
                .turn_ownership
                .session(session_id)
                .claim()
                .await
                .ok_or(GatewayError::TurnInProgress { session_id })?;
            held = Some(claim.start(turn_id, CancellationToken::new()));
            None
        }
        new @ TurnAuthority::New(_) => Some(new),
    };
    let mut unrecorded_input = (!reuse_persisted_input).then(|| input.clone());
    let announce_request_with_reply = unrecorded_input.is_some();
    let turn_end_held = input.held_turn_end.is_some();
    let mut turn_end_hooks = TurnEnd::Unresolved(None);
    let mut admission = None;
    let work = LiveWork::current().unwrap_or_default();
    if let Some(held) = &input.held_turn_end {
        held.held().work = work.clone();
    }
    let result = work
        .clone()
        .within(Box::pin(coordinate_turn(
            state,
            session_id,
            target_thread_id,
            input,
            reader,
            output_schema_override,
            max_output_retries_override,
            effort_override,
            authority,
            &mut held,
            drained,
            attendance,
            composition,
            agent_call_scope,
            compaction_focus,
            requested_model,
            admitted_workflow_model,
            workflow_observer,
            workflow_run_id,
            reuse_persisted_input,
            &mut prepared_turn_id,
            &mut unrecorded_input,
            &mut turn_end_hooks,
            &mut admission,
        )))
        .await;
    let stopped_by = admission.take().and_then(|work| work.stopped_by());
    if let Some(turn_id) = prepared_turn_id {
        if let Err(error) = &result {
            turn_release::settle_failed_turn(
                state,
                session_id,
                turn_id,
                error,
                unrecorded_input.as_ref(),
            )
            .await;
        }
        if stopped_by == Some(crate::session_authority::AuthorityChange::Permissions) {
            turn_release::record_permission_stop(
                state,
                session_id,
                turn_id,
                unrecorded_input.as_ref(),
            )
            .await;
        }
        turn_release::publish_recorded_ending(
            state,
            session_id,
            turn_id,
            announce_request_with_reply,
        )
        .await;
    }
    // A pass that holds its turn's end tells its own hooks. If another
    // turn holds the session, that turn remains responsible for its ending.
    let end = prepared_turn_id
        .filter(|_| !turn_end_held && !matches!(result, Err(GatewayError::TurnInProgress { .. })))
        .map(|turn_id| EarlyTurnEnd {
            work,
            turn_id,
            hooks: turn_end_hooks,
            workflow_run_id,
        });
    // The hand-off owns the hooks if settlement must wait for storage.
    match held {
        Some(owner) => {
            if let Some(permission) =
                turn_release::hand_off_with_hooks(state, owner, result.as_ref().err(), end).await
            {
                crate::turn_queue::spawn_drain_after(state.clone(), permission);
            }
        }
        None => {
            if let Some(end) = end {
                end.tell(state, session_id, None).await;
            }
        }
    }
    result
}

/// The hooks at `turn_end` a turn holds until it has ended.
type TurnEndHooks = Vec<(
    swage_protocol::client::turn_graph::HookMode,
    crate::plugin::slot::PluginSlot,
)>;

/// The hooks at `turn_end` a turn resolved, kept for the pass it serves
/// to tell once the pass has settled the turn
/// ([`TurnInput::with_turn_end_held`]). Clones share the same keeping, and
/// one caller tells: the memory curator's pass, which holds the turn's end
/// until it has recorded the pass.
#[derive(Clone, Default)]
pub(crate) struct HeldTurnEnd(Arc<std::sync::Mutex<HeldEnding>>);

#[derive(Default)]
struct HeldEnding {
    work: LiveWork,
    hooks: Option<PendingHooks>,
    /// Keeps the turn's cost open for what the pass does around the turn.
    costs: Option<TurnCosts>,
}

struct PendingHooks {
    slots: TurnEndHooks,
    /// The turn is charged for what its hooks do, which can be after the
    /// coordinator has returned.
    _costs: TurnCosts,
}

impl HeldTurnEnd {
    /// The end of a turn whose pass can be charged for more than the turn
    /// itself asks, from before the turn begins until its end is told.
    pub(crate) fn charging(state: &AppState, turn_id: Uuid) -> Self {
        let costs = TurnCosts::watch(state, turn_id);
        crate::completion_record::turn_cost::expect_more_after_reply(turn_id);
        Self(Arc::new(std::sync::Mutex::new(HeldEnding {
            work: LiveWork::current().unwrap_or_default(),
            hooks: None,
            costs: Some(costs),
        })))
    }

    fn held(&self) -> std::sync::MutexGuard<'_, HeldEnding> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn keep(&self, hooks: PendingHooks) {
        self.held().hooks = Some(hooks);
    }

    /// Tell the hooks at `turn_end` that `turn_id` ended, in the state its
    /// row records: the hooks the turn resolved, under the model and
    /// configuration it ran with, or, where it ended before resolving them,
    /// the hooks [`tell_turn_end`] would resolve for it under `graph`, on the
    /// model from `model_from`, where the pass's turn takes its own.
    pub(crate) async fn tell(
        self,
        state: &AppState,
        session_id: Uuid,
        turn_id: Uuid,
        graph: Arc<crate::turn_graph::ActiveGraph>,
        model_from: ModelFrom,
    ) {
        let HeldEnding {
            work,
            hooks: kept,
            costs: _costs,
        } = std::mem::take(&mut *self.held());
        work.within(async {
            match kept {
                Some(hooks) => {
                    if let Some(final_state) = recorded_ending(state, turn_id).await {
                        observe_turn_end(&hooks.slots, session_id, turn_id, final_state).await;
                    }
                }
                None => {
                    resolve_and_tell_turn_end(
                        state,
                        session_id,
                        turn_id,
                        Some(graph),
                        None,
                        model_from,
                    )
                    .await;
                }
            }
        })
        .await;
    }
}

impl std::fmt::Debug for HeldTurnEnd {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("HeldTurnEnd")
    }
}

/// Two inputs hold their turn's end alike when they share one keeping.
impl PartialEq for HeldTurnEnd {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for HeldTurnEnd {}

/// Where a turn stands with its hooks at `turn_end`.
enum TurnEnd {
    /// The turn has not resolved its hooks. Its cost stays open for what
    /// they do, once the turn has begun.
    Unresolved(Option<TurnCosts>),
    /// Resolved, and waiting to be told of the turn's end.
    Pending(PendingHooks),
    /// Told of the turn's end.
    Told,
}

/// The hooks a turn that returned before its runtime finished still owes.
struct EarlyTurnEnd {
    work: LiveWork,
    turn_id: Uuid,
    hooks: TurnEnd,
    workflow_run_id: Option<Uuid>,
}

impl EarlyTurnEnd {
    async fn tell(self, state: &AppState, session_id: Uuid, recorded: Option<TurnState>) {
        self.work
            .within(async {
                match self.hooks {
                    TurnEnd::Pending(hooks) => {
                        let final_state = match recorded {
                            Some(ending) => Some(ending),
                            None => recorded_ending(state, self.turn_id).await,
                        };
                        if let Some(final_state) = final_state {
                            observe_turn_end(&hooks.slots, session_id, self.turn_id, final_state)
                                .await;
                        }
                    }
                    TurnEnd::Unresolved(_costs) => {
                        tell_turn_end(state, session_id, self.turn_id, None, self.workflow_run_id)
                            .await;
                    }
                    TurnEnd::Told => {}
                }
            })
            .await;
    }
}

/// The terminal state the turn can tell its end hooks.
async fn recorded_ending(state: &AppState, turn_id: Uuid) -> Option<TurnState> {
    match state.storage.get_turn(turn_id).await {
        Ok(Some(turn)) if turn.state.is_terminal() => Some(turn.state),
        Ok(None)
            if matches!(
                state.storage.queued_api_request(turn_id).await,
                Ok(Some(swage_storage::QueuedApiRequest::Waiting))
            ) =>
        {
            Some(TurnState::Cancelled)
        }
        unreadable => {
            tracing::warn!(?unreadable, %turn_id, "the ended turn's state could not be read for its turn_end hooks");
            None
        }
    }
}

/// Tell the hooks at `turn_end` that `turn_id` ended, resolving them for
/// it as the turn would have: under `graph`, or the graph served for its
/// topic (less the step `workflow_run_id`'s run serves), with its agent's
/// configuration loaded again for its topic and its conversation's selected
/// model as they stand now, not as the turn read them. For a turn that ended
/// before resolving its own hooks. A turn not yet ended
/// tells nothing, and one whose hooks cannot be resolved — its session,
/// topic, configuration or graph unreadable — is logged and tells nothing.
pub(crate) async fn tell_turn_end(
    state: &AppState,
    session_id: Uuid,
    turn_id: Uuid,
    graph: Option<Arc<crate::turn_graph::ActiveGraph>>,
    workflow_run_id: Option<Uuid>,
) {
    resolve_and_tell_turn_end(
        state,
        session_id,
        turn_id,
        graph,
        workflow_run_id,
        ModelFrom::Session,
    )
    .await;
}

/// [`tell_turn_end`], for a turn whose model came from `model_from`.
async fn resolve_and_tell_turn_end(
    state: &AppState,
    session_id: Uuid,
    turn_id: Uuid,
    graph: Option<Arc<crate::turn_graph::ActiveGraph>>,
    workflow_run_id: Option<Uuid>,
    model_from: ModelFrom,
) {
    match heap_future::build(|| {
        resolve_turn_end(
            state,
            session_id,
            turn_id,
            graph,
            workflow_run_id,
            model_from,
        )
    })
    .await
    {
        Ok(Some((hooks, final_state))) => {
            // A turn refused before it ran has no account of its own, and
            // is charged for what its hooks do all the same.
            let _costs = (!hooks.is_empty()).then(|| TurnCosts::watch(state, turn_id));
            observe_turn_end(&hooks, session_id, turn_id, final_state).await;
        }
        Ok(None) => {}
        Err(error) => {
            tracing::warn!(%error, %turn_id, "the turn_end hooks could not be resolved for an ended turn");
        }
    }
}

async fn resolve_turn_end(
    state: &AppState,
    session_id: Uuid,
    turn_id: Uuid,
    graph: Option<Arc<crate::turn_graph::ActiveGraph>>,
    workflow_run_id: Option<Uuid>,
    model_from: ModelFrom,
) -> Result<Option<(TurnEndHooks, TurnState)>, GatewayError> {
    let Some(turn) = state.storage.get_turn(turn_id).await? else {
        return Ok(None);
    };
    if !turn.state.is_terminal() {
        return Ok(None);
    }
    let mut session = state
        .storage
        .get_session(session_id)
        .await?
        .ok_or(GatewayError::ConversationNotFound { id: session_id })?;
    model_from.leave_out_own_model(&mut session);
    let topic =
        state
            .topic_store
            .get(session.topic_id)
            .await?
            .ok_or(GatewayError::TopicNotFound {
                id: session.topic_id,
            })?;
    let scope = topic.location();
    let mut config = effective_session_config(
        load_agent_config(state, &scope, &session.agent_id, topic.id, None).await?,
        session.selected_model_id.as_deref(),
    );
    if model_from == ModelFrom::Session {
        restore_session_model(state, &mut config, &session).await?;
    }
    model_from
        .put_in_place(state, &mut config, &mut session)
        .await?;
    let graph = match graph {
        Some(graph) => graph,
        None => served_graph(state, topic.id, workflow_run_id).await?,
    };
    let workspace_policy = load_trusted_workspace_policy(
        &state.storage,
        topic.id,
        session.active_workspace_attachment_id,
    )
    .await;
    let (tool_root, _) = resolve_turn_tool_root(
        &state.config_root,
        &workspace_policy,
        &scope,
        &session,
        worker_placement_path(session.metadata.as_ref()),
    );
    let slot_context = swage_plugin::InvocationContext {
        conversation_position: crate::plugin::conversation_position::for_turn(
            state.storage.as_ref(),
            &session,
            turn.thread_id,
            turn_id,
        )
        .await?,
        ..crate::plugin::slot::slot_context(Some(session_id), &session.agent_id, &tool_root.path)
    };
    // A stopped turn must not rejoin the API greeting while resolving its
    // end hooks. A pass already captured its route before its first step.
    let discover = turn.state != TurnState::Cancelled && !matches!(model_from, ModelFrom::Pass(_));
    let provider =
        offered_completion_provider(state, &mut config, &session, turn_id, discover).await;
    let hooks = crate::plugin::slot::hooks_for_turn(
        state,
        &graph,
        swage_protocol::client::turn_graph::HookPoint::TurnEnd,
        &slot_context,
        &crate::plugin::slot::HookTurn {
            topic_id: Some(topic.id),
            config: &config,
            turn_id: Some(turn_id),
            provider: &provider,
            stop: None,
        },
    )
    .await;
    Ok(Some((hooks.attached, turn.state)))
}

/// The provider the completions of a hook or a step go to beside a turn of
/// `session` under `config`, whose default is the turn's model. Where that
/// model is not offered, the provider refuses each request with the reason,
/// so none goes to another model.
pub(crate) async fn offered_completion_provider(
    state: &AppState,
    config: &mut swage_config::ResolvedConfig,
    session: &swage_storage::Session,
    turn_id: Uuid,
    discover: bool,
) -> Arc<dyn swage_provider::LlmProvider> {
    if let Err(error) = ensure_any_model_offered(
        &config.models,
        "this conversation",
        "Switch one on and try again.",
    ) {
        config.models.default.clear();
        Arc::new(swage_provider::UnsupportedLlmProvider::new(
            error.to_string(),
        ))
    } else if let Some(refusal) =
        unmatched_model_refusal(session, "Choose an offered model and try again.")
    {
        config.models.default.clear();
        Arc::new(swage_provider::UnsupportedLlmProvider::new(refusal))
    } else if !config.models.default.is_empty() && config.models.default_model().is_none() {
        Arc::new(swage_provider::UnsupportedLlmProvider::for_model(
            format!(
                "The conversation's model '{}' is {}.",
                config.models.default,
                model_unavailable_reason(&config.models, &config.models.default)
            ),
            &config.models.default,
        ))
    } else {
        crate::startup::turn_provider(state, config, session.id, turn_id, discover).await
    }
}

/// Tell the hooks at `turn_end` that `turn_id` ended in `final_state`.
async fn observe_turn_end(
    hooks: &TurnEndHooks,
    session_id: Uuid,
    turn_id: Uuid,
    final_state: TurnState,
) {
    Box::pin(crate::plugin::slot::observe(
        hooks,
        "turn_end",
        serde_json::json!({
            "sessionId": session_id,
            "turnId": turn_id,
            "state": final_state,
        }),
    ))
    .await;
}

/// The graph a turn in `topic_id` serves under: the active revision with
/// the placements of the packages serving there, less the step a workflow
/// worker's run serves when the turn is that worker's.
async fn served_graph(
    state: &AppState,
    topic_id: Uuid,
    workflow_run_id: Option<Uuid>,
) -> Result<Arc<crate::turn_graph::ActiveGraph>, GatewayError> {
    let active = state.turn_graph.served(Some(topic_id)).await;
    let Some(run_id) = workflow_run_id else {
        return Ok(active);
    };
    let step = state
        .storage
        .get_workflow_run(run_id)
        .await?
        .and_then(|run| run.models.graph_step);
    Ok(match step {
        Some(step) => Arc::new(active.without_step(&step)),
        None => active,
    })
}

/// The turn itself, from admission to settlement. `prepared_turn_slot` is
/// filled in once the turn's record exists, and `held` once the turn holds
/// its session (from the start for a caller's own turn), so the caller can
/// settle and hand on a turn that fails after that point. A turn that ends
/// on its own publishes its ending, clears `prepared_turn_slot` and takes
/// `held` to hand its session on. Once the turn's hooks are resolved,
/// `pending_turn_end` holds the hooks at `turn_end` until they are told of
/// its end: a turn that ends on its own tells them and takes them, and the
/// caller tells them of a turn that returned early.
///
/// Every await here holds stack in the frame that polls this function, and
/// that frame lies beneath the whole turn: an unoptimised build keeps a slot
/// for each future awaited, all at once. So a future of a kilobyte or more
/// is awaited through [`heap_future::build`], which leaves only a pointer
/// here.
#[allow(clippy::too_many_arguments)]
async fn coordinate_turn(
    state: &AppState,
    session_id: Uuid,
    target_thread_id: Option<Uuid>,
    input: TurnInput,
    reader: Option<TurnEventReader>,
    output_schema_override: Option<serde_json::Value>,
    max_output_retries_override: Option<u32>,
    effort_override: Option<swage_core::Effort>,
    authority: Option<TurnAuthority>,
    held: &mut Option<ownership::OwnedTurn>,
    drained: Option<Box<swage_storage::DrainedTurnQueue>>,
    mut attendance: TurnAttendance,
    composition: DispatchContextComposition,
    agent_call_scope: Option<Uuid>,
    compaction_focus: Option<String>,
    requested_model: Option<String>,
    admitted_workflow_model: Option<Box<crate::turn::WorkflowTurnModel>>,
    workflow_observer: Option<WorkflowTurnObserver>,
    workflow_run_id: Option<Uuid>,
    reuse_persisted_input: bool,
    prepared_turn_slot: &mut Option<Uuid>,
    unrecorded_input: &mut Option<TurnInput>,
    pending_turn_end: &mut TurnEnd,
    admission_slot: &mut Option<Arc<crate::session_authority::Admission>>,
) -> Result<(), GatewayError> {
    let existing_turn_id = match &authority {
        Some(authority) => authority.turn_id(),
        None => held.as_ref().map(ownership::OwnedTurn::id),
    };
    let TurnInput {
        text: content,
        attachments,
        origin,
        resume_from,
        client_id,
        retry_of,
        instructions,
        reply_request,
        step_failure_plan,
        held_turn_end,
        model_choice,
        model_from,
        skill_names,
    } = input;

    let cancel_token = match &authority {
        Some(TurnAuthority::New(cancellation)) => cancellation.clone().unwrap_or_default(),
        _ => held
            .as_ref()
            .map(|owner| owner.cancellation().clone())
            .unwrap_or_default(),
    };

    // Every turn opens on its conversation's views as soon as it holds the
    // session, before anything it does can be shown or go wrong: one already
    // recorded opens here, a new one once it is recorded below. A view that
    // settled an earlier turn from the record knows by the opening that what
    // follows is new.
    let mut reader = reader;
    let mut opened = None;
    // Raised once the turn is open, so that the views hear how it ended.
    let announced = match &drained {
        Some(batch) => crate::turn_queue::announce_taken(state, session_id, batch).await,
        None => Ok(()),
    };
    if let Some(turn_id) = held.as_ref().map(ownership::OwnedTurn::id) {
        let thread_id = match target_thread_id {
            Some(thread_id) => thread_id,
            None => {
                state
                    .storage
                    .get_turn(turn_id)
                    .await?
                    .ok_or_else(|| {
                        GatewayError::RuntimeError(format!("turn {turn_id} is not recorded"))
                    })?
                    .thread_id
            }
        };
        let opening = match &drained {
            Some(batch) => ServerEvent::QueueDrained {
                session_id,
                turn_id,
                thread_id,
                queued_ids: batch.inputs.iter().map(|input| input.id).collect(),
                began_ms_ago: None,
            },
            None => ServerEvent::TurnStarted {
                turn_id,
                thread_id,
                client_id,
                began_ms_ago: None,
            },
        };
        opened = Some(
            crate::turn_queue::deliver_turn_to_session(
                state,
                session_id,
                turn_id,
                opening,
                reader.take(),
            )
            .await,
        );
    }

    let admission = state
        .session_authority
        .admit(session_id, cancel_token.clone())
        .await;
    // Early exits settle outside this function. Carry the cause of a stop
    // there too, without having the switch look up a possibly different turn.
    *admission_slot = Some(Arc::clone(&admission));

    announced?;
    if let Some(batch) = &drained {
        heap_future::build(|| crate::turn_queue::keep_origins(state, session_id, batch)).await?;
    }

    // Step 1: Resolve the topic and target thread for this session.
    let mut session = state
        .storage
        .get_session(session_id)
        .await?
        .ok_or(GatewayError::ConversationNotFound { id: session_id })?;
    let thread = crate::thread_selection::resolve_thread_for_session(
        state.storage.as_ref(),
        session_id,
        target_thread_id,
    )
    .await?;
    let thread_id = thread.id;

    // Step 2: Guard — reject if a turn is already active for this thread.
    // Allowing a second turn before the previous one is terminal would
    // interleave history.
    let existing_turns = state.storage.list_turns_by_thread(thread_id).await?;
    if existing_turns.iter().any(|t| {
        if existing_turn_id.is_some_and(|current_turn_id| t.id == current_turn_id) {
            return false;
        }
        !t.state.is_terminal()
    }) {
        return Err(GatewayError::TurnInProgress { session_id });
    }

    // A continued workflow worker reuses its durable session, but this turn
    // is a distinct journalled agent call. Refresh the capture retry identity
    // only after the active-turn guard so a refused concurrent continuation
    // cannot change the scope underneath the turn that is already running.
    // Only that key is written, so a change to any other key made since the
    // session was read, such as its effort, stands.
    if let Some(agent_call_scope) = agent_call_scope {
        session = state
            .storage
            .set_session_metadata_key(
                session.id,
                AGENT_CALL_SCOPE_METADATA_KEY,
                serde_json::Value::String(agent_call_scope.to_string()),
            )
            .await?;
    }

    // Every workflow call takes the preset the work that dispatched the run
    // now runs under, including calls that continue a worker it already
    // created, unless the person has switched that worker's session.
    if let Some(run_id) = workflow_run_id
        && let Some(run) = state.storage.get_workflow_run(run_id).await?
        && let Some(dispatching_id) = crate::workflow::dispatching_session(state, &run).await?
    {
        if state.storage.get_session(dispatching_id).await?.is_none() {
            return Err(GatewayError::ConversationNotFound { id: dispatching_id });
        }
        let work = crate::work_behind::of_workers_run(state, run_id).await?;
        let choice =
            heap_future::build(|| crate::permission_preset::limit_in(state, &session, &work))
                .await?;
        if let Some(choice) = choice
            && session.permission_choice() != Some(choice)
        {
            session = state
                .storage
                .set_session_permission_preset(session_id, choice)
                .await?;
        }
    }

    // The limits belong to the work and not to the conversation: they come
    // with the turn, or with the workflow run that makes it.
    let limits = match (existing_turn_id, workflow_run_id) {
        (Some(turn_id), _) => Limits::from_stored(
            existing_turns
                .iter()
                .find(|turn| turn.id == turn_id)
                .and_then(|turn| turn.attribution.limits_handed_on.as_ref()),
        )?,
        (None, Some(run_id)) => Limits::from_stored(
            state
                .storage
                .get_workflow_run(run_id)
                .await?
                .and_then(|run| run.limits_handed_on)
                .as_ref(),
        )?,
        (None, None) => Limits::NONE,
    };

    // Step 3: Resolve the topic for this session so we can load per-topic config
    // and build the ToolContext passed to each tool invocation.
    let topic_id = session.topic_id;

    let topic = state
        .topic_store
        .get(topic_id)
        .await?
        .ok_or(GatewayError::TopicNotFound { id: topic_id })?;
    let scope = topic.location();
    let limits = match (existing_turn_id, workflow_run_id) {
        (None, Some(_)) => {
            let place = crate::question::session_question_place(&session, &topic, None);
            limits.for_worker(state, &place).await?
        }
        _ => limits,
    };
    let limits_handed_on = limits.stored();

    // What an agent set this turn going for, kept before the turn began or,
    // for a workflow's, with its run.
    let behind = match (existing_turn_id, workflow_run_id) {
        (Some(turn_id), _) => {
            crate::work_behind::kept(state, crate::work_behind::TURN, turn_id).await?
        }
        (None, Some(run_id)) => Some(crate::work_behind::of_workers_run(state, run_id).await?),
        (None, None) => None,
    }
    .unwrap_or(crate::work_behind::Behind::NOTHING);
    let work = HandedWork { limits, behind };

    // Placement identity is durable, but filesystem authority is not. Check
    // the recorded authority root against today's attachment/location grants
    // and replace the cached write bit before assembly or sandbox creation.
    heap_future::build(|| reauthorise_worker_placement_for_turn(state, &mut session)).await?;

    let (
        mut config,
        effective_model_source,
        selected_model_id,
        task_defines_output_retries,
        browser,
        pin_default_model,
        handed_on,
    ) = match Box::pin(async {
        let _settings = state.config_updates.lock().await;
        model_from.leave_out_own_model(&mut session);
        let (mut config, output_retries, handed_on) = turn_input::resolve_turn_config_within(
            state,
            &scope,
            &session,
            instructions.as_deref(),
            &work,
        )
        .await?;
        heap_future::build(|| model_from.put_in_place(state, &mut config, &mut session)).await?;
        // The person's choice of model, sent with this message, becomes the
        // conversation's own once the turn holds the session.
        if let Some(choice) = model_choice.as_deref() {
            let key = resolve_offered_model_key(&config, choice)?;
            session = crate::conversation_model::make_own(
                state,
                session.clone(),
                &config,
                &key,
                crate::config_change::ConfigChangeCaller::MODEL_CHOICE,
            )
            .await?;
        }
        let pin_default_model = model_from == ModelFrom::Session
            && inherited_selection(&session).is_none()
            && session.unmatched_model_choice.is_none()
            && requested_model.is_none()
            && session
                .selected_model_id
                .as_deref()
                .is_none_or(|key| key.trim().is_empty());

        // Workflow admission supplies the exact key and catalogue whose route
        // was admitted. It is never reinterpreted as an alias.
        let mut source = None;
        let mut admitted_key = None;
        if let Some(admitted) = admitted_workflow_model {
            if let Some(error) = admitted.refusal {
                return Err(error);
            }
            admitted.catalogue.apply(&mut config);
            source = Some(admitted.source);
            admitted_key = admitted.key;
        }
        let (config, model_source, selected_model_id) = if let Some(key) = admitted_key {
            ensure_any_model_offered(
                &config.models,
                "the workflow call",
                "Switch one on and try again.",
            )?;
            ensure_model_offered(
                &config.models,
                &key,
                "The workflow call's model",
                "Choose another model for the workflow call.",
            )?;
            config.models.default.clone_from(&key);
            admit_attachments(state, &config, session_id, &attachments).await?;
            (config, source.unwrap_or("request"), Some(key))
        } else {
            resolve_turn_model_and_attachments(
                state,
                config,
                requested_model.as_deref(),
                &session,
                &attachments,
            )
            .await?
        };
        let browser = state
            .browser_runtime
            .for_turn(session_id.to_string(), &config)
            .await
            .map_err(|error| GatewayError::RuntimeError(error.to_string()))?;
        Ok::<_, GatewayError>((
            config,
            model_source,
            selected_model_id,
            output_retries,
            Arc::new(browser),
            pin_default_model,
            handed_on,
        ))
    })
    .await
    {
        Ok(admitted) => admitted,
        Err(error) => {
            // A change to the session's authority, one to ask before changes
            // for one, stops the work admitted to it. A turn it stopped while
            // admission ran ends stopped, whatever admission met after.
            if admission.stopped_by().is_some()
                && let Some(turn_id) = existing_turn_id
            {
                state
                    .storage
                    .update_turn_state(turn_id, TurnState::Cancelled)
                    .await?;
            }
            return Err(error);
        }
    };

    // Skill discovery, topic memory loading, and assembly search paths all use
    // the root retained when this application state was constructed.
    let swage_root = resolve_swage_root(state);

    // Step 4: Ensure the turn exists before any hook execution so the raw
    // input is recorded durably even when inbound processing blocks the turn.
    // The turn holds the session from here: Stop reaches it during
    // admission, and only it can hand the session on.
    let (prepared_turn_id, ws_tx) = match authority {
        None => held
            .as_ref()
            .map(ownership::OwnedTurn::id)
            .zip(opened)
            .ok_or_else(|| {
                GatewayError::RuntimeError("a turn ran without a holder for its session".into())
            })?,
        Some(
            TurnAuthority::Owned(_) | TurnAuthority::Drained { .. } | TurnAuthority::Recorded(_),
        ) => {
            unreachable!("a turn already recorded is held")
        }
        Some(TurnAuthority::New(_)) => {
            let claim = state
                .turn_ownership
                .session(session_id)
                .claim()
                .await
                .ok_or(GatewayError::TurnInProgress { session_id })?;
            let turn_id = state
                .storage
                .create_attributed_turn(
                    NewTurn {
                        thread_id,
                        agent_id: session.agent_id.clone(),
                        state: TurnState::Pending,
                        user_input: Some(content.clone()),
                        parent_turn_id: None,
                    },
                    swage_storage::model::TurnAttribution {
                        attended: attendance == TurnAttendance::Attended,
                        client_id,
                        automation_owned: matches!(
                            origin,
                            swage_storage::MessageOrigin::Schedule
                                | swage_storage::MessageOrigin::Workflow
                        ),
                        limits_handed_on,
                        ..Default::default()
                    },
                )
                .await
                .map_err(|error| map_turn_creation_error(error, session_id))?
                .id;
            *held = Some(claim.start(turn_id, cancel_token.clone()));
            let opening = ServerEvent::TurnStarted {
                turn_id,
                thread_id,
                client_id,
                began_ms_ago: None,
            };
            let events = crate::turn_queue::deliver_turn_to_session(
                state, session_id, turn_id, opening, reader,
            )
            .await;
            (turn_id, events)
        }
    };
    *prepared_turn_slot = Some(prepared_turn_id);
    let costs = TurnCosts::watch(state, prepared_turn_id);
    *pending_turn_end = TurnEnd::Unresolved(Some(costs.clone()));
    // A Stop withdraws the turn's provider calls before it cancels the turn.
    let provider_withdrawal = held.as_ref().map_or_else(
        || cancel_token.clone(),
        |owned| owned.provider_withdrawal().clone(),
    );

    // What the model has to be asked before it is first used is asked while
    // the turn holds the session, so a Stop reaches the wait.
    let discovery_failure = if matches!(model_from, ModelFrom::Pass(_)) {
        None
    } else {
        tokio::select! {
            () = provider_withdrawal.cancelled() => None,
            result = heap_future::build(|| {
                crate::settings::model_check::prepare_selected_model(state, &mut config, Some(std::iter::once(session_id).chain(work.behind.requested().iter().copied()).collect()))
            }) => result.err(),
        }
    };

    // A session settles its preset at its first turn, which this one is
    // where the copy read above has none.
    if let Some(own) = session.permission_choice() {
        heap_future::build(|| {
            crate::permission_preset::record_held(
                state,
                BuildAuditOwner::turn(Some(session_id), prepared_turn_id),
                own,
                config.permission_choice(),
            )
        })
        .await?;
    }

    if session.dispatch_bounds.task_definition_id.is_some()
        && let Err(error) = crate::experimentation::select_session_variant(
            state,
            &config.experimentation,
            crate::experimentation::LOCATION_TASK_PROMPT,
            &[],
            "definition",
            session_id,
            Some(prepared_turn_id),
        )
        .await
    {
        let error = GatewayError::ConfigError(error.to_string());
        record_failed_state(state, session_id, prepared_turn_id, &error.to_string()).await?;
        return Err(error);
    }

    let closing_requests = [(
        "authored",
        swage_agent::closing_account::CLOSING_ACCOUNT_REQUEST,
    )];
    let closing_account_request = match crate::experimentation::select_session_value(
        state,
        &config.experimentation,
        crate::experimentation::LOCATION_CLOSING_ACCOUNT_REQUEST,
        &closing_requests,
        session_id,
        Some(prepared_turn_id),
    )
    .await
    {
        Ok(request) => request,
        Err(error) => {
            let error = GatewayError::ConfigError(error.to_string());
            record_failed_state(state, session_id, prepared_turn_id, &error.to_string()).await?;
            return Err(error);
        }
    };
    // The authored default is the provider's own default; a registered
    // alternative names a reach for a model that sets none of its own.
    let drawn_reasoning_replay = match crate::experimentation::select_session_value(
        state,
        &config.experimentation,
        crate::experimentation::LOCATION_REASONING_REPLAY_DEFAULT,
        &[("provider_default", None)],
        session_id,
        Some(prepared_turn_id),
    )
    .await
    {
        Ok(drawn) => drawn,
        Err(error) => {
            let error = GatewayError::ConfigError(error.to_string());
            record_failed_state(state, session_id, prepared_turn_id, &error.to_string()).await?;
            return Err(error);
        }
    };
    // A session draws its image count only where the count is still open:
    // its model reads images and the configuration sets no count. Only the
    // authored count is registered, so the draw is the seam an alternative
    // count is added at.
    let drawn_recent_result_images = if configuration::recent_result_images_drawn(&config) {
        match crate::experimentation::select_session_value(
            state,
            &config.experimentation,
            crate::experimentation::LOCATION_RECENT_RESULT_IMAGES,
            &[("authored", None)],
            session_id,
            Some(prepared_turn_id),
        )
        .await
        {
            Ok(drawn) => drawn,
            Err(error) => {
                let error = GatewayError::ConfigError(error.to_string());
                record_failed_state(state, session_id, prepared_turn_id, &error.to_string())
                    .await?;
                return Err(error);
            }
        }
    } else {
        None
    };
    // The authored default is what is known of each model on its endpoint;
    // a registered alternative names an answer for a model that sets none.
    let drawn_short_replies = match crate::experimentation::select_session_value(
        state,
        &config.experimentation,
        crate::experimentation::LOCATION_SHORT_REPLIES_DEFAULT,
        &[("model_default", None)],
        session_id,
        Some(prepared_turn_id),
    )
    .await
    {
        Ok(drawn) => drawn,
        Err(error) => {
            let error = GatewayError::ConfigError(error.to_string());
            record_failed_state(state, session_id, prepared_turn_id, &error.to_string()).await?;
            return Err(error);
        }
    };
    let config = configuration::with_drawn_short_replies(config, drawn_short_replies);
    let delivered_material_frame = match crate::experimentation::select_delivered_material_frame(
        state,
        &config.experimentation,
        session_id,
        Some(prepared_turn_id),
    )
    .await
    {
        Ok(frame) => frame,
        Err(error) => {
            let error = GatewayError::ConfigError(error.to_string());
            record_failed_state(state, session_id, prepared_turn_id, &error.to_string()).await?;
            return Err(error);
        }
    };

    // A turn is active execution: an archived session it lands on returns
    // to the recent list now, before anything else the turn does. Always
    // asked, not gated on the row read above — a sweep between that read
    // and the registration would otherwise archive a running session.
    // Visibility only — the inactivity sweep hid the row and this unhides it.
    match state.storage.unarchive_session(session_id).await {
        Ok(_) => session.archived_at = None,
        Err(error) => tracing::warn!(%error, "failed to unarchive the session for its turn"),
    }

    crate::service::announce_session_updated(&state.broadcast, session_id);

    // The workspace root doubles as the session's working directory in the
    // orientation baseline and as the working directory a plugin's slot or
    // hook sees, so it is resolved before the first hook runs.
    let worker_placement = worker_placement_within(
        session.metadata.as_mut(),
        handed_on.as_ref(),
        // A placed worker takes no folder from a yes.
        &WaitingFolders::of(&config, []),
    );
    // Where this cannot be read, the turn is told of it below.
    let schedule = work.behind.schedule_id;
    let schedule =
        (crate::work_behind::schedule_before_admission(state, prepared_turn_id, schedule).await)
            .unwrap_or(schedule);
    let waits_at = crate::question::session_question_place(&session, &topic, schedule);
    let workspace_policy = if worker_placement.is_none()
        && worker_placement_metadata_present(session.metadata.as_ref())
    {
        // The topic's folders are not a placed worker's to fall back on.
        TrustedWorkspacePolicy::default()
    } else {
        load_trusted_workspace_policy(
            &state.storage,
            topic_id,
            session.active_workspace_attachment_id,
        )
        .await
        .within(handed_on.as_ref())
        .less_what_waits(&WaitingFolders::at(state, &config, &waits_at).await)
    };
    let has_deliberate_tool_root = worker_placement.is_some()
        || workspace_policy.active_workspace.is_some()
        || state.config_root.is_absolute();
    let validate_attendance_root = |attendance| {
        if attendance == TurnAttendance::Unattended && !has_deliberate_tool_root {
            return Err(GatewayError::ConfigError(format!(
                "unattended turn has no deliberate tool root: attach a workspace or configure an absolute managed scratch root (current root: {})",
                state.config_root.display()
            )));
        }
        Ok(())
    };
    validate_attendance_root(attendance)?;
    let (tool_root, mut allowed_paths) = resolve_turn_tool_root(
        &state.config_root,
        &workspace_policy,
        &scope,
        &session,
        worker_placement,
    );

    // The turn-graph revision this turn runs under, taken once: every
    // filler, hook and branch below is read from this snapshot, so a
    // revision activated while the turn runs changes the next turn and the
    // record names the one that ran. Each hook point's attachments are
    // resolved here against what serves this scope; an attachment skipped
    // — its plugin gone or switched off since the revision validated — is
    // reported beside the ones that ran.
    let (active_graph, step_failures) = match step_failure_plan {
        Some(plan) => (Arc::clone(&plan.graph), Some(plan.into_policy())),
        None => (
            heap_future::build(|| served_graph(state, topic_id, workflow_run_id)).await?,
            Some(Arc::default()),
        ),
    };
    let plugin_stop = crate::plugin::invocation::TurnStop {
        execution: cancel_token.clone(),
        withdrawal: provider_withdrawal.clone(),
    };
    let judge = access::JudgeSlot::selected(state, Some(topic_id), &active_graph, &plugin_stop);
    let conversation_position = crate::plugin::conversation_position::for_turn(
        state.storage.as_ref(),
        &session,
        thread_id,
        prepared_turn_id,
    )
    .await?;
    let slot_context = swage_plugin::InvocationContext {
        conversation_position,
        reply_request,
        ..crate::plugin::slot::slot_context(Some(session_id), &session.agent_id, &tool_root.path)
    };
    // A failed greeting still leaves the input to be admitted and recorded.
    // Hooks sharing this provider must not send the key again in the meantime.
    let hook_provider = match &discovery_failure {
        Some(error) => crate::startup::unavailable_model(&config, error.clone()),
        None => {
            heap_future::build(|| crate::startup::selected_model_provider(state, &config)).await
        }
    };
    let hook_turn = crate::plugin::slot::HookTurn {
        topic_id: Some(topic_id),
        config: &config,
        turn_id: Some(prepared_turn_id),
        provider: &hook_provider,
        stop: Some(&plugin_stop),
    };
    // The hooks at `turn_end` are told of a turn the person stopped as of
    // any other, so the turn's Stop does not end them.
    let end_hook_turn = crate::plugin::slot::HookTurn {
        stop: None,
        ..hook_turn
    };
    let hooks_at = |point| {
        let hook_turn = if point == HookPoint::TurnEnd {
            &end_hook_turn
        } else {
            &hook_turn
        };
        crate::plugin::slot::hooks_for_turn(state, &active_graph, point, &slot_context, hook_turn)
    };
    use swage_protocol::client::turn_graph::HookPoint;
    let mut turn_hooks = TurnHookAccount::default();
    let mut note = |hooks: crate::plugin::slot::TurnHooks| {
        turn_hooks.attached.extend(hooks.serving);
        turn_hooks.skipped.extend(hooks.skipped);
        hooks.attached
    };
    let inbound_plugin_hooks = note(Box::pin(hooks_at(HookPoint::MessageInbound)).await);
    let turn_start_hooks = note(Box::pin(hooks_at(HookPoint::TurnStart)).await);
    let call_hooks = note(Box::pin(hooks_at(HookPoint::ToolCall)).await);
    // From here on the turn's end reaches its `turn_end` hooks, however it
    // ends: an inbound veto included. A turn whose pass holds its end
    // leaves them to the pass.
    let turn_end_hooks = note(Box::pin(hooks_at(HookPoint::TurnEnd)).await);
    if !turn_end_hooks.is_empty() {
        crate::completion_record::turn_cost::expect_more_after_reply(prepared_turn_id);
    }
    let turn_end_hooks = PendingHooks {
        slots: turn_end_hooks,
        _costs: costs,
    };
    match &held_turn_end {
        Some(held) => held.keep(turn_end_hooks),
        None => *pending_turn_end = TurnEnd::Pending(turn_end_hooks),
    }
    // What the steps after the turn's model calls change of the calls, read
    // where the calls are dispatched.
    let model_choices = crate::turn_graph::model_call::ModelChoices::default();
    let step_turn = crate::turn_graph::steps::StepTurn {
        config: &config,
        context: &slot_context,
        topic_id,
        session_id,
        turn_id: prepared_turn_id,
        graph_revision: active_graph.revision,
        provider: &hook_provider,
        stop: Some(&plugin_stop),
        failures: step_failures.as_ref(),
    };
    let call_hook = dispatcher::call_hook_for(
        state,
        call_hooks,
        Some(session_id),
        &active_graph,
        Some(&step_turn),
        &model_choices,
    );

    // Step 6: Canonicalise inbound content before persisting any thread message.
    // Input a drained queue recorded for this turn waits for this admission:
    // each queued message passes the hooks on its own, as it would have sent
    // directly, and the turn's input is the canonical messages joined as the
    // drain joined them.
    let awaiting_admission = if reuse_persisted_input {
        record_failed_turn_on_error(
            state,
            session_id,
            prepared_turn_id,
            input_awaiting_admission(state, thread_id, prepared_turn_id).await,
        )
        .await?
    } else {
        Vec::new()
    };
    let accounts = if awaiting_admission.is_empty() {
        Vec::new()
    } else {
        record_failed_turn_on_error(
            state,
            session_id,
            prepared_turn_id,
            state
                .storage
                .turn_input_accounts(prepared_turn_id)
                .await
                .map_err(GatewayError::from),
        )
        .await?
    };
    // Each queued message is admitted on its own, as it would have been sent
    // directly. One refused while others pass takes a failed turn of its own
    // and the rest go on; when none passes, the turn ends on the last one's
    // refusal, as a refused direct message's turn does.
    let mut admitted = Vec::with_capacity(awaiting_admission.len());
    let mut refused = Vec::new();
    let mut modified_by_hooks = Vec::new();
    let mut plugin_rewrites = Vec::new();
    let mut submitted_inputs = Vec::new();
    for message in &awaiting_admission {
        let schedule_run = accounts
            .iter()
            .find(|account| account.message_id == message.id)
            .and_then(|account| account.source.schedule_run_id);
        match heap_future::build(|| {
            admit_queued_message(
                state,
                &config,
                session_id,
                &inbound_plugin_hooks,
                message,
                schedule_run,
                &cancel_token,
            )
        })
        .await
        {
            Ok(result) => {
                if message.origin == swage_storage::MessageOrigin::User {
                    submitted_inputs.push(
                        (message.content != result.canonical_content)
                            .then(|| message.content.clone()),
                    );
                }
                modified_by_hooks.extend(result.modified_by_hooks);
                plugin_rewrites.extend(result.plugin_rewrites);
                admitted.push((message.id, result.canonical_content));
            }
            Err(refusal) => refused.push((message, refusal)),
        }
    }
    let turn_refusal = if admitted.is_empty() {
        refused.pop()
    } else {
        None
    };
    let inbound = match turn_refusal {
        Some((message, refusal)) => Err((Some(message.id), refusal)),
        None if awaiting_admission.is_empty() => heap_future::build(|| {
            pass_inbound_hooks(
                state.hook_registry.as_ref(),
                &inbound_plugin_hooks,
                &content,
                &cancel_token,
            )
        })
        .await
        .map(|result| (result, Vec::new()))
        .map_err(|refusal| (None, refusal)),
        None => Ok((
            BeforeInboundDispatchResult {
                canonical_content: admitted
                    .iter()
                    .map(|(_, content)| content.as_str())
                    .collect::<Vec<_>>()
                    .join("\n\n"),
                modified_by_hooks,
                plugin_rewrites,
            },
            admitted,
        )),
    };
    if cancel_token.is_cancelled() {
        return Err(inbound_hooks::admission_cancelled());
    }
    for (message, refusal) in &refused {
        if let Some(refused_turn) = heap_future::build(|| {
            turn_release::refuse_queued_message(state, session_id, message, refusal, &cancel_token)
        })
        .await?
        {
            tell_turn_end(
                state,
                session_id,
                refused_turn,
                Some(Arc::clone(&active_graph)),
                workflow_run_id,
            )
            .await;
        }
    }
    let (before_inbound, admitted) = match inbound {
        Ok(inbound) => inbound,
        Err((_, InboundRefusal::Refused(error))) => {
            record_failed_state(state, session_id, prepared_turn_id, &error.to_string()).await?;
            return Err(error);
        }
        // A veto fails the turn and leaves an account in place of the
        // message, which is not kept: a queued message recorded for the turn
        // is removed, as a vetoed direct message is never recorded.
        Err((_, InboundRefusal::Vetoed(refusal))) => {
            *unrecorded_input = None;
            let sent_direct = awaiting_admission.is_empty().then_some(client_id).flatten();
            record_inbound_refusal(
                state,
                session_id,
                prepared_turn_id,
                &refusal.to_string(),
                sent_direct,
            )
            .await?;
            return Err(refusal);
        }
    };
    // The skills a message named join the turn that carries it, once its
    // admission has let it through: a message that waited is activated
    // here and not when it was sent, and a refused one activates nothing.
    let skill_names = if awaiting_admission.is_empty() {
        skill_names
    } else {
        admitted_skill_names(accounts, &admitted)
    };
    let activations = record_failed_turn_on_error(
        state,
        session_id,
        prepared_turn_id,
        heap_future::build(|| {
            crate::websocket::activate_named_skills(state, session_id, &skill_names)
        })
        .await,
    )
    .await?;
    for event in activations {
        let _ = ws_tx.send(event);
    }
    let active_skills = record_failed_turn_on_error(
        state,
        session_id,
        prepared_turn_id,
        load_active_skills_for_agent(
            state,
            session_id,
            &scope,
            &session.agent_id,
            Some(swage_root),
            &config.declared_skills,
            composition.skills.as_deref().unwrap_or_default(),
        )
        .await
        .map_err(GatewayError::ConfigError),
    )
    .await?;
    let retry_of = if let Some(attempt) = retry_of {
        let queued = awaiting_admission
            .first()
            .map(|message| message_attachments(&message.attachments))
            .transpose()?;
        retry_source(
            state.storage.as_ref(),
            thread_id,
            attempt,
            &content,
            queued.as_deref().unwrap_or(&attachments),
        )
        .await?
    } else {
        None
    };
    if !before_inbound.plugin_rewrites.is_empty() {
        let rewrites = before_inbound
            .plugin_rewrites
            .iter()
            .cloned()
            .map(|rewrite| rewrite.into_audit_event(session_id, prepared_turn_id))
            .collect();
        inbound_hooks::admission_write(&cancel_token, state.storage.create_audit_events(rewrites))
            .await?;
    }
    if retry_of.is_some() || !before_inbound.modified_by_hooks.is_empty() {
        if awaiting_admission.is_empty() && origin == swage_storage::MessageOrigin::User {
            submitted_inputs
                .push((content != before_inbound.canonical_content).then(|| content.clone()));
        }
        inbound_hooks::admission_write(
            &cancel_token,
            state.storage.update_inbound_audit(
                prepared_turn_id,
                &InboundAudit {
                    retry_of,
                    canonical_input: before_inbound.canonical_content.clone(),
                    modified_by_hooks: before_inbound.modified_by_hooks.clone(),
                    submitted_inputs,
                },
            ),
        )
        .await?;
    }

    if !admitted.is_empty() {
        // Inbound hooks may have waited while the person stopped a helper.
        let goes_on = resume_from.is_some();
        if goes_on && crate::resumption::end_if_stopped(state, session_id, prepared_turn_id).await?
        {
            return Err(inbound_hooks::admission_cancelled());
        }
        let admitted_ids: Vec<Uuid> = admitted.iter().map(|(id, _)| *id).collect();
        let settled = inbound_hooks::admission_write(
            &cancel_token,
            state.storage.settle_queued_input(
                prepared_turn_id,
                swage_storage::QueuedInputAdmission::Admitted(admitted),
            ),
        )
        .await;
        if let Err(error) = settled {
            // The store looks again as it admits, and refuses work stopped
            // since the look above.
            if goes_on
                && crate::resumption::end_if_stopped(state, session_id, prepared_turn_id).await?
            {
                return Err(inbound_hooks::admission_cancelled());
            }
            return Err(error);
        }
        // The views show each queued row as it was sent; one the conversation
        // now records differently — the hooks rewrote it, or storage masked
        // it — is announced as stored, as a direct message's view shows it.
        for message_id in admitted_ids {
            let sent = awaiting_admission
                .iter()
                .find(|message| message.id == message_id);
            let stored = match state.storage.get_message(message_id).await {
                Ok(stored) => stored,
                Err(error) => {
                    tracing::warn!(%error, %message_id, "an admitted queued message could not be read back");
                    continue;
                }
            };
            if let (Some(sent), Some(stored)) = (sent, stored)
                && stored.content != sent.content
                && let Err(error) = heap_future::build(|| {
                    turn_release::announce_recorded_message(state, session_id, stored)
                })
                .await
            {
                tracing::warn!(%error, %prepared_turn_id, "a rewritten queued message could not be announced");
            }
        }
    }
    let mut resumed = None;
    // A drained batch runs as the inputs admission let through: attended
    // when one of them is, whatever a neighbour refused at admission was.
    if reuse_persisted_input
        && let Some(sources) = state
            .storage
            .admitted_queued_sources(prepared_turn_id)
            .await?
    {
        attendance = if sources.iter().any(|source| source.attended) {
            TurnAttendance::Attended
        } else {
            TurnAttendance::Unattended
        };
        validate_attendance_root(attendance)?;
        let at = std::time::Instant::now();
        resumed = crate::question::validity::for_resumed_turn(
            state,
            session_id,
            prepared_turn_id,
            &sources,
        )
        .await?
        .map(|resource| access::Taken::resumed(resource, at));
    }
    if !reuse_persisted_input {
        let recorded = inbound_hooks::admission_write(
            &cancel_token,
            state.storage.append_message(AppendMessage {
                client_id,
                thread_id,
                attachments: attachment_records(&attachments),
                turn_id: Some(prepared_turn_id),
                role: Role::User,
                origin,
                delivered: false,
                content: before_inbound.canonical_content.clone(),
                agent_id: session.agent_id.clone(),
            }),
        )
        .await?;
        // Notify the session once the request and its attachments are durable,
        // including requests that already have an optimistic row.
        let publish_session_request = origin == swage_storage::MessageOrigin::User;
        let mut view = crate::service::message_view(
            recorded,
            crate::service::pending_turn_state(),
            Vec::new(),
        )?;
        if content != before_inbound.canonical_content {
            view.submitted_content = Some(content.clone());
        }
        if publish_session_request {
            let _ = ws_tx.send(ServerEvent::RequestRecorded {
                session_id,
                message: view,
            });
            crate::service::announce_session_updated(&state.broadcast, session_id);
        } else {
            crate::service::announce_appended_message(state, session_id, view);
        }
    }

    state.turn_followers.started(
        prepared_turn_id,
        if output_schema_override.is_some()
            || config.output.schema.is_some()
            || state.hook_registry.is_some()
        {
            crate::websocket::turn_follow::FollowedReply::MayBeReplaced
        } else {
            crate::websocket::turn_follow::FollowedReply::AsWritten
        },
    );

    Box::pin(crate::plugin::slot::observe(
        &turn_start_hooks,
        "turn_start",
        serde_json::json!({ "sessionId": session_id, "turnId": prepared_turn_id }),
    ))
    .await;

    if let Some(error) = discovery_failure {
        let error = AgentError::ProviderFailed(error);
        return heap_future::build(|| {
            end_before_runtime(
                state,
                session_id,
                prepared_turn_id,
                &config,
                &error,
                &ws_tx,
                !reuse_persisted_input,
                prepared_turn_slot,
                held,
                pending_turn_end,
            )
        })
        .await;
    }

    // A placed worker works in the directory it was given, whatever becomes
    // of the topic's folders.
    if tool_root.source != ToolRootSource::WorkerPlacement {
        record_failed_turn_on_error(
            state,
            session_id,
            prepared_turn_id,
            heap_future::build(|| {
                missing_workspaces::tell_missing_workspaces(
                    state,
                    &session,
                    thread_id,
                    &workspace_policy.missing,
                )
            })
            .await,
        )
        .await?;
    }

    // Step 7: Deliver detached delegations' results still waiting for this
    // thread (turn/detached_delivery.rs).
    // A storage failure here fails the turn — with the same explicit cleanup
    // as the surrounding error paths, so the thread is not left guarded by a
    // stale Pending turn.
    let delivery_result = heap_future::build(|| {
        deliver_detached_results(
            state,
            session_id,
            &session.agent_id,
            thread_id,
            DeliveryPoint::Turn(prepared_turn_id),
        )
    })
    .await;
    if let Err(error) = delivery_result {
        record_failed_state(state, session_id, prepared_turn_id, &error.to_string()).await?;
        return Err(error);
    }

    // Steps 8–9: Assemble context via the swage-context assembly engine.
    // Loads thread history and constructs the typed elements used by the
    // selected assembly.
    // Runs fail-open assembly: custom JavaScript configs when configured, built-in
    // default otherwise. The LLM provider is passed for two-phase compaction.

    let context_choices = match select_context_assembly(
        state,
        &config,
        session_id,
        prepared_turn_id,
        composition.assembly.as_deref(),
    )
    .await
    {
        Ok(context_choices) => context_choices,
        Err(error) => {
            record_failed_state(state, session_id, prepared_turn_id, &error.to_string()).await?;
            return Err(error);
        }
    };
    let assembly_name = context_choices.assembly_name;
    let mut session_variables: std::collections::BTreeMap<String, String> =
        record_failed_turn_on_error(
            state,
            session_id,
            prepared_turn_id,
            state
                .storage
                .list_session_variables(session_id)
                .await
                .map_err(GatewayError::from),
        )
        .await?
        .into_iter()
        .map(|variable| (variable.name, variable.value))
        .collect();
    session_variables.extend(composition.variables.clone().unwrap_or_default());

    // The agent's configuration is settled before context is assembled: the
    // standing text (orientation, memory) asks which tools this turn will offer.
    let schedule_id = record_failed_turn_on_error(
        state,
        session_id,
        prepared_turn_id,
        crate::work_behind::schedule_of_turn(state, prepared_turn_id, work.behind.schedule_id)
            .await,
    )
    .await?;
    // A worker normally keeps its dispatch on the workflow run. Questions
    // and further hand-offs know the particular turn that asked.
    if workflow_run_id.is_some() && schedule_id.is_some() {
        record_failed_turn_on_error(
            state,
            session_id,
            prepared_turn_id,
            crate::work_behind::keep(
                state,
                Some(session_id),
                crate::work_behind::TURN,
                prepared_turn_id,
                &work.behind,
            )
            .await,
        )
        .await?;
    }
    let place = crate::question::session_question_place(&session, &topic, schedule_id);
    let remembered_answers = crate::question::SessionAnswers::load_at(state, &place)
        .await
        .within(handed_on.as_ref());
    append_remembered_write_locations(
        &mut allowed_paths,
        &remembered_answers,
        session.metadata.as_ref(),
    );
    let withdrawable_paths = configuration::withdrawable_paths(&tool_root, &allowed_paths);
    let mut agent_config = build_agent_config_with_workspace(
        session.agent_id.clone(),
        &config,
        output_schema_override,
        &tool_root,
        allowed_paths,
    );
    agent_config.withdrawable_paths = withdrawable_paths;
    let output_directory = configuration::session_tool_output_directory(
        &state.config_root,
        &scope,
        session.id,
        session.metadata.as_ref(),
    );
    agent_config.closing_account_request = closing_account_request.to_owned();
    if let Some(model) = config.models.default_model() {
        agent_config.reasoning_replay =
            configuration::turn_reasoning_replay(&config, model, drawn_reasoning_replay);
    }
    agent_config.recent_result_images =
        configuration::turn_recent_result_images(&config, drawn_recent_result_images);
    agent_config.reads_images = configuration::turn_reads_images(&config);
    agent_config.delivered_material_frame = delivered_material_frame.clone();
    agent_config.tool_output_directory = Some(output_directory);
    if !task_defines_output_retries && let Some(max_retries) = max_output_retries_override {
        agent_config.max_output_retries = max_retries;
    }
    agent_config.approval_prompts_enabled = attendance == TurnAttendance::Attended;
    agent_config.question_place = place;
    agent_config.remembered_answers = remembered_answers.subjects();
    if worker_placement_metadata_present(session.metadata.as_ref()) {
        // A placed worker's directory is its whole filesystem authority, so
        // it takes no location the session was allowed.
        agent_config.remembered_answers.retain(|subject| {
            subject.kind() != swage_protocol::client::question::QuestionKind::Location
        });
    }
    let mut tool_surface = heap_future::build(|| {
        dispatcher::session_tool_surface(
            state,
            &config,
            &agent_config.agent_id,
            is_person_conversation(&session.origin),
            session.metadata.as_ref(),
            Some(topic_id),
            Some(CompletionAttribution {
                session_id,
                turn_id: Some(prepared_turn_id),
            }),
            conversation_position,
            &remembered_answers,
            Some(browser),
            judge,
        )
    })
    .await;
    tool_surface.resumed = resumed;
    tool_surface.skill_files.set_active(&active_skills);
    let skill_files = tool_surface.skill_files.clone();
    let offered_tools = dispatcher::turn_offered_tools(
        state,
        &config,
        &agent_config,
        &tool_surface.registry,
        tool_surface.device.as_ref(),
        &remembered_answers,
    );
    let replay_retrieval = swage_core::ReplayRetrieval::with_read_tool(
        offered_tools.offers_grant("reference_read", "tool_result_read"),
    );
    let standing_opening = match context_choices.opening {
        opening::OpeningPolicy::KeptAsFirstSent => {
            record_failed_turn_on_error(
                state,
                session_id,
                prepared_turn_id,
                opening::standing_opening(state, thread_id)
                    .await
                    .map_err(GatewayError::from),
            )
            .await?
        }
        opening::OpeningPolicy::BuiltEachTurn => None,
    };
    let mut history = record_failed_turn_on_error(
        state,
        session_id,
        prepared_turn_id,
        heap_future::build(|| {
            history::rebuild_history_under_opening(
                state,
                thread_id,
                replay_retrieval,
                &delivered_material_frame,
                prepared_turn_id,
                standing_opening.as_ref(),
            )
        })
        .await,
    )
    .await?
    .keep_reasoning_sent_back(&config, agent_config.reasoning_replay);
    let memory_index = if session_carries_memory(&session) {
        Some(
            crate::memory::load_memory_index(swage_root, &scope)
                .await
                .into_element(swage_context::memory::MemoryReach::for_tools(|name| {
                    offered_tools.is_offered(name)
                })),
        )
    } else {
        None
    };
    let reference_materials = crate::material::load_reference_materials(
        &state.storage,
        session_id,
        &topic,
        swage_context::materials::MaterialReach::for_tools(
            offered_tools.offers_grant("reference_read", "material_read"),
        ),
        context_choices.material_quoting,
    )
    .await;

    // Orientation describes what commands can actually reach. A sandbox
    // request alone cannot tell us whether this turn will run isolated.
    let settled = heap_future::build(|| {
        settle_turn_dispatcher(
            state,
            DispatcherSettlement {
                admission: Arc::clone(&admission),
                tool_surface,
                config: &config,
                agent_config: &agent_config,
                session_metadata: session.metadata.as_ref(),
                topic_id,
                active_workspace_attachment_id: session.active_workspace_attachment_id,
                ws_tx: &ws_tx,
                session_id,
                prepared_turn_id,
                agent_id: &session.agent_id,
                attendance,
                cancel_token: &cancel_token,
                call_hook,
                handed_on,
            },
        )
    })
    .await;
    // A turn that may not run gives the session's plugins nowhere to keep a
    // process either.
    if !matches!(settled, Ok(SettledDispatcher::Ready(_))) {
        state.plugins.stop_kept(session_id);
    }
    let mut dispatcher_build = match settled? {
        SettledDispatcher::Ready(build) => *build,
        SettledDispatcher::Ended => return Ok(()),
    };
    let offered_tools = if runtime_launch::tools_withheld(&config).is_some() {
        offered_tools
    } else {
        dispatcher_build.dispatcher.offered()
    };
    let sandbox_guard = dispatcher_build.sandbox_guard;
    // An admitted workflow call may retry the same task on a different
    // model. Attach waiting posts to the request it will send, once its
    // own tool offer is known. Keep them out of the stored task so a
    // failed attempt cannot replay a stale delivery or stale tool hints.
    let mut user_message = before_inbound.canonical_content.clone();
    if workflow_run_id.is_some() && agent_call_scope.is_some() {
        let tools = runtime_launch::tools_withheld(&config)
            .is_none()
            .then_some(&dispatcher_build.dispatcher);
        match Box::pin(crate::workflow::board_posts(state, session_id, tools)).await {
            Ok(posts) => {
                for (turn, prefix) in posts.earlier {
                    if let Some(&index) = history.inputs.get(&turn) {
                        history.prefix_request(index, &prefix);
                    }
                }
                if let Some(prefix) = posts.waiting {
                    if let Some(index) = history.tell_on {
                        history.prefix_request(index, &prefix);
                    }
                    user_message.insert_str(0, &prefix);
                }
            }
            Err(error) => {
                shutdown_sandbox_guard(&sandbox_guard, "board delivery failed").await;
                record_failed_state(state, session_id, prepared_turn_id, &error.to_string())
                    .await?;
                return Err(error);
            }
        }
    }
    let reach = dispatcher_build.reach;
    let access = dispatcher_build.access;
    let mut environment =
        build_session_environment(&topic, &tool_root, &session, &workspace_policy);
    environment.sandboxed_ssh =
        SandboxedSsh::status_for(dispatcher_build.ssh.as_ref(), &offered_tools).await;
    let available_skills = available_skills_for_agent(
        &scope,
        &session.agent_id,
        Some(swage_root),
        &state.skill_switches.current(),
    );

    let operator_guidance = operator_guidance_rules(Some(swage_root), &workspace_policy);
    let hierarchy = configuration_hierarchy(swage_root, &scope, Some(&session.agent_id));

    let tokeniser = assembly_tokeniser(&config);
    let listing;
    (dispatcher_build.dispatcher, listing) = discovery::prepare(
        dispatcher_build.dispatcher,
        context_choices.offer,
        &config,
        standing_opening.as_ref(),
        &available_skills,
        &tokeniser,
    )
    .await;
    let lent = opening::lent(&workspace_policy, reference_materials.as_ref());
    let elements = build_assembly_elements(
        &config.instructions,
        &config.instruction_sources,
        operator_guidance,
        active_skills.clone(),
        memory_index,
        reference_materials,
        environment,
        available_skills,
        listing,
        offered_tools,
        config.tools_without_effect.clone(),
        config.default_model_id(),
        context_choices.working_norms_scaffold,
        &hierarchy,
        composition.elements.as_deref(),
    );
    let settled = opening::settle(
        state,
        opening::OpeningTurn {
            thread_id,
            turn_id: prepared_turn_id,
            policy: context_choices.opening,
            config: &config,
            variables: &session_variables,
            dispatcher: Some(&dispatcher_build.dispatcher),
            lent,
        },
        standing_opening,
        elements,
        history,
    )
    .await;
    let mut opening = match settled {
        Ok(settled) => settled,
        Err(error) => {
            shutdown_sandbox_guard(&sandbox_guard, "context preparation failed").await;
            record_failed_state(state, session_id, prepared_turn_id, &error.to_string()).await?;
            return Err(error.into());
        }
    };

    let mut context_program = heap_future::build(|| {
        ContextProgram::select(
            state,
            AssemblySettings {
                config: &config,
                name: &assembly_name,
                variables: &session_variables,
                tokeniser: &tokeniser,
                swage_root,
                scope: &scope,
                agent_id: &session.agent_id,
            },
            &active_graph,
            &slot_context,
            topic_id,
            CompletionAttribution {
                session_id,
                turn_id: Some(prepared_turn_id),
            },
        )
    })
    .await
    .serving(state, &active_graph, &step_turn);
    let output = match opening.assemble(&mut context_program).await {
        Ok(output) => output,
        Err(reason) => {
            let error = AgentError::RequiredStepFailed(reason);
            shutdown_sandbox_guard(&sandbox_guard, "context preparation failed").await;
            return heap_future::build(|| {
                end_before_runtime(
                    state,
                    session_id,
                    prepared_turn_id,
                    &config,
                    &error,
                    &ws_tx,
                    !reuse_persisted_input,
                    prepared_turn_slot,
                    held,
                    pending_turn_end,
                )
            })
            .await;
        }
    };
    let preparation = succession::apply_succession(
        succession::SuccessionTurn {
            state,
            graph: &active_graph,
            config: &config,
            context: &slot_context,
            topic_id,
            session_id,
            turn_id: prepared_turn_id,
            diagnosis_thread: Some(thread_id),
            focus: compaction_focus.as_deref(),
            variables: &session_variables,
            tokeniser: &tokeniser,
            stop: Some(&plugin_stop),
            failures: step_failures.as_ref(),
        },
        std::mem::take(&mut opening.successor),
        output,
        &mut context_program,
    );
    let succession::SuccessionOutcome {
        output,
        account: succession_record,
        compaction_summariser,
    } = match Box::pin(swage_provider::withdrawal::within(
        provider_withdrawal.clone(),
        preparation,
    ))
    .await
    {
        Ok(outcome) => outcome,
        Err(reason) => {
            shutdown_sandbox_guard(&sandbox_guard, "context preparation failed").await;
            return heap_future::build(|| {
                end_before_runtime(
                    state,
                    session_id,
                    prepared_turn_id,
                    &config,
                    &reason,
                    &ws_tx,
                    !reuse_persisted_input,
                    prepared_turn_slot,
                    held,
                    pending_turn_end,
                )
            })
            .await;
        }
    };
    let (assembled_messages, mut assembly_report) = (output.messages, output.report);
    let opened = match opening
        .record(
            state,
            summary_took_over(&assembly_report.compaction_applied),
            (&assembly_report, &assembled_messages),
        )
        .await
    {
        Ok(opened) => opened,
        Err(error) => {
            shutdown_sandbox_guard(&sandbox_guard, "context preparation failed").await;
            record_failed_state(state, session_id, prepared_turn_id, &error.to_string()).await?;
            return Err(error.into());
        }
    };
    skill_files.set_carried(&active_skills, &assembled_messages);
    // A context program or a step can leave a skill out of the context.
    assembly_report.loaded_skills =
        swage_context::skills::loaded_skills(&active_skills, &assembled_messages);
    assembly_report.opening = opened.account;
    heap_future::build(|| redact_report_texts(state, &mut assembly_report)).await;
    assembly_report.tool_scope = Some(swage_protocol::client::context::ToolScope {
        effective_root: tool_root.path.clone(),
    });
    // The revision the turn ran under and what actually served each slot
    // and point: a filler the revision names and a fallback the turn took
    // are both here, so the record is of the turn, not of the declaration.
    assembly_report.turn_graph = Some(TurnGraphAccount {
        revision: active_graph.revision,
        context_program: context_program.account,
        succession: succession_record,
        hooks: turn_hooks,
        steps: active_graph.graph.added_steps(),
        branches: active_graph
            .graph
            .branches
            .iter()
            .map(|branch| branch.id.clone())
            .collect(),
    });

    tracing::debug!(
        total_tokens = assembly_report.total_tokens,
        elements = assembly_report.elements.len(),
        "context assembled"
    );

    // Serialise the assembly report for deferred emission.
    // The ContextAssembled event and snapshot persistence require a turn_id,
    // which is not available until the agent creates the Turn record and emits
    // TurnStarted. We prepare the report now and emit it in the event loop.
    let mut report_json = serde_json::to_value(&assembly_report).unwrap_or_else(|e| {
        tracing::warn!(error = %e, "failed to serialise assembly report");
        serde_json::json!({ "error": "serialisation failed" })
    });
    if let Some((effective_model_id, effective_model)) =
        resolve_model_catalogue_entry(&config.models, &config.models.default)
    {
        record_effective_model_snapshot(
            &mut report_json,
            effective_model_id,
            effective_model,
            effective_model_source,
        );
    }

    let mut dispatcher = dispatcher_build.dispatcher;
    if let Some(definitions) = opened.definitions {
        dispatcher = dispatcher.with_sent_definitions(definitions);
    }
    // What the turn's tools may do, as its dispatcher decides their calls,
    // in both the stored report and the one the live event carries.
    let mut effective_tool_permissions = dispatcher_build.rule_sources.record(&dispatcher);
    assembly_report.tool_definitions =
        tool_definition_sizes(&dispatcher.tool_definitions(), &tokeniser);
    effective_tool_permissions.sent = Some(sent_names(&assembly_report.tool_definitions));
    report_json["effective_tool_permissions"] =
        serde_json::to_value(&effective_tool_permissions)
            .map_err(|error| GatewayError::ConfigError(error.to_string()))?;
    assembly_report.effective_tool_permissions = Some(effective_tool_permissions);
    report_json["tool_definitions"] = serde_json::to_value(&assembly_report.tool_definitions)
        .map_err(|error| GatewayError::ConfigError(error.to_string()))?;

    // Step 10: Both runtimes emit AgentEvents into the same projection loop.
    let (event_tx, event_rx) = mpsc::unbounded_channel::<AgentEvent>();
    let activity_tracker = state.activity_tracker.clone();
    let pricing_config = state.active_config().runtime.pricing.clone();
    let requested_effort = requested_effort(
        effort_override,
        session.metadata.as_ref(),
        selected_model_id.as_deref(),
        &config,
    )?;
    let model_name = config.default_model_id().to_string();
    let failure_wording = projection::TurnFailureWording::for_config(&config);
    let model_call_steps = crate::turn_graph::model_call::ModelCallSite::for_turn(
        state,
        &active_graph,
        &step_turn,
        &model_choices,
        agent_config
            .tool_output_directory
            .as_deref()
            .unwrap_or(&agent_config.working_directory),
    );
    // A new task for a worker, a channel or a schedule must not inherit a
    // person's correction. A plugin that admits messages at turn opening
    // also needs that boundary for vetoes, rewrites and their audit.
    let is_direct_conversation = matches!(session.origin, swage_storage::SessionOrigin::Direct);
    let corrections = if attendance == TurnAttendance::Attended
        && (origin == swage_storage::MessageOrigin::User
            || (origin == swage_storage::MessageOrigin::Delegation && is_direct_conversation))
        && workflow_run_id.is_none()
        && inbound_plugin_hooks.is_empty()
    {
        steering::Corrections::for_turn(state, &config, &ws_tx)
    } else {
        None
    };
    let helper_results = steering::HelperResults::for_turn(
        state,
        &config,
        session.agent_id.clone(),
        agent_config.delivered_material_frame.clone(),
        Some(ws_tx.clone()),
    );
    // Schedules, workflow workers, and delegated children return one answer to
    // their caller; hold the turn open until any helpers they launched finish.
    let settles_own_helpers = !is_direct_conversation
        || origin == swage_storage::MessageOrigin::Schedule
        || workflow_run_id.is_some()
        || crate::resumption::goes_on_for_a_schedule(state, prepared_turn_id).await?;
    let pending_helpers: Option<Arc<dyn swage_agent::delegation::PendingHelpers>> =
        settles_own_helpers
            .then(|| steering::PendingTurnHelpers::new(Arc::clone(&helper_results)) as _);
    let agent_handle = heap_future::build(|| {
        launch_turn_runtime(
            state,
            RuntimeLaunch {
                corrections: corrections.clone(),
                helper_results: Arc::clone(&helper_results),
                pending_helpers,
                config: &config,
                session_id,
                thread_id,
                prepared_turn_id,
                topic_id,
                model_name: &model_name,
                failure_wording: &failure_wording,
                requested_effort,
                agent_call_scope,
                sandbox_guard: &sandbox_guard,
                reach,
                access,
                report_json: &mut report_json,
                ws_tx: &ws_tx,
                user_message,
                assembled_messages,
                compaction_summariser,
                standing_changes: opened.standing_changes,
                model_call_steps,
                step_failures,
                agent_config,
                dispatcher,
                compaction_focus,
                event_tx,
                cancel_token,
                provider_withdrawal,
                admission: Arc::clone(&admission),
            },
        )
    })
    .await?;

    // Step 11: Join the runtime and project its events to the client and the record.
    let (
        ProjectedTurn {
            turn_id,
            mut record_integrity_lost,
        },
        agent_result,
    ) = heap_future::build(|| {
        project_agent_events(
            state,
            TurnProjection {
                corrections,
                helper_results: Some(helper_results),
                session_id,
                workflow_run_id,
                prepared_turn_id,
                report: TurnReport::new(report_json),
                assembly_report: &assembly_report,
                ws_tx: &ws_tx,
                activity_tracker: &activity_tracker,
                pricing_config: &pricing_config,
                initial_model: (pin_default_model && config.models.default_model().is_some())
                    .then_some(config.models.default.as_str()),
                model_name: &model_name,
                failure_wording: &failure_wording,
                workflow_observer: workflow_observer.as_ref(),
            },
            event_rx,
            agent_handle,
        )
    })
    .await;

    let mut terminal_account = None;
    let cancelled = matches!(&agent_result, Ok(Err(AgentError::Cancelled)));
    let mut escaped_error = None;
    match agent_result {
        Ok(Ok(_outbound)) => {}
        Ok(Err(AgentError::ProviderRefused)) => {
            terminal_account = Some(
                "The model refused this request. You can amend your request in the message box or retry it.".to_owned(),
            );
        }
        Ok(Err(AgentError::ProviderFailed(swage_core::ProviderError::ProviderAnomaly(
            message,
        )))) => {
            terminal_account = Some(format!(
                "The provider could not complete this response: {message}. You can amend your request in the message box or retry it."
            ));
        }
        Ok(Err(AgentError::Cancelled)) => {
            let ending_turn_id = turn_id.unwrap_or(prepared_turn_id);
            if state.is_restart_completing_turn(ending_turn_id) {
                let _ = ws_tx.send(ServerEvent::TurnComplete {
                    turn_id: ending_turn_id,
                    incomplete_reason: None,
                    input_tokens: None,
                    output_tokens: None,
                    cost_microcents: None,
                    structured_output: None,
                });
            } else {
                // A shutdown records interruption before waking the same token
                // used by Stop. The turn's recorded outcome decides what to send.
                let interrupted_by_shutdown = state
                    .turn_shutdown_started
                    .load(std::sync::atomic::Ordering::Acquire)
                    && state
                        .storage
                        .get_turn(ending_turn_id)
                        .await
                        .is_ok_and(|turn| {
                            turn.is_some_and(|turn| turn.state == TurnState::Interrupted)
                        });
                if interrupted_by_shutdown {
                    let message = crate::shutdown::TURN_SHUTDOWN_REASON;
                    if let Some(reason) = projection::record_failure_explanation(
                        state,
                        session_id,
                        ending_turn_id,
                        message,
                    )
                    .await
                    {
                        record_integrity_lost.get_or_insert(reason);
                    }
                    let _ = ws_tx.send(ServerEvent::Error {
                        code: "gateway_shutdown".to_owned(),
                        message: message.to_owned(),
                    });
                } else {
                    let _ = ws_tx.send(ServerEvent::Cancelled {
                        turn_id: ending_turn_id,
                    });
                }
            }
        }
        Ok(Err(
            error @ (AgentError::ApprovalTimedOut | AgentError::ToolQuestionTimedOut { .. }),
        )) => {
            let message = error.to_string();
            if let Some(reason) = projection::record_failure_explanation(
                state,
                session_id,
                turn_id.unwrap_or(prepared_turn_id),
                &message,
            )
            .await
            {
                record_integrity_lost.get_or_insert(reason);
            }
            let _ = ws_tx.send(ServerEvent::Error {
                code: "approval_timeout".to_string(),
                message,
            });
        }
        Ok(Err(AgentError::OutputSchemaFailed { final_reply, .. })) => {
            if let Some(observer) = workflow_observer {
                observer
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .schema_exhaustion = Some(final_reply);
            }
            if !matches!(state.storage.get_turn(turn_id.unwrap_or(prepared_turn_id)).await,
                Ok(Some(turn)) if turn.state.is_terminal())
            {
                escaped_error = Some(GatewayError::RuntimeError(
                    "output schema validation failed".into(),
                ));
            }
            // The agent already emitted AgentEvent::OutputSchemaFailed through
            // the event channel (forwarded above). Log for server visibility but
            // do not send an additional error to the client.
            tracing::info!(turn_id = ?turn_id, "output schema validation exhausted all retries");
        }
        Ok(Err(agent_err)) => {
            // The agent already sent an Error event through the channel
            // for most failure paths. Log for server-side visibility but
            // avoid double-sending to the client — the event loop already
            // forwarded the AgentEvent::Error.
            tracing::error!(error = %agent_err, "agent turn failed");
            // An error that escaped the agent before it ended the turn — a
            // storage write that failed, say — is the turn's cause when the
            // hand-off fails it.
            let id = turn_id.unwrap_or(prepared_turn_id);
            if !matches!(state.storage.get_turn(id).await, Ok(Some(turn)) if turn.state.is_terminal())
            {
                escaped_error = Some(GatewayError::RuntimeError(agent_err.to_string()));
            }
        }
        Err(join_err) => {
            tracing::error!(error = %join_err, "agent task panicked");
            let message = agent_task_failure_message(join_err);
            let failed_turn_id = turn_id.unwrap_or(prepared_turn_id);
            // The agent never reached its own ending, so the turn is ended
            // here; a turn the agent had already ended keeps that ending.
            match record_failed_state(state, session_id, failed_turn_id, &message).await {
                Ok(TurnState::Failed) => {
                    let _ = ws_tx.send(ServerEvent::Error {
                        code: "internal_error".into(),
                        message,
                    });
                }
                Ok(_) => {}
                Err(error) => {
                    tracing::error!(%error, %failed_turn_id, "failed to record the turn's panic");
                    escaped_error = Some(GatewayError::RuntimeError(message));
                }
            }
        }
    }

    let final_turn_id = turn_id.unwrap_or(prepared_turn_id);
    if let Some(content) = terminal_account
        && let Err(error) = turn_release::await_ending(
            session_id,
            final_turn_id,
            "recording the terminal account",
            heap_future::build(|| {
                crate::service::append_platform_message(
                    state,
                    crate::service::PlatformMessage {
                        session_id,
                        thread_id,
                        turn_id: Some(final_turn_id),
                        agent_id: session.agent_id.clone(),
                        origin: swage_storage::MessageOrigin::Platform,
                        content,
                    },
                )
            }),
        )
        .await
    {
        tracing::error!(%error, %final_turn_id, "failed to record the turn's terminal account");
        let _ = record_durability::record_reconstruction_gap(
            state.storage.as_ref(),
            Some(session_id),
            final_turn_id,
            "terminal_account",
            &error,
        )
        .await;
        record_integrity_lost
            .get_or_insert(format!("terminal account could not be persisted: {error}"));
    }

    // For non-direct sessions (schedules, workflow workers, delegated
    // children), attach any still-unclaimed detached results to this turn's
    // reply. For direct conversations, leave any result that arrived after the
    // last model request for `turn_release::finish_handoff` to wake a new turn
    // (or record quietly if the turn was stopped).
    if !is_direct_conversation
        && let Err(error) = turn_release::await_ending(
            session_id,
            final_turn_id,
            "delivering detached results",
            heap_future::build(|| {
                deliver_detached_results(
                    state,
                    session_id,
                    &session.agent_id,
                    thread_id,
                    DeliveryPoint::Turn(final_turn_id),
                )
            }),
        )
        .await
    {
        tracing::warn!(%error, %session_id, "detached results that ended during the turn could not be delivered with its reply; the next turn delivers them");
    }

    // The durability contract's escalation (record_durability.rs): a turn
    // whose record is known-incomplete must not end looking auditable.
    // force_turn_failure, not update_turn_state: the agent has usually
    // already marked the turn Completed, and the ordinary write's
    // first-terminal-wins guard would silently no-op — this transition is
    // the guard's one sanctioned override. A stopped turn keeps cancellation;
    // record loss is still retained and reported separately. The state write may itself fail
    // on the same broken store — then the log and the client error are the
    // loudest surfaces left.
    if let Some(reason) = record_integrity_lost {
        tracing::error!(turn_id = ?turn_id, %reason, "turn record integrity lost");
        let message = format!("The turn's audit record is incomplete: {reason}");
        // A person's Stop keeps Cancelled; a shutdown whose own ending failed
        // to land fails the turn so it is never read as a clean interruption
        // without the reply it lost.
        let keep_stopped_state = cancelled
            && (state.turn_interruption.get().is_none()
                || state
                    .storage
                    .get_turn(final_turn_id)
                    .await
                    .ok()
                    .flatten()
                    .is_some_and(|turn| turn.state.is_terminal()));
        if keep_stopped_state {
            projection::record_failure_explanation(state, session_id, final_turn_id, &message)
                .await;
        } else if let Err(error) = turn_release::await_ending(
            session_id,
            final_turn_id,
            "recording audit failure",
            state.storage.force_turn_failure(final_turn_id, &message),
        )
        .await
        {
            tracing::error!(error = %error, "failed to mark record-degraded turn as failed");
        }
        let _ = ws_tx.send(ServerEvent::Error {
            code: "turn_record_lost".to_string(),
            message,
        });
    }

    if let Some(guard) = &sandbox_guard
        && let Err(error) = turn_release::await_ending(
            session_id,
            final_turn_id,
            "stopping the sandbox",
            guard.shutdown(),
        )
        .await
    {
        tracing::warn!(error = %error, "failed to shut down turn sandbox");
    }

    if let Some(error) = escaped_error {
        return Err(error);
    }
    // The state is read back from the turn's row — a reconstructive read
    // (record durability contract): a row that cannot be read is a
    // recorded gap.
    let final_state = match turn_release::await_ending(
        session_id,
        final_turn_id,
        "reading the final state",
        state.storage.get_turn(final_turn_id),
    )
    .await
    {
        Ok(Some(turn)) => turn.state,
        unreadable => {
            let reason = match unreadable {
                Ok(_) => format!("turn {final_turn_id} has no record at its ending"),
                Err(error) => error.to_string(),
            };
            if let Err(gap_error) = crate::record_durability::record_reconstruction_gap(
                state.storage.as_ref(),
                Some(session_id),
                final_turn_id,
                "final turn state",
                &reason,
            )
            .await
            {
                tracing::error!(turn_id = %final_turn_id, %reason, error = %gap_error, "the final-state read and its gap record both failed");
            }
            return Err(GatewayError::RuntimeError(reason));
        }
    };
    if final_state == TurnState::Cancelled
        && admission.stopped_by() == Some(crate::session_authority::AuthorityChange::Permissions)
    {
        turn_release::record_permission_stop(state, session_id, final_turn_id, None).await;
    }
    heap_future::build(|| {
        finish_ended_turn(
            state,
            session_id,
            final_turn_id,
            final_state,
            !reuse_persisted_input,
            prepared_turn_slot,
            held,
            pending_turn_end,
        )
    })
    .await;
    Ok(())
}

/// End a turn whose reply depends on a step that failed before the runtime
/// started (around context assembly or succession), as a turn that ends on
/// its own does.
#[allow(clippy::too_many_arguments)]
async fn end_before_runtime(
    state: &AppState,
    session_id: Uuid,
    turn_id: Uuid,
    config: &swage_config::ResolvedConfig,
    error: &AgentError,
    events: &mpsc::UnboundedSender<ServerEvent>,
    announce_request_with_reply: bool,
    prepared_turn_slot: &mut Option<Uuid>,
    held: &mut Option<ownership::OwnedTurn>,
    turn_end_hooks: &mut TurnEnd,
) -> Result<(), GatewayError> {
    let final_state =
        turn_release::end_on_preparation_failure(state, session_id, turn_id, config, error, events)
            .await?;
    finish_ended_turn(
        state,
        session_id,
        turn_id,
        final_state,
        announce_request_with_reply,
        prepared_turn_slot,
        held,
        turn_end_hooks,
    )
    .await;
    Ok(())
}

/// Publish the ending of a turn that settled on its own, hand its session
/// on, and run the hooks at `turn_end` with the state it settled in.
#[allow(clippy::too_many_arguments)]
async fn finish_ended_turn(
    state: &AppState,
    session_id: Uuid,
    turn_id: Uuid,
    final_state: TurnState,
    announce_request_with_reply: bool,
    prepared_turn_slot: &mut Option<Uuid>,
    held: &mut Option<ownership::OwnedTurn>,
    turn_end_hooks: &mut TurnEnd,
) {
    // The turn's own events told the session how it ended, so the session
    // is handed on as soon as they are delivered, before the hooks at
    // `turn_end` run: the next message need not wait on them. Whatever
    // queued behind the turn drains only if nothing has taken the session
    // in the meantime (`hand_off`).
    turn_release::publish_recorded_ending(state, session_id, turn_id, announce_request_with_reply)
        .await;
    *prepared_turn_slot = None;
    let drain = match held.take() {
        Some(owner) => turn_release::hand_off(state, owner, None).await,
        None => None,
    };

    if let Some(permission) = drain {
        crate::turn_queue::spawn_drain_after(state.clone(), permission);
    }

    // The turn's end, as recorded: the hooks at `turn_end` see the state
    // the turn settled in, after every terminal write.
    if let TurnEnd::Pending(hooks) = std::mem::replace(turn_end_hooks, TurnEnd::Told) {
        observe_turn_end(&hooks.slots, session_id, turn_id, final_state).await;
    }
}

/// Cancel the active turn for a session, as the person's Stop.
///
/// Returns an error if there is no active turn to cancel, or the Stop could
/// not be saved.
pub async fn cancel_turn(state: &AppState, session_id: Uuid) -> Result<(), GatewayError> {
    match cancel_turn_for(state, session_id, STOPPED_BY_PERSON.into()).await? {
        Some(stopped) => stopped.saved(),
        None => Err(GatewayError::WebSocketError(format!(
            "no active turn for session {session_id}"
        ))),
    }
}

/// What a Stop of a conversation reached.
pub(crate) struct Stopped {
    /// The turn it was running, if any.
    pub(crate) turn: Option<Uuid>,
    /// The conversations of the helpers working beside it.
    pub(crate) helpers: Vec<Uuid>,
    /// Whether the Stop was saved, so that it also stands after a restart.
    saved: bool,
}

/// What the caller is told when a Stop reached the work but could not be saved.
pub(crate) const UNSAVED_STOP_MESSAGE: &str = "The work was stopped, but Swage could not save that it was. It keeps trying. If \
     Swage closes before then, some of the work may start again when it opens.";

impl Stopped {
    /// A Stop of `turn` alone, which its own record keeps.
    pub(crate) fn one_task(turn: Uuid, saved: bool) -> Self {
        Self {
            turn: Some(turn),
            helpers: Vec::new(),
            saved,
        }
    }

    /// What the person is told of a Stop that reached the work and could not
    /// be saved.
    pub(crate) fn saved(&self) -> Result<(), GatewayError> {
        if self.saved {
            return Ok(());
        }
        Err(GatewayError::RuntimeError(UNSAVED_STOP_MESSAGE.into()))
    }
}

/// Cancel the active turn for a session, and the helpers working beside it,
/// and name them. `reason` says who stopped them, and is what each question
/// they were waiting on is settled with. The Stop is kept with the
/// conversation, so none of that work starts it again, after a restart
/// neither, and what waits in its queue goes on waiting.
///
/// `None` where there is nothing running or waiting to stop.
pub(crate) async fn cancel_turn_for(
    state: &AppState,
    session_id: Uuid,
    reason: std::borrow::Cow<'static, str>,
) -> Result<Option<Stopped>, GatewayError> {
    let state = state.clone();
    tokio::spawn(async move {
        let at = chrono::Utc::now();
        // Kept first, so a result that comes from here on starts nothing.
        let first = record_conversation_stopped(&state, session_id, &reason, at, 1).await;
        // The turn can make no further request by the time its helpers end,
        // or it would be asked again for what the Stop did to them.
        let mut helpers = Vec::new();
        let mut turn_saved = true;
        let turn = state
            .turn_ownership
            .session(session_id)
            .stop_only_at(None, reason.clone(), at, async |turn_id| {
                turn_saved = record_turn_stop_once(&state, turn_id, &reason, at, true).await;
                helpers = state.active_helpers.stop_for_session(session_id);
            })
            .await;
        if let Some(turn_id) = turn
            && !turn_saved
        {
            keep_recording_turn_stop(&state, turn_id, reason.clone(), at, true);
        }
        if turn.is_none() {
            helpers = state.active_helpers.stop_for_session(session_id);
        }
        let mut helpers_saved = true;
        for helper in &helpers {
            helpers_saved &= stop_helper_turn(&state, helper, reason.clone(), at).await;
        }
        if !helpers.is_empty() {
            announce_active_helpers(&state, session_id);
        }
        if turn.is_none()
            && helpers.is_empty()
            && !crate::turn_queue::has_queued_input(&state, session_id).await?
        {
            return Ok(None);
        }
        let parent_saved =
            first || record_conversation_stopped(&state, session_id, &reason, at, 4).await;
        if !parent_saved {
            keep_recording_stop(&state, session_id, reason, at);
        }
        let saved = parent_saved && helpers_saved;
        match turn {
            Some(turn_id) => crate::resumption::stop_what_follows(&state, turn_id, None).await,
            None => take_out_stopped_work(&state, session_id).await,
        }
        let helpers = helpers
            .into_iter()
            .map(|helper| helper.child_session_id)
            .collect();
        Ok(Some(Stopped {
            turn,
            helpers,
            saved,
        }))
    })
    .await
    .map_err(|error| GatewayError::RuntimeError(error.to_string()))?
}

/// Save that a conversation was stopped `at` a time, in so many `attempts`,
/// and say whether it was.
async fn record_conversation_stopped(
    state: &AppState,
    session_id: Uuid,
    reason: &str,
    at: chrono::DateTime<chrono::Utc>,
    attempts: u32,
) -> bool {
    for attempt in 0..attempts {
        if attempt > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(25 << attempt)).await;
        }
        match state
            .storage
            .record_conversation_stopped(session_id, reason, at)
            .await
        {
            Ok(()) => return true,
            Err(error) => {
                tracing::warn!(%error, %session_id, "could not record that the conversation was stopped");
            }
        }
    }
    false
}

/// Go on trying to save a Stop that could not be saved as it was made, until
/// Swage goes down.
fn keep_recording_stop(
    state: &AppState,
    session_id: Uuid,
    reason: std::borrow::Cow<'static, str>,
    at: chrono::DateTime<chrono::Utc>,
) {
    let state = state.clone();
    tokio::spawn(async move {
        let mut delay = std::time::Duration::from_millis(250);
        loop {
            let last = tokio::select! {
                biased;
                () = state.turn_endings_sealed.cancelled() => true,
                () = tokio::time::sleep(delay) => false,
            };
            if record_conversation_stopped(&state, session_id, &reason, at, 1).await {
                take_out_stopped_work(&state, session_id).await;
                return;
            }
            if last {
                return;
            }
            delay = (delay * 2).min(std::time::Duration::from_secs(5));
        }
    });
}

/// Take what waited to go on from stopped work out of the queues.
async fn take_out_stopped_work(state: &AppState, session_id: Uuid) {
    if let Err(error) = crate::turn_queue::drop_stopped_continuations(state).await {
        // The queue leaves it out when it is next taken from.
        tracing::warn!(%error, %session_id, "what waited to go on from stopped work could not be taken from the queue");
    }
}

/// Stop the task that `turn` is, where the conversation `session_id` is at
/// work on it or a helper waits to begin it, and say what was reached and
/// whether the Stop was saved. Nothing else the conversation does is touched.
pub(crate) async fn cancel_task(
    state: &AppState,
    session_id: Uuid,
    turn: Uuid,
    reason: std::borrow::Cow<'static, str>,
) -> Result<Option<Stopped>, GatewayError> {
    let state = state.clone();
    tokio::spawn(async move {
        let at = chrono::Utc::now();
        let stopped = stop_turn_recording(&state, session_id, Some(turn), reason.clone(), at).await;
        let helper = state.active_helpers.stop_task(session_id, turn);
        if !helper && stopped.is_none() {
            return Ok(None);
        }
        let mut hold_queue = true;
        let saved = match stopped {
            Some((_, true)) => true,
            Some((_, false)) => record_turn_stopped(&state, turn, &reason, at, true, 4).await,
            None => {
                // The task was not running in this session — either it still
                // waits to begin, or it had already been cancelled, or it
                // finished on its own just before Stop arrived.
                let already_ended = matches!(
                    state.storage.get_turn(turn).await,
                    Ok(Some(recorded))
                        if recorded.state.is_terminal() && recorded.state != TurnState::Cancelled
                );
                if already_ended {
                    true
                } else {
                    let other_turn_holds = state
                        .turn_ownership
                        .session(session_id)
                        .holder()
                        .await
                        .is_some_and(|holder| holder != turn);
                    hold_queue = !other_turn_holds;
                    record_turn_stopped(&state, turn, &reason, at, hold_queue, 4).await
                }
            }
        };
        if !saved {
            keep_recording_turn_stop(&state, turn, reason, at, hold_queue);
        }
        crate::resumption::stop_what_follows(&state, turn, None).await;
        Ok(Some(Stopped::one_task(turn, saved)))
    })
    .await
    .map_err(|error| GatewayError::RuntimeError(error.to_string()))?
}

/// Stop the task `helper` was sent, and what goes on from it. Nothing else its
/// conversation may be running by now is touched. Returns whether the Stop
/// record was saved.
pub(crate) async fn stop_helper_turn(
    state: &AppState,
    helper: &ActiveHelperSnapshot,
    reason: std::borrow::Cow<'static, str>,
    at: chrono::DateTime<chrono::Utc>,
) -> bool {
    let task = helper.child_turn_id;
    let stopped = stop_turn_recording(
        state,
        helper.child_session_id,
        Some(task),
        reason.clone(),
        at,
    )
    .await;
    let mut hold_queue = true;
    let saved = match stopped {
        Some((_, true)) => true,
        Some((_, false)) => record_turn_stopped(state, task, &reason, at, true, 4).await,
        None => {
            let already_ended = matches!(
                state.storage.get_turn(task).await,
                Ok(Some(recorded))
                    if recorded.state.is_terminal() && recorded.state != TurnState::Cancelled
            );
            if already_ended {
                return true;
            }
            let other_turn_holds = state
                .turn_ownership
                .session(helper.child_session_id)
                .holder()
                .await
                .is_some_and(|holder| holder != task);
            hold_queue = !other_turn_holds;
            record_turn_stopped(state, task, &reason, at, hold_queue, 4).await
        }
    };
    if !saved {
        keep_recording_turn_stop(state, task, reason, at, hold_queue);
    }
    crate::resumption::stop_what_follows(state, task, None).await;
    saved
}

/// Stop the turn running in a session, where it is `only` or no turn is
/// named, and name it. If the turn's Stop record could not be saved right
/// away, keep trying until it is or Swage goes down.
pub(crate) async fn stop_turn(
    state: &AppState,
    session_id: Uuid,
    only: Option<Uuid>,
    reason: std::borrow::Cow<'static, str>,
) -> Option<Uuid> {
    let at = chrono::Utc::now();
    let (turn_id, saved) = stop_turn_recording(state, session_id, only, reason.clone(), at).await?;
    if !saved {
        keep_recording_turn_stop(state, turn_id, reason, at, true);
    }
    Some(turn_id)
}

/// Stop the turn running in a session, where it is `only` or no turn is
/// named, and say whether its Stop record was saved on the first attempt.
async fn stop_turn_recording(
    state: &AppState,
    session_id: Uuid,
    only: Option<Uuid>,
    reason: std::borrow::Cow<'static, str>,
    at: chrono::DateTime<chrono::Utc>,
) -> Option<(Uuid, bool)> {
    let recorded = reason.clone();
    let mut saved = false;
    let turn_id = state
        .turn_ownership
        .session(session_id)
        .stop_only_at(only, reason, at, async |turn_id| {
            saved = record_turn_stop_once(state, turn_id, &recorded, at, true).await;
        })
        .await?;
    Some((turn_id, saved))
}

/// Why a question was left unanswered when the person stopped its turn.
pub(crate) const STOPPED_BY_PERSON: &str = "stopped by the person";

/// Settle the questions `turn_id` is waiting on as stopped for `reason`,
/// before the turn is cancelled, so the turn's own settlement finds them
/// decided and keeps the reason. Returns whether the Stop record was saved.
/// A question the write misses is settled by the turn's cancellation as
/// stopped before it was answered; the Stop goes ahead either way.
pub(crate) async fn record_questions_stopped(
    state: &AppState,
    turn_id: Uuid,
    reason: &str,
) -> bool {
    record_turn_stop_once(state, turn_id, reason, chrono::Utc::now(), true).await
}

/// Save a Stop for `turn_id` at `at` once, returning whether the write
/// succeeded.
pub(crate) async fn record_turn_stop_once(
    state: &AppState,
    turn_id: Uuid,
    reason: &str,
    at: chrono::DateTime<chrono::Utc>,
    hold_queue: bool,
) -> bool {
    match state
        .storage
        .record_turn_stop(turn_id, reason, at, hold_queue)
        .await
    {
        Ok(_) => true,
        Err(error) => {
            tracing::warn!(%error, %turn_id, "could not record the stopped turn's questions");
            false
        }
    }
}

/// Save that `turn_id` was stopped at `at`, in so many `attempts`, and say
/// whether it was.
async fn record_turn_stopped(
    state: &AppState,
    turn_id: Uuid,
    reason: &str,
    at: chrono::DateTime<chrono::Utc>,
    hold_queue: bool,
    attempts: u32,
) -> bool {
    for attempt in 0..attempts {
        if attempt > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(25 << attempt)).await;
        }
        if record_turn_stop_once(state, turn_id, reason, at, hold_queue).await {
            return true;
        }
    }
    false
}

/// Go on trying to save a single-task Stop that could not be saved as it was
/// made, until Swage goes down.
pub(crate) fn keep_recording_turn_stop(
    state: &AppState,
    turn_id: Uuid,
    reason: std::borrow::Cow<'static, str>,
    at: chrono::DateTime<chrono::Utc>,
    hold_queue: bool,
) {
    let state = state.clone();
    tokio::spawn(async move {
        let mut delay = std::time::Duration::from_millis(250);
        loop {
            let last = tokio::select! {
                biased;
                () = state.turn_endings_sealed.cancelled() => true,
                () = tokio::time::sleep(delay) => false,
            };
            if record_turn_stop_once(&state, turn_id, &reason, at, hold_queue).await {
                crate::resumption::stop_what_follows(&state, turn_id, None).await;
                return;
            }
            if last {
                return;
            }
            delay = (delay * 2).min(std::time::Duration::from_secs(5));
        }
    });
}

/// What a person is told, and the turn keeps, when the agent task running a
/// turn stopped on a panic: that it did, and the panic's own words.
fn agent_task_failure_message(error: tokio::task::JoinError) -> String {
    if !error.is_panic() {
        return format!("The turn stopped on an internal error: {error}");
    }
    let payload = error.into_panic();
    let detail = payload
        .downcast_ref::<&str>()
        .map(|text| (*text).to_owned())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "no message".to_owned());
    format!("The turn stopped on an internal error: {detail}")
}

#[cfg(test)]
mod approval_decision_tests;
/// The skills the admitted messages of a drained batch named, in the order
/// the messages were sent.
fn admitted_skill_names(
    accounts: Vec<swage_storage::turn_input_account::TurnInputAccount>,
    admitted: &[(Uuid, String)],
) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for account in accounts {
        if !admitted.iter().any(|(id, _)| *id == account.message_id) {
            continue;
        }
        for name in account.source.skill_names {
            if !names.contains(&name) {
                names.push(name);
            }
        }
    }
    names
}

#[cfg(test)]
mod cache_opening_tests;
#[cfg(test)]
mod cancellation_tests;
#[cfg(test)]
mod completed_turn_tests;
#[cfg(test)]
mod stopped_program_tests;
#[cfg(test)]
mod succession_slot_tests;
#[cfg(test)]
mod test_support;
#[cfg(test)]
mod turn_end_hook_tests;

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// Whether a summary took the place of the earlier conversation in the
/// context, whatever the successor was made for.
fn summary_took_over(records: &[swage_protocol::client::context::CompactionRecord]) -> bool {
    use swage_context::succession::THRESHOLD_STRATEGY;
    records
        .iter()
        .any(|record| record.actual_strategy == THRESHOLD_STRATEGY)
}

/// What each of `definitions` adds to a request, as the elements' tokens are
/// estimated.
fn tool_definition_sizes(
    definitions: &[serde_json::Value],
    tokeniser: &TiktokenTokeniser,
) -> Vec<swage_protocol::client::context::ToolDefinitionReport> {
    use swage_context::tokeniser::Tokeniser as _;
    definitions
        .iter()
        .map(
            |definition| swage_protocol::client::context::ToolDefinitionReport {
                name: definition["name"].as_str().unwrap_or_default().to_owned(),
                token_count: tokeniser.count_text(&definition.to_string()),
            },
        )
        .collect()
}

fn sent_names(
    definitions: &[swage_protocol::client::context::ToolDefinitionReport],
) -> Vec<String> {
    definitions.iter().map(|tool| tool.name.clone()).collect()
}

/// A reason a slot is not served as chosen, after an earlier one where
/// there was one.
fn after_reason(earlier: Option<String>, reason: String) -> String {
    match earlier {
        Some(earlier) => format!("{earlier}; {reason}"),
        None => reason,
    }
}

/// What fills the succession slot under the turn's revision, drawn through
/// the slot's variants: a named plugin — or an installed variant of the slot
/// drawn in its place — and the kernel's own when that plugin is not serving
/// this scope, with why the step is not served as chosen.
async fn summariser_for(
    state: &AppState,
    experimentation: &swage_config::model::ExperimentationConfig,
    filler: &swage_protocol::client::turn_graph::StepFiller,
    context: &swage_plugin::InvocationContext,
    topic_id: Option<Uuid>,
    session_id: Uuid,
    turn_id: Option<Uuid>,
) -> (succession::Summariser, Option<String>) {
    use swage_protocol::client::turn_graph::{StepFiller, TurnSlot};
    match filler {
        StepFiller::Plugin { name } => {
            let draw = crate::plugin::slot::slot_variant(
                state,
                experimentation,
                TurnSlot::Succession.as_str(),
                name,
                session_id,
                turn_id,
                topic_id,
            )
            .await;
            match crate::plugin::slot::slot_for_draw(
                state,
                &draw,
                context,
                topic_id,
                Some("Swage’s own"),
            )
            .await
            {
                Ok(slot) => (succession::Summariser::Plugin(slot), draw.refusal),
                Err(reason) => (
                    succession::Summariser::Builtin,
                    Some(after_reason(draw.refusal, reason)),
                ),
            }
        }
        other => summariser_named(state, other, context, topic_id, session_id, turn_id),
    }
}

/// The summariser `filler` names, as declared — no draw: a shadow branch
/// runs the filler its declaration names — and why the kernel's own serves
/// instead where a named plugin cannot.
fn summariser_named(
    state: &AppState,
    filler: &swage_protocol::client::turn_graph::StepFiller,
    context: &swage_plugin::InvocationContext,
    topic_id: Option<Uuid>,
    session_id: Uuid,
    turn_id: Option<Uuid>,
) -> (succession::Summariser, Option<String>) {
    use swage_protocol::client::turn_graph::StepFiller;
    match filler {
        StepFiller::Builtin => (succession::Summariser::Builtin, None),
        StepFiller::Plugin { name } => {
            match crate::plugin::slot::slot_for_plugin(state, name, context, topic_id) {
                Ok(slot) => (succession::Summariser::Plugin(slot), None),
                Err(reason) => (succession::Summariser::Builtin, Some(reason)),
            }
        }
        StepFiller::Workflow { name } => (
            succession::Summariser::Workflow {
                name: name.clone(),
                state: Box::new(state.clone()),
                topic_id,
                session_id: Some(session_id),
                turn_id,
            },
            None,
        ),
    }
}

/// The branches shadowing the succession step this turn — those `graph`
/// runs from the live step carrying that slot, whatever its id: each is an
/// experiment location `turn_graph.<branch>` drawn through the seam, so
/// experimentation off for the location keeps the path single and a drawn
/// shadow is recorded with what it answered beside the live summary.
async fn succession_shadows(
    state: &AppState,
    graph: &swage_protocol::client::turn_graph::TurnGraph,
    config: &swage_config::ResolvedConfig,
    session_id: Uuid,
    turn_id: Uuid,
    context: &swage_plugin::InvocationContext,
    topic_id: Option<Uuid>,
) -> Vec<succession::Shadow> {
    use swage_protocol::client::turn_graph::TurnSlot;
    let mut shadows = Vec::new();
    let Some(live) = graph.live_step(TurnSlot::Succession) else {
        return shadows;
    };
    for branch in graph.branches_from(&live.id) {
        // Validation admits a branch as exactly one step of the live step's
        // slot; a recorded revision shaped otherwise shadows nothing.
        let Some(step) = branch.steps.first().filter(|_| branch.steps.len() == 1) else {
            continue;
        };
        let location = format!("turn_graph.{}", branch.id);
        let decision = match crate::experimentation::select_session_variant(
            state,
            &config.experimentation,
            &location,
            &["shadow"],
            "live",
            session_id,
            Some(turn_id),
        )
        .await
        {
            Ok(decision) => decision,
            Err(error) => {
                tracing::warn!(%error, branch = %branch.id, "the shadow branch could not be drawn; the path stays single");
                continue;
            }
        };
        if decision.variant != "shadow" {
            continue;
        }
        let storage = state.storage.clone();
        let record: std::sync::Arc<dyn Fn(succession::ShadowOutcome) + Send + Sync> =
            std::sync::Arc::new(move |outcome: succession::ShadowOutcome| {
                let storage = storage.clone();
                let branch_id = outcome.branch.clone();
                tokio::spawn(async move {
                    if let Err(error) = storage
                        .create_audit_event(swage_storage::model::NewAuditEvent {
                            id: Uuid::new_v4().to_string(),
                            session_id: Some(session_id),
                            entity_kind: "turn_graph".to_owned(),
                            entity_id: branch_id.clone(),
                            event_kind: "turn_graph_shadow".to_owned(),
                            summary: format!(
                                "Turn graph branch {branch_id} shadowed the succession step for turn {turn_id}"
                            ),
                            metadata: serde_json::json!({
                                "turn_id": turn_id,
                                "step": "succession",
                                "live_summary": outcome.live_summary,
                                "shadow_summary": outcome.shadow_summary.as_ref().ok(),
                                "shadow_failure": outcome.shadow_summary.as_ref().err(),
                            }),
                        })
                        .await
                    {
                        tracing::warn!(%error, "the shadow outcome could not be recorded");
                    }
                });
            });
        shadows.push(succession::Shadow {
            branch: branch.id.clone(),
            summariser: summariser_named(
                state,
                &step.filler,
                context,
                topic_id,
                session_id,
                Some(turn_id),
            )
            .0,
            record,
        });
    }
    shadows
}

/// The tokeniser a turn's context is assembled and budgeted with, for the
/// model `config` serves the turn with. Reasoning a step supplies is sent
/// only to a model that accepts it, so only there does it take room in the
/// budget.
pub(crate) fn assembly_tokeniser(config: &swage_config::ResolvedConfig) -> TiktokenTokeniser {
    TiktokenTokeniser::new(config.default_model_id())
        .for_supplied_reasoning(accepts_supplied_reasoning(config))
}

/// Whether the model `config` serves a turn with accepts reasoning a step
/// supplies: the one answer every measure of the turn's context reads. A
/// model not in the catalogue is taken to accept it, which errs towards
/// compacting early rather than overflowing.
pub(crate) fn accepts_supplied_reasoning(config: &swage_config::ResolvedConfig) -> bool {
    config
        .session_model()
        .is_none_or(|model| model.accepts_supplied_reasoning.answer)
}

#[cfg(test)]
mod output_scratch_regressions {
    use super::*;
    use serde_json::{Value, json};
    use swage_core::StreamChunk;
    use swage_storage::{
        AgentDefinitionStore, SessionStore, ThreadStore, ToolCallStore, TopicStore, TurnStore,
        WorkspaceAttachmentStore,
    };

    async fn assert_shell_overflow_is_retained(delegated: bool) {
        let root = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
        let done = || StreamChunk::Done {
            finish_reason: None,
        };
        let reply = || {
            vec![
                StreamChunk::Delta {
                    content: "done".into(),
                },
                done(),
            ]
        };
        let mut rounds = Vec::new();
        if delegated {
            rounds.push(vec![
                StreamChunk::ToolUse {
                    call_id: "delegate-overflow".into(),
                    name: "delegate".into(),
                    arguments: json!({
                        "target_agent": "artifact-worker",
                        "task": "Run the command and retain its output",
                        "completion_mode": "wait"
                    }),
                },
                done(),
            ]);
        }
        rounds.extend([
            vec![
                StreamChunk::ToolUse {
                    call_id: "shell-overflow".into(),
                    name: "shell".into(),
                    arguments: json!({"command": "printf 'artifact text\n'; pwd"}),
                },
                done(),
            ],
            reply(),
        ]);
        if delegated {
            rounds.push(reply());
        }
        let provider = Arc::new(crate::test_support::MultiRoundMockProvider::new(rounds));
        let mut config = swage_config::ResolvedConfig::default();
        config.sandbox.enabled = false;
        config.sandbox.allow_degraded_execution = true;
        // Nobody answers here, so the session asks nothing.
        config.permission_preset =
            swage_protocol::client::permission::PermissionPreset::Unrestricted;
        config.runtime.tools.max_output_bytes = 4;
        config.runtime.tools.permissions.require_approval.clear();
        let dispatcher =
            crate::startup::build_tool_dispatcher_with_browser(&config, storage.clone(), false);
        let state = AppState::new_with_config_root(
            storage.clone(),
            storage.clone(),
            provider,
            config,
            dispatcher,
            None,
            root.path().into(),
        );

        let topic = storage.general_scope().await.unwrap();
        let attachment = storage
            .create_workspace_attachment(swage_storage::NewWorkspaceAttachment {
                topic_id: topic.id,
                label: "workspace".into(),
                path: workspace.path().to_str().unwrap().into(),
                permissions: vec!["read".into()],
                is_trusted: true,
            })
            .await
            .unwrap();
        let session_id = storage
            .create_session(swage_storage::NewSession {
                topic_id: topic.id,
                agent_id: "gateway".into(),
                origin: swage_storage::SessionOrigin::Direct,
                metadata: None,
                active_workspace_attachment_id: Some(attachment.id),
            })
            .await
            .unwrap()
            .id;
        ThreadStore::create(
            storage.as_ref(),
            swage_storage::NewThread {
                session_id,
                agent_id: "gateway".into(),
            },
        )
        .await
        .unwrap();
        if delegated {
            storage
                .upsert_agent_definition(swage_storage::NewAgentDefinition {
                    light_work: false,
                    id: "artifact-worker".into(),
                    topic_id: Some(topic.id),
                    display_name: "Artifact Worker".into(),
                    description: String::new(),
                    instructions: String::new(),
                    model_id: None,
                    tool_permissions: Some(json!({
                        "allow": ["shell"], "deny": [], "bundles": {}, "require_approval": []
                    })),
                    skills: vec![],
                    output_schema: None,
                    output_max_retries: None,
                })
                .await
                .unwrap();
        }

        process_turn(
            &state,
            session_id,
            None,
            "Run the shell operation",
            mpsc::unbounded_channel().0,
            Arc::new(Mutex::new(crate::subscription::SubscriptionState::new(
                true,
            ))),
            None,
        )
        .await
        .unwrap();
        let output_session = if delegated {
            let mut children = storage
                .list_sessions_by_agent_id("artifact-worker")
                .await
                .unwrap();
            assert_eq!(children.len(), 1, "expected a delegated shell turn");
            children.pop().unwrap()
        } else {
            storage.get_session(session_id).await.unwrap().unwrap()
        };
        let thread = storage.list_by_session(output_session.id).await.unwrap()[0].id;
        let turn = storage
            .list_turns_by_thread(thread)
            .await
            .unwrap()
            .remove(0);
        let calls = storage.list_tool_calls_by_turn(turn.id).await.unwrap();
        let call = calls
            .iter()
            .find(|call| call.call_id == "shell-overflow")
            .expect("recorded shell call");
        let result: Value = serde_json::from_str(call.result.as_deref().unwrap()).unwrap();
        let path = Path::new(
            result["stdout_artifact_path"]
                .as_str()
                .unwrap_or_else(|| panic!("shell call did not retain output: {result}")),
        );
        let output = configuration::session_tool_output_directory(
            root.path(),
            &topic.location(),
            output_session.id,
            output_session.metadata.as_ref(),
        );
        if delegated {
            let parent_output = managed_scratch_workspace(
                root.path(),
                &topic.location(),
                turn.parent_turn_id.expect("dispatching turn"),
            );
            assert_ne!(output, parent_output, "the child owns its output directory");
        }
        assert_eq!(
            path,
            output
                .join(".swage/tool-output")
                .join(turn.id.to_string())
                .join("shell-overflow")
                .join(call.id.to_string())
                .join("stdout.txt"),
        );
        assert_eq!(
            std::fs::read_to_string(path).unwrap(),
            format!("artifact text\n{}\n", workspace.path().display()),
        );
        assert_eq!(std::fs::read_dir(workspace.path()).unwrap().count(), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn regression_delegated_disabled_sandbox_turn_retains_shell_artifact() {
        assert_shell_overflow_is_retained(true).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn regression_disabled_sandbox_turn_can_write_artifacts_with_attached_workspace() {
        assert_shell_overflow_is_retained(false).await;
    }
}
