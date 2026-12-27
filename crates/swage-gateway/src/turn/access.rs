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
//! Another kind of thing gets an arm in [`TurnAccess::settle`], and whatever
//! opens it reads `now()` as the sandbox policy does. A login is such a kind:
//! `logins` holds what a program of the turn is answered when it asks for one.

mod logins;

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde_json::Value;
use swage_core::ToolError;
use swage_protocol::client::question::{
    AnswerScope, LocationAccess, QuestionPlace, QuestionSubject,
};
use swage_protocol::client::resource::{
    LackedResource, RefusedBecause, Resource, ResourceItem, ResourceRefusal, Standing, WaitsForYes,
};
use swage_tool::context::ToolContext;
use swage_tool::question::{QuestionError, ToolQuestion};
use swage_tool::run_access::{NEEDS, REFUSED, RunAccess, names_needs};
use swage_tool::tool::Tool;

use logins::{LoginsOfOneCall, StoredLogins, TurnLogins};

use super::dispatcher::{
    PolicyRoots, apply_worker_placement_permission, grant_remembered_locations, masked_paths,
    sandbox_path,
};
use super::{
    AgentConfig, AppState, ToolRootSource, TrustedWorkspacePath, TrustedWorkspacePolicy, Uuid,
    expanded_approval_entries, load_workspace_attachment_access,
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
    /// Whose answers the work has where its session does not say: a
    /// helper's, which has none yet, and a schedule's script's.
    pub(super) place: Option<QuestionPlace>,
    /// What the run that handed this turn its work could use, as it was kept
    /// with the work (`RunAccess::hand_on`).
    pub(super) handed_on: Option<RunAccess>,
    /// What the turn took or was allowed since it began.
    pub(super) taken: Mutex<Vec<Taken>>,
    /// How the turn's programs fetch logins.
    pub(super) logins: TurnLogins,
}

/// Something a turn took or was allowed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Taken {
    resource: Resource,
    /// For a login, how often it had been marked to wait for a yes by then. A
    /// mark made since ends the turn's hold on it.
    times_marked: Option<u32>,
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

/// Whose naming of something a decision answers, for its record.
struct NamedBy<'a> {
    session_id: Option<Uuid>,
    turn_id: Option<Uuid>,
    /// The tool, or the command a program of the turn asked with.
    asker: &'a str,
    call_id: Option<&'a str>,
}

/// What was decided about something a call named, as the record says it.
enum Decision {
    /// Had by naming it, with nobody asked.
    Taken,
    /// The person said yes, for as long as the scope says.
    Allowed(AnswerScope, Option<u32>),
    Refused(Option<RefusedBecause>),
}

