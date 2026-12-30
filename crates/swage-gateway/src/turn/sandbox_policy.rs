//! A turn's sandbox policy, kept current with the record between tool calls.
//!
//! What a turn's commands may reach is derived in one place,
//! [`PolicySource::derive`], from what the record holds when it is called. A
//! turn derives it when its dispatcher is built and again at the first tool
//! call after [`SandboxGrants::changed`] — never during a call — so at every
//! call the turn's sandbox is the one a turn starting at that moment would be
//! given. It derives again as well where a path the policy opens has come to
//! lead somewhere else, or a missing folder or service has appeared, which
//! no change to the record tells of. Where the
//! derivation comes out different, [`TurnSandbox`] starts a sandbox under the
//! new policy, records the change as a `sandbox_policy_changed` audit event
//! on the turn, puts the new sandbox in the old one's place and shuts the old
//! one down; a Python worker, started per call, takes the policy as it stands
//! at its call.
//!
//! Two rules make a change reach the turns that are running:
//!
//! - **Whatever a policy depends on is read inside [`PolicySource::derive`]**,
//!   from the record or from what the turn itself has taken
//!   ([`TurnAccess`]), never handed to a running sandbox by the code that
//!   changed it. A grant a later derivation would not find is not a grant.
//! - **The code that changes the record says so**: it writes the change,
//!   then calls `state.sandbox_grants.changed()`, before it lets the turn go
//!   on. It names no turn and no path; every running turn derives again and
//!   only one whose policy came out different starts a new sandbox. The
//!   workspace attachment service is the worked example
//!   (`WorkspaceAttachmentService::change_workspace`).
//!
//! A turn keeps the isolation it started at. A derivation that would move it
//! to another — a sandbox that can no longer start where degraded execution
//! is permitted — fails the call instead, and so does a derivation that
//! fails: the call is refused, never run under a policy the record no longer
//! gives.

use crate::tool::workspace::led_elsewhere;
use swage_protocol::client::question::LocationAccess;
use swage_protocol::client::resource::{Resource, ResourceItem, Standing};
use tokio::sync::{RwLock, RwLockReadGuard, watch};
use tokio_util::sync::{CancellationToken, DropGuard};

use super::access::program::program_reach;
use super::dispatcher::{
    PolicyRoots, SandboxBackend, build_sandbox_config_with_placement, build_turn_sandbox,
};
use super::{Arc, ExecutionIsolation, Sandbox, TurnAccess, Uuid};

/// Counts the changes made to what sandbox policies are derived from. One
/// count serves the whole gateway: a change names no session, and a turn it
/// does not touch derives the policy it already has.
#[derive(Debug, Clone, Default)]
pub(crate) struct SandboxGrants(Arc<watch::Sender<u64>>);

impl SandboxGrants {
    /// Say that the record now holds something a sandbox policy is derived
    /// from that it did not hold before, or no longer holds something it
    /// did. Call it after the change is written and before the turn that
    /// waits on it goes on: that turn's next tool call then runs under the
    /// policy the record gives.
    pub(crate) fn changed(&self) {
        self.0.send_modify(|revision| *revision += 1);
    }

    /// Hears of every change from now on, for a turn whose model runs in a
    /// program that acts between tool calls.
    pub(crate) fn changes(&self) -> watch::Receiver<u64> {
        self.0.subscribe()
    }

    fn revision(&self) -> u64 {
        *self.0.borrow()
    }
}

/// What a turn's sandbox policy is derived from, owned so that the turn can
/// derive it again while it runs.
pub(super) struct PolicySource {
    pub(super) skill_files: crate::skill::TurnSkillFiles,
    /// What the turn may use. The policy asks it for the folders to open.
    pub(super) access: Arc<TurnAccess>,
    pub(super) turn_id: Option<Uuid>,
    /// The turn's git credential bridge, which every policy derived for the
    /// turn points git at.
    pub(super) credentials: Arc<crate::git_credential::CredentialServer>,
}

impl PolicySource {
    /// What the turn's commands may reach as the record stands: the one
    /// derivation, made when the turn's dispatcher is built and again after
    /// every change.
    async fn derive(&self) -> Result<Derived, swage_core::SandboxError> {
        let TurnAccess {
            state,
            config,
            agent_config,
            ..
        } = &*self.access;
        let roots = PolicyRoots::from_environment(&state.config_root)?;
        let placement = state.provider_call_placement_file.as_deref();
        let (folders, access) = self.access.folders().await;
        // Before the policy looks, so that one made meanwhile is derived for
        // again.
        let mut absent = absent_from(&folders);
        let mut policy = build_sandbox_config_with_placement(
            agent_config,
            Some(&folders),
            &roots,
            config,
            placement,
        )?;
        for path in self.skill_files.read_roots(&state.config_root) {
            if !policy.read_only_paths.contains(&path) {
                policy.read_only_paths.push(path);
            }
        }
        for service in access.open_services() {
            if !policy.reachable_sockets.contains(&service) {
                policy.reachable_sockets.push(service);
            }
        }
        let Shut {
            waiting_services,
            not_there,
            for_good,
        } = shut_what_waits(&mut policy, &access);
        // One that cannot be masked yet must bring the next call back here
        // once it exists, though the person has changed nothing meanwhile.
        absent.extend(not_there);
        // The gateway takes a request from its own machine as the person's.
        policy.refused_ports.extend(state.gateway_port);
        Ok(Derived {
            places: places_told_by(&policy, &folders.read_only_limits),
            absent,
            shut_for_good: for_good,
            waiting_sockets: sockets_among(&policy, &waiting_services),
            waiting_services,
            reach: policy,
        })
    }

    /// `reach` as a command is started under it: with the host's git
    /// services attached. The signer is started for this reach, because
    /// what it refuses to run depends on what the sandbox may write.
    async fn policy(
        &self,
        reach: swage_sandbox::SandboxConfig,
    ) -> Result<TurnPolicy, swage_core::SandboxError> {
        // The operator's commit signing, forwarded to the host: present when
        // the operator signs, as the workspace's git configuration says; a
        // configuration that signs nothing leaves sandboxed git signing
        // nothing.
        let signer = match crate::git_signer::SigningConfig::from_host_git(
            &self.access.agent_config.working_directory,
        )
        .await
        {
            // What the sandbox may write, so that the host never runs a
            // signing program the sandbox could have replaced.
            Some(signing) => Some(crate::git_signer::SignerServer::start(
                self.access.state.storage.clone(),
                self.access.session_id,
                self.turn_id,
                signing.refusing_programs_under(&reach.write_paths),
            )?),
            None => None,
        };
        let mut sandbox = reach.clone();
        self.credentials.configure(&mut sandbox)?;
        self.access.open_logins_to(&mut sandbox)?;
        if let Some(signer) = &signer {
            signer.configure(&mut sandbox)?;
        }
        Ok(TurnPolicy {
            reach,
            sandbox,
            _signer: signer,
        })
    }
}

