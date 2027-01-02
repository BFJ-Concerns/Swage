use std::collections::BTreeMap;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use swage_protocol::client::{
    settings::Effort,
    workflow::{WorkerIsolation, WorkflowCallUsage},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorkflowHostError {
    Message(String),
    AgentCall {
        host_reference: String,
        message: String,
    },
    /// A schema-constrained worker exhausted its validation attempts. This is
    /// distinct from an ordinary failed turn because workflow `agent()` calls
    /// expose it as `null`, matching the established workflow contract.
    SchemaExhausted {
        host_reference: Option<String>,
        message: String,
    },
}

impl std::fmt::Display for WorkflowHostError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Message(message) => f.write_str(message),
            Self::AgentCall { message, .. } => f.write_str(message),
            Self::SchemaExhausted { message, .. } => f.write_str(message),
        }
    }
}

impl From<String> for WorkflowHostError {
    fn from(message: String) -> Self {
        Self::Message(message)
    }
}

impl From<&str> for WorkflowHostError {
    fn from(message: &str) -> Self {
        Self::Message(message.into())
    }
}

/// An opaque continuation token naming a worker session the run created.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentSessionRef {
    pub session_id: Uuid,
    pub thread_id: Uuid,
}

/// Everything a held worker fixes when the script opens it. A turn sent to
/// the worker carries these unchanged: a worker's model, effort, placement,
/// and requested grants are settled at creation, and wanting different ones
/// means opening a different worker.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct HeldWorkerOpen {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skills: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<Effort>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isolation: Option<WorkerIsolation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

/// A script opens a public discussion by address. The host supplies the
/// run, author and retry key from the journal.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiscussionOpen {
    pub title: String,
    pub body: String,
    #[serde(default)]
    pub followers: Vec<String>,
}

pub use swage_protocol::client::workflow::board::SpecialistRequest;

/// What a specialist's function came to, to be posted under the request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpecialistReply {
    pub discussion_id: Uuid,
    pub post_id: Uuid,
    pub member_id: Uuid,
    pub result: SpecialistResult,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case", deny_unknown_fields)]
pub enum SpecialistResult {
    Answered {
        summary: String,
        /// Kept whole on the board, beside the summary that is posted.
        findings: Option<String>,
        /// The session the script says did the work. The host names its
        /// agent as the author only where the session is one of this run's.
        session_id: Option<String>,
        /// The turn of that session whose answer this is, where the script
        /// gave the session as the host's reply left it.
        turn_id: Option<Uuid>,
    },
    Failed {
        reason: String,
    },
}

/// A journal-stable workflow child dispatch request. This is host-journal
/// state, not a client wire type.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgentCallRequest {
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
    /// Optional call-scoped tool allow-list. The host intersects this with
    /// the worker's effective grants, so a call can narrow authority but
    /// never acquire a tool its dispatching context or agent lacks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<String>>,
    /// Optional call-scoped skill selection. Requested skills are resolved
    /// before the child starts and extend its context without affecting tool
    /// authority.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skills: Option<Vec<String>>,
    pub model: Option<String>,
    /// Optional model to use only when the selected model cannot begin this
    /// call. It remains in the journalled request so replay retains the
    /// caller's declared degradation policy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<Effort>,
    /// The least effort the call accepts being served at. The host refuses
    /// the call before its worker starts where the model it would run on
    /// would serve it below this — a clamp to a lower level the model does
    /// support, no effort set, or a model that takes no effort control.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_effort: Option<Effort>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isolation: Option<WorkerIsolation>,
    pub schema: Option<Value>,
    pub max_attempts: u32,
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    /// Opts this call into an envelope that preserves its identity at fan-in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<AgentSessionRef>,
    /// The held worker this turn belongs to, when the call came from `send()`.
    /// The host checks the worker is one this run opened and has not closed,
    /// so the journal names which turns belong to which worker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker: Option<Uuid>,
    /// The request on the run's board that a specialist's function made this
    /// call for. Kept in the journal, so the work can be traced to whoever
    /// asked, and used to show when that work begins.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub specialist_request: Option<SpecialistRequest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elements: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variables: Option<BTreeMap<String, String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assembly: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedWorkerPlacement {
    pub path: String,
    pub can_write: bool,
    pub authority_path: String,
    pub authority_context_id: Uuid,
    pub worktree_seq: Option<u64>,
    pub worktree_base_commit: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgentCallResult {
    pub output: Value,
    /// What the call spent, or why that is not known. A call whose provider
    /// reported no usage records the absence with its reason; it never
    /// stands in as zero spend.
    pub usage: WorkflowCallUsage,
    /// Host-resolved directory in which this worker ran. This is reported
    /// separately from the caller's journalled `cwd` request.
    #[serde(default)]
    pub working_directory: Option<String>,
    /// The catalogue model that supplied this call's output.
    #[serde(default)]
    pub served_model: Option<String>,
    /// The vendor family of the model that supplied this call's output, read
    /// from the record of the turn that ran. `None` where that model's name
    /// says no family, and for a call journalled before the family was
    /// recorded: a replayed call keeps what its journal says and is never
    /// classified again against the catalogue of the day.
    #[serde(default)]
    pub served_family: Option<String>,
    /// The provider route that supplied this call's output.
    #[serde(default)]
    pub provider_route: Option<String>,
    #[serde(default)]
    pub session_id: Option<Uuid>,
    #[serde(default)]
    pub thread_id: Option<Uuid>,
    #[serde(default)]
    pub turn_id: Option<Uuid>,
    pub worktree: Option<WorktreeCompletion>,
}

