//! The saved list of wrappers around the install's provider calls, as
//! Settings → Providers and the `settings` tool read and change it.
//!
//! The list is `provider-calls.toml` in the data root
//! ([`swage_config::ProviderCallPlacement`]). The gateway takes it up only
//! as it starts, so a save leaves every call passing the wrappers in force
//! ([`super::provider_wrapper`]), and the gateway awaits a restart while the
//! two differ, whether a save or an edit to the file made them. A save is recorded as the configuration change it
//! is, by whoever made it.
//!
//! The file can be edited by hand while a save is under way. A save writes
//! over no edit it can see ([`swage_config::provider_calls`] says how it
//! looks, and the one order it cannot see), and answers from the path: its
//! answer is the list read back from the file once the save is recorded.
//! Where that is not the list it was asked to save, it is refused as a
//! conflict that says what the file holds, and never answered as saved.
//!
//! A wrapper that cannot be met stops every provider call, so one is refused
//! as it is added. One already in the list stays until it is taken out,
//! whatever has become of its plugin: taking it out is a choice about what
//! calls may leave without, and is never made for the person.

mod install;
pub(super) use install::install_effects;

use sha2::{Digest, Sha384};
use swage_config::provider_calls::SaveOutcome;
use swage_config::{PlacedWrapper, ProviderCallPlacement};
use swage_protocol::client::plugin::{
    PlacedProviderWrapper, PlacedWrapperEvidence, ProviderWrapperChoice, ProviderWrapperSettings,
    SaveProviderWrappersRequest,
};

use super::provider_wrapper::PLACEMENT_ENTITY;
use crate::config_change::{ConfigChange, ConfigChangeCaller, record_config_change};
use crate::error::ApiError;
use crate::state::AppState;

/// The saved list, whether it awaits a restart, and what can be added.
pub async fn read(state: &AppState) -> Result<ProviderWrapperSettings, ApiError> {
    let reading = load(state).await?;
    let revision = reading.unreadable_revision();
    Ok(settings(state, reading.placement, revision))
}

/// Whether the saved list differs from the one in force, which a restart
/// settles. A list no start could read is none it would take up.
pub async fn restart_required(state: &AppState) -> Result<bool, ApiError> {
    Ok(awaits_restart(state, &load(state).await?.placement))
}

fn awaits_restart(state: &AppState, saved: &Result<ProviderCallPlacement, String>) -> bool {
    saved
        .as_ref()
        .is_ok_and(|saved| saved.wrappers != in_force(state))
}

