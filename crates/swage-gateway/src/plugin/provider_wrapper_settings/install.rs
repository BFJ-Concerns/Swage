//! A list is fixed until restart, but each new call resolves every entry
//! against the revisions serving at that instant, before any variant draw.

use swage_config::PlacedWrapper;
use swage_plugin::{PluginManifest, Profile};

use super::{in_force, load};
use crate::plugin::{PluginService, PluginServiceError};
use crate::state::AppState;

/// Called under the install lock, both for disclosure and for comparison.
pub(in crate::plugin) async fn install_effects(
    state: &AppState,
    manifest: &PluginManifest,
) -> Result<Vec<String>, PluginServiceError> {
    let live = in_force(state);
    let saved = load(state)
        .await
        .map_err(|error| PluginServiceError::Refused(error.to_string()))?
        .placement;
    let names_plugin = |list: &[PlacedWrapper]| list.iter().any(|p| p.plugin == manifest.name);
    let saved_list = saved.as_ref().ok().map(|list| list.wrappers.as_slice());
    if !names_plugin(live) && !saved_list.is_some_and(names_plugin) {
        if manifest.provides.provider_wrappers.is_empty() {
            return Ok(Vec::new());
        }
        let mut effects = vec![
            "The current wrapper list does not use this plugin. To use a wrapper, select its revision in Settings → Providers and restart Swage.".into(),
        ];
        if saved.is_err() {
            effects.push(UNREADABLE.into());
        }
        return Ok(effects);
    }

    let (_, revision) = state.plugins.install_history(&manifest.name).await?;
    let describe = |list, when| effect(&state.plugins, manifest, revision, list, when);
    let mut effects = vec![describe(live, "immediately after installation")];
    match saved_list {
        Some(list) if list != live => effects.push(describe(list, "after a restart")),
        None => effects.push(UNREADABLE.into()),
        _ => {}
    }
    Ok(effects)
}

const UNREADABLE: &str =
    "The saved wrapper list could not be read. Check Settings → Providers before restarting.";

fn effect(
    plugins: &PluginService,
    manifest: &PluginManifest,
    revision: u32,
    list: &[PlacedWrapper],
    when: &str,
) -> String {
    let mut blocked_before = false;
    let mut blockers = Vec::new();
    let mut changes = Vec::new();
    for placed in list {
        let available = plugins.placement_problem(placed).is_none();
        blocked_before |= !available;
        let label = format!(
            "{} / {} at revision {}",
            placed.plugin, placed.wrapper, placed.revision
        );
        if placed.plugin != manifest.name {
            if !available {
                blockers.push(label);
            }
            continue;
        }
        // A successful install has loaded the package. As in placed_wrapper,
        // only an isolate declaring this wrapper at the exact revision serves.
        let serves = placed.revision == revision
            && matches!(manifest.profile(), Profile::Isolate)
            && manifest
                .provides
                .provider_wrappers
                .iter()
                .any(|wrapper| wrapper.name == placed.wrapper);
        let change = match (available, serves) {
            (true, false) => "will no longer be available",
            (false, true) => "will become available",
            (false, false) => "will still be unavailable",
            (true, true) => "will remain available",
        };
        changes.push(format!("{label} {change}"));
        if !serves {
            blockers.push(label);
        }
    }
    let calls = match (blocked_before, blockers.is_empty()) {
        (false, false) => "The wrapper list will stop all provider calls",
        (true, false) => "The wrapper list will still stop all provider calls",
        (true, true) => "The wrapper list will no longer block provider calls",
        (false, true) => "All required wrappers will be available",
    };
    let details = if changes.is_empty() {
        "This list does not use the plugin.".into()
    } else {
        format!(
            "Installing revision {revision} means {}.",
            changes.join(". ")
        )
    };
    let remedy = if blockers.is_empty() {
        String::new()
    } else {
        format!(
            " Check {} in Settings → Providers. Changes to the list need a restart.",
            blockers.join(", ")
        )
    };
    format!("{calls} {when}. {details}{remedy}")
}
