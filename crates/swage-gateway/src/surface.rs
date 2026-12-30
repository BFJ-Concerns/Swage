//! Surfaces — a session's work surfaces, assembled from module instances —
//! and the shared library they are preserved in.
//!
//! A surface belongs to the session that created it and stays with that
//! session's record. Either party can preserve one in the library with a
//! name, a description of what it does and when to use it, and tags; any
//! session can add a library entry as a new surface of its own. A topic's
//! default entries open in each of its new sessions. Content travels with an
//! entry only within the scope it was saved from: added elsewhere, the shape
//! comes over and the modules start empty for the destination's data.
//!
//! The database is authoritative for surface content; every mutation lands an
//! audit event (the surface's provenance trail) and broadcasts a live
//! `SurfaceUpdated` signal so open surfaces refetch rather than poll. Module
//! kinds are compiled-in until module authoring lands; `document` (markdown
//! source, client-rendered) is the first.

use axum::extract::{Query, State};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::broadcast;
use uuid::Uuid;

use swage_core::{GatewayError, StorageError};
use swage_protocol::client::surface::{
    CreateSurfaceAnnotationRequest, CreateSurfaceRequest, DeleteSurfaceAnnotationResponse,
    DeleteSurfaceModuleResponse, LibraryEntryModuleView, LibraryEntryResponse, LibraryEntrySummary,
    LibraryListResponse, ModuleDelivery, MoveSurfaceModuleRequest, RenameSurfaceRequest,
    SaveSurfaceToLibraryRequest, SurfaceAnnotationView, SurfaceListResponse, SurfaceModuleView,
    SurfaceResponse, SurfaceSummary, TopicDefaultSurfaceRequest, UpdateLibraryEntryRequest,
    UpdateSurfaceAnnotationRequest, WriteSurfaceModuleRequest, WriteSurfaceModuleResponse,
};
use swage_protocol::client::websocket::ServerEvent;
use swage_storage::{
    LibraryEntry, LibraryEntryChange, LibrarySeeding, ModuleSourceReplacement, NewAuditEvent,
    NewLibraryEntry, NewLibraryEntryModule, NewSurface, NewSurfaceAnnotation, Session, Surface,
    SurfaceAnnotation, SurfaceModule,
};

use crate::config_change::{AgentCaller, RouteCaller};
use crate::error::{ApiError, Json, Path};
use crate::state::AppState;

/// The module kinds the client can render. A write naming any other kind is
/// rejected before anything lands — an unrenderable module would be a surface
/// the user cannot see.
const MODULE_KINDS: &[&str] = &["document"];

async fn session_or_not_found(
    storage: &dyn swage_storage::Storage,
    session_id: Uuid,
) -> Result<Session, GatewayError> {
    storage
        .get_session(session_id)
        .await?
        .ok_or(GatewayError::ConversationNotFound { id: session_id })
}

async fn entry_or_invalid(
    storage: &dyn swage_storage::Storage,
    entry_id: Uuid,
) -> Result<LibraryEntry, GatewayError> {
    storage.get_library_entry(entry_id).await?.ok_or_else(|| {
        GatewayError::ValidationError(format!("no library entry with id {entry_id}"))
    })
}

/// Whether a library entry's content travels into a session: only within the
/// scope the entry was saved from. Every other scope receives the shape and
/// supplies its own data — another topic's content never arrives by accident.
pub fn seeding_for(entry: &LibraryEntry, session: &Session) -> LibrarySeeding {
    if entry.origin_topic_id == session.topic_id {
        LibrarySeeding::WithContent
    } else {
        LibrarySeeding::ShapeOnly
    }
}

/// Who a surface's record says made a change: the agent at work, or `user`
/// for the person. An agent changing another session's surface, or the
/// library, through a granted tool names the session it called from, since
/// the record is kept with the surface and not with that session.
#[derive(Clone, Copy)]
pub struct Author<'a> {
    name: &'a str,
    agent: Option<&'a AgentCaller>,
}

impl Author<'_> {
    /// Name the author in `metadata`, a record's of what they did.
    fn signed(self, mut metadata: serde_json::Value) -> serde_json::Value {
        metadata["author"] = self.name.into();
        if let Some(agent) = self.agent {
            agent.acting().name_in(&mut metadata);
        }
        metadata
    }
}

impl<'a> From<&'a str> for Author<'a> {
    fn from(name: &'a str) -> Self {
        Self { name, agent: None }
    }
}

impl<'a> From<&'a RouteCaller> for Author<'a> {
    fn from(caller: &'a RouteCaller) -> Self {
        Self {
            name: caller.author(),
            agent: caller.agent(),
        }
    }
}

/// Create a surface for a session: blank, or seeded from a library entry.
/// Everything is validated before anything lands, so a rejected seed leaves
/// no surface behind.
pub async fn create_surface(
    state: &AppState,
    session_id: Uuid,
    request: CreateSurfaceRequest,
    author: impl Into<Author<'_>>,
) -> Result<SurfaceResponse, GatewayError> {
    let surface = create_surface_recorded(
        state.storage.as_ref(),
        &state.broadcast,
        session_id,
        request,
        Some(author.into()),
    )
    .await?;
    surface_response(state, surface.id).await
}

/// Create a surface and its record. `author` is who asked for it; `None` is
/// a surface the session's topic opens it with, which nobody asked for by
/// itself.
async fn create_surface_recorded(
    storage: &dyn swage_storage::Storage,
    broadcast: &broadcast::Sender<ServerEvent>,
    session_id: Uuid,
    request: CreateSurfaceRequest,
    author: Option<Author<'_>>,
) -> Result<swage_storage::Surface, GatewayError> {
    let title = request.title.trim();
    if title.is_empty() {
        return Err(GatewayError::ValidationError(
            "a surface needs a non-empty title".into(),
        ));
    }
    let session = session_or_not_found(storage, session_id).await?;
    let entry = match request.library_entry_id {
        Some(entry_id) => Some(entry_or_invalid(storage, entry_id).await?),
        None => None,
    };

    let surface = match &entry {
        Some(entry) => {
            storage
                .create_surface_from_library(
                    NewSurface {
                        session_id,
                        title: title.to_string(),
                    },
                    entry.id,
                    seeding_for(entry, &session),
                )
                .await?
        }
        None => {
            storage
                .create_page(NewSurface {
                    session_id,
                    title: title.to_string(),
                })
                .await?
        }
    };

    let seeded_from = entry.as_ref().map(|entry| {
        json!({
            "library_entry_id": entry.id,
            "name": entry.name,
            "seeding": match seeding_for(entry, &session) {
                LibrarySeeding::WithContent => "with_content",
                LibrarySeeding::ShapeOnly => "shape_only",
            },
        })
    });
    let modules = storage.list_surface_modules(surface.id).await?;
    let metadata = json!({
        "session_id": session_id,
        "topic_id": session.topic_id,
        "title": title,
        "seeded_from": seeded_from,
        "modules": modules.iter().map(|module| json!({
            "kind": module.kind,
            "position": module.position,
            "source": module.source,
        })).collect::<Vec<_>>(),
    });
    storage
        .create_audit_event(NewAuditEvent {
            id: Uuid::new_v4().to_string(),
            session_id: Some(session_id),
            entity_kind: "surface".into(),
            entity_id: surface.id.to_string(),
            event_kind: "surface_created".into(),
            summary: match &entry {
                Some(entry) => format!(
                    "surface added from the library entry '{}': {title}",
                    entry.name
                ),
                None => format!("surface created: {title}"),
            },
            metadata: match author {
                Some(author) => author.signed(metadata),
                None => metadata,
            },
        })
        .await?;
    // Creation is a surface-level change: open surfaces refetch their list.
    let _ = broadcast.send(ServerEvent::SurfaceUpdated {
        surface_id: surface.id,
        module_id: None,
    });
    Ok(surface)
}

/// Seed a new session's default surfaces: its topic's designated library
/// entries, each added as the session's own copy through the same
/// content rule as any other add. Called wherever a person's
/// session is opened — the conversation service's two creation paths, the
/// channel paths — never for a worker or a delegated child, whose surfaces
/// are the dispatcher's concern.
pub async fn open_default_surfaces(
    storage: &dyn swage_storage::Storage,
    broadcast: &broadcast::Sender<ServerEvent>,
    session_id: Uuid,
) -> Result<(), GatewayError> {
    let session = session_or_not_found(storage, session_id).await?;
    for entry in storage.list_topic_default_entries(session.topic_id).await? {
        create_surface_recorded(
            storage,
            broadcast,
            session_id,
            CreateSurfaceRequest {
                title: entry.name,
                library_entry_id: Some(entry.id),
            },
            None,
        )
        .await?;
    }
    Ok(())
}

/// Preserve a surface in the shared library. The entry copies the surface's
/// modules as they stand; the surface itself is untouched and stays with its
/// session. Saving opens the entry nowhere.
pub async fn save_surface_to_library(
    state: &AppState,
    surface_id: Uuid,
    request: SaveSurfaceToLibraryRequest,
    author: impl Into<Author<'_>>,
) -> Result<LibraryEntryResponse, GatewayError> {
    let author = author.into();
    let name = request.name.trim();
    if name.is_empty() {
        return Err(GatewayError::ValidationError(
            "a library entry needs a non-empty name".into(),
        ));
    }
    let description = request.description.trim();
    if description.is_empty() {
        return Err(GatewayError::ValidationError(
            "a library entry needs a description of what the surface does and when to use it"
                .into(),
        ));
    }
    let surface =
        state.storage.get_page(surface_id).await?.ok_or_else(|| {
            GatewayError::ValidationError(format!("no surface with id {surface_id}"))
        })?;
    let session = session_or_not_found(state.storage.as_ref(), surface.session_id).await?;
    let tags = normalised_tags(&request.tags);
    let modules = state
        .storage
        .list_surface_modules(surface.id)
        .await?
        .into_iter()
        .map(|module| NewLibraryEntryModule {
            kind: module.kind,
            position: module.position,
            source: module.source,
        })
        .collect::<Vec<_>>();

    let audit = NewAuditEvent {
        id: Uuid::new_v4().to_string(),
        session_id: Some(session.id),
        entity_kind: "surface_library_entry".into(),
        entity_id: String::new(),
        event_kind: "surface_saved_to_library".into(),
        summary: format!(
            "surface saved to the library as '{name}': {}",
            surface.title
        ),
        metadata: author.signed(json!({
            "surface_id": surface.id,
            "origin_topic_id": session.topic_id,
            "name": name,
            "description": description,
            "tags": tags,
        })),
    };
    let entry = state
        .storage
        .create_library_entry(
            NewLibraryEntry {
                name: name.to_string(),
                description: description.to_string(),
                tags,
                origin_topic_id: session.topic_id,
                saved_from_surface_id: Some(surface.id),
            },
            modules,
            audit,
        )
        .await?;
    let _ = state
        .broadcast
        .send(ServerEvent::LibraryUpdated { entry_id: entry.id });

    library_entry_response(state, entry.id).await
}

