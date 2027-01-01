//! What a turn may use, kept current while it runs: the gateway's side of
//! `swage_tool::run_access`.
//!
//! One [`TurnAccess`] is made with the turn's dispatcher and shared by
//! everything that opens something to the turn. It reads the record afresh
//! each time ([`TurnAccess::now`]) and holds itself only what ends with the
//! turn: what the turn took by naming it, and what the person allowed it.
//!
//! A call names what it lacks in its `needs` parameter
//! (`swage_tool::run_access::NEEDS`), and [`TurnAccess::obtain`] settles each
//! before any of the call runs: the turn has it, takes it, or the person is
//! asked for it. A command that ran into a limit it did not name is told so
//! by [`TurnAccess::explain`]. Both refusals are a `ResourceRefusal`.
//!
//! A call that can only be for one thing names it by being made: the site an
//! address is on, and the tool that is called. A folder a file tool writes
//! to is not one of those. A path is the easiest thing to get wrong, so it is
//! named beside the call ([`TurnAccess::reach_place`]).
//!
//! What is decided is one `resource_decided` event each time, whoever asked
//! and whatever for ([`Decision`]).
//!
//! A folder is the worked example, from its name beside a shell command to
//! the policy that command then runs under:
//!
//! 1. `GatewayExecutionStrategy::execute` takes the names out of the call and
//!    hands them to `obtain`;
//! 2. `obtain` records the decision, keeps the folder and says that what
//!    policies are derived from has changed;
//! 3. `PolicySource::derive` derives the turn's policy from
//!    [`TurnAccess::folders`], which now has it, so the same call's command
//!    can write there, and so can a file tool called after it.
//!
//! A program that runs the turn's model and carries out commands and changes
//! of its own asks here too ([`program`]).
//!
//! Another kind of thing gets an arm in [`TurnAccess::settle`], and whatever
//! opens it reads `now()` as the sandbox policy does. A login is such a kind:
//! `logins` holds what a program of the turn is answered when it asks for one.

mod judge;
pub(crate) mod listed;
mod logins;

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use serde_json::{Value, json};
use swage_agent::RequestJudge;
use swage_core::ToolError;
use swage_protocol::client::question::{
    AlsoOpens, AnswerScope, LocationAccess, QuestionOwner, QuestionPlace, QuestionSubject,
};
use swage_protocol::client::resource::{
    LackedResource, RefusedBecause, Resource, ResourceItem, ResourceRefusal, Standing, WaitsForYes,
};
use swage_storage::{DecidedFor, Decision, ResourceDecision};
use swage_tool::context::ToolContext;
use swage_tool::operation;
use swage_tool::permission::PermissionCheckResult;
use swage_tool::question::{QuestionError, ToolQuestion};
use swage_tool::run_access::{
    ABOUT_REFUSED, NEEDS, REFUSED, RunAccess, about_refused, names_needs,
};
use swage_tool::tool::Tool;

pub(super) use judge::JudgeSlot;
use logins::{LoginsOfOneCall, StoredLogins, TurnLogins};

use super::dispatcher::{
    PolicyRoots, apply_worker_placement_permission, grant_remembered_locations, masked_paths,
    sandbox_path,
};
use super::{
    AgentConfig, AppState, HandedOn, Limits, ToolRootSource, TrustedWorkspacePath,
    TrustedWorkspacePolicy, Uuid, expanded_approval_entries, load_workspace_attachment_access,
    recorded_placement,
};

/// What one turn may use.
pub(crate) struct TurnAccess {
    pub(super) state: AppState,
    pub(super) config: swage_config::ResolvedConfig,
    pub(super) agent_config: AgentConfig,
    pub(super) session_metadata: Option<Value>,
    pub(super) topic_id: Option<Uuid>,
    pub(super) active_workspace_attachment_id: Option<Uuid>,
    pub(super) session_id: Option<Uuid>,
    /// A delegated sandbox is provisioned before its session exists. Its
    /// placement is checked against that session as soon as it is bound.
    pub(super) delegated_session: std::sync::OnceLock<super::sandbox_policy::DelegatedTurn>,
    /// Whose answers the work has where its session does not say: a
    /// helper's, which has none yet, and a schedule's script's.
    pub(super) place: Option<QuestionPlace>,
    /// The limits the turn's work came with, where another run handed it on.
    pub(super) handed_on: Option<HandedOn>,
    pub(super) taken: SinceItBegan,
    /// How the turn's programs fetch logins.
    pub(super) logins: TurnLogins,
}

/// What has come of a turn's calls since it began.
pub(super) struct SinceItBegan {
    began: Instant,
    judge: Option<Arc<JudgeSlot>>,
    /// What the turn took or was allowed.
    resources: Mutex<Vec<Taken>>,
    /// What the record already says the turn has only by how it runs.
    noted: tokio::sync::Mutex<HashSet<Resource>>,
    /// The tools the person reviews whose calls went without a question as
    /// the turn began, by an answer they can take back.
    unreviewed: Vec<String>,
    /// Tools named or used by the turn. A name makes a tool visible to
    /// the model without giving permission for another call.
    named_tools: Mutex<Vec<String>>,
}

impl SinceItBegan {
    /// A turn that begins with `unreviewed` let through by an answer.
    pub(super) fn new(judge: Option<Arc<JudgeSlot>>, unreviewed: Vec<String>) -> Self {
        Self {
            judge,
            unreviewed,
            ..Self::default()
        }
    }
}

impl Default for SinceItBegan {
    fn default() -> Self {
        Self {
            began: Instant::now(),
            judge: None,
            resources: Mutex::default(),
            noted: tokio::sync::Mutex::default(),
            unreviewed: Vec::new(),
            named_tools: Mutex::default(),
        }
    }
}

/// Something a turn took or was allowed.
#[derive(Debug, Clone)]
pub(crate) struct Taken {
    resource: Resource,
    /// Only what the turn took without a question is its own to save.
    unasked: bool,
    /// Whether a remembered answer gives it, for as long as that stands. It
    /// is kept here only for what the model is offered.
    by_an_answer: bool,
    /// For a login, how often it had been marked to wait for a yes by then. A
    /// mark made since ends the turn's hold on it.
    times_marked: Option<u32>,
    at: Instant,
}

impl Taken {
    /// Count a withdrawal during turn setup, including a retry of sandbox setup.
    pub(super) fn resumed(resource: Resource, at: Instant) -> Self {
        Self {
            at,
            ..Self::new(resource, &Decision::Allowed(AnswerScope::Once), None)
        }
    }

    fn new(resource: Resource, decision: &Decision, times_marked: Option<u32>) -> Self {
        Self {
            resource,
            unasked: matches!(decision, Decision::Taken),
            by_an_answer: false,
            times_marked,
            at: Instant::now(),
        }
    }
}

impl std::fmt::Debug for TurnAccess {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TurnAccess")
            .field("session_id", &self.session_id)
            .finish_non_exhaustive()
    }
}

/// The call that named something, for the question and the record.
#[derive(Clone, Copy)]
pub(crate) struct NamingCall<'a> {
    pub(crate) tool: &'a dyn Tool,
    /// The call as it was raised, what it names included.
    pub(crate) arguments: &'a Value,
    pub(crate) ctx: &'a dyn ToolContext,
    /// Whether the call runs on this machine.
    pub(crate) here: bool,
}

impl NamingCall<'_> {
    pub(crate) fn grant(&self) -> Result<&str, ToolError> {
        operation::permission_name(self.tool.name(), self.arguments)
    }

    /// Whose record a decision about this call belongs to.
    pub(crate) fn recorded(&self) -> RecordedCall {
        RecordedCall::new(self.tool.name(), self.ctx)
    }
}

/// The call a decision is recorded against. A delegated turn's tools are
/// made before its session is, so the call says whose it is.
#[derive(Clone)]
pub(crate) struct RecordedCall {
    pub(crate) tool: String,
    pub(crate) session_id: String,
    pub(crate) owner: DecidedFor,
    pub(crate) call_id: Option<String>,
}

impl RecordedCall {
    pub(crate) fn new(tool: &str, ctx: &dyn ToolContext) -> Self {
        use crate::tool_executor::{GatewayToolContext, ToolInvocation};
        let host = ctx.as_any().downcast_ref::<GatewayToolContext>();
        let owner = match host.and_then(GatewayToolContext::invocation) {
            Some(ToolInvocation::ReplyAction(action)) => {
                QuestionOwner::ReplyAction(action.reference).into()
            }
            Some(ToolInvocation::Turn(id)) => QuestionOwner::Turn(*id).into(),
            Some(ToolInvocation::ScheduleRun(id)) => DecidedFor::ScheduleRun {
                schedule_run_id: *id,
            },
            None => match ctx.turn_id() {
                Some(id) => QuestionOwner::Turn(id).into(),
                None => QuestionOwner::Session(ctx.session_id().parse().unwrap_or_default()).into(),
            },
        };
        Self {
            tool: tool.to_owned(),
            session_id: ctx.session_id().to_owned(),
            owner,
            call_id: ctx.call_id().map(str::to_owned),
        }
    }
}

impl TurnAccess {
    /// What work of `agent_id` may use that has not begun, in a topic and the
    /// session it goes on in, where it goes on in one. It has no folder of its
    /// own yet.
    pub(crate) fn before_it_begins(
        state: &AppState,
        config: swage_config::ResolvedConfig,
        agent_id: String,
        (topic_id, session): (Uuid, Option<&swage_storage::Session>),
        place: QuestionPlace,
        handed_on: Option<HandedOn>,
    ) -> Self {
        Self {
            state: state.clone(),
            config,
            agent_config: AgentConfig::new(agent_id),
            session_metadata: session.and_then(|session| session.metadata.clone()),
            topic_id: Some(topic_id),
            active_workspace_attachment_id: session
                .and_then(|session| session.active_workspace_attachment_id),
            session_id: session.map(|session| session.id),
            place: Some(place),
            handed_on,
            delegated_session: Default::default(),
            taken: Default::default(),
            logins: Default::default(),
        }
    }

