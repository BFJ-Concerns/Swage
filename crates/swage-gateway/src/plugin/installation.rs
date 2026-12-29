//! Installing, enabling and listing plugins as one service: the settings
//! surface (`/api/plugins`) and the `plugin_package` tool both call it, so
//! a package installed and enabled either way meets the same checks, leaves
//! the same audit records and is reported with the same placements.
//!
//! An install may enable the plugin in the same act, so a package is put to
//! use without a second step. Every summary returned carries the turn-graph
//! placements the package declares with what became of each: after a change,
//! from the composition the turn graph then serves; in the list, from what
//! that composition would be now, and listing records nothing.

use std::path::Path;

use swage_protocol::client::plugin::{
    PluginControlPreview, PluginInstallEnablement, PluginListResponse, PluginProvenance,
    PluginSummary, ProviderCallPlacement,
};
use swage_protocol::client::turn_graph::DeclaredPlacement;
use uuid::Uuid;

use super::PluginServiceError;
use super::control_account::{ControlSettings, Prospect, SettingsLayers};
use crate::state::AppState;

/// Every installed plugin, each with what became of its placements, and
/// what stands around the install's provider calls.
pub async fn list(state: &AppState) -> Result<PluginListResponse, PluginServiceError> {
    list_for_topic(state, None).await
}

pub(crate) async fn list_for_topic(
    state: &AppState,
    topic_id: Option<Uuid>,
) -> Result<PluginListResponse, PluginServiceError> {
    let mut response = {
        let _installing = state.plugins.install_lock.lock().await;
        let mut response = state.plugins.list_installed().await?;
        response.provider_calls = provider_call_placement(state);
        response
    };
    let composed = state.turn_graph.placements_as_read().await;
    let settings = ControlSettings::read(state, topic_id, None).await;
    for summary in &mut response.plugins {
        settings.describe(
            &summary.name,
            &mut summary.provides.web_actions,
            &mut summary.provides.reply_controls,
        );
        attach_outcomes(summary, &composed);
    }
    Ok(response)
}

/// The placement the gateway started with, each wrapper with whether it
/// can be met now.
fn provider_call_placement(state: &AppState) -> ProviderCallPlacement {
    ProviderCallPlacement {
        file: swage_config::ProviderCallPlacement::path(&state.config_root)
            .display()
            .to_string(),
        wrappers: state
            .provider_calls
            .as_ref()
            .map(|wrapper| wrapper.placement())
            .unwrap_or_default()
            .iter()
            .map(|placed| super::provider_wrapper_settings::described(state, placed))
            .collect(),
    }
}

/// Install the package at `source` on this host as a new revision of
/// its plugin, then enable it as `enable` says. `session_id` names the
/// session the change is recorded against; none for the settings surface.
///
/// A topic must exist before anything is installed. The revision and
/// requested enablement commit together.
pub async fn install(
    state: &AppState,
    source: &Path,
    enable: PluginInstallEnablement,
    session_id: Option<Uuid>,
) -> Result<PluginSummary, PluginServiceError> {
    if source.as_os_str().is_empty() {
        return Err(PluginServiceError::Refused(
            "source_path must name the package directory".to_owned(),
        ));
    }
    let reserved = super::built_in_tool_names(state);
    let installing = state.plugins.install_lock.lock().await;
    let topic_id = if let PluginInstallEnablement::Topic { topic_id } = enable {
        require_topic(state, topic_id).await?;
        Some(topic_id)
    } else {
        None
    };
    let summary = state
        .plugins
        .install_from(
            source,
            &reserved,
            session_id,
            PluginProvenance::Installed,
            enable,
        )
        .await?;
    drop(installing);
    choices_changed(state);
    Ok(with_placements(state, summary, topic_id).await)
}

/// The topic an install's controls are accounted for in: the one chosen on
/// the page, or else the one the install enables the plugin in.
fn account_topic(enable: &PluginInstallEnablement, shown_topic_id: Option<Uuid>) -> Option<Uuid> {
    shown_topic_id.or(match enable {
        PluginInstallEnablement::Topic { topic_id } => Some(*topic_id),
        PluginInstallEnablement::Install | PluginInstallEnablement::Unchanged => None,
    })
}

