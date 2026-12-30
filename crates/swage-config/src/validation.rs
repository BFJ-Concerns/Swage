use crate::error::{ConfigProblem, ConfigProblemKind};
use crate::merge::PartialConfig;
use crate::model::{HierarchyLevel, ResolvedConfig};
use std::path::Path;
use swage_protocol::client::runtime_settings::BusySend;
use swage_protocol::client::settings_section::{
    SettingsProblem, SettingsSection, SettingsSectionSchema,
};
use toml::{Table, Value};

pub use swage_protocol::client::settings::MAX_ARCHIVE_AFTER_DAYS;

// ---------------------------------------------------------------------------
// Declared sections
// ---------------------------------------------------------------------------

/// A section declared once with `settings_section!`: the walker reads its
/// schema for unknown fields and wrong types, then runs the declaration's own
/// semantic check over the typed value, so nothing about the section is
/// restated here.
trait DeclaredSection: Sync {
    fn schema(&self) -> &'static SettingsSectionSchema;
    /// The declaration's semantic problems for this table, or the typed
    /// deserialisation's complaint when the table does not fit the partial.
    fn problems(&self, table: &Table) -> Result<Vec<SettingsProblem>, String>;
}

struct Declared<S>(std::marker::PhantomData<fn() -> S>);

impl<S> DeclaredSection for Declared<S>
where
    S: SettingsSection + Sync,
    S::Partial: serde::de::DeserializeOwned,
{
    fn schema(&self) -> &'static SettingsSectionSchema {
        &S::SCHEMA
    }

    fn problems(&self, table: &Table) -> Result<Vec<SettingsProblem>, String> {
        let partial: S::Partial = table
            .clone()
            .try_into()
            .map_err(|error| error.to_string())?;
        Ok(S::resolve_partial(partial).problems())
    }
}

/// Every section collected in the runtime settings declaration.
macro_rules! declared_sections {
    ($($section:ty),+) => {
        &[$(&Declared::<$section>(std::marker::PhantomData),)+]
    };
}
const DECLARED_SECTIONS: &[&dyn DeclaredSection] =
    swage_protocol::with_runtime_settings_sections!(declared_sections);

fn declared_section(name: &str) -> Option<&'static dyn DeclaredSection> {
    DECLARED_SECTIONS
        .iter()
        .copied()
        .find(|section| section.schema().name == name)
}

/// Walk a declared section's table: unknown fields, kinds, then the
/// declaration's semantics over the typed value at the install level.
fn validate_declared_section(
    section: &dyn DeclaredSection,
    level: &HierarchyLevel,
    table: &Table,
    file_path: &Path,
) -> Vec<ConfigProblem> {
    let schema = section.schema();
    let mut problems = Vec::new();
    let mut shape_ok = true;
    for (field_name, field_value) in table {
        let field_path = format!("{}.{field_name}", schema.name);
        let Some(field) = schema.field(field_name) else {
            shape_ok = false;
            problems.push(make_problem(
                file_path,
                Some(field_path),
                ConfigProblemKind::UnknownField {
                    section: schema.name.to_string(),
                    name: field_name.clone(),
                },
            ));
            continue;
        };
        if !field.levels.contains(level) {
            problems.push(make_problem(
                file_path,
                Some(field_path.clone()),
                ConfigProblemKind::SemanticError {
                    message: format!("{field_path} cannot be set at the {level} level"),
                },
            ));
        }
        let actual = toml_type_name(field_value);
        if actual != field.kind.name() {
            shape_ok = false;
            problems.push(make_problem(
                file_path,
                Some(field_path),
                ConfigProblemKind::TypeError {
                    expected: field.kind.name().to_string(),
                    found: actual.to_string(),
                },
            ));
        }
    }
    if !shape_ok {
        return problems;
    }
    match section.problems(table) {
        // A topic or agent table is sparse: what it leaves out comes from
        // the layers beneath it, so its semantics are checked once merged
        // (`resolve`). The install's table rests on the defaults alone.
        Ok(_) if *level != HierarchyLevel::Global => {}
        Ok(semantic) => problems.extend(semantic.into_iter().map(|problem| {
            make_problem(
                file_path,
                Some(format!("{}.{}", schema.name, problem.field)),
                ConfigProblemKind::SemanticError {
                    message: problem.message,
                },
            )
        })),
        Err(message) => problems.push(make_problem(
            file_path,
            Some(schema.name.to_string()),
            ConfigProblemKind::SemanticError { message },
        )),
    }
    problems
}

/// A listing key that two providers could write requires a row at that
/// exact key. Otherwise a listing can change which model the key resolves
/// to, even when an unrelated model has the same name as an alias.
pub fn ambiguous_listing_name(name: &str, config: &ResolvedConfig) -> Option<String> {
    let exact = config
        .models
        .entries
        .get(name)
        .or_else(|| config.models.withheld.get(name));
    if name.is_empty() || exact.is_some_and(|row| !row.from_listing) {
        return None;
    }
    let readings = crate::model_listing::listing_key_readings(name, &config.providers);
    (readings.len() > 1).then(|| {
        readings
            .iter()
            .map(|(provider_id, model_id)| format!("provider '{provider_id}''s model '{model_id}'"))
            .collect::<Vec<_>>()
            .join(" or ")
    })
}

pub fn model_catalogue_contains(catalogue: &crate::model::ModelCatalogConfig, name: &str) -> bool {
    catalogue
        .entries
        .iter()
        .any(|(id, entry)| id == name || entry.aliases.iter().any(|alias| alias == name))
}

/// An owner can switch off an exact model key or an alias of a model. A
/// listing key the catalogue remembers keeps referring to the listed model
/// when it disappears, even if an unrelated withheld row uses it as an alias.
pub fn diagnosis_model_is_switched_off(config: &ResolvedConfig, name: &str) -> bool {
    if model_catalogue_contains(&config.models, name) {
        return false;
    }
    if config.models.withheld.contains_key(name) {
        return true;
    }
    let listed = crate::model_listing::listing_key_readings(name, &config.providers)
        .into_iter()
        .any(|(id, model)| {
            config
                .models
                .listings
                .for_provider(id, &config.providers.entries[id])
                .is_some_and(|listing| listing.models.contains_key(model))
        });
    !listed
        && config
            .models
            .withheld
            .values()
            .any(|row| row.aliases.iter().any(|alias| alias == name))
}

// ---------------------------------------------------------------------------
// Schema constants
// ---------------------------------------------------------------------------

/// Top-level TOML sections recognised by the config schema.
const KNOWN_SECTIONS: &[&str] = &[
    "server",
    "providers",
    "models",
    "sandbox",
    "logging",
    "generation",
    "experimentation",
    "output",
    "scheduling",
    "channels",
];

/// The preset that refused every change, which releases to 0.3.0 wrote as
/// `permission_preset`. It is read as `workspace` with `ask_before_changes`
/// on, for as long as a release that wrote it is carried, and never written.
pub const RETIRED_READ_ONLY_PRESET: &str = "read_only";

/// Top-level scalar keys (i.e. fields that live above any [section] header).
/// These are recognised alongside `KNOWN_SECTIONS` during validation.
const KNOWN_TOP_LEVEL_SCALARS: &[(&str, &str)] = &[
    ("busy_send", "string"),
    ("dangerously_skip_permissions", "boolean"),
    ("default_agent", "string"),
    ("permission_preset", "string"),
    ("waits_for_yes", "array"),
    ("ask_before_changes", "boolean"),
];