    /// What a turn of `session_id` may use under the installed
    /// configuration, run as `choice` says.
    #[cfg(test)]
    pub(crate) fn for_tests(
        state: &AppState,
        session_id: Uuid,
        choice: impl Into<swage_protocol::client::permission::PermissionChoice>,
    ) -> Self {
        let mut config = state.active_config();
        config.dangerously_skip_permissions |= state.config.dangerously_skip_permissions;
        config.set_permission_choice(choice.into());
        Self {
            state: state.clone(),
            config,
            agent_config: AgentConfig::new("agent"),
            session_metadata: None,
            topic_id: None,
            active_workspace_attachment_id: None,
            session_id: Some(session_id),
            place: None,
            handed_on: None,
            delegated_session: Default::default(),
            taken: SinceItBegan::new(
                JudgeSlot::selected(
                    state,
                    None,
                    &state.turn_graph.active(),
                    &crate::plugin::invocation::TurnStop::current(&Default::default()),
                ),
                vec![],
            ),
            logins: Default::default(),
        }
    }

    /// The same turn, its work handed on with `limits`.
    #[cfg(test)]
    pub(crate) fn under(mut self, limits: Limits) -> Self {
        self.handed_on = limits.hold(&mut self.config);
        self
    }

    /// What a turn under `agent_config` may use in a session with no topic.
    #[cfg(test)]
    pub(crate) fn of_test_turn(state: &AppState, agent_config: &AgentConfig) -> Self {
        let mut config = state.config.clone();
        config.set_permission_choice(agent_config.permission_choice());
        Self {
            state: state.clone(),
            config,
            agent_config: agent_config.clone(),
            session_metadata: None,
            topic_id: None,
            active_workspace_attachment_id: None,
            session_id: None,
            place: None,
            handed_on: None,
            delegated_session: Default::default(),
            taken: Default::default(),
            logins: Default::default(),
        }
    }

    /// How freely the turn runs, held to what its work came with.
    pub(crate) fn permission_choice(&self) -> swage_protocol::client::permission::PermissionChoice {
        self.config.permission_choice()
    }

    /// How freely the turn may run by the limits its work came with; `None`
    /// where the person asked for it.
    pub(crate) fn came_with(&self) -> Option<swage_protocol::client::permission::PermissionChoice> {
        self.handed_on.as_ref().map(HandedOn::choice)
    }

    /// What the turn may use as the record stands now.
    pub(crate) async fn now(&self) -> RunAccess {
        self.now_with_logins().await.0
    }

    /// [`Self::now`], with the logins it was made from. The logins are read
    /// first: a mark forgets each yes given before it as it is made, so one
    /// made between the two readings leaves no yes that it ended.
    async fn now_with_logins(&self) -> (RunAccess, StoredLogins) {
        let logins = self.stored_logins().await;
        let (policy, answers) = self.given().await;
        let mut access = self.account(&policy, &answers);
        self.add_logins(&mut access, &logins, &self.taken());
        (access, logins)
    }

    /// What the person has allowed the turn beforehand and has not taken back.
    pub(crate) async fn answers_in_force(&self) -> Vec<QuestionSubject> {
        self.given().await.1.subjects()
    }

    /// The limits to keep with work the turn hands on now.
    pub(crate) async fn hand_on(&self) -> Limits {
        let logins = self.stored_logins().await;
        let (policy, answers) = self.given().await;
        let mut taken = self.taken().clone();
        let hand_on = |mut account: RunAccess, taken: &[Taken]| {
            account.own.extend(self.taken_resources(taken));
            self.add_logins(&mut account, &logins, taken);
            if self.skips_questions() {
                account = account.asking_nothing();
            }
            RunAccess {
                login_marks: logins.marks(),
                ..account.hand_on()
            }
        };
        let mut base = self.before_answers(&policy);
        let inherited = base
            .handed_on
            .as_ref()
            .is_some_and(|by| by.independent.is_some());
        if !inherited && taken.iter().all(|held| held.unasked) && answers.is_empty() {
            return Limits::of(hand_on(base, &taken));
        }

        // Immediate work has what the turn had. Work saved for later
        // starts without any yes, including a page the person handed back.
        let mut now = hand_on(self.with_answers(base.clone(), &policy, &answers), &taken);
        base.handed_on = base.handed_on.map(|by| Box::new(by.without_answers()));
        // What was taken only because of a yes given to whoever handed the
        // turn its work goes with that yes.
        taken.retain(|held| {
            held.unasked
                && base
                    .handed_on
                    .as_ref()
                    .is_none_or(|by| by.standing(&held.resource) <= Standing::CanTake)
        });
        now.keep_independent(hand_on(base, &taken));
        if now.independent.is_some() {
            now.earlier_answers = answers
                .remembered()
                .filter_map(|(id, subject)| {
                    if let QuestionSubject::Location { path, access } = subject
                        && !policy.remembered_locations.iter().any(|(held, granted)| {
                            held == Path::new(path)
                                && (granted == access || *granted == LocationAccess::Write)
                        })
                    {
                        return None;
                    }
                    let allowed = match subject.resource() {
                        Some(resource) => now.standing(&resource) == Standing::Has,
                        None => now.was_answered(subject),
                    };
                    allowed.then_some(id)
                })
                .collect();
        }
        Limits::of(now)
    }

    /// The account to hold a call's own writes to, for a turn that may be shut
    /// out of a folder of its own. The folders the turn's conversation gave it are among
    /// the places a file tool works in, whatever the limits.
    pub(crate) async fn held(&self) -> Option<RunAccess> {
        if self.holds_its_own_folders() {
            Some(self.now().await)
        } else {
            None
        }
    }

    /// Whether a folder of the turn's own conversation may be shut to it: by
    /// the limits its work came with, or because the person has it wait for
    /// their yes.
    fn holds_its_own_folders(&self) -> bool {
        self.handed_on.is_some()
            || self.list().iter().any(|listed| {
                matches!(listed, WaitsForYes::Resource(resource)
                    if matches!(resource.item, ResourceItem::Folder { .. }))
            })
    }

    /// The folders the person has wait for their yes by name, here or where
    /// the turn's work came from.
    pub(crate) fn listed_folders(&self) -> Vec<PathBuf> {
        let mut account = RunAccess {
            asks: self.asks(),
            apart: private_places(&self.state),
            ..RunAccess::default()
        };
        account.handed_on = self
            .handed_on
            .as_ref()
            .map(|handed_on| Box::new(handed_on.access.clone()));
        account
            .listed_folders()
            .into_iter()
            .map(Path::to_path_buf)
            .collect()
    }

    /// The limits the turn's work came with, where another run handed it on.
    pub(crate) fn handed_on(&self) -> Option<&HandedOn> {
        self.handed_on.as_ref()
    }

