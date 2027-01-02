use super::{
    AgentConfig, Arc, GatewayToolAdvertisementFilter, Path, PathBuf, PermissionConfig, Tool, Uuid,
};
use crate::service::WorkspacePlace;
use crate::turn::managed_scratch_workspace;
use swage_protocol::client::permission::PermissionPreset;
use swage_protocol::client::question::{LocationAccess, QuestionSubject};
use swage_protocol::client::resource::{ResourceItem, WaitsForYes};
pub(crate) use swage_tool::filesystem_authority::WorkspacePathAccess as TrustedWorkspacePath;
use swage_tool::filesystem_authority::{FilesystemAuthority, LocationDecision};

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
    /// The trusted attachments whose folder is not at its path, one whose
    /// path now leads somewhere else among them. They grant nothing while
    /// they are missing.
    pub(crate) missing: Vec<MissingWorkspace>,
    /// The path of every attachment declared read-only, trusted or not, and
    /// wherever it leads now. A sandbox mount that writes over the place it
    /// leads to holds that read-only, as the file tools refuse a write there;
    /// a read answer holds nothing read-only.
    pub(crate) read_only_limits: Vec<PathBuf>,
    pub(crate) remembered_locations: Vec<(PathBuf, LocationAccess)>,
    /// Whether what the turn would change waits for the person's yes, so
    /// that nothing opens for writing but its own folders and those a yes
    /// opened.
    pub(crate) changes_wait: bool,
}

/// A trusted attachment whose folder is not at its path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MissingWorkspace {
    pub(crate) label: String,
    pub(crate) path: PathBuf,
    /// The folder the path leads to now, by a link put there since the person
    /// attached it.
    pub(crate) leads_to: Option<PathBuf>,
    /// Whether the session's tools would work in it were it there.
    pub(crate) is_working_folder: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedWorkerDirectory {
    pub(crate) path: PathBuf,
    pub(crate) can_write: bool,
    pub(crate) authority_path: PathBuf,
    pub(crate) authority_context_id: Uuid,
}

/// Inspect the topic's workspace attachments and derive which permission
/// grants are in force. Storage failures degrade to "no grants" so that a
/// transient lookup error never silently widens the policy.
#[cfg(test)]
pub(crate) async fn summarise_trusted_workspace_permissions(
    storage: &Arc<dyn swage_storage::store::Storage>,
    topic_id: Uuid,
) -> WorkspacePermissionSummary {
    load_trusted_workspace_policy(storage, topic_id, None)
        .await
        .permissions
}

/// A stored attachment and its declared path access, before the trust gate.
pub(crate) struct WorkspaceAttachmentAccess {
    pub(crate) attachment: swage_storage::WorkspaceAttachment,
    pub(crate) grant: TrustedWorkspacePath,
    /// What is at the folder's path, looked at as the access is read. A
    /// folder can go and come back with nobody opening the page that lists
    /// it, so the stored `is_missing` settles nothing here.
    pub(crate) place: WorkspacePlace,
}

impl WorkspaceAttachmentAccess {
    /// Whether the folder the person attached is at its path: nothing is
    /// granted there otherwise.
    pub(crate) fn is_present(&self) -> bool {
        self.place == WorkspacePlace::Here
    }
}

/// Read attachment access once for both runtime grants and target restrictions.
/// Untrusted attachments still declare restrictions; trust controls whether
/// their paths become runtime grants, not whether read-only access is binding.
pub(crate) async fn load_workspace_attachment_access(
    storage: &Arc<dyn swage_storage::store::Storage>,
    topic_id: Uuid,
) -> Result<Vec<WorkspaceAttachmentAccess>, swage_core::StorageError> {
    Ok(storage
        .list_workspace_attachments_by_topic(topic_id)
        .await?
        .into_iter()
        .map(|attachment| {
            let grant = TrustedWorkspacePath {
                path: crate::service::workspace_path(&attachment).to_path_buf(),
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
                place: crate::service::workspace_place(&attachment).unwrap_or_else(|error| {
                    tracing::warn!(path = %grant.path.display(), %error, "cannot look at an attached folder; it grants nothing");
                    WorkspacePlace::Gone
                }),
                attachment,
                grant,
            }
        })
        .collect())
}

