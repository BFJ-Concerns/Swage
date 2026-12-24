use std::{path::Path, sync::Arc};

use uuid::Uuid;

use swage_core::{GatewayError, StorageError};
use swage_storage::{
    model::{NewWorkspaceAttachment, WorkspaceAttachment},
    store::{
        Storage, TopicStore, WorkspaceAttachmentChange, WorkspaceAttachmentChangeError,
        WorkspaceAttachmentEdit,
    },
};

use crate::config_change::{ConfigChange, ConfigChangeCaller, config_change_event};
use crate::state::AppState;

pub use swage_protocol::client::topic::{
    CreateWorkspaceAttachmentRequest, RelinkWorkspaceAttachmentRequest,
    UpdateWorkspaceTrustRequest, WorkspaceAttachmentListResponse, WorkspaceAttachmentResponse,
};

#[derive(Clone)]
pub struct WorkspaceAttachmentService {
    pub(crate) storage: Arc<dyn Storage>,
    pub(crate) topic_store: Arc<dyn TopicStore>,
    state: AppState,
    caller: ConfigChangeCaller<'static>,
}

impl WorkspaceAttachmentService {
    /// Creates the mutation surface for a person at the operator API.
    /// Configuration mutations made through it are recorded with their
    /// complete attachment snapshots.
    pub fn from_state(state: AppState) -> Self {
        Self::for_caller(state, ConfigChangeCaller::OPERATOR_HTTP)
    }

    /// Creates the mutation surface for `caller`, whose attribution every
    /// change made through it is recorded under.
    pub fn for_caller(state: AppState, caller: ConfigChangeCaller<'static>) -> Self {
        Self {
            storage: Arc::clone(&state.storage),
            topic_store: Arc::clone(&state.topic_store),
            state,
            caller,
        }
    }

    pub async fn list_workspaces(
        &self,
        topic_id: Uuid,
    ) -> Result<WorkspaceAttachmentListResponse, GatewayError> {
        self.ensure_topic_exists(topic_id).await?;
        let workspaces = self
            .storage
            .list_workspace_attachments_by_topic(topic_id)
            .await?;
        let mut refreshed = Vec::with_capacity(workspaces.len());
        for workspace in workspaces {
            refreshed.push(self.refresh_workspace_missing_state(workspace).await?);
        }
        Ok(WorkspaceAttachmentListResponse {
            workspaces: refreshed.into_iter().map(workspace_to_response).collect(),
        })
    }

    /// Attach a folder and record the grant, including any default or active
    /// selection. A topic's first folder becomes its default whoever attaches
    /// it and whether or not they ask.
    pub async fn attach_workspace(
        &self,
        topic_id: Uuid,
        req: CreateWorkspaceAttachmentRequest,
    ) -> Result<WorkspaceAttachmentResponse, GatewayError> {
        let canonical_path = canonical_workspace_path(&req.path)?;

        let label = req
            .label
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| {
                Path::new(&canonical_path)
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("workspace")
                    .to_string()
            });
        let permissions = if req.permissions.is_empty() {
            vec!["read".into()]
        } else {
            req.permissions
        };

