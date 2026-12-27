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
//! A wrapper that cannot be met stops every provider call, so one is refused
//! as it is added. One already in the list stays until it is taken out,
//! whatever has become of its plugin: taking it out is a choice about what
//! calls may leave without, and is never made for the person.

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
    Ok(settings(state, load(state).await?))
}

/// Whether the saved list differs from the one in force, which a restart
/// settles. A list no start could read is none it would take up.
pub async fn restart_required(state: &AppState) -> Result<bool, ApiError> {
    Ok(awaits_restart(state, &load(state).await?))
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
    let _config_update = state.config_updates.lock().await;
    let placement = ProviderCallPlacement {
        wrappers: placed(request.wrappers),
    };
    placement
        .check_each_placed_once()
        .map_err(ApiError::validation)?;
    let prior = load(state).await?;
    // A file that cannot be read as a list is not an empty list. A save made
    // from what was read of it was told so and replaces it, as the page says
    // it will; one that names no list it was made from would write over what
    // was put there by hand without anybody having been told.
    let kept: &[PlacedWrapper] = match &prior {
        Ok(prior) => prior.wrappers.as_slice(),
        Err(problem) if request.replaces.is_none() => {
            return Err(ApiError::new(
                swage_protocol::client::error::ErrorCode::Conflict,
                format!(
                    "Nothing was saved: the saved list cannot be read, and this would have \
                     replaced it: {problem}. Put the file right, or read the list and save \
                     from what it shows to replace it."
                ),
            ));
        }
        Err(_) => &[],
    };
    if let Some(replaces) = request.replaces
        && placed(replaces) != kept
    {
        return Err(ApiError::new(
            swage_protocol::client::error::ErrorCode::Conflict,
            "Nothing was saved: the saved list has changed since it was read here. Check it as it is now, then make your change again.",
        ));
    }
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

    if prior.as_ref() != Ok(&placement) {
        write(state, placement.clone()).await?;
        let (source, session_id) = caller.audit_fields();
        record_config_change(
            state,
            ConfigChange {
                entity_kind: PLACEMENT_ENTITY,
                entity_id: swage_config::PROVIDER_CALLS_FILE,
                action: "save_provider_wrappers",
                source,
                session_id,
                summary: "What stands around provider calls changed, from the next start",
                prior_state: prior.as_ref().ok().map(snapshot),
                new_state: Some(snapshot(&placement)),
            },
        )
        .await?;
        let _ = state
            .broadcast
            .send(swage_protocol::client::websocket::ServerEvent::SettingsChanged);
    }
    Ok(settings(state, Ok(placement)))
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

/// The file's list, or why it cannot be read as one.
async fn load(state: &AppState) -> Result<Result<ProviderCallPlacement, String>, ApiError> {
    let root = state.config_root.clone();
    tokio::task::spawn_blocking(move || {
        ProviderCallPlacement::load(&root).map_err(|problem| problem.to_string())
    })
    .await
    .map_err(|error| ApiError::internal(error.to_string()))
}

async fn write(state: &AppState, placement: ProviderCallPlacement) -> Result<(), ApiError> {
    let root = state.config_root.clone();
    tokio::task::spawn_blocking(move || placement.save(&root))
        .await
        .map_err(|error| ApiError::internal(error.to_string()))?
        .map_err(|problem| ApiError::validation(problem.to_string()))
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
) -> ProviderWrapperSettings {
    let restart_required = awaits_restart(state, &saved);
    let (saved, problem) = match saved {
        Ok(placement) => (placement.wrappers, None),
        Err(problem) => (Vec::new(), Some(problem)),
    };
    ProviderWrapperSettings {
        file: ProviderCallPlacement::path(&state.config_root)
            .display()
            .to_string(),
        restart_required,
        saved: saved
            .iter()
            .map(|placed| described(state, placed))
            .collect(),
        problem,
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
