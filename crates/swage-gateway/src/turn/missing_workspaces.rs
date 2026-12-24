//! Tells the person, in the conversation, that a folder their topic has
//! attached is not at its path.
//!
//! The notice goes into the thread as the turn begins, ahead of any work: a
//! turn whose working folder is gone runs in the session's scratch folder,
//! and a person who moved their project has to learn that from Swage before
//! they read what was done there. It is given once for each disappearance.
//! The session keeps the paths it has been told of, and a folder that comes
//! back leaves that list, so its going again is told again. The agent is told
//! of the folder's absence as of any other change to where it is.

use std::collections::BTreeSet;

use swage_storage::{MessageOrigin, Session};

use super::{AppState, GatewayError, MissingWorkspace, Uuid};
use crate::service::{PlatformMessage, append_platform_message};

/// The session metadata key holding the missing folders this session has been
/// told of, each as [`absence`] writes it.
const TOLD_MISSING_METADATA_KEY: &str = "told_missing_workspaces";

/// Record and announce a notice of the `missing` folders the session has not
/// been told of, and bring what it has been told up to date.
pub(super) async fn tell_missing_workspaces(
    state: &AppState,
    session: &Session,
    thread_id: Uuid,
    missing: &[MissingWorkspace],
) -> Result<(), GatewayError> {
    let told: BTreeSet<String> = session
        .metadata
        .as_ref()
        .and_then(|metadata| metadata.get(TOLD_MISSING_METADATA_KEY))
        .and_then(|told| serde_json::from_value(told.clone()).ok())
        .unwrap_or_default();
    let now: BTreeSet<String> = missing.iter().map(absence).collect();
    if now == told {
        return Ok(());
    }
    let untold: Vec<_> = missing
        .iter()
        .filter(|workspace| !told.contains(&absence(workspace)))
        .collect();
    if !untold.is_empty() {
        append_platform_message(
            state,
            PlatformMessage {
                session_id: session.id,
                thread_id,
                // No turn's own: a delivered platform row that closes a turn
                // with no reply is read as that turn's account of its ending.
                turn_id: None,
                agent_id: session.agent_id.clone(),
                origin: MessageOrigin::Platform,
                content: notice(&untold),
            },
        )
        .await?;
    }
    state
        .storage
        .set_session_metadata_key(
            session.id,
            TOLD_MISSING_METADATA_KEY,
            serde_json::json!(now),
        )
        .await?;
    Ok(())
}

/// What the session is told of, as it is kept: the folder's path, and where
/// that leads now, so that a path which comes to lead somewhere, or somewhere
/// else, is told anew.
fn absence(workspace: &MissingWorkspace) -> String {
    let path = workspace.path.display();
    match &workspace.leads_to {
        Some(place) => format!("{path} -> {}", place.display()),
        None => path.to_string(),
    }
}

fn notice(missing: &[&MissingWorkspace]) -> String {
    let mut lines: Vec<String> = missing
        .iter()
        .map(|workspace| {
            let consequence = if workspace.is_working_folder {
                "It is the folder this conversation works in. Until it is found, work here goes into a separate scratch folder, not into your project."
            } else {
                "This conversation goes on without it."
            };
            let (label, path) = (&workspace.label, workspace.path.display());
            match &workspace.leads_to {
                Some(place) => format!(
                    "The folder “{label}” is not the one you attached: `{path}` now leads to `{}`. Agents are not given that place unless you accept it. {consequence}",
                    place.display()
                ),
                None => format!("The folder “{label}” is no longer at `{path}`. {consequence}"),
            }
        })
        .collect();
    lines.push(
        "If a folder has moved, open the topic's settings, choose **Folders** and say where it is now, or accept the place its path leads to. If you put it back where it was, your next message uses it again."
            .to_owned(),
    );
    lines.join("\n\n")
}

#[cfg(test)]
mod tests;
