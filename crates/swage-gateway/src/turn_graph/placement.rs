//! The placements packages declare, composed into the active revision.
//!
//! A package's manifest may say where it attaches in the turn graph (its
//! `[graph]` table): added steps before or after a slot, and hooks at a
//! point. The revision stays the owner's record; what a turn serves is the
//! active revision with every serving package's placements composed in, and
//! a turn runs a placed step or hook only where its package serves — the
//! same per-scope switch as the package's tools.
//!
//! The composition is remade whenever the active revision or the installed
//! set changes, and each change to what it places is one
//! `turn_graph_placements_changed` audit event naming every placement, the
//! package revision that declared it, what became of it and since when.
//! What serves a turn or changes the graph remakes it and records so;
//! reading the graph shows what it would come to and records nothing.
//!
//! Composing follows fixed rules, so two packages compose without either
//! knowing of the other:
//!
//! - **Order.** Packages are taken by name, and each package's placements in
//!   the order its manifest declares them. A placed step runs after the
//!   revision's own steps on the same side of its slot and after the steps
//!   placed before it; a placed hook runs after the hooks already at its
//!   point. An owner who wants another order places the step or attaches
//!   the hook in a revision, which takes it over.
//! - **The revision's choices win.** A revision whose live steps place a
//!   step with the declared ID and the package as its filler, or that
//!   attaches the package at the declared point, takes the placement over:
//!   the revision's placement serves and the declaration adds nothing. A
//!   step ID the revision gives to anything else, or that a shadow branch
//!   holds whatever its filler, refuses the declaration. A revision that lists the
//!   package under `declined_placements` takes none of its placements.
//! - **Validation.** Each placement is held to the rules a revision is: the
//!   composition with it added must validate, and a placement that does not
//!   is refused with the validator's reason, the rest composing without it.
//! - **Bodies stay the revision's.** A manifest cannot name a slot's body;
//!   which filler serves a body is chosen by a revision, or per scope
//!   through the experimentation seam at `slot.<slot>`.

use std::sync::Arc;

use swage_protocol::client::turn_graph::{
    DeclaredPlacement, GraphPlacement, HookAttachment, PlacementOutcome, PlacementSource,
    StepFiller, StepPosition, TurnGraph, TurnStep,
};
use swage_storage::model::AuditEventFilter;
use uuid::Uuid;

use super::{ActiveGraph, Checking, TurnGraphService};

/// The audit event recording each change to what the packages place.
pub const PLACEMENTS_CHANGED: &str = "turn_graph_placements_changed";

/// The active revision with the placements composed in, and what became of
/// each declared placement.
pub struct Composition {
    /// The installed-set generation and the active revision it was made
    /// against; none before the first composition.
    key: Option<(u64, u32)>,
    pub graph: Arc<ActiveGraph>,
    pub placements: Vec<DeclaredPlacement>,
}

impl Composition {
    pub(super) fn unmade() -> Self {
        Self {
            key: None,
            graph: Arc::new(ActiveGraph {
                revision: 0,
                graph: TurnGraph::shipped(),
            }),
            placements: Vec::new(),
        }
    }
}

impl TurnGraphService {
    /// What a turn in `topic_id` (none: the general scope) serves: the
    /// active revision with the placements of every package serving there.
    pub async fn served(&self, topic_id: Option<Uuid>) -> Arc<ActiveGraph> {
        let composition = self.composition().await;
        let graph = &composition.graph;
        let serves = |placed_by: Option<&PlacementSource>| {
            placed_by.is_none_or(|source| self.plugins.serves_placement(source, topic_id))
        };
        if graph
            .graph
            .steps
            .iter()
            .all(|step| serves(step.placed_by.as_ref()))
            && graph
                .graph
                .hooks
                .iter()
                .all(|hook| serves(hook.placed_by.as_ref()))
        {
            return Arc::clone(graph);
        }
        let mut scoped = graph.graph.clone();
        scoped.steps.retain(|step| serves(step.placed_by.as_ref()));
        scoped.hooks.retain(|hook| serves(hook.placed_by.as_ref()));
        Arc::new(ActiveGraph {
            revision: graph.revision,
            graph: scoped,
        })
    }

    /// Every placement a serving package declares, with what became of it
    /// against the active revision.
    pub async fn placements(&self) -> Vec<DeclaredPlacement> {
        self.composition().await.placements.clone()
    }

    /// What [`Self::placements`] would answer, for someone only reading it:
    /// nothing is kept or recorded.
    pub async fn placements_as_read(&self) -> Vec<DeclaredPlacement> {
        self.composition_as_read().await.placements.clone()
    }