/// Shut in `policy` what it opens only because it is inside something the
/// run was given, and waits for a yes of its own: the folders the person
/// keeps their own things in, where the run was given what programs keep in
/// the home folder, a folder they have wait for their yes by name, and a
/// service that acts as root. A folder hidden from
/// commands stays hidden: shutting it for writing would show it for reading.
///
/// What the run that handed on the work would have had to ask for is shut as
/// the run's own list is.
fn shut_what_waits(
    policy: &mut swage_sandbox::SandboxConfig,
    access: &swage_tool::run_access::RunAccess,
) -> Shut {
    use std::os::unix::fs::FileTypeExt as _;

    let mut not_there = Vec::new();
    let mut present = |path: &std::path::Path| {
        let found = path.metadata().ok();
        if found.is_none() {
            not_there.push(path.to_path_buf());
        }
        found
    };
    let writes = |path: &std::path::Path| {
        path.to_str().is_none_or(|path| {
            access.standing(&Resource::folder(path, LocationAccess::Write)) == Standing::Has
        })
    };
    if let Some(home) = access
        .home
        .as_ref()
        .filter(|home| policy.write_paths.contains(home))
        && let Ok(entries) = std::fs::read_dir(home)
    {
        policy.read_only_paths.extend(
            entries
                .flatten()
                .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
                .map(|entry| entry.path())
                .filter(|path| !writes(path) && !policy.masked_paths.contains(path)),
        );
    }
    // What the person has wait for their yes is out of sight until they give
    // it, whatever folder it is in; a folder in it that they allowed is seen.
    for folder in access.listed_folders() {
        let named = |level| Resource::folder(folder.to_string_lossy(), level);
        if access.standing(&named(LocationAccess::Write)) == Standing::Has
            || present(folder).is_none()
        {
            continue;
        }
        if access.standing(&named(LocationAccess::Read)) == Standing::Has {
            policy.read_only_paths.push(folder.to_path_buf());
        } else {
            // Kept for reading as well, it would be shown again.
            policy.read_only_paths.retain(|shown| shown != folder);
            if !policy.masked_paths.iter().any(|masked| masked == folder) {
                policy.masked_paths.push(folder.to_path_buf());
            }
        }
    }
    let had = |path: &std::path::Path| {
        path.to_str().is_some_and(|path| {
            let service = ResourceItem::LocalService { path: path.into() };
            access.standing(&Resource::here(service)) == Standing::Has
        })
    };
    let mut folders = Vec::new();
    let mut services = Vec::new();
    for listed in access.listed_services() {
        let ResourceItem::LocalService { path } = &listed.item else {
            continue;
        };
        if access.standing(&listed) == Standing::Has {
            continue;
        }
        let path = std::path::Path::new(path);
        services.push(path.to_path_buf());
        if let Some(found) = present(path) {
            let shut = if found.is_dir() {
                folders.push(path.to_path_buf());
                // A folder in it that the run may write in is open to a
                // program all the same, with the sockets there.
                services.extend(
                    (swage_sandbox::sockets_in(path).into_iter()).filter(|socket| !had(socket)),
                );
                sockets_among(policy, &[path.to_path_buf()])
                    .iter()
                    .map(|socket| socket.path().to_path_buf())
                    .filter(|socket| !had(socket))
                    .collect()
            } else if found.file_type().is_socket() {
                // Older kernels rely on the sockets covered at sandbox start.
                // Give a new socket its own mask even where it was never
                // granted.
                vec![path.to_path_buf()]
            } else {
                Vec::new()
            };
            for path in shut {
                if !policy.masked_paths.contains(&path) {
                    policy.masked_paths.push(path);
                }
            }
        }
    }
    // By where each would be: a program's sandbox takes no notice of a name
    // that leads through a link to a place that is not there yet.
    let for_good = (not_there.iter().chain(&services))
        .map(|path| led_elsewhere(path).unwrap_or_else(|| path.clone()))
        .collect();
    Shut {
        waiting_services: folders,
        not_there,
        for_good,
    }
}

/// What [`shut_what_waits`] leaves for later.
struct Shut {
    /// The folders of services that wait, whose sockets are each shut and
    /// whose other files stay in sight. A service can start in one later.
    waiting_services: Vec<std::path::PathBuf>,
    /// The listed folders and services that wait and are not there to mask.
    not_there: Vec<std::path::PathBuf>,
    /// What to hide from a program that is told only once: those, and every
    /// service that waits, a folder of them whole. One that starts in it
    /// later is then hidden too, and so is one in it that the run was given,
    /// since such a program can be shown nothing in a hidden folder but a
    /// folder to write in.
    for_good: Vec<std::path::PathBuf>,
}

/// The sockets in `folders` that commands under `policy` could connect to.
fn sockets_among(
    policy: &swage_sandbox::SandboxConfig,
    folders: &[std::path::PathBuf],
) -> Vec<swage_sandbox::ShownSocket> {
    (folders.iter())
        .flat_map(|folder| swage_sandbox::granted_sockets_in(policy, folder))
        .collect()
}

/// One derivation from the record.
struct Derived {
    reach: swage_sandbox::SandboxConfig,
    places: Vec<Place>,
    absent: Vec<std::path::PathBuf>,
    /// What waits for the person's yes, for a program ([`Shut::for_good`]).
    shut_for_good: Vec<std::path::PathBuf>,
    waiting_services: Vec<std::path::PathBuf>,
    waiting_sockets: Vec<swage_sandbox::ShownSocket>,
}

/// A path the record names, and where it led when the policy was derived.
struct Place {
    path: std::path::PathBuf,
    led_to: Option<std::path::PathBuf>,
}

/// The policy a turn's commands run under at one moment. Whoever starts a
/// command under it holds it until the command ends: the host signer it
/// points git at stops when the policy is dropped.
pub(crate) struct TurnPolicy {
    reach: swage_sandbox::SandboxConfig,
    sandbox: swage_sandbox::SandboxConfig,
    _signer: Option<Arc<crate::git_signer::SignerServer>>,
}

impl TurnPolicy {
    /// What the grants allow, before any host service is attached. Two
    /// derivations with the same reach are the same boundary.
    pub(crate) fn reach(&self) -> &swage_sandbox::SandboxConfig {
        &self.reach
    }

    /// The policy a command is started under.
    pub(crate) fn sandbox(&self) -> &swage_sandbox::SandboxConfig {
        &self.sandbox
    }
}

/// What a turn's commands may reach as the record stands when it is asked,
/// for a program that carries out actions of its own in the turn: what
/// confines it is a projection of this one derivation, never a second
/// account of the session's grants.
#[async_trait::async_trait]
pub(crate) trait GrantedReach: Send + Sync {
    async fn reach(&self) -> Result<swage_sandbox::SandboxConfig, swage_core::SandboxError>;

    /// What `reach` is derived from, for the program to be given more by.
    fn access(&self) -> &TurnAccess;
}

#[async_trait::async_trait]
impl GrantedReach for TurnSandbox {
    /// Derived afresh, not read from the turn's own sandbox: a program that
    /// confines itself is told where that sandbox is switched off too, and
    /// without waiting for a call that is running in it.
    ///
    /// The turn's own sandbox is made again when a listed place that was not
    /// there appears, or a service starts in a listed folder. A program is
    /// told once, as its turn starts, so it is told of all that waits.
    async fn reach(&self) -> Result<swage_sandbox::SandboxConfig, swage_core::SandboxError> {
        let Derived {
            reach,
            shut_for_good,
            ..
        } = self.source.derive().await?;
        let mut reach = program_reach(reach, &self.source.access.now().await);
        for path in shut_for_good {
            if !reach.masked_paths.contains(&path) {
                reach.masked_paths.push(path);
            }
        }
        Ok(reach)
    }

    fn access(&self) -> &TurnAccess {
        &self.source.access
    }
}

/// Whether two derivations allow the same things. The policy is a wire type
/// that carries no equality of its own; its serialised form is what a child
/// is given, so equal forms are the same boundary.
fn same_reach(left: &swage_sandbox::SandboxConfig, right: &swage_sandbox::SandboxConfig) -> bool {
    match (serde_json::to_value(left), serde_json::to_value(right)) {
        (Ok(left), Ok(right)) => left == right,
        // A policy that cannot be compared is treated as changed: the turn
        // starts a sandbox under the new one.
        _ => false,
    }
}

/// The paths whose leading somewhere else makes the policy another one: those
/// `reach` opens, and those of the folders kept read-only wherever they lead.
/// A folder kept read-only outside all the turn may write is in no mount of
/// `reach`, and a link can bring it into one.
fn places_told_by(
    reach: &swage_sandbox::SandboxConfig,
    read_only_limits: &[std::path::PathBuf],
) -> Vec<Place> {
    reach
        .write_paths
        .iter()
        .chain(&reach.read_only_paths)
        .chain(read_only_limits)
        .map(|path| Place {
            path: path.clone(),
            led_to: led_elsewhere(path),
        })
        .collect()
}

/// The folders the record names that are not there. No policy can open one, or
/// hold it read-only, until something makes it.
fn absent_from(folders: &super::TrustedWorkspacePolicy) -> Vec<std::path::PathBuf> {
    folders
        .active_workspace
        .iter()
        .chain(&folders.attachments)
        .map(|workspace| &workspace.path)
        .chain(folders.missing.iter().map(|missing| &missing.path))
        .chain(&folders.read_only_limits)
        .chain(folders.remembered_locations.iter().map(|(path, _)| path))
        .filter(|path| !path.exists())
        .cloned()
        .collect()
}

