//! A turn can lose a judge but cannot acquire one. Register the turn under
//! the same lock as the read of the serving revision and its scope.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, Weak};

use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{InstalledPlugin, PluginService};

pub(crate) struct JudgeGrant {
    topic: Option<Uuid>,
    pub candidate: bool,
    pub revision: u32,
    pub withdrawn: CancellationToken,
}

#[derive(Default)]
pub(super) struct JudgeGrants(Mutex<Vec<Weak<JudgeGrant>>>);

impl JudgeGrants {
    pub(super) fn retain(&self, enabled: impl Fn(Option<Uuid>) -> bool) {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|weak| {
                let Some(grant) = weak.upgrade() else {
                    return false;
                };
                if enabled(grant.topic) {
                    return true;
                }
                grant.withdrawn.cancel();
                false
            });
    }
}

impl Drop for JudgeGrants {
    fn drop(&mut self) {
        self.retain(|_| false);
    }
}

impl InstalledPlugin {
    fn judge_grant(
        &self,
        topic: Option<Uuid>,
        parent: &CancellationToken,
    ) -> Option<Arc<JudgeGrant>> {
        let (active, _) = self.eligible_execution(topic)?;
        if !active.provides_slot("judge") {
            return None;
        }
        let grant = Arc::new(JudgeGrant {
            topic,
            candidate: active.manifest.shares_location("slot.judge"),
            revision: active.record.revision,
            withdrawn: parent.child_token(),
        });
        let mut held = self.judges.0.lock().unwrap_or_else(|e| e.into_inner());
        held.retain(|weak| weak.strong_count() != 0);
        held.push(Arc::downgrade(&grant));
        Some(grant)
    }
}

impl PluginService {
    /// A variant serves in the named plugin's place, so withdrawing either
    /// ends its authority. Other topics and other variants keep theirs.
    pub(crate) fn judges(
        &self,
        named: &str,
        topic: Option<Uuid>,
        withdrawal: &CancellationToken,
    ) -> Option<BTreeMap<String, Arc<JudgeGrant>>> {
        let installed = self.read();
        let chosen = installed.get(named)?.judge_grant(topic, withdrawal)?;
        let mut judges = BTreeMap::new();
        for (name, plugin) in installed.iter() {
            if name != named
                && plugin
                    .active
                    .as_ref()
                    .is_some_and(|a| a.manifest.shares_location("slot.judge"))
                && let Some(grant) = plugin.judge_grant(topic, &chosen.withdrawn)
            {
                judges.insert(name.clone(), grant);
            }
        }
        judges.insert(named.to_owned(), chosen);
        Some(judges)
    }
}
