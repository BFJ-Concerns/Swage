//! Persisted defaults and catalogue overrides for plugin settings sections.

use std::collections::BTreeMap;

use swage_config::ModelCatalogConfig;
use swage_core::StorageError;
use swage_protocol::client::plugin::{
    PluginSettingValue, PluginSettingsDimension, PluginSettingsEdit, PluginSettingsSection,
    PluginSettingsSectionValues, SavePluginSettingsSection,
};
use swage_storage::PluginSettingsRecord;

use super::{ActivePlugin, InstalledPlugin, PluginService, PluginServiceError};
use crate::config_change::{ConfigChange, ConfigChangeCaller, config_change_event};
use crate::state::AppState;

const PLUGIN_SETTINGS: &str = swage_tool::configuration::PLUGIN_SETTINGS.kind();

/// Catalogue keys are checked against the same current configuration used
/// by Settings, under the lock held for catalogue changes.
pub async fn read(
    state: &AppState,
    name: &str,
    section: &str,
    key: Option<&str>,
) -> Result<PluginSettingsSectionValues, PluginServiceError> {
    let _config = state.config_updates.lock().await;
    let catalogue = key.map(|_| state.active_config().models);
    state
        .plugins
        .settings_section_values(name, section, key.zip(catalogue.as_ref()))
        .await
}

pub async fn save(
    state: &AppState,
    name: &str,
    section: &str,
    key: Option<&str>,
    request: SavePluginSettingsSection,
    caller: ConfigChangeCaller<'_>,
) -> Result<PluginSettingsSectionValues, PluginServiceError> {
    let _config = state.config_updates.lock().await;
    let catalogue = key.map(|_| state.active_config().models);
    state
        .plugins
        .save_settings_section(name, section, key.zip(catalogue.as_ref()), request, caller)
        .await
}

pub(super) fn load_saved(plugin: &mut InstalledPlugin, row: &PluginSettingsRecord) {
    let saved = &mut plugin.saved_settings;
    let values = match serde_json::from_value(row.values.clone()) {
        Ok(values) => values,
        Err(error) => {
            tracing::warn!(plugin = %row.plugin_name, section = %row.section, %error, "saved plugin settings do not read");
            return;
        }
    };
    let sections = if row.dimension.is_empty() {
        &mut saved.defaults
    } else {
        let Ok(dimension) = serde_json::from_value(serde_json::json!(&row.dimension)) else {
            tracing::warn!(plugin = %row.plugin_name, dimension = %row.dimension, "unknown plugin settings dimension");
            return;
        };
        saved
            .overrides
            .entry(dimension)
            .or_default()
            .entry(row.target_key.clone())
            .or_default()
    };
    sections.insert(row.section.clone(), values);
}

fn section<'a>(
    active: &'a ActivePlugin,
    name: &str,
) -> Result<&'a PluginSettingsSection, PluginServiceError> {
    active.settings_section(name).ok_or_else(|| {
        PluginServiceError::Refused(format!(
            "plugin '{}' declares no settings section '{name}'",
            active.manifest.name,
        ))
    })
}

type Selection<'a> = Option<(&'a str, &'a ModelCatalogConfig)>;
type Target<'a> = Option<(PluginSettingsDimension, &'a str)>;

fn target<'a>(
    section: &PluginSettingsSection,
    selection: Selection<'a>,
) -> Result<Target<'a>, PluginServiceError> {
    let Some((key, models)) = selection else {
        return Ok(None);
    };
    let dimension = section.varies_by.ok_or_else(|| {
        PluginServiceError::Refused(format!(
            "settings section '{}' has shared values. Omit the catalogue key.",
            section.name,
        ))
    })?;
    let known = match dimension {
        PluginSettingsDimension::Model => models.entries.contains_key(key),
    };
    if key.is_empty() || !known {
        return Err(PluginServiceError::Refused(format!(
            "unknown {} catalogue key '{key}'. Choose a configured catalogue key.",
            dimension.as_str(),
        )));
    }
    Ok(Some((dimension, key)))
}

