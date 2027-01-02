//! Runtime sections shared by the configuration cascade and Settings.
//! A section saves through general Settings unless it declares
//! `via scoped_security` after its panel. Scoped sections appear in the
//! control schema and retain the scope and clear semantics of the Security API.
//! A table shared by the two routes has one file and response member.
//! Its `scoped_security { ... }` fields belong to Security. A
//! `flatten { member: Group => GroupUpdate }` block exposes a group's fields
//! in the same table and delegates saves to its general update type. Finish
//! either declaration with `update Name / PartialName`. Shared section rules
//! can refer to the fields present in the general update.

mod display_settings;
#[cfg(test)]
mod example;
mod save;
mod tool_settings;
pub use display_settings::{
    BackgroundPattern, ContrastChoice, LinkUnderlineChoice, MessageModelLabels, MotionChoice,
    ReplyRendering, SpacingChoice, TextSizeChoice, TextSpacingChoice, ThemeChoice,
};
use save::{GeneralSettingsSave, declare_section};
pub use tool_settings::{
    BrowserScreenshotPolicy, BrowserToolConfig, MAX_IDENTICAL_FAILURES, PartialBrowserToolConfig,
    PartialPythonExecuteToolConfig, PartialSearchProviderConfig, PartialToolPermissionConfig,
    PartialToolPermissionUpdate, PythonExecuteToolConfig, PythonRuntimePolicy, SearchBackend,
    SearchProviderConfig, ToolPermissionConfig, ToolPermissionUpdate,
};

use super::settings::{
    ApprovalTimeoutPolicy, CompactionThresholdConfig, ContextTransferField, ContextTransferMode,
};
use super::settings_section::{SettingsField, SettingsFieldKind, SettingsProblem, SettingsSection};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use ts_rs::TS;

super::settings_section::settings_choice! {
    /// When Send or Enter gives a message to an agent already at work.
    #[derive(Copy, Default)]
    pub enum BusySend {
        #[default]
        Steer => "steer",
        Queue => "queue",
    }
}

macro_rules! runtime_settings {
    ($(
        $(#[$attr:meta])*
        section $table:ident in $panel:literal $(via $route:ident)? as $section:ident / $partial:ident $fields:tt
        $(flatten $group:tt)*
        $(problems($value:ident) $rules:block)?
        $(scoped_security $scoped:tt)? $(update $update:ident / $partial_update:ident)?
    )+) => {
        $(
            declare_section! {
                $(#[$attr])*
                #[schemars(extend(
                    "x-settings-panel" = $panel,
                    "x-settings-save-route" = runtime_settings!(@route $($route)?)
                ))]
                section $table $(via $route)? as $section / $partial $fields
                $(flatten $group)*
                $(problems($value) $rules)?
                $(scoped_security $scoped)? $(update $update / $partial_update)?
            }
        )+

        // Flattened into both the running configuration and the Settings response.
        #[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
        pub struct RuntimeSettings {
            #[serde(default)]
            #[ts(optional, as = "Option<_>")]
            #[schemars(extend("x-settings-panel" = "none", "x-settings-save-route" = "general"))]
            pub busy_send: BusySend,
            $(pub $table: $section,)+
        }

        /// The settings supplied by one configuration file.
        #[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
        pub struct PartialRuntimeSettings {
            pub busy_send: Option<BusySend>,
            $(pub $table: Option<$partial>,)+
        }

        impl From<RuntimeSettings> for PartialRuntimeSettings {
            fn from(settings: RuntimeSettings) -> Self {
                Self {
                    busy_send: Some(settings.busy_send),
                    $($table: Some(settings.$table.into()),)+
                }
            }
        }

        impl PartialRuntimeSettings {
            pub fn overlay(self, child: Self) -> Self {
                Self {
                    busy_send: child.busy_send.or(self.busy_send),
                    $($table: match (self.$table, child.$table) {
                        (Some(base), Some(child)) => Some(base.overlay(child)),
                        (base, child) => child.or(base),
                    },)+
                }
            }

            pub fn resolve(self) -> RuntimeSettings {
                RuntimeSettings {
                    busy_send: self.busy_send.unwrap_or_default(),
                    $($table: self.$table.unwrap_or_default().resolve(),)+
                }
            }

            /// Write into this file's tables the change of the running
            /// settings from `before` to `after`: each setting the two hold
            /// differently, and no other. What the file says of any other
            /// setting stays as it is, a value written there by hand and
            /// not yet loaded included.
            pub fn write_changes(&mut self, before: &RuntimeSettings, after: &RuntimeSettings) {
                if before.busy_send != after.busy_send {
                    self.busy_send = Some(after.busy_send);
                }
                $(if before.$table != after.$table {
                    self.$table
                        .get_or_insert_with(Default::default)
                        .write_changes(&before.$table, &after.$table);
                })+
            }
        }

        impl RuntimeSettings {
            /// What every section refuses, each named `section.field`.
            pub fn problems(&self) -> Vec<SettingsProblem> {
                let mut problems = Vec::new();
                $(problems.extend(
                    SettingsSection::problems(&self.$table)
                        .into_iter()
                        .map(|problem| problem.under(stringify!($table))),
                );)+
                problems
            }
        }

        /// Supply the declared section types to the configuration file walker.
        #[macro_export]
        macro_rules! with_runtime_settings_sections {
            ($visit:ident) => {
                $visit!($($crate::client::runtime_settings::$section),+)
            };
        }

        runtime_settings!(@admit [] $(($table $section $($route)? $(update $update)?))+);
    };

    (@route) => { "general" };
    (@route scoped_security) => { "scoped_security" };

    // Only general sections become members of the closed save request.
    (@admit [$($general:tt)*] ($table:ident $section:ident scoped_security) $($rest:tt)*) => {
        runtime_settings!(@admit [$($general)*] $($rest)*);
    };
    (@admit [$($general:tt)*] ($table:ident $section:ident update $update:ident) $($rest:tt)*) => {
        runtime_settings!(@admit [$($general)* ($table $section $update)] $($rest)*);
    };
    (@admit [$($general:tt)*] ($table:ident $section:ident) $($rest:tt)*) => {
        runtime_settings!(@admit [$($general)* ($table $section $section)] $($rest)*);
    };
    (@admit [$(($table:ident $section:ident $accepted:ident))*]) => {
        // Flattened into the install-wide save envelope.
        #[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema, TS)]
        #[serde(deny_unknown_fields)]
        #[ts(optional_fields = nullable)]
        pub struct RuntimeSettingsUpdate {
            #[schemars(default)]
            pub busy_send: Option<BusySend>,
            $(
                #[schemars(default)]
                pub $table: Option<$accepted>,
            )*
        }

        impl RuntimeSettingsUpdate {
            pub fn problems(&self) -> Vec<String> {
                let mut problems = Vec::new();
                $(if let Some(section) = &self.$table {
                    problems.extend(section.problems().into_iter().map(|problem|
                        format!("{}.{}: {}", stringify!($table), problem.field, problem.message)));
                })*
                problems
            }

            pub fn apply(self, running: &mut RuntimeSettings) {
                if let Some(value) = self.busy_send {
                    running.busy_send = value;
                }
                $(if let Some(value) = self.$table {
                    value.apply(&mut running.$table);
                })*
            }
        }
    };
}

