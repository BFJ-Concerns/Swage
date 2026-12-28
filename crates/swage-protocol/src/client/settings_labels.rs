//! The words the settings surface uses for each setting, defined once.
//!
//! A setting is addressed by its path in the document its surface edits:
//! `default_model`, `sessions.archive_after_days`,
//! `providers.<id>.base_url`. A [`SettingLabels`] table gives the label for
//! each path, and has two readers. The Settings forms take a label by its
//! pattern from the table's TypeScript projection
//! (`frontend/src/lib/protocol/settings-labels.ts`), and the gateway names a
//! changed setting in a configuration change's record with
//! [`SettingLabels::label`]. A form and a record therefore never differ in
//! what they call a setting, and a label is reworded in one place.
//!
//! A label is added where its setting is declared. A field of a runtime
//! section takes the `label:` of its declaration in
//! [`runtime_settings`](super::runtime_settings); any other setting of the
//! Settings document takes a line in [`DOCUMENT_SETTINGS`]. A resource kind
//! whose settings surface has words of its own declares a table beside its
//! wire types and names it where the gateway chooses a record's labels.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

use super::runtime_settings::RuntimeSettings;

/// The pattern segment that stands for any one member of a collection: the
/// provider id in `providers.*.base_url`.
const MEMBER: &str = "*";

/// What separates the parts of a setting's name: `Providers › local › Base URL`.
const CRUMB_SEPARATOR: &str = " › ";

/// The labels of one settings surface, each keyed by a pattern: the
/// setting's path with its segments joined by dots and [`MEMBER`] in place
/// of a collection member's key. A pattern names a setting, so it never ends
/// in [`MEMBER`].
#[derive(Debug, Default)]
pub struct SettingLabels {
    labels: BTreeMap<String, String>,
    /// Labelled settings the surface shows other settings beneath: a setting
    /// labelled below one is named under it, `Web search › Base URL`.
    groups: &'static [&'static str],
    /// The patterns that end where a [`MEMBER`] follows: `providers`.
    collections: BTreeSet<String>,
}

/// The table for a resource kind whose surface shows each setting by its
/// field name: every label is the path in plain words.
pub static FIELD_NAMES: SettingLabels = SettingLabels {
    labels: BTreeMap::new(),
    groups: &[],
    collections: BTreeSet::new(),
};

impl SettingLabels {
    pub fn new(
        labels: impl IntoIterator<Item = (String, String)>,
        groups: &'static [&'static str],
    ) -> Self {
        let labels: BTreeMap<_, _> = labels.into_iter().collect();
        let collections = labels
            .keys()
            .flat_map(|pattern| {
                let segments: Vec<_> = pattern.split('.').collect();
                (0..segments.len())
                    .filter(|&index| segments[index] == MEMBER)
                    .map(|index| segments[..index].join("."))
                    .collect::<Vec<_>>()
            })
            .collect();
        Self {
            labels,
            groups,
            collections,
        }
    }

    /// Every label by its pattern, as the TypeScript projection carries them.
    pub fn by_pattern(&self) -> &BTreeMap<String, String> {
        &self.labels
    }

    /// The name of the setting at `path`, one segment per key, as the
    /// surface shows it to a reader who is not looking at the form.
    ///
    /// The longest labelled prefix of the path supplies the label. Above it,
    /// only what the surface shows the setting under is named: the
    /// collection and member it belongs to, and a group it sits in. Below
    /// it, and for a path with no label at all, each key is put in plain
    /// words. A member's key is an identity and stays as written, dots and
    /// underscores included.
    pub fn label<S: AsRef<str>>(&self, path: &[S]) -> String {
        let mut pattern: Vec<&str> = Vec::with_capacity(path.len());
        let mut is_member = Vec::with_capacity(path.len());
        for segment in path {
            let member = self.collections.contains(&pattern.join("."));
            pattern.push(if member { MEMBER } else { segment.as_ref() });
            is_member.push(member);
        }
        let labelled = (1..=path.len())
            .rev()
            .find(|&length| self.labels.contains_key(&pattern[..length].join(".")))
            .unwrap_or(0);

        let mut crumbs = Vec::new();
        for (index, segment) in path.iter().enumerate() {
            let key = segment.as_ref();
            let prefix = pattern[..=index].join(".");
            if is_member[index] {
                crumbs.push(key.to_owned());
            } else if index + 1 == labelled {
                crumbs.push(self.labels[&prefix].clone());
            } else if index + 1 > labelled {
                crumbs.push(plain_words(key));
            } else if self.collections.contains(&prefix) {
                crumbs.push(
                    self.labels
                        .get(&prefix)
                        .cloned()
                        .unwrap_or_else(|| plain_words(key)),
                );
            } else if self.groups.contains(&prefix.as_str())
                && let Some(group) = self.labels.get(&prefix)
            {
                crumbs.push(group.clone());
            }
        }
        if crumbs.is_empty() {
            // The whole entity changed as one value.
            return "Value".to_owned();
        }
        crumbs.join(CRUMB_SEPARATOR)
    }
}