fn read_values(
    plugin: &InstalledPlugin,
    active: &ActivePlugin,
    section: &PluginSettingsSection,
    target: Target<'_>,
) -> PluginSettingsSectionValues {
    PluginSettingsSectionValues {
        revision: active.record.revision,
        values: plugin
            .saved_settings
            .resolve(section, target.map(|(_, key)| key)),
        overridden: target.map(|(dimension, key)| {
            plugin
                .saved_settings
                .overrides_for(dimension, key)
                .is_some_and(|sections| sections.contains_key(&section.name))
        }),
    }
}

fn settings_state(
    section: &PluginSettingsSection,
    read: &PluginSettingsSectionValues,
    target: Target<'_>,
    origin: &str,
) -> serde_json::Value {
    let fields: serde_json::Map<String, serde_json::Value> = section
        .fields
        .iter()
        .map(|(name, field)| {
            (
                name.clone(),
                serde_json::json!({ "label": field.label, "value": read.values.get(name) }),
            )
        })
        .collect();
    let mut state = serde_json::json!({
        "revision": read.revision,
        "section": section.name,
        "label": section.label,
        "values": origin,
        "fields": fields,
    });
    if let Some((dimension, key)) = target {
        state["target"] = serde_json::json!({ "dimension": dimension, "key": key });
    }
    state
}

impl PluginService {
    pub(super) async fn settings_section_values(
        &self,
        name: &str,
        section_name: &str,
        selection: Selection<'_>,
    ) -> Result<PluginSettingsSectionValues, PluginServiceError> {
        let values = {
            let installed = self.read();
            let plugin = installed
                .get(name)
                .ok_or_else(|| PluginServiceError::NotFound(name.to_owned()))?;
            let active = plugin.require_active()?;
            let declared = section(active, section_name)?;
            read_values(plugin, active, declared, target(declared, selection)?)
        };
        self.check_setting_secrets(&values.values).await?;
        Ok(values)
    }

    /// Refuse registered secret material before returning or storing ordinary settings.
    async fn check_setting_secrets(
        &self,
        values: &BTreeMap<String, PluginSettingValue>,
    ) -> Result<Vec<String>, PluginServiceError> {
        let manager = crate::secret::SecretManager::new(std::sync::Arc::clone(&self.storage));
        let secrets = crate::turn::registered_secret_values(&manager).await?;
        let document = serde_json::json!(values);
        if !secrets.is_empty()
            && swage_core::secret_masking::mask_record_text(&mut document.to_string(), &secrets)
        {
            return Err(PluginServiceError::Refused(
                "Plugin settings contain registered secret material. Keep credentials in the secret store.".into(),
            ));
        }
        Ok(secrets)
    }

