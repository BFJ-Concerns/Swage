//! A turn's sandbox policy, kept current with the record between tool calls.
//!
//! What a turn's commands may reach is derived in one place,
//! [`PolicySource::reach`], from what the record holds when it is called. A
//! turn derives it when its dispatcher is built and again at the first tool
//! call after [`SandboxGrants::changed`] — never during a call — so at every
//! call the turn's sandbox is the one a turn starting at that moment would be
//! given. It derives again as well where a path the policy opens has come to
//! lead somewhere else, which no change to the record tells of. Where the
//! derivation comes out different, [`TurnSandbox`] starts a sandbox under the
//! new policy, records the change as a `sandbox_policy_changed` audit event
//! on the turn, puts the new sandbox in the old one's place and shuts the old
//! one down; a Python worker, started per call, takes the policy as it stands
//! at its call.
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
//!   (`WorkspaceAttachmentService::change_workspace`).
//!
//! A turn keeps the isolation it started at. A derivation that would move it
//! to another — a sandbox that can no longer start where degraded execution
//! is permitted — fails the call instead, and so does a derivation that
//! fails: the call is refused, never run under a policy the record no longer
//! gives.

use crate::tool::workspace::{led_elsewhere, led_elsewhere_under};
use tokio::sync::{RwLock, RwLockReadGuard, watch};
use tokio_util::sync::{CancellationToken, DropGuard};

use super::dispatcher::{
    PolicyRoots, SandboxBackend, apply_worker_placement_permission,
    build_sandbox_config_with_placement, build_turn_sandbox, grant_remembered_locations,
};
use super::{
    AgentConfig, AppState, Arc, ExecutionIsolation, Sandbox, TrustedWorkspacePolicy, Uuid,
    load_workspace_attachment_access,
};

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
    pub(super) credentials: Arc<crate::git_credential::CredentialServer>,
}