/// The controls of the page the package of `manifest` declares, each with
/// who serves it once the package is installed and enabled as `enable`
/// says: for the installation, and in the topic [`account_topic`] gives.
pub(crate) async fn preview(
    state: &AppState,
    manifest: &swage_plugin::PluginManifest,
    enable: &PluginInstallEnablement,
    shown_topic_id: Option<Uuid>,
) -> PluginControlPreview {
    let prospect = Prospect::Install { manifest, enable };
    ControlSettings::read_with(
        state,
        account_topic(enable, shown_topic_id),
        None,
        Some(prospect),
    )
    .await
    .preview(manifest)
}

/// What a person was shown before an install: the [`preview`], and the
/// topic chosen on the page it was made for.
pub struct Shown<'a> {
    pub topic_id: Option<Uuid>,
    pub preview: &'a PluginControlPreview,
}

/// [`install`] for a person who was shown what the package would change
/// (`shown`). The package is read again when it is installed, and the
/// plugins and settings beside it may have changed too. Where the copy taken
/// for the install would now be previewed differently, the install is
/// refused, naming the difference, and nothing changes until they have seen
/// it.
pub async fn install_as_shown(
    state: &AppState,
    source: &Path,
    enable: PluginInstallEnablement,
    shown: Option<Shown<'_>>,
) -> Result<PluginSummary, PluginServiceError> {
    let Some(shown) = shown else {
        return install(state, source, enable, None).await;
    };
    let reserved = super::built_in_tool_names(state);
    let installing = state.plugins.install_lock.lock().await;
    let topic_id = if let PluginInstallEnablement::Topic { topic_id } = enable {
        require_topic(state, topic_id).await?;
        Some(topic_id)
    } else {
        None
    };
    let layers = SettingsLayers::read(state, account_topic(&enable, shown.topic_id), None).await;
    let asked = enable.clone();
    let summary = state
        .plugins
        .install_checked(
            source,
            &reserved,
            None,
            PluginProvenance::Installed,
            enable,
            &|manifest| {
                let prospect = Prospect::Install {
                    manifest,
                    enable: &asked,
                };
                let now = layers
                    .clone()
                    .over(&state.plugins, Some(prospect))
                    .preview(manifest);
                if now == *shown.preview {
                    return Ok(());
                }
                Err(PluginServiceError::Stale(format!(
                    "What this install would change is no longer what was shown: {}. Nothing was installed. Check the controls listed and install again.",
                    changes_since(shown.preview, &now).join("; ")
                )))
            },
        )
        .await?;
    drop(installing);
    choices_changed(state);
    Ok(with_placements(state, summary, topic_id).await)
}

/// How the preview `now` differs from the one `shown`, in words.
fn changes_since(shown: &PluginControlPreview, now: &PluginControlPreview) -> Vec<String> {
    let mut changes = Vec::new();
    if shown.name != now.name {
        changes.push(format!(
            "the package is now plugin {}, where plugin {} was shown",
            now.name, shown.name
        ));
    }
    // Each control by its name, with its label and the whole of what was
    // said of it.
    fn compare<'a, T: PartialEq>(
        shown: &'a [T],
        now: &'a [T],
        name: impl Fn(&'a T) -> &'a str,
        label: impl Fn(&'a T) -> &'a str,
        does: &str,
        changes: &mut Vec<String>,
    ) {
        let labels = |from: &'a [T], other: &'a [T]| -> Vec<&'a str> {
            from.iter()
                .filter(|control| !other.iter().any(|there| name(there) == name(control)))
                .map(&label)
                .collect()
        };
        let new = labels(now, shown);
        if !new.is_empty() {
            changes.push(format!("it now also {does} {}", new.join(", ")));
        }
        let lost = labels(shown, now);
        if !lost.is_empty() {
            changes.push(format!("it no longer {does} {}", lost.join(", ")));
        }
        for control in now {
            if let Some(before) = shown.iter().find(|there| name(there) == name(control))
                && before != control
            {
                changes.push(format!(
                    "what was shown of {} no longer holds",
                    label(control)
                ));
            }
        }
    }
    compare(
        &shown.web_actions,
        &now.web_actions,
        |action| &action.name,
        |action| &action.label,
        "offers to replace",
        &mut changes,
    );
    compare(
        &shown.reply_controls,
        &now.reply_controls,
        |button| &button.name,
        |button| &button.label,
        "adds the reply button",
        &mut changes,
    );
    changes
}

