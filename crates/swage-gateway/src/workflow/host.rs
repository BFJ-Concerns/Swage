//! The commands a script's engine sends the gateway.
//!
//! `ChannelWorkflowHost` is the `WorkflowHost` the engine calls: each call
//! becomes a `HostCommand` on the channel the command loop reads, carrying
//! the sender its reply returns on. Admission decides whether a command is
//! sent, deferred while a park is being attempted, or refused once the run
//! has parked.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use serde_json::Value;
use swage_protocol::client::workflow::board::BoardSetup;
use swage_workflow::{
    AgentCallRequest, AgentCallResult, AwaitEventRequest, DiscussionOpen, EffectPayload,
    EffectReceipt, EventDelivery, GateRequest, HeldWorkerOpen, HoldRequest,
    ResolvedWorkerPlacement, RunEventPost, SpecialistReply, SpecialistRequest, WorkflowCallRequest,
    WorkflowHost, WorkflowHostError,
};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::{CancellationToken, DropGuard};
use uuid::Uuid;

#[derive(serde::Serialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub(super) enum BoardAction {
    Open { setup: BoardSetup },
    OpenDiscussion(DiscussionOpen),
    TakeRequest(SpecialistRequest),
    OutstandingRequests,
    SettleRequest(SpecialistReply),
}

/// What a call is told when the work it is part of has been stopped.
pub(super) const WORK_STOPPED: &str = "WorkflowCancelledError: workflow stopped";

pub(super) enum HostCommand {
    /// A command whose caller tells when it has taken the answer: `heard`
    /// fires then, or when the caller is gone.
    Attended {
        command: Box<HostCommand>,
        cancellation: CancellationToken,
        heard: CancellationToken,
    },
    Starting {
        request: SpecialistRequest,
        delegated: Option<oneshot::Receiver<bool>>,
    },
    Record {
        kind: String,
        message: String,
    },
    Agent {
        request: AgentCallRequest,
        resolved_working_directory: Option<ResolvedWorkerPlacement>,
        cancellation: CancellationToken,
        reply: oneshot::Sender<Result<AgentCallResult, WorkflowHostError>>,
    },
    DispatchAgent {
        request: AgentCallRequest,
        cancellation: CancellationToken,
        reply: oneshot::Sender<Result<AgentCallResult, WorkflowHostError>>,
    },
    ProvisionWorker {
        cancellation: CancellationToken,
        cwd: Option<String>,
        isolation: swage_protocol::client::workflow::WorkerIsolation,
        reply: oneshot::Sender<Result<Option<ResolvedWorkerPlacement>, String>>,
    },
    ResolveWorkerDirectory {
        cwd: String,
        reply: oneshot::Sender<Result<Option<ResolvedWorkerPlacement>, String>>,
    },
    ListWorkerPlacements {
        reply: oneshot::Sender<Result<Value, String>>,
    },
    CapturedSources {
        reply: oneshot::Sender<Result<Value, String>>,
    },
    Deliver {
        payload: EffectPayload,
        cancellation: CancellationToken,
        reply: oneshot::Sender<Result<EffectReceipt, String>>,
    },
    Workflow {
        request: WorkflowCallRequest,
        cancellation: CancellationToken,
        reply: oneshot::Sender<Result<Value, String>>,
    },
    Timer {
        ms: u64,
        timer_id: u64,
        cancellation: CancellationToken,
        reply: oneshot::Sender<Result<Value, String>>,
    },
    AbandonTimer {
        timer_id: u64,
    },
    ConfirmTimer {
        timer_id: u64,
        reply: oneshot::Sender<Result<(), String>>,
    },
    Board {
        action: BoardAction,
        cancellation: CancellationToken,
        reply: oneshot::Sender<Result<Value, String>>,
    },
    PostEvent {
        event: RunEventPost,
        reply: oneshot::Sender<Result<Value, String>>,
    },
    AwaitEvent {
        cancellation: CancellationToken,
        request: AwaitEventRequest,
        reply: oneshot::Sender<Result<Value, String>>,
    },
    Gate {
        request: GateRequest,
        cancellation: CancellationToken,
        reply: oneshot::Sender<Result<Value, String>>,
    },
    Hold {
        request: HoldRequest,
        cancellation: CancellationToken,
        reply: oneshot::Sender<Result<Value, String>>,
    },
    DeliverEvents {
        selection: EventDelivery,
        reply: oneshot::Sender<Result<Value, String>>,
    },
    BudgetSnapshot {
        reply: oneshot::Sender<Result<Value, String>>,
    },
    OpenHeldWorker {
        open: HeldWorkerOpen,
        reply: oneshot::Sender<Result<Value, String>>,
    },
    CloseHeldWorker {
        worker_id: Uuid,
        reply: oneshot::Sender<Result<Value, String>>,
    },
    HeldWorkerStaleness {
        worker_id: Uuid,
        reply: oneshot::Sender<Result<Value, String>>,
    },
}

