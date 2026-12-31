pub(crate) use swage_agent::config::ToolRootSource;

use super::{
    AgentConfig, AppState, GatewayError, Path, PathBuf, TrustedWorkspacePolicy, Uuid,
    load_trusted_workspace_policy,
};
use swage_config::{HierarchyLevel, RequireApprovalEntry, model::RequireApprovalOptions};
use swage_core::ScopeLocation;
use swage_protocol::client::context::{ToolWithoutEffect, ToolWithoutEffectReason};
use swage_protocol::client::question::LocationAccess;

/// Children this session has delegated to under a caller-chosen name, so a
/// later delegate call naming one comes back to it instead of opening a new
/// child. Keyed by name; each entry records the child's agent, session, and
/// thread.
pub(crate) const DELEGATED_CHILDREN_METADATA_KEY: &str = "delegated_children";
/// The folder of a scope's scratch directory that holds one folder for each
/// session.
pub(crate) const SESSION_FOLDERS_DIR: &str = "sessions";
pub(crate) const WORKER_PLACEMENT_CWD_METADATA_KEY: &str = "worker_placement_cwd";
/// Where a session's tool output is saved, recorded where that is not the
/// session's own managed scratch directory (`session_tool_output_directory`).
pub(crate) const TOOL_OUTPUT_DIRECTORY_METADATA_KEY: &str = "tool_output_directory";
pub(crate) const WORKER_PLACEMENT_CAN_WRITE_METADATA_KEY: &str = "worker_placement_can_write";
pub(crate) const WORKER_PLACEMENT_AUTHORITY_PATH_METADATA_KEY: &str =
    "worker_placement_authority_path";
pub(crate) const WORKER_PLACEMENT_AUTHORITY_CONTEXT_METADATA_KEY: &str =
    "worker_placement_authority_context_id";

/// Host-only session metadata naming the journalled agent call a worker
/// session executes. The value is the call's journal entry id, which replay
/// reuses when an interrupted call re-runs, so it is stable retry identity:
/// idempotent writes (knowledge captures) scope their dedup to it.
pub(crate) const AGENT_CALL_SCOPE_METADATA_KEY: &str = "agent_call_scope";

/// The worker session's journalled-call scope, or `None` for sessions that
/// are not workflow agent-call workers.
pub(crate) fn agent_call_scope(metadata: Option<&serde_json::Value>) -> Option<String> {
    metadata
        .and_then(|metadata| metadata.get(AGENT_CALL_SCOPE_METADATA_KEY))
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
}

/// Apply the workflow's tool allow-list as a final narrowing overlay.
pub(crate) fn apply_workflow_call_tools(
    config: swage_config::ResolvedConfig,
    allow: Option<&[String]>,
    tools: &std::collections::BTreeSet<String>,
) -> swage_config::ResolvedConfig {
    let Some(allow) = allow else {
        return config;
    };
    let permissions = swage_config::model::ToolPermissionConfig {
        allow: allow.to_vec(),
        deny: Vec::new(),
        bundles: Default::default(),
        require_approval: Vec::new(),
    };
    apply_tool_permission_bound(config, &permissions, tools)
}

pub(crate) async fn dispatch_bounds_for_turn(
    state: &AppState,
    turn_id: Uuid,
) -> Result<swage_storage::SessionDispatchBounds, GatewayError> {
    let turn = state.storage.get_turn(turn_id).await?.ok_or_else(|| {
        GatewayError::ConfigError(format!(
            "cannot resolve dispatch bounds: sender turn {turn_id} was not found"
        ))
    })?;
    let thread = swage_storage::store::ThreadStore::get(state.storage.as_ref(), turn.thread_id)
        .await?
        .ok_or_else(|| {
            GatewayError::ConfigError(format!(
                "cannot resolve dispatch bounds: sender thread {} was not found",
                turn.thread_id
            ))
        })?;
    let session = state
        .storage
        .get_session(thread.session_id)
        .await?
        .ok_or_else(|| {
            GatewayError::ConfigError(format!(
                "cannot resolve dispatch bounds: sender session {} was not found",
                thread.session_id
            ))
        })?;
    Ok(session.dispatch_bounds)
}

pub(crate) async fn apply_dispatch_bounds(
    state: &AppState,
    scope: &ScopeLocation,
    topic_id: Uuid,
    mut config: swage_config::ResolvedConfig,
    bound_agent_ids: &[String],
    subject: &str,
) -> Result<swage_config::ResolvedConfig, GatewayError> {
    for bound_agent_id in bound_agent_ids {
        let bound = super::load_session_config(state, scope, bound_agent_id).map_err(|error| {
            GatewayError::ConfigError(format!(
                "failed to load dispatch bound {bound_agent_id:?} for {subject}: {error}"
            ))
        })?;
        let bound = match crate::service::resolve_effective_agent_definition(
            state.storage.as_ref(),
            bound_agent_id,
            topic_id,
        )
        .await
        {
            Ok(Some(definition)) => super::apply_agent_definition(
                bound,
                &definition.definition,
                &state.active_config(),
                &state.tool_names(),
            ),
            Ok(None) => bound,
            Err(error) => {
                return Err(GatewayError::ConfigError(format!(
                    "failed to resolve dispatch bound {bound_agent_id} for {subject}: {error}"
                )));
            }
        };
        config = apply_dispatch_bound(config, &bound, &state.tool_names());
    }
    Ok(config)
}

pub(crate) async fn apply_dispatch_task_bounds(
    state: &AppState,
    mut config: swage_config::ResolvedConfig,
    bound_task_definition_ids: &[String],
    subject: &str,
) -> Result<swage_config::ResolvedConfig, GatewayError> {
    for task_definition_id in bound_task_definition_ids {
        let definition = crate::service::resolve_task_definition(
            state.storage.as_ref(),
            task_definition_id,
        )
        .await
        .map_err(|error| {
            GatewayError::ConfigError(format!(
                "failed to resolve dispatch task bound {task_definition_id:?} for {subject}: {error}"
            ))
        })?;
        if let Some(value) = definition.tool_permissions {
            let permissions = definition_permissions(&value, config.tool_bundles())
            .map_err(|error| {
                GatewayError::ConfigError(format!(
                    "dispatch task bound {task_definition_id:?} for {subject} has invalid permissions: {error}"
                ))
            })?;
            let mut bound = swage_config::ResolvedConfig::default();
            bound.runtime.tools.permissions = permissions;
            config = apply_dispatch_bound(config, &bound, &state.tool_names());
        }
    }
    Ok(config)
}

/// Tool discovery and compaction work from the same window, even when
/// the model is missing from its provider's listing.
pub(super) fn context_window(config: &swage_config::ResolvedConfig) -> u64 {
    known_context_window(config).unwrap_or_else(swage_agent::config::default_context_window)
}

fn known_context_window(config: &swage_config::ResolvedConfig) -> Option<u64> {
    config
        .models
        .default_model()
        .and_then(|model| model.context_window_in_force())
        .map(|limit| u64::from(limit.value))
}

fn generation_preset(
    config: &swage_config::ResolvedConfig,
) -> Option<&swage_config::GenerationPresetConfig> {
    let id = config.models.default_model()?.generation_preset.as_ref()?;
    config.generation.presets.get(id)
}

/// A configured trigger replaces the automatic one. The request still
/// has to fit the model's window in either case.
pub(crate) fn compaction_threshold(
    config: &swage_config::ResolvedConfig,
) -> swage_agent::config::CompactionThreshold {
    use swage_agent::config::CompactionThreshold;
    use swage_protocol::client::settings::CompactionThresholdConfig;
    match config.runtime.context.compaction_threshold {
        Some(CompactionThresholdConfig::Messages(count)) => {
            CompactionThreshold::MessageCount(count)
        }
        Some(CompactionThresholdConfig::Tokens(count)) => CompactionThreshold::TokenCount(count),
        None => {
            let reply = super::model_output_limit(
                generation_preset(config).and_then(|preset| preset.max_tokens),
                config.models.default_model(),
                None,
            );
            CompactionThreshold::for_window(context_window(config), reply.map(|limit| limit.tokens))
        }
    }
}

pub(crate) fn build_agent_config_with_workspace(
    agent_id: String,
    config: &swage_config::ResolvedConfig,
    output_schema_override: Option<serde_json::Value>,
    tool_root: &ResolvedToolRoot,
    allowed_paths: Vec<PathBuf>,
) -> AgentConfig {
    let mut agent_config =
        AgentConfig::new(agent_id).with_tool_root(&tool_root.path, allowed_paths, tool_root.source);
    agent_config.context_window = known_context_window(config);
    agent_config.compaction_threshold = compaction_threshold(config);
    agent_config.accepts_supplied_reasoning = super::accepts_supplied_reasoning(config);
    agent_config.skip_permissions = config.dangerously_skip_permissions;
    agent_config.max_identical_tool_failures = config.runtime.tools.max_identical_failures;
    agent_config.message_lifetime_secs = config.runtime.communication.message_ttl_secs;
    agent_config.question_timers = config.runtime.hitl.clone();
    agent_config.permission_preset = config.permission_preset;
    agent_config.ask_before_changes = config.ask_before_changes;
    if !config.default_model_id().is_empty() {
        agent_config.model_id = Some(config.default_model_id().to_string());
    }
    if let Some(schema) = output_schema_override.or_else(|| config.output.schema.clone()) {
        agent_config = agent_config.with_output_schema(schema, config.output.max_retries);
    }
    agent_config.recent_result_images = turn_recent_result_images(config, None);
    agent_config.reads_images = turn_reads_images(config);
    if let Some(model) = config.models.default_model() {
        agent_config.reasoning_replay = turn_reasoning_replay(config, model, None);
        if let Some(preset) = generation_preset(config) {
            agent_config.max_tokens = preset.max_tokens;
            agent_config.temperature = preset.temperature;
            agent_config.stop_sequences = if preset.stop_sequences.is_empty() {
                None
            } else {
                Some(preset.stop_sequences.clone())
            };
            agent_config.generation_metadata = preset.metadata.clone();
        }
    }
    agent_config
}

/// How far `model`'s earlier reasoning is sent back on a turn `config` runs:
/// its own setting, else what its provider's listing declares; where
/// neither sets one, the reach a session's draw names in place of the
/// default (`drawn`); otherwise its provider's default. A model
/// whose provider is missing or cannot replay reasoning is sent none.
pub(crate) fn turn_reasoning_replay(
    config: &swage_config::ResolvedConfig,
    model: &swage_config::ModelEndpointConfig,
    drawn: Option<swage_core::ReasoningReplay>,
) -> swage_core::ReasoningReplay {
    config
        .providers
        .entries
        .get(&model.provider_id)
        .map_or(swage_core::ReasoningReplay::Off, |provider| {
            model.reasoning_replay(&provider.protocol, drawn)
        })
}

/// Whether a session's draw can decide how many tool-result images a turn
/// `config` runs sends: its model reads images and no count is configured.
pub(crate) fn recent_result_images_drawn(config: &swage_config::ResolvedConfig) -> bool {
    reads_images(config) && config.runtime.tools.recent_result_images.is_none()
}

fn reads_images(config: &swage_config::ResolvedConfig) -> bool {
    config
        .session_model()
        .is_some_and(|model| model.reads_images.answer)
}

/// Whether a turn `config` runs sends its model images: false only where
/// the routed model answers that it reads none. With no routed model the
/// adapter alone decides what it sends.
pub(crate) fn turn_reads_images(config: &swage_config::ResolvedConfig) -> bool {
    config
        .session_model()
        .is_none_or(|model| model.reads_images.answer)
}

/// How many of the most recent tool-result images a turn `config` runs
/// sends its model as images: none where the model reads no images; else the
/// configured count; where none is configured, the count a session's draw
/// names (`drawn`); otherwise the authored count.
pub(crate) fn turn_recent_result_images(
    config: &swage_config::ResolvedConfig,
    drawn: Option<u32>,
) -> u32 {
    if !reads_images(config) {
        return 0;
    }
    config
        .runtime
        .tools
        .recent_result_images
        .or(drawn)
        .unwrap_or(swage_core::AUTHORED_RECENT_RESULT_IMAGES)
}

/// `config` with the short-replies answer a session drew given to every
/// model that sets none of its own, so the turn's provider asks as the draw
/// says. A model's own setting is the person's choice and wins over a draw;
/// `None`, the authored default, leaves `config` as it is.
pub(crate) fn with_drawn_short_replies(
    mut config: swage_config::ResolvedConfig,
    drawn: Option<bool>,
) -> swage_config::ResolvedConfig {
    if let Some(drawn) = drawn {
        for model in config.models.entries.values_mut() {
            model.capabilities.short_replies.get_or_insert(drawn);
        }
    }
    config
}

/// How an agent is set up to work in `topic`, on work held by `handed_on`, and
/// the folder it works in.
pub(crate) async fn build_agent_config_for_topic_workspace(
    state: &AppState,
    agent_id: String,
    config: &swage_config::ResolvedConfig,
    session_metadata: Option<&serde_json::Value>,
    topic: &swage_storage::model::Topic,
    session_id: Uuid,
    active_workspace_attachment_id: Option<Uuid>,
    answers: &crate::question::SessionAnswers,
    handed_on: Option<&super::HandedOn>,
) -> (AgentConfig, ResolvedToolRoot) {
    let workspace_policy =
        load_trusted_workspace_policy(&state.storage, topic.id, active_workspace_attachment_id)
            .await
            .within(handed_on)
            .less_what_waits(&super::WaitingFolders::of(config, &answers.subjects()));
    let scratch = session_tool_output_directory(
        &state.config_root,
        &topic.location(),
        session_id,
        session_metadata,
    );
    let (tool_root, mut allowed_paths) = workspace_with_scratch(&workspace_policy, scratch.clone());
    let answers = answers.clone().within(handed_on);
    append_remembered_write_locations(&mut allowed_paths, &answers, None);
    let withdrawable_paths = withdrawable_paths(&tool_root, &allowed_paths);
    let mut agent_config =
        build_agent_config_with_workspace(agent_id, config, None, &tool_root, allowed_paths);
    agent_config.withdrawable_paths = withdrawable_paths;
    agent_config.remembered_answers = answers.subjects();
    agent_config.tool_output_directory = Some(scratch);
    (agent_config, tool_root)
}

pub(super) fn managed_scratch_workspace(
    config_root: &Path,
    scope: &ScopeLocation,
    session_id: Uuid,
) -> PathBuf {
    scope
        .scratch_dir(config_root)
        .join(SESSION_FOLDERS_DIR)
        .join(session_id.to_string())
}

const DELEGATED_TOOL_OUTPUT_PREFIX: &str = "delegation-";

pub(crate) fn delegated_tool_output_name(owner: Uuid) -> String {
    format!("{DELEGATED_TOOL_OUTPUT_PREFIX}{owner}")
}

/// A delegated child receives its own output directory before its session
/// opens. The stored directory name is relative to the managed root so
/// reaching the same data root by another path keeps the child's output.
pub(crate) fn session_tool_output_directory(
    config_root: &Path,
    scope: &ScopeLocation,
    session_id: Uuid,
    session_metadata: Option<&serde_json::Value>,
) -> PathBuf {
    let managed = scope.scratch_dir(config_root).join(SESSION_FOLDERS_DIR);
    session_metadata
        .and_then(|metadata| metadata.get(TOOL_OUTPUT_DIRECTORY_METADATA_KEY))
        .and_then(serde_json::Value::as_str)
        .filter(|recorded| {
            recorded
                .strip_prefix(DELEGATED_TOOL_OUTPUT_PREFIX)
                .is_some_and(|id| Uuid::parse_str(id).is_ok() && id.len() == 36)
        })
        .map(|name| managed.join(name))
        // A legacy delegated path may have been shared with siblings.
        .unwrap_or_else(|| managed.join(session_id.to_string()))
}

