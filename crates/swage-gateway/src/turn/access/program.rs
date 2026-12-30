//! What a program that runs the turn's model, such as Codex, may use for the
//! commands and changes it carries out itself.
//!
//! Such a program names what it lacks in its own protocol and not in a
//! tool's `needs`. Its adapter reads that into [`Resource`]s and asks here,
//! so the rule, the question and the record are those of a call of the
//! session's own tools. A folder is had through [`TurnAccess::obtain`], as
//! for any call, and is the run's from then on.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::Value;
use swage_agent::context::AgentToolContext;
use swage_agent::{AgentError, HostedTurn, NO_LONGER_WANTED};
use swage_core::ToolError;
use swage_protocol::client::question::LocationAccess;
use swage_protocol::client::resource::{
    LackedResource, RefusedBecause, Resource, ResourceItem, ResourceRefusal, Standing,
};
use swage_sandbox::SandboxConfig;
use swage_tool::admission::Admission;
use swage_tool::run_access::RunAccess;
use swage_tool::tool::Tool;
use tokio_util::sync::CancellationToken;

use super::super::GrantedReach;
use swage_storage::Decision;

use super::{Complaint, NamingCall, TurnAccess, lacked, path_text, refusal};

/// Something the program would carry out itself, or has, as a call of the
/// session's tool that does the same.
pub(crate) struct ProgramAction<'a> {
    turn: &'a HostedTurn,
    reach: &'a dyn GrantedReach,
    tool: Arc<dyn Tool>,
    /// The program's name for it.
    id: String,
    arguments: Value,
    /// Cancelled once the program waits for no answer about it.
    gone: CancellationToken,
    /// What the person was told of it as they were asked, and allowed.
    admission: Admission,
    /// Whether it was given the tool. One yes to a tool the person asked to
    /// be asked about is this action's alone, and the run's account does not
    /// show it.
    has_the_tool: AtomicBool,
}

/// Whether an action goes on to a review as a call of the session's tool.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reviewed {
    /// It does. In a session that asks before changes its review puts the
    /// whole action to the person, so a place in the session's own folders is
    /// not asked about by itself as well.
    Next,
    No,
}

impl<'a> ProgramAction<'a> {
    /// None where the session has no such tool. The parts of one action share
    /// its `admission`.
    pub(crate) fn new(
        turn: &'a HostedTurn,
        reach: &'a dyn GrantedReach,
        tool: &str,
        id: &str,
        arguments: Value,
        gone: &CancellationToken,
        admission: &Admission,
    ) -> Option<Self> {
        Some(Self {
            turn,
            reach,
            tool: turn.dispatcher()?.registry().get(tool)?,
            id: id.to_owned(),
            arguments,
            gone: gone.clone(),
            admission: admission.clone(),
            has_the_tool: AtomicBool::new(false),
        })
    }

    /// Decide something of the action by `settle` ([`HostedTurn::settling`]).
    /// The program is refused what it stopped waiting for. The outer error
    /// ends the turn.
    async fn settling<T, F>(
        &self,
        settle: impl FnOnce(AgentToolContext) -> F,
    ) -> Result<Result<T, ToolError>, AgentError>
    where
        F: Future<Output = Result<T, ToolError>>,
    {
        let settled = self
            .turn
            .settling(&self.id, self.gone.cancelled(), |mut ctx| {
                ctx.admission = self.admission.clone();
                settle(ctx)
            })
            .await?;
        Ok(settled.unwrap_or_else(|| {
            Err(ToolError::ExecutionFailed {
                name: self.tool.name().to_owned(),
                message: NO_LONGER_WANTED.to_owned(),
            }
            .before_execution())
        }))
    }

    fn call<'c>(&'c self, ctx: &'c AgentToolContext) -> NamingCall<'c> {
        NamingCall {
            tool: self.tool.as_ref(),
            arguments: &self.arguments,
            ctx,
            here: true,
        }
    }

    /// Have the session's tool that does the same, which can wait for a yes
    /// though the session was given it ([`TurnAccess::granted_tool_waits`]).
    /// The outer error ends the turn.
    pub(crate) async fn have_the_tool(&self) -> Result<Result<(), ToolError>, AgentError> {
        let access = self.reach.access();
        let key = match swage_tool::operation::permission_name(self.tool.name(), &self.arguments) {
            Ok(key) => key,
            Err(error) => return Ok(Err(error)),
        };
        if self.has_the_tool.load(Ordering::SeqCst) || !access.granted_tool_waits(key).await {
            return Ok(Ok(()));
        }
        // A review that puts the action to the person anyway stands for this
        // question too, as it does for a call.
        let reviewed = self.turn.dispatcher().is_some_and(|dispatcher| {
            matches!(
                dispatcher.standing_of_action(self.tool.name(), &self.arguments, true),
                Err(ToolError::RequiresApproval { .. })
            )
        });
        let had = self
            .settling(
                |ctx| async move { access.have_granted_tool(reviewed, self.call(&ctx)).await },
            )
            .await?;
        self.has_the_tool.store(had.is_ok(), Ordering::SeqCst);
        Ok(had)
    }