impl PolicySource {
    /// The locations the record grants the turn now, with the access each
    /// is granted for. Every grant a sandboxed command is to see joins the
    /// policy here.
    async fn workspace_policy(&self) -> TrustedWorkspacePolicy {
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
        let placement_stands = self.placement_stands().await;
        apply_worker_placement_permission(
            &mut policy,
            &self.agent_config,
            self.session_metadata.as_ref(),
        );
        if !placement_stands {
            policy.active_workspace = None;
        }
        // The attachments were looked at as they were read; a placed worker's
        // directory is the one its session recorded.
        policy.active_workspace.take_if(|grant| {
            let place = led_elsewhere_under(&self.state.config_root, &grant.path);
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
        policy
    }

    /// Whether a placed worker still has the directory it was placed in, as
    /// a file tool asks at each of its calls. True of a turn that was not
    /// placed, and of one with no session to read the placement from.
    async fn placement_stands(&self) -> bool {
        let Some(session_id) = self
            .session_id
            .filter(|_| super::worker_placement_metadata_present(self.session_metadata.as_ref()))
        else {
            return true;
        };
        let session = match self.state.storage.get_session(session_id).await {
            Ok(Some(session)) => session,
            Ok(None) => return true,
            Err(error) => {
                tracing::warn!(%session_id, %error, "cannot read the session a worker's placement is recorded in");
                return false;
            }
        };
        match super::reauthorise_session_worker_placement(&self.state, &session).await {
            Ok(_) => true,
            Err(error) => {
                tracing::info!(%session_id, %error, "the worker no longer has the folder it was placed in");
                false
            }
        }
    }

    /// What the turn's commands may reach as the record stands: the one
    /// derivation, made when the turn's dispatcher is built and again after
    /// every change.
    async fn derive(&self) -> Result<Derived, swage_core::SandboxError> {
        let roots = PolicyRoots::from_environment(&self.state.config_root)?;
        let placement = self.state.provider_call_placement_file.as_deref();
        let workspace_policy = self.workspace_policy().await;
        let mut policy = build_sandbox_config_with_placement(
            &self.agent_config,
            Some(&workspace_policy),
            &roots,
            &self.config,
            placement,
        )?;
        for path in self.skill_files.read_roots(&self.state.config_root) {
            if !policy.read_only_paths.contains(&path) {
                policy.read_only_paths.push(path);
            }
        }
        // The gateway takes a request from its own machine as the person's.
        policy.refused_ports.extend(self.state.gateway_port);
        Ok(Derived {
            places: places_told_by(&policy, &workspace_policy.read_only_limits),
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
        self.credentials.configure(&mut sandbox)?;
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

/// One derivation from the record.
struct Derived {
    reach: swage_sandbox::SandboxConfig,
    places: Vec<Place>,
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
}

#[async_trait::async_trait]
impl GrantedReach for TurnSandbox {
    /// Derived afresh, not read from the turn's own sandbox: a program that
    /// confines itself is told where that sandbox is switched off too, and
    /// without waiting for a call that is running in it.
    async fn reach(&self) -> Result<swage_sandbox::SandboxConfig, swage_core::SandboxError> {
        Ok(self.source.derive().await?.reach)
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

/// The policy and the sandbox a turn's calls run in, as last derived.
struct Live {
    /// The paths the policy rests on, as they led when it was derived
    /// ([`places_told_by`]).
    places: Vec<Place>,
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
    /// Whether every path the policy rests on still leads where it did, and
    /// the listed folders hold the sockets they held. Nothing tells of a
    /// folder replaced by a link, and a process started under the policy
    /// would be given wherever the link leads; nor of a service that starts
    /// to listen, or starts again, in a folder a command sees nothing but
    /// the sockets of.
    fn is_where_it_was(&self) -> bool {
        self.places
            .iter()
            .all(|place| led_elsewhere(&place.path) == place.led_to)
            && self.shown_sockets == swage_sandbox::reopened_sockets(self.policy.sandbox())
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
        let ended = CancellationToken::new();
        // The session's preset decides with the configuration, for every
        // build a delegated one included: unrestricted runs unsandboxed.
        let requested = super::workspace::session_policy(&source.config, &source.state.config)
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
                _ended_on_drop: ended.clone().drop_guard(),
                ended,
            });
        }
        // Read before the record is, so a change made while this derivation
        // reads leaves the turn behind the count and it derives again.
        let revision = grants.revision();
        let Derived { reach, places } = source.derive().await?;
        let policy = Arc::new(source.policy(reach).await?);
        let shown_sockets = swage_sandbox::reopened_sockets(policy.sandbox());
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
                places,
                shown_sockets,
                revision,
                policy,
                sandbox: build.sandbox,
            })),
            _ended_on_drop: ended.clone().drop_guard(),
            ended,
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

    /// Cancelled when the turn ends.
    pub(super) fn ended(&self) -> &CancellationToken {
        &self.ended
    }

    /// Whether a command is kept from the local sockets the policy does not
    /// name: by the kernel, or by the mounts of a sandbox that has them.
    pub(crate) fn refuses_sockets(&self) -> bool {
        self.live.is_some()
            && (self.backend == SandboxBackend::Bubblewrap
                || swage_sandbox::KernelRefusals::here().socket_paths)
    }

    /// The hosts the recording proxy has turned the turn's commands away
    /// from since `since`, each with what it told the program. Where the
    /// record cannot be read there is nothing to tell.
    pub(crate) async fn hosts_refused_since(
        &self,
        since: chrono::DateTime<chrono::Utc>,
    ) -> Vec<(String, String)> {
        let (Some(_), Some(turn_id)) = (&self.egress, self.source.turn_id) else {
            return Vec::new();
        };
        crate::egress::hosts_refused_since(self.source.state.storage.as_ref(), turn_id, since).await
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

    /// Bring `current` up to the record at `revision`. A failure leaves it
    /// behind the count, so every later call tries again and is refused
    /// until the derivation succeeds.
    async fn derive_again(
        &self,
        current: &mut Live,
        revision: u64,
    ) -> Result<(), swage_core::SandboxError> {
        if self.ended.is_cancelled() {
            return Err(swage_core::SandboxError::Unavailable {
                message: "the turn's sandbox has shut down".into(),
            });
        }
        let Derived { reach, places } = self.source.derive().await?;
        let same_reach = same_reach(&reach, current.policy.reach());
        let policy = if same_reach {
            Arc::clone(&current.policy)
        } else {
            Arc::new(self.source.policy(reach).await?)
        };
        let shown_sockets = swage_sandbox::reopened_sockets(policy.sandbox());
        if same_reach && shown_sockets == current.shown_sockets {
            current.places = places;
            current.revision = revision;
            return Ok(());
        }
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
        current.shown_sockets = shown_sockets;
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

    async fn execute_tool_with_stop(
        &self,
        tool_name: &str,
        params: serde_json::Value,
        stop: Option<&swage_tool::call_stop::CallStop>,
    ) -> Result<swage_sandbox::ToolCallResult, swage_core::SandboxError> {
        if self.ended.is_cancelled() {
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
            .execute_tool_with_stop(tool_name, params, stop)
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
    use super::super::{GatewayDispatcherRequest, build_gateway_dispatcher};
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
        use swage_protocol::client::permission::PermissionPreset;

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
            state,
            config,
            credentials,
            agent_config: AgentConfig::new("worker").with_tool_root(
                root.path(),
                vec![root.path().to_owned()],
                crate::turn::ToolRootSource::ManagedScratch,
            ),
            skill_files: Default::default(),
            session_metadata: None,
            topic_id: None,
            active_workspace_attachment_id: None,
            session_id: None,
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
        source.config.permission_preset = PermissionPreset::Workspace;
        let error = source.derive().await.err().expect("a second name");
        assert!(error.to_string().contains("has another name"), "{error}");
        std::fs::remove_file(alias).unwrap();

        for preset in [PermissionPreset::ReadOnly, PermissionPreset::Workspace] {
            source.config.permission_preset = preset;
            let policy = source.derive().await.unwrap().reach;
            assert!(policy.read_only_paths.contains(&path), "{preset:?}");
            assert_eq!(
                policy.working_directory_is_writable(),
                preset.allows_changes()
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
        let config = sandboxed_turn_config();
        let (state, topic_id) = sandboxed_gateway(&root, config.clone(), vec![]).await;
        attach_working_folder(&state, topic_id, &folder, &["read", "write"]).await;
        let source = PolicySource {
            credentials: crate::git_credential::CredentialServer::start(
                state.storage.clone(),
                None,
                None,
                Some(state.config_root.clone()),
            )
            .unwrap(),
            state,
            config,
            agent_config: AgentConfig::new("gateway").with_workspace(&folder, vec![folder.clone()]),
            skill_files: Default::default(),
            session_metadata: None,
            topic_id: Some(topic_id),
            active_workspace_attachment_id: None,
            session_id: None,
            turn_id: None,
        };
        let sandbox = TurnSandbox::start(source, None).await.unwrap();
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
        let config = sandboxed_turn_config();
        let (state, topic_id) = sandboxed_gateway(&root, config.clone(), vec![]).await;
        attach_working_folder(&state, topic_id, &project, &["read", "write"]).await;
        let attachments = WorkspaceAttachmentService::from_state(state.clone());
        let attached = attachments
            .attach_workspace(
                topic_id,
                CreateWorkspaceAttachmentRequest {
                    path: reference.to_string_lossy().into_owned(),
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
        let source = PolicySource {
            credentials: crate::git_credential::CredentialServer::start(
                state.storage.clone(),
                None,
                None,
                Some(state.config_root.clone()),
            )
            .unwrap(),
            state,
            config,
            agent_config: AgentConfig::new("gateway")
                .with_workspace(&project, vec![project.clone()]),
            skill_files: Default::default(),
            session_metadata: None,
            topic_id: Some(topic_id),
            active_workspace_attachment_id: None,
            session_id: None,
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
            state,
            config,
            agent_config: AgentConfig::new("worker")
                .with_workspace(&worktree, vec![worktree.clone()]),
            skill_files: Default::default(),
            session_metadata: Some(serde_json::json!({
                crate::turn::WORKER_PLACEMENT_CWD_METADATA_KEY: worktree,
                crate::turn::WORKER_PLACEMENT_CAN_WRITE_METADATA_KEY: true,
            })),
            topic_id: Some(topic_id),
            active_workspace_attachment_id: None,
            session_id: None,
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
                skill_files: Default::default(),
                state: state.clone(),
                config,
                agent_config,
                session_metadata: None,
                topic_id: Some(topic_id),
                active_workspace_attachment_id: None,
                session_id: Some(session.id),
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
        crate::question::remember_answer(&state, &approval, AnswerScope::Session, &[])
            .await
            .unwrap();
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
                    skill_files: Default::default(),
                    state: state.clone(),
                    config,
                    agent_config,
                    session_metadata: None,
                    topic_id: Some(topic_id),
                    active_workspace_attachment_id: None,
                    session_id: None,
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

    /// A worker placed in a folder, which `allowed` gives it as the person's
    /// answer where nothing else does, and what its turn runs its file tools
    /// and commands with.
    async fn placed_worker(
        state: &AppState,
        topic_id: Uuid,
        folder: &std::path::Path,
        allowed: Option<swage_protocol::client::question::LocationAccess>,
    ) -> (
        TurnSandbox,
        crate::tool_executor::GatewayExecutionStrategy,
        swage_tool::context::MockToolContext,
    ) {
        use crate::turn::{
            ToolRootSource, WORKER_PLACEMENT_AUTHORITY_CONTEXT_METADATA_KEY,
            WORKER_PLACEMENT_AUTHORITY_PATH_METADATA_KEY, WORKER_PLACEMENT_CAN_WRITE_METADATA_KEY,
            WORKER_PLACEMENT_CWD_METADATA_KEY,
        };
        let mut session = state
            .storage
            .create_session(swage_storage::NewSession {
                metadata: Some(serde_json::json!({
                    WORKER_PLACEMENT_CWD_METADATA_KEY: folder,
                    WORKER_PLACEMENT_CAN_WRITE_METADATA_KEY: false,
                    WORKER_PLACEMENT_AUTHORITY_PATH_METADATA_KEY: folder,
                    WORKER_PLACEMENT_AUTHORITY_CONTEXT_METADATA_KEY: Uuid::new_v4(),
                })),
                ..swage_storage::fixtures::new_session(topic_id)
            })
            .await
            .unwrap();
        if let Some(access) = allowed {
            crate::turn::test_support::remember_for_test(
                state,
                crate::turn::test_support::location_question(folder, access),
                swage_protocol::client::question::RememberedFor::Session {
                    session_id: session.id,
                },
            )
            .await;
        }
        crate::turn::reauthorise_worker_placement_for_turn(state, &mut session)
            .await
            .unwrap();
        let mut agent_config = AgentConfig::new("worker").with_tool_root(
            folder,
            vec![folder.to_owned()],
            ToolRootSource::WorkerPlacement,
        );
        agent_config.withdrawable_paths = vec![folder.to_owned()];
        let mut ctx = swage_tool::context::MockToolContext::new("worker", session.id.to_string());
        ctx.working_directory = folder.to_owned();
        ctx.allowed_paths = agent_config.standing_paths();
        let (ws_tx, _) = tokio::sync::mpsc::unbounded_channel();
        let strategy = crate::tool_executor::GatewayExecutionStrategy::new(
            None,
            ws_tx,
            None,
            Arc::new(crate::secret::SecretManager::new(state.storage.clone())),
            state.storage.clone(),
            Some(state.clone()),
        )
        .with_working_folder_from(agent_config.working_directory_source);
        let credentials = crate::git_credential::CredentialServer::start(
            state.storage.clone(),
            None,
            None,
            Some(folder.to_owned()),
        )
        .unwrap();
        let sandbox = TurnSandbox::start(
            PolicySource {
                skill_files: Default::default(),
                state: state.clone(),
                config: sandboxed_turn_config(),
                agent_config,
                session_metadata: session.metadata,
                topic_id: Some(topic_id),
                active_workspace_attachment_id: None,
                session_id: Some(session.id),
                turn_id: None,
                credentials,
            },
            None,
        )
        .await
        .unwrap();
        (sandbox, strategy, ctx)
    }

    /// A worker placed in a folder loses it when the person takes it away
    /// while the worker's turn runs, for its file tools and its commands
    /// alike.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_placed_workers_folder_is_closed_to_it_when_the_person_takes_it_away() {
        use swage_protocol::client::topic::UpdateWorkspaceTrustRequest;
        use swage_tool::dispatch::ToolExecutionStrategy;

        let fixture = tempfile::tempdir().unwrap();
        let folder = fixture.path().canonicalize().unwrap().join("folder");
        std::fs::create_dir(&folder).unwrap();
        let (state, topic_id) =
            sandboxed_gateway(fixture.path(), sandboxed_turn_config(), Vec::new()).await;
        attach_working_folder(&state, topic_id, &folder, &["read", "write"]).await;
        let (sandbox, strategy, ctx) = placed_worker(&state, topic_id, &folder, None).await;
        let write = async |name: &str| {
            strategy
                .execute(
                    &crate::tool::file_write::FileWriteTool,
                    "file_write",
                    &serde_json::json!({ "path": folder.join(name), "content": "words" }),
                    &ctx,
                )
                .await
        };
        write("before.txt")
            .await
            .expect("the folder is the worker's");
        assert!(sandbox.policy().await.unwrap().is_some());

        let attachments = WorkspaceAttachmentService::from_state(state.clone());
        let attached = attachments
            .list_workspaces(topic_id)
            .await
            .unwrap()
            .workspaces
            .remove(0);
        attachments
            .set_trust(
                topic_id,
                attached.id,
                UpdateWorkspaceTrustRequest { is_trusted: false },
            )
            .await
            .unwrap();

        let refused = write("after.txt").await;
        assert!(refused.is_err(), "{refused:?}");
        assert!(!folder.join("after.txt").exists());
        assert!(
            sandbox.policy().await.is_err(),
            "the next command still ran in the folder"
        );
        sandbox.shutdown().await.unwrap();
    }

    /// A worker placed where the person allowed only reading reads there
    /// with its file tools and writes nothing.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_worker_placed_where_it_may_only_read_writes_nothing_there() {
        use swage_protocol::client::question::LocationAccess;
        use swage_tool::dispatch::ToolExecutionStrategy;

        let fixture = tempfile::tempdir().unwrap();
        let folder = fixture.path().canonicalize().unwrap().join("folder");
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(folder.join("notes.txt"), "to be read").unwrap();
        let (state, topic_id) =
            sandboxed_gateway(fixture.path(), sandboxed_turn_config(), Vec::new()).await;
        let (sandbox, strategy, ctx) =
            placed_worker(&state, topic_id, &folder, Some(LocationAccess::Read)).await;

        let read = strategy
            .execute(
                &crate::tool::file_read::FileReadTool {
                    max_output_bytes: 1_000,
                },
                "file_read",
                &serde_json::json!({ "path": folder.join("notes.txt") }),
                &ctx,
            )
            .await
            .expect("the worker may read there");
        assert_eq!(read["output"], "to be read");
        let refused = strategy
            .execute(
                &crate::tool::file_write::FileWriteTool,
                "file_write",
                &serde_json::json!({ "path": folder.join("notes.txt"), "content": "changed" }),
                &ctx,
            )
            .await;
        assert!(refused.is_err(), "{refused:?}");
        assert_eq!(
            std::fs::read_to_string(folder.join("notes.txt")).unwrap(),
            "to be read"
        );
        sandbox.shutdown().await.unwrap();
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
                skill_files: Default::default(),
                state: state.clone(),
                config,
                agent_config,
                session_metadata: None,
                topic_id: Some(topic_id),
                active_workspace_attachment_id: None,
                session_id: None,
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
