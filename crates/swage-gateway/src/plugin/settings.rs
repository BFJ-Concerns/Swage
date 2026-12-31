//! Persisted defaults and catalogue overrides for plugin settings sections.

use std::collections::BTreeMap;

use swage_config::{ModelCatalogConfig, ResolvedConfig};
use swage_core::StorageError;
use swage_protocol::client::plugin::{
    PluginSettingValue, PluginSettingsDimension, PluginSettingsEdit, PluginSettingsSection,
    PluginSettingsSectionValues, SavePluginSettingsSection,
};
use swage_protocol::client::settings_choices::{SettingsCatalogue, SettingsChoicesResponse};
use swage_storage::{PluginSettingsRecord, model::plugin_settings_audit_state};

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
    let offered = crate::settings::choices::read(state)
        .await
        .map_err(|error| match error {
            swage_core::GatewayError::Storage(error) => PluginServiceError::Storage(error),
            other => PluginServiceError::Refused(format!(
                "What these settings may be chosen from could not be read, so nothing was saved: {other}"
            )),
        })?;
    state
        .plugins
        .save_settings_section(
            name,
            section,
            key,
            &state.active_config(),
            &offered,
            request,
            caller,
        )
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

/// Validate every field after applying edits. A field chosen from a catalogue is checked
/// against it only where the save changes the choice, so a choice that is
/// no longer offered does not prevent edits to other settings.
fn validate_settings(
    section: &PluginSettingsSection,
    values: &BTreeMap<String, PluginSettingValue>,
    current: &PluginSettingsSectionValues,
    offered: &SettingsChoicesResponse,
) -> Result<(), String> {
    section.validate_values(values)?;
    for (name, field) in &section.fields {
        if let (Some(catalogue), PluginSettingValue::Text(value)) = (field.selector, &values[name])
            && !value.is_empty()
            && values[name] != current.values[name]
            && !offered.offers(catalogue, value)
        {
            return Err(not_offered(catalogue, value, &field.label));
        }
    }
    Ok(())
}

/// Why a choice the installation does not offer was refused, and what to
/// choose in its place.
fn not_offered(catalogue: SettingsCatalogue, value: &str, label: &str) -> String {
    let noun = catalogue.noun();
    let mut noun_capitalised = noun.to_owned();
    noun_capitalised[..1].make_ascii_uppercase();
    let instead = match catalogue {
        SettingsCatalogue::CompletionModel => {
            "Choose an offered completion model or the conversation model.".to_owned()
        }
        _ => format!("Choose a {noun} the installation offers, or none."),
    };
    format!("{noun_capitalised} '{value}' is unavailable for {label}. {instead}")
}

