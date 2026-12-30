//! The limits that go with work one agent hands on.
//!
//! Immediate work keeps the handing run's account as it stood then.
//! Schedules and saved workflows keep the grants it had independently of
//! answers. Each new run takes up the answers still in force where it runs.
//! A conversation keeps no limits of work handed on, so what a person
//! writes in the same conversation is not held by them.
//!
//! [`Limits`] is what is kept. A turn takes them up once, when its
//! configuration is resolved ([`HandedWork::take_up`]), and there they meet
//! what the person has decided since: a conversation that holds the work and
//! was tightened holds it to that, and one the person switched themselves is
//! freed from what started it. Whose conversations those are is kept beside
//! the limits ([`crate::work_behind`]).

use serde_json::Value;
use swage_core::GatewayError;
use swage_protocol::client::{
    permission::{PermissionChoice, PermissionPreset},
    question::{QuestionPlace, QuestionSubject},
    resource::{Resource, ResourceItem, Standing},
};
use swage_storage::{LimitsChange, Session};
use swage_tool::run_access::RunAccess;

use crate::permission_preset::{self, holding, narrowest};
use crate::question::SessionAnswers;
use crate::state::AppState;
use crate::work_behind::Behind;

/// The limits kept with a piece of work: none where a person asked for it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Limits(Option<Box<RunAccess>>);