/// The policy and the sandbox a turn's calls run in, as last derived.
struct Live {
    /// The paths the policy rests on, as they led when it was derived
    /// ([`places_told_by`]).
    places: Vec<Place>,
    /// Missing folders and services the policy must reconsider once present.
    absent: Vec<std::path::PathBuf>,
    /// The folders of services that wait for the person's yes, and the
    /// sockets in them that were shut.
    waiting_services: Vec<std::path::PathBuf>,
    waiting_sockets: Vec<swage_sandbox::ShownSocket>,
    /// The sockets of hidden places the sandbox was started with
    /// ([`swage_sandbox::reopened_sockets`]).
    shown_sockets: Vec<swage_sandbox::ShownSocket>,
    /// The count of changes this was derived at.
    revision: u64,
    policy: Arc<TurnPolicy>,
    /// The running sandbox, or none where the build is the test harness's
    /// and tools run in the test process.
    sandbox: Option<Arc<dyn Sandbox>>,
}

impl Live {
    /// Whether every path the policy rests on still leads where it did, the
    /// paths it left out are still absent, and the listed folders hold
    /// the sockets they held. Nothing tells of a folder replaced by a link,
    /// and a process started under the policy would be given wherever the
    /// link leads; nor of a folder that is made, as a file tool makes the one
    /// it was given to write in; nor of a service that starts to listen, or
    /// starts again, in a folder a command sees nothing but the sockets of.
    fn is_where_it_was(&self) -> bool {
        self.places
            .iter()
            .all(|place| led_elsewhere(&place.path) == place.led_to)
            && !self.absent.iter().any(|path| path.exists())
            && self.shown_sockets == swage_sandbox::reopened_sockets(self.policy.sandbox())
            && self.waiting_sockets == sockets_among(self.policy.reach(), &self.waiting_services)
    }
}

/// The worker that takes over the provisioned sandbox once its turn exists.
pub(super) struct DelegatedTurn {
    pub(super) session_id: Uuid,
    pub(super) turn_id: Uuid,
    stop: CancellationToken,
    pub(super) judge: Option<Arc<super::access::JudgeSlot>>,
}

impl DelegatedTurn {
    pub(super) fn new(
        state: &crate::state::AppState,
        session: &swage_storage::Session,
        turn_id: Uuid,
        graph: &crate::turn_graph::ActiveGraph,
        stop: &crate::plugin::invocation::TurnStop,
    ) -> Self {
        Self {
            session_id: session.id,
            turn_id,
            stop: stop.execution.clone(),
            judge: super::access::JudgeSlot::selected(state, Some(session.topic_id), graph, stop),
        }
    }
}

impl TurnAccess {
    /// A sandbox can be provisioned for a helper before it has a turn.
    /// From binding onwards, its decisions and records all belong to it.
    pub(crate) fn command_owner(&self, turn_id: Option<Uuid>) -> (Option<Uuid>, Option<Uuid>) {
        self.delegated_session
            .get()
            .map_or((self.session_id, turn_id), |child| {
                (Some(child.session_id), Some(child.turn_id))
            })
    }
}

/// A turn's sandbox for the whole turn: each tool call runs in the sandbox
/// the record gives at that call. It is the [`Sandbox`] the turn's executor
/// and shutdown guard hold, whichever sandbox is running behind it.
pub(crate) struct TurnSandbox {
    source: PolicySource,
    egress: Option<swage_sandbox::EgressSetup>,
    grants: SandboxGrants,
    backend: SandboxBackend,
    isolation: ExecutionIsolation,
    runs_tools: bool,
    /// None where the sandbox is switched off: the turn has no policy.
    live: Option<RwLock<Live>>,
    /// Cancelled when the turn's sandbox shuts down, or is dropped where a
    /// turn ended without that: what outlives the turn hears of its end here.
    ended: CancellationToken,
    _ended_on_drop: DropGuard,
}

impl TurnSandbox {
    /// Start the turn's sandbox under the policy the record gives now, or
    /// none where the configuration switches the sandbox off.
    pub(super) async fn start(
        source: PolicySource,
        egress: Option<swage_sandbox::EgressSetup>,
    ) -> Result<Self, swage_core::SandboxError> {
        if let Some(directory) = &source.access.agent_config.tool_output_directory {
            tokio::fs::create_dir_all(directory)
                .await
                .map_err(|error| swage_core::SandboxError::SpawnFailed {
                    message: format!(
                        "failed to create tool output directory {}: {error}",
                        directory.display()
                    ),
                })?;
        }
        let grants = source.access.state.sandbox_grants.clone();
        let ended = CancellationToken::new();
        // The session's preset decides with the configuration, for every
        // build a delegated one included: unrestricted runs unsandboxed.
        let requested = super::workspace::session_policy(&source.access.config).requests_sandbox();
        if !requested {
            return Ok(Self {
                source,
                egress,
                grants,
                backend: SandboxBackend::None,
                isolation: ExecutionIsolation::SandboxDisabled,
                runs_tools: false,
                live: None,
                _ended_on_drop: ended.clone().drop_guard(),
                ended,
            });
        }
        // Read before the record is, so a change made while this derivation
        // reads leaves the turn behind the count and it derives again.
        let revision = grants.revision();
        let Derived {
            reach,
            places,
            absent,
            waiting_services,
            waiting_sockets,
            ..
        } = source.derive().await?;
        let policy = Arc::new(source.policy(reach).await?);
        let shown_sockets = swage_sandbox::reopened_sockets(policy.sandbox());
        let build = build_turn_sandbox(
            &source.access.state,
            &source.access.config,
            policy.sandbox(),
            egress.clone(),
        )
        .await?;
        Ok(Self {
            source,
            egress,
            grants,
            backend: build.backend,
            isolation: build.isolation,
            runs_tools: build.sandbox.is_some(),
            live: Some(RwLock::new(Live {
                places,
                absent,
                waiting_services,
                waiting_sockets,
                shown_sockets,
                revision,
                policy,
                sandbox: build.sandbox,
            })),
            _ended_on_drop: ended.clone().drop_guard(),
            ended,
        })
    }

    /// Use the same placement record as the child's file tools. Check it
    /// before the first call too, since the attachment may have changed
    /// between choosing a directory and starting this sandbox.
    pub(super) async fn bind_placement(
        &self,
        session_id: Uuid,
        turn: DelegatedTurn,
    ) -> Result<(), swage_core::SandboxError> {
        let access = &self.source.access;
        let turn_id = turn.turn_id;
        let child = access.delegated_session.get_or_init(|| turn);
        if child.session_id != session_id || child.turn_id != turn_id {
            return Err(swage_core::SandboxError::Unavailable {
                message: "the worker's sandbox belongs to another turn".into(),
            });
        }
        if !super::worker_placement_metadata_present(access.session_metadata.as_ref()) {
            return Ok(());
        }
        let Some(live) = &self.live else {
            return Ok(());
        };
        let mut current = live.write().await;
        self.derive_again(&mut current, self.grants.revision())
            .await
    }

    /// How the turn is isolated, settled when it started and the same for
    /// the whole turn.
    pub(super) fn isolation(&self) -> &ExecutionIsolation {
        &self.isolation
    }

    pub(super) fn backend(&self) -> SandboxBackend {
        self.backend
    }

    /// Whether a command is kept from the local sockets the policy does not
    /// name: by the kernel, or by the mounts of a sandbox that has them.
    pub(crate) fn refuses_sockets(&self) -> bool {
        let by_its_mounts = match self.backend {
            SandboxBackend::Bubblewrap => true,
            // A test's sandbox, where it has one, is bubblewrap's.
            SandboxBackend::TestHarness => self.runs_tools,
            SandboxBackend::None | SandboxBackend::Fallback => false,
        };
        self.live.is_some() && (by_its_mounts || swage_sandbox::KernelRefusals::here().socket_paths)
    }

    /// The hosts the recording proxy has turned the turn's commands away
    /// from since `since`, each with what it told the program. Where the
    /// record cannot be read there is nothing to tell.
    pub(crate) async fn hosts_refused_since(
        &self,
        since: chrono::DateTime<chrono::Utc>,
    ) -> Vec<(String, String)> {
        let (_, turn_id) = self.source.access.command_owner(self.source.turn_id);
        let (Some(_), Some(turn_id)) = (&self.egress, turn_id) else {
            return Vec::new();
        };
        let storage = &self.source.access.state.storage;
        crate::egress::hosts_refused_since(storage.as_ref(), turn_id, since).await
    }

    /// Whether the turn's tool calls run in a sandbox process, and so
    /// through this.
    pub(super) fn runs_tools(&self) -> bool {
        self.runs_tools
    }

    /// The policy the turn's commands run under now, or none where the
    /// sandbox is switched off. A command started outside the turn's own
    /// sandbox process — a Python worker — asks at each start and holds the
    /// answer until it ends.
    pub(crate) async fn policy(&self) -> Result<Option<Arc<TurnPolicy>>, swage_core::SandboxError> {
        Ok(self.current().await?.map(|live| Arc::clone(&live.policy)))
    }

