use std::path::{Path, PathBuf};
use std::sync::Arc;

use swage_core::ScopeLocation;

use tokio::fs;
use uuid::Uuid;

use swage_context::materials::{
    MaterialReach, MaterialsElement, ReferenceMaterial, ReferenceMaterialScope,
};
use swage_core::{GatewayError, StorageError};
use swage_storage::{
    Attachment, AttachmentScopeKind, Material, MaterialSourceKind, MaterialStatus, NewMaterial,
    Storage,
};

use crate::{config_change::RouteCaller, state::AppState, tool::workspace::validate_path};

use swage_protocol::client::websocket::ServerEvent;

pub use swage_protocol::client::material::{
    AttachedMaterialsResponse, CreateMaterialRequest, MaterialListResponse, MaterialResponse,
    MaterialTitle, PromoteMaterialRequest,
};

pub async fn create_material(
    state: &AppState,
    caller: &RouteCaller,
    request: CreateMaterialRequest,
) -> Result<MaterialResponse, GatewayError> {
    if request.title.trim().is_empty() {
        return Err(GatewayError::ValidationError(
            "material title must not be empty".into(),
        ));
    }
    if request.content_text.is_empty() {
        return Err(GatewayError::ValidationError(
            "material content_text must not be empty".into(),
        ));
    }
    let scope = resolve_scope(
        state,
        &request.scope_kind,
        request.session_id,
        request.topic_id,
    )
    .await?;
    let resolved_path = validate_material_relative_path(&scope.root, &request.relative_path)?;
    let mime_type = request
        .mime_type
        .unwrap_or_else(|| "text/markdown".to_string());
    write_material_file(&resolved_path, &request.content_text).await?;
    let material = state
        .storage
        .create_material(NewMaterial {
            id: Uuid::new_v4(),
            scope_kind: scope.scope_kind.clone(),
            session_id: scope.session_id,
            topic_id: scope.topic_id,
            source_kind: MaterialSourceKind::Manual,
            source_attachment_id: None,
            title: request.title,
            relative_path: request.relative_path,
            mime_type,
            content_text: request.content_text,
        })
        .await?;
    announce_session_material_changed(state, material.session_id);
    record_change(state, caller, "create_material", "Added", None, &material).await?;
    map_material_response(state, material).await
}

/// Tell every open view of the session a material is kept for that the
/// session's material changed, so that a list of it is read again whichever
/// client or agent made the change. A topic's material is listed by no
/// view, and its change is told to none. The signal is the material's own:
/// a folder attaches hundreds of files one by one, and nothing that shows
/// the session's row, effort or preset has anything to read again for them.
fn announce_session_material_changed(state: &AppState, session_id: Option<Uuid>) {
    if let Some(session_id) = session_id {
        let _ = state
            .broadcast
            .send(ServerEvent::SessionMaterialsChanged { session_id });
    }
}

/// How much of a session's reference material a turn quotes whole in its
/// context. Materials past either limit are named with their id for
/// `material_read`. Which limits serve a session is drawn at the
/// `context.material_quoting` experiment location.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MaterialQuoting {
    /// The variant id recorded for these limits.
    pub variant: &'static str,
    /// The longest material quoted whole.
    pub per_material_bytes: usize,
    /// The most text quoted across all of a turn's materials, so a folder
    /// of short files is listed rather than poured into every turn.
    pub total_bytes: usize,
}

impl MaterialQuoting {
    pub const AUTHORED: Self = Self {
        variant: "short-whole-v1",
        per_material_bytes: 4096,
        total_bytes: 16 * 1024,
    };
}