    /// The composition as it stands, remade first when the active revision
    /// or the installed set moved since it was made.
    pub(super) async fn composition(&self) -> Arc<Composition> {
        let current = self.read_composition();
        if current.key == Some(self.composition_key()) {
            return current;
        }
        let _changing = self.change_lock.lock().await;
        self.compose().await
    }

    /// The composition for someone reading it: as it stands, or as it would
    /// be remade now. Nothing is kept or recorded, so a stale one is
    /// recorded by what next serves or changes the graph.
    pub(super) async fn composition_as_read(&self) -> Arc<Composition> {
        let current = self.read_composition();
        let key = self.composition_key();
        if current.key == Some(key) {
            return current;
        }
        Arc::new(self.remade(key, &current).await)
    }

    /// Remake the composition when it is stale and record what changed.
    /// The caller holds the change lock.
    pub(super) async fn compose(&self) -> Arc<Composition> {
        let key = self.composition_key();
        let previous = self.read_composition();
        if previous.key == Some(key) {
            return previous;
        }
        let composition = Arc::new(self.remade(key, &previous).await);
        if composition.placements != previous.placements {
            self.record_placements(
                composition.graph.revision,
                &previous.placements,
                &composition,
            )
            .await;
        }
        *self
            .composition
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Arc::clone(&composition);
        composition
    }

    /// The active revision with every declared placement composed in, each
    /// outcome `previous` already held keeping the time it was reached.
    async fn remade(&self, key: (u64, u32), previous: &Composition) -> Composition {
        let active = self.active();
        let mut composed = active.graph.clone();
        let mut placements = Vec::new();
        let now = chrono::Utc::now().to_rfc3339();
        for (source, declared) in self.plugins.declared_placements() {
            for placement in declared {
                let outcome = self
                    .place(&mut composed, &active.graph, &source, &placement)
                    .await;
                let since = previous
                    .placements
                    .iter()
                    .find(|earlier| {
                        earlier.source == source
                            && earlier.placement == placement
                            && earlier.outcome == outcome
                    })
                    .map_or_else(|| now.clone(), |earlier| earlier.since.clone());
                placements.push(DeclaredPlacement {
                    source: source.clone(),
                    placement,
                    outcome,
                    since,
                });
            }
        }
        Composition {
            key: Some(key),
            graph: Arc::new(ActiveGraph {
                revision: active.revision,
                graph: composed,
            }),
            placements,
        }
    }

    /// Take the placements the record last held as the ones the next
    /// composition compares with, so a restart that changes nothing records
    /// nothing and each outcome keeps the time it was first reached.
    pub(super) async fn seed_placements_from_record(&self) {
        let recorded = self
            .storage
            .list_audit_events_filtered(AuditEventFilter {
                entity_kind: Some("turn_graph".to_owned()),
                event_kind: Some(PLACEMENTS_CHANGED.to_owned()),
                limit: 1,
                ..AuditEventFilter::default()
            })
            .await;
        let placements = match recorded {
            Ok(events) => events
                .into_iter()
                .next()
                .and_then(|event| {
                    serde_json::from_value::<Vec<DeclaredPlacement>>(
                        event.metadata["placements"].clone(),
                    )
                    .ok()
                })
                .unwrap_or_default(),
            Err(error) => {
                tracing::warn!(%error, "the last recorded turn graph placements could not be read; every placement is recorded afresh");
                Vec::new()
            }
        };
        *self
            .composition
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Arc::new(Composition {
            key: None,
            graph: self.active(),
            placements,
        });
    }

