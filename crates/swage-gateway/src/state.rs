use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, Ordering},
    },
};

#[cfg(test)]
use std::sync::atomic::AtomicUsize;

use chrono::{DateTime, Utc};

use tokio::sync::{Mutex as AsyncMutex, broadcast, mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use uuid::Uuid;

use swage_agent::ApprovalDecision;
use swage_codex::{AppServerConfig, AppServerSupervisor, RuntimeEvent};
use swage_config::{CommunicationConfig, ResolvedConfig};
use swage_hook::HookRegistry;
use swage_provider::{LlmProvider, UnsupportedVoiceProvider, VoiceProvider};
use swage_storage::{
    model::NewAuditEvent,
    store::{Storage, TopicStore},
};

use crate::channel_gateway::ChannelOrigin;
use crate::{
    capabilities::WorkflowCapabilities, device::DeviceRuntime, lifecycle::ActivityTracker,
    onboarding::RecoveryExportSnapshot, presence::PresenceRuntime, secret::SecretManager,
    telegram::TelegramClient, tool::ToolDispatcher, websocket::ServerEvent,
};

/// The conversation turn that asked the gateway to restart, recorded so
/// shutdown completes that turn cleanly and startup announces that Swage is
/// back on its thread.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct RestartRequester {
    pub(crate) session_id: Uuid,
    pub(crate) thread_id: Uuid,
    pub(crate) turn_id: Uuid,
    pub(crate) agent_id: String,
}

/// Endpoint limits shared by adapters using the same model, API and account.
pub(crate) type RouteOutputLimits =
    crate::model_connection::HeldByConnection<Arc<swage_provider::anthropic::StatedOutputLimits>>;

/// A gate's sender and its claim, retained until the gate settles.
pub struct ApprovalWaiter {
    pub(crate) login_marks: Arc<std::sync::OnceLock<u32>>,
    pub(crate) sender: Option<oneshot::Sender<ApprovalDecision>>,
}

impl From<oneshot::Sender<ApprovalDecision>> for ApprovalWaiter {
    fn from(sender: oneshot::Sender<ApprovalDecision>) -> Self {
        Self {
            login_marks: Arc::default(),
            sender: Some(sender),
        }
    }
}

#[cfg(test)]
impl ApprovalWaiter {
    pub(crate) fn send(self, decision: ApprovalDecision) -> Result<(), ApprovalDecision> {
        match self.sender {
            Some(sender) => sender.send(decision),
            None => Err(decision),
        }
    }
}

/// An item on a conversation view's ordered outbound queue. Carrying
/// subscription changes in the same FIFO as replayed and live frames ensures a
/// `subscribe` or `unsubscribe` takes effect at its acknowledgement and never
/// re-filters frames already queued ahead of it.
#[derive(Debug, Clone)]
pub(crate) enum ViewFrame {
    Event(Box<ServerEvent>),
    Subscribe(Vec<String>),
    Unsubscribe(Vec<String>),
}

impl ViewFrame {
    pub(crate) fn event(event: ServerEvent) -> Self {
        Self::Event(Box::new(event))
    }
}

enum SessionSender {
    Events(mpsc::UnboundedSender<ServerEvent>),
    View(mpsc::UnboundedSender<ViewFrame>),
}

impl SessionSender {
    fn send(&self, event: ServerEvent) -> bool {
        match self {
            Self::Events(tx) => tx.send(event).is_ok(),
            Self::View(tx) => tx.send(ViewFrame::event(event)).is_ok(),
        }
    }

    fn is_closed(&self) -> bool {
        match self {
            Self::Events(tx) => tx.is_closed(),
            Self::View(tx) => tx.is_closed(),
        }
    }
}

/// A session's attached views and the turn it is running, as they were told
/// of it.
#[derive(Default)]
pub(crate) struct SessionListeners {
    senders: Vec<SessionSender>,
    running_turn: Option<RunningTurn>,
}

pub(crate) const DEFAULT_MAX_REPLAY_TOOL_BYTES: usize = 16 * 1024 * 1024;
const REPLAY_TRUNCATED_NOTICE: &str =
    "[Output omitted from live replay due to size; reload after turn completes for full result]";

/// What a session's views have been sent since its running turn opened, in
/// the order sent: what a view attached now is sent first, so that it holds
/// the turn from its start. Consecutive pieces of text are kept as one.
/// Every frame is retained so no text, call or question is ever dropped; only
/// oversized tool arguments and results are compacted to a short notice once
/// retained tool payloads reach `max_tool_bytes`.
struct RunningTurn {
    turn_id: Uuid,
    frames: Vec<ServerEvent>,
    /// When each of `frames` was kept, in step with them: what began is sent
    /// again saying how long ago it did.
    kept_at: Vec<std::time::Instant>,
    // Only unfinished calls have previews. Keep a prefix for a view which
    // expands part-way through the call, never the history of its deltas.
    argument_previews: HashMap<u32, String>,
    retained_tool_bytes: usize,
    max_tool_bytes: usize,
}

impl RunningTurn {
    fn new(turn_id: Uuid) -> Self {
        Self::with_tool_payload_limit(turn_id, DEFAULT_MAX_REPLAY_TOOL_BYTES)
    }

    fn with_tool_payload_limit(turn_id: Uuid, max_tool_bytes: usize) -> Self {
        Self {
            turn_id,
            frames: Vec::new(),
            kept_at: Vec::new(),
            argument_previews: HashMap::new(),
            retained_tool_bytes: 0,
            max_tool_bytes,
        }
    }

    /// The turn's frames as a view attached now is sent them, in the order
    /// kept.
    fn replay(&self) -> impl Iterator<Item = ServerEvent> + '_ {
        self.frames
            .iter()
            .zip(&self.kept_at)
            .map(|(frame, kept_at)| replayed(frame, kept_at.elapsed()))
    }

    fn previews(&self) -> impl Iterator<Item = ServerEvent> + '_ {
        self.argument_previews
            .iter()
            .map(|(&index, content)| ServerEvent::ToolArguments {
                index,
                content: content.clone(),
                replace: true,
            })
    }

    fn keep(&mut self, event: &ServerEvent) {
        match event {
            ServerEvent::ToolPreparing { index, .. } => {
                self.argument_previews.insert(*index, String::new());
            }
            ServerEvent::ToolArguments { index, content, .. } => {
                if let Some(preview) = self.argument_previews.get_mut(index) {
                    preview.push_str(content);
                }
                return;
            }
            ServerEvent::ToolPreparationEnded { index } => {
                match index {
                    Some(index) => {
                        self.argument_previews.remove(index);
                    }
                    None => self.argument_previews.clear(),
                }
                // A joining view needs only proposals still being written.
                for i in (0..self.frames.len()).rev() {
                    if matches!(&self.frames[i], ServerEvent::ToolPreparing { index: at, .. }
                        if index.is_none_or(|index| index == *at))
                    {
                        self.frames.remove(i);
                        self.kept_at.remove(i);
                    }
                }
                return;
            }
            // A call's latest word stands in place of what it said before,
            // and its end in place of them all.
            ServerEvent::ToolProgress { call_id, .. } => self.forget_progress(call_id),
            ServerEvent::ToolEnd { call_id, .. } => self.forget_progress(call_id),
            _ => {}
        }
        if let (Some(ServerEvent::Token { content: kept }), ServerEvent::Token { content })
        | (
            Some(ServerEvent::Reasoning { content: kept }),
            ServerEvent::Reasoning { content },
        ) = (self.frames.last_mut(), event)
        {
            kept.push_str(content);
            return;
        }
        let mut kept_event = event.clone();
        if let Some(mut incoming_bytes) = uncompacted_tool_payload_bytes(&kept_event) {
            let notice_bytes = REPLAY_TRUNCATED_NOTICE.len() + 2;
            // If the incoming payload alone exceeds the whole budget, compact it
            // first so it does not needlessly evict earlier smaller payloads.
            if incoming_bytes > self.max_tool_bytes && incoming_bytes > notice_bytes {
                compact_event_for_replay(&mut kept_event);
                incoming_bytes = notice_bytes;
            }
            if self.retained_tool_bytes.saturating_add(incoming_bytes) > self.max_tool_bytes {
                for earlier in &mut self.frames {
                    if self.retained_tool_bytes.saturating_add(incoming_bytes)
                        <= self.max_tool_bytes
                    {
                        break;
                    }
                    if let Some(old_bytes) = uncompacted_tool_payload_bytes(earlier)
                        && old_bytes > notice_bytes
                    {
                        compact_event_for_replay(earlier);
                        self.retained_tool_bytes = self
                            .retained_tool_bytes
                            .saturating_sub(old_bytes)
                            .saturating_add(notice_bytes);
                    }
                }
            }
            if self.retained_tool_bytes.saturating_add(incoming_bytes) > self.max_tool_bytes
                && incoming_bytes > notice_bytes
            {
                compact_event_for_replay(&mut kept_event);
                incoming_bytes = notice_bytes;
            }
            self.retained_tool_bytes = self.retained_tool_bytes.saturating_add(incoming_bytes);
        }
        self.frames.push(kept_event);
        self.kept_at.push(std::time::Instant::now());
    }

    fn forget_progress(&mut self, of: &str) {
        let said = self.frames.iter().rposition(
            |frame| matches!(frame, ServerEvent::ToolProgress { call_id, .. } if call_id == of),
        );
        if let Some(index) = said {
            self.frames.remove(index);
            self.kept_at.remove(index);
        }
    }

    /// Whether `event` is this turn's closing frame. A turn that failed in
    /// its runtime says so in an `error` frame, which names no turn and so
    /// closes none: that turn's frames are kept until its events have all
    /// been sent ([`AppState::finish_turn_events`]).
    fn closed_by(&self, event: &ServerEvent) -> bool {
        match event {
            ServerEvent::TurnComplete { turn_id, .. }
            | ServerEvent::OutputSchemaFailed { turn_id, .. }
            | ServerEvent::TurnFailed { turn_id, .. }
            | ServerEvent::TurnInterrupted { turn_id, .. }
            | ServerEvent::Cancelled { turn_id } => *turn_id == self.turn_id,
            _ => false,
        }
    }
}

