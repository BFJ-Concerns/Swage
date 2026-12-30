use crate::model::AccessGateMode;
#[cfg(test)]
use crate::model::Protocol;
use crate::model::{
    ChannelsConfig, ExperimentLocationConfig, ExperimentationConfig, GenerationConfig,
    GenerationPresetConfig, LogLevel, LoggingConfig, ModelCatalogConfig, ModelEndpointConfig,
    OutputConfig, ProviderCatalogConfig, ProviderEndpointConfig, ResolvedConfig, SandboxConfig,
    SchedulingConfig, ServerConfig, TelegramChannelConfig,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
pub use swage_protocol::client::settings::{
    PartialAttachmentsConfig, PartialMemoryConfig, PartialSessionsConfig,
};

use swage_protocol::client::runtime_settings::PartialRuntimeSettings;

// ---------------------------------------------------------------------------
// Partial section types — mirror of model types, all fields Option<T>
// ---------------------------------------------------------------------------

/// Partial mirror of `ServerConfig`. Each field is independently overridable.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PartialServerConfig {
    pub host: Option<String>,
    pub port: Option<u16>,
    pub access: Option<AccessGateMode>,
}

/// Partial mirror of `ProviderCatalogConfig`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PartialProviderCatalogConfig {
    pub default: Option<String>,
    pub entries: Option<HashMap<String, ProviderEndpointConfig>>,
}

/// Partial mirror of `ModelCatalogConfig`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PartialModelCatalogConfig {
    pub default: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub light: Option<String>,
    pub default_model_id: Option<String>,
    pub entries: Option<HashMap<String, ModelEndpointConfig>>,
}

/// Partial mirror of `SandboxConfig`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PartialSandboxConfig {
    pub enabled: Option<bool>,
    pub allow_degraded_execution: Option<bool>,
    pub network: Option<swage_protocol::client::settings::SandboxNetwork>,
    pub egress_hosts: Option<Vec<String>>,
    pub environment_passthrough: Option<Vec<String>>,
    pub local_sockets: Option<Vec<String>>,
}

/// Partial mirror of `LoggingConfig`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PartialLoggingConfig {
    pub level: Option<LogLevel>,
}

/// Partial mirror of `GenerationConfig`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PartialGenerationConfig {
    #[serde(default, with = "crate::preset_file")]
    pub presets: Option<HashMap<String, GenerationPresetConfig>>,
}

/// Partial mirror of `ChannelsConfig`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PartialChannelsConfig {
    pub telegram: Option<PartialTelegramChannelConfig>,
}

/// Partial mirror of `TelegramChannelConfig`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PartialTelegramChannelConfig {
    pub bot_token_secret_ref: Option<Option<String>>,
    pub bot_token_env: Option<Option<String>>,
    pub api_base_url: Option<String>,
    pub poll_timeout_secs: Option<u64>,
}

/// Partial mirror of `ExperimentationConfig`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PartialExperimentationConfig {
    pub enabled: Option<bool>,
    pub locations: Option<HashMap<String, PartialExperimentLocationConfig>>,
}

/// Partial mirror of `ExperimentLocationConfig`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PartialExperimentLocationConfig {
    pub enabled: Option<bool>,
    pub forced_variant: Option<Option<String>>,
}

/// Partial mirror of `OutputConfig`. Each field is independently overridable.
///
/// `schema` uses a double-option to distinguish "field not present" (outer
/// `None`) from "field explicitly cleared" (`Some(None)`) from "field set to a
/// schema" (`Some(Some(value))`). The outer option controls inheritance; the
/// inner mirrors the `Option<Value>` in the resolved type.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PartialOutputConfig {
    /// JSON Schema to validate agent output against. Outer `None` means "not
    /// configured at this level"; `Some(None)` actively clears an inherited
    /// schema.
    pub schema: Option<Option<serde_json::Value>>,
    /// Override for the maximum number of validation-retry attempts.
    pub max_retries: Option<u32>,
}

/// Partial mirror of `SchedulingConfig`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PartialSchedulingConfig {
    pub run_history_max_age_days: Option<u64>,
    pub run_history_max_per_schedule: Option<u32>,
}

/// A single hierarchy level's config contribution — every section and field
/// is optional so a level need only specify what it wants to override.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PartialConfig {
    pub server: Option<PartialServerConfig>,
    pub providers: Option<PartialProviderCatalogConfig>,
    pub models: Option<PartialModelCatalogConfig>,
    pub sandbox: Option<PartialSandboxConfig>,
    pub logging: Option<PartialLoggingConfig>,
    pub experimentation: Option<PartialExperimentationConfig>,
    pub output: Option<PartialOutputConfig>,
    pub scheduling: Option<PartialSchedulingConfig>,
    #[serde(flatten)]
    pub runtime: PartialRuntimeSettings,
    pub generation: Option<PartialGenerationConfig>,
    pub channels: Option<PartialChannelsConfig>,
    /// Top-level bypass for approval prompts.
    /// Mirrors `ResolvedConfig::dangerously_skip_permissions`.
    #[serde(default)]
    pub dangerously_skip_permissions: Option<bool>,
    pub default_agent: Option<String>,
    /// Mirrors `ResolvedConfig::permission_preset`.
    #[serde(default)]
    pub permission_preset: Option<swage_protocol::client::permission::PermissionPreset>,
    /// Mirrors `ResolvedConfig::waits_for_yes`.
    #[serde(default)]
    pub waits_for_yes: Option<Vec<swage_protocol::client::resource::WaitsForYes>>,
    /// Mirrors `ResolvedConfig::ask_before_changes`.
    #[serde(default)]
    pub ask_before_changes: Option<bool>,
    /// What each provider's listing offers. Never read from or written to a
    /// configuration file: the global load takes it from the saved listings
    /// ([`crate::model_listing`]), and a resolved configuration carries it
    /// back.
    #[serde(skip)]
    pub model_listings: Option<crate::model_listing::ModelListings>,
    /// The service addresses an agent set. Never read from or written to a
    /// configuration file: the global load takes it from the record kept
    /// beside `config.toml` ([`crate::agent_set_endpoints`]), and a resolved
    /// configuration carries it back.
    #[serde(skip)]
    pub agent_set_endpoints: Option<crate::AgentSetEndpoints>,
}

// ---------------------------------------------------------------------------
// ResolvedConfig → PartialConfig conversion (for overlay merging)
// ---------------------------------------------------------------------------