/// The folders Swage made for one session alone, whether or not they are
/// there: the one its agent works in while no folder is attached, and the
/// one its tool output is saved in where that is another.
pub(crate) fn session_own_folders(
    config_root: &Path,
    scope: &ScopeLocation,
    session_id: Uuid,
    session_metadata: Option<&serde_json::Value>,
) -> Vec<PathBuf> {
    let mut folders = vec![managed_scratch_workspace(config_root, scope, session_id)];
    let output = session_tool_output_directory(config_root, scope, session_id, session_metadata);
    if !folders.contains(&output) {
        folders.push(output);
    }
    folders
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedToolRoot {
    pub(crate) path: PathBuf,
    pub(crate) source: ToolRootSource,
}

impl ResolvedToolRoot {
    pub(crate) fn worker_placement(path: PathBuf) -> Self {
        Self {
            path,
            source: ToolRootSource::WorkerPlacement,
        }
    }
}

/// Replace the topic's folders and location answers together. A worker's
/// only grant is its placement, which can be withdrawn even when it names
/// a subdirectory or a separate worktree. Where its work may not have that
/// directory, `root` is the folder Swage keeps for the session instead.
pub(super) fn place_worker(config: AgentConfig, root: &ResolvedToolRoot) -> AgentConfig {
    let mut config = config.with_tool_root(&root.path, vec![root.path.clone()], root.source);
    config.withdrawable_paths = match root.source {
        ToolRootSource::ManagedScratch => Vec::new(),
        _ => config.allowed_paths.clone(),
    };
    config.remembered_answers.retain(|subject| {
        subject.kind() != swage_protocol::client::question::QuestionKind::Location
    });
    config
}

pub(super) fn resolve_turn_tool_root(
    config_root: &Path,
    policy: &TrustedWorkspacePolicy,
    scope: &ScopeLocation,
    session: &swage_storage::Session,
    worker_placement: Option<PathBuf>,
) -> (ResolvedToolRoot, Vec<PathBuf>) {
    if let Some(path) = worker_placement {
        return (ResolvedToolRoot::worker_placement(path.clone()), vec![path]);
    }
    workspace_with_scratch(
        policy,
        session_tool_output_directory(config_root, scope, session.id, session.metadata.as_ref()),
    )
}

pub(super) fn worker_placement_path(
    session_metadata: Option<&serde_json::Value>,
) -> Option<PathBuf> {
    session_metadata
        .and_then(|metadata| metadata.get(WORKER_PLACEMENT_CWD_METADATA_KEY))
        .and_then(serde_json::Value::as_str)
        .map(PathBuf::from)
}

#[cfg(test)]
pub(super) fn resolve_agent_tool_root_from_policy(
    config_root: &Path,
    policy: &TrustedWorkspacePolicy,
    scope: &ScopeLocation,
    session_id: Uuid,
) -> (ResolvedToolRoot, Vec<PathBuf>) {
    workspace_with_scratch(
        policy,
        managed_scratch_workspace(config_root, scope, session_id),
    )
}

fn workspace_with_scratch(
    policy: &TrustedWorkspacePolicy,
    scratch: PathBuf,
) -> (ResolvedToolRoot, Vec<PathBuf>) {
    let tool_root = match &policy.active_workspace {
        Some(grant) => ResolvedToolRoot {
            path: grant.path.clone(),
            source: ToolRootSource::AttachedWorkspace,
        },
        None => ResolvedToolRoot {
            path: scratch,
            source: ToolRootSource::ManagedScratch,
        },
    };
    // Only a scratch folder is Swage's to make. An attached folder that is
    // not at its path has moved, and an empty one there would pass for it.
    if tool_root.source == ToolRootSource::ManagedScratch
        && let Err(error) = std::fs::create_dir_all(&tool_root.path)
    {
        tracing::warn!(
            path = %tool_root.path.display(),
            %error,
            "failed to create managed turn workspace"
        );
    }

    let mut allowed_paths = vec![tool_root.path.clone()];
    for grant in &policy.attachments {
        if grant.can_read || grant.can_write {
            allowed_paths.push(grant.path.clone());
        }
    }
    (tool_root, allowed_paths)
}

#[cfg(test)]
pub(super) fn agent_workspace_from_policy(
    config_root: &Path,
    policy: &TrustedWorkspacePolicy,
    scope: &ScopeLocation,
    session_id: Uuid,
) -> (PathBuf, Vec<PathBuf>) {
    let (tool_root, allowed_paths) =
        resolve_agent_tool_root_from_policy(config_root, policy, scope, session_id);
    (tool_root.path, allowed_paths)
}

/// Those of `allowed`, the roots a turn starts with, that are the turn's only
/// while their folder stays attached and trusted, or while the person's yes
/// to it stands: all but its scratch folder, which is Swage's own.
pub(super) fn withdrawable_paths(
    tool_root: &ResolvedToolRoot,
    allowed: &[PathBuf],
) -> Vec<PathBuf> {
    let is_scratch = |path: &PathBuf| {
        tool_root.source == ToolRootSource::ManagedScratch && *path == tool_root.path
    };
    allowed
        .iter()
        .filter(|path| !is_scratch(path))
        .cloned()
        .collect()
}

/// Add the locations the person has allowed for this session to a turn's
/// allowed paths. An allowed path grants reading and writing alike, so only
/// a location allowed for writing joins them. A location allowed for
/// reading alone stays outside: a call that reads it is passed at the
/// turn's own gate, which knows the access asked, and a call that writes to
/// it raises the question again (`AgentConfig::remembered_answers`). The
/// home folder stays outside too: an allowed path is open whole, and a yes for
/// the home opens what programs keep there. Each call has it beside them
/// (`TurnAccess::settle_places`).
pub(super) fn append_remembered_write_locations(
    allowed_paths: &mut Vec<PathBuf>,
    answers: &crate::question::SessionAnswers,
    session_metadata: Option<&serde_json::Value>,
) {
    if worker_placement_metadata_present(session_metadata) {
        return;
    }
    let home = super::home_folder();
    for (path, access) in answers.locations() {
        if access == LocationAccess::Write
            && home.as_ref() != Some(&super::dispatcher::sandbox_path(&path))
            && !allowed_paths.contains(&path)
        {
            allowed_paths.push(path);
        }
    }
}

pub(crate) fn worker_placement_metadata_present(
    session_metadata: Option<&serde_json::Value>,
) -> bool {
    session_metadata.is_some_and(|metadata| {
        metadata.get(WORKER_PLACEMENT_CWD_METADATA_KEY).is_some()
            || metadata
                .get(WORKER_PLACEMENT_CAN_WRITE_METADATA_KEY)
                .is_some()
            || metadata
                .get(WORKER_PLACEMENT_AUTHORITY_PATH_METADATA_KEY)
                .is_some()
            || metadata
                .get(WORKER_PLACEMENT_AUTHORITY_CONTEXT_METADATA_KEY)
                .is_some()
    })
}

pub(crate) fn load_session_config(
    state: &AppState,
    scope: &ScopeLocation,
    agent_id: &str,
) -> Result<swage_config::ResolvedConfig, GatewayError> {
    let mut installed = state.active_config();
    installed.dangerously_skip_permissions |= state.config.dangerously_skip_permissions;
    load_session_config_from_root(&state.config_root, installed, scope, agent_id)
}

/// The configuration an agent runs under in a topic: its file layers
/// ([`load_session_config`]) with its durable agent definition, when one
/// exists, applied on top — instructions appended, its model preference
/// filling an unselected default, its permission overlay narrowing grants.
/// A session's turn, a delegation from a conversation and a message sent
/// through the messages API read it here, so they select the same model and
/// provider for the same agent. A workflow's agent call resolves its own
/// configuration from the file layers and the call's catalogue instead.
///
/// A definition that fails to resolve or a scope file that fails to load
/// prevents the agent from running.
///
/// `instructions`, when given, stand in for the definition's own for this
/// one run (a plugin's turn that names its own); with no definition to
/// stand in for, the run is refused rather than left without them.
pub(crate) async fn load_agent_config(
    state: &AppState,
    scope: &ScopeLocation,
    agent_id: &str,
    topic_id: Uuid,
    instructions: Option<&str>,
) -> Result<swage_config::ResolvedConfig, GatewayError> {
    let config = load_session_config(state, scope, agent_id)?;
    apply_stored_agent_definition(state, config, agent_id, topic_id, instructions).await
}

pub(crate) async fn apply_stored_agent_definition(
    state: &AppState,
    config: swage_config::ResolvedConfig,
    agent_id: &str,
    topic_id: Uuid,
    instructions: Option<&str>,
) -> Result<swage_config::ResolvedConfig, GatewayError> {
    let resolved = crate::service::resolve_effective_agent_definition(
        state.storage.as_ref(),
        agent_id,
        topic_id,
    )
    .await?;
    if let Some(mut resolved) = resolved {
        if let Some(instructions) = instructions {
            instructions.clone_into(&mut resolved.definition.instructions);
        }
        return Ok(apply_agent_definition(
            config,
            &resolved.definition,
            &state.active_config(),
            &state.tool_names(),
        ));
    }
    if instructions.is_some() {
        return Err(GatewayError::ConfigError(format!(
            "agent {agent_id} has no definition whose instructions this turn could replace"
        )));
    }
    Ok(config)
}

/// Model settings shared by related calls in a workflow or a curation pass.
#[derive(Clone)]
pub(crate) struct WorkflowModelCatalogue {
    models: swage_config::ModelCatalogConfig,
    providers: swage_config::ProviderCatalogConfig,
    generation: swage_config::model::GenerationConfig,
}

impl WorkflowModelCatalogue {
    pub(crate) fn capture(config: &swage_config::ResolvedConfig) -> Self {
        Self {
            models: config.models.clone(),
            providers: config.providers.clone(),
            generation: config.generation.clone(),
        }
    }

    pub(crate) fn apply(self, config: &mut swage_config::ResolvedConfig) {
        config.models = self.models;
        config.providers = self.providers;
        config.generation = self.generation;
    }
}

pub(crate) struct WorkflowTurnModel {
    pub(crate) catalogue: WorkflowModelCatalogue,
    pub(crate) key: Option<String>,
    pub(crate) refusal: Option<GatewayError>,
    pub(crate) source: &'static str,
}

/// Resolve the configuration a turn runs under: the running configuration —
/// the global layer as loaded at startup and replaced by settings saves —
/// with the session's topic and agent layers read now and overlaid on it.
/// That is the one reload policy for every scope (swage-config's resolver
/// states it): a global file edit applies at the next start everywhere, a
/// topic or agent file edit at the next turn under it, and a scope with no
/// files of its own runs under the running configuration unchanged. A
/// present but invalid scope file fails the turn.
///
/// Questions switched off for the installation are off in every scope,
/// whatever its files say, so this is where that setting is read: a question
/// is not put where the configuration returned here skips permissions.
pub(crate) fn load_session_config_from_root(
    root: &Path,
    active_config: swage_config::ResolvedConfig,
    scope: &ScopeLocation,
    agent_id: &str,
) -> Result<swage_config::ResolvedConfig, GatewayError> {
    let off_everywhere = active_config.dangerously_skip_permissions;
    let mut config = swage_config::overlay_scope_layers(active_config, root, scope, agent_id)
        .map_err(|error| GatewayError::ConfigError(error.to_string()))?;
    config.dangerously_skip_permissions |= off_everywhere;
    Ok(config)
}

/// The tool rules a stored definition sets, where the configuration it runs
/// under defines `bundles`. A name it denies stands for the bundle it defines
/// itself, else for the configuration's, so a person who withholds a bundle
/// need not know where it is set out. What it allows names its own bundles
/// alone: a grant is never wider for a change made elsewhere.
pub(crate) fn definition_permissions(
    value: &serde_json::Value,
    bundles: &std::collections::BTreeMap<String, Vec<String>>,
) -> Result<swage_config::ToolPermissionConfig, serde_json::Error> {
    let mut rules: swage_config::ToolPermissionConfig = serde_json::from_value(value.clone())?;
    for name in &rules.deny {
        if !rules.bundles.contains_key(name)
            && let Some(members) = bundles.get(name)
        {
            // An allow rule of the same name gains nothing by this, since
            // the denial covers every one of these tools.
            rules.bundles.insert(name.clone(), members.clone());
        }
    }
    Ok(rules)
}

/// Overlay an effective agent definition onto the session's resolved config.
///
/// The definition is the agent's character; the file hierarchy is ambient
/// operator configuration. Its instructions append after the operator's, its
/// model preference applies only where the session has no explicit
/// selection, and its permission overlay intersects with the resolved
/// grants — a definition can narrow what an agent may do, never widen it.
/// The tools it names to no effect are kept in `tools_without_effect`, which
/// is what everything that shows the definition or the turn reads. `install`
/// is the installation's own configuration, under any file layers `config`
/// carries, and `tools` the tools it has, which say whether a wildcard gives
/// the agent anything.
pub(crate) fn apply_agent_definition(
    mut config: swage_config::ResolvedConfig,
    definition: &swage_storage::NewAgentDefinition,
    install: &swage_config::ResolvedConfig,
    tools: &std::collections::BTreeSet<String>,
) -> swage_config::ResolvedConfig {
    if !definition.instructions.trim().is_empty() {
        if !config.instructions.is_empty() && config.instruction_sources.is_empty() {
            config.instruction_sources.push(HierarchyLevel::Global);
        }
        config.instruction_sources.push(HierarchyLevel::Agent);
        if config.instructions.is_empty() {
            config.instructions = definition.instructions.clone();
        } else {
            config.instructions = format!("{}\n\n{}", config.instructions, definition.instructions);
        }
    }

    if let Some(model_id) = definition
        .model_id
        .as_deref()
        .filter(|id| !id.trim().is_empty())
    {
        config.models.default = model_id.to_owned();
    }

    let overlay = definition.tool_permissions.as_ref().and_then(|value| {
        match definition_permissions(value, config.tool_bundles()) {
            Ok(overlay) => Some(overlay),
            Err(error) => {
                // A malformed overlay must not silently leave the agent's
                // broader grants intact while looking applied. Change-case
                // validation rejects these before storage; a row that fails
                // here anyway is surfaced, and the session falls back to
                // the resolved config's own grants.
                tracing::warn!(
                    agent_id = %definition.id,
                    %error,
                    "agent definition's permission overlay does not parse; ignoring it"
                );
                None
            }
        }
    });
    if let Some(mut permissions) = overlay {
        // Only file settings may set approval requirements for an agent.
        permissions.require_approval.clear();
        let original = config.runtime.tools.permissions.clone();
        config = apply_tool_permission_bound(config, &permissions, tools);
        let effective = super::turn_permissions(&config, &install.runtime.tools.permissions, tools);
        config.tools_without_effect = tools_without_effect(
            &permissions,
            &original,
            &install.runtime.tools.permissions,
            config.scoped_tool_lists,
            tools,
            &effective,
        );
    }

    config.declared_skills = definition.skills.clone();
    if let Some(schema) = &definition.output_schema {
        config.output.schema = Some(schema.clone());
    }
    if let Some(max_retries) = definition.output_max_retries {
        config.output.max_retries = max_retries;
    }

    config
}

/// The tools a definition's allow list names, bundles of its own expanded,
/// that an agent run under it is not given, once for each rule that has to
/// change before it is; its `*` among them where the agent is given none of
/// the `tools` that stands for. `grants` is what the agent has before the
/// definition narrows it: the `install`'s rules, with the lists a topic's or
/// an agent's file sets (`scoped`) in place of its own. A tool the definition
/// denies as well is left out, since the definition itself says the agent is
/// without it.
fn tools_without_effect(
    definition: &swage_config::model::ToolPermissionConfig,
    grants: &swage_config::model::ToolPermissionConfig,
    install: &swage_config::model::ToolPermissionConfig,
    scoped: swage_config::ScopedToolLists,
    tools: &std::collections::BTreeSet<String>,
    effective: &swage_tool::permission::PermissionConfig,
) -> Vec<ToolWithoutEffect> {
    let original: Vec<_> = expanded_grants(grants.allow.clone(), &grants.bundles, tools)
        .into_iter()
        .collect();
    let installed_denials = joined_denials(install, install);
    // Every rule that has to change before the agent is given `tool`, none
    // where it is given it: a grant past a denial is no use, nor is lifting
    // the denial of a tool nothing grants.
    let rules_against = |tool: &str| {
        // Only the combined rules know whether a named exception stands.
        if swage_tool::permission::check_permission(effective, tool).is_ok() {
            return Vec::new();
        }
        let mut rules = Vec::new();
        let ungranted = !grants_tool(grants, tool);
        // Where a file sets the allow list, or its bundles take a tool out of
        // what the installation grants, no installation rule gives it back.
        let ungranted_by_file = ungranted && (scoped.allow || grants_tool(install, tool));
        if ungranted && !ungranted_by_file {
            rules.push(ToolWithoutEffectReason::NotAllowed);
        }
        if ungranted_by_file
            || ((scoped.deny || !withholds_tool(install, tool)) && withholds_tool(grants, tool))
        {
            rules.push(ToolWithoutEffectReason::WithheldByFile);
        }
        // A denial can take away the last file tool supplying a shell
        // without naming the shell itself.
        let lost_grant = !ungranted
            && !swage_tool::permission::grants(&original, &installed_denials, tool, |_, _| false);
        if withholds_tool(install, tool) || lost_grant {
            rules.push(ToolWithoutEffectReason::Denied);
        }
        rules
    };
    // A name that stands for several tools gives the agent something as soon
    // as one of them has no rule against it, so it is explained by the tool
    // that takes fewest changes. A missing grant comes before a denial: that
    // grant can be the name's own, which reaches the rest. Tools the
    // definition denies do not count, and with none left nothing is said.
    let rules_against_all = |tools: &mut dyn Iterator<Item = &str>| {
        tools
            .filter(|tool| !withholds_tool(definition, tool))
            .map(rules_against)
            .min_by_key(|rules| {
                let granted = !rules.contains(&ToolWithoutEffectReason::NotAllowed);
                let denied = rules.contains(&ToolWithoutEffectReason::Denied);
                (rules.len(), granted, denied)
            })
    };
    let wildcard = definition
        .allow
        .iter()
        .any(|name| name == "*")
        .then(|| rules_against_all(&mut tools.iter().map(String::as_str)))
        .flatten()
        .map(|rules| ("*".to_owned(), rules));
    let named = definition.allow.iter().filter(|name| *name != "*").cloned();
    let named = expanded_grants(named, &definition.bundles, tools)
        .into_iter()
        .filter(|name| is_current(name) && !withholds_tool(definition, name))
        .map(|name| {
            // A tool's own name reaches the tool, whatever bundle shares it.
            let bundle = grants.bundles.get(&name).filter(|_| !tools.contains(&name));
            let rules = if let Some(members) = bundle {
                // The definition's `*`, or its other names, may reach
                // everything the bundle holds. Where they do not, naming the
                // rest is not enough if a rule is against them as well.
                let mut unnamed = members
                    .iter()
                    .map(String::as_str)
                    .filter(|tool| !grants_tool(definition, tool));
                rules_against_all(&mut unnamed).map_or_else(Vec::new, |rules| {
                    [vec![ToolWithoutEffectReason::InstallationBundle], rules].concat()
                })
            } else {
                rules_against(&name)
            };
            (name, rules)
        });
    wildcard
        .into_iter()
        .chain(named)
        .flat_map(|(name, rules)| {
            rules.into_iter().map(move |reason| ToolWithoutEffect {
                name: name.clone(),
                reason,
            })
        })
        .collect()
}

/// Apply a resolved task definition as a final, narrowing child overlay.
pub(crate) fn apply_task_definition(
    mut config: swage_config::ResolvedConfig,
    definition: &swage_storage::TaskDefinition,
    tools: &std::collections::BTreeSet<String>,
) -> Result<swage_config::ResolvedConfig, GatewayError> {
    if !definition.instructions.trim().is_empty() {
        if !config.instructions.is_empty() && config.instruction_sources.is_empty() {
            config.instruction_sources.push(HierarchyLevel::Global);
        }
        config.instruction_sources.push(HierarchyLevel::Agent);
        config.instructions = if config.instructions.is_empty() {
            definition.instructions.clone()
        } else {
            format!("{}\n\n{}", config.instructions, definition.instructions)
        };
    }
    if let Some(model) = definition
        .model_id
        .as_deref()
        .filter(|v| !v.trim().is_empty())
    {
        ensure_model_offered(
            &config.models,
            model,
            &format!("The model configured for task '{}'", definition.id),
            "Choose an offered model in the task definition.",
        )?;
        config.models.default = model.to_owned();
    }
    if let Some(value) = &definition.tool_permissions {
        let permissions = definition_permissions(value, config.tool_bundles()).map_err(|e| {
            GatewayError::ValidationError(format!(
                "task definition '{}' has invalid permissions: {e}",
                definition.id
            ))
        })?;
        config = apply_tool_permission_bound(config, &permissions, tools);
    }
    if let Some(schema) = &definition.output_schema {
        config.output.schema = Some(schema.clone());
    }
    if let Some(retries) = definition.output_max_retries {
        config.output.max_retries = retries;
    }
    Ok(config)
}

pub(super) fn in_bundle(
    rules: &swage_config::ToolPermissionConfig,
    entry: &str,
    name: &str,
) -> bool {
    rules
        .bundles
        .get(entry)
        .is_some_and(|members| members.iter().any(|member| member == name))
}

/// What a turn may be told it can call, including when a denial narrows
/// a wildcard or bundle. An approval rule still leaves the tool available.
#[cfg(test)]
pub(crate) fn permits_tool(rules: &swage_config::ToolPermissionConfig, tool: &str) -> bool {
    swage_tool::permission::permits(&rules.allow, &rules.deny, tool, |entry, name| {
        in_bundle(rules, entry, name)
    })
}

fn withholds_tool(rules: &swage_config::ToolPermissionConfig, tool: &str) -> bool {
    swage_tool::permission::withholds(&rules.allow, &rules.deny, tool, |entry, name| {
        in_bundle(rules, entry, name)
    })
}

/// Whether the allow list grants a tool: by its name, by a bundle that holds
/// it, by a wildcard, or with a tool that brings it.
fn grants_tool(rules: &swage_config::ToolPermissionConfig, tool: &str) -> bool {
    swage_tool::permission::grants(&rules.allow, &rules.deny, tool, |entry, name| {
        in_bundle(rules, entry, name)
    })
}

/// The tools `names` reach: a bundle's label reaches what `bundles` holds
/// under it, and a name that is also one of the `tools` reaches that tool as
/// well, as it does where a call is checked
/// (`swage_tool::permission::check_permission`).
pub(super) fn expanded_names(
    names: impl IntoIterator<Item = String>,
    bundles: &std::collections::BTreeMap<String, Vec<String>>,
    tools: &std::collections::BTreeSet<String>,
) -> std::collections::BTreeSet<String> {
    names
        .into_iter()
        .flat_map(|name| super::expanded_name(name, bundles, |name| tools.contains(name)))
        .collect()
}

/// Only a top-level star grants every ordinary tool. A bundle contains
/// literal names, even when someone typed a star in its member list.
pub(super) fn expanded_grants(
    names: impl IntoIterator<Item = String>,
    bundles: &std::collections::BTreeMap<String, Vec<String>>,
    tools: &std::collections::BTreeSet<String>,
) -> std::collections::BTreeSet<String> {
    names
        .into_iter()
        .flat_map(|name| {
            if name == "*" {
                return vec![name];
            }
            let mut members = super::expanded_name(name, bundles, |name| tools.contains(name));
            members.retain(|member| member != "*");
            members
        })
        .collect()
}

/// Whether `name` is not that of a tool that is gone.
fn is_current(name: &str) -> bool {
    swage_tool::permission::is_current_name(name)
}

/// Resolve each denial where it was written. Keep the original name as
/// well, since it can also be a tool (including a plugin loaded later) or a
/// pattern. Never interpret a member as another bundle in the receiving scope.
pub(super) fn joined_denials(
    left: &swage_config::ToolPermissionConfig,
    right: &swage_config::ToolPermissionConfig,
) -> Vec<String> {
    let mut denied = Vec::new();
    for rules in [left, right] {
        for entry in &rules.deny {
            let members = rules
                .bundles
                .get(entry)
                .into_iter()
                .flatten()
                .map(|member| glob::Pattern::escape(member));
            for name in std::iter::once(entry.clone()).chain(members) {
                if !denied.contains(&name) {
                    denied.push(name);
                }
            }
        }
    }
    denied
}

/// Keep the part of each original list that can grant a looking shell.
/// Even an empty list matters: that side gives neither shell.
fn shell_grants(allow: &std::collections::BTreeSet<String>) -> Vec<String> {
    use swage_tool::permission::{LOOKING_SHELLS, brings};
    allow
        .iter()
        .filter(|name| {
            *name == "*" || LOOKING_SHELLS.contains(&name.as_str()) || !brings(name).is_empty()
        })
        .cloned()
        .collect()
}

/// Each side must still have at least one way to grant this tool.
pub(super) fn shared_grant(bounds: &[Vec<String>], denied: &[String], tool: &str) -> bool {
    bounds
        .iter()
        .all(|side| swage_tool::permission::grants(side, denied, tool, |_, _| false))
}

/// The tools the approval rules of `permissions` name, bundles expanded.
pub(crate) fn tools_named_for_approval(
    permissions: &swage_config::model::ToolPermissionConfig,
    tools: &std::collections::BTreeSet<String>,
) -> std::collections::BTreeSet<String> {
    expanded_approval_entries(permissions, tools)
        .iter()
        .map(|entry| entry.tool_name().to_owned())
        .collect()
}

pub(super) fn approval_entry(entry: RequireApprovalEntry) -> super::ToolRequireApprovalEntry {
    match entry {
        RequireApprovalEntry::Simple(tool_name) => super::ToolRequireApprovalEntry {
            tool_name,
            ..Default::default()
        },
        RequireApprovalEntry::WithOptions(options) => super::ToolRequireApprovalEntry {
            tool_name: options.tool,
            timeout_secs: options.timeout,
            timeout_policy: options.timeout_policy,
        },
    }
}

pub(super) fn expanded_approval_entries(
    permissions: &swage_config::model::ToolPermissionConfig,
    tools: &std::collections::BTreeSet<String>,
) -> Vec<swage_config::model::RequireApprovalEntry> {
    let mut expanded: Vec<swage_config::model::RequireApprovalEntry> = Vec::new();
    for entry in &permissions.require_approval {
        for tool in expanded_names([entry.tool_name().to_string()], &permissions.bundles, tools) {
            if expanded.iter().any(|existing| existing.tool_name() == tool) {
                continue;
            }
            expanded.push(match entry {
                swage_config::model::RequireApprovalEntry::Simple(_) => {
                    swage_config::model::RequireApprovalEntry::Simple(tool)
                }
                swage_config::model::RequireApprovalEntry::WithOptions(
                    swage_config::model::RequireApprovalOptions {
                        timeout,
                        timeout_policy,
                        ..
                    },
                ) => swage_config::model::RequireApprovalEntry::WithOptions(
                    swage_config::model::RequireApprovalOptions {
                        tool,
                        timeout: *timeout,
                        timeout_policy: timeout_policy.clone(),
                    },
                ),
            });
        }
    }
    let as_rules: Vec<_> = expanded.iter().cloned().map(approval_entry).collect();
    for shell in swage_tool::permission::LOOKING_SHELLS {
        if (!tools.is_empty() && !tools.contains(shell))
            || expanded
                .iter()
                .any(|existing| existing.tool_name() == shell)
        {
            continue;
        }
        if let Some(rule) =
            swage_tool::permission::approval_rule(&as_rules, shell, |_, _| false, true)
        {
            expanded.push(
                if rule.timeout_secs.is_none() && rule.timeout_policy.is_none() {
                    swage_config::model::RequireApprovalEntry::Simple(shell.to_owned())
                } else {
                    swage_config::model::RequireApprovalEntry::WithOptions(
                        swage_config::model::RequireApprovalOptions {
                            tool: shell.to_owned(),
                            timeout: rule.timeout_secs,
                            timeout_policy: rule.timeout_policy.clone(),
                        },
                    )
                },
            );
        }
    }
    expanded
}

/// What a turn's tools may do: the tools its model is `sent`, the tools its
/// agent's definition names `without_effect`, the grants its dispatcher
/// decides calls under (`ToolDispatcher::permissions`), bundles expanded, and
/// the `approvals` its calls meet as that dispatcher enforces them
/// (`ToolDispatcher::enforced_approvals`), written as approval entries are
/// configured. The dispatcher's grants, not the configuration's, so the
/// install's denials that a topic's own list replaces still show. A tool the
/// grants name and the denials withhold is recorded as denied alone, and so
/// is a wildcard where the denials withhold every one of the dispatcher's
/// `tools` it stands for. A name `without_effect` is not recorded as allowed:
/// a bundle's label can stand in the grants and reach no tool.
pub(crate) fn effective_tool_permissions_record(
    permissions: &swage_tool::permission::PermissionConfig,
    approvals: &[swage_tool::permission::RequireApprovalEntry],
    sent: &swage_tool::registry::OfferedTools,
    sources: &ToolRuleSources,
    tools: &swage_tool::registry::ToolRegistry,
) -> swage_protocol::client::context::EffectiveToolPermissions {
    let tools: std::collections::BTreeSet<String> = tools
        .list()
        .into_iter()
        .flat_map(swage_tool::operation::of_tool)
        .map(str::to_owned)
        .collect();
    let allow = if permissions.allow.iter().any(|tool| tool == "*") {
        // A dispatcher with no tools leaves only the wildcard itself to hold
        // against the denials.
        let mut stands_for: Vec<&str> = tools.iter().map(String::as_str).collect();
        if stands_for.is_empty() {
            stands_for.push("*");
        }
        // A star alone cannot explain an explicit-only grant.
        let (named, ordinary): (Vec<_>, Vec<_>) = stands_for
            .into_iter()
            .filter(|tool| swage_tool::permission::check_permission(permissions, tool).is_ok())
            .partition(|tool| swage_tool::operation::named_only(tool));
        (!ordinary.is_empty())
            .then_some("*")
            .into_iter()
            .chain(named)
            // Keep any exception where the wildcard alone would
            // leave a tool withheld by a rule on another tool.
            .chain(ordinary.into_iter().filter(|tool| {
                swage_tool::permission::withholds(&[], &permissions.deny, tool, |_, _| false)
            }))
            .map(str::to_owned)
            .collect()
    } else {
        let bundles = permissions.bundles.clone().into_iter().collect();
        let named = expanded_grants(permissions.allow.clone(), &bundles, &tools);
        let brought: std::collections::BTreeSet<_> = named
            .iter()
            .flat_map(|tool| swage_tool::permission::brings(tool))
            .map(|tool| (*tool).to_owned())
            .collect();
        named
            .union(&brought)
            .filter(|tool| is_current(tool))
            .filter(|tool| swage_tool::permission::check_permission(permissions, tool).is_ok())
            .filter(|tool| {
                !sources
                    .tools_without_effect
                    .iter()
                    .any(|without| without.name == **tool)
            })
            .cloned()
            .collect()
    };
    let approvals: Vec<_> = approvals
        .iter()
        .map(|entry| match (entry.timeout_secs, &entry.timeout_policy) {
            (None, None) => RequireApprovalEntry::Simple(entry.tool_name.clone()),
            (timeout, timeout_policy) => {
                RequireApprovalEntry::WithOptions(RequireApprovalOptions {
                    tool: entry.tool_name.clone(),
                    timeout,
                    timeout_policy: timeout_policy.clone(),
                })
            }
        })
        .collect();
    swage_protocol::client::context::EffectiveToolPermissions {
        sent: Some(sent.names.iter().cloned().collect()),
        without_effect: sources.tools_without_effect.clone(),
        unmatched_denials: sources.unmatched_denials(&tools),
        allow,
        deny: permissions.deny.clone(),
        require_approval: approvals,
    }
}

fn deny_entries(rules: &swage_config::ToolPermissionConfig) -> Vec<(String, Vec<String>)> {
    rules
        .deny
        .iter()
        .map(|entry| {
            (
                entry.clone(),
                rules.bundles.get(entry).cloned().unwrap_or_default(),
            )
        })
        .collect()
}

fn original_denials(config: &swage_config::ResolvedConfig) -> Vec<(String, Vec<String>)> {
    if config.narrowed_tool_bundles.is_some() {
        config.original_denials.clone()
    } else {
        deny_entries(&config.runtime.tools.permissions)
    }
}

/// The rules behind one dispatcher's grants, captured before the child
/// session exists. A later plugin binding can change the available tools
/// but must still check the same rules, including the installation's.
pub(crate) struct ToolRuleSources {
    tools_without_effect: Vec<ToolWithoutEffect>,
    denials: Vec<(String, Vec<String>)>,
}

impl ToolRuleSources {
    pub(crate) fn new(
        config: &swage_config::ResolvedConfig,
        install: &swage_config::ResolvedConfig,
    ) -> Self {
        let mut denials = original_denials(config);
        denials.extend(original_denials(install));
        Self {
            tools_without_effect: config.tools_without_effect.clone(),
            denials,
        }
    }

    pub(crate) fn record(
        &self,
        dispatcher: &super::ToolDispatcher,
    ) -> swage_protocol::client::context::EffectiveToolPermissions {
        effective_tool_permissions_record(
            dispatcher.permissions(),
            &dispatcher.enforced_approvals(),
            &dispatcher.offered(),
            self,
            dispatcher.registry(),
        )
    }

    /// Test the names as written, before expanding a bundle loses the
    /// distinction between its label and a tool it contains.
    pub(crate) fn unmatched_denials(
        &self,
        tools: &std::collections::BTreeSet<String>,
    ) -> Vec<String> {
        let mut missing = std::collections::BTreeSet::new();
        for (entry, members) in &self.denials {
            if !tools.iter().any(|tool| {
                swage_tool::permission::denies_name(std::slice::from_ref(entry), tool, |_, tool| {
                    members.iter().any(|member| member == tool)
                })
            }) {
                missing.insert(entry.clone());
            }
        }
        missing.into_iter().collect()
    }
}

/// Confine a worker's resolved config to its dispatching context's grants.
///
/// An ephemeral worker dispatched by a workflow run derives its grants from
/// the dispatching context as a subset — intersection, never expansion (the
/// configuration-capability Decision's rule). The bound context arrives
/// already resolved (file config plus its own definition overlay), and only
/// tool permissions are confined: the worker's instructions, model, and
/// output contract are its own business.
///
/// Each side expands grants using its own bundles before intersecting them.
/// A label shared by both sides can grant different tools on each side.
/// Concrete tool names are the only safe meeting point. The dispatcher's
/// approval demands also stand on the worker: a tool the dispatching context
/// could only use with approval must not run approval-free in a worker it
/// dispatched.
pub(crate) fn apply_dispatch_bound(
    config: swage_config::ResolvedConfig,
    bound: &swage_config::ResolvedConfig,
    tools: &std::collections::BTreeSet<String>,
) -> swage_config::ResolvedConfig {
    narrow_permissions(
        config,
        &bound.runtime.tools.permissions,
        tools,
        original_denials(bound),
        &bound.tool_grant_bounds,
    )
}

/// Only the starting tools have to appear on both sides. A tool the
/// agent names later still meets either side's denials and reviews.
fn apply_tool_permission_bound(
    config: swage_config::ResolvedConfig,
    bound: &swage_config::model::ToolPermissionConfig,
    tools: &std::collections::BTreeSet<String>,
) -> swage_config::ResolvedConfig {
    narrow_permissions(config, bound, tools, deny_entries(bound), &[])
}

fn narrow_permissions(
    mut config: swage_config::ResolvedConfig,
    bound: &swage_config::model::ToolPermissionConfig,
    tools: &std::collections::BTreeSet<String>,
    denials: Vec<(String, Vec<String>)>,
    bound_grants: &[Vec<String>],
) -> swage_config::ResolvedConfig {
    use swage_tool::permission::{LOOKING_SHELLS, denies_name};

    let worker = &mut config.runtime.tools.permissions;
    if config.narrowed_tool_bundles.is_none() {
        config.original_denials = deny_entries(worker);
        config.narrowed_tool_bundles = Some(worker.bundles.clone());
    }
    config.original_denials.extend(denials);
    let own = expanded_grants(worker.allow.clone(), &worker.bundles, tools);
    let other = expanded_grants(bound.allow.clone(), &bound.bundles, tools);
    // A wildcard alone leaves ordinary grants untouched, but cannot
    // supply an operation that has to be named on both sides.
    if bound.allow == ["*"]
        && bound.deny.is_empty()
        && bound.require_approval.is_empty()
        && !own
            .iter()
            .any(|name| swage_tool::operation::named_only(name))
    {
        return config;
    }
    if config.tool_grant_bounds.is_empty() {
        config.tool_grant_bounds.push(shell_grants(&own));
    }
    if bound_grants.is_empty() {
        config.tool_grant_bounds.push(shell_grants(&other));
    } else {
        config.tool_grant_bounds.extend_from_slice(bound_grants);
    }

    let mut denied = joined_denials(worker, bound);
    // A denial already in force on either side cannot be lifted by a
    // named exception on the other. Only carry actual names in allow.
    // Shared, indirect grants are settled once all denials are known.
    let mut allow = match (own.contains("*"), other.contains("*")) {
        (true, true) => std::collections::BTreeSet::from(["*".to_owned()]),
        (true, false) => other.clone(),
        (false, true) => own.clone(),
        (false, false) => own.intersection(&other).cloned().collect(),
    };
    allow.retain(|name| !swage_tool::operation::named_only(name));
    allow.extend(
        own.intersection(&other)
            .filter(|name| swage_tool::operation::named_only(name))
            .cloned(),
    );
    for shell in LOOKING_SHELLS {
        if !own.contains(shell) && !other.contains(shell) {
            continue;
        }
        let withheld = withholds_tool(worker, shell) || withholds_tool(bound, shell);
        if withheld && !denies_name(&denied, shell, |_, _| false) {
            denied.push(shell.to_owned());
        }
        if !withheld && shared_grant(&config.tool_grant_bounds, &denied, shell) {
            allow.insert(shell.to_owned());
        } else {
            allow.remove(shell);
        }
    }
    let mut reviews = expanded_approval_entries(worker, tools);
    let mut carried: std::collections::BTreeSet<String> = expanded_approval_entries(bound, tools)
        .into_iter()
        .map(|entry| entry.tool_name().to_owned())
        .collect();
    // Keep the worker's timers. For a new review the worker's defaults apply.
    for entry in &reviews {
        carried.remove(entry.tool_name());
    }
    reviews.extend(carried.into_iter().map(RequireApprovalEntry::Simple));
    worker.allow = allow.into_iter().collect();
    worker.deny = denied;
    worker.require_approval = reviews;
    worker.bundles.clear();
    config
}

pub(crate) fn resolve_model_catalogue_entry<'a>(
    models: &'a swage_config::ModelCatalogConfig,
    selected_model_id: &str,
) -> Option<(&'a str, &'a swage_config::ModelEndpointConfig)> {
    models.lookup(selected_model_id).ok().flatten()
}

