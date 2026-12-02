use crate::error::{ConfigProblem, ConfigProblemKind};
use crate::merge::PartialConfig;
use crate::model::{HierarchyLevel, ResolvedConfig};
use std::path::Path;
use swage_protocol::client::settings::{AttachmentsConfig, JudgeConfig, SessionsConfig};
use swage_protocol::client::settings_section::{
    SettingsProblem, SettingsSection, SettingsSectionSchema,
};
use toml::{Table, Value};

pub use swage_protocol::client::settings::MAX_ARCHIVE_AFTER_DAYS;

/// The most identical failing calls `tools.max_identical_failures` may
/// permit within one unattended turn.
pub const MAX_IDENTICAL_FAILURES: i64 = 100;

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

/// Include the collected runtime sections alongside the standalone declarations.
macro_rules! declared_sections {
    ($($section:ty),+) => {
        &[
            $(&Declared::<$section>(std::marker::PhantomData),)+
            &Declared::<SessionsConfig>(std::marker::PhantomData),
            &Declared::<JudgeConfig>(std::marker::PhantomData),
            &Declared::<AttachmentsConfig>(std::marker::PhantomData),
        ]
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
/// declaration's semantics over the typed value.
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

/// The threshold's unit and count rule, shared by file loading and settings saves.
pub fn valid_compaction_threshold(unit: &str, count: i64) -> bool {
    matches!(unit, "messages" | "tokens") && count > 0
}

/// A diagnosis model may name either a catalogue entry or one of its aliases.
pub fn model_catalogue_contains(catalogue: &crate::model::ModelCatalogConfig, name: &str) -> bool {
    catalogue
        .entries
        .iter()
        .any(|(id, entry)| id == name || entry.aliases.iter().any(|alias| alias == name))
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
    "tools",
    "context",
    "pricing",
    "generation",
    "observability",
    "experimentation",
    "output",
    "hitl",
    "communication",
    "scheduling",
    "voice",
    "channels",
];

const SUPPORTED_SEARCH_PROVIDERS: &[&str] = &["searxng"];

/// Refuse search backends the web search tool cannot implement.
pub fn validate_search_provider_type(provider_type: &str) -> Result<(), String> {
    if SUPPORTED_SEARCH_PROVIDERS.contains(&provider_type) {
        Ok(())
    } else {
        Err(unsupported_search_provider_message(provider_type))
    }
}

/// Describe a refused search backend independently of configuration admission.
pub fn unsupported_search_provider_message(provider_type: &str) -> String {
    format!(
        "unsupported search provider '{provider_type}'; expected one of: {}",
        SUPPORTED_SEARCH_PROVIDERS.join(", ")
    )
}

/// Top-level scalar keys (i.e. fields that live above any [section] header).
/// These are recognised alongside `KNOWN_SECTIONS` during validation.
const KNOWN_TOP_LEVEL_SCALARS: &[(&str, &str)] = &[("dangerously_skip_permissions", "boolean")];

/// Valid field names for each known section.
fn known_fields_for(section: &str) -> &'static [&'static str] {
    match section {
        "server" => &["host", "port", "access"],
        "providers" => &["default", "entries"],
        "models" => &["default", "default_model_id", "entries"],
        "sandbox" => &[
            "enabled",
            "allow_degraded_execution",
            "network",
            "egress_hosts",
            "environment_passthrough",
        ],
        "logging" => &["level"],
        // Scalar tool settings plus flattened permission fields (allow, deny,
        // bundles, require_approval) which live at the [tools] level in TOML.
        "tools" => &[
            "max_identical_failures",
            "shell_timeout_secs",
            "python_execute",
            "max_output_bytes",
            "search",
            "browser",
            "allow",
            "deny",
            "bundles",
            "require_approval",
        ],
        "context" => &[
            "assembly",
            "alternatives",
            "timeout",
            "budget",
            "compaction_threshold",
            "diagnosis_reader_model",
            "diagnosis_synthesis_model",
        ],
        // pricing.models is a dynamic table of model-name → pricing entry;
        // field-level validation is skipped for the per-model sub-tables.
        "pricing" => &["models"],
        "generation" => &["presets"],
        "observability" => &["force_on"],
        // `locations` is a dynamic table of location-id → controls; nested
        // fields are validated by `validate_experimentation_locations_table`.
        "experimentation" => &["enabled", "locations"],
        "output" => &["schema", "max_retries"],
        "hitl" => &[
            "timeout",
            "timeout_policy",
            "tool_call",
            "location",
            "unsandboxed",
        ],
        // context_transfer is a dynamic sub-table — field-level validation
        // skipped for its contents, same as pricing.models.
        "communication" => &[
            "context_transfer",
            "message_ttl_secs",
            "expiry_interval_secs",
        ],
        "scheduling" => &["run_history_max_age_days", "run_history_max_per_schedule"],
        "voice" => &["transcription_model", "speech_model"],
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
        ("sandbox", "egress_hosts" | "environment_passthrough") => {
            ("array", matches!(value, Value::Array(_)))
        }
        ("logging", "level") => ("string", matches!(value, Value::String(_))),
        ("tools", "max_identical_failures") => ("integer", matches!(value, Value::Integer(_))),
        ("tools", "shell_timeout_secs") => ("integer", matches!(value, Value::Integer(_))),
        ("tools", "python_execute") => ("table", matches!(value, Value::Table(_))),
        ("tools", "max_output_bytes") => ("integer", matches!(value, Value::Integer(_))),
        ("tools", "search") => ("table", matches!(value, Value::Table(_))),
        ("tools", "browser") => ("table", matches!(value, Value::Table(_))),
        ("context", "assembly") => ("string", matches!(value, Value::String(_))),
        ("context", "alternatives") => ("array", matches!(value, Value::Array(_))),
        ("context", "timeout") => ("integer", matches!(value, Value::Integer(_))),
        ("context", "budget") => ("integer", matches!(value, Value::Integer(_))),
        ("context", "compaction_threshold") => ("table", matches!(value, Value::Table(_))),
        ("context", "diagnosis_reader_model" | "diagnosis_synthesis_model") => {
            ("string", matches!(value, Value::String(_)))
        }
        // pricing.models is a dynamic map — validate only that it is a table.
        ("pricing", "models") => ("table", matches!(value, Value::Table(_))),
        // generation.presets is a dynamic map of preset name → preset config.
        ("generation", "presets") => ("table", matches!(value, Value::Table(_))),
        ("observability", "force_on") => ("boolean", matches!(value, Value::Boolean(_))),
        ("experimentation", "enabled") => ("boolean", matches!(value, Value::Boolean(_))),
        ("experimentation", "locations") => ("table", matches!(value, Value::Table(_))),
        // [tools] permission fields — flat under [tools] in TOML
        ("tools", "allow") => ("array", matches!(value, Value::Array(_))),
        ("tools", "deny") => ("array", matches!(value, Value::Array(_))),
        ("tools", "bundles") => ("table", matches!(value, Value::Table(_))),
        ("tools", "require_approval") => ("array", matches!(value, Value::Array(_))),
        // [output] — schema validation settings
        ("output", "schema") => ("table", matches!(value, Value::Table(_))),
        ("output", "max_retries") => ("integer", matches!(value, Value::Integer(_))),
        // [hitl] — human-in-the-loop settings
        ("hitl", "timeout") => ("integer", matches!(value, Value::Integer(_))),
        ("hitl", "timeout_policy") => ("string", matches!(value, Value::String(_))),
        ("hitl", "tool_call" | "location" | "unsandboxed") => {
            ("table", matches!(value, Value::Table(_)))
        }
        // [communication] — inter-agent messaging settings
        ("communication", "context_transfer") => ("table", matches!(value, Value::Table(_))),
        ("communication", "message_ttl_secs") => ("integer", matches!(value, Value::Integer(_))),
        ("communication", "expiry_interval_secs") => {
            ("integer", matches!(value, Value::Integer(_)))
        }
        ("scheduling", "run_history_max_age_days") => {
            ("integer", matches!(value, Value::Integer(_)))
        }
        ("scheduling", "run_history_max_per_schedule") => {
            ("integer", matches!(value, Value::Integer(_)))
        }
        ("voice", "transcription_model" | "speech_model") => {
            ("string", matches!(value, Value::String(_)))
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
        ("tools", "search") => {
            if let Some(Value::String(provider_type)) = value.get("provider_type")
                && let Err(message) = validate_search_provider_type(provider_type)
            {
                problems.push(make_problem(
                    file_path,
                    Some(format!("{field_path}.provider_type")),
                    ConfigProblemKind::SemanticError { message },
                ));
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
        ("context", "timeout") => {
            if let Value::Integer(t) = value
                && *t < 1
            {
                problems.push(make_problem(
                    file_path,
                    Some(field_path.to_string()),
                    ConfigProblemKind::SemanticError {
                        message: format!("context.timeout must be a positive integer, got {t}"),
                    },
                ));
            }
        }
        ("context", "budget") => {
            if let Value::Integer(b) = value
                && *b < 1
            {
                problems.push(make_problem(
                    file_path,
                    Some(field_path.to_string()),
                    ConfigProblemKind::SemanticError {
                        message: format!("context.budget must be a positive integer, got {b}"),
                    },
                ));
            }
        }
        ("context", "compaction_threshold") => {
            // Exactly one of `messages` or `tokens`, a positive integer.
            let well_formed = matches!(
                value.as_table().map(|t| t.iter().collect::<Vec<_>>()).as_deref(),
                Some([(unit, Value::Integer(n))])
                    if valid_compaction_threshold(unit, *n)
            );
            if !well_formed {
                problems.push(make_problem(
                    file_path,
                    Some(field_path.to_string()),
                    ConfigProblemKind::SemanticError {
                        message: "context.compaction_threshold must be { messages = N } or \
                                  { tokens = N } with N a positive integer"
                            .to_string(),
                    },
                ));
            }
        }
        ("hitl", "timeout") => {
            if let Value::Integer(t) = value
                && *t < 1
            {
                problems.push(make_problem(
                    file_path,
                    Some(field_path.to_string()),
                    ConfigProblemKind::SemanticError {
                        message: format!("hitl.timeout must be a positive integer, got {t}"),
                    },
                ));
            }
        }
        ("hitl", "timeout_policy") => {
            if let Value::String(policy) = value {
                // The spellings the loader reads, exactly: it does not fold case.
                const VALID: &[&str] = &["reject", "interrupt"];
                if !VALID.contains(&policy.as_str()) {
                    problems.push(make_problem(
                        file_path,
                        Some(field_path.to_string()),
                        ConfigProblemKind::SemanticError {
                            message: format!(
                                "unknown timeout policy '{policy}'; expected one of: reject, interrupt"
                            ),
                        },
                    ));
                }
            }
        }
        ("tools", "max_identical_failures") => {
            if let Value::Integer(n) = value
                && !(1..=MAX_IDENTICAL_FAILURES).contains(n)
            {
                problems.push(make_problem(
                    file_path,
                    Some(field_path.to_string()),
                    ConfigProblemKind::SemanticError {
                        message: format!(
                            "tools.max_identical_failures must be between 1 and {MAX_IDENTICAL_FAILURES}, got {n}"
                        ),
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
        ("communication", "message_ttl_secs") => {
            if let Value::Integer(t) = value
                && *t < 1
            {
                problems.push(make_problem(
                    file_path,
                    Some(field_path.to_string()),
                    ConfigProblemKind::SemanticError {
                        message: format!(
                            "communication.message_ttl_secs must be a positive integer, got {t}"
                        ),
                    },
                ));
            }
        }
        ("communication", "expiry_interval_secs") => {
            if let Value::Integer(t) = value
                && *t < 1
            {
                problems.push(make_problem(
                    file_path,
                    Some(field_path.to_string()),
                    ConfigProblemKind::SemanticError {
                        message: format!(
                            "communication.expiry_interval_secs must be a positive integer, got {t}"
                        ),
                    },
                ));
            }
        }
        ("communication", "context_transfer") => {
            if let Value::Table(table) = value {
                problems.extend(validate_context_transfer_table(
                    table, file_path, field_path,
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
        ("voice", "transcription_model" | "speech_model") => {
            if let Value::String(model) = value
                && model.trim().is_empty()
            {
                problems.push(make_problem(
                    file_path,
                    Some(field_path.to_string()),
                    ConfigProblemKind::SemanticError {
                        message: format!(
                            "{field_path} must be a model id; omit it to leave the capability unavailable"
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
        ("hitl", "tool_call" | "location" | "unsandboxed") => {
            if let Value::Table(table) = value {
                problems.extend(validate_question_timer_table(table, file_path, field_path));
            }
        }
        ("tools", "python_execute") => {
            if let Value::Table(table) = value {
                problems.extend(validate_python_execute_table(table, file_path, field_path));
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

/// One kind of question's timer (`[hitl.location]`, say): the same two
/// fields as `[hitl]`, checked the same way.
fn validate_question_timer_table(
    table: &toml::map::Map<String, Value>,
    file_path: &Path,
    field_path: &str,
) -> Vec<ConfigProblem> {
    let mut problems = Vec::new();
    for (name, value) in table {
        let nested_path = format!("{field_path}.{name}");
        if !matches!(name.as_str(), "timeout" | "timeout_policy") {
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
        if let Some(problem) = check_field_type("hitl", name, value, file_path, &nested_path) {
            problems.push(problem);
            continue;
        }
        problems.extend(check_field_semantics(
            "hitl",
            name,
            value,
            file_path,
            &nested_path,
        ));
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

fn validate_context_transfer_table(
    table: &toml::map::Map<String, Value>,
    file_path: &Path,
    field_path: &str,
) -> Vec<ConfigProblem> {
    let mut problems = validate_context_transfer_policy(table, file_path, field_path, true);

    if let Some(Value::Table(targets)) = table.get("targets") {
        for (target, value) in targets {
            let target_path = format!("{field_path}.targets.{target}");
            match value {
                Value::Table(target_table) => {
                    problems.extend(validate_context_transfer_policy(
                        target_table,
                        file_path,
                        &target_path,
                        false,
                    ));
                }
                other => problems.push(make_problem(
                    file_path,
                    Some(target_path),
                    ConfigProblemKind::TypeError {
                        expected: "table".to_string(),
                        found: toml_type_name(other).to_string(),
                    },
                )),
            }
        }
    }

    problems
}

fn validate_context_transfer_policy(
    table: &toml::map::Map<String, Value>,
    file_path: &Path,
    field_path: &str,
    allow_targets: bool,
) -> Vec<ConfigProblem> {
    const POLICY_FIELDS: &[&str] = &["mode", "allowed_fields", "summary_budget"];
    const VALID_MODES: &[&str] = &["none", "explicit", "summary"];
    const VALID_FIELDS: &[&str] = &["system", "user", "assistant"];

    let mut problems = Vec::new();

    for (name, value) in table {
        let is_known_field =
            POLICY_FIELDS.contains(&name.as_str()) || allow_targets && name == "targets";
        if !is_known_field {
            problems.push(make_problem(
                file_path,
                Some(format!("{field_path}.{name}")),
                ConfigProblemKind::UnknownField {
                    section: field_path.to_string(),
                    name: name.clone(),
                },
            ));
        }

        match (name.as_str(), value) {
            ("mode", Value::String(mode)) if !VALID_MODES.contains(&mode.as_str()) => {
                problems.push(make_problem(
                    file_path,
                    Some(format!("{field_path}.mode")),
                    ConfigProblemKind::SemanticError {
                        message: format!(
                            "unknown context transfer mode '{mode}'; expected one of: none, explicit, summary"
                        ),
                    },
                ));
            }
            ("mode", Value::String(_)) => {}
            ("mode", other) => problems.push(make_problem(
                file_path,
                Some(format!("{field_path}.mode")),
                ConfigProblemKind::TypeError {
                    expected: "string".to_string(),
                    found: toml_type_name(other).to_string(),
                },
            )),
            ("allowed_fields", Value::Array(fields)) => {
                for (index, field) in fields.iter().enumerate() {
                    match field {
                        Value::String(field) if VALID_FIELDS.contains(&field.as_str()) => {}
                        Value::String(field) => problems.push(make_problem(
                            file_path,
                            Some(format!("{field_path}.allowed_fields[{index}]")),
                            ConfigProblemKind::SemanticError {
                                message: format!(
                                    "unknown context transfer field '{field}'; expected one of: system, user, assistant"
                                ),
                            },
                        )),
                        other => problems.push(make_problem(
                            file_path,
                            Some(format!("{field_path}.allowed_fields[{index}]")),
                            ConfigProblemKind::TypeError {
                                expected: "string".to_string(),
                                found: toml_type_name(other).to_string(),
                            },
                        )),
                    }
                }
            }
            ("allowed_fields", other) => problems.push(make_problem(
                file_path,
                Some(format!("{field_path}.allowed_fields")),
                ConfigProblemKind::TypeError {
                    expected: "array".to_string(),
                    found: toml_type_name(other).to_string(),
                },
            )),
            ("summary_budget", Value::Integer(raw)) if *raw < 1 => {
                problems.push(make_problem(
                    file_path,
                    Some(format!("{field_path}.summary_budget")),
                    ConfigProblemKind::SemanticError {
                        message: format!("summary_budget must be a positive integer, got {raw}"),
                    },
                ));
            }
            ("summary_budget", Value::Integer(_)) => {}
            ("summary_budget", other) => problems.push(make_problem(
                file_path,
                Some(format!("{field_path}.summary_budget")),
                ConfigProblemKind::TypeError {
                    expected: "integer".to_string(),
                    found: toml_type_name(other).to_string(),
                },
            )),
            ("targets", Value::Table(_)) if allow_targets => {}
            ("targets", other) if allow_targets => problems.push(make_problem(
                file_path,
                Some(format!("{field_path}.targets")),
                ConfigProblemKind::TypeError {
                    expected: "table".to_string(),
                    found: toml_type_name(other).to_string(),
                },
            )),
            _ => {}
        }
    }

    let mode = table.get("mode").and_then(Value::as_str).unwrap_or("none");

    if mode != "explicit"
        && let Some(Value::Array(fields)) = table.get("allowed_fields")
        && !fields.is_empty()
    {
        problems.push(make_problem(
            file_path,
            Some(format!("{field_path}.allowed_fields")),
            ConfigProblemKind::SemanticError {
                message: "allowed_fields is only valid when mode is explicit".to_string(),
            },
        ));
    }

    if mode != "summary" && table.contains_key("summary_budget") {
        problems.push(make_problem(
            file_path,
            Some(format!("{field_path}.summary_budget")),
            ConfigProblemKind::SemanticError {
                message: "summary_budget is only valid when mode is summary".to_string(),
            },
        ));
    }

    problems
}

fn validate_python_execute_table(
    table: &toml::map::Map<String, Value>,
    file_path: &Path,
    field_path: &str,
) -> Vec<ConfigProblem> {
    const KNOWN_FIELDS: &[&str] = &[
        "enabled",
        "timeout_secs",
        "startup_timeout_secs",
        "idle_ttl_secs",
        "warm_target",
        "max_workers",
        "runtime_policy",
        "runtime_path",
        "require_sandbox",
    ];

    let mut problems = Vec::new();

    for (name, value) in table {
        let nested_path = format!("{field_path}.{name}");
        if !KNOWN_FIELDS.contains(&name.as_str()) {
            problems.push(make_problem(
                file_path,
                Some(nested_path),
                ConfigProblemKind::UnknownField {
                    section: "tools.python_execute".to_string(),
                    name: name.clone(),
                },
            ));
            continue;
        }

        let type_ok = match name.as_str() {
            "enabled" | "require_sandbox" => matches!(value, Value::Boolean(_)),
            "timeout_secs" | "startup_timeout_secs" | "idle_ttl_secs" => {
                matches!(value, Value::Integer(_))
            }
            "warm_target" | "max_workers" => matches!(value, Value::Integer(_)),
            "runtime_policy" | "runtime_path" => matches!(value, Value::String(_)),
            _ => true,
        };

        if !type_ok {
            let expected = match name.as_str() {
                "enabled" | "require_sandbox" => "boolean",
                "runtime_policy" | "runtime_path" => "string",
                _ => "integer",
            };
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

        match (name.as_str(), value) {
            ("timeout_secs" | "startup_timeout_secs" | "idle_ttl_secs", Value::Integer(raw))
                if *raw < 1 =>
            {
                problems.push(make_problem(
                    file_path,
                    Some(nested_path),
                    ConfigProblemKind::SemanticError {
                        message: format!("{name} must be at least 1, got {raw}"),
                    },
                ));
            }
            ("warm_target" | "max_workers", Value::Integer(raw)) if *raw < 1 => {
                problems.push(make_problem(
                    file_path,
                    Some(nested_path),
                    ConfigProblemKind::SemanticError {
                        message: format!("{name} must be at least 1, got {raw}"),
                    },
                ));
            }
            ("runtime_policy", Value::String(policy))
                if policy.to_lowercase() != "bundled_then_system" =>
            {
                problems.push(make_problem(
                    file_path,
                    Some(nested_path),
                    ConfigProblemKind::SemanticError {
                        message: format!(
                            "unknown runtime_policy '{policy}'; expected bundled_then_system"
                        ),
                    },
                ));
            }
            _ => {}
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

    let Some(models) = table.get("models").and_then(Value::as_table) else {
        return problems;
    };
    let Some(default_model) = models.get("default").and_then(Value::as_str) else {
        return problems;
    };
    if default_model.is_empty() {
        return problems;
    }
    let Some(model_entries) = models.get("entries").and_then(Value::as_table) else {
        return problems;
    };

    let Some(default_model_entry) = model_entries.get(default_model) else {
        problems.push(make_problem(
            file_path,
            Some("models.default".to_string()),
            ConfigProblemKind::SemanticError {
                message: format!("models.default references missing model entry '{default_model}'"),
            },
        ));
        return problems;
    };

    if let Some(provider_id) = default_model_entry
        .as_table()
        .and_then(|entry| entry.get("provider_id"))
        .and_then(Value::as_str)
        && let Some(providers) = table.get("providers").and_then(Value::as_table)
        && let Some(provider_entries) = providers.get("entries").and_then(Value::as_table)
        && !provider_entries.contains_key(provider_id)
    {
        problems.push(make_problem(
            file_path,
            Some(format!("models.entries.{default_model}.provider_id")),
            ConfigProblemKind::SemanticError {
                message: format!(
                    "default model '{default_model}' references missing provider entry '{provider_id}'"
                ),
            },
        ));
    }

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

    // The built-in Codex app server is temporarily disabled: its adapter
    // cannot yet put Codex's command and file-change approval requests to
    // the operator, so under the default approval list a Codex session could
    // neither run commands nor edit files.
    let mut codex_provider_ids = config
        .providers
        .entries
        .iter()
        .filter(|(_, provider)| provider.protocol == crate::Protocol::Codex)
        .map(|(provider_id, _)| provider_id)
        .collect::<Vec<_>>();
    codex_provider_ids.sort();
    for provider_id in codex_provider_ids {
        problems.push(make_problem(
            file_path,
            Some(format!("providers.entries.{provider_id}.protocol")),
            ConfigProblemKind::SemanticError {
                message: format!(
                    "provider '{provider_id}' uses the built-in Codex app server, which is \
                     temporarily disabled while Swage cannot ask the operator to approve its \
                     commands and file changes; reach Codex models through an OpenAI-protocol \
                     provider instead"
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
        let adapter_named = provider
            .adapter
            .as_deref()
            .and_then(|adapter| adapter.split_once('/'))
            .is_some_and(|(plugin, name)| !plugin.is_empty() && !name.is_empty());
        if !adapter_named {
            problems.push(make_problem(
                file_path,
                Some(format!("providers.entries.{provider_id}.adapter")),
                ConfigProblemKind::SemanticError {
                    message: format!(
                        "provider '{provider_id}' is served by a plugin and names its adapter \
                         as '<plugin>/<provider>', the plugin's name and the provider it declares"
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

    for (model_id, model) in &config.models.entries {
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
            &config.context.diagnosis_reader_model,
        ),
        (
            "diagnosis_synthesis_model",
            &config.context.diagnosis_synthesis_model,
        ),
    ] {
        if let Some(model) = model
            && !model_catalogue_contains(&config.models, model)
        {
            problems.push(make_problem(
                file_path,
                Some(format!("context.{field}")),
                ConfigProblemKind::SemanticError {
                    message: format!(
                        "context.{field} references '{model}', which is neither a model entry nor an alias of one"
                    ),
                },
            ));
        }
    }

    if config.models.default.is_empty() && config.models.entries.is_empty() {
        return problems;
    }

    let Some(default_model) = config.models.entries.get(&config.models.default) else {
        problems.push(make_problem(
            file_path,
            Some("models.default".to_string()),
            ConfigProblemKind::SemanticError {
                message: format!(
                    "models.default references missing model entry '{}'",
                    config.models.default
                ),
            },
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

    problems.extend(validate_catalog_references(&table, file_path));

    problems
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
    let partial = toml::from_str(content).map_err(|e| {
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

const INSTALL_ONLY_SETTINGS: &[InstallOnlySetting] = &[InstallOnlySetting {
    field: "sandbox.environment_passthrough",
    why: "every command the gateway starts takes the same pass-through names, read when the gateway starts",
    is_set: |partial| {
        partial
            .sandbox
            .as_ref()
            .is_some_and(|sandbox| sandbox.environment_passthrough.is_some())
    },
}];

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
    fn search_provider_type_is_validated_at_load() {
        let unsupported =
            "[tools.search]\nprovider_type = \"brave\"\nbase_url = \"http://search.invalid\"";
        let problems = validate_toml_string(unsupported, &path("config.toml"));
        assert!(
            problems.iter().any(|problem| {
                problem.field_path.as_deref() == Some("tools.search.provider_type")
                    && matches!(&problem.kind, ConfigProblemKind::SemanticError { message }
                    if message.contains("brave") && message.contains("searxng"))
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
        let problems = validate_toml_string(toml, &path("config.toml"));

        assert!(
            problems.iter().any(|problem| {
                problem.field_path.as_deref() == Some("models.default")
                    && matches!(&problem.kind, ConfigProblemKind::SemanticError { .. })
            }),
            "missing default model entry should produce SemanticError, got: {problems:?}"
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
        let problems = validate_toml_string(toml, &path("config.toml"));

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
        let problems = validate_toml_string(toml, &path("config.toml"));

        assert!(
            problems.iter().any(|problem| {
                problem.field_path.as_deref()
                    == Some("communication.context_transfer.targets.reviewer.targets")
                    && matches!(&problem.kind, ConfigProblemKind::UnknownField { name, .. } if name == "targets")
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
        for raw in ["0", "101", "-1"] {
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
        let problems = validate_toml_string(
            "[hitl.location]\ntimeout = 0\ntimeout_policy = \"explode\"\nwait = 3",
            &path("config.toml"),
        );
        let at = |field: &str| {
            problems
                .iter()
                .any(|p| p.field_path.as_deref() == Some(field))
        };
        assert!(at("hitl.location.timeout"), "{problems:?}");
        assert!(at("hitl.location.timeout_policy"), "{problems:?}");
        assert!(at("hitl.location.wait"), "{problems:?}");
        assert!(
            validate_toml_string(
                "[hitl.unsandboxed]\ntimeout = 600\ntimeout_policy = \"interrupt\"",
                &path("config.toml"),
            )
            .is_empty()
        );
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
        assert!(parse_and_validate("[hitl.site]\ntimeout = 5", &path("config.toml")).is_err());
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
    fn a_layer_sets_only_what_the_running_consumer_reads_at_its_level() {
        // The delegation bound is read from a session's own scope layers;
        // the archive delay and the judge are read from the running gateway.
        for level in [HierarchyLevel::Topic, HierarchyLevel::Agent] {
            assert!(
                parse_and_validate_at_level(
                    "[sessions]\nmax_delegation_depth = 2\n",
                    &path("config.toml"),
                    &level,
                )
                .is_ok()
            );
            for (body, field) in [
                (
                    "[sessions]\narchive_after_days = 3\n",
                    "sessions.archive_after_days",
                ),
                ("[judge]\nmodel = \"haiku\"\n", "judge.model"),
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
    fn diagnosis_models_pass_the_loader_and_must_name_a_catalogue_entry() {
        let config = parse_and_validate(
            "[context]\ndiagnosis_reader_model = \"quick\"\ndiagnosis_synthesis_model = \"deep\"\n",
            &path("config.toml"),
        )
        .expect("the diagnosis models are known [context] fields");
        let context = config.context.expect("context");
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
        config.context.diagnosis_reader_model = Some("quick".into());
        config.context.diagnosis_synthesis_model = Some("deep".into());
        let problems = validate_resolved_catalog_references(&config, Path::new("config.toml"));
        let fields: Vec<_> = problems
            .iter()
            .filter_map(|problem| problem.field_path.as_deref())
            .collect();
        assert_eq!(
            fields,
            ["context.diagnosis_synthesis_model"],
            "an alias resolves; an unknown name does not: {problems:?}"
        );
    }

    #[test]
    fn a_codex_provider_is_refused() {
        let mut config = ResolvedConfig::default();
        config.providers.entries.insert(
            "codex".into(),
            crate::ProviderEndpointConfig {
                protocol: crate::Protocol::Codex,
                ..Default::default()
            },
        );
        config
            .providers
            .entries
            .insert("p".into(), crate::ProviderEndpointConfig::default());
        let problems = validate_resolved_catalog_references(&config, Path::new("config.toml"));
        let fields: Vec<_> = problems
            .iter()
            .filter_map(|problem| problem.field_path.as_deref())
            .collect();
        assert_eq!(fields, ["providers.entries.codex.protocol"], "{problems:?}");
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
                    reasoning_replay: false,
                    effort: Some(swage_protocol::client::settings::EffortCapability::Budget {
                        min_tokens: 100,
                        max_tokens: 10,
                        can_disable: false,
                    }),
                    output_limit: None,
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
}