/// `frame` as it is sent again, `kept_for` after it was first sent: as it
/// was, but that a beginning says how long ago it was, since a view reading
/// the frame now would otherwise count from the moment it attached.
fn replayed(frame: &ServerEvent, kept_for: std::time::Duration) -> ServerEvent {
    let mut frame = frame.clone();
    if let ServerEvent::TurnStarted { began_ms_ago, .. }
    | ServerEvent::QueueDrained { began_ms_ago, .. }
    | ServerEvent::ToolPreparing { began_ms_ago, .. }
    | ServerEvent::ToolStart { began_ms_ago, .. }
    | ServerEvent::ContextCompaction {
        active: true,
        began_ms_ago,
    } = &mut frame
    {
        *began_ms_ago = Some(u64::try_from(kept_for.as_millis()).unwrap_or(u64::MAX));
    }
    frame
}

fn estimate_json_bytes(value: &serde_json::Value) -> usize {
    match value {
        serde_json::Value::Null => 4,
        serde_json::Value::Bool(_) => 5,
        serde_json::Value::Number(n) => n.to_string().len(),
        serde_json::Value::String(s) => s.len() + 2,
        serde_json::Value::Array(items) => 2 + items.iter().map(estimate_json_bytes).sum::<usize>(),
        serde_json::Value::Object(map) => {
            2 + map
                .iter()
                .map(|(k, v)| k.len() + 4 + estimate_json_bytes(v))
                .sum::<usize>()
        }
    }
}

fn uncompacted_tool_payload_bytes(event: &ServerEvent) -> Option<usize> {
    match event {
        ServerEvent::ToolEnd { result, .. } if result.as_str() != Some(REPLAY_TRUNCATED_NOTICE) => {
            Some(estimate_json_bytes(result))
        }
        ServerEvent::ToolStart { arguments, .. }
            if arguments.as_str() != Some(REPLAY_TRUNCATED_NOTICE) =>
        {
            Some(estimate_json_bytes(arguments))
        }
        _ => None,
    }
}

fn compact_event_for_replay(event: &mut ServerEvent) {
    match event {
        ServerEvent::ToolEnd { result, .. } => {
            *result = serde_json::Value::String(REPLAY_TRUNCATED_NOTICE.to_owned());
        }
        ServerEvent::ToolStart { arguments, .. } => {
            *arguments = serde_json::Value::String(REPLAY_TRUNCATED_NOTICE.to_owned());
        }
        _ => {}
    }
}

/// The two periods a view's socket is kept alive by
/// ([`swage_protocol::client::websocket`], *Liveness*).
#[derive(Debug, Clone, Copy)]
pub(crate) struct ViewLiveness {
    pub(crate) heartbeat_interval: std::time::Duration,
    pub(crate) silence_limit: std::time::Duration,
}

impl Default for ViewLiveness {
    fn default() -> Self {
        use swage_protocol::client::websocket::{
            DEFAULT_HEARTBEAT_INTERVAL_MS, DEFAULT_SILENCE_LIMIT_MS,
        };
        Self {
            heartbeat_interval: std::time::Duration::from_millis(DEFAULT_HEARTBEAT_INTERVAL_MS),
            silence_limit: std::time::Duration::from_millis(DEFAULT_SILENCE_LIMIT_MS),
        }
    }
}

impl ViewLiveness {
    /// How long the gateway hears nothing from a view before it releases
    /// the view's hold on its conversation.
    pub(crate) fn gateway_silence_limit(&self) -> std::time::Duration {
        std::time::Duration::from_millis(
            swage_protocol::client::websocket::gateway_silence_limit_ms(
                self.heartbeat_interval.as_millis() as u64,
                self.silence_limit.as_millis() as u64,
            ),
        )
    }
}

/// Shared application state available to all route handlers via axum's `State` extractor.
///
/// A handle to one [`GatewayState`], read through it as its fields. A
/// handler, task or turn holds the handle and not the state, so what the
/// gateway's state comes to hold never changes the size of the futures that
/// carry it. A change made through a handle is that handle's own: where
/// other handles share the state, it is copied first, as a clone of the
/// state always was.
#[derive(Clone)]
pub struct AppState(Arc<GatewayState>);

impl std::ops::Deref for AppState {
    type Target = GatewayState;

    fn deref(&self) -> &GatewayState {
        &self.0
    }
}

impl std::ops::DerefMut for AppState {
    fn deref_mut(&mut self) -> &mut GatewayState {
        Arc::make_mut(&mut self.0)
    }
}

/// What every handler and turn of the gateway shares. All fields are
/// wrapped in `Arc`, or are cheap to copy, so that copying the state for a
/// handle that changes it is cheap.
#[derive(Clone)]
pub struct GatewayState {
    #[cfg(feature = "test-fixtures")]
    pub(crate) test_root: Option<Arc<tempfile::TempDir>>,
    /// Configuration root selected when this gateway instance was constructed.
    pub config_root: PathBuf,
    /// Serialises config file updates and their corresponding runtime snapshots.
    pub(crate) config_updates: Arc<AsyncMutex<()>>,
    /// What the running providers were given for their keys
    /// (`provider_keys`), so a provider whose key now reads otherwise is
    /// built again.
    keys_built: Arc<std::sync::Mutex<crate::provider_keys::KeysBuilt>>,
    /// How many times the running providers have been built again for a
    /// key's change; a turn under way resolves its provider afresh when it
    /// moves.
    provider_key_changes: Arc<std::sync::atomic::AtomicU64>,
    /// The order in which providers' model listings were asked for.
    pub(crate) listing_reads: Arc<crate::settings::listing_refresh::ListingReads>,
    /// The checks of what each model does on its provider, waiting and
    /// under way.
    pub(crate) model_checks: Arc<crate::settings::model_check::ModelChecks>,
    /// What last stopped the gateway using each provider.
    pub(crate) provider_standings: Arc<crate::provider_standing::ProviderStandings>,
    /// What refusals have taught of the requests each model connection takes.
    pub(crate) model_corrections: Arc<crate::model_connection::HeldCorrections>,
    /// The workflow workers whose turns can be sent posts as they work.
    pub(crate) workers_at_work: Arc<crate::workflow::WorkersAtWork>,
    /// Persistent storage backend (sessions, threads, turns, messages, tool calls).
    pub storage: Arc<dyn Storage>,
    /// Topic storage backend. Separate from `storage` because `TopicStore` is
    /// not included in the `Storage` supertrait — consumers that need topic
    /// operations import it independently.
    pub topic_store: Arc<dyn TopicStore>,
    /// Hot-swapped voice provider for speech-to-text and text-to-speech.
    pub voice_provider: Arc<RwLock<Arc<dyn VoiceProvider>>>,
    /// Resolved configuration (server, provider, workspace, etc.).
    pub config: ResolvedConfig,
    /// Orders queue writes and their announcements against the durable take.
    pub(crate) queue_arrivals: Arc<AsyncMutex<()>>,
    pub(crate) turn_followers: Arc<crate::websocket::turn_follow::TurnFollowers>,
    /// Drained-turn relays keyed by turn, settled before releasing their session.
    pub(crate) turn_event_deliveries: Arc<AsyncMutex<crate::turn_queue::TurnEventDeliveries>>,
    /// The session claim held from the pending turn's creation through terminal delivery.
    pub(crate) turn_ownership: Arc<crate::turn::ownership::TurnOwnership>,
    /// Which registered delegated children have had their `turn_end` hooks told.
    pub(crate) child_turn_ends: Arc<crate::turn::ChildTurnEnds>,
    /// Deliveries of detached delegations' results, one at a time per thread.
    pub(crate) thread_deliveries: Arc<crate::turn::ThreadDeliveries>,
    pub(crate) session_authority: Arc<crate::session_authority::SessionAuthority>,