pub(crate) fn resolve_requested_turn_model(
    config: &swage_config::ResolvedConfig,
    requested_model: &str,
) -> Result<String, GatewayError> {
    ensure_any_model_offered(
        &config.models,
        "this request",
        "Switch one on and try again.",
    )?;
    if config.models.withheld.contains_key(requested_model) {
        return Err(GatewayError::ValidationError(format!(
            "unknown model '{requested_model}': it is switched off in Settings. Choose an offered model."
        )));
    }
    config
        .models
        .lookup(requested_model)
        .map_err(|_| {
            GatewayError::ValidationError(format!(
                "ambiguous model alias '{requested_model}'; choose a catalogue key"
            ))
        })?
        .map(|(key, _)| key.to_owned())
        .ok_or_else(|| {
            let mut available: Vec<_> = config.models.entries.keys().map(String::as_str).collect();
            available.sort_unstable();
            GatewayError::ValidationError(format!(
                "unknown model '{requested_model}'; available models: {}",
                available.join(", ")
            ))
        })
}

/// `key` as the catalogue offers it now, by that key alone. A key a person
/// chose, or one a request was admitted with and that waits to run, names
/// the model it named then: a key the catalogue no longer holds is refused
/// even where another model now answers to it as an alias.
pub(crate) fn resolve_offered_model_key(
    config: &swage_config::ResolvedConfig,
    key: &str,
) -> Result<String, GatewayError> {
    if config.models.entries.contains_key(key) {
        return Ok(key.to_owned());
    }
    ensure_any_model_offered(
        &config.models,
        "this conversation",
        "Switch one on and send the message again.",
    )?;
    let reason = if config.models.withheld.contains_key(key) {
        "is switched off in Settings"
    } else if matches!(config.models.lookup(key), Ok(Some(_)) | Err(_)) {
        "names no model in the catalogue, only an alias"
    } else {
        "is not offered"
    };
    Err(GatewayError::ValidationError(format!(
        "The model '{key}' {reason}. Choose an offered model and send the message again."
    )))
}

