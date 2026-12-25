use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use uuid::Uuid;

use swage_core::{GatewayError, StorageError};
use swage_storage::{
    model::{NewWorkspaceAttachment, WorkspaceAttachment},
    store::{
        Storage, TopicStore, WorkspaceAttachmentChange, WorkspaceAttachmentChangeError,
        WorkspaceAttachmentEdit,
    },
};

use swage_protocol::client::question::{LocationAccess, QuestionSubject};
use swage_tool::session_policy::Reach;

use crate::config_change::{ConfigChange, RouteCaller, config_change_event};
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
    caller: RouteCaller,
}

impl WorkspaceAttachmentService {
    /// Creates the mutation surface for a person at the operator API.
    /// Configuration mutations made through it are recorded with their
    /// complete attachment snapshots.
    pub fn from_state(state: AppState) -> Self {
        Self::for_caller(state, RouteCaller::default())
    }

    /// Creates the mutation surface for `caller`, whose attribution every
    /// change made through it is recorded under.
    pub fn for_caller(state: AppState, caller: RouteCaller) -> Self {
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
            workspaces: refreshed
                .into_iter()
                .map(current_workspace_response)
                .collect(),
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
        let canonical_path = self.folder_named(&req.path)?;
        self.require_accepted(topic_id, None, &canonical_path)
            .await?;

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
        let path = self.folder_named(&req.path)?;
        self.require_accepted(topic_id, Some(workspace_id), &path)
            .await?;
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
        let (source, session_id) = self.caller.config_change().audit_fields();
        let storage = Arc::clone(&self.storage);
        let grants = self.state.sandbox_grants.clone();
        let state = self.state.clone();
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
                crate::plugin::process::limits_changed(
                    &state,
                    crate::plugin::process::LimitsChangedFor::Topic(workspace.topic_id),
                )
                .await;
                // A topic's folders are part of what its settings show.
                super::topic::announce_topics_changed(&state);
                Ok(workspace)
            })
            .await
            .map_err(|error| {
                GatewayError::RuntimeError(format!("a workspace change did not finish: {error}"))
            })?
    }

    /// Refuse an agent the place one of the topic's folders now leads to,
    /// where nobody can be asked about it. The person accepts such a place
    /// from an agent by approving its call, which a turn nobody attends does
    /// without, so the place is held as any other reach nobody has answered
    /// for is ([`swage_tool::session_policy::SessionPolicy::unanswered`]).
    /// `relinked` is the folder a relink is for: one that leads elsewhere
    /// waits for the person wherever it is to be pointed.
    async fn require_accepted(
        &self,
        topic_id: Uuid,
        relinked: Option<Uuid>,
        path: &str,
    ) -> Result<(), GatewayError> {
        let Some(policy) = self.caller.agent().and_then(|agent| agent.policy) else {
            return Ok(());
        };
        let subject = QuestionSubject::Location {
            path: path.to_owned(),
            access: LocationAccess::Read,
        };
        let verdict = policy.session.unanswered((), subject, policy.attendance);
        if !matches!(verdict, Reach::Refuse(_)) {
            return Ok(());
        }
        let attachments = self
            .storage
            .list_workspace_attachments_by_topic(topic_id)
            .await?;
        for attachment in attachments {
            if let Ok(WorkspacePlace::LeadsTo(place)) = workspace_place(&attachment)
                && (relinked == Some(attachment.id) || place == Path::new(path))
            {
                return Err(GatewayError::ValidationError(format!(
                    "The path of the folder '{}' now leads to '{}'. The person has not accepted that place, and nobody attends this turn to be asked. They can accept it under Folders in the topic's settings, or approve this call in a conversation they attend.",
                    attachment.label,
                    place.display()
                )));
            }
        }
        Ok(())
    }

    /// The folder a request to attach or relink names. A person's may name it
    /// by a link, and is shown where that led. An agent's is asked about by
    /// the path it gives, so that path is the folder's own: what the person
    /// allows is then what is attached, whatever becomes of a link meanwhile.
    fn folder_named(&self, requested: &str) -> Result<String, GatewayError> {
        if self.caller.agent().is_some()
            && let Some(refusal) = refusal_of_a_link(requested)
        {
            return Err(GatewayError::ValidationError(refusal));
        }
        canonical_workspace_path(requested)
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
        let is_missing = !matches!(workspace_place(&workspace), Ok(WorkspacePlace::Here));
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

/// Why a request that names a folder by a path leading to another place is
/// refused, naming that place; `None` where `requested` is the folder's own
/// path, or leads to none, which attaching it answers for.
pub(crate) fn refusal_of_a_link(requested: &str) -> Option<String> {
    let requested = Path::new(requested.trim());
    let leads_to = requested.canonicalize().ok()?;
    (leads_to != requested).then(|| {
        format!(
            "'{}' leads to '{}'. Give that path, so that the person is asked about the folder agents would be given.",
            requested.display(),
            leads_to.display()
        )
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
        leads_to: None,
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

/// What is at the path an attachment was granted at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WorkspacePlace {
    /// A folder, where the person attached one. One put back after it was
    /// moved away counts.
    Here,
    /// No folder.
    Gone,
    /// A folder somewhere else, which the path or a folder above it now leads
    /// to by a link. The person gave access to the place, not to wherever its
    /// path is made to point.
    LeadsTo(PathBuf),
}

/// Look at the path an attachment was granted at. The path is recorded with
/// every link in it resolved, so one that resolves to anything else now has
/// had a link put into it since. An error is a path that could not be looked
/// at, which grants nothing either.
pub(crate) fn workspace_place(workspace: &WorkspaceAttachment) -> std::io::Result<WorkspacePlace> {
    let path = workspace_path(workspace);
    match path.canonicalize() {
        Ok(found) if !found.is_dir() => Ok(WorkspacePlace::Gone),
        Ok(found) if found == path => Ok(WorkspacePlace::Here),
        Ok(found) => Ok(WorkspacePlace::LeadsTo(found)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(WorkspacePlace::Gone),
        Err(error) => Err(error),
    }
}

/// Observe where an attachment's folder is without updating the stored
/// missing flag.
pub(super) fn current_workspace_response(
    workspace: WorkspaceAttachment,
) -> WorkspaceAttachmentResponse {
    let place = workspace_place(&workspace);
    let mut response = workspace_to_response(workspace);
    response.is_missing = !matches!(place, Ok(WorkspacePlace::Here));
    match place {
        Ok(WorkspacePlace::LeadsTo(place)) => {
            response.leads_to = Some(place.to_string_lossy().into_owned());
        }
        Ok(WorkspacePlace::Here | WorkspacePlace::Gone) => {}
        Err(error) => response.path_error = Some(error.to_string()),
    }
    response
}