    /// Have the next question about the action say which of `needs` it would
    /// otherwise ask for by itself. Something it cannot have is refused here,
    /// before the person is asked anything. The outer error ends the turn.
    pub(crate) async fn tell(
        &self,
        needs: &[Resource],
    ) -> Result<Result<(), ToolError>, AgentError> {
        let access = self.reach.access();
        let ctx = self.turn.action_context(&self.id);
        if let Some(waiting) = access.waiting_among(needs, self.call(&ctx)).await {
            self.admission.tell(waiting);
            return Ok(Ok(()));
        }
        let refused = self
            .settling(|ctx| async move { access.obtain(needs, self.call(&ctx)).await })
            .await?;
        Ok(refused.map(drop))
    }

    /// What names each of `wanted`, a path the action touches and its name,
    /// that the action does not have. `open` says whether the turn's policy
    /// opens a path to the action. A place the policy holds read-only of its
    /// own accord stays so whatever is had around it, so nobody is asked for
    /// one.
    pub(crate) async fn lacks(
        &self,
        wanted: &[(PathBuf, Resource)],
        reviewed: Reviewed,
        open: impl Fn(&SandboxConfig, &Path) -> bool,
    ) -> Result<Vec<Resource>, ToolError> {
        let now = self.reach_now().await?;
        let access = self.reach.access();
        let account = access.now().await;
        let mut needs = Vec::new();
        for (path, resource) in wanted {
            let opened_by_the_review =
                reviewed == Reviewed::Next && self.opens_on_a_yes(&account, path, resource);
            if (self.is_given(&now, &account, path, resource) && open(&now, path))
                || opened_by_the_review
            {
                continue;
            }
            if kept_read_only(&now, &account, path) {
                return Err(self.not_offered(resource).await);
            }
            if !needs.contains(resource) {
                needs.push(resource.clone());
            }
        }
        Ok(needs)
    }

    /// Have the tool, and each of `wanted` that the action lacks
    /// ([`Self::lacks`]), for the run. The outer error ends the turn.
    pub(crate) async fn have(
        &self,
        wanted: &[(PathBuf, Resource)],
        reviewed: Reviewed,
        open: impl Fn(&SandboxConfig, &Path) -> bool,
    ) -> Result<Result<(), ToolError>, AgentError> {
        if let Err(error) = self.have_the_tool().await? {
            return Ok(Err(error));
        }
        let needs = match self.lacks(wanted, reviewed, &open).await {
            Ok(needs) if needs.is_empty() => return Ok(Ok(())),
            Ok(needs) => needs,
            Err(error) => return Ok(Err(error)),
        };
        let access = self.reach.access();
        let account = access.now().await;
        let needs = &needs;
        let obtained = self
            .settling(|ctx| async move { access.obtain(needs, self.call(&ctx)).await })
            .await?;
        if let Err(refused) = obtained {
            return Ok(Err(refused));
        }
        let now = match self.reach_now().await {
            Ok(now) => now,
            Err(error) => return Ok(Err(error)),
        };
        for (path, resource) in wanted {
            let opened_by_the_review =
                reviewed == Reviewed::Next && self.opens_on_a_yes(&account, path, resource);
            if !open(&now, path) && !opened_by_the_review {
                return Ok(Err(self.not_offered(resource).await));
            }
        }
        Ok(Ok(()))
    }

    /// Whether the run was given `path` to read, as the record stands now. The
    /// policy shows whatever no place hides, which a command needs. Reading a
    /// file by itself is the run's where it was given the file.
    fn is_given(
        &self,
        now: &SandboxConfig,
        account: &RunAccess,
        path: &Path,
        resource: &Resource,
    ) -> bool {
        let ResourceItem::Folder {
            access: LocationAccess::Read,
            ..
        } = resource.item
        else {
            return true;
        };
        // The conversation's own folders were not all given to the run that
        // handed on the work, and the person can have taken one away since the
        // turn began.
        let own = self.reach.access().handed_on().is_none()
            && (self.turn.config().allowed_paths.iter()).any(|root| path.starts_with(root))
            && (now.write_paths.iter().chain(&now.read_only_paths))
                .any(|granted| path.starts_with(granted));
        own || account.standing(resource) == Standing::Has
    }

