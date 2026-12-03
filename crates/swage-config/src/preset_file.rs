//! How a generation preset is written in a settings file.
//!
//! A preset's `metadata` is any JSON value, but TOML has no null. Metadata
//! without a null is written as a TOML value under `metadata`; metadata that
//! holds one is written as JSON text under `metadata_json`, so every value
//! the wire accepts survives a save and a reload unchanged.

use crate::model::GenerationPresetConfig;
use serde::de::Error as _;
use serde::ser::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::collections::HashMap;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PresetInFile {
    max_tokens: Option<u32>,
    temperature: Option<f64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    stop_sequences: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    metadata: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    metadata_json: Option<String>,
}

fn holds_null(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Null => true,
        serde_json::Value::Array(items) => items.iter().any(holds_null),
        serde_json::Value::Object(members) => members.values().any(holds_null),
        _ => false,
    }
}

impl PresetInFile {
    fn from_preset(preset: &GenerationPresetConfig) -> Result<Self, serde_json::Error> {
        let (metadata, metadata_json) = match &preset.metadata {
            Some(value) if holds_null(value) => (None, Some(serde_json::to_string(value)?)),
            other => (other.clone(), None),
        };
        Ok(Self {
            max_tokens: preset.max_tokens,
            temperature: preset.temperature,
            stop_sequences: preset.stop_sequences.clone(),
            metadata,
            metadata_json,
        })
    }

    fn into_preset(self) -> Result<GenerationPresetConfig, String> {
        let metadata = match (self.metadata, self.metadata_json) {
            (Some(_), Some(_)) => {
                return Err("a preset sets either metadata or metadata_json, not both".into());
            }
            (Some(value), None) => Some(value),
            (None, Some(text)) => Some(
                serde_json::from_str(&text)
                    .map_err(|error| format!("metadata_json is not JSON: {error}"))?,
            ),
            (None, None) => None,
        };
        Ok(GenerationPresetConfig {
            max_tokens: self.max_tokens,
            temperature: self.temperature,
            stop_sequences: self.stop_sequences,
            metadata,
        })
    }
}

pub(crate) fn serialize<S: Serializer>(
    presets: &Option<HashMap<String, GenerationPresetConfig>>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    presets
        .as_ref()
        .map(|presets| {
            presets
                .iter()
                .map(|(id, preset)| Ok((id, PresetInFile::from_preset(preset)?)))
                .collect::<Result<std::collections::BTreeMap<_, _>, serde_json::Error>>()
        })
        .transpose()
        .map_err(S::Error::custom)?
        .serialize(serializer)
}

pub(crate) fn deserialize<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<HashMap<String, GenerationPresetConfig>>, D::Error> {
    Option::<HashMap<String, PresetInFile>>::deserialize(deserializer)?
        .map(|presets| {
            presets
                .into_iter()
                .map(|(id, preset)| {
                    let preset = preset
                        .into_preset()
                        .map_err(|message| D::Error::custom(format!("preset {id}: {message}")))?;
                    Ok((id, preset))
                })
                .collect()
        })
        .transpose()
}

#[cfg(test)]
mod tests {
    use crate::merge::PartialGenerationConfig;

    #[test]
    fn metadata_holding_null_survives_the_file() {
        let metadata = serde_json::json!({"tier": "fast", "optional": null, "list": [1, null]});
        let generation = PartialGenerationConfig {
            presets: Some(
                [(
                    "fast".to_string(),
                    crate::model::GenerationPresetConfig {
                        max_tokens: Some(64),
                        temperature: None,
                        stop_sequences: Vec::new(),
                        metadata: Some(metadata.clone()),
                    },
                )]
                .into(),
            ),
        };
        let text = toml::to_string(&generation).unwrap();
        assert!(text.contains("metadata_json"), "{text}");
        let read: PartialGenerationConfig = toml::from_str(&text).unwrap();
        assert_eq!(read.presets.unwrap()["fast"].metadata, Some(metadata));
    }

    #[test]
    fn metadata_without_null_stays_a_toml_value() {
        let text = "[presets.fast]\nmetadata = { tier = \"fast\" }\n";
        let read: PartialGenerationConfig = toml::from_str(text).unwrap();
        let presets = read.presets.unwrap();
        assert_eq!(
            presets["fast"].metadata,
            Some(serde_json::json!({"tier": "fast"}))
        );
        let written = toml::to_string(&PartialGenerationConfig {
            presets: Some(presets),
        })
        .unwrap();
        assert!(!written.contains("metadata_json"), "{written}");
    }

    #[test]
    fn a_preset_naming_metadata_twice_is_refused() {
        let text = "[presets.fast]\nmetadata = 1\nmetadata_json = \"2\"\n";
        let error = toml::from_str::<PartialGenerationConfig>(text).unwrap_err();
        assert!(error.to_string().contains("not both"), "{error}");
    }
}