pub(super) struct ChannelWorkflowHost {
    pub(super) tx: mpsc::UnboundedSender<HostCommand>,
    pub(super) admission: Arc<StdMutex<HostCommandAdmission>>,
    pub(super) live_budget: Arc<StdMutex<super::budget::LiveBudgetReading>>,
}

#[derive(Default)]
pub(super) struct HostCommandAdmission {
    /// Closes the queue at a limit, and ends every call but a child
    /// workflow's, which ends only once the limit is on record.
    pub(super) closed: CancellationToken,
    pub(super) specialists: CancellationToken,
    pub(super) specialist_children: CancellationToken,
    /// Set as the script opens a board with specialists on it.
    pub(super) offers_specialists: Arc<AtomicBool>,
    /// The script had returned before this generation began. It runs again
    /// only to finish its ordinary calls, and its specialists start nothing.
    pub(super) returned: bool,
    pub(super) seq: Arc<AtomicU64>,
    pub(super) legacy_worker_options_through: Option<u64>,
    /// Present when an engine drives the host. Closed when its thread ends.
    pub(super) script_idle: Option<tokio::sync::watch::Receiver<bool>>,
    /// Set on submission until the loop has handled the command and
    /// caught up with both the channel and any deferred commands.
    pub(super) commands_pending: Arc<AtomicBool>,
    pub(super) state: HostCommandAdmissionState,
    pub(super) deferred: Vec<HostCommand>,
}

#[derive(Default)]
pub(super) enum HostCommandAdmissionState {
    #[default]
    Open,
    Parking,
    Parked,
}

impl HostCommandAdmission {
    pub(super) fn replaying_legacy_worker_options(&self) -> bool {
        self.legacy_worker_options_through
            .is_some_and(|last| self.seq.load(Ordering::SeqCst) <= last)
    }

    pub(super) fn specialists_stopped(&self) -> bool {
        self.returned || self.specialists.is_cancelled()
    }

    /// Whether a call that `stop` ends is a specialist's whose script has
    /// returned. It may still hear what the journal holds and take its
    /// position there, so that every later command keeps its own.
    fn withdraws(&self, stop: &CancellationToken) -> bool {
        [&self.specialists, &self.specialist_children].contains(&stop)
            && (self.returned || stop.is_cancelled())
    }
}

/// A command as its caller left it when the loop came to it.
pub(super) struct Received {
    pub(super) command: HostCommand,
    pub(super) heard: Option<CancellationToken>,
    /// The command is a specialist's whose script has returned.
    pub(super) withdrawn: bool,
}

impl HostCommand {
    /// Test the caller's lifetime before dispatching any queued command,
    /// including one deferred while the run tried to park. Long-running
    /// commands also carry this token through their work.
    pub(super) fn attended(self, admission: &StdMutex<HostCommandAdmission>) -> Option<Received> {
        match self {
            Self::Attended {
                command,
                cancellation,
                heard,
            } => {
                let withdrawn = admission
                    .lock()
                    .expect("host command admission")
                    .withdraws(&cancellation);
                if cancellation.is_cancelled() && !withdrawn {
                    command.reject(WORK_STOPPED);
                    None
                } else {
                    Some(Received {
                        command: *command,
                        heard: Some(heard),
                        withdrawn,
                    })
                }
            }
            command => Some(Received {
                command,
                heard: None,
                withdrawn: false,
            }),
        }
    }

    pub(super) fn reject_parked(self) {
        self.reject("WorkflowCancelledError: workflow run parked");
    }