/// The running value a general Settings save can carry. A top-level choice
/// is taken whole. Tables leave out the fields saved through Security.
pub fn general_save_value(running: &serde_json::Value, name: &str) -> Option<serde_json::Value> {
    let fields = general_save_fields().get(name)?;
    let value = running.get(name)?;
    Some(match value {
        serde_json::Value::Object(table) => serde_json::Value::Object(
            fields
                .iter()
                .filter_map(|key| table.get(key).map(|v| (key.clone(), v.clone())))
                .collect(),
        ),
        choice => choice.clone(),
    })
}

/// The fields of each runtime section that a general Settings save
/// carries, by section: what [`RuntimeSettingsUpdate`] accepts of the
/// running section. A section saved only through Security has none, and a
/// field Security saves is left out of its section. The browser's Settings
/// page reads the same declaration (`settings-controls.ts`).
pub fn general_save_fields()
-> &'static std::collections::BTreeMap<String, std::collections::BTreeSet<String>> {
    static FIELDS: std::sync::LazyLock<
        std::collections::BTreeMap<String, std::collections::BTreeSet<String>>,
    > = std::sync::LazyLock::new(|| {
        let schema = schemars::generate::SchemaSettings::draft2020_12()
            .with(|settings| settings.inline_subschemas = true)
            .into_generator()
            .into_root_schema_for::<RuntimeSettings>()
            .to_value();
        let general = |definition: &serde_json::Value| {
            definition
                .get("x-settings-save-route")
                .is_none_or(|route| route == "general")
        };
        schema["properties"]
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(_, section)| general(section))
            .map(|(name, section)| {
                let fields = section["properties"]
                    .as_object()
                    .into_iter()
                    .flatten()
                    .filter(|(_, field)| general(field))
                    .map(|(field, _)| field.clone())
                    .collect();
                (name.clone(), fields)
            })
            .collect()
    });
    &FIELDS
}

/// The path, section by section, of each setting that lets the gateway act
/// on its own host past what holds a turn back: a field marked
/// `x-settings-host-reach` in its section, such as a program the gateway
/// runs outside any turn's sandbox (the Python interpreter, the browser
/// executable) or the hosts its browser may reach past the checks that
/// keep it off private and loopback addresses.
pub fn host_reach_fields() -> &'static [Vec<String>] {
    static FIELDS: std::sync::LazyLock<Vec<Vec<String>>> =
        std::sync::LazyLock::new(|| fields_marked("x-settings-host-reach"));
    &FIELDS
}

/// The path, section by section, of each setting that holds a network
/// address, marked `x-settings-address` in its section, such as the web
/// search backend's endpoint. An address can carry a key in its user,
/// password, path or query.
pub fn address_fields() -> &'static [Vec<String>] {
    static FIELDS: std::sync::LazyLock<Vec<Vec<String>>> =
        std::sync::LazyLock::new(|| fields_marked("x-settings-address"));
    &FIELDS
}

/// The path of each runtime setting whose schema carries `marker`, in
/// path order.
fn fields_marked(marker: &str) -> Vec<Vec<String>> {
    fn walk(
        schema: &serde_json::Value,
        marker: &str,
        path: &mut Vec<String>,
        found: &mut Vec<Vec<String>>,
    ) {
        if schema.get(marker) == Some(&serde_json::Value::Bool(true)) {
            found.push(path.clone());
        }
        for (name, property) in schema["properties"].as_object().into_iter().flatten() {
            path.push(name.clone());
            walk(property, marker, path, found);
            path.pop();
        }
    }
    let schema = schemars::generate::SchemaSettings::draft2020_12()
        .with(|settings| settings.inline_subschemas = true)
        .into_generator()
        .into_root_schema_for::<RuntimeSettings>()
        .to_value();
    let mut found = Vec::new();
    walk(&schema, marker, &mut Vec::new(), &mut found);
    // The schema's property order depends on how serde_json was built, so
    // the order found means nothing.
    found.sort();
    found
}

/// The longest idle wait before a memory curation pass, in minutes: a week.
pub const MAX_CURATOR_IDLE_MINUTES: u64 = 10_080;

/// The longest archive delay a session list may be set to, in days.
pub const MAX_ARCHIVE_AFTER_DAYS: u64 = 3650;

/// A URI scheme as an image reference names it, without its colon: a letter,
/// then letters, digits, `+`, `-` or `.`. The browser checks each entry
/// against this pattern; [`is_uri_scheme`] is the same rule for the gateway.
pub const ACCEPTED_SCHEME_PATTERN: &str = "^[A-Za-z][A-Za-z0-9+.-]*$";

/// Whether `scheme` matches [`ACCEPTED_SCHEME_PATTERN`].
pub fn is_uri_scheme(scheme: &str) -> bool {
    let mut bytes = scheme.bytes();
    bytes.next().is_some_and(|byte| byte.is_ascii_alphabetic())
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.'))
}

/// A server as [`ConnectionsConfig::old_servers`] names one: a host name or
/// address, with its port where that is not 443. An `https://` before it and a
/// `/` after it are passed over, so the start of an address can be pasted. The
/// browser checks each entry against this pattern; [`old_server`] is the rule
/// for the gateway, which also refuses a port no server can have.
pub const OLD_SERVER_PATTERN: &str =
    r"^(https://)?([A-Za-z0-9._-]+|\[[0-9A-Fa-f:.]+\])(:[0-9]{1,5})?/?$";

