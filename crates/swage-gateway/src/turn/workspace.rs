use super::{
    AgentConfig, Arc, GatewayToolAdvertisementFilter, Path, PathBuf, PermissionConfig, Tool,
    ToolRequireApprovalEntry, Uuid,
};
use crate::turn::managed_scratch_workspace;
use swage_protocol::client::question::{LocationAccess, QuestionSubject};
pub(crate) use swage_tool::filesystem_authority::WorkspacePathAccess as TrustedWorkspacePath;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct WorkspacePermissionSummary {
    pub(crate) has_read: bool,
    pub(crate) has_write: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct TrustedWorkspacePolicy {
    pub(crate) permissions: WorkspacePermissionSummary,
    pub(crate) active_workspace: Option<TrustedWorkspacePath>,
    pub(crate) attachments: Vec<TrustedWorkspacePath>,
    /// Every attachment declared read-only, trusted or not. A sandbox mount
    /// that writes over one holds it read-only, as the file tools refuse a
    /// write there; a read answer holds nothing read-only.
    pub(crate) read_only_limits: Vec<PathBuf>,
    pub(crate) remembered_locations: Vec<(PathBuf, LocationAccess)>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct ResolvedWorkerDirectory {
    pub(crate) path: PathBuf,
    pub(crate) can_write: bool,
    pub(crate) authority_path: PathBuf,
    pub(crate) authority_context_id: Uuid,
    pub(crate) workspace_grant: Option<Uuid>,
    pub(crate) special_authority: Option<WorkerDirectoryAuthority>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum WorkerDirectoryAuthority {
    ManagedScratch,
    Remembered {
        answer: Uuid,
        place: swage_protocol::client::question::QuestionPlace,
    },
    #[cfg(target_os = "linux")]
    Worktree {
        owner: Uuid,
        seq: u64,
    },
}

/// Inspect the topic's workspace attachments and derive which permission
/// grants are in force. Storage failures degrade to "no grants" so that a
/// transient lookup error never silently widens the policy.
#[cfg(test)]
pub(crate) async fn summarise_trusted_workspace_permissions(
    storage: &Arc<dyn swage_storage::store::Storage>,
    topic_id: Uuid,
) -> WorkspacePermissionSummary {
    load_trusted_workspace_policy(storage, None, topic_id, None)
        .await
        .permissions
}

/// A stored attachment and its declared path access, before the trust gate.
pub(crate) struct WorkspaceAttachmentAccess {
    pub(crate) id: Uuid,
    pub(crate) label: String,
    pub(crate) declared_path: PathBuf,
    pub(crate) is_default: bool,
    pub(crate) grant: TrustedWorkspacePath,
}

/// Read attachment access once for both runtime grants and target restrictions.
/// Untrusted attachments still declare restrictions; trust controls whether
/// their paths become runtime grants, not whether read-only access is binding.
pub(crate) async fn load_workspace_attachment_access(
    storage: &Arc<dyn swage_storage::store::Storage>,
    policy: Option<&crate::operator_policy::OperatorPolicy>,
    topic_id: Uuid,
) -> Result<Vec<WorkspaceAttachmentAccess>, swage_core::StorageError> {
    if let Some(policy) = policy {
        return Ok(policy.database.workspace_attachments(topic_id)?);
    }
    Ok(storage
        .list_workspace_attachments_by_topic(topic_id)
        .await?
        .into_iter()
        .filter(|attachment| !attachment.is_missing)
        .map(|attachment| {
            let grant = TrustedWorkspacePath {
                path: PathBuf::from(if attachment.canonical_path.is_empty() {
                    &attachment.path
                } else {
                    &attachment.canonical_path
                }),
                is_trusted: attachment.is_trusted,
                can_read: attachment
                    .permissions
                    .iter()
                    .any(|permission| permission == "read"),
                can_write: attachment
                    .permissions
                    .iter()
                    .any(|permission| permission == "write"),
            };
            WorkspaceAttachmentAccess {
                id: attachment.id,
                label: attachment.label,
                declared_path: attachment.path.into(),
                is_default: attachment.is_default,
                grant,
            }
        })
        .collect())
}

pub(crate) async fn load_trusted_workspace_policy(
    storage: &Arc<dyn swage_storage::store::Storage>,
    policy: Option<&crate::operator_policy::OperatorPolicy>,
    topic_id: Uuid,
    active_workspace_attachment_id: Option<Uuid>,
) -> TrustedWorkspacePolicy {
    let attachments = match load_workspace_attachment_access(storage, policy, topic_id).await {
        Ok(list) => list,
        Err(error) => {
            tracing::warn!(
                topic_id = %topic_id,
                %error,
                "failed to load workspace attachments; treating topic as having no granted permissions"
            );
            return TrustedWorkspacePolicy::default();
        }
    };

    TrustedWorkspacePolicy::from_attachments(attachments, active_workspace_attachment_id)
}

impl TrustedWorkspacePolicy {
    pub(super) fn from_attachments(
        attachments: Vec<WorkspaceAttachmentAccess>,
        active_workspace_attachment_id: Option<Uuid>,
    ) -> Self {
        let mut policy = Self::default();
        let default_workspace_attachment_id = active_workspace_attachment_id.or_else(|| {
            attachments
                .iter()
                .find(|access| access.is_default)
                .map(|access| access.id)
        });

        for WorkspaceAttachmentAccess { id, grant, .. } in attachments {
            policy.permissions.has_read |= grant.is_trusted && grant.can_read;
            policy.permissions.has_write |= grant.is_trusted && grant.can_write;
            if !grant.can_write {
                policy.read_only_limits.push(grant.path.clone());
            }
            // Selecting a working folder does not grant access to an untrusted
            // attachment. Every execution root follows the same trust gate.
            if !grant.is_trusted || !(grant.can_read || grant.can_write) {
                continue;
            }
            if Some(id) == default_workspace_attachment_id {
                policy.active_workspace = Some(grant);
            } else {
                policy.attachments.push(grant);
            }
        }
        policy
    }
}

/// Resolve a worker placement without widening the dispatching context's
/// filesystem authority. A placement may select any directory already covered
/// by the context's active workspace, trusted attachment grants, managed
/// scratch root, or approved location grants.
pub(crate) async fn resolve_authorised_worker_directory(
    state: &crate::state::AppState,
    topic_id: Uuid,
    context_id: Uuid,
    session_id: Option<Uuid>,
    active_workspace_attachment_id: Option<Uuid>,
    inherited_placement: Option<&ResolvedWorkerDirectory>,
    requested: &str,
) -> Result<ResolvedWorkerDirectory, String> {
    let candidate = tokio::fs::canonicalize(requested)
        .await
        .map_err(|error| format!("cannot resolve worker cwd {requested:?}: {error}"))?;
    if !candidate.is_dir() {
        return Err(format!(
            "worker cwd is not a directory: {}",
            candidate.display()
        ));
    }
    // A placement is the model's choice within a person's grant; it never
    // reaches the private paths the sandbox masks, which only the person's
    // own grant of exactly that path reopens.
    if let Ok(roots) = super::dispatcher::PolicyRoots::from_environment(&state.config_root)
        && let Some(private) = super::dispatcher::private_path_covering(&candidate, &roots)
    {
        return Err(format!(
            "worker cwd {} is within {}, a private path the sandbox masks; a worker cannot be placed there",
            candidate.display(),
            private.display()
        ));
    }

    let policy = load_trusted_workspace_policy(
        &state.storage,
        state.operator_policy.as_deref(),
        topic_id,
        active_workspace_attachment_id,
    )
    .await;
    let scope = state
        .topic_store
        .get(topic_id)
        .await
        .map_err(|error| format!("cannot resolve worker scope: {error}"))?
        .ok_or_else(|| format!("worker scope {topic_id} is missing"))?
        .location();
    let workspace_root = policy
        .active_workspace
        .as_ref()
        .map(|grant| grant.path.clone())
        .unwrap_or_else(|| managed_scratch_workspace(&state.config_root, &scope, context_id));
    // A placement is answered for only through the dispatching session's
    // own answers; one dispatched with no session takes none.
    let remembered_locations = match session_id {
        Some(session_id) => crate::question::SessionAnswers::load(state, Some(session_id), None)
            .await
            .locations(),
        None => Vec::new(),
    };
    let within = |root: &Path| {
        let canonical_root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        path_within_device_workspace(&candidate, &[canonical_root])
    };

    // A placed worker's exact directory is its complete filesystem authority.
    // Do not let a nested dispatch fall back to the wider topic policy.
    if let Some(placement) = inherited_placement {
        if within(&placement.path) {
            return Ok(ResolvedWorkerDirectory {
                path: candidate,
                can_write: placement.can_write,
                authority_path: placement.authority_path.clone(),
                authority_context_id: placement.authority_context_id,
                workspace_grant: placement.workspace_grant,
                special_authority: placement.special_authority.clone(),
            });
        }
        return Err(format!(
            "worker cwd {} is outside the dispatching context's placed workspace root",
            candidate.display()
        ));
    }

    if let Some(operator) = &state.operator_policy
        && let Some((grant, root, can_write)) = operator
            .database
            .workspace_grant_for(topic_id, &candidate)
            .map_err(|error| error.to_string())?
    {
        let can_write = can_write
            && !policy
                .read_only_limits
                .iter()
                .any(|limit| candidate.starts_with(limit));
        return Ok(ResolvedWorkerDirectory {
            path: candidate,
            can_write,
            authority_path: root,
            authority_context_id: context_id,
            workspace_grant: Some(grant),
            special_authority: None,
        });
    }

    if let Some(operator) = &state.operator_policy {
        if policy.active_workspace.is_none()
            && candidate.starts_with(&workspace_root)
            && workspace_root.canonicalize().ok().as_ref() == Some(&workspace_root)
        {
            return Ok(ResolvedWorkerDirectory {
                authority_path: workspace_root,
                path: candidate,
                can_write: true,
                authority_context_id: context_id,
                workspace_grant: None,
                special_authority: Some(WorkerDirectoryAuthority::ManagedScratch),
            });
        }
        if let Some(session) = session_id {
            let place = crate::question::question_place(state, session)
                .await
                .map_err(|error| error.to_string())?;
            if let Some((answer, root, can_write)) = operator
                .database
                .remembered_worker_grant(&place, &candidate)
                .map_err(|error| error.to_string())?
            {
                return Ok(ResolvedWorkerDirectory {
                    authority_path: root,
                    path: candidate,
                    can_write,
                    authority_context_id: context_id,
                    workspace_grant: None,
                    special_authority: Some(WorkerDirectoryAuthority::Remembered { answer, place }),
                });
            }
        }
        return Err("worker cwd is outside its protected workspace and location grants".into());
    }

    if let Some(grant) = policy
        .active_workspace
        .iter()
        .chain(policy.attachments.iter())
        .find(|grant| within(&grant.path))
    {
        return Ok(ResolvedWorkerDirectory {
            authority_path: candidate.clone(),
            path: candidate,
            can_write: grant.can_write,
            authority_context_id: context_id,
            workspace_grant: None,
            special_authority: None,
        });
    }
    if policy.active_workspace.is_none() && within(&workspace_root) {
        return Ok(ResolvedWorkerDirectory {
            authority_path: candidate.clone(),
            path: candidate,
            can_write: true,
            authority_context_id: context_id,
            workspace_grant: None,
            special_authority: None,
        });
    }

    let covering_locations = remembered_locations
        .iter()
        .filter(|(path, _)| within(path))
        .collect::<Vec<_>>();
    if !covering_locations.is_empty() {
        return Ok(ResolvedWorkerDirectory {
            authority_path: candidate.clone(),
            path: candidate,
            can_write: covering_locations
                .iter()
                .any(|(_, access)| *access == LocationAccess::Write),
            authority_context_id: context_id,
            workspace_grant: None,
            special_authority: None,
        });
    }

    Err(format!(
        "worker cwd {} is outside the dispatching context's permitted workspace roots and location grants",
        candidate.display()
    ))
}

/// Re-authorise the durable placement carried by a session. Callers that
/// dispatch more work use the returned exact directory as their complete
/// filesystem authority; a partial or revoked placement fails closed.
pub(crate) async fn reauthorise_session_worker_placement(
    state: &crate::state::AppState,
    session: &swage_storage::Session,
) -> Result<Option<ResolvedWorkerDirectory>, swage_core::GatewayError> {
    if let Some(policy) = &state.operator_policy {
        return policy
            .database
            .session_worker_directory(session)
            .map_err(|error| {
                swage_core::GatewayError::ConfigError(format!(
                    "cannot verify session directory: {error}"
                ))
            });
    }
    if !super::worker_placement_metadata_present(session.metadata.as_ref()) {
        return Ok(None);
    }
    let metadata = session.metadata.as_ref().ok_or_else(|| {
        swage_core::GatewayError::ConfigError("worker placement metadata is incomplete".to_string())
    })?;
    let placement_path = metadata
        .get(super::WORKER_PLACEMENT_CWD_METADATA_KEY)
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| {
            swage_core::GatewayError::ConfigError(
                "worker placement is missing its immutable cwd".to_string(),
            )
        })?;
    let placement_path = tokio::fs::canonicalize(placement_path)
        .await
        .map_err(|error| {
            swage_core::GatewayError::ConfigError(format!(
                "cannot resolve worker placement cwd: {error}"
            ))
        })?;
    if !placement_path.is_dir() {
        return Err(swage_core::GatewayError::ConfigError(format!(
            "worker placement cwd is not a directory: {}",
            placement_path.display()
        )));
    }
    let authority_path = metadata
        .get(super::WORKER_PLACEMENT_AUTHORITY_PATH_METADATA_KEY)
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| {
            swage_core::GatewayError::ConfigError(
                "worker placement is missing its authority path".to_string(),
            )
        })?;
    let authority_context_id = metadata
        .get(super::WORKER_PLACEMENT_AUTHORITY_CONTEXT_METADATA_KEY)
        .and_then(serde_json::Value::as_str)
        .and_then(|value| Uuid::parse_str(value).ok())
        .ok_or_else(|| {
            swage_core::GatewayError::ConfigError(
                "worker placement is missing its authority context".to_string(),
            )
        })?;
    let authorised = resolve_authorised_worker_directory(
        state,
        session.topic_id,
        authority_context_id,
        Some(session.id),
        session.active_workspace_attachment_id,
        None,
        authority_path,
    )
    .await
    .map_err(|error| {
        swage_core::GatewayError::ConfigError(format!(
            "worker placement is no longer authorised: {error}"
        ))
    })?;
    Ok(Some(ResolvedWorkerDirectory {
        path: placement_path,
        can_write: authorised.can_write,
        authority_path: authorised.path,
        authority_context_id,
        workspace_grant: None,
        special_authority: None,
    }))
}

/// Project the protected binding into this turn. An explicitly unplaced
/// session discards every placement field supplied by ordinary storage.
pub(crate) async fn reauthorise_worker_placement_for_turn(
    state: &crate::state::AppState,
    session: &mut swage_storage::Session,
) -> Result<(), swage_core::GatewayError> {
    let placement = reauthorise_session_worker_placement(state, session).await?;
    if let Some(policy) = &state.operator_policy {
        session.active_workspace_attachment_id = policy
            .database
            .active_workspace(session)
            .map_err(|error| swage_core::GatewayError::ConfigError(error.to_string()))?;
    }
    if placement.is_none() && state.operator_policy.is_none() {
        return Ok(());
    }
    let metadata = session
        .metadata
        .get_or_insert_with(|| serde_json::json!({}));
    let fields = metadata.as_object_mut().ok_or_else(|| {
        swage_core::GatewayError::ConfigError("expected session metadata to be an object".into())
    })?;
    use super::{
        WORKER_PLACEMENT_AUTHORITY_CONTEXT_METADATA_KEY as CONTEXT,
        WORKER_PLACEMENT_AUTHORITY_PATH_METADATA_KEY as ROOT,
        WORKER_PLACEMENT_CAN_WRITE_METADATA_KEY as WRITE, WORKER_PLACEMENT_CWD_METADATA_KEY as CWD,
    };
    if let Some(placement) = placement {
        fields.insert(CWD.into(), serde_json::json!(placement.path));
        fields.insert(ROOT.into(), serde_json::json!(placement.authority_path));
        fields.insert(
            CONTEXT.into(),
            serde_json::json!(placement.authority_context_id),
        );
        fields.insert(WRITE.into(), serde_json::json!(placement.can_write));
    } else {
        for key in [CWD, ROOT, CONTEXT, WRITE] {
            fields.remove(key);
        }
    }
    Ok(())
}

/// The session's preset and the settings that relax its questions, as a
/// turn under `config` applies them. Skipping permissions, in the turn's
/// configuration or the gateway's, skips questions and nothing else: the
/// grants still decide every call.
pub(crate) fn session_policy(
    config: &swage_config::ResolvedConfig,
    startup_config: &swage_config::ResolvedConfig,
) -> swage_tool::session_policy::SessionPolicy {
    let skip_questions =
        config.dangerously_skip_permissions || startup_config.dangerously_skip_permissions;
    swage_tool::session_policy::SessionPolicy {
        preset: config.permission_preset,
        sandbox_enabled: config.sandbox.enabled,
        skip_questions,
        allow_unanswered_unattended: skip_questions,
    }
}

/// The permission configuration a turn's dispatcher runs under. A tool the
/// person has already allowed for this session leaves the approval list, so
/// its calls run without a question.
pub(super) fn build_permission_config(
    config: &swage_config::ResolvedConfig,
    install_config: &swage_config::ResolvedConfig,
    answers: &crate::question::SessionAnswers,
) -> PermissionConfig {
    let policy = session_policy(config, install_config);

    let mut deny = config.runtime.tools.permissions.deny.clone();
    for entry in &install_config.runtime.tools.permissions.deny {
        if !deny.contains(entry) {
            deny.push(entry.clone());
        }
    }

    let mut permissions = PermissionConfig {
        allow: config.runtime.tools.permissions.allow.clone(),
        deny,
        bundles: config
            .runtime
            .tools
            .permissions
            .bundles
            .clone()
            .into_iter()
            .collect(),
        require_approval: Vec::new(),
    };
    if policy.reviews_calls() {
        permissions.require_approval = expand_require_approval_entries(config)
            .into_iter()
            .filter(|entry| {
                swage_tool::permission::check_permission(&permissions, &entry.tool_name).is_ok()
                    && !answers.cover(&QuestionSubject::ToolCall {
                        tool: entry.tool_name.clone(),
                    })
            })
            .collect();
    }
    permissions
}

pub(super) fn build_gateway_advertisement_filter(
    device: Option<&crate::device::RegisteredDevice>,
    agent_config: &AgentConfig,
) -> Option<Arc<GatewayToolAdvertisementFilter>> {
    let host = device?;
    if host.kind == crate::device::DeviceKind::Local {
        return None;
    }

    let capabilities = host.capabilities.clone();
    let has_shared_token = host.shared_token_secret_ref.is_some();
    let context_in_host_workspace =
        agent_config_within_device_workspaces(agent_config, &host.workspace_roots);

    Some(Arc::new(move |tool: &dyn Tool| {
        has_shared_token
            && context_in_host_workspace
            && capabilities
                .iter()
                .any(|capability| capability == tool.name())
    }))
}

pub(super) fn agent_config_within_device_workspaces(
    agent_config: &AgentConfig,
    workspace_roots: &[PathBuf],
) -> bool {
    let canonical_roots = workspace_roots
        .iter()
        .map(|root| root.canonicalize().unwrap_or_else(|_| root.to_path_buf()))
        .collect::<Vec<_>>();

    path_within_device_workspace(&agent_config.working_directory, &canonical_roots)
        && agent_config
            .allowed_paths
            .iter()
            .all(|path| path_within_device_workspace(path, &canonical_roots))
}

pub(super) fn path_within_device_workspace(path: &Path, workspace_roots: &[PathBuf]) -> bool {
    let candidate = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    workspace_roots
        .iter()
        .any(|root| candidate.starts_with(root))
}

pub(crate) fn expand_require_approval_entries(
    config: &swage_config::ResolvedConfig,
) -> Vec<ToolRequireApprovalEntry> {
    config
        .runtime
        .tools
        .permissions
        .require_approval
        .iter()
        .flat_map(|entry| {
            let approval_entry = match entry {
                // A tool's entry sets a timer for its calls only where it
                // names one; otherwise its calls run under the timer for a
                // tool's call (`hitl`), which the turn's gates apply.
                swage_config::model::RequireApprovalEntry::Simple(tool_name) => {
                    ToolRequireApprovalEntry {
                        tool_name: tool_name.clone(),
                        timeout_secs: None,
                        timeout_policy: None,
                    }
                }
                swage_config::model::RequireApprovalEntry::WithOptions(
                    swage_config::model::RequireApprovalOptions {
                        tool,
                        timeout,
                        timeout_policy,
                    },
                ) => ToolRequireApprovalEntry {
                    tool_name: tool.clone(),
                    timeout_secs: *timeout,
                    timeout_policy: timeout_policy.clone(),
                },
            };

            match config
                .runtime
                .tools
                .permissions
                .bundles
                .get(&approval_entry.tool_name)
            {
                Some(bundle_tools) => bundle_tools
                    .iter()
                    .map(|tool_name| ToolRequireApprovalEntry {
                        tool_name: tool_name.clone(),
                        timeout_secs: approval_entry.timeout_secs,
                        timeout_policy: approval_entry.timeout_policy.clone(),
                    })
                    .collect::<Vec<_>>(),
                None => vec![approval_entry],
            }
        })
        .collect()
}