/// Tags in the one canonical form every tag path shares
/// (`swage_core::tags`): saved tags and the catalogue's filter meet in it.
fn normalised_tags(tags: &[String]) -> Vec<String> {
    swage_core::tags::canonical_tags(tags)
}

/// Both agent tools use the calling topic's tags. The person's catalogue
/// has no calling topic and keeps the store's order.
pub async fn library_catalogue(
    state: &AppState,
    tag: Option<&str>,
    topic_id: Option<Uuid>,
) -> Result<(LibraryListResponse, Vec<String>), GatewayError> {
    let wanted = tag.and_then(swage_core::tags::canonical_tag);
    let scopes = state.topic_store.list_scopes().await?;
    let topic_tags = scopes
        .iter()
        .find(|scope| Some(scope.id) == topic_id)
        .map(|scope| normalised_tags(&scope.tags))
        .unwrap_or_default();
    let all = state.storage.list_library_entries().await?;
    let total = all.len();
    let mut entries: Vec<_> = all
        .into_iter()
        .filter(|entry| wanted.as_ref().is_none_or(|tag| entry.tags.contains(tag)))
        .map(|entry| entry_summary(entry, &scopes))
        .collect();
    if !topic_tags.is_empty() {
        entries.sort_by_key(|entry| !carries_topic_tag(entry, &topic_tags));
    }
    Ok((
        LibraryListResponse {
            entries_not_shown: Some(total - entries.len()),
            entries,
        },
        topic_tags,
    ))
}

pub fn carries_topic_tag(entry: &LibraryEntrySummary, topic_tags: &[String]) -> bool {
    entry.tags.iter().any(|tag| topic_tags.contains(tag))
}

fn entry_summary(entry: LibraryEntry, scopes: &[swage_storage::Topic]) -> LibraryEntrySummary {
    let origin = scopes
        .iter()
        .find(|scope| scope.id == entry.origin_topic_id);
    LibraryEntrySummary {
        id: entry.id,
        name: entry.name,
        description: entry.description,
        tags: entry.tags,
        origin_topic_id: origin
            .and_then(|scope| scope.client_topic_id())
            .or_else(|| origin.is_none().then_some(entry.origin_topic_id)),
        origin_topic_deleted: origin.is_none(),
        created_at: entry.created_at,
        updated_at: entry.updated_at,
    }
}

pub async fn library_entry_response(
    state: &AppState,
    entry_id: Uuid,
) -> Result<LibraryEntryResponse, GatewayError> {
    let entry = entry_or_invalid(state.storage.as_ref(), entry_id).await?;
    describe_library_entry(state, entry).await
}

async fn describe_library_entry(
    state: &AppState,
    entry: LibraryEntry,
) -> Result<LibraryEntryResponse, GatewayError> {
    let origin = state.topic_store.get(entry.origin_topic_id).await?;
    let modules = state.storage.list_library_entry_modules(entry.id).await?;
    Ok(LibraryEntryResponse {
        id: entry.id,
        name: entry.name,
        description: entry.description,
        tags: entry.tags,
        origin_topic_id: origin
            .as_ref()
            .and_then(|topic| topic.client_topic_id())
            .or_else(|| origin.is_none().then_some(entry.origin_topic_id)),
        origin_topic_deleted: origin.is_none(),
        created_at: entry.created_at,
        updated_at: entry.updated_at,
        modules: modules
            .into_iter()
            .map(|module| LibraryEntryModuleView {
                id: module.id,
                kind: module.kind,
                position: module.position,
                source: module.source,
            })
            .collect(),
    })
}

/// Change how a library entry is catalogued: its name, its description or
/// its tags. A part the request leaves out stays as it is. The modules the
/// entry saved are not changed, and neither is any surface started from it.
/// The change and its record are written together, and the store settles
/// what the entry had and has from its own read, so the record is true of a
/// change that met another on its way. A request that asks for what the
/// entry already has writes and records nothing.
pub async fn update_library_entry(
    state: &AppState,
    entry_id: Uuid,
    request: UpdateLibraryEntryRequest,
    author: impl Into<Author<'_>>,
) -> Result<LibraryEntryResponse, GatewayError> {
    let author = author.into();
    let name = request.name.as_deref().map(str::trim);
    if name.is_some_and(str::is_empty) {
        return Err(GatewayError::ValidationError(
            "a library entry needs a non-empty name".into(),
        ));
    }
    let description = request.description.as_deref().map(str::trim);
    if description.is_some_and(str::is_empty) {
        return Err(GatewayError::ValidationError(
            "a library entry needs a description of what the surface does and when to use it"
                .into(),
        ));
    }
    let audit = NewAuditEvent {
        id: Uuid::new_v4().to_string(),
        session_id: None,
        entity_kind: "surface_library_entry".into(),
        entity_id: entry_id.to_string(),
        event_kind: "surface_library_entry_updated".into(),
        summary: "library entry changed".into(),
        // Who made the change; the store adds what the entry had and has.
        metadata: author.signed(json!({})),
    };
    if request.tags.is_some() && (request.add_tags.is_some() || request.remove_tags.is_some()) {
        return Err(GatewayError::ValidationError(
            "replace the tag list or change individual tags in one request".into(),
        ));
    }
    let change = LibraryEntryChange {
        add_tags: normalised_tags(request.add_tags.as_deref().unwrap_or_default()),
        remove_tags: normalised_tags(request.remove_tags.as_deref().unwrap_or_default()),
        name: name.map(str::to_owned),
        description: description.map(str::to_owned),
        tags: request.tags.as_deref().map(normalised_tags),
    };
    let update = state
        .storage
        .update_library_entry(entry_id, change, audit)
        .await?
        .ok_or_else(|| {
            GatewayError::ValidationError(format!("no library entry with id {entry_id}"))
        })?;
    if update.changed {
        let _ = state
            .broadcast
            .send(ServerEvent::LibraryUpdated { entry_id });
    }

    describe_library_entry(state, update.entry).await
}

pub async fn delete_library_entry(
    state: &AppState,
    entry_id: Uuid,
    author: impl Into<Author<'_>>,
) -> Result<(), GatewayError> {
    let author = author.into();
    let entry = entry_or_invalid(state.storage.as_ref(), entry_id).await?;
    if !state.storage.delete_library_entry(entry.id).await? {
        return Err(GatewayError::Storage(StorageError::NotFound {
            entity: "surface library entry".into(),
            id: entry_id.to_string(),
        }));
    }
    state
        .storage
        .create_audit_event(NewAuditEvent {
            id: Uuid::new_v4().to_string(),
            session_id: None,
            entity_kind: "surface_library_entry".into(),
            entity_id: entry.id.to_string(),
            event_kind: "surface_library_entry_deleted".into(),
            summary: format!("library entry removed: {}", entry.name),
            metadata: author.signed(json!({
                "name": entry.name,
                "description": entry.description,
                "tags": entry.tags,
            })),
        })
        .await?;
    let _ = state
        .broadcast
        .send(ServerEvent::LibraryUpdated { entry_id: entry.id });
    Ok(())
}

/// A topic's default surfaces, in designation order.
pub async fn topic_defaults(
    state: &AppState,
    topic_id: Uuid,
) -> Result<LibraryListResponse, GatewayError> {
    let topic = state
        .topic_store
        .get(topic_id)
        .await?
        .ok_or(GatewayError::TopicNotFound { id: topic_id })?;
    let scopes = state.topic_store.list_scopes().await?;
    let entries = state
        .storage
        .list_topic_default_entries(topic.id)
        .await?
        .into_iter()
        .map(|entry| entry_summary(entry, &scopes))
        .collect();
    Ok(LibraryListResponse {
        entries,
        entries_not_shown: None,
    })
}

pub async fn add_topic_default(
    state: &AppState,
    topic_id: Uuid,
    request: TopicDefaultSurfaceRequest,
    author: impl Into<Author<'_>>,
) -> Result<LibraryListResponse, GatewayError> {
    let author = author.into();
    // The topic check first: a missing topic reports 404 before an unknown
    // entry reports a validation error.
    topic_defaults(state, topic_id).await?;
    let entry = entry_or_invalid(state.storage.as_ref(), request.library_entry_id).await?;
    state
        .storage
        .add_topic_default_entry(topic_id, entry.id)
        .await?;
    crate::service::topic::announce_topics_changed(state);
    state
        .storage
        .create_audit_event(NewAuditEvent {
            id: Uuid::new_v4().to_string(),
            session_id: None,
            entity_kind: "topic".into(),
            entity_id: topic_id.to_string(),
            event_kind: "default_surface_designated".into(),
            summary: format!(
                "library entry '{}' designated a default surface",
                entry.name
            ),
            metadata: author.signed(json!({
                "library_entry_id": entry.id,
                "name": entry.name,
            })),
        })
        .await?;
    topic_defaults(state, topic_id).await
}

pub async fn remove_topic_default(
    state: &AppState,
    topic_id: Uuid,
    entry_id: Uuid,
    author: impl Into<Author<'_>>,
) -> Result<(), GatewayError> {
    let author = author.into();
    topic_defaults(state, topic_id).await?;
    if !state
        .storage
        .remove_topic_default_entry(topic_id, entry_id)
        .await?
    {
        return Err(GatewayError::ValidationError(format!(
            "library entry {entry_id} is not a default surface of topic {topic_id}"
        )));
    }
    crate::service::topic::announce_topics_changed(state);
    state
        .storage
        .create_audit_event(NewAuditEvent {
            id: Uuid::new_v4().to_string(),
            session_id: None,
            entity_kind: "topic".into(),
            entity_id: topic_id.to_string(),
            event_kind: "default_surface_withdrawn".into(),
            summary: "a default surface was withdrawn".into(),
            metadata: author.signed(json!({
                "library_entry_id": entry_id,
            })),
        })
        .await?;
    Ok(())
}

/// Write a module's source — replace an existing instance's content, or
/// append a new instance when the request names none. `author` names who
/// made the change in the provenance record (an agent id, or "user" for the
/// web surface).
async fn surface_or_invalid(state: &AppState, surface_id: Uuid) -> Result<Surface, GatewayError> {
    state
        .storage
        .get_page(surface_id)
        .await?
        .ok_or_else(|| GatewayError::ValidationError(format!("no surface with id {surface_id}")))
}

/// The module, provided it sits on this surface: a module id reached through
/// another surface is not an address.
async fn module_on_surface(
    state: &AppState,
    surface: &Surface,
    module_id: Uuid,
) -> Result<SurfaceModule, GatewayError> {
    state
        .storage
        .get_surface_module(module_id)
        .await?
        .filter(|module| module.surface_id == surface.id)
        .ok_or_else(|| {
            GatewayError::ValidationError(format!(
                "no module {module_id} on surface {}",
                surface.id
            ))
        })
}

