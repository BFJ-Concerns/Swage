//! The limits that go with work one agent hands on.
//!
//! They are the handing run's account as it stood then
//! (`RunAccess::hand_on`), kept with the work itself: on the turn that does
//! it, and until there is one, on the queued message, the schedule or the
//! workflow the turn comes from. A conversation keeps none, so what a person
//! writes in the same conversation is not held by them.
//!
//! [`Limits`] is what is kept and [`Limits::hold`] is where a turn takes them
//! up, once for each turn, when its configuration is resolved.

use serde_json::Value;
use swage_core::GatewayError;
use swage_protocol::client::{
    permission::PermissionPreset,
    question::QuestionSubject,
    resource::{Resource, ResourceItem, Standing},
};
use swage_tool::run_access::RunAccess;

/// The limits kept with a piece of work: none where a person asked for it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Limits(Option<Box<RunAccess>>);

/// What a turn doing work handed to it is held by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HandedOn {
    /// What the run that handed on the work could use.
    pub(super) access: RunAccess,
    /// How freely the turn's own conversation runs. The turn runs no more
    /// freely than the handing run did, but what that run was given and this
    /// one's preset allows stays open to it.
    pub(super) own_preset: PermissionPreset,
}

impl Limits {
    /// Work a person asked for.
    pub(crate) const NONE: Self = Self(None);

    /// Those of a run whose account, as it hands on work, is `access`.
    pub(crate) fn of(access: RunAccess) -> Self {
        Self(Some(Box::new(access)))
    }

    /// Those stored with a piece of work. Work whose limits cannot be read is
    /// not done without them.
    pub(crate) fn from_stored(stored: Option<&Value>) -> Result<Self, GatewayError> {
        stored
            .map(|stored| serde_json::from_value(stored.clone()))
            .transpose()
            .map(Self)
            .map_err(|error| {
                GatewayError::ConfigError(format!(
                    "the limits kept with this work cannot be read: {error}"
                ))
            })
    }

    pub(crate) fn stored(&self) -> Option<Value> {
        self.0.as_ref().map(|access| {
            serde_json::to_value(access).expect("an account handed on names every folder in text")
        })
    }

    /// The smaller of the two, for work more than one run had a hand in.
    pub(crate) fn within(self, other: Self) -> Self {
        match (self.0, other.0) {
            (Some(mine), Some(theirs)) => Self::of(mine.within(&theirs)),
            (mine, theirs) => Self(mine.or(theirs)),
        }
    }

    /// What work that kept `kept` keeps once whoever these are the limits of
    /// has changed what it does. An agent leaves the smaller of the two; a
    /// person makes the work their own.
    pub(crate) fn after_changing(self, kept: Self) -> Self {
        match self.0 {
            Some(_) => self.within(kept),
            None => Self::NONE,
        }
    }

    /// Hold a turn's resolved `config` to these limits, in every setting the
    /// turn's gates read, and give what the turn's own account keeps of them.
    /// `None` where there are none.
    pub(crate) fn hold(self, config: &mut swage_config::ResolvedConfig) -> Option<HandedOn> {
        let access = *self.0?;
        let own_preset = config.permission_preset;
        if access.preset.is_narrower_than(own_preset) {
            config.permission_preset = access.preset;
        }
        config.ask_before_changes |= access.holds_changes();
        let permissions = &mut config.runtime.tools.permissions;
        for name in tool_names(&access.refused) {
            if !permissions.deny.contains(name) {
                permissions.deny.push(name.clone());
            }
        }
        for name in tool_names(&access.asks) {
            let waits = access.standing(&Resource::here(ResourceItem::Tool { name: name.clone() }))
                == Standing::MustAsk;
            let listed = permissions
                .require_approval
                .iter()
                .any(|entry| entry.tool_name() == name);
            if waits && !listed {
                permissions
                    .require_approval
                    .push(swage_config::RequireApprovalEntry::Simple(name.clone()));
            }
        }
        if access.asks_a_person() {
            config.dangerously_skip_permissions = false;
        }
        Some(HandedOn { access, own_preset })
    }
}

impl HandedOn {
    /// Whether an answer kept for the turn's own conversation still opens
    /// `subject`. The answer was not given to the run that handed on the
    /// work.
    pub(crate) fn leaves(&self, subject: &QuestionSubject) -> bool {
        let resource = match subject {
            QuestionSubject::Unrestricted => {
                return self.access.preset == PermissionPreset::Unrestricted;
            }
            QuestionSubject::Unsandboxed => Some(Resource::here(ResourceItem::Unconfined)),
            _ => subject.resource(),
        };
        // An answer about one act of a tool, a skill or a secret names no
        // resource. The tool it is for is weighed in its own right.
        resource.is_none_or(|resource| self.access.standing(&resource) <= Standing::CanTake)
    }
}

fn tool_names(resources: &[Resource]) -> impl Iterator<Item = &String> {
    resources
        .iter()
        .filter(|resource| resource.machine.is_none())
        .filter_map(|resource| match &resource.item {
            ResourceItem::Tool { name } => Some(name),
            _ => None,
        })
}

#[cfg(test)]
mod tests;