    pub(super) fn reject(self, message: &str) {
        match self {
            Self::Attended { command, .. } => command.reject(message),
            Self::Agent { reply, .. } | Self::DispatchAgent { reply, .. } => {
                let _ = reply.send(Err(WorkflowHostError::Message(message.into())));
            }
            Self::ProvisionWorker { reply, .. } | Self::ResolveWorkerDirectory { reply, .. } => {
                let _ = reply.send(Err(message.into()));
            }
            Self::ListWorkerPlacements { reply }
            | Self::CapturedSources { reply }
            | Self::Workflow { reply, .. }
            | Self::Timer { reply, .. }
            | Self::Board { reply, .. }
            | Self::PostEvent { reply, .. }
            | Self::AwaitEvent { reply, .. }
            | Self::Gate { reply, .. }
            | Self::Hold { reply, .. }
            | Self::DeliverEvents { reply, .. }
            | Self::BudgetSnapshot { reply }
            | Self::OpenHeldWorker { reply, .. }
            | Self::CloseHeldWorker { reply, .. }
            | Self::HeldWorkerStaleness { reply, .. } => {
                let _ = reply.send(Err(message.into()));
            }
            Self::Deliver { reply, .. } => {
                let _ = reply.send(Err(message.into()));
            }
            Self::ConfirmTimer { reply, .. } => {
                let _ = reply.send(Err(message.into()));
            }
            Self::Starting { .. } | Self::Record { .. } | Self::AbandonTimer { .. } => {}
        }
    }
}

impl ChannelWorkflowHost {
    async fn board(
        &self,
        action: BoardAction,
        cancellation: CancellationToken,
    ) -> Result<Value, String> {
        let (reply, receive) = oneshot::channel();
        let _unheard = self.ask(
            cancellation.clone(),
            HostCommand::Board {
                action,
                cancellation,
                reply,
            },
        )?;
        receive
            .await
            .map_err(|_| "workflow host dropped board reply".to_string())?
    }

    /// Send a command whose answer the caller waits for. The caller keeps
    /// what this returns until it has the answer.
    fn ask(
        &self,
        cancellation: CancellationToken,
        command: HostCommand,
    ) -> Result<DropGuard, String> {
        let heard = CancellationToken::new();
        self.send(HostCommand::Attended {
            command: Box::new(command),
            cancellation,
            heard: heard.clone(),
        })?;
        Ok(heard.drop_guard())
    }

    pub(super) fn send(&self, command: HostCommand) -> Result<(), String> {
        let mut admission = self.admission.lock().expect("host command admission");
        if matches!(admission.state, HostCommandAdmissionState::Parked) {
            command.reject_parked();
            return Ok(());
        }
        admission.commands_pending.store(true, Ordering::SeqCst);
        if matches!(admission.state, HostCommandAdmissionState::Parking) {
            admission.deferred.push(command);
            Ok(())
        } else {
            self.tx
                .send(command)
                .map_err(|_| "workflow host stopped".to_string())
        }
    }
}

#[async_trait::async_trait]
impl WorkflowHost for ChannelWorkflowHost {
    fn starting(&self, request: SpecialistRequest, delegated: Option<oneshot::Receiver<bool>>) {
        let _ = self.send(HostCommand::Starting { request, delegated });
    }

    fn stop_for(
        &self,
        child: bool,
        specialist: bool,
        halt: CancellationToken,
    ) -> CancellationToken {
        let admission = self.admission.lock().expect("host command admission");
        match (child, specialist) {
            (true, true) => admission.specialist_children.clone(),
            (false, true) => admission.specialists.clone(),
            (true, false) => halt,
            (false, false) => admission.closed.clone(),
        }
    }

    fn record(&self, kind: &str, message: String) {
        let _ = self.send(HostCommand::Record {
            kind: kind.into(),
            message,
        });
    }

    fn replaying_legacy_worker_options(&self) -> bool {
        self.admission
            .lock()
            .expect("host command admission")
            .replaying_legacy_worker_options()
    }

    fn budget_spent(&self) -> u64 {
        self.live_budget.lock().expect("live budget reading").spent
    }

    fn budget_remaining(&self) -> Option<u64> {
        self.live_budget
            .lock()
            .expect("live budget reading")
            .remaining
    }

    async fn run_agent_call(
        &self,
        request: AgentCallRequest,
        resolved_working_directory: Option<ResolvedWorkerPlacement>,
        cancellation: CancellationToken,
    ) -> Result<AgentCallResult, WorkflowHostError> {
        let (reply, receive) = oneshot::channel();
        let _unheard = self.ask(
            cancellation.clone(),
            HostCommand::Agent {
                request,
                resolved_working_directory,
                cancellation,
                reply,
            },
        )?;
        receive
            .await
            .map_err(|_| "workflow host dropped agent reply".to_string())?
    }