impl From<ResolvedConfig> for PartialConfig {
    /// Every configuration field goes back into its partial: the overlay of a
    /// session's scope layers starts from this conversion of the running
    /// configuration, so a field left behind here would reset to its default
    /// on every turn. The exhaustive destructuring makes a new field a
    /// compile error until it is carried. Instructions, declared
    /// skills and the tools a definition names without effect are not
    /// configuration fields and are carried by the resolver; the
    /// revision numbers the running configuration alone.
    fn from(r: ResolvedConfig) -> Self {
        let ResolvedConfig {
            server,
            providers,
            models,
            sandbox,
            logging,
            experimentation,
            output,
            declared_skills: _,
            tools_without_effect: _,
            original_denials: _,
            tool_grant_bounds: _,
            scoped_tool_lists: _,
            narrowed_tool_bundles: _,
            scheduling,
            runtime,
            generation,
            channels,
            instructions: _,
            instruction_sources: _,
            dangerously_skip_permissions,
            default_agent,
            permission_preset,
            waits_for_yes,
            ask_before_changes,
            agent_set_endpoints,
            revision: _,
        } = r;
        PartialConfig {
            server: Some(PartialServerConfig {
                host: Some(server.host),
                port: Some(server.port),
                access: Some(server.access),
            }),
            providers: Some(PartialProviderCatalogConfig {
                default: Some(providers.default),
                entries: if providers.entries.is_empty() {
                    None
                } else {
                    Some(providers.entries)
                },
            }),
            models: Some(PartialModelCatalogConfig {
                // Swage's default is settled again from the listings, so it
                // stays Swage's and is never taken for the owner's.
                default: Some(if models.default_is_automatic() {
                    String::new()
                } else {
                    models.default
                }),
                light: (!models.light.is_empty()).then_some(models.light),
                default_model_id: None,
                entries: if models.entries.is_empty() && models.withheld.is_empty() {
                    None
                } else {
                    Some(models.entries.into_iter().chain(models.withheld).collect())
                },
            }),
            sandbox: Some(PartialSandboxConfig {
                enabled: Some(sandbox.enabled),
                allow_degraded_execution: Some(sandbox.allow_degraded_execution),
                network: Some(sandbox.network),
                egress_hosts: Some(sandbox.egress_hosts),
                environment_passthrough: Some(sandbox.environment_passthrough),
                local_sockets: Some(sandbox.local_sockets),
            }),
            logging: Some(PartialLoggingConfig {
                level: Some(logging.level),
            }),
            experimentation: Some(PartialExperimentationConfig {
                enabled: Some(experimentation.enabled),
                locations: if experimentation.locations.is_empty() {
                    None
                } else {
                    Some(
                        experimentation
                            .locations
                            .into_iter()
                            .map(|(key, location)| {
                                (
                                    key,
                                    PartialExperimentLocationConfig {
                                        enabled: Some(location.enabled),
                                        forced_variant: Some(location.forced_variant),
                                    },
                                )
                            })
                            .collect(),
                    )
                },
            }),
            output: Some(PartialOutputConfig {
                schema: Some(output.schema),
                max_retries: Some(output.max_retries),
            }),
            scheduling: Some(PartialSchedulingConfig {
                run_history_max_age_days: Some(scheduling.run_history_max_age_days),
                run_history_max_per_schedule: Some(scheduling.run_history_max_per_schedule),
            }),
            runtime: runtime.into(),
            generation: Some(PartialGenerationConfig {
                presets: if generation.presets.is_empty() {
                    None
                } else {
                    Some(generation.presets)
                },
            }),
            channels: Some(PartialChannelsConfig {
                telegram: channels
                    .telegram
                    .map(|telegram| PartialTelegramChannelConfig {
                        bot_token_secret_ref: Some(telegram.bot_token_secret_ref),
                        bot_token_env: Some(telegram.bot_token_env),
                        api_base_url: Some(telegram.api_base_url),
                        poll_timeout_secs: Some(telegram.poll_timeout_secs),
                    }),
            }),
            dangerously_skip_permissions: Some(dangerously_skip_permissions),
            default_agent,
            permission_preset: Some(permission_preset),
            waits_for_yes: Some(waits_for_yes.0),
            ask_before_changes: Some(ask_before_changes),
            model_listings: Some(models.listings),
            agent_set_endpoints: Some(agent_set_endpoints),
        }
    }
}

// ---------------------------------------------------------------------------
// Merge helpers
// ---------------------------------------------------------------------------

/// Merge two optional sections. If both are present, field-level merge is
/// performed with `merge_fn`. If only one is present, it passes through.
fn merge_section<S>(
    base: Option<S>,
    overlay: Option<S>,
    merge_fn: impl Fn(S, S) -> S,
) -> Option<S> {
    match (base, overlay) {
        (Some(b), Some(o)) => Some(merge_fn(b, o)),
        (Some(b), None) => Some(b),
        (None, Some(o)) => Some(o),
        (None, None) => None,
    }
}

trait MergeOverlay {
    fn merge_overlay(self, overlay: Self) -> Self;
}

macro_rules! impl_merge_overlay {
    ($type:ty { $($field:ident),+ $(,)? }) => {
        impl MergeOverlay for $type {
            fn merge_overlay(self, overlay: Self) -> Self {
                Self {
                    $($field: overlay.$field.or(self.$field)),+
                }
            }
        }
    };
}

impl_merge_overlay!(PartialServerConfig { host, port, access });
impl_merge_overlay!(PartialSandboxConfig {
    enabled,
    allow_degraded_execution,
    network,
    egress_hosts,
    environment_passthrough,
    local_sockets,
});
impl_merge_overlay!(PartialLoggingConfig { level });
impl_merge_overlay!(PartialOutputConfig {
    schema,
    max_retries,
});
impl_merge_overlay!(crate::model::QuestionTimerConfig {
    timeout,
    timeout_policy,
});

impl_merge_overlay!(PartialSchedulingConfig {
    run_history_max_age_days,
    run_history_max_per_schedule,
});
impl_merge_overlay!(PartialTelegramChannelConfig {
    bot_token_secret_ref,
    bot_token_env,
    api_base_url,
    poll_timeout_secs,
});

fn merge_overlay_section<S: MergeOverlay>(base: Option<S>, overlay: Option<S>) -> Option<S> {
    merge_section(base, overlay, MergeOverlay::merge_overlay)
}

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// Merge two `PartialConfig` values with child-wins semantics.
///
/// Sections are merged independently — an overlay that sets `[providers]`
/// does not erase a base `[server]`. Within a section, each field is merged
/// independently: the overlay value wins when present, otherwise the base
/// value is kept.
pub fn merge_partial(base: PartialConfig, overlay: PartialConfig) -> PartialConfig {
    PartialConfig {
        server: merge_overlay_section(base.server, overlay.server),
        providers: merge_section(base.providers, overlay.providers, |b, o| {
            let entries = match (b.entries, o.entries) {
                (Some(mut base_entries), Some(overlay_entries)) => {
                    base_entries.extend(overlay_entries);
                    Some(base_entries)
                }
                (base_entries, overlay_entries) => overlay_entries.or(base_entries),
            };
            PartialProviderCatalogConfig {
                default: o.default.or(b.default),
                entries,
            }
        }),
        models: merge_section(base.models, overlay.models, |b, o| {
            let overlay_changes_default = o.default.is_some();
            let effective_default = o.default.as_ref().or(b.default.as_ref());
            let overlay_replaces_default_entry = o
                .entries
                .as_ref()
                .zip(effective_default)
                .is_some_and(|(entries, default)| entries.contains_key(default));
            let entries = match (b.entries, o.entries) {
                (Some(mut base_entries), Some(overlay_entries)) => {
                    base_entries.extend(overlay_entries);
                    Some(base_entries)
                }
                (base_entries, overlay_entries) => overlay_entries.or(base_entries),
            };
            PartialModelCatalogConfig {
                default: o.default.or(b.default),
                light: o.light.or(b.light),
                default_model_id: if o.default_model_id.is_some() {
                    o.default_model_id
                } else if overlay_changes_default || overlay_replaces_default_entry {
                    None
                } else {
                    b.default_model_id
                },
                entries,
            }
        }),
        sandbox: merge_overlay_section(base.sandbox, overlay.sandbox),
        logging: merge_overlay_section(base.logging, overlay.logging),
        experimentation: merge_section(base.experimentation, overlay.experimentation, |b, o| {
            let locations = match (b.locations, o.locations) {
                (Some(mut base_locations), Some(overlay_locations)) => {
                    for (key, overlay_location) in overlay_locations {
                        match base_locations.entry(key) {
                            std::collections::hash_map::Entry::Occupied(mut entry) => {
                                let base_location = entry.get_mut();
                                base_location.enabled =
                                    overlay_location.enabled.or(base_location.enabled);
                                base_location.forced_variant = overlay_location
                                    .forced_variant
                                    .clone()
                                    .or_else(|| base_location.forced_variant.clone());
                            }
                            std::collections::hash_map::Entry::Vacant(entry) => {
                                entry.insert(overlay_location);
                            }
                        }
                    }
                    Some(base_locations)
                }
                (base_locations, overlay_locations) => overlay_locations.or(base_locations),
            };
            PartialExperimentationConfig {
                enabled: o.enabled.or(b.enabled),
                locations,
            }
        }),
        output: merge_overlay_section(base.output, overlay.output),
        scheduling: merge_overlay_section(base.scheduling, overlay.scheduling),
        runtime: base.runtime.overlay(overlay.runtime),
        generation: merge_section(base.generation, overlay.generation, |b, o| {
            let mut presets = b.presets.unwrap_or_default();
            if let Some(overlay_presets) = o.presets {
                presets.extend(overlay_presets);
            }
            PartialGenerationConfig {
                presets: Some(presets),
            }
        }),
        channels: merge_section(base.channels, overlay.channels, |b, o| {
            PartialChannelsConfig {
                telegram: merge_overlay_section(b.telegram, o.telegram),
            }
        }),
        dangerously_skip_permissions: overlay
            .dangerously_skip_permissions
            .or(base.dangerously_skip_permissions),
        default_agent: overlay.default_agent.or(base.default_agent),
        ask_before_changes: ask_before_changes(
            base.ask_before_changes,
            overlay.permission_preset,
            overlay.ask_before_changes,
        ),
        permission_preset: overlay.permission_preset.or(base.permission_preset),
        waits_for_yes: overlay.waits_for_yes.or(base.waits_for_yes),
        model_listings: overlay.model_listings.or(base.model_listings),
        agent_set_endpoints: overlay.agent_set_endpoints.or(base.agent_set_endpoints),
    }
}