    /// The scripts schedules are running, to stop one by its schedule.
    pub(crate) running_scripts: crate::schedule::RunningScripts,
    /// Runs whose output is being sent again, shared by the page and tools.
    pub(crate) sending_runs: Arc<Mutex<HashSet<Uuid>>>,
    /// Makes each session's effort changes one at a time.
    pub(crate) effort_changes: Arc<crate::one_at_a_time::OneAtATime<Uuid>>,
    /// Detached workflow runs addressable by run id for cancellation.
    pub(crate) active_workflow_runs:
        Arc<AsyncMutex<HashMap<Uuid, crate::workflow::ActiveWorkflowRun>>>,
    /// A run started by a turn shares its provider work across engine
    /// generations. A child inherits the parent's entry until it resumes.
    /// A standalone run has none, so each worker starts independently.
    pub(crate) workflow_work: Arc<Mutex<HashMap<Uuid, swage_provider::live_work::LiveWork>>>,
    /// Fired once when graceful shutdown begins. Every run's engine halt is
    /// a child of it, so the gateway stopping halts each engine at once and
    /// leaves the run, and the journal entries it caught in flight, for the
    /// next start to resume, as a hard stop does. A person's Stop reaches a
    /// run through its generation in `active_workflow_runs` instead.
    pub(crate) workflow_shutdown: CancellationToken,
    /// In-memory liveness evidence for workflow workers which have not yet
    /// written their terminal journal result.
    pub active_workflow_workers: Arc<Mutex<HashMap<Uuid, swage_workflow::WorkerLiveness>>>,
    /// The conversations a view's socket holds, one view each.
    pub view_holds: crate::websocket::ViewHolds,
    /// The messages read off a view's socket that no conversation shows yet.
    pub arrivals: crate::websocket::Arrivals,
    /// Each session's attached views and the frames of its running turn.
    pub(crate) session_listeners: Arc<AsyncMutex<HashMap<Uuid, SessionListeners>>>,
    /// How often a view's socket is sent a heartbeat and how long it may
    /// stay silent.
    pub(crate) view_liveness: ViewLiveness,
    /// Dispatch pipeline: resolves tool lookups, permission checks, rate limiting,
    /// schema validation, execution, and leak detection for every tool call.
    pub tool_dispatcher: Arc<ToolDispatcher>,
    /// The browser process and profile outlive replaceable tool dispatchers.
    pub(crate) browser_runtime: Arc<crate::browser::lifecycle::BrowserRuntime>,
    /// Records the timestamp of the last significant gateway activity.
    ///
    /// Used by operator and presence surfaces to report how recently the
    /// gateway handled non-health work.
    pub activity_tracker: Arc<ActivityTracker>,

    /// Broadcast channel for server-wide event delivery.
    ///
    /// Used by the shutdown endpoint to push a `Shutdown` event to all
    /// connected WebSocket clients before the gateway terminates. Each
    /// WebSocket connection subscribes a receiver and merges it with its
    /// per-turn `mpsc` channel in the forwarding task.
    pub broadcast: broadcast::Sender<ServerEvent>,

    /// Cancellation token that triggers graceful shutdown on demand.
    ///
    /// The HTTP shutdown endpoint signals this token; the server's shutdown
    /// future awaits it alongside SIGTERM so either mechanism causes an
    /// orderly drain.
    pub shutdown_signal: CancellationToken,

    /// Whether graceful shutdown has begun cancelling active turns. Process
    /// signals reach that cleanup without signalling the HTTP shutdown token.
    pub(crate) turn_shutdown_started: Arc<AtomicBool>,
    /// Wake retries before shutdown waits for a claim they may hold.
    pub(crate) queue_takes_stopped: CancellationToken,
    /// Wake delayed hand-offs once shutdown has decided the held turns' endings.
    pub(crate) turn_endings_sealed: CancellationToken,

    /// Why every running turn is being stopped, set by shutdown before it
    /// wakes their tokens: each turn it cuts off then records itself
    /// interrupted, with this reason, in the same write as its partial reply.
    pub(crate) turn_interruption: Arc<std::sync::OnceLock<String>>,
    /// The turn that asked for a gateway restart, set before shutdown stops
    /// turns so that turn completes cleanly rather than ending interrupted.
    pub(crate) restart_completing_turn: Arc<std::sync::OnceLock<Uuid>>,

    /// Record writes a stopped turn leaves running on their own once the
    /// work that started them was dropped; shutdown waits for them, so the
    /// record of what a stopped turn did is not lost at exit.
    pub(crate) record_writes: tokio_util::task::TaskTracker,

    /// Work that ends by sending something out of Swage: a chat's reply, a
    /// schedule's output. Shutdown waits a while for it, so what a stopped
    /// turn has to say, and what a destination answered, is not lost at exit.
    pub(crate) sends: tokio_util::task::TaskTracker,

    /// Settings and workspace changes that finish even if the caller leaves.
    pub(crate) committed_changes: tokio_util::task::TaskTracker,