/// The first two observable moments in a workflow worker's lifetime.
///
/// This is host state persisted as outcome-independent journal metadata,
/// rather than a client contract: the gateway projects it into the client
/// wire surface.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorkerLiveness {
    pub started_at: String,
    pub first_evidence_at: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorktreeCompletion {
    pub base_commit: String,
    pub tip_commit: String,
    pub changed: bool,
    pub removed: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorkflowCallRequest {
    pub name: String,
    pub args: Value,
    /// As on [`AgentCallRequest::specialist_request`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub specialist_request: Option<SpecialistRequest>,
}

/// An event a script posts to the run's durable pending queue — a detached
/// child's completion, a failure, an escalation. Events are data for a later
/// wake decision, never instructions to anyone.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RunEventPost {
    pub kind: String,
    pub payload: Value,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AwaitEventRequest {
    pub kinds: Vec<String>,
}

/// Select the events acknowledged by a script after handling them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum EventDelivery {
    Through { up_to_seq: u64 },
    One { event_seq: u64 },
}

/// A wake-gate evaluation over the run's pending events: a cheap model reads
/// the raw events against the script's criteria and judges whether waking
/// the lead is worth it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GateRequest {
    /// What would make waking the lead worthwhile, in the script's words.
    pub criteria: String,
    /// Gate model override; the host's configured default when `None`.
    pub model: Option<String>,
}

/// A decision the script cannot make itself: what is being decided and the
/// closed set of answers it will accept. Fewer than two distinct verdicts is
/// no decision and is refused at the raise.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HoldRequest {
    pub content: String,
    pub verdicts: Vec<String>,
}

