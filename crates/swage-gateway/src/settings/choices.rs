//! What this installation offers for each setting that names one of its own
//! things (`/api/settings/choices`): the catalogues a Settings page draws
//! its pickers from, and a plugin's chosen settings are checked against.
//!
//! A catalogue is read from what the gateway holds as it is asked, so a tool
//! a plugin has just begun to serve, or a model just switched on, is offered
//! at the next read.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use swage_config::ResolvedConfig;
use swage_core::GatewayError;
use swage_protocol::client::settings_choices::{
    OfferedCatalogue, SettingsCatalogue, SettingsChoice, SettingsChoicesResponse,
};
use swage_tool::{operation, registry::ToolRegistry};

use crate::state::AppState;

/// The built-in context assembly, which no file defines.
const DEFAULT_CONTEXT_ASSEMBLY: &str = "default";

/// Every catalogue as the installation stands now.
pub(crate) async fn read(state: &AppState) -> Result<SettingsChoicesResponse, GatewayError> {
    let config = state.active_config();
    let (mut callable, tool_grants) = tools(state);
    let mut catalogues = Vec::with_capacity(SettingsCatalogue::ALL.len());
    for catalogue in SettingsCatalogue::ALL {
        let choices = match catalogue {
            SettingsCatalogue::Tool => std::mem::take(&mut callable),
            SettingsCatalogue::OfferedModel => models(&config, |_| true),
            SettingsCatalogue::CompletionModel => models(&config, |key| {
                crate::plugin::settings::is_completion_model(&config, key)
            }),
            SettingsCatalogue::ContextAssembly => context_assemblies(state).await?,
            SettingsCatalogue::VoiceProvider => voice_providers(&config),
            SettingsCatalogue::VoiceModel => voice_models(&config),
            SettingsCatalogue::ImageReferenceScheme => image_reference_schemes(),
        };
        catalogues.push(OfferedCatalogue { catalogue, choices });
    }
    let mut response = SettingsChoicesResponse {
        catalogues,
        tool_grants,
        ..Default::default()
    };
    let unavailable: Vec<_> = rule_tool_names(state)
        .await?
        .into_iter()
        .filter(|name| {
            !response.offers(SettingsCatalogue::Tool, name)
                && !response
                    .tool_grants
                    .iter()
                    .any(|choice| choice.value == *name)
        })
        .collect();
    if !unavailable.is_empty() {
        response.unavailable_tool_names = Some(unavailable);
    }
    Ok(response)
}

/// Both the picker and a save protect names a tool may reclaim when
/// enabled again. Read the saved manifests even for failed plugin loads.
pub(super) async fn rule_tool_names(state: &AppState) -> Result<BTreeSet<String>, GatewayError> {
    let mut names = available_tool_names(state);
    if !state.active_config().runtime.tools.python_execute.enabled {
        names.insert("python_execute".into());
    }
    for revision in state.storage.list_plugin_revisions().await? {
        if let Some(tools) = revision.manifest["provides"]["tools"].as_array() {
            names.extend(
                tools
                    .iter()
                    .filter_map(|tool| tool["name"].as_str().map(str::to_owned)),
            );
        }
    }
    Ok(names)
}

/// The first sentence of a description written for a model, which by this
/// project's rule for such text says what the thing does for its caller.
fn opening_sentence(description: &str) -> String {
    let text = description.split_whitespace().collect::<Vec<_>>().join(" ");
    match text.find(". ") {
        Some(end) => text[..=end].to_owned(),
        None => text,
    }
}

/// Settings can name a whole tool or an individual grant. A grant shared
/// by several tools is still one choice, under every tool that uses it.
fn built_in_names(registry: &ToolRegistry) -> BTreeMap<&str, BTreeSet<&str>> {
    let mut names = BTreeMap::<_, BTreeSet<_>>::new();
    for tool in registry.list() {
        for name in std::iter::once(tool).chain(operation::of_tool(tool)) {
            names.entry(name).or_default().insert(tool);
        }
    }
    names
}

pub(crate) fn available_tool_names(state: &AppState) -> BTreeSet<String> {
    built_in_names(state.active_tool_dispatcher().registry())
        .into_keys()
        .map(str::to_owned)
        .chain(state.plugins.serving_tool_names())
        .collect()
}