        self.change_workspace(WorkspaceAttachmentChange::Attach {
            workspace: NewWorkspaceAttachment {
                topic_id,
                label,
                path: canonical_path,
                permissions,
                // Attaching the folder grants trust. Revoking trust later withdraws it.
                is_trusted: true,
            },
            set_as_default: req.set_as_default,
            active_session_id: req.active_session_id,
        })
        .await
        .map(workspace_to_response)
    }

    pub async fn set_trust(
        &self,
        topic_id: Uuid,
        workspace_id: Uuid,
        req: UpdateWorkspaceTrustRequest,
    ) -> Result<WorkspaceAttachmentResponse, GatewayError> {
        self.edit_workspace(
            topic_id,
            workspace_id,
            WorkspaceAttachmentEdit::SetTrust(req.is_trusted),
        )
        .await
        .map(workspace_to_response)
    }

    pub async fn relink_workspace(
        &self,
        topic_id: Uuid,
        workspace_id: Uuid,
        req: RelinkWorkspaceAttachmentRequest,
    ) -> Result<WorkspaceAttachmentResponse, GatewayError> {
        let path = canonical_workspace_path(&req.path)?;
        self.edit_workspace(
            topic_id,
            workspace_id,
            WorkspaceAttachmentEdit::Relink(path),
        )
        .await
        .map(workspace_to_response)
    }

    pub async fn detach_workspace(
        &self,
        topic_id: Uuid,
        workspace_id: Uuid,
    ) -> Result<(), GatewayError> {
        self.edit_workspace(topic_id, workspace_id, WorkspaceAttachmentEdit::Detach)
            .await
            .map(|_| ())
    }

    async fn edit_workspace(
        &self,
        topic_id: Uuid,
        id: Uuid,
        edit: WorkspaceAttachmentEdit,
    ) -> Result<WorkspaceAttachment, GatewayError> {
        self.change_workspace(WorkspaceAttachmentChange::Edit { topic_id, id, edit })
            .await
    }

    /// Once admitted, the task finishes even if the caller stops waiting.
    /// Storage commits the mutation and its record in the same transaction.
    async fn change_workspace(
        &self,
        change: WorkspaceAttachmentChange,
    ) -> Result<WorkspaceAttachment, GatewayError> {
        let (action, summary_prefix) = match &change {
            WorkspaceAttachmentChange::Attach { .. } => ("attach_workspace", "attached workspace"),
            WorkspaceAttachmentChange::Edit { edit, .. } => match edit {
                WorkspaceAttachmentEdit::SetTrust(true) => {
                    ("set_workspace_trust", "enabled trust for workspace")
                }
                WorkspaceAttachmentEdit::SetTrust(false) => {
                    ("set_workspace_trust", "revoked trust for workspace")
                }
                WorkspaceAttachmentEdit::Relink(_) => ("relink_workspace", "relinked workspace"),
                WorkspaceAttachmentEdit::Detach => ("detach_workspace", "detached workspace"),
            },
        };
        // A folder attached as a conversation's own is found from there.
        let chosen_in = match &change {
            WorkspaceAttachmentChange::Attach {
                active_session_id, ..
            } => *active_session_id,
            WorkspaceAttachmentChange::Edit { .. } => None,
        };
        let (source, session_id) = self.caller.audit_fields();
        let storage = Arc::clone(&self.storage);
        let grants = self.state.sandbox_grants.clone();
        self.state
            .workspace_changes
            .spawn(async move {
                let workspace = storage
                    .change_workspace_attachment(
                        change,
                        Box::new(move |workspace, prior, new| {
                            let summary = if new.is_some() {
                                format!("{summary_prefix} '{}'", workspace.label)
                            } else {
                                summary_prefix.to_owned()
                            };
                            let mut event = config_change_event(ConfigChange {
                                entity_kind: "workspace_attachment",
                                entity_id: &workspace.id.to_string(),
                                action,
                                source,
                                session_id,
                                summary: &summary,
                                prior_state: prior.map(workspace_snapshot).transpose()?,
                                new_state: new.map(workspace_snapshot).transpose()?,
                            });
                            if let Some(session_id) = chosen_in {
                                swage_storage::name_acted_on(session_id, &mut event.metadata);
                            }
                            Ok(event)
                        }),
                    )
                    .await
                    .map_err(workspace_change_error)?;
                grants.changed();
                Ok(workspace)
            })
            .await
            .map_err(|error| {
                GatewayError::RuntimeError(format!("a workspace change did not finish: {error}"))
            })?
    }

    async fn ensure_topic_exists(&self, topic_id: Uuid) -> Result<(), GatewayError> {
        self.topic_store
            .get(topic_id)
            .await?
            .map(|_| ())
            .ok_or(GatewayError::TopicNotFound { id: topic_id })
    }

    async fn refresh_workspace_missing_state(
        &self,
        workspace: WorkspaceAttachment,
    ) -> Result<WorkspaceAttachment, GatewayError> {
        let is_missing = workspace_is_missing(&workspace);
        if workspace.is_missing == is_missing {
            return Ok(workspace);
        }
        Ok(self
            .storage
            .set_workspace_missing_state(workspace.id, is_missing)
            .await?)
    }
}

fn workspace_snapshot(workspace: &WorkspaceAttachment) -> Result<serde_json::Value, StorageError> {
    serde_json::to_value(workspace).map_err(|error| StorageError::Serialisation {
        message: error.to_string(),
    })
}

fn workspace_change_error(error: WorkspaceAttachmentChangeError) -> GatewayError {
    use WorkspaceAttachmentChangeError::{SessionNotFound, Storage, TopicNotFound};

    match error {
        TopicNotFound(id) => GatewayError::TopicNotFound { id },
        SessionNotFound(id) => GatewayError::ConversationNotFound { id },
        Storage(error) => error.into(),
        refusal => GatewayError::ValidationError(refusal.to_string()),
    }
}

fn canonical_workspace_path(requested: &str) -> Result<String, GatewayError> {
    let path = requested.trim();
    if path.is_empty() {
        return Err(GatewayError::ValidationError(
            "workspace path must not be empty".into(),
        ));
    }
    if !Path::new(path).exists() {
        return Err(GatewayError::ValidationError(format!(
            "workspace path '{path}' does not exist on disk"
        )));
    }
    if !Path::new(path).is_dir() {
        return Err(GatewayError::ValidationError(format!(
            "workspace path '{path}' must be a directory"
        )));
    }
    std::fs::canonicalize(path)
        .map(|path| path.to_string_lossy().into_owned())
        .map_err(|error| {
            GatewayError::ValidationError(format!(
                "workspace path '{path}' could not be resolved: {error}"
            ))
        })
}

fn workspace_to_response(workspace: WorkspaceAttachment) -> WorkspaceAttachmentResponse {
    WorkspaceAttachmentResponse {
        id: workspace.id,
        topic_id: workspace.topic_id,
        label: workspace.label,
        path: workspace.path,
        canonical_path: workspace.canonical_path,
        is_missing: workspace.is_missing,
        path_error: None,
        is_default: workspace.is_default,
        permissions: workspace.permissions,
        is_trusted: workspace.is_trusted,
        created_at: workspace.created_at,
    }
}

/// Where an attachment's folder is granted.
pub(crate) fn workspace_path(workspace: &WorkspaceAttachment) -> &Path {
    Path::new(if workspace.canonical_path.is_empty() {
        &workspace.path
    } else {
        &workspace.canonical_path
    })
}

fn workspace_is_missing(workspace: &WorkspaceAttachment) -> bool {
    !workspace_path(workspace).is_dir()
}

/// Observe attachment availability without updating the stored missing flag.
pub(super) fn current_workspace_response(
    workspace: WorkspaceAttachment,
) -> WorkspaceAttachmentResponse {
    let path = workspace_path(&workspace);
    let availability = path.try_exists().map(|_| path.is_dir());
    let mut response = workspace_to_response(workspace);
    match availability {
        Ok(is_folder) => response.is_missing = !is_folder,
        Err(error) => {
            response.is_missing = true;
            response.path_error = Some(error.to_string());
        }
    }
    response
}
