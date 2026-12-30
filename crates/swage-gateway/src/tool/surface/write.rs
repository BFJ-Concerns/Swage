//! One change to one surface, checked against the selected conversation.

use serde::Deserialize;
use serde_json::{Value, json};
use swage_core::ToolError;
use swage_protocol::client::surface::{
    CreateSurfaceAnnotationRequest, CreateSurfaceRequest, MoveSurfaceModuleRequest,
    RenameSurfaceRequest, SaveSurfaceToLibraryRequest, UpdateSurfaceAnnotationRequest,
    WriteSurfaceModuleRequest,
};
use swage_storage::Session;
use uuid::Uuid;

use super::{Offered, WRITE_TOOL, failed, invalid, naming_surface_page, surface_in_session};
use crate::tool::exact_text_replacement::replace_exact_text;
use crate::{config_change::RouteCaller, state::AppState, surface};

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Change {
    Create {
        title: String,
    },
    Rename {
        title: String,
    },
    Append {
        source: String,
    },
    Edit {
        module_id: Uuid,
        expected_revision: i64,
        old_text: String,
        new_text: String,
    },
    Rewrite {
        module_id: Uuid,
        expected_revision: i64,
        source: String,
    },
    Move {
        module_id: Uuid,
        position: i32,
    },
    Remove {
        module_id: Uuid,
    },
    Restore {
        module_id: Uuid,
    },
    AddNote {
        module_id: Uuid,
        note: String,
        #[serde(default)]
        tags: Vec<String>,
    },
    EditNote {
        note_id: Uuid,
        note: String,
        #[serde(default)]
        tags: Vec<String>,
    },
    ResolveNote {
        note_id: Uuid,
    },
    RemoveNote {
        note_id: Uuid,
    },
    RestoreNote {
        note_id: Uuid,
    },
    SaveToLibrary {
        name: String,
        description: String,
        #[serde(default)]
        tags: Vec<String>,
    },
}

pub(super) async fn run(
    state: &AppState,
    session: &Session,
    mut params: Value,
    caller: &RouteCaller,
    offered: Offered,
) -> Result<Value, ToolError> {
    let fields = params
        .as_object_mut()
        .ok_or_else(|| invalid(WRITE_TOOL, "Expected a change"))?;
    fields.remove("session_id");
    let mut target = json!({});
    if fields["action"] != "create" {
        for name in ["surface_id", "surface_name"] {
            if let Some(value) = fields.remove(name) {
                target[name] = value;
            }
        }
    }
    let change = serde_json::from_value(params).map_err(|e| invalid(WRITE_TOOL, e.to_string()))?;
    let failure = |e| failed(WRITE_TOOL, e);
    if let Change::Create { title } = change {
        let surface = surface::create_surface(
            state,
            session.id,
            CreateSurfaceRequest {
                title,
                library_entry_id: None,
            },
            caller,
        )
        .await
        .map_err(failure)?;
        return Ok(naming_surface_page(json!(surface), session.id, surface.id));
    }
    let id = surface_in_session(WRITE_TOOL, state, session, &target, offered).await?;
    let result = match change {
        Change::Create { .. } => unreachable!(),
        Change::Rename { title } => json!(
            surface::rename_surface(state, id, RenameSurfaceRequest { title }, caller)
                .await
                .map_err(failure)?
        ),
        Change::Move {
            module_id,
            position,
        } => json!(
            surface::move_surface_module(
                state,
                id,
                module_id,
                MoveSurfaceModuleRequest { position },
                caller
            )
            .await
            .map_err(failure)?
        ),
        Change::Remove { module_id } => {
            let mut removed = json!(
                surface::delete_surface_module(state, id, module_id, caller)
                    .await
                    .map_err(failure)?
            );
            removed["module_id"] = json!(module_id);
            removed
        }
        Change::Restore { module_id } => json!(
            surface::restore_surface_module(state, id, module_id, caller)
                .await
                .map_err(failure)?
        ),
        Change::AddNote {
            module_id,
            note,
            tags,
        } => json!(
            surface::create_surface_annotation(
                state,
                id,
                CreateSurfaceAnnotationRequest {
                    module_id,
                    body: note,
                    tags
                },
                caller
            )
            .await
            .map_err(failure)?
        ),
        Change::ResolveNote { note_id } => json!(
            surface::resolve_surface_annotation(state, id, note_id, caller)
                .await
                .map_err(failure)?
        ),
        Change::RestoreNote { note_id } => json!(
            surface::restore_surface_annotation(state, id, note_id, caller)
                .await
                .map_err(failure)?
        ),
        Change::EditNote {
            note_id,
            note,
            tags,
        } => {
            check_note(state, id, note_id).await?;
            json!(
                surface::update_surface_annotation(
                    state,
                    note_id,
                    UpdateSurfaceAnnotationRequest { body: note, tags },
                    caller
                )
                .await
                .map_err(failure)?
            )
        }
        Change::RemoveNote { note_id } => {
            check_note(state, id, note_id).await?;
            surface::delete_surface_annotation(state, note_id, caller)
                .await
                .map_err(failure)?;
            json!({"deleted":true, "note_id":note_id})
        }
        Change::SaveToLibrary {
            name,
            description,
            tags,
        } => {
            return Ok(json!(
                surface::save_surface_to_library(
                    state,
                    id,
                    SaveSurfaceToLibraryRequest {
                        name,
                        description,
                        tags
                    },
                    caller
                )
                .await
                .map_err(failure)?
            ));
        }
        Change::Append { source } => json!(
            surface::write_surface_module(
                state,
                id,
                WriteSurfaceModuleRequest {
                    module_id: None,
                    kind: None,
                    source,
                    expected_revision: None
                },
                caller,
                None
            )
            .await
            .map_err(failure)?
        ),
        Change::Rewrite {
            module_id,
            expected_revision,
            source,
        } => {
            replace(state, id, module_id, expected_revision, caller, |_| {
                Ok(source)
            })
            .await?
        }
        Change::Edit {
            module_id,
            expected_revision,
            old_text,
            new_text,
        } => {
            replace(state, id, module_id, expected_revision, caller, |source| {
                if old_text.is_empty() {
                    return Err(invalid(WRITE_TOOL, "old_text must not be empty"));
                }
                replace_exact_text(source, &old_text, &new_text)
                    .map_err(|_| invalid(WRITE_TOOL, "old_text must match exactly once"))
            })
            .await?
        }
    };
    Ok(naming_surface_page(result, session.id, id))
}