/// The reference material a turn in `session_id` sees: the session's own
/// active materials and the topic's, including General's. `None` when nothing is
/// active, so the assembly carries no empty element. A store that cannot be
/// read is omitted with a warning — the turn runs with what could be read,
/// never with material nobody attached.
pub async fn load_reference_materials(
    storage: &Arc<dyn Storage>,
    session_id: Uuid,
    topic: &swage_storage::Topic,
    reach: MaterialReach,
    quoting: MaterialQuoting,
) -> Option<MaterialsElement> {
    let mut active = Vec::new();
    match storage.list_materials_by_session(session_id).await {
        Ok(own) => active.extend(
            own.into_iter()
                .map(|m| (m, ReferenceMaterialScope::Session)),
        ),
        Err(error) => {
            tracing::warn!(%error, %session_id, "the session's materials could not be listed; omitted")
        }
    }
    match storage.list_materials_by_topic(topic.id).await {
        Ok(shared) => active.extend(
            shared
                .into_iter()
                .map(|m| (m, ReferenceMaterialScope::Topic)),
        ),
        Err(error) => {
            tracing::warn!(%error, topic_id = %topic.id, "the topic's materials could not be listed; omitted")
        }
    }
    active.retain(|(material, _)| material.status == MaterialStatus::Active);
    if active.is_empty() {
        return None;
    }
    let mut quote_budget = quoting.total_bytes;
    let materials = active
        .into_iter()
        .map(|(material, scope)| {
            reference_material(
                material,
                scope,
                quoting.per_material_bytes,
                &mut quote_budget,
            )
        })
        .collect();
    Some(MaterialsElement::new(materials, reach))
}

/// One material as the context lists it: a short text material is quoted
/// whole while the turn's quote budget lasts; anything else is named with
/// its id.
fn reference_material(
    material: Material,
    scope: ReferenceMaterialScope,
    per_material_bytes: usize,
    quote_budget: &mut usize,
) -> ReferenceMaterial {
    let byte_count = material.content_text.len();
    let quoted = byte_count <= per_material_bytes
        && byte_count <= *quote_budget
        && material.mime_type.starts_with("text/");
    if quoted {
        *quote_budget -= byte_count;
    }
    ReferenceMaterial {
        id: material.id.to_string(),
        title: material.title,
        mime_type: material.mime_type,
        byte_count,
        scope,
        inline_text: quoted.then_some(material.content_text),
    }
}

pub async fn get_material(
    state: &AppState,
    material_id: Uuid,
) -> Result<MaterialResponse, GatewayError> {
    let material = state
        .storage
        .get_material(material_id)
        .await?
        .ok_or_else(|| {
            GatewayError::ValidationError(format!("material {material_id} not found"))
        })?;
    map_material_response(state, material).await
}

pub async fn list_session_materials(
    state: &AppState,
    session_id: Uuid,
) -> Result<MaterialListResponse, GatewayError> {
    state
        .storage
        .get_session(session_id)
        .await?
        .ok_or(GatewayError::ConversationNotFound { id: session_id })?;
    let materials = state.storage.list_materials_by_session(session_id).await?;
    let mut items = Vec::with_capacity(materials.len());
    for material in materials {
        items.push(map_material_response(state, material).await?);
    }
    Ok(MaterialListResponse { materials: items })
}

/// What is attached to the session now, by title. A view that lists a
/// session's material reads this on every signal about the session, so it
/// carries no material's text and none that has been removed.
pub async fn list_attached_materials(
    state: &AppState,
    session_id: Uuid,
) -> Result<AttachedMaterialsResponse, GatewayError> {
    state
        .storage
        .get_session(session_id)
        .await?
        .ok_or(GatewayError::ConversationNotFound { id: session_id })?;
    let materials = state
        .storage
        .list_attached_material_titles(session_id)
        .await?
        .into_iter()
        .map(|material| MaterialTitle {
            id: material.id,
            title: material.title,
        })
        .collect();
    Ok(AttachedMaterialsResponse { materials })
}

pub async fn list_topic_materials(
    state: &AppState,
    topic_id: Uuid,
) -> Result<MaterialListResponse, GatewayError> {
    state
        .topic_store
        .get(topic_id)
        .await?
        .ok_or_else(|| GatewayError::ValidationError(format!("topic {topic_id} not found")))?;
    let materials = state.storage.list_materials_by_topic(topic_id).await?;
    let mut items = Vec::with_capacity(materials.len());
    for material in materials {
        items.push(map_material_response(state, material).await?);
    }
    Ok(MaterialListResponse { materials: items })
}