    /// Of the places a call may work in, those opened since the turn began:
    /// a yes the person gave the call itself is among them.
    pub(crate) fn opened_since<'a>(&self, places: &'a [PathBuf]) -> &'a [PathBuf] {
        places
            .strip_prefix(self.agent_config.standing_paths().as_slice())
            .unwrap_or_default()
    }

    /// The folders open to the turn as the record stands now, for the
    /// sandbox policy: those it was given, those it took, those the run that
    /// handed on its work had, and none past the limits it was handed. The
    /// account they were worked out from comes with them, for the rest of
    /// the policy.
    pub(super) async fn folders(&self) -> (TrustedWorkspacePolicy, RunAccess) {
        let (mut policy, answers) = self.given().await;
        let access = self.account(&policy, &answers);
        // What the turn was given and may not write, it may still read where
        // the limits its work came with leave it that.
        policy.changes_wait = access.holds_changes();
        for workspace in policy
            .active_workspace
            .iter_mut()
            .chain(&mut policy.attachments)
        {
            if !workspace.is_trusted || (workspace.can_write && writable(&access, &workspace.path))
            {
                continue;
            }
            let reads = readable(&access, &workspace.path);
            if workspace.can_write {
                // Attached for reading alone, it would keep the turn from
                // writing a folder inside it that the turn does have.
                workspace.is_trusted = false;
                if reads {
                    policy
                        .remembered_locations
                        .push((workspace.path.clone(), LocationAccess::Read));
                }
            } else {
                workspace.is_trusted = reads;
            }
        }
        policy.remembered_locations.retain_mut(|(path, granted)| {
            if !writable(&access, path) {
                *granted = LocationAccess::Read;
            }
            *granted == LocationAccess::Write || readable(&access, path)
        });
        policy.remembered_locations.extend(self.taken_folders());
        policy
            .remembered_locations
            .extend(self.folders_handed_on(&access));
        let machine = Resource::folder("/", LocationAccess::Write);
        if access.standing(&machine) == Standing::Has {
            policy
                .remembered_locations
                .push(("/".into(), LocationAccess::Write));
        }
        (policy, access)
    }

    /// The folders the run that handed on the work had which are open to
    /// this one too, by `access`, its account.
    fn folders_handed_on(&self, access: &RunAccess) -> Vec<(PathBuf, LocationAccess)> {
        let Some(handed_on) = &self.handed_on else {
            return Vec::new();
        };
        let had = |level| handed_on.access.open_folders(level);
        had(LocationAccess::Write)
            .into_iter()
            .chain(had(LocationAccess::Read))
            .filter(|folder| access.standing(folder) == Standing::Has)
            .filter_map(folder_of)
            .collect()
    }

    /// Settle the places a call may work in, which are open for writing but
    /// for what [`Self::check_writes`] holds back, and give the further ones
    /// open to it: what the turn took or was allowed, what the person allowed
    /// before it that is not among them, and what the run that handed on its
    /// work had. `places` are those its call carries, and `attached` the
    /// folders the conversation has now, which stay where the limits the turn
    /// was handed leave them open.
    pub(crate) async fn settle_places(
        &self,
        places: &mut Vec<PathBuf>,
        attached: &mut Vec<PathBuf>,
    ) -> Vec<(PathBuf, LocationAccess)> {
        let (policy, answers) = self.given().await;
        let access = self.account(&policy, &answers);
        let limited = self.holds_its_own_folders();
        if limited {
            // The turn's own, and then those a yes to this call opened.
            let own = places.len() - self.opened_since(places).len();
            let mut at = 0..;
            places.retain(|path| at.next() >= Some(own) || readable(&access, path));
            let from_the_start = &self.agent_config.withdrawable_paths;
            attached.retain(|path| {
                if from_the_start.contains(path) {
                    readable(&access, path)
                } else {
                    writable(&access, path)
                }
            });
        }
        let mut further = self.taken_folders();
        further.extend(
            policy
                .remembered_locations
                .into_iter()
                .filter(|(path, granted)| {
                    *granted == LocationAccess::Write
                        && !places.contains(path)
                        && !attached.contains(path)
                        && (!limited || writable(&access, path))
                }),
        );
        further.extend(self.folders_handed_on(&access));
        further
    }

    /// Hold a file tool's writes to the limits the turn was handed, among
    /// the places `opened_to` its call.
    pub(crate) async fn check_writes(
        &self,
        opened_to: &[PathBuf],
        tool_name: &str,
        params: &Value,
        ctx: &dyn ToolContext,
    ) -> Result<(), ToolError> {
        let Some(held) = self.held().await else {
            return Ok(());
        };
        crate::tool::workspace::require_open_for_writing(
            &held,
            self.opened_since(opened_to),
            tool_name,
            params,
            ctx,
        )
    }

    /// The folders the turn took or was allowed since it began.
    pub(crate) fn taken_folders(&self) -> Vec<(PathBuf, LocationAccess)> {
        self.taken_resources(&self.taken())
            .into_iter()
            .filter_map(folder_of)
            .collect()
    }

    /// What the turn took or was allowed since it began, but for logins,
    /// whose hold a mark ends. A folder that leads somewhere else by now is
    /// not the one it took.
    fn taken_resources(&self, taken: &[Taken]) -> Vec<Resource> {
        taken
            .iter()
            .filter(|taken| !taken.by_an_answer)
            .filter(|taken| !self.listed_after(&taken.resource, taken.at))
            .map(|taken| &taken.resource)
            .filter(|resource| match &resource.item {
                ResourceItem::Login { .. } => false,
                ResourceItem::Folder { path, .. } => {
                    let path = Path::new(path);
                    crate::tool::workspace::resolve_missing(path).as_deref() == Some(path)
                }
                _ => true,
            })
            .cloned()
            .collect()
    }

    /// Whether what waits for a yes is had without one, as the person set the
    /// gateway or the agent to run.
    pub(crate) fn skips_questions(&self) -> bool {
        super::session_policy(&self.config).skip_questions
    }

    /// Check whether every one of `needs` could be settled for `call` before
    /// the person is asked to approve the call itself. Something the call
    /// cannot have is refused and recorded here, so nobody is asked to approve
    /// a call that cannot run.
    pub(crate) async fn check_for_review(
        &self,
        needs: &[Resource],
        call: NamingCall<'_>,
    ) -> Result<(), ToolError> {
        if needs.is_empty() {
            return Ok(());
        }
        let (access, logins) = self.now_with_logins().await;
        let mut lacks = Vec::new();
        for named in needs {
            let (resource, because) = match self.settle(named, call, &logins) {
                Ok(resource) => (resource, None),
                Err(because) => (named.clone(), Some(because)),
            };
            let standing = match because {
                Some(_) => Standing::CannotHave,
                None => access.standing(&resource),
            };
            if standing == Standing::CannotHave {
                self.record(
                    &resource,
                    standing,
                    &Decision::Refused(because),
                    &call.recorded(),
                )
                .await?;
                lacks.push(lacked(&resource, standing, because));
            }
        }
        if !lacks.is_empty() {
            return Err(self.refused(call, lacks, &access).await);
        }
        Ok(())
    }

    /// What of `needs` waits for the person's yes, for a question about
    /// `call` to say that a yes to it opens it too. None where the call would
    /// be refused one of them whatever they say.
    pub(crate) async fn waiting_among(
        &self,
        needs: &[Resource],
        call: NamingCall<'_>,
    ) -> Option<Vec<AlsoOpens>> {
        if needs.is_empty() {
            return Some(Vec::new());
        }
        let (mut access, logins) = self.now_with_logins().await;
        let mut settled = Vec::with_capacity(needs.len());
        for named in needs {
            settled.push(self.settle(named, call, &logins).ok()?);
        }
        settled.sort_by_key(folders_first);
        let reply_action = is_reply_action(call.ctx);
        let mut waiting = Vec::new();
        for resource in settled {
            match access.standing(&resource) {
                Standing::Has => continue,
                Standing::CannotHave => return None,
                Standing::CanTake => {}
                Standing::MustAsk => waiting.push(AlsoOpens {
                    times_marked: logins.times_marked(&resource),
                    words: words_of_opening(&resource, &access, reply_action),
                    note: match &resource.item {
                        ResourceItem::Folder { path, .. } => {
                            crate::tool::workspace::what_it_holds_in(&self.state, Path::new(path))
                        }
                        _ => None,
                    },
                    resource: resource.clone(),
                }),
            }
            // It covers what is inside it, once it is had.
            access.own.push(resource);
        }
        // Nothing is asked where questions are skipped.
        if self.skips_questions() {
            waiting.clear();
        }
        Some(waiting)
    }

    /// Whether the run has `resource` by a yes to a question that said it
    /// opens each of `told`, and was given at the time beside it.
    async fn was_told_of(&self, resource: &Resource, told: &[(AlsoOpens, Instant)]) -> bool {
        if told.is_empty() {
            return false;
        }
        let (mut access, logins) = self.now_with_logins().await;
        let still_allowed = told.iter().filter(|(opens, at)| {
            opens.times_marked == logins.times_marked(&opens.resource)
                && !self.listed_after(&opens.resource, *at)
        });
        access
            .own
            .extend(still_allowed.map(|(opens, _)| opens.resource.clone()));
        access.standing(resource) == Standing::Has
    }

    /// What a yes the person gave to this very call while nothing waited on
    /// it opens to it, where that is all that `waiting` holds. The tool may
    /// be had by then without that yes, as where it was for more than one
    /// time.
    async fn told_earlier(
        &self,
        waiting: Vec<AlsoOpens>,
        call: NamingCall<'_>,
    ) -> (Vec<(AlsoOpens, Instant)>, Option<Uuid>) {
        let (Some(first), Ok(session_id)) = (waiting.first(), call.ctx.session_id().parse()) else {
            return (Vec::new(), None);
        };
        let raised = (call.tool.name().to_owned(), call.arguments.clone());
        let schedule_id = self
            .answer_place(Some(session_id))
            .and_then(|place| place.schedule_id);
        let used = crate::question::waiting::use_answer(
            &self.state,
            session_id,
            call.ctx.turn_id(),
            schedule_id,
            &QuestionSubject::for_resource(&first.resource),
            Some(raised),
            &waiting,
        )
        .await
        .unwrap_or_else(|error| {
            tracing::warn!(%session_id, %error, "cannot read the answers given earlier; the person is asked");
            None
        });
        match used {
            Some(taken) => {
                let now = Instant::now();
                (
                    waiting.into_iter().map(|opens| (opens, now)).collect(),
                    Some(taken.id),
                )
            }
            None => (Vec::new(), None),
        }
    }

    /// Have each of `needs` before `call` runs, or refuse the call with none
    /// of it run. Nothing is taken for a call that names something it cannot
    /// have. A login the person allowed once is had until what this returns
    /// is dropped, as the call ends.
    pub(crate) async fn obtain(
        &self,
        needs: &[Resource],
        call: NamingCall<'_>,
    ) -> Result<LoginsOfOneCall<'_>, ToolError> {
        let mut taken_answer: Option<Uuid> = None;
        let outcome = Box::pin(self.obtain_inner(needs, call, &mut taken_answer)).await;
        if outcome.is_err()
            && let Some(answer_id) = taken_answer
            && let Err(error) = self.state.storage.give_back_answers(vec![answer_id]).await
        {
            tracing::warn!(%answer_id, %error, "could not give back one-time answer after obtain failed");
        }
        outcome
    }

    async fn obtain_inner(
        &self,
        needs: &[Resource],
        call: NamingCall<'_>,
        taken_answer: &mut Option<Uuid>,
    ) -> Result<LoginsOfOneCall<'_>, ToolError> {
        let mut of_this_call = LoginsOfOneCall::begin(self);
        if needs.is_empty() {
            return Ok(of_this_call);
        }
        let (access, logins) = self.now_with_logins().await;
        let mut lacks = Vec::new();
        let mut wanted = Vec::new();
        for named in needs {
            let (resource, because) = match self.settle(named, call, &logins) {
                Ok(resource) => (resource, None),
                Err(because) => (named.clone(), Some(because)),
            };
            let standing = match because {
                Some(_) => Standing::CannotHave,
                None => access.standing(&resource),
            };
            match standing {
                Standing::Has => {
                    self.note_had(&access, &resource, &call.recorded()).await?;
                    if let ResourceItem::Tool { name } = &resource.item {
                        self.note_tool_named(name);
                    }
                }
                Standing::CanTake | Standing::MustAsk => {
                    let once = (resource, standing);
                    if !wanted.contains(&once) {
                        wanted.push(once);
                    }
                }
                Standing::CannotHave => {
                    self.record(
                        &resource,
                        standing,
                        &Decision::Refused(because),
                        &call.recorded(),
                    )
                    .await?;
                    lacks.push(lacked(&resource, standing, because));
                }
            }
        }
        if !lacks.is_empty() {
            return Err(self.refused(call, lacks, &access).await);
        }
        // A folder comes before those inside it, which it then covers.
        wanted.sort_by_key(|(resource, _)| folders_first(resource));
        // What the person allowed as they allowed the call itself.
        let mut told = call
            .ctx
            .call_admission()
            .map(|admission| admission.allowed_beside())
            .unwrap_or_default();
        let waiting: Vec<_> = wanted
            .iter()
            .filter(|(_, standing)| *standing == Standing::MustAsk)
            .map(|(resource, _)| resource.clone())
            .collect();
        if told.is_empty() && !waiting.is_empty() {
            let waiting = self.waiting_among(&waiting, call).await;
            let (earlier, answer_id) = self.told_earlier(waiting.unwrap_or_default(), call).await;
            told = earlier;
            *taken_answer = answer_id;
        }
        for (resource, _) in wanted {
            // The person may have listed this while an earlier question
            // waited. Decide and record it under the limits in force now.
            let (access, logins) = self.now_with_logins().await;
            let standing = access.standing(&resource);
            let (decision, marks_answered) = match standing {
                Standing::Has => continue,
                Standing::CannotHave => (Decision::Refused(None), None),
                Standing::CanTake => (Decision::Taken, None),
                Standing::MustAsk => {
                    let asked = &Decision::Asked;
                    self.record(&resource, standing, asked, &call.recorded())
                        .await?;
                    if self.was_told_of(&resource, &told).await {
                        let marks = logins.times_marked(&resource);
                        (Decision::Allowed(AnswerScope::Once), marks)
                    } else {
                        let subject = QuestionSubject::for_resource(&resource);
                        let prompt =
                            prompt(&resource, &self.state, &access, is_reply_action(call.ctx));
                        self.ask(subject, prompt, call).await
                    }
                }
            };
            // Constitutive (record_durability.rs): what the turn could use is
            // part of what it did, so nothing is had that is not recorded.
            self.record(&resource, standing, &decision, &call.recorded())
                .await?;
            if let Decision::Refused(because) = decision {
                let lacks = vec![lacked(&resource, standing, because)];
                return Err(self.refused(call, lacks, &access).await);
            }
            // Leaving the sandbox is for the call that asked, and so is one
            // yes to a tool the person asked to be asked about: the next call
            // is decided afresh.
            let for_the_call = match &resource.item {
                ResourceItem::Unconfined => true,
                ResourceItem::Tool { .. } => {
                    decision == Decision::Allowed(AnswerScope::Once) && access.lists(&resource)
                }
                _ => false,
            };
            if for_the_call {
                continue;
            }
            let is_login = matches!(resource.item, ResourceItem::Login { .. });
            let times_marked = marks_answered.or_else(|| logins.times_marked(&resource));
            if is_login && times_marked != self.marked_now(&resource).await {
                let lacks = vec![lacked(&resource, Standing::MustAsk, None)];
                return Err(self.refused(call, lacks, &access).await);
            }
            let had = Taken::new(resource, &decision, times_marked);
            // A one-off login answer belongs to this command. A one-off
            // folder answer lasts for the turn.
            if is_login && decision == Decision::Allowed(AnswerScope::Once) {
                of_this_call.add(had);
            } else {
                self.take(had).await;
            }
        }
        Ok(of_this_call)
    }

    /// Have `resource` for the rest of the turn. The decision that gave it is
    /// recorded first.
    ///
    /// Where the person's yes was remembered, the turn has it by that answer
    /// and for as long as it stands, so forgetting it closes it to this turn
    /// too. The model goes on being offered a tool all the same.
    pub(crate) async fn keep(&self, resource: Resource, decision: &Decision) {
        self.take(Taken::new(resource, decision, None)).await;
    }

    pub(super) async fn take(&self, mut had: Taken) {
        had.by_an_answer = self.now().await.standing(&had.resource) == Standing::Has;
        if !had.by_an_answer || matches!(had.resource.item, ResourceItem::Tool { .. }) {
            // Two calls made at once may each have named it.
            let mut taken = self.taken();
            taken.retain(|taken| {
                (&taken.resource, taken.times_marked) != (&had.resource, had.times_marked)
            });
            taken.push(had);
        }
        self.state.sandbox_grants.changed();
    }

    /// Open to a file tool the place it found it could not reach: `None`
    /// where the request goes on to whoever judges requests for the person.
    ///
    /// A folder to write in is never taken for the call here. The refusal
    /// gives its name, and the call is made again naming it.
    pub(crate) async fn reach_place(
        &self,
        request: &swage_core::LocationRequest,
        call: NamingCall<'_>,
    ) -> Result<Option<(PathBuf, LocationAccess)>, ToolError> {
        let resource = Resource::folder(request.path.clone(), request.access);
        let access = self.now().await;
        match access.standing(&resource) {
            Standing::Has => self.note_had(&access, &resource, &call.recorded()).await?,
            standing @ Standing::CanTake => {
                self.record(
                    &resource,
                    standing,
                    &Decision::Refused(None),
                    &call.recorded(),
                )
                .await?;
                let lacks = vec![lacked(&resource, standing, None)];
                return Err(self.refused(call, lacks, &access).await);
            }
            // What the person said waits for their own yes is no judge's, and
            // neither is what they have said yes to.
            Standing::MustAsk
                if self.is_configured()
                    && judge::may_decide_folder(&access, &resource)
                    && !self.allowed_with_the_call(&resource, call).await =>
            {
                return Ok(None);
            }
            Standing::MustAsk | Standing::CannotHave => {
                self.obtain(std::slice::from_ref(&resource), call).await?;
            }
        }
        Ok(Some((request.path.clone().into(), request.access)))
    }

    /// Whether the person allowed `resource` as they allowed `call` itself.
    async fn allowed_with_the_call(&self, resource: &Resource, call: NamingCall<'_>) -> bool {
        match call.ctx.call_admission() {
            Some(admission) => {
                self.was_told_of(resource, &admission.allowed_beside())
                    .await
            }
            None => false,
        }
    }

    /// The current standing of `name` under this turn's limits.
    pub(crate) async fn tool_standing(&self, name: &str) -> Standing {
        self.now().await.standing(&tool_named(name))
    }

    /// A late question about an action or a particular version must go
    /// through the call review too. Asking for the named resource would
    /// give the turn every action, or every version, on one yes.
    pub(crate) async fn review_for_dispatch(
        &self,
        reviewed: bool,
        call: NamingCall<'_>,
    ) -> Result<PermissionCheckResult, ToolError> {
        let key = call.grant()?;
        if !reviewed
            && !self.skips_questions()
            && (matches!(
                swage_tool::approval_subject::approval_subject(call.tool, call.arguments),
                QuestionSubject::ToolCall {
                    action: Some(_),
                    ..
                }
            ) || (call.tool.version_review().is_some() && call.ctx.call_admission().is_some()))
            && self.tool_standing(key).await == Standing::MustAsk
        {
            let timer = self
                .tool_rules()
                .require_approval
                .into_iter()
                .find(|entry| entry.tool_name == key);
            return Ok(PermissionCheckResult::RequiresApproval {
                timeout_secs: timer.as_ref().and_then(|entry| entry.timeout_secs),
                timeout_policy: timer.and_then(|entry| entry.timeout_policy),
            });
        }
        self.have_tool(reviewed, call).await?;
        Ok(PermissionCheckResult::Allowed)
    }

    /// Have `tool`, which the turn's grants do not reach, for the call that
    /// was just made of it. `reviewed` says that the call goes on to a
    /// question of its own. Where there is somebody to put that one to, it
    /// stands for this one, and its yes is what lets the call run: nothing is
    /// had until then.
    pub(crate) async fn have_tool(
        &self,
        reviewed: bool,
        call: NamingCall<'_>,
    ) -> Result<(), ToolError> {
        let resource = tool_named(call.grant()?);
        let standing = self.now().await.standing(&resource);
        if reviewed && standing == Standing::MustAsk && call.ctx.questions().is_some() {
            return Ok(());
        }
        self.obtain(&[resource], call).await.map(drop)
    }

    /// Have `tool`, which the turn's own grants reach, for the call that was
    /// just made of it, where it waits for a yes all the same.
    pub(crate) async fn have_granted_tool(
        &self,
        reviewed: bool,
        call: NamingCall<'_>,
    ) -> Result<(), ToolError> {
        if self.granted_tool_waits(call.grant()?).await {
            self.have_tool(reviewed, call).await?;
        }
        Ok(())
    }

    /// Whether `name`, a tool the turn's own grants reach, waits for a yes
    /// this turn has not had: the person has listed it since the turn began,
    /// or taken back the yes that let its calls go without a question, or the
    /// run that handed on the work would have had to ask for it. What a
    /// conversation was given is for the person's own work in it, so a tool
    /// that run did not have is had as that run would have had it.
    pub(crate) async fn granted_tool_waits(&self, name: &str) -> bool {
        self.waited_for_it_where_handed_on(name)
            || ((self.tools_listed_since().iter())
                .chain(&self.taken.unreviewed)
                .any(|waits| waits == name)
                && self.now().await.standing(&tool_named(name)) != Standing::Has)
    }

    fn installed_grant(&self, name: &str) -> bool {
        self.state
            .tool_names()
            .iter()
            .any(|tool| operation::of_tool(tool).any(|key| key == name))
    }

    fn waited_for_it_where_handed_on(&self, name: &str) -> bool {
        let Some(handed_on) = &self.handed_on else {
            return false;
        };
        let tool = tool_named(name);
        // A tool made for this turn alone was nobody's to hand on. One that
        // run was given and the person reviews has the review of the call
        // itself, which these limits put it to.
        self.installed_grant(name)
            && handed_on.access.standing(&tool) > Standing::CanTake
            && !handed_on.access.reviews(&tool)
            && !(self.taken().iter()).any(|taken| taken.resource == tool && !taken.by_an_answer)
    }

    fn named_tools(&self) -> std::sync::MutexGuard<'_, Vec<String>> {
        self.taken
            .named_tools
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn note_tool_named(&self, grant: &str) {
        let mut names = self.named_tools();
        if !names.iter().any(|name| name == grant) {
            names.push(grant.to_owned());
        }
    }

    /// The tools the turn took since it began, or had and named.
    pub(crate) fn taken_tools(&self) -> Vec<String> {
        let named = self.named_tools().clone();
        self.taken()
            .iter()
            .filter_map(|taken| match &taken.resource.item {
                ResourceItem::Tool { name } => Some(name.clone()),
                _ => None,
            })
            .chain(named)
            .collect()
    }

    /// Record, once in a turn, that the run has `resource` only because of
    /// how it runs. What it was given or took is on the record already.
    pub(crate) async fn note_had(
        &self,
        access: &RunAccess,
        resource: &Resource,
        call: &RecordedCall,
    ) -> Result<(), ToolError> {
        if access.was_given(resource) {
            return Ok(());
        }
        // Held while it is written, so that a call made beside this one waits
        // for the record, and one made after a write that failed tries again.
        let mut noted = self.taken.noted.lock().await;
        if !noted.contains(resource) {
            self.record(resource, Standing::Has, &Decision::Had, call)
                .await?;
            noted.insert(resource.clone());
        }
        Ok(())
    }

    /// Whether a command may connect to `host`, for the proxy its network
    /// goes through.
    pub(crate) async fn reaches_site(&self, host: &str) -> bool {
        let site = Resource::site(host);
        self.now().await.standing(&site) == Standing::Has
    }

    /// Whether the settings name `host` in full as a site to open unasked, in
    /// the browser's list or the commands'. The person's own list still has
    /// it wait for their yes.
    pub(crate) fn settings_open_site(&self, host: &str) -> bool {
        let host = swage_protocol::client::resource::site_host(host);
        (self.config.runtime.tools.browser.allow_hosts.iter())
            .chain(&self.config.sandbox.egress_hosts)
            .any(|listed| swage_protocol::client::resource::site_host(listed) == host)
    }

    /// Say in `result` what limit of Swage's stopped the command that
    /// produced it, where its own output complains of one, and record it.
    /// `kept` are the local sockets and sites the sandbox kept from it.
    pub(crate) async fn explain(
        &self,
        call: NamingCall<'_>,
        kept: Vec<Resource>,
        result: &mut Value,
    ) {
        let complaint = result["output"].as_str().and_then(Complaint::in_output);
        if complaint.is_none() && kept.is_empty() {
            return;
        }
        let access = self.now().await;
        let folders = complaint.iter().flat_map(|complaint| {
            complaint
                .folders()
                .map(|folder| Resource::folder(folder, LocationAccess::Write))
        });
        let mut lacks: Vec<(Resource, Standing)> = Vec::new();
        for resource in folders.chain(kept) {
            let standing = access.standing(&resource);
            if standing != Standing::Has && !lacks.iter().any(|(lacked, _)| *lacked == resource) {
                lacks.push((resource, standing));
            }
        }
        if lacks.is_empty() && !complaint.is_some_and(|said| said.is_of_the_sandbox_alone()) {
            return;
        }
        let refused = Decision::Refused(None);
        let recorded = call.recorded();
        // The command has run. A record that cannot be written takes nothing
        // back, so it is reported and the result still says what happened.
        if lacks.is_empty()
            && let Err(error) = self
                .record_event(None, Standing::CannotHave, &refused, &recorded)
                .await
        {
            tracing::warn!(%error, "cannot record what a command was refused");
        }
        for (resource, standing) in &lacks {
            if let Err(error) = self.record(resource, *standing, &refused, &recorded).await {
                tracing::warn!(%error, "cannot record what a command was refused");
            }
        }
        let lacks = lacks
            .iter()
            .map(|(resource, standing)| lacked(resource, *standing, None))
            .collect();
        let refusal = refusal(call.tool, lacks, &access);
        if let Some(result) = result.as_object_mut() {
            result.insert(ABOUT_REFUSED.into(), about_refused(&refusal, true).into());
            result.insert(REFUSED.into(), json!(refusal));
        }
    }

    /// `named` as this machine has it: the one place that says which kinds of
    /// thing a call can name here, and what its name comes to.
    fn settle(
        &self,
        named: &Resource,
        call: NamingCall<'_>,
        logins: &StoredLogins,
    ) -> Result<Resource, RefusedBecause> {
        if named.machine.is_some() || !call.here {
            return Err(RefusedBecause::NotOffered);
        }
        let runs_commands =
            call.tool.effect(call.arguments) == swage_tool::session_policy::CallEffect::Run;
        match &named.item {
            ResourceItem::Folder { path, access } => {
                let path = self.absolute(path);
                let path = match path.canonicalize() {
                    Ok(path) => path,
                    // A file tool makes the folders above a new file. A
                    // command's sandbox can only show one that is there.
                    Err(_) if !runs_commands => crate::tool::workspace::resolve_missing(&path)
                        .ok_or(RefusedBecause::NotFound)?,
                    Err(_) => return Err(RefusedBecause::NotFound),
                };
                // The whole machine is no one thing.
                if path.parent().is_none() {
                    return Err(RefusedBecause::NotOffered);
                }
                let path = path_text(&path).ok_or(RefusedBecause::NotOffered)?;
                Ok(Resource::folder(path, *access))
            }
            ResourceItem::Tool { name } => {
                if call.grant().is_ok_and(|key| key == name) || self.installed_grant(name) {
                    Ok(named.clone())
                } else {
                    Err(RefusedBecause::NotFound)
                }
            }
            // A host as an address gives it, and not an address or a pattern.
            ResourceItem::Site { host } => match url::Host::parse(host) {
                Ok(parsed) if !parsed.to_string().contains('*') => Ok(Resource::site(host)),
                _ => Err(RefusedBecause::NotFound),
            },
            ResourceItem::LocalService { path } => {
                use std::os::unix::fs::FileTypeExt;
                let path = self
                    .absolute(path)
                    .canonicalize()
                    .map_err(|_| RefusedBecause::NotFound)?;
                let kind = path
                    .metadata()
                    .map_err(|_| RefusedBecause::NotFound)?
                    .file_type();
                if path.parent().is_none() {
                    return Err(RefusedBecause::NotOffered);
                }
                if !(kind.is_socket() || kind.is_dir()) {
                    return Err(RefusedBecause::NotFound);
                }
                let path = path_text(&path).ok_or(RefusedBecause::NotOffered)?;
                Ok(Resource::here(ResourceItem::LocalService { path }))
            }
            // Only a command or a program is held by the sandbox.
            ResourceItem::Unconfined if runs_commands => Ok(named.clone()),
            ResourceItem::Login { name, .. } => logins.settle(name),
            ResourceItem::Setting { .. }
            | ResourceItem::Administrator
            | ResourceItem::AdministratorCommand { .. }
            | ResourceItem::Unconfined => Err(RefusedBecause::NotOffered),
        }
    }

    /// `path` as a call here means it.
    fn absolute(&self, path: &str) -> PathBuf {
        match (path.strip_prefix('~'), home_folder()) {
            (Some(""), Some(home)) => home,
            (Some(rest), Some(home)) if rest.starts_with('/') => home.join(&rest[1..]),
            _ => self.agent_config.working_directory.join(path),
        }
    }

    /// Decide one concrete action only. It never enters the turn's taken
    /// resources, even if the same command is requested a second time.
    pub(crate) async fn administrator_command(
        &self,
        resource: &Resource,
        call: NamingCall<'_>,
    ) -> Result<bool, ToolError> {
        let access = self.now().await;
        let standing = access.standing(resource);
        let recorded = call.recorded();
        let mut stop = call.ctx.call_stop().map(|stop| stop.attend());
        let mut cancelled = false;
        let decision = match standing {
            Standing::CannotHave => Decision::Refused(None),
            Standing::MustAsk => {
                self.record(resource, standing, &Decision::Asked, &recorded)
                    .await?;
                let action = crate::question::wording::resource_words(resource);
                let prompt = format!(
                    "Let the agent {action}?\n\nThis runs outside Swage’s sandbox. \
                     Allowing it once covers just this call. If Swage offers to remember \
                     your answer, it covers this exact command unless you choose any command \
                     for this computer and login."
                );
                let answer = self.ask(QuestionSubject::for_resource(resource), prompt, call);
                if let Some(stop) = &mut stop {
                    tokio::select! {
                        biased;
                        _ = stop.raised() => {
                            cancelled = true;
                            answered(&Err(QuestionError::Gone))
                        }
                        result = answer => result.0,
                    }
                } else {
                    answer.await.0
                }
            }
            Standing::CanTake => Decision::Taken,
            Standing::Has => Decision::Had,
        };
        self.record(resource, standing, &decision, &recorded)
            .await?;
        if cancelled && let Some(stop) = stop {
            return Err(stop.cut_off(swage_tool::call_stop::CutOff::NotStarted, call.tool.name()));
        }
        if let Decision::Refused(because) = decision {
            return Err(self
                .refused(call, vec![lacked(resource, standing, because)], &access)
                .await);
        }
        Ok(matches!(decision, Decision::Allowed(AnswerScope::Once)) || self.skips_questions())
    }

    /// Ask about the use the person would be allowing. Beside what they
    /// decided is how often a login it is about had been marked by then. The
    /// call waits for the answer; a turn nobody attends has nobody to ask.
    async fn ask(
        &self,
        subject: QuestionSubject,
        prompt: String,
        call: NamingCall<'_>,
    ) -> (Decision, Option<u32>) {
        if self.skips_questions() {
            return (Decision::Taken, None);
        }
        let Some(questions) = call.ctx.questions() else {
            return (Decision::Refused(Some(RefusedBecause::NobodyToAsk)), None);
        };
        // A question whether the call may have its tool stands for the call,
        // so it says what else the call would ask for.
        let admission = call.ctx.call_admission().filter(|_| {
            matches!(&subject, QuestionSubject::ToolCall { tool, .. } if call.grant().is_ok_and(|key| key == tool))
        });
        let also_opens = admission
            .map(|admission| admission.to_tell())
            .unwrap_or_default();
        let context = swage_storage::model::with_tool_call_id(
            AlsoOpens::kept_in(&also_opens, None),
            call.ctx.call_id(),
        );
        let (timeout_secs, timeout_policy) = match &subject {
            QuestionSubject::ToolCall { tool, .. } => self
                .tool_rules()
                .require_approval
                .into_iter()
                .find(|entry| entry.tool_name == *tool)
                .map_or((None, None), |entry| {
                    (entry.timeout_secs, entry.timeout_policy)
                }),
            _ => (None, None),
        };
        let answer = questions
            .ask_with_marks(ToolQuestion {
                prompt,
                subject,
                tool_name: call.tool.name().to_owned(),
                arguments: call.arguments.clone(),
                context,
                timeout_secs,
                timeout_policy,
                hook_name: None,
                under_way: None,
                gone: None,
            })
            .await;
        if let (Some(admission), Ok(_)) = (admission, &answer) {
            admission.allow_what_was_told();
        }
        let marks = answer.as_ref().ok().and_then(|(_, marks)| *marks);
        (answered(&answer.map(|(scope, _)| scope)), marks)
    }

    /// Put a question about the call `ctx` runs to the person, where the
    /// call and not this account raised it, and record that it was asked and
    /// what came of it. Gives how often a login it asks about had been marked
    /// by the answer.
    pub(crate) async fn ask_about_call(
        &self,
        mut question: ToolQuestion,
        ctx: &dyn ToolContext,
    ) -> Result<Option<u32>, ToolError> {
        let tool = question.tool_name.clone();
        question.context = swage_storage::model::with_tool_call_id(question.context, ctx.call_id());
        let resource = question
            .subject
            .resource()
            .unwrap_or_else(|| tool_named(&tool));
        let subject = question.subject.clone();
        let call = RecordedCall::new(&tool, ctx);
        let standing = Standing::MustAsk;
        self.record(&resource, standing, &Decision::Asked, &call)
            .await?;
        let answer = match ctx.questions() {
            Some(person) => person.ask_with_marks(question).await,
            None => Err(QuestionError::Unavailable),
        };
        let marks = answer.as_ref().ok().and_then(|(_, marks)| *marks);
        let answer = answer.map(|(scope, _)| scope);
        self.record(&resource, standing, &answered(&answer), &call)
            .await?;
        answer
            .map(|_| marks)
            .map_err(|error| error.into_tool_error(tool, &subject))
    }

    /// Record what was decided about `resource`: one `resource_decided`
    /// event on the turn.
    pub(crate) async fn record(
        &self,
        resource: &Resource,
        standing: Standing,
        decision: &Decision,
        call: &RecordedCall,
    ) -> Result<(), ToolError> {
        self.record_event(Some(resource), standing, decision, call)
            .await
    }

    /// `resource` is `None` where a command was stopped and what it says does
    /// not tell at what.
    async fn record_event(
        &self,
        resource: Option<&Resource>,
        standing: Standing,
        decision: &Decision,
        call: &RecordedCall,
    ) -> Result<(), ToolError> {
        self.write_record(resource, standing, decision, call)
            .await
            .map_err(|message| {
                ToolError::ExecutionFailed {
                    name: call.tool.clone(),
                    message,
                }
                .before_execution()
            })
    }

    async fn write_record(
        &self,
        resource: Option<&Resource>,
        standing: Standing,
        decision: &Decision,
        call: &RecordedCall,
    ) -> Result<(), String> {
        self.state
            .storage
            .create_audit_event(
                ResourceDecision {
                    session_id: match call.owner {
                        // The call may stand in a folder of its own, with no
                        // session to put the record in.
                        DecidedFor::ScheduleRun { .. } => self.session_id,
                        DecidedFor::Asker(_) => call.session_id.parse().ok(),
                    },
                    owner: call.owner,
                    tool: &call.tool,
                    call_id: call.call_id.as_deref(),
                    resource,
                    standing,
                    decision,
                    permission: self.config.permission_choice(),
                    limits_handed_on: Some(self.handed_on.is_some()),
                }
                .into(),
            )
            .await
            .map(|_| ())
            .map_err(|error| {
                let shown = resource
                    .map_or_else(|| "something it did not name".into(), Resource::to_string);
                format!(
                    "what was decided about {shown} could not be recorded, so nothing ran: {error}"
                )
            })
    }

    /// The error of a call refused what `lacks` names.
    async fn refused(
        &self,
        call: NamingCall<'_>,
        lacks: Vec<LackedResource>,
        access: &RunAccess,
    ) -> ToolError {
        let mut refusal = refusal(call.tool, lacks, access);
        self.name_open_logins(&mut refusal).await;
        ToolError::ResourceRefused {
            name: call.tool.name().to_owned(),
            refusal: Box::new(refusal),
        }
    }

    fn taken(&self) -> std::sync::MutexGuard<'_, Vec<Taken>> {
        self.taken
            .resources
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// What the record gives the turn, before the limits it was handed.
    async fn given(&self) -> (TrustedWorkspacePolicy, crate::question::SessionAnswers) {
        let attachments = match self.topic_id {
            Some(topic_id) => {
                match load_workspace_attachment_access(&self.state.storage, topic_id).await {
                    Ok(access) => Some(access),
                    Err(error) => {
                        tracing::warn!(%topic_id, %error, "cannot read the topic's attachments; remembered locations are mounted read-only");
                        None
                    }
                }
            }
            None => Some(Vec::new()),
        };
        let attachments_known = attachments.is_some();
        let mut policy = TrustedWorkspacePolicy::from_attachments(
            attachments.unwrap_or_default(),
            self.active_workspace_attachment_id,
        );
        if super::worker_placement_metadata_present(self.session_metadata.as_ref()) {
            apply_worker_placement_permission(
                &mut policy,
                &self.agent_config,
                self.placement_access().await,
            );
        }
        // The attachments were looked at as they were read; a placed worker's
        // directory is the one its session recorded.
        policy.active_workspace.take_if(|grant| {
            let place =
                crate::tool::workspace::led_elsewhere_under(&self.state.config_root, &grant.path);
            if let Some(place) = &place {
                tracing::warn!(path = %grant.path.display(), place = %place.display(), "the turn's folder now leads somewhere else; it is left out of the sandbox");
            }
            place.is_some()
        });
        let answers = crate::question::SessionAnswers::load_for(
            &self.state,
            self.answer_session(),
            self.answer_place(self.answer_session()).as_ref(),
        )
        .await;
        grant_remembered_locations(
            &mut policy,
            &answers,
            self.session_metadata.as_ref(),
            attachments_known,
        );
        (policy, answers)
    }

    /// A worktree can be outside the folder that authorised it. Its path
    /// alone cannot tell whether the source still allows writes.
    async fn placement_access(&self) -> Option<LocationAccess> {
        let access = |write| {
            if write {
                LocationAccess::Write
            } else {
                LocationAccess::Read
            }
        };
        // Work that may not have the directory the session was placed in is
        // done in the folder Swage keeps for the session, which no attachment
        // gives (`worker_placement_within`).
        if self.agent_config.working_directory_source == Some(super::ToolRootSource::ManagedScratch)
        {
            return Some(LocationAccess::Write);
        }
        let Some(session_id) = self
            .session_id
            .or_else(|| self.delegated_session.get().map(|child| child.session_id))
        else {
            // Provisioning only. bind_placement checks the child session
            // before the worker can make its first call.
            let write = self
                .session_metadata
                .as_ref()
                .and_then(|metadata| metadata.get(super::WORKER_PLACEMENT_CAN_WRITE_METADATA_KEY))
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            return Some(access(write));
        };
        let session = match self.state.storage.get_session(session_id).await {
            Ok(Some(session)) => session,
            Ok(None) => return None,
            Err(error) => {
                tracing::warn!(%session_id, %error, "cannot read the session a worker's placement is recorded in");
                return None;
            }
        };
        match super::reauthorise_session_worker_placement(&self.state, &session).await {
            Ok(placement) => placement
                .filter(|place| place.path == self.agent_config.working_directory)
                .map(|place| access(place.can_write)),
            Err(error) => {
                tracing::info!(%session_id, %error, "the worker no longer has the folder it was placed in");
                None
            }
        }
    }

    fn account(
        &self,
        policy: &TrustedWorkspacePolicy,
        answers: &crate::question::SessionAnswers,
    ) -> RunAccess {
        let mut account = self.before_answers(policy);
        account.own.extend(self.taken_resources(&self.taken()));
        self.with_answers(account, policy, answers)
    }

    fn with_answers(
        &self,
        mut account: RunAccess,
        policy: &TrustedWorkspacePolicy,
        answers: &crate::question::SessionAnswers,
    ) -> RunAccess {
        // A folder's answer stands as the policy takes it.
        let subjects = answers.subjects();
        account.held = policy
            .remembered_locations
            .iter()
            .filter_map(|(path, access)| {
                path_text(&sandbox_path(path)).map(|path| Resource::folder(path, *access))
            })
            .chain(
                subjects
                    .iter()
                    .filter(|subject| !matches!(subject, QuestionSubject::Location { .. }))
                    .filter_map(QuestionSubject::resource),
            )
            .chain(account.held)
            .collect();
        account.own.extend(self.allowed_since(policy, answers));
        account.answers = subjects
            .into_iter()
            .filter(|subject| subject.resource().is_none())
            .collect();
        account
    }

    /// What the turn's calls of tools are checked against, before a remembered
    /// answer or how freely the agent runs is counted.
    fn tool_rules(&self) -> swage_tool::permission::PermissionConfig {
        super::turn_permissions(
            &self.config,
            &self.state.active_config().runtime.tools.permissions,
            &self.state.tool_names(),
        )
    }

    fn before_answers(&self, policy: &TrustedWorkspacePolicy) -> RunAccess {
        use swage_tool::permission::permits;
        let folder = |path: &Path, access| {
            path_text(&sandbox_path(path)).map(|path| Resource::folder(path, access))
        };
        let named_to_wait: Vec<Resource> = self
            .list()
            .iter()
            .filter_map(|listed| match listed {
                WaitsForYes::Resource(resource) => Some(placed(resource)),
                WaitsForYes::PrivatePlaces => None,
            })
            .collect();
        // What the person lets every agent have, but for what they named to
        // wait for their yes.
        let let_through =
            |listed: &Resource| !named_to_wait.iter().any(|waits| waits.covers(listed));
        let workspaces = policy
            .active_workspace
            .iter()
            .chain(&policy.attachments)
            .map(|workspace| TrustedWorkspacePath {
                path: sandbox_path(&workspace.path),
                ..workspace.clone()
            })
            // To have a folder wait for the yes is the later word on it.
            .filter(|workspace| {
                !named_to_wait.iter().any(|listed| match &listed.item {
                    ResourceItem::Folder { path, .. } => workspace.path.starts_with(path),
                    _ => false,
                })
            })
            .chain(
                policy
                    .read_only_limits
                    .iter()
                    .map(|path| TrustedWorkspacePath {
                        path: sandbox_path(path),
                        is_trusted: false,
                        can_read: false,
                        can_write: false,
                    }),
            )
            .collect();
        let asks = self.asks();
        let rules = self.tool_rules();
        // One the person asked to be asked about waits, granted or not.
        let installed = self.state.tool_names();
        let keys: std::collections::BTreeSet<_> = installed
            .iter()
            .flat_map(|tool| operation::of_tool(tool))
            .collect();
        let (reviewed, granted_tools): (Vec<_>, Vec<_>) = keys
            .iter()
            .copied()
            .filter(|name| permits(&rules.allow, &rules.deny, name, |_, _| false))
            .map(tool_named)
            .partition(|tool| asks.contains(tool));
        let listed_sites = self
            .config
            .runtime
            .tools
            .browser
            .allow_hosts
            .iter()
            .chain(&self.config.sandbox.egress_hosts)
            .map(|host| Resource::site(host))
            .filter(let_through);
        let listed_services = self
            .config
            .sandbox
            .local_sockets
            .iter()
            .filter_map(|listed| listed_service(listed))
            .map(Resource::here)
            .filter(let_through);
        // With the sandbox switched off, no command of the run is confined.
        let unconfined =
            (!self.config.sandbox.enabled).then(|| Resource::here(ResourceItem::Unconfined));
        let held = granted_tools
            .into_iter()
            .chain(listed_sites)
            .chain(listed_services)
            .chain(unconfined)
            .collect();
        // A worktree made for the worker is its own too, to read where the
        // folder it is of may only be read.
        let worktree = policy.active_workspace.as_ref().filter(|workspace| {
            recorded_placement(self.session_metadata.as_ref())
                .ok()
                .flatten()
                .is_some_and(|placement| {
                    workspace.path == placement.path
                        && !placement.path.starts_with(&placement.authority_path)
                })
        });
        let worktree = worktree.and_then(|workspace| {
            let access = if workspace.can_write {
                LocationAccess::Write
            } else {
                LocationAccess::Read
            };
            folder(&workspace.path, access)
        });
        let own_directory = (self.agent_config.working_directory_source
            == Some(ToolRootSource::ManagedScratch))
        .then_some(&self.agent_config.working_directory);
        let own = own_directory
            .into_iter()
            .chain(&self.agent_config.tool_output_directory)
            .filter_map(|path| folder(path, LocationAccess::Write))
            .chain(worktree)
            .collect();
        // Dispatch has already combined both scopes and escaped literal
        // bundle members. Keep those same rules when handing work on.
        let mut refused: Vec<_> = rules.deny.iter().map(|name| tool_named(name)).collect();
        // An operation that requires an explicit grant cannot be
        // obtained later through a wildcard.
        refused.extend(
            keys.into_iter()
                .filter(|name| {
                    operation::named_only(name)
                        && !permits(&rules.allow, &rules.deny, name, |_, _| false)
                })
                .map(tool_named),
        );
        let confined = super::session_policy(&self.config).requests_sandbox();
        RunAccess {
            agents: vec![self.agent_config.agent_id.clone()],
            preset: self
                .handed_on
                .as_ref()
                .map_or(self.config.permission_preset, |handed_on| {
                    handed_on.own_preset
                }),
            asks_before_changes: self.config.ask_before_changes,
            refused,
            asks,
            apart: private_places(&self.state),
            workspaces,
            held,
            reviewed,
            own,
            answers: Vec::new(),
            home: home_folder(),
            // A command that runs outside the sandbox has the machine's.
            network: if confined {
                self.config.sandbox.network
            } else {
                Default::default()
            },
            runs_degraded: !confined || self.config.sandbox.allow_degraded_execution,
            logins_unread: false,
            login_marks: Default::default(),
            handed_on_at: None,
            schedule: None,
            earlier_answers: Vec::new(),
            independent: None,
            handed_on: self
                .handed_on
                .as_ref()
                .map(|handed_on| Box::new(handed_on.access.clone())),
        }
    }

    /// What waits for the person's yes in this turn.
    fn asks(&self) -> Vec<Resource> {
        let mut asks = waits_for_a_yes(&self.state, &self.config);
        let since = (self.list().iter())
            .flat_map(|listed| held_back(&self.state, listed))
            .chain(
                self.tools_listed_since()
                    .iter()
                    .map(|name| tool_named(name)),
            )
            .collect::<Vec<_>>();
        for resource in since {
            if !asks.contains(&resource) {
                asks.push(resource);
            }
        }
        asks
    }

    /// What the person allowed that the limits the work came with do not
    /// reach: after it was handed to this turn, or to the schedule whose run
    /// this is.
    fn allowed_since(
        &self,
        policy: &TrustedWorkspacePolicy,
        answers: &crate::question::SessionAnswers,
    ) -> Vec<Resource> {
        let Some(handed_on) = &self.handed_on else {
            return Vec::new();
        };
        answers
            .reaching(&handed_on.access)
            .filter(|subject| match subject {
                // As the policy takes it, which leaves out a folder that now
                // leads somewhere else.
                QuestionSubject::Location { path, .. } => policy
                    .remembered_locations
                    .iter()
                    .any(|(held, _)| held == Path::new(path)),
                _ => true,
            })
            .filter_map(QuestionSubject::resource)
            .collect()
    }
}