/// Use the stored catalogue key as the default. An offered model's alias
/// cannot take over a stored selection.
pub(crate) fn effective_session_config(
    mut config: swage_config::ResolvedConfig,
    selected_model_id: Option<&str>,
) -> swage_config::ResolvedConfig {
    if let Some(key) = selected_model_id.filter(|key| !key.trim().is_empty()) {
        config.models.default = key.to_owned();
    }
    config
}

/// Refuse a catalogue whose scope switches off every model it had: it
/// leaves no default, and a turn with none would run on the installation's
/// provider instead.
pub(crate) fn ensure_some_model_offered(
    models: &swage_config::ModelCatalogConfig,
    subject: &str,
    remedy: &str,
) -> Result<(), GatewayError> {
    if models.default.is_empty() && !models.withheld.is_empty() {
        return Err(every_model_switched_off(subject, remedy));
    }
    ensure_any_model_offered(models, subject, remedy)
}

/// Refuse a catalogue that offers nothing because every model in it is
/// switched off. Checked before any refusal whose remedy is to choose
/// another model, which nobody can do until one is switched on.
pub(crate) fn ensure_any_model_offered(
    models: &swage_config::ModelCatalogConfig,
    subject: &str,
    remedy: &str,
) -> Result<(), GatewayError> {
    if models.entries.is_empty() && !models.withheld.is_empty() {
        return Err(every_model_switched_off(subject, remedy));
    }
    Ok(())
}

fn every_model_switched_off(subject: &str, remedy: &str) -> GatewayError {
    GatewayError::ValidationError(format!(
        "No model is offered for {subject}: every model it could run on is switched off in Settings. {remedy}"
    ))
}

pub(crate) fn ensure_model_offered(
    models: &swage_config::ModelCatalogConfig,
    key: &str,
    subject: &str,
    remedy: &str,
) -> Result<(), GatewayError> {
    if models.entries.contains_key(key) {
        return Ok(());
    }
    Err(GatewayError::ValidationError(format!(
        "{subject} '{key}' is {}. {remedy}",
        model_unavailable_reason(models, key)
    )))
}

/// Why a conversation whose earlier choice of model an upgrade could not
/// match has no model, ending on `remedy`.
pub(crate) fn unmatched_model_refusal(
    session: &swage_storage::Session,
    remedy: &str,
) -> Option<String> {
    session.unmatched_model_choice.as_ref().map(|choice| format!(
        "The conversation's previous model choice '{choice}' could not be matched during upgrade. {remedy}"
    ))
}

/// What a person was doing when the conversation's model refused it, so a
/// refusal tells them what to do next in words true of that action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ModelUse {
    /// Sending a message, which may carry a new choice of model.
    Message,
    /// Attaching an image, which waits on whether the model reads images.
    Image,
    /// A reply control asking the conversation's model for a completion.
    ReplyControl,
}

impl ModelUse {
    fn retry(self) -> &'static str {
        match self {
            Self::Message => "send the message again",
            Self::Image => "attach the image again",
            Self::ReplyControl => "use the control again",
        }
    }

    fn choose_another(self) -> String {
        match self {
            Self::Message => {
                "Choose another model for the conversation and send the message again.".to_owned()
            }
            other => format!(
                "Send a message with another model chosen for the conversation, then {}.",
                other.retry()
            ),
        }
    }
}

/// `config` with the conversation's model as its default, or why the
/// conversation has no model to serve `model_use`: an upgrade that could
/// not match its choice, a scope that switches off every model, or a model
/// the catalogue no longer offers.
pub(crate) fn conversation_model_config(
    config: swage_config::ResolvedConfig,
    session: &swage_storage::Session,
    model_use: ModelUse,
) -> Result<swage_config::ResolvedConfig, GatewayError> {
    let switch_on = format!("Switch one on and {}.", model_use.retry());
    ensure_any_model_offered(&config.models, "this conversation", &switch_on)?;
    if let Some(refusal) = unmatched_model_refusal(session, &model_use.choose_another()) {
        return Err(GatewayError::ValidationError(refusal));
    }
    let selected = session
        .selected_model_id
        .as_deref()
        .filter(|key| !key.trim().is_empty());
    let config = effective_session_config(config, selected);
    ensure_some_model_offered(&config.models, "this conversation", &switch_on)?;
    if !config.models.default.is_empty() {
        let subject = if selected.is_some() {
            "This conversation's model".to_owned()
        } else {
            format!("The model configured for agent '{}'", session.agent_id)
        };
        ensure_model_offered(
            &config.models,
            &config.models.default,
            &subject,
            &model_use.choose_another(),
        )?;
    }
    Ok(config)
}