/// Record a change to a material as `caller`'s, with where it stood and
/// where it stands. The text itself is the material's file, not the record's.
async fn record_change(
    state: &AppState,
    caller: &RouteCaller,
    action: &str,
    done: &str,
    prior: Option<&Material>,
    material: &Material,
) -> Result<(), GatewayError> {
    crate::config_change::record_callers_change(
        state,
        caller,
        crate::config_change::Changed {
            entity_kind: "material",
            entity_id: material.id,
            // One moved out of a conversation is found from where it was.
            conversation: material
                .session_id
                .or_else(|| prior.and_then(|prior| prior.session_id)),
        },
        action,
        &format!("{done} material '{}'", material.title),
        prior.map(material_fields),
        Some(material_fields(material)),
    )
    .await
}

fn material_fields(material: &Material) -> serde_json::Value {
    serde_json::json!({
        "title": material.title,
        "scope_kind": material.scope_kind,
        "session_id": material.session_id,
        "topic_id": material.topic_id,
        "relative_path": material.relative_path,
        "status": material.status,
    })
}

pub async fn archive_material(
    state: &AppState,
    caller: &RouteCaller,
    material_id: Uuid,
) -> Result<MaterialResponse, GatewayError> {
    let prior = state
        .storage
        .get_material(material_id)
        .await?
        .ok_or_else(|| {
            GatewayError::ValidationError(format!("material {material_id} not found"))
        })?;
    let active_path = material_absolute_path(state, &prior).await?;
    let archive_path = archived_material_path(state, &prior).await?;
    move_material_file(&active_path, &archive_path).await?;
    let archived = state.storage.archive_material(material_id).await?;
    announce_session_material_changed(state, archived.session_id);
    record_change(
        state,
        caller,
        "archive_material",
        "Archived",
        Some(&prior),
        &archived,
    )
    .await?;
    map_material_response(state, archived).await
}

pub async fn restore_material(
    state: &AppState,
    caller: &RouteCaller,
    material_id: Uuid,
) -> Result<MaterialResponse, GatewayError> {
    let prior = state
        .storage
        .get_material(material_id)
        .await?
        .ok_or_else(|| {
            GatewayError::ValidationError(format!("material {material_id} not found"))
        })?;
    let archive_path = archived_material_path(state, &prior).await?;
    let active_path = material_active_path(state, &prior).await?;
    move_material_file(&archive_path, &active_path).await?;
    let restored = state.storage.restore_material(material_id).await?;
    announce_session_material_changed(state, restored.session_id);
    record_change(
        state,
        caller,
        "restore_material",
        "Restored",
        Some(&prior),
        &restored,
    )
    .await?;
    map_material_response(state, restored).await
}

pub async fn promote_material(
    state: &AppState,
    caller: &RouteCaller,
    material_id: Uuid,
    request: PromoteMaterialRequest,
) -> Result<MaterialResponse, GatewayError> {
    let prior = state
        .storage
        .get_material(material_id)
        .await?
        .ok_or_else(|| {
            GatewayError::ValidationError(format!("material {material_id} not found"))
        })?;
    let target_scope = resolve_scope(
        state,
        &request.scope_kind,
        request.session_id,
        request.topic_id,
    )
    .await?;
    let current_path = material_absolute_path(state, &prior).await?;
    let target_path = validate_material_relative_path(&target_scope.root, &request.relative_path)?;
    move_material_file(&current_path, &target_path).await?;
    let promoted = state
        .storage
        .promote_material(
            material_id,
            target_scope.scope_kind,
            target_scope.session_id,
            target_scope.topic_id,
            &request.relative_path,
        )
        .await?;
    // The session it leaves and the one it now belongs to, where they differ.
    announce_session_material_changed(state, prior.session_id);
    if promoted.session_id != prior.session_id {
        announce_session_material_changed(state, promoted.session_id);
    }
    record_change(
        state,
        caller,
        "promote_material",
        "Moved",
        Some(&prior),
        &promoted,
    )
    .await?;
    map_material_response(state, promoted).await
}