    /// Whether `path` is in one of the session's own folders and shut only
    /// because the session asks before changes, so that the person's yes to
    /// the action is what opens it. A folder they took away since the turn
    /// began is shut because they did.
    fn opens_on_a_yes(&self, account: &RunAccess, path: &Path, resource: &Resource) -> bool {
        let writes = matches!(
            resource.item,
            ResourceItem::Folder {
                access: LocationAccess::Write,
                ..
            }
        );
        writes
            && account.waits_only_as_a_change(resource)
            && (self.turn.config().allowed_paths.iter()).any(|root| path.starts_with(root))
    }

    /// Whether every one of `paths` is open to the action once its review has
    /// allowed it, as the record stands now.
    pub(crate) async fn still_open(
        &self,
        paths: &[PathBuf],
        access: LocationAccess,
        open: impl Fn(&SandboxConfig, &Path) -> bool,
    ) -> bool {
        let Ok(now) = self.reach_now().await else {
            return false;
        };
        let account = self.reach.access().now().await;
        paths.iter().all(|path| {
            path_text(path).is_some_and(|text| {
                let resource = Resource::folder(text, access);
                self.is_given(&now, &account, path, &resource) && open(&now, path)
                    || self.opens_on_a_yes(&account, path, &resource)
            })
        })
    }

    /// Whether the run has `resource` with nothing more said.
    pub(crate) async fn has(&self, resource: &Resource) -> bool {
        self.reach.access().now().await.standing(resource) == Standing::Has
    }

    /// The files at `paths`, whose links are resolved, with what names each
    /// for [`Self::have`].
    pub(crate) async fn named(
        &self,
        paths: &[PathBuf],
        access: LocationAccess,
    ) -> Result<Vec<(PathBuf, Resource)>, ToolError> {
        let now = self.reach_now().await?;
        let named: Option<Vec<_>> = paths
            .iter()
            .map(|path| Some((path.clone(), place_to_name(path, access, &now)?)))
            .collect();
        match named {
            Some(named) => Ok(named),
            None => Err(self.not_offered(&unconfined()).await),
        }
    }

    /// Have leave to run this one action where Swage's limits do not hold it.
    /// The outer error ends the turn.
    pub(crate) async fn run_unconfined(&self) -> Result<Result<(), ToolError>, AgentError> {
        let access = self.reach.access();
        let had = self
            .settling(|ctx| async move { access.obtain(&[unconfined()], self.call(&ctx)).await })
            .await?;
        Ok(had.map(drop))
    }

    /// Refuse and record `resource`, which the program could not be given by
    /// asking for it so, whatever the person would say.
    pub(crate) async fn not_offered(&self, resource: &Resource) -> ToolError {
        let ctx = self.turn.action_context(&self.id);
        self.reach
            .access()
            .refuse_one(
                resource,
                Standing::CannotHave,
                Some(RefusedBecause::NotOffered),
                self.call(&ctx),
            )
            .await
    }

    /// Refuse and record `resource` as something the action does not have.
    pub(crate) async fn not_had(&self, resource: &Resource) -> ToolError {
        let ctx = self.turn.action_context(&self.id);
        let access = self.reach.access();
        let standing = access.now().await.standing(resource);
        access
            .refuse_one(resource, standing, None, self.call(&ctx))
            .await
    }

    /// Whether being given `folder` to write in would open only part of it.
    pub(crate) async fn opens_only_part_of(&self, folder: &Path) -> bool {
        self.reach.access().now().await.opens_only_part_of(folder)
    }

    /// [`TurnAccess::stopped`] for this command, which said `output`.
    pub(crate) async fn stopped(
        &self,
        output: &str,
        open: impl Fn(&Path) -> bool,
    ) -> Option<ResourceRefusal> {
        let ctx = self.turn.action_context(&self.id);
        self.reach
            .access()
            .stopped(output, self.call(&ctx), open)
            .await
    }

    /// What the turn's policy opens as the record stands now.
    pub(crate) async fn reach_now(&self) -> Result<SandboxConfig, ToolError> {
        self.reach.reach().await.map_err(|error| {
            ToolError::ExecutionFailed {
                name: self.tool.name().to_owned(),
                message: format!("what the session may reach could not be settled: {error}"),
            }
            .before_execution()
        })
    }
}