/// A piece of work as whoever does it takes it up: the limits it came with,
/// and the work behind it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HandedWork {
    pub(crate) limits: Limits,
    pub(crate) behind: Behind,
}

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
        Ok(Self::accounts(stored)?
            .into_iter()
            .fold(Self::NONE, Self::within))
    }

    /// Work kept for later can have limits from both sides of an answer.
    /// Keep those apart until the run checks whether that answer still stands.
    fn accounts(stored: Option<&Value>) -> Result<Vec<Self>, GatewayError> {
        let Some(stored) = stored else {
            return Ok(Vec::new());
        };
        let accounts = match stored {
            Value::Array(accounts) if !accounts.is_empty() => accounts.as_slice(),
            one => std::slice::from_ref(one),
        };
        accounts
            .iter()
            .map(|value| {
                serde_json::from_value(value.clone())
                    .map(Self::of)
                    .map_err(|error| {
                        GatewayError::ConfigError(format!(
                            "the limits kept with this work cannot be read: {error}"
                        ))
                    })
            })
            .collect()
    }

    /// A schedule or saved workflow keeps independent grants and references
    /// to remembered answers that still have to apply at the next start.
    fn for_later(self) -> Self {
        self.0
            .map_or(Self::NONE, |access| Self::of(access.without_answers()))
    }

    pub(crate) fn stored_for_later(self) -> Option<Value> {
        self.for_later().stored()
    }

    /// An edit by the person makes the work their own. An agent leaves
    /// both sets of limits in force. Combine handovers where the same live
    /// answers reach both. What is kept says what it was worked out from, so
    /// that it is never written over limits another change has since left.
    pub(crate) async fn kept_for_later(
        self,
        stored: Option<&Value>,
        standing: impl Future<Output = Result<SessionAnswers, GatewayError>>,
    ) -> Result<LimitsChange<Value>, GatewayError> {
        if self == Self::NONE {
            return Ok(LimitsChange::Lift);
        }
        // Only an agent editing work that already has limits needs to
        // compare the answers that still stand for it.
        let answers = if stored.is_some() {
            standing.await?
        } else {
            SessionAnswers::default()
        };
        Ok(match self.after_changing(stored, &answers)? {
            Some(to) => LimitsChange::Hold {
                to,
                worked_out_from: stored.cloned(),
            },
            None => LimitsChange::Lift,
        })
    }

    fn after_changing(
        self,
        stored: Option<&Value>,
        answers: &SessionAnswers,
    ) -> Result<Option<Value>, GatewayError> {
        if self == Self::NONE || stored.is_none() {
            return Ok(self.stored_for_later());
        }
        let mut groups: Vec<RunAccess> = Vec::new();
        for limits in Self::accounts(stored)?
            .into_iter()
            .chain([self.for_later()])
        {
            let Some(mut access) = limits.0 else { continue };
            // A grant can precede one handover but follow another. Compare
            // identities since agents can have different answers.
            let reaching = answers
                .for_handover(&access)
                .map(|(id, _)| id)
                .collect::<Vec<_>>();
            if let Some(previous) = groups
                .iter_mut()
                .find(|group| group.earlier_answers == reaching)
            {
                *previous = std::mem::take(previous).within(&access);
                previous.earlier_answers = reaching;
            } else {
                access.earlier_answers = reaching;
                groups.push(*access);
            }
        }
        let groups = groups.into_iter().map(Self::of).collect::<Vec<_>>();
        Ok(match groups.as_slice() {
            [] => None,
            [one] => one.stored(),
            many => Some(Value::Array(many.iter().filter_map(Self::stored).collect())),
        })
    }

    /// Start a fresh run under each maker's limits, opening only what
    /// the person still allows where the run works. A parked run already
    /// has its own account and never comes back through here.
    pub(crate) async fn start_kept_work(
        state: &AppState,
        stored: Option<&Value>,
        place: &QuestionPlace,
    ) -> Result<Self, GatewayError> {
        let answers = SessionAnswers::read_at(state, place).await?;
        Self::start_under(state, stored, place.schedule_id, &answers).await
    }

    /// As [`Self::start_kept_work`], for a workflow run in the topic of
    /// `place`. What was allowed `starter`, the run that asks for it, reaches
    /// the workflow too where whoever saved it had it by the same answer. The
    /// workers can each be another agent on another task, so an answer for
    /// one of those is looked up as the worker starts ([`Self::for_worker`]).
    pub(crate) async fn start_workflow(
        state: &AppState,
        stored: Option<&Value>,
        place: &QuestionPlace,
        starter: &Self,
    ) -> Result<Self, GatewayError> {
        let had = (starter.0.as_ref()).map_or(&[][..], |access| &access.earlier_answers);
        let answers = SessionAnswers::read_at(state, place)
            .await?
            .and_standing(state, had)
            .await?;
        let kept = Self::start_under(state, stored, None, &answers).await?;
        // Which answers its workers may still have by who they are.
        let for_workers = Self::from_stored(stored)?;
        Ok(match (kept.0, for_workers.0) {
            (Some(mut kept), Some(for_workers)) => {
                kept.earlier_answers = for_workers.earlier_answers;
                Self::of(*kept)
            }
            (kept, _) => Self(kept),
        })
    }

    /// These limits of a workflow run, for its worker at `place`.
    pub(crate) async fn for_worker(
        self,
        state: &AppState,
        place: &QuestionPlace,
    ) -> Result<Self, GatewayError> {
        if (self.0.as_ref()).is_none_or(|access| access.earlier_answers.is_empty()) {
            return Ok(self);
        }
        let answers = SessionAnswers::read_at(state, place).await?;
        self.with_live_answers(state, &answers).await
    }

    async fn start_under(
        state: &AppState,
        stored: Option<&Value>,
        schedule: Option<uuid::Uuid>,
        answers: &SessionAnswers,
    ) -> Result<Self, GatewayError> {
        let mut limits = Self::NONE;
        for mut account in Self::accounts(stored)? {
            if let Some(id) = schedule {
                account = account.for_schedule(id);
            }
            limits = limits.within(account.with_live_answers(state, answers).await?);
        }
        Ok(limits)
    }

    pub(crate) fn stored(&self) -> Option<Value> {
        self.0.as_ref().map(|access| {
            serde_json::to_value(access).expect("an account handed on names every folder in text")
        })
    }

    /// The smaller of the two, for work more than one run had a hand in.
    pub(crate) fn within(self, other: Self) -> Self {
        match (self.0, other.0) {
            (Some(mine), Some(theirs)) => {
                let base =
                    (mine.independent.is_some() || theirs.independent.is_some()).then(|| {
                        mine.clone()
                            .without_answers()
                            .within(&theirs.clone().without_answers())
                    });
                let mut both = mine.within(&theirs);
                if let Some(base) = base {
                    both.keep_independent(base);
                }
                Self::of(both)
            }
            (mine, theirs) => Self(mine.or(theirs)),
        }
    }

    /// Whether work under these limits may have a worktree made of `repo`: a
    /// copy is one more way to read what is in it.
    pub(crate) fn may_copy(&self, repo: &std::path::Path) -> Result<(), String> {
        match &self.0 {
            Some(access) if !super::access::readable(access, repo) => Err(format!(
                "no worktree can be made of {}: the work that asks for one may not read that \
                 folder",
                repo.display()
            )),
            _ => Ok(()),
        }
    }

    /// How freely the run that handed on the work could run.
    pub(crate) fn choice(&self) -> Option<PermissionChoice> {
        self.0.as_deref().map(choice_of)
    }

    /// These limits, holding a run of the schedule `id`.
    pub(crate) fn for_schedule(mut self, id: uuid::Uuid) -> Self {
        if let Some(access) = &mut self.0 {
            access.schedule = Some(id);
        }
        self
    }

    /// Apply the live answers for this run. Keep independent grants
    /// separate in case this run itself saves work for later.
    async fn with_live_answers(
        mut self,
        state: &AppState,
        answers: &SessionAnswers,
    ) -> Result<Self, GatewayError> {
        let Some(access) = &mut self.0 else {
            return Ok(self);
        };
        let live: Vec<_> = answers
            .for_handover(access)
            .map(|(_, subject)| subject.clone())
            .collect();
        access.earlier_answers.clear();
        if live.is_empty() {
            return Ok(self);
        }
        // A workflow's run may have taken up answers before its worker does.
        let base = access.clone().without_answers();
        for subject in live {
            let Some(resource) = subject.resource() else {
                access.answers.push(subject);
                continue;
            };
            // A mark ends each yes given before it, so one that is still kept
            // is newer than any mark there is.
            if let (ResourceItem::Login { id: Some(id), .. }, Some(marks)) = (
                &resource.item,
                crate::question::login_marks(state, &subject).await?,
            ) {
                access.login_marks.insert(*id, marks);
            }
            access.held.push(resource);
        }
        access.keep_independent(base);
        Ok(self)
    }

    /// These limits, run no more freely than `choice` says.
    fn narrowed_to(self, choice: PermissionChoice) -> Self {
        self.running(|account| account.narrower(choice))
    }

    /// These limits, run as freely as `choice` says.
    fn running_as(self, choice: PermissionChoice) -> Self {
        self.running(|_| choice)
    }

    fn running(mut self, choose: impl Fn(PermissionChoice) -> PermissionChoice) -> Self {
        if let Some(access) = &mut self.0 {
            let choice = choose(PermissionChoice {
                preset: access.preset,
                ask_before_changes: access.asks_before_changes,
            });
            access.preset = choice.preset;
            access.asks_before_changes = choice.ask_before_changes;
        }
        self
    }

    /// Whether the run that handed on the work was asked about nothing: what
    /// waits for a yes is then nothing at all.
    fn ask_nothing(&self) -> bool {
        self.0
            .as_ref()
            .is_some_and(|access| access.asks.is_empty() && !access.asks_before_changes)
    }

    /// Hold a turn's resolved `config` to these limits, in every setting the
    /// turn's gates read, and give what the turn's own account keeps of them.
    /// `None` where there are none.
    pub(super) fn hold(self, config: &mut swage_config::ResolvedConfig) -> Option<HandedOn> {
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
        // Each call of a tool the person listed for that run is reviewed here
        // too, whether or not that run was given it.
        // Compare the tools the helper already reviews, including ones
        // reached by a bundle or another tool's review. A second, direct
        // rule would take precedence over the helper's own timer.
        let incoming = tool_names(&access.asks)
            .cloned()
            .collect::<std::collections::BTreeSet<_>>();
        let reviews: Vec<_> = permissions
            .require_approval
            .iter()
            .cloned()
            .map(super::approval_entry)
            .collect();
        for name in &incoming {
            let waits = access.standing(&Resource::here(ResourceItem::Tool { name: name.clone() }))
                > Standing::CanTake;
            let reviewed = swage_tool::permission::approval_rule(
                &reviews,
                name,
                |entry, tool| super::in_bundle(permissions, entry, tool),
                true,
            );
            if waits && reviewed.is_none() {
                permissions
                    .require_approval
                    .push(swage_config::RequireApprovalEntry::Simple(name.clone()));
            }
        }
        if access.asks_a_person() {
            config.dangerously_skip_permissions = false;
        }
        // What the conversation lists is open to the browser, to commands and
        // to the proxy between them with nothing asked, so only what the
        // handing run could have had that way stays listed.
        let open = |thing: &Resource| access.standing(thing) <= Standing::CanTake;
        let site = |host: &String| open(&Resource::site(host));
        config.runtime.tools.browser.allow_hosts.retain(&site);
        config.sandbox.egress_hosts.retain(&site);
        config.sandbox.local_sockets.retain(|listed| {
            super::access::listed_service(listed).is_some_and(|item| open(&Resource::here(item)))
        });
        config.sandbox.network = config.sandbox.network.narrower(access.network);
        if access.standing(&Resource::here(ResourceItem::Unconfined)) != Standing::Has {
            config.sandbox.enabled = true;
        }
        config.sandbox.allow_degraded_execution &= access.runs_degraded;
        Some(HandedOn { access, own_preset })
    }
}

