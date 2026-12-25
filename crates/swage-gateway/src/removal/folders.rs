//! What becomes of the folders Swage made for a conversation that is
//! deleted.
//!
//! A conversation's agent keeps files in a folder Swage made for it
//! ([`crate::turn::session_own_folders`]). A person who deletes the
//! conversation to be rid of it expects those files gone with it, so the
//! folder is removed. It is the conversation's alone only as Swage made it,
//! and other things can come to sit in it or lead out of it, none of which
//! may go with it:
//!
//! - a folder a person attached to a topic, inside it or around it;
//! - a folder another conversation was placed in to work, as a workflow's
//!   worker is;
//! - a place the person allowed other conversations to use;
//! - a link put where the folder was, which leads somewhere else;
//! - another filesystem mounted inside it.
//!
//! A folder any of these holds is left where it is, and the deletion says
//! so with the reason ([`KeptFolder`]). Links inside a folder that is
//! removed are removed as links: nothing is followed out of it. What a
//! conversation's helpers wrote is in folders of their own turns, and each
//! helper is a conversation that outlives the one that started it, so those
//! folders stay.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use swage_core::GatewayError;
use swage_protocol::client::conversation::KeptFolder;
use swage_protocol::client::question::{QuestionSubject, RememberedFor};
use swage_storage::{Session, SessionListing};
use uuid::Uuid;

use crate::state::AppState;

/// What was done with the folders of the conversations a deletion took.
#[derive(Debug, Default)]
pub(super) struct Outcome {
    pub(super) removed: Vec<String>,
    pub(super) kept: Vec<KeptFolder>,
}

/// The folders Swage made for `session` alone that are on the disk, read
/// while its topic can still say where they are.
pub(super) async fn of_session(state: &AppState, session: &Session) -> Vec<PathBuf> {
    let topic = match state.topic_store.get(session.topic_id).await {
        Ok(Some(topic)) => topic,
        Ok(None) => return Vec::new(),
        Err(error) => {
            tracing::warn!(session_id = %session.id, %error, "cannot place a deleted conversation's folder; it is left");
            return Vec::new();
        }
    };
    crate::turn::session_own_folders(
        &state.config_root,
        &topic.location(),
        session.id,
        session.metadata.as_ref(),
    )
    .into_iter()
    .filter(|folder| folder.symlink_metadata().is_ok())
    .collect()
}

/// A folder a person attached to a topic.
#[derive(Debug)]
pub(super) struct Attached {
    label: String,
    path: PathBuf,
}

/// Every folder attached to any topic, read before a deletion takes a
/// topic's attachments with it: a folder a person attached is theirs
/// whether or not its topic survives.
pub(super) async fn attached_folders(state: &AppState) -> Result<Vec<Attached>, GatewayError> {
    let mut attached = Vec::new();
    for topic in state.topic_store.list_scopes().await? {
        for attachment in state
            .storage
            .list_workspace_attachments_by_topic(topic.id)
            .await?
        {
            for path in [&attachment.path, &attachment.canonical_path] {
                if !path.is_empty() {
                    attached.push(Attached {
                        label: attachment.label.clone(),
                        path: PathBuf::from(path),
                    });
                }
            }
        }
    }
    Ok(attached)
}

/// Remove each of `folders` that nothing else holds, and say why each of
/// the others was left. Called once the conversations in `deleted` are
/// gone, so what the conversations that remain use is read as it now is.
pub(super) async fn remove(
    state: &AppState,
    folders: Vec<PathBuf>,
    deleted: &HashSet<Uuid>,
    attached: &[Attached],
) -> Outcome {
    let mut outcome = Outcome::default();
    if folders.is_empty() {
        return outcome;
    }
    let others = match holds_of_others(state, deleted, attached).await {
        Ok(others) => others,
        Err(error) => {
            // Without knowing what else uses a folder, none is removed.
            tracing::warn!(%error, "cannot read what else uses a deleted conversation's folder; it is left");
            let because =
                "Swage could not check whether anything else uses it, so left it".to_owned();
            outcome.kept = folders
                .into_iter()
                .map(|folder| kept(&folder, because.clone()))
                .collect();
            return outcome;
        }
    };
    for folder in folders {
        let data_root = state.config_root.clone();
        let holds = others.clone();
        let target = folder.clone();
        let removed = tokio::task::spawn_blocking(move || remove_one(&data_root, &target, &holds))
            .await
            .unwrap_or_else(|error| Err(format!("it could not be removed ({error})")));
        match removed {
            Ok(()) => outcome.removed.push(folder.to_string_lossy().into_owned()),
            Err(because) => outcome.kept.push(kept(&folder, because)),
        }
    }
    outcome
}