/// What waits for the person's yes under `config`: what they listed, what
/// holds agents, and the tools they asked to be asked about.
pub(crate) fn waits_for_a_yes(
    state: &AppState,
    config: &swage_config::ResolvedConfig,
) -> Vec<Resource> {
    let tools = state.tool_names();
    config
        .waits_for_yes
        .iter()
        .flat_map(|listed| held_back(state, listed))
        .chain([Resource::the_limits()])
        .chain(
            expanded_approval_entries(&config.runtime.tools.permissions, &tools)
                .into_iter()
                .map(|entry| {
                    Resource::here(ResourceItem::Tool {
                        name: entry.tool_name().to_owned(),
                    })
                }),
        )
        .collect()
}

/// What an entry of the list holds back, as a run's account names it.
fn held_back(state: &AppState, listed: &WaitsForYes) -> Vec<Resource> {
    match listed {
        WaitsForYes::PrivatePlaces => private_places(state),
        WaitsForYes::Resource(resource) => listed_as_held(resource),
    }
}

/// The places kept apart from whatever folder they are in.
fn private_places(state: &AppState) -> Vec<Resource> {
    // Without a home the operator's stores cannot be placed; the data
    // root still can.
    PolicyRoots::from_environment(&state.config_root)
        .map(|roots| masked_paths(&roots))
        .unwrap_or_else(|_| vec![sandbox_path(&state.config_root)])
        .iter()
        .filter_map(|path| path_text(path))
        .map(|path| Resource::folder(path, LocationAccess::Write))
        .collect()
}

