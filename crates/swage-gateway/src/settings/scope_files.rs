//! Whether a change to the install's providers leaves every topic's and
//! agent's own configuration file loading.
//!
//! A topic or agent file may set a model row on a provider the install
//! defines, and what such a row may set depends on that provider's
//! protocol; it may also name a provider or model the install defines. A
//! change to a protocol, or the removal of a provider or model, is checked
//! here against every such file the loader finds, so a save that would
//! make one refuse to load — and with it every turn in its scope — is
//! refused instead, naming each file and setting.

use std::path::{Path, PathBuf};

use swage_config::{ConfigProblemKind, ResolvedConfig};
use swage_core::scope::ScopeLocation;

/// Each previously usable scope must still load on both the running
/// catalogue and the one the gateway will load on restart. Check each
/// distinct pair once, even when a scope breaks in both.
pub(super) fn refusals(
    root: &Path,
    (running, next): (&ResolvedConfig, &ResolvedConfig),
    (file, written): (&ResolvedConfig, &ResolvedConfig),
) -> Vec<String> {
    let mut refused = Vec::new();
    if !same_catalogue(running, next) {
        refused = files_refused_after(root, running, next);
    }
    if !same_catalogue(file, written)
        && (!same_catalogue(running, file) || !same_catalogue(next, written))
    {
        refused.extend(files_refused_after(root, file, written));
        refused.sort();
        refused.dedup();
    }
    refused
}

// Changing a default, rebinding a row or removing a preset can strand a
// scope even if no model key disappeared, and so can a diagnosis model,
// which every scope checks against its own rows. A provider's display name,
// for example, has no bearing on which rows its protocol can serve.
fn same_catalogue(a: &ResolvedConfig, b: &ResolvedConfig) -> bool {
    let diagnosis = |config: &ResolvedConfig| {
        let context = &config.runtime.context;
        (
            context.diagnosis_reader_model.clone(),
            context.diagnosis_synthesis_model.clone(),
        )
    };
    a.models == b.models
        && diagnosis(a) == diagnosis(b)
        && a.generation == b.generation
        && a.providers.entries.len() == b.providers.entries.len()
        && a.providers.entries.iter().all(|(id, before)| {
            b.providers
                .entries
                .get(id)
                .is_some_and(|after| before.serves_rows_as(after))
        })
}

/// The refusal a settings save gives for `refused`.
pub(super) fn describe(refused: &[String]) -> String {
    format!(
        "this catalogue change conflicts with a topic or agent. Check the settings in {}",
        refused.join("; ")
    )
}

/// What the topic and agent files that load under `previous` would refuse
/// under `next`, one line per refusal, each naming the file it is in. A
/// file whose scope already refused under `previous` is not this change's
/// doing and is left out, as is a refusal of `next`'s own that names the
/// data root rather than a file of the scope.
fn files_refused_after(
    root: &Path,
    previous: &ResolvedConfig,
    next: &ResolvedConfig,
) -> Vec<String> {
    let mut refusals: Vec<String> = Vec::new();
    for layers in scope_layers(root) {
        let resolve = |running: &ResolvedConfig| {
            swage_config::overlay_scope_configuration(
                running.clone(),
                root,
                &layers.scope,
                layers.agent.as_deref(),
            )
        };
        let before = match resolve(previous) {
            Ok(config) => config,
            Err(error) => {
                for problem in error.problems.into_iter().filter(|problem| {
                    matches!(problem.kind, ConfigProblemKind::DiscoveryError { .. })
                }) {
                    let failure = problem.to_string();
                    if !refusals.contains(&failure) {
                        refusals.push(failure);
                    }
                }
                continue;
            }
        };
        match resolve(next) {
            Ok(after) => {
                // A shared alias still loads. Compare the actual catalogues
                // after each scope has replaced any rows it defines itself.
                if let Err(error) =
                    super::refuse_a_name_two_models_would_share(&before.models, &after.models)
                {
                    let (_, path) = layers.file(root);
                    refusals.push(format!("{}: {}", path.display(), error.message()));
                }
            }
            Err(error) => {
                // A topic's own refusal may recur under each of its agents.
                for problem in error
                    .problems
                    .into_iter()
                    .filter(|problem| problem.file_path != root)
                {
                    let refusal = problem.to_string();
                    if !refusals.contains(&refusal) {
                        refusals.push(refusal);
                    }
                }
            }
        }
    }
    refusals
}