impl TurnAccess {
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
        self.add_logins(&mut access, &logins);
        (access, logins)
    }

    /// The folders open to the turn as the record stands now, for the
    /// sandbox policy: those it was given, those it took, and none past the
    /// limits it was handed.
    pub(crate) async fn folders(&self) -> TrustedWorkspacePolicy {
        let (mut policy, answers) = self.given().await;
        let access = self.account(&policy, &answers);
        // What the turn was given and may not write, it may still read, as
        // it may read whatever is not private.
        let writable = |path: &Path| {
            path_text(&sandbox_path(path)).is_some_and(|path| {
                access.standing(&Resource::folder(path, LocationAccess::Write)) == Standing::Has
            })
        };
        for workspace in policy
            .active_workspace
            .iter_mut()
            .chain(&mut policy.attachments)
        {
            workspace.can_write &= writable(&workspace.path);
        }
        for (path, granted) in &mut policy.remembered_locations {
            if !writable(path) {
                *granted = LocationAccess::Read;
            }
        }
        policy.remembered_locations.extend(self.taken_folders());
        policy
    }

    /// The folders the turn took or was allowed since it began.
    fn taken_folders(&self) -> Vec<(PathBuf, LocationAccess)> {
        self.taken()
            .iter()
            .filter_map(|taken| match &taken.resource.item {
                ResourceItem::Folder { path, access } => {
                    let path = PathBuf::from(path);
                    (path.canonicalize().ok().as_ref() == Some(&path)).then_some((path, *access))
                }
                _ => None,
            })
            .collect()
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
        let mut of_this_call = LoginsOfOneCall::none(self);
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
                Standing::Has => {}
                Standing::CanTake | Standing::MustAsk => wanted.push((resource, standing)),
                Standing::CannotHave => {
                    self.record(&resource, standing, &Decision::Refused(because), call)
                        .await?;
                    lacks.push(lacked(&resource, standing, because));
                }
            }
        }
        if !lacks.is_empty() {
            return Err(self.refused(call, lacks, &access).await);
        }
        // A folder comes before those inside it, which it then covers.
        wanted.sort_by_key(|(resource, _)| match &resource.item {
            ResourceItem::Folder { path, .. } => Path::new(path).components().count(),
            _ => 0,
        });
        for (resource, standing) in wanted {
            if self.now().await.standing(&resource) == Standing::Has {
                continue;
            }
            let decision = match standing {
                Standing::MustAsk => {
                    let subject = QuestionSubject::for_resource(&resource);
                    let prompt = prompt(&subject, call.ctx);
                    self.ask(subject, prompt, call).await
                }
                _ => Decision::Taken,
            };
            // Constitutive (record_durability.rs): what the turn could use is
            // part of what it did, so nothing is had that is not recorded.
            self.record(&resource, standing, &decision, call).await?;
            if let Decision::Refused(because) = decision {
                let lacks = vec![lacked(&resource, standing, because)];
                return Err(self.refused(call, lacks, &access).await);
            }
            let times_marked = match decision {
                Decision::Allowed(_, Some(marks)) => Some(marks),
                _ => logins.times_marked(&resource),
            };
            if matches!(resource.item, ResourceItem::Login { .. })
                && times_marked != self.marked_now(&resource).await
            {
                let lacks = vec![lacked(&resource, Standing::MustAsk, None)];
                return Err(self.refused(call, lacks, &access).await);
            }
            let once = matches!(decision, Decision::Allowed(scope, _) if scope.is_once());
            // An answer kept for longer is had by the answer, so that
            // forgetting it takes the thing away from this turn too.
            let kept = matches!(decision, Decision::Allowed(..))
                && !once
                && self.now().await.standing(&resource) == Standing::Has;
            let had = Taken {
                resource,
                times_marked,
            };
            // A one-off login answer belongs to this command. A one-off
            // folder answer lasts for the turn.
            if once && matches!(had.resource.item, ResourceItem::Login { .. }) {
                of_this_call.add(had);
                continue;
            }
            if !kept {
                self.take(had);
            }
            self.state.sandbox_grants.changed();
        }
        Ok(of_this_call)
    }

    /// Say in `result` what limit of Swage's stopped the command that
    /// produced it, where its own output complains of one.
    pub(crate) async fn explain(&self, tool: &dyn Tool, result: &mut Value) {
        let Some(complaint) = result["output"].as_str().and_then(Complaint::in_output) else {
            return;
        };
        let access = self.now().await;
        let mut lacks: Vec<LackedResource> = Vec::new();
        for folder in complaint.folders() {
            let resource = Resource::folder(folder, LocationAccess::Write);
            let standing = access.standing(&resource);
            let lacked = lacked(&resource, standing, None);
            if standing != Standing::Has && !lacks.contains(&lacked) {
                lacks.push(lacked);
            }
        }
        // A complaint that names no path is put down to Swage only where
        // the words can mean nothing else here.
        if lacks.is_empty() && !(complaint.paths.is_empty() && complaint.of_a_read_only_mount) {
            return;
        }
        let refusal = refusal(tool, lacks, &access);
        if let (Some(result), Ok(refusal)) = (result.as_object_mut(), serde_json::to_value(refusal))
        {
            result.insert(REFUSED.into(), refusal);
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
        match &named.item {
            ResourceItem::Folder { path, access } => {
                let path = match (path.strip_prefix("~/"), std::env::var_os("HOME")) {
                    (Some(rest), Some(home)) => PathBuf::from(home).join(rest),
                    _ => self.agent_config.working_directory.join(path),
                };
                let path = path.canonicalize().map_err(|_| RefusedBecause::NotFound)?;
                // The whole machine is no one thing.
                if path.parent().is_none() {
                    return Err(RefusedBecause::NotOffered);
                }
                let path = path_text(&path).ok_or(RefusedBecause::NotOffered)?;
                Ok(Resource::folder(path, *access))
            }
            ResourceItem::Login { name, .. } => logins.settle(name),
            ResourceItem::Tool { .. }
            | ResourceItem::Setting { .. }
            | ResourceItem::Site { .. }
            | ResourceItem::LocalService { .. }
            | ResourceItem::Administrator
            | ResourceItem::Unconfined => Err(RefusedBecause::NotOffered),
        }
    }

    /// Ask about the use the person would be allowing.
    async fn ask(
        &self,
        subject: QuestionSubject,
        prompt: String,
        call: NamingCall<'_>,
    ) -> Decision {
        if super::session_policy(&self.config).skip_questions {
            return Decision::Taken;
        }
        let Some(questions) = call.ctx.questions() else {
            return Decision::Refused(Some(RefusedBecause::NobodyToAsk));
        };
        let answer = questions
            .ask_with_marks(ToolQuestion {
                prompt,
                subject,
                tool_name: call.tool.name().to_owned(),
                arguments: call.arguments.clone(),
                context: None,
                timeout_secs: None,
                timeout_policy: None,
                hook_name: None,
                under_way: None,
            })
            .await;
        match answer {
            Ok((scope, marks)) => Decision::Allowed(scope, marks),
            Err(QuestionError::Rejected) => Decision::Refused(Some(RefusedBecause::Declined)),
            Err(QuestionError::Expired) => Decision::Refused(Some(RefusedBecause::Unanswered)),
            Err(QuestionError::Waiting) => Decision::Refused(Some(RefusedBecause::Waiting)),
            Err(QuestionError::Unavailable | QuestionError::UnsupportedSubject) => {
                Decision::Refused(Some(RefusedBecause::NobodyToAsk))
            }
        }
    }

    /// Record what was decided about `resource`: one `resource_decided`
    /// event on the turn for everything a turn names and did not have.
    async fn record(
        &self,
        resource: &Resource,
        standing: Standing,
        decision: &Decision,
        call: NamingCall<'_>,
    ) -> Result<(), ToolError> {
        // A delegated turn's tools are made before its session is, so the
        // call says whose it is.
        let by = NamedBy {
            session_id: call.ctx.session_id().parse().ok(),
            turn_id: call.ctx.turn_id(),
            asker: call.tool.name(),
            call_id: call.ctx.call_id(),
        };
        self.record_named(resource, standing, decision, by)
            .await
            .map_err(|message| {
                ToolError::ExecutionFailed {
                    name: call.tool.name().to_owned(),
                    message,
                }
                .before_execution()
            })
    }

    async fn record_named(
        &self,
        resource: &Resource,
        standing: Standing,
        decision: &Decision,
        by: NamedBy<'_>,
    ) -> Result<(), String> {
        let (decided, scope, because) = match decision {
            Decision::Taken => ("taken", None, None),
            Decision::Allowed(scope, _) => ("allowed", Some(scope), None),
            Decision::Refused(because) => ("refused", None, *because),
        };
        let (entity_kind, entity_id) = match (by.turn_id, by.session_id) {
            (Some(turn_id), _) => ("turn", turn_id.to_string()),
            (None, Some(session_id)) => ("session", session_id.to_string()),
            (None, None) => ("agent", self.agent_config.agent_id.clone()),
        };
        self.state
            .storage
            .create_audit_event(swage_storage::NewAuditEvent {
                id: format!("resource-decided-{}", Uuid::new_v4()),
                session_id: by.session_id,
                entity_kind: entity_kind.into(),
                entity_id,
                event_kind: "resource_decided".into(),
                summary: format!("{resource} {decided} for {}", by.asker),
                metadata: serde_json::json!({
                    "resource": resource.to_string(),
                    "standing": standing,
                    "decision": decided,
                    "scope": scope,
                    "because": because,
                    "preset": self.config.permission_preset,
                    "limits_handed_on": self.handed_on.is_some(),
                    "tool": by.asker,
                    "call_id": by.call_id,
                }),
            })
            .await
            .map(|_| ())
            .map_err(|error| {
                format!(
                    "what was decided about {resource} could not be recorded, so nothing ran: {error}"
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

    /// Keep `had` with the turn. Two calls made at once may each have named
    /// it.
    fn take(&self, had: Taken) {
        let mut taken = self.taken();
        if !taken.contains(&had) {
            taken.push(had);
        }
    }

    fn taken(&self) -> std::sync::MutexGuard<'_, Vec<Taken>> {
        self.taken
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
        apply_worker_placement_permission(
            &mut policy,
            &self.agent_config,
            self.session_metadata.as_ref(),
        );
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

    fn account(
        &self,
        policy: &TrustedWorkspacePolicy,
        answers: &crate::question::SessionAnswers,
    ) -> RunAccess {
        let folder = |path: &Path, access| {
            path_text(&sandbox_path(path)).map(|path| Resource::folder(path, access))
        };
        let tool = |name: &str| Resource::here(ResourceItem::Tool { name: name.into() });
        let workspaces = policy
            .active_workspace
            .iter()
            .chain(&policy.attachments)
            .map(|workspace| TrustedWorkspacePath {
                path: sandbox_path(&workspace.path),
                ..workspace.clone()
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
        // A folder's answer stands as the policy takes it, not as given.
        let held = policy
            .remembered_locations
            .iter()
            .filter_map(|(path, access)| folder(path, *access))
            .chain(
                answers
                    .subjects()
                    .iter()
                    .filter(|subject| !matches!(subject, QuestionSubject::Location { .. }))
                    .filter_map(QuestionSubject::resource),
            )
            .collect();
        let own_directory = (self.agent_config.working_directory_source
            == Some(ToolRootSource::ManagedScratch))
        .then_some(&self.agent_config.working_directory);
        let own = own_directory
            .into_iter()
            .chain(&self.agent_config.tool_output_directory)
            .filter_map(|path| folder(path, LocationAccess::Write))
            .chain(
                self.taken_folders()
                    .into_iter()
                    .filter_map(|(path, access)| {
                        path_text(&path).map(|path| Resource::folder(path, access))
                    }),
            )
            .chain(self.allowed_since(policy, answers))
            .collect();
        // A denied bundle refuses each tool in it.
        let refused_by = |rules: &swage_config::ToolPermissionConfig| {
            rules
                .deny
                .iter()
                .chain(
                    rules
                        .deny
                        .iter()
                        .filter_map(|entry| rules.bundles.get(entry))
                        .flatten(),
                )
                .map(|name| tool(name))
                .collect::<Vec<_>>()
        };
        let mut refused = refused_by(&self.config.runtime.tools.permissions);
        refused.extend(refused_by(
            &self.state.active_config().runtime.tools.permissions,
        ));
        RunAccess {
            preset: self.config.permission_preset,
            refused,
            asks: waits_for_a_yes(&self.state, &self.config),
            apart: private_places(&self.state),
            workspaces,
            held,
            own,
            handed_on_at: None,
            logins_unread: false,
            handed_on: self.handed_on.clone().map(Box::new),
        }
    }

    /// What the person allowed after the work was handed to this turn. It is
    /// newer than the limits the work came with, so they do not reach it.
    fn allowed_since(
        &self,
        policy: &TrustedWorkspacePolicy,
        answers: &crate::question::SessionAnswers,
    ) -> Vec<Resource> {
        let Some(handed_on_at) = self
            .handed_on
            .as_ref()
            .and_then(|limits| limits.handed_on_at)
        else {
            return Vec::new();
        };
        answers
            .given_after(handed_on_at)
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
        .flat_map(|listed| match listed {
            WaitsForYes::PrivatePlaces => private_places(state),
            WaitsForYes::Resource(resource) => listed_as_held(resource),
        })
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
        _ => named.clone(),
    }
}

/// The sockets through which a container engine that runs as administrator
/// takes orders: whoever can write to one can do anything on the machine.
const ADMINISTRATORS_SOCKETS: [&str; 3] = [
    "/run/docker.sock",
    "/var/run/docker.sock",
    "/run/podman/podman.sock",
];

/// What a listed name holds back, as a run's account names it.
fn listed_as_held(listed: &Resource) -> Vec<Resource> {
    let mut held = vec![placed(listed)];
    if listed.item == ResourceItem::Administrator {
        held.extend(ADMINISTRATORS_SOCKETS.map(|path| Resource {
            machine: listed.machine.clone(),
            item: ResourceItem::LocalService { path: path.into() },
        }));
    }
    held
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

/// The refusal of what `lacks` names, with what is open to the run instead.
fn refusal(tool: &dyn Tool, lacks: Vec<LackedResource>, access: &RunAccess) -> ResourceRefusal {
    ResourceRefusal {
        lacks,
        open: access
            .open_folders(LocationAccess::Write)
            .iter()
            .map(Resource::to_string)
            .collect(),
        name_in: names_needs(tool).then(|| NEEDS.to_owned()),
    }
}

/// What the person reads with the question.
fn prompt(subject: &QuestionSubject, ctx: &dyn ToolContext) -> String {
    match subject {
        QuestionSubject::Location { path, access } => {
            crate::tool::workspace::location_question(ctx, Path::new(path), *access)
        }
        _ => format!(
            "Approval required to use {}",
            subject.resource().map_or_else(
                || subject.kind().to_string(),
                |resource| resource.to_string()
            )
        ),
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

    /// The folder each path is in, where it is one this machine would let
    /// the person write to: what they could not write themselves, Swage did
    /// not withhold.
    fn folders(&self) -> impl Iterator<Item = String> + '_ {
        self.paths.iter().filter_map(|path| {
            let folder = path.ancestors().find(|folder| folder.is_dir())?;
            let folder = folder.canonicalize().ok()?;
            may_write(&folder).then(|| path_text(&folder)).flatten()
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

fn may_write(folder: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::CString::new(folder.as_os_str().as_bytes()).is_ok_and(|path| {
        // Safety: `path` is a valid C string for the length of the call.
        unsafe { libc::access(path.as_ptr(), libc::W_OK) == 0 }
    })
}

#[cfg(test)]
mod tests;
