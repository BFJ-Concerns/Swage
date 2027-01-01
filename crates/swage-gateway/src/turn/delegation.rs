pub(crate) mod active_helpers;
pub(crate) use active_helpers::{
    ActiveHelper, ActiveHelperGuard, ActiveHelperSnapshot, ActiveHelpers, announce_active_helpers,
};

use super::{
    AgentError, AppState, Arc, AssemblySettings, BuildAuditOwner, CancellationToken,
    ContextProgram, DELEGATED_CHILDREN_METADATA_KEY, DelegationExecutor, DelegationHandler,
    DispatchContextComposition, GatewayDispatcherRequest, NewAgentMessage, ResolvedToolRoot,
    TOOL_OUTPUT_DIRECTORY_METADATA_KEY, ToolDispatcher, Uuid,
    WORKER_PLACEMENT_AUTHORITY_CONTEXT_METADATA_KEY, WORKER_PLACEMENT_AUTHORITY_PATH_METADATA_KEY,
    WORKER_PLACEMENT_CAN_WRITE_METADATA_KEY, WORKER_PLACEMENT_CWD_METADATA_KEY,
    apply_dispatch_bounds, apply_dispatch_task_bounds, apply_workflow_call_tools,
    available_skills_for_agent, build_agent_config_for_topic_workspace, build_approval_registrar,
    build_assembly_elements, build_gateway_dispatcher_for_unattended_execution,
    build_session_environment, configuration_hierarchy, dispatch_bounds_for_turn,
    load_active_skills_for_agent, load_agent_config, load_session_config,
    load_trusted_workspace_policy, mpsc, operator_guidance_rules,
    reauthorise_session_worker_placement, resolve_authorised_worker_directory,
    resolve_requested_skills_for_agent, resolve_swage_root, select_context_assembly,
    shutdown_sandbox_guard, turn_reasoning_replay,
};
use crate::session_authority::AuthorityStop;
use crate::turn::workspace::{
    ResolvedWorkerDirectory, WaitingFolders, reauthorise_recorded_placement, recorded_placement,
};
use crate::websocket::ServerEvent;
use sha2::{Digest, Sha256};
use swage_agent::{
    AgentEvent, DelegatedAssembly, DelegatedChildContinuation, DelegationContextAssembler,
    DelegationOutcome, DelegationSnapshotRecorder,
};
use swage_core::{DelegateCompletionMode, GatewayError};
use swage_protocol::client::permission::PermissionChoice;
use swage_protocol::client::turn_graph::{HookPoint, TurnGraphAccount, TurnHookAccount};
use swage_provider::attribution::CompletionAttribution;
use swage_provider::live_work::LiveWork;
use swage_storage::SessionRuntime;
use tokio_util::task::AbortOnDropHandle;
use tracing::Instrument;

pub(super) const DELEGATED_CHILD_SKILLS_METADATA_KEY: &str = "delegated_child_skills";
pub(super) const DELEGATED_CHILD_COMPOSITION_METADATA_KEY: &str = "delegated_child_composition";
pub(super) const DELEGATED_CHILD_REQUESTED_CWD_METADATA_KEY: &str = "delegated_child_requested_cwd";
const DELEGATED_CHILD_ISOLATION_METADATA_KEY: &str = "delegated_child_isolation";
struct ResolvedNamedChild {
    thread_id: Uuid,
    metadata: serde_json::Value,
    session: swage_storage::Session,
}

/// The helpers an agent has named, as its conversation's metadata keeps them:
/// under each name, every one it was given to, the latest last. Up to 0.5.0 a
/// name held the one helper alone.
fn named_children(session: &swage_storage::Session) -> serde_json::Map<String, serde_json::Value> {
    session
        .metadata
        .as_ref()
        .and_then(|metadata| metadata.get(DELEGATED_CHILDREN_METADATA_KEY))
        .and_then(serde_json::Value::as_object)
        .cloned()
        .unwrap_or_default()
}

/// The helpers kept under one name.
fn under_one_name(entry: &serde_json::Value) -> &[serde_json::Value] {
    match entry {
        serde_json::Value::Array(entries) => entries,
        one => std::slice::from_ref(one),
    }
}

/// Look up the child that `name` stands for in the thread `parent_thread_id`,
/// validate its session and load its metadata. Each branch has its own
/// helpers: a child is one of this thread's where a turn of the thread gave it
/// work, a turn the branch was made from included.
///
/// The agent is fixed by the call that opened the child: a later call naming
/// it must be talking to the same agent, or it is a different child wearing a
/// used name. An unknown name is not an error — it opens a child.
async fn resolve_named_child(
    state: &AppState,
    parent_session_id: Uuid,
    parent_thread_id: Uuid,
    name: &str,
    target_agent_id: &str,
) -> Result<Option<ResolvedNamedChild>, AgentError> {
    let session = state
        .storage
        .get_session(parent_session_id)
        .await?
        .ok_or(AgentError::SessionNotFound(parent_session_id))?;
    let children = named_children(&session);
    let Some(entries) = children.get(name).map(under_one_name) else {
        return Ok(None);
    };
    let history: std::collections::HashSet<Uuid> = state
        .storage
        .list_turns_by_thread(parent_thread_id)
        .await?
        .iter()
        .map(|turn| turn.branch_source_turn_id.unwrap_or(turn.id))
        .collect();
    let mut known = None;
    for entry in entries.iter().rev() {
        let id = |field: &str| {
            entry
                .get(field)
                .and_then(serde_json::Value::as_str)
                .and_then(|value| Uuid::parse_str(value).ok())
                .ok_or_else(|| {
                    AgentError::InvalidConfig(format!("child {name:?} has no usable {field}"))
                })
        };
        let (session_id, thread_id) = (id("session_id")?, id("thread_id")?);
        let turns = state.storage.list_turns_by_thread(thread_id).await?;
        if turns
            .iter()
            .filter_map(|turn| turn.parent_turn_id)
            .any(|sent_by| history.contains(&sent_by))
        {
            known = Some((entry, session_id, thread_id, turns));
            break;
        }
    }
    let Some((entry, session_id, thread_id, turns)) = known else {
        return Ok(None);
    };
    let recorded_agent = entry.get("agent_id").and_then(serde_json::Value::as_str);
    if recorded_agent != Some(target_agent_id) {
        return Err(AgentError::InvalidConfig(format!(
            "child {name:?} is {recorded_agent:?}, not {target_agent_id:?}; \
             use a different name to delegate to a different agent"
        )));
    }
    let child_session = state
        .storage
        .get_session(session_id)
        .await?
        .ok_or(AgentError::SessionNotFound(session_id))?;
    if child_session.agent_id != target_agent_id {
        return Err(AgentError::InvalidConfig(format!(
            "child {name:?} session belongs to {:?}, not {target_agent_id:?}",
            child_session.agent_id
        )));
    }
    if turns.iter().any(|turn| !turn.state.is_terminal()) {
        return Err(AgentError::InvalidConfig(format!(
            "child {name:?} is still at work on its last task; give it this one once it has \
             finished, or give this one to a child under another name or none"
        )));
    }
    Ok(Some(ResolvedNamedChild {
        thread_id,
        metadata: child_session
            .metadata
            .clone()
            .unwrap_or_else(|| serde_json::json!({})),
        session: child_session,
    }))
}

/// The name an agent gives the helper it is opening, and its conversation.
pub(crate) struct NewName {
    parent_session_id: Uuid,
    name: String,
}

impl NewName {
    /// Record `child` under the name, so a later delegate call naming it
    /// returns to this child. Only the parent's `delegated_children` key is
    /// written, so a change to any other key made meanwhile, such as the
    /// conversation's effort, stands.
    async fn record(
        &self,
        state: &AppState,
        child: &swage_agent::DetachedDelegation,
    ) -> Result<(), AgentError> {
        // Helpers sent off together are each added to what is recorded, so one
        // is not to write over another.
        static RECORDING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        let _one_at_a_time = RECORDING.lock().await;
        let session = state
            .storage
            .get_session(self.parent_session_id)
            .await?
            .ok_or(AgentError::SessionNotFound(self.parent_session_id))?;
        let mut children = named_children(&session);
        let mut entries = children
            .get(&self.name)
            .map_or_else(Vec::new, |entry| under_one_name(entry).to_vec());
        entries.push(serde_json::json!({
            "agent_id": child.target_agent_id,
            "session_id": child.child_session_id,
            "thread_id": child.child_thread_id,
        }));
        children.insert(self.name.clone(), entries.into());
        state
            .storage
            .set_session_metadata_key(
                self.parent_session_id,
                DELEGATED_CHILDREN_METADATA_KEY,
                children.into(),
            )
            .await?;
        Ok(())
    }
}

pub(super) async fn reauthorise_named_child_placement(
    state: &AppState,
    topic_id: Uuid,
    sender_turn_id: Uuid,
    sender_session_id: Uuid,
    active_workspace_attachment_id: Option<Uuid>,
    sender_placement: Option<&ResolvedWorkerDirectory>,
    metadata: &serde_json::Value,
) -> Result<Option<ResolvedWorkerDirectory>, AgentError> {
    let Some(recorded) = recorded_placement(Some(metadata)).map_err(AgentError::InvalidConfig)?
    else {
        return Ok(None);
    };
    reauthorise_recorded_placement(
        state,
        topic_id,
        sender_turn_id,
        Some(sender_session_id),
        active_workspace_attachment_id,
        sender_placement,
        recorded,
    )
    .await
    .map(Some)
    .map_err(AgentError::InvalidConfig)
}

/// The owner of the worktree a delegated call works in, the same for each
/// attempt at the call. The SHA-256 digest is an identifier and guards
/// nothing, so it stays SHA-256.
pub(crate) fn delegate_worktree_owner(sender_turn_id: Uuid, delegate_call_id: &str) -> Uuid {
    let mut digest = Sha256::new();
    digest.update(sender_turn_id.as_bytes());
    digest.update(delegate_call_id.as_bytes());
    let digest = digest.finalize();
    Uuid::from_bytes(digest[..16].try_into().expect("SHA-256 prefix"))
}

fn work_unread(error: swage_core::GatewayError) -> AgentError {
    AgentError::InvalidConfig(format!(
        "nothing was delegated: whose work it is could not be read ({error})"
    ))
}

struct GatewayDelegatedContextAssembler {
    state: AppState,
    topic: swage_storage::Topic,
    config: swage_config::ResolvedConfig,
    agent_id: String,
    tool_root: ResolvedToolRoot,
    swage_root: std::path::PathBuf,
    context_event_tx: mpsc::UnboundedSender<crate::websocket::ServerEvent>,
    effective_tool_permissions: swage_protocol::client::context::EffectiveToolPermissions,
    composition: DispatchContextComposition,
    /// The tools the child's own dispatcher offers it, by name: the standing
    /// text follows them.
    offered_tools: swage_tool::registry::OfferedTools,
    delegated_tools: Option<super::dispatcher::DelegatedTools>,
    /// The output limit the child's requests carry, recorded in its turn's
    /// snapshot as an ordinary turn's is.
    output_limit: Option<swage_core::ResolvedOutputLimit>,
    /// The work that delegated to the child, kept with its turn: a child
    /// goes on after the turn that set it going where it is detached, and a
    /// named one was opened by an earlier turn than this one's.
    work: crate::work_behind::Behind,
    /// What the child's work is held by.
    handed_on: Option<super::HandedOn>,
}

pub(crate) fn delegated_context_assembler(
    state: AppState,
    topic: swage_storage::Topic,
    config: swage_config::ResolvedConfig,
    agent_id: String,
    tool_root: ResolvedToolRoot,
    context_event_tx: mpsc::UnboundedSender<crate::websocket::ServerEvent>,
    effective_tool_permissions: swage_protocol::client::context::EffectiveToolPermissions,
    composition: DispatchContextComposition,
    offered_tools: swage_tool::registry::OfferedTools,
    delegated_tools: Option<super::dispatcher::DelegatedTools>,
    output_limit: Option<swage_core::ResolvedOutputLimit>,
    work: crate::work_behind::Behind,
    handed_on: Option<super::HandedOn>,
) -> Arc<dyn DelegationContextAssembler> {
    let swage_root = resolve_swage_root(&state).to_path_buf();
    Arc::new(GatewayDelegatedContextAssembler {
        state,
        topic,
        config,
        agent_id,
        tool_root,
        swage_root,
        context_event_tx,
        effective_tool_permissions,
        composition,
        offered_tools,
        delegated_tools,
        output_limit,
        work,
        handed_on,
    })
}

#[async_trait::async_trait]
impl DelegationContextAssembler for GatewayDelegatedContextAssembler {
    fn failure_explanation(&self) -> Option<Arc<dyn swage_agent::FailureExplanation>> {
        Some(Arc::new(super::TurnFailureWording::for_config(
            &self.config,
        )))
    }

    async fn assemble(
        &self,
        session: &swage_storage::Session,
        turn_id: Uuid,
        delegated_history: Vec<swage_core::ChatMessage>,
        cancel_token: &CancellationToken,
        admission: Option<swage_agent::delegation::DelegationAdmission>,
    ) -> Result<DelegatedAssembly, swage_agent::DelegatedAssemblyError> {
        let mut observe_end = None;
        match self
            .assemble_child(
                session,
                turn_id,
                delegated_history,
                cancel_token,
                admission,
                &mut observe_end,
            )
            .await
        {
            Ok(assembled) => Ok(assembled),
            // The child's ending reaches the hooks at `turn_end` it
            // resolved, or, where it failed before resolving them, the hooks
            // resolved for it once it has ended.
            Err(error) => {
                let observe_end = observe_end.unwrap_or_else(|| {
                    let state = self.state.clone();
                    let session_id = session.id;
                    let work = LiveWork::current().unwrap_or_default();
                    let costs = crate::completion_record::turn_cost::TurnCosts::of(turn_id);
                    Box::new(move |_: swage_storage::TurnState| {
                        Box::pin(async move {
                            if state.child_turn_ends.claim(turn_id) {
                                // The parent can drop this future after the claim.
                                // The task owns the telling through its last hook.
                                let telling = tokio::spawn(work.within(async move {
                                    let _costs = costs;
                                    super::tell_turn_end(&state, session_id, turn_id, None, None)
                                        .await;
                                }));
                                if let Err(error) = telling.await {
                                    tracing::warn!(%turn_id, %error, "child end-hook task failed");
                                }
                            }
                        }) as futures::future::BoxFuture<'static, ()>
                    })
                });
                Err(swage_agent::DelegatedAssemblyError {
                    error,
                    observe_end: Some(observe_end),
                })
            }
        }
    }
}

impl GatewayDelegatedContextAssembler {
    async fn waiting_folders(&self) -> WaitingFolders {
        let place = crate::question::place_without_session(
            self.work.schedule_id,
            &self.topic,
            &self.agent_id,
            None,
        );
        WaitingFolders::at(&self.state, &self.config, &place).await
    }

