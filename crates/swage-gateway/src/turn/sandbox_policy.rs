//! A turn's sandbox policy, kept current with the record between tool calls.
//!
//! What a turn's commands may reach is derived in one place,
//! [`PolicySource::reach`], from what the record holds when it is called. A
//! turn derives it when its dispatcher is built and again at the first tool
//! call after [`SandboxGrants::changed`] — never during a call — so at every
//! call the turn's sandbox is the one a turn starting at that moment would be
//! given. Where the derivation comes out different, [`TurnSandbox`] starts a
//! sandbox under the new policy, records the change as a
//! `sandbox_policy_changed` audit event on the turn, puts the new sandbox in
//! the old one's place and shuts the old one down; a Python worker, started
//! per call, takes the policy as it stands at its call.
//!
//! Two rules make a change reach the turns that are running:
//!
//! - **Whatever a policy depends on is read inside [`PolicySource::reach`]**,
//!   from the record, never handed to a running sandbox by the code that
//!   changed it. A grant a later derivation would not find is not a grant.
//! - **The code that changes the record says so**: it writes the change,
//!   then calls `state.sandbox_grants.changed()`, before it lets the turn go
//!   on. It names no turn and no path; every running turn derives again and
//!   only one whose policy came out different starts a new sandbox. The
//!   workspace attachment service is the worked example
//!   (`WorkspaceAttachmentService::record_change`).
//!
//! A turn keeps the isolation it started at. A derivation that would move it
//! to another — a sandbox that can no longer start where degraded execution
//! is permitted — fails the call instead, and so does a derivation that
//! fails: the call is refused, never run under a policy the record no longer
//! gives.

use std::sync::atomic::{AtomicBool, Ordering};

use tokio::sync::{RwLock, RwLockReadGuard, watch};

use super::dispatcher::{
    PolicyRoots, SandboxBackend, apply_worker_placement_permission, build_sandbox_config,
    build_turn_sandbox, grant_remembered_locations,
};
use super::{
    AgentConfig, AppState, Arc, ExecutionIsolation, Sandbox, TrustedWorkspacePolicy, Uuid,
    load_workspace_attachment_access,
};

/// Counts the changes made to what sandbox policies are derived from. One
/// count serves the whole gateway: a change names no session, and a turn it
/// does not touch derives the policy it already has.
#[derive(Debug, Clone)]
pub(crate) struct SandboxGrants(Arc<watch::Sender<u64>>);

impl Default for SandboxGrants {
    fn default() -> Self {
        Self(Arc::new(watch::Sender::new(0)))
    }
}

impl SandboxGrants {
    /// Say that the record now holds something a sandbox policy is derived
    /// from that it did not hold before, or no longer holds something it
    /// did. Call it after the change is written and before the turn that
    /// waits on it goes on: that turn's next tool call then runs under the
    /// policy the record gives.
    pub(crate) fn changed(&self) {
        self.0
            .send_modify(|revision| *revision = revision.wrapping_add(1));
    }

    fn revision(&self) -> u64 {
        *self.0.borrow()
    }
}

/// What a turn's sandbox policy is derived from, owned so that the turn can
/// derive it again while it runs.
pub(super) struct PolicySource {
    pub(super) worker_placement: Option<super::ResolvedWorkerDirectory>,
    pub(super) state: AppState,
    pub(super) config: swage_config::ResolvedConfig,
    pub(super) agent_config: AgentConfig,
    pub(super) session_metadata: Option<serde_json::Value>,
    pub(super) topic_id: Option<Uuid>,
    pub(super) active_workspace_attachment_id: Option<Uuid>,
    pub(super) session_id: Option<Uuid>,
    pub(super) turn_id: Option<Uuid>,
    /// The turn's git credential bridge, which every policy derived for the
    /// turn points git at.
    pub(super) credentials: Option<Arc<crate::git_credential::CredentialServer>>,
}