/// Enable or disable the installed plugin `name` for the install
/// (`topic_id` none) or one topic, recorded against `session_id`.
pub async fn set_enablement(
    state: &AppState,
    name: &str,
    topic_id: Option<Uuid>,
    enabled: bool,
    session_id: Option<Uuid>,
) -> Result<PluginSummary, PluginServiceError> {
    let installing = state.plugins.install_lock.lock().await;
    if let Some(topic_id) = topic_id {
        if !state.plugins.read().contains_key(name) {
            return Err(PluginServiceError::NotFound(name.to_owned()));
        }
        require_topic(state, topic_id).await?;
    }
    let summary = state
        .plugins
        .set_enablement_locked(name, topic_id, enabled, session_id)
        .await?;
    drop(installing);
    choices_changed(state);
    Ok(with_placements(state, summary, topic_id).await)
}

/// An open Settings page may be in another browser than the one that
/// changed the tools. Refresh its pickers just as for a model change.
fn choices_changed(state: &AppState) {
    let _ = state
        .broadcast
        .send(swage_protocol::client::websocket::ServerEvent::SettingsChanged);
}

pub(crate) async fn remove(
    state: &AppState,
    name: &str,
    caller: crate::config_change::ConfigChangeCaller<'_>,
) -> Result<(), PluginServiceError> {
    state.plugins.remove(name, caller).await?;
    choices_changed(state);
    Ok(())
}

/// Delete a topic and discard its in-memory plugin decisions. Names the
/// sessions that went with it, or `None` where a workflow run in it is still
/// open and nothing was deleted.
pub(crate) async fn delete_topic(
    state: &AppState,
    id: Uuid,
) -> Result<Option<Vec<Uuid>>, swage_core::GatewayError> {
    let _installing = state.plugins.install_lock.lock().await;
    let Some(sessions) = crate::service::TopicService::for_gateway(state)
        .delete_topic(id)
        .await?
    else {
        return Ok(None);
    };
    for plugin in state.plugins.write().values_mut() {
        plugin.enabled_topics.remove(&id);
        plugin.disabled_topics.remove(&id);
    }
    Ok(Some(sessions))
}

/// `summary` with what became of each placement its package declares,
/// against the composition the turn graph serves now.
pub async fn with_placements(
    state: &AppState,
    mut summary: PluginSummary,
    topic_id: Option<Uuid>,
) -> PluginSummary {
    ControlSettings::read(state, topic_id, None).await.describe(
        &summary.name,
        &mut summary.provides.web_actions,
        &mut summary.provides.reply_controls,
    );
    attach_outcomes(&mut summary, &state.turn_graph.placements().await);
    summary
}

/// How an enablement scope reads in a message.
pub fn scope_label(topic_id: Option<Uuid>) -> String {
    topic_id.map_or_else(
        || "the install".to_owned(),
        |topic| format!("topic {topic}"),
    )
}

async fn require_topic(state: &AppState, topic_id: Uuid) -> Result<(), PluginServiceError> {
    match state.topic_store.get(topic_id).await? {
        Some(_) => Ok(()),
        None => Err(PluginServiceError::TopicNotFound(topic_id)),
    }
}

/// Give each placement in `summary` the outcome the composition reached for
/// it. The composition takes a package's placements in the order its
/// manifest declares them, so the two lists pair in order; a placement the
/// composition does not hold — its package serves nowhere — keeps none.
fn attach_outcomes(summary: &mut PluginSummary, composed: &[DeclaredPlacement]) {
    let mut composed = composed.iter().filter(|declared| {
        declared.source.plugin == summary.name && declared.source.revision == summary.revision
    });
    for placement in &mut summary.placements {
        placement.outcome = composed
            .next()
            .filter(|declared| declared.placement == placement.placement)
            .map(|declared| declared.outcome.clone());
    }
}

#[cfg(test)]
mod tests;