/// `named` with a folder of this machine by the absolute path it leads to.
/// `~/` is the person's own folder.
pub(crate) fn placed(named: &Resource) -> Resource {
    match &named.item {
        ResourceItem::Folder { path, access } if named.machine.is_none() => {
            let path = match (path.strip_prefix("~/"), std::env::var_os("HOME")) {
                (Some(rest), Some(home)) => PathBuf::from(home).join(rest),
                _ => PathBuf::from(path),
            };
            path_text(&sandbox_path(&path))
                .map_or_else(|| named.clone(), |path| Resource::folder(path, *access))
        }
        ResourceItem::LocalService { path } if named.machine.is_none() => {
            listed_service(path).map_or_else(|| named.clone(), Resource::here)
        }
        _ => named.clone(),
    }
}

/// What a listed name holds back, as a run's account names it.
fn listed_as_held(listed: &Resource) -> Vec<Resource> {
    let mut held = vec![placed(listed)];
    if listed.item == ResourceItem::Administrator {
        held.extend(
            ROOT_SERVICES
                .iter()
                .filter_map(|path| path_text(&sandbox_path(Path::new(path))))
                .map(|path| Resource {
                    machine: listed.machine.clone(),
                    item: ResourceItem::LocalService { path },
                }),
        );
    }
    held
}

