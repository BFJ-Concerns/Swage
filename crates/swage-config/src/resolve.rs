use crate::RESERVED_WORKFLOW_AGENT_ID;
use crate::discovery;
use crate::error::{ConfigError, ConfigProblem, ConfigProblemKind};
use crate::instructions;
use crate::merge::{self, PartialConfig};
use crate::model::{HierarchyLevel, ResolvedConfig, ScopedToolLists};
use crate::validation;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use swage_core::ScopeLocation;

/// Installation settings apply before any session selects a scope.
pub fn installation_hierarchy(root: &Path) -> Vec<(HierarchyLevel, PathBuf)> {
    vec![(HierarchyLevel::Global, root.to_path_buf())]
}

/// Every session, including one in General, inherits the installation
/// settings and overlays its own topic and optional agent settings.
///
/// The reserved workflow identity is dispatch-only, so it intentionally never
/// addresses an authored agent directory.
pub fn configuration_hierarchy(
    root: &Path,
    scope: &ScopeLocation,
    agent: Option<&str>,
) -> Vec<(HierarchyLevel, PathBuf)> {
    let mut hierarchy = installation_hierarchy(root);
    hierarchy.push((HierarchyLevel::Topic, scope.data_dir(root)));
    if let Some(agent) = agent.filter(|agent| *agent != RESERVED_WORKFLOW_AGENT_ID) {
        hierarchy.push((HierarchyLevel::Agent, scope.agent_dir(root, agent)));
    }
    hierarchy
}

/// Read one config file with its scope's validation. An absent file
/// contributes no settings.
pub fn load_config_layer(
    path: &Path,
    level: &HierarchyLevel,
) -> Result<Option<PartialConfig>, Vec<ConfigProblem>> {
    let content = match fs::read_to_string(path) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(vec![ConfigProblem {
                file_path: path.to_path_buf(),
                field_path: None,
                kind: ConfigProblemKind::DiscoveryError {
                    message: format!("failed to read config file: {error}"),
                },
            }]);
        }
    };
    validation::parse_and_validate_at_level(&content, path, level).map(Some)
}

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

// The configuration reload policy, one rule for every scope:
//
// - The *running configuration* is the global layer as the gateway holds it:
//   loaded once at startup ([`load_running_config`]), with the gateway's
//   command-line overrides applied on top, and replaced in place whenever a
//   settings save hot-applies. The global `config.toml` is read from disk at
//   those two moments only — a hand edit to it applies at the next start.
// - A session's *scope layers* — its topic's `config.toml` and `instructions/`,
//   then its agent's — are read at each turn and overlaid on the running
//   configuration ([`overlay_scope_layers`]), so an edit to them applies to the
//   next turn under that scope. A scope with no files of its own resolves to
//   the running configuration unchanged; whether a file exists never changes
//   where the global layer comes from.
//
// Every layer goes through one resolver, `resolve_layers`, whether it starts
// from nothing (a full load) or from the running configuration (a per-turn
// overlay).

/// Fully resolve configuration for a given scope and agent.
///
/// Resolves the Swage root via `$SWAGE_HOME` / `~/.swage/`, then delegates
/// to [`load_resolved_config_from`].
pub fn load_resolved_config(
    scope: &ScopeLocation,
    agent: &str,
) -> Result<ResolvedConfig, ConfigError> {
    let root = discovery::resolve_root().map_err(|p| ConfigError::new(vec![p]))?;
    load_resolved_config_from(&root, scope, agent)
}

/// Fully resolve configuration given an explicit root directory: every layer
/// of the scope's hierarchy (Global → Topic → Agent) read from disk.
pub fn load_resolved_config_from(
    root: &Path,
    scope: &ScopeLocation,
    agent: &str,
) -> Result<ResolvedConfig, ConfigError> {
    resolve_layers(
        root,
        None,
        &configuration_hierarchy(root, scope, Some(agent)),
        None,
    )
}

/// Load the gateway's running configuration: the global layer alone. Topic
/// and agent layers belong to sessions and are overlaid per turn, so nothing
/// at startup selects a scope into the running configuration.
///
/// Resolves the Swage root via `$SWAGE_HOME` / `~/.swage/`, then delegates
/// to [`load_running_config_from`].
pub fn load_running_config() -> Result<ResolvedConfig, ConfigError> {
    let root = discovery::resolve_root().map_err(|p| ConfigError::new(vec![p]))?;
    load_running_config_from(&root)
}

/// Load the gateway's running configuration from an explicit root directory
/// (see [`load_running_config`]).
pub fn load_running_config_from(root: &Path) -> Result<ResolvedConfig, ConfigError> {
    resolve_layers(root, None, &installation_hierarchy(root), None)
}

/// Keep a failed listing read beside the configuration it produced. A
/// running gateway can refresh a listing, but a release step that needs
/// the saved catalogue cannot reconstruct it from a fresh provider call.
pub fn load_running_config_with_listing_problem(
    root: &Path,
) -> Result<(ResolvedConfig, Option<ConfigProblem>), ConfigError> {
    let (listings, problem) = match crate::ModelListings::load(root) {
        Ok(saved) => (saved, None),
        Err(problem) => (Default::default(), Some(problem)),
    };
    let config = resolve_layers(root, None, &installation_hierarchy(root), Some(listings))?;
    Ok((config, problem))
}

/// Overlay a session's scope layers — its topic's `config.toml` and
/// `instructions/`, then its agent's — onto the running configuration.
///
/// The running configuration is taken as given: its global layer is not
/// re-read from disk, so command-line overrides and hot-applied settings
/// survive, and a hand edit to the global file waits for the next start in
/// every scope alike. Scope files are read now, so an edit to them reaches
/// the next turn. The scope's instructions append after the running
/// configuration's. The reserved workflow identity has no agent layer, as
/// [`configuration_hierarchy`] defines.
pub fn overlay_scope_layers(
    running: ResolvedConfig,
    root: &Path,
    scope: &ScopeLocation,
    agent: &str,
) -> Result<ResolvedConfig, ConfigError> {
    overlay_scope_configuration(running, root, scope, Some(agent))
}