/// The host and port `entry` names, where it is one
/// [`OLD_SERVER_PATTERN`] describes.
pub fn old_server(entry: &str) -> Option<(&str, u16)> {
    const HTTPS_PORT: u16 = 443;
    let entry = entry.strip_prefix("https://").unwrap_or(entry);
    let entry = entry.strip_suffix('/').unwrap_or(entry);
    let (host, port, allowed): (_, _, fn(u8) -> bool) =
        if let Some(address) = entry.strip_prefix('[') {
            let (host, port) = address.split_once(']')?;
            (host, port, |byte| {
                byte.is_ascii_hexdigit() || matches!(byte, b':' | b'.')
            })
        } else {
            let (host, port) = entry.split_at(entry.find(':').unwrap_or(entry.len()));
            (host, port, |byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-')
            })
        };
    let port = match port.strip_prefix(':') {
        None if port.is_empty() => HTTPS_PORT,
        Some(port) if port.bytes().all(|byte| byte.is_ascii_digit()) => {
            port.parse().ok().filter(|port| *port != 0)?
        }
        _ => return None,
    };
    (!host.is_empty() && host.bytes().all(allowed)).then_some((host, port))
}

/// A compaction threshold is one table (`{ messages = N }` or
/// `{ tokens = N }`): a layer that sets it replaces it whole.
impl SettingsField for CompactionThresholdConfig {
    const KIND: SettingsFieldKind = SettingsFieldKind::Table;
    type Layer = Self;
    fn into_layer(self) -> Self {
        self
    }
    fn resolve(layer: Self, _: Self) -> Self {
        layer
    }
}

/// A starting value for an explicit override. The unset setting follows the model.
impl Default for CompactionThresholdConfig {
    fn default() -> Self {
        Self::Messages(100)
    }
}

crate::settings_section! {
    /// What one model's tokens cost.
    section "pricing.models" as ModelPricing / PartialModelPricing {
        /// Price of a million input tokens, in microcents.
        #[ts(type = "number")]
        input_price_per_mtok: i64 = 0 => {
            label: "Input price per million tokens",
            levels: [Global],
            at_least: 0,
        },
        /// Price of a million output tokens, in microcents.
        #[ts(type = "number")]
        output_price_per_mtok: i64 = 0 => {
            label: "Output price per million tokens",
            levels: [Global],
            at_least: 0,
        },
        /// Price of a million input tokens the provider read from its prompt cache, in microcents. Left out, input the cache served is priced as any other input.
        #[ts(as = "Option<i32>")]
        cache_read_price_per_mtok: Option<i64> = None => {
            label: "Cached input price per million tokens",
            levels: [Global],
            at_least: 0,
        },
        /// Price of a million input tokens the provider wrote to its prompt cache, in microcents. Left out, input written to the cache is priced as any other input.
        #[ts(as = "Option<i32>")]
        cache_write_price_per_mtok: Option<i64> = None => {
            label: "Cache write price per million tokens",
            levels: [Global],
            at_least: 0,
        },
        /// Price of a million input tokens the provider wrote to its prompt cache for the longer of the two lifetimes it sells, in microcents. Left out, such a write is priced as any other write to the cache.
        #[ts(as = "Option<i32>")]
        cache_write_long_price_per_mtok: Option<i64> = None => {
            label: "Longer cache write price per million tokens",
            levels: [Global],
            at_least: 0,
        },
    }
}

crate::settings_section! {
    /// One kind of question's timer. A field left out is taken from the
    /// timer for every kind.
    section "hitl.kind" as QuestionTimerConfig / PartialQuestionTimerConfig {
        /// Seconds this kind of question waits before its policy applies.
        #[ts(as = "Option<u32>")]
        timeout: Option<u64> = None => {
            label: "Timeout",
            levels: [Global, Topic, Agent],
            at_least: 1,
            unit: "seconds",
        },
        /// What a timer that runs out does to the turn, for this kind.
        timeout_policy: Option<ApprovalTimeoutPolicy> = None => {
            label: "Timeout policy",
            levels: [Global, Topic, Agent],
        },
    }
}

crate::settings_section! {
    /// The context transfer policy for one target agent. A field left out
    /// is taken from the policy for every target.
    section "communication.context_transfer.targets" as ContextTransferTargetConfig / PartialContextTransferTargetConfig {
        /// How much of the sender's context reaches this target.
        mode: Option<ContextTransferMode> = None,
        /// For explicit transfer: which kinds of message reach this target.
        allowed_fields: Option<Vec<ContextTransferField>> = None,
        /// For summary transfer: the length the summary is asked to keep to, in tokens.
        summary_budget: Option<u32> = None,
    }
}

crate::settings_section! {
    /// How much of a delegating agent's context reaches the agent it
    /// delegates to, with overrides for particular targets.
    section "communication.context_transfer" as ContextTransferConfig / PartialContextTransferConfig {
        /// How much of the sender's context is forwarded: none, the message kinds in `allowed_fields`, or a summary.
        mode: ContextTransferMode = ContextTransferMode::None,
        /// For explicit transfer: which kinds of message are forwarded.
        allowed_fields: Vec<ContextTransferField> = Vec::new(),
        /// For summary transfer: the length the summary is asked to keep to,
        /// in tokens. The summariser is told it as a word count; nothing cuts
        /// a summary that runs over.
        summary_budget: Option<u32> = None,
        /// Policies for particular target agents, by agent id.
        targets: HashMap<String, ContextTransferTargetConfig> = HashMap::new(),
    }
    problems(section) {
        let mut problems = transfer_policy_problems(
            &section.mode,
            &section.allowed_fields,
            section.summary_budget,
        );
        for (name, target) in &section.targets {
            let mode = target.mode.as_ref().unwrap_or(&section.mode);
            let fields = target.allowed_fields.as_deref().unwrap_or(&[]);
            problems.extend(
                transfer_policy_problems(mode, fields, target.summary_budget)
                    .into_iter()
                    .map(|problem| problem.under(name).under("targets")),
            );
        }
        problems
    }
}

/// A transfer policy's fields must suit its mode: message kinds only for
/// explicit transfer, a summary length (of at least one token) only for a
/// summary.
fn transfer_policy_problems(
    mode: &ContextTransferMode,
    allowed_fields: &[ContextTransferField],
    summary_budget: Option<u32>,
) -> Vec<SettingsProblem> {
    let mut problems = Vec::new();
    if *mode != ContextTransferMode::Explicit && !allowed_fields.is_empty() {
        problems.push(SettingsProblem {
            field: "allowed_fields".into(),
            message: "allowed_fields is only valid when mode is explicit".into(),
        });
    }
    match summary_budget {
        Some(_) if *mode != ContextTransferMode::Summary => problems.push(SettingsProblem {
            field: "summary_budget".into(),
            message: "summary_budget is only valid when mode is summary".into(),
        }),
        Some(0) => problems.push(SettingsProblem {
            field: "summary_budget".into(),
            message: "summary_budget must be a positive integer".into(),
        }),
        _ => {}
    }
    problems
}