    /// Waiting gates retain their slot while a decision is being recorded.
    /// The sender is claimed under the map lock; an empty slot means another
    /// request owns the decision, rather than that the gate was abandoned.
    pub approval_channels: Arc<Mutex<HashMap<Uuid, ApprovalWaiter>>>,
    /// The settled questions whose answers are being followed now
    /// (`crate::question::waiting::follow_up`), so that each is once.
    pub(crate) questions_being_followed: Arc<Mutex<HashSet<Uuid>>>,
    /// Optional lifecycle hooks honoured by gateway-owned execution paths.
    pub hook_registry: Option<Arc<HookRegistry>>,
    pub(crate) plugin_invocations: crate::plugin::invocation::PluginInvocations,
    /// The installed plugins: their isolates, tools and enablement.
    pub plugins: Arc<crate::plugin::PluginService>,
    /// What the install stands around every call to a provider, read from
    /// `provider-calls.toml` as the gateway starts; none where it places
    /// nothing. Every adapter and model listing the gateway builds is given
    /// it ([`Self::provider_call_wrapper`]).
    pub(crate) provider_calls: Option<Arc<crate::plugin::provider_wrapper::InstallCallWrapper>>,
    /// The placement file the gateway read at startup, held for sandbox mounts.
    pub(crate) provider_call_placement_file: Option<Arc<swage_sandbox::HeldFile>>,
    /// The port this gateway serves, once startup has bound it. Sandboxed
    /// commands are refused it (turn/sandbox_policy.rs), as is the browser an
    /// agent drives (browser/own_address.rs).
    pub(crate) gateway_port: Option<u16>,
    /// The turn graph's revisions and the one that serves.
    pub turn_graph: Arc<crate::turn_graph::TurnGraphService>,
    /// Which skills are switched on for the install.
    pub skill_switches: Arc<crate::skill::switches::SkillSwitchService>,
    /// The count of changes to what sandbox policies are derived from.
    /// Whatever changes a grant in the record calls `changed()` on it, and
    /// every running turn's sandbox follows (turn/sandbox_policy.rs).
    pub(crate) sandbox_grants: crate::turn::SandboxGrants,
    /// What the person put on the list of what waits for their yes, for the
    /// turns that were running (turn/access/listed.rs).
    pub(crate) listed_meanwhile: crate::turn::access::listed::ListedMeanwhile,
    /// Session routing map for external channels.
    pub channel_routes: Arc<AsyncMutex<HashMap<ChannelOrigin, Uuid>>>,
    /// Runtime presence for recent clients and registered devices.
    pub presence: Arc<AsyncMutex<PresenceRuntime>>,
    /// Registered local and attached devices.
    pub devices: Arc<AsyncMutex<DeviceRuntime>>,
    /// Serialises agent definition snapshots, writes and their audit records.
    pub(crate) agent_definition_writes: Arc<AsyncMutex<()>>,
    /// Serialises task definition snapshots, writes and their audit records.
    pub(crate) task_definition_writes: Arc<AsyncMutex<()>>,
    /// Serialises workflow script snapshots, writes and their audit records.
    pub(crate) workflow_script_writes: Arc<AsyncMutex<()>>,
    /// Held while the messages in the chats' inbox are taken out of it.
    pub(crate) channel_drains: Arc<AsyncMutex<()>>,
    /// One-time device pairing codes awaiting redemption by a remote device.
    pub pairing_codes: Arc<AsyncMutex<HashMap<String, PairingCodeRecord>>>,
    /// Canonical secret-management and resolution surface.
    pub secret_manager: Arc<SecretManager>,
    /// What starts the makers' programs that turns can run in.
    pub(crate) installed_programs: Arc<crate::installed_program::process::Installed>,
    /// Configured Telegram bot client, if the channel is enabled.
    pub telegram: Option<Arc<TelegramClient>>,
    /// Recently produced recovery exports available for operator download.
    ///
    /// Recovery bundles include secret material when managed secrets are in use,
    /// so this catalogue is intentionally process-local until the product has
    /// an explicit encrypted archive retention model.
    pub recovery_exports: Arc<AsyncMutex<Vec<RecoveryExportSnapshot>>>,
    /// What a restart goes by, where this process is a gateway that can
    /// start itself again ([`crate::self_restart`]).
    pub(crate) fresh_start: Option<Arc<crate::startup::FreshStart>>,
    /// Whether the stop under way is to be followed by a fresh start.
    restart_asked: Arc<AtomicBool>,
    /// The agent turn that requested a restart, where one did.
    restart_requester: Arc<Mutex<Option<RestartRequester>>>,
    /// The token gate on a binding beyond loopback; open until startup reads
    /// the binding and the token (crate::access_gate).
    pub access_gate: crate::access_gate::SharedAccessGate,
    /// Whether this machine can run the per-turn sandbox, probed once per
    /// process on first read — at startup in a running gateway
    /// (crate::host_sandbox).
    pub host_sandbox_finding: Arc<std::sync::OnceLock<crate::host_sandbox::HostSandbox>>,
    /// What the gateway's own page presents on each WebSocket it opens,
    /// made anew for this run (crate::page_token).
    pub page_token: Arc<crate::page_token::PageToken>,
    /// Hot-swapped runtime config used by new turns and settings reads.
    pub runtime_config: Arc<RwLock<ResolvedConfig>>,
    /// Names this run of the gateway, so that a revision of the running
    /// configuration is told from the same number in another run.
    pub gateway_run: Uuid,
    /// Hot-swapped provider catalogue used by new turns.
    pub runtime_provider: Arc<RwLock<Arc<dyn LlmProvider>>>,
    route_output_limits: Arc<RwLock<Arc<RouteOutputLimits>>>,
    /// Hot-swapped base tool dispatcher used to build new turn dispatchers.
    pub runtime_tool_dispatcher: Arc<RwLock<Arc<ToolDispatcher>>>,
    /// One long-lived Codex App Server, started lazily by sign-in, discovery,
    /// or the first Codex-backed turn.
    pub codex_supervisor: Arc<AppServerSupervisor>,
    /// Runtime-owned git worktrees used by placed workflow and delegated workers.
    pub worktree_host: Arc<crate::worktree::WorktreeHost>,
    /// Reschedulable inter-agent message expiry task.
    agent_message_expiry: Arc<Mutex<Option<AgentMessageExpiryRuntime>>>,
    agent_message_expiry_tasks: TaskTracker,
    #[cfg(test)]
    dispatcher_build_failures_remaining: Arc<AtomicUsize>,
    #[cfg(test)]
    test_sandbox_enabled: bool,
}

struct AgentMessageExpiryRuntime {
    communication: CommunicationConfig,
    shutdown: CancellationToken,
}

#[derive(Debug, Clone)]
pub struct PairingCodeRecord {
    pub expires_at: DateTime<Utc>,
}

/// How the Codex App Server is started: as the Codex providers of `config`
/// say, which all have it one way.
pub(crate) fn codex_app_server(
    config: &ResolvedConfig,
    config_root: &std::path::Path,
) -> AppServerConfig {
    let provider = config
        .providers
        .entries
        .values()
        .find(|provider| provider.protocol == swage_config::Protocol::Codex);
    let state_dir = provider
        .and_then(|provider| provider.state_dir.clone())
        .unwrap_or_else(|| config_root.join("codex"));
    let mut server = AppServerConfig::codex(state_dir);
    if let Some(command) = provider.and_then(|provider| provider.command.clone()) {
        server.command = command;
    }
    server
}

impl AppState {
    /// Wait for what is being sent out of Swage, no longer than one request
    /// to a destination may take.
    pub(crate) async fn drain_sends(&self) {
        self.sends.close();
        let wait = crate::channel_gateway::WEBHOOK_REQUEST_TIMEOUT.max(
            self.telegram
                .as_ref()
                .map(|client| client.request_timeout)
                .unwrap_or_default(),
        );
        if tokio::time::timeout(wait, self.sends.wait()).await.is_err() {
            tracing::warn!("something was still being sent out of Swage at shutdown");
        }
    }

    /// Wait for writes and their records once callers have stopped.
    pub(crate) async fn drain_committed_changes(&self) {
        self.committed_changes.close();
        self.committed_changes.wait().await;
    }

    /// Worktrees that must survive startup recovery for replay or integration.
    pub(crate) async fn worktree_recovery_claims(
        &self,
    ) -> Result<crate::worktree::WorktreeRecoveryClaims, String> {
        let mut replayable_owner_ids = self
            .storage
            .list_interrupted_workflow_runs()
            .await
            .map_err(|error| error.to_string())?
            .into_iter()
            .map(|run| run.id)
            .collect::<HashSet<_>>();

        let topic_ids = self
            .topic_store
            .list_scopes()
            .await
            .map_err(|error| error.to_string())?
            .into_iter()
            .map(|topic| topic.id)
            .collect::<HashSet<_>>();
        replayable_owner_ids.extend(
            self.storage
                .list_parked_workflow_runs()
                .await
                .map_err(|error| error.to_string())?
                .into_iter()
                .filter(|run| topic_ids.contains(&run.topic_id))
                .map(|run| run.id),
        );

        let mut retained_paths = HashSet::new();
        for topic_id in topic_ids {
            let runs = self
                .storage
                .list_workflow_runs(topic_id)
                .await
                .map_err(|error| error.to_string())?;
            for run in runs {
                for entry in self
                    .storage
                    .list_workflow_journal(run.id)
                    .await
                    .map_err(|error| error.to_string())?
                {
                    if entry.kind != "agent_call" || entry.status != "completed" {
                        continue;
                    }
                    let Some(result) = entry.result else {
                        continue;
                    };
                    let Some(worktree) = result.get("worktree") else {
                        continue;
                    };
                    if worktree.get("changed").and_then(serde_json::Value::as_bool) == Some(true)
                        && worktree.get("removed").and_then(serde_json::Value::as_bool)
                            == Some(false)
                    {
                        let path = result
                            .get("working_directory")
                            .and_then(serde_json::Value::as_str)
                            .ok_or_else(|| {
                                format!(
                                    "completed changed worktree record {} has no working directory",
                                    entry.id
                                )
                            })?;
                        retained_paths.insert(PathBuf::from(path));
                    }
                }
            }
        }
        Ok(crate::worktree::WorktreeRecoveryClaims {
            replayable_owner_ids,
            retained_paths,
        })
    }

