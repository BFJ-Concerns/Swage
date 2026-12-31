use swage_protocol::client::question::LocationAccess;
use swage_protocol::plugin::ConversationPosition;
use swage_tool::filesystem_authority::{FilesystemAuthority, LocationDecision};
use swage_tool::tool::Audience;

use super::access::JudgeSlot;
use super::sandbox_policy::{DelegatedTurn, PolicySource, TurnSandbox};
use super::{
    AgentConfig, AppState, Arc, GatewayExecutionStrategy, LeakDetector, Mutex, Path, PathBuf,
    RateLimitConfig, RateLimiter, Sandbox, SandboxedExecutor, ServerEvent, Tool, ToolDispatcher,
    TrustedWorkspacePath, TrustedWorkspacePolicy, TurnAccess, Uuid,
    build_gateway_advertisement_filter, build_permission_config, mpsc,
    worker_placement_metadata_present,
};
use swage_provider::attribution::CompletionAttribution;

pub(super) type GatewayToolAdvertisementFilter = dyn Fn(&dyn Tool) -> bool + Send + Sync;
pub(crate) fn build_approval_registrar(
    approval_channels: Arc<
        std::sync::Mutex<std::collections::HashMap<Uuid, crate::state::ApprovalWaiter>>,
    >,
) -> swage_agent::ApprovalChannelRegistrar {
    Arc::new(move |approval_id, sender| {
        let channels = Arc::clone(&approval_channels);
        let registration = swage_agent::approval::ApprovalChannelRegistration::new(move || {
            channels
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&approval_id);
        });
        let waiter = crate::state::ApprovalWaiter {
            sender: Some(sender),
            login_marks: Arc::clone(&registration.login_marks),
        };
        approval_channels
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(approval_id, waiter);
        registration
    })
}

pub(crate) struct SandboxGuard {
    sandbox: Arc<dyn Sandbox>,
    shutdown_complete: Mutex<bool>,
}

impl SandboxGuard {
    pub(super) fn new(sandbox: Arc<dyn Sandbox>) -> Self {
        Self {
            sandbox,
            shutdown_complete: Mutex::new(false),
        }
    }

    pub(crate) async fn shutdown(&self) -> Result<(), swage_core::SandboxError> {
        let mut shutdown_complete = self.shutdown_complete.lock().await;
        if *shutdown_complete {
            return Ok(());
        }
        self.sandbox.shutdown().await?;
        *shutdown_complete = true;
        Ok(())
    }
}

impl Drop for SandboxGuard {
    fn drop(&mut self) {
        if !*self.shutdown_complete.get_mut() {
            tracing::warn!("sandbox guard dropped without explicit async shutdown");
        }
    }
}

pub(crate) async fn shutdown_sandbox_guard(guard: &Option<SandboxGuard>, context: &'static str) {
    if let Some(guard) = guard
        && let Err(error) = guard.shutdown().await
    {
        tracing::warn!(error = %error, "{context}");
    }
}

pub(crate) struct GatewayDispatcherBuild {
    pub(crate) rule_sources: Arc<super::ToolRuleSources>,
    pub(super) ssh: Option<SandboxedSsh>,
    pub(crate) dispatcher: ToolDispatcher,
    pub(crate) sandbox_guard: Option<SandboxGuard>,
    pub(crate) isolation: ExecutionIsolation,
    /// What the session's commands may reach on this machine, or none where
    /// a remote device runs them.
    pub(super) reach: Option<Arc<dyn super::GrantedReach>>,
    /// What the turn may use, for the work it hands on.
    pub(crate) access: Arc<TurnAccess>,
    pub(crate) delegated_tools: Option<DelegatedTools>,
    /// The skill folders the build's calls and sandbox may read, which a
    /// caller that resolves the session's active skills after the build
    /// sets through [`GatewayDispatcherBuild::set_active_skills`].
    skill_files: crate::skill::TurnSkillFiles,
}

impl GatewayDispatcherBuild {
    /// Open the folders of `skills` to the build's calls, and to its
    /// sandbox from the next derivation of what it may reach.
    pub(crate) fn set_active_skills(
        &self,
        state: &AppState,
        skills: &[swage_context::skills::ActiveSkill],
    ) {
        if self.skill_files.set_active(skills) {
            state.sandbox_grants.changed();
        }
    }
}

/// Whether a turn's tools run sandboxed, unsandboxed because the
/// configuration switched the sandbox off, or without the isolation a sandbox
/// meant to run would have given, for a stated reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ExecutionIsolation {
    Isolated,
    SandboxDisabled,
    Degraded { reason: String },
}

/// The turn-row record of an isolation.
pub(crate) fn turn_isolation(isolation: &ExecutionIsolation) -> swage_storage::TurnIsolation {
    match isolation {
        ExecutionIsolation::Isolated => swage_storage::TurnIsolation::Isolated,
        ExecutionIsolation::SandboxDisabled => swage_storage::TurnIsolation::SandboxDisabled,
        ExecutionIsolation::Degraded { reason } => swage_storage::TurnIsolation::Degraded {
            reason: reason.clone(),
        },
    }
}

/// Record on the turn row the boundary its dispatcher settled at — the
/// statement every later reader of the turn consults, whatever the kind.
pub(crate) async fn record_turn_isolation(
    state: &AppState,
    isolation: &ExecutionIsolation,
    turn_id: Uuid,
) -> Result<(), swage_core::GatewayError> {
    state
        .storage
        .record_turn_isolation(turn_id, &turn_isolation(isolation))
        .await?;
    Ok(())
}

#[derive(Clone)]
pub(crate) struct SessionToolSurface {
    /// The place a one-time answer opens for this turn, including when
    /// sandbox setup has to be retried.
    pub(super) resumed: Option<super::access::Taken>,
    judge: Option<Arc<JudgeSlot>>,
    pub(super) skill_files: crate::skill::TurnSkillFiles,
    pub(super) registry: Arc<swage_tool::registry::ToolRegistry>,
    pub(super) device: Option<crate::device::RegisteredDevice>,
    base_registry: Arc<swage_tool::registry::ToolRegistry>,
}

pub(super) async fn session_tool_surface(
    state: &AppState,
    config: &swage_config::ResolvedConfig,
    agent_id: &str,
    audience: Audience,
    session_metadata: Option<&serde_json::Value>,
    topic_id: Option<Uuid>,
    attribution: Option<CompletionAttribution>,
    conversation_position: Option<ConversationPosition>,
    remembered_answers: &crate::question::SessionAnswers,
    browser: Option<Arc<crate::browser::BrowserTurn>>,
    judge: Option<Arc<JudgeSlot>>,
) -> SessionToolSurface {
    let device = crate::device::resolve_device(state, session_metadata).await;
    let active = state.active_config();
    let runs_here = runs_here(device.as_ref());
    // The session identifies an admitted worker. Neither an agent definition
    // nor a tool grant gives a session a place on the board.
    let board_member = match &attribution {
        Some(owner) if super::agent_call_scope(session_metadata).is_some() => {
            match crate::workflow::board_worker(state, owner.session_id).await {
                Ok(worker) => worker.is_some(),
                Err(error) => {
                    tracing::warn!(%error, "cannot determine board membership for tool offers");
                    false
                }
            }
        }
        _ => false,
    };
    let mut base_registry = scoped_builtin_registry(
        state.active_tool_dispatcher().registry(),
        &active.runtime.tools,
        config,
        runs_here,
        browser,
        board_member,
    );
    let permissions = build_permission_config(
        config,
        &active,
        remembered_answers,
        &base_registry,
        &state.tool_names(),
    );
    // An agent this one hands work to starts from the same tools.
    if runs_here {
        base_registry = base_registry.working_here();
    }
    let base_registry = Arc::new(base_registry);
    let mut registry = base_registry.for_agent(agent_id, audience);
    // A gateway isolate cannot implement a tool forwarded to a paired device.
    if runs_here {
        state
            .plugins
            .register_scoped_tools(
                &mut registry,
                state.storage.as_ref(),
                &config.experimentation,
                topic_id,
                attribution,
                conversation_position,
                |name| tool_permission_offers(&permissions, name),
            )
            .await;
    }
    SessionToolSurface {
        resumed: None,
        judge,
        skill_files: Default::default(),
        registry: Arc::new(registry),
        device,
        base_registry,
    }
}

/// The shells that only look which the agent has no use for, since it has one
/// that does more and waits for nobody. Where that one does wait, looking is
/// worth having without a question.
fn shells_with_no_use(
    registry: &swage_tool::registry::ToolRegistry,
    permissions: &swage_tool::permission::PermissionConfig,
    policy: swage_tool::session_policy::TurnCallPolicy,
    filter: Option<&GatewayToolAdvertisementFilter>,
) -> impl Iterator<Item = &'static str> + use<> {
    use swage_tool::permission::{LISTING_SHELL, PermissionCheckResult, READ_ONLY_SHELL};
    let waits_for_nobody = |name| {
        registry.is_listed(name)
            && registry.get(name).is_some_and(|tool| {
                filter.is_none_or(|available| available(tool.as_ref()))
                    && matches!(
                        policy.session.check_call(
                            permissions,
                            tool.as_ref(),
                            &serde_json::json!({"command":"ls"}),
                            policy.sandboxed,
                            |_| false
                        ),
                        Ok(PermissionCheckResult::Allowed)
                    )
            })
    };
    let changes = waits_for_nobody("shell");
    let reads = changes || waits_for_nobody(READ_ONLY_SHELL);
    [(changes, READ_ONLY_SHELL), (reads, LISTING_SHELL)]
        .into_iter()
        .filter_map(|(no_use, shell)| no_use.then_some(shell))
}

pub(crate) struct GatewayDispatcherRequest<'a> {
    pub(crate) admission: Option<Arc<crate::session_authority::Admission>>,
    pub(crate) tool_surface: Option<SessionToolSurface>,
    pub(crate) browser: Option<Arc<crate::browser::BrowserTurn>>,
    pub(crate) config: &'a swage_config::ResolvedConfig,
    pub(crate) agent_config: &'a AgentConfig,
    pub(crate) session_metadata: Option<&'a serde_json::Value>,
    pub(crate) topic_id: Option<Uuid>,
    pub(crate) active_workspace_attachment_id: Option<Uuid>,
    pub(crate) ws_tx: mpsc::UnboundedSender<ServerEvent>,
    pub(crate) session_id: Option<Uuid>,
    /// Whose answers the work has, where `session_id` does not say
    /// ([`TurnAccess::place`]).
    pub(crate) place: Option<&'a swage_protocol::client::question::QuestionPlace>,
    pub(crate) turn_id: Option<Uuid>,
    /// The hook over the model's tool calls the turn's revision attaches at
    /// `tool_call`, resolved by the turn from the revision it took at its
    /// start; none when the revision attaches nothing there.
    pub(crate) call_hook: Option<Arc<dyn swage_tool::dispatch::ToolCallHook>>,
    /// Where the conversation stands for the plugin tools of a surface this
    /// build assembles itself. A `tool_surface` passed in was bound with its
    /// own position, so this applies only when that field is `None`.
    pub(crate) conversation_position: Option<ConversationPosition>,
    /// The limits the work came with, as the turn's configuration took them
    /// up (`Limits::hold`). None where a person asked for the work.
    pub(crate) handed_on: Option<super::HandedOn>,
}