pub(crate) fn is_completion_model(config: &ResolvedConfig, key: &str) -> bool {
    config
        .models
        .entries
        .get(key)
        .and_then(|model| config.providers.entries.get(&model.provider_id))
        .is_some_and(|provider| !provider.protocol.runs_installed_program())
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

/// What a field follows while the addressed values hold nothing for it.
fn followed(target: Target<'_>) -> &'static str {
    if target.is_some() {
        "the section default"
    } else {
        "the plugin's default"
    }
}

/// The recorded state of the addressed values, with what each field's
/// value is: `fixed` holds for a field the saved values fix in place, and
/// every other field follows a default, so a later change to that default
/// reaches it.
fn settings_state(
    section: &PluginSettingsSection,
    read: &PluginSettingsSectionValues,
    target: Target<'_>,
    origin: &str,
    fixed: impl Fn(&str) -> bool,
) -> serde_json::Value {
    let mut state = plugin_settings_audit_state(
        &section.name,
        Some(section),
        &serde_json::json!(read.values),
        read.revision,
        target.map(|(dimension, key)| (dimension.as_str(), key)),
        origin,
    );
    let value_is: serde_json::Map<_, _> = read
        .values
        .keys()
        .map(|name| {
            let words = if fixed(name) {
                "fixed in place by a save".to_owned()
            } else {
                format!("following {}", followed(target))
            };
            (name.clone(), serde_json::Value::String(words))
        })
        .collect();
    state["value_is"] = serde_json::Value::Object(value_is);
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
        key: Option<&str>,
        config: &ResolvedConfig,
        offered: &SettingsChoicesResponse,
        request: SavePluginSettingsSection,
        caller: ConfigChangeCaller<'_>,
    ) -> Result<PluginSettingsSectionValues, PluginServiceError> {
        let _saving = self.install_lock.lock().await;
        let mut values = match request.values {
            PluginSettingsEdit::Set(values) => Some(values),
            PluginSettingsEdit::Inherit(()) => None,
        };
        let (target, label, before, after, result, unchanged, newly_fixed) = {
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
            let target = target(declared, key.map(|key| (key, &config.models)))?;
            let current = read_values(plugin, active, declared, target);
            if let Some(baseline) = &request.baseline {
                if baseline.revision != current.revision
                    || (baseline.overridden == Some(true) && current.overridden != Some(true))
                    || (values.is_none() && baseline != &current)
                {
                    return Err(PluginServiceError::Stale(
                        "These plugin settings changed elsewhere. Reload them before saving."
                            .into(),
                    ));
                }
                if let Some(values) = &mut values {
                    // A caller supplies its edits. One that sends back a
                    // field as it read it, without naming it to be stored,
                    // leaves what the section holds for it now.
                    for (name, latest) in &current.values {
                        let as_read = values.get(name) == baseline.values.get(name)
                            && !request.store_as_sent.contains(name);
                        if !values.contains_key(name) || as_read {
                            values.insert(name.clone(), latest.clone());
                        }
                    }
                }
            }
            let saved = match target {
                Some((dimension, key)) => plugin.saved_settings.overrides_for(dimension, key),
                None => Some(&plugin.saved_settings.defaults),
            }
            .and_then(|sections| sections.get(section_name));
            let prior_origin = match (target, saved) {
                (_, None) => "defaults",
                (Some(_), Some(_)) => "override",
                (None, Some(_)) => "saved",
            };
            let (effective, origin) = if let Some(values) = &values {
                validate_settings(declared, values, &current, offered)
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
                    "Supply values to save the section defaults. Only a catalogue override can be cleared.".into(),
                ));
            };
            let result = PluginSettingsSectionValues {
                revision: request.revision,
                values: effective,
                overridden: target.map(|_| values.is_some()),
            };
            // Pinning inherited values is a change even when the values
            // match. Repeating an existing save or reset is not.
            let unchanged = saved == values.as_ref();
            // A saved value of another type than the field now declares is
            // not served, so the field follows the default as an unsaved
            // one does.
            let was_fixed = |name: &str| {
                saved
                    .and_then(|saved| saved.get(name))
                    .zip(declared.fields.get(name))
                    .is_some_and(|(saved, field)| saved.kind() == field.default.kind())
            };
            let newly_fixed: Vec<String> = declared
                .fields
                .iter()
                .filter(|(name, _)| values.is_some() && !was_fixed(name))
                .map(|(_, field)| field.label.clone())
                .collect();
            let before = settings_state(declared, &current, target, prior_origin, was_fixed);
            let after = settings_state(declared, &result, target, origin, |_| values.is_some());
            (
                target,
                declared.label.clone(),
                before,
                after,
                result,
                unchanged,
                newly_fixed,
            )
        };
        let secrets = self.check_setting_secrets(&result.values).await?;
        if unchanged {
            return Ok(result);
        }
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
        if !newly_fixed.is_empty() {
            summary.push_str(&format!(
                ". Now fixed at the saved value and no longer following {}: {}",
                followed(target),
                newly_fixed.join(", ")
            ));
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

#[cfg(test)]
mod tests {
    use super::*;
    use swage_protocol::client::plugin::PluginSettingField;
    use swage_protocol::client::settings_choices::{OfferedCatalogue, SettingsChoice};

    fn section() -> PluginSettingsSection {
        let field = |label: &str, selector| PluginSettingField {
            label: label.to_owned(),
            default: PluginSettingValue::Text(String::new()),
            selector,
        };
        PluginSettingsSection {
            name: "research".into(),
            label: "Research".into(),
            varies_by: None,
            fields: BTreeMap::from([
                (
                    "helper".to_owned(),
                    field("Helper tool", Some(SettingsCatalogue::Tool)),
                ),
                (
                    "voice".to_owned(),
                    field("Reading voice", Some(SettingsCatalogue::VoiceModel)),
                ),
                ("note".to_owned(), field("Note", None)),
            ]),
        }
    }

    fn values(helper: &str, voice: &str, note: &str) -> BTreeMap<String, PluginSettingValue> {
        [("helper", helper), ("voice", voice), ("note", note)]
            .into_iter()
            .map(|(name, value)| (name.to_owned(), PluginSettingValue::Text(value.to_owned())))
            .collect()
    }

    fn saved(helper: &str, voice: &str) -> PluginSettingsSectionValues {
        PluginSettingsSectionValues {
            revision: 1,
            values: values(helper, voice, ""),
            overridden: None,
        }
    }

    /// The installation has one tool and lists no voice model.
    fn offered() -> SettingsChoicesResponse {
        SettingsChoicesResponse {
            tool_grants: vec![],
            unavailable_tool_names: None,
            catalogues: vec![OfferedCatalogue {
                catalogue: SettingsCatalogue::Tool,
                choices: vec![SettingsChoice::named("web_search")],
            }],
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_plugin_can_keep_an_old_grant_but_can_only_select_a_callable_tool() {
        let (state, _) = crate::test_support::sqlite_state_with_session().await;
        state.replace_tool_dispatcher(crate::tool::ToolDispatcher::allow_all([
            std::sync::Arc::new(crate::tool::workflows::SCRIPTS)
                as std::sync::Arc<dyn crate::tool::Tool>,
        ]));
        let offered = crate::settings::choices::read(&state).await.unwrap();
        let change = |old, new| {
            validate_settings(
                &section(),
                &values(new, "", "edited"),
                &saved(old, ""),
                &offered,
            )
        };
        assert!(change("", "workflow_save").is_err());
        assert!(change("workflow_save", "workflow_save").is_ok());
        assert!(change("workflow_save", "workflow_scripts").is_ok());
    }

    #[test]
    fn a_field_takes_what_its_own_catalogue_offers_or_nothing() {
        let check = |helper, voice| {
            validate_settings(
                &section(),
                &values(helper, voice, "kept"),
                &saved("", ""),
                &offered(),
            )
        };
        assert_eq!(check("web_search", ""), Ok(()));
        assert_eq!(check("", ""), Ok(()));
        assert_eq!(
            check("file_shred", ""),
            Err(
                "Tool 'file_shred' is unavailable for Helper tool. Choose a tool the \
                 installation offers, or none."
                    .to_owned()
            )
        );
        // What another catalogue offers is no choice for this field.
        assert_eq!(
            check("", "web_search"),
            Err(
                "Model 'web_search' is unavailable for Reading voice. Choose a model the \
                 installation offers, or none."
                    .to_owned()
            )
        );
    }

    #[test]
    fn a_choice_no_longer_offered_holds_up_no_other_edit_and_cannot_be_put_back() {
        let section = section();
        // The saved tool has gone; the note beside it can still be edited.
        assert_eq!(
            validate_settings(
                &section,
                &values("gone_tool", "", "edited"),
                &saved("gone_tool", ""),
                &offered(),
            ),
            Ok(())
        );
        // Once cleared, a stale form cannot name it again.
        assert!(
            validate_settings(
                &section,
                &values("gone_tool", "", "edited"),
                &saved("", ""),
                &offered(),
            )
            .is_err()
        );
    }

    #[test]
    fn a_completion_model_refusal_names_the_conversation_model_as_the_way_out() {
        assert_eq!(
            not_offered(
                SettingsCatalogue::CompletionModel,
                "local/off",
                "Writer model"
            ),
            "Model 'local/off' is unavailable for Writer model. Choose an offered completion \
             model or the conversation model."
        );
    }
}
