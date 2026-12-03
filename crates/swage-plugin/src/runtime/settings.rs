//! The settings snapshot queued with each isolate invocation.

use std::sync::RwLock;

use swage_protocol::client::plugin::PluginSettingsSection;
use swage_protocol::plugin::isolate::PluginHandlerContext;
pub use swage_protocol::plugin::isolate::PluginSettings;

use super::InvocationContext;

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
        let settings = self.values.read().expect("plugin settings lock").clone();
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