pub async fn ensure_attachment_material(
    state: &AppState,
    attachment: &Attachment,
    content_text: &str,
) -> Result<Material, GatewayError> {
    let relative_path = attachment_material_relative_path(attachment);
    let scope = resolve_scope(
        state,
        &attachment.scope_kind.to_string(),
        attachment.session_id,
        attachment.topic_id,
    )
    .await?;
    let absolute_path = validate_material_relative_path(&scope.root, &relative_path)?;
    write_material_file(&absolute_path, content_text).await?;
    let material = if let Some(existing) = state
        .storage
        .get_material_by_source_attachment(attachment.id)
        .await?
    {
        let promoted = state
            .storage
            .promote_material(
                existing.id,
                attachment.scope_kind.clone(),
                attachment.session_id,
                attachment.topic_id,
                &relative_path,
            )
            .await?;
        if promoted.session_id != existing.session_id {
            announce_session_material_changed(state, existing.session_id);
        }
        state
            .storage
            .update_material_content(promoted.id, content_text, "text/markdown")
            .await?
    } else {
        state
            .storage
            .create_material(NewMaterial {
                id: Uuid::new_v4(),
                scope_kind: attachment.scope_kind.clone(),
                session_id: attachment.session_id,
                topic_id: attachment.topic_id,
                source_kind: MaterialSourceKind::AttachmentIngestion,
                source_attachment_id: Some(attachment.id),
                title: attachment.filename.clone(),
                relative_path,
                mime_type: "text/markdown".into(),
                content_text: content_text.to_string(),
            })
            .await?
    };
    announce_session_material_changed(state, material.session_id);
    Ok(material)
}

#[derive(Debug, Clone)]
struct MaterialScope {
    scope_kind: AttachmentScopeKind,
    session_id: Option<Uuid>,
    topic_id: Option<Uuid>,
    root: PathBuf,
}

async fn resolve_scope(
    state: &AppState,
    scope_kind: &str,
    session_id: Option<Uuid>,
    topic_id: Option<Uuid>,
) -> Result<MaterialScope, GatewayError> {
    let scope_kind = scope_kind
        .parse::<AttachmentScopeKind>()
        .map_err(GatewayError::ValidationError)?;
    match scope_kind {
        AttachmentScopeKind::Session => {
            let session_id = session_id.ok_or_else(|| {
                GatewayError::ValidationError("session materials require session_id".into())
            })?;
            if topic_id.is_some() {
                return Err(GatewayError::ValidationError(
                    "session materials must not set topic_id".into(),
                ));
            }
            let session = state
                .storage
                .get_session(session_id)
                .await?
                .ok_or(GatewayError::ConversationNotFound { id: session_id })?;
            let topic = state
                .topic_store
                .get(session.topic_id)
                .await?
                .ok_or_else(|| {
                    GatewayError::ValidationError(format!("topic {} not found", session.topic_id))
                })?;
            let topic_root = topic_data_root(&state.config_root, &topic.location());
            Ok(MaterialScope {
                scope_kind,
                session_id: Some(session_id),
                topic_id: Some(session.topic_id),
                root: topic_root
                    .join(".swage")
                    .join("materials")
                    .join("sessions")
                    .join(session_id.to_string()),
            })
        }
        AttachmentScopeKind::Topic => {
            let topic_id = topic_id.ok_or_else(|| {
                GatewayError::ValidationError("topic materials require topic_id".into())
            })?;
            if session_id.is_some() {
                return Err(GatewayError::ValidationError(
                    "topic materials must not set session_id".into(),
                ));
            }
            let topic = state.topic_store.get(topic_id).await?.ok_or_else(|| {
                GatewayError::ValidationError(format!("topic {topic_id} not found"))
            })?;
            let topic_root = topic_data_root(&state.config_root, &topic.location());
            Ok(MaterialScope {
                scope_kind,
                session_id: None,
                topic_id: Some(topic_id),
                root: topic_root
                    .join(".swage")
                    .join("materials")
                    .join("topics")
                    .join(topic_id.to_string()),
            })
        }
    }
}

fn topic_data_root(config_root: &Path, scope: &ScopeLocation) -> PathBuf {
    scope.data_dir(config_root)
}