    /// The child's context, its tools and its hooks. `observe_end` is set as
    /// soon as the hooks at `turn_end` are resolved, so a failure after that
    /// still tells them.
    async fn assemble_child(
        &self,
        session: &swage_storage::Session,
        turn_id: Uuid,
        delegated_history: Vec<swage_core::ChatMessage>,
        cancel_token: &CancellationToken,
        admission: Option<swage_agent::delegation::DelegationAdmission>,
        observe_end: &mut Option<swage_agent::ObserveDelegatedEnd>,
    ) -> Result<DelegatedAssembly, AgentError> {
        let admission = admission
            .map(|admission| {
                admission
                    .downcast::<crate::session_authority::Admission>()
                    .map_err(|_| AgentError::InvalidConfig("invalid gateway turn admission".into()))
            })
            .transpose()?;
        crate::work_behind::keep(
            &self.state,
            Some(session.id),
            crate::work_behind::TURN,
            turn_id,
            &self.work,
        )
        .await
        .map_err(|error| {
            AgentError::InvalidConfig(format!(
                "the delegated turn was not run: whose work it is could not be recorded ({error})"
            ))
        })?;
        if let Some(own) = session.permission_choice() {
            crate::permission_preset::record_held(
                &self.state,
                BuildAuditOwner::turn(Some(session.id), turn_id),
                own,
                self.config.permission_choice(),
            )
            .await
            .map_err(|error| AgentError::InvalidConfig(error.to_string()))?;
        }
        let active_graph = self.state.turn_graph.served(Some(session.topic_id)).await;
        let plugin_stop = crate::plugin::invocation::TurnStop::current(cancel_token);
        let child = super::sandbox_policy::DelegatedTurn::new(
            &self.state,
            session,
            turn_id,
            &active_graph,
            &plugin_stop,
        );
        let turn = self.state.storage.get_turn(turn_id).await?.ok_or_else(|| {
            AgentError::InvalidConfig(format!("delegated turn {turn_id} is missing"))
        })?;
        // The brief closes the delegated history and is already stored
        // against this turn. Each person's message stored with it, the
        // task and any context handed down ahead of it, takes the time the
        // turn began, as the history rebuild stamps them when the child is
        // continued later, so that the task carries it wherever the budget
        // cuts; earlier turns carry theirs from that rebuild.
        let brief_len = self
            .state
            .storage
            .list_messages_by_thread(turn.thread_id)
            .await?
            .iter()
            .filter(|message| message.turn_id == Some(turn_id))
            .count();
        let opening = delegated_history.len().saturating_sub(brief_len);
        let delegated_history =
            swage_context::turn_time::turn_stamped(delegated_history, opening, turn.created_at);
        let conversation_position = crate::plugin::conversation_position::for_turn(
            self.state.storage.as_ref(),
            session,
            turn.thread_id,
            turn_id,
        )
        .await
        .map_err(|error| AgentError::InvalidConfig(error.to_string()))?;
        let slot_context = swage_plugin::InvocationContext {
            conversation_position,
            ..crate::plugin::slot::slot_context(
                Some(session.id),
                &self.agent_id,
                &self.tool_root.path,
            )
        };
        // This seam runs only after the executor has created a real child
        // turn. Selection records must never make its parent look active here.
        if let Some(prompt) = session
            .delegated_selection
            .as_ref()
            .and_then(|selection| selection.prompt.as_ref())
        {
            let events = self
                .state
                .storage
                .list_audit_events_filtered(swage_storage::AuditEventFilter {
                    session_id: Some(session.id),
                    entity_kind: Some("experiment_location".into()),
                    entity_id: Some(crate::experimentation::LOCATION_TASK_PROMPT.into()),
                    event_kind: Some("variant_selected".into()),
                    limit: 1,
                    ..Default::default()
                })
                .await?;
            if events.is_empty()
                && let Err(error) = crate::experimentation::record_selection(
                    &self.state,
                    crate::experimentation::LOCATION_TASK_PROMPT,
                    prompt,
                    Some(session.id),
                    Some(turn_id),
                )
                .await
            {
                tracing::warn!(%error, session_id = %session.id,
                    "task prompt variant record unavailable; serving the definition default");
            }
        }
        let provider = crate::startup::selected_model_provider(&self.state, &self.config).await;
        let hook_turn = crate::plugin::slot::HookTurn {
            topic_id: Some(session.topic_id),
            config: &self.config,
            turn_id: Some(turn_id),
            provider: &provider,
            stop: Some(&plugin_stop),
        };
        // The hooks at `turn_end` are told of a child that was stopped as of
        // any other, so its Stop does not end them.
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
            crate::plugin::slot::hooks_for_turn(
                &self.state,
                &active_graph,
                point,
                &slot_context,
                hook_turn,
            )
        };
        let mut hook_account = TurnHookAccount::default();
        let mut account = |hooks: crate::plugin::slot::TurnHooks| {
            hook_account.attached.extend(hooks.serving);
            hook_account.skipped.extend(hooks.skipped);
            hooks.attached
        };
        let start_hooks = account(hooks_at(HookPoint::TurnStart).await);
        let end_hooks = account(hooks_at(HookPoint::TurnEnd).await);
        let session_id = session.id;
        if !end_hooks.is_empty() {
            crate::completion_record::turn_cost::expect_more_after_reply(turn_id);
        }
        let ends = Arc::clone(&self.state.child_turn_ends);
        // The hooks finish whether or not the parent still waits for them,
        // and the child is charged for what they do.
        let work = LiveWork::current().unwrap_or_default();
        let costs = crate::completion_record::turn_cost::TurnCosts::of(turn_id);
        *observe_end = Some(Box::new(move |state| {
            Box::pin(async move {
                if !ends.claim(turn_id) {
                    return;
                }
                let telling = tokio::spawn(work.within(async move {
                    let _costs = costs;
                    super::observe_turn_end(&end_hooks, session_id, turn_id, state).await;
                }));
                if let Err(error) = telling.await {
                    tracing::warn!(%turn_id, %error, "child end-hook task failed");
                }
            }) as futures::future::BoxFuture<'static, ()>
        }));
        // What the steps after the child's model calls change of the calls,
        // read where the calls are dispatched.
        let step_failures = Arc::new(crate::turn_graph::steps::StepFailurePolicy::default());
        let model_choices = crate::turn_graph::model_call::ModelChoices::default();
        let step_turn = crate::turn_graph::steps::StepTurn {
            config: &self.config,
            context: &slot_context,
            topic_id: self.topic.id,
            session_id: session.id,
            turn_id,
            graph_revision: active_graph.revision,
            provider: &provider,
            stop: Some(&plugin_stop),
            failures: Some(&step_failures),
        };
        let dispatcher = match &self.delegated_tools {
            Some(tools) => {
                let hooks = account(hooks_at(HookPoint::ToolCall).await);
                let call_hook = super::dispatcher::call_hook_for(
                    &self.state,
                    hooks,
                    Some(session.id),
                    &active_graph,
                    Some(&crate::turn_graph::steps::StepTurn {
                        topic_id: session.topic_id,
                        ..step_turn
                    }),
                    &model_choices,
                );
                if cancel_token.is_cancelled() {
                    return Err(AgentError::Cancelled);
                }
                let bound = tools
                    .bind(session, child, conversation_position, call_hook, admission)
                    .await;
                if cancel_token.is_cancelled() {
                    return Err(AgentError::Cancelled);
                }
                Some(bound.map_err(|error| AgentError::InvalidConfig(error.to_string()))?)
            }
            None => None,
        };
        crate::plugin::slot::observe(
            &start_hooks,
            "turn_start",
            serde_json::json!({ "sessionId": session.id, "turnId": turn_id }),
        )
        .await;
        // The child's own dispatcher holds every tool it is sent: a plugin's
        // tool that is a variant joins only once the session and turn exist.
        let mut effective_tool_permissions = dispatcher
            .as_ref()
            .zip(self.delegated_tools.as_ref())
            .map_or_else(
                || self.effective_tool_permissions.clone(),
                |(dispatcher, tools)| tools.rule_sources.record(dispatcher),
            );
        // A child on a model that takes no tools is offered none, and its
        // context names none.
        let tools_withheld = super::runtime_launch::tools_withheld(&self.config);
        let dispatcher = match tools_withheld {
            Some(_) => Some(ToolDispatcher::allow_all(Vec::new())),
            None => dispatcher,
        };
        let offered_tools = dispatcher
            .as_ref()
            .map_or_else(|| self.offered_tools.clone(), ToolDispatcher::offered);
        let offered_tools_read_results =
            offered_tools.offers_grant("reference_read", "tool_result_read");
        let active_skills = load_active_skills_for_agent(
            &self.state,
            session.id,
            &self.topic.location(),
            &self.agent_id,
            Some(&self.swage_root),
            &self.config.declared_skills,
            self.composition.skills.as_deref().unwrap_or_default(),
        )
        .await
        .map_err(AgentError::InvalidConfig)?;
        if let Some(tools) = &self.delegated_tools {
            tools.set_active_skills(&active_skills);
        }
        let context_choices = select_context_assembly(
            &self.state,
            &self.config,
            session.id,
            turn_id,
            self.composition.assembly.as_deref(),
        )
        .await
        .map_err(|error| AgentError::InvalidConfig(error.to_string()))?;
        let assembly_name = context_choices.assembly_name;
        // A delegated child serves the operator through its parent and
        // carries the same profile and index, reaching as far as its own
        // tools let it.
        let memory_index = Some(
            crate::memory::load_memory_index(&self.swage_root, &self.topic.location())
                .await
                .into_element(swage_context::memory::MemoryReach::for_tools(|name| {
                    offered_tools.is_offered(name)
                })),
        );
        let reference_materials = crate::material::load_reference_materials(
            &self.state.storage,
            session.id,
            &self.topic,
            swage_context::materials::MaterialReach::for_tools(
                offered_tools.offers_grant("reference_read", "material_read"),
            ),
            context_choices.material_quoting,
        )
        .await;
        let mut session_variables: std::collections::BTreeMap<String, String> = self
            .state
            .storage
            .list_session_variables(session.id)
            .await
            .map_err(AgentError::StorageFailed)?
            .into_iter()
            .map(|variable| (variable.name, variable.value))
            .collect();
        session_variables.extend(self.composition.variables.clone().unwrap_or_default());
        // Delegated children read the same operator-guidance sources as
        // foreground turns: the trust policy is re-derived here because the
        // assembler retains the resolved tool root, not the policy.
        let workspace_policy = load_trusted_workspace_policy(
            &self.state.storage,
            self.topic.id,
            session.active_workspace_attachment_id,
        )
        .await
        .within(self.handed_on.as_ref())
        .less_what_waits(&self.waiting_folders().await);
        let mut environment =
            build_session_environment(&self.topic, &self.tool_root, session, &workspace_policy);
        environment.sandboxed_ssh = super::SandboxedSsh::status_for(
            self.delegated_tools
                .as_ref()
                .and_then(|tools| tools.ssh.as_ref()),
            &offered_tools,
        )
        .await;
        let available_skills = available_skills_for_agent(
            &self.topic.location(),
            &self.agent_id,
            Some(&self.swage_root),
            &self.state.skill_switches.current(),
        );
        let operator_guidance = operator_guidance_rules(Some(&self.swage_root), &workspace_policy);
        let hierarchy = configuration_hierarchy(
            &self.swage_root,
            &self.topic.location(),
            Some(&self.agent_id),
        );
        // A child that is continued goes on opening as it first did. The
        // history handed over holds its earlier turns as a turn opening
        // afresh is sent them, and this turn's brief, on whose first message
        // a change is told.
        let standing = match context_choices.opening {
            super::opening::OpeningPolicy::KeptAsFirstSent => {
                super::opening::standing_opening(&self.state, turn.thread_id)
                    .await
                    .map_err(AgentError::StorageFailed)?
            }
            super::opening::OpeningPolicy::BuiltEachTurn => None,
        };
        let tokeniser = super::assembly_tokeniser(&self.config);
        let (dispatcher, listing) = match dispatcher {
            Some(dispatcher) => {
                let (dispatcher, listing) = super::discovery::prepare(
                    dispatcher,
                    context_choices.offer,
                    &self.config,
                    standing.as_ref(),
                    &available_skills,
                    &tokeniser,
                )
                .await;
                (Some(dispatcher), listing)
            }
            None => (
                None,
                context_choices.offer.skill_listing(
                    &available_skills,
                    &offered_tools.names,
                    &self.config,
                    &tokeniser,
                ),
            ),
        };
        let lent = super::opening::lent(&workspace_policy, reference_materials.as_ref());
        let elements = build_assembly_elements(
            &self.config.instructions,
            &self.config.instruction_sources,
            operator_guidance,
            active_skills.clone(),
            memory_index,
            reference_materials,
            environment,
            available_skills,
            listing,
            offered_tools,
            self.config.tools_without_effect.clone(),
            self.config.default_model_id(),
            context_choices.working_norms_scaffold,
            &hierarchy,
            self.composition.elements.as_deref(),
        );
        let (under_opening, told_at) = match &standing {
            Some(standing) => {
                let rebuilt = super::history::rebuild_history_under_opening(
                    &self.state,
                    turn.thread_id,
                    swage_core::ReplayRetrieval::with_read_tool(offered_tools_read_results),
                    &swage_core::DeliveredMaterialFrame::authored(),
                    turn_id,
                    Some(standing),
                )
                .await
                .map_err(|error| AgentError::InvalidConfig(error.to_string()))?
                .keep_reasoning_sent_back(
                    &self.config,
                    self.config
                        .models
                        .default_model()
                        .map_or(swage_core::ReasoningReplay::EveryRequest, |model| {
                            turn_reasoning_replay(&self.config, model, None)
                        }),
                );
                let under_opening = rebuilt.under_opening.map(|mut messages| {
                    messages.truncate(messages.len().saturating_sub(brief_len));
                    messages.extend(delegated_history[opening..].iter().cloned());
                    messages
                });
                (under_opening, rebuilt.told_at)
            }
            None => (None, Vec::new()),
        };
        let sent_definitions = dispatcher
            .as_ref()
            .map(ToolDispatcher::tool_definitions)
            .unwrap_or_default();
        let mut settled = super::opening::settle(
            &self.state,
            super::opening::OpeningTurn {
                thread_id: turn.thread_id,
                turn_id,
                policy: context_choices.opening,
                config: &self.config,
                variables: &session_variables,
                dispatcher: dispatcher.as_ref(),
                lent,
            },
            standing,
            elements,
            super::history::RebuiltHistory {
                tell_on: (opening < delegated_history.len()).then_some(opening),
                inputs: Default::default(),
                messages: delegated_history,
                under_opening,
                told_at,
            },
        )
        .await
        .map_err(AgentError::StorageFailed)?;