pub(super) struct TurnSandboxBuild {
    pub(super) sandbox: Option<Arc<dyn Sandbox>>,
    pub(super) isolation: ExecutionIsolation,
    pub(super) backend: SandboxBackend,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SandboxBackend {
    None,
    Bubblewrap,
    Fallback,
    TestHarness,
}

/// On a machine that cannot sandbox, a turn runs without the sandbox only
/// where the configuration permits it; otherwise it is refused with what
/// stops the sandbox here, which is what a person must act on.
fn require_degraded_execution_opt_in(
    config: &swage_config::ResolvedConfig,
    host_problem: &str,
) -> Result<(), swage_core::SandboxError> {
    if config.sandbox.allow_degraded_execution {
        Ok(())
    } else {
        Err(swage_core::SandboxError::Unavailable {
            message: host_problem.to_owned(),
        })
    }
}

pub(super) fn sandbox_path(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

/// The operator's home, the gateway's data root and the variables that move
/// places out of the home, as the policy needs them: the private paths to
/// mask and the shared caches to open hang off all three.
pub(crate) struct PolicyRoots {
    pub(crate) home: PathBuf,
    pub(crate) data_root: PathBuf,
    /// The gateway's values of [`LOCATION_VARIABLES`], absolute paths only.
    pub(crate) environment: LocationEnvironment,
}

/// The variables in the gateway's environment that move a cache, a
/// credential store, the temporary directory or the runtime directory
/// away from its place in the home.
const LOCATION_VARIABLES: &[&str] = &[
    "XDG_CACHE_HOME",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_RUNTIME_DIR",
    "TMPDIR",
    "CARGO_HOME",
    "GOPATH",
    "GOMODCACHE",
    "GOCACHE",
    "UV_CACHE_DIR",
    "npm_config_cache",
    "NPM_CONFIG_CACHE",
    "npm_config_userconfig",
    "NPM_CONFIG_USERCONFIG",
    "GNUPGHOME",
    "AWS_SHARED_CREDENTIALS_FILE",
    "AWS_CONFIG_FILE",
    "AZURE_CONFIG_DIR",
    "CLOUDSDK_CONFIG",
    "KUBECONFIG",
    "GH_CONFIG_DIR",
    "DOCKER_CONFIG",
    "PASSWORD_STORE_DIR",
];

/// Of [`LOCATION_VARIABLES`], those that hold a list of paths, as `PATH`
/// does, rather than one path.
const PATH_LIST_VARIABLES: &[&str] = &["GOPATH", "KUBECONFIG"];

/// The paths each location variable names in the gateway's environment.
/// A relative path names no place a mount can, so it is left out.
#[derive(Debug, Clone, Default)]
pub(crate) struct LocationEnvironment(std::collections::BTreeMap<&'static str, Vec<PathBuf>>);

impl LocationEnvironment {
    fn from_process() -> Self {
        Self(
            LOCATION_VARIABLES
                .iter()
                .filter_map(|variable| {
                    let value = std::env::var_os(variable)?;
                    let paths: Vec<PathBuf> = if PATH_LIST_VARIABLES.contains(variable) {
                        std::env::split_paths(&value).collect()
                    } else {
                        vec![PathBuf::from(value)]
                    };
                    let paths: Vec<PathBuf> = paths
                        .into_iter()
                        .filter(|path| path.is_absolute())
                        .collect();
                    (!paths.is_empty()).then_some((*variable, paths))
                })
                .collect(),
        )
    }

    /// The paths `variable` names, first the one a tool reads first.
    fn paths(&self, variable: &str) -> &[PathBuf] {
        self.0.get(variable).map(Vec::as_slice).unwrap_or_default()
    }

    /// The one path `variable` names, when it names one.
    fn path(&self, variable: &str) -> Option<&Path> {
        self.paths(variable).first().map(PathBuf::as_path)
    }
}

impl<const N: usize> From<[(&'static str, PathBuf); N]> for LocationEnvironment {
    fn from(values: [(&'static str, PathBuf); N]) -> Self {
        let mut environment = Self::default();
        for (variable, path) in values {
            environment.0.entry(variable).or_default().push(path);
        }
        environment
    }
}

impl PolicyRoots {
    /// The roots from the gateway's environment. A gateway with no `HOME`
    /// cannot say where the private paths and caches are, so it builds no
    /// sandbox rather than one with the masks silently missing.
    pub(crate) fn from_environment(data_root: &Path) -> Result<Self, swage_core::SandboxError> {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|home| !home.as_os_str().is_empty())
            .ok_or_else(|| swage_core::SandboxError::Unavailable {
                message: "HOME is not set, so the sandbox cannot place its private-path masks \
                          and shared caches; start the gateway with HOME set"
                    .into(),
            })?;
        Ok(Self {
            home,
            data_root: sandbox_path(data_root),
            environment: LocationEnvironment::from_process(),
        })
    }

    /// Where `place` is: the path the first of its variables set in the
    /// environment names, or its place in the home where none is set.
    fn resolve(&self, place: &Place) -> PathBuf {
        place
            .moved_by
            .iter()
            .find_map(|(variable, beneath)| {
                self.environment
                    .path(variable)
                    .map(|path| join_beneath(path, beneath))
            })
            .unwrap_or_else(|| self.home.join(place.home))
    }

    /// Every path `place` may be at: its place in the home, and each path
    /// any of its variables names.
    fn every_location(&self, place: &Place) -> Vec<PathBuf> {
        std::iter::once(self.home.join(place.home))
            .chain(place.moved_by.iter().flat_map(|(variable, beneath)| {
                self.environment
                    .paths(variable)
                    .iter()
                    .map(|path| join_beneath(path, beneath))
            }))
            .collect()
    }
}

fn join_beneath(path: &Path, beneath: &str) -> PathBuf {
    if beneath.is_empty() {
        path.to_path_buf()
    } else {
        path.join(beneath)
    }
}

/// A place the policy treats specially, under the home unless the
/// operator's environment moves it: `home` is where it is relative to the
/// home, and each of `moved_by` is a variable that moves it and where the
/// place is beneath the path that variable names (`""` for the path itself).
struct Place {
    home: &'static str,
    moved_by: &'static [(&'static str, &'static str)],
}

const fn at_home(home: &'static str) -> Place {
    Place {
        home,
        moved_by: &[],
    }
}

/// What a sandboxed command never sees: key material, cloud and cluster
/// credentials, plaintext token files, wherever the operator's environment
/// keeps them. A store is masked at its place in the home and at every path
/// its variables name. Forge and registry authentication goes through the
/// operator's SSH agent and their git credential helpers run on the host,
/// so none of these is needed to build, commit, push or fetch; of `~/.ssh`,
/// the files that hold no key reopen (`ssh_files_without_keys`).
const MASKED_PLACES: &[Place] = &[
    at_home(".ssh"),
    Place {
        home: ".gnupg",
        moved_by: &[("GNUPGHOME", "")],
    },
    at_home(".aws"),
    Place {
        home: ".aws/credentials",
        moved_by: &[("AWS_SHARED_CREDENTIALS_FILE", "")],
    },
    Place {
        home: ".aws/config",
        moved_by: &[("AWS_CONFIG_FILE", "")],
    },
    Place {
        home: ".azure",
        moved_by: &[("AZURE_CONFIG_DIR", "")],
    },
    Place {
        home: ".config/gcloud",
        moved_by: &[("CLOUDSDK_CONFIG", "")],
    },
    at_home(".kube"),
    Place {
        home: ".kube/config",
        moved_by: &[("KUBECONFIG", "")],
    },
    at_home(".netrc"),
    at_home(".git-credentials"),
    Place {
        home: ".config/git/credentials",
        moved_by: &[("XDG_CONFIG_HOME", "git/credentials")],
    },
    Place {
        home: ".config/gh/hosts.yml",
        moved_by: &[
            ("GH_CONFIG_DIR", "hosts.yml"),
            ("XDG_CONFIG_HOME", "gh/hosts.yml"),
        ],
    },
    Place {
        home: ".config/forgejo",
        moved_by: &[("XDG_CONFIG_HOME", "forgejo")],
    },
    // Registry tokens.
    Place {
        home: ".cargo/credentials",
        moved_by: &[("CARGO_HOME", "credentials")],
    },
    Place {
        home: ".cargo/credentials.toml",
        moved_by: &[("CARGO_HOME", "credentials.toml")],
    },
    Place {
        home: ".npmrc",
        moved_by: &[("npm_config_userconfig", ""), ("NPM_CONFIG_USERCONFIG", "")],
    },
    at_home(".pypirc"),
    at_home(".gem/credentials"),
    Place {
        home: ".docker/config.json",
        moved_by: &[("DOCKER_CONFIG", "config.json")],
    },
    Place {
        home: ".local/share/keyrings",
        moved_by: &[("XDG_DATA_HOME", "keyrings")],
    },
    Place {
        home: ".password-store",
        moved_by: &[("PASSWORD_STORE_DIR", "")],
    },
];

/// The shared build and package caches a sandboxed command may write, so a
/// dependency fetched once is fetched once, each with the tool that fills
/// it; `.cache` is every tool's. Each is where the operator's environment
/// puts it, which is where the same tool finds it in the sandbox, since its
/// variables are among those the sandbox passes in.
const SHARED_CACHES: &[(Place, Option<&str>)] = &[
    (
        Place {
            home: ".cache",
            moved_by: &[("XDG_CACHE_HOME", "")],
        },
        None,
    ),
    (
        Place {
            home: ".npm",
            moved_by: &[("npm_config_cache", ""), ("NPM_CONFIG_CACHE", "")],
        },
        Some("npm"),
    ),
    // pnpm's store only: its home beside it holds the global binaries on
    // the operator's PATH.
    (
        Place {
            home: ".local/share/pnpm/store",
            moved_by: &[("XDG_DATA_HOME", "pnpm/store")],
        },
        Some("pnpm"),
    ),
    // Tools whose own variable moves their cache out of the shared one
    // above; unmoved, each is inside it.
    (
        Place {
            home: ".cache/uv",
            moved_by: &[("UV_CACHE_DIR", ""), ("XDG_CACHE_HOME", "uv")],
        },
        Some("uv"),
    ),
    (
        Place {
            home: ".cache/go-build",
            moved_by: &[("GOCACHE", ""), ("XDG_CACHE_HOME", "go-build")],
        },
        Some("go"),
    ),
    (
        Place {
            home: "go/pkg",
            moved_by: &[("GOPATH", "pkg")],
        },
        Some("go"),
    ),
    (
        Place {
            home: "go/pkg/mod",
            moved_by: &[("GOMODCACHE", ""), ("GOPATH", "pkg/mod")],
        },
        Some("go"),
    ),
    // Of Cargo's home, the registry's index and crates and git
    // dependencies. The rest is not a cache — `bin/` holds the binaries on
    // the operator's PATH and `config.toml` steers every host cargo — so it
    // stays read-only.
    (
        Place {
            home: ".cargo/registry",
            moved_by: &[("CARGO_HOME", "registry")],
        },
        Some("cargo"),
    ),
    (
        Place {
            home: ".cargo/git",
            moved_by: &[("CARGO_HOME", "git")],
        },
        Some("cargo"),
    ),
];

/// The shared caches a turn's sandbox may write, beside the paths it
/// already writes (`writable`). A cache that does not exist yet is created
/// first where its tool is installed, since the sandbox can write inside a
/// cache but cannot create one in the home; a cache with no tool to fill it
/// is left uncreated. A cache within a writable path, the shared cache
/// included, is written through that path and granted nothing of its own
/// (`within_writable`).
pub(crate) fn shared_caches(
    roots: &PolicyRoots,
    writable: &[PathBuf],
    installed: impl Fn(&str) -> bool,
) -> Vec<PathBuf> {
    let mut caches: Vec<PathBuf> = Vec::new();
    for (cache, tool) in SHARED_CACHES {
        let path = roots.resolve(cache);
        if within_writable(&path, writable.iter().chain(&caches)) {
            continue;
        }
        if !path.is_dir()
            && tool.is_none_or(&installed)
            && let Err(error) = std::fs::create_dir_all(&path)
        {
            tracing::warn!(
                path = %path.display(),
                %error,
                "the shared cache could not be created; sandboxed commands cannot write it"
            );
        }
        if path.is_dir() {
            caches.push(sandbox_path(&path));
        }
    }
    caches
}

/// Whether `path`, or any directory above it, is within a path the sandbox
/// writes. Such a path is the sandbox's to shape: a command can make it,
/// or a directory on the way to it, a link to anywhere, so its target is
/// never granted on its say; what is really there is already writable.
fn within_writable<'a>(path: &Path, writable: impl Iterator<Item = &'a PathBuf> + Clone) -> bool {
    path.ancestors().any(|ancestor| {
        let ancestor = sandbox_path(ancestor);
        writable
            .clone()
            .any(|granted| ancestor.starts_with(granted))
    })
}

/// The temporary directory the operator's environment names, when it is
/// one a sandboxed command needs granted: the sandbox's own `/tmp` hides
/// everything the host keeps under `/tmp`, and the host's root is read-only,
/// so a `TMPDIR` anywhere but `/tmp` itself is written only through a grant.
fn temporary_directory(roots: &PolicyRoots, writable: &[PathBuf]) -> Option<PathBuf> {
    let named = roots.environment.path("TMPDIR")?;
    let directory = sandbox_path(named);
    (directory.is_dir()
        && directory != Path::new("/tmp")
        && !within_writable(named, writable.iter()))
    .then_some(directory)
}

/// Where a workspace's git metadata lives when it is not under the
/// workspace: a linked worktree's `.git` is a file naming its gitdir, whose
/// `commondir` names the repository the worktree belongs to, and a
/// submodule's names its directory under the superproject's `.git/modules`.
/// The gitdir, and a worktree's common directory, must be writable for the
/// workspace to commit.
///
/// The pointer is content of the workspace, which the sandbox writes, so
/// it is trusted only as far as the metadata it names points back: a
/// gitdir is listed only when it names this workspace — a worktree's
/// `gitdir` file, or a submodule's `core.worktree` — and a common directory
/// only when the gitdir is one of its `worktrees`. A pointer at another
/// repository's metadata names nothing.
pub(crate) fn git_metadata_outside(workspace: &Path) -> Vec<PathBuf> {
    let dot_git = workspace.join(".git");
    let Ok(pointer) = read_regular_file(&dot_git) else {
        return Vec::new();
    };
    let Some(gitdir) = pointer.trim().strip_prefix("gitdir:") else {
        return Vec::new();
    };
    let gitdir = sandbox_path(&workspace.join(gitdir.trim()));
    let workspace = sandbox_path(workspace);
    let is_git_metadata = |path: &Path, common: bool| {
        path.join("HEAD").is_file()
            && (!common || path.join("objects").is_dir())
            && !workspace.starts_with(path)
    };
    let mut paths = Vec::new();
    if !gitdir.starts_with(&workspace) {
        if !is_git_metadata(&gitdir, false) || !names_workspace(&gitdir, &workspace) {
            tracing::warn!(
                path = %gitdir.display(),
                "ignoring a workspace .git pointer at git metadata that does not name this workspace"
            );
            return paths;
        }
        paths.push(gitdir.clone());
    }
    if let Ok(common) = read_regular_file(&gitdir.join("commondir")) {
        let common = sandbox_path(&gitdir.join(common.trim()));
        if !common.starts_with(&workspace) && !paths.contains(&common) {
            if !is_git_metadata(&common, true)
                || gitdir.parent() != Some(common.join("worktrees").as_path())
            {
                tracing::warn!(
                    path = %common.display(),
                    "ignoring a worktree's commondir at a directory that is not its repository"
                );
                return paths;
            }
            paths.push(common);
        }
    }
    paths
}

/// The text of a file a command may have made, refusing a named pipe, which
/// would keep the turn waiting for something to write to it.
fn read_regular_file(path: &Path) -> std::io::Result<String> {
    std::io::read_to_string(crate::tool::workspace::open_for_read(path)?)
}

/// Whether git metadata outside a workspace points back at it: a linked
/// worktree's gitdir holds a `gitdir` file naming the workspace's `.git`,
/// and a submodule's sets `core.worktree` to the workspace.
fn names_workspace(gitdir: &Path, workspace: &Path) -> bool {
    if let Ok(back) = read_regular_file(&gitdir.join("gitdir")) {
        return sandbox_path(&gitdir.join(back.trim())) == workspace.join(".git");
    }
    std::process::Command::new("git")
        .env_clear()
        .envs(swage_sandbox::constructed_environment(
            swage_sandbox::CommandPlacement::Host,
        ))
        .arg("config")
        .arg("--file")
        .arg(gitdir.join("config"))
        .args(["--get", "core.worktree"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .is_some_and(|output| {
            let worktree = String::from_utf8_lossy(&output.stdout);
            sandbox_path(&gitdir.join(worktree.trim())) == workspace
        })
}

/// The masked private path a placement would reopen, when it would: a
/// worker placed by the model inside a person's grant is the model's
/// reach, not the person's. A placement within the operator's private
/// home paths reopens their keys and credentials and is refused anywhere
/// beneath them; one at the gateway's data root itself reopens the whole
/// instance and is refused, while a subtree beneath the root is the
/// managed workspaces' own home and reopens only itself (C64, C67).
pub(crate) fn private_path_covering(path: &Path, roots: &PolicyRoots) -> Option<PathBuf> {
    let path = sandbox_path(path);
    let data_root = sandbox_path(&roots.data_root);
    masked_paths(roots).into_iter().find(|private| {
        if sandbox_path(private) == data_root {
            path == data_root
        } else {
            path.starts_with(private)
        }
    })
}

/// The policy a turn's sandbox runs under: reads everywhere but the masked
/// private paths and the gateway's data root (unless a grant names it),
/// writes the workspace as its grant allows, the workspace's git metadata,
/// the shared caches, temporary space and any attachment granted write.
#[cfg(test)]
pub(crate) fn build_sandbox_config(
    agent_config: &AgentConfig,
    policy: Option<&TrustedWorkspacePolicy>,
    roots: &PolicyRoots,
    config: &swage_config::ResolvedConfig,
) -> Result<swage_sandbox::SandboxConfig, swage_core::SandboxError> {
    build_sandbox_config_with_placement(agent_config, policy, roots, config, None)
}

pub(super) fn build_sandbox_config_with_placement(
    agent_config: &AgentConfig,
    workspace_policy: Option<&TrustedWorkspacePolicy>,
    roots: &PolicyRoots,
    config: &swage_config::ResolvedConfig,
    held_placement: Option<&swage_sandbox::HeldFile>,
) -> Result<swage_sandbox::SandboxConfig, swage_core::SandboxError> {
    let working_directory = sandbox_path(&agent_config.working_directory);
    let host_network = config.sandbox.network == swage_config::SandboxNetwork::Open;
    let mut builder = swage_sandbox::SandboxConfig::builder()
        .working_directory(&working_directory)
        .tool_runtime(config.runtime.tools.clone())
        .host_network(host_network);
    let masked = masked_paths(roots);
    let policy = workspace_policy.into_iter();
    let changes_wait = workspace_policy.is_some_and(|policy| policy.changes_wait);
    let mut attachments: Vec<_> = policy
        .clone()
        .flat_map(|policy| policy.active_workspace.iter().chain(&policy.attachments))
        .filter_map(|grant| match grant.path.try_exists() {
            Ok(true) => Some(TrustedWorkspacePath {
                path: sandbox_path(&grant.path),
                ..grant.clone()
            }),
            Ok(false) => {
                tracing::warn!(path = %grant.path.display(), "workspace path missing from sandbox configuration");
                None
            }
            Err(error) => {
                tracing::warn!(path = %grant.path.display(), %error, "cannot check the workspace path for sandbox configuration");
                None
            }
        })
        .collect();
    attachments.extend(
        policy
            .clone()
            .flat_map(|policy| &policy.read_only_limits)
            .filter(|path| path.exists())
            .map(|path| TrustedWorkspacePath {
                path: sandbox_path(path),
                is_trusted: false,
                can_read: false,
                can_write: false,
            }),
    );
    let remembered: Vec<_> = policy
        .flat_map(|policy| &policy.remembered_locations)
        // The answer names the canonical place. Never substitute the
        // destination of a link put there since the answer was read.
        .filter(|(path, _)| path.canonicalize().ok().as_ref() == Some(path))
        .cloned()
        .collect();
    let mut writable = Vec::new();
    if agent_config.working_directory_source == Some(super::ToolRootSource::ManagedScratch) {
        writable.push(working_directory.clone());
    }
    let workspace_authority = FilesystemAuthority {
        writable_roots: &writable,
        attachments: &attachments,
        remembered: &remembered,
        masked_paths: &masked,
    };
    // Extra mounts for execution do not grant a choice of working directory.
    if workspace_authority
        .sandbox_access(&working_directory)
        .is_none()
    {
        return Err(swage_core::SandboxError::Unavailable {
            message: format!(
                "no current workspace grant for the turn's working directory {}",
                working_directory.display()
            ),
        });
    }

    let mut write_roots = writable.clone();
    if let LocationDecision::Granted(root) =
        workspace_authority.resolve(&working_directory, LocationAccess::Write)
    {
        write_roots.extend(
            std::iter::once(working_directory.as_path())
                .chain((root != working_directory).then_some(root))
                .flat_map(git_metadata_outside)
                .filter(|path| path.exists())
                // The workspace's git pointer cannot reopen a private path.
                .filter(|path| {
                    if let Some(private) = masked
                        .iter()
                        .find(|private| path.starts_with(private) || private.starts_with(path))
                    {
                        tracing::warn!(
                            path = %path.display(),
                            private = %private.display(),
                            "ignoring workspace git metadata under a masked private path"
                        );
                        return false;
                    }
                    true
                }),
        );
    }

    let mut writable_for_discovery: Vec<_> = workspace_authority
        .sandbox_mounts()
        .into_iter()
        .filter(|(_, access)| *access == LocationAccess::Write)
        .map(|(path, _)| path.to_path_buf())
        .collect();
    writable_for_discovery.extend(write_roots.iter().cloned());
    let caches = shared_caches(roots, &writable_for_discovery, |command| {
        swage_core::program::find_program(command).is_some()
    });
    writable_for_discovery.extend(caches.iter().cloned());
    let shared = caches
        .into_iter()
        .chain(temporary_directory(roots, &writable_for_discovery));
    // These are the person's and not the run's, so they open for reading
    // alone while a change waits for a yes.
    let mut answered = remembered.clone();
    if changes_wait {
        answered.extend(shared.map(|path| (path, LocationAccess::Read)));
    } else {
        write_roots.extend(shared);
    }
    if let Some(directory) = &agent_config.tool_output_directory {
        let directory = sandbox_path(directory);
        write_roots.push(directory.clone());
        builder = builder.tool_output_directory(directory);
    }

    let authority = FilesystemAuthority {
        writable_roots: &write_roots,
        remembered: &answered,
        ..workspace_authority
    };
    // The child uses the exact cwd mount to determine whether it can
    // write there. Resolve it again with every write root in view.
    if authority.sandbox_access(&working_directory) == Some(LocationAccess::Write) {
        builder = builder.write_path(&working_directory);
    } else {
        builder = builder.read_only_path(&working_directory);
    }
    for (path, access) in authority.sandbox_mounts() {
        match access {
            // A read answer inside a writable mount keeps the write
            // without opening a separate writable bind of its own.
            LocationAccess::Write
                if authority.resolve(path, LocationAccess::Write)
                    == LocationDecision::Granted(path) =>
            {
                builder = builder.write_path(path);
            }
            // A restriction needs its own bind only where it caps a write
            // through the root that already shows it.
            LocationAccess::Read
                if let LocationDecision::Granted(root) =
                    authority.resolve(path, LocationAccess::Read)
                    && (root == path
                        || matches!(
                            authority.resolve(root, LocationAccess::Write),
                            LocationDecision::Granted(_)
                        )) =>
            {
                builder = builder.read_only_path(path);
            }
            LocationAccess::Read | LocationAccess::Write => {}
        }
    }
    for private in &masked {
        builder = builder.masked_path(private);
    }
    for path in ssh_files_without_keys(&roots.home) {
        builder = builder.read_only_path(path);
    }
    let ssh_configuration = ssh_configuration(roots);
    // The operator's own files ssh includes as configuration — host entries
    // kept in `~/.ssh/config.d`, say — show at the names ssh opens them by
    // where a mask hides them.
    for path in &ssh_configuration.included {
        if masked.iter().any(|private| path.starts_with(private)) {
            builder = builder.read_only_path(path);
        }
    }
    let ssh_agent = crate::ssh_agent::operator_socket();
    if let Some(socket) = &ssh_agent {
        builder = builder.read_only_path(socket).reachable_socket(socket);
    }
    // The local sockets a command may connect to besides: another agent the
    // operator's ssh configuration names, a server in a folder the turn was
    // given, and those the person lists. Any other is refused, one a program
    // of the person's keeps in a shared cache included, since what
    // listens on it runs outside the sandbox (`swage_sandbox`'s
    // `local_sockets`).
    for socket in &ssh_configuration.agents {
        builder = builder.reachable_socket(socket);
    }
    for (path, _) in workspace_authority.sandbox_mounts() {
        builder = builder.reachable_socket(path);
    }
    for listed in &config.sandbox.local_sockets {
        builder = builder.reachable_socket(match listed.strip_prefix("~/") {
            Some(rest) => roots.home.join(rest),
            None => PathBuf::from(listed),
        });
    }
    // The shipped skills' files, which their instructions tell the agent to
    // read and run, are compiled into the gateway and written beneath its
    // masked data root: every one is readable, none writable.
    let shipped_skills = crate::shipped_skill_projection::root(&roots.data_root);
    if shipped_skills.is_dir() {
        builder = builder.read_only_path(sandbox_path(&shipped_skills));
    }
    // Both sorts of grant see the placement the gateway read. A write
    // grant also needs the file to have no second name around the mount.
    use swage_config::ProviderCallPlacement;
    let placement = ProviderCallPlacement::path(&roots.data_root);
    let placement_path = held_placement.map_or(placement.as_path(), swage_sandbox::HeldFile::path);
    if let Some(access) = authority.sandbox_access(placement_path) {
        if access == LocationAccess::Write {
            match held_placement {
                Some(held) => ProviderCallPlacement::check_held_file(held.path(), held.file()),
                None => ProviderCallPlacement::holdable(&roots.data_root),
            }
            .map_err(|message| swage_core::SandboxError::SpawnFailed { message })?;
        }
        if held_placement.is_some() || access == LocationAccess::Write {
            builder = builder.read_only_path(placement_path);
        }
    }
    let mut policy = builder
        .build()
        .map_err(|error| swage_core::SandboxError::SpawnFailed {
            message: format!("failed to build sandbox config: {error}"),
        })?;
    policy.substituted_files = ssh_configuration.substitutes;
    if let Some(socket) = ssh_agent {
        policy
            .environment
            .insert("SSH_AUTH_SOCK".into(), socket.display().to_string());
    }
    // On the host's network a command uses the operator's own proxy, as it
    // would unsandboxed.
    if host_network {
        for key in swage_sandbox::PROXY_VARIABLES {
            if let Ok(value) = std::env::var(key) {
                policy.environment.insert((*key).into(), value);
            }
        }
    }
    Ok(policy)
}

/// The system's ssh configuration, and the directory its relative includes
/// are read from.
const SYSTEM_SSH_CONFIGURATION: &str = "/etc/ssh/ssh_config";
const SYSTEM_SSH_DIRECTORY: &str = "/etc/ssh";

/// How many configuration files the walk of ssh's includes reads at most.
const SSH_CONFIGURATION_FILE_LIMIT: usize = 256;

/// What the sandbox shows of ssh's configuration beyond `~/.ssh/config`
/// and the system's own file.
struct SshConfiguration {
    /// Every file the configuration includes, at the path ssh opens it by,
    /// except a private key.
    included: Vec<PathBuf>,
    /// The included files the gateway's user does not own, each with a copy
    /// they own to show in its place.
    substitutes: Vec<swage_sandbox::SubstitutedFile>,
    /// The sockets of the agents its `IdentityAgent` directives name.
    agents: Vec<PathBuf>,
}

/// The files ssh's configuration includes, walked from the system's file
/// and the operator's `~/.ssh/config`.
///
/// Inside the sandbox's user namespace the host's root-owned files show as
/// owned by nobody, and OpenSSH refuses an included configuration file owned
/// by anyone but root or the user — the system's drop-ins, or a file the
/// operator's own configuration includes — so ssh, and git over ssh, would
/// stop at the first such include. A copy with the same content, owned by
/// the user, reads as theirs. The copies are kept beneath the gateway's data
/// root, which the sandbox masks, and are refreshed each time a policy is
/// built.
fn ssh_configuration(roots: &PolicyRoots) -> SshConfiguration {
    use std::os::unix::fs::MetadataExt;

    // Safety: geteuid has no preconditions and cannot fail.
    let user = unsafe { libc::geteuid() };
    let user_directory = roots.home.join(".ssh");
    let copies = roots.data_root.join("sandbox").join("ssh-configuration");
    // Each file with the directory its relative includes are read from, and
    // whether it was included (the top-level files are never checked).
    let mut pending = vec![
        (
            PathBuf::from(SYSTEM_SSH_CONFIGURATION),
            PathBuf::from(SYSTEM_SSH_DIRECTORY),
            false,
        ),
        (user_directory.join("config"), user_directory.clone(), false),
    ];
    // Each file walked, by its own path, with whether it shows as included
    // configuration.
    let mut read: Vec<(PathBuf, bool)> = Vec::new();
    let mut configuration = SshConfiguration {
        included: Vec::new(),
        substitutes: Vec::new(),
        agents: Vec::new(),
    };
    // The link's own name in a directory resolved as the sandbox sees it,
    // so a linked file shows where ssh looks for it.
    let show = |included: &mut Vec<PathBuf>, opened: &Path| {
        if let (Some(directory), Some(name)) = (opened.parent(), opened.file_name()) {
            let path = sandbox_path(directory).join(name);
            if !included.contains(&path) {
                included.push(path);
            }
        }
    };
    while let Some((opened, base, included)) = pending.pop() {
        let Ok(file) = opened.canonicalize() else {
            continue;
        };
        // A file already walked is not walked again, but every name an
        // include opens it by shows, as ssh may open it by any of them.
        if let Some((_, shown)) = read.iter().find(|(seen, _)| *seen == file) {
            if included && *shown {
                show(&mut configuration.included, &opened);
            }
            continue;
        }
        if read.len() >= SSH_CONFIGURATION_FILE_LIMIT {
            continue;
        }
        let Ok(content) = std::fs::read(&file) else {
            read.push((file, false));
            continue;
        };
        // A private key is never configuration, whatever an include matches.
        let shown = included && !String::from_utf8_lossy(&content).contains("PRIVATE KEY-----");
        read.push((file.clone(), shown));
        configuration.agents.extend(
            ssh_directive(&String::from_utf8_lossy(&content), "identityagent")
                .iter()
                .filter_map(|named| ssh_agent_socket(named, &roots.home)),
        );
        for pattern in ssh_directive(&String::from_utf8_lossy(&content), "include") {
            let Some(pattern) = expand_ssh_environment(&pattern) else {
                continue;
            };
            let pattern = if let Some(rest) = pattern.strip_prefix("~/") {
                roots.home.join(rest)
            } else {
                base.join(pattern)
            };
            let Ok(matches) = glob::glob(&pattern.to_string_lossy()) else {
                continue;
            };
            for path in matches.filter_map(Result::ok).filter(|path| path.is_file()) {
                pending.push((path, base.clone(), true));
            }
        }
        if !shown {
            continue;
        }
        show(&mut configuration.included, &opened);
        let owned = std::fs::metadata(&file).is_ok_and(|metadata| metadata.uid() == user);
        if owned {
            continue;
        }
        let copy = copies.join(file.strip_prefix("/").unwrap_or(&file));
        match write_owned_copy(&copy, &content) {
            Ok(()) => configuration
                .substitutes
                .push(swage_sandbox::SubstitutedFile {
                    path: file,
                    source: copy,
                }),
            Err(error) => tracing::warn!(
                path = %file.display(),
                %error,
                "the ssh configuration file could not be copied; sandboxed ssh will refuse it"
            ),
        }
    }
    configuration
}

/// The socket an `IdentityAgent` directive names, where it names one by its
/// path: `none`, `SSH_AUTH_SOCK` and a variable holding the path name none
/// here.
fn ssh_agent_socket(named: &str, home: &Path) -> Option<PathBuf> {
    let named = expand_ssh_environment(named)?;
    let path = match named
        .strip_prefix("~/")
        .or_else(|| named.strip_prefix("%d/"))
    {
        Some(rest) => home.join(rest),
        None => PathBuf::from(named),
    };
    path.is_absolute().then_some(path)
}

/// The arguments of every `keyword` directive in an ssh configuration, each
/// a word as ssh splits it: quotes group, a backslash escapes, and an
/// unquoted `#` starting a word ends the line.
fn ssh_directive(configuration: &str, wanted: &str) -> Vec<String> {
    configuration
        .lines()
        .flat_map(|line| {
            let line = line.trim_start();
            let (keyword, rest) = line.split_at(line.find([' ', '\t', '=']).unwrap_or(line.len()));
            if keyword.eq_ignore_ascii_case(wanted) {
                ssh_words(rest.trim_start_matches([' ', '\t', '=']))
            } else {
                Vec::new()
            }
        })
        .collect()
}

fn ssh_words(text: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut quote: Option<char> = None;
    let mut characters = text.chars();
    while let Some(character) = characters.next() {
        match (quote, character) {
            (None, ' ' | '\t') => words.extend(word.take()),
            (None, '#') if word.is_none() => break,
            (None, '"' | '\'') => {
                quote = Some(character);
                word.get_or_insert_default();
            }
            (Some(open), _) if character == open => quote = None,
            (Some('\''), _) => word.get_or_insert_default().push(character),
            (_, '\\') => {
                if let Some(escaped) = characters.next() {
                    word.get_or_insert_default().push(escaped);
                }
            }
            _ => word.get_or_insert_default().push(character),
        }
    }
    words.extend(word);
    words
}

/// A path in ssh's configuration with its `${NAME}` references replaced from the
/// gateway's environment, as ssh replaces them from its own; `None` where a
/// reference names an unset variable, which ssh refuses.
fn expand_ssh_environment(pattern: &str) -> Option<String> {
    let mut expanded = String::new();
    let mut rest = pattern;
    while let Some(start) = rest.find("${") {
        expanded.push_str(&rest[..start]);
        let end = rest[start..].find('}')? + start;
        expanded.push_str(&std::env::var(&rest[start + 2..end]).ok()?);
        rest = &rest[end + 1..];
    }
    expanded.push_str(rest);
    Some(expanded)
}

/// Write `content` to `path` as a file the user owns that only they may
/// write, replacing what is there only when it differs.
fn write_owned_copy(path: &Path, content: &[u8]) -> std::io::Result<()> {
    if std::fs::read(path).is_ok_and(|existing| existing == content) {
        return Ok(());
    }
    use std::os::unix::fs::PermissionsExt;
    let directory = path.parent().unwrap_or(Path::new("/"));
    std::fs::create_dir_all(directory)?;
    // Staged beside it and renamed over it, so a turn building its policy
    // at the same time never reads half a file.
    let staged = directory.join(format!(".{}.staged", Uuid::new_v4()));
    std::fs::write(&staged, content)?;
    std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o644))?;
    std::fs::rename(&staged, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&staged);
    })
}

/// The files under the masked `~/.ssh` that hold no key and that ssh needs
/// to reach a forge: its configuration, the known hosts and the public
/// halves of the operator's keys. Each reopens read-only through the mask
/// at its own name, a symbolic link — as dotfile managers leave them —
/// showing the file it points at.
pub(crate) fn ssh_files_without_keys(home: &Path) -> Vec<PathBuf> {
    let directory = sandbox_path(&home.join(".ssh"));
    let Ok(entries) = std::fs::read_dir(&directory) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| directory.join(entry.file_name()))
        .filter(|path| path.is_file())
        .filter(|path| {
            // Exactly ssh's own names: a public half is `<key>.pub`.
            path.extension().is_some_and(|extension| extension == "pub")
                || path.file_name().is_some_and(|name| {
                    name == "config" || name == "known_hosts" || name == "known_hosts2"
                })
        })
        .collect();
    files.sort();
    files
}

/// Where the system keeps this user's session sockets, whatever
/// `XDG_RUNTIME_DIR` the gateway was started with.
pub(crate) fn session_runtime_directory() -> PathBuf {
    // Safety: geteuid has no preconditions and cannot fail.
    PathBuf::from(format!("/run/user/{}", unsafe { libc::geteuid() }))
}

/// The private paths a turn's sandbox masks, each only where it exists: the
/// operator's secrets wherever their environment keeps them, the host's
/// runtime directory — the operator's session sockets, which a sandboxed
/// command's own runtime directory replaces, found both where the system
/// keeps it and where the gateway's environment says — and the gateway's own data
/// root — its store, secrets and token — masked unless a grant names it
/// (C64). A grant
/// beneath a mask (the managed scratch workspace lives under the data root)
/// reopens only its own subtree: the mount layer applies the deeper path
/// last, so the grant shows through the mask without the rest; a grant equal
/// to the root, or to any masked private path, binds after the mask and
/// reopens what it names.
pub(crate) fn masked_paths(roots: &PolicyRoots) -> Vec<PathBuf> {
    let mut masked: Vec<PathBuf> = Vec::new();
    for path in MASKED_PLACES
        .iter()
        .flat_map(|place| roots.every_location(place))
        .chain(
            roots
                .environment
                .path("XDG_RUNTIME_DIR")
                .map(Path::to_path_buf),
        )
        .chain(std::iter::once(session_runtime_directory()))
        .filter(|path| path.exists())
        .map(|path| sandbox_path(&path))
    {
        if !masked.contains(&path) {
            masked.push(path);
        }
    }
    if roots.data_root.exists() {
        masked.push(roots.data_root.clone());
    }
    masked
}

/// Keep each answer at the level the person allowed. A placed worker
/// takes none. If attachment restrictions could not be read, an answer
/// may open a read but cannot confer a write.
pub(super) fn grant_remembered_locations(
    policy: &mut TrustedWorkspacePolicy,
    answers: &crate::question::SessionAnswers,
    session_metadata: Option<&serde_json::Value>,
    attachments_known: bool,
) {
    if worker_placement_metadata_present(session_metadata) {
        return;
    }
    policy.remembered_locations = answers.locations();
    if !attachments_known {
        for (_, access) in &mut policy.remembered_locations {
            *access = LocationAccess::Read;
        }
    }
}

/// Hold a placed worker's policy to its own directory. The topic's folders
/// outside it are none of the worker's; one inside it keeps the access the
/// person gave it, as it does for the conversation itself.
pub(crate) fn apply_worker_placement_permission(
    policy: &mut TrustedWorkspacePolicy,
    agent_config: &AgentConfig,
    access: Option<LocationAccess>,
) {
    let place = sandbox_path(&agent_config.working_directory);
    // Asked again here, as a folder can be made read-only while the worker's
    // turn runs.
    let can_write = access == Some(LocationAccess::Write)
        && policy.nearest_attachment_allows_write(&place) != Some(false);
    policy.attachments.extend(policy.active_workspace.take());
    policy
        .attachments
        .retain(|attached| attached.path != place && attached.path.starts_with(&place));
    policy.active_workspace = access.map(|_| TrustedWorkspacePath {
        path: agent_config.working_directory.clone(),
        is_trusted: true,
        can_read: true,
        can_write,
    });
}

/// Have the browser decide afresh, for the work that starts, the sites its
/// page in `session_id` may be on. What an earlier turn took ended with that
/// turn, and none of it was decided for work another agent hands the
/// conversation. What the person allowed for longer stands.
async fn forget_sites(state: &AppState, session_id: Uuid) {
    if let Some(browser) = state.browser_runtime.host().await {
        browser.forget_sites(&session_id.to_string());
    }
}

/// Start a sandbox under `policy` for a turn whose configuration has the
/// sandbox on. The policy is the turn's own derivation
/// (turn/sandbox_policy.rs), which calls this when the turn starts and
/// again whenever the derivation changes; a turn whose sandbox is switched
/// off starts none and never reaches this.
pub(super) async fn build_turn_sandbox(
    state: &AppState,
    config: &swage_config::ResolvedConfig,
    policy: &swage_sandbox::SandboxConfig,
    egress: Option<swage_sandbox::EgressSetup>,
) -> Result<TurnSandboxBuild, swage_core::SandboxError> {
    #[cfg(test)]
    if state.test_sandbox_enabled() {
        return Ok(TurnSandboxBuild {
            sandbox: Some(Arc::new(PolicyEnforcingTestSandbox {
                config: policy.clone(),
            })),
            isolation: ExecutionIsolation::Isolated,
            backend: SandboxBackend::TestHarness,
        });
    }
    if std::env::current_exe().is_ok_and(|path| {
        path.parent()
            .and_then(Path::file_name)
            .is_some_and(|name| name == "deps")
    }) {
        tracing::debug!("skipping per-turn sandbox inside Cargo test harness");
        return Ok(TurnSandboxBuild {
            sandbox: None,
            isolation: ExecutionIsolation::Isolated,
            backend: SandboxBackend::TestHarness,
        });
    }
    #[cfg(test)]
    if std::env::var_os("SWAGE_ENABLE_TEST_SANDBOX").is_none() {
        return Ok(TurnSandboxBuild {
            sandbox: None,
            isolation: ExecutionIsolation::Isolated,
            backend: SandboxBackend::TestHarness,
        });
    }

    build_turn_sandbox_for_backend_selection(
        config,
        policy.clone(),
        egress,
        state.host_sandbox().unavailable_detail(),
        true,
    )
    .await
}

#[cfg(test)]
struct PolicyEnforcingTestSandbox {
    config: swage_sandbox::SandboxConfig,
}

#[cfg(test)]
impl PolicyEnforcingTestSandbox {
    /// Run a command under the policy's own mounts, without the agent
    /// process a turn's real sandbox runs it through.
    async fn shell(
        &self,
        command: &serde_json::Value,
        environment: &[(String, String)],
    ) -> Result<serde_json::Value, String> {
        let bwrap = swage_sandbox::find_bwrap().map_err(|error| error.to_string())?;
        let output = swage_sandbox::policy_command(&bwrap, &self.config, &[], &[], None)
            .map_err(|error| error.to_string())?
            .args(
                environment
                    .iter()
                    .flat_map(|(name, value)| ["--setenv", name, value]),
            )
            .args(["--", "sh", "-c", command.as_str().unwrap_or_default()])
            .output()
            .await
            .map_err(|error| error.to_string())?;
        Ok(serde_json::json!({
            "output": format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            ),
            "success": output.status.success(),
            "exit_code": output.status.code(),
        }))
    }
}