/// Replace the saved list with `request`'s, to be taken up at the next
/// start, and record the change. Refused where the request says which list
/// it was made from and another has been saved since: it would undo that
/// change without its author knowing. Refused too where the file holds
/// something that cannot be read as a list and the request does not say it
/// was made from what was read of it, since it would write over that unseen.
pub async fn save(
    state: &AppState,
    request: SaveProviderWrappersRequest,
    caller: ConfigChangeCaller<'_>,
) -> Result<ProviderWrapperSettings, ApiError> {
    if caller.made_by_an_agent() && request.replaces.is_none() {
        return Err(ApiError::validation(
            "Nothing was saved. The original list of provider call wrappers is missing (replaces)."
                .into(),
        ));
    }
    let config_update = state.config_updates.clone().lock_owned().await;
    let placement = ProviderCallPlacement {
        wrappers: placed(request.wrappers),
    };
    placement
        .check_each_placed_once()
        .map_err(ApiError::validation)?;
    let reading = load(state).await?;
    let prior = &reading.placement;
    let kept: &[PlacedWrapper] = match prior {
        Ok(prior) if request.replace_unreadable.is_none() => &prior.wrappers,
        Ok(_) => return Err(changed()),
        Err(_)
            if request.replaces.as_deref() == Some(&[])
                && request.replace_unreadable.is_some()
                && request.replace_unreadable == reading.unreadable_revision() =>
        {
            &[]
        }
        Err(problem) => {
            return Err(ApiError::new(
                swage_protocol::client::error::ErrorCode::Conflict,
                format!(
                    "Nothing was saved: the saved list cannot be read, and this would have \
                     replaced it: {problem}. Put the file right, or read the list and save \
                     from what it shows to replace it."
                ),
            ));
        }
    };
    if let Some(replaces) = request.replaces
        && placed(replaces) != kept
    {
        return Err(changed());
    }
    // An install compares the saved list before committing its revision.
    // Keep that comparison and this save in order, even if the caller
    // disconnects during the write. Take locks in the Settings order.
    let catalogue = state.plugins.hold_installs().await;
    if let Some(problem) = placement
        .wrappers
        .iter()
        .filter(|placed| !kept.contains(placed))
        .find_map(|placed| state.plugins.placement_problem(placed))
    {
        return Err(ApiError::validation(format!(
            "nothing was saved, since every model call would be stopped after a restart: {problem}"
        )));
    }

    if prior.as_ref() == Ok(&placement) {
        return Ok(settings(state, Ok(placement), None));
    }

    // A stopped call can abandon the lock wait or the read. From the
    // write onwards, shutdown waits for publication and the audit entry.
    let expected = reading.bytes.ok_or_else(changed)?;
    let prior_state = prior.as_ref().ok().map(snapshot);
    let (source, session_id) = caller.audit_fields();
    let source = source.to_owned();
    let changes = state.committed_changes.clone();
    let state = state.clone();
    changes
        .spawn(async move {
            let _config_update = config_update;
            let _catalogue = catalogue;
            let state = &state;
            if let Confirmation::Uncertain(reason) = write(state, placement.clone(), expected).await? {
                // Startup compares with the last confirmed configuration
                // change. This attempt is evidence of intent only.
                let recorded = state.storage.create_audit_event(swage_storage::NewAuditEvent {
                    id: uuid::Uuid::new_v4().to_string(),
                    session_id,
                    entity_kind: PLACEMENT_ENTITY.into(),
                    entity_id: swage_config::PROVIDER_CALLS_FILE.into(),
                    event_kind: "configuration_change_attempt".into(),
                    summary: "The save of the provider call wrappers could not be confirmed".into(),
                    metadata: serde_json::json!({
                        "action": "save_provider_wrappers",
                        "source": source,
                        "outcome": "uncertain",
                        "reason": reason.to_string(),
                        "prior_state": prior_state,
                        "attempted_state": snapshot(&placement),
                    }),
                }).await;
                let _ = state.broadcast.send(swage_protocol::client::websocket::ServerEvent::SettingsChanged);
                if let Err(error) = recorded {
                    tracing::error!(%error, "Could not record an unconfirmed provider wrapper save");
                }
                return Err(ApiError::new(swage_protocol::client::error::ErrorCode::SaveUnconfirmed,
                    "Swage could not confirm whether the wrapper list was saved. Reload the list and check which changes are still needed before saving again."));
            }
            #[cfg(test)]
            crate::settings::config_write_pause::wait(&ProviderCallPlacement::path(
                &state.config_root,
            ))
            .await;
            record_config_change(
                state,
                ConfigChange {
                    entity_kind: PLACEMENT_ENTITY,
                    entity_id: swage_config::PROVIDER_CALLS_FILE,
                    action: "save_provider_wrappers",
                    source: &source,
                    session_id,
                    summary: "What stands around provider calls changed, from the next start",
                    prior_state,
                    new_state: Some(snapshot(&placement)),
                },
            )
            .await?;
            let _ = state
                .broadcast
                .send(swage_protocol::client::websocket::ServerEvent::SettingsChanged);
            // The answer is what the path holds now, which an edit made
            // since the write may have changed.
            let reading = load(state).await?;
            if reading.placement.as_ref() != Ok(&placement) {
                return Err(not_at_the_path(
                    &reading,
                    &format!(
                        "Your list was saved, and {} has been changed again since.",
                        file(state)
                    ),
                ));
            }
            Ok(settings(state, reading.placement, None))
        })
        .await
        .map_err(|error| ApiError::internal(error.to_string()))?
}

fn placed(chosen: Vec<ProviderWrapperChoice>) -> Vec<PlacedWrapper> {
    chosen
        .into_iter()
        .map(|chosen| PlacedWrapper {
            plugin: chosen.plugin,
            wrapper: chosen.wrapper,
            revision: chosen.revision,
        })
        .collect()
}

fn snapshot(placement: &ProviderCallPlacement) -> serde_json::Value {
    serde_json::to_value(placement).expect("a placement serialises")
}

fn changed() -> ApiError {
    ApiError::new(
        swage_protocol::client::error::ErrorCode::Conflict,
        "Nothing was saved: the saved list has changed since it was read here. Check it as it is now, then make your change again.",
    )
}

struct Reading {
    placement: Result<ProviderCallPlacement, String>,
    bytes: Option<Vec<u8>>,
}

impl Reading {
    // Only a complete read that failed to parse can authorise replacement.
    fn unreadable_revision(&self) -> Option<String> {
        self.placement.as_ref().err()?;
        Some(
            Sha384::digest(self.bytes.as_ref()?)
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect(),
        )
    }
}