    /// Where a process started on the turn's behalf runs now: under the
    /// policy a command would, or plainly where the turn has no boundary. A
    /// process already running under another is started again by its next
    /// call.
    pub(crate) async fn process_placement(
        &self,
    ) -> Result<crate::plugin::process::ProcessPlacement, swage_core::SandboxError> {
        use crate::plugin::process::ProcessPlacement;
        let policy = self.policy().await?;
        // The process outlives the turn, and its connections do not.
        let egress = self.egress.clone().map(|setup| swage_sandbox::TurnEgress {
            setup,
            ended: self.ended.clone(),
        });
        Ok(match (self.backend, policy) {
            (SandboxBackend::Bubblewrap, Some(policy)) => {
                ProcessPlacement::sandboxed(policy.reach().clone(), egress)
            }
            (SandboxBackend::Fallback, Some(policy)) => {
                ProcessPlacement::fallback(policy.reach().clone(), egress)
            }
            _ => ProcessPlacement::plain(),
        })
    }

    /// The turn's policy and sandbox as the record now gives them, held
    /// against replacement for as long as the caller keeps it. A change
    /// waits for the calls in flight and is in place before the next one.
    async fn current(&self) -> Result<Option<RwLockReadGuard<'_, Live>>, swage_core::SandboxError> {
        let Some(live) = &self.live else {
            return Ok(None);
        };
        {
            let current = live.read().await;
            if current.revision == self.grants.revision() && current.is_where_it_was() {
                return Ok(Some(current));
            }
        }
        let mut current = live.write().await;
        let revision = self.grants.revision();
        if current.revision != revision || !current.is_where_it_was() {
            self.derive_again(&mut current, revision).await?;
        }
        Ok(Some(current.downgrade()))
    }

    fn stopped(&self) -> bool {
        self.ended.is_cancelled()
            || self
                .source
                .access
                .delegated_session
                .get()
                .is_some_and(|child| child.stop.is_cancelled())
    }

    /// Bring `current` up to the record at `revision`. A failure leaves it
    /// behind the count, so every later call tries again and is refused
    /// until the derivation succeeds.
    async fn derive_again(
        &self,
        current: &mut Live,
        revision: u64,
    ) -> Result<(), swage_core::SandboxError> {
        if self.stopped() {
            return Err(swage_core::SandboxError::Unavailable {
                message: "the turn's sandbox has shut down".into(),
            });
        }
        let Derived {
            reach,
            places,
            absent,
            waiting_services,
            waiting_sockets,
            ..
        } = self.source.derive().await?;
        let same_reach = same_reach(&reach, current.policy.reach());
        let policy = if same_reach {
            Arc::clone(&current.policy)
        } else {
            Arc::new(self.source.policy(reach).await?)
        };
        let shown_sockets = swage_sandbox::reopened_sockets(policy.sandbox());
        if same_reach
            && shown_sockets == current.shown_sockets
            && waiting_sockets == current.waiting_sockets
        {
            current.waiting_services = waiting_services;
            current.places = places;
            current.absent = absent;
            current.revision = revision;
            return Ok(());
        }
        // The worker can be stopped while its folder or signing setup is read.
        if self.stopped() {
            return Err(swage_core::SandboxError::Unavailable {
                message: "the turn stopped before its sandbox could restart".into(),
            });
        }
        let build = build_turn_sandbox(
            &self.source.access.state,
            &self.source.access.config,
            policy.sandbox(),
            self.egress.clone(),
        )
        .await?;
        let refused = if self.stopped() {
            Some("the turn stopped while its sandbox restarted".into())
        } else if build.backend != self.backend {
            Some(format!(
                "the turn's sandbox could not be started again as it was ({:?}, now {:?}), \
                 and a turn keeps the isolation it started at",
                self.backend, build.backend
            ))
        } else if same_reach {
            None
        } else {
            self.record_changed_policy(policy.reach())
                .await
                .err()
                .map(|error| {
                    format!(
                        "the turn's changed sandbox policy could not be recorded, \
                         so it was not taken: {error}"
                    )
                })
        };
        if let Some(message) = refused {
            if let Some(sandbox) = &build.sandbox
                && let Err(error) = sandbox.shutdown().await
            {
                tracing::warn!(%error, "failed to shut down a sandbox the turn could not take");
            }
            return Err(swage_core::SandboxError::Unavailable { message });
        }
        let replaced = std::mem::replace(&mut current.sandbox, build.sandbox);
        current.places = places;
        current.absent = absent;
        current.shown_sockets = shown_sockets;
        current.waiting_services = waiting_services;
        current.waiting_sockets = waiting_sockets;
        current.policy = policy;
        current.revision = revision;
        if let Some(replaced) = replaced
            && let Err(error) = replaced.shutdown().await
        {
            tracing::warn!(%error, "failed to shut down the sandbox a changed policy replaced");
        }
        Ok(())
    }

    /// Record that the turn's commands run under `reach` from its next call
    /// on. Constitutive (record_durability.rs): the boundary a command ran
    /// under is part of what the turn did, so a policy that cannot be
    /// recorded is not taken and the call is refused.
    async fn record_changed_policy(
        &self,
        reach: &swage_sandbox::SandboxConfig,
    ) -> Result<(), swage_core::StorageError> {
        let (session_id, turn_id) = self.source.access.command_owner(self.source.turn_id);
        let (entity_kind, entity_id) = match (turn_id, session_id) {
            (Some(turn_id), _) => ("turn", turn_id.to_string()),
            (None, Some(session_id)) => ("session", session_id.to_string()),
            // A dispatcher built for no turn and no session: the gateway's
            // own.
            (None, None) => ("gateway", "sandbox".to_owned()),
        };
        self.source
            .access
            .state
            .storage
            .create_audit_event(swage_storage::NewAuditEvent {
                id: format!("sandbox-policy-changed-{}", Uuid::new_v4()),
                session_id,
                entity_kind: entity_kind.into(),
                entity_id,
                event_kind: "sandbox_policy_changed".into(),
                summary: "The sandbox policy changed while the turn ran".into(),
                metadata: serde_json::json!({ "policy": reach }),
            })
            .await?;
        Ok(())
    }
}

#[async_trait::async_trait]
impl Sandbox for TurnSandbox {
    /// Nothing to do: [`TurnSandbox::start`] returns it running.
    async fn spawn_agent(&mut self) -> Result<(), swage_core::SandboxError> {
        Ok(())
    }

    async fn execute_tool_in_call(
        &self,
        tool_name: &str,
        params: serde_json::Value,
        stop: Option<&swage_tool::call_stop::CallStop>,
        environment: &[(String, String)],
    ) -> Result<swage_sandbox::ToolCallResult, swage_core::SandboxError> {
        if self.stopped() {
            return Err(swage_core::SandboxError::Unavailable {
                message: "the turn's sandbox has shut down".into(),
            });
        }
        // Held to the call's end, so a changed policy replaces the sandbox
        // between calls and never under one.
        let current = self.current().await?;
        let sandbox = current
            .as_ref()
            .and_then(|live| live.sandbox.as_ref())
            .ok_or_else(|| swage_core::SandboxError::Unavailable {
                message: "this turn runs no sandbox process".into(),
            })?;
        sandbox
            .execute_tool_in_call(tool_name, params, stop, environment)
            .await
    }