#[cfg(test)]
#[async_trait::async_trait]
impl Sandbox for PolicyEnforcingTestSandbox {
    async fn spawn_agent(&mut self) -> Result<(), swage_core::SandboxError> {
        Ok(())
    }

    async fn execute_tool_in_call(
        &self,
        tool_name: &str,
        params: serde_json::Value,
        _stop: Option<&swage_tool::call_stop::CallStop>,
        environment: &[(String, String)],
    ) -> Result<swage_sandbox::ToolCallResult, swage_core::SandboxError> {
        let path = params
            .get("path")
            .and_then(serde_json::Value::as_str)
            .map(|path| self.config.working_directory.join(path));
        let result = match (tool_name, path) {
            ("file_read", Some(path)) => std::fs::read_to_string(path)
                .map(|content| serde_json::json!({"output": content}))
                .map_err(|error| error.to_string()),
            ("file_write", Some(path)) => {
                if !self.config.working_directory_is_writable() {
                    Err("write refused by read-only sandbox mount".into())
                } else {
                    let content = params
                        .get("content")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default();
                    std::fs::write(path, content)
                        .map(|()| serde_json::json!({"output": "write completed"}))
                        .map_err(|error| error.to_string())
                }
            }
            ("shell", None) => self.shell(&params["command"], environment).await,
            _ => Err(format!("unsupported test sandbox tool {tool_name}")),
        };
        Ok(match result {
            Ok(output) => swage_sandbox::ToolCallResult {
                output,
                duration_ms: 0,
                error: None,
            },
            Err(error) => swage_sandbox::ToolCallResult {
                output: serde_json::Value::Null,
                duration_ms: 0,
                error: Some(error),
            },
        })
    }

    async fn shutdown(&self) -> Result<(), swage_core::SandboxError> {
        Ok(())
    }
}

async fn build_turn_sandbox_for_backend_selection(
    config: &swage_config::ResolvedConfig,
    sandbox_config: swage_sandbox::SandboxConfig,
    egress: Option<swage_sandbox::EgressSetup>,
    host_problem: Option<&str>,
    spawn_fallback: bool,
) -> Result<TurnSandboxBuild, swage_core::SandboxError> {
    let degradation_reason;
    if let Some(host_problem) = host_problem {
        if let Err(error) = require_degraded_execution_opt_in(config, host_problem) {
            tracing::warn!(
                error = %error,
                reason = "bubblewrap_unavailable",
                "sandbox unavailable; refusing degraded execution without explicit permission"
            );
            return Err(error);
        }
        degradation_reason = format!("bubblewrap_unavailable: {host_problem}");
    } else {
        let mut sandbox = swage_sandbox::BubblewrapSandbox::new(sandbox_config.clone());
        if let Some(egress) = egress.clone() {
            sandbox = sandbox.with_egress(egress);
        }
        match sandbox.spawn_agent().await {
            Ok(()) => {
                return Ok(TurnSandboxBuild {
                    sandbox: Some(Arc::new(sandbox) as Arc<dyn Sandbox>),
                    isolation: ExecutionIsolation::Isolated,
                    backend: SandboxBackend::Bubblewrap,
                });
            }
            Err(error) if !config.sandbox.allow_degraded_execution => {
                tracing::warn!(
                    error = %error,
                    "sandbox setup failed; refusing degraded execution without explicit permission"
                );
                return Err(error);
            }
            Err(error) => {
                degradation_reason = format!("sandbox_setup_failed: {error}");
                tracing::warn!(error = %error, "sandbox setup failed; using explicitly permitted degraded execution")
            }
        }
    }

    // The fallback has no mount layer, so it hides nothing: the private
    // paths the policy masks are readable to this turn, and the record
    // of its degraded isolation says which.
    let degradation_reason = degraded_reason(degradation_reason, &sandbox_config.masked_paths);
    let mut fallback = swage_sandbox::FallbackSandbox::new(sandbox_config);
    if let Some(egress) = egress {
        fallback = fallback.with_egress(egress);
    }
    if spawn_fallback {
        fallback.spawn_agent().await?;
    }
    Ok(TurnSandboxBuild {
        sandbox: Some(Arc::new(fallback) as Arc<dyn Sandbox>),
        isolation: ExecutionIsolation::Degraded {
            reason: degradation_reason,
        },
        backend: SandboxBackend::Fallback,
    })
}