/// Why the catalogue does not offer `model_key`, in words that end a
/// sentence naming the model.
pub(crate) fn model_unavailable_reason(
    models: &swage_config::ModelCatalogConfig,
    model_key: &str,
) -> &'static str {
    if models.withheld.contains_key(model_key) {
        "switched off in Settings"
    } else {
        "no longer offered"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use swage_config::RESERVED_WORKFLOW_AGENT_ID;

    #[test]
    fn compaction_uses_the_turns_window_and_reply_limit_unless_overridden() {
        use swage_agent::config::CompactionThreshold::{MessageCount, TokenCount};
        use swage_protocol::client::settings::CompactionThresholdConfig::{Messages, Tokens};

        let limits = |config: &swage_config::ResolvedConfig| {
            let agent = build_agent_config_with_workspace(
                "worker".into(),
                config,
                None,
                &ResolvedToolRoot::worker_placement("work".into()),
                vec![],
            );
            (agent.planning_window(), agent.compaction_threshold)
        };
        let mut config = swage_config::ResolvedConfig::default();
        assert_eq!(limits(&config), (32_768, TokenCount(20_972)));
        let mut model = swage_config::ModelEndpointConfig::default();
        model.listed.context_window = Some(10_000);
        model.listed.output_limit = Some(500);
        config.models.default = "small".into();
        config.models.entries.insert("small".into(), model);
        assert_eq!(limits(&config), (10_000, TokenCount(7_600)));

        let model = config.models.entries.get_mut("small").unwrap();
        model.context_window = Some(20_000);
        model.capabilities.output_limit = Some(1_000);
        assert_eq!(limits(&config), (20_000, TokenCount(15_200)));

        config
            .models
            .entries
            .get_mut("small")
            .unwrap()
            .generation_preset = Some("short".into());
        config.generation.presets.insert(
            "short".into(),
            swage_config::GenerationPresetConfig {
                max_tokens: Some(100),
                temperature: None,
                stop_sequences: vec![],
                metadata: None,
            },
        );
        assert_eq!(limits(&config), (20_000, TokenCount(15_920)));
        config.runtime.context.compaction_threshold = Some(Messages(7));
        assert_eq!(limits(&config), (20_000, MessageCount(7)));
        config.runtime.context.compaction_threshold = Some(Tokens(50_000));
        assert_eq!(limits(&config), (20_000, TokenCount(50_000)));
    }

    /// A model that reads no images is sent none; otherwise a configured
    /// count wins over a draw, a draw over the authored count.
    #[test]
    fn recent_result_images_follow_the_model_then_the_setting_then_a_draw() {
        let config = |reads_images, configured| {
            let mut config = swage_config::ResolvedConfig::default();
            config.providers.entries.insert(
                "house".into(),
                swage_config::ProviderEndpointConfig {
                    protocol: swage_config::Protocol::Anthropic,
                    ..Default::default()
                },
            );
            config.models.default = "m".into();
            config.models.entries.insert(
                "m".into(),
                swage_config::ModelEndpointConfig {
                    provider_id: "house".into(),
                    model_id: "m".into(),
                    capabilities: swage_config::ModelCapabilitiesConfig {
                        reads_images,
                        ..Default::default()
                    },
                    ..Default::default()
                },
            );
            config.runtime.tools.recent_result_images = configured;
            config
        };
        assert_eq!(
            turn_recent_result_images(&config(None, None), None),
            swage_core::AUTHORED_RECENT_RESULT_IMAGES
        );
        assert_eq!(turn_recent_result_images(&config(None, None), Some(1)), 1);
        assert_eq!(
            turn_recent_result_images(&config(None, Some(5)), Some(1)),
            5
        );
        assert_eq!(
            turn_recent_result_images(&config(Some(false), Some(5)), Some(1)),
            0
        );
        assert_eq!(
            turn_recent_result_images(&swage_config::ResolvedConfig::default(), None),
            0,
            "a turn with no routed model is sent no images"
        );
    }

    /// A model's own setting decides how far its reasoning is sent back,
    /// whatever a session's draw names; a draw decides only for a model that
    /// sets none; with neither, the provider's default applies, and a model
    /// whose provider is missing or cannot replay reasoning is sent none.
    #[test]
    fn a_draw_moves_only_the_default_reach_and_never_a_models_own_setting() {
        use swage_core::ReasoningReplay::{EveryRequest, Off, ToolRounds};
        let mut config = swage_config::ResolvedConfig::default();
        config.providers.entries.insert(
            "house".into(),
            swage_config::ProviderEndpointConfig {
                protocol: swage_config::Protocol::Anthropic,
                ..Default::default()
            },
        );
        let model = |provider: &str, own| swage_config::ModelEndpointConfig {
            provider_id: provider.into(),
            capabilities: swage_config::ModelCapabilitiesConfig {
                reasoning_replay: own,
                ..Default::default()
            },
            ..Default::default()
        };

        assert_eq!(
            turn_reasoning_replay(&config, &model("house", None), None),
            EveryRequest
        );
        assert_eq!(
            turn_reasoning_replay(&config, &model("house", None), Some(ToolRounds)),
            ToolRounds
        );
        assert_eq!(
            turn_reasoning_replay(&config, &model("house", Some(Off)), Some(ToolRounds)),
            Off
        );
        assert_eq!(
            turn_reasoning_replay(&config, &model("elsewhere", None), Some(EveryRequest)),
            Off
        );
        for protocol in [
            swage_config::Protocol::Codex,
            swage_config::Protocol::Plugin,
        ] {
            config.providers.entries.get_mut("house").unwrap().protocol = protocol;
            for override_reach in [None, Some(EveryRequest)] {
                assert_eq!(
                    turn_reasoning_replay(
                        &config,
                        &model("house", override_reach),
                        Some(ToolRounds)
                    ),
                    Off,
                );
            }
        }
    }

    /// A session's short-replies draw answers for every model that sets
    /// nothing of its own, never for one that does; the authored default
    /// leaves the configuration as it is.
    #[test]
    fn a_short_replies_draw_answers_only_for_models_that_set_none() {
        let mut config = swage_config::ResolvedConfig::default();
        for (key, own) in [("unset", None), ("set", Some(false))] {
            config.models.entries.insert(
                key.into(),
                swage_config::ModelEndpointConfig {
                    capabilities: swage_config::ModelCapabilitiesConfig {
                        short_replies: own,
                        ..Default::default()
                    },
                    ..Default::default()
                },
            );
        }

        assert_eq!(with_drawn_short_replies(config.clone(), None), config);
        let drawn = with_drawn_short_replies(config, Some(true));
        assert_eq!(
            drawn.models.entries["unset"].capabilities.short_replies,
            Some(true)
        );
        assert_eq!(
            drawn.models.entries["set"].capabilities.short_replies,
            Some(false)
        );
    }

    #[test]
    fn catalogue_lookup_and_provider_route_resolve_alias_identically() {
        let models = swage_config::ModelCatalogConfig {
            default: "canonical".into(),
            entries: [(
                "canonical".into(),
                swage_config::ModelEndpointConfig {
                    provider_id: "provider-a".into(),
                    model_id: "vendor-model".into(),
                    aliases: vec!["short-name".into()],
                    ..Default::default()
                },
            )]
            .into_iter()
            .collect(),
            ..Default::default()
        };
        let providers = swage_config::ProviderCatalogConfig {
            default: "provider-a".into(),
            entries: [(
                "provider-a".into(),
                swage_config::ProviderEndpointConfig::default(),
            )]
            .into_iter()
            .collect(),
        };

        let route = swage_config::resolve_provider_route(&models, &providers, Some("short-name"))
            .expect("alias route");
        let (model_key, model) =
            resolve_model_catalogue_entry(&models, "short-name").expect("gateway alias");

        assert_eq!(model_key, route.model_key);
        assert_eq!(model, route.model);
        assert_eq!(route.provider_id, "provider-a");
    }

    #[test]
    fn reserved_workflow_agent_config_does_not_replace_runtime_configuration() {
        let root = tempfile::tempdir().expect("temporary root");
        let topic_config = root.path().join("topics/dispatch/config.toml");
        let global_instructions = root.path().join("instructions/01-runtime.md");
        let reserved_config = root
            .path()
            .join("topics/dispatch/agents")
            .join(RESERVED_WORKFLOW_AGENT_ID)
            .join("config.toml");
        let ordinary_config = root
            .path()
            .join("topics/dispatch/agents/reviewer/config.toml");
        std::fs::create_dir_all(topic_config.parent().expect("topic directory"))
            .expect("create topic directory");
        std::fs::create_dir_all(
            global_instructions
                .parent()
                .expect("instructions directory"),
        )
        .expect("create instructions directory");
        std::fs::write(&global_instructions, "RUNTIME_ONLY_MARKER\n")
            .expect("write runtime instructions");
        std::fs::write(&topic_config, "[communication]\nmessage_ttl_secs = 73\n")
            .expect("write topic overlay");
        for config in [&reserved_config, &ordinary_config] {
            std::fs::create_dir_all(config.parent().expect("config directory"))
                .expect("create agent directory");
            std::fs::write(config, "[server]\nport = 4100\n").expect("write agent config");
        }

        let active = swage_config::ResolvedConfig {
            instructions: "RUNTIME_ONLY_MARKER".to_string(),
            ..Default::default()
        };
        let runtime_instructions = active.instructions.clone();
        let reserved = load_session_config_from_root(
            root.path(),
            active.clone(),
            &ScopeLocation::topic("dispatch"),
            RESERVED_WORKFLOW_AGENT_ID,
        )
        .expect("reserved worker config");
        let ordinary = load_session_config_from_root(
            root.path(),
            active,
            &ScopeLocation::topic("dispatch"),
            "reviewer",
        )
        .expect("ordinary agent config");

        assert!(
            reserved.instructions.contains(&runtime_instructions),
            "a reserved directory must not replace the running configuration: {}",
            reserved.instructions
        );
        assert_eq!(
            reserved.runtime.communication.message_ttl_secs, 73,
            "the reserved workflow worker must retain its topic configuration overlay"
        );
        assert_eq!(
            ordinary.server.port, 4100,
            "a normal agent directory must still select its resolved configuration"
        );
    }

    #[test]
    fn every_scope_reads_the_global_layer_from_the_running_configuration() {
        let root = tempfile::tempdir().expect("temporary root");
        // A hand edit to the global file made after startup: it waits for
        // the next start in every scope, whether or not a scope file exists.
        std::fs::write(root.path().join("config.toml"), "[server]\nport = 9000\n")
            .expect("write global config");
        let topic = ScopeLocation::topic("dispatch");
        let topic_config = topic.data_dir(root.path()).join("config.toml");
        std::fs::create_dir_all(topic_config.parent().expect("topic directory"))
            .expect("create topic directory");
        std::fs::write(&topic_config, "[communication]\nmessage_ttl_secs = 73\n")
            .expect("write topic overlay");

        let mut running = swage_config::ResolvedConfig {
            instructions: "RUNNING_INSTRUCTIONS".to_string(),
            ..Default::default()
        };
        running.server.port = 4242;

        for (scope, agent_id, expected_ttl) in [
            (
                ScopeLocation::General,
                "gateway",
                running.runtime.communication.message_ttl_secs,
            ),
            (topic.clone(), "reviewer", 73),
            (topic.clone(), RESERVED_WORKFLOW_AGENT_ID, 73),
        ] {
            let config =
                load_session_config_from_root(root.path(), running.clone(), &scope, agent_id)
                    .expect("session configuration");
            assert_eq!(
                config.server.port, 4242,
                "{scope:?}/{agent_id}: the global layer is the running configuration, not the file"
            );
            assert_eq!(
                config.runtime.communication.message_ttl_secs, expected_ttl,
                "{scope:?}/{agent_id}: the topic layer applies where the session has one"
            );
            assert!(
                config.instructions.starts_with("RUNNING_INSTRUCTIONS"),
                "{scope:?}/{agent_id}: the running instructions survive: {}",
                config.instructions
            );
        }
    }

    #[test]
    fn every_inherited_dispatch_bound_keeps_narrowing_the_worker() {
        let mut worker = swage_config::ResolvedConfig::default();
        worker.runtime.tools.permissions.allow = vec!["delegate".into(), "shell".into()];

        let mut upstream = swage_config::ResolvedConfig::default();
        upstream.runtime.tools.permissions.allow = vec!["delegate".into()];

        let mut immediate_sender = swage_config::ResolvedConfig::default();
        immediate_sender.runtime.tools.permissions.allow = vec!["delegate".into(), "shell".into()];

        let tools = tool_names(&[]);
        let confined = apply_dispatch_bound(
            apply_dispatch_bound(worker, &upstream, &tools),
            &immediate_sender,
            &tools,
        );
        assert_eq!(confined.runtime.tools.permissions.allow, vec!["delegate"]);
    }

    /// `install`, with no file layers over it, narrowed by `definition`.
    fn under_definition(
        install: swage_config::ResolvedConfig,
        definition: &swage_storage::NewAgentDefinition,
    ) -> swage_config::ResolvedConfig {
        apply_agent_definition(install.clone(), definition, &install, &tool_names(&[]))
    }

    fn definition_with(
        instructions: &str,
        model_id: Option<&str>,
        tool_permissions: Option<serde_json::Value>,
    ) -> swage_storage::NewAgentDefinition {
        swage_storage::NewAgentDefinition {
            light_work: false,
            id: "researcher".into(),
            topic_id: None,
            display_name: "Researcher".into(),
            description: String::new(),
            instructions: instructions.into(),
            model_id: model_id.map(str::to_owned),
            tool_permissions,
            skills: vec![],
            output_schema: None,
            output_max_retries: None,
        }
    }

    #[test]
    fn definition_instructions_append_after_operator_instructions() {
        let config = swage_config::ResolvedConfig {
            instructions: "Operator ambient rules.".into(),
            ..Default::default()
        };

        let applied = under_definition(
            config,
            &definition_with("Gather and cite evidence.", None, None),
        );

        let operator = applied
            .instructions
            .find("Operator ambient rules.")
            .unwrap();
        let agent = applied
            .instructions
            .find("Gather and cite evidence.")
            .unwrap();
        assert!(
            operator < agent,
            "the definition extends the operator's instructions, never precedes them"
        );
    }

    #[test]
    fn definition_fills_empty_instructions() {
        let config = swage_config::ResolvedConfig::default();
        let applied = under_definition(config, &definition_with("Agent character.", None, None));
        assert_eq!(applied.instructions, "Agent character.");
    }

    #[test]
    fn an_unoffered_agent_model_remains_the_configured_choice() {
        let config = swage_config::ResolvedConfig::default();
        let applied = under_definition(config, &definition_with("", Some("no-such-model"), None));
        assert_eq!(applied.models.default, "no-such-model");
        assert!(applied.models.default_model().is_none());
    }

    #[test]
    fn permission_overlay_intersects_and_never_expands() {
        let mut config = swage_config::ResolvedConfig::default();
        config.runtime.tools.permissions.allow = vec!["shell".into(), "knowledge_search".into()];

        let applied = under_definition(
            config,
            &definition_with(
                "",
                None,
                Some(serde_json::json!({
                    // The overlay asks for one held tool and one the config
                    // never granted: only the held one survives. The shape is
                    // a full ToolPermissionConfig — bundles included — as
                    // change-case validation requires.
                    "allow": ["knowledge_search", "schedule"],
                    "deny": ["browser_navigate"],
                    "bundles": {}
                })),
            ),
        );

        assert_eq!(
            applied.runtime.tools.permissions.allow,
            vec!["knowledge_search".to_string()],
            "intersection keeps only what both sides grant"
        );
        assert!(
            applied
                .runtime
                .tools
                .permissions
                .deny
                .contains(&"browser_navigate".to_string()),
            "overlay denies are added"
        );
    }

    #[test]
    fn agent_overlay_retains_bundle_grants_and_approvals_without_reexpanding_them() {
        use swage_tool::permission::{PermissionCheckResult, check_permission};

        let mut config = swage_config::ResolvedConfig::default();
        config.runtime.tools.permissions.allow = vec!["commands".into()];
        config.runtime.tools.permissions.bundles = [
            ("commands".into(), vec!["shell".into()]),
            ("shell".into(), vec!["file_write".into()]),
        ]
        .into();
        config.runtime.tools.permissions.require_approval =
            vec![swage_config::model::RequireApprovalEntry::Simple(
                "commands".into(),
            )];
        let applied = under_definition(
            config,
            &definition_with(
                "",
                None,
                Some(serde_json::json!({"allow": ["shell"], "deny": [], "bundles": {}})),
            ),
        );
        let permissions = super::super::build_permission_config(
            &applied,
            &swage_config::ResolvedConfig::default(),
            &crate::question::SessionAnswers::default(),
            &swage_tool::registry::ToolRegistry::new(),
            &tool_names(&[]),
        );
        assert!(matches!(
            check_permission(&permissions, "shell"),
            Ok(PermissionCheckResult::RequiresApproval { .. })
        ));
        assert!(check_permission(&permissions, "file_write").is_err());
    }

    #[test]
    fn task_definition_expands_bundles_and_carries_approval_without_expanding() {
        let mut config = swage_config::ResolvedConfig::default();
        config.runtime.tools.permissions.allow = vec!["file_read".into(), "shell".into()];
        let definition = swage_storage::TaskDefinition {
            id: "inspect".into(),
            instructions: "Inspect only.".into(),
            model_id: None,
            tool_permissions: Some(
                serde_json::json!({"allow":["readers"],"deny":[],"bundles":{"readers":["file_read","web_search"]},"require_approval":["readers"]}),
            ),
            output_schema: Some(serde_json::json!({"type":"object"})),
            output_max_retries: Some(4),
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        };
        let applied = apply_task_definition(config, &definition, &tool_names(&[])).unwrap();
        assert_eq!(applied.runtime.tools.permissions.allow, vec!["file_read"]);
        let shown = record(&applied, Some(reviewing(&applied)), &[]);
        assert_eq!(
            shown["require_approval"],
            serde_json::json!(["file_read", "shell_read_only", "web_search"])
        );
        assert_eq!(applied.output.schema, definition.output_schema);
        assert_eq!(applied.output.max_retries, 4);
        assert!(applied.instructions.ends_with("Inspect only."));
    }

    #[test]
    fn wildcard_config_narrows_to_the_overlay_allow() {
        let config = swage_config::ResolvedConfig::default();
        assert!(
            config
                .runtime
                .tools
                .permissions
                .allow
                .iter()
                .any(|t| t == "*")
        );

        let applied = under_definition(
            config,
            &definition_with(
                "",
                None,
                Some(serde_json::json!({
                    "allow": ["knowledge_search"],
                    "deny": [],
                    "bundles": {}
                })),
            ),
        );

        assert_eq!(
            applied.runtime.tools.permissions.allow,
            vec!["knowledge_search".to_string()],
            "an allow-all config defers to the definition's narrower grant"
        );
    }

    /// What a definition with this allow list names to no effect under
    /// `install`'s rules with `file`'s, if any, in their place.
    fn named_without_effect(
        allow: &[&str],
        install: &swage_config::ResolvedConfig,
        file: Option<&swage_config::ResolvedConfig>,
    ) -> Vec<(String, ToolWithoutEffectReason)> {
        let definition = definition_with(
            "",
            None,
            Some(serde_json::json!({"allow": allow, "deny": [], "bundles": {}})),
        );
        apply_agent_definition(
            file.unwrap_or(install).clone(),
            &definition,
            install,
            &tool_names(&["file_read", "shell", "settings"]),
        )
        .tools_without_effect
        .into_iter()
        .map(|tool| (tool.name, tool.reason))
        .collect()
    }

    fn tool_names(names: &[&str]) -> std::collections::BTreeSet<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    fn registry(names: &[&'static str]) -> swage_tool::registry::ToolRegistry {
        let mut registry = swage_tool::registry::ToolRegistry::new();
        for name in names {
            registry
                .register_builtin(std::sync::Arc::new(crate::test_support::NamedTool::new(
                    name,
                )))
                .unwrap();
        }
        registry
    }

    fn allowing(tools: &[&str]) -> swage_config::ResolvedConfig {
        let mut config = swage_config::ResolvedConfig::default();
        config.runtime.tools.permissions.allow =
            tools.iter().map(|tool| (*tool).to_owned()).collect();
        config
    }

    /// The configuration of a scope whose file sets these lists over an
    /// installation that allows and denies what `install` does.
    fn scoped_over(
        install: &swage_config::ResolvedConfig,
        allow: Option<&[&str]>,
        deny: Option<&[&str]>,
    ) -> swage_config::ResolvedConfig {
        let list = |tools: &[&str]| tools.iter().map(|tool| (*tool).to_owned()).collect();
        let mut config = install.clone();
        config.scoped_tool_lists = swage_config::ScopedToolLists {
            allow: allow.is_some(),
            deny: deny.is_some(),
        };
        if let Some(allow) = allow {
            config.runtime.tools.permissions.allow = list(allow);
        }
        if let Some(deny) = deny {
            config.runtime.tools.permissions.deny = list(deny);
        }
        config
    }

    fn ruled(allow: &[&str], deny: &[&str]) -> swage_config::ResolvedConfig {
        let mut config = allowing(allow);
        config.runtime.tools.permissions.deny =
            deny.iter().map(|tool| (*tool).to_owned()).collect();
        config
    }

    #[test]
    fn bundle_members_are_never_wildcard_rules() {
        let names = tool_names(&["shell", "file_read", "web_search"]);
        let mut rules = ruled(&["offered"], &["hidden"]);
        rules.runtime.tools.permissions.bundles = [
            ("offered".into(), vec!["*".into(), "file_read".into()]),
            (
                "hidden".into(),
                vec!["file_*".into(), "web_?earch".into(), "[s]hell".into()],
            ),
        ]
        .into();
        let broad = allowing(&["*"]);
        for wildcard in [false, true] {
            if wildcard {
                rules.runtime.tools.permissions.allow = vec!["*".into()];
            }
            for config in [
                rules.clone(),
                apply_dispatch_bound(rules.clone(), &broad, &names),
                apply_dispatch_bound(broad.clone(), &rules, &names),
            ] {
                let permissions = super::super::build_permission_config(
                    &config,
                    &broad,
                    &crate::question::SessionAnswers::default(),
                    &registry(&["shell", "file_read", "web_search"]),
                    &names,
                );
                assert_eq!(permissions.allow.iter().any(|name| name == "*"), wildcard);
                assert!(
                    swage_tool::permission::check_permission(&permissions, "file_read").is_ok()
                );
                for tool in ["shell", "web_search"] {
                    assert_eq!(
                        swage_tool::permission::check_permission(&permissions, tool).is_ok(),
                        wildcard
                    );
                }
            }
        }
    }

    #[test]
    fn denied_bundles_belong_to_the_rules_that_name_them() {
        let names = tool_names(&["shell", "file_read", "web_search"]);
        let mut install = ruled(&["*"], &["local"]);
        install.runtime.tools.permissions.bundles = [("local".into(), vec!["shell".into()])].into();
        assert_eq!(
            named_without_effect(&["shell"], &install, None),
            [("shell".into(), ToolWithoutEffectReason::Denied)]
        );
        let mut own = ruled(&["shell", "file_read", "web_search"], &["local"]);
        own.runtime.tools.permissions.bundles = [("local".into(), vec!["file_read".into()])].into();
        let definition = definition_with(
            "",
            None,
            Some(serde_json::to_value(&own.runtime.tools.permissions).unwrap()),
        );
        let agent = apply_agent_definition(install.clone(), &definition, &install, &names);
        let worker = apply_dispatch_bound(install.clone(), &own, &names);
        for narrowed in [agent, worker] {
            let record = record(&narrowed, None, &[]);
            assert_eq!(record["allow"], serde_json::json!(["web_search"]));
        }
    }

    #[test]
    fn a_tool_a_definition_names_takes_effect_once_the_installation_names_it_too() {
        use ToolWithoutEffectReason::NotAllowed;

        let named = ["*", "settings", "channel", "shell"];
        assert_eq!(
            named_without_effect(&named, &allowing(&["*"]), None),
            [],
            "a wildcard in the installation's rules reaches every tool"
        );
        assert_eq!(
            named_without_effect(&named, &allowing(&["shell"]), None),
            [
                ("channel".into(), NotAllowed),
                ("settings".into(), NotAllowed)
            ]
        );
        assert_eq!(
            named_without_effect(&named, &allowing(&["shell", "settings"]), None),
            [("channel".into(), NotAllowed)]
        );
        assert_eq!(
            named_without_effect(&named, &allowing(&["shell", "configuration"]), None),
            [],
            "a bundle in the installation's rules grants the tools it holds"
        );
        assert_eq!(
            named_without_effect(&named, &allowing(&["file_read"]), None),
            [
                ("channel".into(), NotAllowed),
                ("settings".into(), NotAllowed),
                ("shell".into(), NotAllowed),
            ]
        );
    }

    #[test]
    fn a_name_without_effect_says_which_rule_left_it_so() {
        use ToolWithoutEffectReason::{Denied, InstallationBundle, NotAllowed, WithheldByFile};

        let denying = ruled(&["*", "settings"], &["sett*"]);
        assert_eq!(
            named_without_effect(&["settings"], &denying, None),
            [("settings".into(), Denied)]
        );
        // A topic's own deny list replaces the installation's in its
        // configuration, and the dispatcher still keeps the installation's.
        assert_eq!(
            named_without_effect(
                &["settings"],
                &denying,
                Some(&scoped_over(&denying, None, Some(&[])))
            ),
            [("settings".into(), Denied)]
        );
        let install = allowing(&["*", "settings"]);
        assert_eq!(
            named_without_effect(
                &["settings"],
                &install,
                Some(&scoped_over(&install, Some(&["shell"]), None))
            ),
            [("settings".into(), WithheldByFile)]
        );
        assert_eq!(
            named_without_effect(&["scheduling"], &allowing(&["*"]), None),
            [("scheduling".into(), InstallationBundle)]
        );
        assert_eq!(
            named_without_effect(&["configuration"], &allowing(&["shell"]), None),
            [
                ("configuration".into(), InstallationBundle),
                ("configuration".into(), NotAllowed),
            ],
            "naming the bundle's tools leaves them for the installation to allow"
        );
        assert_eq!(
            named_without_effect(&["configuration"], &allowing(&["*"]), None),
            [("configuration".into(), InstallationBundle)]
        );
        assert_eq!(
            named_without_effect(&["*", "scheduling"], &allowing(&["*"]), None),
            [],
            "the wildcard gives the agent every tool that bundle holds"
        );
    }

    /// `config` with a bundle labelled with the name of each of two tools,
    /// holding other tools.
    fn with_bundles_named_after_tools(
        mut config: swage_config::ResolvedConfig,
    ) -> swage_config::ResolvedConfig {
        config.runtime.tools.permissions.bundles = std::collections::BTreeMap::from([
            ("settings".to_owned(), vec!["plugin_settings".to_owned()]),
            ("shell".to_owned(), vec!["channel".to_owned()]),
        ]);
        config
    }

    #[test]
    fn a_tool_sharing_an_installation_bundles_name_is_explained_as_the_tool() {
        use ToolWithoutEffectReason::{Denied, InstallationBundle, NotAllowed};

        let install = |allow: &[&str]| with_bundles_named_after_tools(allowing(allow));
        for named in [&["*", "settings"][..], &["settings"]] {
            assert_eq!(
                named_without_effect(named, &install(&["file_read"]), None),
                [("settings".into(), NotAllowed)],
                "{named:?}"
            );
            assert_eq!(
                named_without_effect(named, &install(&["file_read", "settings"]), None),
                [],
                "{named:?}"
            );
        }
        let mut denying = install(&["*", "settings"]);
        denying.runtime.tools.permissions.deny = vec!["settings".into()];
        assert_eq!(
            named_without_effect(&["settings"], &denying, None),
            [("settings".into(), Denied)]
        );
        // A label that is no tool's name is still explained as a bundle.
        let mut labelled = install(&["*"]);
        labelled
            .runtime
            .tools
            .permissions
            .bundles
            .insert("reading".into(), vec!["file_read".into()]);
        assert_eq!(
            named_without_effect(&["reading"], &labelled, None),
            [("reading".into(), InstallationBundle)]
        );
        let own = serde_json::json!({"allow": ["reading"], "deny": [], "bundles": {}});
        let agent = under_definition(labelled, &definition_with("", None, Some(own)));
        assert_eq!(
            record(&agent, None, &[])["allow"],
            serde_json::json!([]),
            "a name that reaches no tool is not recorded as allowed"
        );
    }

    /// Whatever the two sides' lists and bundles hold, an agent is given the
    /// tools both sides grant and no other, is told of each it names and is
    /// not given, and meets the approvals set on those it is given, whichever
    /// side set them.
    #[test]
    fn bundles_named_after_tools_neither_add_nor_lose_a_tool() {
        use swage_tool::permission::{PermissionCheckResult, check_permission};

        let names = ["settings", "shell", "plugin_settings", "channel", "topic"];
        let tools = registry(&names);
        let installed = tool_names(&names);
        let lists = || {
            (0..8).map(|chosen| {
                ["*", "settings", "shell"]
                    .into_iter()
                    .enumerate()
                    .filter(|(place, _)| chosen & (1 << place) != 0)
                    .map(|(_, name)| name)
                    .collect::<Vec<_>>()
            })
        };
        let sides = || {
            lists().flat_map(|allow| {
                let plain = {
                    let mut config = allowing(&allow);
                    config.runtime.tools.permissions.bundles.clear();
                    config.runtime.tools.permissions.require_approval.clear();
                    config
                };
                [with_bundles_named_after_tools(plain.clone()), plain]
            })
        };
        for install in sides() {
            for own in sides() {
                let own_permissions = &own.runtime.tools.permissions;
                let context = format!(
                    "installation {:?}, definition {own_permissions:?}",
                    install.runtime.tools.permissions
                );
                let mut asking = install.clone();
                asking.runtime.tools.permissions.require_approval = ["settings", "shell"]
                    .map(|tool| swage_config::model::RequireApprovalEntry::Simple(tool.into()))
                    .to_vec();
                let definition = definition_with(
                    "",
                    None,
                    Some(serde_json::to_value(own_permissions).unwrap()),
                );
                let agent =
                    apply_agent_definition(asking.clone(), &definition, &install, &installed);
                let named = expanded_names(
                    own_permissions.allow.clone(),
                    &own_permissions.bundles,
                    &installed,
                );
                let worker = apply_dispatch_bound(own.clone(), &asking, &installed);
                for (route, config) in [("definition", &agent), ("dispatch", &worker)] {
                    let permissions = super::super::workspace::build_permission_config(
                        config,
                        config,
                        &crate::question::SessionAnswers::default(),
                        &tools,
                        &installed,
                    );
                    let record = effective_tool_permissions_record(
                        &permissions,
                        &[],
                        &swage_tool::registry::OfferedTools::default(),
                        &ToolRuleSources::new(config, config),
                        &tools,
                    );
                    for tool in names {
                        let given = check_permission(&permissions, tool);
                        assert_eq!(
                            given.is_ok(),
                            grants_tool(&install.runtime.tools.permissions, tool)
                                && grants_tool(own_permissions, tool),
                            "{tool} by {route}: {context}"
                        );
                        if ["settings", "shell"].contains(&tool)
                            && let Ok(given) = &given
                        {
                            assert!(
                                matches!(given, PermissionCheckResult::RequiresApproval { .. }),
                                "{tool} by {route} runs unasked: {context}"
                            );
                        }
                        let recorded = record.allow.iter().any(|name| name == tool || name == "*");
                        assert_eq!(recorded, given.is_ok(), "{tool} by {route}: {context}");
                    }
                }
                for tool in named.iter().filter(|name| *name != "*") {
                    let told = agent
                        .tools_without_effect
                        .iter()
                        .any(|without| without.name == *tool);
                    assert_eq!(
                        told,
                        !grants_tool(&agent.runtime.tools.permissions, tool),
                        "{tool}: {context}"
                    );
                }
            }
        }
    }

    /// A tool is explained by every rule that has to change before the agent
    /// gets it, and by no other.
    #[test]
    fn a_name_without_effect_is_given_every_rule_that_has_to_change() {
        use ToolWithoutEffectReason::{Denied, NotAllowed, WithheldByFile};

        // An installation's allow and deny lists, those a file sets over
        // them, and the rules against `settings`.
        type List = &'static [&'static str];
        type Case = (
            List,
            List,
            Option<List>,
            Option<List>,
            &'static [ToolWithoutEffectReason],
        );
        let cases: [Case; 9] = [
            (&["shell"], &["settings"], None, None, &[NotAllowed, Denied]),
            (&["*"], &[], Some(&["shell"]), None, &[WithheldByFile]),
            (&["*"], &[], Some(&["*", "settings"]), None, &[]),
            (
                &["*"],
                &["settings"],
                Some(&["shell"]),
                None,
                &[WithheldByFile, Denied],
            ),
            (&["*"], &["settings"], Some(&["settings"]), None, &[Denied]),
            (
                &["shell"],
                &[],
                None,
                Some(&["settings"]),
                &[NotAllowed, WithheldByFile],
            ),
            (
                &["settings"],
                &[],
                None,
                Some(&["settings"]),
                &[WithheldByFile],
            ),
            (
                &["settings"],
                &["settings"],
                None,
                Some(&["sett*"]),
                &[WithheldByFile, Denied],
            ),
            (
                &["*"],
                &["settings"],
                Some(&["*"]),
                Some(&["settings"]),
                &[WithheldByFile, Denied],
            ),
        ];
        for (allow, deny, file_allow, file_deny, rules) in cases {
            let install = ruled(allow, deny);
            let scoped = scoped_over(&install, file_allow, file_deny);
            assert_eq!(
                named_without_effect(&["settings"], &install, Some(&scoped)),
                rules
                    .iter()
                    .map(|rule| ("settings".to_owned(), *rule))
                    .collect::<Vec<_>>(),
                "{allow:?} {deny:?} {file_allow:?} {file_deny:?}"
            );
        }
    }

    /// A wildcard that gives the agent no tool is named like any other name,
    /// with the fewest rules that have to change before it gives one.
    #[test]
    fn a_wildcard_that_gives_no_tool_is_named_without_effect() {
        use ToolWithoutEffectReason::{Denied, NotAllowed, WithheldByFile};

        type List = &'static [&'static str];
        let cases: [(List, List, &[ToolWithoutEffectReason]); 11] = [
            (&["*"], &["file_*"], &[]),
            (&["*"], &["*"], &[Denied]),
            (&["*"], &["[a-z]*"], &[Denied]),
            (&["*"], &["file_*", "sh*", "sett*"], &[Denied]),
            (&["shell"], &[], &[]),
            // The one tool granted here is not among those there are.
            (&["channel"], &[], &[NotAllowed]),
            // Lifting this denial would leave the wildcard as it is.
            (&["channel"], &["shell"], &[NotAllowed]),
            (&["channel"], &["file_*"], &[NotAllowed]),
            (&["shell"], &["shell"], &[NotAllowed]),
            (&["channel"], &["*"], &[NotAllowed, Denied]),
            (&["shell"], &["*"], &[Denied]),
        ];
        let named = |rules: &[ToolWithoutEffectReason]| {
            rules
                .iter()
                .map(|rule| ("*".to_owned(), *rule))
                .collect::<Vec<_>>()
        };
        for (allow, deny, rules) in cases {
            assert_eq!(
                named_without_effect(&["*"], &ruled(allow, deny), None),
                named(rules),
                "{allow:?} {deny:?}"
            );
        }

        let install = ruled(&["*"], &["shell"]);
        for (allow, deny, rules) in [
            (None, Some(&["*"][..]), &[WithheldByFile][..]),
            (Some(&["channel"][..]), None, &[WithheldByFile]),
            (Some(&["shell"]), None, &[WithheldByFile]),
            (Some(&["file_read"]), None, &[]),
        ] {
            let scoped = scoped_over(&install, allow, deny);
            assert_eq!(
                named_without_effect(&["*"], &install, Some(&scoped)),
                named(rules),
                "{allow:?} {deny:?}"
            );
        }
    }

    /// Denials that withhold every tool leave nothing recorded as allowed or
    /// as needing approval, whichever way they are written.
    #[test]
    fn a_wildcard_is_recorded_as_allowed_only_where_it_allows_a_tool() {
        for (deny, allowed) in [
            (&["*"][..], &[][..]),
            (&["**"], &[]),
            (&["[a-z]*"], &[]),
            (&["file_*", "sh*", "topic", "settings"], &[]),
            (&["file_*", "sh*", "topic"], &["*"]),
            (&["shell"], &["*"]),
        ] {
            let mut config = allowing(&["*", "settings"]);
            config.runtime.tools.permissions.deny =
                deny.iter().map(|entry| (*entry).to_owned()).collect();
            config.runtime.tools.permissions.require_approval =
                vec![swage_config::model::RequireApprovalEntry::Simple(
                    "shell".into(),
                )];
            let tools = ["file_read", "shell", "topic", "settings"].map(|name| {
                std::sync::Arc::new(crate::test_support::NamedTool::new(name))
                    as std::sync::Arc<dyn swage_tool::tool::Tool>
            });
            let record = record(&config, None, &tools);
            assert_eq!(record["allow"], serde_json::json!(allowed), "{deny:?}");
            assert_eq!(record["require_approval"], serde_json::json!([]));
        }
        let mut config = allowing(&["*"]);
        config.runtime.tools.permissions.deny = vec!["*".into()];
        assert_eq!(
            record(&config, None, &[])["allow"],
            serde_json::json!([]),
            "with no tool registered either"
        );
    }

    #[test]
    fn what_a_definition_itself_withholds_is_not_named_without_effect() {
        let applied = under_definition(
            allowing(&["topic"]),
            &definition_with(
                "",
                None,
                Some(serde_json::json!({
                    "allow": ["keeping"],
                    "deny": ["settings"],
                    "bundles": {"keeping": ["settings", "channel", "topic"]}
                })),
            ),
        );
        assert_eq!(
            applied.tools_without_effect,
            [ToolWithoutEffect {
                name: "channel".into(),
                reason: ToolWithoutEffectReason::NotAllowed,
            }]
        );
    }

    /// A tool only one side names leaves the allow list. Nobody denied it,
    /// so the deny list, which the turn's record repeats, does not gain it.
    #[test]
    fn a_tool_only_one_side_names_is_neither_allowed_nor_denied() {
        for (install, definition, allowed) in [
            (
                vec!["*"],
                vec!["settings", "topic"],
                vec!["settings", "topic"],
            ),
            (vec!["topic"], vec!["settings", "topic"], vec!["topic"]),
            (vec!["settings", "topic"], vec!["topic"], vec!["topic"]),
            (vec!["*", "settings"], vec!["*"], vec!["*"]),
        ] {
            let applied = under_definition(
                allowing(&install),
                &definition_with(
                    "",
                    None,
                    Some(serde_json::json!({"allow": definition, "deny": [], "bundles": {}})),
                ),
            );
            let record = record(&applied, None, &[]);
            assert_eq!(
                record["allow"],
                serde_json::json!(allowed),
                "{install:?} {definition:?}"
            );
            assert_eq!(record["deny"], serde_json::json!([]));
        }
    }

    /// Taking one tool out of a bundle leaves the rest of the bundle, the
    /// approvals set on it, and nothing a member's name could reach as the
    /// label of another bundle.
    #[test]
    fn a_bundle_loses_only_the_member_the_other_side_does_not_name() {
        let mut worker = allowing(&["keeping"]);
        worker.runtime.tools.permissions.bundles = std::collections::BTreeMap::from([
            (
                "keeping".to_string(),
                vec!["settings".to_string(), "topic".to_string()],
            ),
            ("topic".to_string(), vec!["shell".to_string()]),
        ]);
        worker.runtime.tools.permissions.require_approval =
            vec![swage_config::model::RequireApprovalEntry::Simple(
                "keeping".into(),
            )];

        let confined = apply_dispatch_bound(worker, &allowing(&["topic"]), &tool_names(&[]));
        let permissions = super::super::build_permission_config(
            &confined,
            &swage_config::ResolvedConfig::default(),
            &crate::question::SessionAnswers::default(),
            &swage_tool::registry::ToolRegistry::new(),
            &tool_names(&[]),
        );
        assert_eq!(permissions.allow, ["topic"]);
        assert!(
            swage_tool::permission::check_permission(&permissions, "settings").is_err()
                && swage_tool::permission::check_permission(&permissions, "shell").is_err()
        );
        assert!(
            confined
                .runtime
                .tools
                .permissions
                .require_approval
                .iter()
                .any(|entry| entry.tool_name() == "topic")
        );
    }

    #[test]
    fn narrowing_permissions_requires_both_sides_to_grant_security_settings() {
        let name = "security_settings";
        for (worker, bound, expected) in [
            ("*", "*", true),
            ("*", name, true),
            (name, "topic", false),
            ("topic", "*", false),
            ("configuration", name, true),
            (name, "configuration", true),
        ] {
            let side = |grant: &str| {
                let mut config = swage_config::ResolvedConfig::default();
                config.runtime.tools.permissions.allow = vec![grant.into()];
                config
            };
            let config = apply_dispatch_bound(side(worker), &side(bound), &tool_names(&[]));
            let scoped = config.runtime.tools.permissions;
            let permissions = swage_tool::permission::PermissionConfig {
                allow: scoped.allow,
                deny: scoped.deny,
                bundles: scoped.bundles.into_iter().collect(),
                ..Default::default()
            };
            assert_eq!(
                swage_tool::permission::check_permission(&permissions, name).is_ok(),
                expected,
                "worker {worker}, bound {bound}"
            );
        }
    }

    #[test]
    fn dispatch_bound_intersects_allows_and_unions_denies() {
        let mut worker = swage_config::ResolvedConfig::default();
        worker.runtime.tools.permissions.allow =
            vec!["shell".into(), "knowledge_search".into(), "schedule".into()];
        worker.runtime.tools.permissions.deny = vec!["browser_navigate".into()];

        let mut bound = swage_config::ResolvedConfig::default();
        bound.runtime.tools.permissions.allow = vec!["knowledge_search".into(), "web_fetch".into()];
        bound.runtime.tools.permissions.deny = vec!["python_execute".into()];

        let confined = apply_dispatch_bound(worker, &bound, &tool_names(&[]));

        assert_eq!(
            confined.runtime.tools.permissions.allow,
            vec!["knowledge_search".to_string()],
            "the worker keeps only what its dispatcher also holds"
        );
        assert!(
            confined
                .runtime
                .tools
                .permissions
                .deny
                .iter()
                .any(|tool| tool == "python_execute"),
            "the dispatcher's denies stand on the worker"
        );
        assert!(
            confined
                .runtime
                .tools
                .permissions
                .deny
                .iter()
                .any(|tool| tool == "browser_navigate"),
            "the worker's own denies survive"
        );
    }

    #[test]
    fn the_turn_names_unmatched_denials_without_mistaking_bundles_or_patterns_for_missing_tools() {
        let mut config = allowing(&["*"]);
        config.runtime.tools.permissions.deny =
            vec!["missing".into(), "sh*".into(), "readers".into()];
        config
            .runtime
            .tools
            .permissions
            .bundles
            .insert("readers".into(), vec!["file_read".into()]);
        let tools: Vec<std::sync::Arc<dyn swage_tool::tool::Tool>> = vec![
            std::sync::Arc::new(crate::test_support::NamedTool::new("shell")),
            std::sync::Arc::new(crate::test_support::NamedTool::new("file_read")),
        ];
        let bound = serde_json::from_value(serde_json::json!({"allow":["*"],"deny":["writers","lost"],"bundles":{"writers":["shell"]}})).unwrap();
        let config =
            apply_tool_permission_bound(config, &bound, &tool_names(&["file_read", "shell"]));
        assert_eq!(
            record(&config, None, &tools)["unmatched_denials"],
            serde_json::json!(["lost", "missing"])
        );
    }

    /// The record of a turn whose dispatcher runs under `config`'s grants
    /// and `policy`, with `tools` registered.
    fn record(
        config: &swage_config::ResolvedConfig,
        policy: Option<swage_tool::session_policy::TurnCallPolicy>,
        tools: &[std::sync::Arc<dyn swage_tool::tool::Tool>],
    ) -> serde_json::Value {
        let mut registry = swage_tool::registry::ToolRegistry::new();
        for tool in tools {
            registry
                .register_builtin(std::sync::Arc::clone(tool))
                .unwrap();
        }
        let rules = &config.runtime.tools.permissions;
        let grants = crate::turn::turn_permissions(
            config,
            rules,
            &registry.list().into_iter().map(str::to_owned).collect(),
        );
        serde_json::to_value(effective_tool_permissions_record(
            &grants,
            &swage_tool::dispatch::enforced_approvals(&grants, policy.as_ref(), tools),
            &swage_tool::registry::OfferedTools {
                names: tools.iter().map(|tool| tool.name().to_owned()).collect(),
                ..Default::default()
            },
            &ToolRuleSources::new(config, config),
            &registry,
        ))
        .unwrap()
    }

    /// A topic's own deny list replaces the install's in its resolved
    /// configuration, but the dispatcher still refuses what the install
    /// denies, so the record names both, and the allowed bundles it lists
    /// are the tools they hold.
    #[test]
    fn effective_permission_record_names_the_install_denials_a_topic_list_replaced() {
        let mut install = swage_config::ResolvedConfig::default();
        install.runtime.tools.permissions.deny =
            vec!["shell".into(), "review".into(), "held".into()];
        install
            .runtime
            .tools
            .permissions
            .bundles
            .insert("held".into(), vec!["file_edit".into()]);
        let mut topic = swage_config::ResolvedConfig::default();
        topic.runtime.tools.permissions.deny = vec!["web_search".into()];
        topic.runtime.tools.permissions.allow = vec!["files".into(), "url_fetch".into()];
        topic.runtime.tools.permissions.bundles = [(
            "files".into(),
            vec!["file_write".into(), "file_read".into()],
        )]
        .into();

        let tools = registry(&["shell", "web_search", "file_edit"]);
        let permissions = super::super::build_permission_config(
            &topic,
            &install,
            &crate::question::SessionAnswers::default(),
            &tools,
            &tool_names(&["shell", "web_search", "file_edit"]),
        );
        let record = effective_tool_permissions_record(
            &permissions,
            &[],
            &swage_tool::registry::OfferedTools::default(),
            &ToolRuleSources::new(&topic, &install),
            &tools,
        );

        assert_eq!(
            record.deny,
            vec!["web_search", "shell", "review", "held", "file_edit"]
        );
        assert_eq!(record.unmatched_denials, ["review"]);
        assert_eq!(
            record.allow,
            vec![
                "file_read",
                "file_write",
                "shell_list_only",
                "shell_read_only",
                "url_fetch"
            ]
        );
    }

    /// The record's approvals are the ones the turn's call policy enforces:
    /// none where the preset asks nothing or questions are skipped, and
    /// every acting tool where an attended workspace turn runs without the
    /// sandbox.
    #[test]
    fn effective_permission_record_lists_the_approvals_the_session_policy_enforces() {
        use swage_protocol::client::permission::PermissionPreset;
        use swage_tool::session_policy::{SessionPolicy, TurnAttendance, TurnCallPolicy};

        let mut config = swage_config::ResolvedConfig::default();
        config.runtime.tools.permissions.allow = vec!["shell".into(), "file_write".into()];
        config.runtime.tools.permissions.deny = vec![];
        config.runtime.tools.permissions.require_approval =
            vec![swage_config::model::RequireApprovalEntry::Simple(
                "shell".into(),
            )];
        let tools: Vec<std::sync::Arc<dyn swage_tool::tool::Tool>> = vec![
            std::sync::Arc::new(crate::test_support::NamedTool::new("shell")),
            std::sync::Arc::new(crate::test_support::NamedTool::new("file_write")),
        ];
        let policy = |preset, skip_questions, sandboxed| TurnCallPolicy {
            session: SessionPolicy {
                preset,
                ask_before_changes: false,
                sandbox_enabled: sandboxed,
                skip_questions,
                allow_unanswered_unattended: skip_questions,
            },
            attendance: TurnAttendance::Attended,
            sandboxed,
        };
        let approvals = |policy| record(&config, Some(policy), &tools)["require_approval"].clone();

        assert_eq!(
            approvals(policy(PermissionPreset::Workspace, false, true)),
            serde_json::json!(["shell"])
        );
        assert_eq!(
            approvals(policy(PermissionPreset::Unrestricted, false, false)),
            serde_json::json!([]),
            "unrestricted asks nothing, whatever is configured"
        );
        assert_eq!(
            approvals(policy(PermissionPreset::Workspace, true, true)),
            serde_json::json!([]),
            "skipped questions suppress the configured approval"
        );
        assert_eq!(
            approvals(policy(PermissionPreset::Workspace, false, false)),
            serde_json::json!(["shell"]),
            "a relaxed sandbox adds no review"
        );
    }

    #[test]
    fn effective_permission_record_includes_a_dispatchers_bound_deny() {
        let mut worker = swage_config::ResolvedConfig::default();
        worker.runtime.tools.permissions.allow = vec!["shell".into(), "file_read".into()];
        worker.runtime.tools.permissions.deny = vec![];
        worker.runtime.tools.permissions.require_approval = vec![];

        let mut bound = swage_config::ResolvedConfig::default();
        bound.runtime.tools.permissions.allow = vec!["delegate".into(), "file_read".into()];
        bound.runtime.tools.permissions.deny = vec!["file_read".into()];
        bound.runtime.tools.permissions.require_approval = vec![];

        let confined = apply_dispatch_bound(worker, &bound, &tool_names(&[]));
        let report = record(&confined, None, &[]);
        assert_eq!(report["sent"], serde_json::json!([]));
        assert_eq!(report["allow"], serde_json::json!([]));
        assert_eq!(report["deny"], serde_json::json!(["file_read"]));
        assert_eq!(report["require_approval"], serde_json::json!([]));
    }

    #[test]
    fn effective_permission_record_expands_bundle_labels_to_concrete_tools() {
        let mut confined = swage_config::ResolvedConfig::default();
        confined.runtime.tools.permissions.allow = vec!["reading".into(), "changes".into()];
        confined.runtime.tools.permissions.deny = vec!["shell".into()];
        confined.runtime.tools.permissions.bundles = std::collections::BTreeMap::from([
            (
                "reading".to_string(),
                vec!["knowledge_search".to_string(), "file_read".to_string()],
            ),
            (
                "changes".to_string(),
                vec!["file_write".to_string(), "shell".to_string()],
            ),
        ]);
        confined.runtime.tools.permissions.require_approval =
            vec![swage_config::model::RequireApprovalEntry::WithOptions(
                swage_config::model::RequireApprovalOptions {
                    tool: "changes".into(),
                    timeout: Some(30),
                    timeout_policy: Some(swage_core::ApprovalTimeoutPolicy::Interrupt),
                },
            )];

        let report = record(&confined, None, &[]);
        assert_eq!(report["sent"], serde_json::json!([]));
        assert_eq!(
            report["allow"],
            serde_json::json!([
                "file_read",
                "file_write",
                "knowledge_search",
                "shell_list_only",
                "shell_read_only"
            ])
        );
        assert_eq!(report["deny"], serde_json::json!(["shell"]));
        assert_eq!(
            report["require_approval"],
            serde_json::json!([
                {"tool": "file_write", "timeout": 30, "timeout_policy": "interrupt"}
            ])
        );
    }

    #[test]
    fn a_shared_bundle_name_is_no_licence_when_definitions_differ() {
        // The dispatcher and the worker both allow a bundle called "safe",
        // but define it differently. Intersecting the raw name would hand
        // the worker its own wider definition under the dispatcher's
        // narrower one; the expanded intersection must not.
        let mut worker = swage_config::ResolvedConfig::default();
        worker.runtime.tools.permissions.allow = vec!["safe".into()];
        worker.runtime.tools.permissions.bundles =
            std::collections::BTreeMap::from([("safe".to_string(), vec!["shell".to_string()])]);

        let mut bound = swage_config::ResolvedConfig::default();
        bound.runtime.tools.permissions.allow = vec!["safe".into()];
        bound.runtime.tools.permissions.bundles =
            std::collections::BTreeMap::from([("safe".to_string(), vec!["file_read".to_string()])]);

        let confined = apply_dispatch_bound(worker, &bound, &tool_names(&[]));
        assert!(
            confined.runtime.tools.permissions.allow.is_empty(),
            "shell ∩ file_read is empty; the shared label must grant nothing: {:?}",
            confined.runtime.tools.permissions.allow
        );
    }

    #[test]
    fn the_dispatchers_approval_demands_stand_on_the_worker() {
        let mut worker = swage_config::ResolvedConfig::default();
        worker.runtime.tools.permissions.allow = vec!["shell".into(), "file_read".into()];
        worker.runtime.tools.permissions.require_approval = vec![];

        let mut bound = swage_config::ResolvedConfig::default();
        bound.runtime.tools.permissions.allow = vec!["shell".into(), "file_read".into()];
        bound.runtime.tools.permissions.require_approval =
            vec![swage_config::model::RequireApprovalEntry::Simple(
                "shell".into(),
            )];

        let confined = apply_dispatch_bound(worker, &bound, &tool_names(&[]));
        let demanded: Vec<&str> = confined
            .runtime
            .tools
            .permissions
            .require_approval
            .iter()
            .map(|entry| entry.tool_name())
            .collect();
        assert!(
            demanded.contains(&"shell"),
            "a tool the dispatcher gates behind approval must not run approval-free in its worker"
        );
        let permissions = swage_tool::permission::PermissionConfig {
            allow: confined.runtime.tools.permissions.allow.clone(),
            deny: confined.runtime.tools.permissions.deny.clone(),
            bundles: confined
                .runtime
                .tools
                .permissions
                .bundles
                .clone()
                .into_iter()
                .collect(),
            require_approval: confined
                .runtime
                .tools
                .permissions
                .require_approval
                .iter()
                .map(|entry| swage_tool::permission::RequireApprovalEntry {
                    tool_name: entry.tool_name().to_string(),
                    timeout_secs: None,
                    timeout_policy: None,
                })
                .collect(),
            ..Default::default()
        };
        assert!(matches!(
            swage_tool::permission::check_permission(&permissions, "shell"),
            Ok(swage_tool::permission::PermissionCheckResult::RequiresApproval { .. })
        ));

        // Already-demanded tools are not duplicated.
        let mut worker = swage_config::ResolvedConfig::default();
        worker.runtime.tools.permissions.require_approval =
            vec![swage_config::model::RequireApprovalEntry::Simple(
                "shell".into(),
            )];
        let confined = apply_dispatch_bound(worker, &bound, &tool_names(&[]));
        assert_eq!(
            confined
                .runtime
                .tools
                .permissions
                .require_approval
                .iter()
                .filter(|entry| entry.tool_name() == "shell")
                .count(),
            1
        );
    }

    fn reviewing(
        config: &swage_config::ResolvedConfig,
    ) -> swage_tool::session_policy::TurnCallPolicy {
        swage_tool::session_policy::TurnCallPolicy {
            session: super::super::session_policy(config),
            attendance: swage_tool::session_policy::TurnAttendance::Attended,
            sandboxed: true,
        }
    }

    /// The record distinguishes starting tools from reviews, including
    /// the worker's timer. A name carried from another scope is literal
    /// even when the worker uses it as a bundle label.
    #[test]
    fn the_record_keeps_reviews_outside_the_starting_tools() {
        let names = tool_names(&["mail", "file_read", "file_write", "shell"]);
        let mut worker = allowing(&["file_read"]);
        worker.runtime.tools.permissions.bundles = [
            ("mail".into(), vec!["file_read".into()]),
            ("changes".into(), vec!["file_write".into()]),
        ]
        .into();
        worker.runtime.tools.permissions.require_approval =
            vec![RequireApprovalEntry::WithOptions(RequireApprovalOptions {
                tool: "changes".into(),
                timeout: Some(17),
                timeout_policy: Some(swage_core::ApprovalTimeoutPolicy::Interrupt),
            })];
        let mut sender = allowing(&["*"]);
        sender.runtime.tools.permissions.bundles =
            [("changes".into(), vec!["mail".into(), "file_write".into()])].into();
        sender.runtime.tools.permissions.require_approval =
            vec![RequireApprovalEntry::Simple("changes".into())];
        let tools = ["mail", "file_write", "shell", "file_read"].map(|name| {
            std::sync::Arc::new(crate::test_support::NamedTool::new(name))
                as std::sync::Arc<dyn swage_tool::tool::Tool>
        });
        for (allow, starting) in [
            ("*", vec!["file_read", "shell_list_only", "shell_read_only"]),
            ("shell", vec![]),
        ] {
            sender.runtime.tools.permissions.allow = vec![allow.into()];
            let confined = apply_dispatch_bound(worker.clone(), &sender, &names);
            let shown = record(&confined, Some(reviewing(&confined)), &tools);
            assert_eq!(shown["allow"], serde_json::json!(starting));
            assert_eq!(
                shown["require_approval"],
                serde_json::json!([
                    {"tool":"file_write", "timeout":17,"timeout_policy":"interrupt"},
                    "mail"
                ])
            );
        }
    }

    /// A worker and what bounds it can each let it look at files by a tool
    /// the other does not name. It can look where both do, and no further.
    #[test]
    fn a_worker_keeps_the_looking_that_both_sides_give_it() {
        let names = tool_names(&["file_read", "file_write", "file_edit", "shell"]);
        for (one, other, denied, reads, lists) in [
            ("file_read", "file_write", None, true, true),
            ("file_edit", "file_read", None, true, true),
            ("file_write", "file_edit", Some("file_read"), false, true),
            ("file_list", "file_write", None, false, true),
            ("file_read", "shell", None, false, false),
        ] {
            for (worker, bound) in [(one, other), (other, one)] {
                let mut bound = allowing(&[bound]);
                bound.runtime.tools.permissions.deny =
                    denied.into_iter().map(str::to_owned).collect();
                let confined = apply_dispatch_bound(allowing(&[worker]), &bound, &names);
                let shown = record(&confined, Some(reviewing(&confined)), &[]);
                let starting = shown["allow"].as_array().cloned().unwrap_or_default();
                let has = |tool: &str| starting.iter().any(|name| name == tool);
                assert_eq!(
                    (has("shell_read_only"), has("shell_list_only")),
                    (reads, lists),
                    "{worker} within {bound:?}",
                    bound = bound.runtime.tools.permissions.allow,
                );
                assert!(!has("file_read") && !has("file_write") && !has("file_edit"));
            }
        }
    }

    /// Narrowing keeps shells both sides still permit even when a common file
    /// tool is removed by the combined denials, and never lets a shell survive
    /// a wildcard side that withholds it.
    #[test]
    fn narrowing_decides_looking_shells_after_combined_denials() {
        let names = tool_names(&[
            "file_read",
            "file_write",
            "file_edit",
            "shell",
            "shell_read_only",
            "shell_list_only",
        ]);
        // Both sides allow file_read, and each also brings shells through a
        // different surviving file tool; the bound denies file_read.
        let mut bound = allowing(&["file_read", "file_edit"]);
        bound.runtime.tools.permissions.deny = vec!["file_read".into()];
        let confined = apply_dispatch_bound(allowing(&["file_read", "file_write"]), &bound, &names);
        let built = super::super::workspace::build_permission_config(
            &confined,
            &confined,
            &crate::question::SessionAnswers::default(),
            &swage_tool::registry::ToolRegistry::new(),
            &names,
        );
        assert!(swage_tool::permission::check_permission(&built, "file_read").is_err());
        assert!(swage_tool::permission::check_permission(&built, "shell_read_only").is_err());
        assert!(swage_tool::permission::check_permission(&built, "shell_list_only").is_ok());

        // A worker naming file_search bounded by `*` denying file_read loses
        // shell_read_only because the bound withholds it.
        let mut wildcard_bound = allowing(&["*"]);
        wildcard_bound.runtime.tools.permissions.deny = vec!["file_read".into()];
        let confined = apply_dispatch_bound(allowing(&["file_search"]), &wildcard_bound, &names);
        let built = super::super::workspace::build_permission_config(
            &confined,
            &confined,
            &crate::question::SessionAnswers::default(),
            &swage_tool::registry::ToolRegistry::new(),
            &names,
        );
        assert!(swage_tool::permission::check_permission(&built, "shell_read_only").is_err());
    }

    #[test]
    fn later_denials_apply_to_the_tools_that_brought_each_shell() {
        use swage_tool::permission::{LISTING_SHELL, READ_ONLY_SHELL, check_permission};

        let names = tool_names(&[
            "file_read",
            "file_edit",
            "file_write",
            LISTING_SHELL,
            READ_ONLY_SHELL,
        ]);
        let dispatcher = |config: &swage_config::ResolvedConfig,
                          install: &swage_config::ResolvedConfig| {
            super::super::build_permission_config(
                config,
                install,
                &crate::question::SessionAnswers::default(),
                &swage_tool::registry::ToolRegistry::new(),
                &names,
            )
        };
        let shared =
            apply_dispatch_bound(allowing(&["file_edit"]), &allowing(&["file_write"]), &names);
        // The shared grants can be either side of a further intersection.
        for narrowed in [
            apply_dispatch_bound(shared.clone(), &allowing(&["file_write"]), &names),
            apply_dispatch_bound(allowing(&["file_edit"]), &shared, &names),
        ] {
            for (deny, reads, lists) in [
                (vec![], true, true),
                (vec!["file_read"], false, true),
                (vec!["file_list"], false, false),
                (vec!["file_edit"], false, false),
                (vec!["file_w*"], false, false),
            ] {
                let grants = dispatcher(&narrowed, &ruled(&["*"], &deny));
                assert_eq!(
                    check_permission(&grants, READ_ONLY_SHELL).is_ok(),
                    reads,
                    "{deny:?}"
                );
                assert_eq!(
                    check_permission(&grants, LISTING_SHELL).is_ok(),
                    lists,
                    "{deny:?}"
                );
            }
        }
    }

    #[test]
    fn a_denied_file_tool_cannot_supply_a_definitions_only_listing_grant() {
        let install = ruled(&["*"], &["file_read"]);
        let scoped = scoped_over(&install, Some(&["file_read"]), Some(&[]));
        let definition = definition_with(
            "",
            None,
            Some(serde_json::json!({
                "allow": ["file_list"], "deny": [], "bundles": {}
            })),
        );
        let names = tool_names(&["file_read", "shell_list_only"]);
        let config = apply_agent_definition(scoped, &definition, &install, &names);
        let grants = super::super::build_permission_config(
            &config,
            &install,
            &crate::question::SessionAnswers::default(),
            &registry(&["shell_list_only"]),
            &names,
        );
        assert!(swage_tool::permission::check_permission(&grants, "shell_list_only").is_err());
        assert_eq!(
            config.tools_without_effect,
            [ToolWithoutEffect {
                name: "shell_list_only".into(),
                reason: ToolWithoutEffectReason::Denied,
            }]
        );
    }

    #[test]
    fn a_scoped_search_exception_is_recorded_with_its_approval() {
        let install = ruled(&["*"], &["file_read"]);
        let scoped = scoped_over(&install, Some(&["file_write"]), Some(&[]));
        let definition = definition_with(
            "",
            None,
            Some(serde_json::json!({
                "allow": ["file_search"], "deny": [], "bundles": {}
            })),
        );
        let names = tool_names(&["shell_read_only", "file_read", "file_write"]);
        let mut config = apply_agent_definition(scoped, &definition, &install, &names);
        config.runtime.tools.permissions.require_approval =
            vec![RequireApprovalEntry::Simple("file_read".into())];
        let tools = [
            std::sync::Arc::new(crate::test_support::NamedTool::new("shell_read_only"))
                as std::sync::Arc<dyn swage_tool::tool::Tool>,
        ];
        let permissions = super::super::build_permission_config(
            &config,
            &install,
            &crate::question::SessionAnswers::default(),
            &registry(&["shell_read_only"]),
            &names,
        );
        let record = effective_tool_permissions_record(
            &permissions,
            &swage_tool::dispatch::enforced_approvals(
                &permissions,
                Some(&reviewing(&config)),
                &tools,
            ),
            &swage_tool::registry::OfferedTools::default(),
            &ToolRuleSources::new(&config, &install),
            &registry(&["shell_read_only"]),
        );
        assert!(record.without_effect.is_empty());
        assert_eq!(record.allow, ["shell_read_only"]);
        assert_eq!(
            record.require_approval,
            [RequireApprovalEntry::Simple("shell_read_only".into())]
        );
    }

    #[test]
    fn a_wildcard_keeps_a_named_search_exception_and_its_review_in_the_record() {
        let names = tool_names(&["shell_read_only", "file_read"]);
        let mut helper = ruled(&["*", "search"], &["file_read"]);
        helper.runtime.tools.permissions.bundles =
            [("search".into(), vec!["file_search".into()])].into();
        let mut sender = allowing(&["*"]);
        sender.runtime.tools.permissions.require_approval =
            vec![RequireApprovalEntry::Simple("file_read".into())];
        let tools = [
            std::sync::Arc::new(crate::test_support::NamedTool::new("shell_read_only"))
                as std::sync::Arc<dyn swage_tool::tool::Tool>,
        ];
        for (left, right) in [(&helper, &sender), (&sender, &helper)] {
            let narrowed = apply_dispatch_bound(left.clone(), right, &names);
            let shown = record(&narrowed, Some(reviewing(&narrowed)), &tools);
            assert_eq!(shown["allow"], serde_json::json!(["*", "shell_read_only"]));
            assert_eq!(shown["deny"], serde_json::json!(["file_read"]));
            assert_eq!(
                shown["require_approval"],
                serde_json::json!(["shell_read_only"])
            );
        }
    }

    #[test]
    fn a_named_shell_exception_and_named_only_operations_survive_together() {
        let names = tool_names(&["shell_read_only", "workflow_control"]);
        let tools = ["shell_read_only", "workflow_control"].map(|name| {
            std::sync::Arc::new(crate::test_support::NamedTool::new(name))
                as std::sync::Arc<dyn swage_tool::tool::Tool>
        });
        let helper = ruled(
            &["*", "file_search", "workflow", "workflow_question"],
            &["file_read"],
        );
        let sender = allowing(&["*", "workflow"]);
        for (left, right) in [(&helper, &sender), (&sender, &helper)] {
            let narrowed = apply_dispatch_bound(left.clone(), right, &names);
            let shown = record(&narrowed, None, &tools);
            // Only one side named workflow_question. Neither wildcard supplies it.
            let allowed = shown["allow"].as_array().unwrap();
            assert!(allowed.contains(&serde_json::json!("*")));
            assert!(allowed.contains(&serde_json::json!("workflow")));
            assert!(allowed.contains(&serde_json::json!("shell_read_only")));
            assert!(!allowed.contains(&serde_json::json!("workflow_question")));
        }
    }

    #[test]
    fn a_wildcard_dispatcher_leaves_the_workers_own_grants() {
        let mut worker = swage_config::ResolvedConfig::default();
        worker.runtime.tools.permissions.allow = vec!["shell".into()];

        // The default config allows "*": a dispatcher with everything
        // confines nothing, and a worker never gains from the intersection.
        let bound = swage_config::ResolvedConfig::default();
        let confined = apply_dispatch_bound(worker, &bound, &tool_names(&[]));
        assert_eq!(
            confined.runtime.tools.permissions.allow,
            vec!["shell".to_string()]
        );
    }

    #[test]
    fn a_wildcard_dispatcher_leaves_the_workers_own_approval_demands() {
        let mut worker = swage_config::ResolvedConfig::default();
        worker.runtime.tools.permissions.allow = vec!["shell".into()];
        let worker_approvals = worker.runtime.tools.permissions.require_approval.clone();

        let bound = swage_config::ResolvedConfig::default();
        let confined = apply_dispatch_bound(worker, &bound, &tool_names(&[]));

        assert_eq!(
            confined.runtime.tools.permissions.require_approval,
            worker_approvals
        );
    }

    #[test]
    fn a_wildcard_worker_narrows_to_the_dispatchers_grants() {
        let worker = swage_config::ResolvedConfig::default();
        assert!(
            worker
                .runtime
                .tools
                .permissions
                .allow
                .iter()
                .any(|t| t == "*")
        );

        let mut bound = swage_config::ResolvedConfig::default();
        bound.runtime.tools.permissions.allow = vec!["knowledge_search".into()];

        let confined = apply_dispatch_bound(worker, &bound, &tool_names(&[]));
        assert_eq!(
            confined.runtime.tools.permissions.allow,
            vec!["knowledge_search".to_string()],
            "an allow-all worker runs no wider than its dispatcher"
        );
    }

    #[test]
    fn definition_applies_skills_and_output_contract() {
        let mut definition = definition_with("", None, None);
        definition.skills = vec!["source-checking".into()];
        definition.output_schema = Some(serde_json::json!({"type": "object"}));
        definition.output_max_retries = Some(2);

        let applied = under_definition(swage_config::ResolvedConfig::default(), &definition);

        assert_eq!(applied.declared_skills, ["source-checking"]);
        assert_eq!(applied.output.schema.unwrap()["type"], "object");
        assert_eq!(applied.output.max_retries, 2);
    }
}

#[cfg(test)]
mod session_config_tests;
#[cfg(test)]
mod tool_root_tests;