    /// Compose one declared placement into `composed`, or say why not.
    async fn place(
        &self,
        composed: &mut TurnGraph,
        revision: &TurnGraph,
        source: &PlacementSource,
        placement: &GraphPlacement,
    ) -> PlacementOutcome {
        if revision.declined_placements.contains(&source.plugin) {
            return PlacementOutcome::Declined;
        }
        let candidate = match placement {
            GraphPlacement::Step { id, slot, position } => {
                // A shadow branch's step never serves, so it takes nothing
                // over; its ID is still the revision's.
                if let Some(branch) = revision
                    .branches
                    .iter()
                    .find(|branch| branch.steps.iter().any(|step| &step.id == id))
                {
                    return PlacementOutcome::Refused {
                        reason: format!(
                            "step id '{id}' is a step of the active revision's shadow branch '{}'; the revision's choice stands",
                            branch.id
                        ),
                    };
                }
                let owned = revision.steps.iter().find(|step| &step.id == id);
                if let Some(owned) = owned {
                    return match &owned.filler {
                        StepFiller::Plugin { name } if name == &source.plugin => {
                            PlacementOutcome::TakenByRevision
                        }
                        other => PlacementOutcome::Refused {
                            reason: format!(
                                "step id '{id}' is the active revision's own step, filled by {}; the revision's choice stands",
                                filler_label(other)
                            ),
                        },
                    };
                }
                let Some(body) = composed
                    .steps
                    .iter()
                    .position(|step| step.slot == *slot && step.position == StepPosition::Body)
                else {
                    return PlacementOutcome::Refused {
                        reason: format!(
                            "the active revision has no '{}' step, so nothing runs {} it",
                            slot.as_str(),
                            side(*position)
                        ),
                    };
                };
                let at = match position {
                    StepPosition::After => {
                        composed
                            .steps
                            .iter()
                            .rposition(|step| step.slot == *slot && step.position == *position)
                            .unwrap_or(body)
                            + 1
                    }
                    _ => body,
                };
                let mut candidate = composed.clone();
                candidate.steps.insert(
                    at,
                    TurnStep {
                        id: id.clone(),
                        slot: *slot,
                        position: *position,
                        filler: StepFiller::Plugin {
                            name: source.plugin.clone(),
                        },
                        placed_by: Some(source.clone()),
                    },
                );
                candidate
            }
            GraphPlacement::Hook { point, mode } => {
                if revision
                    .hooks
                    .iter()
                    .any(|hook| hook.point == *point && hook.plugin == source.plugin)
                {
                    return PlacementOutcome::TakenByRevision;
                }
                let mut candidate = composed.clone();
                candidate.hooks.push(HookAttachment {
                    point: *point,
                    plugin: source.plugin.clone(),
                    mode: *mode,
                    function: None,
                    placed_by: Some(source.clone()),
                });
                candidate
            }
        };
        match self.validate(&candidate, Checking::Composition).await {
            Ok(()) => {
                *composed = candidate;
                PlacementOutcome::Placed
            }
            Err(reason) => PlacementOutcome::Refused { reason },
        }
    }

    async fn record_placements(
        &self,
        revision: u32,
        previous: &[DeclaredPlacement],
        composition: &Composition,
    ) {
        let same = |a: &DeclaredPlacement, b: &DeclaredPlacement| {
            a.source == b.source && a.placement == b.placement && a.outcome == b.outcome
        };
        let changed: Vec<&DeclaredPlacement> = composition
            .placements
            .iter()
            .filter(|now| !previous.iter().any(|earlier| same(earlier, now)))
            .collect();
        let withdrawn: Vec<&DeclaredPlacement> = previous
            .iter()
            .filter(|earlier| {
                !composition.placements.iter().any(|now| {
                    now.source.plugin == earlier.source.plugin && now.placement == earlier.placement
                })
            })
            .collect();
        let count = |wanted: fn(&PlacementOutcome) -> bool| {
            composition
                .placements
                .iter()
                .filter(|placement| wanted(&placement.outcome))
                .count()
        };
        let summary = format!(
            "Declared placements on turn graph revision {revision}: {} placed, {} taken by the revision, {} declined, {} refused, {} withdrawn",
            count(|outcome| matches!(outcome, PlacementOutcome::Placed)),
            count(|outcome| matches!(outcome, PlacementOutcome::TakenByRevision)),
            count(|outcome| matches!(outcome, PlacementOutcome::Declined)),
            count(|outcome| matches!(outcome, PlacementOutcome::Refused { .. })),
            withdrawn.len(),
        );
        // What the placements came to follows from the revision and what is
        // installed, and is composed again whenever either changes, so a
        // record that cannot be written is warned of and changes nothing.
        let event = super::revision_event(
            None,
            revision,
            PLACEMENTS_CHANGED,
            summary,
            serde_json::json!({
                "revision": revision,
                "placements": composition.placements,
                "changed": changed,
                "withdrawn": withdrawn,
            }),
        );
        if let Err(error) = self.storage.create_audit_event(event).await {
            tracing::warn!(%error, "turn graph placements could not be recorded");
        }
    }

    fn composition_key(&self) -> (u64, u32) {
        (self.plugins.generation(), self.active().revision)
    }

    fn read_composition(&self) -> Arc<Composition> {
        Arc::clone(
            &self
                .composition
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        )
    }
}

fn side(position: StepPosition) -> &'static str {
    match position {
        StepPosition::Before => "before",
        StepPosition::Body => "as",
        StepPosition::After => "after",
    }
}

fn filler_label(filler: &StepFiller) -> String {
    match filler {
        StepFiller::Builtin => "the kernel's own implementation".to_owned(),
        StepFiller::Plugin { name } => format!("plugin '{name}'"),
        StepFiller::Workflow { name } => format!("workflow '{name}'"),
    }
}

#[cfg(test)]
mod tests;