        let scope = self.topic.location();
        let mut context_program = ContextProgram::select(
            &self.state,
            AssemblySettings {
                config: &self.config,
                name: &assembly_name,
                variables: &session_variables,
                tokeniser: &tokeniser,
                swage_root: &self.swage_root,
                scope: &scope,
                agent_id: &self.agent_id,
            },
            &active_graph,
            &slot_context,
            self.topic.id,
            CompletionAttribution {
                session_id: session.id,
                turn_id: Some(turn_id),
            },
        )
        .await
        .serving(&self.state, &active_graph, &step_turn);
        let output = settled
            .assemble(&mut context_program)
            .await
            .map_err(AgentError::RequiredStepFailed)?;
        let super::succession::SuccessionOutcome {
            output,
            account: succession,
            compaction_summariser,
        } = Box::pin(super::succession::apply_succession(
            super::succession::SuccessionTurn {
                state: &self.state,
                graph: &active_graph,
                config: &self.config,
                context: &slot_context,
                topic_id: self.topic.id,
                session_id: session.id,
                turn_id,
                diagnosis_thread: None,
                focus: None,
                variables: &session_variables,
                tokeniser: &tokeniser,
                stop: Some(&plugin_stop),
                failures: Some(&step_failures),
            },
            std::mem::take(&mut settled.successor),
            output,
            &mut context_program,
        ))
        .await?;
        let mut assembly_report = output.report;
        let opened = settled
            .record(
                &self.state,
                super::summary_took_over(&assembly_report.compaction_applied),
                (&assembly_report, &output.messages),
            )
            .await
            .map_err(AgentError::StorageFailed)?;
        if let Some(tools) = &self.delegated_tools {
            tools
                .skill_files()
                .set_carried(&active_skills, &output.messages);
        }
        assembly_report.loaded_skills =
            swage_context::skills::loaded_skills(&active_skills, &output.messages);
        assembly_report.opening = opened.account;
        let sent_definitions = opened.definitions.clone().unwrap_or(sent_definitions);
        assembly_report.tool_definitions =
            super::tool_definition_sizes(&sent_definitions, &tokeniser);
        effective_tool_permissions.sent =
            Some(super::sent_names(&assembly_report.tool_definitions));
        let dispatcher = match opened.definitions {
            Some(definitions) => {
                dispatcher.map(|dispatcher| dispatcher.with_sent_definitions(definitions))
            }
            None => dispatcher,
        };
        assembly_report.turn_graph = Some(TurnGraphAccount {
            revision: active_graph.revision,
            context_program: context_program.account,
            succession,
            hooks: hook_account,
            steps: active_graph.graph.added_steps(),
            branches: Vec::new(),
        });
        super::redact_report_texts(&self.state, &mut assembly_report).await;
        if tools_withheld.is_some() {
            effective_tool_permissions.sent = Some(Vec::new());
        }
        assembly_report.effective_tool_permissions = Some(effective_tool_permissions);
        assembly_report.tool_scope = Some(swage_protocol::client::context::ToolScope {
            effective_root: self.tool_root.path.clone(),
        });
        let mut report = serde_json::to_value(&assembly_report).unwrap_or_else(|error| {
            tracing::warn!(%error, "failed to serialise delegated assembly report");
            serde_json::json!({ "error": "serialisation failed" })
        });
        if let Some(supports_tools) = &tools_withheld {
            super::record_tools_withheld_snapshot(&mut report, supports_tools);
        }
        if let Some(limit) = self.output_limit {
            super::record_output_limit_snapshot(&mut report, limit);
        }
        if let Some(selection) = &session.delegated_selection {
            report["selection"] = serde_json::to_value(selection)
                .map_err(|error| AgentError::InvalidConfig(error.to_string()))?;
        }
        let _ = self
            .context_event_tx
            .send(crate::websocket::ServerEvent::ContextAssembled {
                turn_id,
                report: assembly_report,
            });
        let model_call_steps = crate::turn_graph::model_call::ModelCallSite::for_turn(
            &self.state,
            &active_graph,
            &step_turn,
            &model_choices,
            &super::configuration::session_tool_output_directory(
                &self.state.config_root,
                &self.topic.location(),
                session.id,
                session.metadata.as_ref(),
            ),
        );
        Ok(DelegatedAssembly {
            tool_dispatcher: dispatcher,
            messages: output.messages,
            report,
            compaction_summariser,
            standing_changes: opened.standing_changes,
            model_call_steps,
            required_step_failure: Some(step_failures.stop_reason()),
            observe_end: observe_end.take(),
        })
    }
}

struct GatewayDelegationSnapshotRecorder {
    state: AppState,
    /// The child's conversation, as the views open on it see the child work.
    live: std::sync::Mutex<super::LiveTurn>,
    /// The report of the child's turn, once it has been recorded.
    report: tokio::sync::Mutex<Option<(Uuid, super::TurnReport)>>,
    /// Why the child's turn has to fail once it has ended: part of its
    /// record was lost, and so was the note that it was.
    lost: std::sync::Mutex<Option<String>>,
}

#[cfg(test)]
struct SnapshotOnlyDelegationRecorder {
    storage: Arc<dyn swage_storage::Storage>,
}

#[cfg(test)]
pub(crate) fn delegation_snapshot_recorder(
    storage: Arc<dyn swage_storage::Storage>,
) -> Arc<dyn DelegationSnapshotRecorder> {
    Arc::new(SnapshotOnlyDelegationRecorder { storage })
}

/// The recorder for one delegation: it shows the child's work on `live` as
/// the child does it, and records what is left once the child has run.
pub(crate) fn delegation_snapshot_recorder_for_state(
    state: AppState,
    live: super::LiveTurn,
) -> Arc<dyn DelegationSnapshotRecorder> {
    Arc::new(GatewayDelegationSnapshotRecorder {
        state,
        live: std::sync::Mutex::new(live),
        report: Default::default(),
        lost: Default::default(),
    })
}

impl GatewayDelegationSnapshotRecorder {
    /// The report of `turn_id`, held from its first event to its last, so
    /// that recording an event does not read back all those before it.
    async fn report(
        &self,
        turn_id: Uuid,
    ) -> Result<tokio::sync::MappedMutexGuard<'_, super::TurnReport>, AgentError> {
        let mut held = self.report.lock().await;
        if held.as_ref().is_none_or(|(held, _)| *held != turn_id) {
            let Some(snapshot) = self.state.storage.get_snapshot(turn_id).await? else {
                return Err(AgentError::InvalidConfig(format!(
                    "delegated turn {turn_id} has no context snapshot for its event"
                )));
            };
            let report = serde_json::from_str(&snapshot).map_err(|error| {
                AgentError::InvalidConfig(format!(
                    "delegated context snapshot is invalid JSON: {error}"
                ))
            })?;
            *held = Some((turn_id, super::TurnReport::read_back(report)));
        }
        Ok(tokio::sync::MutexGuard::map(held, |held| {
            &mut held.as_mut().expect("the report was just put here").1
        }))
    }

    /// Write what has changed of `report`. `Err` says why the turn has to
    /// fail once the child has ended.
    async fn store(
        &self,
        session_id: Uuid,
        turn_id: Uuid,
        report: &mut super::TurnReport,
    ) -> Result<(), String> {
        let storage = self.state.storage.as_ref();
        let stored = report.store(storage, turn_id).await;
        let recorded = record_snapshot_gap(storage, session_id, turn_id, stored).await;
        if let Err(reason) = &recorded {
            self.lost
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get_or_insert_with(|| reason.clone());
        }
        recorded
    }
}

/// Reconstructive record (record_durability.rs): name the gap a failed write
/// leaves. `Err` says why the turn has to fail where even that is lost.
async fn record_snapshot_gap(
    storage: &dyn swage_storage::Storage,
    session_id: Uuid,
    turn_id: Uuid,
    stored: Result<(), swage_core::StorageError>,
) -> Result<(), String> {
    let Err(error) = stored else { return Ok(()) };
    tracing::warn!(%turn_id, %error, "failed to persist delegated context snapshot");
    crate::record_durability::record_reconstruction_gap(
        storage,
        Some(session_id),
        turn_id,
        "delegated_context_snapshot",
        &error,
    )
    .await
    .map_err(|audit_error| {
        format!("delegated context snapshot lost and the loss could not be recorded: {audit_error}")
    })
}

async fn fail_unrecorded_turn(storage: &dyn swage_storage::Storage, turn_id: Uuid, reason: &str) {
    if let Err(error) = storage.force_turn_failure(turn_id, reason).await {
        tracing::error!(%turn_id, %error, "failed to mark delegated turn failed after record loss");
    }
}

/// Record the report of a child that has yet to begin.
async fn persist_delegated_snapshot(
    storage: &dyn swage_storage::Storage,
    session_id: Uuid,
    turn_id: Uuid,
    report: &serde_json::Value,
) -> Result<super::TurnReport, AgentError> {
    let mut held = super::TurnReport::new(report.clone());
    let masked_of = storage.registered_secret_values().current();
    let stored = storage.store_snapshot(turn_id, &report.to_string()).await;
    if stored.is_ok() {
        held.stored_whole(masked_of);
    }
    if let Err(reason) = record_snapshot_gap(storage, session_id, turn_id, stored).await {
        fail_unrecorded_turn(storage, turn_id, &reason).await;
        return Err(AgentError::InvalidConfig(reason));
    }
    Ok(held)
}

#[async_trait::async_trait]
impl DelegationSnapshotRecorder for GatewayDelegationSnapshotRecorder {
    async fn record(
        &self,
        session_id: Uuid,
        turn_id: Uuid,
        report: &serde_json::Value,
    ) -> Result<(), AgentError> {
        let storage = self.state.storage.as_ref();
        let held = persist_delegated_snapshot(storage, session_id, turn_id, report).await?;
        *self.report.lock().await = Some((turn_id, held));
        Ok(())
    }

    fn show(&self, turn_id: Uuid, event: AgentEvent) -> Option<AgentEvent> {
        self.live
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .show(turn_id, event)
    }

    async fn record_event(&self, session_id: Uuid, event: AgentEvent) -> Result<(), AgentError> {
        if let AgentEvent::TurnCompleted {
            turn_id,
            incomplete_account: Some(account),
            ..
        } = &event
        {
            // The recorded partial reply and its account follow what the views
            // were sent as they were written, as the same rows a reload reads.
            super::turn_release::flush_turn_events(&self.state, *turn_id).await;
            let detail = crate::service::ConversationService::new(
                self.state.storage.clone(),
                self.state.topic_store.clone(),
            )
            .get_thread_detail(account.thread_id)
            .await
            .map_err(|error| AgentError::InvalidConfig(error.to_string()))?;
            for message in detail.messages.into_iter().filter(|message| {
                message.turn_id == Some(*turn_id)
                    && (message.origin == swage_storage::MessageOrigin::Assistant
                        || message.id == account.id)
            }) {
                crate::service::announce_appended_message(&self.state, session_id, message);
            }
        }
        // A delegated turn sends its events to this recorder instead of
        // the ordinary projection loop. Price its rounds and auxiliary calls together.
        if let AgentEvent::TurnCompleted {
            turn_id,
            input_tokens,
            output_tokens,
            cached_input,
            ..
        } = &event
        {
            let prices = self.state.active_config().runtime.pricing;
            // Without prices of its own, the turn can still be costed by what
            // the providers of its recorded calls charged.
            let held = if prices.models.is_empty() {
                None
            } else {
                self.report(*turn_id).await.ok()
            };
            let report = held
                .as_ref()
                .map_or(&serde_json::Value::Null, |held| held.value());
            if let Some(cost) = super::projection::compute_turn_cost(
                *turn_id,
                report,
                &prices,
                report["selection"]["model_id"].as_str(),
                *input_tokens,
                *output_tokens,
                *cached_input,
            )
            .await
            {
                self.state
                    .storage
                    .update_cost(*turn_id, swage_storage::TurnCost::whole(cost))
                    .await?;
            }
        }
        if let AgentEvent::RecordIntegrityLost { turn_id, reason } = &event {
            // Constitutive record loss (record_durability.rs): the child has
            // settled, so its gateway coordinator must mark the turn Failed.
            tracing::error!(%turn_id, %reason, "delegated turn record integrity lost");
            let message = format!("The turn's audit record is incomplete: {reason}");
            if let Err(error) = self
                .state
                .storage
                .force_turn_failure(*turn_id, &message)
                .await
            {
                tracing::error!(%turn_id, %error, "failed to mark delegated turn failed after record loss");
            }
            return Ok(());
        }
        let turn_id = match &event {
            AgentEvent::ProviderRequestPrepared { turn_id, .. }
            | AgentEvent::ProviderResponseCaptured { turn_id, .. }
            | AgentEvent::ProviderReasoningCaptured { turn_id, .. }
            | AgentEvent::ProviderAttempt { turn_id, .. }
            | AgentEvent::CompactionApplied { turn_id, .. } => *turn_id,
            _ => return Ok(()),
        };
        // Reasoning comes in many small pieces. They wait for the next event
        // that is written, or the child's end, rather than each cost a write.
        let streamed = matches!(event, AgentEvent::ProviderReasoningCaptured { .. });
        let mut report = self.report(turn_id).await?;
        match event {
            AgentEvent::CompactionApplied { record, .. } => {
                super::projection::append_compaction_record(&self.state, &mut report, record).await;
            }
            event => {
                super::apply_provider_snapshot_event(
                    &self.state,
                    &mut report,
                    event,
                    super::ProviderSnapshotCapturePath::Delegated,
                )
                .await;
            }
        }
        if streamed {
            return Ok(());
        }
        self.store(session_id, turn_id, &mut report)
            .await
            .map_err(AgentError::InvalidConfig)
    }

    async fn child_settled(&self, session_id: Uuid, turn_id: Uuid) {
        if let Some((held, report)) = &mut *self.report.lock().await
            && *held == turn_id
        {
            // A failure is kept in `lost`.
            let _ = self.store(session_id, turn_id, report).await;
        }
        let lost = self
            .lost
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(reason) = lost {
            fail_unrecorded_turn(self.state.storage.as_ref(), turn_id, &reason).await;
        }
    }
}

#[cfg(test)]
#[async_trait::async_trait]
impl DelegationSnapshotRecorder for SnapshotOnlyDelegationRecorder {
    async fn record(
        &self,
        session_id: Uuid,
        turn_id: Uuid,
        report: &serde_json::Value,
    ) -> Result<(), AgentError> {
        persist_delegated_snapshot(self.storage.as_ref(), session_id, turn_id, report)
            .await
            .map(drop)
    }
}