/// The degraded isolation's reason with the private paths left unmasked
/// named, so a reader of the turn's record learns what was open.
fn degraded_reason(reason: String, masked_paths: &[PathBuf]) -> String {
    if masked_paths.is_empty() {
        return reason;
    }
    tracing::warn!(
        unmasked = ?masked_paths,
        "degraded sandbox cannot mask private paths; they are readable to this turn"
    );
    let unmasked = masked_paths
        .iter()
        .map(|path| path.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    format!("{reason}; unmasked: {unmasked}")
}

/// Apply the turn's scoped settings to the installed built-ins before
/// selecting plugin tools for the recorded session.
fn scoped_builtin_registry(
    base: &swage_tool::registry::ToolRegistry,
    installed: &swage_config::ToolConfig,
    config: &swage_config::ResolvedConfig,
    runs_here: bool,
    browser: Option<Arc<crate::browser::BrowserTurn>>,
    board_member: bool,
) -> swage_tool::registry::ToolRegistry {
    use crate::tool::web_search::WebSearchTool;

    let mut replacements: Vec<Arc<dyn swage_tool::tool::Tool>> = browser
        .map(|browser| crate::tool::browser::browser_tools(Some(browser)))
        .unwrap_or_default();
    if board_member {
        use crate::tool::workflows::{CONTROL, INSPECT};
        replacements.push(Arc::new(INSPECT.for_board_member()));
        replacements.push(Arc::new(CONTROL.for_board_member()));
    }
    let settings = &config.runtime.tools;
    // The host and sandbox use the session settings. The paired client
    // builds its workspace tools from the defaults in cli/device.rs.
    let paired;
    let shells = if runs_here {
        settings
    } else {
        paired = swage_config::ToolConfig::default();
        &paired
    };
    if shells.shell_timeout_secs != installed.shell_timeout_secs
        || shells.max_output_bytes != installed.max_output_bytes
    {
        use crate::tool::looking_shell::{LookingShellTool, Sees};
        use crate::tool::shell::{ShellEnvironment, ShellTool};
        replacements.push(Arc::new(ShellTool::new(
            shells,
            ShellEnvironment::Constructed,
        )));
        for sees in [Sees::Contents, Sees::Names] {
            replacements.push(Arc::new(LookingShellTool::new(sees, shells)));
        }
    }
    if settings.max_output_bytes != installed.max_output_bytes {
        replacements.push(Arc::new(
            crate::tool::administrator::AdministratorTool::new(settings),
        ));
        replacements.push(Arc::new(crate::tool::file_read::FileReadTool {
            max_output_bytes: settings.max_output_bytes,
        }));
        replacements.extend(crate::startup::gateway_readers(settings.max_output_bytes));
    }
    if base.get("web_search").is_some() {
        replacements.push(Arc::new(WebSearchTool::for_config(config)));
    }
    replacements.retain(|tool| base.get(tool.name()).is_some());
    let mut withheld: Vec<_> = replacements
        .iter()
        .map(|tool| tool.name().to_owned())
        .collect();
    if !config.runtime.tools.python_execute.enabled {
        withheld.push("python_execute".into());
    }
    let mut registry = base.withholding(&withheld);
    for tool in replacements {
        registry
            .register_builtin(tool)
            .expect("built-in tool was removed");
    }
    registry
}

pub(crate) async fn build_gateway_dispatcher(
    state: &AppState,
    request: GatewayDispatcherRequest<'_>,
) -> Result<GatewayDispatcherBuild, swage_core::SandboxError> {
    let GatewayDispatcherRequest {
        admission,
        tool_surface,
        browser,
        config,
        agent_config,
        session_metadata,
        topic_id,
        active_workspace_attachment_id,
        ws_tx,
        session_id,
        place,
        turn_id,
        call_hook,
        conversation_position,
        handed_on,
    } = request;
    #[cfg(test)]
    if state.take_dispatcher_build_failure() {
        return Err(swage_core::SandboxError::SpawnFailed {
            message: "injected dispatcher build failure".into(),
        });
    }

    let remembered_answers = crate::question::SessionAnswers::load_for(state, session_id, place)
        .await
        .within(handed_on.as_ref());
    let install_config = state.active_config();

    let SessionToolSurface {
        resumed,
        judge,
        skill_files,
        registry,
        device,
        base_registry,
    } = match tool_surface {
        Some(surface) => surface,
        None => {
            // A delegated turn takes its own graph and Stop when it starts.
            let judge = if let (Some(session), Some(turn)) = (session_id, turn_id) {
                let stop = state
                    .turn_ownership
                    .session(session)
                    .stopped_with(turn)
                    .await;
                JudgeSlot::selected(
                    state,
                    topic_id,
                    &state.turn_graph.active(),
                    &crate::plugin::invocation::TurnStop::current(&stop),
                )
            } else {
                None
            };
            // A dispatcher built without the turn's own surface serves a
            // session no person is known to be talking in — a delegated
            // child, an agent's message, a plugin's reply — so the tools
            // that need one stay out of it.
            session_tool_surface(
                state,
                config,
                &agent_config.agent_id,
                Audience::Other,
                session_metadata,
                topic_id,
                session_id.map(|session_id| CompletionAttribution {
                    session_id,
                    turn_id,
                }),
                conversation_position,
                &remembered_answers,
                browser,
                judge,
            )
            .await
        }
    };
    // Built once the turn's tools are known: a tool asked about action by
    // action keeps its configured review whatever is remembered.
    let rule_sources = Arc::new(super::ToolRuleSources::new(config, &install_config));
    let permissions = build_permission_config(
        config,
        &install_config,
        &remembered_answers,
        &registry,
        &state.tool_names(),
    );
    let reviewed_unanswered = build_permission_config(
        config,
        &install_config,
        &crate::question::SessionAnswers::default(),
        &registry,
        &state.tool_names(),
    );
    let still_reviewed =
        |name: &str| (permissions.require_approval.iter()).any(|entry| entry.tool_name == name);
    let unreviewed = reviewed_unanswered
        .require_approval
        .into_iter()
        .map(|entry| entry.tool_name)
        .filter(|name| !still_reviewed(name))
        .collect();
    // What the turn may use, for everything here that opens something to it.
    let access = Arc::new(TurnAccess {
        delegated_session: Default::default(),
        state: state.clone(),
        config: config.clone(),
        agent_config: agent_config.clone(),
        session_metadata: session_metadata.cloned(),
        topic_id,
        active_workspace_attachment_id,
        session_id,
        place: place.cloned(),
        handed_on,
        taken: super::access::SinceItBegan::new(judge, unreviewed),
        logins: Default::default(),
    });
    if let Some(grant) = resumed {
        access.take(grant).await;
    }
    // Where the person has put sandboxed commands behind the recording
    // proxy, what they may reach and the record of it: the listed hosts,
    // then the judge, every attempt an audit event of this session and
    // turn. Otherwise no proxy runs: the network is the host's, or none.
    let egress = (config.sandbox.network == swage_config::SandboxNetwork::Proxy).then(|| {
        crate::egress::turn_egress_setup(
            &config.sandbox.egress_hosts,
            state.storage.clone(),
            session_id,
            turn_id,
            &agent_config.agent_id,
            state.gateway_port,
            Arc::clone(&access),
        )
    });
    let credentials = crate::git_credential::CredentialServer::start(
        state.storage.clone(),
        session_id,
        turn_id,
        Some(agent_config.working_directory.clone()),
    )?;
    // The turn's sandbox, and the policy its commands run under: derived
    // from the record here and again whenever the record's grants change,
    // so each tool call runs under the policy a turn starting at that call
    // would be given (turn/sandbox_policy.rs).
    let turn_sandbox = Arc::new(
        // Boxed: the source owns the turn's whole configuration, which
        // would otherwise sit in every future that builds a dispatcher.
        Box::pin(TurnSandbox::start(
            PolicySource {
                access: Arc::clone(&access),
                skill_files: skill_files.clone(),
                turn_id,
                credentials: Arc::clone(&credentials),
            },
            egress.clone(),
        ))
        .await?,
    );
    let isolation = turn_sandbox.isolation().clone();
    tracing::debug!(backend = ?turn_sandbox.backend(), "selected turn sandbox backend");
    // Python runs under the boundary the turn's shell commands run under:
    // inside bubblewrap under the turn's policy, through the same governor
    // in the permitted fallback (the policy's Landlock rules, where the
    // kernel has Landlock), and plainly on the host only where the turn has
    // no sandbox at all.
    let python_boundary = match turn_sandbox.backend() {
        SandboxBackend::Bubblewrap => {
            crate::tool_executor::PythonBoundary::Sandboxed(Arc::clone(&turn_sandbox))
        }
        SandboxBackend::Fallback => {
            crate::tool_executor::PythonBoundary::Governed(Arc::clone(&turn_sandbox))
        }
        _ => crate::tool_executor::PythonBoundary::Host,
    };
    let policy = turn_sandbox.policy().await?;
    let ssh = if turn_sandbox.runs_tools() && calls_sandboxed(&isolation, device.as_ref()) {
        policy
            .as_ref()
            .and_then(|policy| SandboxedSsh::from_policy(policy.reach()))
    } else {
        None
    };
    // What a process kept from an earlier turn may reach is what this turn
    // may, from the turn's start and not from its first call to the plugin.
    if let (Some(session_id), Some(_)) = (session_id, turn_id) {
        let placement = Arc::new(turn_sandbox.process_placement().await?);
        state.plugins.hold_to(session_id, &placement).await;
    }
    // A plugin's control acts in a conversation outside any turn, and no turn's
    // sites are its own.
    if let Some(session_id) = session_id {
        forget_sites(state, session_id).await;
    }
    let sandbox: Option<Arc<dyn Sandbox>> = turn_sandbox
        .runs_tools()
        .then(|| Arc::clone(&turn_sandbox) as Arc<dyn Sandbox>);
    let sandbox_guard = sandbox
        .as_ref()
        .map(|sandbox| SandboxGuard::new(sandbox.clone()));
    let inner_strategy: Option<Arc<dyn swage_tool::dispatch::ToolExecutionStrategy>> =
        sandbox.as_ref().map(|sandbox| {
            Arc::new(SandboxedExecutor::new(sandbox.clone()))
                as Arc<dyn swage_tool::dispatch::ToolExecutionStrategy>
        });

    let call_policy = swage_tool::session_policy::TurnCallPolicy {
        session: super::workspace::session_policy(config),
        attendance: if agent_config.approval_prompts_enabled {
            super::TurnAttendance::Attended
        } else {
            super::TurnAttendance::Unattended
        },
        sandboxed: calls_sandboxed(&isolation, device.as_ref()),
    };
    let reach = runs_here(device.as_ref())
        .then(|| Arc::clone(&turn_sandbox) as Arc<dyn super::GrantedReach>);
    let environment = Arc::new(DispatcherEnvironment {
        skill_files,
        access: Arc::clone(&access),
        call_policy,
        state: state.clone(),
        plugin_completion_config: Arc::new(config.clone()),
        permissions,
        ws_tx,
        call_hook,
        advertisement_filter: build_gateway_advertisement_filter(device.as_ref(), agent_config),
        device,
        working_directory_source: agent_config.working_directory_source,
        turn_sandbox,
        inner_strategy,
        python_boundary,
        credentials,
        python_egress: egress.filter(|_| isolation != ExecutionIsolation::SandboxDisabled),
    });
    let dispatcher = environment.dispatcher(registry, environment.call_hook.clone(), admission)?;
    let environment_skill_files = environment.skill_files.clone();
    let delegated_tools = session_id.is_none().then(|| DelegatedTools {
        rule_sources: Arc::clone(&rule_sources),
        ssh: ssh.clone(),
        environment,
        base_registry,
        experimentation: config.experimentation.clone(),
    });
    Ok(GatewayDispatcherBuild {
        rule_sources,
        ssh,
        dispatcher,
        sandbox_guard,
        isolation,
        reach,
        access,
        delegated_tools,
        skill_files: environment_skill_files,
    })
}

/// The socket actually passed to commands whose private key directory
/// stays hidden. Check it once per assembly so loading a key between turns
/// takes effect without restarting the gateway.
#[derive(Clone)]
pub(super) struct SandboxedSsh {
    socket: Option<PathBuf>,
}

impl SandboxedSsh {
    fn from_policy(policy: &swage_sandbox::SandboxConfig) -> Option<Self> {
        let ssh = sandbox_path(&PathBuf::from(std::env::var_os("HOME")?).join(".ssh"));
        Self::for_directory(policy, &ssh)
    }

    fn for_directory(policy: &swage_sandbox::SandboxConfig, ssh: &Path) -> Option<Self> {
        if policy
            .read_only_paths
            .iter()
            .chain(&policy.write_paths)
            .any(|path| path == ssh)
        {
            return None;
        }
        Some(Self {
            socket: policy.environment.get("SSH_AUTH_SOCK").map(PathBuf::from),
        })
    }

    pub(super) async fn status_for(
        ssh: Option<&Self>,
        offered: &swage_tool::registry::OfferedTools,
    ) -> Option<swage_context::orientation::SshAgentStatus> {
        let ssh = ssh?;
        if !offered.is_offered("shell") && !offered.is_offered("python_execute") {
            return None;
        }
        Some(crate::ssh_agent::status(ssh.socket.as_deref()).await)
    }
}

/// Sandboxes and their cleanup are provisioned by the caller. A delegated
/// child binds its tool registry once its recorded session and turn exist.
pub(crate) struct DelegatedTools {
    pub(super) rule_sources: Arc<super::ToolRuleSources>,
    pub(super) ssh: Option<SandboxedSsh>,
    environment: Arc<DispatcherEnvironment>,
    base_registry: Arc<swage_tool::registry::ToolRegistry>,
    experimentation: swage_config::model::ExperimentationConfig,
}

impl DelegatedTools {
    /// A child's sandbox is provisioned before its session exists.
    pub(super) fn skill_files(&self) -> &crate::skill::TurnSkillFiles {
        &self.environment.skill_files
    }

    pub(super) fn set_active_skills(&self, skills: &[swage_context::skills::ActiveSkill]) {
        if self.environment.skill_files.set_active(skills) {
            self.environment.state.sandbox_grants.changed();
        }
    }

    pub(super) async fn bind(
        &self,
        session: &swage_storage::Session,
        turn: DelegatedTurn,
        conversation_position: Option<ConversationPosition>,
        call_hook: Option<Arc<dyn swage_tool::dispatch::ToolCallHook>>,
        admission: Option<Arc<crate::session_authority::Admission>>,
    ) -> Result<ToolDispatcher, swage_core::SandboxError> {
        let turn_id = turn.turn_id;
        self.environment
            .turn_sandbox
            .bind_placement(session.id, turn)
            .await?;
        // The build had no session to hold to its placement; this is it.
        let placement = Arc::new(self.environment.turn_sandbox.process_placement().await?);
        self.environment
            .state
            .plugins
            .hold_to(session.id, &placement)
            .await;
        forget_sites(&self.environment.state, session.id).await;
        let mut registry = self
            .base_registry
            .for_agent(&session.agent_id, super::context::audience(&session.origin));
        if self
            .environment
            .device
            .as_ref()
            .is_none_or(|device| device.kind == crate::device::DeviceKind::Local)
        {
            let state = &self.environment.state;
            state
                .plugins
                .register_scoped_tools(
                    &mut registry,
                    state.storage.as_ref(),
                    &self.experimentation,
                    Some(session.topic_id),
                    Some(CompletionAttribution {
                        session_id: session.id,
                        turn_id: Some(turn_id),
                    }),
                    conversation_position,
                    |name| tool_permission_offers(&self.environment.permissions, name),
                )
                .await;
        }
        self.environment.dispatcher(
            Arc::new(registry),
            call_hook.or_else(|| self.environment.call_hook.clone()),
            admission,
        )
    }
}

struct DispatcherEnvironment {
    skill_files: crate::skill::TurnSkillFiles,
    access: Arc<TurnAccess>,
    call_policy: swage_tool::session_policy::TurnCallPolicy,
    state: AppState,
    plugin_completion_config: Arc<swage_config::ResolvedConfig>,
    permissions: swage_tool::permission::PermissionConfig,
    ws_tx: mpsc::UnboundedSender<ServerEvent>,
    device: Option<crate::device::RegisteredDevice>,
    /// Where the turn's working folder came from.
    working_directory_source: Option<super::ToolRootSource>,
    call_hook: Option<Arc<dyn swage_tool::dispatch::ToolCallHook>>,
    advertisement_filter: Option<Arc<GatewayToolAdvertisementFilter>>,
    turn_sandbox: Arc<TurnSandbox>,
    inner_strategy: Option<Arc<dyn swage_tool::dispatch::ToolExecutionStrategy>>,
    python_boundary: crate::tool_executor::PythonBoundary,
    credentials: Arc<crate::git_credential::CredentialServer>,
    python_egress: Option<swage_sandbox::EgressSetup>,
}

impl DispatcherEnvironment {
    /// The turn's dispatcher over `registry`, with `call_hook` seeing the
    /// calls the model raises and the calls a program it runs makes.
    fn dispatcher(
        &self,
        registry: Arc<swage_tool::registry::ToolRegistry>,
        call_hook: Option<Arc<dyn swage_tool::dispatch::ToolCallHook>>,
        admission: Option<Arc<crate::session_authority::Admission>>,
    ) -> Result<ToolDispatcher, swage_core::SandboxError> {
        let state = &self.state;
        let call_policy = self.call_policy;
        let permissions = self.permissions.clone();
        // Only now do we know whether this machine will run a command
        // inside the requested sandbox, and which shells it can run.
        let mut registry = registry;
        let mut hidden = shells_with_no_use(
            &registry,
            &permissions,
            call_policy,
            self.advertisement_filter.as_deref(),
        )
        .peekable();
        if hidden.peek().is_some() {
            Arc::make_mut(&mut registry).leave_unlisted(hidden.map(str::to_owned));
        }
        let strategy = || {
            GatewayExecutionStrategy::new(
                self.inner_strategy.clone(),
                self.ws_tx.clone(),
                self.device.clone(),
                Arc::clone(&state.secret_manager),
                Arc::clone(&state.storage),
                Some(state.clone()),
            )
            .with_working_folder_from(self.working_directory_source)
            .with_skill_files(self.skill_files.clone())
            .with_access(Arc::clone(&self.access))
            .with_plugin_completion_config(Arc::clone(&self.plugin_completion_config))
            .with_admission(admission.clone())
            .with_turn_sandbox(Arc::clone(&self.turn_sandbox))
            .with_call_policy(call_policy)
        };
        // Bind to the scope after plugins join, before deriving the nested
        // registries. The opening decides what fits once it has the schemas.
        let registry = if self.advertisement_filter.is_none()
            && tool_permission_offers(&permissions, swage_context::tool_discovery::SEARCH_TOOL)
        {
            let mut scoped = registry.withholding(&[]);
            let view = ToolDispatcher::new(
                registry,
                permissions.clone(),
                Arc::new(RateLimiter::new()),
                RateLimitConfig::default(),
                Arc::new(LeakDetector::default()),
                false,
            )
            .with_call_policy(call_policy)
            .with_execution_strategy(Arc::new(strategy()));
            let register =
                if tool_permission_offers(&permissions, swage_context::tool_discovery::HELP_TOOL) {
                    super::discovery::register
                } else {
                    super::discovery::register_search
                };
            register(&mut scoped, Arc::new(view)).map_err(|error| {
                swage_core::SandboxError::SpawnFailed {
                    message: error.to_string(),
                }
            })?;
            Arc::new(scoped)
        } else {
            registry
        };
        let dispatcher = ToolDispatcher::new(
            Arc::clone(&registry),
            permissions.clone(),
            Arc::new(RateLimiter::new()),
            RateLimitConfig::default(),
            Arc::new(LeakDetector::default()),
            false,
        )
        .with_call_policy(call_policy);
        // The plugin hooks the turn's revision attaches at `tool_call` see
        // every call the model raises before the gates — a rewrite is what the
        // gates then check, as if the model had raised it.
        let dispatcher = match call_hook.clone() {
            Some(hook) => dispatcher.with_call_hook(hook),
            None => dispatcher,
        };

        let advertisement_filter = self.advertisement_filter.clone();
        let dispatcher = match advertisement_filter {
            Some(filter) => dispatcher.with_advertisement_filter(filter),
            None => dispatcher,
        };

        // Calls a host-side tool makes on the session's behalf — a plugin's
        // `callTool` — run through a dispatcher of the same registry and
        // permissions over a strategy of the same shape, so they meet the gates
        // the model's own calls meet. Python can call its built-in helpers,
        // whose registry excludes Python itself. This dispatcher lacks the
        // `tool_call` hook: that point sees the model's calls, and a plugin's
        // own call waiting on a hook served by the same isolate — which runs
        // one invocation at a time — would wait on itself.
        let session_dispatcher_base = ToolDispatcher::new(
            registry,
            permissions.clone(),
            Arc::new(RateLimiter::new()),
            RateLimitConfig::default(),
            Arc::new(LeakDetector::default()),
            false,
        )
        .with_call_policy(call_policy);
        let session_dispatcher_base = match &self.advertisement_filter {
            Some(filter) => session_dispatcher_base.with_advertisement_filter(filter.clone()),
            None => session_dispatcher_base,
        };
        // Calls from Python inherit the same permissions and question
        // policy as calls that come directly from the model.
        let nested_registry = Arc::new(
            dispatcher
                .registry()
                .withholding(&["python_execute".to_owned()]),
        );
        let python_execution = |call_hook: Option<Arc<dyn swage_tool::dispatch::ToolCallHook>>| {
            let nested_dispatcher = ToolDispatcher::new(
                Arc::clone(&nested_registry),
                permissions.clone(),
                Arc::new(RateLimiter::new()),
                RateLimitConfig::default(),
                Arc::new(LeakDetector::default()),
                false,
            )
            .with_call_policy(call_policy)
            .with_execution_strategy(Arc::new(strategy()));
            let nested_dispatcher = match call_hook {
                Some(hook) => nested_dispatcher.with_call_hook(hook),
                None => nested_dispatcher,
            };
            let tools = &self.plugin_completion_config.runtime.tools;
            crate::tool_executor::PythonExecution {
                timeout: std::time::Duration::from_secs(tools.python_execute.timeout_secs),
                max_output_bytes: tools.max_output_bytes,
                boundary: self.python_boundary.clone(),
                egress: self.python_egress.clone(),
                dispatcher: Arc::new(nested_dispatcher),
                credentials: Arc::clone(&self.credentials),
            }
        };

        // A program the model runs makes its calls on the model's behalf,
        // so they meet the `tool_call` hooks the model's own calls meet. A
        // program a plugin's call runs does not: like the plugin's other
        // calls, a hook served by the plugin's own isolate would wait on it.
        let session_dispatcher = Arc::new(session_dispatcher_base.with_execution_strategy(
            Arc::new(strategy().with_python_execution(python_execution(None))),
        ));
        Ok(dispatcher.with_execution_strategy(Arc::new(
            strategy()
                .with_python_execution(python_execution(call_hook))
                .with_session_dispatcher(session_dispatcher),
        )))
    }
}

/// The scopes a build runs under: its topic and its agent, whose own
/// configuration files overlay the install's.
pub(crate) struct BuildScopes<'a> {
    pub(crate) topic_id: Option<Uuid>,
    pub(crate) agent_id: &'a str,
}

/// Whom the audit a build leaves belongs to, which is not always the session
/// the build executes in: a delegated child runs with no session of its own,
/// yet its build's records belong to the session and turn that asked for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct BuildAuditOwner {
    /// The session the records are filed under — the one a session filter
    /// over the trail finds them by. None only for an external request no
    /// turn of any session stands behind.
    pub(crate) session_id: Option<Uuid>,
    pub(crate) subject: BuildAuditSubject,
}

/// The entity a build's audit records are about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BuildAuditSubject {
    /// The turn the build was made for; for a delegated child, the sender's.
    Turn(Uuid),
    /// The agent message that asked for the build, where no turn did: an
    /// external delegate request sent without a sender turn.
    AgentMessage(Uuid),
    /// The session itself, for a build no turn or message asked for: a
    /// plugin reply control's tools.
    Session(Uuid),
    /// The schedule run whose script the build runs, which has a session
    /// only where its schedule continues one.
    ScheduleRun(Uuid),
}

impl BuildAuditOwner {
    pub(crate) fn turn(session_id: Option<Uuid>, turn_id: Uuid) -> Self {
        Self {
            session_id,
            subject: BuildAuditSubject::Turn(turn_id),
        }
    }

    pub(crate) fn session(session_id: Uuid) -> Self {
        Self {
            session_id: Some(session_id),
            subject: BuildAuditSubject::Session(session_id),
        }
    }

    pub(crate) fn entity(self) -> (&'static str, String) {
        match self.subject {
            BuildAuditSubject::Turn(id) => ("turn", id.to_string()),
            BuildAuditSubject::AgentMessage(id) => ("agent_message", id.to_string()),
            BuildAuditSubject::Session(id) => ("session", id.to_string()),
            BuildAuditSubject::ScheduleRun(id) => ("schedule_run", id.to_string()),
        }
    }
}

/// The audit a build leaves before anything runs in it: a degraded
/// sandbox's event, and any change the configuration files of the scopes it
/// runs under hold that the trail does not yet record.
pub(crate) async fn record_build_audit(
    state: &AppState,
    isolation: &ExecutionIsolation,
    execution_context: &'static str,
    owner: BuildAuditOwner,
    scopes: BuildScopes<'_>,
) -> Result<(), swage_core::GatewayError> {
    record_degraded_execution(state, isolation, execution_context, owner).await?;
    crate::security_settings::record_relaxations_set_in_files(
        state,
        scopes.topic_id,
        scopes.agent_id,
    )
    .await
}

