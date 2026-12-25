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
//! 3. `PolicySource::reach` derives the turn's policy from
//!    [`TurnAccess::folders`], which now has it, so the same call's command
//!    can write there, and so can a file tool called after it.
//!
//! Another kind of thing gets an arm in [`TurnAccess::settle`], and whatever
//! opens it reads `now()` as the sandbox policy does.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde_json::Value;
use swage_core::ToolError;
use swage_protocol::client::permission::PermissionPreset;
use swage_protocol::client::question::{AnswerScope, LocationAccess, QuestionSubject};
use swage_protocol::client::resource::{
    LackedResource, RefusedBecause, Resource, ResourceItem, ResourceRefusal, Standing,
};
use swage_tool::context::ToolContext;
use swage_tool::question::{QuestionError, ToolQuestion};
use swage_tool::run_access::{NEEDS, REFUSED, RunAccess, names_needs};
use swage_tool::tool::Tool;

use super::dispatcher::{
    PolicyRoots, apply_worker_placement_permission, grant_remembered_locations, masked_paths,
    sandbox_path,
};
use super::{
    AgentConfig, AppState, HandedOn, Limits, ToolRootSource, TrustedWorkspacePath,
    TrustedWorkspacePolicy, Uuid, expand_require_approval_entries,
    load_workspace_attachment_access, recorded_placement,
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
    /// The limits the turn's work came with, where another run handed it on.
    pub(super) handed_on: Option<HandedOn>,
    /// What the turn took or was allowed since it began.
    pub(super) taken: Mutex<Vec<Resource>>,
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

/// What was decided about something a call named, as the record says it.
enum Decision {
    /// Had by naming it, with nobody asked.
    Taken,
    /// The person said yes, for as long as the scope says.
    Allowed(AnswerScope),
    Refused(Option<RefusedBecause>),
}

impl TurnAccess {
    /// What the turn may use as the record stands now.
    pub(crate) async fn now(&self) -> RunAccess {
        let (policy, answers) = self.given().await;
        self.account(&policy, &answers)
    }

    /// The limits to keep with work the turn hands on now.
    pub(crate) async fn hand_on(&self) -> Limits {
        let mut account = self.now().await;
        if self.skips_questions() {
            // Whatever waits for a yes here is had by naming it.
            account.asks.clear();
            if account.preset == PermissionPreset::Workspace {
                account.preset = PermissionPreset::TakesWhatItNeeds;
            }
        }
        Limits::of(account.hand_on())
    }

    /// The account to hold a call's own writes to, for a turn whose work came
    /// with limits. The folders the turn's conversation gave it are among
    /// the places a file tool works in, whatever the limits.
    pub(crate) async fn held(&self) -> Option<RunAccess> {
        match self.handed_on {
            Some(_) => Some(self.now().await),
            None => None,
        }
    }

    /// The limits the turn's work came with, where another run handed it on.
    pub(crate) fn handed_on(&self) -> Option<&HandedOn> {
        self.handed_on.as_ref()
    }

    /// Of the places a call may work in, those opened since the turn began:
    /// a yes the person gave the call itself is among them.
    pub(crate) fn opened_since<'a>(&self, places: &'a [PathBuf]) -> &'a [PathBuf] {
        places
            .strip_prefix(self.agent_config.allowed_paths.as_slice())
            .unwrap_or_default()
    }

    /// The folders open to the turn as the record stands now, for the
    /// sandbox policy: those it was given, those it took, those the run that
    /// handed on its work had, and none past the limits it was handed.
    pub(super) async fn folders(&self) -> TrustedWorkspacePolicy {
        let (mut policy, answers) = self.given().await;
        let access = self.account(&policy, &answers);
        // What the turn was given and may not write, it may still read, as
        // it may read whatever is not private.
        for workspace in policy
            .active_workspace
            .iter_mut()
            .chain(&mut policy.attachments)
        {
            workspace.can_write &= writable(&access, &workspace.path);
        }
        for (path, granted) in &mut policy.remembered_locations {
            if !writable(&access, path) {
                *granted = LocationAccess::Read;
            }
        }
        policy.remembered_locations.extend(self.taken_folders());
        policy
            .remembered_locations
            .extend(self.folders_handed_on(&access));
        policy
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

    /// Settle the places a call may work in, which are open for writing.
    /// Those from the one at `known` on were attached to the conversation
    /// since the turn began, and stay where the limits the turn was handed
    /// leave them open. What the turn took or was allowed joins them, and
    /// what the run that handed on its work had.
    pub(crate) async fn settle_places(&self, places: &mut Vec<PathBuf>, known: usize) {
        let mut further = self.taken_folders();
        if let Some(held) = self.held().await {
            let mut at = 0..;
            places.retain(|path| at.next() < Some(known) || writable(&held, path));
            further.extend(self.folders_handed_on(&held));
        }
        places.extend(
            further
                .into_iter()
                .filter(|(_, access)| *access == LocationAccess::Write)
                .map(|(path, _)| path),
        );
    }

    /// The folders the turn took or was allowed since it began.
    fn taken_folders(&self) -> Vec<(PathBuf, LocationAccess)> {
        self.taken().iter().cloned().filter_map(folder_of).collect()
    }

    /// Whether what waits for a yes is had without one, as the person set the
    /// gateway or the agent to run.
    fn skips_questions(&self) -> bool {
        super::session_policy(&self.config, &self.state.config).skip_questions
    }

    /// Have each of `needs` before `call` runs, or refuse the call with none
    /// of it run. Nothing is taken for a call that names something it cannot
    /// have.
    pub(crate) async fn obtain(
        &self,
        needs: &[Resource],
        call: NamingCall<'_>,
    ) -> Result<(), ToolError> {
        if needs.is_empty() {
            return Ok(());
        }
        let access = self.now().await;
        let mut lacks = Vec::new();
        let mut wanted = Vec::new();
        for named in needs {
            let (resource, because) = match self.settle(named, call) {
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
            return Err(refused(call, lacks, &access));
        }
        for (resource, standing) in wanted {
            let decision = match standing {
                Standing::MustAsk => self.ask(&resource, call).await,
                _ => Decision::Taken,
            };
            // Constitutive (record_durability.rs): what the turn could use is
            // part of what it did, so nothing is had that is not recorded.
            self.record(&resource, standing, &decision, call).await?;
            if let Decision::Refused(because) = decision {
                let lacks = vec![lacked(&resource, standing, because)];
                return Err(refused(call, lacks, &access));
            }
            // Two calls made at once may each have named it.
            let mut taken = self.taken();
            if !taken.contains(&resource) {
                taken.push(resource);
            }
            drop(taken);
            self.state.sandbox_grants.changed();
        }
        Ok(())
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
    fn settle(&self, named: &Resource, call: NamingCall<'_>) -> Result<Resource, RefusedBecause> {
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
            ResourceItem::Tool { .. }
            | ResourceItem::Login { .. }
            | ResourceItem::Setting { .. }
            | ResourceItem::Site { .. }
            | ResourceItem::LocalService { .. }
            | ResourceItem::Administrator
            | ResourceItem::Unconfined => Err(RefusedBecause::NotOffered),
        }
    }

    /// Put the question whether the turn may have `resource`. The call waits
    /// for the answer; a turn nobody attends has nobody to ask.
    async fn ask(&self, resource: &Resource, call: NamingCall<'_>) -> Decision {
        if super::session_policy(&self.config, &self.state.config).skip_questions {
            return Decision::Taken;
        }
        let Some(questions) = call.ctx.questions() else {
            return Decision::Refused(Some(RefusedBecause::NobodyToAsk));
        };
        let subject = QuestionSubject::for_resource(resource);
        let answer = questions
            .ask(ToolQuestion {
                prompt: prompt(&subject, call.ctx),
                subject,
                tool_name: call.tool.name().to_owned(),
                arguments: call.arguments.clone(),
                context: None,
                timeout_secs: None,
                timeout_policy: None,
            })
            .await;
        match answer {
            Ok(scope) => Decision::Allowed(scope),
            Err(QuestionError::Rejected) => Decision::Refused(Some(RefusedBecause::Declined)),
            Err(QuestionError::Expired) => Decision::Refused(Some(RefusedBecause::Unanswered)),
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
        let (decided, scope, because) = match decision {
            Decision::Taken => ("taken", None, None),
            Decision::Allowed(scope) => ("allowed", Some(scope), None),
            Decision::Refused(because) => ("refused", None, *because),
        };
        // A delegated turn's tools are made before its session is, so the
        // call says whose it is.
        let session_id = call.ctx.session_id().parse::<Uuid>().ok();
        let (entity_kind, entity_id) = match call.ctx.turn_id() {
            Some(turn_id) => ("turn", turn_id.to_string()),
            None => ("session", call.ctx.session_id().to_owned()),
        };
        self.state
            .storage
            .create_audit_event(swage_storage::NewAuditEvent {
                id: format!("resource-decided-{}", Uuid::new_v4()),
                session_id,
                entity_kind: entity_kind.into(),
                entity_id,
                event_kind: "resource_decided".into(),
                summary: format!("{resource} {decided} for {}", call.tool.name()),
                metadata: serde_json::json!({
                    "resource": resource.to_string(),
                    "standing": standing,
                    "decision": decided,
                    "scope": scope,
                    "because": because,
                    "preset": self.config.permission_preset,
                    "limits_handed_on": self.handed_on.is_some(),
                    "tool": call.tool.name(),
                    "call_id": call.ctx.call_id(),
                }),
            })
            .await
            .map_err(|error| {
                ToolError::ExecutionFailed {
                    name: call.tool.name().to_owned(),
                    message: format!(
                        "what was decided about {resource} could not be recorded, so nothing ran: {error}"
                    ),
                }
                .before_execution()
            })?;
        Ok(())
    }

    fn taken(&self) -> std::sync::MutexGuard<'_, Vec<Resource>> {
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
            let place = crate::tool::workspace::led_elsewhere_under(
                &self.state.config_root,
                &grant.path,
            );
            if let Some(place) = &place {
                tracing::warn!(path = %grant.path.display(), place = %place.display(), "the turn's folder now leads somewhere else; it is left out of the sandbox");
            }
            place.is_some()
        });
        let answers =
            crate::question::SessionAnswers::load(&self.state, self.session_id, self.topic_id)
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
        // A worktree made for the worker is its own too.
        let worktree = policy.active_workspace.as_ref().filter(|workspace| {
            recorded_placement(self.session_metadata.as_ref())
                .ok()
                .flatten()
                .is_some_and(|placement| {
                    workspace.can_write && !placement.path.starts_with(&placement.authority_path)
                })
        });
        let own_directory = (self.agent_config.working_directory_source
            == Some(ToolRootSource::ManagedScratch))
        .then_some(&self.agent_config.working_directory);
        let own = own_directory
            .into_iter()
            .chain(&self.agent_config.tool_output_directory)
            .chain(worktree.map(|workspace| &workspace.path))
            .filter_map(|path| folder(path, LocationAccess::Write))
            .chain(self.taken().iter().cloned())
            .collect();
        let deny = &self.config.runtime.tools.permissions.deny;
        let install_deny = &self.state.active_config().runtime.tools.permissions.deny;
        RunAccess {
            preset: self
                .handed_on
                .as_ref()
                .map_or(self.config.permission_preset, |handed_on| {
                    handed_on.own_preset
                }),
            refused: deny
                .iter()
                .chain(install_deny)
                .map(|name| tool(name))
                .collect(),
            asks: self.waits_for_a_yes(),
            workspaces,
            held,
            own,
            handed_on: self
                .handed_on
                .as_ref()
                .map(|handed_on| Box::new(handed_on.access.clone())),
        }
    }

    /// What waits for the person's yes: what does by default, and the tools
    /// they asked to be asked about.
    fn waits_for_a_yes(&self) -> Vec<Resource> {
        // Without a home the operator's stores cannot be placed; the data
        // root still can.
        let private = PolicyRoots::from_environment(&self.state.config_root)
            .map(|roots| masked_paths(&roots))
            .unwrap_or_else(|_| vec![sandbox_path(&self.state.config_root)]);
        let tools = self.state.tool_names();
        [ResourceItem::Administrator, ResourceItem::Unconfined]
            .into_iter()
            .map(Resource::here)
            .chain(
                private
                    .iter()
                    .filter_map(|path| path_text(path))
                    .map(|path| Resource::folder(path, LocationAccess::Write)),
            )
            .chain(
                expand_require_approval_entries(&self.config, |name| tools.contains(name))
                    .into_iter()
                    .map(|entry| {
                        Resource::here(ResourceItem::Tool {
                            name: entry.tool_name,
                        })
                    }),
            )
            .collect()
    }
}

/// Whether a run may write to `path`, by `access`, its account.
fn writable(access: &RunAccess, path: &Path) -> bool {
    path_text(&sandbox_path(path)).is_some_and(|path| {
        access.standing(&Resource::folder(path, LocationAccess::Write)) == Standing::Has
    })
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

fn refused(call: NamingCall<'_>, lacks: Vec<LackedResource>, access: &RunAccess) -> ToolError {
    ToolError::ResourceRefused {
        name: call.tool.name().to_owned(),
        refusal: Box::new(refusal(call.tool, lacks, access)),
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