/// What an answer to a question decides.
pub(crate) fn answered(answer: &Result<AnswerScope, QuestionError>) -> Decision {
    match answer {
        Ok(scope) => Decision::Allowed(*scope),
        Err(QuestionError::Rejected) => Decision::Refused(Some(RefusedBecause::Declined)),
        Err(QuestionError::Expired | QuestionError::Gone) => {
            Decision::Refused(Some(RefusedBecause::Unanswered))
        }
        Err(QuestionError::Waiting) => Decision::Refused(Some(RefusedBecause::Waiting)),
        Err(QuestionError::Unavailable | QuestionError::UnsupportedSubject) => {
            Decision::Refused(Some(RefusedBecause::NobodyToAsk))
        }
    }
}

/// The services that run what they are sent as root, so that reaching one is
/// having administrator rights.
const ROOT_SERVICES: &[&str] = &[
    "/run/docker.sock",
    "/run/podman/podman.sock",
    "/run/containerd/containerd.sock",
    "/run/crio/crio.sock",
];

/// The person's home folder as the machine has it.
pub(crate) fn home_folder() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|home| sandbox_path(Path::new(&home)))
}

pub(super) fn tool_named(name: &str) -> Resource {
    Resource::here(ResourceItem::Tool { name: name.into() })
}