// Execution has settled before this read. A cancellation request alone must
// never tell an open view that the turn has ended.
async fn announce_delegated_outcome(
    state: &AppState,
    session_id: Uuid,
    turn_id: Uuid,
    cause: &AuthorityStop,
    result: &Result<swage_storage::AgentMessage, AgentError>,
) {
    use swage_storage::TurnState;

    let turn = match state.storage.get_turn(turn_id).await {
        Ok(Some(turn)) => turn,
        Ok(None) => return,
        Err(error) => {
            tracing::warn!(%turn_id, %error, "could not read delegated outcome for the open view");
            return;
        }
    };
    let event = match turn.state {
        TurnState::Completed | TurnState::Incomplete => ServerEvent::TurnComplete {
            turn_id,
            incomplete_reason: (turn.state == TurnState::Incomplete).then(|| "max_tokens".into()),
            input_tokens: None,
            output_tokens: None,
            cost_microcents: None,
            structured_output: turn.structured_output,
        },
        TurnState::Cancelled => {
            if let Some(message) = cause.permission_message()
                && let Some(reason) = super::projection::record_failure_explanation(
                    state, session_id, turn_id, message,
                )
                .await
            {
                tracing::error!(%reason, %turn_id, "delegated stop explanation lost");
            }
            ServerEvent::Cancelled { turn_id }
        }
        TurnState::Failed if turn.provider_failure.is_some() => ServerEvent::TurnFailed {
            turn_id,
            code: "agent_error".into(),
            message: turn
                .failure_message
                .unwrap_or_else(|| turn.state.to_string()),
            provider_failure: turn.provider_failure,
        },
        TurnState::Failed | TurnState::Refused | TurnState::Interrupted => ServerEvent::Error {
            code: match turn.state {
                TurnState::Refused => "provider_refused",
                TurnState::Interrupted => "turn_interrupted",
                _ => "agent_error",
            }
            .into(),
            message: match result {
                Ok(message) => message.payload["error"]
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| turn.state.to_string()),
                Err(error) => error.to_string(),
            },
        },
        _ => return,
    };
    // The recorded reply, partial or whole, goes ahead of the ending, so a
    // view that opened too late for the turn has it before the turn settles.
    match crate::service::ConversationService::new(state.storage.clone(), state.topic_store.clone())
        .get_thread_detail(turn.thread_id)
        .await
    {
        Ok(detail) => {
            for message in detail.messages.into_iter().filter(|message| {
                message.turn_id == Some(turn_id)
                    && (message.origin == swage_storage::MessageOrigin::Assistant
                        || (message.origin == swage_storage::MessageOrigin::Delegation
                            && message.failure_message.is_some()))
            }) {
                state
                    .send_to_session(
                        session_id,
                        &ServerEvent::MessageAppended {
                            session_id,
                            message,
                        },
                    )
                    .await;
            }
        }
        Err(error) => {
            tracing::warn!(%turn_id, %error, "could not read delegated reply for the open view");
        }
    }
    state.send_to_session(session_id, &event).await;
}

// Both completion modes publish their child session through the same stop
// registry; the executor owns the token and its lifetime remains the turn's.
// `events` carries what the child does, which its conversation is shown from
// the moment the child holds it.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn track_delegated_session(
    state: &AppState,
    token: CancellationToken,
    withdrawal: CancellationToken,
    stopped: CancellationToken,
    cause: AuthorityStop,
    events: mpsc::UnboundedReceiver<ServerEvent>,
    mut started_rx: tokio::sync::oneshot::Receiver<swage_agent::ChildStart>,
    forward_started: Option<tokio::sync::oneshot::Sender<swage_agent::DetachedDelegation>>,
    new_name: Option<NewName>,
    mut execution: std::pin::Pin<
        Box<impl std::future::Future<Output = Result<swage_storage::AgentMessage, AgentError>>>,
    >,
) -> Result<swage_storage::AgentMessage, AgentError> {
    tokio::select! {
        biased;
        started = &mut started_rx => {
            match started {
                Ok(swage_agent::ChildStart { child, registered }) => {
                    let session_id = child.child_session_id;
                    let turn_id = child.child_turn_id;
                    // From here the child is settled whatever becomes of the
                    // call that sent it, which can be dropped at any wait.
                    state.child_turn_ends.watch(turn_id);
                    let costs = crate::completion_record::turn_cost::TurnCosts::watch(state, turn_id);
                    let mut registration = RegisteredChild { work: LiveWork::current().unwrap_or_default(), state: state.clone(), session_id, turn_id, owner: None, settled: false, cause, costs };
                    // The name is kept before the child does any work, so what
                    // it comes to know is found under it after a restart.
                    if let Some(name) = new_name
                        && let Err(error) = name.record(state, &child).await
                    {
                        // Losing the name only costs the agent the ability to
                        // come back to the child, so the work goes ahead.
                        tracing::warn!(%error, child = name.name, "could not record the named child");
                    }
                    // A named child can be sent its next task before its last
                    // one has let the conversation go. It begins once it holds
                    // that, so a Stop and an open view both reach it.
                    let holding = state.turn_ownership.session(session_id);
                    registration.owner = match holding.claim_when_free(&token).await {
                        Some(claim) => {
                            let owner = claim.start_delegated(turn_id, token, withdrawal, stopped);
                            let opening = ServerEvent::TurnStarted {
                                turn_id,
                                thread_id: child.child_thread_id,
                                client_id: None,
                                began_ms_ago: None,
                            };
                            crate::turn_queue::relay_turn_to_session(
                                state, session_id, turn_id, opening, events, None,
                            )
                            .await;
                            Some(owner)
                        }
                        // Cancelled as it waited, so it ends without starting.
                        None => None,
                    };
                    crate::service::announce_session_updated(&state.broadcast, session_id);
                    if let Some(sender) = forward_started { let _ = sender.send(child); }
                    // From here a Stop reaches the child, which may begin.
                    let _ = registered.send(());
                    let result = execution.await;
                    // The guard stays armed until the child has handed its
                    // session on: a stop can drop this future while it settles.
                    // An agent sent a task answers once, so one that was cut
                    // short leaves no helpers of its own at work.
                    if state.active_helpers.cancel_for_turn(turn_id) > 0 {
                        announce_active_helpers(state, session_id);
                    }
                    deliver_after_delegated_turn(state, session_id, turn_id).await;
                    super::turn_release::flush_turn_events(state, turn_id).await;
                    announce_delegated_outcome(state, session_id, turn_id, &registration.cause, &result).await;
                    registration.settled = true;
                    match registration.owner.take() {
                        Some(owner) => {
                            if let Some(permission) = super::turn_release::hand_off(state, owner, None).await {
                                crate::turn_queue::spawn_drain_after(state.clone(), permission);
                            }
                        }
                        None => drain_queue_after_delegated_turn(state, session_id, turn_id).await,
                    }
                    result
                }
                Err(_) => execution.await,
            }
        }
        // A child waits to be registered before it runs, so one that ends here
        // failed before it had a turn to track.
        result = &mut execution => result,
    }
}

/// Coordinates registration and release of an active detached helper between
/// the spawning parent call and the child's completion callback so an
/// instant-finishing child can never leave a stale entry registered.
#[derive(Default)]
struct HelperSlot {
    guard: Option<ActiveHelperGuard>,
    finished: bool,
}

impl HelperSlot {
    fn arm(
        slot: &Arc<std::sync::Mutex<Self>>,
        registry: &Arc<ActiveHelpers>,
        helper: ActiveHelper,
    ) -> bool {
        let mut locked = slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if locked.finished {
            return false;
        }
        locked.guard = Some(registry.register(helper));
        true
    }

    fn finish(slot: &Arc<std::sync::Mutex<Self>>) {
        let guard = {
            let mut locked = slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            locked.finished = true;
            locked.guard.take()
        };
        if let Some(guard) = guard {
            guard.finish();
        }
    }
}

/// Deliver a detached child's Result to its parent's thread as it is written,
/// releasing its `ActiveHelperGuard` first so any waiter (`delegate_wait` or
/// `PendingTurnHelpers`) wakes only after the durable Result row is readable.
fn deliver_written_result(
    state: AppState,
    helper_slot: Arc<std::sync::Mutex<HelperSlot>>,
    parent_session_id: Uuid,
) -> swage_agent::ObserveWrittenResult {
    Arc::new(move |result| {
        let state = state.clone();
        let helper_slot = Arc::clone(&helper_slot);
        let parent_thread = result
            .payload
            .get("parent_thread_id")
            .and_then(|value| value.as_str())
            .and_then(|value| Uuid::parse_str(value).ok());
        Box::pin(async move {
            HelperSlot::finish(&helper_slot);
            announce_active_helpers(&state, parent_session_id);
            if let Some(parent_thread) = parent_thread
                && let Err(error) =
                    super::detached_delivery::deliver_on_arrival(&state, parent_thread).await
            {
                tracing::warn!(%error, %parent_thread, "a detached result could not be delivered as it arrived; the parent's next turn delivers it");
            }
        })
    })
}

/// Deliver, as a delegated child's turn ends, what its own detached
/// children left waiting for it, attached to that turn as any turn's ending
/// delivers them. A failed delivery leaves them waiting for the child's next
/// turn.
async fn deliver_after_delegated_turn(state: &AppState, session_id: Uuid, turn_id: Uuid) {
    let delivered = match state.storage.get_turn(turn_id).await {
        Ok(Some(turn)) => {
            super::detached_delivery::deliver_detached_results(
                state,
                session_id,
                &turn.agent_id,
                turn.thread_id,
                super::detached_delivery::DeliveryPoint::Turn(turn_id),
            )
            .await
        }
        Ok(None) => Ok(()),
        Err(error) => Err(error.into()),
    };
    if let Err(error) = delivered {
        tracing::warn!(%error, %turn_id, "detached results that ended during a delegated turn could not be delivered with it; its next turn delivers them");
    }
}

/// A delegated child, from the moment its turn is made until it is settled,
/// holding its session once that is free. A Wait-mode child is awaited
/// inside its parent's tool call, which is dropped when the parent is stopped;
/// the child's execution goes with it. Dropped before its owner hands the
/// session on, the registration records a running child's turn as cancelled,
/// sets the child's thread idle, tells its open view, and frees the session,
/// so the child is not shown or treated as running afterwards and takes its
/// next message. Where its execution went before telling the child's
/// `turn_end` hooks — whether or not the child had settled its own turn —
/// the registration tells them, so they are told once. Its queue stays
/// standing, as after any stop.
struct RegisteredChild {
    work: LiveWork,
    cause: AuthorityStop,
    state: AppState,
    session_id: Uuid,
    turn_id: Uuid,
    /// `None` while the child waits for its session, which its last task may
    /// still be letting go of.
    owner: Option<super::ownership::OwnedTurn>,
    /// Whether the child's ending was seen to, leaving nothing for a drop.
    settled: bool,
    /// Keeps the child's cost open until its end hooks have been told.
    costs: crate::completion_record::turn_cost::TurnCosts,
}

/// Which registered delegated children have had their `turn_end` hooks told.
/// A child is watched while its [`RegisteredChild`] stands, so the child's
/// executor and the registration's cleanup, whichever comes to it, tell the
/// child's end hooks once between them. A child not watched is told by its
/// executor alone.
#[derive(Default)]
pub(crate) struct ChildTurnEnds(std::sync::Mutex<std::collections::HashMap<Uuid, bool>>);

impl ChildTurnEnds {
    fn entries(&self) -> std::sync::MutexGuard<'_, std::collections::HashMap<Uuid, bool>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn watch(&self, turn_id: Uuid) {
        self.entries().insert(turn_id, false);
    }

    /// Take the telling of `turn_id`'s end: false where it was already told.
    pub(crate) fn claim(&self, turn_id: Uuid) -> bool {
        match self.entries().get_mut(&turn_id) {
            Some(told) => !std::mem::replace(told, true),
            None => true,
        }
    }

    /// Stop watching `turn_id`, returning whether its end was told.
    fn forget(&self, turn_id: Uuid) -> bool {
        self.entries().remove(&turn_id).unwrap_or(false)
    }
}

impl Drop for RegisteredChild {
    fn drop(&mut self) {
        let cause = self.cause.clone();
        let told = self.state.child_turn_ends.forget(self.turn_id);
        if self.settled {
            return;
        }
        let owner = self.owner.take();
        let (state, session_id, turn_id) = (self.state.clone(), self.session_id, self.turn_id);
        let costs = self.costs.clone();
        // Drop is synchronous; the cleanup awaits storage and the registry.
        // Shutdown waits for it, so the child's ending is not lost at exit.
        let record_writes = self.state.record_writes.clone();
        std::mem::drop(record_writes.spawn(self.work.clone().within(async move {
            use swage_storage::TurnState;
            let _costs = costs;
            if state.active_helpers.cancel_for_turn(turn_id) > 0 {
                announce_active_helpers(&state, session_id);
            }
            match state.storage.get_turn(turn_id).await {
                Ok(Some(turn)) => {
                    // The child's agent went with its execution, so its
                    // ending — calls and idle thread with it — is written
                    // here in one write: cancelled where a Stop reached it or
                    // its ancestors, else interrupted with the shutdown's
                    // reason when the gateway is stopping, else cancelled. A
                    // turn already ended keeps its ending.
                    let already_stopped = !turn.state.is_terminal()
                        && state
                            .storage
                            .end_stopped_turn(turn.thread_id, turn_id)
                            .await
                            .unwrap_or(false);
                    let settled = if already_stopped {
                        true
                    } else {
                        let ending = match state.turn_interruption.get() {
                            Some(reason) => {
                                swage_storage::model::TurnEnding::ShutDown(reason.clone())
                            }
                            None => swage_storage::model::TurnEnding::Cancelled,
                        };
                        match state
                            .storage
                            .end_turn(turn.thread_id, turn_id, None, Vec::new(), ending)
                            .await
                        {
                            Ok(_) => true,
                            Err(error) => {
                                tracing::warn!(%turn_id, %error, "could not record a dropped delegated turn's ending");
                                false
                            }
                        }
                    };
                    // One that never held its session had not begun.
                    if settled && !told && owner.is_some() {
                        super::tell_turn_end(&state, session_id, turn_id, None, None).await;
                    }
                }
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(%turn_id, %error, "could not read a dropped delegated turn");
                }
            }
            super::turn_release::flush_turn_events(&state, turn_id).await;
            announce_delegated_outcome(&state, session_id, turn_id, &cause, &Err(AgentError::Cancelled))
                .await;
            super::turn_release::forget_turn_events(&state, turn_id).await;
            // A stopped child leaves its queue standing unless new work arrived
            // after the Stop.
            if let Some(owner) = owner
                && let Some(permission) = owner.release(TurnState::Cancelled).await
            {
                crate::turn_queue::spawn_drain_after(state.clone(), permission);
            }
            crate::service::announce_session_updated(&state.broadcast, session_id);
        })));
    }
}

/// The approval registrar for a delegated child. A child has no coordinator to
/// signal its approvals, so they are signalled here: views of running work
/// hear the child's session change when a request starts waiting on the person
/// and again when it is answered or expires.
fn signalling_approval_registrar(state: AppState) -> swage_agent::ApprovalChannelRegistrar {
    let register = build_approval_registrar(state.approval_channels.clone());
    Arc::new(move |approval_id, sender| {
        let registration = register(approval_id, sender);
        let ended = state.clone();
        let asked = state.clone();
        let login_marks = Arc::clone(&registration.login_marks);
        let mut child = swage_agent::approval::ApprovalChannelRegistration::new(move || {
            drop(registration);
            announce_approval_session(&ended, approval_id);
        });
        child.login_marks = login_marks;
        child.when_asked(move || announce_approval_session(&asked, approval_id))
    })
}

/// Signal the session where the question was asked.
fn announce_approval_session(state: &AppState, approval_id: Uuid) {
    let state = state.clone();
    tokio::spawn(async move {
        let session_id = state
            .storage
            .get_approval(approval_id)
            .await
            .ok()
            .flatten()
            .and_then(|approval| approval.session_id);
        match session_id {
            Some(session_id) => {
                crate::service::announce_session_updated(&state.broadcast, session_id)
            }
            None => {
                tracing::warn!(%approval_id, "could not find the session of a delegated approval")
            }
        }
    });
}