impl ContextTransferConfig {
    /// The policy a delegation to `target` follows: the target's own fields,
    /// each falling back to the policy for every target.
    pub fn policy_for(
        &self,
        target: &str,
    ) -> (&ContextTransferMode, &[ContextTransferField], Option<u32>) {
        match self.targets.get(target) {
            Some(policy) => (
                policy.mode.as_ref().unwrap_or(&self.mode),
                policy
                    .allowed_fields
                    .as_deref()
                    .unwrap_or(&self.allowed_fields),
                policy.summary_budget.or(self.summary_budget),
            ),
            None => (&self.mode, &self.allowed_fields, self.summary_budget),
        }
    }
}

/// How much of a call's input its provider's prompt cache served and wrote,
/// as the provider reported it: counts within the call's input tokens.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CachedInput {
    /// Input tokens read from the cache.
    pub read: u32,
    /// Input tokens written to the cache.
    pub written: u32,
    /// Of `written`, those kept for the longer of the provider's two
    /// lifetimes.
    pub written_for_longer: u32,
}

impl CachedInput {
    /// The cache counts of `usage`, a count the provider did not report
    /// taken as none.
    #[must_use]
    pub fn of(usage: &crate::provider::TokenUsage) -> Self {
        Self {
            read: usage.cache_read_input_tokens.unwrap_or(0),
            written: usage.cache_write_input_tokens.unwrap_or(0),
            written_for_longer: usage.cache_write_long_input_tokens.unwrap_or(0),
        }
    }

    /// `other` added to these counts.
    pub fn add(&mut self, other: Self) {
        self.read = self.read.saturating_add(other.read);
        self.written = self.written.saturating_add(other.written);
        self.written_for_longer = self
            .written_for_longer
            .saturating_add(other.written_for_longer);
    }
}

impl PricingConfig {
    /// Price only when every possible split of the reported input
    /// between ordinary, read, short and long tokens costs the same.
    pub fn reported_cost(&self, model: &str, usage: &crate::provider::TokenUsage) -> Option<i64> {
        let prices = self.models.get(model)?;
        let input = usage.input_tokens?;
        let output = usage.output_tokens?;
        let ordinary = prices.input_price_per_mtok;
        let read = prices.cache_read_price_per_mtok.unwrap_or(ordinary);
        let write = prices.cache_write_price_per_mtok.unwrap_or(ordinary);
        let long = prices.cache_write_long_price_per_mtok.unwrap_or(write);

        // Even without a total write count, each reported long write
        // accounts for one written token.
        let mut cached = CachedInput::of(usage);
        if usage.cache_write_input_tokens.is_none() {
            cached.written = cached.written_for_longer;
        }
        let remaining = input
            .checked_sub(cached.read)?
            .checked_sub(cached.written)?;
        if cached.written_for_longer > cached.written
            || (remaining > 0 && usage.cache_read_input_tokens.is_none() && read != ordinary)
            || (remaining > 0 && usage.cache_write_input_tokens.is_none() && write != ordinary)
            || (usage.cache_write_long_input_tokens.is_none()
                && long != write
                && (cached.written > 0
                    || (remaining > 0 && usage.cache_write_input_tokens.is_none())))
        {
            return None;
        }
        self.compute_cost_with_cache(model, input, output, cached)
    }

    /// The cost of a call in microcents, none of its input cached, or
    /// `None` for a model with no price.
    pub fn compute_cost(&self, model: &str, input_tokens: u32, output_tokens: u32) -> Option<i64> {
        self.compute_cost_with_cache(model, input_tokens, output_tokens, CachedInput::default())
    }

    /// The cost of a call in microcents, or `None` for a model with no
    /// price. `input_tokens` is everything the model read. Of it, what the
    /// provider's prompt cache served and what was written to the cache
    /// are priced at the model's cache prices where it has them, and as
    /// any other input where it has not. Cache counts beyond the input
    /// they are part of are counted no further than it.
    pub fn compute_cost_with_cache(
        &self,
        model: &str,
        input_tokens: u32,
        output_tokens: u32,
        cached: CachedInput,
    ) -> Option<i64> {
        let pricing = self.models.get(model)?;
        let input_price = pricing.input_price_per_mtok;
        let read_price = pricing.cache_read_price_per_mtok.unwrap_or(input_price);
        let write_price = pricing.cache_write_price_per_mtok.unwrap_or(input_price);
        let longer_write_price = pricing
            .cache_write_long_price_per_mtok
            .unwrap_or(write_price);
        let read = cached.read.min(input_tokens);
        let written = cached.written.min(input_tokens - read);
        let written_for_longer = cached.written_for_longer.min(written);
        let uncached = input_tokens - read - written;
        let input_cost = i64::from(uncached) * input_price
            + i64::from(read) * read_price
            + i64::from(written - written_for_longer) * write_price
            + i64::from(written_for_longer) * longer_write_price;
        Some(
            input_cost / 1_000_000
                + i64::from(output_tokens) * pricing.output_price_per_mtok / 1_000_000,
        )
    }
}