/// Record in the audit trail that a build's tools run without the sandbox
/// they were meant to have: `execution_isolation_degraded` with its reason.
/// A sandboxed build records nothing here, and neither does one whose
/// sandbox the configuration switched off: that relaxation is recorded once,
/// where the person made it, and each turn's own boundary reads
/// `sandbox_disabled`.
pub(crate) async fn record_degraded_execution(
    state: &AppState,
    isolation: &ExecutionIsolation,
    execution_context: &'static str,
    owner: BuildAuditOwner,
) -> Result<(), swage_core::GatewayError> {
    let ExecutionIsolation::Degraded { reason } = isolation else {
        return Ok(());
    };
    let (entity_kind, entity_id) = owner.entity();
    state
        .storage
        .create_audit_event(swage_storage::NewAuditEvent {
            id: format!("sandbox-degradation-{}", Uuid::new_v4()),
            session_id: owner.session_id,
            entity_kind: entity_kind.into(),
            entity_id,
            event_kind: "execution_isolation_degraded".into(),
            summary: "Execution isolation was degraded".into(),
            metadata: serde_json::json!({
                "execution_context": execution_context,
                "reason": reason,
            }),
        })
        .await?;
    Ok(())
}

/// Record in the audit trail that a build's sandbox could not be set up:
/// `sandbox_setup_failed` with the error and the agent the build was for,
/// under the build's owner — for a delegated child, the sender's session and
/// turn, or the external message that asked for it. It claims no execution:
/// a turn the person then lets run without the sandbox records
/// `execution_isolation_degraded` when its unsandboxed dispatcher is built,
/// and one that is refused, declined, expires unanswered or is cancelled
/// records nothing more here.
pub(crate) async fn record_sandbox_setup_failure(
    state: &AppState,
    error: &swage_core::SandboxError,
    execution_context: &'static str,
    owner: BuildAuditOwner,
    agent_id: &str,
) -> Result<(), swage_core::GatewayError> {
    let (entity_kind, entity_id) = owner.entity();
    state
        .storage
        .create_audit_event(swage_storage::NewAuditEvent {
            id: format!("sandbox-setup-failure-{}", Uuid::new_v4()),
            session_id: owner.session_id,
            entity_kind: entity_kind.into(),
            entity_id,
            event_kind: "sandbox_setup_failed".into(),
            summary: "The sandbox could not be set up".into(),
            metadata: serde_json::json!({
                "execution_context": execution_context,
                "agent_id": agent_id,
                "error": error.to_string(),
            }),
        })
        .await?;
    Ok(())
}

/// The dispatcher's call hook for a turn: the plugin hooks attached at
/// `tool_call`, in the revision's order, each handed the call with
/// registered secrets masked and each rewrite or refusal recorded to the
/// audit trail under `session_id`, and the captured revision's steps around tool
/// dispatch, bound to `turn` when the turn is known. A call they leave on a
/// tool other than the one the model chose (`choices`, as the turn's steps
/// after the model call left it) goes on with registered secrets masked.
pub(crate) fn call_hook_for(
    state: &AppState,
    hooks: Vec<(
        swage_protocol::client::turn_graph::HookMode,
        crate::plugin::slot::PluginSlot,
    )>,
    session_id: Option<Uuid>,
    graph: &Arc<crate::turn_graph::ActiveGraph>,
    turn: Option<&crate::turn_graph::steps::StepTurn<'_>>,
    choices: &crate::turn_graph::model_call::ModelChoices,
) -> Option<Arc<dyn swage_tool::dispatch::ToolCallHook>> {
    let hooks = (!hooks.is_empty()).then(|| {
        Arc::new(crate::plugin::slot::PluginCallHook::new(
            hooks,
            Some(crate::plugin::slot::audit_call_hook_recorder(
                state.clone(),
                session_id,
            )),
            state.storage.registered_secret_values(),
        )) as Arc<dyn swage_tool::dispatch::ToolCallHook>
    });
    let inner = match turn {
        Some(turn) => crate::turn_graph::tool_dispatch::ToolDispatchSite::for_turn(
            hooks,
            Arc::clone(graph),
            crate::turn_graph::steps::StepRunner::for_turn(
                state,
                swage_protocol::client::turn_graph::TurnSlot::ToolDispatch.as_str(),
                turn,
            ),
        ),
        None => hooks,
    }?;
    Some(Arc::new(
        crate::turn_graph::tool_dispatch::ModelChoiceGuard::new(
            inner,
            choices.clone(),
            state.storage.registered_secret_values(),
        ),
    ))
}

/// The tools and grants the model will be offered on this turn, read before
/// the turn's dispatcher exists — context is assembled first, and text in it
/// that names a tool must not name one the model cannot call. The gates are
/// the ones the turn applies: the tool registered for the agent
/// (`ToolRegistry::for_agent`), permitted by the resolved config with this
/// session's remembered answers (`build_permission_config`, as the dispatcher
/// build builds it), and admitted by the device advertisement filter for the
/// session's host (`build_gateway_advertisement_filter`). A granted tool that
/// still needs approval is offered: the turn asks when it is called. Where
/// the dispatcher already exists, ask it (`ToolDispatcher::offered`)
/// instead.
pub(crate) fn turn_offered_tools(
    state: &AppState,
    config: &swage_config::ResolvedConfig,
    agent_config: &AgentConfig,
    registry: &swage_tool::registry::ToolRegistry,
    device: Option<&crate::device::RegisteredDevice>,
    remembered_answers: &crate::question::SessionAnswers,
) -> swage_tool::registry::OfferedTools {
    let filter = build_gateway_advertisement_filter(device, agent_config);
    offered_from(state, config, registry, remembered_answers, filter)
}

fn offered_from(
    state: &AppState,
    config: &swage_config::ResolvedConfig,
    registry: &swage_tool::registry::ToolRegistry,
    remembered_answers: &crate::question::SessionAnswers,
    filter: Option<Arc<GatewayToolAdvertisementFilter>>,
) -> swage_tool::registry::OfferedTools {
    if super::runtime_launch::tools_withheld(config).is_some() {
        return swage_tool::registry::OfferedTools::default();
    }
    let permissions = build_permission_config(
        config,
        &state.active_config(),
        remembered_answers,
        registry,
        &state.tool_names(),
    );
    registry.offered(
        |name, key| {
            registry.is_listed(name)
                && registry
                    .get(name)
                    .is_some_and(|tool| tool.offers_grant(key))
                && swage_tool::permission::check_permission(&permissions, key).is_ok()
        },
        |tool| filter.as_ref().is_none_or(|filter| filter(tool)),
    )
}

/// The built-in tools a member of a workflow's board would be offered if a
/// turn of its opened now, under `config`. A worker has no paired device, and
/// a plugin's tools are left out. An answer the person gave can settle a
/// question about a tool and never whether the tool is offered.
pub(crate) fn board_member_tools(
    state: &AppState,
    config: &swage_config::ResolvedConfig,
    agent_id: &str,
) -> swage_tool::registry::OfferedTools {
    let registry = scoped_builtin_registry(
        state.active_tool_dispatcher().registry(),
        &state.active_config().runtime.tools,
        config,
        true,
        None,
        true,
    )
    .for_agent(agent_id, Audience::Other);
    offered_from(state, config, &registry, &Default::default(), None)
}

/// Whether the grants reach the tool `name`, asked about or not.
fn tool_permission_offers(
    permissions: &swage_tool::permission::PermissionConfig,
    name: &str,
) -> bool {
    swage_tool::operation::of_tool(name)
        .any(|key| swage_tool::permission::check_permission(permissions, key).is_ok())
}

/// Build a dispatcher for a turn nobody attends — a delegated child — whose
/// audit belongs to `audit_owner` rather than to the session it executes in.
/// A build refused because its sandbox cannot be set up records
/// `sandbox_setup_failed`; one that runs without the sandbox, as the
/// configuration allows, records `execution_isolation_degraded`.
/// Whether a turn's calls run inside the gateway's sandbox: only where it
/// isolates them and no remote device runs them instead, since a device
/// runs every call itself, outside that sandbox.
fn calls_sandboxed(
    isolation: &ExecutionIsolation,
    device: Option<&crate::device::RegisteredDevice>,
) -> bool {
    *isolation == ExecutionIsolation::Isolated && runs_here(device)
}

/// Whether a turn's calls run on this machine, not on a remote device.
fn runs_here(device: Option<&crate::device::RegisteredDevice>) -> bool {
    device.is_none_or(|host| host.kind == crate::device::DeviceKind::Local)
}