fn kept(folder: &Path, because: String) -> KeptFolder {
    KeptFolder {
        path: folder.to_string_lossy().into_owned(),
        because,
    }
}

/// A place something other than the deleted conversations uses, with what
/// to tell the person of it.
#[derive(Debug, Clone)]
struct Hold {
    path: PathBuf,
    because: String,
}

async fn holds_of_others(
    state: &AppState,
    deleted: &HashSet<Uuid>,
    attached: &[Attached],
) -> Result<Vec<Hold>, GatewayError> {
    let mut holds: Vec<Hold> = attached
        .iter()
        .map(|folder| Hold {
            path: folder.path.clone(),
            because: format!(
                "the folder “{}” you attached ({}) is inside it or holds it",
                folder.label,
                folder.path.display()
            ),
        })
        .collect();
    let sessions = state
        .storage
        .list_recent_sessions(SessionListing {
            topic_id: None,
            archived: false,
            include_archived: true,
        })
        .await?;
    for activity in sessions {
        let session = activity.session;
        if deleted.contains(&session.id) {
            continue;
        }
        for key in [
            crate::turn::WORKER_PLACEMENT_CWD_METADATA_KEY,
            crate::turn::WORKER_PLACEMENT_AUTHORITY_PATH_METADATA_KEY,
        ] {
            let placed = session
                .metadata
                .as_ref()
                .and_then(|metadata| metadata.get(key))
                .and_then(serde_json::Value::as_str);
            if let Some(path) = placed {
                holds.push(Hold {
                    path: PathBuf::from(path),
                    because: format!(
                        "another session ({}) was given {path} to work in",
                        session.id
                    ),
                });
            }
        }
    }
    for stored in state.storage.every_remembered_answer().await? {
        let QuestionSubject::Location { path, .. } = &stored.answer.subject else {
            continue;
        };
        if matches!(stored.answer.remembered_for, RememberedFor::Session { session_id } if deleted.contains(&session_id))
        {
            continue;
        }
        holds.push(Hold {
            path: PathBuf::from(path),
            because: format!("you allowed other sessions to use {path}"),
        });
    }
    Ok(holds)
}

/// Remove `folder`, or say why it is left. Blocking.
fn remove_one(data_root: &Path, folder: &Path, holds: &[Hold]) -> Result<(), String> {
    if let Some(place) = crate::tool::workspace::led_elsewhere_under(data_root, folder) {
        return Err(format!(
            "a link has been put in its place, which leads to {}",
            place.display()
        ));
    }
    // Compared as the places they are, since an attached folder may have
    // been given by a path through a link.
    let resolved = folder
        .canonicalize()
        .map_err(|error| format!("it could not be read ({error})"))?;
    for hold in holds {
        let held = hold
            .path
            .canonicalize()
            .unwrap_or_else(|_| hold.path.clone());
        if held.starts_with(&resolved) || resolved.starts_with(&held) {
            return Err(hold.because.clone());
        }
    }
    if let Some(mounted) = mounted_inside(&resolved) {
        return Err(format!(
            "another filesystem is mounted inside it, at {}",
            mounted.display()
        ));
    }
    // A link inside is removed as a link, and never followed.
    std::fs::remove_dir_all(&resolved).map_err(|error| format!("it could not be removed ({error})"))
}

/// The first folder inside `folder` that is on another filesystem than it.
/// What is mounted there is not the conversation's, whoever mounted it.
#[cfg(unix)]
fn mounted_inside(folder: &Path) -> Option<PathBuf> {
    use std::os::unix::fs::MetadataExt;
    let device = folder.symlink_metadata().ok()?.dev();
    let mut pending = vec![folder.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(metadata) = entry.path().symlink_metadata() else {
                continue;
            };
            if !metadata.is_dir() {
                continue;
            }
            if metadata.dev() != device {
                return Some(entry.path());
            }
            pending.push(entry.path());
        }
    }
    None
}

#[cfg(not(unix))]
fn mounted_inside(_: &Path) -> Option<PathBuf> {
    None
}