runtime_settings! {
    /// Memory curation for attended conversations.
    section memory in "automation" as MemoryConfig / PartialMemoryConfig {
        /// Whether the curator reads conversations you are in into your memory once they go quiet. Off stops every pass it would run unasked; an instruction you give it in Settings still runs.
        curator: bool = true => {
            label: "Memory curator",
            levels: [Global],
            input_label: "Curate memory from idle conversations",
        },
        /// Minutes a conversation you are in must have been idle before the curator reads what was said into your memory.
        #[ts(type = "number")]
        curator_idle_minutes: u64 = 10 => {
            label: "Memory curation",
            levels: [Global],
            range: (1, MAX_CURATOR_IDLE_MINUTES),
            input_label: "Curate memory after idle minutes",
            quantity: "Memory curation idle minutes",
        },
    }

    /// Admission policy for image references submitted with a turn.
    section attachments in "automation" as AttachmentsConfig / PartialAttachmentsConfig {
        /// The URI schemes an image reference may arrive under, each without its colon. Defaults: https and data. Saved changes apply to new turns; provider restrictions still apply.
        #[schemars(length(min = 1), inner(regex(pattern = ACCEPTED_SCHEME_PATTERN)))]
        accepted_schemes: Vec<String> = vec!["https".into(), "data".into()] => {
            label: "Image reference schemes",
            levels: [Global, Topic, Agent],
            offers: ImageReferenceScheme,
            input_label: "Accepted image reference schemes",
            item_rule: "a letter followed by letters, digits, +, - or . (without a colon)",
        },
    }
    problems(section) {
        let mut problems = Vec::new();
        if section.accepted_schemes.is_empty() {
            problems.push(SettingsProblem {
                field: "accepted_schemes".into(),
                message: "at least one image reference scheme is required".into(),
            });
        }
        for scheme in &section.accepted_schemes {
            if !is_uri_scheme(scheme) {
                problems.push(SettingsProblem {
                    field: "accepted_schemes".into(),
                    message: format!("invalid URI scheme `{scheme}`: use a letter followed by letters, digits, +, - or . (without a colon)"),
                });
            }
        }
        problems
    }

    /// A password store of the person's own that keeps the logins they store
    /// from then on, in place of Swage's. The gateway runs these commands on
    /// its host as the person, each with the id of the store's entry in
    /// `SWAGE_LOGIN_ID` and the login's name in `SWAGE_LOGIN_NAME`. A login
    /// that is replaced gets a new entry, with an id of its own.
    section logins in "automation" as LoginsConfig / PartialLoginsConfig {
        /// A shell command that saves a login in your own password store. It runs on the machine Swage runs on, outside the sandbox, and is given the login on its standard input, with SWAGE_LOGIN_ID identifying the entry to save it in and SWAGE_LOGIN_NAME saying what it is called. File it under SWAGE_LOGIN_ID, in all three commands. Replacing a login saves it in a new entry, with a new id, and then removes the old one, so a failed save never costs you the login you had. If your commands file a login under its name instead, Swage cannot replace it there, and saves a new one only where it can tell that nothing would be written over. Leave all three commands empty to have Swage keep logins itself. Logins you have already stored stay where they are.
        #[schemars(extend("x-settings-host-reach" = true))]
        save_command: String = String::new() => {
            label: "Command that saves a login",
            levels: [Global],
            input_label: "Save a login with",
        },
        /// A shell command that prints a login your own password store keeps, from the entry SWAGE_LOGIN_ID identifies. It runs each time the login is used, and before one is saved, to check that nothing would be written over. Where there is no such entry it must succeed and print nothing, unless all three commands use SWAGE_LOGIN_ID, when it may fail as well: a locked store fails too, and Swage cannot tell the two apart.
        #[schemars(extend("x-settings-host-reach" = true))]
        read_command: String = String::new() => {
            label: "Command that reads a login",
            levels: [Global],
            input_label: "Read a login with",
        },
        /// A shell command that removes the entry SWAGE_LOGIN_ID identifies from your own password store.
        #[schemars(extend("x-settings-host-reach" = true))]
        remove_command: String = String::new() => {
            label: "Command that removes a login",
            levels: [Global],
            input_label: "Remove a login with",
        },
    }
    problems(section) {
        let commands = [
            ("save_command", &section.save_command),
            ("read_command", &section.read_command),
            ("remove_command", &section.remove_command),
        ];
        if commands.iter().all(|(_, command)| command.trim().is_empty()) {
            return Vec::new();
        }
        commands
            .into_iter()
            .filter(|(_, command)| command.trim().is_empty())
            .map(|(field, _)| SettingsProblem {
                field: field.into(),
                message: "your own password store needs all three commands, to save, read and remove a login; leave all three empty to have Swage keep logins".into(),
            })
            .collect()
    }

    /// The connections Swage opens to other servers.
    section connections in "automation" as ConnectionsConfig / PartialConnectionsConfig {
        /// Servers to connect to even though their encryption is too old for any current operating system, one per line, such as printer.example or printer.example:8443. Most old servers, including those with only TLS 1.0 or 1.1, need no line here: add one when an error says that Swage refused it as too old. Someone on the network between could read or change what is sent to a server named here, passwords and keys included. A server's certificate is still checked. Remove a line to stop connecting to that server.
        #[schemars(inner(regex(pattern = OLD_SERVER_PATTERN)))]
        old_servers: Vec<String> = Vec::new() => {
            label: "Old servers",
            levels: [Global],
            input_label: "Old servers",
            item_rule: "a server's name or address, with a colon and its port where that is not 443",
        },
    }
    problems(section) {
        section
            .old_servers
            .iter()
            .filter(|entry| old_server(entry).is_none())
            .map(|entry| SettingsProblem {
                field: "old_servers".into(),
                message: format!("`{entry}` names no server: use its name or address, with a colon and its port where that is not 443, such as printer.example:8443"),
            })
            .collect()
    }

    /// Model routes for voice, served by the voice provider's endpoint. An
    /// unset id leaves that capability unavailable; voice never falls back to
    /// the default chat model.
    section voice in "voice" as VoiceConfig / PartialVoiceConfig {
        /// The provider, by id, whose audio API serves speech-to-text and
        /// text-to-speech. Unset, the one provider that serves audio does,
        /// and with several none does until one is chosen.
        provider: Option<String> = None => {
            label: "Voice provider",
            levels: [Global],
            offers: VoiceProvider,
            input_label: "Voice provider",
        },
        /// Model id sent with speech-to-text requests, such as whisper-1.
        transcription_model: Option<String> = None => {
            label: "Transcription model",
            levels: [Global],
            offers: VoiceModel,
            input_label: "Transcription model",
        },
        /// Model id sent with text-to-speech requests, such as tts-1.
        speech_model: Option<String> = None => {
            label: "Speech model",
            levels: [Global],
            offers: VoiceModel,
            input_label: "Speech model",
        },
    }
    problems(section) {
        let blank_provider = section
            .provider
            .as_deref()
            .is_some_and(|provider| provider.trim().is_empty())
            .then(|| SettingsProblem {
                field: "provider".into(),
                message: "a provider id must not be blank; leave it unset for the one provider that serves audio".into(),
            });
        [("transcription_model", &section.transcription_model), ("speech_model", &section.speech_model)]
            .into_iter()
            .filter(|(_, model)| model.as_deref().is_some_and(|model| model.trim().is_empty()))
            .map(|(field, _)| SettingsProblem {
                field: field.into(),
                message: "a model id must not be blank; leave it unset to turn the capability off".into(),
            })
            .chain(blank_provider)
            .collect()
    }

    /// Live observability delivery. It has no Settings control; the file
    /// sets it and a general save carries it unchanged.
    section observability in "none" as ObservabilityConfig / PartialObservabilityConfig {
        /// Every connection receives every observability channel without subscribing.
        force_on: bool = false => {
            label: "Observability for every connection",
            levels: [Global],
        },
    }

    /// How a turn's context is assembled and when it is compacted. A field
    /// without a label has no Settings control: the file sets it and a
    /// general save carries it unchanged.
    section context in "automation" as ContextConfig / PartialContextConfig {
        /// Name of the assembly that builds each turn's context; default is the built-in one.
        #[schemars(length(min = 1))]
        assembly: String = "default".into() => {
            label: "Context assembly",
            levels: [Global, Topic, Agent],
            offers: ContextAssembly,
            input_label: "Context assembly",
        },
        /// Named context assemblies registered as hidden alternatives to the
        /// configured default. Selection records the chosen name locally.
        #[serde(default)]
        #[ts(optional, as = "Option<_>")]
        alternatives: Vec<String> = Vec::new(),
        /// Seconds context assembly may take before the turn stops waiting.
        #[ts(type = "number")]
        timeout: u64 = 5 => {
            label: "Context assembly timeout",
            levels: [Global, Topic, Agent],
            at_least: 1,
            unit: "seconds",
        },
        /// Most tokens a turn's context may hold. Leave empty to use the model's limit.
        #[ts(as = "Option<u32>")]
        budget: Option<usize> = None => {
            label: "Context token budget",
            levels: [Global, Topic, Agent],
            at_least: 1,
            input_label: "Context token budget",
        },
        /// Compact after a chosen number of messages or tokens. Unset,
        /// use 80% of the model's input capacity after allowing for a reply.
        /// An unknown context window is taken to be 32,768 tokens.
        compaction_threshold: Option<CompactionThresholdConfig> = None,
        /// When calls or turns keep failing, replace older messages with notes and a diagnosis. Switch off to keep the usual conversation history and size limits.
        diagnose_failures: bool = true => {
            label: "Repeated failures",
            levels: [Global, Topic, Agent],
            input_label: "Diagnose repeated failures",
        },
        /// The model entry (a catalogue name or alias) that reads the history
        /// for where things went wrong when a session keeps hitting walls.
        /// Unset, the session's own model reads it.
        diagnosis_reader_model: Option<String> = None,
        /// The model entry (a catalogue name or alias) that writes the diagnosis
        /// a stalled session continues from, out of the readers' reports. Unset,
        /// the session's own model writes it.
        diagnosis_synthesis_model: Option<String> = None,
    }
    problems(section) {
        let mut problems = Vec::new();
        if section.assembly.trim().is_empty() {
            problems.push(SettingsProblem {
                field: "assembly".into(),
                message: "a context assembly needs a name; default is the built-in one".into(),
            });
        }
        if matches!(
            section.compaction_threshold,
            Some(CompactionThresholdConfig::Messages(0) | CompactionThresholdConfig::Tokens(0))
        ) {
            problems.push(SettingsProblem {
                field: "compaction_threshold".into(),
                message: "must be { messages = N } or { tokens = N } with N a positive integer".into(),
            });
        }
        problems
    }

    /// Model prices, by model name, for the cost recorded with each call.
    /// It has no Settings control; the file sets it and a general save
    /// carries it unchanged.
    section pricing in "none" as PricingConfig / PartialPricingConfig {
        /// Prices by model name.
        models: HashMap<String, ModelPricing> = HashMap::new() => {
            label: "Model prices",
            levels: [Global],
        },
    }

    /// How long a question to the person waits for an answer.
    ///
    /// A question has no timer unless one is set: it waits until the person
    /// answers it or the turn is stopped. `timeout` sets a timer for every
    /// kind of approval, and a table named for a kind (`[hitl.location]`,
    /// say) sets one for that kind alone, field by field. A tool's own entry
    /// in `require_approval` may set one for that tool's calls. The tables
    /// for each kind are unlabelled: they have no Settings control, and a
    /// general save carries them unchanged.
    section hitl in "automation" as HitlConfig / PartialHitlConfig {
        /// How long a request for permission waits before the timeout policy applies. Leave blank to wait indefinitely unless the request has its own timer.
        #[ts(as = "Option<u32>")]
        timeout: Option<u64> = None => {
            label: "Approval timeout",
            levels: [Global, Topic, Agent],
            at_least: 1,
            unit: "seconds",
        },
        /// What a timer that runs out does to the turn: reject the request and continue, or interrupt the turn.
        timeout_policy: ApprovalTimeoutPolicy = ApprovalTimeoutPolicy::Reject => {
            label: "Timeout policy",
            levels: [Global, Topic, Agent],
            input_label: "Approval timeout policy",
        },
        /// How long an agent waits for your answer before carrying on without it. Leave blank to wait indefinitely. Approval timers do not apply. Starting an answer pauses this timer.
        question_minutes: Option<u32> = None => {
            label: "Wait for your answer",
            levels: [Global],
            at_least: 1,
            unit: "minutes",
        },
        /// The timer for a question about a tool's call.
        tool_call: Option<QuestionTimerConfig> = None,
        /// The timer for a question about a location outside the granted ones.
        location: Option<QuestionTimerConfig> = None,
        /// The timer for a question about an unfamiliar site.
        site: Option<QuestionTimerConfig> = None,
        /// The timer for the question whether to run without the sandbox.
        unsandboxed: Option<QuestionTimerConfig> = None,
        /// The timer for switching to unrestricted.
        unrestricted: Option<QuestionTimerConfig> = None,
    }

    /// Messaging between agents: what a delegation carries and how long a
    /// message waits. It has no Settings control; the file sets it and a
    /// general save carries it unchanged.
    section communication in "none" as CommunicationConfig / PartialCommunicationConfig {
        /// Context transfer policy, with overrides for particular targets.
        context_transfer: ContextTransferConfig = ContextTransferConfig::default() => {
            label: "Context transfer",
            levels: [Global, Topic, Agent],
        },
        /// Seconds a pending message survives before it expires.
        #[ts(type = "number")]
        message_ttl_secs: u64 = 86_400 => {
            label: "Message lifetime",
            levels: [Global, Topic, Agent],
            at_least: 1,
        },
        /// Seconds between checks for expired messages.
        #[ts(type = "number")]
        expiry_interval_secs: u64 = 60 => {
            label: "Message expiry check interval",
            levels: [Global],
            at_least: 1,
        },
    }

    /// How tools run and which of them an agent may call. The permission
    /// rules (`allow`, `deny`, `bundles`, `require_approval`) sit at the top
    /// of this table and form `permissions` in Rust; `require_approval` is
    /// saved through the Security settings. The tables `python_execute`,
    /// `search` and `browser` overlay field by field. Settings edits
    /// `search`, `allow`, `deny` and `bundles` with editors of their own, as
    /// tables and rule lists the shared renderer has no control for; the
    /// fields without a label have no Settings control, and a general save
    /// carries them unchanged.
    section tools in "automation" as ToolConfig / PartialToolConfig {
        /// End the turn after this many failures of the same tool with the same arguments since the last successful tool call. Refusals count in every turn. Calls that ran and failed count only in unattended turns.
        max_identical_failures: u32 = 3,
        /// Seconds a shell command may run before it is stopped, unless the agent's call asks for a limit of its own.
        #[ts(type = "number")]
        shell_timeout_secs: u64 = 300 => {
            label: "Shell command time limit",
            levels: [Global, Topic, Agent],
            at_least: 1,
            input_label: "Shell command time limit in seconds",
        },
        /// Python execution, shared by python-backed features.
        python_execute: PythonExecuteToolConfig = PythonExecuteToolConfig::default(),
        /// Bytes of a tool's result kept before the rest is cut.
        #[ts(type = "number")]
        max_output_bytes: usize = 100_000,
        /// How many of the most recent images that tool results carry reach
        /// a model that reads images as images; older ones reach it as the
        /// text naming where each is saved. Zero sends none. Unset, three.
        recent_result_images: Option<u32> = None,
        /// The web search backend. Unset, web search is off.
        search: Option<SearchProviderConfig> = None,
        /// The gateway-hosted browser.
        browser: BrowserToolConfig = BrowserToolConfig::default(),
    }
    flatten { permissions: ToolPermissionConfig => ToolPermissionUpdate }
    problems(section) {
        let mut problems = Vec::new();
        if !(1..=MAX_IDENTICAL_FAILURES).contains(&section.max_identical_failures) {
            problems.push(SettingsProblem {
                field: "max_identical_failures".into(),
                message: format!(
                    "max_identical_failures must be between 1 and {MAX_IDENTICAL_FAILURES}, got {}",
                    section.max_identical_failures
                ),
            });
        }
        if section.max_output_bytes == 0 {
            problems.push(SettingsProblem {
                field: "max_output_bytes".into(),
                message: "max_output_bytes must be at least 1, got 0".into(),
            });
        }
        problems
    }
    update ToolConfigUpdate / PartialToolConfigUpdate

    /// How every browser the person uses draws Swage, as Settings →
    /// Appearance and Accessibility set it. A choice left unset leaves each
    /// browser to the one it keeps for itself. The browser pages are its
    /// controls.
    section display in "none" as DisplayConfig / PartialDisplayConfig {
        /// Light, dark, or the device's own setting.
        theme: Option<ThemeChoice> = None,
        /// How much space surrounds the page's contents.
        density: Option<SpacingChoice> = None,
        /// Which messages name the model that wrote them.
        message_model_display: Option<MessageModelLabels> = None,
        /// Whether replies are drawn from their Markdown or shown as plain text.
        conversation_rendering: Option<ReplyRendering> = None,
        /// Whether things on the page move.
        motion: Option<MotionChoice> = None,
        /// Whether the page's background pattern is drawn.
        background_field: Option<BackgroundPattern> = None,
        /// The device's contrast setting, standard contrast, or more.
        contrast: Option<ContrastChoice> = None,
        /// The size of the page's text.
        text_size: Option<TextSizeChoice> = None,
        /// The space between letters, words and lines.
        text_spacing: Option<TextSpacingChoice> = None,
        /// Whether links are underlined always or only under the pointer.
        link_underlines: Option<LinkUnderlineChoice> = None,
    }

    /// Session list housekeeping and delegation bounds.
    section sessions in "automation" as SessionsConfig / PartialSessionsConfig {
        /// Maximum child levels in a delegation chain, including cycles. Changes apply to new chains.
        #[ts(type = "number")]
        max_delegation_depth: u64 = 4 => {
            label: "Delegation depth",
            levels: [Global, Topic, Agent],
            at_least: 1,
            input_label: "Maximum delegation depth",
        },
        /// Days without a user or assistant message before a session leaves the recent list. Only a session with a turn executing stays; the next turn on an archived session brings it back, and nothing is cancelled.
        #[ts(type = "number")]
        archive_after_days: u64 = 7 => {
            label: "Session archiving",
            levels: [Global],
            range: (1, MAX_ARCHIVE_AFTER_DAYS),
            input_label: "Archive sessions after days",
            quantity: "Archive delay",
            unit: "days",
        },
    }
}