/// Overlay the authored files for a scope, with an agent layer when selected.
pub fn overlay_scope_configuration(
    running: ResolvedConfig,
    root: &Path,
    scope: &ScopeLocation,
    agent: Option<&str>,
) -> Result<ResolvedConfig, ConfigError> {
    let scope_layers = configuration_hierarchy(root, scope, agent)
        .into_iter()
        .filter(|(level, _)| *level != HierarchyLevel::Global)
        .collect::<Vec<_>>();
    resolve_layers(root, Some(running), &scope_layers, None)
}

/// Read each layer's `config.toml` and merge them, innermost last, over the
/// base — the running configuration, or nothing for a full load — then
/// resolve, check catalogue references, and append each layer's
/// instructions after the base's.
fn resolve_layers(
    root: &Path,
    base: Option<ResolvedConfig>,
    layers: &[(HierarchyLevel, PathBuf)],
    saved_listings: Option<crate::ModelListings>,
) -> Result<ResolvedConfig, ConfigError> {
    let mut problems: Vec<ConfigProblem> = Vec::new();
    let has_base = base.is_some();
    let mut has_layer_config = false;

    // Instructions are text, not a configuration field: the partial never
    // carries them, so the base's are set aside before the conversion and
    // put back ahead of the layers' below.
    let (base_instructions, base_sources, mut config_chain) = match base {
        Some(mut base) => (
            std::mem::take(&mut base.instructions),
            std::mem::take(&mut base.instruction_sources),
            vec![PartialConfig::from(base)],
        ),
        None => (String::new(), Vec::new(), Vec::new()),
    };
    // Each layer file loaded over a running base, with its place in the
    // chain, so a catalogue refusal can be named against the file that
    // brought it.
    let mut overlay_files: Vec<(usize, PathBuf)> = Vec::new();
    let mut scoped_tool_lists = ScopedToolLists::default();
    for (level, directory) in layers {
        let path = directory.join("config.toml");
        match load_config_layer(&path, level) {
            Ok(Some(partial)) => {
                has_layer_config = true;
                if *level != HierarchyLevel::Global
                    && let Some(tools) = &partial.runtime.tools
                {
                    scoped_tool_lists.allow |= tools.permissions.allow.is_some();
                    scoped_tool_lists.deny |= tools.permissions.deny.is_some();
                }
                config_chain.push(partial);
                if has_base {
                    overlay_files.push((config_chain.len(), path.clone()));
                }
                if *level != HierarchyLevel::Global {
                    problems.extend(scoped_overlay_problems(&config_chain, &path));
                }
            }
            Ok(None) => {}
            Err(errors) => problems.extend(errors),
        }
    }

    // A full load serves the catalogue with the listings saved beside the
    // global file; a running base carries its own. The listings are the
    // gateway's record of what each endpoint last offered, read again as it
    // starts: one it cannot read is taken as none, and the gateway says so
    // (`ModelListings::load`), rather than refusing a configuration that
    // stands without it.
    //
    // The record of the addresses agents set is read with them. One that
    // cannot be read fails the load: taken as none, it would have every
    // address called as the owner's own (`AgentSetEndpoints::load`).
    if !has_base {
        let agent_set_endpoints = match crate::AgentSetEndpoints::load(root) {
            Ok(record) => Some(record),
            Err(problem) => {
                problems.push(problem);
                None
            }
        };
        config_chain.insert(
            0,
            PartialConfig {
                model_listings: Some(
                    saved_listings
                        .unwrap_or_else(|| crate::ModelListings::load(root).unwrap_or_default()),
                ),
                agent_set_endpoints,
                ..PartialConfig::default()
            },
        );
    }

    // Fail fast if any file had errors — report everything collected.
    if !problems.is_empty() {
        return Err(ConfigError::new(problems));
    }

    let overlay_chain = (!overlay_files.is_empty()).then(|| config_chain.clone());
    let mut resolved = merge::resolve(merge::merge_chain(config_chain));
    resolved.scoped_tool_lists = scoped_tool_lists;
    // A full load starts with a default whatever the files hold: with none
    // the owner chose and no choice of Swage's still offered, Swage settles
    // one from what is offered, as a save does. An overlay keeps the
    // running configuration's.
    if !has_base && resolved.models.default.is_empty() {
        resolved.models.settle_automatic_default(None);
    }
    // A running base is already resolved, and can also be supplied directly
    // by an in-process caller. Only a configuration file can change its
    // catalogue: instruction-only overlays must take that base as given.
    if !has_base || has_layer_config {
        let mut reference_problems =
            validation::validate_resolved_catalog_references(&resolved, root);
        if !reference_problems.is_empty() {
            if let Some(chain) = overlay_chain {
                name_layer_files(&mut reference_problems, &chain, &overlay_files, root);
            }
            return Err(ConfigError::new(reference_problems));
        }
    }

    // The base's instructions, then each layer's, in the shape a full load
    // produces.
    let instruction_dirs = layers
        .iter()
        .map(|(level, directory)| (level.clone(), directory.join("instructions")))
        .collect::<Vec<_>>();
    let level_refs = instruction_dirs
        .iter()
        .map(|(level, path)| (level.clone(), path.as_path()))
        .collect::<Vec<_>>();
    let (layer_instructions, layer_sources) =
        instructions::assemble_instructions_with_sources(&level_refs)
            .map_err(|problem| ConfigError::new(vec![problem]))?;
    resolved.instructions = [base_instructions, layer_instructions]
        .into_iter()
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    resolved.instruction_sources = base_sources;
    resolved.instruction_sources.extend(layer_sources);

    Ok(resolved)
}