/// A key as words: `api_key_env` reads `Api key env`.
fn plain_words(key: &str) -> String {
    let words = key.replace('_', " ");
    let mut letters = words.chars();
    match letters.next() {
        Some(first) => first.to_uppercase().chain(letters).collect(),
        None => words,
    }
}

/// The settings of the Settings document that no runtime section declares,
/// each by its pattern.
const DOCUMENT_SETTINGS: &[(&str, &str)] = &[
    ("default_model", "Default model"),
    ("default_model_automatic", "Default model"),
    ("light_model", "Light work model"),
    ("tools.search", "Web search"),
    ("tools.search.provider_type", "Search provider"),
    ("tools.search.base_url", "Base URL (required)"),
    ("sandbox.enabled", "Sandbox"),
    ("sandbox.network", "Sandbox network"),
    ("hitl", "Approval defaults"),
    ("context", "Context assembly"),
    ("tools.allow", "Tool allow rules"),
    ("tools.deny", "Tool deny rules"),
    ("tools.bundles", "Tool bundles"),
    ("tools.require_approval", "Approval-gated tools"),
    ("providers.*.base_url", "Base URL"),
    ("providers.*.adapter", "Adapter"),
    ("providers.*.api", "OpenAI API"),
    ("providers.*.api_key", "API key"),
    ("providers.*.api_key_env", "API key environment variable"),
    ("providers.*.api_key_secret_ref", "API key in use"),
    ("providers.*.has_credential", "Credential"),
    ("providers.*.command", "Command"),
    ("providers.*.plaintext_credentials", "Plaintext credentials"),
    (
        "providers.*.program_setup",
        "Use what the program is set up with",
    ),
    ("models.*.aliases", "Name"),
    ("models.*.default_effort", "Default effort"),
    (
        "models.*.capabilities.instruction_layout",
        "Instruction layout",
    ),
    (
        "models.*.capabilities.reasoning_replay",
        "Earlier reasoning",
    ),
    (
        "models.*.capabilities.accepts_supplied_reasoning",
        "Supplied reasoning",
    ),
    (
        "models.*.capabilities.drops_earlier_reasoning",
        "Reasoning before the last message",
    ),
    ("models.*.capabilities.reads_images", "Reads images"),
    ("models.*.capabilities.supports_tools", "Takes tools"),
    (
        "models.*.capabilities.effort_change_costs_cache",
        "Prompt cache after an effort change",
    ),
    (
        "models.*.capabilities.effort_parameters",
        "Effort request fields",
    ),
    ("models.*.listed", "Provider listing"),
    (
        "models.*.missing_from_listing",
        "Missing from the provider's listing",
    ),
    ("models.*.generation_preset", "Model compatibility"),
    ("generation_presets.*.max_tokens", "Max tokens"),
    ("generation_presets.*.temperature", "Temperature"),
    ("generation_presets.*.stop_sequences", "Stop sequences"),
    ("generation_presets.*.metadata", "Metadata"),
];

/// The Settings fieldsets whose fields are named beneath the fieldset.
const DOCUMENT_GROUPS: &[&str] = &["tools.search"];

/// The labels of the Settings document: every labelled field of a runtime
/// section, by `section.field`, with [`DOCUMENT_SETTINGS`].
pub static SETTINGS_DOCUMENT: LazyLock<SettingLabels> = LazyLock::new(|| {
    let mut labels = runtime_field_labels();
    labels.extend(
        DOCUMENT_SETTINGS
            .iter()
            .map(|&(pattern, label)| (pattern.to_owned(), label.to_owned())),
    );
    SettingLabels::new(labels, DOCUMENT_GROUPS)
});

