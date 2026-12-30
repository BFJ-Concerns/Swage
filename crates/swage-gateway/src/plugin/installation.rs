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
use super::control_account::{ControlSettings, Prospect};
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

/// The Plugins page can also install directly, without a prior preview.
pub async fn install_as_shown(
    state: &AppState,
    source: &Path,
    enable: PluginInstallEnablement,
    shown: Option<Shown<'_>>,
) -> Result<PluginSummary, PluginServiceError> {
    install(
        state,
        source,
        enable,
        None,
        shown.map(|shown| Agreement::Page(state, shown)),
    )
    .await
}

pub(crate) async fn install_for_session(
    state: &AppState,
    source: &Path,
    enable: PluginInstallEnablement,
    session_id: Option<Uuid>,
    reviewed: Option<String>,
) -> Result<PluginSummary, PluginServiceError> {
    install(
        state,
        source,
        enable,
        session_id,
        reviewed.map(|digest| Agreement::Agent(state, session_id, digest)),
    )
    .await
}

/// The revision and its enablement commit together, after comparison
/// with the preview or question under the install lock.
async fn install(
    state: &AppState,
    source: &Path,
    enable: PluginInstallEnablement,
    session_id: Option<Uuid>,
    agreement: Option<Agreement<'_>>,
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
    let committed = state
        .plugins
        .install_checked(
            source,
            &reserved,
            session_id,
            PluginProvenance::Installed,
            enable,
            agreement,
        )
        .await?;
    drop(installing);
    choices_changed(state);
    let summary = committed.finish().await;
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

pub(super) fn effective_enablement(
    manifest: &swage_plugin::PluginManifest,
    requested: PluginInstallEnablement,
) -> PluginInstallEnablement {
    if manifest.provides.provider_wrappers.is_empty() {
        requested
    } else {
        PluginInstallEnablement::Unchanged
    }
}

/// A blocking job outlives a dropped join handle. Signal it to stop at
/// the next chunk, whether a turn stopped or an HTTP caller went away.
pub(super) async fn package_work<T: Send + 'static>(
    work: impl FnOnce(&dyn Fn() -> bool) -> Result<T, PluginServiceError> + Send + 'static,
) -> Result<T, PluginServiceError> {
    let stop = tokio_util::sync::CancellationToken::new();
    let _on_drop = stop.clone().drop_guard();
    tokio::task::spawn_blocking(move || work(&|| stop.is_cancelled()))
        .await
        .map_err(|error| PluginServiceError::Refused(error.to_string()))?
}

pub(super) fn digest(
    package: &swage_plugin::PluginPackage,
    stopped: &dyn Fn() -> bool,
) -> Result<String, PluginServiceError> {
    package
        .digest_until(stopped)
        .map_err(|error| PluginServiceError::Refused(error.to_string()))
}

pub(crate) async fn inspect(
    source: &Path,
) -> Result<(swage_plugin::PluginManifest, String), PluginServiceError> {
    let source = source.to_owned();
    package_work(move |stopped| {
        let package = swage_plugin::package::read_package_until(&source, stopped)
            .map_err(super::package_error)?;
        let digest = digest(&package, stopped)?;
        Ok((package.manifest, digest))
    })
    .await
}

/// Called with installs serialised. Read settings here so the final check
/// includes changes made while the package was being copied.
pub(crate) async fn preview(
    state: &AppState,
    manifest: &swage_plugin::PluginManifest,
    digest: &str,
    enable: &PluginInstallEnablement,
    shown_topic_id: Option<Uuid>,
) -> Result<PluginControlPreview, PluginServiceError> {
    let enable = effective_enablement(manifest, enable.clone());
    let prospect = Prospect::Install {
        manifest,
        enable: &enable,
    };
    let topic = account_topic(&enable, shown_topic_id);
    let effects = super::provider_wrapper_settings::install_effects(state, manifest).await?;
    let settings = ControlSettings::read_with(state, topic, None, Some(prospect)).await;
    Ok(settings.preview(
        manifest,
        digest.to_owned(),
        enable,
        state.plugins.summary(&manifest.name),
        topic,
        effects,
    ))
}

pub struct Shown<'a> {
    pub topic_id: Option<Uuid>,
    pub preview: &'a PluginControlPreview,
}

pub(super) enum Agreement<'a> {
    Page(&'a AppState, Shown<'a>),
    Agent(&'a AppState, Option<Uuid>, String),
}

impl Agreement<'_> {
    pub(super) async fn check(
        self,
        manifest: &swage_plugin::PluginManifest,
        digest: &str,
        enable: &PluginInstallEnablement,
    ) -> Result<(), PluginServiceError> {
        match self {
            Self::Page(state, shown) => {
                let now = preview(state, manifest, digest, enable, shown.topic_id).await?;
                if now != *shown.preview {
                    return Err(PluginServiceError::Stale(format!(
                        "What this install would change is no longer what was shown: {}. Nothing was installed. Check the package and install again.",
                        changes_since(shown.preview, &now).join("; ")
                    )));
                }
            }
            Self::Agent(state, session, reviewed) => {
                let now = Review::read(state, manifest, digest, enable, session).await?;
                if swage_core::canonical_json_hash(&now.identity()) != reviewed {
                    return Err(PluginServiceError::Stale("Nothing was installed. The package or what it would change differs from what was approved. Submit a new install request for fresh approval.".into()));
                }
            }
        }
        Ok(())
    }
}

/// An install question also accounts for the conversation's own agent.
pub(crate) struct Review {
    pub preview: PluginControlPreview,
    pub agent: Option<(String, ControlSettings)>,
}

impl Review {
    pub(crate) async fn read(
        state: &AppState,
        manifest: &swage_plugin::PluginManifest,
        digest: &str,
        enable: &PluginInstallEnablement,
        session_id: Option<Uuid>,
    ) -> Result<Self, PluginServiceError> {
        let session = match session_id {
            Some(id) => state.storage.get_session(id).await?,
            None => None,
        };
        let enable = effective_enablement(manifest, enable.clone());
        let topic_id =
            account_topic(&enable, None).or_else(|| session.as_ref().map(|s| s.topic_id));
        let preview = preview(state, manifest, digest, &enable, topic_id).await?;
        let agent = match session {
            Some(session) if Some(session.topic_id) == topic_id => {
                let after = Prospect::Install {
                    manifest,
                    enable: &enable,
                };
                let settings = ControlSettings::read_with(
                    state,
                    topic_id,
                    Some(&session.agent_id),
                    Some(after),
                )
                .await;
                Some((session.agent_id, settings))
            }
            _ => None,
        };
        Ok(Self { preview, agent })
    }

    pub(crate) fn identity(&self) -> serde_json::Value {
        let agent = self.agent.as_ref().map(|(name, settings)| {
            let mut choices = self.preview.clone();
            settings.describe(
                &choices.name,
                &mut choices.web_actions,
                &mut choices.reply_controls,
            );
            settings.describe(
                &choices.name,
                &mut choices.removed_web_actions,
                &mut choices.removed_reply_controls,
            );
            (name, choices)
        });
        serde_json::json!([self.preview, agent])
    }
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
    if shown.provider_call_effects != now.provider_call_effects {
        changes.push("the effect on provider calls has changed".into());
    }
    if shown.controls_topic_id != now.controls_topic_id {
        changes.push("the topic shown for the controls has changed".into());
    }
    if shown.package_digest != now.package_digest {
        changes.push("the package contents have changed".into());
    }
    if changes.is_empty() {
        changes.push(
            "the installed revision, enablement or controls being replaced have changed".into(),
        );
    }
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
