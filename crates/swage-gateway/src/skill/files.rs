//! The effective skill directories supplied to one turn. Native file tools
//! and the sandbox consult the same record, including activations made
//! between calls. Each turn starts afresh from its agent and session.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use swage_config::skill::SkillDefinition;
use swage_context::skills::ActiveSkill;

use crate::state::AppState;

type Snapshots = BTreeMap<(PathBuf, String), tempfile::TempDir>;

#[derive(Clone, Default)]
pub(crate) struct TurnSkillFiles {
    pub(super) active: Arc<RwLock<BTreeMap<String, PathBuf>>>,
    pub(super) snapshots: Arc<RwLock<Snapshots>>,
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