// The two note services addressed by note id alone must not silently
// change a different page from the one the call named.
async fn check_note(state: &AppState, surface: Uuid, note: Uuid) -> Result<(), ToolError> {
    state
        .storage
        .get_surface_annotation(note)
        .await
        .map_err(|e| failed(WRITE_TOOL, e))?
        .filter(|row| row.surface_id == surface)
        .ok_or_else(|| invalid(WRITE_TOOL, "No such note on this surface"))?;
    Ok(())
}

async fn replace(
    state: &AppState,
    surface_id: Uuid,
    module_id: Uuid,
    revision: i64,
    caller: &RouteCaller,
    edit: impl FnOnce(&str) -> Result<String, ToolError>,
) -> Result<Value, ToolError> {
    let prior = state
        .storage
        .get_surface_module(module_id)
        .await
        .map_err(|e| failed(WRITE_TOOL, e))?
        .filter(|m| m.surface_id == surface_id)
        .ok_or_else(|| invalid(WRITE_TOOL, "No such module on this surface"))?;
    #[cfg(test)]
    if let Ok(barrier) = super::tests::AFTER_READING.try_with(Clone::clone) {
        barrier.wait().await;
        barrier.wait().await;
    }
    // A newer revision could arrive after this read. Never submit the
    // source of this revision under a different revision's guard.
    if revision != prior.revision {
        return Ok(json!(
            surface::stale_module(state, prior)
                .await
                .map_err(|e| failed(WRITE_TOOL, e))?
        ));
    }
    let source = edit(&prior.source)?;
    let before = prior.source.chars().count();
    let after = source.chars().count();
    let response = surface::write_surface_module(
        state,
        surface_id,
        WriteSurfaceModuleRequest {
            module_id: Some(module_id),
            kind: None,
            source,
            expected_revision: Some(revision),
        },
        caller,
        None,
    )
    .await
    .map_err(|e| failed(WRITE_TOOL, e))?;
    let mut result = json!(response);
    if result["outcome"] == "written" && after < before.div_ceil(2) {
        result["removed_extent"] = json!({"prior_characters": before, "new_characters": after, "net_characters_removed": before - after});
    }
    Ok(result)
}

/// Existing programs use the full rows and their order. A model needs
/// just the changed item and its revision, except when reconciling a
/// conflict. The grant of this call governs both forms of the result.
pub(super) fn result(mut value: Value, module_id: Option<Value>, full: bool, wide: bool) -> Value {
    let fields = value.as_object_mut().expect("surface change result");
    if !wide {
        // Resolving by id is idempotent, including on an already closed
        // note. Its text must not become readable just by resolving it.
        if fields.get("resolved_at").is_some_and(|v| !v.is_null()) {
            fields.retain(|key, _| {
                matches!(
                    key.as_str(),
                    "id" | "module_id" | "resolved_at" | "view_url"
                )
            });
        }
        let keep_open = |module: &mut Value| {
            if let Some(notes) = module.get_mut("annotations").and_then(Value::as_array_mut) {
                notes.retain(|note| note["resolved_at"].is_null());
            }
        };
        if let Some(Value::Array(modules)) = fields.get_mut("modules") {
            modules.iter_mut().for_each(keep_open);
        }
        for name in ["module", "current"] {
            if let Some(module) = fields.get_mut(name) {
                keep_open(module);
            }
        }
    }
    if !full {
        // A move or restore returns the entire page. Keep the affected
        // module, including its actual position, even for a clamped move.
        if let Some(Value::Array(modules)) = fields.remove("modules")
            && let Some(id) = module_id
            && let Some(module) = modules.into_iter().find(|m| m["id"] == id)
        {
            fields.insert("module".into(), module);
        }
        if let Some(Value::Object(module)) = fields.get_mut("module") {
            module.retain(|key, _| matches!(key.as_str(), "id" | "revision" | "position" | "kind"));
        }
        fields.remove("body");
        fields.remove("description");
    }
    value
}
