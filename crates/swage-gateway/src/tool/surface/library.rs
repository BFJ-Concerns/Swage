//! The catalogue and a copy are separate from access to the saved rows.
use serde::Deserialize;
use serde_json::{Value, json};
use swage_core::ToolError;
use swage_protocol::client::surface::{
    CreateSurfaceRequest, LibraryEntrySummary, UpdateLibraryEntryRequest,
};
use swage_storage::Session;
use uuid::Uuid;

use super::{LIBRARY_TOOL, failed, invalid, naming_surface_page};
use crate::{config_change::RouteCaller, state::AppState, surface};

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Library {
    List {
        tag: Option<String>,
    },
    Add {
        entry_id: Uuid,
        title: Option<String>,
    },
    Open {
        entry_id: Uuid,
    },
    Update {
        entry_id: Uuid,
        name: Option<String>,
        description: Option<String>,
        tags: Option<Vec<String>>,
        add_tags: Option<Vec<String>>,
        remove_tags: Option<Vec<String>>,
    },
    Remove {
        entry_id: Uuid,
    },
}

pub(super) async fn run(
    state: &AppState,
    session: &Session,
    mut params: Value,
    caller: &RouteCaller,
) -> Result<Value, ToolError> {
    let fields = params
        .as_object_mut()
        .ok_or_else(|| invalid(LIBRARY_TOOL, "Expected a library action"))?;
    if fields["action"] == "add" || (fields["action"] == "list" && caller.is_session(session.id)) {
        fields.remove("session_id");
    }
    let action =
        serde_json::from_value(params).map_err(|e| invalid(LIBRARY_TOOL, e.to_string()))?;
    let failure = |e| failed(LIBRARY_TOOL, e);
    match action {
        Library::List { tag } => catalogue(state, session, tag.as_deref()).await,
        Library::Add { entry_id, title } => {
            let title = match title {
                Some(title) => title,
                None => {
                    state
                        .storage
                        .get_library_entry(entry_id)
                        .await
                        .map_err(|e| failed(LIBRARY_TOOL, e))?
                        .ok_or_else(|| {
                            invalid(LIBRARY_TOOL, format!("no library entry with id {entry_id}"))
                        })?
                        .name
                }
            };
            let response = surface::create_surface(
                state,
                session.id,
                CreateSurfaceRequest {
                    title,
                    library_entry_id: Some(entry_id),
                },
                caller,
            )
            .await
            .map_err(failure)?;
            Ok(naming_surface_page(
                json!(response),
                session.id,
                response.id,
            ))
        }
        Library::Open { entry_id } => Ok(json!(
            surface::library_entry_response(state, entry_id)
                .await
                .map_err(failure)?
        )),
        Library::Update {
            entry_id,
            name,
            description,
            tags,
            add_tags,
            remove_tags,
        } => {
            if name.is_none()
                && description.is_none()
                && tags.is_none()
                && add_tags.is_none()
                && remove_tags.is_none()
            {
                return Err(invalid(LIBRARY_TOOL, "No entry changes supplied"));
            }
            let change = UpdateLibraryEntryRequest {
                name,
                description,
                tags,
                add_tags,
                remove_tags,
            };
            Ok(json!(
                surface::update_library_entry(state, entry_id, change, caller)
                    .await
                    .map_err(failure)?
            ))
        }
        Library::Remove { entry_id } => {
            surface::delete_library_entry(state, entry_id, caller)
                .await
                .map_err(failure)?;
            Ok(json!({"deleted":true, "entry_id":entry_id}))
        }
    }
}

async fn catalogue(
    state: &AppState,
    session: &Session,
    tag: Option<&str>,
) -> Result<Value, ToolError> {
    // What the Tags setting tells the person: every entry is listed, and
    // those carrying one of the session's topic tags come first. `tag`
    // lists one tag's entries alone, and the result then says how many
    // entries it left out, so a short list is never read as the library.
    let (catalogue, topic_tags) = surface::library_catalogue(state, tag, Some(session.topic_id))
        .await
        .map_err(|error| failed(LIBRARY_TOOL, error))?;
    let listed = |entry: &LibraryEntrySummary| {
        json!({
            "id": entry.id,
            "name": entry.name,
            "description": entry.description,
            "tags": entry.tags,
            "carries_topic_tag": surface::carries_topic_tag(entry, &topic_tags),
            "origin_topic_id": entry.origin_topic_id,
            "origin_topic_deleted": entry.origin_topic_deleted,
            "created_at": entry.created_at,
            "updated_at": entry.updated_at,
        })
    };
    Ok(json!({
        "topic_tags": topic_tags,
        "entries_not_shown": catalogue.entries_not_shown,
        "entries": catalogue.entries.iter().map(listed).collect::<Vec<_>>(),
    }))
}