fn validate_material_relative_path(
    root: &Path,
    relative_path: &str,
) -> Result<PathBuf, GatewayError> {
    if relative_path.trim().is_empty() {
        return Err(GatewayError::ValidationError(
            "material relative_path must not be empty".into(),
        ));
    }
    validate_path(root, relative_path).map_err(GatewayError::ValidationError)
}

async fn write_material_file(path: &Path, content_text: &str) -> Result<(), GatewayError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).await.map_err(map_io_error)?;
    }
    fs::write(path, content_text).await.map_err(map_io_error)
}

async fn move_material_file(from: &Path, to: &Path) -> Result<(), GatewayError> {
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent).await.map_err(map_io_error)?;
    }
    fs::rename(from, to).await.map_err(map_io_error)
}

fn map_io_error(error: std::io::Error) -> GatewayError {
    GatewayError::Storage(StorageError::Io(error))
}

fn attachment_material_relative_path(attachment: &Attachment) -> String {
    let stem = Path::new(&attachment.filename)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("attachment");
    format!("attachments/{}-{}.md", attachment.id, stem)
}

async fn material_active_path(
    state: &AppState,
    material: &Material,
) -> Result<PathBuf, GatewayError> {
    let root = scope_root_for_material(state, material).await?;
    validate_material_relative_path(&root, &material.relative_path)
}

async fn archived_material_path(
    state: &AppState,
    material: &Material,
) -> Result<PathBuf, GatewayError> {
    let root = scope_root_for_material(state, material).await?;
    validate_material_relative_path(
        &root.join(".archive").join(material.id.to_string()),
        &material.relative_path,
    )
}

async fn scope_root_for_material(
    state: &AppState,
    material: &Material,
) -> Result<PathBuf, GatewayError> {
    match material.scope_kind {
        AttachmentScopeKind::Session => {
            let session_id = material.session_id.ok_or_else(|| {
                GatewayError::ValidationError(format!(
                    "material {} is missing session scope",
                    material.id
                ))
            })?;
            let topic_id = match material.topic_id {
                Some(topic_id) => topic_id,
                None => {
                    state
                        .storage
                        .get_session(session_id)
                        .await?
                        .ok_or(GatewayError::ConversationNotFound { id: session_id })?
                        .topic_id
                }
            };
            let topic = state.topic_store.get(topic_id).await?.ok_or_else(|| {
                GatewayError::ValidationError(format!("topic {topic_id} not found"))
            })?;
            Ok(topic_data_root(&state.config_root, &topic.location())
                .join(".swage")
                .join("materials")
                .join("sessions")
                .join(session_id.to_string()))
        }
        AttachmentScopeKind::Topic => {
            let topic_id = material.topic_id.ok_or_else(|| {
                GatewayError::ValidationError(format!(
                    "material {} is missing topic scope",
                    material.id
                ))
            })?;
            let topic = state.topic_store.get(topic_id).await?.ok_or_else(|| {
                GatewayError::ValidationError(format!("topic {topic_id} not found"))
            })?;
            Ok(topic_data_root(&state.config_root, &topic.location())
                .join(".swage")
                .join("materials")
                .join("topics")
                .join(topic_id.to_string()))
        }
    }
}

async fn material_absolute_path(
    state: &AppState,
    material: &Material,
) -> Result<PathBuf, GatewayError> {
    if material.status == swage_storage::MaterialStatus::Archived {
        archived_material_path(state, material).await
    } else {
        material_active_path(state, material).await
    }
}

async fn map_material_response(
    state: &AppState,
    material: Material,
) -> Result<MaterialResponse, GatewayError> {
    let absolute_path = material_absolute_path(state, &material).await?;
    Ok(MaterialResponse {
        id: material.id,
        scope_kind: material.scope_kind.to_string(),
        session_id: material.session_id,
        topic_id: material.topic_id,
        source_kind: material.source_kind.to_string(),
        source_attachment_id: material.source_attachment_id,
        status: material.status.to_string(),
        title: material.title,
        relative_path: material.relative_path,
        absolute_path: absolute_path.to_string_lossy().into_owned(),
        mime_type: material.mime_type,
        content_text: material.content_text,
        created_at: material.created_at,
        updated_at: material.updated_at,
        archived_at: material.archived_at,
    })
}