/// Start the child session's queued work once its delegated turn has settled,
/// unless the turn was stopped or interrupted, which leaves the queue standing.
async fn drain_queue_after_delegated_turn(state: &AppState, session_id: Uuid, turn_id: Uuid) {
    match state.storage.get_turn(turn_id).await {
        Ok(Some(turn)) => {
            if crate::turn_queue::drains_queue_after(turn.state) {
                crate::turn_queue::spawn_drain(state.clone(), session_id);
            }
        }
        Ok(None) => {
            tracing::warn!(%turn_id, "delegated turn missing; its queue was not drained");
        }
        Err(error) => {
            tracing::warn!(%turn_id, %error, "could not read delegated outcome for queue drain");
        }
    }
}

#[derive(Clone)]
pub(crate) struct GatewayDelegationHandler {
    pub(crate) cause: AuthorityStop,
    state: AppState,
    /// What the turn that hands on its work may use.
    access: Option<Arc<super::TurnAccess>>,
    pub(super) active_delegations: swage_agent::ActiveDelegations,
    depth: u64,
    depth_limit: Option<u64>,
}

impl GatewayDelegationHandler {
    /// What a turn hands its work on through. `access` is what that turn may
    /// use, and so the most any child of it has.
    pub(crate) fn new(state: AppState, access: Arc<super::TurnAccess>) -> Self {
        Self {
            access: Some(access),
            ..Self::unlimited(state)
        }
    }

    /// One that hands on no limits, for a test whose sending turn is only a
    /// row.
    #[cfg(test)]
    pub(crate) fn unlimited_for_tests(state: AppState) -> Self {
        Self::unlimited(state)
    }

    /// The limits work handed on now keeps.
    async fn limits(&self) -> super::Limits {
        match &self.access {
            Some(access) => access.hand_on().await,
            None => super::Limits::NONE,
        }
    }

    fn unlimited(state: AppState) -> Self {
        Self {
            state,
            access: None,
            active_delegations: swage_agent::active_delegations(),
            cause: AuthorityStop::default(),
            depth: 0,
            depth_limit: None,
        }
    }

    pub(crate) fn with_stop(mut self, cause: AuthorityStop) -> Self {
        self.cause = cause;
        self
    }

    async fn check_depth(
        &self,
        depth: u64,
        limit: u64,
        target_agent_id: &str,
        delegate_call_id: &str,
        sender_turn_id: Uuid,
        sender_session_id: Uuid,
    ) -> Result<(), AgentError> {
        if depth <= limit {
            return Ok(());
        }
        let reason = format!("delegation depth {depth} exceeds the limit {limit}");
        self.state.storage.create_audit_event(swage_storage::NewAuditEvent {
            id: Uuid::new_v4().to_string(), session_id: Some(sender_session_id),
            entity_kind: "delegation".into(), entity_id: delegate_call_id.to_owned(),
            event_kind: "delegation_refused".into(), summary: reason.clone(),
            metadata: serde_json::json!({"turn_id": sender_turn_id, "target_agent_id": target_agent_id,
                "depth": depth, "limit": limit, "reason": reason}),
        }).await?;
        Err(AgentError::InvalidConfig(reason))
    }
}

/// The effort a new delegated child starts at: the default effort of the
/// model its configuration selects (the model's own, else its listing's),
/// resolved as an ordinary turn's is against what that model and the
/// provider that serves it support, with the request fields the model names.
/// Every entry point that starts a delegated child reads it here, so a
/// conversation's delegation and one sent through the messages API run the
/// same model at the same effort.
pub(crate) fn default_delegated_effort(
    resolved: &swage_config::ResolvedConfig,
    provider: &dyn swage_provider::LlmProvider,
) -> Option<swage_core::ResolvedEffort> {
    let requested = resolved
        .model_default_effort(resolved.models.default_model()?)?
        .value;
    Some(super::runtime_launch::resolve_turn_effort(
        resolved,
        &resolved.models.default,
        Some(provider),
        requested,
    ))
}

/// Admit a child's turn whose session runs as its executor says of its own
/// choice, while the work of its sender still leaves it `limit`.
pub(crate) fn admit_delegation(
    state: AppState,
    work: crate::work_behind::Behind,
    limit: Option<PermissionChoice>,
    cause: AuthorityStop,
) -> swage_agent::delegation::AdmitDelegation {
    Arc::new(move |session_id, choice, stop| {
        let state = state.clone();
        let work = work.clone();
        let cause = cause.clone();
        Box::pin(async move {
            let admission = state
                .session_authority
                .admit_with_stop(session_id, stop, &cause)
                .await;
            let session = state
                .storage
                .get_session(session_id)
                .await?
                .ok_or(AgentError::SessionNotFound(session_id))?;
            let still = crate::permission_preset::limit_in(&state, &session, &work)
                .await
                .map_err(|error| AgentError::InvalidConfig(error.to_string()))?;
            if session.permission_choice() != Some(choice) || still != limit {
                return Err(AgentError::InvalidConfig(
                    "the delegated session's permission preset changed while starting its turn"
                        .into(),
                ));
            }
            Ok(admission as swage_agent::delegation::DelegationAdmission)
        })
    })
}

fn delegate_message_payload(
    composition: DispatchContextComposition,
    task: &str,
    task_definition: Option<&str>,
) -> Result<serde_json::Value, AgentError> {
    let mut payload = serde_json::to_value(composition).map_err(|error| {
        AgentError::InvalidConfig(format!(
            "failed to encode delegated context composition: {error}"
        ))
    })?;
    payload["task"] = serde_json::json!(task);
    payload["task_definition"] = serde_json::json!(task_definition);
    Ok(payload)
}