/// Rename a session's surface and record the title it replaces.
pub async fn rename_surface(
    state: &AppState,
    id: Uuid,
    request: RenameSurfaceRequest,
    author: impl Into<Author<'_>>,
) -> Result<SurfaceResponse, GatewayError> {
    let author = author.into();
    let surface = surface_or_invalid(state, id).await?;
    let title = request.title.trim();
    if title.is_empty() {
        return Err(GatewayError::ValidationError(
            "a surface needs a non-empty title".into(),
        ));
    }
    state
        .storage
        .rename_surface(
            id,
            title,
            NewAuditEvent {
                id: Uuid::new_v4().to_string(),
                session_id: Some(surface.session_id),
                entity_kind: "surface".into(),
                entity_id: id.to_string(),
                event_kind: "surface_renamed".into(),
                summary: format!("surface renamed: {title}"),
                metadata: author.signed(json!({"title": title,})),
            },
        )
        .await?
        .ok_or_else(|| {
            GatewayError::ValidationError("the surface disappeared during rename".into())
        })?;
    let _ = state.broadcast.send(ServerEvent::SurfaceUpdated {
        surface_id: id,
        module_id: None,
    });
    surface_response(state, id).await
}

/// Resolve a note without removing it from the surface's record.
pub async fn resolve_surface_annotation(
    state: &AppState,
    surface_id: Uuid,
    annotation_id: Uuid,
    author: impl Into<Author<'_>>,
) -> Result<SurfaceAnnotationView, GatewayError> {
    let author = author.into();
    let surface = surface_or_invalid(state, surface_id).await?;
    let prior = state
        .storage
        .get_surface_annotation(annotation_id)
        .await?
        .filter(|note| note.surface_id == surface_id)
        .ok_or_else(|| GatewayError::ValidationError("no such note on this surface".into()))?;
    module_on_surface(state, &surface, prior.module_id).await?;
    if state
        .storage
        .resolve_surface_annotation(
            annotation_id,
            NewAuditEvent {
                id: Uuid::new_v4().to_string(),
                session_id: Some(surface.session_id),
                entity_kind: "surface".into(),
                entity_id: surface_id.to_string(),
                event_kind: "surface_annotation_resolved".into(),
                summary: format!("note resolved on {}", surface.title),
                metadata: author
                    .signed(json!({"annotation_id": annotation_id, "module_id": prior.module_id,})),
            },
        )
        .await?
    {
        let current = state
            .storage
            .get_surface_annotation(annotation_id)
            .await?
            .ok_or_else(|| {
                GatewayError::ValidationError("the note disappeared during resolution".into())
            })?;
        let _ = state.broadcast.send(ServerEvent::SurfaceUpdated {
            surface_id,
            module_id: Some(prior.module_id),
        });
        return Ok(annotation_view(current));
    }
    if prior.resolved_at.is_none() {
        return Err(GatewayError::ValidationError(
            "the note changed during resolution; read it again".into(),
        ));
    }
    Ok(annotation_view(prior))
}

pub async fn rename_surface_handler(
    State(state): State<AppState>,
    caller: RouteCaller,
    Path(id): Path<Uuid>,
    Json(request): Json<RenameSurfaceRequest>,
) -> Result<Json<SurfaceResponse>, ApiError> {
    Ok(Json(rename_surface(&state, id, request, &caller).await?))
}

pub async fn resolve_surface_annotation_handler(
    State(state): State<AppState>,
    caller: RouteCaller,
    Path((surface_id, annotation_id)): Path<(Uuid, Uuid)>,
) -> Result<Json<SurfaceAnnotationView>, ApiError> {
    Ok(Json(
        resolve_surface_annotation(&state, surface_id, annotation_id, &caller).await?,
    ))
}

/// Write a module: append a new instance, or replace an existing one's source
/// against the revision the writer read. A replace whose revision has moved
/// on lands nothing and answers with the module as it now stands — the
/// writer's next write, naming the current revision, is the deliberate act of
/// replacing what it has now seen.
pub async fn write_surface_module(
    state: &AppState,
    surface_id: Uuid,
    request: WriteSurfaceModuleRequest,
    author: impl Into<Author<'_>>,
    delivery: Option<ModuleDelivery>,
) -> Result<WriteSurfaceModuleResponse, GatewayError> {
    let author = author.into();
    let surface = surface_or_invalid(state, surface_id).await?;

    let (module, prior_source) = match request.module_id {
        Some(module_id) => {
            let existing = module_on_surface(state, &surface, module_id).await?;
            let expected_revision = request.expected_revision.ok_or_else(|| {
                GatewayError::ValidationError(
                    "expected_revision is required when replacing a module: pass the revision \
                     you read, so a change made since then is not written over unseen"
                        .into(),
                )
            })?;
            let outcome = state
                .storage
                .replace_surface_module_source(
                    existing.id,
                    expected_revision,
                    &request.source,
                    delivery,
                )
                .await?
                .ok_or_else(|| {
                    GatewayError::ValidationError(format!(
                        "module {module_id} disappeared during the write"
                    ))
                })?;
            match outcome {
                ModuleSourceReplacement::Replaced(updated) => (updated, Some(existing.source)),
                ModuleSourceReplacement::Stale(current) => {
                    // Nothing landed, so nothing is recorded or signalled: the
                    // refusal is the writer's to act on.
                    return stale_module(state, current).await;
                }
            }
        }
        None => {
            let kind = request.kind.as_deref().unwrap_or("document");
            if !MODULE_KINDS.contains(&kind) {
                return Err(GatewayError::ValidationError(format!(
                    "unknown module kind '{kind}' — known kinds: {}",
                    MODULE_KINDS.join(", ")
                )));
            }
            let created = state
                .storage
                .append_surface_module(surface.id, kind, &request.source, delivery)
                .await?;
            (created, None)
        }
    };

    // Provenance: who changed what, with the displaced content retained —
    // the surface row holds only current truth, so the trail is where a
    // superseded source survives. Recording failure propagates AFTER the
    // mutation landed — a loud applied-but-unrecorded error, the platform's
    // decided posture (see record_config_change) — never a success report
    // on an unrecorded change, and never a second buffered record.
    state
        .storage
        .create_audit_event(NewAuditEvent {
            id: Uuid::new_v4().to_string(),
            session_id: Some(surface.session_id),
            entity_kind: "surface".into(),
            entity_id: surface.id.to_string(),
            event_kind: "surface_module_written".into(),
            summary: format!("module written on surface: {}", surface.title),
            metadata: author.signed(json!({
                "module_id": module.id,
                "kind": module.kind,
                "delivery": module.delivery,
                "prior_source": prior_source,
                "new_source": request.source,
            })),
        })
        .await?;

    // The live signal: open surfaces refetch the surface. Content rides the
    // fetch, not the event.
    let _ = state.broadcast.send(ServerEvent::SurfaceUpdated {
        surface_id: surface.id,
        module_id: Some(module.id),
    });

    let annotations = annotations_of(state, surface.id, module.id).await?;
    Ok(WriteSurfaceModuleResponse::Written {
        module: module_view(module, annotations),
    })
}

pub(crate) async fn stale_module(
    state: &AppState,
    current: SurfaceModule,
) -> Result<WriteSurfaceModuleResponse, GatewayError> {
    let annotations = annotations_of(state, current.surface_id, current.id).await?;
    Ok(WriteSurfaceModuleResponse::Stale {
        current: module_view(current, annotations),
    })
}

async fn annotations_of(
    state: &AppState,
    surface_id: Uuid,
    module_id: Uuid,
) -> Result<Vec<SurfaceAnnotationView>, GatewayError> {
    Ok(state
        .storage
        .list_surface_annotations(surface_id)
        .await?
        .into_iter()
        .filter(|annotation| annotation.module_id == module_id)
        .map(annotation_view)
        .collect())
}

/// Remove a module from a surface, and the notes hung on it. The removed
/// source and notes survive in the surface's provenance trail, which is where
/// a reader learns what the deletion took.
pub async fn delete_surface_module(
    state: &AppState,
    surface_id: Uuid,
    module_id: Uuid,
    author: impl Into<Author<'_>>,
) -> Result<DeleteSurfaceModuleResponse, GatewayError> {
    let author = author.into();
    let surface = surface_or_invalid(state, surface_id).await?;
    module_on_surface(state, &surface, module_id).await?;
    // The event holds the whole of what went: it is what the module is put
    // back from, so neither lands without the other.
    let signature = author.signed(json!({ "module_id": module_id }));
    let mut event = surface_event(&surface, "surface_module_deleted", "module removed from");
    let removed = state
        .storage
        .remove_surface_module(
            module_id,
            Box::new(move |removed| {
                event.metadata = json!(removed);
                if let (Some(metadata), Value::Object(signature)) =
                    (event.metadata.as_object_mut(), signature)
                {
                    metadata.extend(signature);
                }
                event
            }),
        )
        .await?
        .ok_or_else(|| {
            GatewayError::ValidationError(format!(
                "module {module_id} disappeared during the removal"
            ))
        })?;

    let _ = state.broadcast.send(ServerEvent::SurfaceUpdated {
        surface_id: surface.id,
        module_id: Some(module_id),
    });
    Ok(DeleteSurfaceModuleResponse {
        deleted: true,
        annotations_removed: removed.annotations.len() as u32,
    })
}

/// An event of `surface`'s history, `did` saying what was done to it; its
/// metadata is the caller's to fill in.
fn surface_event(surface: &swage_storage::Surface, event_kind: &str, did: &str) -> NewAuditEvent {
    NewAuditEvent {
        id: Uuid::new_v4().to_string(),
        session_id: Some(surface.session_id),
        entity_kind: "surface".into(),
        entity_id: surface.id.to_string(),
        event_kind: event_kind.into(),
        summary: format!("{did} surface: {}", surface.title),
        metadata: Value::Null,
    }
}

/// Put a removed module back where it was, with the notes that were on it,
/// and answer with the surface as it then stands. Asked again, it changes
/// nothing.
pub async fn restore_surface_module(
    state: &AppState,
    surface_id: Uuid,
    module_id: Uuid,
    author: impl Into<Author<'_>>,
) -> Result<SurfaceResponse, GatewayError> {
    let author = author.into();
    let surface = surface_or_invalid(state, surface_id).await?;
    let event = NewAuditEvent {
        metadata: author.signed(json!({ "module_id": module_id })),
        ..surface_event(&surface, "surface_module_restored", "module put back on")
    };
    state
        .storage
        .restore_surface_module(surface_id, module_id, event)
        .await?
        .ok_or_else(|| {
            GatewayError::ValidationError(
                "this surface's history holds no removed module with that id to put back".into(),
            )
        })?;
    let _ = state.broadcast.send(ServerEvent::SurfaceUpdated {
        surface_id,
        module_id: Some(module_id),
    });
    surface_response(state, surface_id).await
}