/// Whether changes are asked about in a scope whose own file sets `preset`
/// and `ask`, over what the scope around it says. A file that sets a preset
/// and says nothing of asking has chosen a way of running that does not ask:
/// that is what every release before the setting meant by it, where the
/// install around the topic was `read_only`.
pub fn ask_before_changes(
    around: Option<bool>,
    preset: Option<swage_protocol::client::permission::PermissionPreset>,
    ask: Option<bool>,
) -> Option<bool> {
    ask.or(match preset {
        Some(_) => Some(false),
        None => around,
    })
}

/// Fold a chain of `PartialConfig` values left-to-right, with each later
/// entry winning over earlier ones.
///
/// An empty chain yields an empty `PartialConfig` (all defaults will be
/// applied by `resolve`).
pub fn merge_chain(configs: Vec<PartialConfig>) -> PartialConfig {
    configs
        .into_iter()
        .fold(PartialConfig::default(), merge_partial)
}

/// Resolve a `PartialConfig` into a `ResolvedConfig` by filling any absent
/// fields with their default values.
pub fn resolve(partial: PartialConfig) -> ResolvedConfig {
    let ds = ServerConfig::default();
    let dsb = SandboxConfig::default();
    let dlg = LoggingConfig::default();

    let s = partial.server.unwrap_or_default();
    let providers = partial.providers.unwrap_or_default();
    let models = partial.models.unwrap_or_default();
    let default_model_id_override = models.default_model_id.clone();
    let sb = partial.sandbox.unwrap_or_default();
    let lg = partial.logging.unwrap_or_default();

    let mut provider_catalog = ProviderCatalogConfig::default();
    provider_catalog.default = providers.default.unwrap_or(provider_catalog.default);
    if let Some(entries) = providers.entries {
        provider_catalog.entries.extend(entries);
    }

    let mut model_catalog = ModelCatalogConfig::default();
    model_catalog.default = models.default.unwrap_or(model_catalog.default);
    model_catalog.light = models.light.unwrap_or_default();
    if let Some(entries) = models.entries {
        model_catalog.entries.extend(entries);
    }
    model_catalog.listings = partial.model_listings.clone().unwrap_or_default();
    if let Some(model_id) = default_model_id_override {
        if model_catalog.default.is_empty() {
            model_catalog.default = "default".to_string();
        }
        let model = model_catalog
            .entries
            .entry(model_catalog.default.clone())
            .or_default();
        model.model_id = model_id;
        model.from_listing = false;
    }
    model_catalog.serve(&provider_catalog);
    // The owner's default is the one in force; with none, the one Swage
    // chose from the listings serves while they still offer it. The
    // listings then name a settled default exactly while Swage's is the
    // one in force. A full load settles one afresh where none is saved
    // (`resolve::resolve_layers`).
    if model_catalog.default.is_empty() {
        if let Some(settled) = model_catalog
            .listings
            .settled_default
            .take()
            .filter(|settled| model_catalog.entries.contains_key(settled))
        {
            model_catalog.default.clone_from(&settled);
            model_catalog.listings.settled_default = Some(settled);
        }
    } else {
        model_catalog.listings.settled_default = None;
    }

    ResolvedConfig {
        server: ServerConfig {
            host: s.host.unwrap_or(ds.host),
            port: s.port.unwrap_or(ds.port),
            access: s.access.unwrap_or(ds.access),
        },
        providers: provider_catalog,
        models: model_catalog,
        sandbox: SandboxConfig {
            enabled: sb.enabled.unwrap_or(dsb.enabled),
            allow_degraded_execution: sb
                .allow_degraded_execution
                .unwrap_or(dsb.allow_degraded_execution),
            network: sb.network.unwrap_or(dsb.network),
            egress_hosts: sb.egress_hosts.unwrap_or(dsb.egress_hosts),
            environment_passthrough: sb
                .environment_passthrough
                .unwrap_or(dsb.environment_passthrough),
            local_sockets: sb.local_sockets.unwrap_or(dsb.local_sockets),
        },
        logging: LoggingConfig {
            level: lg.level.unwrap_or(dlg.level),
        },
        generation: {
            let presets = partial
                .generation
                .and_then(|generation| generation.presets)
                .unwrap_or_default();
            GenerationConfig { presets }
        },
        channels: {
            let default = TelegramChannelConfig::default();
            let channels = partial.channels.unwrap_or_default();
            ChannelsConfig {
                telegram: channels.telegram.map(|telegram| TelegramChannelConfig {
                    bot_token_secret_ref: telegram
                        .bot_token_secret_ref
                        .unwrap_or(default.bot_token_secret_ref),
                    bot_token_env: telegram.bot_token_env.unwrap_or(default.bot_token_env),
                    api_base_url: telegram.api_base_url.unwrap_or(default.api_base_url),
                    poll_timeout_secs: telegram
                        .poll_timeout_secs
                        .unwrap_or(default.poll_timeout_secs),
                }),
            }
        },
        experimentation: {
            let de = ExperimentationConfig::default();
            let e = partial.experimentation.unwrap_or_default();
            ExperimentationConfig {
                enabled: e.enabled.unwrap_or(de.enabled),
                locations: e
                    .locations
                    .unwrap_or_default()
                    .into_iter()
                    .map(|(key, location)| {
                        let dl = ExperimentLocationConfig::default();
                        (
                            key,
                            ExperimentLocationConfig {
                                enabled: location.enabled.unwrap_or(dl.enabled),
                                forced_variant: location.forced_variant.unwrap_or(None),
                            },
                        )
                    })
                    .collect(),
            }
        },
        output: {
            let do_ = OutputConfig::default();
            let o = partial.output.unwrap_or_default();
            OutputConfig {
                schema: o.schema.unwrap_or(do_.schema),
                max_retries: o.max_retries.unwrap_or(do_.max_retries),
            }
        },
        declared_skills: Vec::new(),
        tools_without_effect: Vec::new(),
        original_denials: Vec::new(),
        tool_grant_bounds: Vec::new(),
        scoped_tool_lists: Default::default(),
        narrowed_tool_bundles: None,
        scheduling: {
            let ds = SchedulingConfig::default();
            let s = partial.scheduling.unwrap_or_default();
            SchedulingConfig {
                run_history_max_age_days: s
                    .run_history_max_age_days
                    .unwrap_or(ds.run_history_max_age_days),
                run_history_max_per_schedule: s
                    .run_history_max_per_schedule
                    .unwrap_or(ds.run_history_max_per_schedule),
            }
        },
        runtime: partial.runtime.resolve(),
        // Instructions are assembled separately by the instructions module
        instructions: String::new(),
        instruction_sources: Vec::new(),
        dangerously_skip_permissions: partial.dangerously_skip_permissions.unwrap_or(false),
        default_agent: partial.default_agent,
        permission_preset: partial.permission_preset.unwrap_or_default(),
        waits_for_yes: partial
            .waits_for_yes
            .map(crate::model::WaitsForYesList)
            .unwrap_or_default(),
        ask_before_changes: partial.ask_before_changes.unwrap_or_default(),
        agent_set_endpoints: partial.agent_set_endpoints.unwrap_or_default(),
        revision: 0,
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ContextTransferField;
    use crate::model::ModelCapabilitiesConfig;
    use swage_core::ApprovalTimeoutPolicy;
    use swage_core::QuestionTimer;
    use swage_protocol::client::permission::PermissionPreset;
    use swage_protocol::client::question::QuestionKind;

    #[test]
    fn a_topic_asks_before_changes_as_the_install_does_until_it_says_how_it_runs() {
        let file = |permission_preset, ask_before_changes| PartialConfig {
            permission_preset,
            ask_before_changes,
            ..Default::default()
        };
        let install = file(Some(PermissionPreset::Workspace), Some(true));
        for (topic, asks) in [
            (file(None, None), true),
            (file(None, Some(false)), false),
            (file(Some(PermissionPreset::Workspace), None), false),
            (file(Some(PermissionPreset::Unrestricted), Some(true)), true),
        ] {
            let preset = topic.permission_preset.unwrap_or_default();
            let resolved = resolve(merge_chain(vec![install.clone(), topic]));
            assert_eq!(resolved.permission_preset, preset);
            assert_eq!(resolved.ask_before_changes, asks, "{preset:?}");
        }
    }

    fn partial_with_server_host(host: &str) -> PartialConfig {
        PartialConfig {
            server: Some(PartialServerConfig {
                host: Some(host.to_string()),
                port: None,
                access: None,
            }),
            ..Default::default()
        }
    }

    fn partial_with_server_port(port: u16) -> PartialConfig {
        PartialConfig {
            server: Some(PartialServerConfig {
                host: None,
                port: Some(port),
                access: None,
            }),
            ..Default::default()
        }
    }

    fn partial_with_default_model_id(model: &str) -> PartialConfig {
        PartialConfig {
            models: Some(PartialModelCatalogConfig {
                default_model_id: Some(model.to_string()),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn overlay_wins_on_collision() {
        let base = partial_with_server_host("base-host");
        let overlay = partial_with_server_host("overlay-host");
        let merged = merge_partial(base, overlay);
        assert_eq!(merged.server.unwrap().host.unwrap(), "overlay-host");
    }

    #[test]
    fn base_fields_survive_when_overlay_does_not_set_them() {
        // base sets server.host, overlay sets server.port — both should survive
        let base = partial_with_server_host("127.0.0.1");
        let overlay = partial_with_server_port(4000);
        let merged = merge_partial(base, overlay);
        let server = merged.server.expect("server section should exist");
        assert_eq!(
            server.host.as_deref(),
            Some("127.0.0.1"),
            "host from base should survive"
        );
        assert_eq!(
            server.port,
            Some(4000),
            "port from overlay should be present"
        );
    }

    #[test]
    fn sections_are_independent() {
        // base has server section, overlay only has provider — base server must survive
        let base = PartialConfig {
            server: Some(PartialServerConfig {
                host: Some("10.0.0.1".to_string()),
                port: Some(3000),
                access: None,
            }),
            ..Default::default()
        };
        let overlay = partial_with_default_model_id("gpt-4o");
        let merged = merge_partial(base, overlay);

        // Server from base must survive even though overlay touched only provider
        let server = merged.server.expect("server from base should survive");
        assert_eq!(server.host.as_deref(), Some("10.0.0.1"));

        let models = merged
            .models
            .expect("models from overlay should be present");
        assert_eq!(models.default_model_id.as_deref(), Some("gpt-4o"));
    }

    #[test]
    fn three_level_chain_respects_priority() {
        // global: host=10.0.0.1, port=3000
        // topic: model=claude-opus
        // agent: port=4000
        let global = PartialConfig {
            server: Some(PartialServerConfig {
                host: Some("10.0.0.1".to_string()),
                port: Some(3000),
                access: None,
            }),
            ..Default::default()
        };
        let topic = partial_with_default_model_id("claude-opus");
        let agent = partial_with_server_port(4000);

        let merged = merge_chain(vec![global, topic, agent]);

        // Agent overrides global's port
        let server = merged.server.expect("server should exist");
        assert_eq!(
            server.host.as_deref(),
            Some("10.0.0.1"),
            "host from global survives"
        );
        assert_eq!(server.port, Some(4000), "agent overrides global port");

        // Topic's model survives
        let models = merged.models.expect("models should exist");
        assert_eq!(
            models.default_model_id.as_deref(),
            Some("claude-opus"),
            "topic model survives"
        );
    }

    #[test]
    fn absent_intermediate_level_passes_through() {
        // global: port=5000, empty middle, agent: model=foo
        let global = partial_with_server_port(5000);
        let middle = PartialConfig::default(); // nothing
        let agent = partial_with_default_model_id("foo");

        let merged = merge_chain(vec![global, middle, agent]);

        let server = merged.server.expect("server from global should survive");
        assert_eq!(server.port, Some(5000));
        let models = merged.models.expect("models from agent should be present");
        assert_eq!(models.default_model_id.as_deref(), Some("foo"));
    }

    #[test]
    fn resolve_uses_partial_values_over_defaults() {
        let partial = PartialConfig {
            server: Some(PartialServerConfig {
                host: Some("192.168.1.1".to_string()),
                port: Some(8080),
                access: None,
            }),
            ..Default::default()
        };
        let resolved = resolve(partial);
        assert_eq!(
            resolved.server.host, "192.168.1.1",
            "should use partial host"
        );
        assert_eq!(resolved.server.port, 8080, "should use partial port");
    }

    #[test]
    fn resolve_fills_absent_fields_with_defaults() {
        let partial = PartialConfig::default(); // all None
        let resolved = resolve(partial);
        let default = ResolvedConfig::default();
        assert_eq!(resolved.server.host, default.server.host);
        assert_eq!(resolved.server.port, default.server.port);
        assert_eq!(resolved.default_model_id(), default.default_model_id());
        assert_eq!(resolved.sandbox.enabled, default.sandbox.enabled);
    }

    #[test]
    fn resolve_uses_explicit_provider_model_catalogues() {
        let resolved = resolve(PartialConfig {
            providers: Some(PartialProviderCatalogConfig {
                default: Some("openai".to_string()),
                entries: Some(HashMap::from([(
                    "openai".to_string(),
                    ProviderEndpointConfig {
                        adapter: None,
                        display_name: None,
                        protocol: Protocol::OpenAi,
                        api_key_secret_ref: None,
                        api_key_env: Some("OPENAI_API_KEY".to_string()),
                        base_url: None,
                        command: None,
                        state_dir: None,
                        program_setup: false,
                        worker_staleness_threshold_ms: None,
                        plaintext_credentials: Default::default(),
                        api: None,
                    },
                )])),
            }),
            models: Some(PartialModelCatalogConfig {
                default: Some("fast".to_string()),
                entries: Some(HashMap::from([(
                    "fast".to_string(),
                    ModelEndpointConfig {
                        provider_id: "openai".to_string(),
                        model_id: "gpt-4o-mini".to_string(),
                        aliases: Vec::new(),
                        context_window: None,
                        generation_preset: None,
                        default_effort: None,
                        capabilities: ModelCapabilitiesConfig::default(),
                        listed: Default::default(),
                        checked: Default::default(),
                        missing_from_listing: false,
                        offered: true,
                        from_listing: false,
                        served_api: None,
                    },
                )])),
                ..Default::default()
            }),
            ..Default::default()
        });

        assert_eq!(resolved.providers.default, "openai");
        assert_eq!(resolved.models.default, "fast");
        assert_eq!(resolved.default_model_id(), "gpt-4o-mini");

        let provider = resolved
            .default_provider_endpoint()
            .expect("default provider should resolve");
        assert_eq!(provider.protocol, Protocol::OpenAi);
        assert_eq!(provider.api_key_env.as_deref(), Some("OPENAI_API_KEY"));
    }

    #[test]
    fn model_override_updates_existing_default_model_entry() {
        let mut base = ResolvedConfig::default();
        base.models.default = "workhorse".to_string();
        base.models.entries = HashMap::from([(
            "workhorse".to_string(),
            ModelEndpointConfig {
                provider_id: "anthropic".to_string(),
                model_id: "base-model".to_string(),
                aliases: Vec::new(),
                context_window: None,
                generation_preset: None,
                default_effort: None,
                capabilities: ModelCapabilitiesConfig::default(),
                listed: Default::default(),
                checked: Default::default(),
                missing_from_listing: false,
                offered: true,
                from_listing: false,
                served_api: None,
            },
        )]);

        let resolved = resolve(merge_partial(
            PartialConfig::from(base),
            PartialConfig {
                models: Some(PartialModelCatalogConfig {
                    default_model_id: Some("overlay-model".to_string()),
                    ..Default::default()
                }),
                ..Default::default()
            },
        ));

        assert_eq!(resolved.default_model_id(), "overlay-model");
        assert_eq!(
            resolved.models.entries["workhorse"].provider_id, "anthropic",
            "model overrides must not erase the provider reference"
        );
    }

    #[test]
    fn changing_default_model_clears_inherited_default_model_id_override() {
        let base = PartialConfig {
            models: Some(PartialModelCatalogConfig {
                light: None,
                default: Some("smart".to_string()),
                default_model_id: Some("parent-model-id".to_string()),
                entries: Some(HashMap::from([(
                    "smart".to_string(),
                    ModelEndpointConfig {
                        provider_id: "anthropic".to_string(),
                        model_id: "claude-3-7-sonnet".to_string(),
                        aliases: Vec::new(),
                        context_window: None,
                        generation_preset: None,
                        default_effort: None,
                        capabilities: ModelCapabilitiesConfig::default(),
                        listed: Default::default(),
                        checked: Default::default(),
                        missing_from_listing: false,
                        offered: true,
                        from_listing: false,
                        served_api: None,
                    },
                )])),
            }),
            ..Default::default()
        };
        let overlay = PartialConfig {
            models: Some(PartialModelCatalogConfig {
                default: Some("fast".to_string()),
                entries: Some(HashMap::from([(
                    "fast".to_string(),
                    ModelEndpointConfig {
                        provider_id: "openai".to_string(),
                        model_id: "gpt-4o-mini".to_string(),
                        aliases: Vec::new(),
                        context_window: None,
                        generation_preset: None,
                        default_effort: None,
                        capabilities: ModelCapabilitiesConfig::default(),
                        listed: Default::default(),
                        checked: Default::default(),
                        missing_from_listing: false,
                        offered: true,
                        from_listing: false,
                        served_api: None,
                    },
                )])),
                ..Default::default()
            }),
            ..Default::default()
        };

        let resolved = resolve(merge_partial(base, overlay));
        assert_eq!(resolved.models.default, "fast");
        assert_eq!(resolved.default_model_id(), "gpt-4o-mini");
        assert_eq!(resolved.models.entries["fast"].provider_id, "openai");
    }

    #[test]
    fn replacing_default_entry_clears_inherited_default_model_id_override() {
        let base = PartialConfig {
            models: Some(PartialModelCatalogConfig {
                light: None,
                default: Some("smart".to_string()),
                default_model_id: Some("parent-model-id".to_string()),
                entries: Some(HashMap::from([(
                    "smart".to_string(),
                    ModelEndpointConfig {
                        provider_id: "anthropic".to_string(),
                        model_id: "claude-3-7-sonnet".to_string(),
                        aliases: Vec::new(),
                        context_window: None,
                        generation_preset: None,
                        default_effort: None,
                        capabilities: ModelCapabilitiesConfig::default(),
                        listed: Default::default(),
                        checked: Default::default(),
                        missing_from_listing: false,
                        offered: true,
                        from_listing: false,
                        served_api: None,
                    },
                )])),
            }),
            ..Default::default()
        };
        let overlay = PartialConfig {
            models: Some(PartialModelCatalogConfig {
                entries: Some(HashMap::from([(
                    "smart".to_string(),
                    ModelEndpointConfig {
                        provider_id: "openai".to_string(),
                        model_id: "gpt-4.1-mini".to_string(),
                        aliases: Vec::new(),
                        context_window: None,
                        generation_preset: None,
                        default_effort: None,
                        capabilities: ModelCapabilitiesConfig::default(),
                        listed: Default::default(),
                        checked: Default::default(),
                        missing_from_listing: false,
                        offered: true,
                        from_listing: false,
                        served_api: None,
                    },
                )])),
                ..Default::default()
            }),
            ..Default::default()
        };

        let resolved = resolve(merge_partial(base, overlay));
        assert_eq!(resolved.models.default, "smart");
        assert_eq!(resolved.default_model_id(), "gpt-4.1-mini");
        assert_eq!(resolved.models.entries["smart"].provider_id, "openai");
    }

    #[test]
    fn resolve_partial_section_fills_gaps_from_defaults() {
        // Only port is set; host should come from defaults
        let partial = PartialConfig {
            server: Some(PartialServerConfig {
                host: None,
                port: Some(9000),
                access: None,
            }),
            ..Default::default()
        };
        let resolved = resolve(partial);
        // host absent in partial → default host
        assert_eq!(resolved.server.host, ServerConfig::default().host);
        // port from partial
        assert_eq!(resolved.server.port, 9000);
    }

    // --- context tests ---

    fn partial(toml: &str) -> PartialConfig {
        toml::from_str(toml).expect("test config parses")
    }

    #[test]
    fn context_overlay_wins_over_base() {
        let base = partial("[context]\nassembly = \"base-assembly\"\n");
        let overlay = partial("[context]\nassembly = \"overlay-assembly\"\n");
        let resolved = resolve(merge_partial(base, overlay));
        assert_eq!(resolved.runtime.context.assembly, "overlay-assembly");
    }

    #[test]
    fn context_fields_are_independent() {
        // base sets assembly, overlay only sets timeout — both should survive
        let base = partial("[context]\nassembly = \"base-assembly\"\n");
        let overlay = partial("[context]\ntimeout = 30\n");
        let resolved = resolve(merge_partial(base.clone(), overlay));
        assert_eq!(resolved.runtime.context.assembly, "base-assembly");
        assert_eq!(resolved.runtime.context.timeout, 30);
        let resolved = resolve(merge_partial(base, PartialConfig::default()));
        assert_eq!(resolved.runtime.context.assembly, "base-assembly");
    }

    #[test]
    fn resolve_context_uses_partial_values() {
        let resolved = resolve(partial(
            "[context]\nassembly = \"custom\"\nalternatives = [\"alternate\"]\ntimeout = 15\nbudget = 8192\n",
        ));
        assert_eq!(resolved.runtime.context.assembly, "custom");
        assert_eq!(resolved.runtime.context.alternatives, vec!["alternate"]);
        assert_eq!(resolved.runtime.context.timeout, 15);
        assert_eq!(resolved.runtime.context.budget, Some(8192));
    }

    #[test]
    fn resolve_context_uses_defaults_when_absent() {
        let resolved = resolve(PartialConfig::default());
        let default = crate::model::ContextConfig::default();
        assert_eq!(resolved.runtime.context.assembly, default.assembly);
        assert_eq!(resolved.runtime.context.timeout, default.timeout);
        assert_eq!(resolved.runtime.context.budget, default.budget);
    }

    #[test]
    fn a_cleared_context_budget_masks_the_parent_budget() {
        let base = partial("[context]\nbudget = 8192\n");
        let mut overlay = PartialConfig::default();
        overlay.runtime.context = Some(
            swage_protocol::client::runtime_settings::PartialContextConfig {
                budget: Some(None),
                ..Default::default()
            },
        );
        let resolved = resolve(merge_partial(base, overlay));
        assert_eq!(resolved.runtime.context.budget, None);
    }

    #[test]
    fn a_topic_s_compaction_threshold_overrides_the_global_one() {
        use swage_protocol::client::settings::CompactionThresholdConfig;
        let global: PartialConfig =
            toml::from_str("[context]\ncompaction_threshold = { tokens = 50000 }\n")
                .expect("global config parses");
        let topic: PartialConfig =
            toml::from_str("[context]\ncompaction_threshold = { messages = 6 }\n")
                .expect("topic config parses");
        let resolved = resolve(merge_partial(global.clone(), topic));
        assert_eq!(
            resolved.runtime.context.compaction_threshold,
            Some(CompactionThresholdConfig::Messages(6))
        );
        let resolved = resolve(merge_partial(global, PartialConfig::default()));
        assert_eq!(
            resolved.runtime.context.compaction_threshold,
            Some(CompactionThresholdConfig::Tokens(50000))
        );
    }

    // --- [tools] permission cascade tests ---

    fn partial_with_tool_deny(deny: Vec<&str>) -> PartialConfig {
        partial(&format!("[tools]\ndeny = {deny:?}\n"))
    }

    fn partial_with_tool_allow(allow: Vec<&str>) -> PartialConfig {
        partial(&format!("[tools]\nallow = {allow:?}\n"))
    }

    #[test]
    fn tool_permission_default_resolves_to_allow_all() {
        let resolved = resolve(PartialConfig::default());
        assert_eq!(
            resolved.runtime.tools.permissions.allow,
            vec!["*".to_string()]
        );
        assert!(resolved.runtime.tools.permissions.deny.is_empty());
        assert!(
            resolved
                .runtime
                .tools
                .permissions
                .bundles
                .contains_key("browsing")
        );
        assert!(
            resolved
                .runtime
                .tools
                .permissions
                .bundles
                .contains_key("browser_actions")
        );
    }

    #[test]
    fn tool_permission_agent_allow_overrides_global_deny() {
        // Global denies "shell", agent allows "read_file" — agent's allow replaces.
        let global = partial_with_tool_deny(vec!["shell"]);
        let agent = partial_with_tool_allow(vec!["read_file"]);

        let merged = merge_chain(vec![global, agent]);
        let resolved = resolve(merged);

        assert_eq!(
            resolved.runtime.tools.permissions.allow,
            vec!["read_file".to_string()]
        );
        // Deny from global survives because agent didn't specify deny.
        assert_eq!(
            resolved.runtime.tools.permissions.deny,
            vec!["shell".to_string()]
        );
    }

    #[test]
    fn tool_permission_overlay_deny_replaces_base_deny() {
        let global = partial_with_tool_deny(vec!["shell", "file_write"]);
        let agent = partial_with_tool_deny(vec!["web_search"]);

        let merged = merge_chain(vec![global, agent]);
        let resolved = resolve(merged);

        // Agent's deny completely replaces global's deny.
        assert_eq!(
            resolved.runtime.tools.permissions.deny,
            vec!["web_search".to_string()]
        );
    }

    #[test]
    fn tool_permission_bundles_merge_map_style() {
        let global =
            partial("[tools.bundles]\nread_only = [\"file_read\"]\nwrite = [\"file_write\"]\n");
        // Override the "read_only" bundle, leave "write" from global.
        let agent = partial("[tools.bundles]\nread_only = [\"file_read\", \"web_search\"]\n");

        let merged = merge_chain(vec![global, agent]);
        let resolved = resolve(merged);

        // "read_only" overridden by agent.
        assert_eq!(
            resolved.runtime.tools.permissions.bundles["read_only"],
            vec!["file_read".to_string(), "web_search".to_string()],
        );
        // "write" survives from global.
        assert_eq!(
            resolved.runtime.tools.permissions.bundles["write"],
            vec!["file_write".to_string()],
        );
    }

    #[test]
    fn tool_config_scalar_fields_merge_overlay_wins() {
        let global = partial("[tools]\nshell_timeout_secs = 60\nmax_output_bytes = 200000\n");
        let agent = partial("[tools]\nshell_timeout_secs = 120\n");

        let merged = merge_chain(vec![global, agent]);
        let resolved = resolve(merged);

        assert_eq!(
            resolved.runtime.tools.shell_timeout_secs, 120,
            "agent overrides global"
        );
        assert_eq!(
            resolved.runtime.tools.max_output_bytes, 200_000,
            "global survives when agent absent"
        );
    }

    #[test]
    fn tool_tables_overlay_field_by_field() {
        let global = partial(
            "[tools.python_execute]\nenabled = false\ntimeout_secs = 45\n\
             [tools.browser]\npage_idle_secs = 10\n",
        );
        let topic = partial("[tools.python_execute]\ntimeout_secs = 90\n");
        let resolved = resolve(merge_chain(vec![global, topic]));
        let tools = &resolved.runtime.tools;
        assert!(
            !tools.python_execute.enabled,
            "the global table's field survives"
        );
        assert_eq!(tools.python_execute.timeout_secs, 90);
        assert_eq!(tools.browser.page_idle_secs, 10);
        assert_eq!(tools.browser.process_idle_secs, 600);
    }

    #[test]
    fn tool_config_absent_resolves_to_defaults() {
        let resolved = resolve(PartialConfig::default());
        assert_eq!(resolved.runtime.tools.shell_timeout_secs, 300);
        assert_eq!(resolved.runtime.tools.max_output_bytes, 100_000);
        assert_eq!(resolved.runtime.tools.search, None);
    }

    // --- PartialOutputConfig / cascade merge tests ---

    #[test]
    fn output_config_absent_resolves_to_defaults() {
        // Empty partial → defaults: schema=None, max_retries=3.
        let resolved = resolve(PartialConfig::default());
        assert!(resolved.output.schema.is_none());
        assert_eq!(resolved.output.max_retries, 3);
    }

    #[test]
    fn output_config_overlay_max_retries_overrides_base() {
        let global = PartialConfig {
            output: Some(PartialOutputConfig {
                schema: None,
                max_retries: Some(5),
            }),
            ..Default::default()
        };
        let agent = PartialConfig {
            output: Some(PartialOutputConfig {
                schema: None,
                max_retries: Some(1),
            }),
            ..Default::default()
        };

        let merged = merge_chain(vec![global, agent]);
        let resolved = resolve(merged);
        // The behaviour under test: the agent level wins.
        assert_eq!(resolved.output.max_retries, 1);
    }

    #[test]
    fn output_config_absent_schema_resolves_to_none() {
        let global = PartialConfig {
            output: Some(PartialOutputConfig {
                schema: None,
                max_retries: Some(2),
            }),
            ..Default::default()
        };
        let resolved = resolve(merge_chain(vec![global]));
        assert!(resolved.output.schema.is_none());
        assert_eq!(resolved.output.max_retries, 2);
    }

    #[test]
    fn output_config_explicit_none_clears_inherited_schema() {
        let global = PartialConfig {
            output: Some(PartialOutputConfig {
                schema: Some(Some(serde_json::json!({"type": "object"}))),
                max_retries: Some(5),
            }),
            ..Default::default()
        };
        let agent = PartialConfig {
            output: Some(PartialOutputConfig {
                schema: Some(None),
                max_retries: None,
            }),
            ..Default::default()
        };

        let resolved = resolve(merge_chain(vec![global, agent]));
        assert!(
            resolved.output.schema.is_none(),
            "explicit None should clear an inherited output schema"
        );
        assert_eq!(
            resolved.output.max_retries, 5,
            "clearing schema should not clear unrelated output fields"
        );
    }

    #[test]
    fn output_config_three_level_chain_agent_schema_wins() {
        let global = PartialConfig {
            output: Some(PartialOutputConfig {
                schema: Some(Some(serde_json::json!({"type": "string"}))),
                max_retries: Some(5),
            }),
            ..Default::default()
        };
        let topic = PartialConfig {
            output: Some(PartialOutputConfig {
                schema: None,
                max_retries: Some(2),
            }),
            ..Default::default()
        };
        let agent = PartialConfig {
            output: Some(PartialOutputConfig {
                schema: Some(Some(serde_json::json!({"type": "object"}))),
                max_retries: Some(1),
            }),
            ..Default::default()
        };

        let resolved = resolve(merge_chain(vec![global, topic, agent]));
        // Agent's values win at every level.
        assert_eq!(
            resolved.output.schema,
            Some(serde_json::json!({"type": "object"}))
        );
        assert_eq!(resolved.output.max_retries, 1);
    }

    // -----------------------------------------------------------------------
    // HITL config merge tests
    // -----------------------------------------------------------------------

    #[test]
    fn hitl_overlay_timeout_wins_over_base() {
        let base = partial("[hitl]\ntimeout = 60\ntimeout_policy = \"interrupt\"\n");
        let overlay = partial("[hitl]\ntimeout = 120\n");
        let hitl = resolve(merge_partial(base, overlay)).runtime.hitl;
        assert_eq!(hitl.timeout, Some(120), "overlay timeout should win");
        assert_eq!(
            hitl.timeout_policy,
            ApprovalTimeoutPolicy::Interrupt,
            "base policy should survive"
        );
    }

    #[test]
    fn hitl_three_level_chain() {
        let global = partial("[hitl]\ntimeout = 300\ntimeout_policy = \"reject\"\n");
        let topic = partial("[hitl]\ntimeout = 600\n");
        let agent = partial("[hitl]\ntimeout_policy = \"interrupt\"\n");
        let resolved = resolve(merge_chain(vec![global, topic, agent]));
        assert_eq!(
            resolved.runtime.hitl.timeout,
            Some(600),
            "topic timeout wins over global"
        );
        assert_eq!(
            resolved.runtime.hitl.timeout_policy,
            ApprovalTimeoutPolicy::Interrupt,
            "agent policy wins"
        );
    }

    #[test]
    fn a_layer_changing_a_kinds_policy_keeps_its_inherited_timer() {
        let install: PartialConfig =
            toml::from_str("[hitl.location]\ntimeout = 60\ntimeout_policy = \"reject\"\n").unwrap();
        let topic: PartialConfig =
            toml::from_str("[hitl.location]\ntimeout_policy = \"interrupt\"\n").unwrap();
        let resolved = resolve(merge_partial(install, topic));
        assert_eq!(
            crate::QuestionTimers::timer_for(&resolved.runtime.hitl, QuestionKind::Location),
            Some(QuestionTimer {
                after: std::time::Duration::from_secs(60),
                policy: ApprovalTimeoutPolicy::Interrupt,
            })
        );
    }

    #[test]
    fn hitl_resolve_defaults_when_absent() {
        let resolved = resolve(PartialConfig::default());
        assert_eq!(
            resolved.runtime.hitl.timeout, None,
            "a question has no timer by default"
        );
        assert_eq!(
            resolved.runtime.hitl.timeout_policy,
            ApprovalTimeoutPolicy::Reject,
            "default policy is Reject"
        );
    }

    #[test]
    fn require_approval_overlay_replaces_base() {
        let base = partial("[tools]\nrequire_approval = [\"write_file\"]\n");
        let overlay =
            partial("[tools]\nrequire_approval = [\"shell_exec\", \"execute_command\"]\n");
        let merged = merge_partial(base, overlay);
        let ra = merged
            .runtime
            .tools
            .unwrap()
            .permissions
            .require_approval
            .unwrap();
        // Overlay replaces base entirely — only overlay entries present.
        assert_eq!(ra.len(), 2);
        assert_eq!(ra[0].tool_name(), "shell_exec");
        assert_eq!(ra[1].tool_name(), "execute_command");
    }

    #[test]
    fn require_approval_base_survives_when_overlay_absent() {
        let base = partial("[tools]\nrequire_approval = [\"write_file\"]\n");
        // Overlay has tools section but no require_approval field.
        let overlay = partial("[tools]\nshell_timeout_secs = 60\n");
        let merged = merge_partial(base, overlay);
        let tools = merged.runtime.tools.unwrap();
        assert_eq!(tools.shell_timeout_secs, Some(60), "overlay scalar wins");
        let ra = tools.permissions.require_approval.unwrap();
        assert_eq!(
            ra[0].tool_name(),
            "write_file",
            "base require_approval survives"
        );
    }

    #[test]
    fn context_transfer_per_target_inherits_resolved_defaults() {
        // Top-level sets mode=Summary with a budget; the per-target entry only
        // overrides allowed_fields. The target's policy takes Summary mode
        // and the budget from the top level.
        let resolved = resolve(partial(
            "[communication.context_transfer]\nmode = \"summary\"\nsummary_budget = 1024\n\
             [communication.context_transfer.targets.agent-b]\nallowed_fields = [\"system\"]\n",
        ));
        let ct = &resolved.runtime.communication.context_transfer;
        assert_eq!(ct.mode, crate::model::ContextTransferMode::Summary);
        assert_eq!(ct.summary_budget, Some(1024));
        let (mode, fields, budget) = ct.policy_for("agent-b");
        assert_eq!(*mode, crate::model::ContextTransferMode::Summary);
        assert_eq!(fields, &[ContextTransferField::System]);
        assert_eq!(budget, Some(1024));
    }

    #[test]
    fn require_approval_resolved_from_partial() {
        let partial = partial("[tools]\nrequire_approval = [\"shell_exec\"]\n");
        let resolved = resolve(partial);
        assert_eq!(resolved.runtime.tools.permissions.require_approval.len(), 1);
        assert_eq!(
            resolved.runtime.tools.permissions.require_approval[0].tool_name(),
            "shell_exec"
        );
    }

    // --- ResolvedConfig → PartialConfig round-trip ---

    #[test]
    fn resolved_to_partial_round_trip_preserves_fields() {
        let mut original = ResolvedConfig::default();
        original.server.port = 8080;
        original.set_default_model_id("test-model".to_string());
        original.runtime.tools.shell_timeout_secs = 120;

        let partial = PartialConfig::from(original.clone());
        let restored = resolve(partial);

        assert_eq!(restored.server.port, 8080);
        assert_eq!(restored.default_model_id(), "test-model");
        assert_eq!(restored.runtime.tools.shell_timeout_secs, 120);
    }

    #[test]
    fn voice_model_routes_default_unset_and_overlay_per_field() {
        let unset = resolve(PartialConfig::default()).runtime.voice;
        assert_eq!(unset.transcription_model, None);
        assert_eq!(unset.speech_model, None);

        let base = toml::from_str(
            "[voice]\ntranscription_model = \"whisper-1\"\nspeech_model = \"tts-1\"",
        )
        .unwrap();
        let overlay = toml::from_str("[voice]\nspeech_model = \"gpt-4o-mini-tts\"").unwrap();
        let resolved = resolve(merge_partial(base, overlay));
        assert_eq!(
            resolved.runtime.voice.transcription_model.as_deref(),
            Some("whisper-1")
        );
        assert_eq!(
            resolved.runtime.voice.speech_model.as_deref(),
            Some("gpt-4o-mini-tts")
        );
        let restored = resolve(PartialConfig::from(resolved.clone()));
        assert_eq!(restored.runtime.voice, resolved.runtime.voice);
    }

    #[test]
    fn delegation_depth_cascades_through_partial_config() {
        assert_eq!(
            serde_json::to_value(resolve(PartialConfig::default()).runtime.sessions).unwrap()["max_delegation_depth"],
            4,
            "the runtime cascade supplies the declared depth default"
        );
        let base: PartialConfig = toml::from_str("[sessions]\nmax_delegation_depth = 2\n").unwrap();
        let overlay: PartialConfig =
            toml::from_str("[sessions]\nmax_delegation_depth = 6\n").unwrap();
        let resolved = resolve(merge_partial(base, overlay));
        assert_eq!(
            serde_json::to_value(&resolved.runtime.sessions).unwrap()["max_delegation_depth"],
            6,
            "the child layer controls delegation depth"
        );
        let reloaded = resolve(PartialConfig::from(resolved.clone()));
        assert_eq!(
            serde_json::to_value(&reloaded.runtime.sessions).unwrap()["max_delegation_depth"],
            6
        );
        assert_eq!(
            serde_json::to_value(resolve(PartialConfig::default()).runtime.sessions).unwrap()["max_delegation_depth"],
            4
        );
    }

    #[test]
    fn sessions_archive_delay_defaults_and_overlays() {
        assert_eq!(
            resolve(PartialConfig::default())
                .runtime
                .sessions
                .archive_after_days,
            7
        );

        let base = toml::from_str("[sessions]\narchive_after_days = 30").unwrap();
        let overlay = toml::from_str("[sessions]\narchive_after_days = 3").unwrap();
        let resolved = resolve(merge_partial(base, overlay));
        assert_eq!(resolved.runtime.sessions.archive_after_days, 3);
    }

    #[test]
    fn a_declared_section_defaults_overlays_and_round_trips() {
        assert_eq!(
            resolve(PartialConfig::default())
                .runtime
                .memory
                .curator_idle_minutes,
            10
        );

        let base = toml::from_str("[memory]\ncurator_idle_minutes = 30").unwrap();
        let overlay = toml::from_str("[memory]\ncurator_idle_minutes = 5").unwrap();
        let resolved = resolve(merge_partial(base, overlay));
        assert_eq!(resolved.runtime.memory.curator_idle_minutes, 5);

        // Resolved → partial → resolved keeps the declared section whole.
        let again = resolve(PartialConfig::from(resolved.clone()));
        assert_eq!(again.runtime.memory, resolved.runtime.memory);
        assert_eq!(again.runtime, resolved.runtime);
    }

    #[test]
    fn resolved_to_partial_then_overlay_merge() {
        let mut base = ResolvedConfig::default();
        base.server.port = 9000;
        base.set_default_model_id("base-model".to_string());

        let base_partial = PartialConfig::from(base);
        let overlay = PartialConfig {
            models: Some(PartialModelCatalogConfig {
                default_model_id: Some("overlay-model".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };

        let merged = merge_partial(base_partial, overlay);
        let resolved = resolve(merged);

        assert_eq!(resolved.server.port, 9000, "base port should survive");
        assert_eq!(
            resolved.default_model_id(),
            "overlay-model",
            "overlay should win"
        );
    }

    #[test]
    fn scheduling_retention_fields_merge_overlay_wins() {
        let global = PartialConfig {
            scheduling: Some(PartialSchedulingConfig {
                run_history_max_age_days: Some(30),
                run_history_max_per_schedule: Some(250),
            }),
            ..Default::default()
        };
        let agent = PartialConfig {
            scheduling: Some(PartialSchedulingConfig {
                run_history_max_age_days: None,
                run_history_max_per_schedule: Some(50),
            }),
            ..Default::default()
        };

        let resolved = resolve(merge_chain(vec![global, agent]));

        assert_eq!(resolved.scheduling.run_history_max_age_days, 30);
        assert_eq!(resolved.scheduling.run_history_max_per_schedule, 50);
    }

    #[test]
    fn special_map_merges_preserve_base_keys_and_replace_collisions() {
        let mut base_providers = HashMap::new();
        base_providers.insert("base".to_string(), ProviderEndpointConfig::default());
        base_providers.insert(
            "shared".to_string(),
            ProviderEndpointConfig {
                base_url: Some("https://base.invalid".to_string()),
                ..Default::default()
            },
        );
        let mut overlay_providers = HashMap::new();
        overlay_providers.insert("overlay".to_string(), ProviderEndpointConfig::default());
        overlay_providers.insert(
            "shared".to_string(),
            ProviderEndpointConfig {
                base_url: Some("https://overlay.invalid".to_string()),
                ..Default::default()
            },
        );
        let mut base_presets = HashMap::new();
        base_presets.insert(
            "base".to_string(),
            GenerationPresetConfig {
                max_tokens: Some(100),
                temperature: None,
                stop_sequences: vec![],
                metadata: None,
            },
        );
        base_presets.insert(
            "shared".to_string(),
            GenerationPresetConfig {
                max_tokens: Some(300),
                temperature: None,
                stop_sequences: vec![],
                metadata: None,
            },
        );
        let mut overlay_presets = HashMap::new();
        overlay_presets.insert(
            "overlay".to_string(),
            GenerationPresetConfig {
                max_tokens: Some(200),
                temperature: None,
                stop_sequences: vec![],
                metadata: None,
            },
        );
        overlay_presets.insert(
            "shared".to_string(),
            GenerationPresetConfig {
                max_tokens: Some(400),
                temperature: None,
                stop_sequences: vec![],
                metadata: None,
            },
        );

        let merged = merge_partial(
            PartialConfig {
                providers: Some(PartialProviderCatalogConfig {
                    entries: Some(base_providers),
                    ..Default::default()
                }),
                runtime: partial(
                    "[pricing.models.base]\ninput_price_per_mtok = 1\noutput_price_per_mtok = 2\n\
                     [pricing.models.shared]\ninput_price_per_mtok = 5\noutput_price_per_mtok = 6\n",
                )
                .runtime,
                generation: Some(PartialGenerationConfig {
                    presets: Some(base_presets),
                }),
                ..Default::default()
            },
            PartialConfig {
                providers: Some(PartialProviderCatalogConfig {
                    entries: Some(overlay_providers),
                    ..Default::default()
                }),
                runtime: partial(
                    "[pricing.models.overlay]\ninput_price_per_mtok = 3\noutput_price_per_mtok = 4\n\
                     [pricing.models.shared]\ninput_price_per_mtok = 7\noutput_price_per_mtok = 8\n",
                )
                .runtime,
                generation: Some(PartialGenerationConfig {
                    presets: Some(overlay_presets),
                }),
                ..Default::default()
            },
        );

        let pricing = resolve(merged.clone()).runtime.pricing.models;
        assert_eq!(pricing.len(), 3);
        assert_eq!(pricing["shared"].input_price_per_mtok, 7);
        assert_eq!(pricing["shared"].output_price_per_mtok, 8);
        let providers = merged.providers.unwrap().entries.unwrap();
        assert_eq!(providers.len(), 3);
        assert_eq!(
            providers["shared"].base_url.as_deref(),
            Some("https://overlay.invalid")
        );
        let presets = merged.generation.unwrap().presets.unwrap();
        assert_eq!(presets.len(), 3);
        assert_eq!(presets["shared"].max_tokens, Some(400));
    }

    #[test]
    fn experimentation_location_overlay_merges_fields_without_erasing_base() {
        let merged = merge_partial(
            PartialConfig {
                experimentation: Some(PartialExperimentationConfig {
                    enabled: Some(true),
                    locations: Some(HashMap::from([(
                        "compaction".to_string(),
                        PartialExperimentLocationConfig {
                            enabled: Some(false),
                            forced_variant: Some(Some("base".to_string())),
                        },
                    )])),
                }),
                ..Default::default()
            },
            PartialConfig {
                experimentation: Some(PartialExperimentationConfig {
                    enabled: None,
                    locations: Some(HashMap::from([(
                        "compaction".to_string(),
                        PartialExperimentLocationConfig {
                            enabled: Some(true),
                            forced_variant: None,
                        },
                    )])),
                }),
                ..Default::default()
            },
        );

        let experimentation = merged.experimentation.unwrap();
        let location = &experimentation.locations.unwrap()["compaction"];
        assert_eq!(experimentation.enabled, Some(true));
        assert_eq!(location.enabled, Some(true));
        assert_eq!(location.forced_variant, Some(Some("base".to_string())));
    }

    #[test]
    fn double_option_fields_can_explicitly_clear_inherited_values() {
        let merged = merge_partial(
            PartialConfig {
                channels: Some(PartialChannelsConfig {
                    telegram: Some(PartialTelegramChannelConfig {
                        bot_token_secret_ref: Some(Some("secret-ref".to_string())),
                        bot_token_env: Some(Some("TOKEN".to_string())),
                        ..Default::default()
                    }),
                }),
                ..Default::default()
            },
            PartialConfig {
                channels: Some(PartialChannelsConfig {
                    telegram: Some(PartialTelegramChannelConfig {
                        bot_token_secret_ref: Some(None),
                        bot_token_env: Some(None),
                        ..Default::default()
                    }),
                }),
                ..Default::default()
            },
        );

        let telegram = merged.channels.unwrap().telegram.unwrap();
        assert_eq!(telegram.bot_token_secret_ref, Some(None));
        assert_eq!(telegram.bot_token_env, Some(None));
    }
    #[test]
    fn image_scheme_settings_default_replace_and_round_trip() {
        assert_eq!(
            resolve(PartialConfig::default())
                .runtime
                .attachments
                .accepted_schemes,
            ["https", "data"]
        );
        let base: PartialConfig =
            toml::from_str("[attachments]\naccepted_schemes = ['https', 'data']").unwrap();
        let overlay: PartialConfig =
            toml::from_str("[attachments]\naccepted_schemes = ['http']").unwrap();
        let resolved = resolve(merge_partial(base, overlay));
        assert_eq!(resolved.runtime.attachments.accepted_schemes, ["http"]);
        let encoded = toml::to_string(&PartialConfig::from(resolved.clone())).unwrap();
        let again = resolve(toml::from_str(&encoded).unwrap());
        assert_eq!(again.runtime.attachments, resolved.runtime.attachments);
    }

    #[test]
    fn an_inner_layer_light_work_model_overrides_the_installations_and_survives_resolution() {
        let base = PartialConfig {
            models: Some(PartialModelCatalogConfig {
                light: Some("install-small".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let topic = PartialConfig {
            models: Some(PartialModelCatalogConfig {
                light: Some("topic-small".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let silent = PartialConfig::default();
        let merged = merge_partial(merge_partial(base, topic), silent);
        let resolved = resolve(merged);
        assert_eq!(resolved.models.light, "topic-small");
        let round_trip = PartialConfig::from(resolved);
        assert_eq!(
            round_trip.models.and_then(|models| models.light).as_deref(),
            Some("topic-small")
        );
    }
}