#[async_trait::async_trait]
impl DelegationHandler for GatewayDelegationHandler {
    async fn handle_delegation(
        &self,
        target_agent_id: &str,
        task: &str,
        task_definition: Option<&str>,
        context: Option<serde_json::Value>,
        cwd: Option<String>,
        isolation: Option<swage_protocol::client::workflow::WorkerIsolation>,
        skills: Option<Vec<String>>,
        child: Option<&str>,
        composition: DispatchContextComposition,
        delegate_call_id: &str,
        delegate_record_id: Option<uuid::Uuid>,
        sender_agent_id: &str,
        sender_turn_id: Uuid,
        topic_id: Uuid,
        cancel_token: CancellationToken,
        completion_mode: DelegateCompletionMode,
        light_work: bool,
    ) -> Result<DelegationOutcome, AgentError> {
        let topic = self.state.topic_store.get(topic_id).await?.ok_or_else(|| {
            AgentError::InvalidConfig(format!("delegation topic {topic_id} no longer exists"))
        })?;
        let selected =
            crate::service::admitted_agent_selector(&self.state, topic_id, target_agent_id)
                .await
                .map_err(|error| AgentError::InvalidConfig(error.to_string()))?;
        let target_agent_id = selected.as_str();
        let sender_filesystem_authority =
            self.filesystem_authority_for_turn(sender_turn_id).await?;
        let active_workspace_attachment_id =
            sender_filesystem_authority.active_workspace_attachment_id;
        let sender_session_id = sender_filesystem_authority.session_id;
        let sender_config = load_session_config(&self.state, &topic.location(), sender_agent_id)
            .map_err(|error| {
                AgentError::InvalidConfig(format!(
                    "failed to load dispatch bound for agent {sender_agent_id:?}: {error}"
                ))
            })?;
        let depth_limit = self
            .depth_limit
            .unwrap_or(sender_config.runtime.sessions.max_delegation_depth);
        let child_depth = self.depth + 1;
        let cause = self.cause.child();
        let existing_named_child = match child {
            Some(name) => {
                resolve_named_child(
                    &self.state,
                    sender_session_id,
                    sender_filesystem_authority.thread_id,
                    name,
                    target_agent_id,
                )
                .await?
            }
            None => None,
        };
        self.check_depth(
            child_depth,
            depth_limit,
            target_agent_id,
            delegate_call_id,
            sender_turn_id,
            sender_session_id,
        )
        .await?;
        let read_child_option = |key: &str| -> Result<Option<serde_json::Value>, AgentError> {
            existing_named_child
                .as_ref()
                .map(|child| {
                    child.metadata.get(key).cloned().ok_or_else(|| {
                        AgentError::InvalidConfig(format!(
                            "named child is missing its fixed {key} creation record"
                        ))
                    })
                })
                .transpose()
        };
        let task_definition = match existing_named_child.as_ref() {
            Some(child) => child.session.dispatch_bounds.task_definition_id.clone(),
            None => task_definition.map(str::to_owned),
        };
        let cwd = match read_child_option(DELEGATED_CHILD_REQUESTED_CWD_METADATA_KEY)? {
            Some(value) => serde_json::from_value(value).map_err(|error| {
                AgentError::InvalidConfig(format!("named child has invalid fixed cwd: {error}"))
            })?,
            None => cwd,
        };
        let isolation = match read_child_option(DELEGATED_CHILD_ISOLATION_METADATA_KEY)? {
            Some(value) => serde_json::from_value(value).map_err(|error| {
                AgentError::InvalidConfig(format!(
                    "named child has invalid fixed isolation: {error}"
                ))
            })?,
            None => isolation,
        };
        let skills = match read_child_option(DELEGATED_CHILD_SKILLS_METADATA_KEY)? {
            Some(value) => serde_json::from_value(value).map_err(|error| {
                AgentError::InvalidConfig(format!("named child has invalid fixed skills: {error}"))
            })?,
            None => skills,
        };
        let composition = match read_child_option(DELEGATED_CHILD_COMPOSITION_METADATA_KEY)? {
            Some(value) => serde_json::from_value(value).map_err(|error| {
                AgentError::InvalidConfig(format!(
                    "named child has invalid fixed context composition: {error}"
                ))
            })?,
            None => composition,
        };

        let (target_resolved, browser) = {
            let _settings = self.state.config_updates.lock().await;
            let target_resolved =
                load_agent_config(&self.state, &topic.location(), target_agent_id, topic_id, None)
                    .await
                    .map_err(|error| {
                        AgentError::InvalidConfig(format!(
                            "failed to load config for delegated agent '{target_agent_id}' in topic '{}': {error}",
                            topic.slug
                        ))
                    })?;
            let browser = self
                .state
                .browser_runtime
                .for_turn(String::new(), &target_resolved)
                .await
                .map_err(|error| AgentError::InvalidConfig(error.to_string()))?;
            (target_resolved, browser)
        };
        let agent_choice =
            super::agent_model_choice(&self.state, &topic.location(), target_agent_id, topic_id)
                .await
                .map_err(|error| AgentError::InvalidConfig(error.to_string()))?;
        let task_record = match task_definition.as_deref() {
            Some(id) => Some(
                crate::service::resolve_task_definition(self.state.storage.as_ref(), id)
                    .await
                    .map_err(|error| AgentError::InvalidConfig(error.to_string()))?,
            ),
            None => None,
        };
        let task_names_model = task_record
            .as_ref()
            .and_then(|definition| definition.model_id.as_deref())
            .is_some_and(|model| !model.trim().is_empty());
        // Work on the conversation's model runs in the catalogue that model
        // came from, so what the child's own offers says nothing of it.
        let on_the_conversations_model = match existing_named_child.as_ref() {
            Some(child) => child
                .session
                .delegated_selection
                .as_ref()
                .is_some_and(|selection| {
                    selection.model_source
                        == Some(swage_storage::DelegatedModelSource::Conversation)
                }),
            None => !task_names_model && !agent_choice.names_model,
        };
        if !on_the_conversations_model {
            // Nobody can choose another model while every model is switched
            // off, so that is said before any remedy that asks for one.
            super::ensure_any_model_offered(
                &target_resolved.models,
                &format!("delegated agent '{target_agent_id}'"),
                "Switch one on and try again.",
            )
            .map_err(|error| AgentError::InvalidConfig(error.to_string()))?;
        }
        let fixed_selection = existing_named_child
            .as_ref()
            .map(|child| {
                if let Some(choice) = &child.session.unmatched_model_choice {
                    return Err(AgentError::InvalidConfig(format!(
                        "The named child's previous model choice '{choice}' could not be matched during upgrade. Start a new child under a different name with an offered model."
                    )));
                }
                child.session.delegated_selection.clone().ok_or_else(|| {
                    AgentError::InvalidConfig("named child has no creation selection".into())
                })
            })
            .transpose()?;
        let mut prompt_decision = None;
        let mut target_resolved = match task_record {
            Some(mut definition) => {
                if fixed_selection.is_some() {
                    // The permissions still resolve on every call; the child's
                    // model and prompt choice belong to its creation record.
                    definition.model_id = None;
                } else {
                    let decision = crate::experimentation::select_variant(
                        &target_resolved.experimentation,
                        crate::experimentation::LOCATION_TASK_PROMPT,
                        &[],
                        "definition",
                        sender_turn_id,
                    )
                    .map_err(|error| AgentError::InvalidConfig(error.to_string()))?;
                    prompt_decision = Some(decision);
                }
                super::apply_task_definition(target_resolved, &definition, &self.state.tool_names())
                    .map_err(|error| AgentError::InvalidConfig(error.to_string()))?
            }
            None => target_resolved,
        };
        // A continued child runs as its own session does: as it started, or
        // as it was switched to since. A new one starts no freer than its
        // sender runs. This turn of either is then held to what the turn
        // delegating to it could use. Its configuration and its dispatcher
        // both follow.
        let work = super::HandedWork {
            limits: self.limits().await,
            behind: crate::work_behind::of_request(
                &self.state,
                sender_session_id,
                Some(crate::work_behind::Asker::Turn(sender_turn_id)),
            )
            .await
            .map_err(work_unread)?,
        };
        let unsettled = |error: GatewayError| AgentError::InvalidConfig(error.to_string());
        let continued = existing_named_child.as_ref().map(|child| &child.session);
        let default = target_resolved.permission_choice();
        let session_preset = match continued {
            Some(session) => {
                crate::permission_preset::settle(self.state.storage.as_ref(), session, default)
                    .await
            }
            None => {
                let came_with = self.access.as_ref().and_then(|access| access.came_with());
                crate::permission_preset::for_session_opened_by(
                    &self.state,
                    default,
                    &work.behind,
                    came_with,
                )
                .await
            }
        }
        .map_err(unsettled)?;
        target_resolved.set_permission_choice(session_preset);
        let held_to = match continued {
            Some(session) => {
                crate::permission_preset::limit_in(&self.state, session, &work.behind).await
            }
            None => crate::permission_preset::limit_of(&self.state, &work.behind).await,
        }
        .map_err(unsettled)?;
        let handed_on = work
            .take_up(&self.state, continued, &mut target_resolved)
            .await
            .map_err(unsettled)?;
        let super::HandedWork {
            limits,
            behind: work,
        } = work;
        let limits_handed_on = limits.stored();
        let retain_effort = fixed_selection.is_some();
        let mut conversation_effort = None;
        let mut selection = match fixed_selection {
            Some(selection) => {
                super::restore_child_model(&self.state, &mut target_resolved, &selection)
                    .await
                    .map_err(|error| AgentError::InvalidConfig(error.to_string()))?;
                if !selection.model_key.is_empty() {
                    super::ensure_model_offered(
                        &target_resolved.models,
                        &selection.model_key,
                        "The named child's model",
                        "Start a new child under a different name with an offered model.",
                    )
                    .map_err(|error| AgentError::InvalidConfig(error.to_string()))?;
                }
                selection
            }
            None => {
                let sender_session = self
                    .state
                    .storage
                    .get_session(sender_session_id)
                    .await?
                    .ok_or(AgentError::SessionNotFound(sender_session_id))?;
                let conversation = super::conversation_model(&self.state, &sender_session)
                    .await
                    .map_err(|error| AgentError::InvalidConfig(error.to_string()))?;
                let settled = super::settle_child_model(
                    &mut target_resolved,
                    super::ChildModelRequest {
                        task_names_model,
                        light: light_work || agent_choice.light_work,
                    },
                    agent_choice.names_model,
                    conversation,
                );
                conversation_effort = settled.effort;
                // A child on the conversation's model is refused by that
                // model's name before anything else can refuse it in other
                // words, even where it was the last model offered.
                if settled.source == swage_storage::DelegatedModelSource::Conversation {
                    super::ensure_model_offered(
                        &target_resolved.models,
                        &target_resolved.models.default,
                        "The conversation's model",
                        "Switch it back on, or choose an offered model for the conversation.",
                    )
                    .map_err(|error| AgentError::InvalidConfig(error.to_string()))?;
                }
                super::ensure_some_model_offered(
                    &target_resolved.models,
                    &format!("delegated agent '{target_agent_id}'"),
                    "Switch one on and try again.",
                )
                .map_err(|error| AgentError::InvalidConfig(error.to_string()))?;
                if !target_resolved.models.default.is_empty() {
                    super::ensure_model_offered(
                        &target_resolved.models,
                        &target_resolved.models.default,
                        &format!("The model configured for delegated agent '{target_agent_id}'"),
                        "Choose a task with an offered model or update the delegated agent's model.",
                    )
                    .map_err(|error| AgentError::InvalidConfig(error.to_string()))?;
                }
                super::delegated_selection(&self.state, &target_resolved, &settled, prompt_decision)
            }
        };
        target_resolved.models.default = selection.model_key.clone();
        tokio::select! {
            () = cancel_token.cancelled() => return Err(AgentError::Cancelled),
            result = crate::settings::model_check::prepare_selected_model(
                &self.state, &mut target_resolved, Some(work.requested().to_vec()),
            ) => result?,
        }
        let child_provider =
            crate::startup::selected_model_provider(&self.state, &target_resolved).await;
        if !retain_effort {
            // A child on its conversation's model starts at the effort the
            // conversation chose for it, where it chose one.
            selection.effort = match conversation_effort {
                Some(requested) => Some(super::runtime_launch::resolve_turn_effort(
                    &target_resolved,
                    &target_resolved.models.default,
                    Some(child_provider.as_ref()),
                    requested,
                )),
                None => default_delegated_effort(&target_resolved, child_provider.as_ref()),
            };
        }
        resolve_requested_skills_for_agent(
            &topic.location(),
            target_agent_id,
            Some(resolve_swage_root(&self.state)),
            &self.state.skill_switches.current(),
            skills.as_deref().unwrap_or_default(),
        )
        .map_err(AgentError::InvalidConfig)?;

        let mut bounds = dispatch_bounds_for_turn(&self.state, sender_turn_id)
            .await
            .map_err(|error| AgentError::InvalidConfig(error.to_string()))?
            .for_child(sender_agent_id);
        bounds.task_definition_id = task_definition.clone();
        let mut session_metadata = serde_json::json!({});
        session_metadata[DELEGATED_CHILD_REQUESTED_CWD_METADATA_KEY] = serde_json::json!(cwd);
        session_metadata[DELEGATED_CHILD_ISOLATION_METADATA_KEY] = serde_json::json!(isolation);
        session_metadata[DELEGATED_CHILD_SKILLS_METADATA_KEY] = serde_json::json!(skills);
        session_metadata[DELEGATED_CHILD_COMPOSITION_METADATA_KEY] =
            serde_json::to_value(&composition).map_err(|error| {
                AgentError::InvalidConfig(format!(
                    "failed to record named child context composition: {error}"
                ))
            })?;
        let child_effort = selection.effort.clone();
        let effective_target_resolved = apply_dispatch_bounds(
            &self.state,
            &topic.location(),
            topic_id,
            target_resolved.clone(),
            &bounds.agent_ids,
            &format!("delegated agent {target_agent_id:?}"),
        )
        .await
        .map_err(|error| AgentError::InvalidConfig(error.to_string()))?;
        let effective_target_resolved = apply_dispatch_task_bounds(
            &self.state,
            effective_target_resolved,
            &bounds.task_definition_ids,
            &format!("delegated agent {target_agent_id:?}"),
        )
        .await
        .map_err(|error| AgentError::InvalidConfig(error.to_string()))?;
        let effective_target_resolved = apply_workflow_call_tools(
            effective_target_resolved,
            bounds.tools.as_deref(),
            &self.state.tool_names(),
        );

        match existing_named_child.as_ref() {
            Some(existing) => session_metadata = existing.metadata.clone(),
            None => crate::session_lineage::keep_what_opens(
                &self.state,
                sender_session_id,
                &work,
                &mut session_metadata,
            )
            .await
            .map_err(work_unread)?,
        }
        let output_owner = existing_named_child
            .as_ref()
            .map_or_else(Uuid::new_v4, |child| child.session.id);
        // The helper has no session ID on its first call. Use its recorded
        // output folder for work too, so later calls and deletion find it.
        if existing_named_child.is_none() {
            session_metadata[TOOL_OUTPUT_DIRECTORY_METADATA_KEY] = serde_json::Value::String(
                super::configuration::delegated_tool_output_name(output_owner),
            );
        }
        let place = crate::question::place_without_session(
            work.schedule_id,
            &topic,
            target_agent_id,
            bounds.task_definition_id.clone(),
        );
        let (mut target_agent_config, mut tool_root) = build_agent_config_for_topic_workspace(
            &self.state,
            target_agent_id.to_string(),
            &target_resolved,
            Some(&session_metadata),
            &topic,
            output_owner,
            active_workspace_attachment_id,
            &crate::question::SessionAnswers::load_at(&self.state, &place).await,
            handed_on.as_ref(),
        )
        .await;
        target_agent_config.question_place = place.clone();
        target_agent_config.model_id = Some(selection.model_id.clone());
        let output_limit = super::runtime_launch::settle_output_limit(
            &target_resolved,
            child_provider.as_ref(),
            &mut target_agent_config,
        );
        let mut worktree_owner_id = None;
        // Whether this work may have the directory it is given.
        let may_use = |placement: &ResolvedWorkerDirectory| {
            (handed_on.as_ref()).is_none_or(|handed_on| handed_on.reads(&placement.path))
                && !WaitingFolders::of(&target_resolved, []).holds(&placement.path)
        };
        let placement = if existing_named_child.is_some() {
            reauthorise_named_child_placement(
                &self.state,
                topic_id,
                sender_turn_id,
                sender_session_id,
                active_workspace_attachment_id,
                sender_filesystem_authority.placement.as_ref(),
                &session_metadata,
            )
            .await?
        } else {
            match isolation {
                None => match cwd.as_deref() {
                    Some(cwd) => Some(
                        resolve_authorised_worker_directory(
                            &self.state,
                            topic_id,
                            sender_turn_id,
                            Some(sender_session_id),
                            active_workspace_attachment_id,
                            sender_filesystem_authority.placement.as_ref(),
                            cwd,
                        )
                        .await
                        .map_err(AgentError::InvalidConfig)?,
                    ),
                    // A sender kept out of its own directory has none to give.
                    None => sender_filesystem_authority
                        .placement
                        .clone()
                        .filter(may_use),
                },
                Some(swage_protocol::client::workflow::WorkerIsolation::Worktree) => {
                    let repo = cwd.as_deref().ok_or_else(|| {
                        AgentError::InvalidConfig(
                            "delegate isolation=worktree requires cwd to name the git repository"
                                .into(),
                        )
                    })?;
                    let repo = resolve_authorised_worker_directory(
                        &self.state,
                        topic_id,
                        sender_turn_id,
                        Some(sender_session_id),
                        active_workspace_attachment_id,
                        sender_filesystem_authority.placement.as_ref(),
                        repo,
                    )
                    .await
                    .map_err(AgentError::InvalidConfig)?;
                    limits
                        .may_copy(&repo.path)
                        .map_err(AgentError::InvalidConfig)?;
                    let owner_id = delegate_worktree_owner(sender_turn_id, delegate_call_id);
                    worktree_owner_id = Some(owner_id);
                    Some(ResolvedWorkerDirectory {
                        path: self
                            .state
                            .worktree_host
                            .provision(owner_id, 0, &repo.path)
                            .await
                            .map_err(AgentError::InvalidConfig)?
                            .path,
                        can_write: repo.can_write,
                        authority_path: repo.authority_path,
                        authority_context_id: repo.authority_context_id,
                    })
                }
            }
        };
        // A folder given by name, now or as the helper was made, stays the
        // helper's for work that may use it. This work is otherwise done in
        // the folder Swage keeps for the helper, as a turn of its own is
        // (`worker_placement_within`). A worktree made for it is its own.
        let works_in = placement.as_ref().filter(|placement| {
            !placement.path.starts_with(&placement.authority_path) || may_use(placement)
        });
        if placement.is_some() {
            tool_root = match works_in {
                Some(placement) => ResolvedToolRoot::worker_placement(placement.path.clone()),
                None => ResolvedToolRoot {
                    path: super::configuration::session_tool_output_directory(
                        &self.state.config_root,
                        &topic.location(),
                        output_owner,
                        Some(&session_metadata),
                    ),
                    source: super::configuration::ToolRootSource::ManagedScratch,
                },
            };
            target_agent_config =
                super::configuration::place_worker(target_agent_config, &tool_root);
        }
        let works_in = works_in.map(|placement| placement.path.to_string_lossy().into_owned());
        target_agent_config.approval_prompts_enabled = false;
        let target_context_transfer_config = target_resolved
            .runtime
            .communication
            .context_transfer
            .clone();

        // What the child does is shown in its own conversation, not in its
        // parent's.
        let (child_events, child_events_rx) = mpsc::unbounded_channel();
        if let Some(placement) = placement.as_ref() {
            session_metadata[WORKER_PLACEMENT_CWD_METADATA_KEY] =
                serde_json::Value::String(placement.path.to_string_lossy().into_owned());
            session_metadata[WORKER_PLACEMENT_CAN_WRITE_METADATA_KEY] =
                serde_json::Value::Bool(placement.can_write);
            session_metadata[WORKER_PLACEMENT_AUTHORITY_PATH_METADATA_KEY] =
                serde_json::Value::String(placement.authority_path.to_string_lossy().into_owned());
            session_metadata[WORKER_PLACEMENT_AUTHORITY_CONTEXT_METADATA_KEY] =
                serde_json::Value::String(placement.authority_context_id.to_string());
        }
        let target_dispatcher_build = build_gateway_dispatcher_for_unattended_execution(
            &self.state,
            GatewayDispatcherRequest {
                place: Some(&place),
                admission: None,
                tool_surface: None,
                browser: Some(Arc::new(browser.listing_the_sites_of(&target_resolved))),
                config: &effective_target_resolved,
                agent_config: &target_agent_config,
                session_metadata: Some(&session_metadata),
                topic_id: Some(topic_id),
                active_workspace_attachment_id,
                ws_tx: child_events.clone(),
                session_id: None,
                turn_id: Some(sender_turn_id),
                call_hook: None,
                conversation_position: None,
                handed_on: handed_on.clone(),
            },
            "delegated turn",
            // The child's session binds after this build, so the build's
            // audit belongs to the sender.
            BuildAuditOwner::turn(Some(sender_session_id), sender_turn_id),
        )
        .await
        .map_err(|error| {
            // As for a turn of its own that may not run (`coordinate_turn`).
            if let Some(existing) = existing_named_child.as_ref() {
                self.state.plugins.stop_kept(existing.session.id);
            }
            AgentError::InvalidConfig(format!("failed to build delegated sandbox: {error}"))
        })?;
        let target_sandbox_guard = target_dispatcher_build.sandbox_guard;
        let target_dispatcher = target_dispatcher_build.dispatcher;

        // A fresh opening uses this history directly. Offer retrieval
        // only if the child's model will receive the reader.
        let existing_child = if let Some(existing) = existing_named_child {
            let name = child.expect("resolved child has a name");
            let retrieval = swage_core::ReplayRetrieval::with_read_tool(
                super::runtime_launch::tools_withheld(&target_resolved).is_none()
                    && target_dispatcher.offers_key("tool_result_read"),
            );
            // A delegated child serves the authored delivered-material frame.
            let history = match super::history::rebuild_thread_history_messages_with_retrieval(
                &self.state,
                existing.thread_id,
                retrieval,
                &target_agent_config.delivered_material_frame,
            )
            .await
            {
                Ok(history) => history,
                Err(error) => {
                    shutdown_sandbox_guard(
                        &target_sandbox_guard,
                        "failed to shut down delegated sandbox after history reload error",
                    )
                    .await;
                    return Err(AgentError::InvalidConfig(format!(
                        "cannot reload child {name:?}: {error}"
                    )));
                }
            };
            Some(DelegatedChildContinuation {
                session_id: existing.session.id,
                thread_id: existing.thread_id,
                history: super::history::keep_reasoning_sent_back(
                    history,
                    &target_resolved,
                    target_agent_config.reasoning_replay,
                ),
            })
        } else {
            None
        };

        let router = Arc::new(self.state.message_router());
        // Told apart from whatever else cancels the sender's turn. Use a
        // per-child token so stopping one helper (e.g. via `delegate_stop`)
        // never cancels the parent turn's own stop token or sibling helpers,
        // while stopping the parent turn still cascades to every child.
        let stopped = self
            .state
            .turn_ownership
            .session(sender_session_id)
            .stopped_with(sender_turn_id)
            .await
            .child_token();
        let child_helper_results = super::steering::HelperResults::for_turn(
            &self.state,
            &target_resolved,
            target_agent_id.to_string(),
            target_agent_config.delivered_material_frame.clone(),
            None,
        );
        let child_pending_helpers =
            super::steering::PendingTurnHelpers::new(Arc::clone(&child_helper_results));
        let slot_state = self.state.clone();
        let concurrency_slot: swage_agent::delegation::AcquireDelegationSlot =
            Arc::new(move |cancel| {
                let state = slot_state.clone();
                Box::pin(async move {
                    let permit = state
                        .active_helpers
                        .acquire_slot(sender_session_id, &cancel)
                        .await?;
                    Ok(Box::new(permit) as Box<dyn std::any::Any + Send + Sync>)
                })
            });
        let detached_helper_slot: Arc<std::sync::Mutex<HelperSlot>> =
            Arc::new(std::sync::Mutex::new(HelperSlot::default()));
        let executor = DelegationExecutor {
            admission: Some(admit_delegation(
                self.state.clone(),
                work.clone(),
                held_to,
                cause.clone(),
            )),
            execution_isolation: Some(super::turn_isolation(&target_dispatcher_build.isolation)),
            storage: self.state.storage.clone(),
            provider: child_provider,
            hook_registry: self.state.hook_registry.clone(),
            leak_detector: None,
            approval_registrar: Some(signalling_approval_registrar(self.state.clone())),
            request_judge: Some(target_dispatcher_build.access.clone()),
            delegation_handler: Some(Arc::new(Self {
                cause: cause.clone(),
                state: self.state.clone(),
                access: Some(target_dispatcher_build.access),
                active_delegations: self.active_delegations.clone(),
                depth: child_depth,
                depth_limit: Some(depth_limit),
            })),
            router: router.clone(),
            active_delegations: self.active_delegations.clone(),
            context_assembler: delegated_context_assembler(
                self.state.clone(),
                topic.clone(),
                target_resolved.clone(),
                target_agent_id.to_string(),
                tool_root,
                child_events.clone(),
                target_dispatcher_build
                    .rule_sources
                    .record(&target_dispatcher),
                composition.clone(),
                target_dispatcher.offered(),
                target_dispatcher_build.delegated_tools,
                output_limit,
                work,
                handed_on,
            ),
            snapshot_recorder: Some(delegation_snapshot_recorder_for_state(
                self.state.clone(),
                super::LiveTurn::new(
                    child_events,
                    self.state.storage.clone(),
                    &selection.model_id,
                ),
            )),
            interruption: Some(Arc::clone(&self.state.turn_interruption)),
            stopped: Some(stopped.clone()),
            // A waiting parent has the Result as its tool call's answer.
            result_written: matches!(completion_mode, DelegateCompletionMode::Detach).then(|| {
                deliver_written_result(
                    self.state.clone(),
                    Arc::clone(&detached_helper_slot),
                    sender_session_id,
                )
            }),
            concurrency_slot: Some(concurrency_slot),
            request_inputs: vec![child_helper_results],
            pending_helpers: Some(child_pending_helpers),
            session_preset,
            limits_handed_on,
        };

        let mut payload = delegate_message_payload(composition, task, task_definition.as_deref())?;
        payload["placement"] = serde_json::json!({
            "cwd": works_in,
            "requested_cwd": cwd,
            "isolation": isolation,
        });
        if let Some(owner_id) = worktree_owner_id {
            payload["placement"]["owner_id"] = serde_json::json!(owner_id);
        }
        if let Some(context) = context {
            payload["context"] = context;
        }
        payload["parent_thread_id"] = serde_json::json!(sender_filesystem_authority.thread_id);
        payload["completion_mode"] = serde_json::json!(completion_mode);
        if matches!(completion_mode, DelegateCompletionMode::Wait)
            && let Some(record) = delegate_record_id
        {
            payload["wait_call_id"] = serde_json::json!(record);
        }
        if let Some(name) = child {
            payload["child_name"] = serde_json::json!(name);
        }

        let delegate_msg = match router
            .send_message(NewAgentMessage {
                topic_id: (!topic.is_general).then_some(topic.id),
                lifetime_secs: sender_config.runtime.communication.message_ttl_secs,
                sender_agent_id: sender_agent_id.to_string(),
                recipient_agent_id: target_agent_id.to_string(),
                kind: swage_core::MessageKind::Delegate,
                correlation_id: None,
                payload,
            })
            .await
        {
            Ok(message) => message,
            Err(error) => {
                shutdown_sandbox_guard(
                    &target_sandbox_guard,
                    "failed to shut down delegated sandbox after message creation error",
                )
                .await;
                return Err(error);
            }
        };

        if let Err(error) = router.deliver_message(&delegate_msg).await {
            shutdown_sandbox_guard(
                &target_sandbox_guard,
                "failed to shut down delegated sandbox after message delivery error",
            )
            .await;
            return Err(error);
        }

        let session_runtime = SessionRuntime {
            dispatch_bounds: bounds,
            delegated_selection: Some(selection),
        };
        let new_name = child
            .filter(|_| existing_child.is_none())
            .map(|name| NewName {
                parent_session_id: sender_session_id,
                name: name.to_owned(),
            });
        match completion_mode {
            DelegateCompletionMode::Wait => {
                let child_cancel_token = cancel_token.child_token();
                let child_withdrawal = swage_provider::withdrawal::current().map_or_else(
                    || child_cancel_token.child_token(),
                    |token| token.child_token(),
                );
                let delegate_message_id = delegate_msg.id;
                let (started_tx, started_rx) = tokio::sync::oneshot::channel();
                let tracking_state = self.state.clone();
                // Give each child its own poll stack so nested waits do not
                // accumulate the parents' turn frames on the same stack. The
                // tracking runs with it, so a dropped wait aborts both and the
                // child's registration releases it.
                let child_task = AbortOnDropHandle::new(tokio::spawn(
                    LiveWork::current().unwrap_or_default().within(
                        swage_provider::withdrawal::within(
                            child_withdrawal.clone(),
                            async move {
                                let execution = Box::pin(executor.execute_delegation(
                                    &delegate_msg,
                                    Some(sender_turn_id),
                                    Some(sender_session_id),
                                    topic_id,
                                    Arc::new(target_agent_config),
                                    target_context_transfer_config,
                                    None,
                                    session_metadata,
                                    session_runtime,
                                    child_cancel_token.clone(),
                                    Some(started_tx),
                                    existing_child,
                                    works_in,
                                    child_effort,
                                ));
                                track_delegated_session(
                                    &tracking_state,
                                    child_cancel_token,
                                    child_withdrawal,
                                    stopped,
                                    cause,
                                    child_events_rx,
                                    started_rx,
                                    None,
                                    new_name,
                                    execution,
                                )
                                .await
                            }
                            .in_current_span(),
                        ),
                    ),
                ));
                let result = child_task.await.unwrap_or_else(|error| {
                    Err(swage_core::ToolError::ExecutionFailed {
                        name: "delegate".into(),
                        message: format!("child task ended before returning a result: {error}"),
                    }
                    .into())
                });
                let result_msg = match result {
                    Ok(result_msg) => result_msg,
                    Err(error) => {
                        shutdown_sandbox_guard(
                            &target_sandbox_guard,
                            "failed to shut down delegated sandbox after delegation error",
                        )
                        .await;
                        let _ = router
                            .fail_message(delegate_message_id, &error.to_string())
                            .await;
                        return Err(error);
                    }
                };
                shutdown_sandbox_guard(
                    &target_sandbox_guard,
                    "failed to shut down delegated sandbox",
                )
                .await;

                if result_msg.payload.get("error").is_none()
                    && child.is_none()
                    && let Some(owner_id) = worktree_owner_id
                {
                    self.state.worktree_host.cleanup_owner(owner_id).await;
                }

                // A recorded call takes the result out of the mailbox in the
                // write that records its answer, including a child's error.
                // A stopped child is already accounted for by the Stop.
                let delivery =
                    if delegate_record_id.is_some() && result_msg.payload["stopped"] != true {
                        router.check_delivery(&result_msg).await
                    } else {
                        router.deliver_message(&result_msg).await
                    };
                if let Err(error) = delivery {
                    shutdown_sandbox_guard(
                        &target_sandbox_guard,
                        "failed to shut down delegated sandbox after result delivery error",
                    )
                    .await;
                    return Err(error);
                }
                Ok(DelegationOutcome::Completed(result_msg.payload.clone()))
            }
            DelegateCompletionMode::Detach => {
                let child_cancel_token = cancel_token.child_token();
                let child_withdrawal = swage_provider::withdrawal::current().map_or_else(
                    || child_cancel_token.child_token(),
                    |token| token.child_token(),
                );
                let delegate_message_id = delegate_msg.id;
                let (started_tx, started_rx) = tokio::sync::oneshot::channel();
                let (registered_tx, registered_rx) = tokio::sync::oneshot::channel();
                let tracking_state = self.state.clone();
                let detached_router = router.clone();
                let worktree_host = Arc::clone(&self.state.worktree_host);
                let retain_worktree = child.is_some();
                let register_cancel = child_cancel_token.clone();
                let register_stopped = stopped.clone();
                let target_display_name = crate::workflow::session_agent_display_name(
                    self.state.storage.as_ref(),
                    target_agent_id,
                    topic_id,
                )
                .await
                .unwrap_or_else(|_| target_agent_id.to_owned());
                let child_name_owned = child.map(str::to_owned);
                let parent_thread_id = sender_filesystem_authority.thread_id;
                let slot_for_task = Arc::clone(&detached_helper_slot);

                tokio::spawn(LiveWork::current().unwrap_or_default().within(
                    swage_provider::withdrawal::within(child_withdrawal.clone(), async move {
                        let execution = Box::pin(executor.execute_delegation(
                            &delegate_msg,
                            Some(sender_turn_id),
                            Some(sender_session_id),
                            topic_id,
                            Arc::new(target_agent_config),
                            target_context_transfer_config,
                            None,
                            session_metadata,
                            session_runtime,
                            child_cancel_token.clone(),
                            Some(started_tx),
                            existing_child,
                            works_in,
                            child_effort,
                        ));
                        let result = Box::pin(track_delegated_session(
                            &tracking_state,
                            child_cancel_token,
                            child_withdrawal,
                            stopped,
                            cause,
                            child_events_rx,
                            started_rx,
                            Some(registered_tx),
                            new_name,
                            execution,
                        ))
                        .await;

                        // Release the active-helper registration if `result_written`
                        // did not already do so (e.g. startup error before Result).
                        HelperSlot::finish(&slot_for_task);
                        announce_active_helpers(&tracking_state, sender_session_id);

                        shutdown_sandbox_guard(
                            &target_sandbox_guard,
                            "failed to shut down detached delegated sandbox",
                        )
                        .await;

                        match result {
                            Ok(result_msg) => {
                                if result_msg.payload.get("error").is_none()
                                    && !retain_worktree
                                    && let Some(owner_id) = worktree_owner_id
                                {
                                    worktree_host.cleanup_owner(owner_id).await;
                                }
                            }
                            Err(error) => {
                                let _ = detached_router
                                    .fail_message(delegate_message_id, &error.to_string())
                                    .await;
                                tracing::warn!(
                                    delegate_message_id = %delegate_message_id,
                                    error = ?error,
                                    "detached delegation failed"
                                );
                            }
                        }
                    }),
                ));

                let mut detached = registered_rx.await.map_err(|_| {
                    AgentError::InvalidConfig(
                        "detached delegation stopped before child turn startup".to_string(),
                    )
                })?;
                // Register in ActiveHelpers before returning so `delegate_wait`,
                // `delegate_stop`, Stop, and `PendingTurnHelpers` see the helper
                // immediately. `HelperSlot::arm` is a no-op if the child already finished.
                if HelperSlot::arm(
                    &detached_helper_slot,
                    &self.state.active_helpers,
                    ActiveHelper {
                        delegate_message_id: detached.delegate_message_id,
                        parent_session_id: sender_session_id,
                        parent_thread_id,
                        parent_turn_id: sender_turn_id,
                        child_session_id: detached.child_session_id,
                        child_thread_id: detached.child_thread_id,
                        child_turn_id: detached.child_turn_id,
                        target_agent_id: target_agent_id.to_owned(),
                        target_agent_display_name: target_display_name,
                        child_name: child_name_owned,
                        task: task.into(),
                        started_at: chrono::Utc::now(),
                        cancel_token: register_cancel,
                        sender: self.cause.clone(),
                        stopped_token: register_stopped,
                        stopped_by_parent_agent: Arc::new(std::sync::atomic::AtomicBool::new(
                            false,
                        )),
                    },
                ) {
                    announce_active_helpers(&self.state, sender_session_id);
                }
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                let observed = self
                    .state
                    .storage
                    .get_turn(detached.child_turn_id)
                    .await?
                    .ok_or_else(|| {
                        AgentError::InvalidConfig("delegated child turn disappeared".into())
                    })?;
                detached.status = Some(observed.state.to_string());
                detached.error_message = observed.failure_message;
                detached.status_as_of = Some(chrono::Utc::now());
                Ok(DelegationOutcome::Detached(detached))
            }
        }
    }
}