/// Put a removed note back on its module as it was. Asked again, it changes
/// nothing.
pub async fn restore_surface_annotation(
    state: &AppState,
    surface_id: Uuid,
    annotation_id: Uuid,
    author: impl Into<Author<'_>>,
) -> Result<SurfaceAnnotationView, GatewayError> {
    let author = author.into();
    let surface = surface_or_invalid(state, surface_id).await?;
    let event = NewAuditEvent {
        metadata: author.signed(json!({ "annotation_id": annotation_id })),
        ..surface_event(&surface, "surface_annotation_restored", "note put back on")
    };
    let restored = state
        .storage
        .restore_surface_annotation(surface_id, annotation_id, event)
        .await?
        .ok_or_else(|| {
            GatewayError::ValidationError(
                "the note cannot be put back: the module it was on is no longer on this surface, \
                 or the surface's history holds no such note"
                    .into(),
            )
        })?;
    let _ = state.broadcast.send(ServerEvent::SurfaceUpdated {
        surface_id,
        module_id: Some(restored.module_id),
    });
    Ok(annotation_view(restored))
}

/// Place a module at a position among its surface's modules — 0 first, past
/// the end last — and answer with the surface in its new order.
pub async fn move_surface_module(
    state: &AppState,
    surface_id: Uuid,
    module_id: Uuid,
    request: MoveSurfaceModuleRequest,
    author: impl Into<Author<'_>>,
) -> Result<SurfaceResponse, GatewayError> {
    let author = author.into();
    let surface = surface_or_invalid(state, surface_id).await?;
    let existing = module_on_surface(state, &surface, module_id).await?;
    let order = state
        .storage
        .move_surface_module(module_id, request.position)
        .await?
        .ok_or_else(|| {
            GatewayError::ValidationError(format!("module {module_id} disappeared during the move"))
        })?;
    let to = order
        .iter()
        .position(|module| module.id == module_id)
        .expect("the moved module is in its surface's order") as i32;

    state
        .storage
        .create_audit_event(NewAuditEvent {
            id: Uuid::new_v4().to_string(),
            session_id: Some(surface.session_id),
            entity_kind: "surface".into(),
            entity_id: surface.id.to_string(),
            event_kind: "surface_module_moved".into(),
            summary: format!("module moved on surface: {}", surface.title),
            metadata: author.signed(json!({
                "module_id": module_id,
                "from": existing.position,
                "to": to,
            })),
        })
        .await?;

    let _ = state.broadcast.send(ServerEvent::SurfaceUpdated {
        surface_id: surface.id,
        module_id: Some(module_id),
    });
    surface_response(state, surface.id).await
}

/// Leave a note on one of a surface's modules. `author` names who left it in the
/// provenance record (an agent id, or "user" for the web surface).
///
/// A note carries no authority: it is one party's words recorded against a
/// stable id, and nothing keys any permission off it.
pub async fn create_surface_annotation(
    state: &AppState,
    surface_id: Uuid,
    request: CreateSurfaceAnnotationRequest,
    author: impl Into<Author<'_>>,
) -> Result<SurfaceAnnotationView, GatewayError> {
    let author = author.into();
    let surface =
        state.storage.get_page(surface_id).await?.ok_or_else(|| {
            GatewayError::ValidationError(format!("no surface with id {surface_id}"))
        })?;
    let body = request.body.trim();
    if body.is_empty() {
        return Err(GatewayError::ValidationError(
            "an annotation needs a non-empty body".into(),
        ));
    }
    // The anchor must be real and must be on this surface: a note addressed to
    // another surface's module would name a location neither party can see.
    let module_id = request.module_id;
    state
        .storage
        .get_surface_module(module_id)
        .await?
        .filter(|module| module.surface_id == surface.id)
        .ok_or_else(|| {
            GatewayError::ValidationError(format!("no module {module_id} on surface {surface_id}"))
        })?;
    let tags: Vec<String> = request
        .tags
        .iter()
        .map(|tag| tag.trim().to_string())
        .filter(|tag| !tag.is_empty())
        .collect();

    let annotation = state
        .storage
        .create_surface_annotation(NewSurfaceAnnotation {
            surface_id: surface.id,
            module_id,
            body: body.to_string(),
            tags,
            author: author.name.to_string(),
        })
        .await?;

    record_annotation_change(
        state,
        &surface.title,
        surface.id,
        Some(surface.session_id),
        &annotation,
        "surface_annotation_created",
        None,
        author,
    )
    .await?;

    let _ = state.broadcast.send(ServerEvent::SurfaceUpdated {
        surface_id: surface.id,
        module_id: Some(annotation.module_id),
    });

    Ok(annotation_view(annotation))
}

/// Replace an annotation's body and tags. The displaced text survives in the
/// provenance trail, which is the whole of the history — there is no version
/// row and no undo.
pub async fn update_surface_annotation(
    state: &AppState,
    annotation_id: Uuid,
    request: UpdateSurfaceAnnotationRequest,
    author: impl Into<Author<'_>>,
) -> Result<SurfaceAnnotationView, GatewayError> {
    let author = author.into();
    let existing = state
        .storage
        .get_surface_annotation(annotation_id)
        .await?
        .ok_or_else(|| {
            GatewayError::ValidationError(format!("no annotation with id {annotation_id}"))
        })?;
    let body = request.body.trim();
    if body.is_empty() {
        return Err(GatewayError::ValidationError(
            "an annotation needs a non-empty body".into(),
        ));
    }
    let tags: Vec<String> = request
        .tags
        .iter()
        .map(|tag| tag.trim().to_string())
        .filter(|tag| !tag.is_empty())
        .collect();

    state
        .storage
        .update_surface_annotation(existing.id, body, &tags, author.name)
        .await?;
    // Read the row back rather than patching a copy: the store stamped
    // updated_at, and the view must carry the stored truth.
    let updated = state
        .storage
        .get_surface_annotation(existing.id)
        .await?
        .ok_or_else(|| {
            GatewayError::ValidationError(format!(
                "annotation {annotation_id} disappeared during the write"
            ))
        })?;

    let surface = state.storage.get_page(updated.surface_id).await?;
    let (title, session_id) = surface
        .map(|surface| (surface.title, Some(surface.session_id)))
        .unwrap_or_default();
    record_annotation_change(
        state,
        &title,
        updated.surface_id,
        session_id,
        &updated,
        "surface_annotation_updated",
        Some(&existing),
        author,
    )
    .await?;

    let _ = state.broadcast.send(ServerEvent::SurfaceUpdated {
        surface_id: updated.surface_id,
        module_id: Some(updated.module_id),
    });

    Ok(annotation_view(updated))
}

/// Remove an annotation. Undo restores the note from the deletion event.
pub async fn delete_surface_annotation(
    state: &AppState,
    annotation_id: Uuid,
    author: impl Into<Author<'_>>,
) -> Result<(), GatewayError> {
    let author = author.into();
    let existing = state
        .storage
        .get_surface_annotation(annotation_id)
        .await?
        .ok_or_else(|| {
            GatewayError::Storage(StorageError::NotFound {
                entity: "surface annotation".into(),
                id: annotation_id.to_string(),
            })
        })?;
    delete_surface_annotation_after_read(state, annotation_id, existing, author).await
}

/// Finish an annotation deletion after its caller has read the note. The
/// storage operation remains the authority for a race with another deleter:
/// its zero-row result is the typed not-found response, not a second audit.
async fn delete_surface_annotation_after_read(
    state: &AppState,
    annotation_id: Uuid,
    existing: SurfaceAnnotation,
    author: Author<'_>,
) -> Result<(), GatewayError> {
    let surface = state.storage.get_page(existing.surface_id).await?;
    let (title, session_id) = surface
        .map(|surface| (surface.title, Some(surface.session_id)))
        .unwrap_or_default();
    let audit_event = annotation_change_event(
        &title,
        existing.surface_id,
        session_id,
        &existing,
        "surface_annotation_deleted",
        None,
        None,
        author,
    );
    if !state
        .storage
        .delete_surface_annotation_with_audit(annotation_id, audit_event)
        .await?
    {
        return Err(GatewayError::Storage(StorageError::NotFound {
            entity: "surface annotation".into(),
            id: annotation_id.to_string(),
        }));
    }

    let _ = state.broadcast.send(ServerEvent::SurfaceUpdated {
        surface_id: existing.surface_id,
        module_id: Some(existing.module_id),
    });
    Ok(())
}