/// Whether a run may write to `path`, by `access`, its account.
fn writable(access: &RunAccess, path: &Path) -> bool {
    open_for(access, path, LocationAccess::Write)
}

/// Whether a run was given `path` to read, or may read whatever it names.
pub(crate) fn readable(access: &RunAccess, path: &Path) -> bool {
    open_for(access, path, LocationAccess::Read)
}

fn open_for(access: &RunAccess, path: &Path, level: LocationAccess) -> bool {
    path_text(&sandbox_path(path))
        .is_some_and(|path| access.standing(&Resource::folder(path, level)) == Standing::Has)
}

/// The local service a configuration lists as `listed`: a path, or one under
/// the home folder.
pub(super) fn listed_service(listed: &str) -> Option<ResourceItem> {
    let path = match listed.strip_prefix("~/") {
        Some(below) => home_folder()?.join(below),
        None => listed.into(),
    };
    path_text(&sandbox_path(&path)).map(|path| ResourceItem::LocalService { path })
}

fn folder_of(resource: Resource) -> Option<(PathBuf, LocationAccess)> {
    match resource.item {
        ResourceItem::Folder { path, access } => Some((path.into(), access)),
        _ => None,
    }
}

fn path_text(path: &Path) -> Option<String> {
    path.to_str().map(str::to_owned)
}