/// Running something where Swage's limits do not hold it.
pub(crate) fn unconfined() -> Resource {
    Resource::here(ResourceItem::Unconfined)
}

/// `path` with its links resolved, whether or not anything is there yet.
pub(crate) fn resolved(path: &Path, working_directory: &Path) -> Option<PathBuf> {
    crate::tool::workspace::validate_path(Path::new("/"), working_directory.join(path)).ok()
}

/// What to name to have `path`, whose links are resolved, where only a file
/// was given: the folder it is in, or the nearest that exists. A private file
/// is named itself, since having the folder around it does not open it.
pub(crate) fn place_to_name(
    path: &Path,
    access: LocationAccess,
    reach: &SandboxConfig,
) -> Option<Resource> {
    let place = path
        .ancestors()
        .find(|place| place.is_dir() || reach.masked_paths.iter().any(|masked| masked == place))?;
    Some(Resource::folder(place.to_str()?, access))
}

/// Whether the policy `reach` holds `path` read-only though the run was not
/// given it to read: a place of Swage's own, such as the files of a skill.
fn kept_read_only(reach: &SandboxConfig, account: &RunAccess, path: &Path) -> bool {
    path.ancestors()
        .find(|place| reach.read_only_paths.iter().any(|kept| kept == place))
        .and_then(path_text)
        .is_some_and(|place| {
            account.standing(&Resource::folder(place, LocationAccess::Read)) != Standing::Has
        })
}

impl TurnAccess {
    /// Refuse `resource`, towards which the run stands as `standing` says, to
    /// `call`, and record it. Nobody is asked.
    async fn refuse_one(
        &self,
        resource: &Resource,
        standing: Standing,
        because: Option<RefusedBecause>,
        call: NamingCall<'_>,
    ) -> ToolError {
        if let Err(unrecorded) = self
            .record(
                resource,
                standing,
                &Decision::Refused(because),
                &call.recorded(),
            )
            .await
        {
            return unrecorded;
        }
        let lacks = vec![lacked(resource, standing, because)];
        self.refused(call, lacks, &self.now().await).await
    }

    /// What of the run's limits stopped the command `call` that a program ran
    /// itself, where its `output` complains of one. `open` says which folders
    /// the program's own sandbox lets it write in, which can be fewer than
    /// the run has. Each folder the run lacks is recorded as refused.
    async fn stopped(
        &self,
        output: &str,
        call: NamingCall<'_>,
        open: impl Fn(&Path) -> bool,
    ) -> Option<ResourceRefusal> {
        let complaint = Complaint::in_output(output)?;
        let access = self.now().await;
        let mut lacks: Vec<LackedResource> = Vec::new();
        for folder in complaint.folders() {
            let resource = Resource::folder(folder.as_str(), LocationAccess::Write);
            let standing = access.standing(&resource);
            let lacked = lacked(&resource, standing, None);
            if (standing == Standing::Has && open(Path::new(&folder))) || lacks.contains(&lacked) {
                continue;
            }
            if standing != Standing::Has
                && let Err(error) = self
                    .record(
                        &resource,
                        standing,
                        &Decision::Refused(None),
                        &call.recorded(),
                    )
                    .await
            {
                tracing::warn!(%error, %resource, "a refusal is missing from the turn's record");
            }
            lacks.push(lacked);
        }
        if lacks.is_empty() && !complaint.is_of_the_sandbox_alone() {
            return None;
        }
        Some(refusal(call.tool, lacks, &access))
    }
}

/// `reach`, the policy of the turn's own sandbox, as a program that confines
/// itself is to be held to it. A run that has the whole machine, or runs
/// where Swage's limits do not hold it, needs no sandbox of its own to be
/// opened, so the policy does not say so; the program has to be told.
pub(in crate::turn) fn program_reach(
    mut reach: SandboxConfig,
    access: &RunAccess,
) -> SandboxConfig {
    let has = |path: &Path| {
        path_text(path).is_some_and(|path| {
            access.standing(&Resource::folder(path, LocationAccess::Write)) == Standing::Has
        })
    };
    let machine = PathBuf::from("/");
    if has(&machine) {
        reach.masked_paths.retain(|path| !access.has_all_at(path));
        reach.substituted_files.retain(|file| !has(&file.path));
        if !reach.write_paths.contains(&machine) {
            reach.write_paths.push(machine);
        }
    }
    if access.standing(&unconfined()) == Standing::Has {
        reach.read_only_paths.retain(|path| !has(path));
        reach.host_network = true;
        reach.refused_ports.clear();
    }
    reach
}