/// Provenance for an annotation mutation: who changed what, with the
/// displaced body and tags retained — the row holds only current truth, so
/// the trail is where a superseded note survives. Recording failure
/// propagates AFTER the mutation landed, matching write_surface_module: a loud
/// applied-but-unrecorded error, never a success report on an unrecorded
/// change.
#[allow(clippy::too_many_arguments)]
async fn record_annotation_change(
    state: &AppState,
    surface_title: &str,
    surface_id: Uuid,
    surface_session_id: Option<Uuid>,
    annotation: &SurfaceAnnotation,
    event_kind: &str,
    prior: Option<&SurfaceAnnotation>,
    author: Author<'_>,
) -> Result<(), GatewayError> {
    state
        .storage
        .create_audit_event(annotation_change_event(
            surface_title,
            surface_id,
            surface_session_id,
            annotation,
            event_kind,
            prior,
            Some(annotation),
            author,
        ))
        .await?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn annotation_change_event(
    surface_title: &str,
    surface_id: Uuid,
    surface_session_id: Option<Uuid>,
    annotation: &SurfaceAnnotation,
    event_kind: &str,
    prior: Option<&SurfaceAnnotation>,
    current: Option<&SurfaceAnnotation>,
    author: Author<'_>,
) -> NewAuditEvent {
    NewAuditEvent {
        id: Uuid::new_v4().to_string(),
        // The surface's session: the write was made in it, whether by the
        // session's agent or the person at its view.
        session_id: surface_session_id,
        entity_kind: "surface".into(),
        entity_id: surface_id.to_string(),
        event_kind: event_kind.into(),
        summary: format!("annotation change on surface: {surface_title}"),
        metadata: author.signed(json!({
            "annotation_id": annotation.id,
            "module_id": annotation.module_id,
            "annotation_author": annotation.author,
            "prior_body": prior.map(|prior| prior.body.clone()),
            "prior_tags": prior.map(|prior| prior.tags.clone()),
            "new_body": current.map(|current| current.body.clone()),
            "new_tags": current.map(|current| current.tags.clone()),
        })),
    }
}

pub async fn surface_response(
    state: &AppState,
    surface_id: Uuid,
) -> Result<SurfaceResponse, GatewayError> {
    let surface =
        state.storage.get_page(surface_id).await?.ok_or_else(|| {
            GatewayError::ValidationError(format!("no surface with id {surface_id}"))
        })?;
    let modules = state.storage.list_surface_modules(surface.id).await?;
    let annotations = state.storage.list_surface_annotations(surface.id).await?;
    // Each note travels with the module it hangs on, so the reader finds it
    // where the location is rather than having to match ids by hand.
    Ok(SurfaceResponse {
        shape_only: surface.shape_only,
        id: surface.id,
        session_id: surface.session_id,
        title: surface.title,
        created_at: surface.created_at,
        updated_at: surface.updated_at,
        modules: modules
            .into_iter()
            .map(|module| {
                let hung_here = annotations
                    .iter()
                    .filter(|annotation| annotation.module_id == module.id)
                    .cloned()
                    .map(annotation_view)
                    .collect();
                module_view(module, hung_here)
            })
            .collect(),
        library_entry_id: surface.library_entry_id,
        seeded_from_name: surface.seeded_from_name,
        seeded_at: surface.seeded_at,
    })
}

fn module_view(
    module: SurfaceModule,
    annotations: Vec<SurfaceAnnotationView>,
) -> SurfaceModuleView {
    SurfaceModuleView {
        id: module.id,
        kind: module.kind,
        position: module.position,
        source: module.source,
        revision: module.revision,
        updated_at: module.updated_at,
        delivery: module.delivery,
        annotations,
    }
}

fn annotation_view(annotation: SurfaceAnnotation) -> SurfaceAnnotationView {
    SurfaceAnnotationView {
        resolved_at: annotation.resolved_at,
        id: annotation.id,
        module_id: annotation.module_id,
        body: annotation.body,
        tags: annotation.tags,
        author: annotation.author,
        edited_by: annotation.edited_by,
        created_at: annotation.created_at,
        updated_at: annotation.updated_at,
    }
}

// ---------------------------------------------------------------------------
// HTTP handlers
// ---------------------------------------------------------------------------

pub async fn list_surfaces_handler(
    State(state): State<AppState>,
    Path(session_id): Path<Uuid>,
) -> Result<Json<SurfaceListResponse>, ApiError> {
    session_or_not_found(state.storage.as_ref(), session_id).await?;
    let surfaces = state
        .storage
        .list_surfaces_by_session(session_id)
        .await
        .map_err(|error| ApiError::internal(error.to_string()))?;
    Ok(Json(SurfaceListResponse {
        surfaces: surfaces
            .into_iter()
            .map(|surface| SurfaceSummary {
                id: surface.id,
                title: surface.title,
                updated_at: surface.updated_at,
            })
            .collect(),
    }))
}

pub async fn create_surface_handler(
    State(state): State<AppState>,
    caller: RouteCaller,
    Path(session_id): Path<Uuid>,
    Json(request): Json<CreateSurfaceRequest>,
) -> Result<Json<SurfaceResponse>, ApiError> {
    Ok(Json(
        create_surface(&state, session_id, request, &caller).await?,
    ))
}

pub async fn get_surface_handler(
    State(state): State<AppState>,
    Path(surface_id): Path<Uuid>,
) -> Result<Json<SurfaceResponse>, ApiError> {
    Ok(Json(surface_response(&state, surface_id).await?))
}

pub async fn write_surface_module_handler(
    State(state): State<AppState>,
    caller: RouteCaller,
    Path(surface_id): Path<Uuid>,
    Json(request): Json<WriteSurfaceModuleRequest>,
) -> Result<Json<WriteSurfaceModuleResponse>, ApiError> {
    Ok(Json(
        write_surface_module(&state, surface_id, request, &caller, None).await?,
    ))
}

pub async fn delete_surface_module_handler(
    State(state): State<AppState>,
    caller: RouteCaller,
    Path((surface_id, module_id)): Path<(Uuid, Uuid)>,
) -> Result<Json<DeleteSurfaceModuleResponse>, ApiError> {
    Ok(Json(
        delete_surface_module(&state, surface_id, module_id, &caller).await?,
    ))
}

pub async fn restore_surface_module_handler(
    State(state): State<AppState>,
    caller: RouteCaller,
    Path((surface_id, module_id)): Path<(Uuid, Uuid)>,
) -> Result<Json<SurfaceResponse>, ApiError> {
    Ok(Json(
        restore_surface_module(&state, surface_id, module_id, &caller).await?,
    ))
}

pub async fn restore_surface_annotation_handler(
    State(state): State<AppState>,
    caller: RouteCaller,
    Path((surface_id, annotation_id)): Path<(Uuid, Uuid)>,
) -> Result<Json<SurfaceAnnotationView>, ApiError> {
    Ok(Json(
        restore_surface_annotation(&state, surface_id, annotation_id, &caller).await?,
    ))
}

pub async fn move_surface_module_handler(
    State(state): State<AppState>,
    caller: RouteCaller,
    Path((surface_id, module_id)): Path<(Uuid, Uuid)>,
    Json(request): Json<MoveSurfaceModuleRequest>,
) -> Result<Json<SurfaceResponse>, ApiError> {
    Ok(Json(
        move_surface_module(&state, surface_id, module_id, request, &caller).await?,
    ))
}

pub async fn create_surface_annotation_handler(
    State(state): State<AppState>,
    caller: RouteCaller,
    Path(surface_id): Path<Uuid>,
    Json(request): Json<CreateSurfaceAnnotationRequest>,
) -> Result<Json<SurfaceAnnotationView>, ApiError> {
    Ok(Json(
        create_surface_annotation(&state, surface_id, request, &caller).await?,
    ))
}

pub async fn update_surface_annotation_handler(
    State(state): State<AppState>,
    caller: RouteCaller,
    Path(annotation_id): Path<Uuid>,
    Json(request): Json<UpdateSurfaceAnnotationRequest>,
) -> Result<Json<SurfaceAnnotationView>, ApiError> {
    Ok(Json(
        update_surface_annotation(&state, annotation_id, request, &caller).await?,
    ))
}

pub async fn delete_surface_annotation_handler(
    State(state): State<AppState>,
    caller: RouteCaller,
    Path(annotation_id): Path<Uuid>,
) -> Result<Json<DeleteSurfaceAnnotationResponse>, ApiError> {
    delete_surface_annotation(&state, annotation_id, &caller).await?;
    Ok(Json(DeleteSurfaceAnnotationResponse { deleted: true }))
}

pub async fn save_surface_to_library_handler(
    State(state): State<AppState>,
    caller: RouteCaller,
    Path(surface_id): Path<Uuid>,
    Json(request): Json<SaveSurfaceToLibraryRequest>,
) -> Result<Json<LibraryEntryResponse>, ApiError> {
    Ok(Json(
        save_surface_to_library(&state, surface_id, request, &caller).await?,
    ))
}

/// Query parameters for the library catalogue.
#[derive(Debug, Default, Deserialize)]
pub struct LibraryQuery {
    /// Narrow to entries carrying this tag.
    pub tag: Option<String>,
}

pub async fn list_library_handler(
    State(state): State<AppState>,
    caller: RouteCaller,
    Query(query): Query<LibraryQuery>,
) -> Result<Json<LibraryListResponse>, ApiError> {
    let topic_id = match caller.session_id() {
        Some(id) => Some(
            session_or_not_found(state.storage.as_ref(), id)
                .await?
                .topic_id,
        ),
        None => None,
    };
    let (catalogue, _) = library_catalogue(&state, query.tag.as_deref(), topic_id).await?;
    Ok(Json(catalogue))
}

pub async fn get_library_entry_handler(
    State(state): State<AppState>,
    Path(entry_id): Path<Uuid>,
) -> Result<Json<LibraryEntryResponse>, ApiError> {
    Ok(Json(library_entry_response(&state, entry_id).await?))
}

pub async fn update_library_entry_handler(
    State(state): State<AppState>,
    caller: RouteCaller,
    Path(entry_id): Path<Uuid>,
    Json(request): Json<UpdateLibraryEntryRequest>,
) -> Result<Json<LibraryEntryResponse>, ApiError> {
    Ok(Json(
        update_library_entry(&state, entry_id, request, &caller).await?,
    ))
}

pub async fn delete_library_entry_handler(
    State(state): State<AppState>,
    caller: RouteCaller,
    Path(entry_id): Path<Uuid>,
) -> Result<axum::http::StatusCode, ApiError> {
    delete_library_entry(&state, entry_id, &caller).await?;
    Ok(axum::http::StatusCode::NO_CONTENT)
}

pub async fn list_topic_default_surfaces_handler(
    State(state): State<AppState>,
    Path(topic_id): Path<Uuid>,
) -> Result<Json<LibraryListResponse>, ApiError> {
    Ok(Json(topic_defaults(&state, topic_id).await?))
}

pub async fn add_topic_default_surface_handler(
    State(state): State<AppState>,
    caller: RouteCaller,
    Path(topic_id): Path<Uuid>,
    Json(request): Json<TopicDefaultSurfaceRequest>,
) -> Result<Json<LibraryListResponse>, ApiError> {
    Ok(Json(
        add_topic_default(&state, topic_id, request, &caller).await?,
    ))
}

pub async fn remove_topic_default_surface_handler(
    State(state): State<AppState>,
    caller: RouteCaller,
    Path((topic_id, entry_id)): Path<(Uuid, Uuid)>,
) -> Result<axum::http::StatusCode, ApiError> {
    remove_topic_default(&state, topic_id, entry_id, &caller).await?;
    Ok(axum::http::StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use swage_storage::{
        AuditStore, NewSession, NewTopic, SessionOrigin, SessionStore, SqliteStorage, Storage,
        SurfaceAnnotationStore, SurfaceStore, TopicStore,
    };

    use super::*;

    async fn session_in(storage: &SqliteStorage, topic_id: Uuid) -> Uuid {
        storage
            .create_session(NewSession {
                ..swage_storage::fixtures::new_session(topic_id)
            })
            .await
            .unwrap()
            .id
    }

    /// A surface with one module, and a second surface with its own module — the
    /// second is what a cross-surface anchor would wrongly reach.
    async fn seeded() -> (AppState, Arc<SqliteStorage>, Uuid, Uuid, Uuid) {
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let topic = TopicStore::create(
            storage.as_ref(),
            NewTopic {
                name: "p".into(),
                slug: "p".into(),
            },
        )
        .await
        .unwrap();
        let session = session_in(&storage, topic.id).await;
        let state = crate::test_support::state(Arc::clone(&storage));
        let surface = create_surface(
            &state,
            session,
            CreateSurfaceRequest {
                title: "Planning".into(),
                library_entry_id: None,
            },
            "user",
        )
        .await
        .unwrap();
        let module = appended(
            write_surface_module(
                &state,
                surface.id,
                WriteSurfaceModuleRequest {
                    module_id: None,
                    kind: None,
                    source: "# Draft".into(),
                    expected_revision: None,
                },
                "user",
                None,
            )
            .await
            .unwrap(),
        );
        let other = create_surface(
            &state,
            session,
            CreateSurfaceRequest {
                title: "Elsewhere".into(),
                library_entry_id: None,
            },
            "user",
        )
        .await
        .unwrap();
        let other_module = appended(
            write_surface_module(
                &state,
                other.id,
                WriteSurfaceModuleRequest {
                    module_id: None,
                    kind: None,
                    source: "# Other".into(),
                    expected_revision: None,
                },
                "user",
                None,
            )
            .await
            .unwrap(),
        );
        (state, storage, surface.id, module.id, other_module.id)
    }

    /// The module a write landed; an append never comes back stale.
    fn appended(response: WriteSurfaceModuleResponse) -> SurfaceModuleView {
        match response {
            WriteSurfaceModuleResponse::Written { module } => module,
            WriteSurfaceModuleResponse::Stale { .. } => panic!("an append is never stale"),
        }
    }

    fn replace(module_id: Uuid, revision: i64, source: &str) -> WriteSurfaceModuleRequest {
        WriteSurfaceModuleRequest {
            module_id: Some(module_id),
            kind: None,
            source: source.into(),
            expected_revision: Some(revision),
        }
    }

    async fn sources_in_order(state: &AppState, surface_id: Uuid) -> Vec<(String, i32)> {
        surface_response(state, surface_id)
            .await
            .unwrap()
            .modules
            .into_iter()
            .map(|module| (module.source, module.position))
            .collect()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_save_against_a_moved_on_revision_lands_nothing_and_shows_the_newer_source() {
        let (state, storage, surface_id, module_id, _) = seeded().await;
        let mut events = state.broadcast.subscribe();

        // The agent read the module at revision 0 and replaced it.
        let landed = write_surface_module(
            &state,
            surface_id,
            replace(module_id, 0, "# Agent's"),
            "gateway",
            None,
        )
        .await
        .unwrap();
        let WriteSurfaceModuleResponse::Written { module } = landed else {
            panic!("the first replace lands");
        };
        assert_eq!(module.revision, 1);
        let _signal = events.recv().await.expect("a landed write signals");
        let trail_before = storage.list_audit_events().await.unwrap().len();

        // The person's editor, opened at revision 0, saves after that.
        let refused = write_surface_module(
            &state,
            surface_id,
            replace(module_id, 0, "# Person's"),
            "user",
            None,
        )
        .await
        .unwrap();
        let WriteSurfaceModuleResponse::Stale { current } = refused else {
            panic!("a save over a changed module is refused");
        };
        assert_eq!(
            current.source, "# Agent's",
            "the saver is shown what it had not seen"
        );
        assert_eq!(current.revision, 1);
        let stored = storage
            .get_surface_module(module_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.source, "# Agent's", "nothing landed");
        assert_eq!(
            storage.list_audit_events().await.unwrap().len(),
            trail_before,
            "a refused save is not a write: nothing is recorded"
        );
        assert!(
            events.try_recv().is_err(),
            "nothing changed, so nothing is signalled"
        );

        // Replacing what it has now seen is a second, deliberate act.
        let deliberate = write_surface_module(
            &state,
            surface_id,
            replace(module_id, current.revision, "# Person's, knowingly"),
            "user",
            None,
        )
        .await
        .unwrap();
        assert!(matches!(
            deliberate,
            WriteSurfaceModuleResponse::Written { .. }
        ));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_replace_without_the_revision_it_read_is_refused_before_anything_lands() {
        let (state, storage, surface_id, module_id, _) = seeded().await;
        let error = write_surface_module(
            &state,
            surface_id,
            WriteSurfaceModuleRequest {
                module_id: Some(module_id),
                kind: None,
                source: "# Blind".into(),
                expected_revision: None,
            },
            "gateway",
            None,
        )
        .await
        .unwrap_err();
        assert!(
            error.to_string().contains("expected_revision"),
            "the refusal names what is missing: {error}"
        );
        let stored = storage
            .get_surface_module(module_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.source, "# Draft");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn removing_a_module_takes_its_notes_into_the_trail_and_signals_the_surface() {
        let (state, storage, surface_id, module_id, _) = seeded().await;
        create_surface_annotation(
            &state,
            surface_id,
            annotation(module_id, "move this up"),
            "user",
        )
        .await
        .unwrap();
        let mut events = state.broadcast.subscribe();

        let response = delete_surface_module(&state, surface_id, module_id, "gateway")
            .await
            .unwrap();
        assert!(response.deleted);
        assert_eq!(
            response.annotations_removed, 1,
            "the answer says what went with the module"
        );

        assert!(
            surface_response(&state, surface_id)
                .await
                .unwrap()
                .modules
                .is_empty(),
            "the surface no longer carries the module"
        );
        let events_recorded = storage.list_audit_events().await.unwrap();
        let recorded = events_recorded
            .iter()
            .find(|event| event.event_kind == "surface_module_deleted")
            .expect("the removal is in the surface's trail");
        assert_eq!(
            recorded.metadata["source"], "# Draft",
            "the removed source survives in the trail"
        );
        assert_eq!(recorded.metadata["annotations"][0]["body"], "move this up");
        assert_eq!(recorded.metadata["author"], "gateway");

        match events.recv().await.expect("the removal signals") {
            ServerEvent::SurfaceUpdated {
                surface_id: signalled,
                module_id: Some(named),
            } => {
                assert_eq!(signalled, surface_id);
                assert_eq!(named, module_id);
            }
            other => panic!("expected a surface_updated signal, got {other:?}"),
        }
    }

    /// A removed module is put back as it was: in its place, with its own id,
    /// revision and delivery, and with each note its author's. Asking twice
    /// puts back one.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_removed_module_is_put_back_whole_and_in_its_place() {
        let (state, storage, surface_id, first, _) = seeded().await;
        let append = async |source: &str| {
            let written = write_surface_module(
                &state,
                surface_id,
                WriteSurfaceModuleRequest {
                    module_id: None,
                    kind: None,
                    source: source.into(),
                    expected_revision: None,
                },
                "gateway",
                Some(ModuleDelivery::Turn {
                    turn_id: Uuid::new_v4(),
                    delivered_at: chrono::Utc::now(),
                }),
            )
            .await
            .unwrap();
            appended(written).id
        };
        let middle = append("# Middle").await;
        let last = append("# Last").await;
        let kept = create_surface_annotation(
            &state,
            surface_id,
            annotation(middle, "by the agent"),
            "gateway",
        )
        .await
        .unwrap();
        let resolved =
            create_surface_annotation(&state, surface_id, annotation(middle, "done"), "user")
                .await
                .unwrap();
        resolve_surface_annotation(&state, surface_id, resolved.id, "user")
            .await
            .unwrap();
        let as_seen = async || {
            serde_json::to_value(surface_response(&state, surface_id).await.unwrap().modules)
                .unwrap()
        };
        let before = as_seen().await;

        delete_surface_module(&state, surface_id, middle, "user")
            .await
            .unwrap();
        // What was moved since stays where it was put.
        move_surface_module(
            &state,
            surface_id,
            last,
            MoveSurfaceModuleRequest { position: 0 },
            "gateway",
        )
        .await
        .unwrap();
        let restored = restore_surface_module(&state, surface_id, middle, "user")
            .await
            .unwrap();
        assert_eq!(
            restored
                .modules
                .iter()
                .map(|module| module.id)
                .collect::<Vec<_>>(),
            [middle, last, first],
            "it goes back before the module it stood before"
        );
        move_surface_module(
            &state,
            surface_id,
            last,
            MoveSurfaceModuleRequest { position: 2 },
            "gateway",
        )
        .await
        .unwrap();
        move_surface_module(
            &state,
            surface_id,
            first,
            MoveSurfaceModuleRequest { position: 0 },
            "gateway",
        )
        .await
        .unwrap();
        assert_eq!(as_seen().await, before, "notes, revision and delivery too");
        assert!(before.to_string().contains(&kept.id.to_string()));

        restore_surface_module(&state, surface_id, middle, "user")
            .await
            .unwrap();
        assert_eq!(as_seen().await, before, "asked again, nothing changes");
        let recorded = storage.list_audit_events().await.unwrap();
        let restorations: Vec<_> = recorded
            .iter()
            .filter(|event| event.event_kind == "surface_module_restored")
            .collect();
        assert_eq!(restorations.len(), 1);
        assert_eq!(restorations[0].metadata["author"], "user");
        assert!(
            restore_surface_module(&state, surface_id, Uuid::new_v4(), "user")
                .await
                .is_err()
        );
    }

    /// A removed note goes back on its module in its author's name, and not
    /// where the module itself has gone.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_removed_note_is_put_back_while_its_module_is_there() {
        let (state, _, surface_id, module_id, _) = seeded().await;
        let note = create_surface_annotation(
            &state,
            surface_id,
            annotation(module_id, "check this figure"),
            "gateway",
        )
        .await
        .unwrap();
        delete_surface_annotation(&state, note.id, "user")
            .await
            .unwrap();
        let restored = restore_surface_annotation(&state, surface_id, note.id, "user")
            .await
            .unwrap();
        assert_eq!(
            serde_json::to_value(&restored).unwrap(),
            serde_json::to_value(&note).unwrap()
        );

        delete_surface_annotation(&state, note.id, "user")
            .await
            .unwrap();
        delete_surface_module(&state, surface_id, module_id, "user")
            .await
            .unwrap();
        assert!(
            restore_surface_annotation(&state, surface_id, note.id, "user")
                .await
                .is_err()
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn moving_a_module_reorders_the_surface_and_records_where_it_went() {
        let (state, storage, surface_id, first, _) = seeded().await;
        for source in ["# Second", "# Third"] {
            write_surface_module(
                &state,
                surface_id,
                WriteSurfaceModuleRequest {
                    module_id: None,
                    kind: None,
                    source: source.into(),
                    expected_revision: None,
                },
                "user",
                None,
            )
            .await
            .unwrap();
        }
        let third = surface_response(&state, surface_id).await.unwrap().modules[2].id;

        let reordered = move_surface_module(
            &state,
            surface_id,
            third,
            MoveSurfaceModuleRequest { position: 0 },
            "gateway",
        )
        .await
        .unwrap();
        assert_eq!(
            reordered
                .modules
                .iter()
                .map(|module| (module.source.as_str(), module.position))
                .collect::<Vec<_>>(),
            vec![("# Third", 0), ("# Draft", 1), ("# Second", 2)],
            "the answer is the surface in its new order"
        );
        assert_eq!(
            sources_in_order(&state, surface_id).await,
            vec![
                ("# Third".to_string(), 0),
                ("# Draft".to_string(), 1),
                ("# Second".to_string(), 2)
            ]
        );

        move_surface_module(
            &state,
            surface_id,
            first,
            MoveSurfaceModuleRequest { position: 99 },
            "user",
        )
        .await
        .unwrap();
        assert_eq!(
            sources_in_order(&state, surface_id)
                .await
                .into_iter()
                .map(|(source, _)| source)
                .collect::<Vec<_>>(),
            vec!["# Third", "# Second", "# Draft"],
            "past the end is the end"
        );

        let events_recorded = storage.list_audit_events().await.unwrap();
        let mut moves: Vec<_> = events_recorded
            .iter()
            .filter(|event| event.event_kind == "surface_module_moved")
            .map(|event| {
                (
                    event.metadata["from"].as_i64().unwrap(),
                    event.metadata["to"].as_i64().unwrap(),
                    event.metadata["author"].as_str().unwrap().to_string(),
                )
            })
            .collect();
        moves.sort();
        assert_eq!(
            moves,
            vec![(1, 2, "user".to_string()), (2, 0, "gateway".to_string())],
            "each move records where the module came from, where it went, and who moved it"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_module_on_another_surface_is_neither_removed_nor_moved_through_this_one() {
        let (state, storage, surface_id, _, other_module_id) = seeded().await;
        let removal = delete_surface_module(&state, surface_id, other_module_id, "gateway")
            .await
            .unwrap_err();
        assert!(removal.to_string().contains("no module"));
        let movement = move_surface_module(
            &state,
            surface_id,
            other_module_id,
            MoveSurfaceModuleRequest { position: 0 },
            "gateway",
        )
        .await
        .unwrap_err();
        assert!(movement.to_string().contains("no module"));
        assert!(
            storage
                .get_surface_module(other_module_id)
                .await
                .unwrap()
                .is_some(),
            "the other surface's module is untouched"
        );
    }

    fn annotation(module_id: Uuid, body: &str) -> CreateSurfaceAnnotationRequest {
        CreateSurfaceAnnotationRequest {
            module_id,
            body: body.into(),
            tags: Vec::new(),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_annotation_reaches_the_reader_at_the_module_it_names() {
        let (state, _storage, surface_id, module_id, other_module_id) = seeded().await;

        create_surface_annotation(
            &state,
            surface_id,
            annotation(module_id, "the second claim needs a source"),
            "user",
        )
        .await
        .unwrap();
        create_surface_annotation(
            &state,
            surface_id,
            annotation(other_module_id, "needs a second pass"),
            "user",
        )
        .await
        .expect_err("a module on another surface is not an anchor");

        let response = surface_response(&state, surface_id).await.unwrap();
        let module = response
            .modules
            .iter()
            .find(|module| module.id == module_id)
            .expect("the module is on the surface");
        assert_eq!(
            module
                .annotations
                .iter()
                .map(|a| a.body.as_str())
                .collect::<Vec<_>>(),
            vec!["the second claim needs a source"],
            "the module carries the note addressed to it, and only that one"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_empty_body_is_refused_before_anything_lands() {
        let (state, storage, surface_id, module_id, _) = seeded().await;

        let error =
            create_surface_annotation(&state, surface_id, annotation(module_id, "   "), "user")
                .await
                .expect_err("an empty note names no reference");
        assert!(error.to_string().contains("non-empty"), "{error}");
        assert!(
            storage
                .list_surface_annotations(surface_id)
                .await
                .unwrap()
                .is_empty(),
            "validation runs before the store is touched"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_module_on_another_surface_is_not_an_anchor() {
        let (state, storage, surface_id, _module_id, other_module_id) = seeded().await;

        let error = create_surface_annotation(
            &state,
            surface_id,
            annotation(other_module_id, "hangs nowhere either party can see"),
            "user",
        )
        .await
        .expect_err("the anchor must be on the named surface");
        assert!(
            error.to_string().contains(&other_module_id.to_string()),
            "{error}"
        );
        assert!(
            storage
                .list_surface_annotations(surface_id)
                .await
                .unwrap()
                .is_empty(),
            "the rejected note never landed"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn restating_a_note_leaves_the_displaced_words_in_the_trail() {
        let (state, storage, surface_id, module_id, _) = seeded().await;
        let created = create_surface_annotation(
            &state,
            surface_id,
            CreateSurfaceAnnotationRequest {
                module_id,
                body: "first reading".into(),
                tags: vec!["draft".into()],
            },
            "user",
        )
        .await
        .unwrap();

        let mut signals = state.broadcast.subscribe();
        update_surface_annotation(
            &state,
            created.id,
            UpdateSurfaceAnnotationRequest {
                body: "second reading".into(),
                tags: vec!["settled".into()],
            },
            "assistant",
        )
        .await
        .unwrap();

        assert!(matches!(
            signals.try_recv().expect("the annotation change broadcasts"),
            ServerEvent::SurfaceUpdated {
                surface_id: signalled_page,
                module_id: Some(signalled_module),
            } if signalled_page == surface_id && signalled_module == module_id
        ));

        let stored = storage
            .get_surface_annotation(created.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            stored.body, "second reading",
            "the row holds current truth only"
        );

        let events = storage.list_audit_events().await.unwrap();
        let recorded = events
            .iter()
            .find(|event| event.event_kind == "surface_annotation_updated")
            .expect("the restatement is in the surface's trail");
        assert_eq!(
            recorded.metadata["prior_body"], "first reading",
            "the displaced words survive where the row does not"
        );
        assert_eq!(recorded.metadata["prior_tags"][0], "draft");
        assert_eq!(recorded.metadata["new_body"], "second reading");
        assert_eq!(
            recorded.metadata["author"], "assistant",
            "the trail names who made this change, not only who first wrote it"
        );
        assert_eq!(recorded.metadata["annotation_author"], "user");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn deleting_a_note_retains_what_it_said() {
        let (state, storage, surface_id, module_id, _) = seeded().await;
        let created = create_surface_annotation(
            &state,
            surface_id,
            annotation(module_id, "withdrawn on reflection"),
            "user",
        )
        .await
        .unwrap();
        let before_delete = storage
            .get_page(surface_id)
            .await
            .unwrap()
            .unwrap()
            .updated_at;

        let mut signals = state.broadcast.subscribe();
        delete_surface_annotation(&state, created.id, "user")
            .await
            .unwrap();

        assert!(matches!(
            signals.try_recv().expect("the annotation change broadcasts"),
            ServerEvent::SurfaceUpdated {
                surface_id: signalled_page,
                module_id: Some(signalled_module),
            } if signalled_page == surface_id && signalled_module == module_id
        ));

        assert!(
            storage
                .get_surface_annotation(created.id)
                .await
                .unwrap()
                .is_none(),
            "the note is gone from the surface"
        );
        let events = storage.list_audit_events().await.unwrap();
        let recorded = events
            .iter()
            .find(|event| event.event_kind == "surface_annotation_deleted")
            .expect("the removal is in the surface's trail");
        assert_eq!(
            recorded.metadata["prior_body"], "withdrawn on reflection",
            "recovery is re-writing the note, informed by the trail"
        );
        assert_eq!(recorded.metadata["prior_tags"], json!([]));
        assert!(recorded.metadata["new_body"].is_null());
        assert!(recorded.metadata["new_tags"].is_null());
        assert!(
            storage
                .get_page(surface_id)
                .await
                .unwrap()
                .unwrap()
                .updated_at
                > before_delete,
            "deleting a note advances the surface's freshness marker"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn concurrent_annotation_deletes_leave_one_audit_event() {
        let (state, storage, surface_id, module_id, _) = seeded().await;
        let created = create_surface_annotation(
            &state,
            surface_id,
            annotation(module_id, "only one removal is recorded"),
            "user",
        )
        .await
        .unwrap();

        let (first, second) = tokio::join!(
            delete_surface_annotation(&state, created.id, "user"),
            delete_surface_annotation(&state, created.id, "user"),
        );
        assert_eq!(usize::from(first.is_ok()) + usize::from(second.is_ok()), 1);
        let failure = first
            .err()
            .or(second.err())
            .expect("one delete loses the race");
        assert!(matches!(
            failure,
            GatewayError::Storage(StorageError::NotFound { .. })
        ));
        assert_eq!(
            storage
                .list_audit_events()
                .await
                .unwrap()
                .iter()
                .filter(|event| event.event_kind == "surface_annotation_deleted")
                .count(),
            1,
            "the losing delete must not append a second audit event"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_delete_that_loses_after_reading_the_note_returns_not_found_without_an_audit() {
        let (state, storage, surface_id, module_id, _) = seeded().await;
        let created = create_surface_annotation(
            &state,
            surface_id,
            annotation(module_id, "both requests read this note first"),
            "user",
        )
        .await
        .unwrap();
        let existing = storage
            .get_surface_annotation(created.id)
            .await
            .unwrap()
            .expect("both concurrent requests read the note before either deletes it");

        let (first, second) = tokio::join!(
            delete_surface_annotation_after_read(
                &state,
                created.id,
                existing.clone(),
                "user".into()
            ),
            delete_surface_annotation_after_read(&state, created.id, existing, "user".into()),
        );

        assert_eq!(usize::from(first.is_ok()) + usize::from(second.is_ok()), 1);
        let failure = first
            .err()
            .or(second.err())
            .expect("the second delete reaches the storage zero-row guard");
        assert!(matches!(
            failure,
            GatewayError::Storage(StorageError::NotFound { .. })
        ));
        assert_eq!(
            storage
                .list_audit_events()
                .await
                .unwrap()
                .iter()
                .filter(|event| event.event_kind == "surface_annotation_deleted")
                .count(),
            1,
            "the zero-row loser must not append an audit event"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn undo_restores_the_edit_made_while_deletion_was_in_flight() {
        let (state, storage, surface_id, module_id, _) = seeded().await;
        let note =
            create_surface_annotation(&state, surface_id, annotation(module_id, "draft"), "user")
                .await
                .unwrap();
        let earlier = storage
            .get_surface_annotation(note.id)
            .await
            .unwrap()
            .unwrap();
        storage
            .update_surface_annotation(note.id, "final", &["ready".into()], "assistant")
            .await
            .unwrap();
        let removed = storage
            .get_surface_annotation(note.id)
            .await
            .unwrap()
            .unwrap();
        delete_surface_annotation_after_read(&state, note.id, earlier, "user".into())
            .await
            .unwrap();
        restore_surface_annotation(&state, surface_id, note.id, "user")
            .await
            .unwrap();
        let restored = storage
            .get_surface_annotation(note.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(json!(restored), json!(removed));
        let deletion = storage
            .list_audit_events()
            .await
            .unwrap()
            .into_iter()
            .find(|event| event.event_kind == "surface_annotation_deleted")
            .unwrap();
        assert_eq!(deletion.metadata["prior_body"], "final");
        assert_eq!(deletion.metadata["prior_tags"], json!(["ready"]));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_deletion_audit_rolls_back_the_annotation_removal() {
        let (state, storage, surface_id, module_id, _) = seeded().await;
        let annotation = create_surface_annotation(
            &state,
            surface_id,
            annotation(module_id, "the row must survive a failed audit"),
            "user",
        )
        .await
        .unwrap();
        let duplicate_id = "deletion-audit-id";
        storage
            .create_audit_event(NewAuditEvent {
                id: duplicate_id.into(),
                session_id: None,
                entity_kind: "test".into(),
                entity_id: annotation.id.to_string(),
                event_kind: "seed".into(),
                summary: "occupy the deletion audit id".into(),
                metadata: json!({}),
            })
            .await
            .unwrap();
        let existing = storage
            .get_surface_annotation(annotation.id)
            .await
            .unwrap()
            .unwrap();
        let audit = annotation_change_event(
            "Planning",
            surface_id,
            None,
            &existing,
            "surface_annotation_deleted",
            None,
            None,
            "user".into(),
        );
        let audit = NewAuditEvent {
            id: duplicate_id.into(),
            ..audit
        };

        assert!(
            storage
                .delete_surface_annotation_with_audit(existing.id, audit)
                .await
                .is_err()
        );
        assert!(
            storage
                .get_surface_annotation(annotation.id)
                .await
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_live_signal_names_the_annotated_module_and_carries_no_words() {
        let (state, _storage, surface_id, module_id, _) = seeded().await;
        let mut events = state.broadcast.subscribe();

        create_surface_annotation(
            &state,
            surface_id,
            annotation(module_id, "secret words that must not ride the wire"),
            "user",
        )
        .await
        .unwrap();

        let event = events.recv().await.expect("the annotation broadcasts");
        match &event {
            ServerEvent::SurfaceUpdated {
                surface_id: signalled_page,
                module_id: signalled_module,
            } => {
                assert_eq!(*signalled_page, surface_id);
                assert_eq!(
                    *signalled_module,
                    Some(module_id),
                    "the signal names where to look"
                );
            }
            other => panic!("expected a surface_updated signal, got {other:?}"),
        }
        let serialised = serde_json::to_string(&event).unwrap();
        assert!(
            !serialised.contains("secret words"),
            "the event is a signal: content rides the refetch, never the event"
        );
    }

    async fn topic_named(storage: &SqliteStorage, name: &str) -> Uuid {
        TopicStore::create(
            storage,
            NewTopic {
                name: name.into(),
                slug: name.to_lowercase().into(),
            },
        )
        .await
        .unwrap()
        .id
    }

    fn save_request(name: &str, tags: &[&str]) -> SaveSurfaceToLibraryRequest {
        SaveSurfaceToLibraryRequest {
            name: name.into(),
            description: "A daily standup: use at the start of a working day.".into(),
            tags: tags.iter().map(|tag| (*tag).to_string()).collect(),
        }
    }

    async fn module_sources(state: &AppState, surface_id: Uuid) -> Vec<String> {
        surface_response(state, surface_id)
            .await
            .unwrap()
            .modules
            .into_iter()
            .map(|module| module.source)
            .collect()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_saved_surface_keeps_its_content_within_its_topic_and_only_its_shape_beyond() {
        let (state, storage, surface_id, _, _) = seeded().await;
        let origin = storage.get_page(surface_id).await.unwrap().unwrap();
        let origin_session = storage
            .get_session(origin.session_id)
            .await
            .unwrap()
            .unwrap();
        let entry = save_surface_to_library(
            &state,
            surface_id,
            save_request("Standup", &["Standup", " ops ", "standup"]),
            "user",
        )
        .await
        .unwrap();
        assert_eq!(
            entry.tags,
            vec!["standup", "ops"],
            "tags are trimmed, lowered, deduplicated"
        );
        assert_eq!(entry.origin_topic_id, Some(origin_session.topic_id));
        assert_eq!(entry.modules.len(), 1);
        assert_eq!(entry.modules[0].source, "# Draft");
        // Saving opened nothing: the origin session still has its two surfaces.
        assert_eq!(
            storage
                .list_surfaces_by_session(origin_session.id)
                .await
                .unwrap()
                .len(),
            2
        );

        let sibling = session_in(&storage, origin_session.topic_id).await;
        let elsewhere = session_in(&storage, topic_named(&storage, "Elsewhere").await).await;
        let general = storage.general_scope().await.unwrap();
        let topicless = session_in(&storage, general.id).await;
        let add = |session: Uuid| {
            create_surface(
                &state,
                session,
                CreateSurfaceRequest {
                    title: "Monday".into(),
                    library_entry_id: Some(entry.id),
                },
                "user",
            )
        };
        let in_topic = add(sibling).await.unwrap();
        let in_other = add(elsewhere).await.unwrap();
        let in_general = add(topicless).await.unwrap();

        assert_eq!(in_topic.library_entry_id, Some(entry.id));
        assert!(in_topic.seeded_at.is_some());
        assert_eq!(module_sources(&state, in_topic.id).await, vec!["# Draft"]);
        assert_eq!(module_sources(&state, in_other.id).await, vec![""]);
        assert_eq!(module_sources(&state, in_general.id).await, vec![""]);
        let created = storage
            .list_audit_events_by_session(elsewhere)
            .await
            .unwrap()
            .into_iter()
            .find(|event| event.event_kind == "surface_created")
            .expect("the add is recorded");
        assert_eq!(created.metadata["seeded_from"]["seeding"], "shape_only");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_catalogue_carries_descriptions_and_tags_and_never_content() {
        let (state, storage, surface_id, _, other_module_id) = seeded().await;
        let other_surface_id = storage
            .get_surface_module(other_module_id)
            .await
            .unwrap()
            .unwrap()
            .surface_id;
        save_surface_to_library(
            &state,
            surface_id,
            save_request("Standup", &["daily"]),
            "user",
        )
        .await
        .unwrap();
        save_surface_to_library(
            &state,
            other_surface_id,
            SaveSurfaceToLibraryRequest {
                name: "Retro".into(),
                description: "A retrospective board — use at the end of a sprint.".into(),
                tags: vec!["sprint".into()],
            },
            "assistant",
        )
        .await
        .unwrap();

        let (whole, _) = library_catalogue(&state, None, None).await.unwrap();
        assert_eq!(whole.entries.len(), 2);
        let serialised = serde_json::to_string(&whole).unwrap();
        assert!(serialised.contains("use at the start of a working day"));
        assert!(!serialised.contains("# Draft") && !serialised.contains("# Other"));

        let (narrowed, _) = library_catalogue(&state, Some("Sprint"), None)
            .await
            .unwrap();
        assert_eq!(narrowed.entries.len(), 1);
        assert_eq!(narrowed.entries[0].name, "Retro");
        assert!(
            library_catalogue(&state, Some("nothing"), None)
                .await
                .unwrap()
                .0
                .entries
                .is_empty()
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_topic_default_opens_in_its_new_sessions_and_nowhere_else() {
        let (state, storage, surface_id, _, _) = seeded().await;
        let origin = storage.get_page(surface_id).await.unwrap().unwrap();
        let topic_id = storage
            .get_session(origin.session_id)
            .await
            .unwrap()
            .unwrap()
            .topic_id;
        let entry =
            save_surface_to_library(&state, surface_id, save_request("Standup", &[]), "user")
                .await
                .unwrap();
        // A topic's page open on its surfaces reads them again on the
        // gateway's settings signal, whoever changed them.
        let mut events = state.broadcast.subscribe();
        let mut told_to_read_the_topic_again = || {
            std::iter::from_fn(|| events.try_recv().ok())
                .any(|event| matches!(event, ServerEvent::SettingsChanged))
        };
        let defaults = add_topic_default(
            &state,
            topic_id,
            TopicDefaultSurfaceRequest {
                library_entry_id: entry.id,
            },
            "user",
        )
        .await
        .unwrap();
        assert_eq!(defaults.entries.len(), 1);
        assert!(told_to_read_the_topic_again());
        topic_defaults(&state, topic_id).await.unwrap();
        assert!(
            !told_to_read_the_topic_again(),
            "a reading changes nothing, and tells no view to read again"
        );

        let service = crate::service::ConversationService::new(
            Arc::clone(&storage) as Arc<dyn Storage>,
            Arc::clone(&storage) as Arc<dyn TopicStore>,
        );
        let in_topic = service
            .create_session_in_topic_for_agent(topic_id, "gateway", SessionOrigin::Direct, None)
            .await
            .unwrap();
        let other_topic = topic_named(&storage, "Other").await;
        let elsewhere = service
            .create_session_in_topic_for_agent(other_topic, "gateway", SessionOrigin::Direct, None)
            .await
            .unwrap();

        let opened = storage.list_surfaces_by_session(in_topic.id).await.unwrap();
        assert_eq!(
            opened.len(),
            1,
            "the new session opens with the topic's default"
        );
        assert_eq!(opened[0].title, "Standup");
        assert_eq!(opened[0].library_entry_id, Some(entry.id));
        assert_eq!(module_sources(&state, opened[0].id).await, vec!["# Draft"]);
        assert!(
            storage
                .list_surfaces_by_session(elsewhere.id)
                .await
                .unwrap()
                .is_empty(),
            "another topic's session received nothing"
        );

        remove_topic_default(&state, topic_id, entry.id, "user")
            .await
            .unwrap();
        assert!(told_to_read_the_topic_again());
        assert!(
            topic_defaults(&state, topic_id)
                .await
                .unwrap()
                .entries
                .is_empty()
        );
        let later = service
            .create_session_in_topic_for_agent(topic_id, "gateway", SessionOrigin::Direct, None)
            .await
            .unwrap();
        assert!(
            storage
                .list_surfaces_by_session(later.id)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn general_sessions_open_their_own_default_surfaces() {
        let (state, storage, surface_id, _, _) = seeded().await;
        let general = storage.general_scope().await.unwrap();
        let entry = save_surface_to_library(&state, surface_id, save_request("Notes", &[]), "user")
            .await
            .unwrap();
        add_topic_default(
            &state,
            general.id,
            TopicDefaultSurfaceRequest {
                library_entry_id: entry.id,
            },
            "user",
        )
        .await
        .unwrap();
        let service = crate::service::ConversationService::new(
            Arc::clone(&storage) as Arc<dyn Storage>,
            Arc::clone(&storage) as Arc<dyn TopicStore>,
        );
        let session = service.create_conversation().await.unwrap();
        assert_eq!(session.topic_id, None);
        let opened = storage.list_surfaces_by_session(session.id).await.unwrap();
        assert_eq!(opened.len(), 1);
        assert_eq!(opened[0].library_entry_id, Some(entry.id));
        assert_eq!(module_sources(&state, opened[0].id).await, vec![""]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn module_and_annotation_writes_are_attributed_to_the_surfaces_session() {
        let (state, storage, surface_id, module_id, _) = seeded().await;
        let session_id = storage
            .get_page(surface_id)
            .await
            .unwrap()
            .unwrap()
            .session_id;
        let note = create_surface_annotation(
            &state,
            surface_id,
            annotation(module_id, "attributed"),
            "user",
        )
        .await
        .unwrap();
        move_surface_module(
            &state,
            surface_id,
            module_id,
            MoveSurfaceModuleRequest { position: 0 },
            "user",
        )
        .await
        .unwrap();
        delete_surface_annotation(&state, note.id, "user")
            .await
            .unwrap();
        delete_surface_module(&state, surface_id, module_id, "user")
            .await
            .unwrap();

        let by_session = storage
            .list_audit_events_filtered(swage_storage::AuditEventFilter {
                session_id: Some(session_id),
                entity_kind: Some("surface".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        let mut kinds: Vec<&str> = by_session
            .iter()
            .map(|event| event.event_kind.as_str())
            .collect();
        kinds.sort_unstable();
        kinds.dedup();
        assert_eq!(
            kinds,
            vec![
                "surface_annotation_created",
                "surface_annotation_deleted",
                "surface_created",
                "surface_module_deleted",
                "surface_module_moved",
                "surface_module_written",
            ],
            "every write on the surface is listed by its session: {by_session:?}"
        );
    }
}