/// Only an explicit provider entry shares the key independently of
/// the installation. A resolved catalogue would count inherited entries
/// too, and miss an override with the same provider id and address.
pub(super) fn may_share_provider_key(root: &Path, id: uuid::Uuid) -> bool {
    scope_layers(root).into_iter().any(|layer| {
        let (level, path) = layer.file(root);
        let Ok(partial) = swage_config::resolve::load_config_layer(&path, &level) else {
            // A broken file may still name this key. Leave it intact.
            return true;
        };
        partial
            .and_then(|config| config.providers)
            .and_then(|catalogue| catalogue.entries)
            .is_some_and(|entries| {
                entries.values().any(|provider| {
                    provider
                        .api_key_secret_ref
                        .as_deref()
                        .and_then(|reference| crate::secret::parse_secret_reference(reference).ok())
                        == Some(id)
                })
            })
    })
}

/// A scope and agent whose layers include a file of their own.
pub(crate) struct ScopeLayers {
    pub(crate) scope: ScopeLocation,
    pub(crate) agent: Option<String>,
}

impl ScopeLayers {
    fn file(&self, root: &Path) -> (swage_config::HierarchyLevel, PathBuf) {
        let (level, directory) = match &self.agent {
            Some(agent) => (
                swage_config::HierarchyLevel::Agent,
                self.scope.agent_dir(root, agent),
            ),
            None => (
                swage_config::HierarchyLevel::Topic,
                self.scope.data_dir(root),
            ),
        };
        (level, directory.join("config.toml"))
    }
}