    pub(super) async fn save_settings_section(
        &self,
        name: &str,
        section_name: &str,
        selection: Selection<'_>,
        request: SavePluginSettingsSection,
        caller: ConfigChangeCaller<'_>,
    ) -> Result<PluginSettingsSectionValues, PluginServiceError> {
        let _saving = self.install_lock.lock().await;
        let values = match request.values {
            PluginSettingsEdit::Set(values) => Some(values),
            PluginSettingsEdit::Inherit(()) => None,
        };
        let (target, label, before, after, result) = {
            let installed = self.read();
            let plugin = installed
                .get(name)
                .ok_or_else(|| PluginServiceError::NotFound(name.to_owned()))?;
            let active = plugin.require_active()?;
            if request.revision != active.record.revision {
                return Err(PluginServiceError::Stale(format!(
                    "plugin '{name}' is now at revision {}; these settings were edited for revision {}. Reload them and save again",
                    active.record.revision, request.revision
                )));
            }
            let declared = section(active, section_name)?;
            let target = target(declared, selection)?;
            let current = read_values(plugin, active, declared, target);
            let prior_origin = match current.overridden {
                Some(true) => "override",
                Some(false) => "defaults",
                None if plugin.saved_settings.defaults.contains_key(section_name) => "saved",
                None => "defaults",
            };
            let (effective, origin) = if let Some(values) = &values {
                declared
                    .validate_values(values)
                    .map_err(PluginServiceError::Refused)?;
                (
                    values.clone(),
                    if target.is_some() {
                        "override"
                    } else {
                        "saved"
                    },
                )
            } else if target.is_some() {
                (plugin.saved_settings.resolve(declared, None), "defaults")
            } else {
                return Err(PluginServiceError::Refused(
                    "Supply all fields to save the section defaults. Only a catalogue override can be cleared.".into(),
                ));
            };
            let result = PluginSettingsSectionValues {
                revision: request.revision,
                values: effective,
                overridden: target.map(|_| values.is_some()),
            };
            let before = settings_state(declared, &current, target, prior_origin);
            let after = settings_state(declared, &result, target, origin);
            (target, declared.label.clone(), before, after, result)
        };
        let secrets = self.check_setting_secrets(&result.values).await?;
        let stored = values.as_ref().map(|values| serde_json::json!(values));
        let (source, session_id) = caller.audit_fields();
        let mut entity = format!("{name}/{section_name}");
        let mut summary = format!("Saved {label} settings of plugin {name}");
        let action = if stored.is_some() {
            "save_plugin_settings"
        } else {
            "clear_plugin_settings_override"
        };
        if let Some((dimension, key)) = target {
            entity.push_str(&format!("/{}/{key}", dimension.as_str()));
            summary = if stored.is_some() {
                format!("{summary}, {} '{key}'", dimension.as_str())
            } else {
                format!(
                    "Returned {label} settings of plugin {name} for {} '{key}' to defaults",
                    dimension.as_str()
                )
            };
        }
        let mut event = config_change_event(ConfigChange {
            entity_kind: PLUGIN_SETTINGS,
            entity_id: &entity,
            action,
            source,
            session_id,
            summary: &summary,
            prior_state: Some(before),
            new_state: Some(after),
        });
        // A file-backed secret can acquire material already held in settings.
        swage_core::secret_masking::mask_json_strings(&mut event.metadata, &secrets);
        self.storage
            .save_plugin_settings(
                name,
                section_name,
                target.map(|(dimension, key)| (dimension.as_str(), key)),
                request.revision,
                stored,
                event,
            )
            .await?;
        let mut installed = self.write();
        let plugin = installed
            .get_mut(name)
            .expect("installed plugin held by install lock");
        match target {
            None => {
                let values = values.expect("default save requires values");
                plugin
                    .saved_settings
                    .defaults
                    .insert(section_name.to_owned(), values);
            }
            Some((dimension, key)) => {
                let overrides = plugin
                    .saved_settings
                    .overrides
                    .entry(dimension)
                    .or_default();
                if let Some(values) = values {
                    overrides
                        .entry(key.to_owned())
                        .or_default()
                        .insert(section_name.to_owned(), values);
                } else if let Some(sections) = overrides.get_mut(key) {
                    sections.remove(section_name);
                    if sections.is_empty() {
                        overrides.remove(key);
                    }
                }
            }
        }
        plugin.publish_settings();
        Ok(result)
    }

    pub(crate) async fn prune_model_settings(
        &self,
        models: &ModelCatalogConfig,
    ) -> Result<(), StorageError> {
        let _saving = self.install_lock.lock().await;
        let dimension = PluginSettingsDimension::Model;
        let kept = models.keys_with_settings();
        // Never serve removed keys, even if durable cleanup needs a retry.
        for plugin in self.write().values_mut() {
            if let Some(overrides) = plugin.saved_settings.overrides.get_mut(&dimension) {
                let before = overrides.len();
                overrides.retain(|key, _| kept.contains(key));
                if overrides.len() != before {
                    plugin.publish_settings();
                }
            }
        }
        // The store masks each discarded value with the registered secret
        // values it holds. Read them first: at startup it holds none yet, and
        // a file-backed secret may have changed since they were last read.
        let manager = crate::secret::SecretManager::new(std::sync::Arc::clone(&self.storage));
        crate::turn::registered_secret_values(&manager).await?;
        self.storage
            .prune_plugin_settings(dimension.as_str(), kept.into_iter().collect())
            .await
    }
}