fn lacked(
    resource: &Resource,
    standing: Standing,
    because: Option<RefusedBecause>,
) -> LackedResource {
    LackedResource {
        name: resource.to_string(),
        standing,
        because,
    }
}

/// The refusal of what `lacks` names, with what is open to the run instead:
/// what it has of the kinds it lacked.
fn refusal(tool: &dyn Tool, lacks: Vec<LackedResource>, access: &RunAccess) -> ResourceRefusal {
    let kinds: Vec<_> = lacks
        .iter()
        .filter_map(|lacked| lacked.name.parse::<Resource>().ok())
        .map(|lacked| std::mem::discriminant(&lacked.item))
        .collect();
    let folder = std::mem::discriminant(&ResourceItem::Folder {
        path: String::new(),
        access: LocationAccess::Write,
    });
    // A command stopped at nothing it names was stopped writing.
    let folders = if kinds.is_empty() || kinds.contains(&folder) {
        access.open_folders(LocationAccess::Write)
    } else {
        Vec::new()
    };
    let others = access.held.iter().chain(&access.own).filter(|held| {
        let kind = std::mem::discriminant(&held.item);
        kind != folder && kinds.contains(&kind) && access.standing(held) == Standing::Has
    });
    let mut open: Vec<String> = Vec::new();
    for name in folders.iter().chain(others).map(Resource::to_string) {
        if !open.contains(&name) {
            open.push(name);
        }
    }
    ResourceRefusal {
        lacks,
        open,
        name_in: names_needs(tool).then(|| NEEDS.to_owned()),
    }
}

/// Where a folder comes among what a call needs: before those inside it,
/// which it covers.
fn folders_first(resource: &Resource) -> usize {
    match &resource.item {
        ResourceItem::Folder { path, .. } => Path::new(path).components().count(),
        _ => 0,
    }
}

/// Whether `ctx` belongs to a reply control (plugin button) rather than a turn.
fn is_reply_action(ctx: &dyn ToolContext) -> bool {
    ctx.as_any()
        .downcast_ref::<crate::tool_executor::GatewayToolContext>()
        .is_some_and(|host| {
            matches!(
                host.invocation(),
                Some(crate::tool_executor::ToolInvocation::ReplyAction(_))
            )
        })
}

/// What a yes to a call lets the agent do besides, and for how long.
fn words_of_opening(resource: &Resource, access: &RunAccess, reply_action: bool) -> String {
    let lasts = match &resource.item {
        ResourceItem::Login { .. } | ResourceItem::Unconfined => "for this command",
        ResourceItem::Tool { .. } if access.lists(resource) => "for this call only",
        _ if reply_action => "for this action",
        _ => "until it has finished this turn",
    };
    let act = crate::question::wording::resource_words(resource);
    format!("{act} {lasts}")
}

/// What the person reads with the question.
fn prompt(
    resource: &Resource,
    state: &crate::state::AppState,
    access: &RunAccess,
    reply_action: bool,
) -> String {
    let duration = if reply_action {
        "for this action"
    } else {
        "until it finishes this turn"
    };
    match &resource.item {
        ResourceItem::Tool { name } if access.lists(resource) => format!(
            "Allow access to “{name}”?\n\nAllowing this once lets the agent make this one call only."
        ),
        ResourceItem::Tool { name } => format!(
            "Allow access to “{name}”?\n\nAllowing this once lets the agent use “{name}” {duration}."
        ),
        ResourceItem::Folder { path, access } => {
            let question =
                crate::tool::workspace::location_question_in(state, Path::new(path), *access);
            let scope = if reply_action {
                "for this action"
            } else {
                "for one turn. If the agent has stopped waiting, that’s the turn your answer starts"
            };
            format!(
                "{question}\n\nAllow once opens this location {scope}. The agent can use it even if this command never runs."
            )
        }
        ResourceItem::Login { name, .. } => format!(
            "Approval required to use the login “{name}”.\n\nAllow once gives this login to this command only."
        ),
        ResourceItem::Site { .. } | ResourceItem::LocalService { .. } if reply_action => {
            format!("Approval required to use {resource}\n\nAllow once opens this for this action.")
        }
        _ => format!("Approval required to use {resource}"),
    }
}

/// What a program said when the system kept it from writing.
struct Complaint {
    /// The absolute paths it names.
    paths: Vec<PathBuf>,
    /// Whether it says the file system is read-only, which a program has no
    /// other ordinary reason to say in a sandbox.
    of_a_read_only_mount: bool,
}

impl Complaint {
    /// The most complaints read out of one output.
    const LINES: usize = 20;

    fn in_output(output: &str) -> Option<Self> {
        let mut complaint = Self {
            paths: Vec::new(),
            of_a_read_only_mount: false,
        };
        let mut found = false;
        let complaints = output.lines().filter_map(|line| {
            let lower = line.to_lowercase();
            let read_only = lower.contains("read-only file system");
            (read_only || lower.contains("permission denied")).then_some((line, read_only))
        });
        for (line, read_only) in complaints.take(Self::LINES) {
            found = true;
            complaint.of_a_read_only_mount |= read_only;
            complaint.paths.extend(absolute_path_in(line));
        }
        found.then_some(complaint)
    }

    /// Whether it can be put down to Swage though it names no folder: only
    /// where it names no path at all and its words can mean nothing else here.
    fn is_of_the_sandbox_alone(&self) -> bool {
        self.paths.is_empty() && self.of_a_read_only_mount
    }

    /// The folder each path is in, where it is one this machine would let
    /// the person write to: what they could not write themselves, Swage did
    /// not withhold.
    fn folders(&self) -> impl Iterator<Item = String> + '_ {
        self.paths.iter().filter_map(|path| {
            let folder = path.ancestors().find(|folder| folder.is_dir())?;
            let folder = folder.canonicalize().ok()?;
            may_write_here(&folder)
                .then(|| path_text(&folder))
                .flatten()
        })
    }
}

/// The absolute path a program's complaint names, quoted or not:
/// `touch: cannot touch '/srv/a b': Read-only file system`,
/// `sh: 1: cannot create /srv/a: Read-only file system`.
fn absolute_path_in(line: &str) -> Option<PathBuf> {
    let quotes = ['\'', '"', '`', '‘', '’', '“', '”'];
    let unquoted = || {
        line.split(": ")
            .filter_map(|part| part.find(" /").map(|at| &part[at + 1..]).or(Some(part)))
    };
    line.split(quotes)
        .skip(1)
        .step_by(2)
        .chain(unquoted())
        .map(str::trim)
        .find(|part| part.starts_with('/'))
        .map(PathBuf::from)
}

/// Whether the machine itself lets this process write in `folder`.
pub(crate) fn may_write_here(folder: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::CString::new(folder.as_os_str().as_bytes()).is_ok_and(|path| {
        // Safety: `path` is a valid C string for the length of the call.
        unsafe { libc::access(path.as_ptr(), libc::W_OK) == 0 }
    })
}

pub(crate) mod program;
#[cfg(test)]
mod tests;
