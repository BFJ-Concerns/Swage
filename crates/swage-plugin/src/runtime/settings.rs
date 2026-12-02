//! The settings snapshot queued with each isolate invocation.

use std::{collections::BTreeMap, sync::RwLock};

use serde::Serialize;
use swage_protocol::client::plugin::{PluginSettingValue, PluginSettingsSection};

use super::InvocationContext;

pub type PluginSettings = BTreeMap<String, BTreeMap<String, PluginSettingValue>>;

pub(super) struct InvocationSettings {
    sections: Vec<PluginSettingsSection>,
    values: RwLock<PluginSettings>,
}

impl InvocationSettings {
    pub(super) fn new(sections: Vec<PluginSettingsSection>) -> Self {
        let settings = Self {
            sections,
            values: RwLock::default(),
        };
        settings.replace(&PluginSettings::new());
        settings
    }

    pub(super) fn replace(&self, saved: &PluginSettings) {
        let resolved = self
            .sections
            .iter()
            .map(|section| {
                (
                    section.name.clone(),
                    section.resolved_values(saved.get(&section.name)),
                )
            })
            .collect();
        *self.values.write().expect("plugin settings lock") = resolved;
    }

    /// Provider translations can read settings without a session host.
    pub(super) fn context_json(&self, session: Option<&InvocationContext>) -> String {
        #[derive(Serialize)]
        struct HandlerContext<'a> {
            #[serde(flatten)]
            session: Option<&'a InvocationContext>,
            settings: &'a PluginSettings,
        }
        serde_json::to_string(&HandlerContext {
            session,
            settings: &self.values.read().expect("plugin settings lock"),
        })
        .expect("typed plugin context serialises")
    }
}