/// Name each catalogue refusal of an overlay against the layer files that
/// bring it. Removing a file that contributes to a refusal clears that
/// refusal. Where several layers independently bring the same refusal,
/// use the last file setting its field or the first layer whose chain
/// introduces it. A refusal already in
/// the running base is named against the data root. Each of
/// `files` carries the length of `chain` that ends with it.
fn name_layer_files(
    problems: &mut Vec<ConfigProblem>,
    chain: &[PartialConfig],
    files: &[(usize, PathBuf)],
    root: &Path,
) {
    let key = |problem: &ConfigProblem| (problem.field_path.clone(), problem.kind.to_string());
    let refused = |layers: Vec<PartialConfig>| -> Vec<_> {
        let resolved = merge::resolve(merge::merge_chain(layers));
        validation::validate_resolved_catalog_references(&resolved, root)
            .iter()
            .map(key)
            .collect()
    };
    let base = refused(chain[..1].to_vec());
    let without: Vec<(&PathBuf, Vec<_>)> = files
        .iter()
        .map(|(length, file)| {
            let mut remaining = chain.to_vec();
            remaining.remove(length - 1);
            (file, refused(remaining))
        })
        .collect();
    let cumulative: Vec<(&PathBuf, Vec<_>)> = files
        .iter()
        .map(|(length, file)| (file, refused(chain[..*length].to_vec())))
        .collect();
    let mut named = Vec::new();
    for problem in problems.drain(..) {
        let problem_key = key(&problem);
        let base_refuses = base.contains(&problem_key);
        let mut bringing: Vec<&PathBuf> = without
            .iter()
            .filter(|(_, refusals)| !refusals.contains(&problem_key))
            .map(|(file, _)| *file)
            .collect();
        if bringing.is_empty() {
            let last_setting = files.iter().rev().find(|(length, _)| {
                problem
                    .field_path
                    .as_deref()
                    .is_some_and(|field| layer_sets(&chain[*length - 1], field))
            });
            bringing.extend(last_setting.map(|(_, file)| file));
            if bringing.is_empty() && !base_refuses {
                bringing.extend(
                    cumulative
                        .iter()
                        .find(|(_, refused)| refused.contains(&problem_key))
                        .map(|(file, _)| *file),
                );
            }
        }
        let copies = bringing.iter().map(|file| ConfigProblem {
            file_path: (*file).clone(),
            ..problem.clone()
        });
        if base_refuses || bringing.is_empty() {
            named.push(problem.clone());
        }
        named.extend(copies);
    }
    *problems = named;
}

/// Whether `layer` sets the field a refusal names by its dotted
/// `field_path` (`models.entries.<id>.capabilities.short_replies`). A key
/// may itself hold dots, as a model id can, so each step takes whichever
/// run of the remaining segments names a key that is there.
pub(crate) fn layer_sets(layer: &PartialConfig, field_path: &str) -> bool {
    fn sets(value: &serde_json::Value, segments: &[&str]) -> bool {
        if segments.is_empty() {
            return !value.is_null();
        }
        let Some(object) = value.as_object() else {
            return false;
        };
        (1..=segments.len()).any(|taken| {
            object
                .get(&segments[..taken].join("."))
                .is_some_and(|child| sets(child, &segments[taken..]))
        })
    }
    serde_json::to_value(layer)
        .is_ok_and(|value| sets(&value, &field_path.split('.').collect::<Vec<_>>()))
}

/// What the chain's last layer makes the declared sections refuse once
/// merged over the layers beneath it, named against that layer's file. A
/// topic or agent file is sparse: a field it leaves out is inherited, so its
/// values are judged only in the configuration they produce. A refusal the
/// layers beneath already held belongs to them, unless this file makes it
/// alone over the chain's first layer, which the first layer alone does
/// not, or sets the refused field itself ([`layer_sets`]): an agent file
/// that breaks as its topic's or the install's does is named too. The
/// chain includes the overlay under test as its last element.
pub fn scoped_overlay_problems(chain: &[PartialConfig], path: &Path) -> Vec<ConfigProblem> {
    let runtime_problems = |layers: &[PartialConfig]| {
        layers
            .iter()
            .cloned()
            .map(|partial| partial.runtime)
            .reduce(|base, child| base.overlay(child))
            .unwrap_or_default()
            .resolve()
            .problems()
    };
    let Some((overlay, ancestors)) = chain.split_last() else {
        return Vec::new();
    };
    let inherited = runtime_problems(ancestors);
    let made_alone = match ancestors {
        [first, _, ..] => {
            let first_alone = runtime_problems(std::slice::from_ref(first));
            runtime_problems(&[first.clone(), overlay.clone()])
                .into_iter()
                .filter(|problem| !first_alone.contains(problem))
                .collect()
        }
        _ => Vec::new(),
    };
    runtime_problems(chain)
        .into_iter()
        .filter(|problem| {
            !inherited.contains(problem)
                || made_alone.contains(problem)
                || layer_sets(overlay, &problem.field)
        })
        .map(|problem| ConfigProblem {
            file_path: path.to_path_buf(),
            field_path: Some(problem.field),
            kind: ConfigProblemKind::SemanticError {
                message: problem.message,
            },
        })
        .collect()
}

/// Apply a programmatic overlay (e.g. a task definition) to a resolved config.
///
/// Used by task execution to overlay task-specific settings (instructions,
/// output schema, model, tool permissions) onto an agent's resolved config.
/// Overlay fields that are `None` leave the base unchanged.
pub fn apply_overlay(base: ResolvedConfig, overlay: PartialConfig) -> ResolvedConfig {
    // Convert the resolved base to a partial, merge with the overlay,
    // then resolve again. This reuses the merge semantics (replacement
    // for permission lists, map-merge for pricing, etc.).
    let base_partial = PartialConfig::from(base.clone());
    let merged = merge::merge_partial(base_partial, overlay);
    let mut resolved = merge::resolve(merged);

    // Preserve instructions from the base — task overlays don't carry
    // file-based instructions. If the overlay needs to prepend/append
    // instructions, the caller should set resolved.instructions directly.
    if resolved.instructions.is_empty() {
        resolved.instructions = base.instructions;
        resolved.instruction_sources = base.instruction_sources;
    }

    resolved
}