#[cfg(test)]
mod tests {
    use super::super::settings::SaveSettingsRequest;
    use serde_json::json;

    #[test]
    fn older_readings_default_to_steer_and_only_the_two_send_actions_are_accepted() {
        use super::{BusySend, RuntimeSettings, RuntimeSettingsUpdate};

        let mut read = json!(RuntimeSettings::default());
        read.as_object_mut().unwrap().remove("busy_send");
        let settings: RuntimeSettings = serde_json::from_value(read).unwrap();
        assert_eq!(settings.busy_send, BusySend::Steer);
        for invalid in [json!("interrupt"), json!({"queue": null})] {
            let change = json!({"busy_send": invalid});
            assert!(serde_json::from_value::<RuntimeSettingsUpdate>(change).is_err());
        }
    }

    #[test]
    fn the_general_save_fields_are_what_a_general_save_accepts() {
        let fields = super::general_save_fields();
        let running = serde_json::to_value(super::RuntimeSettings::default()).unwrap();
        let mut body = json!({
            "providers": {}, "default_provider": "", "models": {}, "default_model": "",
        });
        for section in fields.keys() {
            body[section] = super::general_save_value(&running, section).unwrap();
        }
        serde_json::from_value::<SaveSettingsRequest>(body)
            .expect("every general field of every general section is accepted");
        assert!(fields["sessions"].contains("archive_after_days"));
        assert!(fields["tools"].contains("deny"));
        assert!(
            !fields["tools"].contains("require_approval"),
            "approvals are Security's"
        );
    }