/// Valid field names for each known section.
fn known_fields_for(section: &str) -> &'static [&'static str] {
    match section {
        "server" => &["host", "port", "access"],
        "providers" => &["default", "entries"],
        "models" => &["default", "light", "default_model_id", "entries"],
        "sandbox" => &[
            "enabled",
            "allow_degraded_execution",
            "network",
            "egress_hosts",
            "environment_passthrough",
            "local_sockets",
        ],
        "logging" => &["level"],
        "generation" => &["presets"],
        // `locations` is a dynamic table of location-id → controls; nested
        // fields are validated by `validate_experimentation_locations_table`.
        "experimentation" => &["enabled", "locations"],
        "output" => &["schema", "max_retries"],
        "scheduling" => &["run_history_max_age_days", "run_history_max_per_schedule"],
        // telegram has a fixed nested schema validated by
        // `validate_channels_telegram_table`.
        "channels" => &["telegram"],
        _ => &[],
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Convert a byte offset to a 1-based line number.
fn byte_to_line(content: &str, offset: usize) -> usize {
    content[..offset.min(content.len())]
        .chars()
        .filter(|&c| c == '\n')
        .count()
        + 1
}

fn make_problem(
    file_path: &Path,
    field_path: Option<String>,
    kind: ConfigProblemKind,
) -> ConfigProblem {
    ConfigProblem {
        file_path: file_path.to_path_buf(),
        field_path,
        kind,
    }
}

fn toml_type_name(v: &Value) -> &'static str {
    match v {
        Value::String(_) => "string",
        Value::Integer(_) => "integer",
        Value::Float(_) => "float",
        Value::Boolean(_) => "boolean",
        Value::Datetime(_) => "datetime",
        Value::Array(_) => "array",
        Value::Table(_) => "table",
    }
}

// ---------------------------------------------------------------------------
// Type checking
// ---------------------------------------------------------------------------

/// Check that `value` has the expected primitive type for `section.field`.
/// Returns `Some(problem)` on mismatch, `None` if the type is correct.
fn check_field_type(
    section: &str,
    field: &str,
    value: &Value,
    file_path: &Path,
    field_path: &str,
) -> Option<ConfigProblem> {
    let (expected, is_ok): (&str, bool) = match (section, field) {
        ("server", "host") => ("string", matches!(value, Value::String(_))),
        ("server", "port") => ("integer", matches!(value, Value::Integer(_))),
        ("server", "access") => ("string", matches!(value, Value::String(_))),
        ("providers", "default") => ("string", matches!(value, Value::String(_))),
        ("providers", "entries") => ("table", matches!(value, Value::Table(_))),
        ("models", "default") => ("string", matches!(value, Value::String(_))),
        ("models", "default_model_id") => ("string", matches!(value, Value::String(_))),
        ("models", "entries") => ("table", matches!(value, Value::Table(_))),
        ("sandbox", "enabled" | "allow_degraded_execution") => {
            ("boolean", matches!(value, Value::Boolean(_)))
        }
        ("sandbox", "network") => ("string", matches!(value, Value::String(_))),
        ("sandbox", "egress_hosts" | "environment_passthrough" | "local_sockets") => {
            ("array", matches!(value, Value::Array(_)))
        }
        ("logging", "level") => ("string", matches!(value, Value::String(_))),
        // generation.presets is a dynamic map of preset name → preset config.
        ("generation", "presets") => ("table", matches!(value, Value::Table(_))),
        ("experimentation", "enabled") => ("boolean", matches!(value, Value::Boolean(_))),
        ("experimentation", "locations") => ("table", matches!(value, Value::Table(_))),
        // [output] — schema validation settings
        ("output", "schema") => ("table", matches!(value, Value::Table(_))),
        ("output", "max_retries") => ("integer", matches!(value, Value::Integer(_))),
        ("scheduling", "run_history_max_age_days") => {
            ("integer", matches!(value, Value::Integer(_)))
        }
        ("scheduling", "run_history_max_per_schedule") => {
            ("integer", matches!(value, Value::Integer(_)))
        }
        ("channels", "telegram") => ("table", matches!(value, Value::Table(_))),
        // Unknown field — already caught before this call, so no match needed.
        _ => return None,
    };

    if is_ok {
        None
    } else {
        Some(make_problem(
            file_path,
            Some(field_path.to_string()),
            ConfigProblemKind::TypeError {
                expected: expected.to_string(),
                found: toml_type_name(value).to_string(),
            },
        ))
    }
}

// ---------------------------------------------------------------------------
// Semantic checking
// ---------------------------------------------------------------------------

/// Semantic constraints for a field that has already passed type-checking.
fn check_field_semantics(
    section: &str,
    field: &str,
    value: &Value,
    file_path: &Path,
    field_path: &str,
) -> Vec<ConfigProblem> {
    let mut problems = Vec::new();

    match (section, field) {
        ("server", "access") => {
            if let Value::String(mode) = value
                && !matches!(mode.as_str(), "token" | "warn" | "off")
            {
                problems.push(make_problem(
                    file_path,
                    Some(field_path.to_string()),
                    ConfigProblemKind::SemanticError {
                        message: format!(
                            "server.access must be \"token\", \"warn\" or \"off\", got \"{mode}\""
                        ),
                    },
                ));
            }
        }
        ("server", "port") => {
            if let Value::Integer(port) = value
                && (*port < 1 || *port > 65535)
            {
                problems.push(make_problem(
                    file_path,
                    Some(field_path.to_string()),
                    ConfigProblemKind::SemanticError {
                        message: format!("port must be between 1 and 65535, got {port}"),
                    },
                ));
            }
        }
        ("sandbox", "network") => {
            if let Value::String(network) = value
                && !["open", "none", "proxy"].contains(&network.as_str())
            {
                problems.push(make_problem(
                    file_path,
                    Some(field_path.to_string()),
                    ConfigProblemKind::SemanticError {
                        message: format!(
                            "unknown sandbox network '{network}'; expected one of: open, none, proxy"
                        ),
                    },
                ));
            }
        }
        ("logging", "level") => {
            if let Value::String(level) = value {
                const VALID: &[&str] = &["trace", "debug", "info", "warn", "error"];
                if !VALID.contains(&level.to_lowercase().as_str()) {
                    problems.push(make_problem(
                        file_path,
                        Some(field_path.to_string()),
                        ConfigProblemKind::SemanticError {
                            message: format!(
                                "unknown log level '{level}'; expected one of: trace, debug, info, warn, error"
                            ),
                        },
                    ));
                }
            }
        }
        ("models", "default_model_id") => {
            if let Value::String(model_id) = value
                && model_id.trim().is_empty()
            {
                problems.push(make_problem(
                    file_path,
                    Some(field_path.to_string()),
                    ConfigProblemKind::SemanticError {
                        message: "models.default_model_id must not be empty".to_string(),
                    },
                ));
            }
        }
        ("output", "max_retries") => {
            if let Value::Integer(r) = value
                && *r < 0
            {
                problems.push(make_problem(
                    file_path,
                    Some(field_path.to_string()),
                    ConfigProblemKind::SemanticError {
                        message: format!("output.max_retries must be non-negative, got {r}"),
                    },
                ));
            }
        }
        ("scheduling", "run_history_max_age_days") => {
            if let Value::Integer(t) = value
                && *t < 1
            {
                problems.push(make_problem(
                    file_path,
                    Some(field_path.to_string()),
                    ConfigProblemKind::SemanticError {
                        message: format!(
                            "scheduling.run_history_max_age_days must be a positive integer, got {t}"
                        ),
                    },
                ));
            }
        }
        ("scheduling", "run_history_max_per_schedule") => {
            if let Value::Integer(t) = value
                && *t < 1
            {
                problems.push(make_problem(
                    file_path,
                    Some(field_path.to_string()),
                    ConfigProblemKind::SemanticError {
                        message: format!(
                            "scheduling.run_history_max_per_schedule must be a positive integer, got {t}"
                        ),
                    },
                ));
            }
        }
        ("experimentation", "locations") => {
            if let Value::Table(table) = value {
                problems.extend(validate_experimentation_locations_table(
                    table, file_path, field_path,
                ));
            }
        }
        ("channels", "telegram") => {
            if let Value::Table(table) = value {
                problems.extend(validate_channels_telegram_table(
                    table, file_path, field_path,
                ));
            }
        }
        _ => {}
    }

    problems
}

fn validate_channels_telegram_table(
    table: &toml::map::Map<String, Value>,
    file_path: &Path,
    field_path: &str,
) -> Vec<ConfigProblem> {
    const KNOWN_FIELDS: &[&str] = &[
        "bot_token_secret_ref",
        "bot_token_env",
        "api_base_url",
        "poll_timeout_secs",
    ];

    let mut problems = Vec::new();

    for (name, value) in table {
        let nested_path = format!("{field_path}.{name}");
        if !KNOWN_FIELDS.contains(&name.as_str()) {
            problems.push(make_problem(
                file_path,
                Some(nested_path),
                ConfigProblemKind::UnknownField {
                    section: field_path.to_string(),
                    name: name.clone(),
                },
            ));
            continue;
        }

        let (expected, type_ok) = match name.as_str() {
            "bot_token_secret_ref" | "bot_token_env" | "api_base_url" => {
                ("string", matches!(value, Value::String(_)))
            }
            "poll_timeout_secs" => ("integer", matches!(value, Value::Integer(_))),
            _ => continue,
        };

        if !type_ok {
            problems.push(make_problem(
                file_path,
                Some(nested_path),
                ConfigProblemKind::TypeError {
                    expected: expected.to_string(),
                    found: toml_type_name(value).to_string(),
                },
            ));
            continue;
        }

        if let ("poll_timeout_secs", Value::Integer(timeout)) = (name.as_str(), value)
            && *timeout < 0
        {
            problems.push(make_problem(
                file_path,
                Some(nested_path),
                ConfigProblemKind::SemanticError {
                    message: format!("poll_timeout_secs must be non-negative, got {timeout}"),
                },
            ));
        }
    }

    problems
}

fn validate_experimentation_locations_table(
    table: &toml::map::Map<String, Value>,
    file_path: &Path,
    field_path: &str,
) -> Vec<ConfigProblem> {
    const LOCATION_FIELDS: &[&str] = &["enabled", "forced_variant"];

    let mut problems = Vec::new();

    for (location_id, value) in table {
        let location_path = format!("{field_path}.{location_id}");
        let Value::Table(location_table) = value else {
            problems.push(make_problem(
                file_path,
                Some(location_path),
                ConfigProblemKind::TypeError {
                    expected: "table".to_string(),
                    found: toml_type_name(value).to_string(),
                },
            ));
            continue;
        };

        for (name, value) in location_table {
            let nested_path = format!("{location_path}.{name}");
            if !LOCATION_FIELDS.contains(&name.as_str()) {
                problems.push(make_problem(
                    file_path,
                    Some(nested_path),
                    ConfigProblemKind::UnknownField {
                        section: location_path.clone(),
                        name: name.clone(),
                    },
                ));
                continue;
            }

            match (name.as_str(), value) {
                ("enabled", Value::Boolean(_)) => {}
                ("enabled", other) => problems.push(make_problem(
                    file_path,
                    Some(nested_path),
                    ConfigProblemKind::TypeError {
                        expected: "boolean".to_string(),
                        found: toml_type_name(other).to_string(),
                    },
                )),
                ("forced_variant", Value::String(variant)) if variant.trim().is_empty() => {
                    problems.push(make_problem(
                        file_path,
                        Some(nested_path),
                        ConfigProblemKind::SemanticError {
                            message: "forced_variant must not be empty".to_string(),
                        },
                    ));
                }
                ("forced_variant", Value::String(_)) => {}
                ("forced_variant", other) => problems.push(make_problem(
                    file_path,
                    Some(nested_path),
                    ConfigProblemKind::TypeError {
                        expected: "string".to_string(),
                        found: toml_type_name(other).to_string(),
                    },
                )),
                _ => {}
            }
        }
    }

    problems
}

fn validate_catalog_references(table: &Table, file_path: &Path) -> Vec<ConfigProblem> {
    let mut problems = Vec::new();

    if let Some(providers) = table.get("providers").and_then(Value::as_table)
        && let Some(default_provider) = providers.get("default").and_then(Value::as_str)
        && let Some(provider_entries) = providers.get("entries").and_then(Value::as_table)
        && !default_provider.is_empty()
        && !provider_entries.contains_key(default_provider)
    {
        problems.push(make_problem(
            file_path,
            Some("providers.default".to_string()),
            ConfigProblemKind::SemanticError {
                message: format!(
                    "providers.default references missing provider entry '{default_provider}'"
                ),
            },
        ));
    }

    // The default model is checked once the layers and the saved listings
    // are combined (`validate_resolved_catalog_references`): a listing may
    // supply the row the default names, which this file does not hold.
    problems
}

/// Validate references that can only be known after all config layers merge.
pub fn validate_resolved_catalog_references(
    config: &ResolvedConfig,
    file_path: &Path,
) -> Vec<ConfigProblem> {
    let mut problems = Vec::new();

    if !config.providers.default.is_empty()
        && !config
            .providers
            .entries
            .contains_key(&config.providers.default)
    {
        problems.push(make_problem(
            file_path,
            Some("providers.default".to_string()),
            ConfigProblemKind::SemanticError {
                message: format!(
                    "providers.default references missing provider entry '{}'",
                    config.providers.default
                ),
            },
        ));
    }

    // A plugin provider is an adapter speaking for an endpoint: it needs both.
    let mut plugin_providers = config
        .providers
        .entries
        .iter()
        .filter(|(_, provider)| provider.protocol == crate::Protocol::Plugin)
        .collect::<Vec<_>>();
    plugin_providers.sort_by_key(|(provider_id, _)| *provider_id);
    for (provider_id, provider) in plugin_providers {
        let adapter_named =
            provider
                .adapter
                .as_deref()
                .is_some_and(|adapter| match adapter.split_once('/') {
                    Some((plugin, name)) => {
                        !plugin.is_empty() && !name.is_empty() && !name.contains('/')
                    }
                    None => adapter
                        .strip_prefix("providers.")
                        .is_some_and(|name| !name.is_empty()),
                });
        if !adapter_named {
            problems.push(make_problem(
                file_path,
                Some(format!("providers.entries.{provider_id}.adapter")),
                ConfigProblemKind::SemanticError {
                    message: format!(
                        "provider '{provider_id}' is served by a plugin and names its adapter \
                         as 'providers.<function>' or '<plugin>/<provider>'"
                    ),
                },
            ));
        }
        if provider
            .base_url
            .as_deref()
            .is_none_or(|url| url.trim().is_empty())
        {
            problems.push(make_problem(
                file_path,
                Some(format!("providers.entries.{provider_id}.base_url")),
                ConfigProblemKind::SemanticError {
                    message: format!(
                        "provider '{provider_id}' is served by a plugin and needs the base URL \
                         of the endpoint its adapter speaks for"
                    ),
                },
            ));
        }
    }

    // Only an `openai` provider leaves which API it is spoken to in open.
    let mut api_providers = config
        .providers
        .entries
        .iter()
        .filter(|(_, provider)| {
            provider.api.is_some() && provider.protocol != crate::Protocol::OpenAi
        })
        .collect::<Vec<_>>();
    api_providers.sort_by_key(|(provider_id, _)| *provider_id);
    for (provider_id, _) in api_providers {
        problems.push(make_problem(
            file_path,
            Some(format!("providers.entries.{provider_id}.api")),
            ConfigProblemKind::SemanticError {
                message: format!(
                    "provider '{provider_id}' sets which of OpenAI's APIs to use, which only a \
                     provider with the protocol 'openai' takes; remove the setting"
                ),
            },
        ));
    }

    // The gateway runs one Codex, on one sign-in, for every Codex provider.
    let mut codex_providers = config
        .providers
        .entries
        .iter()
        .filter(|(_, provider)| provider.protocol == crate::Protocol::Codex)
        .collect::<Vec<_>>();
    codex_providers.sort_by_key(|(provider_id, _)| *provider_id);
    if let Some(((first_id, first), others)) = codex_providers.split_first() {
        for (provider_id, provider) in others {
            if (&provider.command, &provider.state_dir) != (&first.command, &first.state_dir) {
                problems.push(make_problem(
                    file_path,
                    Some(format!("providers.entries.{provider_id}")),
                    ConfigProblemKind::SemanticError {
                        message: format!(
                            "provider '{provider_id}' names another Codex program or sign-in \
                             folder than provider '{first_id}'. Swage runs one Codex for them \
                             both, so give them the same `command` and `state_dir`, or remove one"
                        ),
                    },
                ));
            }
        }
    }

    // A model switched off is judged as one offered: switching it back on
    // must not bring in a row the configuration would refuse.
    for (model_id, model) in config.models.every_row() {
        if let Some(effort) = model.capabilities.effort.as_ref()
            && let Err(message) = effort.validate()
        {
            problems.push(make_problem(
                file_path,
                Some(format!("models.entries.{model_id}.capabilities.effort")),
                ConfigProblemKind::SemanticError {
                    message: format!("model '{model_id}' declares an effort capability that cannot be honoured: {message}"),
                },
            ));
        }
        // What asking a model finds changes without the owner, as a listing
        // does, so a row is judged by the API the owner set for its
        // provider, and where that is left to be found, by what either API
        // could carry.
        let provider = config.providers.entries.get(&model.provider_id);
        let protocol = provider.map(crate::ProviderEndpointConfig::protocol_by_hand);
        let protocol = protocol.as_ref();
        if let Some(protocol) = protocol
            && !model.capabilities.instruction_layout.is_auto()
            && !protocol.uses_chat_completions()
        {
            problems.push(make_problem(
                file_path,
                Some(format!("models.entries.{model_id}.capabilities.instruction_layout")),
                ConfigProblemKind::SemanticError {
                    message: format!(
                        "Only Chat Completions supports an instruction layout. Set the layout for '{model_id}' to automatic or remove the setting."
                    ),
                },
            ));
        }
        if let Some(protocol) = protocol
            && model.capabilities.reasoning_replay.is_some()
            && !protocol.supports_reasoning_replay()
        {
            problems.push(make_problem(
                file_path,
                Some(format!("models.entries.{model_id}.capabilities.reasoning_replay")),
                ConfigProblemKind::SemanticError {
                    message: format!(
                        "model '{model_id}' sets how far earlier reasoning is sent back, but its provider cannot send reasoning back; remove the setting"
                    ),
                },
            ));
        }
        if let Some(protocol) = protocol
            && model.capabilities.short_replies == Some(true)
            && !protocol.carries_short_replies()
            && !provider.is_some_and(crate::ProviderEndpointConfig::asks_which_api)
        {
            problems.push(make_problem(
                file_path,
                Some(format!("models.entries.{model_id}.capabilities.short_replies")),
                ConfigProblemKind::SemanticError {
                    message: format!(
                        "model '{model_id}' asks for short replies, but only the OpenAI Responses API carries a reply-length preference; remove the setting"
                    ),
                },
            ));
        }
        if let Some(protocol) = protocol
            && model.capabilities.reads_images == Some(true)
            && !protocol.carries_images()
        {
            problems.push(make_problem(
                file_path,
                Some(format!("models.entries.{model_id}.capabilities.reads_images")),
                ConfigProblemKind::SemanticError {
                    message: format!(
                        "model '{model_id}' is set to read images, but its provider cannot carry images; remove the setting"
                    ),
                },
            ));
        }
        if let Some(parameters) = model.capabilities.effort_parameters.as_ref() {
            let refusal = match (protocol, parameters.validate()) {
                (_, Err(message)) => Some(format!(
                    "model '{model_id}' names effort request fields that cannot be honoured: {message}"
                )),
                (Some(protocol), Ok(())) if !protocol.carries_effort_parameters() => Some(format!(
                    "model '{model_id}' names the request fields its effort goes in, but only Chat Completions (an openai or openrouter provider) puts effort in fields a model names; remove the setting"
                )),
                _ => None,
            };
            if let Some(message) = refusal {
                problems.push(make_problem(
                    file_path,
                    Some(format!(
                        "models.entries.{model_id}.capabilities.effort_parameters"
                    )),
                    ConfigProblemKind::SemanticError { message },
                ));
            }
        }
        // What the owner wrote is judged on its own: a listing changes
        // without the owner, and a listing that stops naming what the row
        // rested on must not refuse its own refresh, a provider's save or
        // the gateway's start. A switch whose field the row leaves to the
        // listing is served no control until a listing names the field.
        if let (Some(protocol), Some(effort)) = (protocol, model.capabilities.effort.as_ref())
            && !model.leaves_switch_field_to_listing(protocol)
            && !protocol.carries_effort(effort, model.capabilities.effort_parameters.as_ref())
        {
            problems.push(make_problem(
                file_path,
                Some(format!("models.entries.{model_id}.capabilities.effort")),
                ConfigProblemKind::SemanticError {
                    message: format!(
                        "model '{model_id}' declares an effort control its provider's requests cannot carry; declare named levels for an Anthropic or OpenAI provider, a thinking budget for a Google one, a switch only with the request field that switches it, or leave it unset"
                    ),
                },
            ));
        }
        // Only the row's own effort setting can refuse a default effort.
        // Where the row declares no control, the model's control is what
        // its listing declares or its protocol documents, both of which
        // change without the owner; a default effort over no control is
        // then sent as none, as the turn's record says, and Settings shows
        // it unavailable.
        if let (Some(protocol), Some(level)) = (protocol, model.default_effort)
            && let Some(control) = model.owner_effort(protocol)
            && control.validate().is_ok()
            && swage_core::served_effort_level(level, &control).is_none()
        {
            problems.push(make_problem(
                file_path,
                Some(format!("models.entries.{model_id}.default_effort")),
                ConfigProblemKind::SemanticError {
                    message: format!(
                        "model '{model_id}' sets a default effort of {level}, but its own effort setting means no request would carry that default; remove the default effort or change the effort setting"
                    ),
                },
            ));
        }
        if let Some(preset) = model.generation_preset.as_deref()
            && !config.generation.presets.contains_key(preset)
        {
            problems.push(make_problem(
                file_path,
                Some(format!("models.entries.{model_id}.generation_preset")),
                ConfigProblemKind::SemanticError {
                    message: format!(
                        "model '{model_id}' names generation preset '{preset}', which does not exist; define it under [generation.presets] or leave the model unbound"
                    ),
                },
            ));
        }
        if model.capabilities.output_limit == Some(0) {
            problems.push(make_problem(
                file_path,
                Some(format!("models.entries.{model_id}.capabilities.output_limit")),
                ConfigProblemKind::SemanticError {
                    message: format!(
                        "model '{model_id}' declares an output limit of zero tokens; declare the most output tokens one response may carry, or leave it unset"
                    ),
                },
            ));
        }
    }

    for (field, model) in [
        (
            "diagnosis_reader_model",
            &config.runtime.context.diagnosis_reader_model,
        ),
        (
            "diagnosis_synthesis_model",
            &config.runtime.context.diagnosis_synthesis_model,
        ),
    ] {
        // A model a listing no longer offers is left to the setting's own
        // reader: a listing changes with nobody acting, and the
        // configuration must still load and follow it. A model the owner
        // switched off is refused, as the default's is.
        let switched_off = model
            .as_ref()
            .filter(|model| diagnosis_model_is_switched_off(config, model));
        if let Some(name) = model
            && let Some(readings) = ambiguous_listing_name(name, config)
        {
            problems.push(make_problem(
                file_path,
                Some(format!("context.{field}")),
                ConfigProblemKind::SemanticError {
                    message: format!(
                        "context.{field} '{name}' could name {readings}; add a \
                         [models.entries.\"{name}\"] row naming its provider_id and model_id, \
                         or name the model by its row's key or alias"
                    ),
                },
            ));
        }
        if let Some(model) = switched_off {
            problems.push(make_problem(
                file_path,
                Some(format!("context.{field}")),
                ConfigProblemKind::SemanticError {
                    message: format!(
                        "context.{field} names model '{model}', which is switched off; choose \
                         another model for context.{field}, or clear it, before switching this one off"
                    ),
                },
            ));
        }
    }

    // The Light work model is the owner's choice as the default is: one
    // the catalogue does not offer is refused where it is named, never
    // silently replaced by whatever unmarked work runs on.
    let light = &config.models.light;
    if !light.is_empty() && !config.models.entries.contains_key(light) {
        let message = if config.models.withheld.contains_key(light) {
            format!(
                "models.light names model '{light}', which is switched off; choose another \
                 Light work model, or clear it, before switching this one off"
            )
        } else {
            format!("models.light references missing model entry '{light}'")
        };
        problems.push(make_problem(
            file_path,
            Some("models.light".to_string()),
            ConfigProblemKind::SemanticError { message },
        ));
    }

    // As for the default below: a listing key two providers could have
    // written needs a row that settles which model it names.
    if let Some(readings) = ambiguous_listing_name(light, config) {
        problems.push(make_problem(
            file_path,
            Some("models.light".to_string()),
            ConfigProblemKind::SemanticError {
                message: format!(
                    "models.light '{light}' could name {readings}; add a \
                     [models.entries.\"{light}\"] row naming its provider_id and model_id"
                ),
            },
        ));
    }

    // The owner's default with no row of the owner's names its model by a
    // listing key alone; where two providers could have written that key,
    // whichever listing names it would decide the model, so it is refused
    // whatever the listings hold.
    if !config.models.default_is_automatic()
        && let Some(readings) = ambiguous_listing_name(&config.models.default, config)
    {
        problems.push(make_problem(
            file_path,
            Some("models.default".to_string()),
            ConfigProblemKind::SemanticError {
                message: format!(
                    "models.default '{default}' could name {readings}; add a \
                     [models.entries.\"{default}\"] row naming its provider_id and model_id",
                    default = config.models.default,
                ),
            },
        ));
        return problems;
    }

    if config.models.default.is_empty() && config.models.entries.is_empty() {
        return problems;
    }

    let Some(default_model) = config.models.entries.get(&config.models.default) else {
        let message = if config.models.withheld.contains_key(&config.models.default) {
            format!(
                "models.default names model '{}', which is switched off; offer it or choose another default",
                config.models.default
            )
        } else {
            format!(
                "models.default references missing model entry '{}'",
                config.models.default
            )
        };
        problems.push(make_problem(
            file_path,
            Some("models.default".to_string()),
            ConfigProblemKind::SemanticError { message },
        ));
        return problems;
    };

    if !config
        .providers
        .entries
        .contains_key(&default_model.provider_id)
        && !default_model.provider_id.is_empty()
    {
        problems.push(make_problem(
            file_path,
            Some(format!(
                "models.entries.{}.provider_id",
                config.models.default
            )),
            ConfigProblemKind::SemanticError {
                message: format!(
                    "default model '{}' references missing provider entry '{}'",
                    config.models.default, default_model.provider_id
                ),
            },
        ));
    }

    problems
}

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// Validate TOML content against the closed config schema, collecting all
/// problems rather than stopping at the first.
///
/// Step 1 — syntax: a parse error is returned immediately (can't walk
/// unparseable TOML).
/// Step 2 — schema + semantics: unknown sections, unknown fields, type
/// mismatches, and constraint violations are all collected.
pub fn validate_toml_string(content: &str, file_path: &Path) -> Vec<ConfigProblem> {
    validate_toml_at_level(content, file_path, &HierarchyLevel::Global)
}

fn validate_toml_at_level(
    content: &str,
    file_path: &Path,
    level: &HierarchyLevel,
) -> Vec<ConfigProblem> {
    // Step 1: syntax
    let table = match content.parse::<Table>() {
        Ok(table) => table,
        Err(e) => {
            let line = e
                .span()
                .map(|span| byte_to_line(content, span.start))
                .unwrap_or(1);
            return vec![make_problem(
                file_path,
                None,
                ConfigProblemKind::ParseError {
                    line,
                    message: e.message().to_string(),
                },
            )];
        }
    };

    let mut problems = Vec::new();

    // Step 2: schema and semantics
    for (section_name, section_value) in &table {
        // Top-level scalar keys (above any [section] header) live in the
        // same iteration as section tables. Recognise them first so they
        // don't trip the unknown-section check.
        if let Some((_, expected_type)) = KNOWN_TOP_LEVEL_SCALARS
            .iter()
            .find(|(name, _)| name == section_name)
        {
            let actual_type = toml_type_name(section_value);
            if actual_type != *expected_type {
                problems.push(make_problem(
                    file_path,
                    Some(section_name.clone()),
                    ConfigProblemKind::TypeError {
                        expected: (*expected_type).to_string(),
                        found: actual_type.to_string(),
                    },
                ));
            }
            if section_name == "busy_send"
                && let Some(choice) = section_value.as_str()
                && let Err(message) = choice.parse::<BusySend>()
            {
                problems.push(make_problem(
                    file_path,
                    Some(section_name.clone()),
                    ConfigProblemKind::SemanticError { message },
                ));
            }
            if section_name == "default_agent"
                && (*level == HierarchyLevel::Agent
                    || section_value
                        .as_str()
                        .is_some_and(|id| !swage_core::is_lowercase_identifier(id)))
            {
                problems.push(make_problem(file_path, Some(section_name.clone()), ConfigProblemKind::SemanticError {
                    message: "Set default_agent to an agent id in the installation or topic configuration.".into(),
                }));
            }
            // A session starts under its install's or topic's preset; the
            // agent it talks to does not choose its own starting authority.
            if matches!(
                section_name.as_str(),
                "permission_preset" | "ask_before_changes"
            ) && *level == HierarchyLevel::Agent
            {
                problems.push(make_problem(
                    file_path,
                    Some(section_name.clone()),
                    ConfigProblemKind::SemanticError {
                        message: format!(
                            "{section_name} is set in the install's or a topic's config.toml: \
                             a new session starts as its scope says, not as its agent chooses"
                        ),
                    },
                ));
            }
            // Nor does an agent choose what it has to ask about.
            if section_name == "waits_for_yes" {
                if *level == HierarchyLevel::Agent {
                    problems.push(make_problem(
                        file_path,
                        Some(section_name.clone()),
                        ConfigProblemKind::SemanticError {
                            message: "waits_for_yes is set in the install's or a topic's \
                                      config.toml"
                                .to_string(),
                        },
                    ));
                }
                for (index, entry) in section_value.as_array().into_iter().flatten().enumerate() {
                    let message = match entry.as_str() {
                        Some(name) => name
                            .parse::<swage_protocol::client::resource::WaitsForYes>()
                            .err()
                            .map(|error| error.to_string()),
                        None => Some("an entry is the name of a thing, in quotes".to_string()),
                    };
                    if let Some(message) = message {
                        problems.push(make_problem(
                            file_path,
                            Some(format!("{section_name}[{index}]")),
                            ConfigProblemKind::SemanticError { message },
                        ));
                    }
                }
            }
            continue;
        }

        // Releases wrote [judge] even with no model selected. Accept
        // that table on upgrade. No running setting reads or writes it.
        if section_name == "judge"
            && *level == HierarchyLevel::Global
            && section_value.as_table().is_some_and(|table| {
                table
                    .iter()
                    .all(|(key, value)| key == "model" && value.is_str())
            })
        {
            continue;
        }
        let declared = declared_section(section_name);
        if declared.is_none() && !KNOWN_SECTIONS.contains(&section_name.as_str()) {
            problems.push(make_problem(
                file_path,
                None,
                ConfigProblemKind::UnknownSection {
                    name: section_name.clone(),
                },
            ));
            // No point inspecting fields in an unknown section.
            continue;
        }

        let section_table = match section_value {
            Value::Table(t) => t,
            other => {
                problems.push(make_problem(
                    file_path,
                    None,
                    ConfigProblemKind::TypeError {
                        expected: "table".to_string(),
                        found: toml_type_name(other).to_string(),
                    },
                ));
                continue;
            }
        };

        if let Some(section) = declared {
            problems.extend(validate_declared_section(
                section,
                level,
                section_table,
                file_path,
            ));
            continue;
        }

        for (field_name, field_value) in section_table {
            let field_path_str = format!("{section_name}.{field_name}");
            let known = known_fields_for(section_name);

            if !known.contains(&field_name.as_str()) {
                problems.push(make_problem(
                    file_path,
                    Some(field_path_str.clone()),
                    ConfigProblemKind::UnknownField {
                        section: section_name.clone(),
                        name: field_name.clone(),
                    },
                ));
                continue;
            }

            // Type check — skip semantic check if the type is wrong.
            if let Some(type_problem) = check_field_type(
                section_name,
                field_name,
                field_value,
                file_path,
                &field_path_str,
            ) {
                problems.push(type_problem);
                continue;
            }

            if section_name == "models" && field_name == "entries" {
                problems.extend(model_entry_problems(field_value, file_path));
            }

            // Semantic check.
            problems.extend(check_field_semantics(
                section_name,
                field_name,
                field_value,
                file_path,
                &field_path_str,
            ));
        }
    }

    if *level == HierarchyLevel::Global {
        problems.extend(validate_catalog_references(&table, file_path));
    }

    problems
}

/// A problem for each model row that does not read as one: a key Swage
/// does not know, in the row or its capabilities, or a value of the wrong
/// type. A misspelt key would otherwise be dropped and leave the setting it
/// meant unset.
fn model_entry_problems(entries: &Value, file_path: &Path) -> Vec<ConfigProblem> {
    let Some(entries) = entries.as_table() else {
        return Vec::new();
    };
    let mut rows = entries.iter().collect::<Vec<_>>();
    rows.sort_by_key(|(model_id, _)| *model_id);
    rows.into_iter()
        .filter_map(|(model_id, row)| {
            let error = row
                .clone()
                .try_into::<crate::model::ModelEndpointConfig>()
                .err()?;
            Some(make_problem(
                file_path,
                Some(format!("models.entries.{model_id}")),
                ConfigProblemKind::SemanticError {
                    message: format!("model '{model_id}' cannot be read: {}", error.message()),
                },
            ))
        })
        .collect()
}

/// Parse and validate TOML content, converting to `PartialConfig` on success.
///
/// Returns `Err` with all collected problems if any validation fails.
/// Returns `Ok(PartialConfig)` when the content is syntactically and
/// semantically valid.
pub fn parse_and_validate(
    content: &str,
    file_path: &Path,
) -> Result<PartialConfig, Vec<ConfigProblem>> {
    parse_and_validate_at_level(content, file_path, &HierarchyLevel::Global)
}

/// Read one authored layer with its actual hierarchy level before it is merged.
pub fn parse_and_validate_at_level(
    content: &str,
    file_path: &Path,
    level: &HierarchyLevel,
) -> Result<PartialConfig, Vec<ConfigProblem>> {
    let problems = validate_toml_at_level(content, file_path, level);
    if !problems.is_empty() {
        return Err(problems);
    }

    // Validation passed — safe to deserialize. All types and sections are
    // schema-conformant so serde deserialization should not fail.
    let partial = content.parse::<Table>().and_then(|mut table| {
        if table.get("permission_preset").and_then(toml::Value::as_str)
            == Some(RETIRED_READ_ONLY_PRESET)
        {
            table.insert("permission_preset".into(), "workspace".into());
            table.insert("ask_before_changes".into(), true.into());
        }
        table.try_into::<PartialConfig>()
    });
    let partial = partial.map_err(|e| {
        // This branch should never be reached after successful validation;
        // guard it anyway so errors surface rather than panic.
        vec![make_problem(
            file_path,
            None,
            ConfigProblemKind::ParseError {
                line: 1,
                message: format!("unexpected deserialization error: {e}"),
            },
        )]
    })?;
    if *level != HierarchyLevel::Global {
        let problems = install_only_problems(&partial, file_path);
        if !problems.is_empty() {
            return Err(problems);
        }
    }
    Ok(partial)
}

/// A setting a topic's or an agent's file cannot hold, because the gateway
/// reads it once for the whole install.
struct InstallOnlySetting {
    /// Its dotted path in `config.toml`.
    field: &'static str,
    /// Why it is the install's alone, for the person who set it.
    why: &'static str,
    /// Whether a file's configuration sets it.
    is_set: fn(&PartialConfig) -> bool,
}

const INSTALL_ONLY_SETTINGS: &[InstallOnlySetting] = &[
    InstallOnlySetting {
        field: "busy_send",
        why: "Send and Enter have the same default in every conversation",
        is_set: |partial| partial.runtime.busy_send.is_some(),
    },
    InstallOnlySetting {
        field: "sandbox.environment_passthrough",
        why: "every command the gateway starts takes the same pass-through names, read when the gateway starts",
        is_set: |partial| {
            partial
                .sandbox
                .as_ref()
                .is_some_and(|sandbox| sandbox.environment_passthrough.is_some())
        },
    },
    InstallOnlySetting {
        field: "server.access",
        why: "the access gate admits clients before they choose a topic or agent",
        is_set: |partial| {
            partial
                .server
                .as_ref()
                .is_some_and(|server| server.access.is_some())
        },
    },
];

/// A problem for each install-only setting a topic's or an agent's file sets.
fn install_only_problems(partial: &PartialConfig, path: &Path) -> Vec<ConfigProblem> {
    INSTALL_ONLY_SETTINGS
        .iter()
        .filter(|setting| (setting.is_set)(partial))
        .map(|setting| ConfigProblem {
            file_path: path.to_path_buf(),
            field_path: Some(setting.field.to_owned()),
            kind: ConfigProblemKind::SemanticError {
                message: format!(
                    "{} is set in the install's own config.toml only: {}",
                    setting.field, setting.why
                ),
            },
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn path(s: &str) -> PathBuf {
        s.into()
    }

    // --- validate_toml_string ---

    #[test]
    fn malformed_toml_produces_parse_error() {
        let problems = validate_toml_string("this is not valid toml ===", &path("config.toml"));
        assert!(!problems.is_empty(), "should produce at least one error");
        assert!(
            matches!(problems[0].kind, ConfigProblemKind::ParseError { .. }),
            "should be a ParseError, got {:?}",
            problems[0].kind
        );
    }

    #[test]
    fn parse_error_includes_line_number() {
        let toml = "key = \n===broken";
        let problems = validate_toml_string(toml, &path("config.toml"));
        assert!(!problems.is_empty());
        if let ConfigProblemKind::ParseError { line, .. } = &problems[0].kind {
            assert!(*line > 0, "line number should be positive, got {line}");
        } else {
            panic!("expected ParseError");
        }
    }

    #[test]
    fn unknown_section_produces_error() {
        let toml = "[server]\nport = 3000\n\n[databse]\nurl = \"test\"";
        let problems = validate_toml_string(toml, &path("config.toml"));
        let found = problems.iter().any(
            |p| matches!(&p.kind, ConfigProblemKind::UnknownSection { name } if name == "databse"),
        );
        assert!(found, "should report unknown section 'databse'");
    }

    #[test]
    fn generation_presets_section_is_known() {
        let toml = r#"
[generation.presets.fast]
max_tokens = 1024
"#;
        let problems = validate_toml_string(toml, &path("config.toml"));
        assert!(
            problems.is_empty(),
            "generation presets should pass schema validation: {problems:?}"
        );
    }

    #[test]
    fn unknown_field_produces_error() {
        let toml = "[server]\nport = 3000\nprotocol = \"tcp\"";
        let problems = validate_toml_string(toml, &path("config.toml"));
        let found = problems.iter().any(|p| {
            matches!(&p.kind, ConfigProblemKind::UnknownField { section, name }
                if section == "server" && name == "protocol")
        });
        assert!(found, "should report unknown field 'protocol' in [server]");
    }

    #[test]
    fn workspace_path_is_rejected_as_an_unknown_section() {
        let problems =
            validate_toml_string("[workspace]\npath = \"/tmp/project\"", &path("config.toml"));
        assert!(
            problems.iter().any(|problem| {
                matches!(
                    &problem.kind,
                    ConfigProblemKind::UnknownSection { name } if name == "workspace"
                )
            }),
            "removed [workspace] configuration must be rejected: {problems:?}"
        );
    }

    #[test]
    fn wrong_type_produces_type_error() {
        let toml = "[server]\nport = \"not a number\"";
        let problems = validate_toml_string(toml, &path("config.toml"));
        assert!(
            problems
                .iter()
                .any(|p| matches!(&p.kind, ConfigProblemKind::TypeError { .. })),
            "should report TypeError for port as string"
        );
    }

    #[test]
    fn multiple_errors_all_collected() {
        let toml = "[server]\nport = \"bad\"\n\n[unknown_section]\nfoo = 1";
        let problems = validate_toml_string(toml, &path("config.toml"));
        let has_type_err = problems
            .iter()
            .any(|p| matches!(&p.kind, ConfigProblemKind::TypeError { .. }));
        let has_unknown = problems
            .iter()
            .any(|p| matches!(&p.kind, ConfigProblemKind::UnknownSection { .. }));
        assert!(has_type_err, "should report TypeError");
        assert!(has_unknown, "should report UnknownSection");
    }

    #[test]
    fn a_compaction_threshold_passes_the_loader_and_reaches_the_config() {
        let config = parse_and_validate(
            "[context]\ncompaction_threshold = { messages = 8 }\n",
            &path("config.toml"),
        )
        .expect("the threshold is a known [context] field");
        assert_eq!(
            config
                .runtime
                .context
                .and_then(|c| c.compaction_threshold)
                .flatten(),
            Some(swage_protocol::client::settings::CompactionThresholdConfig::Messages(8))
        );
    }

    #[test]
    fn a_compaction_threshold_needs_one_positive_unit() {
        for bad in [
            "{ messages = 0 }",
            "{ lines = 5 }",
            "{ messages = 3, tokens = 9 }",
        ] {
            let problems = validate_toml_string(
                &format!("[context]\ncompaction_threshold = {bad}\n"),
                &path("config.toml"),
            );
            assert!(
                matches!(
                    problems.as_slice(),
                    [ConfigProblem {
                        kind: ConfigProblemKind::SemanticError { .. },
                        ..
                    }]
                ),
                "{bad}: {problems:?}"
            );
        }
    }

    #[test]
    fn valid_toml_produces_no_errors() {
        let toml = r#"
[server]
host = "127.0.0.1"
port = 3000

[providers]
default = "anthropic"

[providers.entries.anthropic]
protocol = "anthropic"
api_key_env = "ANTHROPIC_API_KEY"

[models]
default = "sonnet"

[models.entries.sonnet]
provider_id = "anthropic"
model_id = "claude-sonnet-4-20250514"
"#;
        let problems = validate_toml_string(toml, &path("config.toml"));
        assert!(
            problems.is_empty(),
            "valid TOML should produce no errors, got: {problems:?}"
        );
    }

    #[test]
    fn port_out_of_range_produces_semantic_error() {
        let toml = "[server]\nport = 0";
        let problems = validate_toml_string(toml, &path("config.toml"));
        assert!(
            problems
                .iter()
                .any(|p| matches!(&p.kind, ConfigProblemKind::SemanticError { .. })),
            "port=0 should produce SemanticError"
        );
    }

    #[test]
    fn python_execute_counts_and_policy_are_validated_at_load() {
        let problems = validate_toml_string(
            "[tools.python_execute]\nwarm_target = 0\n",
            &path("config.toml"),
        );
        assert!(
            problems.iter().any(|problem| {
                problem.field_path.as_deref() == Some("tools.python_execute.warm_target")
                    && matches!(&problem.kind, ConfigProblemKind::SemanticError { .. })
            }),
            "a zero warm target is refused: {problems:?}"
        );
        let problems = validate_toml_string(
            "[tools.python_execute]\nruntime_policy = \"system_only\"\n",
            &path("config.toml"),
        );
        assert!(
            problems
                .iter()
                .any(|problem| problem.to_string().contains("bundled_then_system")),
            "an unknown policy names the accepted one: {problems:?}"
        );
        assert!(
            validate_toml_string(
                "[tools.python_execute]\nruntime_policy = \"bundled_then_system\"\nmax_workers = 2\n",
                &path("config.toml"),
            )
            .is_empty()
        );
    }

    #[test]
    fn search_provider_type_is_validated_at_load() {
        let unsupported =
            "[tools.search]\nprovider_type = \"brave\"\nbase_url = \"http://search.invalid\"";
        let problems = validate_toml_string(unsupported, &path("config.toml"));
        assert!(
            problems.iter().any(|problem| {
                problem.field_path.as_deref() == Some("tools")
                    && matches!(&problem.kind, ConfigProblemKind::SemanticError { message }
                    if message.contains("search.provider_type") && message.contains("brave") && message.contains("searxng"))
            }),
            "unsupported provider must name the accepted set: {problems:?}"
        );
        assert!(parse_and_validate(unsupported, &path("config.toml")).is_err());
        let supported = unsupported.replace("brave", "searxng");
        assert!(parse_and_validate(&supported, &path("config.toml")).is_ok());
    }

    #[test]
    fn invalid_log_level_produces_semantic_error() {
        let toml = "[logging]\nlevel = \"verbose\"";
        let problems = validate_toml_string(toml, &path("config.toml"));
        assert!(
            problems
                .iter()
                .any(|p| matches!(&p.kind, ConfigProblemKind::SemanticError { .. })),
            "'verbose' is not a valid log level"
        );
    }

    #[test]
    fn empty_default_model_id_produces_semantic_error() {
        let toml = "[models]\ndefault_model_id = \"\"";
        let problems = validate_toml_string(toml, &path("config.toml"));

        assert!(
            problems.iter().any(|problem| {
                problem.field_path.as_deref() == Some("models.default_model_id")
                    && matches!(&problem.kind, ConfigProblemKind::SemanticError { .. })
            }),
            "empty default_model_id should produce SemanticError, got: {problems:?}"
        );
    }

    #[test]
    fn missing_default_model_entry_produces_semantic_error() {
        let toml = r#"
[models]
default = "missing"

[models.entries.sonnet]
provider_id = "anthropic"
model_id = "claude-sonnet-4-20250514"
"#;
        let resolved = crate::merge::resolve(
            parse_and_validate(toml, &path("config.toml")).expect("the file parses"),
        );
        let problems = validate_resolved_catalog_references(&resolved, &path("config.toml"));

        assert!(
            problems.iter().any(|problem| {
                problem.field_path.as_deref() == Some("models.default")
                    && matches!(&problem.kind, ConfigProblemKind::SemanticError { .. })
            }),
            "missing default model entry should produce SemanticError, got: {problems:?}"
        );
    }

    /// A default naming a model only a listing supplies passes the file's
    /// own checks; it is checked once the listings are combined.
    #[test]
    fn a_default_the_file_holds_no_row_for_passes_the_files_checks() {
        let toml = r#"
[models]
default = "local/listed"

[models.entries]
"#;
        let problems = validate_toml_string(toml, &path("config.toml"));
        assert!(
            problems
                .iter()
                .all(|problem| problem.field_path.as_deref() != Some("models.default")),
            "got: {problems:?}"
        );
    }

    #[test]
    fn empty_catalogue_defaults_are_treated_as_unset() {
        let toml = r#"
[providers]
default = ""

[providers.entries.openrouter]
protocol = "openrouter"
api_key_env = "OPENROUTER_API_KEY"

[models]
default = ""

[models.entries]
"#;
        let problems = validate_toml_string(toml, &path("config.toml"));

        assert!(
            problems.iter().all(|problem| {
                problem.field_path.as_deref() != Some("providers.default")
                    && problem.field_path.as_deref() != Some("models.default")
            }),
            "empty catalogue defaults should be treated as unset, got: {problems:?}"
        );
    }

    #[test]
    fn default_model_with_missing_provider_entry_produces_semantic_error() {
        let toml = r#"
[providers.entries.anthropic]
protocol = "anthropic"
api_key_env = "ANTHROPIC_API_KEY"

[models]
default = "sonnet"

[models.entries.sonnet]
provider_id = "missing-provider"
model_id = "claude-sonnet-4-20250514"
"#;
        let resolved = crate::merge::resolve(
            parse_and_validate(toml, &path("config.toml")).expect("the file parses"),
        );
        let problems = validate_resolved_catalog_references(&resolved, &path("config.toml"));

        assert!(
            problems.iter().any(|problem| {
                problem.field_path.as_deref() == Some("models.entries.sonnet.provider_id")
                    && matches!(&problem.kind, ConfigProblemKind::SemanticError { .. })
            }),
            "missing provider entry should produce SemanticError, got: {problems:?}"
        );
    }

    #[test]
    fn legacy_provider_section_is_rejected() {
        let toml = "[provider]\nprotocol = \"anthropic\"";
        let problems = validate_toml_string(toml, &path("config.toml"));
        assert!(
            problems
                .iter()
                .any(|p| matches!(&p.kind, ConfigProblemKind::UnknownSection { .. })),
            "legacy [provider] should be rejected"
        );
    }

    // --- parse_and_validate ---

    #[test]
    fn parse_and_validate_returns_partial_config_on_valid_input() {
        let toml = r#"
[server]
host = "10.0.0.1"
port = 8080

[models]
default_model_id = "claude-opus"
"#;
        let partial =
            parse_and_validate(toml, &path("config.toml")).expect("valid TOML should return Ok");
        let server = partial.server.expect("server section should be present");
        assert_eq!(server.host.as_deref(), Some("10.0.0.1"));
        assert_eq!(server.port, Some(8080));
        let models = partial.models.expect("models section should be present");
        assert_eq!(models.default_model_id.as_deref(), Some("claude-opus"));
    }

    #[test]
    fn parse_and_validate_preserves_telegram_channel_config() {
        let toml = r#"
[channels.telegram]
bot_token_secret_ref = "channel-token:telegram-main"
bot_token_env = "SWAGE_TELEGRAM_TOKEN"
api_base_url = "http://127.0.0.1:9876"
poll_timeout_secs = 7
"#;

        let partial =
            parse_and_validate(toml, &path("config.toml")).expect("Telegram config should pass");
        let telegram = partial
            .channels
            .expect("channels section should be present")
            .telegram
            .expect("Telegram section should be present");

        assert_eq!(
            telegram.bot_token_secret_ref,
            Some(Some("channel-token:telegram-main".to_string()))
        );
        assert_eq!(
            telegram.bot_token_env,
            Some(Some("SWAGE_TELEGRAM_TOKEN".to_string()))
        );
        assert_eq!(
            telegram.api_base_url.as_deref(),
            Some("http://127.0.0.1:9876")
        );
        assert_eq!(telegram.poll_timeout_secs, Some(7));
    }

    #[test]
    fn telegram_channel_rejects_unknown_nested_field() {
        let toml = r#"
[channels.telegram]
bot_token_en = "SWAGE_TELEGRAM_TOKEN"
"#;

        let problems = validate_toml_string(toml, &path("config.toml"));

        assert!(problems.iter().any(|problem| {
            problem.field_path.as_deref() == Some("channels.telegram.bot_token_en")
                && matches!(
                    &problem.kind,
                    ConfigProblemKind::UnknownField { section, name }
                        if section == "channels.telegram" && name == "bot_token_en"
                )
        }));
    }

    #[test]
    fn telegram_channel_rejects_wrong_nested_field_types() {
        let toml = r#"
[channels.telegram]
bot_token_secret_ref = 1
bot_token_env = false
api_base_url = 2
poll_timeout_secs = "seven"
"#;

        let problems = validate_toml_string(toml, &path("config.toml"));

        for field in [
            "bot_token_secret_ref",
            "bot_token_env",
            "api_base_url",
            "poll_timeout_secs",
        ] {
            let field_path = format!("channels.telegram.{field}");
            assert!(
                problems.iter().any(|problem| {
                    problem.field_path.as_deref() == Some(field_path.as_str())
                        && matches!(&problem.kind, ConfigProblemKind::TypeError { .. })
                }),
                "expected a type error for {field_path}, got {problems:?}"
            );
        }
    }

    #[test]
    fn telegram_channel_rejects_negative_poll_timeout() {
        let toml = r#"
[channels.telegram]
poll_timeout_secs = -1
"#;

        let problems = validate_toml_string(toml, &path("config.toml"));

        assert!(problems.iter().any(|problem| {
            problem.field_path.as_deref() == Some("channels.telegram.poll_timeout_secs")
                && matches!(&problem.kind, ConfigProblemKind::SemanticError { .. })
        }));
    }

    #[test]
    fn telegram_channel_accepts_zero_poll_timeout() {
        let toml = r#"
[channels.telegram]
poll_timeout_secs = 0
"#;

        let problems = validate_toml_string(toml, &path("config.toml"));

        assert!(
            problems.is_empty(),
            "expected no problems, got {problems:?}"
        );
    }

    #[test]
    fn parse_and_validate_returns_err_on_invalid_input() {
        let toml = "[server]\nport = \"bad\"";
        let result = parse_and_validate(toml, &path("config.toml"));
        assert!(result.is_err(), "invalid TOML should return Err");
        assert!(!result.unwrap_err().is_empty());
    }

    // --- [tools] and [context] section tests ---

    #[test]
    fn tools_section_validates_without_warnings() {
        let toml = r#"
[tools]
shell_timeout_secs = 60
max_output_bytes = 50000
"#;
        let problems = validate_toml_string(toml, &path("config.toml"));
        assert!(
            problems.is_empty(),
            "valid [tools] config should produce no errors, got: {problems:?}"
        );
    }

    #[test]
    fn context_section_validates_without_warnings() {
        let toml = r#"
[context]
assembly = "default"
timeout = 10
"#;
        let problems = validate_toml_string(toml, &path("config.toml"));
        assert!(
            problems.is_empty(),
            "valid [context] config should produce no errors, got: {problems:?}"
        );
    }

    #[test]
    fn context_transfer_rejects_fields_for_none_mode() {
        let toml = r#"
[communication.context_transfer]
mode = "none"
allowed_fields = ["system"]
"#;
        let problems = validate_toml_string(toml, &path("config.toml"));

        assert!(
            problems.iter().any(|problem| {
                problem.field_path.as_deref()
                    == Some("communication.context_transfer.allowed_fields")
                    && matches!(&problem.kind, ConfigProblemKind::SemanticError { .. })
            }),
            "allowed_fields should be rejected outside explicit mode, got: {problems:?}"
        );
    }

    #[test]
    fn context_transfer_rejects_summary_budget_for_explicit_mode() {
        let toml = r#"
[communication.context_transfer]
mode = "explicit"
allowed_fields = ["system"]
summary_budget = 512
"#;
        let problems = validate_toml_string(toml, &path("config.toml"));

        assert!(
            problems.iter().any(|problem| {
                problem.field_path.as_deref()
                    == Some("communication.context_transfer.summary_budget")
                    && matches!(&problem.kind, ConfigProblemKind::SemanticError { .. })
            }),
            "summary_budget should be rejected outside summary mode, got: {problems:?}"
        );
    }

    #[test]
    fn context_transfer_validates_target_overrides_by_mode() {
        let toml = r#"
[communication.context_transfer]
mode = "none"

[communication.context_transfer.targets.reviewer]
mode = "summary"
allowed_fields = ["user"]
"#;
        let problems = validate_toml_string(toml, &path("config.toml"));

        assert!(
            problems.iter().any(|problem| {
                problem.field_path.as_deref()
                    == Some("communication.context_transfer.targets.reviewer.allowed_fields")
                    && matches!(&problem.kind, ConfigProblemKind::SemanticError { .. })
            }),
            "target allowed_fields should be rejected outside explicit mode, got: {problems:?}"
        );
    }

    #[test]
    fn context_transfer_rejects_nested_target_tables() {
        let toml = r#"
[communication.context_transfer]
mode = "none"

[communication.context_transfer.targets.reviewer]
mode = "summary"

[communication.context_transfer.targets.reviewer.targets.writer]
mode = "explicit"
allowed_fields = ["user"]
"#;
        // A declared section names the field a malformed nested table
        // holds in the problem it reports for the section.
        let problems = validate_toml_string(toml, &path("config.toml"));
        assert!(
            problems.iter().any(|problem| {
                problem.field_path.as_deref() == Some("communication")
                    && problem.to_string().contains("unknown field `targets`")
                    && problem
                        .to_string()
                        .contains("context_transfer.targets.reviewer")
            }),
            "nested target tables should be rejected as unknown, got: {problems:?}"
        );
    }

    #[test]
    fn tools_shell_timeout_wrong_type_produces_error() {
        let toml = "[tools]\nshell_timeout_secs = \"sixty\"";
        let problems = validate_toml_string(toml, &path("config.toml"));
        assert!(
            problems
                .iter()
                .any(|p| matches!(&p.kind, ConfigProblemKind::TypeError { .. })),
            "string value for shell_timeout_secs should produce TypeError"
        );
    }

    #[test]
    fn tools_failure_bound_rejects_non_integer_values() {
        let problems = validate_toml_string(
            "[tools]\nmax_identical_failures = \"three\"",
            &path("config.toml"),
        );
        assert!(problems.iter().any(|problem| {
            problem.field_path.as_deref() == Some("tools.max_identical_failures")
                && matches!(&problem.kind, ConfigProblemKind::TypeError { .. })
        }));
    }

    #[test]
    fn tools_failure_bound_refuses_values_outside_its_range() {
        for raw in ["0", "101"] {
            let problems = validate_toml_string(
                &format!("[tools]\nmax_identical_failures = {raw}"),
                &path("config.toml"),
            );
            assert!(
                problems.iter().any(|problem| {
                    problem.field_path.as_deref() == Some("tools.max_identical_failures")
                        && matches!(&problem.kind, ConfigProblemKind::SemanticError { .. })
                }),
                "{raw} is refused: {problems:?}"
            );
        }
        // A value the field's type cannot hold is reported against the
        // section, naming the field.
        let problems =
            validate_toml_string("[tools]\nmax_identical_failures = -1", &path("config.toml"));
        assert!(
            problems.iter().any(|problem| {
                problem.field_path.as_deref() == Some("tools")
                    && problem.to_string().contains("max_identical_failures")
            }),
            "-1 is refused: {problems:?}"
        );
        for raw in ["1", "100"] {
            let problems = validate_toml_string(
                &format!("[tools]\nmax_identical_failures = {raw}"),
                &path("config.toml"),
            );
            assert!(problems.is_empty(), "{raw} is accepted: {problems:?}");
        }
    }

    #[test]
    fn context_assembly_wrong_type_produces_error() {
        let toml = "[context]\nassembly = 42";
        let problems = validate_toml_string(toml, &path("config.toml"));
        assert!(
            problems
                .iter()
                .any(|p| matches!(&p.kind, ConfigProblemKind::TypeError { .. })),
            "integer value for context.assembly should produce TypeError"
        );
    }

    #[test]
    fn context_timeout_zero_produces_semantic_error() {
        let toml = "[context]\ntimeout = 0";
        let problems = validate_toml_string(toml, &path("config.toml"));
        assert!(
            problems
                .iter()
                .any(|p| matches!(&p.kind, ConfigProblemKind::SemanticError { .. })),
            "timeout=0 should produce SemanticError"
        );
    }

    #[test]
    fn context_timeout_takes_any_positive_number_of_seconds() {
        // The timeout only stops a hung assembly script; any positive
        // value does that, so none is too long to choose.
        for timeout in [1_i64, 60, 61, 3_600] {
            let toml = format!("[context]\ntimeout = {timeout}");
            let problems = validate_toml_string(&toml, &path("config.toml"));
            assert!(
                problems.is_empty(),
                "timeout={timeout} is a valid boundary value, got: {problems:?}"
            );
        }
    }

    #[test]
    fn context_budget_zero_produces_semantic_error() {
        // budget must be a positive integer (> 0)
        let toml = "[context]\nbudget = 0";
        let problems = validate_toml_string(toml, &path("config.toml"));
        assert!(
            problems
                .iter()
                .any(|p| matches!(&p.kind, ConfigProblemKind::SemanticError { .. })),
            "budget=0 should produce SemanticError"
        );
    }

    #[test]
    fn context_budget_negative_produces_semantic_error() {
        let toml = "[context]\nbudget = -1";
        let problems = validate_toml_string(toml, &path("config.toml"));
        assert!(
            problems
                .iter()
                .any(|p| matches!(&p.kind, ConfigProblemKind::SemanticError { .. })),
            "budget=-1 should produce SemanticError"
        );
    }

    #[test]
    fn context_budget_positive_is_valid() {
        let toml = "[context]\nbudget = 4096";
        let problems = validate_toml_string(toml, &path("config.toml"));
        assert!(
            problems.is_empty(),
            "budget=4096 is valid, got: {problems:?}"
        );
    }

    // --- [output] section tests ---

    #[test]
    fn output_section_validates_without_warnings() {
        let toml = "[output]\nmax_retries = 5\n";
        let problems = validate_toml_string(toml, &path("config.toml"));
        assert!(
            problems.is_empty(),
            "valid [output] should produce no errors, got: {problems:?}"
        );
    }

    #[test]
    fn output_max_retries_wrong_type_produces_error() {
        let toml = "[output]\nmax_retries = \"five\"";
        let problems = validate_toml_string(toml, &path("config.toml"));
        assert!(
            problems
                .iter()
                .any(|p| matches!(&p.kind, ConfigProblemKind::TypeError { .. })),
            "string value for output.max_retries should produce TypeError"
        );
    }

    #[test]
    fn output_max_retries_negative_produces_semantic_error() {
        let toml = "[output]\nmax_retries = -1";
        let problems = validate_toml_string(toml, &path("config.toml"));
        assert!(
            problems
                .iter()
                .any(|p| matches!(&p.kind, ConfigProblemKind::SemanticError { .. })),
            "negative max_retries should produce SemanticError"
        );
    }

    #[test]
    fn output_schema_must_be_table() {
        let toml = "[output]\nschema = \"not a table\"";
        let problems = validate_toml_string(toml, &path("config.toml"));
        assert!(
            problems
                .iter()
                .any(|p| matches!(&p.kind, ConfigProblemKind::TypeError { .. })),
            "string value for output.schema should produce TypeError"
        );
    }

    #[test]
    fn output_unknown_field_produces_error() {
        let toml = "[output]\nfoo = 42";
        let problems = validate_toml_string(toml, &path("config.toml"));
        assert!(
            problems
                .iter()
                .any(|p| matches!(&p.kind, ConfigProblemKind::UnknownField { .. })),
            "unknown field in [output] should produce error"
        );
    }

    // --- [hitl] section tests ---

    #[test]
    fn hitl_section_validates_without_warnings() {
        let toml = "[hitl]\ntimeout = 300\ntimeout_policy = \"reject\"\n";
        let problems = validate_toml_string(toml, &path("config.toml"));
        assert!(
            problems.is_empty(),
            "valid [hitl] should produce no errors, got: {problems:?}"
        );
    }

    #[test]
    fn hitl_timeout_wrong_type_produces_error() {
        let toml = "[hitl]\ntimeout = \"long\"";
        let problems = validate_toml_string(toml, &path("config.toml"));
        assert!(
            problems
                .iter()
                .any(|p| matches!(&p.kind, ConfigProblemKind::TypeError { .. })),
            "string value for hitl.timeout should produce TypeError"
        );
    }

    #[test]
    fn hitl_timeout_zero_produces_semantic_error() {
        let toml = "[hitl]\ntimeout = 0";
        let problems = validate_toml_string(toml, &path("config.toml"));
        assert!(
            problems
                .iter()
                .any(|p| matches!(&p.kind, ConfigProblemKind::SemanticError { .. })),
            "hitl.timeout=0 should produce SemanticError"
        );
    }

    #[test]
    fn hitl_timeout_policy_wrong_type_produces_error() {
        let toml = "[hitl]\ntimeout_policy = 42";
        let problems = validate_toml_string(toml, &path("config.toml"));
        assert!(
            problems
                .iter()
                .any(|p| matches!(&p.kind, ConfigProblemKind::TypeError { .. })),
            "integer value for hitl.timeout_policy should produce TypeError"
        );
    }

    #[test]
    fn a_kind_s_question_timer_is_checked_as_every_kind_s_is() {
        for (body, field) in [
            ("[hitl.location]\ntimeout = 0", "location.timeout"),
            (
                "[hitl.location]\ntimeout_policy = \"explode\"",
                "location.timeout_policy",
            ),
            ("[hitl.location]\nwait = 3", "location"),
        ] {
            let problems = validate_toml_string(body, &path("config.toml"));
            assert!(
                problems.iter().any(
                    |p| p.field_path.as_deref() == Some(&format!("hitl.{field}"))
                        || p.to_string().contains(field)
                ),
                "{body}: {problems:?}"
            );
        }
        assert!(
            validate_toml_string(
                "[hitl.unsandboxed]\ntimeout = 600\ntimeout_policy = \"interrupt\"",
                &path("config.toml"),
            )
            .is_empty()
        );
        let parsed = parse_and_validate("[hitl.site]\ntimeout = 5", &path("config.toml"))
            .expect("the loader accepts a Site timer");
        let timer = crate::merge::resolve(parsed)
            .runtime
            .hitl
            .site
            .expect("the resolved settings contain the Site timer");
        assert_eq!(timer.timeout, Some(5));
    }

    #[test]
    fn hitl_timeout_policy_invalid_produces_semantic_error() {
        let toml = "[hitl]\ntimeout_policy = \"explode\"";
        let problems = validate_toml_string(toml, &path("config.toml"));
        assert!(
            problems
                .iter()
                .any(|p| matches!(&p.kind, ConfigProblemKind::SemanticError { .. })),
            "'explode' is not a valid timeout policy"
        );
    }

    #[test]
    fn hitl_timeout_policy_takes_only_the_spellings_the_loader_reads() {
        for toml in [
            "[hitl]\ntimeout_policy = \"Reject\"",
            "[hitl.location]\ntimeout_policy = \"INTERRUPT\"",
        ] {
            assert!(
                parse_and_validate(toml, &path("config.toml")).is_err(),
                "{toml} must be refused, as the loader refuses it"
            );
        }
    }

    #[test]
    fn hitl_timeout_policy_interrupt_is_valid() {
        let toml = "[hitl]\ntimeout_policy = \"interrupt\"";
        let problems = validate_toml_string(toml, &path("config.toml"));
        assert!(
            problems.is_empty(),
            "interrupt is a valid policy, got: {problems:?}"
        );
    }

    // --- [communication] section tests ---

    #[test]
    fn communication_section_validates_without_warnings() {
        let toml = "[communication]\nmessage_ttl_secs = 86400\nexpiry_interval_secs = 60\n";
        let problems = validate_toml_string(toml, &path("config.toml"));
        assert!(
            problems.is_empty(),
            "valid [communication] should produce no errors, got: {problems:?}"
        );
    }

    #[test]
    fn voice_section_validates_and_rejects_a_blank_model_id() {
        let problems = validate_toml_string(
            "[voice]\ntranscription_model = \"whisper-1\"\nspeech_model = \"tts-1\"\n",
            &path("config.toml"),
        );
        assert!(
            problems.is_empty(),
            "valid [voice] should pass, got: {problems:?}"
        );

        let problems =
            validate_toml_string("[voice]\nspeech_model = \"  \"\n", &path("config.toml"));
        assert_eq!(problems.len(), 1, "a blank id is refused: {problems:?}");
        assert_eq!(
            problems[0].field_path.as_deref(),
            Some("voice.speech_model")
        );
        let problems = validate_toml_string("[voice]\nspeech_model = 3\n", &path("config.toml"));
        assert_eq!(problems.len(), 1, "an id must be a string: {problems:?}");
    }

    #[test]
    fn a_retired_judge_model_loads_without_restoring_the_setting() {
        let config = parse_and_validate(
            "[judge]\nmodel = \"local/old-model\"\n[sessions]\narchive_after_days = 42",
            &path("config.toml"),
        )
        .unwrap();
        let saved = toml::to_string(&config).unwrap();
        let table = saved.parse::<Table>().unwrap();
        assert!(!table.contains_key("judge"));
        assert_eq!(
            table["sessions"]["archive_after_days"].as_integer(),
            Some(42)
        );
    }

    #[test]
    fn a_layer_sets_only_what_the_running_consumer_reads_at_its_level() {
        // The delegation bound and context assembly are read from a
        // session's own scope layers; the archive delay and model
        // pricing are read from the running gateway.
        for level in [HierarchyLevel::Topic, HierarchyLevel::Agent] {
            for body in [
                "[sessions]\nmax_delegation_depth = 2\n",
                "[context]\ntimeout = 9\ncompaction_threshold = { messages = 6 }\n",
            ] {
                assert!(parse_and_validate_at_level(body, &path("config.toml"), &level).is_ok());
            }
            for (body, field) in [
                ("busy_send = 'queue'\n", "busy_send"),
                (
                    "[sessions]\narchive_after_days = 3\n",
                    "sessions.archive_after_days",
                ),
                (
                    "[pricing.models.fast]\ninput_price_per_mtok = 1\n",
                    "pricing.models",
                ),
            ] {
                let problems =
                    parse_and_validate_at_level(body, &path("config.toml"), &level).unwrap_err();
                assert_eq!(problems[0].field_path.as_deref(), Some(field));
            }
        }
        let problems = validate_toml_string(
            "[sessions]\nmax_delegation_depth = 0\n",
            &path("config.toml"),
        );
        assert_eq!(
            problems[0].field_path.as_deref(),
            Some("sessions.max_delegation_depth")
        );
    }

    #[test]
    fn only_the_install_and_a_topic_choose_a_sessions_starting_preset() {
        for (field, value) in [
            ("permission_preset", "\"unrestricted\""),
            ("ask_before_changes", "true"),
        ] {
            let body = format!("{field} = {value}\n");
            for level in [HierarchyLevel::Global, HierarchyLevel::Topic] {
                assert!(parse_and_validate_at_level(&body, &path("config.toml"), &level).is_ok());
            }
            let problems =
                parse_and_validate_at_level(&body, &path("config.toml"), &HierarchyLevel::Agent)
                    .unwrap_err();
            assert_eq!(problems[0].field_path.as_deref(), Some(field));
        }
    }

    #[test]
    fn a_file_that_says_read_only_asks_before_changes_and_is_written_back_so() {
        use swage_protocol::client::permission::PermissionPreset;

        for level in [HierarchyLevel::Global, HierarchyLevel::Topic] {
            let read = |body: &str| {
                let partial =
                    parse_and_validate_at_level(body, &path("config.toml"), &level).unwrap();
                assert_eq!(partial.permission_preset, Some(PermissionPreset::Workspace));
                assert_eq!(partial.ask_before_changes, Some(true));
                toml::to_string(&partial).unwrap()
            };
            let written = read("permission_preset = \"read_only\"\n");
            assert!(!written.contains(RETIRED_READ_ONLY_PRESET), "{written}");
            read(&written);
        }
    }

    #[test]
    fn a_declared_section_validates_through_its_declaration() {
        // [memory] is declared once with settings_section!; the walker takes
        // its unknown-field, type and semantic checks from that declaration,
        // reporting each at the field it names.
        let problems = validate_toml_string(
            "[memory]\ncurator_idle_minutes = 30\n",
            &path("config.toml"),
        );
        assert!(
            problems.is_empty(),
            "valid [memory] should pass, got: {problems:?}"
        );

        for level in [HierarchyLevel::Topic, HierarchyLevel::Agent] {
            let errors = parse_and_validate_at_level(
                "[memory]\ncurator_idle_minutes = 30\n",
                &path("config.toml"),
                &level,
            )
            .unwrap_err();
            assert_eq!(
                errors[0].field_path.as_deref(),
                Some("memory.curator_idle_minutes")
            );
        }

        let problems =
            validate_toml_string("[memory]\ncurator_idle_minutes = 0\n", &path("config.toml"));
        assert_eq!(
            problems.len(),
            1,
            "zero minutes is not a wait: {problems:?}"
        );
        assert!(matches!(
            &problems[0].kind,
            ConfigProblemKind::SemanticError { message } if message.contains("must be between")
        ));
        assert_eq!(
            problems[0].field_path.as_deref(),
            Some("memory.curator_idle_minutes")
        );

        let problems = validate_toml_string(
            "[memory]\ncurator_idle_minutes = \"soon\"\n",
            &path("config.toml"),
        );
        assert!(
            matches!(&problems[0].kind, ConfigProblemKind::TypeError { expected, found } if expected == "integer" && found == "string"),
            "a wrong kind is reported from the declaration's schema: {problems:?}"
        );

        let problems = validate_toml_string("[memory]\ncuration_delay = 5\n", &path("config.toml"));
        assert!(
            matches!(&problems[0].kind, ConfigProblemKind::UnknownField { section, name } if section == "memory" && name == "curation_delay"),
            "an undeclared field is unknown: {problems:?}"
        );
    }

    #[test]
    fn delegation_depth_file_validation_uses_the_declaration() {
        let valid = validate_toml_string(
            "[sessions]\nmax_delegation_depth = 2\n",
            &path("config.toml"),
        );
        assert!(
            valid.is_empty(),
            "the declared depth is a recognised setting: {valid:?}"
        );
        let invalid = validate_toml_string(
            "[sessions]\nmax_delegation_depth = 0\n",
            &path("config.toml"),
        );
        assert!(
            invalid
                .iter()
                .any(|problem| matches!(&problem.kind, ConfigProblemKind::SemanticError { .. })),
            "zero is refused by the declaration: {invalid:?}"
        );
        let wrong_kind = validate_toml_string(
            "[sessions]\nmax_delegation_depth = 'two'\n",
            &path("config.toml"),
        );
        assert_eq!(wrong_kind.len(), 1);
    }

    #[test]
    fn sessions_section_validates_and_rejects_a_zero_delay() {
        let problems = validate_toml_string(
            "[sessions]\narchive_after_days = 14\n",
            &path("config.toml"),
        );
        assert!(
            problems.is_empty(),
            "valid [sessions] should pass, got: {problems:?}"
        );

        let problems =
            validate_toml_string("[sessions]\narchive_after_days = 0\n", &path("config.toml"));
        assert_eq!(problems.len(), 1, "zero days is not a delay: {problems:?}");
        let problems = validate_toml_string(
            "[sessions]\narchive_after_days = 99999999\n",
            &path("config.toml"),
        );
        assert_eq!(
            problems.len(),
            1,
            "a delay past the bound is refused: {problems:?}"
        );
        assert!(matches!(
            problems[0].kind,
            ConfigProblemKind::SemanticError { .. }
        ));
    }

    #[test]
    fn scheduling_section_validates_without_warnings() {
        let toml =
            "[scheduling]\nrun_history_max_age_days = 90\nrun_history_max_per_schedule = 500\n";
        let problems = validate_toml_string(toml, &path("config.toml"));
        assert!(
            problems.is_empty(),
            "valid [scheduling] should produce no errors, got: {problems:?}"
        );
    }

    #[test]
    fn scheduling_retention_zero_produces_semantic_error() {
        let toml = "[scheduling]\nrun_history_max_age_days = 0\nrun_history_max_per_schedule = 0\n";
        let problems = validate_toml_string(toml, &path("config.toml"));
        assert!(
            problems
                .iter()
                .any(|p| matches!(&p.kind, ConfigProblemKind::SemanticError { .. })),
            "zero retention caps should produce SemanticError"
        );
    }

    #[test]
    fn communication_message_ttl_wrong_type_produces_error() {
        let toml = "[communication]\nmessage_ttl_secs = \"one day\"";
        let problems = validate_toml_string(toml, &path("config.toml"));
        assert!(
            problems
                .iter()
                .any(|p| matches!(&p.kind, ConfigProblemKind::TypeError { .. })),
            "string value for message_ttl_secs should produce TypeError"
        );
    }

    #[test]
    fn communication_message_ttl_zero_produces_semantic_error() {
        let toml = "[communication]\nmessage_ttl_secs = 0";
        let problems = validate_toml_string(toml, &path("config.toml"));
        assert!(
            problems
                .iter()
                .any(|p| matches!(&p.kind, ConfigProblemKind::SemanticError { .. })),
            "message_ttl_secs=0 should produce SemanticError"
        );
    }

    #[test]
    fn communication_context_transfer_must_be_table() {
        let toml = "[communication]\ncontext_transfer = \"not a table\"";
        let problems = validate_toml_string(toml, &path("config.toml"));
        assert!(
            problems
                .iter()
                .any(|p| matches!(&p.kind, ConfigProblemKind::TypeError { .. })),
            "string value for context_transfer should produce TypeError"
        );
    }

    #[test]
    fn communication_unknown_field_produces_error() {
        let toml = "[communication]\nbogus = 42";
        let problems = validate_toml_string(toml, &path("config.toml"));
        assert!(
            problems
                .iter()
                .any(|p| matches!(&p.kind, ConfigProblemKind::UnknownField { .. })),
            "unknown field in [communication] should produce error"
        );
    }

    // --- [tools] permission fields ---

    #[test]
    fn tools_allow_field_validates() {
        let toml = "[tools]\nallow = [\"*\"]";
        let problems = validate_toml_string(toml, &path("config.toml"));
        assert!(
            problems.is_empty(),
            "tools.allow should be a valid field, got: {problems:?}"
        );
    }

    #[test]
    fn tools_deny_field_validates() {
        let toml = "[tools]\ndeny = [\"shell\"]";
        let problems = validate_toml_string(toml, &path("config.toml"));
        assert!(
            problems.is_empty(),
            "tools.deny should be a valid field, got: {problems:?}"
        );
    }

    #[test]
    fn tools_allow_wrong_type_produces_error() {
        let toml = "[tools]\nallow = \"not an array\"";
        let problems = validate_toml_string(toml, &path("config.toml"));
        assert!(
            problems
                .iter()
                .any(|p| matches!(&p.kind, ConfigProblemKind::TypeError { .. })),
            "string value for tools.allow should produce TypeError"
        );
    }

    // --- combined section test ---

    #[test]
    fn all_sections_validate_together() {
        let toml = r#"
[server]
host = "127.0.0.1"
port = 3000

[providers]
default = "anthropic"

[providers.entries.anthropic]
protocol = "anthropic"

[models]
default = "sonnet"

[models.entries.sonnet]
provider_id = "anthropic"
model_id = "claude-sonnet-4-20250514"

[output]
max_retries = 3

[hitl]
timeout = 300
timeout_policy = "reject"

[communication]
message_ttl_secs = 86400
"#;
        let problems = validate_toml_string(toml, &path("config.toml"));
        assert!(
            problems.is_empty(),
            "valid config with all sections should produce no errors, got: {problems:?}"
        );
    }

    #[test]
    fn tools_search_must_be_table() {
        let toml = "[tools]\nsearch = \"http://localhost\"";
        let problems = validate_toml_string(toml, &path("config.toml"));
        assert!(
            problems
                .iter()
                .any(|p| matches!(&p.kind, ConfigProblemKind::TypeError { .. })),
            "string value for tools.search should produce TypeError"
        );
    }

    #[test]
    /// A diagnosis setting naming a model the catalogue no longer holds
    /// still loads: a listing may drop the model with nobody acting.
    fn diagnosis_models_pass_the_loader_though_the_catalogue_lacks_them() {
        let config = parse_and_validate(
            "[context]\ndiagnosis_reader_model = \"quick\"\ndiagnosis_synthesis_model = \"deep\"\n",
            &path("config.toml"),
        )
        .expect("the diagnosis models are known [context] fields");
        let context = config.runtime.context.expect("context");
        assert_eq!(context.diagnosis_reader_model, Some(Some("quick".into())));
        assert_eq!(context.diagnosis_synthesis_model, Some(Some("deep".into())));

        let mut config = ResolvedConfig::default();
        config.models.default = "m".into();
        config.models.entries.insert(
            "m".into(),
            crate::ModelEndpointConfig {
                provider_id: "p".into(),
                model_id: "m".into(),
                aliases: vec!["quick".into()],
                ..Default::default()
            },
        );
        config
            .providers
            .entries
            .insert("p".into(), crate::ProviderEndpointConfig::default());
        config.runtime.context.diagnosis_reader_model = Some("quick".into());
        config.runtime.context.diagnosis_synthesis_model = Some("deep".into());
        let problems = validate_resolved_catalog_references(&config, Path::new("config.toml"));
        let fields: Vec<_> = problems
            .iter()
            .filter_map(|problem| problem.field_path.as_deref())
            .collect();
        assert!(
            fields.is_empty(),
            "an alias resolves and an unknown name is left to its reader: {problems:?}"
        );
    }

    /// A diagnosis setting naming a switched-off model is refused in words
    /// that name the setting and say the model is switched off.
    #[test]
    fn a_diagnosis_model_switched_off_is_refused_by_its_setting() {
        let mut config = ResolvedConfig::default();
        config.models.withheld.insert(
            "deep".into(),
            crate::ModelEndpointConfig {
                provider_id: "p".into(),
                model_id: "d".into(),
                offered: false,
                ..Default::default()
            },
        );
        config.runtime.context.diagnosis_synthesis_model = Some("deep".into());
        let problems = validate_resolved_catalog_references(&config, Path::new("config.toml"));
        let message = problems
            .iter()
            .find(|problem| {
                problem.field_path.as_deref() == Some("context.diagnosis_synthesis_model")
            })
            .map(ToString::to_string)
            .expect("the setting is refused");
        assert!(
            message.contains("switched off")
                && message.contains("context.diagnosis_synthesis_model"),
            "{message}"
        );
    }

    #[test]
    fn a_model_bound_to_a_missing_preset_is_refused() {
        let mut config = ResolvedConfig::default();
        config
            .providers
            .entries
            .insert("p".into(), crate::ProviderEndpointConfig::default());
        config.models.default = "bound".into();
        for (id, preset) in [("bound", "fast"), ("dangling", "missing-preset")] {
            config.models.entries.insert(
                id.into(),
                crate::ModelEndpointConfig {
                    provider_id: "p".into(),
                    model_id: id.into(),
                    generation_preset: Some(preset.into()),
                    ..Default::default()
                },
            );
        }
        config.generation.presets.insert(
            "fast".into(),
            crate::GenerationPresetConfig {
                max_tokens: Some(64),
                temperature: None,
                stop_sequences: Vec::new(),
                metadata: None,
            },
        );
        let problems = validate_resolved_catalog_references(&config, Path::new("config.toml"));
        let fields: Vec<_> = problems
            .iter()
            .filter_map(|problem| problem.field_path.as_deref())
            .collect();
        assert_eq!(
            fields,
            ["models.entries.dangling.generation_preset"],
            "{problems:?}"
        );
    }

    #[test]
    fn short_replies_are_refused_where_the_provider_carries_no_reply_length() {
        let mut config = ResolvedConfig::default();
        let chat = Some(crate::OpenAiApi::ChatCompletions);
        for (provider_id, protocol, api) in [
            ("asked", crate::Protocol::OpenAi, None),
            ("chat", crate::Protocol::OpenAi, chat),
            ("responses", crate::Protocol::OpenAiResponses, None),
        ] {
            config.providers.entries.insert(
                provider_id.into(),
                crate::ProviderEndpointConfig {
                    protocol,
                    api,
                    ..Default::default()
                },
            );
        }
        for (id, provider_id, short_replies) in [
            ("asked-short", "asked", Some(true)),
            ("chat-short", "chat", Some(true)),
            ("chat-long", "chat", Some(false)),
            ("responses-short", "responses", Some(true)),
        ] {
            let mut model = crate::ModelEndpointConfig {
                provider_id: provider_id.into(),
                model_id: id.into(),
                ..Default::default()
            };
            model.capabilities.short_replies = short_replies;
            config.models.entries.insert(id.into(), model);
        }
        config.models.default = "responses-short".into();
        let problems = validate_resolved_catalog_references(&config, Path::new("config.toml"));
        let fields: Vec<_> = problems
            .iter()
            .filter_map(|problem| problem.field_path.as_deref())
            .collect();
        assert_eq!(
            fields,
            ["models.entries.chat-short.capabilities.short_replies"],
            "{problems:?}"
        );
    }

    #[test]
    fn only_an_openai_provider_sets_which_of_openais_apis_to_use() {
        let mut config = ResolvedConfig::default();
        for (provider_id, protocol) in [
            ("openai", crate::Protocol::OpenAi),
            ("claude", crate::Protocol::Anthropic),
        ] {
            config.providers.entries.insert(
                provider_id.into(),
                crate::ProviderEndpointConfig {
                    protocol,
                    api: Some(crate::OpenAiApi::Responses),
                    ..Default::default()
                },
            );
        }
        let problems = validate_resolved_catalog_references(&config, Path::new("config.toml"));
        let fields: Vec<_> = problems
            .iter()
            .filter_map(|problem| problem.field_path.as_deref())
            .filter(|field| field.rsplit('.').next() == Some("api"))
            .collect();
        assert_eq!(fields, ["providers.entries.claude.api"], "{problems:?}");
    }

    #[test]
    fn a_key_swage_does_not_know_in_a_model_row_is_refused() {
        let content = r#"
[models.entries.fast]
provider_id = "p"
model_id = "fast"
offerred = false

[models.entries.reader]
provider_id = "p"
model_id = "reader"
capabilities = { reads_imagez = true }

[models.entries.plain]
provider_id = "p"
model_id = "plain"
offered = false
"#;
        let problems = validate_toml_string(content, Path::new("config.toml"));
        let found: Vec<_> = problems
            .iter()
            .map(|problem| (problem.field_path.as_deref(), problem.to_string()))
            .collect();
        assert_eq!(found.len(), 2, "{found:?}");
        assert_eq!(found[0].0, Some("models.entries.fast"));
        assert!(found[0].1.contains("offerred"), "{found:?}");
        assert_eq!(found[1].0, Some("models.entries.reader"));
        assert!(found[1].1.contains("reads_imagez"), "{found:?}");
    }

    /// One Codex serves them all, so two may differ in name and not in which
    /// program or sign-in they are.
    #[test]
    fn codex_providers_that_name_different_sign_ins_are_refused() {
        let codex = |state_dir: Option<&str>| crate::ProviderEndpointConfig {
            protocol: crate::Protocol::Codex,
            state_dir: state_dir.map(Into::into),
            ..Default::default()
        };
        for (second, refused) in [(None, false), (Some("/other"), true)] {
            let mut config = ResolvedConfig::default();
            let entries = &mut config.providers.entries;
            entries.insert("home".into(), codex(None));
            entries.insert("work".into(), codex(second));
            let problems = validate_resolved_catalog_references(&config, Path::new("config.toml"));
            assert_eq!(!problems.is_empty(), refused, "{problems:?}");
            if let [problem] = problems.as_slice() {
                assert_eq!(
                    problem.field_path.as_deref(),
                    Some("providers.entries.work")
                );
            }
        }
    }

    #[test]
    fn a_codex_provider_needs_no_address_and_no_key() {
        let mut config = ResolvedConfig::default();
        config.providers.entries.insert(
            "codex".into(),
            crate::ProviderEndpointConfig {
                protocol: crate::Protocol::Codex,
                ..Default::default()
            },
        );
        config.models.default = "codex:gpt".into();
        config.models.entries.insert(
            "codex:gpt".into(),
            crate::ModelEndpointConfig {
                provider_id: "codex".into(),
                model_id: "gpt".into(),
                ..Default::default()
            },
        );
        let problems = validate_resolved_catalog_references(&config, Path::new("config.toml"));
        assert!(problems.is_empty(), "{problems:?}");
    }

    #[test]
    fn a_plugin_provider_names_its_adapter_and_endpoint() {
        let mut config = ResolvedConfig::default();
        let plugin =
            |adapter: Option<&str>, base_url: Option<&str>| crate::ProviderEndpointConfig {
                protocol: crate::Protocol::Plugin,
                adapter: adapter.map(str::to_owned),
                base_url: base_url.map(str::to_owned),
                ..Default::default()
            };
        config.providers.entries.insert(
            "served".into(),
            plugin(
                Some("catalogue-provider/catalogue"),
                Some("http://127.0.0.1:8080/v1"),
            ),
        );
        config.providers.entries.insert(
            "unnamed".into(),
            plugin(None, Some("http://127.0.0.1:8080/v1")),
        );
        config
            .providers
            .entries
            .insert("half".into(), plugin(Some("catalogue-provider/"), None));
        let problems = validate_resolved_catalog_references(&config, Path::new("config.toml"));
        let fields: Vec<_> = problems
            .iter()
            .filter_map(|problem| problem.field_path.as_deref())
            .collect();
        assert_eq!(
            fields,
            [
                "providers.entries.half.adapter",
                "providers.entries.half.base_url",
                "providers.entries.unnamed.adapter",
            ],
            "{problems:?}"
        );
    }

    #[test]
    fn an_effort_capability_that_cannot_be_honoured_is_a_semantic_problem() {
        let mut config = ResolvedConfig::default();
        config.models.default = "m".into();
        config.models.entries.insert(
            "m".into(),
            crate::ModelEndpointConfig {
                provider_id: "p".into(),
                model_id: "m".into(),
                capabilities: crate::ModelCapabilitiesConfig {
                    instruction_layout: Default::default(),
                    reasoning_replay: None,
                    effort: Some(swage_protocol::client::settings::EffortCapability::Budget {
                        min_tokens: 100,
                        max_tokens: 10,
                        can_disable: false,
                    }),
                    output_limit: None,
                    accepts_supplied_reasoning: None,
                    drops_earlier_reasoning: None,
                    reads_images: None,
                    effort_parameters: None,
                    supports_tools: None,
                    several_tool_calls: None,
                    short_replies: None,
                    effort_change_costs_cache: None,
                },
                ..Default::default()
            },
        );
        config
            .providers
            .entries
            .insert("p".into(), crate::ProviderEndpointConfig::default());
        let problems = validate_resolved_catalog_references(&config, Path::new("config.toml"));
        assert!(
            problems.iter().any(|problem| {
                problem.field_path.as_deref() == Some("models.entries.m.capabilities.effort")
                    && problem.to_string().contains("inverted")
            }),
            "{problems:?}"
        );
    }

    fn problems_for_model_on(
        protocol: crate::Protocol,
        capabilities: crate::ModelCapabilitiesConfig,
    ) -> Vec<String> {
        let mut config = ResolvedConfig::default();
        config.models.default = "m".into();
        config.models.entries.insert(
            "m".into(),
            crate::ModelEndpointConfig {
                provider_id: "p".into(),
                model_id: "m".into(),
                capabilities,
                ..Default::default()
            },
        );
        config.providers.entries.insert(
            "p".into(),
            crate::ProviderEndpointConfig {
                protocol,
                base_url: Some("https://plugin.example".into()),
                adapter: Some("providers.example".into()),
                ..Default::default()
            },
        );
        validate_resolved_catalog_references(&config, Path::new("config.toml"))
            .into_iter()
            .filter_map(|problem| problem.field_path)
            .collect()
    }

    #[test]
    fn instruction_layout_is_available_only_for_chat_completions() {
        use crate::Protocol;
        let layout = || crate::ModelCapabilitiesConfig {
            instruction_layout: crate::InstructionLayout::InUserMessage,
            ..Default::default()
        };
        for protocol in [Protocol::OpenAi, Protocol::OpenRouter] {
            assert!(problems_for_model_on(protocol, layout()).is_empty());
        }
        for protocol in [Protocol::OpenAiResponses, Protocol::Anthropic] {
            assert_eq!(
                problems_for_model_on(protocol, layout()),
                ["models.entries.m.capabilities.instruction_layout"]
            );
        }
    }

    #[test]
    fn earlier_reasoning_is_refused_where_the_provider_cannot_send_it_back() {
        let replay = || crate::ModelCapabilitiesConfig {
            reasoning_replay: Some(crate::ReasoningReplay::ToolRounds),
            ..Default::default()
        };
        assert_eq!(
            problems_for_model_on(crate::Protocol::Plugin, replay()),
            ["models.entries.m.capabilities.reasoning_replay"]
        );
        assert!(problems_for_model_on(crate::Protocol::Anthropic, replay()).is_empty());
    }

    #[test]
    fn reading_images_is_refused_where_the_provider_cannot_carry_them() {
        let reads = |answer| crate::ModelCapabilitiesConfig {
            reads_images: Some(answer),
            ..Default::default()
        };
        assert_eq!(
            problems_for_model_on(crate::Protocol::Plugin, reads(true)),
            ["models.entries.m.capabilities.reads_images"]
        );
        assert!(problems_for_model_on(crate::Protocol::Plugin, reads(false)).is_empty());
        assert!(problems_for_model_on(crate::Protocol::OpenAi, reads(true)).is_empty());
        assert!(problems_for_model_on(crate::Protocol::OpenAi, reads(false)).is_empty());
    }

    #[test]
    fn effort_request_fields_are_refused_where_unusable_or_beyond_chat_completions() {
        use swage_protocol::client::settings::{
            EffortCapability, EffortParameters, ParameterPlacement, RequestParameter,
        };
        let field = |key: &str, placement| RequestParameter {
            key: key.into(),
            placement,
        };
        let with = |level: Option<RequestParameter>, switch: Option<RequestParameter>| {
            crate::ModelCapabilitiesConfig {
                effort_parameters: Some(EffortParameters {
                    level,
                    switch,
                    off_level: None,
                }),
                ..Default::default()
            }
        };
        let in_template = || {
            with(
                Some(field(
                    "reasoning_strength",
                    ParameterPlacement::ChatTemplateKwargs,
                )),
                Some(field(
                    "enable_thinking",
                    ParameterPlacement::ChatTemplateKwargs,
                )),
            )
        };
        assert!(problems_for_model_on(crate::Protocol::OpenAi, in_template()).is_empty());
        assert!(problems_for_model_on(crate::Protocol::OpenRouter, in_template()).is_empty());
        assert_eq!(
            problems_for_model_on(crate::Protocol::Anthropic, in_template()),
            ["models.entries.m.capabilities.effort_parameters"]
        );
        assert_eq!(
            problems_for_model_on(
                crate::Protocol::OpenAi,
                with(Some(field("messages", ParameterPlacement::Body)), None)
            ),
            ["models.entries.m.capabilities.effort_parameters"]
        );
        assert_eq!(
            problems_for_model_on(
                crate::Protocol::OpenAi,
                with(
                    Some(field(" ", ParameterPlacement::ChatTemplateKwargs)),
                    None
                )
            ),
            ["models.entries.m.capabilities.effort_parameters"]
        );

        // A switch-only control needs the field that switches it.
        let switch = |parameters: Option<EffortParameters>| crate::ModelCapabilitiesConfig {
            effort: Some(EffortCapability::Switch),
            effort_parameters: parameters,
            ..Default::default()
        };
        // On Chat Completions the field may come from the provider's
        // listing, which changes without the owner; until one names it the
        // model is served no control.
        assert!(problems_for_model_on(crate::Protocol::OpenAi, switch(None)).is_empty());
        assert_eq!(
            problems_for_model_on(
                crate::Protocol::OpenAi,
                switch(Some(EffortParameters {
                    level: Some(field(
                        "reasoning_level",
                        ParameterPlacement::ChatTemplateKwargs
                    )),
                    switch: None,
                    off_level: None,
                }))
            ),
            ["models.entries.m.capabilities.effort"]
        );
        assert!(
            problems_for_model_on(
                crate::Protocol::OpenAi,
                switch(Some(EffortParameters {
                    level: None,
                    switch: Some(field(
                        "enable_thinking",
                        ParameterPlacement::ChatTemplateKwargs
                    )),
                    off_level: None,
                }))
            )
            .is_empty()
        );
        assert_eq!(
            problems_for_model_on(crate::Protocol::Google, switch(None)),
            ["models.entries.m.capabilities.effort"]
        );
    }

    #[test]
    fn an_effort_control_the_adapter_would_drop_is_refused() {
        use swage_protocol::client::settings::{Effort, EffortCapability};
        let budget = || crate::ModelCapabilitiesConfig {
            effort: Some(EffortCapability::Budget {
                min_tokens: 128,
                max_tokens: 4096,
                can_disable: true,
            }),
            ..Default::default()
        };
        let levels = || crate::ModelCapabilitiesConfig {
            effort: Some(EffortCapability::Levels {
                levels: vec![Effort::Low, Effort::High],
                can_disable: false,
            }),
            ..Default::default()
        };
        let effort = ["models.entries.m.capabilities.effort"];
        assert_eq!(
            problems_for_model_on(crate::Protocol::Anthropic, budget()),
            effort
        );
        assert_eq!(
            problems_for_model_on(crate::Protocol::OpenAi, budget()),
            effort
        );
        assert_eq!(
            problems_for_model_on(crate::Protocol::Google, levels()),
            effort
        );
        assert!(problems_for_model_on(crate::Protocol::Anthropic, levels()).is_empty());
        assert!(problems_for_model_on(crate::Protocol::Google, budget()).is_empty());
        assert!(problems_for_model_on(crate::Protocol::Plugin, budget()).is_empty());
    }

    fn problems_for_default_effort(
        protocol: crate::Protocol,
        model_id: &str,
        default_effort: swage_protocol::client::settings::Effort,
        effort: Option<swage_protocol::client::settings::EffortCapability>,
    ) -> Vec<ConfigProblem> {
        let mut config = ResolvedConfig::default();
        config.models.default = "m".into();
        config.models.entries.insert(
            "m".into(),
            crate::ModelEndpointConfig {
                provider_id: "p".into(),
                model_id: model_id.into(),
                default_effort: Some(default_effort),
                capabilities: crate::ModelCapabilitiesConfig {
                    effort,
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        config.providers.entries.insert(
            "p".into(),
            crate::ProviderEndpointConfig {
                protocol,
                base_url: Some("https://plugin.example".into()),
                adapter: Some("providers.example".into()),
                ..Default::default()
            },
        );
        validate_resolved_catalog_references(&config, Path::new("config.toml"))
    }

    #[test]
    fn a_saved_google_default_remains_readable_when_only_zero_was_declared() {
        use swage_core::{Effort, EffortCapability};
        let problems = problems_for_default_effort(
            crate::Protocol::Google,
            "gemini-2.5-flash",
            Effort::Minimal,
            Some(EffortCapability::Budget {
                min_tokens: 0,
                max_tokens: 0,
                can_disable: false,
            }),
        );
        assert!(problems.is_empty(), "{problems:?}");
    }

    #[test]
    fn off_only_accepts_only_an_off_default() {
        use swage_core::{Effort, EffortCapability};
        for level in Effort::ALL {
            let problems = problems_for_default_effort(
                crate::Protocol::Anthropic,
                "model",
                level,
                Some(EffortCapability::OffOnly),
            );
            assert_eq!(
                problems.is_empty(),
                level == Effort::Off,
                "{level}: {problems:?}"
            );
        }
    }

    #[test]
    fn a_default_effort_the_rows_own_effort_setting_contradicts_is_refused() {
        use swage_protocol::client::settings::{Effort, EffortCapability};
        let problems = problems_for_default_effort(
            crate::Protocol::OpenAi,
            "local-model",
            Effort::High,
            Some(EffortCapability::None),
        );
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(
            problems[0].field_path.as_deref(),
            Some("models.entries.m.default_effort")
        );
        let message = problems[0].to_string();
        assert!(message.contains("model 'm'"), "{message}");
        assert!(message.contains("remove the default effort"), "{message}");

        // A declared control the provider's requests cannot carry serves none.
        let budget = EffortCapability::Budget {
            min_tokens: 128,
            max_tokens: 4096,
            can_disable: true,
        };
        let problems = problems_for_default_effort(
            crate::Protocol::Anthropic,
            "claude-opus-4-5",
            Effort::High,
            Some(budget),
        );
        assert!(
            problems
                .iter()
                .any(|problem| problem.field_path.as_deref()
                    == Some("models.entries.m.default_effort")),
            "{problems:?}"
        );
    }

    /// With no effort setting of its own, a row's control is what its
    /// listing declares or its protocol documents, which change without the
    /// owner: a default effort over none is sent as none, never refused.
    #[test]
    fn a_default_effort_with_no_effort_setting_of_the_rows_own_is_not_refused() {
        use swage_protocol::client::settings::Effort;
        for (protocol, model) in [
            (crate::Protocol::Anthropic, "claude-haiku-4-5"),
            (crate::Protocol::Plugin, "any"),
            (crate::Protocol::OpenAi, "local-model"),
        ] {
            let problems = problems_for_default_effort(protocol, model, Effort::High, None);
            assert!(problems.is_empty(), "{model}: {problems:?}");
        }
    }

    #[test]
    fn a_default_effort_a_served_control_clamps_is_accepted() {
        use swage_protocol::client::settings::{Effort, EffortCapability};
        // Opus 4.5 is served low to high: max clamps, and is still sent.
        assert!(
            problems_for_default_effort(
                crate::Protocol::Anthropic,
                "claude-opus-4-5",
                Effort::Max,
                None
            )
            .is_empty()
        );
        // A model the adapter cannot vouch for is served what it declares.
        assert!(
            problems_for_default_effort(
                crate::Protocol::OpenAi,
                "local-reasoner",
                Effort::Medium,
                Some(EffortCapability::Levels {
                    levels: vec![Effort::Low, Effort::High],
                    can_disable: false,
                }),
            )
            .is_empty()
        );
    }

    /// A listing never decides whether a default effort is refused: not
    /// one that declares effort, one that stops declaring it, or one that
    /// says something unrelated beside the row's own contradiction.
    #[test]
    fn a_default_effort_is_judged_the_same_whatever_the_listing_says() {
        use swage_protocol::client::settings::Effort;
        let problems_with = |own: Option<swage_core::EffortCapability>,
                             listed: crate::ListedCapabilities| {
            let mut config = ResolvedConfig::default();
            config.models.default = "m".into();
            config.models.entries.insert(
                "m".into(),
                crate::ModelEndpointConfig {
                    provider_id: "p".into(),
                    model_id: "local-model".into(),
                    default_effort: Some(Effort::High),
                    capabilities: crate::ModelCapabilitiesConfig {
                        effort: own,
                        ..Default::default()
                    },
                    listed,
                    ..Default::default()
                },
            );
            config.providers.entries.insert(
                "p".into(),
                crate::ProviderEndpointConfig {
                    protocol: crate::Protocol::OpenAi,
                    base_url: Some("http://127.0.0.1:8080/v1".into()),
                    ..Default::default()
                },
            );
            validate_resolved_catalog_references(&config, Path::new("config.toml")).len()
        };
        let listings = [
            crate::ListedCapabilities::default(),
            crate::ListedCapabilities {
                name: Some("Local".into()),
                ..Default::default()
            },
            crate::ListedCapabilities {
                effort: Some(swage_core::EffortCapability::None),
                ..Default::default()
            },
        ];
        for listed in listings {
            assert_eq!(problems_with(None, listed.clone()), 0, "{listed:?}");
            assert_eq!(
                problems_with(Some(swage_core::EffortCapability::None), listed.clone()),
                1,
                "{listed:?}"
            );
        }
    }

    #[test]
    fn an_output_limit_of_zero_is_a_semantic_problem() {
        let mut config = ResolvedConfig::default();
        config.models.default = "m".into();
        config.models.entries.insert(
            "m".into(),
            crate::ModelEndpointConfig {
                provider_id: "p".into(),
                model_id: "m".into(),
                capabilities: crate::ModelCapabilitiesConfig {
                    output_limit: Some(0),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        config
            .providers
            .entries
            .insert("p".into(), crate::ProviderEndpointConfig::default());
        let problems = validate_resolved_catalog_references(&config, Path::new("config.toml"));
        assert!(
            problems.iter().any(|problem| {
                problem.field_path.as_deref() == Some("models.entries.m.capabilities.output_limit")
                    && problem.to_string().contains("zero tokens")
            }),
            "{problems:?}"
        );
    }
    #[test]
    fn an_old_server_that_names_no_server_is_refused() {
        let named = "[connections]\nold_servers = ['printer.example', 'printer.example:8443']";
        assert!(validate_toml_string(named, &path("config.toml")).is_empty());
        let unnamed = "[connections]\nold_servers = ['http://printer.example']";
        let problems = validate_toml_string(unnamed, &path("config.toml"));
        assert!(
            problems
                .iter()
                .any(|problem| problem.field_path.as_deref() == Some("connections.old_servers")),
            "{problems:?}"
        );
    }

    #[test]
    fn image_scheme_settings_refuse_bad_shapes_and_scheme_forms() {
        for body in [
            "[attachments]\naccepted_schemes = ['https', 'data']",
            "[attachments]\naccepted_schemes = ['HTTP', 'custom+v1.test-2']",
        ] {
            assert!(
                validate_toml_string(body, &path("config.toml")).is_empty(),
                "{body}"
            );
        }
        for body in [
            "[attachments]\naccepted_schemes = []",
            "[attachments]\naccepted_schemes = ['https:']",
            "[attachments]\naccepted_schemes = ['1http']",
            "[attachments]\naccepted_schemes = ['']",
            "[attachments]\naccepted_schemes = ['file/path']",
            "[attachments]\naccepted_schemes = [' http']",
            "[attachments]\naccepted_schemes = [42]",
            "[attachments]\naccepted_schemes = 'https'",
            "[attachments]\nunknown = ['https']",
        ] {
            let problems = validate_toml_string(body, &path("config.toml"));
            assert!(
                !problems.is_empty(),
                "invalid scheme settings accepted: {body}"
            );
            assert!(
                problems.iter().all(|p| p
                    .field_path
                    .as_deref()
                    .is_some_and(|field| field.starts_with("attachments"))),
                "{problems:?}"
            );
        }
    }

    #[test]
    fn a_switched_off_default_model_is_refused_by_name() {
        let config = crate::merge::resolve(
            parse_and_validate(
                "[providers]\ndefault = \"p\"\n[providers.entries.p]\nprotocol = \"openai\"\n\
                 [models]\ndefault = \"m\"\n[models.entries.m]\nprovider_id = \"p\"\n\
                 model_id = \"m\"\noffered = false\n",
                Path::new("config.toml"),
            )
            .unwrap(),
        );
        assert!(config.models.entries.is_empty());
        let problems = validate_resolved_catalog_references(&config, Path::new("config.toml"));
        assert!(
            problems
                .iter()
                .any(|problem| problem.to_string().contains("which is switched off")),
            "{problems:?}"
        );
    }

    fn light_work_catalogue(light: &str, light_row: &str) -> ResolvedConfig {
        crate::merge::resolve(
            parse_and_validate(
                &format!(
                    "[providers]\ndefault = \"p\"\n[providers.entries.p]\nprotocol = \"openai\"\n\
                     [models]\ndefault = \"m\"\nlight = \"{light}\"\n\
                     [models.entries.m]\nprovider_id = \"p\"\nmodel_id = \"m\"\n\
                     [models.entries.small]\nprovider_id = \"p\"\nmodel_id = \"small\"\n{light_row}"
                ),
                Path::new("config.toml"),
            )
            .unwrap(),
        )
    }

    #[test]
    fn a_light_work_model_names_an_offered_model_or_is_refused_by_name() {
        let offered = light_work_catalogue("small", "");
        assert_eq!(offered.models.light, "small");
        assert_eq!(offered.models.light_work_key("m"), "small");
        assert!(
            validate_resolved_catalog_references(&offered, Path::new("config.toml")).is_empty()
        );

        let switched_off = light_work_catalogue("small", "offered = false\n");
        let problems =
            validate_resolved_catalog_references(&switched_off, Path::new("config.toml"));
        assert!(
            problems.iter().any(|problem| {
                problem.field_path.as_deref() == Some("models.light")
                    && problem.to_string().contains("which is switched off")
            }),
            "{problems:?}"
        );
        // Light work is never refused for want of its model: it runs where
        // unmarked work would.
        assert_eq!(switched_off.models.light_work_key("m"), "m");

        let missing = light_work_catalogue("absent", "");
        let problems = validate_resolved_catalog_references(&missing, Path::new("config.toml"));
        assert!(
            problems.iter().any(|problem| {
                problem.field_path.as_deref() == Some("models.light")
                    && problem.to_string().contains("missing model entry 'absent'")
            }),
            "{problems:?}"
        );
    }
}
