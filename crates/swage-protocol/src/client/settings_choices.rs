//! What an installation knows for the settings that name one of its own
//! things — a tool, a model, a context assembly — so that a page can offer
//! them in place of a box where an exact name has to be typed.
//!
//! A setting says which catalogue its values come from where it is declared
//! (`offers:` in [`settings_section!`](crate::settings_section), which the
//! schema carries as `x-settings-offers`), and a plugin's settings field says
//! it as its `selector`. Both read the same catalogues, from one route.
//!
//! A catalogue lists what is known and limits nothing by itself. A setting
//! of Swage's own still takes a value no catalogue lists, such as `*`, a
//! pattern, or a model no listing names; a plugin's field takes only what
//! its catalogue offers, since a plugin cannot say what else its value
//! means.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

/// A kind of thing the installation keeps a list of, which a setting can
/// draw its choices from.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, TS, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum SettingsCatalogue {
    /// A tool an agent can be offered, by its name.
    Tool,
    /// A model of the catalogue that is switched on, by its key.
    OfferedModel,
    /// A switched-on model that Swage itself sends requests to, by its key:
    /// every such model but those that run in a maker's installed program.
    CompletionModel,
    /// A context assembly some scope of the installation resolves, by its
    /// name, with the built-in one.
    ContextAssembly,
    /// A provider whose endpoint serves speech, by its id.
    VoiceProvider,
    /// A model the voice provider's listing names, by the provider's id for
    /// it.
    VoiceModel,
    /// A URI scheme an image reference can arrive under, without its colon.
    ImageReferenceScheme,
}

impl SettingsCatalogue {
    /// Every catalogue, in the order the route lists them.
    pub const ALL: [Self; 7] = [
        Self::Tool,
        Self::OfferedModel,
        Self::CompletionModel,
        Self::ContextAssembly,
        Self::VoiceProvider,
        Self::VoiceModel,
        Self::ImageReferenceScheme,
    ];

    /// The catalogue's name on the wire and in a plugin's manifest.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tool => "tool",
            Self::OfferedModel => "offered_model",
            Self::CompletionModel => "completion_model",
            Self::ContextAssembly => "context_assembly",
            Self::VoiceProvider => "voice_provider",
            Self::VoiceModel => "voice_model",
            Self::ImageReferenceScheme => "image_reference_scheme",
        }
    }

    /// What one entry of the catalogue is called in a sentence, as in "Tool
    /// 'x' is not offered".
    pub fn noun(self) -> &'static str {
        match self {
            Self::Tool => "tool",
            Self::OfferedModel | Self::CompletionModel | Self::VoiceModel => "model",
            Self::ContextAssembly => "context assembly",
            Self::VoiceProvider => "provider",
            Self::ImageReferenceScheme => "scheme",
        }
    }
}

/// One thing a catalogue offers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(deny_unknown_fields)]
#[ts(optional_fields = nullable)]
pub struct SettingsChoice {
    /// What the setting holds when this is chosen.
    pub value: String,
    /// What the choice is called, where that is not its value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// What the choice is or does, in a sentence, for someone who has never
    /// seen its name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The heading the choice is listed under, such as the plugin a tool
    /// comes from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
}

impl SettingsChoice {
    /// A choice known by its value alone.
    pub fn named(value: impl Into<String>) -> Self {
        Self {
            value: value.into(),
            label: None,
            description: None,
            group: None,
        }
    }

    #[must_use]
    pub fn described(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    #[must_use]
    pub fn grouped(mut self, group: impl Into<String>) -> Self {
        self.group = Some(group.into());
        self
    }
}

/// One catalogue and what it offers now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OfferedCatalogue {
    pub catalogue: SettingsCatalogue,
    pub choices: Vec<SettingsChoice>,
}

/// Every catalogue, as the installation stands when it is read.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, TS, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SettingsChoicesResponse {
    pub catalogues: Vec<OfferedCatalogue>,
    /// Additional names accepted in permission rules and bundles. These
    /// name parts of tools and cannot be selected as a plugin's tool.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[ts(optional, as = "Option<_>")]
    pub tool_grants: Vec<SettingsChoice>,
    /// Previously declared plugin tools absent from the picker. Their
    /// names still have meaning in a rule when a bundle is renamed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    pub unavailable_tool_names: Option<Vec<String>>,
}

impl SettingsChoicesResponse {
    /// What `catalogue` offers; nothing where the response lacks it.
    pub fn of(&self, catalogue: SettingsCatalogue) -> &[SettingsChoice] {
        self.catalogues
            .iter()
            .find(|offered| offered.catalogue == catalogue)
            .map_or(&[], |offered| offered.choices.as_slice())
    }

    /// Whether `catalogue` offers `value`.
    pub fn offers(&self, catalogue: SettingsCatalogue, value: &str) -> bool {
        self.of(catalogue)
            .iter()
            .any(|choice| choice.value == value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_catalogue_is_named_on_the_wire_as_it_names_itself() {
        for catalogue in SettingsCatalogue::ALL {
            assert_eq!(
                serde_json::json!(catalogue),
                serde_json::json!(catalogue.as_str())
            );
        }
    }

    #[test]
    fn a_response_answers_for_a_catalogue_it_lacks_with_nothing() {
        let response = SettingsChoicesResponse {
            tool_grants: vec![],
            unavailable_tool_names: None,
            catalogues: vec![OfferedCatalogue {
                catalogue: SettingsCatalogue::Tool,
                choices: vec![SettingsChoice::named("file_read")],
            }],
        };
        assert!(response.offers(SettingsCatalogue::Tool, "file_read"));
        assert!(!response.offers(SettingsCatalogue::Tool, "shell"));
        assert!(response.of(SettingsCatalogue::OfferedModel).is_empty());
    }
}
