//! The turn-graph placements installed packages declare in their manifests'
//! `[graph]` table, as the turn graph composes them.

use swage_protocol::client::turn_graph::{GraphPlacement, PlacementSource};
use uuid::Uuid;

use super::PluginService;

impl PluginService {
    /// Moves whenever the installed set changes: an install, a change of
    /// enablement, a reload.
    pub fn generation(&self) -> u64 {
        self.generation.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// The placements each package declares, by package name, for every
    /// package that loaded and is enabled in at least one scope. A package
    /// switched off everywhere, or one that failed to load, places nothing.
    pub fn declared_placements(&self) -> Vec<(PlacementSource, Vec<GraphPlacement>)> {
        self.read()
            .values()
            .filter(|plugin| {
                plugin.execution.is_ok()
                    && (plugin.enabled_for_install || !plugin.enabled_topics.is_empty())
            })
            .map(|plugin| {
                (
                    PlacementSource {
                        plugin: plugin.manifest.name.clone(),
                        revision: plugin.active.revision,
                    },
                    plugin.manifest.graph.placements(),
                )
            })
            .filter(|(_, placements)| !placements.is_empty())
            .collect()
    }

    /// Whether the package revision that declared a placement still serves
    /// a session in `topic_id` (none: the general scope): installed,
    /// serving that revision, and enabled there.
    pub fn serves_placement(&self, source: &PlacementSource, topic_id: Option<Uuid>) -> bool {
        self.execution_of(&source.plugin, topic_id)
            .is_some_and(|(revision, _)| revision == source.revision)
    }
}