impl HoldRequest {
    /// The raise-time rule, kept with the request rather than in one host:
    /// a hold names what is being decided and offers at least two distinct
    /// answers. One permitted answer is no decision, so it is refused here
    /// instead of opening a hold nobody can meaningfully answer.
    pub fn validated_verdicts(&self) -> Result<Vec<String>, String> {
        if self.content.trim().is_empty() {
            return Err("HoldError: content must say what is being decided".into());
        }
        let mut verdicts: Vec<String> = Vec::new();
        for verdict in &self.verdicts {
            let verdict = verdict.trim();
            if verdict.is_empty() {
                return Err("HoldError: an accepted verdict cannot be blank".into());
            }
            if !verdicts.iter().any(|existing| existing == verdict) {
                verdicts.push(verdict.to_owned());
            }
        }
        if verdicts.len() < 2 {
            return Err(format!(
                "HoldError: a hold needs at least two distinct accepted verdicts, got {}",
                verdicts.len()
            ));
        }
        Ok(verdicts)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EffectPayload {
    pub content: String,
    pub metadata: Option<Value>,
    pub target: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EffectReceipt {
    pub delivered: bool,
    pub target: String,
    pub effect_seq: u64,
}

#[async_trait]
pub trait WorkflowHost: Send + Sync {
    fn record(&self, _kind: &str, _message: String) {}

    /// On entry the function can still defer its start to an agent or
    /// child. Later local work starts unconditionally.
    fn starting(
        &self,
        _request: SpecialistRequest,
        _delegated: Option<tokio::sync::oneshot::Receiver<bool>>,
    ) {
    }

    /// What ends a call, where `child` says it runs a child workflow and
    /// `specialist` that it is part of a specialist's work. A child can record
    /// its own Stop, so its parent must first make any engine limit durable.
    fn stop_for(
        &self,
        _child: bool,
        _specialist: bool,
        halt: CancellationToken,
    ) -> CancellationToken {
        halt
    }

    /// Whether this call is still in the part of the journal written
    /// when the script header applied to every worker turn.
    fn replaying_legacy_worker_options(&self) -> bool {
        false
    }

    fn budget_spent(&self) -> u64 {
        0
    }

    fn budget_remaining(&self) -> Option<u64> {
        None
    }

    async fn run_agent_call(
        &self,
        request: AgentCallRequest,
        resolved_placement: Option<ResolvedWorkerPlacement>,
        cancellation: CancellationToken,
    ) -> Result<AgentCallResult, WorkflowHostError>;

    /// Resolve placement and admit one agent call through a single host
    /// dispatch. Durable hosts override this to keep the two journal entries
    /// adjacent even when several script promises begin together.
    async fn dispatch_agent_call(
        &self,
        request: AgentCallRequest,
        cancellation: CancellationToken,
    ) -> Result<AgentCallResult, WorkflowHostError> {
        let resolved_placement = self
            .resolve_worker_placement(&request, cancellation.clone())
            .await
            .map_err(|error| {
                if error.starts_with("WorkerPlacementError")
                    || error.starts_with("NondeterministicReplayError")
                {
                    error
                } else {
                    format!("WorkerPlacementError: {error}")
                }
            })?;
        self.run_agent_call(request, resolved_placement, cancellation)
            .await
    }

    /// Resolve a caller placement without changing the caller's request.
    /// Hosts journal managed provisioning separately and return its durable
    /// resolved path; a plain cwd needs no host operation.
    async fn resolve_worker_placement(
        &self,
        request: &AgentCallRequest,
        _cancellation: CancellationToken,
    ) -> Result<Option<ResolvedWorkerPlacement>, String> {
        Ok(request.cwd.clone().map(|path| ResolvedWorkerPlacement {
            authority_path: path.clone(),
            path,
            can_write: true,
            authority_context_id: Uuid::nil(),
            worktree_seq: None,
            worktree_base_commit: None,
        }))
    }

    /// Return this run's provisioned worktrees through a journalled read.
    async fn list_worker_placements(
        &self,
        _cancellation: CancellationToken,
    ) -> Result<Value, String> {
        Err("WorkerPlacementError: this host does not support placement listing".into())
    }

    /// Return source observations captured by this run's worker-call scopes.
    /// The durable host journals this observable store read so replay returns
    /// the original corpus view rather than reading the store again.
    async fn captured_sources(&self, _cancellation: CancellationToken) -> Result<Value, String> {
        Err("KnowledgeStoreError: this host does not support captured-source listing".into())
    }

    async fn deliver(
        &self,
        payload: EffectPayload,
        cancellation: CancellationToken,
    ) -> Result<EffectReceipt, String>;

    /// Run a saved workflow by name as a child run, returning its final output.
    /// Hosts without composition reject; the engine only exposes `workflow()`
    /// to top-level runs, so a child script never reaches this.
    async fn run_workflow_call(
        &self,
        _request: WorkflowCallRequest,
        _cancellation: CancellationToken,
    ) -> Result<Value, String> {
        Err("WorkflowCompositionError: this host does not support workflow composition".into())
    }

    /// Journalled timer for `wait()`'s fallback leg. Resolves `{"fired": true}`
    /// after `ms` on a live run, or instantly on replay of a timer-won wait.
    /// `timer_id` is assigned in script order, so confirmation and
    /// abandonment can name the timer deterministically. Firing does NOT
    /// complete the journal entry — `confirm_timer` does, once the race has
    /// declared the timer the winner.
    async fn timer(
        &self,
        _ms: u64,
        _timer_id: u64,
        _cancellation: CancellationToken,
    ) -> Result<Value, String> {
        Err("WaitTimerError: this host does not support timers".into())
    }

    /// Settles a timer the race declared the winner: completes its journal
    /// entry (a no-op on replay, where it is already completed). `wait()`
    /// awaits this before returning a timer wake, so a completed timer
    /// entry means exactly "the timer won a wait".
    async fn confirm_timer(
        &self,
        _timer_id: u64,
        _cancellation: CancellationToken,
    ) -> Result<(), String> {
        Err("WaitTimerError: this host does not support timers".into())
    }

    /// Stands down a timer whose `wait()` was won by a completion, so its
    /// journal entry stays `started` and the journal names the real wake.
    /// Fire-and-forget from the script's point of view.
    fn abandon_timer(&self, _timer_id: u64) {}

    /// Create this run's board with the workers the script selected.
    async fn open_board(
        &self,
        _setup: swage_protocol::client::workflow::board::BoardSetup,
        _cancellation: CancellationToken,
    ) -> Result<Value, String> {
        Err("BoardError: this host does not support workflow discussions".into())
    }

    /// Open a discussion and enrol its initial followers once.
    async fn open_discussion(
        &self,
        _discussion: DiscussionOpen,
        _cancellation: CancellationToken,
    ) -> Result<Value, String> {
        Err("BoardError: this host does not support workflow discussions".into())
    }

    /// Record that the script has begun a request to a specialist, and give
    /// it what was asked. Journalled, so a resumed run takes each up once.
    async fn take_request(
        &self,
        _request: SpecialistRequest,
        _cancellation: CancellationToken,
    ) -> Result<Value, String> {
        Err("BoardError: this host does not support workflow discussions".into())
    }

    /// The requests to specialists that have neither an answer nor a failure
    /// yet, taken up or not, as `{requests: [{post_id, member_id}]}`.
    async fn outstanding_requests(
        &self,
        _cancellation: CancellationToken,
    ) -> Result<Value, String> {
        Err("BoardError: this host does not support workflow discussions".into())
    }

    /// Post a specialist's reply under the request it was asked for.
    async fn settle_request(
        &self,
        _reply: SpecialistReply,
        _cancellation: CancellationToken,
    ) -> Result<Value, String> {
        Err("BoardError: this host does not support workflow discussions".into())
    }

    /// Append an event to the run's durable pending queue (journalled;
    /// exactly-once under replay). Resolves to the stored event
    /// `{seq, kind, payload}`.
    async fn post_run_event(
        &self,
        _event: RunEventPost,
        _cancellation: CancellationToken,
    ) -> Result<Value, String> {
        Err("RunEventError: this host does not support run events".into())
    }

    /// Return the next matching undelivered event. A live run parks when no
    /// match exists; replay returns the journalled answer.
    async fn await_run_event(
        &self,
        _request: AwaitEventRequest,
        _cancellation: CancellationToken,
    ) -> Result<Value, String> {
        Err("RunEventError: this host does not support awaiting run events".into())
    }

    /// Evaluate the wake gate over the run's pending events (journalled; a
    /// replayed evaluation returns its recorded verdict). Resolves to
    /// `{wake, reasoning, events, read_up_to_seq}` — the events the gate
    /// read ride along so a waking script can ground the lead without a
    /// second read.
    async fn evaluate_wake_gate(
        &self,
        _request: GateRequest,
        _cancellation: CancellationToken,
    ) -> Result<Value, String> {
        Err("RunEventError: this host does not support the wake gate".into())
    }

    /// Raise a decision hold and wait for an accepted verdict (journalled;
    /// exactly-once under replay). A live run parks while it waits and
    /// resumes when an agent answers through the granted tool; replay
    /// returns the journalled verdict. Resolves to
    /// `{hold_id, verdict, answered_by}`.
    async fn raise_hold(
        &self,
        _request: HoldRequest,
        _cancellation: CancellationToken,
    ) -> Result<Value, String> {
        Err("HoldError: this host does not support decision holds".into())
    }

    /// Acknowledge the selected events (journalled, idempotent). Resolves
    /// to `{delivered}` without consuming unrelated pending events.
    async fn deliver_run_events(
        &self,
        _selection: EventDelivery,
        _cancellation: CancellationToken,
    ) -> Result<Value, String> {
        Err("RunEventError: this host does not support run events".into())
    }

    /// Open a held worker: a party the script can send successive turns to.
    /// Journalled, so replay finds the same worker rather than opening a
    /// second one. Resolves to `{worker_id}`.
    async fn open_held_worker(
        &self,
        _worker: HeldWorkerOpen,
        _cancellation: CancellationToken,
    ) -> Result<Value, String> {
        Err("HeldWorkerError: this host does not support held workers".into())
    }

    /// Close a held worker. Journalled and idempotent in effect: a worker the
    /// run never closes is closed by the run's own ending, so no held worker
    /// outlives its run. Resolves to `{worker_id, closed_by}`.
    async fn close_held_worker(
        &self,
        _worker_id: Uuid,
        _cancellation: CancellationToken,
    ) -> Result<Value, String> {
        Err("HeldWorkerError: this host does not support held workers".into())
    }

    /// A journalled staleness reading for a held worker: how long it has sat
    /// idle, the threshold of the provider route its model draws on, and
    /// whether the gap has outlived that threshold. Recorded, because idle
    /// time is wall-clock and a live run and its replay must see the same
    /// answer. A route declaring no threshold reports `stale: null` — the
    /// reading says it does not know rather than guessing.
    async fn held_worker_staleness(
        &self,
        _worker_id: Uuid,
        _cancellation: CancellationToken,
    ) -> Result<Value, String> {
        Err("HeldWorkerError: this host does not support held workers".into())
    }

    /// A journalled budget reading. Alongside total `spent` and `remaining`,
    /// split budgets expose `working_remaining`, `closing_remaining`, and
    /// `winding_down`, recorded so replay sees what the live run saw.
    /// The synchronous `budget.spent()`/`budget.remaining()` reads are live
    /// diagnostics — a script that BRANCHES on budget state must branch on
    /// this snapshot, or its replayed control flow can diverge from the
    /// journal near the ceiling.
    async fn budget_snapshot(&self, _cancellation: CancellationToken) -> Result<Value, String> {
        Err("BudgetSnapshotError: this host does not support budget snapshots".into())
    }
}

#[cfg(test)]
mod task_request_tests {
    use super::*;

    fn request(task: Option<&str>) -> AgentCallRequest {
        AgentCallRequest {
            task: task.map(str::to_owned),
            ..crate::fixtures::agent_call_request("work".into())
        }
    }

    #[test]
    fn absent_task_keeps_the_historical_serialised_shape() {
        let value = serde_json::to_value(request(None)).expect("serialise request");
        assert!(
            !value
                .as_object()
                .expect("request object")
                .contains_key("task")
        );
        assert!(
            !value
                .as_object()
                .expect("request object")
                .contains_key("tools")
        );
        assert!(
            !value
                .as_object()
                .expect("request object")
                .contains_key("skills")
        );
        assert!(
            !value
                .as_object()
                .expect("request object")
                .contains_key("fallback_model")
        );
    }

    #[test]
    fn named_task_is_serialised_verbatim() {
        let value = serde_json::to_value(request(Some("review"))).expect("serialise request");
        assert_eq!(value["task"], "review");
        let restored: AgentCallRequest = serde_json::from_value(value).expect("read request");
        assert_eq!(restored.task.as_deref(), Some("review"));
    }

    #[test]
    fn identified_request_round_trips_without_changing_unidentified_shape() {
        let bare = serde_json::to_value(request(None)).expect("serialise bare request");
        assert!(bare.get("phase").is_none());
        assert!(bare.get("identity").is_none());

        let mut identified = request(None);
        identified.label = Some("gather source".into());
        identified.phase = Some("research".into());
        identified.identity = Some(true);
        let value = serde_json::to_value(&identified).expect("serialise identified request");
        assert_eq!(value["phase"], "research");
        assert_eq!(value["identity"], true);
        let restored: AgentCallRequest =
            serde_json::from_value(value).expect("read identified request");
        assert_eq!(restored.phase.as_deref(), Some("research"));
        assert_eq!(restored.identity, Some(true));
    }

    #[test]
    fn call_scoped_tools_are_serialised_verbatim() {
        let mut request = request(None);
        request.agent = Some("researcher".into());
        request.tools = Some(vec!["web_search".into(), "url_fetch".into()]);
        let value = serde_json::to_value(request).expect("serialise request");
        assert_eq!(
            value["tools"],
            serde_json::json!(["web_search", "url_fetch"])
        );
    }

    #[test]
    fn call_scoped_skills_are_serialised_verbatim() {
        let mut request = request(None);
        request.skills = Some(vec!["code-review".into(), "testing".into()]);
        let value = serde_json::to_value(request).expect("serialise request");
        assert_eq!(
            value["skills"],
            serde_json::json!(["code-review", "testing"])
        );
    }

    #[test]
    fn fallback_model_is_serialised_verbatim() {
        let mut request = request(None);
        request.fallback_model = Some("sonnet".into());
        let value = serde_json::to_value(request).expect("serialise request");
        assert_eq!(value["fallback_model"], "sonnet");
    }

    #[test]
    fn unknown_effort_is_rejected_at_the_dispatch_boundary() {
        let error = serde_json::from_value::<AgentCallRequest>(serde_json::json!({
            "prompt": "work",
            "model": null,
            "effort": "extreme",
            "schema": null,
            "max_attempts": 1,
            "label": null
        }))
        .expect_err("workflow effort must use the shared vocabulary");

        assert!(error.to_string().contains("unknown variant `extreme`"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absent_composition_options_are_omitted_from_journal_shape() {
        let request = AgentCallRequest {
            agent: Some("worker".into()),
            specialist_request: None,
            elements: None,
            variables: None,
            assembly: None,
            max_attempts: 3,
            ..crate::fixtures::agent_call_request("work".into())
        };

        let value = serde_json::to_value(request).expect("serialise agent request");
        assert!(!value.as_object().unwrap().contains_key("elements"));
        assert!(!value.as_object().unwrap().contains_key("variables"));
        assert!(!value.as_object().unwrap().contains_key("assembly"));
    }
}