impl GatewayDelegationHandler {
    #[cfg(test)]
    pub(super) async fn active_workspace_attachment_for_turn(
        &self,
        turn_id: Uuid,
    ) -> Result<Option<Uuid>, AgentError> {
        Ok(self
            .filesystem_authority_for_turn(turn_id)
            .await?
            .active_workspace_attachment_id)
    }

    async fn filesystem_authority_for_turn(
        &self,
        turn_id: Uuid,
    ) -> Result<DispatchFilesystemAuthority, AgentError> {
        let turn = self.state.storage.get_turn(turn_id).await?.ok_or_else(|| {
            swage_core::StorageError::NotFound {
                entity: "turn".into(),
                id: turn_id.to_string(),
            }
        })?;
        let thread =
            swage_storage::store::ThreadStore::get(self.state.storage.as_ref(), turn.thread_id)
                .await?
                .ok_or(AgentError::ThreadNotFound(turn.thread_id))?;
        let session = self
            .state
            .storage
            .get_session(thread.session_id)
            .await?
            .ok_or(AgentError::SessionNotFound(thread.session_id))?;
        let placement = reauthorise_session_worker_placement(&self.state, &session)
            .await
            .map_err(|error| AgentError::InvalidConfig(error.to_string()))?;
        Ok(DispatchFilesystemAuthority {
            thread_id: thread.id,
            session_id: session.id,
            active_workspace_attachment_id: session.active_workspace_attachment_id,
            placement,
        })
    }
}

struct DispatchFilesystemAuthority {
    thread_id: Uuid,
    session_id: Uuid,
    active_workspace_attachment_id: Option<Uuid>,
    placement: Option<ResolvedWorkerDirectory>,
}

#[cfg(test)]
mod settlement_tests {
    use super::*;
    use swage_storage::{NewTurn, TurnState};
    use tokio::sync::{mpsc, oneshot};