    async fn dispatch_agent_call(
        &self,
        request: AgentCallRequest,
        cancellation: CancellationToken,
    ) -> Result<AgentCallResult, WorkflowHostError> {
        let (reply, receive) = oneshot::channel();
        let _unheard = self.ask(
            cancellation.clone(),
            HostCommand::DispatchAgent {
                request,
                cancellation,
                reply,
            },
        )?;
        receive
            .await
            .map_err(|_| "workflow host dropped agent reply".to_string())?
    }

    async fn resolve_worker_placement(
        &self,
        request: &AgentCallRequest,
        cancellation: CancellationToken,
    ) -> Result<Option<ResolvedWorkerPlacement>, String> {
        let Some(isolation) = request.isolation else {
            let Some(cwd) = request.cwd.as_deref() else {
                return Ok(None);
            };
            let (reply, receive) = oneshot::channel();
            let _unheard = self.ask(
                cancellation,
                HostCommand::ResolveWorkerDirectory {
                    cwd: cwd.to_string(),
                    reply,
                },
            )?;
            return receive
                .await
                .map_err(|_| "workflow host dropped placement reply".to_string())?;
        };
        let (reply, receive) = oneshot::channel();
        let _unheard = self.ask(
            cancellation.clone(),
            HostCommand::ProvisionWorker {
                cancellation,
                cwd: request.cwd.clone(),
                isolation,
                reply,
            },
        )?;
        receive
            .await
            .map_err(|_| "workflow host dropped placement reply".to_string())?
    }

    async fn list_worker_placements(
        &self,
        cancellation: CancellationToken,
    ) -> Result<Value, String> {
        let (reply, receive) = oneshot::channel();
        let _unheard = self.ask(cancellation, HostCommand::ListWorkerPlacements { reply })?;
        receive
            .await
            .map_err(|_| "workflow host dropped placement-list reply".to_string())?
    }

    async fn captured_sources(&self, cancellation: CancellationToken) -> Result<Value, String> {
        let (reply, receive) = oneshot::channel();
        let _unheard = self.ask(cancellation, HostCommand::CapturedSources { reply })?;
        receive
            .await
            .map_err(|_| "workflow host dropped captured-sources reply".to_string())?
    }

    async fn deliver(
        &self,
        payload: EffectPayload,
        cancellation: CancellationToken,
    ) -> Result<EffectReceipt, String> {
        let (reply, receive) = oneshot::channel();
        let _unheard = self.ask(
            cancellation.clone(),
            HostCommand::Deliver {
                payload,
                cancellation,
                reply,
            },
        )?;
        receive
            .await
            .map_err(|_| "workflow host dropped delivery reply".to_string())?
    }

    async fn run_workflow_call(
        &self,
        request: WorkflowCallRequest,
        cancellation: CancellationToken,
    ) -> Result<Value, String> {
        let (reply, receive) = oneshot::channel();
        let _unheard = self.ask(
            cancellation.clone(),
            HostCommand::Workflow {
                request,
                cancellation,
                reply,
            },
        )?;
        receive
            .await
            .map_err(|_| "workflow host dropped workflow reply".to_string())?
    }

    async fn timer(
        &self,
        ms: u64,
        timer_id: u64,
        cancellation: CancellationToken,
    ) -> Result<Value, String> {
        let (reply, receive) = oneshot::channel();
        let _unheard = self.ask(
            cancellation.clone(),
            HostCommand::Timer {
                ms,
                timer_id,
                cancellation,
                reply,
            },
        )?;
        receive
            .await
            .map_err(|_| "workflow host dropped timer reply".to_string())?
    }

    fn abandon_timer(&self, timer_id: u64) {
        let _ = self.send(HostCommand::AbandonTimer { timer_id });
    }

    async fn confirm_timer(
        &self,
        timer_id: u64,
        cancellation: CancellationToken,
    ) -> Result<(), String> {
        let (reply, receive) = oneshot::channel();
        let _unheard = self.ask(cancellation, HostCommand::ConfirmTimer { timer_id, reply })?;
        receive
            .await
            .map_err(|_| "workflow host dropped timer confirmation".to_string())?
    }

    async fn open_board(
        &self,
        setup: BoardSetup,
        cancellation: CancellationToken,
    ) -> Result<Value, String> {
        self.board(BoardAction::Open { setup }, cancellation).await
    }

    async fn open_discussion(
        &self,
        discussion: DiscussionOpen,
        cancellation: CancellationToken,
    ) -> Result<Value, String> {
        self.board(BoardAction::OpenDiscussion(discussion), cancellation)
            .await
    }

