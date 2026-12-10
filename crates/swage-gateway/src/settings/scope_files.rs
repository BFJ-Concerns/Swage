//! Whether a change to the install's providers leaves every topic's and
//! agent's own configuration file loading.
//!
//! A topic or agent file may set a model row on a provider the install
//! defines, and what such a row may set depends on that provider's
//! protocol. A change to the protocol is checked here against every such
//! file, so a save that would make one refuse to load — and with it every
//! turn in its scope — is refused instead, naming the file and the setting.

use std::path::{Path, PathBuf};

use swage_config::{RESERVED_WORKFLOW_AGENT_ID, ResolvedConfig};
use swage_core::scope::ScopeLocation;

/// What the topic and agent files that load under `previous` would refuse
/// under `next`, one line per refusal, each naming the files it was read
/// from. A file that already refused under `previous` is not this change's
/// doing and is left out.
pub(super) fn files_refused_after(
    root: &Path,
    previous: &ResolvedConfig,
    next: &ResolvedConfig,
) -> Vec<String> {
    let mut refusals: Vec<String> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for layers in scope_layers(root) {
        let resolve = |running: &ResolvedConfig| {
            swage_config::overlay_scope_layers(running.clone(), root, &layers.scope, &layers.agent)
        };
        if resolve(previous).is_err() {
            continue;
        }
        // A topic's own refusal is met again under each of its agents;
        // it is named once, against the topic's file, which comes first.
        if let Err(error) = resolve(next)
            && seen.insert(error.to_string())
        {
            let files = layers
                .files
                .iter()
                .map(|file| file.display().to_string())
                .collect::<Vec<_>>()
                .join(" and ");
            refusals.push(format!("{files}: {error}"));
        }
    }
    refusals
}

/// A scope and agent whose layers include a file of their own, with those
/// files.
struct ScopeLayers {
    scope: ScopeLocation,
    agent: String,
    files: Vec<PathBuf>,
}

/// Every scope and agent whose layers include a file of their own: a
/// topic's file alone (under the reserved workflow identity, which has no
/// agent layer), then each agent's file beneath it or the general scope.
fn scope_layers(root: &Path) -> Vec<ScopeLayers> {
    let mut scopes = vec![ScopeLocation::General];
    scopes.extend(
        subdirectories(&root.join("topics"))
            .into_iter()
            .map(ScopeLocation::topic),
    );
    let mut layers = Vec::new();
    for scope in scopes {
        let scope_file = Some(scope.data_dir(root).join("config.toml"))
            .filter(|file| !scope.is_general() && file.is_file());
        if let Some(file) = &scope_file {
            layers.push(ScopeLayers {
                scope: scope.clone(),
                agent: RESERVED_WORKFLOW_AGENT_ID.to_owned(),
                files: vec![file.clone()],
            });
        }
        for agent in subdirectories(&scope.data_dir(root).join("agents")) {
            let agent_file = scope.agent_dir(root, &agent).join("config.toml");
            if agent_file.is_file() {
                layers.push(ScopeLayers {
                    scope: scope.clone(),
                    agent,
                    files: scope_file.iter().cloned().chain([agent_file]).collect(),
                });
            }
        }
    }
    layers
}

fn subdirectories(directory: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect();
    names.sort();
    names
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::json;
    use swage_storage::{SqliteStorage, Storage, TopicStore};

    use crate::state::AppState;
    use crate::test_support::SwageHomeGuard;

    fn settings(protocol: &str) -> swage_protocol::client::settings::SaveSettingsRequest {
        serde_json::from_value(json!({
            "default_provider": "local",
            "providers": {"local": {"protocol": protocol, "base_url": "http://127.0.0.1:65535/v1"}},
            "default_model": "local:plain",
            "models": {"local:plain": {"provider_id": "local", "model_id": "plain", "aliases": []}},
            "generation_presets": {},
        }))
        .unwrap()
    }

    /// A topic's or agent's row asking for short replies on a Responses
    /// provider keeps loading: a change of that provider's protocol to one
    /// that carries no reply length is refused, naming the file, until the
    /// row is changed, and an unrelated save still goes through.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_protocol_change_that_would_refuse_a_scope_file_is_refused() {
        let home = SwageHomeGuard::new();
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let state = AppState::new_with_config_root(
            Arc::clone(&storage) as Arc<dyn Storage>,
            storage as Arc<dyn TopicStore>,
            Arc::new(crate::test_support::MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            home.path().to_path_buf(),
        );
        crate::settings::save_settings(&state, settings("openai-responses"))
            .await
            .unwrap();
        let row = "[models.entries.brief]\nprovider_id = \"local\"\nmodel_id = \"plain\"\n\
                   [models.entries.brief.capabilities]\nshort_replies = true\n";
        let files = [
            home.path().join("topics/orchard/config.toml"),
            home.path().join("general/agents/scribe/config.toml"),
        ];
        for file in &files {
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, row).unwrap();

            let error = crate::settings::save_settings(&state, settings("openai"))
                .await
                .unwrap_err()
                .to_string();
            assert!(error.contains(&file.display().to_string()), "{error}");
            assert!(error.contains("short_replies"), "{error}");
            assert_eq!(
                state.active_config().providers.entries["local"].protocol,
                swage_config::Protocol::OpenAiResponses
            );
            crate::settings::save_settings(&state, settings("openai-responses"))
                .await
                .unwrap();
            std::fs::remove_file(file).unwrap();
        }
        crate::settings::save_settings(&state, settings("openai"))
            .await
            .unwrap();
    }
}