pub(crate) async fn load_trusted_workspace_policy(
    storage: &Arc<dyn swage_storage::store::Storage>,
    topic_id: Uuid,
    active_workspace_attachment_id: Option<Uuid>,
) -> TrustedWorkspacePolicy {
    let attachments = match load_workspace_attachment_access(storage, topic_id).await {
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

/// The folders a session has at the time of one call, besides the places its
/// calls carry themselves.
#[derive(Debug, Clone, Default)]
pub(crate) struct SessionFolders {
    /// Each folder attached to the session's topic and trusted, or a placed
    /// worker's own directory.
    pub(crate) roots: Vec<PathBuf>,
    /// The turn works in a folder it was given, and that folder has been
    /// taken away since.
    pub(crate) working_folder_withdrawn: bool,
    /// A placed worker's directory, where it may only read.
    pub(crate) read_only_placement: Option<PathBuf>,
}

impl SessionFolders {
    /// What holds where the folders cannot be read: none of them is known
    /// to be the session's any longer.
    fn unknown(working_folder_was_given: bool) -> Self {
        Self {
            working_folder_withdrawn: working_folder_was_given,
            ..Self::default()
        }
    }
}

/// Read which folders `session_id` has now, so that one attached or trusted
/// while a turn runs is the turn's to work in at its next call, and one
/// taken away is closed to it. `working_folder` is the folder the turn works
/// in where that was given to it, by an attachment or a placement, and
/// `None` where it works in a scratch folder.
///
/// These are kept apart from the places a call carries, since a place the
/// person allowed in answer to a question can have the same path, and stays
/// open when the folder is taken away.
pub(crate) async fn session_folders(
    storage: &Arc<dyn swage_storage::store::Storage>,
    state: Option<&crate::state::AppState>,
    session_id: &str,
    working_folder: Option<&Path>,
) -> SessionFolders {
    let Ok(session_id) = session_id.parse::<Uuid>() else {
        return SessionFolders::default();
    };
    let session = match storage.get_session(session_id).await {
        Ok(Some(session)) => session,
        Ok(None) => return SessionFolders::default(),
        Err(error) => {
            tracing::warn!(%session_id, %error, "cannot read the session to learn which folders it has");
            return SessionFolders::unknown(working_folder.is_some());
        }
    };
    if super::worker_placement_metadata_present(session.metadata.as_ref()) {
        let Some(state) = state else {
            return SessionFolders::default();
        };
        return match reauthorise_session_worker_placement(state, &session).await {
            Ok(placement) => SessionFolders {
                read_only_placement: placement
                    .as_ref()
                    .filter(|placement| !placement.can_write)
                    .map(|placement| placement.path.clone()),
                roots: placement
                    .into_iter()
                    .map(|placement| placement.path)
                    .collect(),
                working_folder_withdrawn: false,
            },
            Err(error) => {
                tracing::info!(%session_id, %error, "the worker no longer has the folder it was placed in");
                SessionFolders::unknown(working_folder.is_some())
            }
        };
    }
    let attachments = match load_workspace_attachment_access(storage, session.topic_id).await {
        Ok(attachments) => attachments,
        Err(error) => {
            tracing::warn!(%session_id, %error, "cannot read which folders the session has");
            return SessionFolders::unknown(working_folder.is_some());
        }
    };
    // A folder that is missing stays given: nobody took it away, and a call
    // that reaches for it is told where it was.
    let roots: Vec<PathBuf> = attachments
        .into_iter()
        .filter(|access| {
            access.grant.is_trusted
                && (access.grant.can_read || access.grant.can_write)
                && !matches!(access.place, WorkspacePlace::LeadsTo(_))
        })
        .map(|access| access.grant.path)
        .collect();
    SessionFolders {
        working_folder_withdrawn: working_folder
            .is_some_and(|folder| !roots.iter().any(|root| folder.starts_with(root))),
        roots,
        read_only_placement: None,
    }
}

/// The folders the person has wait for their yes, for work that begins, less
/// those it has a yes to.
#[derive(Debug, Default)]
pub(crate) struct WaitingFolders {
    listed: Vec<PathBuf>,
    given: Vec<PathBuf>,
}

impl WaitingFolders {
    /// Those of work under `config` that the person has allowed `answers`.
    pub(crate) fn of<'a>(
        config: &swage_config::ResolvedConfig,
        answers: impl IntoIterator<Item = &'a QuestionSubject>,
    ) -> Self {
        // Nothing waits in a conversation without limits.
        if config.permission_preset == PermissionPreset::Unrestricted {
            return Self::default();
        }
        let listed = (config.waits_for_yes.iter()).filter_map(|listed| match listed {
            WaitsForYes::Resource(named) => match super::access::placed(named).item {
                ResourceItem::Folder { path, .. } => Some(path.into()),
                _ => None,
            },
            WaitsForYes::PrivatePlaces => None,
        });
        let given = answers.into_iter().filter_map(|subject| match subject {
            QuestionSubject::Location { path, .. } => Some(path.into()),
            _ => None,
        });
        Self {
            listed: listed.collect(),
            given: given.collect(),
        }
    }

    /// Those of work at `place`, by what the person has allowed there.
    pub(crate) async fn at(
        state: &crate::state::AppState,
        config: &swage_config::ResolvedConfig,
        place: &swage_protocol::client::question::QuestionPlace,
    ) -> Self {
        let waiting = Self::of(config, []);
        if waiting.listed.is_empty() {
            return waiting;
        }
        let answers = crate::question::SessionAnswers::load_at(state, place).await;
        Self::of(config, &answers.subjects())
    }

    pub(crate) fn holds(&self, folder: &Path) -> bool {
        if self.listed.is_empty() {
            return false;
        }
        let folder = super::dispatcher::sandbox_path(folder);
        self.listed.iter().any(|listed| {
            folder.starts_with(listed)
                && !(self.given.iter())
                    .any(|given| folder.starts_with(given) && given.starts_with(listed))
        })
    }
}

impl TrustedWorkspacePolicy {
    /// This policy less the folders that the run which handed on the work, held
    /// by `handed_on`, could not read: the work is neither done in one nor
    /// begun with what is in it.
    pub(crate) fn within(mut self, handed_on: Option<&super::HandedOn>) -> Self {
        if let Some(handed_on) = handed_on {
            self.active_workspace
                .take_if(|grant| !handed_on.reads(&grant.path));
            self.attachments
                .retain(|grant| handed_on.reads(&grant.path));
            self.missing
                .retain(|missing| handed_on.reads(&missing.path));
        }
        self
    }

    /// This policy less the folders in `waiting`. The conversation starts
    /// without them, in Swage's own folder where one was its working folder,
    /// and its agent asks for each by name.
    pub(crate) fn less_what_waits(mut self, waiting: &WaitingFolders) -> Self {
        self.active_workspace
            .take_if(|grant| waiting.holds(&grant.path));
        self.attachments.retain(|grant| !waiting.holds(&grant.path));
        self.missing.retain(|missing| !waiting.holds(&missing.path));
        self
    }

    pub(super) fn from_attachments(
        attachments: Vec<WorkspaceAttachmentAccess>,
        active_workspace_attachment_id: Option<Uuid>,
    ) -> Self {
        let mut policy = Self::default();
        let default_workspace_attachment_id = active_workspace_attachment_id.or_else(|| {
            attachments
                .iter()
                .find(|access| access.attachment.is_default)
                .map(|access| access.attachment.id)
        });

        for access in attachments {
            let is_present = access.is_present();
            let WorkspaceAttachmentAccess {
                attachment,
                grant,
                place,
            } = access;
            let is_working_folder = Some(attachment.id) == default_workspace_attachment_id;
            // A limit takes nothing the person gave, so it goes where the
            // folder's path leads, where a grant stays behind.
            if !grant.can_write {
                policy.read_only_limits.push(grant.path.clone());
            }
            if !is_present {
                if grant.is_trusted && (grant.can_read || grant.can_write) {
                    policy.missing.push(MissingWorkspace {
                        label: attachment.label,
                        path: grant.path,
                        leads_to: match place {
                            WorkspacePlace::LeadsTo(place) => Some(place),
                            WorkspacePlace::Here | WorkspacePlace::Gone => None,
                        },
                        is_working_folder,
                    });
                }
                continue;
            }
            policy.permissions.has_read |= grant.is_trusted && grant.can_read;
            policy.permissions.has_write |= grant.is_trusted && grant.can_write;
            // Selecting a working folder does not grant access to an untrusted
            // attachment. Every execution root follows the same trust gate.
            if !grant.is_trusted || !(grant.can_read || grant.can_write) {
                continue;
            }
            if is_working_folder {
                policy.active_workspace = Some(grant);
            } else {
                policy.attachments.push(grant);
            }
        }
        policy
    }

    /// Whether the attached folder nearest to `path`, a path with every link
    /// resolved, lets agents write there, or `None` where no attached folder
    /// holds it. A folder attached inside another answers for what is in it,
    /// as it does for a command and a file tool of the conversation itself.
    pub(super) fn nearest_attachment_allows_write(&self, path: &Path) -> Option<bool> {
        let attachments: Vec<_> = self
            .active_workspace
            .iter()
            .chain(&self.attachments)
            .cloned()
            .chain(
                self.read_only_limits
                    .iter()
                    .map(|limit| TrustedWorkspacePath {
                        path: limit.canonicalize().unwrap_or_else(|_| limit.clone()),
                        is_trusted: false,
                        can_read: false,
                        can_write: false,
                    }),
            )
            .collect();
        let authority = FilesystemAuthority {
            writable_roots: &[],
            attachments: &attachments,
            remembered: &[],
            masked_paths: &[],
        };
        match authority.resolve(path, LocationAccess::Write) {
            LocationDecision::Granted(_) => Some(true),
            LocationDecision::ReadOnlyWorkspace(_) => Some(false),
            LocationDecision::Unanswered => None,
        }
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

    let policy =
        load_trusted_workspace_policy(&state.storage, topic_id, active_workspace_attachment_id)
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
        Some(session_id) => {
            // For a new delegation the context is the dispatching turn.
            // A recorded placement can name a different session's turn.
            let turn = state
                .turn_ownership
                .session(session_id)
                .holder()
                .await
                .filter(|turn| *turn == context_id);
            match crate::question::turn_question_place(state, session_id, turn).await {
                Ok(place) => crate::question::SessionAnswers::load_at(state, &place)
                    .await
                    .locations(),
                Err(error) => {
                    tracing::warn!(%session_id, %error, "cannot read the dispatching turn's location grants");
                    Vec::new()
                }
            }
        }
        None => Vec::new(),
    };
    // A grant is of the place its path named, so one that leads elsewhere by
    // now covers nothing there.
    let within = |root: &Path| {
        crate::tool::workspace::place_still_named(&state.config_root, root)
            .is_some_and(|place| candidate.starts_with(place))
    };

    // Which grant covers the place says that the worker may work there; the
    // attached folder nearest to it says whether it may write.
    let attached_write = policy.nearest_attachment_allows_write(&candidate);

    // A placed worker's exact directory is its complete filesystem authority.
    // Do not let a nested dispatch fall back to the wider topic policy.
    if let Some(placement) = inherited_placement {
        if within(&placement.path) {
            return Ok(ResolvedWorkerDirectory {
                path: candidate,
                can_write: attached_write.unwrap_or(placement.can_write),
                authority_path: placement.authority_path.clone(),
                authority_context_id: placement.authority_context_id,
            });
        }
        return Err(format!(
            "worker cwd {} is outside the dispatching context's placed workspace root",
            candidate.display()
        ));
    }

    if policy
        .active_workspace
        .iter()
        .chain(policy.attachments.iter())
        .any(|grant| within(&grant.path))
    {
        return Ok(ResolvedWorkerDirectory {
            authority_path: candidate.clone(),
            path: candidate,
            can_write: attached_write.unwrap_or(false),
            authority_context_id: context_id,
        });
    }
    if policy.active_workspace.is_none() && within(&workspace_root) {
        return Ok(ResolvedWorkerDirectory {
            authority_path: candidate.clone(),
            path: candidate,
            can_write: attached_write.unwrap_or(true),
            authority_context_id: context_id,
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
            // An answer never opens a folder kept read-only to a write.
            can_write: attached_write != Some(false)
                && covering_locations
                    .iter()
                    .any(|(_, access)| *access == LocationAccess::Write),
            authority_context_id: context_id,
        });
    }

    Err(format!(
        "worker cwd {} is outside the dispatching context's permitted workspace roots and location grants",
        candidate.display()
    ))
}

/// The placement a session's metadata records, or `None` for a session that
/// was not placed. The write bit is left off: only
/// [`reauthorise_recorded_placement`] says what the worker may do now.
pub(crate) fn recorded_placement(
    metadata: Option<&serde_json::Value>,
) -> Result<Option<ResolvedWorkerDirectory>, String> {
    let Some(metadata) =
        metadata.filter(|metadata| super::worker_placement_metadata_present(Some(metadata)))
    else {
        return Ok(None);
    };
    let recorded = |key: &str| metadata.get(key).and_then(serde_json::Value::as_str);
    Ok(Some(ResolvedWorkerDirectory {
        path: recorded(super::WORKER_PLACEMENT_CWD_METADATA_KEY)
            .ok_or("worker placement is missing its immutable cwd")?
            .into(),
        can_write: false,
        authority_path: recorded(super::WORKER_PLACEMENT_AUTHORITY_PATH_METADATA_KEY)
            .ok_or("worker placement is missing its authority path")?
            .into(),
        authority_context_id: recorded(super::WORKER_PLACEMENT_AUTHORITY_CONTEXT_METADATA_KEY)
            .and_then(|value| Uuid::parse_str(value).ok())
            .ok_or("worker placement is missing its authority context")?,
    }))
}

/// Authorise a recorded placement again, for the worker itself or for work it
/// hands on. Every use of a recorded placement comes through here, so that
/// none follows a link put in place of the directory, or of the one it was
/// authorised by: the grant they were given under can still stand while they
/// lead out of it. The directory may be a worktree not yet restored, so it is
/// not required to exist. The grant is looked up as `context_id`,
/// `session_id` and `inherited_placement` hold it.
pub(crate) async fn reauthorise_recorded_placement(
    state: &crate::state::AppState,
    topic_id: Uuid,
    context_id: Uuid,
    session_id: Option<Uuid>,
    active_workspace_attachment_id: Option<Uuid>,
    inherited_placement: Option<&ResolvedWorkerDirectory>,
    recorded: ResolvedWorkerDirectory,
) -> Result<ResolvedWorkerDirectory, String> {
    for path in [&recorded.path, &recorded.authority_path] {
        if let Some(place) = crate::tool::workspace::led_elsewhere_under(&state.config_root, path) {
            return Err(format!(
                "worker placement {} now leads to {}, which the worker was not given",
                path.display(),
                place.display()
            ));
        }
    }
    let authority = resolve_authorised_worker_directory(
        state,
        topic_id,
        context_id,
        session_id,
        active_workspace_attachment_id,
        inherited_placement,
        &recorded.authority_path.to_string_lossy(),
    )
    .await
    .map_err(|error| format!("worker placement is no longer authorised: {error}"))?;
    // The directory may lie deeper than what it was authorised by, with an
    // attached folder of its own nearer to it.
    let place = crate::tool::workspace::place_still_named(&state.config_root, &recorded.path)
        .unwrap_or_else(|| recorded.path.clone());
    let attached_write =
        load_trusted_workspace_policy(&state.storage, topic_id, active_workspace_attachment_id)
            .await
            .nearest_attachment_allows_write(&place);
    Ok(ResolvedWorkerDirectory {
        can_write: attached_write.unwrap_or(authority.can_write),
        authority_path: authority.path,
        ..recorded
    })
}

/// Re-authorise the durable placement carried by a session. Callers that
/// dispatch more work use the returned exact directory as their complete
/// filesystem authority; a partial or revoked placement fails closed.
pub(crate) async fn reauthorise_session_worker_placement(
    state: &crate::state::AppState,
    session: &swage_storage::Session,
) -> Result<Option<ResolvedWorkerDirectory>, swage_core::GatewayError> {
    let refused = swage_core::GatewayError::ConfigError;
    let Some(recorded) = recorded_placement(session.metadata.as_ref()).map_err(refused)? else {
        return Ok(None);
    };
    let context_id = recorded.authority_context_id;
    // A delegation borrows only its placement from the session that
    // dispatched it. Follow a placement handed on unchanged back to that
    // session, so its current answers decide this directory alone.
    let mut granting_session = session.id;
    let mut origin = session.origin.clone();
    while let swage_storage::SessionOrigin::Delegation { parent_session_id } = origin {
        let Some(parent) = state.storage.get_session(parent_session_id).await? else {
            break;
        };
        granting_session = parent.id;
        if recorded_placement(parent.metadata.as_ref())
            .map_err(refused)?
            .is_none_or(|placement| placement.authority_context_id != context_id)
        {
            break;
        }
        origin = parent.origin;
    }
    let placement = reauthorise_recorded_placement(
        state,
        session.topic_id,
        context_id,
        Some(granting_session),
        session.active_workspace_attachment_id,
        None,
        recorded,
    )
    .await
    .map_err(refused)?;
    // The path stays as it was recorded, so whatever uses it next can tell a
    // link put into it from the directory the worker was given.
    if !placement.path.is_dir() {
        return Err(refused(format!(
            "worker placement cwd is not a directory: {}",
            placement.path.display()
        )));
    }
    Ok(Some(placement))
}

/// Re-authorise a durable worker placement for this execution. The placement
/// directory remains immutable, while its authority root and context are
/// checked against the current attachment/location grants and its write bit is
/// replaced in the in-memory session metadata used to build this turn.
pub(crate) async fn reauthorise_worker_placement_for_turn(
    state: &crate::state::AppState,
    session: &mut swage_storage::Session,
) -> Result<(), swage_core::GatewayError> {
    let Some(placement) = reauthorise_session_worker_placement(state, session).await? else {
        return Ok(());
    };
    let metadata = session.metadata.as_mut().ok_or_else(|| {
        swage_core::GatewayError::ConfigError("worker placement metadata is incomplete".to_string())
    })?;
    metadata[super::WORKER_PLACEMENT_CWD_METADATA_KEY] =
        serde_json::Value::String(placement.path.to_string_lossy().into_owned());
    metadata[super::WORKER_PLACEMENT_AUTHORITY_PATH_METADATA_KEY] =
        serde_json::Value::String(placement.authority_path.to_string_lossy().into_owned());
    metadata[super::WORKER_PLACEMENT_CAN_WRITE_METADATA_KEY] =
        serde_json::Value::Bool(placement.can_write);
    Ok(())
}

/// The directory the placed worker whose `metadata` this is works in, or none
/// where the run that handed on its work, held by `handed_on`, could not read
/// that directory, or it is among those in `waiting`. The work is then done in the folder Swage makes for the
/// session, which `metadata`, the turn's own copy, says may be written in. A
/// worktree made for the worker is its own whoever hands it work.
pub(super) fn worker_placement_within(
    metadata: Option<&mut serde_json::Value>,
    handed_on: Option<&super::HandedOn>,
    waiting: &WaitingFolders,
) -> Option<PathBuf> {
    let metadata = metadata?;
    let path = super::worker_placement_path(Some(metadata))?;
    let is_worktree = recorded_placement(Some(metadata))
        .ok()
        .flatten()
        .is_some_and(|placement| !path.starts_with(placement.authority_path));
    if is_worktree
        || (handed_on.is_none_or(|handed_on| handed_on.reads(&path)) && !waiting.holds(&path))
    {
        return Some(path);
    }
    metadata[super::WORKER_PLACEMENT_CAN_WRITE_METADATA_KEY] = true.into();
    None
}

/// The session's preset and the settings that relax its questions, as a
/// turn under `config` applies them. Skipping permissions skips questions and
/// nothing else: what the person ruled out stays ruled out. A session that
/// asks before changes was chosen to ask, so nothing is skipped in it. Where
/// it is set for the installation, `load_session_config` has set it in
/// `config` too.
pub(crate) fn session_policy(
    config: &swage_config::ResolvedConfig,
) -> swage_tool::session_policy::SessionPolicy {
    let skip_questions = config.dangerously_skip_permissions && !config.ask_before_changes;
    swage_tool::session_policy::SessionPolicy {
        preset: config.permission_preset,
        ask_before_changes: config.ask_before_changes,
        sandbox_enabled: config.sandbox.enabled,
        skip_questions,
        allow_unanswered_unattended: skip_questions,
    }
}

/// The permission configuration a turn's dispatcher runs under. A tool the
/// person has already allowed as a whole for this session leaves the
/// approval list, so its calls run without a question. `tools` says which
/// tools are asked about action by action: such a tool stays on the list
/// whatever is remembered, and each of its calls is weighed against the
/// answers once its action is known
/// (`SessionAnswers::cover_every_call_of`).
pub(super) fn build_permission_config(
    config: &swage_config::ResolvedConfig,
    install_config: &swage_config::ResolvedConfig,
    answers: &crate::question::SessionAnswers,
    tools: &swage_tool::registry::ToolRegistry,
    tool_names: &std::collections::BTreeSet<String>,
) -> PermissionConfig {
    let policy = session_policy(config);

    let mut permissions = turn_permissions(
        config,
        &install_config.runtime.tools.permissions,
        tool_names,
    );
    // A tool outside the starting list can still be called by name.
    // Its call needs the same review, with the same subject and timer.
    permissions.require_approval.retain(|entry| {
        policy.reviews_calls() && !answers.cover_every_call_of(&entry.tool_name, tools)
    });
    permissions
}

/// Settle indirect grants after the installation's denials and any
/// restrictions handed on with the work have joined the turn's rules.
/// The dispatcher, the record and the next handover use this same answer.
pub(crate) fn turn_permissions(
    config: &swage_config::ResolvedConfig,
    install: &swage_config::ToolPermissionConfig,
    names: &std::collections::BTreeSet<String>,
) -> PermissionConfig {
    use swage_tool::permission::{LOOKING_SHELLS, denies_name, grants, withholds};

    let mut rules = expanded_permissions(&config.runtime.tools.permissions, install, names);
    for shell in LOOKING_SHELLS {
        let narrowed = !config.tool_grant_bounds.is_empty();
        let shared = super::shared_grant(&config.tool_grant_bounds, &rules.deny, shell);
        if !shared {
            rules.allow.retain(|name| name != shell);
        }
        // A refusal must travel by the shell's own name too. A later
        // request for the tool by name cannot turn it into an exception.
        if withholds(&rules.allow, &rules.deny, shell, |_, _| false) {
            if names.contains(shell) && !denies_name(&rules.deny, shell, |_, _| false) {
                rules.deny.push(shell.to_owned());
            }
        } else if narrowed && shared && !grants(&rules.allow, &rules.deny, shell, |_, _| false) {
            rules.allow.push(shell.to_owned());
        }
    }
    // Asking the person needs no grant, only that nobody has switched it off.
    let asking = crate::agent_questions::words::TOOL;
    if names.contains(asking)
        && !denies_name(&rules.deny, asking, |_, _| false)
        && !grants(&rules.allow, &rules.deny, asking, |_, _| false)
    {
        rules.allow.push(asking.to_owned());
    }
    rules
}

/// Resolve each label once, before session policy and remembered answers.
/// A member is a literal tool even when another bundle has that name.
/// Keep the result free of bundles so dispatch and audit cannot expand it again.
pub(crate) fn expanded_permissions(
    rules: &swage_config::ToolPermissionConfig,
    install: &swage_config::ToolPermissionConfig,
    names: &std::collections::BTreeSet<String>,
) -> PermissionConfig {
    PermissionConfig {
        allow: super::expanded_grants(rules.allow.clone(), &rules.bundles, names)
            .into_iter()
            .collect(),
        deny: super::joined_denials(rules, install),
        require_approval: super::expanded_approval_entries(rules, names)
            .into_iter()
            .map(super::approval_entry)
            .collect(),
        resolved_approvals: true,
        ..Default::default()
    }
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

/// Those of `paths` that lie in a folder the device works in.
pub(crate) fn paths_within_device_workspaces<'a>(
    paths: &'a [PathBuf],
    workspace_roots: &[PathBuf],
) -> impl Iterator<Item = &'a PathBuf> {
    let roots: Vec<PathBuf> = workspace_roots
        .iter()
        .map(|root| root.canonicalize().unwrap_or_else(|_| root.clone()))
        .collect();
    paths
        .iter()
        .filter(move |path| path_within_device_workspace(path, &roots))
}

pub(super) fn path_within_device_workspace(path: &Path, workspace_roots: &[PathBuf]) -> bool {
    let candidate = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    workspace_roots
        .iter()
        .any(|root| candidate.starts_with(root))
}

/// The tools a configured `name` reaches: a bundle's label reaches its
/// members, and a name that is itself a tool (or a replaced tool such as
/// `file_search` or `file_list`) reaches that tool as well.
pub(super) fn expanded_name(
    name: String,
    bundles: &std::collections::BTreeMap<String, Vec<String>>,
    is_tool: impl Fn(&str) -> bool,
) -> Vec<String> {
    swage_tool::permission::expands_name(&name, bundles.get(&name).map(Vec::as_slice), is_tool)
}

#[cfg(test)]
mod permission_config_tests;
#[cfg(test)]
mod trusted_workspace_tests;
#[cfg(test)]
mod worker_placement_tests;