impl HandedWork {
    /// Work a person asked for.
    pub(crate) const BY_THE_PERSON: Self = Self {
        limits: Limits::NONE,
        behind: Behind::NOTHING,
    };

    /// Hold `config`, which says how `session` or, outside one, its scope
    /// runs of itself, to what this work may use now, and settle whether it
    /// then runs in the sandbox, which the unrestricted preset does without.
    /// Gives what the turn's own account keeps of the limits.
    ///
    /// The work runs no more freely than it could when it was handed on, nor
    /// than the conversations that hold it are set to now. Where the person
    /// has switched `session` themselves, that stands in place of what it was
    /// started from, and what they ruled out there is still ruled out.
    pub(crate) async fn take_up(
        &self,
        state: &AppState,
        session: Option<&Session>,
        config: &mut swage_config::ResolvedConfig,
    ) -> Result<Option<HandedOn>, GatewayError> {
        let own = config.permission_choice();
        let held = match session {
            Some(session) => holding(state, session, &self.behind).await?,
            None => permission_preset::Held {
                by: self.behind.held_by(),
                freed: false,
            },
        };
        let now = held.limit(state).await?;
        let limits = self.limits.clone();
        let limits = if held.freed {
            limits.running_as(narrowest(now, held.limit_recorded()).unwrap_or(own))
        } else if let Some(mut now) = now {
            // Where questions are switched off, a run asks about nothing
            // however little it was given, and names what it needs instead.
            if now.preset == PermissionPreset::Workspace
                && limits.ask_nothing()
                && super::session_policy(config).skip_questions
            {
                now.preset = PermissionPreset::TakesWhatItNeeds;
            }
            limits.narrowed_to(now)
        } else {
            limits
        };
        let handed_on = limits.hold(config);
        // Work from a release that kept no limits with it is held by whose
        // it is alone.
        if let Some(now) = now {
            config.set_permission_choice(config.permission_choice().narrower(now));
        }
        config.sandbox.enabled = super::session_policy(config).requests_sandbox();
        Ok(handed_on)
    }
}

/// How freely a run whose account is `access` may run.
fn choice_of(access: &RunAccess) -> PermissionChoice {
    PermissionChoice {
        preset: access.preset,
        ask_before_changes: access.holds_changes(),
    }
}

impl HandedOn {
    /// How freely the run that handed on the work could run.
    pub(super) fn choice(&self) -> PermissionChoice {
        choice_of(&self.access)
    }

    /// How the run that handed on the work stands towards `asked`.
    pub(crate) fn standing(&self, asked: &Resource) -> Standing {
        self.access.standing(asked)
    }

    /// Whether the run that handed on the work could read what is in `folder`.
    pub(super) fn reads(&self, folder: &std::path::Path) -> bool {
        super::access::readable(&self.access, folder)
    }

    /// Whether an answer `given` so reaches the work whatever its limits.
    pub(crate) fn reached_by(&self, given: crate::question::Given) -> bool {
        given.reaches(&self.access)
    }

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
        match resource {
            Some(resource) => self.access.standing(&resource) <= Standing::CanTake,
            // One about one act of a tool, a skill or a secret names none.
            None => self.access.was_answered(subject),
        }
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
