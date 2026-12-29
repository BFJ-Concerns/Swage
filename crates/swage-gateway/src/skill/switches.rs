//! Which skills are switched on for the install.
//!
//! A skill nobody has switched is as it is declared: a shipped skill as
//! Swage ships it ([`crate::shipped_skills::ShippedSkill::on_by_default`]),
//! a skill authored on this install on. A person switches one on or off in
//! Settings → Skills, or an agent they allow does through the `skill`
//! resource's route; the choice is kept in the store with its record, and
//! a skill switched off is left out of everything that discovers skills
//! for a turn: the catalogue a model reads, slash commands, activation, a
//! delegated or workflow call that asks for it, and its workflows.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use serde_json::json;
use swage_config::skill::SkillDefinition;
use swage_core::{GatewayError, StorageError};
use swage_storage::store::Storage;

use crate::config_change::{ConfigChange, ConfigChangeCaller, config_change_event};
use crate::error::ApiError;

/// The install's switches as they stand: each choice a person has made, by
/// skill name.
#[derive(Debug, Clone, Default)]
pub(crate) struct SkillSwitches {
    chosen: HashMap<String, bool>,
}

impl SkillSwitches {
    /// Whether `skill` is switched on: as a person chose, or as declared.
    pub(crate) fn is_on(&self, skill: &SkillDefinition) -> bool {
        self.chosen
            .get(&skill.name)
            .copied()
            .unwrap_or_else(|| declared_on(skill))
    }

    /// These switches with `skill` switched as given.
    #[cfg(test)]
    pub(crate) fn with(mut self, skill: &str, switched_on: bool) -> Self {
        self.chosen.insert(skill.to_owned(), switched_on);
        self
    }
}

/// Whether `skill` is on where nobody has switched it.
fn declared_on(skill: &SkillDefinition) -> bool {
    !skill.shipped
        || crate::shipped_skills::find_by_name(&skill.name)
            .is_none_or(|shipped| shipped.on_by_default)
}

/// The switches, kept in the store and held here for every reader.
pub struct SkillSwitchService {
    storage: Arc<dyn Storage>,
    current: RwLock<Arc<SkillSwitches>>,
    changing: tokio::sync::Mutex<()>,
}

impl SkillSwitchService {
    pub(crate) fn new(storage: Arc<dyn Storage>) -> Self {
        Self {
            storage,
            current: RwLock::new(Arc::default()),
            changing: tokio::sync::Mutex::new(()),
        }
    }

    /// Read the switches from the store, as the gateway starts.
    pub(crate) async fn load(&self) -> Result<(), StorageError> {
        let _changing = self.changing.lock().await;
        let chosen = self
            .storage
            .list_skill_switches()
            .await?
            .into_iter()
            .map(|switch| (switch.skill_name, switch.switched_on))
            .collect();
        *self.write() = Arc::new(SkillSwitches { chosen });
        Ok(())
    }

    /// The switches as they stand now.
    pub(crate) fn current(&self) -> Arc<SkillSwitches> {
        Arc::clone(
            &self
                .current
                .read()
                .unwrap_or_else(|error| error.into_inner()),
        )
    }

    /// Switch each of `skills` on or off without the store, for a test that
    /// needs them other than as a fresh install has them.
    #[cfg(test)]
    pub(crate) fn switch_unrecorded(&self, skills: &[(&str, bool)]) {
        let mut next = (*self.current()).clone();
        for (skill, switched_on) in skills {
            next.chosen.insert((*skill).to_owned(), *switched_on);
        }
        *self.write() = Arc::new(next);
    }

    /// Switch `skill` on or off for the install, recorded against `caller`.
    /// The choice and its record are written together, so a choice that
    /// cannot be recorded is not made.
    pub(crate) async fn set(
        &self,
        skill: &SkillDefinition,
        switched_on: bool,
        caller: ConfigChangeCaller<'_>,
    ) -> Result<(), ApiError> {
        let _changing = self.changing.lock().await;
        let was_on = self.current().is_on(skill);
        let (source, session_id) = caller.audit_fields();
        let summary = format!(
            "switched skill '{}' {}",
            skill.name,
            if switched_on { "on" } else { "off" }
        );
        let event = config_change_event(ConfigChange {
            entity_kind: swage_tool::configuration::SKILL.kind(),
            entity_id: &skill.name,
            action: "switch_skill",
            source,
            session_id,
            summary: &summary,
            prior_state: Some(json!({ "switched_on": was_on })),
            new_state: Some(json!({ "switched_on": switched_on })),
        });
        self.storage
            .set_skill_switch(&skill.name, switched_on, event)
            .await
            .map_err(|error| ApiError::from(GatewayError::Storage(error)))?;
        let mut next = (*self.current()).clone();
        next.chosen.insert(skill.name.clone(), switched_on);
        *self.write() = Arc::new(next);
        Ok(())
    }

    fn write(&self) -> std::sync::RwLockWriteGuard<'_, Arc<SkillSwitches>> {
        self.current
            .write()
            .unwrap_or_else(|error| error.into_inner())
    }
}