    async fn shutdown(&self) -> Result<(), swage_core::SandboxError> {
        self.ended.cancel();
        let Some(live) = &self.live else {
            return Ok(());
        };
        let current = live.read().await;
        match &current.sandbox {
            Some(sandbox) => sandbox.shutdown().await,
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{AgentConfig, AppState, GatewayDispatcherRequest, build_gateway_dispatcher};
    use super::*;
    use crate::service::{CreateWorkspaceAttachmentRequest, WorkspaceAttachmentService};
    use crate::test_support::{MockProvider, SandboxedFileTool, sandboxed_turn_config};
    use swage_storage::store::TopicStore;
    use swage_tool::tool::Tool;
    use tokio::sync::mpsc;

    /// Attach `folder` to the topic as its working folder with the access
    /// given, in place of whatever is attached, the way a person does it:
    /// through the service their routes call.
    async fn attach_working_folder(
        state: &AppState,
        topic_id: Uuid,
        folder: &std::path::Path,
        permissions: &[&str],
    ) {
        let attachments = WorkspaceAttachmentService::from_state(state.clone());
        for attached in attachments
            .list_workspaces(topic_id)
            .await
            .unwrap()
            .workspaces
        {
            attachments
                .detach_workspace(topic_id, attached.id)
                .await
                .unwrap();
        }
        attachments
            .attach_workspace(
                topic_id,
                CreateWorkspaceAttachmentRequest {
                    path: folder.to_string_lossy().into_owned(),
                    label: None,
                    set_as_default: true,
                    active_session_id: None,
                    permissions: permissions.iter().map(|&name| name.to_owned()).collect(),
                },
            )
            .await
            .unwrap();
    }

    /// A gateway whose turns run in the test harness's sandbox, with one
    /// topic.
    async fn sandboxed_gateway(
        fixture: &std::path::Path,
        config: swage_config::ResolvedConfig,
        tools: Vec<Arc<dyn Tool>>,
    ) -> (AppState, Uuid) {
        // A running gateway's data root exists, and the policy masks it.
        let data_root = fixture.join("swage-home");
        std::fs::create_dir(&data_root).unwrap();
        let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
        let topic = storage.general_scope().await.unwrap();
        let state = AppState::new_with_config_root(
            Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
            storage as Arc<dyn swage_storage::store::TopicStore>,
            Arc::new(MockProvider::new(Vec::new())),
            config,
            crate::tool::ToolDispatcher::allow_all(tools),
            None,
            data_root,
        )
        .with_test_sandbox();
        (state, topic.id)
    }

    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread")]
    async fn the_dispatcher_mounts_the_placement_read_from_the_held_root() {
        use swage_protocol::client::question::LocationAccess;
        use swage_protocol::client::resource::Resource;

        let scratch = tempfile::tempdir().unwrap();
        let root =
            crate::data_root_hold::DataRootHold::acquire(&scratch.path().join("data")).unwrap();
        let path = swage_config::ProviderCallPlacement::path(root.path());
        let original = "wrappers = []\n# placement read at startup\n";
        std::fs::write(&path, original).unwrap();
        let (_, held) = crate::startup::hold_provider_call_placement(&root).unwrap();
        let config = sandboxed_turn_config();
        let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
        let secrets = crate::secret::SecretManager::new(storage.clone());
        let state = crate::startup::gateway_state(
            storage,
            &crate::provider_keys::ProviderKeys::new(&secrets),
            None,
            config.clone(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            root.path().to_owned(),
            held,
        )
        .await;
        let credentials = crate::git_credential::CredentialServer::start(
            state.storage.clone(),
            None,
            None,
            Some(root.path().to_owned()),
        )
        .unwrap();
        let mut source = PolicySource {
            access: Arc::new(TurnAccess {
                place: None,
                delegated_session: Default::default(),
                state,
                config,
                agent_config: AgentConfig::new("worker").with_tool_root(
                    root.path(),
                    vec![root.path().to_owned()],
                    crate::turn::ToolRootSource::ManagedScratch,
                ),
                session_metadata: None,
                topic_id: None,
                active_workspace_attachment_id: None,
                session_id: None,
                handed_on: None,
                taken: Default::default(),
                logins: Default::default(),
            }),
            credentials,
            skill_files: Default::default(),
            turn_id: None,
        };

        // The name changes after the read. Only the descriptor the state
        // retained can detect another link to the file it actually read.
        let previous = root.path().join("previous.toml");
        std::fs::rename(&path, &previous).unwrap();
        let replacement = "wrappers = []\n# later placement\n";
        std::fs::write(&path, replacement).unwrap();
        let alias = root.path().join("alias.toml");
        std::fs::hard_link(&previous, &alias).unwrap();

        let error = source.derive().await.err().expect("a second name");
        assert!(error.to_string().contains("has another name"), "{error}");
        std::fs::remove_file(alias).unwrap();

        for access in [LocationAccess::Write, LocationAccess::Read] {
            let turn = Arc::get_mut(&mut source.access).unwrap();
            if access == LocationAccess::Read {
                turn.agent_config.working_directory_source = None;
                turn.keep(
                    Resource::folder(root.path().to_str().unwrap(), access),
                    &swage_storage::Decision::Taken,
                )
                .await;
            }
            let policy = source.derive().await.unwrap().reach;
            assert!(policy.read_only_paths.contains(&path), "{access}");
            assert_eq!(
                policy.working_directory_is_writable(),
                access == LocationAccess::Write
            );
            if swage_sandbox::probe_host().is_err() {
                continue;
            }
            let bwrap = swage_sandbox::find_bwrap().unwrap();
            let output = swage_sandbox::policy_command(&bwrap, &policy, &[], &[], None)
                .unwrap()
                .args(["--", "cat"])
                .arg(&path)
                .output()
                .await
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(output.stdout, original.as_bytes());
            assert_eq!(std::fs::read_to_string(&path).unwrap(), replacement);
        }
    }

    /// Being given the home folder is being given what programs keep there:
    /// the person's own folders in it stay shut until each is named, and so
    /// does a service on the person's list, unless the run was given it. A
    /// private place in it stays hidden, and is not shown for reading.
    #[test]
    fn what_waits_for_a_yes_stays_shut_inside_what_is_open() {
        use swage_protocol::client::permission::PermissionPreset;
        use swage_tool::run_access::RunAccess;

        let fixture = tempfile::tempdir().unwrap();
        let home = fixture.path().canonicalize().unwrap();
        for folder in [".cache", ".ssh", "Documents", "Pictures"] {
            std::fs::create_dir(home.join(folder)).unwrap();
        }
        let folder = |path: &std::path::Path| {
            Resource::folder(path.to_str().unwrap(), LocationAccess::Write)
        };
        let private = home.join(".ssh");
        let engine = home.join("engine.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&engine).unwrap();
        let service = Resource::here(ResourceItem::LocalService {
            path: engine.to_str().unwrap().to_owned(),
        });
        let mut access = RunAccess {
            preset: PermissionPreset::TakesWhatItNeeds,
            asks: vec![service.clone(), folder(&private)],
            own: vec![folder(&home), folder(&home.join("Pictures"))],
            home: Some(home.clone()),
            ..RunAccess::default()
        };
        let shut = |access: &RunAccess| {
            let mut policy = swage_sandbox::SandboxConfig::builder()
                .working_directory(&home)
                .write_path(&home)
                .masked_path(&private)
                .reachable_socket(&engine)
                .build()
                .unwrap();
            shut_what_waits(&mut policy, access);
            (policy.read_only_paths, policy.masked_paths)
        };
        let documents = vec![home.join("Documents")];
        assert_eq!(
            shut(&access),
            (documents.clone(), vec![private.clone(), engine.clone()])
        );
        access.own.push(service);
        assert_eq!(shut(&access), (documents, vec![private.clone()]));
        // One the person has wait by name is out of sight, not shown for
        // reading.
        access.asks.push(folder(&home.join("Documents")));
        assert_eq!(
            shut(&access),
            (Vec::new(), vec![private.clone(), home.join("Documents")])
        );
    }

    #[cfg(unix)]
    async fn turn_in_writable_folder(
        root: &std::path::Path,
        folder: &std::path::Path,
        config: swage_config::ResolvedConfig,
    ) -> TurnSandbox {
        let (state, topic_id) = sandboxed_gateway(root, config.clone(), vec![]).await;
        attach_working_folder(&state, topic_id, folder, &["read", "write"]).await;
        let source = PolicySource {
            credentials: crate::git_credential::CredentialServer::start(
                state.storage.clone(),
                None,
                None,
                Some(state.config_root.clone()),
            )
            .unwrap(),
            access: Arc::new(TurnAccess {
                place: None,
                delegated_session: Default::default(),
                state,
                config,
                agent_config: AgentConfig::new("gateway")
                    .with_workspace(folder, vec![folder.to_path_buf()]),
                session_metadata: None,
                topic_id: Some(topic_id),
                active_workspace_attachment_id: None,
                session_id: None,
                handed_on: None,
                taken: Default::default(),
                logins: Default::default(),
            }),
            skill_files: Default::default(),
            turn_id: None,
        };
        TurnSandbox::start(source, None).await.unwrap()
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_listed_folder_made_during_a_turn_is_hidden_from_its_next_command() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().canonicalize().unwrap();
        let work = root.join("work");
        std::fs::create_dir(&work).unwrap();
        let private = work.join("private");
        let mut config = sandboxed_turn_config();
        config
            .waits_for_yes
            .0
            .push(format!("folder:{}", private.display()).parse().unwrap());
        let sandbox = turn_in_writable_folder(&root, &work, config).await;

        std::fs::create_dir(&private).unwrap();
        let policy = sandbox.policy().await.unwrap().unwrap();
        assert!(policy.reach().write_paths.contains(&work));
        assert!(policy.reach().masked_paths.contains(&private));
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_listed_socket_made_during_a_turn_is_hidden_from_its_next_command() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().canonicalize().unwrap();
        let work = root.join("work");
        std::fs::create_dir(&work).unwrap();
        let service = work.join("engine.sock");
        let mut config = sandboxed_turn_config();
        config
            .waits_for_yes
            .0
            .push(format!("service:{}", service.display()).parse().unwrap());
        let sandbox = turn_in_writable_folder(&root, &work, config).await;

        let _listener = std::os::unix::net::UnixListener::bind(&service).unwrap();
        let policy = sandbox.policy().await.unwrap().unwrap();
        assert!(policy.reach().masked_paths.contains(&service));
    }

    /// A folder listed for its services has each of them shut, one that starts
    /// later too, and its ordinary files stay in sight.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_listed_folder_of_sockets_is_shut_socket_by_socket() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().canonicalize().unwrap();
        let work = root.join("work");
        let services = work.join("run");
        std::fs::create_dir_all(&services).unwrap();
        std::fs::write(services.join("notes.txt"), "ordinary").unwrap();
        let bind =
            |name: &str| std::os::unix::net::UnixListener::bind(services.join(name)).unwrap();
        let _first = bind("first.sock");
        let mut config = sandboxed_turn_config();
        config
            .waits_for_yes
            .0
            .push(format!("service:{}", services.display()).parse().unwrap());
        let sandbox = turn_in_writable_folder(&root, &work, config).await;
        let shut = async || {
            let policy = sandbox.policy().await.unwrap().unwrap();
            let masked = policy.reach().masked_paths.iter();
            masked
                .filter(|path| path.starts_with(&work))
                .cloned()
                .collect::<Vec<_>>()
        };
        assert_eq!(shut().await, [services.join("first.sock")]);
        let _second = bind("second.sock");
        assert_eq!(
            shut().await,
            ["first.sock", "second.sock"].map(|name| services.join(name))
        );
    }

    /// Nothing tells of a folder replaced by a link while a turn runs, so the
    /// next command looks: the folder's grant does not follow the link.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_folder_replaced_by_a_link_leaves_a_running_turns_policy() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().canonicalize().unwrap();
        let (folder, private) = (root.join("folder"), root.join("private"));
        std::fs::create_dir(&folder).unwrap();
        std::fs::create_dir(&private).unwrap();
        let sandbox = turn_in_writable_folder(&root, &folder, sandboxed_turn_config()).await;
        let policy = sandbox.policy().await.unwrap().unwrap();
        assert!(policy.reach().write_paths.contains(&folder));

        let aside = root.join("aside");
        std::fs::rename(&folder, &aside).unwrap();
        std::os::unix::fs::symlink(&private, &folder).unwrap();
        let error = sandbox.policy().await.err().expect("a refusal").to_string();
        assert!(error.contains("no current workspace grant"), "{error}");

        std::fs::remove_file(&folder).unwrap();
        std::fs::rename(&aside, &folder).unwrap();
        let policy = sandbox.policy().await.unwrap().unwrap();
        assert!(policy.reach().write_paths.contains(&folder));
    }

    /// A read-only folder the turn may not write near is moved into its
    /// writable one while it runs, with a link left behind: the turn's next
    /// command holds the folder read-only where it is now, and wherever the
    /// link is then made to lead.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_read_only_folder_moved_while_a_turn_runs_stays_read_only_for_it() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().canonicalize().unwrap();
        let (project, reference) = (root.join("project"), root.join("reference"));
        std::fs::create_dir(&project).unwrap();
        std::fs::create_dir(&reference).unwrap();
        let kept = project.join("kept");
        std::fs::create_dir(&kept).unwrap();
        let config = sandboxed_turn_config();
        let (state, topic_id) = sandboxed_gateway(&root, config.clone(), vec![]).await;
        attach_working_folder(&state, topic_id, &project, &["read", "write"]).await;
        let attachments = WorkspaceAttachmentService::from_state(state.clone());
        for folder in [&reference, &kept] {
            let attached = attachments
                .attach_workspace(
                    topic_id,
                    CreateWorkspaceAttachmentRequest {
                        path: folder.to_string_lossy().into_owned(),
                        label: None,
                        set_as_default: false,
                        active_session_id: None,
                        permissions: vec!["read".into()],
                    },
                )
                .await
                .unwrap();
            state
                .storage
                .set_workspace_trust(attached.id, false)
                .await
                .unwrap();
        }
        std::fs::remove_dir(&kept).unwrap();
        let source = PolicySource {
            credentials: crate::git_credential::CredentialServer::start(
                state.storage.clone(),
                None,
                None,
                Some(state.config_root.clone()),
            )
            .unwrap(),
            access: Arc::new(TurnAccess {
                place: None,
                delegated_session: Default::default(),
                state,
                config,
                agent_config: AgentConfig::new("gateway")
                    .with_workspace(&project, vec![project.clone()]),
                session_metadata: None,
                topic_id: Some(topic_id),
                active_workspace_attachment_id: None,
                session_id: None,
                handed_on: None,
                taken: Default::default(),
                logins: Default::default(),
            }),
            skill_files: Default::default(),
            turn_id: None,
        };
        let sandbox = TurnSandbox::start(source, None).await.unwrap();
        sandbox.policy().await.unwrap().unwrap();

        let (inside, again) = (project.join("reference"), project.join("again"));
        std::fs::rename(&reference, &inside).unwrap();
        std::os::unix::fs::symlink(&inside, &reference).unwrap();
        let policy = sandbox.policy().await.unwrap().unwrap();
        assert!(policy.reach().write_paths.contains(&project));
        assert!(policy.reach().read_only_paths.contains(&inside));

        std::fs::rename(&inside, &again).unwrap();
        std::fs::remove_file(&reference).unwrap();
        std::os::unix::fs::symlink(&again, &reference).unwrap();
        let policy = sandbox.policy().await.unwrap().unwrap();
        assert!(policy.reach().read_only_paths.contains(&again));

        // One that was not there is held read-only once something makes it.
        assert!(!policy.reach().read_only_paths.contains(&kept));
        std::fs::create_dir(&kept).unwrap();
        let policy = sandbox.policy().await.unwrap().unwrap();
        assert!(policy.reach().read_only_paths.contains(&kept));
    }

    /// A worker's worktree hangs off the data root as that is configured,
    /// which may be a link: its commands run in it, until a link replaces the
    /// worktree itself.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_worktree_under_a_linked_data_root_is_the_workers_to_write() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().canonicalize().unwrap();
        let config = sandboxed_turn_config();
        let (state, topic_id) = sandboxed_gateway(&root, config.clone(), vec![]).await;
        let (disk, private) = (root.join("disk"), root.join("private"));
        std::fs::rename(&state.config_root, &disk).unwrap();
        std::os::unix::fs::symlink(&disk, &state.config_root).unwrap();
        std::fs::create_dir(&private).unwrap();
        let made = format!(
            "{}/{}/worker-0",
            crate::worktree::WORKTREES_DIR,
            Uuid::new_v4()
        );
        let worktree = state.config_root.join(&made);
        std::fs::create_dir_all(&worktree).unwrap();
        let source = PolicySource {
            credentials: crate::git_credential::CredentialServer::start(
                state.storage.clone(),
                None,
                None,
                Some(state.config_root.clone()),
            )
            .unwrap(),
            access: Arc::new(TurnAccess {
                place: None,
                delegated_session: Default::default(),
                state,
                config,
                agent_config: AgentConfig::new("worker")
                    .with_workspace(&worktree, vec![worktree.clone()]),
                session_metadata: Some(serde_json::json!({
                    crate::turn::WORKER_PLACEMENT_CWD_METADATA_KEY: worktree,
                    crate::turn::WORKER_PLACEMENT_CAN_WRITE_METADATA_KEY: true,
                })),
                topic_id: Some(topic_id),
                active_workspace_attachment_id: None,
                session_id: None,
                handed_on: None,
                taken: Default::default(),
                logins: Default::default(),
            }),
            skill_files: Default::default(),
            turn_id: None,
        };
        let sandbox = TurnSandbox::start(source, None).await.unwrap();
        let policy = sandbox.policy().await.unwrap().unwrap();
        assert!(policy.reach().write_paths.contains(&disk.join(&made)));

        std::fs::remove_dir(&worktree).unwrap();
        std::os::unix::fs::symlink(&private, &worktree).unwrap();
        let error = sandbox.policy().await.err().expect("a refusal").to_string();
        assert!(error.contains("no current workspace grant"), "{error}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_stopped_worker_does_not_replace_its_sandbox_when_binding_its_folder() {
        use crate::turn::*;
        use swage_storage::{NewSession, NewThread, NewTurn, TurnState, fixtures::new_session};

        let fixture = tempfile::tempdir().unwrap();
        let folder = fixture.path().canonicalize().unwrap().join("folder");
        std::fs::create_dir(&folder).unwrap();
        let config = sandboxed_turn_config();
        let (state, topic_id) = sandboxed_gateway(fixture.path(), config.clone(), vec![]).await;
        attach_working_folder(&state, topic_id, &folder, &["read", "write"]).await;
        let metadata = serde_json::json!({
            WORKER_PLACEMENT_CWD_METADATA_KEY: folder,
            WORKER_PLACEMENT_CAN_WRITE_METADATA_KEY: true,
            WORKER_PLACEMENT_AUTHORITY_PATH_METADATA_KEY: folder,
            WORKER_PLACEMENT_AUTHORITY_CONTEXT_METADATA_KEY: Uuid::new_v4(),
        });
        let agent_config = AgentConfig::new("worker").with_workspace(&folder, vec![folder.clone()]);
        let (tx, _rx) = mpsc::unbounded_channel();
        let build = build_gateway_dispatcher(
            &state,
            GatewayDispatcherRequest {
                admission: None,
                tool_surface: None,
                browser: None,
                config: &config,
                agent_config: &agent_config,
                session_metadata: Some(&metadata),
                topic_id: Some(topic_id),
                active_workspace_attachment_id: None,
                ws_tx: tx.clone(),
                session_id: None,
                turn_id: Some(Uuid::new_v4()),
                call_hook: None,
                conversation_position: None,
                handed_on: None,
                place: None,
            },
        )
        .await
        .unwrap();

        let session = state
            .storage
            .create_session(NewSession {
                agent_id: "worker".into(),
                metadata: Some(metadata),
                ..new_session(topic_id)
            })
            .await
            .unwrap();
        let thread = swage_storage::ThreadStore::create(
            &*state.storage,
            NewThread {
                session_id: session.id,
                agent_id: session.agent_id.clone(),
            },
        )
        .await
        .unwrap();
        let turn = state
            .storage
            .create_turn(NewTurn {
                thread_id: thread.id,
                agent_id: session.agent_id.clone(),
                state: TurnState::Pending,
                user_input: None,
                parent_turn_id: None,
            })
            .await
            .unwrap();
        let assembler = delegation::delegated_context_assembler(
            state.clone(),
            state.topic_store.general_scope().await.unwrap(),
            config,
            session.agent_id.clone(),
            ResolvedToolRoot::worker_placement(folder.clone()),
            tx,
            build.rule_sources.record(&build.dispatcher),
            Default::default(),
            build.dispatcher.offered(),
            build.delegated_tools,
            None,
            crate::work_behind::Behind::NOTHING,
            None,
        );
        attach_working_folder(&state, topic_id, &folder, &["read"]).await;
        let stop = CancellationToken::new();
        stop.cancel();
        let result = assembler
            .assemble(&session, turn.id, vec![], &stop, None)
            .await;
        build.sandbox_guard.unwrap().shutdown().await.unwrap();
        let events = state.storage.list_audit_events().await.unwrap();
        assert!(
            !events
                .iter()
                .any(|event| event.event_kind == "sandbox_policy_changed"),
            "a replacement policy was taken after Stop"
        );
        assert!(matches!(result, Err(error) if matches!(error.error, AgentError::Cancelled)));
    }

    /// The two rules of this module's header, end to end. The policy's
    /// source is the record (here, the topic's working folder and its
    /// access); the code that changes the record says so (the attachment
    /// service, which the person's routes call); and the running turn's
    /// next command runs under what the record now gives.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_grant_changed_while_a_turn_runs_reaches_its_next_command() {
        let fixture = tempfile::tempdir().unwrap();
        let folder = fixture.path().join("folder");
        std::fs::create_dir(&folder).unwrap();
        let mut config = sandboxed_turn_config();
        config.dangerously_skip_permissions = true;
        let (state, topic_id) = sandboxed_gateway(
            fixture.path(),
            config.clone(),
            vec![Arc::new(SandboxedFileTool::new("file_write")) as Arc<dyn Tool>],
        )
        .await;
        attach_working_folder(&state, topic_id, &folder, &["read"]).await;
        let agent_config =
            AgentConfig::new("gateway").with_workspace(&folder, vec![folder.clone()]);
        let turn_id = Uuid::new_v4();
        let build = build_gateway_dispatcher(
            &state,
            GatewayDispatcherRequest {
                place: None,
                admission: None,
                tool_surface: None,
                browser: None,
                config: &config,
                agent_config: &agent_config,
                session_metadata: None,
                topic_id: Some(topic_id),
                active_workspace_attachment_id: None,
                ws_tx: mpsc::unbounded_channel().0,
                session_id: None,
                turn_id: Some(turn_id),
                call_hook: None,
                conversation_position: None,
                handed_on: None,
            },
        )
        .await
        .unwrap();
        let mut ctx =
            swage_tool::context::MockToolContext::new("gateway", Uuid::new_v4().to_string());
        ctx.working_directory = folder.clone();
        ctx.allowed_paths = vec![folder.clone()];
        ctx.turn_id = Some(turn_id);
        let write = |name: &'static str| {
            build.dispatcher.dispatch(
                "file_write",
                serde_json::json!({"path": name, "content": "written"}),
                &ctx,
                "gateway",
            )
        };