/// Show precisely which permissions a joined name covers. The tool's
/// full description can also mention work that needs a separate grant.
fn tools(state: &AppState) -> (Vec<SettingsChoice>, Vec<SettingsChoice>) {
    let dispatcher = state.active_tool_dispatcher();
    let registry = dispatcher.registry();
    let names = built_in_names(registry);
    let built_in = names.iter().map(|(&name, owners)| {
        let description = match operation::keys(name).as_slice() {
            [key] if *key == name => match registry.get(name) {
                _ if name == "knowledge_search" => "Search gathered evidence for passages.".to_owned(),
                _ if name == "knowledge_orient" => "See and search the knowledge base’s overview cards.".to_owned(),
                _ if name == "docs_read" => "List and read Swage’s documentation.".to_owned(),
                _ if name == "material_read" => "Read material attached to this conversation or its topic.".to_owned(),
                _ if name == "tool_result_read" => "Read a stored tool result from this conversation.".to_owned(),
                Some(tool) => opening_sentence(tool.description()),
                None if name == operation::surfaces::ANY => "Read and change surfaces in any conversation, restore removed items and read, edit or delete saved Library entries.".to_owned(),
                None => format!(
                    "Used by {}.",
                    listed(&owners.iter().copied().collect::<Vec<_>>())
                ),
            },
            keys => format!("Covers {}.", listed(keys)),
        };
        SettingsChoice::named(name)
            .described(description)
            .grouped("Built in")
    });
    let (mut callable, grants): (Vec<_>, Vec<_>) =
        built_in.partition(|choice| registry.get(&choice.value).is_some());
    callable.extend(
        plugin_tools(state.plugins.serving_tools())
            .into_iter()
            .filter(|tool| !names.contains_key(tool.value.as_str())),
    );
    (callable, grants)
}

/// A rule names a tool once, even when different topics get it from
/// different plugins. Keep all its providers and their descriptions searchable.
fn plugin_tools(tools: Vec<crate::plugin::function::ServingTool>) -> Vec<SettingsChoice> {
    let mut by_name = BTreeMap::<_, BTreeMap<_, _>>::new();
    for tool in tools {
        by_name
            .entry(tool.name)
            .or_default()
            .insert(tool.plugin, opening_sentence(&tool.description));
    }
    let mut choices: Vec<_> = by_name
        .into_iter()
        .map(|(name, sources)| {
            let (plugins, descriptions): (Vec<_>, Vec<_>) = sources.into_iter().unzip();
            let kind = if plugins.len() == 1 {
                "plugin"
            } else {
                "plugins"
            };
            SettingsChoice::named(name)
                .described(descriptions.join(" "))
                .grouped(format!("From the {kind} {}", listed(&plugins)))
        })
        .collect();
    choices.sort_by(|a, b| a.group.cmp(&b.group));
    choices
}

/// The switched-on models of the catalogue that `include` keeps, by key,
/// each under its provider with the provider's own id for it.
fn models(config: &ResolvedConfig, include: impl Fn(&str) -> bool) -> Vec<SettingsChoice> {
    let mut entries: Vec<_> = config
        .models
        .entries
        .iter()
        .filter(|(key, model)| model.offered && include(key))
        .collect();
    entries.sort_by(|a, b| (&a.1.provider_id, a.0).cmp(&(&b.1.provider_id, b.0)));
    entries
        .into_iter()
        .map(|(key, model)| {
            SettingsChoice::named(key)
                .described(format!("{} on {}", model.model_id, model.provider_id))
                .grouped(model.provider_id.clone())
        })
        .collect()
}

/// The built-in context assembly, and every assembly a scope of the
/// installation keeps: for the whole installation, for a topic, or for one
/// agent in a topic. A saved setting can name an assembly only one of those
/// scopes resolves, so each says whose it is.
pub(crate) async fn context_assemblies(
    state: &AppState,
) -> Result<Vec<SettingsChoice>, GatewayError> {
    // By name, the scopes that keep an assembly of that name, in the order
    // they were read.
    let mut kept: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut read = |directory: &Path, whose: String| {
        for name in assemblies_in(directory) {
            kept.entry(name).or_default().push(whose.clone());
        }
    };
    read(&state.config_root, "the whole installation".to_owned());
    for topic in state.topic_store.list_scopes().await? {
        let scope = topic.location();
        let place = if topic.is_general {
            "conversations in no topic".to_owned()
        } else {
            format!("the topic {}", topic.display_name())
        };
        read(&scope.data_dir(&state.config_root), place.clone());
        for definition in
            crate::service::effective_agent_definitions(state.storage.as_ref(), topic.id).await?
        {
            let agent = &definition.definition.id;
            if agent == swage_config::RESERVED_WORKFLOW_AGENT_ID {
                continue;
            }
            read(
                &scope.agent_dir(&state.config_root, agent),
                format!("the agent {agent} in {place}"),
            );
        }
    }
    let built_in = SettingsChoice::named(DEFAULT_CONTEXT_ASSEMBLY)
        .described("The built-in assembly, which every conversation can use.");
    Ok(std::iter::once(built_in)
        .chain(
            kept.into_iter()
                .filter(|(name, _)| name != DEFAULT_CONTEXT_ASSEMBLY)
                .map(|(name, whose)| {
                    SettingsChoice::named(name).described(format!("Kept for {}.", listed(&whose)))
                }),
        )
        .collect())
}

