//! The effective skill directories supplied to one turn. Native file tools
//! and the sandbox consult the same record, including activations made
//! between calls. Each turn starts afresh from its agent and session.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use swage_config::skill::SkillDefinition;
use swage_context::skills::{ActiveSkill, CarriedBy};
use swage_core::ChatMessage;

use crate::state::AppState;

type Snapshots = BTreeMap<(PathBuf, String), tempfile::TempDir>;

#[derive(Clone, Default)]
pub(crate) struct TurnSkillFiles {
    pub(super) active: Arc<RwLock<BTreeMap<String, PathBuf>>>,
    pub(super) snapshots: Arc<RwLock<Snapshots>>,
    /// The skills whose instructions the model has before it, as it was
    /// given them, and where they are.
    carried: Arc<RwLock<BTreeMap<String, (serde_json::Value, CarriedBy)>>>,
}

impl TurnSkillFiles {
    pub(crate) fn set_active(&self, skills: &[ActiveSkill]) -> bool {
        let next = skills
            .iter()
            .map(|skill| (skill.name.clone(), skill.source_directory.clone()))
            .collect();
        let mut dirs = self
            .active
            .write()
            .expect("skill directories lock poisoned");
        if *dirs == next {
            return false;
        }
        *dirs = next;
        true
    }

    /// Note which of the `active` skills `messages`, the turn's first
    /// request, carry whole.
    pub(crate) fn set_carried(&self, active: &[ActiveSkill], messages: &[ChatMessage]) {
        *self.carried.write().expect("carried skills lock poisoned") = active
            .iter()
            .filter_map(|skill| {
                let place = skill.carried_by(messages)?;
                Some((skill.name.clone(), (skill.activation_result(), place)))
            })
            .collect();
    }

    /// Where the model has `skill`'s instructions as they now stand, in which
    /// case a call that loads it has no need to repeat them.
    pub(crate) fn carried(&self, skill: &ActiveSkill) -> Option<CarriedBy> {
        let carried = self.carried.read().expect("carried skills lock poisoned");
        carried
            .get(&skill.name)
            .filter(|(held, _)| *held == skill.activation_result())
            .map(|(_, place)| *place)
    }

    /// Note a skill's instructions where `content`, the answer the model was
    /// given to a call of its own, holds them. A call that loads a skill
    /// notes nothing itself, since its answer may go elsewhere.
    pub(crate) fn model_answered(&self, content: &str) {
        let Some(result) = swage_context::skills::activation_result_in(content) else {
            return;
        };
        let name = result["name"].as_str().unwrap_or_default().to_owned();
        self.carried
            .write()
            .expect("carried skills lock poisoned")
            .insert(name, (result, CarriedBy::Conversation));
    }

    /// The conversation was cut or summarised to `messages`, which may no
    /// longer hold the instructions that stood in it.
    pub(crate) fn conversation_compacted(&self, messages: &[ChatMessage]) {
        self.carried
            .write()
            .expect("carried skills lock poisoned")
            .retain(|_, (result, place)| {
                let now = swage_context::skills::carried_by(result, messages);
                *place = now.unwrap_or(*place);
                now.is_some()
            });
    }

    pub(crate) fn activate(&self, state: &AppState, skill: &SkillDefinition) {
        let Some(directory) = skill.source_path.parent() else {
            return;
        };
        let old = self
            .active
            .write()
            .expect("skill directories lock poisoned")
            .insert(skill.name.clone(), directory.to_owned());
        if old.as_deref() != Some(directory) {
            state.sandbox_grants.changed();
        }
    }

    /// The shipped projection has its own read-only grant. Only a discovered
    /// skills/<name> directory can open a further hole in the data-root mask.
    /// Reject links anywhere below that root, including a linked skills tree.
    pub(crate) fn read_roots(&self, data_root: &Path) -> Vec<PathBuf> {
        let dirs = self.active.read().expect("skill directories lock poisoned");
        if dirs.is_empty() {
            return Vec::new();
        }
        let Ok(root) = data_root.canonicalize() else {
            return Vec::new();
        };
        dirs.iter()
            .filter_map(|(name, dir)| {
                let relative = dir.strip_prefix(data_root).ok()?;
                if !relative.ends_with(Path::new("skills").join(name)) {
                    return None;
                }
                let expected = root.join(relative);
                let resolved = dir.canonicalize().ok()?;
                (resolved == expected && resolved.is_dir()).then_some(resolved)
            })
            .chain(
                self.snapshots
                    .read()
                    .expect("skill snapshots lock poisoned")
                    .iter()
                    .filter(|((dir, _), _)| dirs.values().any(|active| active == dir))
                    .map(|(_, snapshot)| snapshot.path().to_owned()),
            )
            .collect()
    }
}