        // The folder is attached for reading: the sandbox refuses the write.
        assert!(write("before.txt").await.is_err());
        assert!(!folder.join("before.txt").exists());

        // The person gives the folder write access while the turn runs.
        attach_working_folder(&state, topic_id, &folder, &["read", "write"]).await;

        // The same turn's next command runs under the new policy.
        write("after.txt")
            .await
            .expect("the write the record now allows");
        assert!(folder.join("after.txt").exists());

        // The record says under what the turn's commands ran from then on.
        let events = state.storage.list_audit_events().await.unwrap();
        let changed: Vec<_> = events
            .iter()
            .filter(|event| event.event_kind == "sandbox_policy_changed")
            .collect();
        assert_eq!(changed.len(), 1, "{events:?}");
        assert_eq!(changed[0].entity_id, turn_id.to_string());
        assert_eq!(
            changed[0].metadata["policy"]["write_paths"][0],
            serde_json::json!(folder.canonicalize().unwrap())
        );

        build.sandbox_guard.unwrap().shutdown().await.unwrap();
    }

    /// A location the person allows with a remembered scope while a turn
    /// runs reaches that turn's next command with the access allowed, and
    /// leaves it again once forgotten.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_location_remembered_while_a_turn_runs_reaches_its_next_command() {
        use swage_protocol::client::question::{AnswerScope, LocationAccess, QuestionSubject};
        use swage_storage::model::{NewApprovalRequest, NewThread, NewTurn, TurnState};
        use swage_storage::store::ThreadStore;

        let fixture = tempfile::tempdir().unwrap();
        let folder = fixture.path().join("folder");
        std::fs::create_dir(&folder).unwrap();
        let config = sandboxed_turn_config();
        let (state, topic_id) = sandboxed_gateway(fixture.path(), config.clone(), Vec::new()).await;
        // Keep the reference outside existing grants even when the fixture
        // lives under a host TMPDIR the sandbox mounts writable.
        let reference = state.config_root.join("reference");
        std::fs::create_dir(&reference).unwrap();
        let reference = reference.canonicalize().unwrap();
        let session = state
            .storage
            .create_session(swage_storage::fixtures::new_session(topic_id))
            .await
            .unwrap();
        let thread = ThreadStore::create(
            state.storage.as_ref(),
            NewThread {
                session_id: session.id,
                agent_id: "gateway".into(),
            },
        )
        .await
        .unwrap();
        let turn = state
            .storage
            .create_turn(NewTurn {
                thread_id: thread.id,
                agent_id: "gateway".into(),
                state: TurnState::AwaitingApproval,
                user_input: None,
                parent_turn_id: None,
            })
            .await
            .unwrap();
        // The session's own scratch folder, which needs no grant.
        let agent_config = AgentConfig::new("gateway").with_tool_root(
            &folder,
            vec![folder.clone()],
            crate::turn::ToolRootSource::ManagedScratch,
        );
        let credentials = crate::git_credential::CredentialServer::start(
            state.storage.clone(),
            Some(session.id),
            Some(turn.id),
            Some(folder.clone()),
        )
        .unwrap();
        let sandbox = TurnSandbox::start(
            PolicySource {
                access: Arc::new(TurnAccess {
                    place: None,
                    delegated_session: Default::default(),
                    state: state.clone(),
                    config,
                    agent_config,
                    session_metadata: None,
                    topic_id: Some(topic_id),
                    active_workspace_attachment_id: None,
                    session_id: Some(session.id),
                    handed_on: None,
                    taken: Default::default(),
                    logins: Default::default(),
                }),
                skill_files: Default::default(),
                turn_id: Some(turn.id),
                credentials,
            },
            None,
        )
        .await
        .unwrap();
        let reaches = |policy: &TurnPolicy| policy.reach().read_only_paths.contains(&reference);
        assert!(!reaches(&sandbox.policy().await.unwrap().unwrap()));

        // The person allows reading the reference directory for the session.
        let subject = QuestionSubject::Location {
            path: reference.to_string_lossy().into_owned(),
            access: LocationAccess::Read,
        };
        let approval = state
            .storage
            .create_approval(NewApprovalRequest {
                alternatives: Vec::new(),
                owner: swage_protocol::client::question::QuestionOwner::Turn(turn.id),
                agent_id: "gateway".into(),
                offered: vec![AnswerScope::Once, AnswerScope::Session],
                subject,
                tool_name: Some("file_read".into()),
                tool_arguments: None,
                hook_name: None,
                prompt: "Approval required to read location".into(),
                context: None,
                timeout_at: None,
                timeout_policy: Default::default(),
                place: None,
            })
            .await
            .unwrap();
        let answer = crate::question::answers_to_remember(
            &state,
            &approval,
            &approval.subject,
            AnswerScope::Session,
        )
        .await
        .unwrap()
        .pop()
        .expect("an answer for the session is kept");
        state
            .storage
            .approve_and_remember(approval.id, None, None, answer, None)
            .await
            .unwrap();
        state.sandbox_grants.changed();
        let allowed = sandbox.policy().await.unwrap().unwrap();
        assert!(reaches(&allowed), "{:?}", allowed.reach());
        assert!(!allowed.reach().write_paths.contains(&reference));

        // Forgotten, it leaves the turn's next command.
        let kept = state.storage.every_remembered_answer().await.unwrap();
        crate::question::forget_remembered_answer(
            axum::extract::State(state.clone()),
            crate::config_change::RouteCaller::default(),
            axum::extract::Path(kept[0].id),
        )
        .await
        .unwrap();
        assert!(!reaches(&sandbox.policy().await.unwrap().unwrap()));

        sandbox.shutdown().await.unwrap();
    }

    /// A turn whose working folder loses its grant while it runs — detached,
    /// no longer trusted, or relinked elsewhere — has its next command
    /// refused, never run in that folder with write access it was not given.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_working_folder_whose_grant_goes_refuses_the_turn_s_next_command() {
        use swage_protocol::client::topic::{
            RelinkWorkspaceAttachmentRequest, UpdateWorkspaceTrustRequest,
        };
        #[derive(Clone, Copy, Debug)]
        enum Revoked {
            Detached,
            Untrusted,
            Relinked,
        }
        for revoked in [Revoked::Detached, Revoked::Untrusted, Revoked::Relinked] {
            let fixture = tempfile::tempdir().unwrap();
            let folder = fixture.path().join("folder");
            let elsewhere = fixture.path().join("elsewhere");
            std::fs::create_dir(&folder).unwrap();
            std::fs::create_dir(&elsewhere).unwrap();
            let config = sandboxed_turn_config();
            let (state, topic_id) =
                sandboxed_gateway(fixture.path(), config.clone(), Vec::new()).await;
            attach_working_folder(&state, topic_id, &folder, &["read"]).await;
            let attachments = WorkspaceAttachmentService::from_state(state.clone());
            let attached = attachments
                .list_workspaces(topic_id)
                .await
                .unwrap()
                .workspaces
                .remove(0);
            let agent_config =
                AgentConfig::new("gateway").with_workspace(&folder, vec![folder.clone()]);
            let credentials = crate::git_credential::CredentialServer::start(
                state.storage.clone(),
                None,
                None,
                Some(folder.clone()),
            )
            .unwrap();
            let sandbox = TurnSandbox::start(
                PolicySource {
                    access: Arc::new(TurnAccess {
                        place: None,
                        delegated_session: Default::default(),
                        state: state.clone(),
                        config,
                        agent_config,
                        session_metadata: None,
                        topic_id: Some(topic_id),
                        active_workspace_attachment_id: None,
                        session_id: None,
                        handed_on: None,
                        taken: Default::default(),
                        logins: Default::default(),
                    }),
                    skill_files: Default::default(),
                    turn_id: None,
                    credentials,
                },
                None,
            )
            .await
            .unwrap();
            let started = sandbox.policy().await.unwrap().unwrap();
            assert!(!started.reach().working_directory_is_writable());

            match revoked {
                Revoked::Detached => attachments
                    .detach_workspace(topic_id, attached.id)
                    .await
                    .unwrap(),
                Revoked::Untrusted => {
                    attachments
                        .set_trust(
                            topic_id,
                            attached.id,
                            UpdateWorkspaceTrustRequest { is_trusted: false },
                        )
                        .await
                        .unwrap();
                }
                Revoked::Relinked => {
                    attachments
                        .relink_workspace(
                            topic_id,
                            attached.id,
                            RelinkWorkspaceAttachmentRequest {
                                path: elsewhere.to_string_lossy().into_owned(),
                            },
                        )
                        .await
                        .unwrap();
                }
            }
            for _ in 0..2 {
                let refused = sandbox.policy().await;
                assert!(
                    refused.is_err(),
                    "{revoked:?}: the next command ran under {:?}",
                    refused.ok().flatten().map(|policy| policy.reach().clone())
                );
            }
            sandbox.shutdown().await.unwrap();
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_change_that_leaves_the_reach_as_it_was_replaces_nothing() {
        let fixture = tempfile::tempdir().unwrap();
        let folder = fixture.path().join("folder");
        std::fs::create_dir(&folder).unwrap();
        let config = sandboxed_turn_config();
        let (state, topic_id) = sandboxed_gateway(fixture.path(), config.clone(), Vec::new()).await;
        attach_working_folder(&state, topic_id, &folder, &["read"]).await;
        let agent_config =
            AgentConfig::new("gateway").with_workspace(&folder, vec![folder.clone()]);
        let credentials = crate::git_credential::CredentialServer::start(
            state.storage.clone(),
            None,
            None,
            Some(folder.clone()),
        )
        .unwrap();
        let sandbox = TurnSandbox::start(
            PolicySource {
                access: Arc::new(TurnAccess {
                    place: None,
                    delegated_session: Default::default(),
                    state: state.clone(),
                    config,
                    agent_config,
                    session_metadata: None,
                    topic_id: Some(topic_id),
                    active_workspace_attachment_id: None,
                    session_id: None,
                    handed_on: None,
                    taken: Default::default(),
                    logins: Default::default(),
                }),
                skill_files: Default::default(),
                turn_id: None,
                credentials,
            },
            None,
        )
        .await
        .unwrap();
        let started_under = sandbox.policy().await.unwrap().unwrap();

        // Something changed, somewhere, that this turn's policy does not
        // depend on.
        state.sandbox_grants.changed();
        let unchanged = sandbox.policy().await.unwrap().unwrap();
        assert!(Arc::ptr_eq(&started_under, &unchanged));

        attach_working_folder(&state, topic_id, &folder, &["read", "write"]).await;
        let changed = sandbox.policy().await.unwrap().unwrap();
        assert!(!Arc::ptr_eq(&started_under, &changed));
        assert!(changed.reach().working_directory_is_writable());

        sandbox.shutdown().await.unwrap();
    }
}

#[cfg(test)]
mod preset_change_tests;