    #[test]
    fn the_settings_reaching_the_host_are_the_programs_the_gateway_runs_and_the_browsers_hosts() {
        let path = |path: &[&str]| {
            path.iter()
                .map(|part| (*part).to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            super::host_reach_fields(),
            [
                path(&["logins", "read_command"]),
                path(&["logins", "remove_command"]),
                path(&["logins", "save_command"]),
                path(&["tools", "browser", "allow_hosts"]),
                path(&["tools", "browser", "binary_path"]),
                path(&["tools", "python_execute", "runtime_path"]),
            ]
        );
    }

    #[test]
    fn a_password_store_needs_all_its_commands_or_none() {
        use super::{LoginsConfig, RuntimeSettings};

        let problems = |save: &str, read: &str, remove: &str| {
            RuntimeSettings {
                logins: LoginsConfig {
                    save_command: save.into(),
                    read_command: read.into(),
                    remove_command: remove.into(),
                },
                ..RuntimeSettings::default()
            }
            .problems()
            .into_iter()
            .map(|problem| problem.field)
            .collect::<Vec<_>>()
        };
        assert!(problems("", " ", "").is_empty());
        assert!(problems("save", "read", "remove").is_empty());
        assert_eq!(
            problems("save", "", " "),
            ["logins.read_command", "logins.remove_command"]
        );
    }

    #[test]
    fn the_setting_holding_an_address_is_the_search_endpoint() {
        assert_eq!(
            super::address_fields(),
            [vec![
                "tools".to_owned(),
                "search".to_owned(),
                "base_url".to_owned()
            ]]
        );
    }

    #[test]
    fn an_old_server_is_a_host_with_its_port() {
        for (entry, server) in [
            ("printer.example", ("printer.example", 443)),
            ("printer.example:8443", ("printer.example", 8443)),
            ("https://printer.example:8443/", ("printer.example", 8443)),
            ("192.168.1.9", ("192.168.1.9", 443)),
            ("[fd00::9]", ("fd00::9", 443)),
            ("[fd00::9]:8443", ("fd00::9", 8443)),
        ] {
            assert_eq!(super::old_server(entry), Some(server), "{entry}");
        }
        for entry in [
            "",
            "https://",
            "http://printer.example",
            "printer.example:",
            "printer.example:0",
            "printer.example:65536",
            "printer.example:+80",
            "printer.example/admin",
            "someone@printer.example",
            "printer example",
            "*.example",
            "fd00::9",
            "[printer.example]",
            "[fd00::9]8443",
        ] {
            assert_eq!(super::old_server(entry), None, "{entry}");
        }
    }

    #[test]
    fn collecting_runtime_sections_keeps_the_save_envelope_closed() {
        let mut body = json!({
            "providers": {}, "default_provider": "", "models": {}, "default_model": "",
            "memory": { "curator": true, "curator_idle_minutes": 15 }
        });
        let request: SaveSettingsRequest = serde_json::from_value(body.clone()).unwrap();
        assert_eq!(request.runtime.memory.unwrap().curator_idle_minutes, 15);
        body["sandbox"] = json!({});
        assert!(serde_json::from_value::<SaveSettingsRequest>(body).is_err());
    }

    #[test]
    fn a_general_tools_save_keeps_the_approval_list_the_file_holds() {
        use super::{PartialRuntimeSettings, RuntimeSettings, ToolConfig};

        let mut tools = serde_json::to_value(ToolConfig::default()).unwrap();
        tools.as_object_mut().unwrap().remove("require_approval");
        tools["deny"] = json!(["shell"]);
        tools["bundles"] = json!({"mine": ["file_read"]});
        let save = |tools: &serde_json::Value| {
            serde_json::from_value::<SaveSettingsRequest>(json!({
                "providers": {}, "default_provider": "", "models": {}, "default_model": "",
                "tools": tools,
            }))
        };
        let request = save(&tools).unwrap();
        let mut with_approvals = tools.clone();
        with_approvals["require_approval"] = json!([]);
        assert!(
            save(&with_approvals).is_err(),
            "approvals belong to Security"
        );

        let mut file: PartialRuntimeSettings =
            serde_json::from_value(json!({"tools": {"require_approval": ["file_write"]}})).unwrap();
        let before = RuntimeSettings::default();
        let mut running = before.clone();
        request.runtime.apply(&mut running);
        file.write_changes(&before, &running);
        let written = serde_json::to_value(&file).unwrap();
        assert_eq!(written["tools"]["require_approval"], json!(["file_write"]));
        assert_eq!(written["tools"]["deny"], json!(["shell"]));
        assert!(running.tools.permissions.require_approval.is_empty());
        assert_eq!(running.tools.permissions.deny, ["shell"]);
        assert_eq!(running.tools.permissions.bundles["mine"], ["file_read"]);
    }

    /// The file takes the settings a save changed and no other: a value
    /// written there by hand and not yet loaded stays, in the changed
    /// section and in a table within it.
    #[test]
    fn a_save_writes_the_settings_it_changed_and_leaves_the_file_its_others() {
        use super::{PartialRuntimeSettings, RuntimeSettings};

        let before = RuntimeSettings::default();
        let mut after = before.clone();
        after.tools.shell_timeout_secs = 45;
        after.tools.browser.page_idle_secs = 30;
        after.hitl.timeout = Some(600);
        let mut file: PartialRuntimeSettings = serde_json::from_value(json!({
            "tools": {
                "max_output_bytes": 5000,
                "browser": {"process_idle_secs": 20},
                "deny": ["shell"],
            },
            "memory": {"curator": false},
        }))
        .unwrap();
        file.write_changes(&before, &after);
        let written = serde_json::to_value(&file).unwrap();
        assert_eq!(
            written["tools"],
            json!({
                "shell_timeout_secs": 45,
                "max_output_bytes": 5000,
                "browser": {"page_idle_secs": 30, "process_idle_secs": 20},
                "deny": ["shell"],
            })
        );
        assert_eq!(written["memory"], json!({"curator": false}));
        assert_eq!(written["hitl"], json!({"timeout": 600}));
        assert_eq!(
            written["sessions"],
            json!(null),
            "an unchanged section is not written"
        );

        // A setting cleared is cleared in the file, and one put back as it
        // ran before is written as that.
        let cleared = before.clone();
        file.write_changes(&after, &cleared);
        let written = serde_json::to_value(&file).unwrap();
        assert_eq!(written["hitl"], json!({"timeout": null}));
        assert_eq!(written["tools"]["shell_timeout_secs"], json!(300));
        assert_eq!(written["tools"]["max_output_bytes"], json!(5000));
        assert_eq!(file.resolve().hitl.timeout, None);
    }

    /// Named entries: a file that names its own keeps each the save left
    /// alone, and a file that names none takes the whole, since one entry
    /// written there would stand in place of every default.
    #[test]
    fn a_changed_entry_is_written_beside_the_entries_the_file_names() {
        use super::{PartialRuntimeSettings, RuntimeSettings};

        let before = RuntimeSettings::default();
        let mut after = before.clone();
        after
            .tools
            .permissions
            .bundles
            .insert("mine".into(), vec!["file_read".into()]);
        after.tools.permissions.bundles.remove("scheduling");

        let mut silent = PartialRuntimeSettings::default();
        silent.write_changes(&before, &after);
        assert_eq!(
            silent.resolve().tools.permissions.bundles,
            after.tools.permissions.bundles
        );

        let mut naming: PartialRuntimeSettings = serde_json::from_value(json!({
            "tools": {"bundles": {
                "scheduling": ["schedule"], "by_hand": ["shell"], "browsing": ["browser_navigate"],
            }},
        }))
        .unwrap();
        naming.write_changes(&before, &after);
        assert_eq!(
            serde_json::to_value(&naming).unwrap()["tools"]["bundles"],
            json!({
                "by_hand": ["shell"], "browsing": ["browser_navigate"], "mine": ["file_read"],
            })
        );
    }
}