    async fn take_request(
        &self,
        request: SpecialistRequest,
        cancellation: CancellationToken,
    ) -> Result<Value, String> {
        self.board(BoardAction::TakeRequest(request), cancellation)
            .await
    }

    async fn outstanding_requests(&self, cancellation: CancellationToken) -> Result<Value, String> {
        self.board(BoardAction::OutstandingRequests, cancellation)
            .await
    }

    async fn settle_request(
        &self,
        reply: SpecialistReply,
        cancellation: CancellationToken,
    ) -> Result<Value, String> {
        self.board(BoardAction::SettleRequest(reply), cancellation)
            .await
    }

    async fn post_run_event(
        &self,
        event: RunEventPost,
        cancellation: CancellationToken,
    ) -> Result<Value, String> {
        let (reply, receive) = oneshot::channel();
        let _unheard = self.ask(cancellation, HostCommand::PostEvent { event, reply })?;
        receive
            .await
            .map_err(|_| "workflow host dropped event reply".to_string())?
    }

    async fn await_run_event(
        &self,
        request: AwaitEventRequest,
        cancellation: CancellationToken,
    ) -> Result<Value, String> {
        let (reply, receive) = oneshot::channel();
        let _unheard = self.ask(
            cancellation.clone(),
            HostCommand::AwaitEvent {
                request,
                cancellation,
                reply,
            },
        )?;
        receive
            .await
            .map_err(|_| "workflow host dropped awaited-event reply".to_string())?
    }

    async fn raise_hold(
        &self,
        request: HoldRequest,
        cancellation: CancellationToken,
    ) -> Result<Value, String> {
        let (reply, receive) = oneshot::channel();
        let _unheard = self.ask(
            cancellation.clone(),
            HostCommand::Hold {
                request,
                cancellation,
                reply,
            },
        )?;
        receive
            .await
            .map_err(|_| "workflow host dropped hold reply".to_string())?
    }

    async fn evaluate_wake_gate(
        &self,
        request: GateRequest,
        cancellation: CancellationToken,
    ) -> Result<Value, String> {
        let (reply, receive) = oneshot::channel();
        let _unheard = self.ask(
            cancellation.clone(),
            HostCommand::Gate {
                request,
                cancellation,
                reply,
            },
        )?;
        receive
            .await
            .map_err(|_| "workflow host dropped gate reply".to_string())?
    }

    async fn deliver_run_events(
        &self,
        selection: EventDelivery,
        cancellation: CancellationToken,
    ) -> Result<Value, String> {
        let (reply, receive) = oneshot::channel();
        let _unheard = self.ask(
            cancellation,
            HostCommand::DeliverEvents { selection, reply },
        )?;
        receive
            .await
            .map_err(|_| "workflow host dropped delivery reply".to_string())?
    }

    async fn budget_snapshot(&self, cancellation: CancellationToken) -> Result<Value, String> {
        let (reply, receive) = oneshot::channel();
        let _unheard = self.ask(cancellation, HostCommand::BudgetSnapshot { reply })?;
        receive
            .await
            .map_err(|_| "workflow host dropped budget reply".to_string())?
    }

    async fn open_held_worker(
        &self,
        open: HeldWorkerOpen,
        cancellation: CancellationToken,
    ) -> Result<Value, String> {
        let (reply, receive) = oneshot::channel();
        let _unheard = self.ask(cancellation, HostCommand::OpenHeldWorker { open, reply })?;
        receive
            .await
            .map_err(|_| "workflow host dropped worker reply".to_string())?
    }

    async fn close_held_worker(
        &self,
        worker_id: Uuid,
        cancellation: CancellationToken,
    ) -> Result<Value, String> {
        let (reply, receive) = oneshot::channel();
        let _unheard = self.ask(
            cancellation,
            HostCommand::CloseHeldWorker { worker_id, reply },
        )?;
        receive
            .await
            .map_err(|_| "workflow host dropped worker reply".to_string())?
    }

    async fn held_worker_staleness(
        &self,
        worker_id: Uuid,
        cancellation: CancellationToken,
    ) -> Result<Value, String> {
        let (reply, receive) = oneshot::channel();
        let _unheard = self.ask(
            cancellation,
            HostCommand::HeldWorkerStaleness { worker_id, reply },
        )?;
        receive
            .await
            .map_err(|_| "workflow host dropped worker reply".to_string())?
    }
}