impl PolicySource {
    /// The locations the record grants the turn now, with the access each
    /// is granted for. Every grant a sandboxed command is to see joins the
    /// policy here.
    async fn workspace_policy(&self) -> Result<TrustedWorkspacePolicy, swage_core::SandboxError> {
        let mut metadata = self.session_metadata.clone();
        let mut active_attachment = self.active_workspace_attachment_id;
        let refused = |message| swage_core::SandboxError::Unavailable { message };
        if let Some(authority) = &self.state.operator_policy {
            if let Some(placement) = &self.worker_placement {
                let topic = self
                    .topic_id
                    .ok_or_else(|| refused("worker has no authorised topic".into()))?;
                let writable = authority
                    .database
                    .worker_workspace_write(topic, placement)
                    .map_err(|error| refused(error.to_string()))?;
                metadata = Some(serde_json::json!({
                    (super::WORKER_PLACEMENT_CWD_METADATA_KEY): placement.path,
                    (super::WORKER_PLACEMENT_CAN_WRITE_METADATA_KEY): writable,
                }));
            } else if let Some(id) = self.session_id {
                let mut session = self
                    .state
                    .storage
                    .get_session(id)
                    .await
                    .map_err(|error| refused(error.to_string()))?
                    .ok_or_else(|| refused("session no longer exists".into()))?;
                if self.topic_id != Some(session.topic_id)
                    || self.agent_config.agent_id != session.agent_id
                {
                    return Err(refused(
                        "session scope changed while acquiring tools".into(),
                    ));
                }
                super::reauthorise_worker_placement_for_turn(&self.state, &mut session)
                    .await
                    .map_err(|error| refused(error.to_string()))?;
                active_attachment = session.active_workspace_attachment_id;
                metadata = session.metadata;
            }
        }

        let attachments = match self.topic_id {
            Some(topic_id) => {
                match load_workspace_attachment_access(
                    &self.state.storage,
                    self.state.operator_policy.as_deref(),
                    topic_id,
                )
                .await
                {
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
            active_attachment,
        );
        apply_worker_placement_permission(&mut policy, &self.agent_config, metadata.as_ref());
        let answers =
            crate::question::SessionAnswers::load(&self.state, self.session_id, self.topic_id)
                .await;
        grant_remembered_locations(&mut policy, &answers, metadata.as_ref(), attachments_known);
        Ok(policy)
    }

    #[cfg(target_os = "linux")]
    async fn verified_worktree(&self) -> std::io::Result<Option<crate::worktree::WorktreeBinding>> {
        let Some(policy) = &self.state.operator_policy else {
            return Ok(None);
        };
        let placement = if self.worker_placement.is_some() {
            self.worker_placement.clone()
        } else if let Some(id) = self.session_id {
            let session = self
                .state
                .storage
                .get_session(id)
                .await
                .map_err(std::io::Error::other)?
                .ok_or_else(|| std::io::Error::other("worktree session is missing"))?;
            policy.database.session_worker_directory(&session)?
        } else {
            None
        };
        let Some(super::WorkerDirectoryAuthority::Worktree { owner, seq }) =
            placement.and_then(|placement| placement.special_authority)
        else {
            return Ok(None);
        };
        let binding = policy
            .database
            .worktree(owner, seq)?
            .ok_or_else(|| std::io::Error::other("worktree grant is missing"))?;
        Ok(Some(binding))
    }

    /// What the turn's commands may reach as the record stands: the one
    /// derivation, made when the turn's dispatcher is built and again after
    /// every change.
    async fn reach(&self) -> Result<swage_sandbox::SandboxConfig, swage_core::SandboxError> {
        let roots = PolicyRoots::from_environment(&self.state.config_root)?;
        let workspace_policy = self.workspace_policy().await?;
        let mut sandbox = build_sandbox_config(
            &self.agent_config,
            Some(&workspace_policy),
            &roots,
            &self.config,
        )?;
        if let Some(path) = self.state.access_gate.operator_directory() {
            if sandbox.working_directory.starts_with(path) {
                return Err(swage_core::SandboxError::Unavailable {
                    message: "the working directory is in protected operator storage".into(),
                });
            }
            sandbox.protected_paths.push(path.to_owned());
        }
        Ok(sandbox)
    }

    /// `reach` as a command is started under it: with the host's git
    /// services attached. The signer is started for this reach, because
    /// what it refuses to run depends on what the sandbox may write.
    async fn policy(
        &self,
        reach: swage_sandbox::SandboxConfig,
    ) -> Result<TurnPolicy, swage_core::SandboxError> {
        let Some(credentials) = &self.credentials else {
            return Ok(TurnPolicy {
                sandbox: reach.clone(),
                reach,
                _signer: None,
            });
        };
        // The operator's commit signing, forwarded to the host: present when
        // the operator signs, as the workspace's git configuration says; a
        // configuration that signs nothing leaves sandboxed git signing
        // nothing.
        let signer = match crate::git_signer::SigningConfig::from_host_git(
            &self.agent_config.working_directory,
        )
        .await
        {
            // What the sandbox may write, so that the host never runs a
            // signing program the sandbox could have replaced.
            Some(signing) => Some(crate::git_signer::SignerServer::start(
                self.state.storage.clone(),
                self.session_id,
                self.turn_id,
                signing.refusing_programs_under(&reach.write_paths),
            )?),
            None => None,
        };
        let mut sandbox = reach.clone();
        credentials.configure(&mut sandbox)?;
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

/// The policy and the sandbox a turn's calls run in, as last derived.
struct Live {
    /// The count of changes this was derived at.
    revision: u64,
    policy: Arc<TurnPolicy>,
    /// The running sandbox, or none where the build is the test harness's
    /// and tools run in the test process.
    sandbox: Option<Arc<dyn Sandbox>>,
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
    shut_down: AtomicBool,
}

#[cfg(target_os = "linux")]
#[derive(Clone)]
pub(crate) struct WorkerPlacement {
    pub(crate) boundary: String,
    request: swage_protocol::sandbox::placement::PlacementRequest,
    client: swage_sandbox::launcher::PlacementClient,
    egress: Option<swage_sandbox::EgressSetup>,
    git: Option<swage_sandbox::launcher::GitBridge>,
}

#[cfg(target_os = "linux")]
impl std::fmt::Debug for WorkerPlacement {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("WorkerPlacement")
            .field("request", &self.request)
            .finish_non_exhaustive()
    }
}

#[cfg(target_os = "linux")]
#[async_trait::async_trait]
impl swage_sandbox::launcher::managed::ProcessPlacement for WorkerPlacement {
    async fn acquire(
        &self,
        program: swage_protocol::sandbox::placement::PlacementWorker,
    ) -> std::io::Result<swage_sandbox::launcher::managed::ManagedProcess> {
        let mut request = self.request.clone();
        request.worker = program;
        self.client
            .acquire_process(&request, self.egress.clone(), self.git.clone())
            .await
    }
}

impl TurnSandbox {
    /// Start the turn's sandbox under the policy the record gives now, or
    /// none where the configuration switches the sandbox off.
    pub(super) async fn start(
        source: PolicySource,
        egress: Option<swage_sandbox::EgressSetup>,
    ) -> Result<Self, swage_core::SandboxError> {
        if let Some(directory) = &source.agent_config.tool_output_directory {
            tokio::fs::create_dir_all(directory)
                .await
                .map_err(|error| swage_core::SandboxError::SpawnFailed {
                    message: format!(
                        "failed to create tool output directory {}: {error}",
                        directory.display()
                    ),
                })?;
        }
        let grants = source.state.sandbox_grants.clone();
        // The session's preset decides with the configuration, for every
        // build a delegated one included: unrestricted runs unsandboxed.
        let requested =
            super::workspace::session_policy(&source.config, &source.state.active_config())
                .requests_sandbox();
        if !requested {
            return Ok(Self {
                source,
                egress,
                grants,
                backend: SandboxBackend::None,
                isolation: ExecutionIsolation::SandboxDisabled,
                runs_tools: false,
                live: None,
                shut_down: AtomicBool::new(false),
            });
        }
        // Read before the record is, so a change made while this derivation
        // reads leaves the turn behind the count and it derives again.
        let revision = grants.revision();
        let reach = source.reach().await?;
        let policy = Arc::new(source.policy(reach).await?);
        let build = build_turn_sandbox(
            &source.state,
            &source.config,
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
                revision,
                policy,
                sandbox: build.sandbox,
            })),
            shut_down: AtomicBool::new(false),
        })
    }

    /// How the turn is isolated, settled when it started and the same for
    /// the whole turn.
    pub(super) fn isolation(&self) -> &ExecutionIsolation {
        &self.isolation
    }

    pub(super) fn backend(&self) -> SandboxBackend {
        self.backend
    }

    /// Whether the turn's tool calls run in a sandbox process, and so
    /// through this.
    pub(super) fn runs_tools(&self) -> bool {
        self.runs_tools
    }

    #[cfg(target_os = "linux")]
    pub(crate) async fn worker_placement(
        &self,
        call: &dyn swage_tool::context::ToolContext,
    ) -> Result<WorkerPlacement, swage_core::SandboxError> {
        let _current = self.current().await?;
        let client = self.source.state.placement_client.clone().ok_or_else(|| {
            swage_core::SandboxError::Unavailable {
                message: "the installation has no placement supervisor".into(),
            }
        })?;
        let mut request = self.placement_request(call).await?;
        let (git_grant, git) = self.attach_git(&mut request, call).await?;
        let recording_turn =
            if git.is_some() || request.network == swage_config::SandboxNetwork::Proxy {
                self.source.turn_id
            } else {
                None
            };
        let boundary =
            serde_json::to_string(&(&request, recording_turn, git_grant)).map_err(|error| {
                swage_core::SandboxError::SpawnFailed {
                    message: error.to_string(),
                }
            })?;
        Ok(WorkerPlacement {
            boundary,
            request,
            client,
            egress: self.egress.clone(),
            git,
        })
    }

    #[cfg(target_os = "linux")]
    pub(crate) async fn acquire_codex_executor(
        &self,
        app_server: Uuid,
        model_can_write: bool,
        call: &dyn swage_tool::context::ToolContext,
    ) -> std::io::Result<(
        swage_sandbox::launcher::managed::ManagedProcess,
        tokio::net::TcpListener,
        watch::Receiver<u64>,
        bool,
    )> {
        use swage_protocol::{
            client::question::LocationAccess, sandbox::placement::PlacementWorker,
        };
        let changes = self.grants.0.subscribe();
        let mut placement = self
            .worker_placement(call)
            .await
            .map_err(std::io::Error::other)?;
        placement.request.worker = PlacementWorker::CodexExecutor { app_server };
        let writable_workspace = model_can_write
            && placement.request.grants.iter().any(|grant| {
                grant.access == LocationAccess::Write
                    && placement.request.working_directory.starts_with(&grant.path)
            });
        if !writable_workspace {
            for grant in &mut placement.request.grants {
                grant.access = LocationAccess::Read;
            }
            placement.request.settings.tool_output_directory = None;
            placement.request.git = None;
            placement.git = None;
        }
        let (process, relay) = placement
            .client
            .acquire_codex_executor(&placement.request, placement.egress, placement.git)
            .await?;
        if changes.has_changed().map_err(std::io::Error::other)? {
            return Err(std::io::Error::other(
                "workspace authority changed during placement",
            ));
        }
        Ok((process, relay, changes, writable_workspace))
    }

    #[cfg(target_os = "linux")]
    async fn attach_git(
        &self,
        request: &mut swage_protocol::sandbox::placement::PlacementRequest,
        call: &dyn swage_tool::context::ToolContext,
    ) -> Result<(Option<Uuid>, Option<swage_sandbox::launcher::GitBridge>), swage_core::SandboxError>
    {
        use swage_protocol::client::question::LocationAccess;
        let (Some(policy), Some(topic)) =
            (&self.source.state.operator_policy, self.source.topic_id)
        else {
            return Ok((None, None));
        };
        if !self.source.config.permission_preset.allows_changes()
            || !request.grants.iter().any(|grant| {
                grant.access == LocationAccess::Write
                    && request.working_directory.starts_with(&grant.path)
            })
        {
            return Ok((None, None));
        }
        let failure = |error: std::io::Error| swage_core::SandboxError::Unavailable {
            message: format!("cannot prepare the authorised Git placement: {error}"),
        };
        let worktree = self.source.verified_worktree().await.map_err(failure)?;
        let (grant, root, repository) = if let Some(binding) = worktree {
            policy
                .database
                .with_writable_workspace_grant(topic, binding.grant, &binding.root, || Ok(()))
                .map_err(failure)?;
            (binding.grant, binding.root, binding.repo)
        } else {
            let Some((grant, root, true)) = policy
                .database
                .workspace_grant_for(topic, &request.working_directory)
                .map_err(failure)?
            else {
                return Ok((None, None));
            };
            (grant, root, request.working_directory.clone())
        };
        let profile = policy
            .store
            .git_profile(&repository)
            .await
            .map_err(failure)?;
        request.git = Some(profile.worker.clone());
        let service = crate::operator_policy::git::GitAdmission {
            policy: policy.clone(),
            storage: self.source.state.storage.clone(),
            session: self
                .source
                .session_id
                .or_else(|| Uuid::parse_str(call.session_id()).ok()),
            turn: self.source.turn_id,
            topic,
            grant,
            root,
        };
        Ok((Some(grant), Some(service.bridge(profile))))
    }

    #[cfg(target_os = "linux")]
    async fn placement_request(
        &self,
        call: &dyn swage_tool::context::ToolContext,
    ) -> Result<swage_protocol::sandbox::placement::PlacementRequest, swage_core::SandboxError>
    {
        use swage_protocol::client::question::LocationAccess;

        let roots = PolicyRoots::from_environment(&self.source.state.config_root)?;
        let mut workspace = self.source.workspace_policy().await?;
        // The context starts with the turn's original roots. Only answers
        // added for this call can extend the policy read from storage now.
        workspace.remembered_locations.extend(
            call.allowed_paths()
                .iter()
                .filter(|path| !self.source.agent_config.allowed_paths.contains(path))
                .map(|path| (path.clone(), LocationAccess::Write))
                .chain(
                    call.read_granted_paths()
                        .iter()
                        .map(|path| (path.clone(), LocationAccess::Read)),
                ),
        );
        let mut request = super::dispatcher::build_tool_placement(
            &self.source.agent_config,
            &workspace,
            &roots,
            &self.source.config,
            self.live.is_some(),
        )?;
        if let Some(binding) = self.source.verified_worktree().await.map_err(|error| {
            swage_core::SandboxError::Unavailable {
                message: error.to_string(),
            }
        })? {
            let write = request.grants.iter().any(|grant| {
                grant.access == LocationAccess::Write
                    && request.working_directory.starts_with(&grant.path)
            });
            let metadata = binding.repo.join(".git");
            if metadata.canonicalize().ok().as_ref() == Some(&metadata) && metadata.is_dir() {
                request
                    .grants
                    .push(swage_protocol::sandbox::placement::PlacementGrant {
                        path: metadata,
                        access: if write {
                            LocationAccess::Write
                        } else {
                            LocationAccess::Read
                        },
                    });
            }
        }
        Ok(request)
    }

    #[cfg(target_os = "linux")]
    pub(crate) async fn execute_placed_tool(
        &self,
        client: &swage_sandbox::launcher::PlacementClient,
        name: &str,
        params: serde_json::Value,
        ctx: &dyn swage_tool::context::ToolContext,
    ) -> Result<serde_json::Value, swage_core::ToolError> {
        use swage_core::ToolError;

        let failure = |message: String| ToolError::ExecutionFailed {
            name: name.into(),
            message,
        };
        let refused = |message| failure(message).before_execution();
        if self.shut_down.load(Ordering::SeqCst) {
            return Err(refused("the turn has shut down".into()));
        }
        let _current = self
            .current()
            .await
            .map_err(|error| refused(error.to_string()))?;
        let mut request = self
            .placement_request(ctx)
            .await
            .map_err(|error| refused(error.to_string()))?;
        let (_, git) = self
            .attach_git(&mut request, ctx)
            .await
            .map_err(|error| refused(error.to_string()))?;
        let timeout = std::time::Duration::from_secs(request.settings.shell_timeout_secs);
        let config = swage_sandbox::SandboxConfig::builder()
            .working_directory("/work")
            .tool_call_timeout(timeout.saturating_add(std::time::Duration::from_secs(30)))
            .build()
            .map_err(|error| refused(error.to_string()))?;
        let mut worker = client
            .acquire_tool(&request, &config, self.egress.clone(), git)
            .await
            .map_err(|error| refused(error.to_string()))?;
        ctx.mark_execution_started();
        let result = worker
            .execute(name, params)
            .await
            .map_err(|error| failure(error.to_string()).execution_uncertain())?;
        if let Err(error) = worker.shutdown().await {
            tracing::warn!(%error, "leased tool worker did not acknowledge shutdown");
        }
        match result.error {
            Some(message) => Err(failure(message)),
            None => Ok(result.output),
        }
    }

    /// The policy the turn's commands run under now, or none where the
    /// sandbox is switched off. A command started outside the turn's own
    /// sandbox process — a Python worker — asks at each start and holds the
    /// answer until it ends.
    pub(crate) async fn policy(&self) -> Result<Option<Arc<TurnPolicy>>, swage_core::SandboxError> {
        Ok(self.current().await?.map(|live| Arc::clone(&live.policy)))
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
            if current.revision == self.grants.revision() {
                return Ok(Some(current));
            }
        }
        let mut current = live.write().await;
        let revision = self.grants.revision();
        if current.revision != revision {
            self.derive_again(&mut current, revision).await?;
        }
        Ok(Some(current.downgrade()))
    }

    /// Bring `current` up to the record at `revision`. A failure leaves it
    /// behind the count, so every later call tries again and is refused
    /// until the derivation succeeds.
    async fn derive_again(
        &self,
        current: &mut Live,
        revision: u64,
    ) -> Result<(), swage_core::SandboxError> {
        if self.shut_down.load(Ordering::SeqCst) {
            return Err(swage_core::SandboxError::Unavailable {
                message: "the turn's sandbox has shut down".into(),
            });
        }
        let reach = self.source.reach().await?;
        if same_reach(&reach, current.policy.reach()) {
            current.revision = revision;
            return Ok(());
        }
        let policy = Arc::new(self.source.policy(reach).await?);
        let build = build_turn_sandbox(
            &self.source.state,
            &self.source.config,
            policy.sandbox(),
            self.egress.clone(),
        )
        .await?;
        let refused = if build.backend != self.backend {
            Some(format!(
                "the turn's sandbox could not be started again as it was ({:?}, now {:?}), \
                 and a turn keeps the isolation it started at",
                self.backend, build.backend
            ))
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
        let (entity_kind, entity_id) = match (self.source.turn_id, self.source.session_id) {
            (Some(turn_id), _) => ("turn", turn_id.to_string()),
            (None, Some(session_id)) => ("session", session_id.to_string()),
            // A dispatcher built for no turn and no session: the gateway's
            // own.
            (None, None) => ("gateway", "sandbox".to_owned()),
        };
        self.source
            .state
            .storage
            .create_audit_event(swage_storage::NewAuditEvent {
                id: format!("sandbox-policy-changed-{}", Uuid::new_v4()),
                session_id: self.source.session_id,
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

    async fn execute_tool(
        &self,
        tool_name: &str,
        params: serde_json::Value,
    ) -> Result<swage_sandbox::ToolCallResult, swage_core::SandboxError> {
        if self.shut_down.load(Ordering::SeqCst) {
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
        sandbox.execute_tool(tool_name, params).await
    }

    async fn shutdown(&self) -> Result<(), swage_core::SandboxError> {
        self.shut_down.store(true, Ordering::SeqCst);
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
    use super::super::{GatewayDispatcherRequest, build_gateway_dispatcher};
    use super::*;
    use crate::service::{CreateWorkspaceAttachmentRequest, WorkspaceAttachmentService};
    use crate::turn::tests::{MockProvider, SandboxedFileTool, sandboxed_turn_config};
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
                    is_trusted: true,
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
                worker_placement: None,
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
                worker_placement: None,
                state: state.clone(),
                config,
                agent_config,
                session_metadata: None,
                topic_id: Some(topic_id),
                active_workspace_attachment_id: None,
                session_id: Some(session.id),
                turn_id: Some(turn.id),
                credentials: Some(credentials),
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
            })
            .await
            .unwrap();
        crate::question::remember_answer(&state, &approval, AnswerScope::Session)
            .await
            .unwrap();
        let allowed = sandbox.policy().await.unwrap().unwrap();
        assert!(reaches(&allowed), "{:?}", allowed.reach());
        assert!(!allowed.reach().write_paths.contains(&reference));

        // Forgotten, it leaves the turn's next command.
        let kept = state.storage.every_remembered_answer().await.unwrap();
        crate::question::forget_remembered_answer(
            axum::extract::State(state.clone()),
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
                    worker_placement: None,
                    state: state.clone(),
                    config,
                    agent_config,
                    session_metadata: None,
                    topic_id: Some(topic_id),
                    active_workspace_attachment_id: None,
                    session_id: None,
                    turn_id: None,
                    credentials: Some(credentials),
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
                worker_placement: None,
                state: state.clone(),
                config,
                agent_config,
                session_metadata: None,
                topic_id: Some(topic_id),
                active_workspace_attachment_id: None,
                session_id: None,
                turn_id: None,
                credentials: Some(credentials),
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