    async fn tracked_child(
        ending: TurnState,
        queue_message: bool,
    ) -> (
        AppState,
        Uuid,
        mpsc::UnboundedReceiver<crate::websocket::ServerEvent>,
    ) {
        let (state, session_id) = crate::test_support::make_state_with_session(vec![
            swage_core::StreamChunk::Delta {
                content: "Queued answer".into(),
            },
            swage_core::StreamChunk::Done {
                finish_reason: None,
            },
        ])
        .await;
        let mut signals = state.broadcast.subscribe();
        let thread_id = state.storage.list_by_session(session_id).await.unwrap()[0].id;
        let turn = state
            .storage
            .create_turn(NewTurn {
                thread_id,
                agent_id: "gateway".into(),
                state: TurnState::Processing,
                user_input: Some("Delegated request".into()),
                parent_turn_id: None,
            })
            .await
            .unwrap();
        let (events, mut receiver) = mpsc::unbounded_channel();
        state.listen_to_session(session_id, events).await;
        let (started, started_rx) = oneshot::channel();
        let (registered, registered_rx) = oneshot::channel();
        let delegate_message_id = Uuid::new_v4();
        started
            .send(swage_agent::ChildStart {
                child: swage_agent::DetachedDelegation {
                    delegate_message_id,
                    child_session_id: session_id,
                    child_thread_id: thread_id,
                    target_agent_id: "gateway".into(),
                    child_turn_id: turn.id,
                    status: None,
                    status_as_of: None,
                    error_message: None,
                },
                registered: tokio::sync::oneshot::channel().0,
            })
            .ok()
            .unwrap();
        let execution = Box::pin(async {
            registered_rx.await.unwrap();
            assert!(state.session_is_occupied(session_id).await);
            if queue_message {
                crate::turn_queue::queue_input(
                    &state,
                    session_id,
                    thread_id,
                    "Next request".into(),
                    None,
                )
                .await
                .unwrap();
                assert_eq!(
                    state
                        .storage
                        .list_queued_turn_inputs(session_id)
                        .await
                        .unwrap()
                        .len(),
                    1
                );
            }
            if ending == TurnState::Cancelled {
                super::super::cancel_turn(&state, session_id).await.unwrap();
                assert!(
                    state
                        .session_turn_token(session_id)
                        .await
                        .unwrap()
                        .is_cancelled()
                );
            }
            state
                .storage
                .update_turn_state(turn.id, ending.clone())
                .await
                .unwrap();
            state
                .storage
                .create_agent_message(swage_storage::NewAgentMessage {
                    topic_id: None,
                    lifetime_secs: 86_400,
                    sender_agent_id: "gateway".into(),
                    recipient_agent_id: "parent".into(),
                    kind: swage_core::MessageKind::Result,
                    correlation_id: Some(delegate_message_id),
                    payload: match ending {
                        TurnState::Failed => serde_json::json!({"error": "child failed"}),
                        TurnState::Interrupted => serde_json::json!({"error": "interrupted"}),
                        _ => serde_json::json!({"response": "Child answer"}),
                    },
                })
                .await
                .map_err(AgentError::from)
        });
        track_delegated_session(
            &state,
            CancellationToken::new(),
            CancellationToken::new(),
            CancellationToken::new(),
            AuthorityStop::default(),
            mpsc::unbounded_channel().1,
            started_rx,
            Some(registered),
            None,
            execution,
        )
        .await
        .expect("tracked child should return its durable result");
        assert!(!state.session_is_occupied(session_id).await);
        // Views of running work hear the child start and settle, as they do
        // for a turn started in the child's own conversation.
        let mut session_signals = 0;
        while let Ok(event) = signals.try_recv() {
            if matches!(event, crate::websocket::ServerEvent::SessionUpdated { session_id: signalled } if signalled == session_id)
            {
                session_signals += 1;
            }
        }
        assert!(
            session_signals >= 2,
            "the child signals when it registers and when it settles; saw {session_signals}"
        );
        assert!(
            matches!(
                receiver.try_recv(),
                Ok(ServerEvent::TurnStarted { turn_id, .. }) if turn_id == turn.id
            ),
            "the child's turn opens on its view before anything else of it"
        );
        (state, session_id, receiver)
    }

    #[tokio::test]
    async fn delegated_stop_leaves_queued_message_without_starting_another_turn() {
        for ending in [TurnState::Cancelled, TurnState::Interrupted] {
            let (state, session_id, mut events) = tracked_child(ending, true).await;
            // Let an incorrectly spawned drain run, including its next turn.
            let _ = tokio::time::timeout(std::time::Duration::from_millis(300), async {
                while events.recv().await.is_some() {}
            })
            .await;
            assert_eq!(
                state
                    .storage
                    .list_queued_turn_inputs(session_id)
                    .await
                    .unwrap()
                    .len(),
                1,
                "stopping a delegated child must leave its queued message standing"
            );
            let thread_id = state.storage.list_by_session(session_id).await.unwrap()[0].id;
            assert_eq!(
                state
                    .storage
                    .list_turns_by_thread(thread_id)
                    .await
                    .unwrap()
                    .len(),
                1,
                "stopping a delegated child must not start another turn"
            );
        }
    }

    #[tokio::test]
    async fn delegated_completion_drains_queued_message_without_another_send() {
        let (state, session_id, mut events) = tracked_child(TurnState::Completed, true).await;
        // A bound on a hang, not on speed: the queued turn is a real turn,
        // which a loaded machine can take seconds to run.
        let ended = tokio::time::timeout(std::time::Duration::from_secs(30), async {
            while let Some(event) = events.recv().await {
                if matches!(event, crate::websocket::ServerEvent::TurnComplete { .. }) {
                    let thread_id = state.storage.list_by_session(session_id).await.unwrap()[0].id;
                    if state
                        .storage
                        .list_turns_by_thread(thread_id)
                        .await
                        .unwrap()
                        .iter()
                        .any(|turn| {
                            turn.user_input.as_deref() == Some("Next request")
                                && turn.state == TurnState::Completed
                        })
                    {
                        return;
                    }
                }
            }
        })
        .await;
        assert!(
            ended.is_ok(),
            "queued request must run when the delegated turn ends without another send"
        );
        let thread_id = state.storage.list_by_session(session_id).await.unwrap()[0].id;
        let turns = state.storage.list_turns_by_thread(thread_id).await.unwrap();
        assert_eq!(
            turns.len(),
            2,
            "the queued request must create its own turn"
        );
        assert!(
            turns
                .iter()
                .any(|turn| turn.user_input.as_deref() == Some("Next request")
                    && turn.state == TurnState::Completed)
        );
    }

    async fn assert_recorded_reply_before_terminal(ending: TurnState) {
        let (state, session_id) = crate::test_support::make_state_with_session(vec![]).await;
        let thread_id = state.storage.list_by_session(session_id).await.unwrap()[0].id;
        let turn = state
            .storage
            .create_turn(NewTurn {
                thread_id,
                agent_id: "gateway".into(),
                state: ending.clone(),
                user_input: Some("Delegated request".into()),
                parent_turn_id: None,
            })
            .await
            .unwrap();
        let content = if ending == TurnState::Cancelled {
            "Partial child reply"
        } else {
            "Recorded child reply"
        };
        let reply = state
            .storage
            .append_message(swage_storage::model::AppendMessage {
                turn_id: Some(turn.id),
                ..swage_storage::fixtures::append_message(
                    thread_id,
                    swage_core::Role::Assistant,
                    content,
                )
            })
            .await
            .unwrap();
        let (sender, mut events) = mpsc::unbounded_channel();
        state.listen_to_session(session_id, sender).await;
        announce_delegated_outcome(
            &state,
            session_id,
            turn.id,
            &AuthorityStop::default(),
            &Err(AgentError::Cancelled),
        )
        .await;
        let event = events
            .try_recv()
            .expect("recorded reply must reach the open child view");
        assert!(
            matches!(event, crate::websocket::ServerEvent::MessageAppended { session_id: id, ref message }
                if id == session_id && message.id == reply.id && message.content == reply.content
                    && message.turn_id == Some(turn.id)),
            "recorded assistant reply must precede the terminal event: {event:?}"
        );
        let terminal = events
            .try_recv()
            .expect("child must settle after its recorded reply");
        assert!(match ending {
            TurnState::Cancelled =>
                matches!(terminal, crate::websocket::ServerEvent::Cancelled { .. }),
            _ =>
                matches!(terminal, crate::websocket::ServerEvent::TurnComplete { turn_id, .. } if turn_id == turn.id),
        });
        assert!(events.try_recv().is_err(), "reply must be delivered once");
    }

    #[tokio::test]
    async fn delegated_recorded_reply_precedes_completion() {
        assert_recorded_reply_before_terminal(TurnState::Completed).await;
    }

    #[tokio::test]
    async fn delegated_recorded_partial_reply_precedes_cancellation() {
        assert_recorded_reply_before_terminal(TurnState::Cancelled).await;
    }

    #[tokio::test]
    async fn delegated_completion_settles_open_view() {
        let (_, _, mut events) = tracked_child(TurnState::Completed, false).await;
        assert!(
            matches!(
                events.try_recv(),
                Ok(crate::websocket::ServerEvent::TurnComplete { .. })
            ),
            "completed delegation must tell the open child view"
        );
    }

    #[tokio::test]
    async fn delegated_interruption_settles_open_view_as_interrupted() {
        let (_, _, mut events) = tracked_child(TurnState::Interrupted, false).await;
        assert!(
            matches!(events.try_recv(), Ok(crate::websocket::ServerEvent::Error { code, .. }) if code == "turn_interrupted"),
            "an interrupted delegation must tell the open child view it was interrupted"
        );
    }

    #[tokio::test]
    async fn a_delegated_approval_signals_its_session_when_it_waits_and_when_it_ends() {
        let (state, session_id) = crate::test_support::make_state_with_session(vec![]).await;
        let thread_id = state.storage.list_by_session(session_id).await.unwrap()[0].id;
        let turn = state
            .storage
            .create_turn(NewTurn {
                thread_id,
                agent_id: "gateway".into(),
                state: TurnState::AwaitingApproval,
                user_input: Some("Delegated request".into()),
                parent_turn_id: None,
            })
            .await
            .unwrap();
        let approval = state
            .storage
            .create_approval(swage_storage::NewApprovalRequest {
                alternatives: Vec::new(),
                owner: swage_protocol::client::question::QuestionOwner::Turn(turn.id),
                agent_id: "gateway".into(),
                subject: swage_protocol::client::question::QuestionSubject::Unsandboxed,
                offered: vec![swage_protocol::client::question::AnswerScope::Session],
                tool_name: None,
                tool_arguments: None,
                hook_name: None,
                prompt: "Allow?".into(),
                context: None,
                timeout_at: Some(chrono::Utc::now() + chrono::Duration::minutes(5)),
                timeout_policy: swage_core::ApprovalTimeoutPolicy::Interrupt,
                place: None,
            })
            .await
            .unwrap();
        let mut signals = state.broadcast.subscribe();
        let next_signal = |signals: &mut tokio::sync::broadcast::Receiver<
            crate::websocket::ServerEvent,
        >| {
            let mut signals = signals.resubscribe();
            async move {
                tokio::time::timeout(std::time::Duration::from_secs(2), async {
                    loop {
                        if let Ok(crate::websocket::ServerEvent::SessionUpdated { session_id }) =
                            signals.recv().await
                        {
                            return session_id;
                        }
                    }
                })
                .await
                .expect("the child's session is signalled")
            }
        };
        let registrar = signalling_approval_registrar(state.clone());
        let waiting = next_signal(&mut signals);
        let (sender, _receiver) = oneshot::channel();
        let registration = registrar(approval.id, sender);
        registration.asked();
        assert_eq!(waiting.await, session_id);
        let ended = next_signal(&mut signals);
        drop(registration);
        assert_eq!(ended.await, session_id);
    }

    #[tokio::test]
    async fn a_child_dropped_with_its_stopped_parent_is_released_and_recorded_cancelled() {
        let (recorded, mut receiver) = drop_a_running_child(false).await;
        assert_eq!(recorded.state, TurnState::Cancelled);
        let settled = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if let Some(crate::websocket::ServerEvent::Cancelled { .. }) = receiver.recv().await
                {
                    return;
                }
            }
        })
        .await;
        assert!(
            settled.is_ok(),
            "the child's open view is told it was cancelled"
        );
    }

    /// A child dropped while the gateway shuts down ends interrupted with
    /// the shutdown's reason, as its parent does, not cancelled as by a
    /// person's Stop.
    #[tokio::test]
    async fn a_child_dropped_by_shutdown_is_recorded_interrupted_with_its_reason() {
        let (recorded, _) = drop_a_running_child(true).await;
        assert_eq!(recorded.state, TurnState::Interrupted);
        assert_eq!(
            recorded.failure_message.as_deref(),
            Some(crate::shutdown::TURN_SHUTDOWN_REASON)
        );
    }

    /// Run a delegated child that never finishes, drop it as its parent's
    /// stop does — while the gateway shuts down, where `shutting_down` —
    /// and return its recorded turn and its session's events.
    async fn drop_a_running_child(
        shutting_down: bool,
    ) -> (
        swage_storage::Turn,
        mpsc::UnboundedReceiver<crate::websocket::ServerEvent>,
    ) {
        let (state, session_id) = crate::test_support::make_state_with_session(vec![]).await;
        let thread_id = state.storage.list_by_session(session_id).await.unwrap()[0].id;
        let turn = state
            .storage
            .create_turn(NewTurn {
                thread_id,
                agent_id: "gateway".into(),
                state: TurnState::Processing,
                user_input: Some("Delegated request".into()),
                parent_turn_id: None,
            })
            .await
            .unwrap();
        let (events, receiver) = mpsc::unbounded_channel();
        state.listen_to_session(session_id, events).await;
        let (started, started_rx) = oneshot::channel();
        started
            .send(swage_agent::ChildStart {
                child: swage_agent::DetachedDelegation {
                    delegate_message_id: Uuid::new_v4(),
                    child_session_id: session_id,
                    child_thread_id: thread_id,
                    target_agent_id: "gateway".into(),
                    child_turn_id: turn.id,
                    status: None,
                    status_as_of: None,
                    error_message: None,
                },
                registered: tokio::sync::oneshot::channel().0,
            })
            .ok()
            .unwrap();
        let tracking = {
            let state = state.clone();
            tokio::spawn(async move {
                let execution = Box::pin(std::future::pending::<
                    Result<swage_storage::AgentMessage, AgentError>,
                >());
                track_delegated_session(
                    &state,
                    CancellationToken::new(),
                    CancellationToken::new(),
                    CancellationToken::new(),
                    AuthorityStop::default(),
                    mpsc::unbounded_channel().1,
                    started_rx,
                    None,
                    None,
                    execution,
                )
                .await
            })
        };
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while !state.session_is_occupied(session_id).await {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the child registers as running");

        if shutting_down {
            let _ = state
                .turn_interruption
                .set(crate::shutdown::TURN_SHUTDOWN_REASON.to_owned());
        }
        // The parent's stop drops its tool call, and the child with it.
        tracking.abort();
        let _ = tracking.await;

        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while state.session_is_occupied(session_id).await {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the dropped child leaves the running registry");
        let recorded = state.storage.get_turn(turn.id).await.unwrap().unwrap();
        (recorded, receiver)
    }

    #[tokio::test]
    async fn delegated_failure_settles_open_view() {
        let (_, _, mut events) = tracked_child(TurnState::Failed, false).await;
        assert!(
            matches!(events.try_recv(), Ok(crate::websocket::ServerEvent::Error { code, message }) if code == "agent_error" && message == "child failed"),
            "failed delegation must tell the open child view its recorded error"
        );
    }
}

#[cfg(test)]
mod beside_tests;
#[cfg(test)]
mod child_model_tests;
#[cfg(test)]
mod child_run_tests;
#[cfg(test)]
mod child_selection_tests;
#[cfg(test)]
mod control_tests;
#[cfg(test)]
mod depth_bound_tests;
#[cfg(test)]
mod detached_tests;
#[cfg(test)]
mod named_child_tests;
#[cfg(test)]
mod placement_tests;
#[cfg(test)]
mod test_support;