/// Validate one or more config files without loading a full resolved config.
///
/// Reads each file and runs schema validation, aggregating all problems.
/// Useful for pre-flight checks and tooling.
pub fn validate_files(paths: &[&Path]) -> Vec<ConfigProblem> {
    let mut all_problems = Vec::new();
    for &path in paths {
        let content = match fs::read_to_string(path) {
            Ok(c) => c,
            Err(e) => {
                all_problems.push(ConfigProblem {
                    file_path: path.to_path_buf(),
                    field_path: None,
                    kind: ConfigProblemKind::DiscoveryError {
                        message: format!("failed to read file: {e}"),
                    },
                });
                continue;
            }
        };
        all_problems.extend(validation::validate_toml_string(&content, path));
    }
    all_problems
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::Mutex;
    use tempfile::TempDir;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    struct EnvVarGuard {
        name: &'static str,
        value: Option<std::ffi::OsString>,
    }

    impl EnvVarGuard {
        fn set(name: &'static str, value: impl AsRef<std::ffi::OsStr>) -> Self {
            let previous = std::env::var_os(name);
            // Safety: tests that mutate process environment hold ENV_LOCK.
            unsafe { std::env::set_var(name, value) };
            Self {
                name,
                value: previous,
            }
        }
    }

    impl Drop for EnvVarGuard {
        fn drop(&mut self) {
            // Safety: tests that mutate process environment hold ENV_LOCK.
            unsafe {
                if let Some(value) = &self.value {
                    std::env::set_var(self.name, value);
                } else {
                    std::env::remove_var(self.name);
                }
            }
        }
    }

    /// A root whose `config.toml` names no default and whose listings
    /// record no settled default, as after the owner cleared theirs by hand,
    /// loads with a default Swage settles from what the listings offer; and
    /// a root whose listings are lost loads with the owner's default naming
    /// a model only a listing supplied.
    #[test]
    fn a_root_loads_whichever_default_and_listings_it_holds() {
        let root = TempDir::new().unwrap();
        let provider =
            "[providers.entries.local]\nprotocol = \"openai\"\nbase_url = \"http://a/v1\"\n";
        fs::write(root.path().join("config.toml"), provider).unwrap();
        let mut listings = crate::model_listing::ModelListings::default();
        listings.follow(
            "local",
            &crate::ProviderEndpointConfig {
                protocol: crate::Protocol::OpenAi,
                base_url: Some("http://a/v1".into()),
                ..Default::default()
            },
            [
                ("beta".to_owned(), crate::ListedCapabilities::default()),
                ("alpha".to_owned(), crate::ListedCapabilities::default()),
            ],
        );
        fs::write(
            crate::model_listing::ModelListings::path(root.path()),
            listings.to_json(),
        )
        .unwrap();
        let loaded = load_running_config_from(root.path()).expect("the root loads");
        assert_eq!(loaded.models.default, "local/alpha");
        assert!(loaded.models.default_is_automatic());

        fs::write(
            root.path().join("config.toml"),
            format!("[models]\ndefault = \"local/beta\"\n\n{provider}"),
        )
        .unwrap();
        fs::write(
            crate::model_listing::ModelListings::path(root.path()),
            "not json",
        )
        .unwrap();
        let loaded = load_running_config_from(root.path()).expect("the root loads");
        assert_eq!(loaded.models.default, "local/beta");
        assert!(loaded.models.entries["local/beta"].missing_from_listing);
        assert!(!loaded.models.default_is_automatic());
    }

    #[test]
    fn an_owner_row_can_supply_the_automatic_default_after_the_listing_cache_is_lost() {
        let root = TempDir::new().unwrap();
        fs::write(
            root.path().join("config.toml"),
            r#"
            [providers.entries.local]
            protocol = "openai"
            base_url = "http://127.0.0.1:65535/v1"
            [models.entries.spare]
            provider_id = "local"
            model_id = "spare-wire"
        "#,
        )
        .unwrap();
        let cache = crate::model_listing::ModelListings::path(root.path());
        for corrupt in [false, true] {
            if corrupt {
                fs::write(&cache, "not json").unwrap();
            }
            let (config, problem) = load_running_config_with_listing_problem(root.path()).unwrap();
            assert_eq!(problem.is_some(), corrupt);
            assert_eq!(config.models.default, "spare");
            assert!(config.models.default_is_automatic());
        }
    }

    fn build_fixture(
        root: &Path,
        global_toml: Option<&str>,
        topic: &str,
        topic_toml: Option<&str>,
        agent: &str,
        agent_toml: Option<&str>,
    ) {
        if let Some(content) = global_toml {
            fs::write(root.join("config.toml"), content).unwrap();
        }
        let topic_dir = root.join("topics").join(topic);
        let agent_dir = topic_dir.join("agents").join(agent);
        fs::create_dir_all(&agent_dir).unwrap();
        if let Some(content) = topic_toml {
            fs::write(topic_dir.join("config.toml"), content).unwrap();
        }
        if let Some(content) = agent_toml {
            fs::write(agent_dir.join("config.toml"), content).unwrap();
        }
    }

    #[test]
    fn general_overlays_the_install_only_for_its_sessions_before_the_agent() {
        let tmp = TempDir::new().unwrap();
        fs::write(
            tmp.path().join("config.toml"),
            "[server]\nhost = \"10.0.0.1\"\nport = 3000\n",
        )
        .unwrap();
        let agent_dir = tmp.path().join("general").join("agents").join("bot");
        fs::create_dir_all(&agent_dir).unwrap();
        fs::write(agent_dir.join("config.toml"), "[server]\nport = 4000\n").unwrap();

        fs::write(
            tmp.path().join("general/config.toml"),
            "[server]\nhost = \"localhost\"\nport = 3500\n",
        )
        .unwrap();
        let running = load_running_config_from(tmp.path()).unwrap();
        assert_eq!(running.server.host, "10.0.0.1");
        assert_eq!(running.server.port, 3000);
        let hierarchy = configuration_hierarchy(tmp.path(), &ScopeLocation::General, Some("bot"));
        assert_eq!(
            hierarchy
                .iter()
                .map(|(level, _)| level.clone())
                .collect::<Vec<_>>(),
            vec![
                HierarchyLevel::Global,
                HierarchyLevel::Topic,
                HierarchyLevel::Agent
            ]
        );
        assert_eq!(hierarchy[2].1, agent_dir);

        let cfg = load_resolved_config_from(tmp.path(), &ScopeLocation::General, "bot")
            .expect("general scope resolves");
        assert_eq!(cfg.server.host, "localhost");
        assert_eq!(
            cfg.server.port, 4000,
            "the general scope's agent overlay applies"
        );
    }

    #[test]
    fn serialised_failure_bound_loads_and_accepts_an_agent_override() {
        let tmp = TempDir::new().unwrap();
        let mut original = ResolvedConfig::default();
        original.runtime.tools.max_identical_failures = 7;
        let config_path = tmp.path().join("config.toml");
        fs::write(
            &config_path,
            toml::to_string(&PartialConfig::from(original)).unwrap(),
        )
        .unwrap();
        assert!(validate_files(&[&config_path]).is_empty());
        let inherited = load_resolved_config_from(tmp.path(), &ScopeLocation::General, "bot")
            .expect("serialised tool settings load");
        assert_eq!(inherited.runtime.tools.max_identical_failures, 7);

        let agent_dir = ScopeLocation::General.agent_dir(tmp.path(), "bot");
        fs::create_dir_all(&agent_dir).unwrap();
        fs::write(
            agent_dir.join("config.toml"),
            "[tools]\nmax_identical_failures = 1\n",
        )
        .unwrap();
        let overridden = load_resolved_config_from(tmp.path(), &ScopeLocation::General, "bot")
            .expect("agent tool settings load");
        assert_eq!(overridden.runtime.tools.max_identical_failures, 1);
    }

    #[test]
    fn three_level_merge_applies_overrides() {
        let tmp = TempDir::new().unwrap();
        build_fixture(
            tmp.path(),
            Some("[server]\nhost = \"10.0.0.1\"\nport = 3000\n"),
            "proj",
            Some("[models]\ndefault_model_id = \"claude-opus\"\n"),
            "bot",
            Some("[server]\nport = 4000\n"),
        );

        let cfg = load_resolved_config_from(tmp.path(), &ScopeLocation::topic("proj"), "bot")
            .expect("should succeed");
        assert_eq!(cfg.server.host, "10.0.0.1", "global host should survive");
        assert_eq!(cfg.server.port, 4000, "agent overrides global port");
        assert_eq!(
            cfg.default_model_id(),
            "claude-opus",
            "topic model should apply"
        );
    }

    /// A scope's file is known to have set a tool list even where the list is
    /// the installation's word for word, and the installation's own file
    /// counts for none.
    #[test]
    fn the_tool_lists_a_scopes_files_set_are_known() {
        let lists = |topic: Option<&str>, agent: Option<&str>| {
            let tmp = TempDir::new().unwrap();
            build_fixture(
                tmp.path(),
                Some("[tools]\nallow = [\"*\"]\ndeny = [\"shell\"]\n"),
                "proj",
                topic,
                "bot",
                agent,
            );
            load_resolved_config_from(tmp.path(), &ScopeLocation::topic("proj"), "bot")
                .expect("should succeed")
                .scoped_tool_lists
        };
        let set = |allow, deny| ScopedToolLists { allow, deny };

        assert_eq!(lists(None, None), set(false, false));
        assert_eq!(
            lists(Some("[tools]\nallow = [\"*\"]\n"), None),
            set(true, false)
        );
        assert_eq!(
            lists(
                Some("[tools]\nallow = [\"*\"]\n"),
                Some("[tools]\ndeny = []\n")
            ),
            set(true, true)
        );
        assert_eq!(
            lists(Some("[tools]\nshell_timeout_secs = 60\n"), None),
            set(false, false)
        );
    }

    #[test]
    fn missing_config_files_silently_skipped() {
        let tmp = TempDir::new().unwrap();
        build_fixture(
            tmp.path(),
            Some("[server]\nport = 5000\n"),
            "bare-topic",
            None,
            "default",
            None,
        );

        let cfg =
            load_resolved_config_from(tmp.path(), &ScopeLocation::topic("bare-topic"), "default")
                .expect("should succeed even with missing intermediate configs");
        assert_eq!(cfg.server.port, 5000);
    }

    #[test]
    fn load_resolved_config_reads_root_from_environment() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let tmp = TempDir::new().unwrap();
        build_fixture(
            tmp.path(),
            Some("[server]\nport = 5042\n"),
            "env-topic",
            Some("[models]\ndefault_model_id = \"env-model\"\n"),
            "env-agent",
            Some("[server]\nhost = \"127.0.0.42\"\n"),
        );
        let _env_guard = EnvVarGuard::set("SWAGE_HOME", tmp.path());

        let cfg = load_resolved_config(&ScopeLocation::topic("env-topic"), "env-agent")
            .expect("env-derived root should resolve config");

        assert_eq!(cfg.server.host, "127.0.0.42");
        assert_eq!(cfg.server.port, 5042);
        assert_eq!(cfg.default_model_id(), "env-model");
    }

    /// A relative `SWAGE_HOME` names the root as an absolute path, so what is
    /// recorded beneath it — a saved image's path among them — is absolute.
    #[test]
    fn a_relative_root_from_the_environment_is_made_absolute() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let _env_guard = EnvVarGuard::set("SWAGE_HOME", "relative-swage-home");

        let root = crate::discovery::effective_root_path();

        assert!(root.is_absolute(), "{}", root.display());
        assert_eq!(
            root,
            std::env::current_dir().unwrap().join("relative-swage-home")
        );
    }

    #[test]
    fn search_config_rejects_unused_fields_at_load() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(
            tmp.path().join("config.toml"),
            r#"[tools.search]
provider_type = "searxng"
base_url = "http://localhost:8080"
api_key = "x"
"#,
        )
        .unwrap();
        let error = load_resolved_config_from(tmp.path(), &ScopeLocation::General, "default")
            .expect_err("unused search fields must be refused at load");
        assert!(
            error.to_string().contains("api_key"),
            "field must be named: {error}"
        );
    }

    #[test]
    fn a_sparse_layer_is_judged_with_what_it_inherits() {
        let tmp = TempDir::new().unwrap();
        fs::write(
            tmp.path().join("config.toml"),
            "[tools.search]\nprovider_type = \"searxng\"\nbase_url = \"http://search.invalid\"\n\
             [communication.context_transfer]\nmode = \"explicit\"\n",
        )
        .unwrap();
        let agent_dir = ScopeLocation::General.agent_dir(tmp.path(), "bot");
        fs::create_dir_all(&agent_dir).unwrap();
        fs::write(
            agent_dir.join("config.toml"),
            "[tools.search]\nprovider_type = \"searxng\"\n\
             [communication.context_transfer]\nallowed_fields = [\"user\"]\n",
        )
        .unwrap();
        let resolved = load_resolved_config_from(tmp.path(), &ScopeLocation::General, "bot")
            .expect("fields the agent file leaves out are inherited");
        let search = resolved.runtime.tools.search.expect("search inherited");
        assert_eq!(search.base_url, "http://search.invalid");

        fs::write(
            agent_dir.join("config.toml"),
            "[tools.search]\nprovider_type = \"brave\"\n",
        )
        .unwrap();
        let error = load_resolved_config_from(tmp.path(), &ScopeLocation::General, "bot")
            .expect_err("a value the layer introduces is still refused");
        let problem = &error.problems[0];
        assert_eq!(problem.file_path, agent_dir.join("config.toml"));
        assert_eq!(problem.field_path.as_deref(), Some("tools"));
        assert!(error.to_string().contains("search.provider_type"));
        assert_eq!(error.problems.len(), 1, "{error}");
    }

    #[test]
    fn a_topic_can_select_a_model_and_provider_inherited_from_the_install() {
        let tmp = TempDir::new().unwrap();
        build_fixture(
            tmp.path(),
            Some(
                r#"
[providers]
default = "install"
[providers.entries.install]
protocol = "openai"
[models]
default = "shared"
[models.entries.shared]
provider_id = "install"
model_id = "shared"
"#,
            ),
            "project",
            Some(
                r#"
[providers]
default = "install"
[providers.entries.local]
protocol = "openai"
[models]
default = "shared"
[models.entries.extra]
provider_id = "local"
model_id = "extra"
"#,
            ),
            "bot",
            None,
        );
        let scope = ScopeLocation::topic("project");
        let resolved = load_resolved_config_from(tmp.path(), &scope, "bot").unwrap();

        assert_eq!(resolved.providers.default, "install");
        assert_eq!(resolved.models.default, "shared");
        assert_eq!(resolved.models.entries["extra"].provider_id, "local");
        assert_eq!(resolved.models.entries["shared"].provider_id, "install");
    }

    #[test]
    fn validation_errors_returned_as_config_error() {
        let tmp = TempDir::new().unwrap();
        build_fixture(
            tmp.path(),
            Some("this is not toml ==="),
            "proj",
            None,
            "bot",
            None,
        );

        let result = load_resolved_config_from(tmp.path(), &ScopeLocation::topic("proj"), "bot");
        assert!(
            result.is_err(),
            "malformed global config should produce Err"
        );
    }

    #[test]
    fn resolved_catalog_reference_errors_returned_as_config_error() {
        let tmp = TempDir::new().unwrap();
        build_fixture(
            tmp.path(),
            Some("[models]\ndefault = \"missing\"\n"),
            "proj",
            None,
            "bot",
            None,
        );

        let error = load_resolved_config_from(tmp.path(), &ScopeLocation::topic("proj"), "bot")
            .expect_err("missing default model entry should produce Err");

        assert!(
            error
                .problems
                .iter()
                .any(
                    |problem| problem.field_path.as_deref() == Some("models.default")
                        && matches!(&problem.kind, ConfigProblemKind::SemanticError { .. })
                ),
            "missing resolved default model should be reported, got: {error:?}"
        );
    }

    #[test]
    fn validate_files_reports_errors() {
        let tmp = TempDir::new().unwrap();
        let bad_file = tmp.path().join("config.toml");
        fs::write(&bad_file, "[server]\nport = \"not a number\"\n").unwrap();

        let problems = validate_files(&[bad_file.as_path()]);
        assert!(!problems.is_empty(), "should report validation problems");
    }

    // --- Task overlay ---

    #[test]
    fn apply_overlay_overrides_provider_model() {
        let base = ResolvedConfig::default();
        let overlay = PartialConfig {
            models: Some(merge::PartialModelCatalogConfig {
                default_model_id: Some("task-model".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };

        let result = apply_overlay(base, overlay);
        assert_eq!(result.default_model_id(), "task-model");
        // Other fields should keep defaults
        assert_eq!(result.server.port, 3000);
    }

    #[test]
    fn apply_overlay_preserves_instructions() {
        let base = ResolvedConfig {
            instructions: "You are a helpful assistant.".to_string(),
            ..Default::default()
        };

        let overlay = PartialConfig {
            models: Some(merge::PartialModelCatalogConfig {
                default_model_id: Some("fast-model".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };

        let result = apply_overlay(base, overlay);
        assert_eq!(result.instructions, "You are a helpful assistant.");
        assert_eq!(result.default_model_id(), "fast-model");
    }

    #[test]
    fn apply_overlay_empty_overlay_preserves_base() {
        let mut base = ResolvedConfig::default();
        base.server.port = 9999;
        base.set_default_model_id("my-model".to_string());

        let result = apply_overlay(base.clone(), PartialConfig::default());
        assert_eq!(result.server.port, 9999);
        assert_eq!(result.default_model_id(), "my-model");
    }

    #[test]
    fn scope_layers_overlay_the_running_configuration_without_rereading_the_global_file() {
        let tmp = TempDir::new().unwrap();
        build_fixture(
            tmp.path(),
            Some("[server]\nport = 9000\n"),
            "proj",
            Some("[communication]\nmessage_ttl_secs = 73\n"),
            "bot",
            Some("[server]\nport = 4000\n"),
        );
        let topic_instructions = ScopeLocation::topic("proj")
            .data_dir(tmp.path())
            .join("instructions");
        fs::create_dir_all(&topic_instructions).unwrap();
        fs::write(topic_instructions.join("01-topic.md"), "TOPIC_RULES").unwrap();

        // The running configuration carries what the disk does not: a
        // command-line override and the instructions assembled at startup.
        let mut running = ResolvedConfig::default();
        running.server.port = 4242;
        running.instructions = "RUNNING_INSTRUCTIONS".to_string();
        running.runtime.tools.shell_timeout_secs = 321;

        let session = overlay_scope_layers(
            running.clone(),
            tmp.path(),
            &ScopeLocation::topic("proj"),
            "bot",
        )
        .expect("scope layers overlay");
        assert_eq!(
            session.server.port, 4000,
            "the agent layer applies over the running configuration"
        );
        assert_eq!(
            session.runtime.communication.message_ttl_secs, 73,
            "the topic layer applies"
        );
        assert_eq!(
            session.runtime.tools.shell_timeout_secs, 321,
            "a running field no layer names survives"
        );
        let topic_marker = session
            .instructions
            .find("<!-- level: Topic -->")
            .expect("the topic's instructions are attributed");
        assert!(
            session.instructions.starts_with("RUNNING_INSTRUCTIONS"),
            "the running instructions come first: {}",
            session.instructions
        );
        assert!(
            session.instructions[topic_marker..].contains("TOPIC_RULES"),
            "the topic's instructions append after them: {}",
            session.instructions
        );

        let no_agent_layer =
            overlay_scope_layers(running, tmp.path(), &ScopeLocation::topic("proj"), "other")
                .expect("topic layer alone");
        assert_eq!(
            no_agent_layer.server.port, 4242,
            "the global file's 9000 is never read: the running port stands until the next start"
        );
    }

    #[test]
    fn a_scope_with_no_layers_runs_under_the_running_configuration_unchanged() {
        let tmp = TempDir::new().unwrap();
        build_fixture(
            tmp.path(),
            Some("[server]\nport = 9000\n"),
            "bare",
            None,
            "bot",
            None,
        );
        let mut running = ResolvedConfig::default();
        running.server.port = 4242;
        running.instructions = "RUNNING_INSTRUCTIONS".to_string();
        running.runtime.tools.shell_timeout_secs = 321;
        running.runtime.communication.message_ttl_secs = 55;
        running.runtime.sessions.archive_after_days = 30;
        running.sandbox.allow_degraded_execution = true;
        running.experimentation.enabled = false;

        for scope in [ScopeLocation::topic("bare"), ScopeLocation::General] {
            let session = overlay_scope_layers(running.clone(), tmp.path(), &scope, "bot")
                .expect("overlay of no layers");
            assert_eq!(
                session, running,
                "{scope:?}: the overlay of nothing is the running configuration itself"
            );
        }
    }

    #[test]
    fn instruction_only_scopes_preserve_an_injected_running_catalogue() {
        let tmp = TempDir::new().unwrap();
        let scope = ScopeLocation::topic("proj");
        let instruction_dir = scope.data_dir(tmp.path()).join("instructions");
        fs::create_dir_all(&instruction_dir).unwrap();
        fs::write(instruction_dir.join("01-rules.md"), "TOPIC_RULES").unwrap();
        let mut running = ResolvedConfig::default();
        running.providers.entries.insert(
            "codex".into(),
            crate::ProviderEndpointConfig {
                protocol: crate::Protocol::Codex,
                ..Default::default()
            },
        );
        // In-process callers can inject catalogues that the file loader
        // deliberately refuses. An instruction overlay does not load one.
        fs::write(
            tmp.path().join("config.toml"),
            "[providers.entries.codex]\nprotocol = \"codex\"\n",
        )
        .unwrap();
        let error = load_running_config_from(tmp.path())
            .expect_err("file loading still refuses the built-in Codex protocol");
        assert!(error.to_string().contains("temporarily disabled"));
        let session = overlay_scope_layers(running.clone(), tmp.path(), &scope, "bot")
            .expect("an unchanged running catalogue is taken as given");
        assert_eq!(session.providers, running.providers);
        assert!(session.instructions.contains("TOPIC_RULES"));

        // File-based configuration still crosses the validation boundary.
        fs::write(
            scope.data_dir(tmp.path()).join("config.toml"),
            "[models]\ndefault = \"missing\"\n",
        )
        .unwrap();
        let error = overlay_scope_layers(running, tmp.path(), &scope, "bot")
            .expect_err("a scope file cannot introduce a missing model reference");
        assert!(
            error
                .problems
                .iter()
                .any(|problem| { problem.field_path.as_deref() == Some("models.default") })
        );
    }

    #[test]
    fn catalogue_refusal_names_the_topic_that_selects_an_agents_broken_row() {
        let root = TempDir::new().unwrap();
        let scope = ScopeLocation::topic("orchard");
        let topic = scope.data_dir(root.path()).join("config.toml");
        let agent = scope.agent_dir(root.path(), "scribe").join("config.toml");
        fs::create_dir_all(agent.parent().unwrap()).unwrap();
        fs::write(&topic, "[models]\ndefault = 'worker'\n").unwrap();
        fs::write(
            &agent,
            "[models.entries.worker]\nprovider_id = 'absent'\nmodel_id = 'wire'\n",
        )
        .unwrap();
        let base = validation::parse_and_validate(
            "[providers.entries.local]\nprotocol = 'openai'\n[models]\ndefault = 'safe'\n[models.entries.safe]\nprovider_id = 'local'\nmodel_id = 'safe'\n",
            &root.path().join("config.toml"),
        ).unwrap();
        let error =
            overlay_scope_layers(merge::resolve(base), root.path(), &scope, "scribe").unwrap_err();
        let files: Vec<_> = error
            .problems
            .iter()
            .filter(|problem| {
                problem.field_path.as_deref() == Some("models.entries.worker.provider_id")
            })
            .map(|problem| &problem.file_path)
            .collect();
        assert_eq!(files, [&topic, &agent], "{error}");
    }

    #[test]
    fn a_scope_file_cannot_set_an_install_only_setting() {
        let passthrough = "[sandbox]\nenvironment_passthrough = [\"EXAMPLE_TOKEN\"]\n";
        let access = "[server]\naccess = \"off\"\n";
        for (field, config) in [
            ("sandbox.environment_passthrough", passthrough),
            ("server.access", access),
        ] {
            for (topic_toml, agent_toml, offending) in [
                (Some(config), None, "topics/proj/config.toml"),
                (None, Some(config), "agents/bot/config.toml"),
            ] {
                let tmp = TempDir::new().unwrap();
                build_fixture(tmp.path(), None, "proj", topic_toml, "bot", agent_toml);
                let error = overlay_scope_layers(
                    ResolvedConfig::default(),
                    tmp.path(),
                    &ScopeLocation::topic("proj"),
                    "bot",
                )
                .expect_err("the setting is the install's alone");
                assert!(
                    error.problems.iter().any(|problem| {
                        problem.file_path.ends_with(offending)
                            && problem.field_path.as_deref() == Some(field)
                    }),
                    "the problem names the file and the setting: {error:?}"
                );
            }
        }

        let tmp = TempDir::new().unwrap();
        let install = format!("{passthrough}\n{access}");
        build_fixture(tmp.path(), Some(&install), "proj", None, "bot", None);
        let running =
            load_running_config_from(tmp.path()).expect("the install's file holds both settings");
        assert_eq!(
            running.sandbox.environment_passthrough,
            vec!["EXAMPLE_TOKEN"]
        );
        assert_eq!(
            running.server.access,
            swage_protocol::client::access::AccessGateMode::Off
        );
    }

    #[test]
    fn an_invalid_scope_file_fails_the_overlay() {
        let tmp = TempDir::new().unwrap();
        build_fixture(
            tmp.path(),
            None,
            "proj",
            Some("[server]\nport = \"not a port\"\n"),
            "bot",
            None,
        );

        let error = overlay_scope_layers(
            ResolvedConfig::default(),
            tmp.path(),
            &ScopeLocation::topic("proj"),
            "bot",
        )
        .expect_err("a present but invalid topic file is an error, not a silent skip");
        assert!(
            error
                .problems
                .iter()
                .any(|problem| problem.file_path.ends_with("topics/proj/config.toml")),
            "the problem names the offending file: {error:?}"
        );
    }

    #[test]
    fn scope_overlays_preserve_attachment_policy_and_instruction_provenance() {
        let tmp = TempDir::new().unwrap();
        let scope = ScopeLocation::topic("proj");
        let global_instructions = tmp.path().join("instructions");
        let topic_dir = scope.data_dir(tmp.path());
        let topic_instructions = topic_dir.join("instructions");
        fs::create_dir_all(&global_instructions).unwrap();
        fs::create_dir_all(&topic_instructions).unwrap();
        fs::write(global_instructions.join("global.md"), "GLOBAL_RULES").unwrap();
        fs::write(topic_instructions.join("topic.md"), "TOPIC_RULES").unwrap();
        fs::write(
            tmp.path().join("config.toml"),
            "[attachments]\naccepted_schemes = ['http']\n",
        )
        .unwrap();
        let running = load_running_config_from(tmp.path()).unwrap();
        fs::write(
            tmp.path().join("config.toml"),
            "[attachments]\naccepted_schemes = ['file']\n",
        )
        .unwrap();

        let first = overlay_scope_layers(running.clone(), tmp.path(), &scope, "bot").unwrap();
        assert_eq!(first.runtime.attachments.accepted_schemes, ["http"]);
        assert_eq!(
            first.instruction_sources,
            [HierarchyLevel::Global, HierarchyLevel::Topic]
        );
        assert!(first.instructions.starts_with(&running.instructions));
        assert_eq!(first.instructions.matches("GLOBAL_RULES").count(), 1);
        assert_eq!(first.instructions.matches("TOPIC_RULES").count(), 1);

        fs::write(
            topic_dir.join("config.toml"),
            "[attachments]\naccepted_schemes = ['data']\n",
        )
        .unwrap();
        fs::write(topic_instructions.join("topic.md"), "UPDATED_TOPIC_RULES").unwrap();
        let next = overlay_scope_layers(running, tmp.path(), &scope, "bot").unwrap();
        assert_eq!(next.runtime.attachments.accepted_schemes, ["data"]);
        assert!(next.instructions.contains("UPDATED_TOPIC_RULES"));
        assert_eq!(next.instruction_sources, first.instruction_sources);
    }

    #[test]
    fn the_running_configuration_is_the_global_layer_alone() {
        let tmp = TempDir::new().unwrap();
        build_fixture(
            tmp.path(),
            Some("[server]\nport = 9000\n"),
            "proj",
            Some("[server]\nport = 9100\n"),
            "default",
            Some("[server]\nport = 9200\n"),
        );

        let running = load_running_config_from(tmp.path()).expect("global layer");

        assert_eq!(
            running.server.port, 9000,
            "topic and agent layers belong to sessions and reach the running configuration only through a turn's overlay"
        );
    }
}
