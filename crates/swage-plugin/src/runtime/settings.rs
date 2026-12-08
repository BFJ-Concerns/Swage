//! The settings snapshot queued with each isolate invocation.

use std::collections::BTreeMap;
use std::sync::RwLock;

use swage_protocol::client::plugin::{
    PluginSettingValue, PluginSettingsDimension, PluginSettingsSection,
};
use swage_protocol::plugin::isolate::{PluginHandlerContext, PluginSettings};

use super::InvocationContext;

#[derive(Clone, Default)]
pub struct SavedPluginSettings {
    pub defaults: PluginSettings,
    pub overrides: BTreeMap<PluginSettingsDimension, BTreeMap<String, PluginSettings>>,
}

impl SavedPluginSettings {
    pub fn overrides_for(
        &self,
        dimension: PluginSettingsDimension,
        key: &str,
    ) -> Option<&PluginSettings> {
        self.overrides.get(&dimension)?.get(key)
    }

    pub fn resolve(
        &self,
        section: &PluginSettingsSection,
        key: Option<&str>,
    ) -> BTreeMap<String, PluginSettingValue> {
        let override_values = section
            .varies_by
            .zip(key)
            .and_then(|(dimension, key)| self.overrides_for(dimension, key))
            .and_then(|sections| sections.get(&section.name));
        section.resolved_values(
            self.defaults
                .get(&section.name)
                .into_iter()
                .chain(override_values),
        )
    }
}

pub(super) struct InvocationSettings {
    sections: Vec<PluginSettingsSection>,
    saved: RwLock<SavedPluginSettings>,
}

impl InvocationSettings {
    pub(super) fn new(sections: Vec<PluginSettingsSection>) -> Self {
        Self {
            sections,
            saved: RwLock::default(),
        }
    }

    pub(super) fn replace(&self, saved: &SavedPluginSettings) {
        *self.saved.write().expect("plugin settings lock") = saved.clone();
    }

    pub(super) fn varies_by_model(&self) -> bool {
        self.sections
            .iter()
            .any(|section| section.varies_by == Some(PluginSettingsDimension::Model))
    }

    pub(super) fn context_json(
        &self,
        session: Option<&InvocationContext>,
        model: Option<&str>,
    ) -> String {
        let settings = {
            let saved = self.saved.read().expect("plugin settings lock");
            self.sections
                .iter()
                .map(|section| {
                    let key = match section.varies_by {
                        Some(PluginSettingsDimension::Model) => model,
                        None => None,
                    };
                    (section.name.clone(), saved.resolve(section, key))
                })
                .collect()
        };
        let context = match session {
            Some(call) => PluginHandlerContext::Session {
                call: call.clone(),
                settings,
            },
            None => PluginHandlerContext::Provider { settings },
        };
        serde_json::to_string(&context).expect("typed plugin context serialises")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn an_override_is_layered_field_by_field_over_the_saved_default() {
        let section: PluginSettingsSection = serde_json::from_value(json!({
            "name": "editing", "label": "Editing", "varies_by": "model",
            "fields": {
                "mode": { "label": "Mode", "default": "manifest" },
                "width": { "label": "Width", "default": 80 },
                "added": { "label": "Added", "default": false },
            },
        }))
        .unwrap();
        let section_values = |values: serde_json::Value| -> PluginSettings {
            BTreeMap::from([(
                "editing".to_owned(),
                serde_json::from_value(values).unwrap(),
            )])
        };
        let saved = SavedPluginSettings {
            defaults: section_values(json!({ "mode": "saved", "width": 100, "added": true })),
            // Saved before `added` was declared, and with `width` of a type
            // the current declaration no longer accepts.
            overrides: BTreeMap::from([(
                PluginSettingsDimension::Model,
                BTreeMap::from([(
                    "fast".to_owned(),
                    section_values(json!({ "mode": "override", "width": "wide" })),
                )]),
            )]),
        };
        let resolved = |key| serde_json::to_value(saved.resolve(&section, key)).unwrap();
        assert_eq!(
            resolved(Some("fast")),
            json!({ "mode": "override", "width": 100, "added": true })
        );
        assert_eq!(
            resolved(Some("other")),
            json!({ "mode": "saved", "width": 100, "added": true })
        );
        assert_eq!(resolved(None), resolved(Some("other")));
    }
}