    /// Construct application state with a root already selected by the caller.
    ///
    /// Startup and root-sensitive tests use this entry point so state
    /// construction cannot be redirected by a concurrent process-environment
    /// change between root discovery and retention.
    pub fn new_with_config_root(
        storage: Arc<dyn Storage>,
        topic_store: Arc<dyn TopicStore>,
        provider: Arc<dyn LlmProvider>,
        config: ResolvedConfig,
        tool_dispatcher: ToolDispatcher,
        hook_registry: Option<Arc<HookRegistry>>,
        config_root: PathBuf,
    ) -> Self {
        let (broadcast, _) = broadcast::channel(16);
        let provider_standings = Arc::new(crate::provider_standing::ProviderStandings::default());
        provider_standings.announce_on(broadcast.clone());
        let tool_dispatcher = Arc::new(tool_dispatcher);
        let installed_programs = Arc::new(crate::installed_program::process::Installed::new(
            config_root.clone(),
            storage.registered_secret_values(),
        ));
        let codex_supervisor = AppServerSupervisor::new(
            codex_app_server(&config, &config_root),
            storage.registered_secret_values(),
        );
        let worktree_root = config_root.join(crate::worktree::WORKTREES_DIR);
        let plugins = Arc::new(crate::plugin::PluginService::new(
            storage.clone(),
            config_root.join(crate::plugin::PLUGINS_DIR),
        ));
        let turn_graph = Arc::new(crate::turn_graph::TurnGraphService::new(
            storage.clone(),
            topic_store.clone(),
            Arc::clone(&plugins),
        ));
        let skill_switches = Arc::new(crate::skill::switches::SkillSwitchService::new(
            storage.clone(),
        ));
        let mut codex_runtime_events = codex_supervisor.subscribe_runtime();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let audit_storage = storage.clone();
            runtime.spawn(async move {
                while let Ok(event) = codex_runtime_events.recv().await {
                    if let Err(error) = record_codex_runtime_event(&audit_storage, event).await {
                        tracing::warn!(%error, "failed to record Codex runtime lifecycle");
                    }
                }
            });
        }
        let browser_runtime = Arc::new(crate::browser::lifecycle::BrowserRuntime::new(
            crate::browser::BrowserConfig::from_tool_config(
                &config.runtime.tools.browser,
                &config_root,
            ),
            Arc::clone(&storage),
        ));
        Self(Arc::new(GatewayState {
            #[cfg(feature = "test-fixtures")]
            test_root: None,
            config_root,
            config_updates: Arc::new(AsyncMutex::new(())),
            keys_built: Arc::default(),
            provider_key_changes: Arc::default(),
            listing_reads: Arc::default(),
            model_checks: Arc::default(),
            provider_standings,
            model_corrections: Arc::default(),
            workers_at_work: Arc::default(),
            storage: storage.clone(),
            topic_store,
            voice_provider: Arc::new(RwLock::new(Arc::new(UnsupportedVoiceProvider::new(
                "voice is unavailable for the configured runtime",
            )))),
            config: config.clone(),
            queue_arrivals: Arc::default(),
            turn_followers: Arc::default(),
            turn_event_deliveries: Arc::new(AsyncMutex::new(HashMap::new())),
            turn_ownership: Arc::default(),
            child_turn_ends: Arc::default(),
            thread_deliveries: Arc::default(),
            session_authority: Arc::default(),
            running_scripts: Default::default(),
            sending_runs: Default::default(),
            effort_changes: Arc::default(),
            active_workflow_runs: Arc::new(AsyncMutex::new(HashMap::new())),
            workflow_work: Arc::default(),
            workflow_shutdown: CancellationToken::new(),
            active_workflow_workers: Arc::new(Mutex::new(HashMap::new())),
            view_holds: crate::websocket::ViewHolds::default(),
            arrivals: crate::websocket::Arrivals::default(),
            session_listeners: Arc::new(AsyncMutex::new(HashMap::new())),
            view_liveness: ViewLiveness::default(),
            tool_dispatcher: tool_dispatcher.clone(),
            activity_tracker: Arc::new(ActivityTracker::new()),
            broadcast,
            shutdown_signal: CancellationToken::new(),
            turn_shutdown_started: Arc::new(AtomicBool::new(false)),
            queue_takes_stopped: CancellationToken::new(),
            turn_endings_sealed: CancellationToken::new(),
            turn_interruption: Default::default(),
            restart_completing_turn: Default::default(),
            record_writes: tokio_util::task::TaskTracker::new(),
            sends: tokio_util::task::TaskTracker::new(),
            committed_changes: tokio_util::task::TaskTracker::new(),
            approval_channels: Arc::new(Mutex::new(HashMap::new())),
            questions_being_followed: Default::default(),
            hook_registry,
            plugin_invocations: Default::default(),
            plugins,
            provider_calls: None,
            provider_call_placement_file: None,
            gateway_port: None,
            turn_graph,
            skill_switches,
            sandbox_grants: crate::turn::SandboxGrants::default(),
            listed_meanwhile: Default::default(),
            channel_routes: Arc::new(AsyncMutex::new(HashMap::new())),
            presence: Arc::new(AsyncMutex::new(PresenceRuntime::default())),
            devices: Arc::new(AsyncMutex::new(DeviceRuntime::default())),
            agent_definition_writes: Arc::new(AsyncMutex::new(())),
            task_definition_writes: Arc::new(AsyncMutex::new(())),
            workflow_script_writes: Arc::new(AsyncMutex::new(())),
            channel_drains: Arc::new(AsyncMutex::new(())),
            pairing_codes: Arc::new(AsyncMutex::new(HashMap::new())),
            secret_manager: Arc::new(SecretManager::new(storage.clone())),
            installed_programs,
            telegram: None,
            recovery_exports: Arc::new(AsyncMutex::new(Vec::new())),
            fresh_start: None,
            restart_asked: Arc::new(AtomicBool::new(false)),
            restart_requester: Arc::new(Mutex::new(None)),
            access_gate: Arc::new(crate::access_gate::AccessGate::open()),
            host_sandbox_finding: Arc::default(),
            page_token: Arc::new(crate::page_token::PageToken::generate()),
            runtime_config: Arc::new(RwLock::new(config)),
            gateway_run: Uuid::new_v4(),
            runtime_provider: Arc::new(RwLock::new(provider)),
            route_output_limits: Arc::default(),
            runtime_tool_dispatcher: Arc::new(RwLock::new(tool_dispatcher)),
            browser_runtime,
            codex_supervisor,
            worktree_host: Arc::new(crate::worktree::WorktreeHost::new(
                crate::worktree::WorktreeConfig {
                    root: worktree_root,
                },
            )),
            agent_message_expiry: Arc::new(Mutex::new(None)),
            agent_message_expiry_tasks: TaskTracker::new(),
            #[cfg(test)]
            dispatcher_build_failures_remaining: Arc::new(AtomicUsize::new(0)),
            #[cfg(test)]
            test_sandbox_enabled: false,
        }))
    }

    #[cfg(test)]
    pub(crate) fn with_worktree_root(mut self, root: impl Into<std::path::PathBuf>) -> Self {
        self.worktree_host = Arc::new(crate::worktree::WorktreeHost::new(
            crate::worktree::WorktreeConfig { root: root.into() },
        ));
        self
    }

    #[cfg(test)]
    pub(crate) fn with_test_sandbox(mut self) -> Self {
        self.test_sandbox_enabled = true;
        self
    }

    #[cfg(test)]
    pub(crate) fn test_sandbox_enabled(&self) -> bool {
        self.test_sandbox_enabled
    }

    #[cfg(test)]
    pub(crate) fn fail_next_dispatcher_builds(&self, count: usize) {
        self.dispatcher_build_failures_remaining
            .store(count, Ordering::SeqCst);
    }

    #[cfg(test)]
    pub(crate) fn take_dispatcher_build_failure(&self) -> bool {
        self.dispatcher_build_failures_remaining
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |remaining| {
                remaining.checked_sub(1)
            })
            .is_ok()
    }

    /// Whether anything saved waits for the gateway to start again: the
    /// wrappers around its provider calls, which it reads only then.
    pub async fn restart_required(&self) -> Result<bool, crate::error::ApiError> {
        crate::plugin::provider_wrapper_settings::restart_required(self).await
    }

    /// Whether this gateway can start itself again.
    pub fn can_restart(&self) -> bool {
        self.fresh_start.is_some()
    }

    /// Stop the gateway, and start it again afterwards where `restarting`.
    /// `reason` is what connected pages are told. The latest request is the
    /// one that stands, so a stop asked for during a restart is a stop.
    pub(crate) fn end_run(&self, reason: String, restarting: bool) {
        self.restart_asked.store(restarting, Ordering::SeqCst);
        // Failing to send means no page is connected to be told.
        let _ = self.broadcast.send(ServerEvent::Shutdown { reason });
        self.shutdown_signal.cancel();
    }

    /// Begin a graceful restart. Connected views receive `ServerEvent::Shutdown`
    /// once `shutdown_active_turns` finishes settling running turns, so a turn
    /// that asked for the restart can deliver its clean completion first.
    pub(crate) fn begin_restart(&self) {
        self.restart_asked.store(true, Ordering::SeqCst);
        self.shutdown_signal.cancel();
    }

    /// Record the agent turn that requested a gateway restart.
    pub(crate) fn set_restart_requester(&self, requester: RestartRequester) {
        let _ = self.restart_completing_turn.set(requester.turn_id);
        *self
            .restart_requester
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(requester);
    }

    /// The agent turn that requested a gateway restart, if any.
    pub(crate) fn restart_requester(&self) -> Option<RestartRequester> {
        self.restart_requester
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// Whether `turn_id` is the turn that requested the restart under way.
    pub(crate) fn is_restart_completing_turn(&self, turn_id: Uuid) -> bool {
        self.restart_completing_turn.get() == Some(&turn_id)
    }

    /// Whether the stop under way is to be followed by a fresh start.
    pub(crate) fn restart_asked(&self) -> bool {
        self.restart_asked.load(Ordering::SeqCst)
    }

    /// Register a test's channel to hear what the session's views are sent
    /// from now on, without attaching it as a view.
    #[cfg(test)]
    pub(crate) async fn listen_to_session(
        &self,
        session_id: Uuid,
        sender: mpsc::UnboundedSender<ServerEvent>,
    ) {
        let mut listeners = self.session_listeners.lock().await;
        listeners
            .entry(session_id)
            .or_default()
            .senders
            .push(SessionSender::Events(sender));
    }

    /// Attach a view to a session: tell it that it holds the conversation
    /// and on what terms, send it the running turn from its start, and
    /// register its channel for what follows. One lock covers all three, so
    /// every frame of the turn reaches the view either inside the replay or
    /// after it. `channels` are the channels in force on the view's socket.
    pub async fn attach_view(
        &self,
        session_id: Uuid,
        sender: mpsc::UnboundedSender<ServerEvent>,
        channels: Vec<String>,
    ) {
        self.attach_session_sender(session_id, SessionSender::Events(sender), channels)
            .await;
    }

    /// Same as [`Self::attach_view`] for a WebSocket connection whose outbound
    /// FIFO also carries subscription changes behind already-queued frames.
    pub(crate) async fn attach_view_channel(
        &self,
        session_id: Uuid,
        sender: mpsc::UnboundedSender<ViewFrame>,
        channels: Vec<String>,
    ) {
        self.attach_session_sender(session_id, SessionSender::View(sender), channels)
            .await;
    }

    /// Queue the acknowledgement and the current argument prefixes under
    /// the same lock as live delivery. A fragment is either in the snapshot
    /// or queued after it, even while a provider is writing continuously.
    pub(crate) async fn subscribe_view(
        &self,
        session_id: Uuid,
        sender: &mpsc::UnboundedSender<ViewFrame>,
        channels: Vec<String>,
    ) {
        let previews = channels.iter().any(|name| name == "tool_arguments");
        let listeners = self.session_listeners.lock().await;
        let _ = sender.send(ViewFrame::Subscribe(channels));
        if previews
            && let Some(turn) = listeners
                .get(&session_id)
                .and_then(|s| s.running_turn.as_ref())
        {
            for preview in turn.previews() {
                let _ = sender.send(ViewFrame::event(preview));
            }
        }
    }

    async fn attach_session_sender(
        &self,
        session_id: Uuid,
        sender: SessionSender,
        channels: Vec<String>,
    ) {
        let mut listeners = self.session_listeners.lock().await;
        let session = listeners.entry(session_id).or_default();
        let running = session.running_turn.as_ref();
        let _ = sender.send(ServerEvent::Attached {
            channels,
            heartbeat_interval_ms: self.view_liveness.heartbeat_interval.as_millis() as u64,
            silence_limit_ms: self.view_liveness.silence_limit.as_millis() as u64,
            running_turn_id: running.map(|turn| turn.turn_id),
        });
        if let Some(turn) = running {
            let turn_id = turn.turn_id;
            let _ = sender.send(ServerEvent::TurnReplayStarted { turn_id });
            for frame in turn.replay() {
                let _ = sender.send(frame);
            }
            for preview in turn.previews() {
                let _ = sender.send(preview);
            }
            let _ = sender.send(ServerEvent::TurnReplayEnded { turn_id });
        }
        session.senders.push(sender);
    }

    /// Deliver an event to every view attached to the session, and keep it
    /// with the running turn's frames while a turn runs. Events other than
    /// the model's own words ([`crate::answer_masking::mask_server_event`])
    /// are masked against the registered secret values before being retained,
    /// so that rotating or revoking a secret mid-turn cannot expose a value
    /// that the original socket masked. The same lock covers a view's attachment, so a
    /// view attached while the turn runs is sent each of its frames once.
    pub async fn send_to_session(&self, session_id: Uuid, event: &ServerEvent) {
        let event =
            crate::answer_masking::mask_server_event(self.storage.as_ref(), event.clone()).await;
        let mut listeners = self.session_listeners.lock().await;
        let session = listeners.entry(session_id).or_default();
        if let ServerEvent::QueueRestored { inputs, .. } = &event {
            for input in inputs {
                self.turn_followers.requeued(input.id);
            }
        }
        if let ServerEvent::QueueDrained { turn_id, .. }
        | ServerEvent::TurnStarted { turn_id, .. } = &event
        {
            session.running_turn = Some(RunningTurn::new(*turn_id));
        }
        if let Some(turn) = &mut session.running_turn {
            if turn.closed_by(&event) {
                session.running_turn = None;
            } else {
                turn.keep(&event);
            }
        }
        session.senders.retain(|sender| sender.send(event.clone()));
        if session.senders.is_empty() && session.running_turn.is_none() {
            listeners.remove(&session_id);
        }
    }

    /// Whether a turn is running in any session.
    pub(crate) async fn runs_a_turn(&self) -> bool {
        self.session_listeners
            .lock()
            .await
            .values()
            .any(|session| session.running_turn.is_some())
    }

    /// The turn has sent its last event: its frames are kept no longer.
    pub(crate) async fn finish_turn_events(&self, session_id: Uuid, turn_id: Uuid) {
        let mut listeners = self.session_listeners.lock().await;
        if let Some(session) = listeners.get_mut(&session_id)
            && session
                .running_turn
                .as_ref()
                .is_some_and(|turn| turn.turn_id == turn_id)
        {
            session.running_turn = None;
            session.senders.retain(|sender| !sender.is_closed());
            if session.senders.is_empty() {
                listeners.remove(&session_id);
            }
        }
    }

    /// The gateway serves `port`: refuse it to all that runs for an agent on
    /// this machine, since a request from here is taken as the person's.
    pub fn serve_on_port(&mut self, port: u16) {
        self.gateway_port = Some(port);
        self.browser_runtime.gateway_serves(port);
    }

    /// What this machine's sandbox probe found, probing on first read.
    pub fn host_sandbox(&self) -> &crate::host_sandbox::HostSandbox {
        self.host_sandbox_finding
            .get_or_init(crate::host_sandbox::HostSandbox::probe)
    }

    #[doc(hidden)]
    pub async fn browser_host_for_tests(&self) -> Option<Arc<crate::browser::BrowserHost>> {
        self.browser_runtime.host().await
    }

    pub fn active_config(&self) -> ResolvedConfig {
        self.runtime_config
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// What the running configuration's default provider's adapter carries,
    /// never narrowed by any one model's answer: each turn narrows it to its
    /// own model's. A protocol that carries no images refuses image uploads
    /// outright. Read afresh, so a settings save is followed at once.
    pub fn default_workflow_capabilities(&self) -> WorkflowCapabilities {
        WorkflowCapabilities::for_protocol(self.active_config().default_provider_protocol())
    }

    /// What stands around this install's provider calls, as the adapters
    /// take it.
    pub(crate) fn provider_call_wrapper(&self) -> Option<Arc<dyn swage_provider::CallWrapper>> {
        self.provider_calls
            .clone()
            .map(|wrapper| wrapper as Arc<dyn swage_provider::CallWrapper>)
    }

    /// Stand `wrapper` around this install's provider calls, served from its
    /// installed plugins. Startup does this once, before any provider is
    /// built from the state.
    pub(crate) fn place_provider_wrappers(
        &mut self,
        wrapper: Arc<crate::plugin::provider_wrapper::InstallCallWrapper>,
    ) {
        wrapper.serve_from(self);
        self.provider_calls = Some(wrapper);
    }

    pub fn active_provider(&self) -> Arc<dyn LlmProvider> {
        self.runtime_provider
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    pub fn active_voice_provider(&self) -> Arc<dyn VoiceProvider> {
        self.voice_provider
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    pub fn replace_voice_provider(&self, voice_provider: Arc<dyn VoiceProvider>) {
        *self
            .voice_provider
            .write()
            .unwrap_or_else(|error| error.into_inner()) = voice_provider;
    }

    pub fn active_tool_dispatcher(&self) -> Arc<ToolDispatcher> {
        self.runtime_tool_dispatcher
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// Names rules can use here, including grants whose work now belongs
    /// to several tools and plugin tools installed only for a turn.
    pub(crate) fn tool_names(&self) -> std::collections::BTreeSet<String> {
        self.active_tool_dispatcher()
            .registry()
            .list()
            .into_iter()
            .flat_map(|name| std::iter::once(name).chain(swage_tool::operation::of_tool(name)))
            .map(str::to_owned)
            .chain(self.plugins.serving_tool_names())
            .collect()
    }

    pub fn replace_runtime(
        &self,
        config: ResolvedConfig,
        provider: Arc<dyn LlmProvider>,
        tool_dispatcher: ToolDispatcher,
    ) {
        let previous_communication = self.active_config().runtime.communication;
        let next_communication = config.runtime.communication.clone();
        crate::old_servers::allow_configured(&config);
        *self
            .runtime_config
            .write()
            .unwrap_or_else(|error| error.into_inner()) = config;
        self.replace_provider(provider);
        *self
            .runtime_tool_dispatcher
            .write()
            .unwrap_or_else(|error| error.into_inner()) = Arc::new(tool_dispatcher);
        self.reschedule_agent_message_expiry_if_needed(previous_communication, next_communication);
    }

    /// Record what the chat providers just installed were given for their
    /// keys, by provider id.
    pub(crate) fn note_chat_keys_built(
        &self,
        chat: std::collections::HashMap<String, crate::provider_keys::BuiltKey>,
    ) {
        self.keys_built
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .chat = chat;
    }

    /// Record what the voice provider just installed was given for its key,
    /// with the provider whose key it is.
    pub(crate) fn note_voice_key_built(
        &self,
        voice: Option<(String, crate::provider_keys::BuiltKey)>,
    ) {
        self.keys_built
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .voice = voice;
    }

    /// What the running providers were given for their keys.
    pub(crate) fn keys_built(&self) -> crate::provider_keys::KeysBuilt {
        self.keys_built
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// Note that a provider key has changed, so each turn under way
    /// resolves its provider afresh for its next model call.
    pub(crate) fn note_provider_keys_changed(&self) {
        self.provider_key_changes.fetch_add(1, Ordering::AcqRel);
    }

    /// How many provider key changes have been noted.
    pub(crate) fn provider_key_changes(&self) -> u64 {
        self.provider_key_changes.load(Ordering::Acquire)
    }

    /// The count of provider key changes, shared, for a provider handle to
    /// follow.
    pub(crate) fn provider_key_change_counter(&self) -> Arc<std::sync::atomic::AtomicU64> {
        Arc::clone(&self.provider_key_changes)
    }

    pub(crate) fn route_output_limits(&self) -> Arc<RouteOutputLimits> {
        self.route_output_limits
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// Swap the live provider alone — once installed plugins have loaded
    /// and can serve the provider entries they speak for — leaving the
    /// configuration and tool dispatcher as they are.
    pub fn replace_provider(&self, provider: Arc<dyn LlmProvider>) {
        *self
            .route_output_limits
            .write()
            .unwrap_or_else(|error| error.into_inner()) = Arc::default();
        *self
            .runtime_provider
            .write()
            .unwrap_or_else(|error| error.into_inner()) = provider;
    }

    /// Swap the live tool dispatcher alone — after a plugin install adds
    /// tools — leaving the configuration and provider as they are.
    pub fn replace_tool_dispatcher(&self, tool_dispatcher: ToolDispatcher) {
        *self
            .runtime_tool_dispatcher
            .write()
            .unwrap_or_else(|error| error.into_inner()) = Arc::new(tool_dispatcher);
    }

    pub fn start_agent_message_expiry(&self) {
        self.replace_agent_message_expiry(self.active_config().runtime.communication);
    }

    pub fn stop_agent_message_expiry(&self) {
        if let Some(runtime) = self
            .agent_message_expiry
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take()
        {
            runtime.shutdown.cancel();
        }
    }

    pub(crate) async fn drain_agent_message_expiry(&self) {
        self.agent_message_expiry_tasks.close();
        self.stop_agent_message_expiry();
        self.agent_message_expiry_tasks.wait().await;
    }

    fn reschedule_agent_message_expiry_if_needed(
        &self,
        previous: CommunicationConfig,
        next: CommunicationConfig,
    ) {
        if previous == next {
            return;
        }
        let should_reschedule = self
            .agent_message_expiry
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
            .is_some_and(|runtime| runtime.communication != next);
        if should_reschedule {
            self.replace_agent_message_expiry(next);
        }
    }

    fn replace_agent_message_expiry(&self, communication: CommunicationConfig) {
        let mut expiry = self
            .agent_message_expiry
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if self.agent_message_expiry_tasks.is_closed() {
            return;
        }
        let interval = std::time::Duration::from_secs(communication.expiry_interval_secs);
        let shutdown = CancellationToken::new();
        let handle = swage_agent::expiry::spawn_expiry_task_until_cancelled(
            self.storage.clone(),
            interval,
            shutdown.clone(),
        );
        self.agent_message_expiry_tasks.spawn(async move {
            if let Err(error) = handle.await {
                tracing::warn!(%error, "Agent message expiry did not stop cleanly");
            }
        });
        let previous = expiry.replace(AgentMessageExpiryRuntime {
            communication,
            shutdown,
        });
        if let Some(previous) = previous {
            previous.shutdown.cancel();
        }
    }

    #[cfg(test)]
    pub(crate) fn active_agent_message_expiry_communication(&self) -> Option<CommunicationConfig> {
        self.agent_message_expiry
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
            .map(|runtime| runtime.communication.clone())
    }
}

async fn record_codex_runtime_event(
    storage: &Arc<dyn Storage>,
    event: RuntimeEvent,
) -> Result<(), swage_core::StorageError> {
    let (summary, metadata) = match event {
        RuntimeEvent::Spawned {
            command,
            pid,
            cli_version,
        } => (
            "Codex App Server spawned",
            serde_json::json!({
                "lifecycle":"spawned",
                "command":command,
                "pid":pid,
                "cli_version":cli_version,
            }),
        ),
        RuntimeEvent::Initialised { user_agent } => (
            "Codex App Server initialised",
            serde_json::json!({
                "lifecycle":"initialised",
                "user_agent":user_agent,
            }),
        ),
        RuntimeEvent::Stopped { reason } => (
            "Codex App Server stopped",
            serde_json::json!({
                "lifecycle":"stopped",
                "reason":reason,
            }),
        ),
    };
    storage
        .create_audit_event(NewAuditEvent {
            id: Uuid::new_v4().to_string(),
            session_id: None,
            entity_kind: "gateway".to_string(),
            entity_id: "codex-app-server".to_string(),
            event_kind: "codex_runtime".to_string(),
            summary: summary.to_string(),
            metadata,
        })
        .await?;
    Ok(())
}

#[cfg(test)]
mod codex_runtime_audit_tests {
    use super::*;
    use swage_storage::SqliteStorage;

    #[tokio::test(flavor = "multi_thread")]
    async fn lifecycle_events_are_recorded_at_gateway_grain() {
        let storage: Arc<dyn Storage> = Arc::new(SqliteStorage::in_memory().unwrap());
        for event in [
            RuntimeEvent::Spawned {
                command: "codex".to_string(),
                pid: 42,
                cli_version: Some("codex 1".to_string()),
            },
            RuntimeEvent::Initialised {
                user_agent: Some("swage-test".to_string()),
            },
            RuntimeEvent::Stopped {
                reason: "process exited unexpectedly".to_string(),
            },
        ] {
            record_codex_runtime_event(&storage, event).await.unwrap();
        }

        let events = storage.list_audit_events().await.unwrap();
        assert_eq!(events.len(), 3);
        assert!(events.iter().all(|event| {
            event.event_kind == "codex_runtime"
                && event.entity_kind == "gateway"
                && event.entity_id == "codex-app-server"
                && event.session_id.is_none()
        }));
        let mut lifecycles = events
            .iter()
            .filter_map(|event| event.metadata["lifecycle"].as_str())
            .collect::<Vec<_>>();
        lifecycles.sort_unstable();
        assert_eq!(lifecycles, ["initialised", "spawned", "stopped"]);
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use swage_agent::approval::ApprovalDecisionValue;

    use super::*;
    use crate::test_support::{MockProvider, MockStorage};

    fn make_minimal_state() -> AppState {
        let storage = Arc::new(MockStorage::new());
        AppState::for_test(
            Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
            Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
            Arc::new(MockProvider::new(vec![])) as Arc<dyn swage_provider::LlmProvider>,
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
        )
    }

    #[test]
    fn approval_channels_starts_empty() {
        // Newly constructed state must have an empty approval_channels map —
        // no leftover entries from a previous session.
        let state = make_minimal_state();
        let guard = state
            .approval_channels
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        assert!(
            guard.is_empty(),
            "approval_channels should be empty on construction"
        );
    }

    #[tokio::test]
    async fn approval_decision_roundtrip() {
        // An agent inserts a oneshot sender keyed by approval_id;
        // the WebSocket handler removes it and fires the decision.
        let state = make_minimal_state();
        let approval_id = Uuid::new_v4();
        let (tx, rx) = tokio::sync::oneshot::channel::<ApprovalDecision>();
        state
            .approval_channels
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(approval_id, tx.into());
        let sender = state
            .approval_channels
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&approval_id)
            .expect("sender should be present");
        sender
            .send(ApprovalDecision {
                alternative: None,
                decision: ApprovalDecisionValue::Approved,
                scope: swage_agent::approval::AnswerScope::Once,
                reason: None,
            })
            .unwrap();
        let decision = rx.await.expect("receiver should get decision");
        assert_eq!(decision.decision, ApprovalDecisionValue::Approved);
        assert_eq!(decision.reason, None);
    }

    #[test]
    fn appstate_new_initialises_approval_channels() {
        let storage = Arc::new(MockStorage::new());
        let state = AppState::for_test(
            Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
            Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
            Arc::new(MockProvider::new(vec![])) as Arc<dyn swage_provider::LlmProvider>,
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
        );
        assert!(state.approval_channels.lock().unwrap().is_empty());
    }

    #[test]
    fn argument_snapshots_keep_interleaved_calls_apart_and_end_with_the_attempt() {
        let mut turn = RunningTurn::new(Uuid::new_v4());
        for index in [0, 1] {
            turn.keep(&ServerEvent::ToolPreparing {
                index,
                tool: "file_read".into(),
                began_ms_ago: None,
            });
        }
        for (index, piece) in [(0, "a"), (1, "b"), (0, "c")] {
            turn.keep(&ServerEvent::ToolArguments {
                index,
                content: piece.into(),
                replace: false,
            });
        }
        assert_eq!(turn.frames.len(), 2);
        assert_eq!(turn.previews().count(), 2);
        assert!(turn.previews().any(|e| matches!(e, ServerEvent::ToolArguments { index:0, content, replace: true } if content == "ac")));
        turn.keep(&ServerEvent::ToolPreparationEnded { index: Some(1) });
        assert_eq!(turn.previews().count(), 1);
        assert!(turn.previews().any(|e| matches!(e, ServerEvent::ToolArguments { index:0, content, replace: true } if content == "ac")));
        turn.keep(&ServerEvent::ToolPreparationEnded { index: None });
        assert_eq!(turn.previews().count(), 0);
    }

    #[test]
    fn a_running_calls_latest_word_alone_is_sent_again_and_none_once_it_ends() {
        let said = |turn: &RunningTurn| {
            turn.replay()
                .filter_map(|frame| match frame {
                    ServerEvent::ToolProgress {
                        call_id, message, ..
                    } => Some(format!("{call_id}: {message}")),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let mut turn = RunningTurn::new(Uuid::new_v4());
        for (call_id, message) in [("a", "10 of 40"), ("b", "started"), ("a", "20 of 40")] {
            turn.keep(&ServerEvent::ToolProgress {
                call_id: call_id.into(),
                message: message.into(),
                parent_call_id: None,
            });
        }
        assert_eq!(said(&turn), ["b: started", "a: 20 of 40"]);
        turn.keep(&ServerEvent::ToolEnd {
            call_id: "a".into(),
            tool: "import".into(),
            result: serde_json::Value::Null,
            status: "success".into(),
            execution: None,
            admitted_as: None,
            duration_ms: 1,
            truncated: false,
            total_bytes: None,
            parent_call_id: None,
        });
        assert_eq!(said(&turn), ["b: started"]);
    }

    #[test]
    fn what_began_is_sent_again_saying_how_long_ago_it_did() {
        let mut turn = RunningTurn::new(Uuid::new_v4());
        let began = [
            ServerEvent::TurnStarted {
                turn_id: turn.turn_id,
                thread_id: Uuid::new_v4(),
                client_id: None,
                began_ms_ago: None,
            },
            ServerEvent::QueueDrained {
                session_id: Uuid::new_v4(),
                turn_id: turn.turn_id,
                thread_id: Uuid::new_v4(),
                queued_ids: vec![Uuid::new_v4()],
                began_ms_ago: None,
            },
            ServerEvent::ContextCompaction {
                active: true,
                began_ms_ago: None,
            },
            ServerEvent::ToolPreparing {
                index: 0,
                tool: "file_read".into(),
                began_ms_ago: None,
            },
            ServerEvent::ToolStart {
                call_id: "read".into(),
                tool: "file_read".into(),
                arguments: serde_json::json!({}),
                parent_call_id: None,
                summary: None,
                began_ms_ago: None,
            },
        ];
        let half_a_minute = std::time::Duration::from_secs(30);
        for frame in &began {
            turn.keep(frame);
            let mut again = serde_json::to_value(replayed(frame, half_a_minute)).unwrap();
            assert_eq!(
                again.as_object_mut().unwrap().remove("began_ms_ago"),
                Some(serde_json::json!(30_000))
            );
            assert_eq!(again, serde_json::to_value(frame).unwrap());
        }
        // The frame that ends the wait has no beginning to count from.
        let ended = ServerEvent::ContextCompaction {
            active: false,
            began_ms_ago: None,
        };
        turn.keep(&ended);
        assert_eq!(
            serde_json::to_value(replayed(&ended, half_a_minute)).unwrap(),
            serde_json::json!({ "type": "context_compaction", "active": false })
        );
        let replay: Vec<ServerEvent> = turn.replay().collect();
        assert_eq!(replay.len(), began.len() + 1);
        assert!(replay.iter().any(|frame| matches!(
            frame,
            ServerEvent::ToolStart {
                began_ms_ago: Some(_),
                ..
            }
        )));
        assert!(matches!(
            replay[0],
            ServerEvent::TurnStarted {
                began_ms_ago: Some(_),
                ..
            }
        ));
    }

    #[test]
    fn running_turn_bounds_tool_payloads_without_dropping_frames() {
        let mut turn = RunningTurn::with_tool_payload_limit(Uuid::new_v4(), 512);
        let first_payload = "a".repeat(380);
        turn.keep(&ServerEvent::ToolEnd {
            admitted_as: None,
            execution: None,
            call_id: "call-1".into(),
            tool: "shell".into(),
            result: serde_json::json!({ "output": first_payload }),
            status: "success".into(),
            duration_ms: 1,
            truncated: false,
            total_bytes: None,
            parent_call_id: None,
        });
        // Tokens and later frames are never dropped even after a large tool result.
        turn.keep(&ServerEvent::Token {
            content: "First ".into(),
        });
        turn.keep(&ServerEvent::Token {
            content: "passage.".into(),
        });
        turn.keep(&ServerEvent::ToolStart {
            call_id: "call-2".into(),
            tool: "shell".into(),
            arguments: serde_json::json!({ "cmd": "b".repeat(250) }),
            parent_call_id: None,
            summary: None,
            began_ms_ago: None,
        });
        // Oversized single tool result is compacted immediately while preserving the frame.
        turn.keep(&ServerEvent::ToolEnd {
            admitted_as: None,
            execution: None,
            call_id: "call-2".into(),
            tool: "shell".into(),
            result: serde_json::json!({ "output": "c".repeat(4_096) }),
            status: "success".into(),
            duration_ms: 2,
            truncated: false,
            total_bytes: None,
            parent_call_id: None,
        });
        turn.keep(&ServerEvent::Token {
            content: "After.".into(),
        });

        assert!(turn.retained_tool_bytes <= 512);
        assert_eq!(turn.frames.len(), 5);
        assert!(matches!(
            &turn.frames[0],
            ServerEvent::ToolEnd { call_id, result, .. }
                if call_id == "call-1" && result == REPLAY_TRUNCATED_NOTICE
        ));
        assert!(matches!(
            &turn.frames[1],
            ServerEvent::Token { content } if content == "First passage."
        ));
        assert!(matches!(
            &turn.frames[2],
            ServerEvent::ToolStart { call_id, arguments, .. }
                if call_id == "call-2" && arguments["cmd"].as_str().is_some()
        ));
        assert!(matches!(
            &turn.frames[3],
            ServerEvent::ToolEnd { call_id, result, .. }
                if call_id == "call-2" && result == REPLAY_TRUNCATED_NOTICE
        ));
        assert!(matches!(
            &turn.frames[4],
            ServerEvent::Token { content } if content == "After."
        ));
    }
}

impl AppState {
    /// The inter-agent message router over this gateway's store and its
    /// lifecycle hooks: every path that sends or delivers an agent message —
    /// a delegation, a Result carried into a thread, the agent-message API —
    /// builds its router here, so no path delivers past the hooks another
    /// honours.
    pub(crate) fn message_router(&self) -> swage_agent::MessageRouter {
        swage_agent::MessageRouter::new(self.storage.clone(), self.hook_registry.clone())
    }
}