pub static SECURITY_SETTINGS: LazyLock<SettingLabels> = LazyLock::new(|| {
    let fields = [
        ("sandbox_enabled", "Sandbox"),
        ("sandbox_network", "Sandbox network"),
        ("require_approval", "Approval prompts"),
        ("access_gate", "Access gate"),
        ("permission_preset", "How agents run in new sessions"),
        ("ask_before_changes", "Asking before changes"),
        ("waits_for_yes", "What waits for your yes"),
        ("questions_skipped", "Questions"),
        ("approval_bundles", "Tool bundles"),
        ("local_sockets", "Local sockets"),
        ("egress_hosts", "Hosts reached without asking"),
        ("browser_hosts", "Sites the browser opens without asking"),
        ("environment_passthrough", "Variables passed to commands"),
    ];
    let mut labels = BTreeMap::new();
    for (field, label) in fields {
        labels.insert(field.to_owned(), label.to_owned());
        labels.insert(format!("overrides.{field}"), label.to_owned());
        labels.insert(format!("effective.{field}"), label.to_owned());
    }
    labels.insert("skip_questions".into(), labels["questions_skipped"].clone());
    SettingLabels::new(labels, &[])
});

pub static TOPIC_SETTINGS: LazyLock<SettingLabels> = LazyLock::new(|| {
    SettingLabels::new(
        [
            ("name", "Topic name"),
            ("description", "About"),
            ("tags", "Tags"),
        ]
        .map(|(path, label)| (path.to_owned(), label.to_owned())),
        &[],
    )
});

/// The `label:` each runtime section declares for a field, read from the
/// schema the declaration generates, where it is the field's `title`.
fn runtime_field_labels() -> BTreeMap<String, String> {
    let schema = schemars::generate::SchemaSettings::draft2020_12()
        .with(|settings| settings.inline_subschemas = true)
        .into_generator()
        .into_root_schema_for::<RuntimeSettings>()
        .to_value();
    let mut labels = BTreeMap::new();
    let sections = schema["properties"].as_object().into_iter().flatten();
    for (section, definition) in sections {
        let fields = definition["properties"].as_object().into_iter().flatten();
        for (field, declared) in fields {
            if let Some(label) = declared["title"].as_str() {
                labels.insert(format!("{section}.{field}"), label.to_owned());
            }
        }
    }
    labels
}

#[cfg(test)]
mod tests {
    use super::*;

    fn label(path: &[&str]) -> String {
        SETTINGS_DOCUMENT.label(path)
    }

    #[test]
    fn a_setting_is_named_as_its_form_labels_it() {
        assert_eq!(label(&["default_model"]), "Default model");
        // A runtime section's field takes the label its declaration gives.
        assert_eq!(
            label(&["sessions", "archive_after_days"]),
            "Session archiving"
        );
    }

    #[test]
    fn a_collection_member_is_named_by_its_own_key() {
        assert_eq!(
            label(&["models", "local:fast", "default_effort"]),
            "Models › local:fast › Default effort"
        );
        // The key is an identity: its dots are not path separators.
        assert_eq!(
            label(&["providers", "my.proxy", "base_url"]),
            "Providers › my.proxy › Base URL"
        );
        // A member's unlabelled field still reads under its member.
        assert_eq!(
            label(&["providers", "my_proxy", "protocol"]),
            "Providers › my_proxy › Protocol"
        );
    }

    #[test]
    fn a_grouped_setting_is_named_under_its_group_and_no_other_ancestor() {
        assert_eq!(
            label(&["tools", "search", "base_url"]),
            "Web search › Base URL (required)"
        );
        // `context` is labelled and is no group, so its labelled field stands alone.
        assert_eq!(label(&["context", "budget"]), "Context token budget");
    }

    #[test]
    fn what_lies_below_a_label_is_put_in_plain_words() {
        assert_eq!(
            label(&["hitl", "tool_call", "timeout_policy"]),
            "Approval defaults › Tool call › Timeout policy"
        );
        assert_eq!(FIELD_NAMES.label(&["cron_expression"]), "Cron expression");
    }
}