async fn load(state: &AppState) -> Result<Reading, ApiError> {
    let root = state.config_root.clone();
    tokio::task::spawn_blocking(move || match ProviderCallPlacement::read_bytes(&root) {
        Ok(bytes) => Reading {
            placement: ProviderCallPlacement::from_bytes(
                &ProviderCallPlacement::path(&root),
                &bytes,
            )
            .map_err(|problem| problem.to_string()),
            bytes: Some(bytes),
        },
        Err(problem) => Reading {
            placement: Err(problem.to_string()),
            bytes: None,
        },
    })
    .await
    .map_err(|error| ApiError::internal(error.to_string()))
}

enum Confirmation {
    Saved,
    Uncertain(std::io::ErrorKind),
}

async fn write(
    state: &AppState,
    placement: ProviderCallPlacement,
    expected: Vec<u8>,
) -> Result<Confirmation, ApiError> {
    let root = state.config_root.clone();
    let outcome =
        tokio::task::spawn_blocking(move || placement.save_if_unchanged(&root, &expected))
            .await
            .map_err(|error| ApiError::internal(error.to_string()))?
            .map_err(|problem| ApiError::validation(problem.to_string()))?;
    let file = file(state);
    let happened = match outcome {
        SaveOutcome::Saved => return Ok(Confirmation::Saved),
        SaveOutcome::Unconfirmed(reason) => return Ok(Confirmation::Uncertain(reason)),
        SaveOutcome::Locked => {
            return Err(conflict(format!(
                "Nothing was saved: another program holds a lock on {file}, which it may be \
                 editing. Save again when it has finished."
            )));
        }
        SaveOutcome::Changed => format!(
            "Nothing was saved: {file} was changed as the list was about to be written, and \
             the change is left as it was made."
        ),
        SaveOutcome::Replaced => format!(
            "Nothing was saved: another file took the place of {file} while the list was being \
             written, as some editors put one there to save, and that file is left as it is."
        ),
        SaveOutcome::Overwritten => format!(
            "Your list was not saved: something else wrote to {file} at the same moment, and \
             the file is left as it then stood."
        ),
    };
    Err(not_at_the_path(&load(state).await?, &happened))
}

/// The refusal of a save whose list is not the one at the path: what
/// `happened` to the file, and what the file holds as `now` read it.
fn not_at_the_path(now: &Reading, happened: &str) -> ApiError {
    let holds = match &now.placement {
        Ok(placement) if placement.wrappers.is_empty() => "It now lists no wrappers.".to_owned(),
        Ok(placement) => format!(
            "It now lists {}.",
            placement
                .wrappers
                .iter()
                .map(|placed| format!(
                    "{} · {} · revision {}",
                    placed.wrapper, placed.plugin, placed.revision
                ))
                .collect::<Vec<_>>()
                .join(", then ")
        ),
        Err(problem) => format!("It cannot now be read as a list: {problem}."),
    };
    conflict(format!("{happened} {holds}"))
}

fn conflict(message: String) -> ApiError {
    ApiError::new(swage_protocol::client::error::ErrorCode::Conflict, message)
}

/// The path of the file the list is kept in, as a person is shown it.
fn file(state: &AppState) -> String {
    ProviderCallPlacement::path(&state.config_root)
        .display()
        .to_string()
}

/// The wrappers the gateway started with.
fn in_force(state: &AppState) -> &[PlacedWrapper] {
    state
        .provider_calls
        .as_ref()
        .map(|wrapper| wrapper.placement())
        .unwrap_or_default()
}

fn settings(
    state: &AppState,
    saved: Result<ProviderCallPlacement, String>,
    unreadable_revision: Option<String>,
) -> ProviderWrapperSettings {
    let restart_required = awaits_restart(state, &saved);
    let (saved, problem) = match saved {
        Ok(placement) => (placement.wrappers, None),
        Err(problem) => (Vec::new(), Some(problem)),
    };
    ProviderWrapperSettings {
        file: file(state),
        restart_required,
        saved: saved
            .iter()
            .map(|placed| described(state, placed))
            .collect(),
        problem,
        unreadable_revision,
        offered: state
            .plugins
            .offered_wrappers()
            .into_iter()
            .map(|offered| ProviderWrapperChoice {
                plugin: offered.plugin,
                wrapper: offered.wrapper,
                revision: offered.revision,
            })
            .collect(),
    }
}

/// `placed` with whether it can be met now and what it is handed.
pub(super) fn described(state: &AppState, placed: &PlacedWrapper) -> PlacedProviderWrapper {
    PlacedProviderWrapper {
        plugin: placed.plugin.clone(),
        wrapper: placed.wrapper.clone(),
        revision: placed.revision,
        problem: state.plugins.placement_problem(placed),
        evidence: state
            .plugins
            .placed_evidence(placed)
            .into_iter()
            .map(|declared| PlacedWrapperEvidence {
                name: declared.name,
                path: declared.path,
                max_age_seconds: declared.max_age_seconds,
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests;