/// Every scope and agent the loader finds whose layers include a file of
/// their own (`swage_config::discover`): a topic's file alone (under the
/// reserved workflow identity, which has no agent layer), then each agent's
/// beneath it or the general scope.
pub(crate) fn scope_layers(root: &Path) -> Vec<ScopeLayers> {
    let has_file = |directory: PathBuf| directory.join("config.toml").try_exists().unwrap_or(true);
    let general = ScopeLocation::General;
    let mut scopes = vec![(
        general.clone(),
        swage_config::discover_agents(&general.data_dir(root)),
    )];
    scopes.extend(
        swage_config::discover(root)
            .into_iter()
            .map(|topic| (ScopeLocation::topic(topic.name), topic.agents)),
    );
    let mut layers = Vec::new();
    for (scope, agents) in scopes {
        if has_file(scope.data_dir(root)) {
            layers.push(ScopeLayers {
                scope: scope.clone(),
                agent: None,
            });
        }
        for agent in agents {
            if has_file(scope.agent_dir(root, &agent)) {
                layers.push(ScopeLayers {
                    scope: scope.clone(),
                    agent: Some(agent),
                });
            }
        }
    }
    layers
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

    fn state_at(home: &SwageHomeGuard) -> AppState {
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        AppState::new_with_config_root(
            Arc::clone(&storage) as Arc<dyn Storage>,
            storage as Arc<dyn TopicStore>,
            Arc::new(crate::test_support::MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            home.path().to_path_buf(),
        )
    }

    fn write(file: &std::path::Path, text: &str) {
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, text).unwrap();
    }

    #[test]
    fn only_an_explicit_or_unreadable_scope_can_share_a_provider_key() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("general/config.toml");
        let id = uuid::Uuid::new_v4();
        write(&file, "[tools]\nallow = ['shell']\n");
        assert!(!super::may_share_provider_key(root.path(), id));

        write(
            &file,
            &format!(
                "[providers.entries.other]\nprotocol = 'openai'\napi_key_secret_ref = 'secret://elsewhere/{id}'\n"
            ),
        );
        assert!(super::may_share_provider_key(root.path(), id));
        assert!(!super::may_share_provider_key(
            root.path(),
            uuid::Uuid::new_v4()
        ));

        write(&file, "[providers.entries.");
        assert!(super::may_share_provider_key(root.path(), id));
    }

    fn two_providers() -> swage_protocol::client::settings::SaveSettingsRequest {
        serde_json::from_value(json!({
            "default_provider": "local",
            "providers": {
                "local": {"protocol": "openai", "base_url": "http://127.0.0.1:65535/v1"},
                "spare": {"protocol": "openai", "base_url": "http://127.0.0.1:65534/v1"},
            },
            "default_model": "local:plain",
            "models": {
                "local:plain": {"provider_id": "local", "model_id": "plain", "aliases": []},
                "spare:plain": {"provider_id": "spare", "model_id": "plain", "aliases": []},
            },
            "generation_presets": {},
        }))
        .unwrap()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_name_reserved_by_a_scope_cannot_be_taken_by_an_install_alias_or_key() {
        let home = SwageHomeGuard::new();
        let state = state_at(&home);
        let original = settings("openai");
        crate::settings::save_settings(&state, original.clone())
            .await
            .unwrap();
        let install = home.path().join("config.toml");
        let held = std::fs::read_to_string(&install).unwrap();
        for scope in [
            "general",
            "topics/orchard",
            "general/agents/scribe",
            "topics/orchard/agents/scribe",
        ] {
            let file = home.path().join(scope).join("config.toml");
            write(
                &file,
                "[models.entries.scoped]\nprovider_id = 'local'\nmodel_id = 'third'\naliases = ['shared', 'reserved']\n",
            );
            for name in ["shared", "scoped", "reserved"] {
                let mut draft = original.clone();
                if name == "reserved" {
                    let mut added = draft.models["local:plain"].clone();
                    added.model_id = "fourth".into();
                    draft.models.insert(name.into(), added);
                } else {
                    draft
                        .models
                        .get_mut("local:plain")
                        .unwrap()
                        .aliases
                        .push(name.into());
                }
                let error = crate::settings::save_settings(&state, draft)
                    .await
                    .unwrap_err();
                assert!(
                    error.message().contains(&file.display().to_string()),
                    "{error}"
                );
                assert!(error.message().contains(name), "{error}");
                assert_eq!(std::fs::read_to_string(&install).unwrap(), held);
                let live = state.active_config().models;
                assert!(live.entries["local:plain"].aliases.is_empty());
                assert!(!live.entries.contains_key("reserved"));
            }
            std::fs::remove_file(file).unwrap();
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_scope_only_usable_after_restart_keeps_its_names_and_allows_unrelated_edits() {
        let home = SwageHomeGuard::new();
        let state = state_at(&home);
        let mut draft = settings("openai");
        crate::settings::save_settings(&state, draft.clone())
            .await
            .unwrap();
        let install = home.path().join("config.toml");
        let held = std::fs::read_to_string(&install).unwrap();
        write(
            &install,
            &format!(
                "{held}\n[models.entries.pending]\nprovider_id = 'local'\nmodel_id = 'pending'\naliases = ['existing']\n"
            ),
        );
        let agent = home.path().join("topics/orchard/agents/scribe/config.toml");
        write(
            &agent,
            "[models]\ndefault = 'pending'\n[models.entries.scoped]\nprovider_id = 'local'\nmodel_id = 'third'\naliases = ['existing', 'reserved']\n",
        );
        draft.models.get_mut("local:plain").unwrap().context_window = Some(4096);
        crate::settings::save_settings(&state, draft.clone())
            .await
            .unwrap();
        draft
            .models
            .get_mut("local:plain")
            .unwrap()
            .aliases
            .push("reserved".into());
        let error = crate::settings::save_settings(&state, draft)
            .await
            .unwrap_err();
        assert!(
            error.message().contains(&agent.display().to_string()),
            "{error}"
        );
        assert!(error.message().contains("reserved"), "{error}");
        let restarted = swage_config::load_running_config_from(home.path()).unwrap();
        assert_eq!(
            restarted.models.entries["local:plain"].context_window,
            Some(4096)
        );
        assert!(restarted.models.entries["local:plain"].aliases.is_empty());
    }

    /// The provider held by hand to Chat Completions, which carries no
    /// preference for short replies.
    fn over_chat_completions() -> swage_protocol::client::settings::SaveSettingsRequest {
        let mut document = settings("openai");
        document.providers.get_mut("local").unwrap().api =
            Some(swage_protocol::client::settings::OpenAiApi::ChatCompletions);
        document
    }

    const SHORT_REPLIES_ROW: &str = "[models.entries.brief]\nprovider_id = \"local\"\n\
        model_id = \"plain\"\n[models.entries.brief.capabilities]\nshort_replies = true\n";

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_scope_edited_before_publication_is_checked_against_the_new_protocol() {
        let home = SwageHomeGuard::new();
        let state = state_at(&home);
        crate::settings::save_settings(&state, settings("openai-responses"))
            .await
            .unwrap();
        let path = home.path().join("config.toml");
        let (reached, resume) = crate::settings::config_write_pause::before_write(path);
        let save = tokio::spawn({
            let state = state.clone();
            async move { crate::settings::save_settings(&state, over_chat_completions()).await }
        });
        reached.await.unwrap();
        let topic = home.path().join("topics/orchard/config.toml");
        write(&topic, SHORT_REPLIES_ROW);
        resume.send(()).unwrap();
        let refused = save.await.unwrap().unwrap_err().to_string();
        assert!(refused.contains(&topic.display().to_string()), "{refused}");
        assert_eq!(
            swage_config::load_running_config_from(home.path())
                .unwrap()
                .providers
                .entries["local"]
                .protocol,
            swage_config::Protocol::OpenAiResponses
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_scope_file_that_cannot_be_read_refuses_a_protocol_change() {
        let home = SwageHomeGuard::new();
        let state = state_at(&home);
        crate::settings::save_settings(&state, settings("openai-responses"))
            .await
            .unwrap();
        let broken = home.path().join("topics/orchard/config.toml");
        std::fs::create_dir_all(&broken).unwrap();
        let refused = crate::settings::save_settings(&state, over_chat_completions())
            .await
            .unwrap_err()
            .to_string();
        assert!(refused.contains(&broken.display().to_string()), "{refused}");
    }

    /// Setting Chat Completions by hand on a provider whose models were
    /// asked which API they answer is such a change, though its protocol
    /// stays as it was.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_api_set_by_hand_that_would_refuse_a_scope_file_is_refused() {
        let home = SwageHomeGuard::new();
        let state = state_at(&home);
        crate::settings::save_settings(&state, settings("openai"))
            .await
            .unwrap();
        let topic = home.path().join("topics/orchard/config.toml");
        write(&topic, SHORT_REPLIES_ROW);
        let error = crate::settings::save_settings(&state, over_chat_completions())
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains(&topic.display().to_string()), "{error}");
    }

    /// Two topics broken alike by one change are each named, against its
    /// own file, so mending one leaves the save refused for the other.
    #[tokio::test(flavor = "multi_thread")]
    async fn every_file_a_protocol_change_would_break_is_named() {
        let home = SwageHomeGuard::new();
        let state = state_at(&home);
        crate::settings::save_settings(&state, settings("openai-responses"))
            .await
            .unwrap();
        let orchard = home.path().join("topics/orchard/config.toml");
        let meadow = home.path().join("topics/meadow/config.toml");
        for file in [&orchard, &meadow] {
            write(file, SHORT_REPLIES_ROW);
        }

        let error = crate::settings::save_settings(&state, over_chat_completions())
            .await
            .unwrap_err()
            .to_string();
        for file in [&orchard, &meadow] {
            assert!(error.contains(&file.display().to_string()), "{error}");
        }
        assert!(
            !error.contains(&format!("{}:", home.path().display())),
            "{error}"
        );

        std::fs::remove_file(&orchard).unwrap();
        let error = crate::settings::save_settings(&state, over_chat_completions())
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains(&meadow.display().to_string()), "{error}");
        assert!(!error.contains(&orchard.display().to_string()), "{error}");
    }

    /// A topic's file and an agent's file beneath it that each break the
    /// same way are both named: the topic's refusal does not stand for the
    /// agent's, whether the change is a protocol's or a provider's removal.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_agent_file_broken_as_its_topics_is_named_too() {
        let home = SwageHomeGuard::new();
        let state = state_at(&home);
        crate::settings::save_settings(&state, settings("openai-responses"))
            .await
            .unwrap();
        let topic = home.path().join("topics/orchard/config.toml");
        let agent = home.path().join("topics/orchard/agents/scribe/config.toml");
        for file in [&topic, &agent] {
            write(file, SHORT_REPLIES_ROW);
        }
        let error = crate::settings::save_settings(&state, over_chat_completions())
            .await
            .unwrap_err()
            .to_string();
        for file in [&topic, &agent] {
            assert!(error.contains(&file.display().to_string()), "{error}");
        }

        for file in [&topic, &agent] {
            std::fs::remove_file(file).unwrap();
        }
        crate::settings::save_settings(&state, two_providers())
            .await
            .unwrap();
        let spare_default = "[models]\ndefault = \"own\"\n\
             [models.entries.own]\nprovider_id = \"spare\"\nmodel_id = \"plain\"\n";
        for file in [&topic, &agent] {
            write(file, spare_default);
        }
        let error = crate::settings::save_settings(&state, settings("openai"))
            .await
            .unwrap_err()
            .to_string();
        for file in [&topic, &agent] {
            assert!(error.contains(&file.display().to_string()), "{error}");
        }
    }

    /// A save the install's own file refuses also names each topic or agent
    /// file the change would break, so one answer says everything.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_refusal_of_the_install_file_names_the_scope_files_too() {
        let home = SwageHomeGuard::new();
        let state = state_at(&home);
        let with_short_replies =
            |mut document: swage_protocol::client::settings::SaveSettingsRequest| {
                document
                    .models
                    .get_mut("local:plain")
                    .unwrap()
                    .capabilities
                    .short_replies = Some(true);
                document
            };
        crate::settings::save_settings(&state, with_short_replies(settings("openai-responses")))
            .await
            .unwrap();
        let topic = home.path().join("topics/orchard/config.toml");
        write(&topic, SHORT_REPLIES_ROW);

        let error =
            crate::settings::save_settings(&state, with_short_replies(over_chat_completions()))
                .await
                .unwrap_err()
                .to_string();
        assert!(error.contains("local:plain"), "{error}");
        assert!(error.contains(&topic.display().to_string()), "{error}");

        // Files that set the very row the install's file breaks are named
        // beside it, not hidden behind it.
        let same_row = "[models.entries.\"local:plain\"]\nprovider_id = \"local\"\n\
            model_id = \"plain\"\n[models.entries.\"local:plain\".capabilities]\n\
            short_replies = true\n";
        let files = [
            topic.clone(),
            home.path().join("topics/orchard/agents/scribe/config.toml"),
            home.path().join("general/agents/scribe/config.toml"),
        ];
        for file in &files {
            write(file, same_row);
        }
        let error =
            crate::settings::save_settings(&state, with_short_replies(over_chat_completions()))
                .await
                .unwrap_err()
                .to_string();
        for file in &files {
            assert!(error.contains(&file.display().to_string()), "{error}");
        }
    }

    /// The guard reads the files the loader reads: a directory named for
    /// the reserved workflow identity is no agent's, so its file is not
    /// judged.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_directory_named_for_the_workflow_identity_is_not_judged() {
        let home = SwageHomeGuard::new();
        let state = state_at(&home);
        crate::settings::save_settings(&state, settings("openai-responses"))
            .await
            .unwrap();
        write(
            &home
                .path()
                .join("general/agents")
                .join(swage_config::RESERVED_WORKFLOW_AGENT_ID)
                .join("config.toml"),
            SHORT_REPLIES_ROW,
        );
        crate::settings::save_settings(&state, over_chat_completions())
            .await
            .unwrap();
    }

    /// Removing a provider a topic's file names is refused as a protocol
    /// change that would break it is, naming the file.
    #[tokio::test(flavor = "multi_thread")]
    async fn removing_a_provider_a_scope_file_names_is_refused() {
        let home = SwageHomeGuard::new();
        let state = state_at(&home);
        let two = two_providers();
        crate::settings::save_settings(&state, two).await.unwrap();
        let file = home.path().join("topics/orchard/config.toml");
        write(
            &file,
            "[models]\ndefault = \"own\"\n\
             [models.entries.own]\nprovider_id = \"spare\"\nmodel_id = \"plain\"\n",
        );

        let error = crate::settings::save_settings(&state, settings("openai"))
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains(&file.display().to_string()), "{error}");
        assert!(
            state
                .active_config()
                .providers
                .entries
                .contains_key("spare")
        );
        std::fs::remove_file(&file).unwrap();
        crate::settings::save_settings(&state, settings("openai"))
            .await
            .unwrap();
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

            let error = crate::settings::save_settings(&state, over_chat_completions())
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
        crate::settings::save_settings(&state, over_chat_completions())
            .await
            .unwrap();
    }
}