pub(crate) async fn build_gateway_dispatcher_for_unattended_execution(
    state: &AppState,
    request: GatewayDispatcherRequest<'_>,
    execution_context: &'static str,
    audit_owner: BuildAuditOwner,
) -> Result<GatewayDispatcherBuild, swage_core::GatewayError> {
    let session_id = request.session_id;
    let turn_id = request.turn_id;
    let topic_id = request.topic_id;
    let agent_id = request.agent_config.agent_id.clone();
    // A delegated child resolves its hooks when its own session and turn
    // exist, using the same graph revision as its context program. A
    // schedule's script may have no session, now or later, and its command
    // passes the hooks its agent's commands pass.
    let resolves_hooks_here =
        session_id.is_some() || matches!(audit_owner.subject, BuildAuditSubject::ScheduleRun(_));
    let request = if request.call_hook.is_none() && resolves_hooks_here {
        let graph = state.turn_graph.served(topic_id).await;
        let provider =
            crate::startup::conversation_completion_provider(state, request.config).await;
        let hooks = crate::plugin::slot::hooks_for_turn(
            state,
            &graph,
            swage_protocol::client::turn_graph::HookPoint::ToolCall,
            &crate::plugin::slot::slot_context(
                session_id,
                &request.agent_config.agent_id,
                &request.agent_config.working_directory,
            ),
            &crate::plugin::slot::HookTurn {
                topic_id,
                config: request.config,
                turn_id,
                provider: &provider,
                stop: None,
            },
        )
        .await;
        let context = crate::plugin::slot::slot_context(
            session_id,
            &request.agent_config.agent_id,
            &request.agent_config.working_directory,
        );
        let step_turn = match (session_id, turn_id, topic_id) {
            (Some(session_id), Some(turn_id), Some(topic_id)) => {
                Some(crate::turn_graph::steps::StepTurn {
                    config: request.config,
                    context: &context,
                    topic_id,
                    session_id,
                    turn_id,
                    graph_revision: graph.revision,
                    provider: &provider,
                    stop: None,
                    failures: None,
                })
            }
            _ => None,
        };
        // No step after a model call precedes an unattended dispatch here,
        // so the tool each call raises is the model's own.
        let call_hook = call_hook_for(
            state,
            hooks.attached,
            session_id,
            &graph,
            step_turn.as_ref(),
            &crate::turn_graph::model_call::ModelChoices::default(),
        );
        GatewayDispatcherRequest {
            call_hook,
            ..request
        }
    } else {
        request
    };
    let build = match build_gateway_dispatcher(state, request).await {
        Ok(build) => build,
        Err(error) => {
            record_sandbox_setup_failure(state, &error, execution_context, audit_owner, &agent_id)
                .await?;
            return Err(swage_core::GatewayError::ConfigError(error.to_string()));
        }
    };
    // The audit owner's turn is the sender's, not the child's, so no turn row
    // is stamped here: a turn's own boundary is written where its dispatcher
    // settles for it (dispatcher_settlement.rs), never from a build made on
    // its behalf.
    record_build_audit(
        state,
        &build.isolation,
        execution_context,
        audit_owner,
        BuildScopes {
            topic_id,
            agent_id: &agent_id,
        },
    )
    .await?;
    Ok(build)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "multi_thread")]
    async fn a_topics_tool_settings_reach_the_dispatcher() {
        use axum::{Json, Router, routing::get};
        use serde_json::json;
        use swage_config::SearchProviderConfig;
        use swage_core::ScopeLocation;
        use swage_protocol::client::settings::SearchBackend;

        let root = tempfile::tempdir().unwrap();
        let storage = Arc::new(crate::test_support::MockStorage::new());
        let (mut state, session_id) = crate::test_support::make_state_with_storage_and_root(
            Vec::new(),
            storage.clone(),
            Some(root.path().to_owned()),
        )
        .await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let search_result = |title: &'static str| async move {
            Json(json!({"results": [{"title": title, "url": "https://result.invalid"}]}))
        };
        let app = Router::new()
            .route(
                "/install/search",
                get(move || search_result("install backend")),
            )
            .route("/topic/search", get(move || search_result("topic backend")));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        state.config.runtime.tools.permissions.deny = vec!["file_read".into()];
        let mut running = state.active_config();
        running.sandbox.enabled = false;
        running.runtime.tools.permissions.allow = vec!["*".into()];
        running.runtime.tools.permissions.require_approval.clear();
        running.runtime.tools.permissions.deny = vec!["file_w*".into()];
        running.runtime.tools.search = Some(SearchProviderConfig {
            provider_type: SearchBackend::SearxNg,
            base_url: format!("{endpoint}/install"),
        });
        let dispatcher =
            crate::startup::build_tool_dispatcher_with_browser(&running, storage, false);
        state.replace_runtime(running, state.active_provider(), dispatcher);
        assert!(
            state
                .active_tool_dispatcher()
                .registry()
                .get("python_execute")
                .is_some()
        );

        let scope = ScopeLocation::topic("tools");
        let topic_path = scope.data_dir(root.path());
        std::fs::create_dir_all(&topic_path).unwrap();
        std::fs::write(
            topic_path.join("config.toml"),
            format!("[tools]\nmax_output_bytes = 24\ndeny = []\n[tools.search]\nbase_url = \"{endpoint}/topic\"\n[tools.python_execute]\nenabled = false\n"),
        )
        .unwrap();
        let effective = super::super::load_session_config(&state, &scope, "gateway").unwrap();
        let agent_config = AgentConfig::new("gateway").with_tool_root(
            root.path(),
            vec![root.path().to_owned()],
            crate::turn::ToolRootSource::ManagedScratch,
        );
        let (ws_tx, _ws_rx) = mpsc::unbounded_channel();
        let build = build_gateway_dispatcher(
            &state,
            GatewayDispatcherRequest {
                place: None,
                admission: None,
                tool_surface: None,
                browser: None,
                config: &effective,
                agent_config: &agent_config,
                session_metadata: None,
                topic_id: None,
                active_workspace_attachment_id: None,
                ws_tx,
                session_id: Some(session_id),
                turn_id: Some(Uuid::new_v4()),
                call_hook: None,
                conversation_position: None,
                handed_on: None,
            },
        )
        .await
        .unwrap();
        let mut ctx = swage_tool::context::MockToolContext::new("gateway", session_id.to_string());
        ctx.working_directory = root.path().to_owned();
        std::fs::write(
            root.path().join("long-filename-for-a-topic.txt"),
            "match ".repeat(20),
        )
        .unwrap();
        let page = build
            .dispatcher
            .dispatch(
                "file_read",
                json!({"path":"long-filename-for-a-topic.txt"}),
                &ctx,
                "gateway",
            )
            .await
            .unwrap()
            .result;
        assert_eq!(page["next_offset_bytes"], 24, "{page}");
        let result = build
            .dispatcher
            .dispatch("web_search", json!({"query": "scope"}), &ctx, "gateway")
            .await
            .unwrap();
        server.abort();
        let reached_topic = result.result["output"]
            .as_str()
            .unwrap()
            .contains("topic backend");
        let offered = build.dispatcher.offered_tools();
        let execution = build
            .dispatcher
            .dispatch(
                "python_execute",
                json!({"code": "print(1)"}),
                &ctx,
                "gateway",
            )
            .await;
        let python_withheld = matches!(execution, Err(swage_core::ToolError::NotFound { .. }));
        let denied_write = build
            .dispatcher
            .dispatch(
                "file_write",
                json!({"path": "probe", "content": "denied"}),
                &ctx,
                "gateway",
            )
            .await;
        let denied_write = denied_write.unwrap_err().to_string();
        assert!(denied_write.contains("tool:file_write"), "{denied_write}");
        assert!(
            reached_topic
                && !offered.contains("python_execute")
                && python_withheld
                && offered.contains("file_read")
                && !offered.contains("file_write"),
            "topic search: {reached_topic}, offered: {offered:?}, Python withheld: {python_withheld}"
        );
    }

    use crate::test_support::{MockStorage, make_state_with_session};

    #[test]
    fn a_remote_devices_calls_are_never_counted_as_sandboxed() {
        let device = |kind| crate::device::RegisteredDevice {
            device_id: "device-a".into(),
            label: None,
            kind,
            shared_token_secret_ref: None,
            workspace_root: "/work".into(),
            workspace_roots: vec!["/work".into()],
            capabilities: vec![],
            registered_at: chrono::Utc::now(),
        };
        let isolated = ExecutionIsolation::Isolated;
        assert!(calls_sandboxed(&isolated, None));
        assert!(calls_sandboxed(
            &isolated,
            Some(&device(crate::device::DeviceKind::Local))
        ));
        assert!(!calls_sandboxed(
            &isolated,
            Some(&device(crate::device::DeviceKind::AttachedDevice))
        ));
        assert!(!calls_sandboxed(&ExecutionIsolation::SandboxDisabled, None));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_helpers_proxy_uses_its_turn_for_the_question_and_both_records() {
        use swage_sandbox::{EgressConnection, EgressRequest};
        let (state, session_id) = crate::test_support::make_state_with_storage_and_root(
            vec![],
            Arc::new(swage_storage::SqliteStorage::in_memory().unwrap()),
            None,
        )
        .await;
        let state = state.with_test_sandbox();
        let session = state
            .storage
            .get_session(session_id)
            .await
            .unwrap()
            .unwrap();
        let sender = Uuid::new_v4();
        let mut config = state.active_config();
        config.sandbox.network = swage_config::SandboxNetwork::Proxy;
        let root = tempfile::tempdir().unwrap();
        let agent = AgentConfig::new(&session.agent_id).with_tool_root(
            root.path(),
            vec![root.path().to_owned()],
            crate::turn::ToolRootSource::ManagedScratch,
        );
        let (ws_tx, _rx) = mpsc::unbounded_channel();
        let build = Box::pin(build_gateway_dispatcher(
            &state,
            GatewayDispatcherRequest {
                place: None,
                admission: None,
                tool_surface: None,
                browser: None,
                config: &config,
                agent_config: &agent,
                session_metadata: None,
                topic_id: Some(session.topic_id),
                active_workspace_attachment_id: None,
                ws_tx,
                session_id: None,
                turn_id: Some(sender),
                call_hook: None,
                conversation_position: None,
                handed_on: None,
            },
        ))
        .await
        .unwrap();
        let tools = build.delegated_tools.unwrap();
        let setup = tools.environment.python_egress.as_ref().unwrap();
        let turn_id = crate::automated_turn::create_placeholder_turn(
            &state,
            session_id,
            &session.agent_id,
            "read the news",
        )
        .await
        .unwrap();
        crate::fixtures::install_judge(
            &state,
            &format!(
                r#"{{
            decision: request.session_id === "{session_id}" && request.turn_id === "{turn_id}"
                && request.task === "read the news" ? "allow" : "refuse",
            confident:true, reason:"check brief"
        }}"#
            ),
        )
        .await;
        let stop = tokio_util::sync::CancellationToken::new();
        let child = DelegatedTurn::new(
            &state,
            &session,
            turn_id,
            &state.turn_graph.active(),
            &crate::plugin::invocation::TurnStop::current(&stop),
        );
        let _dispatcher = Box::pin(tools.bind(&session, child, None, None, None))
            .await
            .unwrap();
        let site = EgressRequest {
            host: "news.example.org".into(),
            port: 443,
        };
        let verdict = setup.policy.decide(&site).await;
        setup
            .recorder
            .record(EgressConnection {
                host: site.host.clone(),
                port: 443,
                method: "CONNECT".into(),
                verdict: verdict.clone(),
            })
            .await
            .unwrap();
        let events = state.storage.list_audit_events().await.unwrap();
        let connection = events
            .iter()
            .find(|e| e.event_kind == "egress_connection")
            .unwrap();
        assert_eq!(
            (
                connection.session_id,
                &connection.entity_id,
                verdict.is_allowed()
            ),
            (Some(session_id), &turn_id.to_string(), true),
            "sender {sender}, {verdict:?}"
        );
        assert!(events.iter().any(|e| e.event_kind == "request_judged"
            && e.session_id == Some(session_id)
            && e.entity_id == turn_id.to_string()));
        // Listing a site after the child starts takes precedence over
        // the same plugin that just allowed it.
        crate::security_settings::save_security_settings(
            &state,
            swage_protocol::client::security_settings::SettingsScope::Install,
            serde_json::from_value(serde_json::json!({"waits_for_yes": ["site:news.example.org"]}))
                .unwrap(),
            crate::config_change::ConfigChangeCaller::OPERATOR_HTTP,
        )
        .await
        .unwrap();
        let since = chrono::DateTime::UNIX_EPOCH;
        let verdict = setup.policy.decide(&site).await;
        assert!(!verdict.is_allowed());
        setup
            .recorder
            .record(EgressConnection {
                host: site.host.clone(),
                port: site.port,
                method: "CONNECT".into(),
                verdict,
            })
            .await
            .unwrap();
        let refused = tools
            .environment
            .turn_sandbox
            .hosts_refused_since(since)
            .await;
        assert_eq!(refused.len(), 1);
        assert_eq!(refused[0].0, site.host);
        let another = EgressRequest {
            host: "another.example.org".into(),
            port: 443,
        };
        assert!(setup.policy.decide(&another).await.is_allowed());
        stop.cancel();
        assert!(!setup.policy.decide(&another).await.is_allowed());
        build.sandbox_guard.unwrap().shutdown().await.unwrap();
    }

    /// A build made for a delegated or other unattended turn follows the
    /// session preset as a turn's own does: unrestricted starts no sandbox.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_unrestricted_build_starts_no_sandbox_wherever_it_is_made() {
        let (state, session_id) = make_state_with_session(Vec::new()).await;
        let root = tempfile::tempdir().unwrap();
        let mut config = swage_config::ResolvedConfig::default();
        config.sandbox.enabled = true;
        config.permission_preset =
            swage_protocol::client::permission::PermissionPreset::Unrestricted;
        let agent_config = AgentConfig::new("gateway")
            .with_workspace(root.path(), vec![root.path().to_path_buf()]);
        let (ws_tx, _ws_rx) = mpsc::unbounded_channel();
        let turn_id = Uuid::new_v4();
        let build = build_gateway_dispatcher_for_unattended_execution(
            &state,
            GatewayDispatcherRequest {
                place: None,
                admission: None,
                tool_surface: None,
                browser: None,
                config: &config,
                agent_config: &agent_config,
                session_metadata: None,
                topic_id: None,
                active_workspace_attachment_id: None,
                ws_tx,
                session_id: Some(session_id),
                turn_id: Some(turn_id),
                call_hook: None,
                conversation_position: None,
                handed_on: None,
            },
            "delegated turn",
            BuildAuditOwner::turn(Some(session_id), turn_id),
        )
        .await
        .expect("an unrestricted build needs no sandbox");
        assert_eq!(build.isolation, ExecutionIsolation::SandboxDisabled);
        assert!(!build.dispatcher.call_policy().unwrap().sandboxed);
    }

    // Environment changes are confined to a subprocess, away from other tests.
    fn run_dispatcher_environment_case(name: &str, no_home: bool) -> bool {
        if std::env::var_os("SWAGE_DISPATCHER_REGRESSION_CHILD").is_some() {
            return true;
        }
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", name, "--nocapture"])
            .env("SWAGE_DISPATCHER_REGRESSION_CHILD", "1");
        if no_home {
            command.env_remove("HOME");
        } else {
            let runtime = swage_python::runtime_resolver::ResolvedPythonRuntime::resolve(
                &swage_config::model::PythonExecuteToolConfig::default(),
            )
            .unwrap();
            command
                .env("SWAGE_TEST_PYTHON", runtime.executable_path)
                .env("PATH", "");
        }
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "environment case failed:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        false
    }

    async fn environment_case_dispatcher(config: swage_config::ResolvedConfig, python: bool) {
        let root = tempfile::tempdir().unwrap();
        let (state, session_id) = crate::test_support::make_state_with_storage_and_root(
            Vec::new(),
            Arc::new(MockStorage::new()),
            Some(root.path().to_owned()),
        )
        .await;
        let tool: Arc<dyn Tool> = if python {
            let runtime = Arc::new(
                swage_python::PythonWorkerRuntime::new(config.runtime.tools.python_execute.clone())
                    .unwrap(),
            );
            let pool = swage_python::WorkerPool::new(runtime.clone(), true).unwrap();
            Arc::new(crate::tool::python_execute::PythonExecuteTool::new(
                runtime,
                pool,
                state.storage.clone(),
            ))
        } else {
            Arc::new(crate::tool::shell::ShellTool {
                timeout: std::time::Duration::from_secs(5),
                max_output_bytes: 1024,
                environment: crate::tool::shell::ShellEnvironment::Inherited,
            })
        };
        *state.runtime_tool_dispatcher.write().unwrap() =
            Arc::new(ToolDispatcher::allow_all(vec![tool]));
        let agent_config =
            AgentConfig::new("gateway").with_workspace(root.path(), vec![root.path().to_owned()]);
        let (ws_tx, _ws_rx) = mpsc::unbounded_channel();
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
                topic_id: None,
                active_workspace_attachment_id: None,
                ws_tx,
                session_id: Some(session_id),
                turn_id: Some(Uuid::new_v4()),
                call_hook: None,
                conversation_position: None,
                handed_on: None,
            },
        )
        .await
        .expect("unsandboxed dispatcher must build without HOME");
        assert!(build.sandbox_guard.is_none());
        let mut ctx = swage_tool::context::MockToolContext::new("gateway", session_id.to_string());
        ctx.working_directory = root.path().to_owned();
        ctx.allowed_paths = vec![root.path().to_owned()];
        ctx.turn_id = Some(Uuid::new_v4());
        ctx.call_id = Some("environment-check".into());
        let (name, params) = if python {
            assert!(swage_sandbox::find_bwrap().is_err());
            (
                "python_execute",
                serde_json::json!({"code": "print(6 * 7)"}),
            )
        } else {
            ("shell", serde_json::json!({"command": "printf 42"}))
        };
        let result = build
            .dispatcher
            .dispatch(name, params, &ctx, "gateway")
            .await;
        assert!(result.is_ok(), "unsandboxed tool must run: {result:?}");
        assert_eq!(
            result.unwrap().result["output"].as_str().unwrap().trim(),
            "42"
        );
    }

    #[test]
    fn no_home_unsandboxed_dispatcher_runs_tools() {
        if !run_dispatcher_environment_case(
            "turn::dispatcher::tests::no_home_unsandboxed_dispatcher_runs_tools",
            true,
        ) {
            return;
        }
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            for python_enabled in [true, false] {
                let mut config = swage_config::ResolvedConfig::default();
                config.sandbox.enabled = false;
                config.runtime.tools.python_execute.enabled = python_enabled;
                config.dangerously_skip_permissions = true;
                environment_case_dispatcher(config, false).await;
            }
        });
    }

    #[test]
    fn sandbox_disabled_python_runs_without_bubblewrap() {
        if !run_dispatcher_environment_case(
            "turn::dispatcher::tests::sandbox_disabled_python_runs_without_bubblewrap",
            false,
        ) {
            return;
        }
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            // The person switched the sandbox off: Python runs as the shell
            // does.
            let mut config = swage_config::ResolvedConfig::default();
            config.sandbox.enabled = false;
            config.runtime.tools.python_execute.enabled = true;
            config.runtime.tools.python_execute.warm_target = 0;
            config.runtime.tools.python_execute.runtime_path =
                Some(std::env::var("SWAGE_TEST_PYTHON").unwrap());
            config.dangerously_skip_permissions = true;
            environment_case_dispatcher(config, true).await;
        });
    }

    /// A turn permitted to run without the sandbox on a machine that cannot
    /// sandbox runs Python as it runs the shell: on the host under the
    /// turn's policy as Landlock rules, so it writes the workspace and not
    /// outside it, its network still recorded through the proxy.
    #[test]
    fn degraded_python_records_http_without_bubblewrap() {
        let name = "turn::dispatcher::tests::degraded_python_records_http_without_bubblewrap";
        // The governor the worker starts under: this binary, given the
        // program by the agent script below.
        if let Some(program) = std::env::var_os("SWAGE_TEST_GOVERNED_PROGRAM") {
            let args = program
                .to_str()
                .unwrap()
                .split_whitespace()
                .map(std::ffi::OsString::from)
                .collect();
            let code = tokio::runtime::Runtime::new()
                .unwrap()
                .block_on(swage_sandbox::run_sandboxed_command(args))
                .unwrap();
            std::process::exit(code);
        }
        if std::env::var_os("SWAGE_IPC_SOCKET").is_some() {
            tokio::runtime::Runtime::new().unwrap().block_on(async {
                swage_sandbox::run_agent_loop(Vec::new()).await.unwrap();
            });
            return;
        }
        if std::env::var_os("SWAGE_DEGRADED_PYTHON_CHILD").is_none() {
            let executable = std::env::current_exe().unwrap();
            let deps = executable.parent().unwrap();
            let root = tempfile::tempdir_in(deps).unwrap();
            // Run outside Cargo's deps directory to select the real backend.
            // Linking to existing executables avoids a writable descriptor that
            // a concurrent fork could retain and block exec with ETXTBSY.
            let binary = root.path().join("dispatcher-test");
            std::fs::hard_link(&executable, &binary).unwrap();
            let agent = root.path().join("agent");
            std::os::unix::fs::symlink(
                concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/tests/fixtures/degraded-python-agent.sh"
                ),
                &agent,
            )
            .unwrap();
            let runtime = swage_python::runtime_resolver::ResolvedPythonRuntime::resolve(
                &swage_config::model::PythonExecuteToolConfig::default(),
            )
            .unwrap();
            // Outside the workspace, /tmp and the person's caches, which the
            // policy always leaves writable; the build may be in a cache.
            let outside = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
            let output = std::process::Command::new(&binary)
                .args(["--exact", name, "--nocapture"])
                .env("SWAGE_DEGRADED_PYTHON_CHILD", "1")
                .env("SWAGE_TEST_OUTSIDE", outside.path())
                .env("SWAGE_SANDBOX_AGENT_BINARY", agent)
                .env("SWAGE_ENABLE_TEST_SANDBOX", "1")
                .env("SWAGE_TEST_PYTHON", runtime.executable_path)
                .env("PATH", "")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "degraded Python case failed:\n{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
            assert!(swage_sandbox::find_bwrap().is_err());
            let root = tempfile::tempdir().unwrap();
            let workspace = root.path().join("workspace");
            std::fs::create_dir(&workspace).unwrap();
            // A data root holds its placement file from the gateway's start.
            // Where `TMPDIR` is anywhere but `/tmp` the command is granted
            // it, and the data root beneath it, so the file must be there.
            let data_root = root.path().join("config");
            std::fs::create_dir(&data_root).unwrap();
            swage_config::ProviderCallPlacement::settle(&data_root).unwrap();
            let (state, session_id) = crate::test_support::make_state_with_storage_and_root(
                Vec::new(),
                Arc::new(MockStorage::new()),
                Some(data_root),
            )
            .await;
            let mut config = swage_config::ResolvedConfig::default();
            config.sandbox.enabled = true;
            config.sandbox.allow_degraded_execution = true;
            config.sandbox.network = swage_config::SandboxNetwork::Proxy;
            config.sandbox.egress_hosts = vec!["127.0.0.1".into()];
            config.runtime.tools.python_execute.enabled = true;
            config.runtime.tools.python_execute.warm_target = 0;
            config.runtime.tools.python_execute.runtime_path =
                Some(std::env::var("SWAGE_TEST_PYTHON").unwrap());
            config.dangerously_skip_permissions = true;
            let runtime = Arc::new(
                swage_python::PythonWorkerRuntime::new(config.runtime.tools.python_execute.clone()).unwrap(),
            );
            let pool = swage_python::WorkerPool::new(runtime.clone(), true).unwrap();
            let tool: Arc<dyn Tool> = Arc::new(crate::tool::python_execute::PythonExecuteTool::new(
                runtime,
                pool,
                state.storage.clone(),
            ));
            *state.runtime_tool_dispatcher.write().unwrap() =
                Arc::new(ToolDispatcher::allow_all(vec![tool]));
            let agent_config = AgentConfig::new("gateway").with_tool_root(
                &workspace,
                vec![workspace.clone()],
                crate::turn::ToolRootSource::ManagedScratch,
            );
            let (ws_tx, _ws_rx) = mpsc::unbounded_channel();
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
                    topic_id: None,
                    active_workspace_attachment_id: None,
                    ws_tx,
                    session_id: Some(session_id),
                    turn_id: Some(turn_id),
                    call_hook: None,
                    conversation_position: None,
                    handed_on: None,
                },
            )
            .await
            .expect("opted-in fallback dispatcher must build");
            let ExecutionIsolation::Degraded { reason } = &build.isolation else {
                panic!("{:?}", build.isolation);
            };
            assert!(
                reason.starts_with("bubblewrap_unavailable"),
                "{reason}"
            );
            assert!(build.sandbox_guard.is_some());
            let server = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let address = server.local_addr().unwrap();
            let fixture = tokio::spawn(async move {
                let (stream, _) = server.accept().await.unwrap();
                let mut reader = BufReader::new(stream);
                let mut line = String::new();
                reader.read_line(&mut line).await.unwrap();
                assert_eq!(line, "GET /recorded HTTP/1.1\r\n");
                reader.get_mut().write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\nConnection: close\r\n\r\nfixture",
                ).await.unwrap();
            });
            let outside = std::path::PathBuf::from(std::env::var("SWAGE_TEST_OUTSIDE").unwrap())
                .join("outside-workspace");
            let code = format!(
                "import os, pathlib, urllib.request\nos.environ['no_proxy'] = ''\nos.environ['NO_PROXY'] = ''\npathlib.Path('inside').write_text('governed')\ntry:\n    pathlib.Path({:?}).write_text('unsandboxed')\nexcept PermissionError:\n    pass\nprint(urllib.request.urlopen('http://{address}/recorded', timeout=3).read().decode())",
                outside.to_str().unwrap(),
            );
            let mut ctx = swage_tool::context::MockToolContext::new("gateway", session_id.to_string());
            ctx.working_directory = workspace.clone();
            ctx.allowed_paths = vec![workspace.clone()];
            ctx.turn_id = Some(turn_id);
            ctx.call_id = Some("degraded-python".into());
            let result = build.dispatcher.dispatch(
                "python_execute", serde_json::json!({"code": code}), &ctx, "gateway",
            ).await;
            assert!(result.is_ok(), "degraded Python must run: {result:?}");
            assert_eq!(result.unwrap().result["output"].as_str().unwrap().trim(), "fixture");
            assert!(
                !outside.exists(),
                "the turn's policy keeps fallback Python from writing outside its workspace"
            );
            assert_eq!(
                std::fs::read_to_string(workspace.join("inside")).unwrap(),
                "governed",
                "fallback Python writes where the turn's policy lets it"
            );
            tokio::time::timeout(std::time::Duration::from_secs(5), fixture)
                .await.unwrap().unwrap();
            let events = state.storage.list_audit_events().await.unwrap();
            let records: Vec<_> = events.iter()
                .filter(|event| event.event_kind == "egress_connection").collect();
            assert_eq!(records.len(), 1, "the turn must record Python HTTP egress");
            assert_eq!(records[0].session_id, Some(session_id));
            assert_eq!(records[0].entity_id, turn_id.to_string());
            assert_eq!(records[0].metadata["host"], "127.0.0.1");
            assert_eq!(records[0].metadata["port"], address.port());
            assert_eq!(records[0].metadata["method"], "GET");
            assert_eq!(records[0].metadata["verdict"], "allowed");
            build.sandbox_guard.as_ref().unwrap().shutdown().await.unwrap();
        });
    }

    /// An egress setup for tests of backend selection: nothing is reachable
    /// and nothing is recorded, since no command runs.
    fn test_egress() -> Option<swage_sandbox::EgressSetup> {
        struct Closed;
        #[async_trait::async_trait]
        impl swage_sandbox::EgressPolicy for Closed {
            async fn decide(
                &self,
                _: &swage_sandbox::EgressRequest,
            ) -> swage_sandbox::EgressVerdict {
                swage_sandbox::EgressVerdict::Refused {
                    reason: "test".into(),
                }
            }
        }
        struct Dropped;
        #[async_trait::async_trait]
        impl swage_sandbox::EgressRecorder for Dropped {
            async fn record(&self, _: swage_sandbox::EgressConnection) -> Result<(), String> {
                Ok(())
            }
        }
        Some(swage_sandbox::EgressSetup {
            policy: Arc::new(Closed),
            recorder: Arc::new(Dropped),
            gateway_port: None,
        })
    }

    /// What a turn with no topic and no session derives its policy from.
    fn policy_source(
        state: &AppState,
        config: swage_config::ResolvedConfig,
        agent_config: AgentConfig,
    ) -> PolicySource {
        let credentials = crate::git_credential::CredentialServer::start(
            state.storage.clone(),
            None,
            None,
            Some(agent_config.working_directory.clone()),
        )
        .unwrap();
        PolicySource {
            access: Arc::new(TurnAccess {
                place: None,
                delegated_session: Default::default(),
                state: state.clone(),
                config,
                agent_config,
                session_metadata: None,
                topic_id: None,
                active_workspace_attachment_id: None,
                session_id: None,
                handed_on: None,
                taken: Default::default(),
                logins: Default::default(),
            }),
            skill_files: Default::default(),
            turn_id: None,
            credentials,
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn activating_a_skill_opens_only_its_directory_for_the_next_sandboxed_command() {
        let root = tempfile::tempdir().unwrap();
        let (state, session) = crate::test_support::make_state_with_storage_and_root(
            Vec::new(),
            Arc::new(crate::test_support::MockStorage::new()),
            Some(root.path().to_owned()),
        )
        .await;
        let state = state.with_test_sandbox();
        let workspace = tempfile::tempdir().unwrap();
        let agent_config = AgentConfig::new("gateway").with_tool_root(
            workspace.path(),
            vec![workspace.path().to_owned()],
            crate::turn::ToolRootSource::ManagedScratch,
        );
        let dir = root.path().join("skills/notes");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("SKILL.md"),
            "---\ndescription: Notes\n---\nRun the script.",
        )
        .unwrap();
        let dir = dir.canonicalize().unwrap();
        let source = policy_source(
            &state,
            crate::test_support::sandboxed_turn_config(),
            agent_config,
        );
        let files = source.skill_files.clone();
        let sandbox = TurnSandbox::start(source, None).await.unwrap();
        let before = sandbox.policy().await.unwrap().unwrap();
        assert!(!before.reach().read_only_paths.contains(&dir));

        let skill = crate::skill::discover_available_for_session(&state, session)
            .await
            .unwrap()
            .into_iter()
            .find(|skill| skill.name == "notes")
            .unwrap();
        files.activate(&state, &skill);
        let after = sandbox.policy().await.unwrap().unwrap();
        let mut expected = before.reach().clone();
        expected.read_only_paths.push(dir);
        assert_eq!(after.reach().read_only_paths, expected.read_only_paths);
        assert_eq!(after.reach().write_paths, expected.write_paths);
        files.activate(&state, &skill);
        assert!(Arc::ptr_eq(
            &after,
            &sandbox.policy().await.unwrap().unwrap()
        ));
        sandbox.shutdown().await.unwrap();
    }

    fn codex_config() -> swage_config::ResolvedConfig {
        let mut config = swage_config::ResolvedConfig::default();
        config.providers.entries.insert(
            "codex".into(),
            swage_config::ProviderEndpointConfig {
                protocol: swage_config::Protocol::Codex,
                ..Default::default()
            },
        );
        config.models.default = "codex".into();
        config.models.entries.insert(
            "codex".into(),
            swage_config::ModelEndpointConfig {
                provider_id: "codex".into(),
                model_id: "fake-codex".into(),
                ..Default::default()
            },
        );
        config
    }

    #[test]
    fn degraded_execution_is_denied_by_default() {
        let config = swage_config::ResolvedConfig::default();
        let error = require_degraded_execution_opt_in(&config, "bwrap not found on PATH")
            .expect_err("degraded execution must fail closed without an opt-in");
        assert!(
            error.to_string().contains("bwrap not found on PATH"),
            "{error}"
        );
    }

    #[test]
    fn degraded_execution_requires_explicit_opt_in() {
        let mut config = swage_config::ResolvedConfig::default();
        config.sandbox.allow_degraded_execution = true;
        require_degraded_execution_opt_in(&config, "bwrap not found on PATH")
            .expect("the conspicuous config opt-in should permit degradation");
    }

    #[tokio::test]
    async fn degraded_execution_is_recorded_in_the_unified_audit_trail() {
        let (state, session_id) = make_state_with_session(Vec::new()).await;
        let turn_id = Uuid::new_v4();
        record_degraded_execution(
            &state,
            &ExecutionIsolation::Degraded {
                reason: "fallback_sandbox_without_namespace_isolation".into(),
            },
            "scheduled turn",
            BuildAuditOwner::turn(Some(session_id), turn_id),
        )
        .await
        .expect("degradation audit should be durable before execution proceeds");

        let events = state.storage.list_audit_events().await.unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].entity_kind, "turn");
        assert_eq!(events[0].entity_id, turn_id.to_string());
        assert_eq!(events[0].event_kind, "execution_isolation_degraded");
        assert_eq!(events[0].metadata["execution_context"], "scheduled turn");
    }

    #[tokio::test]
    async fn disabled_sandbox_persists_its_degraded_reason() {
        let (state, session_id) = make_state_with_session(Vec::new()).await;
        let workspace = tempfile::tempdir().unwrap();
        let agent_config = AgentConfig::new("gateway")
            .with_workspace(workspace.path(), vec![workspace.path().to_path_buf()]);
        let mut config = swage_config::ResolvedConfig::default();
        config.sandbox.enabled = false;
        let turn_id =
            crate::automated_turn::create_placeholder_turn(&state, session_id, "gateway", "Hello")
                .await
                .unwrap();

        let build = TurnSandbox::start(policy_source(&state, config, agent_config), test_egress())
            .await
            .unwrap();
        record_turn_isolation(&state, build.isolation(), turn_id)
            .await
            .unwrap();

        let turn = state.storage.get_turn(turn_id).await.unwrap().unwrap();
        assert_eq!(
            turn.execution_isolation,
            Some(swage_storage::TurnIsolation::SandboxDisabled),
            "a sandbox switched off by configuration is recorded as that, not as degraded"
        );
        assert_eq!(build.backend(), SandboxBackend::None);
    }

    /// A command refused a local socket is told so and how the person can
    /// allow it; once the socket is listed there is nothing to tell.
    #[tokio::test]
    async fn a_result_says_which_socket_the_sandbox_refused_until_it_is_listed() {
        let (state, _session_id) = make_state_with_session(Vec::new()).await;
        let state = state.with_test_sandbox();
        let workspace = tempfile::tempdir().unwrap();
        let services = tempfile::tempdir().unwrap();
        let socket = services.path().canonicalize().unwrap().join("engine.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let refused = serde_json::json!({
            "success": false,
            "exit_code": 1,
            "output": format!("dial unix {}: connect: permission denied", socket.display()),
        });

        for (listed, explained) in [(Vec::new(), true), (vec![socket.clone()], false)] {
            let mut config = swage_config::ResolvedConfig::default();
            config.sandbox.local_sockets = listed
                .iter()
                .map(|path: &PathBuf| path.display().to_string())
                .collect();
            let agent_config = AgentConfig::new("gateway").with_tool_root(
                workspace.path(),
                vec![workspace.path().to_path_buf()],
                crate::turn::ToolRootSource::ManagedScratch,
            );
            let sandbox = TurnSandbox::start(policy_source(&state, config, agent_config), None)
                .await
                .unwrap();
            if !sandbox.refuses_sockets() {
                return;
            }
            let mut result = refused.clone();
            let kept = crate::tool::sandbox_refusal::explain(
                &serde_json::json!({ "command": "docker ps" }),
                &mut result,
                &sandbox,
                chrono::Utc::now(),
            )
            .await;
            let named = swage_protocol::client::resource::Resource::here(
                swage_protocol::client::resource::ResourceItem::LocalService {
                    path: socket.display().to_string(),
                },
            );
            assert_eq!(kept.contains(&named), explained, "{kept:?}");
        }
    }

    /// A sandboxed command may make a named pipe where the turn looks for
    /// git's pointer, and no turn waits on one.
    #[test]
    fn a_named_pipe_in_place_of_gits_pointer_names_no_metadata() {
        let workspace = tempfile::tempdir().unwrap();
        let pipe = std::ffi::CString::new(
            workspace
                .path()
                .join(".git")
                .into_os_string()
                .into_encoded_bytes(),
        )
        .unwrap();
        assert_eq!(unsafe { libc::mkfifo(pipe.as_ptr(), 0o600) }, 0);
        let (answered, answer) = std::sync::mpsc::channel();
        std::thread::spawn(move || answered.send(git_metadata_outside(workspace.path())));
        assert_eq!(
            answer.recv_timeout(std::time::Duration::from_secs(10)),
            Ok(Vec::new())
        );
    }

    #[tokio::test]
    async fn disabled_gateway_sandbox_needs_no_degraded_execution_opt_in() {
        let (state, _session_id) = make_state_with_session(Vec::new()).await;
        let workspace = tempfile::tempdir().unwrap();
        let agent_config = AgentConfig::new("gateway")
            .with_workspace(workspace.path(), vec![workspace.path().to_path_buf()]);
        let mut config = swage_config::ResolvedConfig::default();
        config.sandbox.enabled = false;
        assert!(!config.sandbox.allow_degraded_execution);

        let build = TurnSandbox::start(policy_source(&state, config, agent_config), test_egress())
            .await
            .expect("switching the sandbox off is the choice itself; no opt-in is needed");

        assert_eq!(build.isolation(), &ExecutionIsolation::SandboxDisabled);
    }

    #[tokio::test]
    async fn unavailable_bubblewrap_selects_and_records_opted_in_fallback_sandbox() {
        let (state, session_id) = make_state_with_session(Vec::new()).await;
        let workspace = tempfile::tempdir().unwrap();
        let agent_config = AgentConfig::new("gateway").with_tool_root(
            workspace.path(),
            vec![workspace.path().to_path_buf()],
            crate::turn::ToolRootSource::ManagedScratch,
        );
        let mut config = swage_config::ResolvedConfig::default();
        config.sandbox.allow_degraded_execution = true;

        // Do not spawn the child here: Cargo's unit-test binary is not the
        // sandbox agent entrypoint. Backend construction and selection are the
        // behaviour under test; FallbackSandbox's real child process has its
        // own integration coverage in sandbox_entrypoint_integration.rs.
        let policy = build_sandbox_config(
            &agent_config,
            None,
            &PolicyRoots::from_environment(&state.config_root).unwrap(),
            &config,
        )
        .unwrap();
        let build = build_turn_sandbox_for_backend_selection(
            &config,
            policy,
            test_egress(),
            Some("bwrap not found on PATH"),
            false,
        )
        .await
        .expect("the explicit opt-in should select the fallback sandbox");
        assert_eq!(build.backend, SandboxBackend::Fallback);
        assert!(build.sandbox.is_some());
        // The reason names the private paths the fallback leaves readable,
        // so the record says what was open.
        let ExecutionIsolation::Degraded { reason } = &build.isolation else {
            panic!("{:?}", build.isolation);
        };
        assert!(reason.starts_with("bubblewrap_unavailable"), "{reason}");
        assert!(reason.contains("; unmasked: "), "{reason}");

        let turn_id = Uuid::new_v4();
        record_degraded_execution(
            &state,
            &build.isolation,
            "scheduled turn",
            BuildAuditOwner::turn(Some(session_id), turn_id),
        )
        .await
        .expect("fallback selection should be recorded before execution");
        let events = state.storage.list_audit_events().await.unwrap();
        assert!(events.iter().any(|event| {
            event.entity_id == turn_id.to_string()
                && event.metadata["reason"]
                    .as_str()
                    .is_some_and(|reason| reason.starts_with("bubblewrap_unavailable"))
        }));
    }

    #[tokio::test]
    async fn a_delegated_build_whose_sandbox_fails_records_the_failed_setup() {
        let (state, session_id) = make_state_with_session(Vec::new()).await;
        let workspace = tempfile::tempdir().unwrap();
        let agent_config = AgentConfig::new("delegate")
            .with_workspace(workspace.path(), vec![workspace.path().to_path_buf()]);
        let config = crate::test_support::sandboxed_turn_config();
        let (ws_tx, _ws_rx) = mpsc::unbounded_channel();
        let sender_turn = Uuid::new_v4();
        state.fail_next_dispatcher_builds(1);

        build_gateway_dispatcher_for_unattended_execution(
            &state,
            GatewayDispatcherRequest {
                place: None,
                admission: None,
                tool_surface: None,
                browser: None,
                config: &config,
                agent_config: &agent_config,
                session_metadata: None,
                topic_id: None,
                active_workspace_attachment_id: None,
                ws_tx,
                session_id: None,
                turn_id: Some(sender_turn),
                call_hook: None,
                conversation_position: None,
                handed_on: None,
            },
            "delegated turn",
            BuildAuditOwner::turn(Some(session_id), sender_turn),
        )
        .await
        .err()
        .expect("a delegated build whose sandbox fails is refused");

        let events = state.storage.list_audit_events().await.unwrap();
        let failure = events
            .iter()
            .find(|event| event.event_kind == "sandbox_setup_failed")
            .expect("the failed setup is recorded");
        assert_eq!(failure.session_id, Some(session_id));
        assert_eq!(failure.entity_id, sender_turn.to_string());
        assert_eq!(failure.metadata["execution_context"], "delegated turn");
        assert_eq!(failure.metadata["agent_id"], "delegate");
        assert!(
            events
                .iter()
                .all(|event| event.event_kind != "execution_isolation_degraded"),
            "nothing ran without the sandbox"
        );
    }

    #[tokio::test]
    async fn explicit_sandbox_disablement_constructs_dispatcher_without_degraded_opt_in() {
        let (state, session_id) = make_state_with_session(Vec::new()).await;
        let workspace = tempfile::tempdir().unwrap();
        let agent_config = AgentConfig::new("gateway")
            .with_workspace(workspace.path(), vec![workspace.path().to_path_buf()]);
        let mut config = codex_config();
        config.sandbox.enabled = false;
        assert!(!config.sandbox.allow_degraded_execution);
        let (ws_tx, _ws_rx) = mpsc::unbounded_channel();

        let result = build_gateway_dispatcher_for_unattended_execution(
            &state,
            GatewayDispatcherRequest {
                place: None,
                admission: None,
                tool_surface: None,
                browser: None,
                config: &config,
                agent_config: &agent_config,
                session_metadata: None,
                topic_id: None,
                active_workspace_attachment_id: None,
                ws_tx,
                session_id: Some(session_id),
                turn_id: Some(Uuid::new_v4()),
                call_hook: None,
                conversation_position: None,
                handed_on: None,
            },
            "delegated turn",
            BuildAuditOwner::turn(Some(session_id), Uuid::new_v4()),
        )
        .await;

        let build = result.expect("explicit sandbox disablement should construct a dispatcher");
        assert_eq!(build.isolation, ExecutionIsolation::SandboxDisabled);
        let events = state.storage.list_audit_events().await.unwrap();
        assert_eq!(
            events
                .iter()
                .map(|event| event.event_kind.as_str())
                .collect::<Vec<_>>(),
            Vec::<&str>::new(),
            "a sandbox switched off on purpose is recorded where it was switched off, never per build and never as degraded"
        );
    }

    /// A cache, a credential store, the temporary directory or the runtime
    /// directory the operator's environment moves out of the home is where
    /// the policy opens or masks it.
    #[test]
    fn places_the_environment_moves_are_opened_and_masked_where_it_puts_them() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let elsewhere = root.path().join("elsewhere");
        let cache = elsewhere.join("cache");
        let tool_caches = [
            ("UV_CACHE_DIR", elsewhere.join("uv")),
            ("GOCACHE", elsewhere.join("go-build")),
            ("GOMODCACHE", elsewhere.join("go-mod")),
        ];
        let config = elsewhere.join("config");
        let data = elsewhere.join("data");
        let gnupg = elsewhere.join("gnupg");
        let aws = elsewhere.join("aws-credentials");
        let kube = [elsewhere.join("kube-a"), elsewhere.join("kube-b")];
        let temporary = elsewhere.join("tmp");
        let runtime = elsewhere.join("run");
        for directory in [
            &home.join(".gnupg"),
            &cache,
            &config.join("gh"),
            &config.join("forgejo"),
            &data.join("keyrings"),
            &gnupg,
            &temporary,
            &runtime,
        ]
        .into_iter()
        .chain(tool_caches.iter().map(|(_, path)| path))
        {
            std::fs::create_dir_all(directory).unwrap();
        }
        for file in [&config.join("gh/hosts.yml"), &aws, &kube[0], &kube[1]] {
            std::fs::write(file, "secret").unwrap();
        }
        let workspace = home.join("project");
        std::fs::create_dir_all(&workspace).unwrap();
        let mut environment: LocationEnvironment = [
            ("XDG_CACHE_HOME", cache.clone()),
            ("XDG_CONFIG_HOME", config.clone()),
            ("XDG_DATA_HOME", data.clone()),
            ("GNUPGHOME", gnupg.clone()),
            ("AWS_SHARED_CREDENTIALS_FILE", aws.clone()),
            ("KUBECONFIG", kube[0].clone()),
            ("KUBECONFIG", kube[1].clone()),
            ("TMPDIR", temporary.clone()),
            ("XDG_RUNTIME_DIR", runtime.clone()),
        ]
        .into();
        for (variable, path) in &tool_caches {
            environment.0.insert(variable, vec![path.clone()]);
        }
        let roots = PolicyRoots {
            home: home.clone(),
            data_root: home.join(".swage"),
            environment,
        };
        let agent_config = AgentConfig::new("worker").with_tool_root(
            &workspace,
            vec![workspace.clone()],
            crate::turn::ToolRootSource::ManagedScratch,
        );
        let policy = build_sandbox_config(
            &agent_config,
            None,
            &roots,
            &swage_config::ResolvedConfig::default(),
        )
        .unwrap();

        for writable in [&cache, &temporary]
            .into_iter()
            .chain(tool_caches.iter().map(|(_, path)| path))
        {
            assert!(
                policy.write_paths.contains(&sandbox_path(writable)),
                "{writable:?} is writable: {:?}",
                policy.write_paths
            );
        }
        assert!(
            !home.join(".cache").exists(),
            "the cache the environment moved is not made in the home"
        );
        for masked in [
            &config.join("gh/hosts.yml"),
            &config.join("forgejo"),
            &data.join("keyrings"),
            &gnupg,
            &home.join(".gnupg"),
            &aws,
            &kube[0],
            &kube[1],
            &runtime,
        ] {
            assert!(
                policy.masked_paths.contains(&sandbox_path(masked)),
                "{masked:?} is masked: {:?}",
                policy.masked_paths
            );
        }
    }

    /// A link a command plants where a cache would be, inside a cache or a
    /// workspace it already writes, never turns into a grant of the link's
    /// target on the next turn.
    #[test]
    fn a_link_planted_in_a_writable_path_is_never_granted_its_target() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let workspace = home.join("project");
        let ssh = home.join(".ssh");
        for directory in [&home.join(".cache"), &home.join("go/pkg"), &workspace, &ssh] {
            std::fs::create_dir_all(directory).unwrap();
        }
        for planted in [
            home.join(".cache/uv"),
            home.join(".cache/go-build"),
            home.join("go/pkg/mod"),
            workspace.join("tmp"),
        ] {
            std::os::unix::fs::symlink(&ssh, planted).unwrap();
        }
        let roots = PolicyRoots {
            home: home.clone(),
            data_root: home.join(".swage"),
            environment: [("TMPDIR", workspace.join("tmp"))].into(),
        };
        let agent_config = AgentConfig::new("worker").with_tool_root(
            &workspace,
            vec![workspace.clone()],
            crate::turn::ToolRootSource::ManagedScratch,
        );
        let policy = build_sandbox_config(
            &agent_config,
            None,
            &roots,
            &swage_config::ResolvedConfig::default(),
        )
        .unwrap();

        assert!(
            !policy.write_paths.contains(&sandbox_path(&ssh)),
            "{:?}",
            policy.write_paths
        );
        assert!(policy.masked_paths.contains(&sandbox_path(&ssh)));
        assert!(
            policy
                .write_paths
                .contains(&sandbox_path(&home.join(".cache")))
        );
    }

    /// ssh's configuration and known hosts linked into `~/.ssh` from
    /// elsewhere, as dotfile managers leave them, reopen at their own names;
    /// a key does not.
    #[test]
    fn ssh_files_linked_into_place_reopen_at_their_own_names() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let dotfiles = root.path().join("dotfiles");
        std::fs::create_dir_all(home.join(".ssh")).unwrap();
        std::fs::create_dir_all(&dotfiles).unwrap();
        for name in ["config", "known_hosts"] {
            std::fs::write(dotfiles.join(name), "Host forge\n").unwrap();
            std::os::unix::fs::symlink(dotfiles.join(name), home.join(".ssh").join(name)).unwrap();
        }
        std::fs::write(dotfiles.join("id_ed25519"), "key").unwrap();
        std::os::unix::fs::symlink(dotfiles.join("id_ed25519"), home.join(".ssh/id_ed25519"))
            .unwrap();

        let ssh = sandbox_path(&home.join(".ssh"));
        assert_eq!(
            ssh_files_without_keys(&home),
            vec![ssh.join("config"), ssh.join("known_hosts")]
        );
    }

    /// In the sandbox a policy builds, ssh reads the operator's
    /// configuration linked into place, and the root-owned files it
    /// includes, as it does outside; and a command
    /// writes the cache and the temporary directory the environment names
    /// and a runtime directory of its own, with the host's out of sight.
    #[tokio::test]
    async fn a_sandboxed_command_finds_ssh_caches_and_runtime_where_the_environment_puts_them() {
        let Ok(bwrap) = swage_sandbox::find_bwrap() else {
            eprintln!("skipping: bwrap is not installed");
            return;
        };
        if swage_core::program::find_program("ssh").is_none() {
            eprintln!("skipping: ssh is not installed");
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let dotfiles = root.path().join("dotfiles");
        let cache = root.path().join("cache");
        let temporary = root.path().join("tmp");
        let runtime = root.path().join("run");
        let workspace = home.join("project");
        for directory in [
            &home.join(".ssh"),
            &dotfiles,
            &cache,
            &temporary,
            &runtime,
            &workspace,
        ] {
            std::fs::create_dir_all(directory).unwrap();
        }
        // The system's configuration is root-owned, and includes its
        // drop-ins: an include the sandbox must show as the user's, here
        // reached through a link at a quoted path with a space in it.
        // In the workspace, so the sandbox sees the link itself.
        let linked = workspace.join("system ssh");
        std::os::unix::fs::symlink(SYSTEM_SSH_CONFIGURATION, &linked).unwrap();
        // The operator's own host entries, kept in `~/.ssh/config.d` and
        // included from the configuration; one linked into place.
        std::fs::create_dir_all(home.join(".ssh/config.d")).unwrap();
        std::fs::write(
            home.join(".ssh/config.d/extra"),
            "Host extra\n  Port 3333\n",
        )
        .unwrap();
        std::fs::write(dotfiles.join("linked"), "Host linked\n  Port 4444\n").unwrap();
        std::os::unix::fs::symlink(dotfiles.join("linked"), home.join(".ssh/config.d/linked"))
            .unwrap();
        // One file linked under two names, each included from its own host.
        std::fs::write(dotfiles.join("shared"), "Port 5555\n").unwrap();
        for name in ["first", "second"] {
            std::os::unix::fs::symlink(dotfiles.join("shared"), home.join(".ssh").join(name))
                .unwrap();
        }
        std::fs::write(
            dotfiles.join("ssh_config"),
            format!(
                "Include {}/*\nHost forge\n  Port 2222\nInclude \"{}\"\n\
                 Host first\n  Include {}\nHost second\n  Include {}\n",
                home.join(".ssh/config.d").display(),
                linked.display(),
                home.join(".ssh/first").display(),
                home.join(".ssh/second").display(),
            ),
        )
        .unwrap();
        std::os::unix::fs::symlink(dotfiles.join("ssh_config"), home.join(".ssh/config")).unwrap();
        std::fs::write(runtime.join("session.sock"), "").unwrap();
        let roots = PolicyRoots {
            home: home.clone(),
            data_root: home.join(".swage"),
            environment: [
                ("XDG_CACHE_HOME", cache.clone()),
                ("TMPDIR", temporary.clone()),
                ("XDG_RUNTIME_DIR", runtime.clone()),
            ]
            .into(),
        };
        let agent_config = AgentConfig::new("worker").with_tool_root(
            &workspace,
            vec![workspace.clone()],
            crate::turn::ToolRootSource::ManagedScratch,
        );
        let policy = build_sandbox_config(
            &agent_config,
            None,
            &roots,
            &swage_config::ResolvedConfig::default(),
        )
        .unwrap();
        // `.host` is a name the systemd drop-in, where installed, matches.
        let hosts = ["forge", ".host", "extra", "linked", "first", "second"];
        let mut outside = Vec::new();
        for host in hosts {
            let output = tokio::process::Command::new("ssh")
                .arg("-F")
                .arg(home.join(".ssh/config"))
                .args(["-G", host])
                .stdin(std::process::Stdio::null())
                .output()
                .await
                .unwrap();
            assert!(output.status.success());
            outside.push(output.stdout);
        }
        let script = format!(
            "ssh -F {config} -G forge > {cache}/forge && ssh -F {config} -G .host > {cache}/.host \
             && ssh -F {config} -G extra > {cache}/extra \
             && ssh -F {config} -G linked > {cache}/linked \
             && ssh -F {config} -G first > {cache}/first \
             && ssh -F {config} -G second > {cache}/second && touch {cache}/written && TMPDIR={temporary} mktemp >/dev/null \
             && mkdir \"$XDG_RUNTIME_DIR/pnpm\" && test ! -e {runtime}/session.sock",
            config = home.join(".ssh/config").display(),
            cache = cache.display(),
            temporary = temporary.display(),
            runtime = runtime.display(),
        );
        let mut command = swage_sandbox::policy_command(&bwrap, &policy, &[], &[], None).unwrap();
        let output = command
            .arg("--")
            .args(["sh", "-c", &script])
            .stdin(std::process::Stdio::null())
            .output()
            .await
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(cache.join("written").is_file());
        for (host, outside) in hosts.into_iter().zip(&outside) {
            let inside = std::fs::read(cache.join(host)).unwrap();
            assert_eq!(
                String::from_utf8_lossy(&inside),
                String::from_utf8_lossy(outside),
                "ssh resolves {host} in the sandbox as it does outside"
            );
        }
        assert!(String::from_utf8_lossy(&outside[0]).contains("port 2222"));
        assert!(String::from_utf8_lossy(&outside[2]).contains("port 3333"));
        assert!(String::from_utf8_lossy(&outside[3]).contains("port 4444"));
        assert!(String::from_utf8_lossy(&outside[4]).contains("port 5555"));
        assert!(String::from_utf8_lossy(&outside[5]).contains("port 5555"));
    }

    /// A file the operator's configuration includes shows in the sandbox,
    /// and a private key an include happens to match does not.
    #[test]
    fn an_included_private_key_is_never_shown_as_configuration() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let included = home.join(".ssh/config.d");
        std::fs::create_dir_all(&included).unwrap();
        std::fs::write(
            home.join(".ssh/config"),
            format!("Include {}/*\n", included.display()),
        )
        .unwrap();
        std::fs::write(included.join("hosts"), "Host forge\n").unwrap();
        std::fs::write(
            included.join("id_forge"),
            "-----BEGIN OPENSSH PRIVATE KEY-----\nkey\n-----END OPENSSH PRIVATE KEY-----\n",
        )
        .unwrap();
        let roots = PolicyRoots {
            home: home.clone(),
            data_root: home.join(".swage"),
            environment: Default::default(),
        };

        let shown = ssh_configuration(&roots).included;

        let included = sandbox_path(&included);
        assert!(shown.contains(&included.join("hosts")), "{shown:?}");
        assert!(!shown.contains(&included.join("id_forge")), "{shown:?}");
    }

    #[test]
    fn ssh_includes_are_read_from_every_include_directive() {
        assert_eq!(
            ssh_directive(
                "# Include commented\nInclude /etc/ssh/ssh_config.d/*.conf\n\
                 Host forge\n  include=\"config.d/a\" ~/b\nIncludeFoo x\n",
                "include",
            ),
            vec!["/etc/ssh/ssh_config.d/*.conf", "config.d/a", "~/b"]
        );
        assert_eq!(
            ssh_directive(
                "Include \"/opt/my configs/a.conf\" 'b c' d\\ e ${HOME}/f # g\n",
                "include"
            ),
            vec!["/opt/my configs/a.conf", "b c", "d e", "${HOME}/f"]
        );
    }

    /// The sockets a turn's commands are granted: a server's in the folder
    /// the turn works in, an agent ssh's configuration names, and those the
    /// person lists. No other.
    #[test]
    fn a_command_may_connect_to_the_local_sockets_its_turn_was_given_and_no_other() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let home = root.join("home");
        let workspace = root.join("workspace");
        let listed = home.join(".kube/engine.sock");
        for path in [&workspace, &home.join(".ssh"), &home.join(".kube")] {
            std::fs::create_dir_all(path).unwrap();
        }
        std::fs::write(
            home.join(".ssh/config"),
            "IdentityAgent ~/.1password/agent.sock\nHost x\n  IdentityAgent none\n\
             Host y\n  IdentityAgent SSH_AUTH_SOCK\n  IdentityAgent \"%d/other agent\"\n",
        )
        .unwrap();
        let roots = PolicyRoots {
            home: home.clone(),
            data_root: root.join("data"),
            environment: LocationEnvironment::default(),
        };
        let agent_config = AgentConfig::new("gateway").with_tool_root(
            &workspace,
            vec![workspace.clone()],
            crate::turn::ToolRootSource::ManagedScratch,
        );
        let mut config = swage_config::ResolvedConfig::default();
        config.sandbox.local_sockets = vec!["~/.kube/engine.sock".into(), "/srv/absent".into()];
        let policy = build_sandbox_config(&agent_config, None, &roots, &config).unwrap();

        let mut expected = vec![
            home.join(".1password/agent.sock"),
            home.join("other agent"),
            workspace.clone(),
            listed.clone(),
            PathBuf::from("/srv/absent"),
        ];
        expected.extend(crate::ssh_agent::operator_socket());
        expected.sort();
        let mut granted = policy.reachable_sockets.clone();
        granted.sort();
        assert_eq!(granted, expected);
    }

    /// The session bus is where the system keeps it, whatever runtime
    /// directory the gateway itself was started with.
    #[test]
    fn the_sessions_runtime_directory_is_masked_wherever_the_gateways_own_is() {
        let dir = tempfile::tempdir().unwrap();
        let roots = PolicyRoots {
            home: dir.path().join("home"),
            data_root: dir.path().join("data"),
            environment: LocationEnvironment::default(),
        };
        let runtime = session_runtime_directory();
        assert_eq!(masked_paths(&roots).contains(&runtime), runtime.exists());
    }

    #[test]
    fn a_command_reaches_the_locations_the_person_allowed_with_their_access() {
        use swage_protocol::client::question::{
            LocationAccess, QuestionPlace, QuestionSubject, RememberedAnswer, RememberedFor,
        };
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let workspace = dir.path().join("workspace");
        let data_root = home.join(".swage");
        let reference = dir.path().join("reference");
        let output = dir.path().join("output");
        for path in [&workspace, &data_root, &reference, &output.join("drafts")] {
            std::fs::create_dir_all(path).unwrap();
        }
        let place = QuestionPlace {
            session_id: Uuid::from_u128(1),
            topic_id: None,
            ..Default::default()
        };
        let allowed = |path: &Path, access| RememberedAnswer {
            subject: QuestionSubject::Location {
                path: path.to_string_lossy().into_owned(),
                access,
            },
            remembered_for: RememberedFor::Session {
                session_id: place.session_id,
            },
            leaves_out: Vec::new(),
        };
        let answers = crate::question::SessionAnswers::applying_now(
            [
                allowed(&reference, LocationAccess::Read),
                allowed(&data_root, LocationAccess::Read),
                allowed(&output, LocationAccess::Read),
                allowed(&output, LocationAccess::Write),
                allowed(&output.join("drafts"), LocationAccess::Read),
            ],
            &place,
            swage_protocol::client::question::AskingWork::Unread,
        );
        let roots = PolicyRoots {
            home: home.clone(),
            data_root: sandbox_path(&data_root),
            environment: LocationEnvironment::default(),
        };
        let agent_config = AgentConfig::new("worker").with_tool_root(
            &workspace,
            vec![workspace.clone()],
            crate::turn::ToolRootSource::ManagedScratch,
        );
        let mut workspace_policy = TrustedWorkspacePolicy::default();
        grant_remembered_locations(&mut workspace_policy, &answers, None, true);
        let policy = build_sandbox_config(
            &agent_config,
            Some(&workspace_policy),
            &roots,
            &swage_config::ResolvedConfig::default(),
        )
        .unwrap();

        for read in [&reference, &data_root] {
            let read = sandbox_path(read);
            assert!(
                policy.read_only_paths.contains(&read),
                "{read:?}: {policy:?}"
            );
            assert!(!policy.write_paths.contains(&read), "{read:?}: {policy:?}");
        }
        // Answered for reading and for writing, it is writable, and no
        // read-only mount of it or inside it covers that.
        assert!(
            policy.write_paths.contains(&sandbox_path(&output)),
            "{:?}",
            policy.write_paths
        );
        assert!(
            !policy
                .read_only_paths
                .iter()
                .any(|path| path.starts_with(sandbox_path(&output))),
            "{:?}",
            policy.read_only_paths
        );

        // A placed worker takes none of them.
        let mut placed = TrustedWorkspacePolicy::default();
        grant_remembered_locations(
            &mut placed,
            &answers,
            Some(
                &serde_json::json!({ (crate::turn::configuration::WORKER_PLACEMENT_CWD_METADATA_KEY): workspace }),
            ),
            true,
        );
        assert!(placed.remembered_locations.is_empty());
    }

    /// A remembered answer reaches a command as it reaches the file tools:
    /// a write answered beneath a read-only attachment stays read-only, a
    /// read answered inside a writable attachment leaves it writable, and a
    /// write answered for a parent leaves a private place inside it masked
    /// while a read answered for that place opens it.
    #[test]
    fn remembered_locations_are_mounted_as_the_file_tools_reach_them() {
        use swage_protocol::client::question::{
            LocationAccess, QuestionPlace, QuestionSubject, RememberedAnswer, RememberedFor,
        };
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path().canonicalize().unwrap();
        let home = dir.join("home");
        let keys = home.join(".ssh");
        let (read_only, writable) = (dir.join("project"), dir.join("drafts"));
        for path in [&keys, &read_only.join("private"), &writable.join("notes")] {
            std::fs::create_dir_all(path).unwrap();
        }
        let place = QuestionPlace {
            session_id: Uuid::from_u128(1),
            topic_id: None,
            ..Default::default()
        };
        let allowed = |path: &Path, access| RememberedAnswer {
            subject: QuestionSubject::Location {
                path: path.to_string_lossy().into_owned(),
                access,
            },
            remembered_for: RememberedFor::Session {
                session_id: place.session_id,
            },
            leaves_out: Vec::new(),
        };
        let answers = crate::question::SessionAnswers::applying_now(
            [
                allowed(&read_only.join("private"), LocationAccess::Write),
                allowed(&writable.join("notes"), LocationAccess::Read),
                allowed(&home, LocationAccess::Write),
                allowed(&keys, LocationAccess::Read),
            ],
            &place,
            swage_protocol::client::question::AskingWork::Unread,
        );
        let attachment = |path: &Path, can_write| TrustedWorkspacePath {
            path: path.to_path_buf(),
            is_trusted: true,
            can_read: true,
            can_write,
        };
        let attachments = [attachment(&read_only, false), attachment(&writable, true)];
        let roots = PolicyRoots {
            home: home.clone(),
            data_root: dir.join("data"),
            environment: LocationEnvironment::default(),
        };
        let masks = masked_paths(&roots);
        assert!(masks.contains(&sandbox_path(&keys)), "{masks:?}");
        // An untrusted read-only attachment beneath a writable answer is held
        // read-only for commands, as the file tools refuse a write there; one
        // behind a private place stays hidden by its mask.
        let untrusted = home.join("vendor");
        let behind_mask = keys.join("vendor");
        for path in [&untrusted, &behind_mask] {
            std::fs::create_dir_all(path).unwrap();
        }
        let mut policy = TrustedWorkspacePolicy {
            read_only_limits: vec![untrusted.clone(), behind_mask.clone()],
            attachments: attachments.to_vec(),
            ..Default::default()
        };
        grant_remembered_locations(&mut policy, &answers, None, true);
        let agent_config = AgentConfig::new("worker").with_tool_root(
            &writable,
            vec![writable.clone()],
            crate::turn::ToolRootSource::ManagedScratch,
        );
        let sandbox = build_sandbox_config(
            &agent_config,
            Some(&policy),
            &roots,
            &swage_config::ResolvedConfig::default(),
        )
        .unwrap();
        assert!(
            sandbox.write_paths.contains(&sandbox_path(&home)),
            "{:?}",
            sandbox.write_paths
        );
        assert!(
            sandbox.read_only_paths.contains(&sandbox_path(&untrusted)),
            "{:?}",
            sandbox.read_only_paths
        );
        assert!(
            !sandbox
                .read_only_paths
                .contains(&sandbox_path(&behind_mask)),
            "{:?}",
            sandbox.read_only_paths
        );

        assert!(sandbox.read_only_paths.contains(&read_only.join("private")));
        assert!(sandbox.read_only_paths.contains(&keys));
        assert!(!sandbox.write_paths.contains(&keys));
        assert!(!sandbox.read_only_paths.contains(&writable.join("notes")));

        // Where the attachments cannot be read, no answer conveys write.
        let mut unread = TrustedWorkspacePolicy::default();
        grant_remembered_locations(&mut unread, &answers, None, false);
        let sandbox = build_sandbox_config(
            &agent_config,
            Some(&unread),
            &roots,
            &swage_config::ResolvedConfig::default(),
        )
        .unwrap();
        assert!(sandbox.read_only_paths.contains(&home));
        assert!(!sandbox.write_paths.contains(&home));
    }

    #[test]
    fn an_ssh_include_reads_environment_references_from_the_environment() {
        let home = std::env::var("HOME").unwrap();
        assert_eq!(
            expand_ssh_environment("${HOME}/.config/ssh").as_deref(),
            Some(format!("{home}/.config/ssh").as_str())
        );
        assert_eq!(
            expand_ssh_environment("${SWAGE_SURELY_UNSET_VARIABLE}/x"),
            None
        );
    }

    #[test]
    fn a_working_directory_another_grant_covers_runs_under_that_grant() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let data_root = home.join(".swage");
        let active = dir.path().join("active");
        let attached = dir.path().join("attached");
        let reference = dir.path().join("reference");
        let elsewhere = dir.path().join("elsewhere");
        for path in [
            &data_root,
            &active,
            &attached.join("crate"),
            &reference,
            &elsewhere,
        ] {
            std::fs::create_dir_all(path).unwrap();
        }
        let roots = PolicyRoots {
            home: home.clone(),
            data_root: sandbox_path(&data_root),
            environment: LocationEnvironment::default(),
        };
        let grant = |path: &Path, can_write| TrustedWorkspacePath {
            path: path.to_path_buf(),
            is_trusted: true,
            can_read: true,
            can_write,
        };
        let policy = TrustedWorkspacePolicy {
            active_workspace: Some(grant(&active, true)),
            attachments: vec![grant(&attached, true), grant(&reference, false)],
            ..Default::default()
        };
        let sandbox_in = |cwd: &Path| {
            let agent_config = AgentConfig::new("worker").with_tool_root(
                cwd,
                vec![cwd.to_path_buf()],
                crate::turn::ToolRootSource::AttachedWorkspace,
            );
            build_sandbox_config(
                &agent_config,
                Some(&policy),
                &roots,
                &swage_config::ResolvedConfig::default(),
            )
        };

        let within_attachment = sandbox_in(&attached.join("crate")).unwrap();
        assert!(
            within_attachment
                .write_paths
                .contains(&sandbox_path(&attached.join("crate"))),
            "{:?}",
            within_attachment.write_paths
        );
        let read_only = sandbox_in(&reference).unwrap();
        assert!(!read_only.write_paths.contains(&sandbox_path(&reference)));
        assert!(
            read_only
                .read_only_paths
                .contains(&sandbox_path(&reference))
        );
        assert!(
            sandbox_in(&elsewhere).is_err(),
            "a directory no grant covers is refused"
        );
    }

    #[test]
    fn retained_working_directories_keep_their_other_workspace_grants() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let active = dir.path().join("active");
        let retained = dir.path().join("retained");
        for path in [&active.join("crate"), &retained] {
            std::fs::create_dir_all(path).unwrap();
        }
        let roots = PolicyRoots {
            data_root: home.join(".swage"),
            home,
            environment: LocationEnvironment::default(),
        };
        let grant = |path: &Path| TrustedWorkspacePath {
            path: path.to_path_buf(),
            is_trusted: true,
            can_read: true,
            can_write: true,
        };
        let policy = TrustedWorkspacePolicy {
            active_workspace: Some(grant(&active)),
            attachments: vec![grant(&retained)],
            ..Default::default()
        };
        for cwd in [active.join("crate"), retained.clone()] {
            let agent = AgentConfig::new("worker").with_tool_root(
                &cwd,
                vec![active.clone(), retained.clone()],
                crate::turn::ToolRootSource::AttachedWorkspace,
            );
            let sandbox = build_sandbox_config(
                &agent,
                Some(&policy),
                &roots,
                &swage_config::ResolvedConfig::default(),
            )
            .unwrap_or_else(|error| panic!("retain {}: {error}", cwd.display()));
            assert!(sandbox.working_directory_is_writable());
            assert!(sandbox.write_paths.contains(&sandbox_path(&active)));
            assert!(sandbox.write_paths.contains(&sandbox_path(&retained)));
        }
    }

    #[tokio::test]
    async fn sandbox_write_mounts_obey_read_only_attachments_at_and_above_them() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let workspace = dir.path().join("workspace");
        let reference = dir.path().join("reference");
        let cache = reference.join("cache");
        let temporary = dir.path().join("temporary");
        let output = reference.join("output");
        for path in [&workspace, &cache, &temporary, &output] {
            std::fs::create_dir_all(path).unwrap();
        }
        let roots = PolicyRoots {
            data_root: home.join(".swage"),
            home,
            environment: [
                ("XDG_CACHE_HOME", cache.clone()),
                ("TMPDIR", temporary.clone()),
            ]
            .into(),
        };
        let mut agent = AgentConfig::new("worker").with_tool_root(
            &workspace,
            vec![workspace.clone()],
            crate::turn::ToolRootSource::ManagedScratch,
        );
        agent.tool_output_directory = Some(output.clone());
        let policy = TrustedWorkspacePolicy {
            read_only_limits: vec![reference, temporary.clone()],
            ..Default::default()
        };
        let sandbox = build_sandbox_config(
            &agent,
            Some(&policy),
            &roots,
            &swage_config::ResolvedConfig::default(),
        )
        .unwrap();

        if let Ok(bwrap) = swage_sandbox::find_bwrap() {
            let mut command =
                swage_sandbox::policy_command(&bwrap, &sandbox, &[], &[], None).unwrap();
            let result = command
                .arg("--chdir")
                .arg(&workspace)
                .args([
                    "--",
                    "sh",
                    "-c",
                    r#"touch workspace-marker || exit 10
                        for dir do
                            test -r "$dir" || exit 11
                            if touch "$dir/marker" 2>/dev/null; then exit 12; fi
                        done"#,
                    "sh",
                ])
                .args([&cache, &temporary, &output])
                .output()
                .await
                .unwrap();
            assert!(
                result.status.success(),
                "{}: {}",
                result.status,
                String::from_utf8_lossy(&result.stderr),
            );
        }
        assert!(sandbox.working_directory_is_writable());
        for path in [&cache, &temporary, &output] {
            assert!(
                !sandbox.write_paths.contains(&sandbox_path(path)),
                "read-only attachment must hold over {}: {:?}",
                path.display(),
                sandbox.write_paths,
            );
        }
    }

    #[test]
    fn a_read_answer_keeps_a_cache_writable_and_a_read_only_attachment_holds_within_it() {
        use swage_protocol::client::question::{
            LocationAccess, QuestionPlace, QuestionSubject, RememberedAnswer, RememberedFor,
        };
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let workspace = dir.path().join("workspace");
        let data_root = home.join(".swage");
        let cache = home.join(".cache");
        let packages = cache.join("packages");
        let reference = cache.join("reference");
        for path in [&workspace, &data_root, &packages, &reference] {
            std::fs::create_dir_all(path).unwrap();
        }
        let place = QuestionPlace {
            session_id: Uuid::from_u128(1),
            topic_id: None,
            ..Default::default()
        };
        let answers = crate::question::SessionAnswers::applying_now(
            [RememberedAnswer {
                subject: QuestionSubject::Location {
                    path: packages.to_string_lossy().into_owned(),
                    access: LocationAccess::Read,
                },
                remembered_for: RememberedFor::Session {
                    session_id: place.session_id,
                },
                leaves_out: Vec::new(),
            }],
            &place,
            swage_protocol::client::question::AskingWork::Unread,
        );
        let roots = PolicyRoots {
            home: home.clone(),
            data_root: sandbox_path(&data_root),
            environment: LocationEnvironment::default(),
        };
        let mut policy = TrustedWorkspacePolicy {
            read_only_limits: vec![reference.clone()],
            ..Default::default()
        };
        grant_remembered_locations(&mut policy, &answers, None, true);
        let agent_config = AgentConfig::new("worker").with_tool_root(
            &workspace,
            vec![workspace.clone()],
            crate::turn::ToolRootSource::ManagedScratch,
        );
        let sandbox = build_sandbox_config(
            &agent_config,
            Some(&policy),
            &roots,
            &swage_config::ResolvedConfig::default(),
        )
        .unwrap();

        assert!(
            sandbox.write_paths.contains(&sandbox_path(&cache)),
            "{:?}",
            sandbox.write_paths
        );
        assert!(
            !sandbox.read_only_paths.contains(&sandbox_path(&packages)),
            "a read answer within the cache does not take its write away: {:?}",
            sandbox.read_only_paths
        );
        assert!(
            sandbox.read_only_paths.contains(&sandbox_path(&reference)),
            "a read-only attachment within the cache holds there: {:?}",
            sandbox.read_only_paths
        );

        // The cache is the person's, so it closes to writing while a change
        // waits for their yes, and the turn's own folder does not.
        policy.changes_wait = true;
        let sandbox = build_sandbox_config(
            &agent_config,
            Some(&policy),
            &roots,
            &swage_config::ResolvedConfig::default(),
        )
        .unwrap();
        assert!(sandbox.read_only_paths.contains(&sandbox_path(&cache)));
        assert!(!sandbox.write_paths.contains(&sandbox_path(&cache)));
        assert!(sandbox.write_paths.contains(&sandbox_path(&workspace)));
    }
}

#[cfg(test)]
mod offered_tool_tests;
#[cfg(test)]
mod sandbox_config_tests;
#[cfg(test)]
mod sandbox_guard_tests;