/// Whether `name` is the built-in assembly or one some scope keeps: what a
/// saved setting may name, since turn-time resolution chooses the assembly
/// for the particular session's scope and agent.
pub(crate) async fn keeps_context_assembly(
    state: &AppState,
    name: &str,
) -> Result<bool, GatewayError> {
    Ok(context_assemblies(state)
        .await?
        .iter()
        .any(|choice| choice.value == name))
}

/// The names of the assemblies `directory` keeps, a scope's own directory:
/// each `assemblies/<name>.js` whose name an assembly may have.
fn assemblies_in(directory: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(directory.join("assemblies")) else {
        // A scope with no assemblies directory keeps none.
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension().is_some_and(|extension| extension == "js") && path.is_file()
        })
        .filter_map(|path| Some(path.file_stem()?.to_str()?.to_owned()))
        .filter(|name| swage_core::validate_context_assembly_name(name).is_ok())
        .collect();
    names.sort_unstable();
    names
}

/// `items` as a sentence lists them: "a", "a and b", "a, b and c".
fn listed(items: &[impl AsRef<str>]) -> String {
    let items: Vec<_> = items.iter().map(AsRef::as_ref).collect();
    match items.as_slice() {
        [] => String::new(),
        [one] => (*one).to_owned(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

/// The configured providers whose endpoint speaks the audio API voice uses.
fn voice_providers(config: &ResolvedConfig) -> Vec<SettingsChoice> {
    let mut providers: Vec<_> = config
        .providers
        .entries
        .iter()
        .filter(|(_, provider)| crate::startup::serves_audio(&provider.protocol))
        .collect();
    providers.sort_by_key(|(id, _)| id.as_str());
    providers
        .into_iter()
        .map(|(id, provider)| {
            let choice = SettingsChoice::named(id);
            match provider
                .base_url
                .as_deref()
                .and_then(crate::settings::told_base_url)
            {
                Some(address) => choice.described(format!("At {address}.")),
                None => choice,
            }
        })
        .collect()
}

/// The models the voice provider's listing names, by the provider's id for
/// each. A listing does not say which of its models speak or transcribe, so
/// those it says answer no chat come first: a speech model is one of them.
/// With no voice provider, or one whose listing has not been read, there
/// are none to offer.
fn voice_models(config: &ResolvedConfig) -> Vec<SettingsChoice> {
    let Ok((provider_id, provider)) = crate::startup::voice_provider(config) else {
        return Vec::new();
    };
    if !crate::startup::serves_audio(&provider.protocol) {
        return Vec::new();
    }
    let Some(listing) = config.models.listings.for_provider(provider_id, provider) else {
        return Vec::new();
    };
    let mut models: Vec<_> = listing
        .models
        .iter()
        .filter(|(_, model)| !model.missing)
        .collect();
    models.sort_by_key(|(id, model)| (model.listed.answers_chat != Some(false), id.as_str()));
    models
        .into_iter()
        .map(|(id, model)| {
            let choice = SettingsChoice {
                label: model.listed.name.clone().filter(|name| name != id),
                ..SettingsChoice::named(id)
            };
            if model.listed.answers_chat == Some(false) {
                choice.grouped(format!("Listed by {provider_id}, not for conversation"))
            } else {
                choice.grouped(format!("Listed by {provider_id}"))
            }
        })
        .collect()
}

/// The schemes an image reference commonly arrives under. Any other scheme
/// can still be accepted by naming it.
fn image_reference_schemes() -> Vec<SettingsChoice> {
    vec![
        SettingsChoice::named("https").described("An image at a web address, fetched securely."),
        SettingsChoice::named("data")
            .described("An image carried inside the message itself, as an attached file is."),
        SettingsChoice::named("http")
            .described("An image at a web address, fetched without encryption."),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shared_tool_is_offered_once_under_both_plugins() {
        let tool = |plugin: &str| crate::plugin::function::ServingTool {
            name: "search".into(),
            plugin: plugin.into(),
            description: format!("Search {plugin}."),
        };
        let choices = plugin_tools(vec![tool("notes"), tool("books")]);
        assert_eq!(choices.len(), 1);
        assert_eq!(choices[0].value, "search");
        assert_eq!(
            choices[0].description.as_deref(),
            Some("Search books. Search notes.")
        );
    }

    #[test]
    fn naming_a_non_audio_provider_offers_none_of_its_listing_for_voice() {
        let mut config = ResolvedConfig::default();
        config.runtime.voice.provider = Some("named".into());
        for (protocol, expected) in [
            (swage_config::Protocol::OpenAi, 1),
            (swage_config::Protocol::Anthropic, 0),
        ] {
            let provider = swage_config::ProviderEndpointConfig {
                protocol,
                ..Default::default()
            };
            config.models.listings.follow(
                "named",
                &provider,
                [("model".into(), swage_config::ListedCapabilities::default())],
            );
            config.providers.entries.insert("named".into(), provider);
            assert_eq!(voice_models(&config).len(), expected);
        }
    }

    #[test]
    fn a_description_is_told_by_its_opening_sentence() {
        assert_eq!(
            opening_sentence("Read a text file as `output`. Use `start_line` for a passage."),
            "Read a text file as `output`."
        );
        assert_eq!(
            opening_sentence("Fetch a page\n   over HTTP"),
            "Fetch a page over HTTP"
        );
        // A full stop inside a name, such as a file's, ends no sentence.
        assert_eq!(
            opening_sentence("Reads config.toml and more. Then stops."),
            "Reads config.toml and more."
        );
    }

    #[test]
    fn scopes_are_listed_as_a_sentence_lists_them() {
        let scopes =
            |names: &[&str]| listed(&names.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>());
        assert_eq!(scopes(&["a"]), "a");
        assert_eq!(scopes(&["a", "b"]), "a and b");
        assert_eq!(scopes(&["a", "b", "c"]), "a, b and c");
    }

    #[test]
    fn a_scope_keeps_the_assemblies_its_directory_holds_under_names_they_may_have() {
        let scope = tempfile::tempdir().unwrap();
        assert!(assemblies_in(scope.path()).is_empty());
        let assemblies = scope.path().join("assemblies");
        std::fs::create_dir(&assemblies).unwrap();
        for file in ["terse.js", "wide-view.js", "Not_A_Name.js", "notes.md"] {
            std::fs::write(assemblies.join(file), "").unwrap();
        }
        std::fs::create_dir(assemblies.join("folder.js")).unwrap();
        assert_eq!(assemblies_in(scope.path()), ["terse", "wide-view"]);
    }

    /// A gateway that holds one tool, two providers and their models, and
    /// an assembly kept for the installation and for one topic.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn every_catalogue_is_read_from_what_the_gateway_holds() {
        use std::sync::Arc;
        use swage_storage::store::TopicStore;

        let root = tempfile::tempdir().unwrap();
        let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
        let topic = storage
            .create(swage_storage::NewTopic {
                name: "Field notes".into(),
                slug: "field-notes".into(),
            })
            .await
            .unwrap();
        for directory in [
            root.path().to_path_buf(),
            topic.location().data_dir(root.path()),
        ] {
            let assemblies = directory.join("assemblies");
            std::fs::create_dir_all(&assemblies).unwrap();
            std::fs::write(assemblies.join("terse.js"), "").unwrap();
        }

        let mut config = ResolvedConfig::default();
        for (id, protocol, base_url) in [
            (
                "speaks",
                swage_config::Protocol::OpenAi,
                Some("https://audio.example.org/v1"),
            ),
            ("installed", swage_config::Protocol::Codex, None),
            ("writes", swage_config::Protocol::Anthropic, None),
        ] {
            config.providers.entries.insert(
                id.into(),
                swage_config::ProviderEndpointConfig {
                    protocol,
                    base_url: base_url.map(str::to_owned),
                    ..Default::default()
                },
            );
        }
        for (key, provider, offered) in [
            ("writes/large", "writes", true),
            ("writes/retired", "writes", false),
            ("speaks/small", "speaks", true),
            ("installed/turns", "installed", true),
        ] {
            config.models.entries.insert(
                key.into(),
                swage_config::ModelEndpointConfig {
                    provider_id: provider.into(),
                    model_id: format!("{}-wire", key.replace('/', "-")),
                    offered,
                    ..Default::default()
                },
            );
        }
        let state = AppState::new_with_config_root(
            storage.clone(),
            storage,
            Arc::new(crate::test_support::MockProvider::new(vec![])),
            config,
            crate::tool::ToolDispatcher::allow_all(vec![Arc::new(
                crate::tool::file_read::FileReadTool {
                    max_output_bytes: 4096,
                },
            )
                as Arc<dyn crate::tool::Tool>]),
            None,
            root.path().to_path_buf(),
        );

        let offered = read(&state).await.unwrap();
        assert_eq!(
            offered
                .catalogues
                .iter()
                .map(|entry| entry.catalogue)
                .collect::<Vec<_>>(),
            SettingsCatalogue::ALL
        );
        let of = |catalogue| {
            offered
                .catalogues
                .iter()
                .find(|entry| entry.catalogue == catalogue)
                .map(|entry| entry.choices.clone())
                .unwrap()
        };
        let values = |catalogue| {
            of(catalogue)
                .into_iter()
                .map(|choice| choice.value)
                .collect::<Vec<_>>()
        };

        // A tool is offered with what an agent is told it does, and no more
        // of that text than its opening sentence.
        let tools = of(SettingsCatalogue::Tool);
        let [file_read] = tools.as_slice() else {
            panic!("one tool is registered: {tools:?}");
        };
        let told = state
            .active_tool_dispatcher()
            .registry()
            .get("file_read")
            .unwrap()
            .description()
            .to_owned();
        assert_eq!(file_read.value, "file_read");
        assert_eq!(file_read.group.as_deref(), Some("Built in"));
        assert_eq!(
            file_read.description.as_deref(),
            Some(opening_sentence(&told).as_str())
        );

        // Only a model that is switched on is offered, under its provider;
        // a plugin's completion is not offered one an installed program runs.
        assert_eq!(
            values(SettingsCatalogue::OfferedModel),
            ["installed/turns", "speaks/small", "writes/large"]
        );
        assert_eq!(
            values(SettingsCatalogue::CompletionModel),
            ["speaks/small", "writes/large"]
        );
        let large = of(SettingsCatalogue::OfferedModel).pop().unwrap();
        assert_eq!(
            large.description.as_deref(),
            Some("writes-large-wire on writes")
        );
        assert_eq!(large.group.as_deref(), Some("writes"));
        assert_eq!(large.label, None);

        // The built-in assembly leads, and each other says whose it is.
        let assemblies = of(SettingsCatalogue::ContextAssembly);
        assert_eq!(
            values(SettingsCatalogue::ContextAssembly),
            ["default", "terse"]
        );
        assert_eq!(
            assemblies[1].description.as_deref(),
            Some("Kept for the whole installation and the topic Field notes.")
        );
        assert!(keeps_context_assembly(&state, "terse").await.unwrap());
        assert!(!keeps_context_assembly(&state, "verbose").await.unwrap());

        // Only a provider whose endpoint speaks the audio API serves voice.
        let voice = of(SettingsCatalogue::VoiceProvider);
        assert_eq!(values(SettingsCatalogue::VoiceProvider), ["speaks"]);
        assert_eq!(
            voice[0].description.as_deref(),
            Some("At https://audio.example.org.")
        );
        // The voice provider's models have not been listed, so none is offered.
        assert_eq!(values(SettingsCatalogue::VoiceModel), [""; 0]);
        assert_eq!(
            values(SettingsCatalogue::ImageReferenceScheme),
            ["https", "data", "http"]
        );
    }

    #[test]
    fn the_schemes_offered_are_ones_the_setting_accepts() {
        let config = swage_config::AttachmentsConfig {
            accepted_schemes: image_reference_schemes()
                .into_iter()
                .map(|choice| choice.value)
                .collect(),
        };
        use swage_protocol::client::settings_section::SettingsSection;
        assert!(config.problems().is_empty(), "{:?}", config.problems());
    }
}
