//! A turn whose model runs inside another program, such as a coding tool
//! driven over its own protocol.
//!
//! The program holds the conversation with the model and carries out some of
//! what the model decides itself, so the agent's own loop does not run. What
//! the turn owes the person is the same as on any turn, and a
//! [`HostedTurn`] is how a gateway adapter gives it to them:
//!
//! - **A tool the program calls** goes through [`HostedTurn::call_tool`]:
//!   its record, hooks, gates, questions and masked result are those of a
//!   call the agent's own loop makes.
//! - **An action the program would carry out itself**, and asks leave for,
//!   goes through [`HostedTurn::review`], judged as the call of the
//!   session's own tool it amounts to. The same hooks, grants, session
//!   preset, remembered answers and question decide it.
//! - **Something an action needs that a call of that tool does not say**, such
//!   as a folder outside the session's, is settled in [`HostedTurn::settling`].
//! - **What the program does itself**, asked about or not, is recorded and
//!   shown as the session's calls are, through [`HostedTurn::began_itself`]
//!   and [`HostedTurn::did_itself`]. [`HostedTurn::answered`] notes what the
//!   program was told of an action, since some report one they were refused
//!   as one that failed.
//! - **The reply** is shown to views through [`HostedTurn::show`], and kept as
//!   [`HostedTurn::safe_reply`] gives it.
//!
//! The adapter says which tool an action amounts to, and tells the program
//! the answer. A review judges the action as that tool's call and no more, so
//! what the call cannot express is the adapter's to settle, before the review
//! or after it: a wider sandbox, network access, a path outside what the
//! session may write. It never allows what a review refused.
//!
//! Observations can run together. Changes and reviews wait for earlier
//! calls, and only one question at a time owns the turn's waiting state.
//! The program can meanwhile be doing something itself, and an open question
//! holds back neither the record of it nor the limit on repeated failures.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::Instant;

use swage_core::StorageError;
use swage_protocol::client::conversation::{
    ToolCompletion, ToolExecution, ToolExecutionStage, ToolOutcome,
};
use swage_protocol::client::question::AlsoOpens;
use swage_storage::store::{CANCELLED_TOOL_STATUS, INTERRUPTED_TOOL_STATUS};
use swage_tool::admission::Admission;
use tokio::sync::{Mutex, mpsc};
use tokio_util::sync::CancellationToken;

use super::tool_call::{CallEnding, IdenticalFailures};
use super::{
    Agent, AgentConfig, AgentError, AgentEvent, AgentToolContext, ChatMessage, NewToolCall,
    PreToolUseOutcome, ReplyEvents, ToolCall, ToolDispatcher, TurnApprovalScope,
    TurnExecutionContext, TurnState, Uuid, Value, compact_tool_result_for_model_with_reference,
    extract_tool_result_metadata, tool_result_reference,
};
use crate::approval::ApprovalGateOutcome;
use crate::repeated_failures::attempt;

/// What a call or an action comes to once nobody waits for it.
pub const NO_LONGER_WANTED: &str = "the program no longer wanted it";

/// What something the program began itself comes to where it is still going
/// as the turn completes.
const STOPPED_WITH_ITS_TURN: &str = "still going when the turn finished, and stopped with it";

/// Something the program asks leave to do itself.
#[derive(Debug, Clone)]
pub struct ProposedAction {
    /// The program's name for the action, by which the record knows it.
    pub id: String,
    /// The session's tool the action amounts to: whether it is granted, and
    /// what a remembered answer about it covers, are that tool's.
    pub tool: String,
    /// What the person is shown of the action.
    pub arguments: Value,
    /// Whether the program keeps the action inside its own sandbox.
    pub confined: bool,
    /// What the person should know beyond the question itself, shown
    /// beneath it.
    pub note: Option<String>,
    /// Whose questions say what else the action needs a yes for, which one
    /// yes then opens ([`Admission::tell`]). The parts of an action share it.
    pub admission: Admission,
}

/// Whether an action may go ahead, and why, in words for the record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActionReview {
    Allowed(String),
    Declined(String),
}

impl ActionReview {
    fn declined(reason: impl Into<String>) -> Self {
        Self::Declined(reason.into())
    }
}

/// A tool call's result, as the program's model is handed it.
#[derive(Debug, Clone)]
pub struct HostedToolResult {
    pub content: String,
    /// The images among the result that the program's model is shown, each
    /// with its bytes.
    pub images: Vec<swage_core::ToolResultImage>,
    pub is_error: bool,
    /// Whether the call actually started execution (as opposed to being
    /// withdrawn while still queued for its order slot).
    pub executed: bool,
}

/// Something the program does itself, told as a call of the tool of the
/// session it amounts to.
#[derive(Debug, Clone, PartialEq)]
pub struct OwnCall {
    /// The program's own id for it.
    pub id: String,
    /// The session's tool it amounts to, or the program's name for what no
    /// tool of the session does.
    pub tool: String,
    pub arguments: Value,
    /// What the person reads of it at a glance.
    pub summary: Option<String>,
}

/// How something the program did itself ended.
#[derive(Debug, Clone, PartialEq)]
pub struct OwnCallEnd {
    pub result: Value,
    pub execution: ToolExecution,
    /// How long it took, where the program says.
    pub duration_ms: Option<u64>,
}

/// What stands between a proposed action and its going ahead: the session's
/// review, a hook's, or both.
struct OpenQuestion {
    gate: Option<swage_core::PausedCall>,
    hook_prompt: Option<String>,
    hook_context: Option<Value>,
    hook_timeout: Option<std::time::Duration>,
}

pub struct HostedTurn {
    agent: Agent,
    execution: TurnExecutionContext,
    /// The context the program was handed, for a delegate the turn starts.
    context: Vec<ChatMessage>,
    event_tx: mpsc::UnboundedSender<AgentEvent>,
    cancel_token: CancellationToken,
    /// Cancelled when Stop is accepted (before `cancel_token` fires), so no
    /// queued call or new question starts while Stop is being recorded.
    withdrawal: CancellationToken,
    /// What the turn's calls share: what they may do unasked, and whether the
    /// turn is over.
    scope: TurnApprovalScope,
    /// The same, for an action the program asks leave for. A question about
    /// one holds this for as long as the person takes, so nothing the
    /// program goes on to report may need it.
    asking: Mutex<TurnApprovalScope>,
    /// Never held over anything that waits.
    progress: std::sync::Mutex<Progress>,
    order: tokio::sync::RwLock<()>,
    /// The program's own calls included.
    places: CallPlaces,
    /// A program can be doing something itself while calling a session tool.
    open_ids: std::sync::Mutex<swage_core::tool::CallIds>,
    /// What the program is doing itself, by its own id for it.
    own_calls: std::sync::Mutex<HashMap<String, Begun>>,
}

/// Something the program has begun itself, the record open for it, and since
/// when.
struct Begun {
    position: i32,
    call: OwnCall,
    record: Uuid,
    since: Instant,
}

/// Who refused an action the program asked leave for. The program reports a
/// policy refusal and the person's no in the same words, and may report
/// either as an action that failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RefusedBy {
    Person,
    Swage,
}

#[derive(Default)]
struct Progress {
    /// By the program's ids, before the record disambiguates them.
    refused: HashMap<String, RefusedBy>,
    /// Includes work the program carried out itself.
    failures: IdenticalFailures,
    /// Calls the turn ended on, whose records its ending settles.
    ending_calls: Vec<swage_storage::model::ToolCallSettlement>,
    /// `ToolEnd` events for interrupted calls whose settlements wait for
    /// `end_turn` to commit.
    deferred_ends: Vec<AgentEvent>,
}

/// The places of a turn's calls among one another, in the order the program
/// made them. What a program says waits in more than one queue, and a question
/// to the person holds one of them up, so the order the turn takes things up
/// in is not theirs. Whoever hears the program gives each call its place on
/// hearing of it.
#[derive(Clone, Default)]
pub struct CallPlaces(Arc<std::sync::Mutex<Places>>);

#[derive(Default)]
struct Places {
    /// How many have been given.
    given: i32,
    /// What the program does itself and the turn has yet to take up the end
    /// of, by its own ids. A program can use an id again before then.
    own: HashMap<String, VecDeque<OwnPlace>>,
}

struct OwnPlace {
    position: i32,
    said: Said,
}

/// The last thing a program said of what it does itself.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Said {
    Asked,
    Began,
    Ended,
}

impl CallPlaces {
    fn places(&self) -> std::sync::MutexGuard<'_, Places> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The place of a call of one of the session's tools, for
    /// [`HostedTurn::call_tool`].
    pub fn next(&self) -> i32 {
        self.places().next()
    }

    /// The program asks leave for the action it calls `id`. It may say that
    /// the action began only once it has an answer, and of one it was refused
    /// only how that ended.
    pub fn asked(&self, id: &str) {
        self.places().said(id, Said::Asked);
    }

    /// The program says that it has begun the action it calls `id`.
    pub fn began(&self, id: &str) {
        self.places().said(id, Said::Began);
    }

    /// The program says how the action it calls `id` ended.
    pub fn ended(&self, id: &str) {
        self.places().said(id, Said::Ended);
    }

    /// The place of the action the program calls `id`, whose beginning the
    /// turn takes up.
    fn of_own(&self, id: &str) -> i32 {
        let mut places = self.places();
        let first = places.own.get(id).and_then(VecDeque::front);
        match first.map(|own| own.position) {
            Some(position) => position,
            None => places.next(),
        }
    }

    /// The turn has taken up the end of the action the program calls `id`.
    fn settled(&self, id: &str) {
        let mut places = self.places();
        if let Some(own) = places.own.get_mut(id) {
            own.pop_front();
            if own.is_empty() {
                places.own.remove(id);
            }
        }
    }
}

impl Places {
    fn next(&mut self) -> i32 {
        let position = self.given;
        self.given = position.saturating_add(1);
        position
    }

    fn said(&mut self, id: &str, said: Said) {
        let position = self.given;
        let own = self.own.entry(id.to_owned()).or_default();
        match own.back_mut() {
            // Asked about while it goes on.
            Some(last) if last.said == Said::Began && said == Said::Asked => return,
            Some(last) if last.said < said || last.said == Said::Began => {
                last.said = said;
                return;
            }
            // Asked about again before it began, it is made again.
            Some(last) if last.said == Said::Asked => last.position = position,
            _ => own.push_back(OwnPlace { position, said }),
        }
        self.given = position.saturating_add(1);
    }
}

struct CallResult {
    call: ToolCall,
    outcome: ToolOutcome,
    content: String,
}

impl HostedTurn {
    pub fn new(
        agent: Agent,
        execution: TurnExecutionContext,
        context: Vec<ChatMessage>,
        event_tx: mpsc::UnboundedSender<AgentEvent>,
        cancel_token: CancellationToken,
    ) -> Self {
        let asking = agent.starting_approval_scope();
        let cancel_token = cancel_token.child_token();
        let withdrawal = cancel_token.child_token();
        Self {
            agent,
            execution,
            context,
            event_tx,
            // The turn's own, so that ending it stops its calls without
            // stopping whatever else the caller's token reaches.
            cancel_token,
            withdrawal,
            scope: asking.for_call(),
            asking: Mutex::new(asking),
            progress: Default::default(),
            order: Default::default(),
            places: CallPlaces::default(),
            open_ids: Default::default(),
            own_calls: std::sync::Mutex::default(),
        }
    }

    /// Attach the turn's Stop-acceptance withdrawal token so queued calls
    /// and new questions close as soon as Stop is accepted.
    pub fn with_withdrawal(mut self, withdrawal: CancellationToken) -> Self {
        self.scope.set_round_closed(&withdrawal);
        self.asking.get_mut().set_round_closed(&withdrawal);
        self.withdrawal = withdrawal;
        self
    }

    /// Where whoever hears the program gives its calls their places.
    pub fn places(&self) -> &CallPlaces {
        &self.places
    }

    pub fn execution(&self) -> &TurnExecutionContext {
        &self.execution
    }

    pub fn config(&self) -> &AgentConfig {
        &self.agent.config
    }

    /// The same sources the agent loop consults before each model request.
    pub fn request_inputs(&self) -> impl Iterator<Item = &dyn crate::request_input::RequestInputs> {
        self.agent.request_inputs.iter().map(AsRef::as_ref)
    }

    pub fn context(&self) -> &[ChatMessage] {
        &self.context
    }

    /// The tools the turn offers, and the grants and policy that decide
    /// their calls.
    pub fn dispatcher(&self) -> Option<&ToolDispatcher> {
        self.agent.tool_dispatcher.as_ref()
    }

    /// Tell the turn's views and record of something that happened in it.
    pub fn send(&self, event: AgentEvent) {
        let _ = self.event_tx.send(event);
    }

    /// Resolves once the turn is to stop.
    pub async fn stopped(&self) {
        self.cancel_token.cancelled().await;
    }

    pub fn is_stopped(&self) -> bool {
        self.cancel_token.is_cancelled()
    }

    /// Whether accepting Stop or stopping the turn has closed the launch
    /// and question queue.
    pub fn is_closing(&self) -> bool {
        self.withdrawal.is_cancelled() || self.cancel_token.is_cancelled()
    }

    /// Resolves once Stop is accepted or the turn is stopped.
    pub async fn closing(&self) {
        tokio::select! {
            biased;
            () = self.cancel_token.cancelled() => {}
            () = self.withdrawal.cancelled() => {}
        }
    }

    /// Stop the turn's calls and questions, because the turn is ending. A
    /// call being served hears it, and a question open is withdrawn.
    pub fn stop(&self) {
        self.withdrawal.cancel();
        self.cancel_token.cancel();
    }

    fn open_ids(&self) -> std::sync::MutexGuard<'_, swage_core::tool::CallIds> {
        self.open_ids
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    fn progress(&self) -> std::sync::MutexGuard<'_, Progress> {
        self.progress
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Count how the call at `position` ended. A call still going, the
    /// program's own included, holds back no other's result.
    fn count(&self, position: i32, result: CallResult) -> Result<(), AgentError> {
        // A program can still report results while it is stopping.
        // The record keeps them, but the turn already has its ending.
        if self.is_closing() || self.scope.is_closed() {
            return Ok(());
        }
        let counted = self.progress().failures.note(
            position,
            &result.call,
            result.outcome,
            &result.content,
            self.config(),
        );
        counted.inspect_err(|error| self.end_on(error))
    }

    /// Close the turn to further calls and questions, for `error`.
    fn end_on(&self, error: &AgentError) {
        if !matches!(error, AgentError::Cancelled) {
            let _ = self.scope.call_interruption.set(error.to_string());
        }
        self.scope.close();
    }

    /// Run a call the program's model made of one of the session's tools, at
    /// the `position` it was given when the model asked for it.
    ///
    /// Once `withdrawn` resolves nobody waits for the result any more: the
    /// call is stopped, and a question about it is taken back from the
    /// person. An error ends the turn, as it ends one on the agent's own
    /// loop, and the program is owed no result. The same call failing again
    /// and again is one.
    pub async fn call_tool(
        &self,
        position: i32,
        call: &ToolCall,
        round: usize,
        withdrawn: impl Future<Output = ()>,
    ) -> Result<HostedToolResult, AgentError> {
        let mut call = self
            .agent
            .resolve_call(call)
            .unwrap_or_else(|| call.clone());
        tokio::pin!(withdrawn);
        let _slot = tokio::select! {
            biased;
            () = self.closing() => return Err(AgentError::Cancelled),
            () = &mut withdrawn => return Ok(HostedToolResult {
                content: NO_LONGER_WANTED.to_owned(),
                images: Vec::new(),
                is_error: true,
                executed: false,
            }),
            slot = self.agent.call_slot(&self.order, &call) => slot,
        };
        if self.is_closing() {
            return Err(AgentError::Cancelled);
        }
        self.open_ids().claim(&mut call.call_id);
        let call = &call;
        let mut scope = self.scope.for_call_under(&self.withdrawal);
        let mut ending = CallEnding::default();
        let wanted = self.cancel_token.child_token();
        let mut unwanted = false;
        let ran = {
            let mut running = std::pin::pin!(self.agent.run_tool_call(
                call,
                round,
                position,
                &self.execution,
                &self.context,
                &self.event_tx,
                &wanted,
                &mut scope,
                &mut ending,
            ));
            tokio::select! {
                biased;
                ran = &mut running => ran,
                () = withdrawn => {
                    unwanted = true;
                    wanted.cancel();
                    // Seen to its end, so its record says what it did.
                    running.await
                }
            }
        };
        let settled = match ran {
            // A turn that is ending stops the call for its own reason.
            Err(AgentError::Cancelled)
                if unwanted && !self.is_closing() && !self.scope.is_closed() =>
            {
                self.settle_withdrawn(
                    &mut scope,
                    ending.settlements,
                    ending.events,
                    call,
                    position,
                )
                .await?;
                self.open_ids().release(&call.call_id);
                return Ok(HostedToolResult {
                    content: NO_LONGER_WANTED.to_owned(),
                    images: Vec::new(),
                    is_error: true,
                    executed: true,
                });
            }
            Err(error) => {
                self.end_on(&error);
                let mut progress = self.progress();
                progress.ending_calls.extend(ending.settlements);
                progress.deferred_ends.extend(ending.events);
                return Err(error);
            }
            Ok(settled) => settled,
        };
        self.open_ids().release(&call.call_id);
        if let Some(outcome) = settled.outcome {
            let result = CallResult {
                call: call.clone(),
                outcome,
                content: settled.content.clone(),
            };
            self.count(position, result)?;
        }
        let (mut content, mut images) = (settled.content, settled.images);
        self.agent.load_carried_images(&mut content, &mut images);
        Ok(HostedToolResult {
            content,
            images,
            is_error: settled.is_error,
            executed: true,
        })
    }

    /// Settle `call`, the turn's `position`th, which was stopped because
    /// nobody waited for it any more, so that no ending of the turn will.
    async fn settle_withdrawn(
        &self,
        scope: &mut TurnApprovalScope,
        ending: Vec<swage_storage::model::ToolCallSettlement>,
        deferred_ends: Vec<AgentEvent>,
        call: &ToolCall,
        position: i32,
    ) -> Result<(), AgentError> {
        self.take_question_back(scope).await?;
        // What the turn's ending would say of a call that never began is not
        // why this one did not run.
        let ran = ending.iter().any(|did| {
            did.execution
                .is_none_or(|execution| execution.completion != ToolCompletion::NotRun)
        });
        for did in ending.into_iter().filter(|_| ran) {
            self.agent
                .storage
                .update_tool_call_result(
                    did.id,
                    &did.result,
                    &did.model_result,
                    &did.status,
                    did.duration_ms,
                    did.truncated,
                    did.total_bytes,
                    did.execution,
                    did.admitted_as,
                )
                .await?;
        }
        let turn_id = self.execution.turn_id;
        if ran {
            self.agent
                .show_call_ends(turn_id, deferred_ends, &self.event_tx)
                .await;
        }
        let recorded = self.agent.storage.list_tool_calls_by_turn(turn_id).await?;
        let Some(open) = recorded
            .iter()
            .find(|record| record.position == position && record.status.is_none())
        else {
            return Ok(());
        };
        let execution = ToolExecution::cancelled(false);
        let settled = self
            .agent
            .storage
            .update_tool_call_result(
                open.id,
                NO_LONGER_WANTED,
                NO_LONGER_WANTED,
                CANCELLED_TOOL_STATUS,
                0,
                false,
                None,
                Some(execution),
                None,
            )
            .await?;
        if !settled {
            return Ok(());
        }
        self.send(AgentEvent::ToolEnd {
            admitted_as: None,
            execution: Some(execution),
            call_id: call.call_id.clone(),
            tool_name: call.name.clone(),
            result: Value::String(NO_LONGER_WANTED.to_owned()),
            status: CANCELLED_TOOL_STATUS.to_owned(),
            duration_ms: Some(0),
            parent_call_id: None,
        });
        Ok(())
    }

    /// Take back from the person the question that was open where only what
    /// it was about is no longer wanted: the turn goes on without it.
    async fn take_question_back(&self, scope: &mut TurnApprovalScope) -> Result<(), AgentError> {
        let Some((approval_id, _asking)) = scope.interrupted.take() else {
            return Ok(());
        };
        self.agent
            .storage
            .update_turn_state(self.execution.turn_id, TurnState::Processing)
            .await?;
        self.send(AgentEvent::ApprovalExpired {
            approval_id,
            timeout_policy: swage_core::ApprovalTimeoutPolicy::Reject,
        });
        Ok(())
    }

    /// Record and show that the program has begun `call` itself. It is
    /// settled by [`Self::did_itself`], or with the turn where that ends
    /// first. The program is already at work, so an error stops nothing: it
    /// says the record lacks the call.
    pub async fn began_itself(&self, call: &OwnCall, round: usize) -> Result<(), StorageError> {
        if self.own_calls().contains_key(&call.id) {
            return Ok(());
        }
        let program_id = call.id.clone();
        let mut call = call.clone();
        self.open_ids().claim(&mut call.id);
        let position = self.places.of_own(&program_id);
        let record = self
            .agent
            .storage
            .create_tool_call(NewToolCall {
                execution: None,
                turn_id: self.execution.turn_id,
                agent_id: self.agent.config.agent_id.clone(),
                call_id: call.id.clone(),
                tool: call.tool.clone(),
                arguments: call.arguments.to_string(),
                result: None,
                model_result: None,
                status: None,
                duration_ms: None,
                truncated: false,
                total_bytes: None,
                provider_round: i32::try_from(round).unwrap_or(i32::MAX),
                position,
                parent_call_id: None,
                display_summary: call.summary.clone(),
            })
            .await;
        let record = match record {
            Ok(record) => record,
            Err(error) => {
                self.open_ids().release(&call.id);
                return Err(error);
            }
        };
        self.own_calls().insert(
            program_id,
            Begun {
                position,
                call: call.clone(),
                record: record.id,
                since: Instant::now(),
            },
        );
        self.send(AgentEvent::ToolStart {
            call_id: call.id.clone(),
            tool_name: call.tool.clone(),
            arguments: call.arguments.clone(),
            display_summary: call.summary.clone(),
        });
        Ok(())
    }

    fn own_calls(&self) -> std::sync::MutexGuard<'_, HashMap<String, Begun>> {
        self.own_calls
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    /// Settle what the program began itself and never said the end of, for a
    /// turn about to complete: it is stopped with the turn. An error says
    /// that the record lacks at least one of them, and the rest are settled.
    pub async fn settle_own_calls(&self) -> Result<(), StorageError> {
        let left: Vec<_> = self.own_calls().drain().map(|(_, begun)| begun).collect();
        let mut settled = Ok(());
        for begun in left {
            let end = OwnCallEnd {
                result: Value::String(STOPPED_WITH_ITS_TURN.to_owned()),
                execution: ToolExecution::cancelled(true),
                duration_ms: None,
            };
            settled = settled.and(self.settle_own(begun, end, None).await.map(|_| ()));
        }
        settled
    }

    /// Note what the program was told of the action it calls `id`: whether it
    /// may go ahead. One that may not has not run, however the program then
    /// reports it.
    pub fn answered(&self, id: &str, allowed: bool) {
        let refused = &mut self.progress().refused;
        if allowed {
            refused.remove(id);
        } else {
            refused.entry(id.to_owned()).or_insert(RefusedBy::Swage);
        }
    }

    /// Keep that the person was the one to say no, where they were.
    fn keep_decision(&self, id: &str, scope: &mut TurnApprovalScope) {
        if std::mem::take(&mut scope.declined_by_person) {
            self.progress()
                .refused
                .insert(id.to_owned(), RefusedBy::Person);
        }
    }

    /// Record and show how `call`, which the program made itself, ended.
    /// One it was never said to have begun is recorded whole. The result
    /// can end a run of identical failures, just like a session tool's.
    pub async fn did_itself(
        &self,
        call: &OwnCall,
        round: usize,
        end: OwnCallEnd,
    ) -> Result<(), AgentError> {
        let recorded = self.began_itself(call, round).await;
        self.places.settled(&call.id);
        recorded?;
        let Some(begun) = self.own_calls().remove(&call.id) else {
            return Ok(());
        };
        let position = begun.position;
        let refused = self.progress().refused.remove(&call.id);
        match self.settle_own(begun, end, refused).await? {
            Some(result) => self.count(position, result),
            None => Ok(()),
        }
    }

    async fn settle_own(
        &self,
        begun: Begun,
        mut end: OwnCallEnd,
        refused: Option<RefusedBy>,
    ) -> Result<Option<CallResult>, StorageError> {
        let Begun {
            call,
            record,
            since,
            ..
        } = begun;
        let duration_ms = end
            .duration_ms
            .unwrap_or_else(|| u64::try_from(since.elapsed().as_millis()).unwrap_or(u64::MAX));
        let (is_error, status) = match end.execution.outcome {
            ToolOutcome::Succeeded => (false, "success"),
            // Some programs report an action refused before it could run as
            // one that failed.
            ToolOutcome::Failed | ToolOutcome::Refused | ToolOutcome::Cancelled
                if let Some(by) = refused =>
            {
                end.execution = ToolExecution::refused();
                let status = match by {
                    RefusedBy::Person => "rejected",
                    RefusedBy::Swage => "error",
                };
                (true, status)
            }
            ToolOutcome::Rejected | ToolOutcome::Failed | ToolOutcome::Refused => (true, "error"),
            // Nothing says that it stopped, nor how it went.
            ToolOutcome::Cancelled if end.execution.stage == ToolExecutionStage::Unknown => {
                (true, INTERRUPTED_TOOL_STATUS)
            }
            ToolOutcome::Cancelled => (true, CANCELLED_TOOL_STATUS),
        };
        let result = match &end.result {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        };
        let shape = extract_tool_result_metadata(&end.result);
        let model_result = compact_tool_result_for_model_with_reference(
            &self.agent.scan_output(&result),
            is_error,
            tool_result_reference(&self.execution.turn_id.to_string(), &call.id, Some(record)),
        );
        let settled = self
            .agent
            .storage
            .update_tool_call_result(
                record,
                &result,
                &model_result,
                status,
                i64::try_from(duration_ms).unwrap_or(i64::MAX),
                shape.truncated,
                shape.total_bytes,
                Some(end.execution),
                None,
            )
            .await;
        self.open_ids().release(&call.id);
        // The turn's ending had already settled it, and it shows that one.
        if matches!(settled, Ok(false)) {
            return Ok(None);
        }
        self.send(AgentEvent::ToolEnd {
            admitted_as: None,
            execution: Some(end.execution),
            call_id: call.id.clone(),
            tool_name: call.tool.clone(),
            result: end.result,
            status: status.to_owned(),
            duration_ms: Some(duration_ms),
            parent_call_id: None,
        });
        settled?;
        Ok(
            attempt(status, Some(end.execution)).map(|outcome| CallResult {
                call: ToolCall {
                    call_id: call.id,
                    name: call.tool,
                    arguments: call.arguments,
                },
                outcome,
                content: model_result,
            }),
        )
    }

    /// Decide an action the program asks leave to carry out itself, asking
    /// the person where a call of the same tool would. `parts` has one entry
    /// for each tool of the session whose call it amounts to, since the
    /// program does it whole or not at all: it goes ahead only where every
    /// part may, and a part that is refused outright refuses the whole before
    /// the person is asked about any other.
    ///
    /// Once `withdrawn` resolves nobody waits for the answer any more: a
    /// question about it is taken back from the person, and the action is
    /// declined. An error ends the turn: a Stop, or a question nobody
    /// answered in time.
    pub async fn review(
        &self,
        parts: Vec<ProposedAction>,
        withdrawn: impl Future<Output = ()>,
    ) -> Result<ActionReview, AgentError> {
        let wanted = self.cancel_token.child_token();
        let _slot = tokio::select! {
            biased;
            () = self.closing() => return Err(AgentError::Cancelled),
            slot = self.order.write() => slot,
        };
        if self.is_closing() {
            return Err(AgentError::Cancelled);
        }
        let mut review = std::pin::pin!(self.review_wanted(parts, &wanted));
        let reviewed = tokio::select! {
            biased;
            reviewed = &mut review => return reviewed,
            () = withdrawn => {
                wanted.cancel();
                // Seen to its end, which takes the question back.
                review.await
            }
        };
        match reviewed {
            Err(AgentError::Cancelled) if !self.is_stopped() => {
                self.take_question_back(&mut *self.asking.lock().await)
                    .await?;
                Ok(ActionReview::declined(NO_LONGER_WANTED))
            }
            reviewed => reviewed,
        }
    }

    async fn review_wanted(
        &self,
        parts: Vec<ProposedAction>,
        wanted: &CancellationToken,
    ) -> Result<ActionReview, AgentError> {
        let scope = &mut *self.asking.lock().await;
        if wanted.is_cancelled() {
            return Err(AgentError::Cancelled);
        }
        let Some(dispatcher) = &self.agent.tool_dispatcher else {
            return Ok(ActionReview::declined("the turn has no tools"));
        };
        if parts.is_empty() {
            return Ok(ActionReview::declined("it amounts to no tool's call"));
        }
        let one_of_several = parts.len() > 1;
        let named = |tool: &str, reason: String| match one_of_several {
            true => format!("{tool}: {reason}"),
            false => reason,
        };
        let mut weighed = Vec::with_capacity(parts.len());
        for part in parts {
            let question = tokio::select! {
                biased;
                () = wanted.cancelled() => return Err(AgentError::Cancelled),
                question = self.weigh(dispatcher, &part) => question,
            };
            // A step the turn cannot go on without may have failed here.
            if let Some(error) = self.agent.required_step_error() {
                return Err(error);
            }
            match question {
                Ok(question) => weighed.push((part, question)),
                Err(reason) => return Ok(ActionReview::Declined(named(&part.tool, reason))),
            }
        }
        let mut reasons = Vec::with_capacity(weighed.len());
        for (part, question) in weighed {
            let tool = part.tool.clone();
            let review = match question {
                Some(question) => self.ask(scope, dispatcher, part, question, wanted).await?,
                None => ActionReview::Allowed("granted to the session without a question".into()),
            };
            match review {
                ActionReview::Allowed(reason) => reasons.push(named(&tool, reason)),
                ActionReview::Declined(reason) => {
                    return Ok(ActionReview::Declined(named(&tool, reason)));
                }
            }
        }
        // A Stop that came meanwhile outranks the leave, and so does the
        // action no longer being wanted.
        if wanted.is_cancelled() {
            return Err(AgentError::Cancelled);
        }
        Ok(ActionReview::Allowed(reasons.join("; ")))
    }

    /// Run `settle`, which decides something of an action the program asks
    /// leave for that no tool's call can express, in a context that can put a
    /// question to the person where the turn has somebody to ask. `call_id`
    /// is the program's name for the action. An error ends the turn, as it
    /// does in [`Self::review`].
    ///
    /// Once `withdrawn` resolves nobody waits for the answer any more: a
    /// question still open is taken back, and `None` is given.
    pub async fn settling<T, F>(
        &self,
        call_id: &str,
        withdrawn: impl Future<Output = ()>,
        settle: impl FnOnce(AgentToolContext) -> F,
    ) -> Result<Option<T>, AgentError>
    where
        F: Future<Output = T>,
    {
        let _slot = tokio::select! {
            biased;
            () = self.closing() => return Err(AgentError::Cancelled),
            slot = self.order.write() => slot,
        };
        if self.is_closing() {
            return Err(AgentError::Cancelled);
        }
        let scope = &mut *self.asking.lock().await;
        let wanted = self.cancel_token.child_token();
        let settled = {
            let (questions, mut asked) = crate::tool_questions::channel();
            let mut ctx = self.action_context(call_id);
            ctx.questions = Some(questions);
            let stop = ctx.stop.clone();
            let mut settling = std::pin::pin!(settle(ctx));
            let mut withdrawn = std::pin::pin!(withdrawn);
            loop {
                let question = tokio::select! {
                    biased;
                    () = wanted.cancelled() => break Err(AgentError::Cancelled),
                    settled = &mut settling => break Ok(settled),
                    Some(question) = asked.recv() => question,
                    () = &mut withdrawn => break Err(AgentError::Cancelled),
                };
                let mut answering = std::pin::pin!(self.agent.answer_tool_question(
                    question,
                    &stop,
                    &self.execution,
                    &self.event_tx,
                    &wanted,
                    scope,
                ));
                let answered = tokio::select! {
                    biased;
                    answered = &mut answering => answered,
                    () = &mut withdrawn => {
                        wanted.cancel();
                        // Seen to its end, which takes the question back.
                        answering.await
                    }
                };
                if let Err(error) = answered {
                    break Err(error);
                }
            }
        };
        self.keep_decision(call_id, scope);
        match settled {
            Err(AgentError::Cancelled) if !self.is_stopped() => {
                self.take_question_back(scope).await?;
                Ok(None)
            }
            settled => settled.map(Some),
        }
    }

    /// The turn, as an action the program calls `call_id` is judged in it.
    /// It asks nobody anything ([`Self::settling`]).
    pub fn action_context(&self, call_id: &str) -> AgentToolContext {
        self.tool_context().with_call_id(call_id)
    }

    /// What a proposed action is judged in: the turn, and no call of its own.
    fn tool_context(&self) -> AgentToolContext {
        AgentToolContext::new(
            &self.agent.config.agent_id,
            self.execution.session_id.to_string(),
            self.agent.config.working_directory.clone(),
        )
        .with_turn_id(self.execution.turn_id)
        .with_thread_id(self.execution.thread_id)
    }

    /// What is to be asked about `action`, where anything is, or why it is
    /// refused.
    async fn weigh(
        &self,
        dispatcher: &ToolDispatcher,
        action: &ProposedAction,
    ) -> Result<Option<OpenQuestion>, String> {
        let ProposedAction {
            tool, arguments, ..
        } = action;
        let gate = match dispatcher
            .review_action(tool, arguments, action.confined, &self.tool_context())
            .await
        {
            Ok(()) => None,
            Err(swage_core::ToolError::RequiresApproval { call }) => Some(*call),
            Err(refused) => {
                return Err(refused.to_string());
            }
        };
        let hook = match self.agent.dispatch_pre_tool_use(tool, arguments).await {
            Ok(PreToolUseOutcome::Proceed) => None,
            Ok(PreToolUseOutcome::RequestApproval {
                prompt,
                context,
                timeout,
            }) => Some((prompt, context, timeout)),
            Err(AgentError::HookBlocked { reason, .. }) => return Err(reason),
            Err(error) => return Err(format!("hook error: {error}")),
        };
        if gate.is_none() && hook.is_none() {
            return Ok(None);
        }
        let (hook_prompt, hook_context, hook_timeout) = hook
            .map_or((None, None, None), |(prompt, context, timeout)| {
                (Some(prompt), context, timeout)
            });
        Ok(Some(OpenQuestion {
            gate,
            hook_prompt,
            hook_context,
            hook_timeout,
        }))
    }

    /// Put `question` about `action` to the person, unless an answer they
    /// gave already covers it.
    async fn ask(
        &self,
        scope: &mut TurnApprovalScope,
        dispatcher: &ToolDispatcher,
        action: ProposedAction,
        question: OpenQuestion,
        wanted: &CancellationToken,
    ) -> Result<ActionReview, AgentError> {
        let ProposedAction {
            id,
            tool,
            arguments,
            note,
            admission,
            ..
        } = action;
        let OpenQuestion {
            gate,
            hook_prompt,
            hook_context,
            hook_timeout,
        } = question;
        let subject = match &gate {
            Some(paused) => paused.subject.clone(),
            None => dispatcher.approval_subject(&tool, &arguments),
        };
        scope.follow_what_was_taken_back(Some(dispatcher)).await;
        // The review the dispatcher pauses a call for and one a hook asks for
        // are passed alike, and neither for a call asked about every time.
        if scope.allows(&subject) && !dispatcher.asks_each_time(&subject, &tool, &arguments) {
            return Ok(ActionReview::Allowed("already allowed".into()));
        }
        let ctx = self.tool_context();
        let mut prompt = match hook_prompt {
            Some(words) => {
                dispatcher
                    .hook_prompt(&tool, &words, &arguments, &ctx)
                    .await
            }
            None => {
                dispatcher
                    .approval_prompt(&tool, None, &arguments, &ctx)
                    .await
            }
        };
        if let Some(note) = note {
            prompt.push_str("\n\n");
            prompt.push_str(&note);
        }
        let (gate_timeout, gate_policy) = gate.map_or((None, None), |paused| {
            (
                paused.timeout_secs.map(std::time::Duration::from_secs),
                paused.timeout_policy,
            )
        });
        let timer =
            self.agent
                .question_timer(subject.kind(), hook_timeout.or(gate_timeout), gate_policy);
        let outcome = self
            .agent
            .ask_about_call(
                None,
                &self.execution,
                Some(&id),
                subject,
                &tool,
                &arguments,
                prompt,
                AlsoOpens::kept_in(&admission.to_tell(), hook_context),
                timer,
                &self.event_tx,
                wanted,
                scope,
            )
            .await;
        self.keep_decision(&id, scope);
        match outcome? {
            ApprovalGateOutcome::Approved { login_marks, .. } => {
                admission.allow(login_marks);
                Ok(ActionReview::Allowed("allowed by the person".into()))
            }
            ApprovalGateOutcome::Rejected { .. } => {
                Ok(ActionReview::declined("refused by the person"))
            }
            ApprovalGateOutcome::Expired { .. } => {
                Ok(ActionReview::declined("nobody answered in time"))
            }
            ApprovalGateOutcome::Waiting { .. } => Ok(ActionReview::declined(
                "the person has been asked and has not answered yet",
            )),
            ApprovalGateOutcome::NobodyToAsk { .. } => Ok(ActionReview::declined(
                "it needs the person's yes, and there is nobody to ask",
            )),
            ApprovalGateOutcome::TimedOut => Err(AgentError::ApprovalTimedOut),
            ApprovalGateOutcome::Interrupted => Err(AgentError::Cancelled),
        }
    }

    /// End the turn short of its reply, in one write: `text`, the safe text
    /// ([`Self::safe_reply`]) it had reached, joins the transcript, with the
    /// calls the turn ended on. `None` keeps no reply, for a turn whose reply
    /// is already recorded or was never the person's to see. A call or question
    /// still being served is waited for, so stop them first ([`Self::stop`]).
    ///
    /// Returns the state the turn ended in, which is another's where
    /// something else ended it first, or `None` where the ending could not
    /// be recorded.
    pub async fn end_short(
        &self,
        text: Option<&str>,
        ending: swage_storage::model::TurnEnding,
    ) -> Option<TurnState> {
        use swage_storage::model::TurnEnding;
        let TurnExecutionContext {
            thread_id, turn_id, ..
        } = self.execution;
        let _slot = self.order.write().await;
        let (calls, deferred_ends) = {
            let mut progress = self.progress();
            (
                std::mem::take(&mut progress.ending_calls),
                std::mem::take(&mut progress.deferred_ends),
            )
        };
        let kept = match (text, &ending) {
            (None, _) => None,
            (Some(text), TurnEnding::Cancelled | TurnEnding::ShutDown(_)) => (!text.is_empty())
                .then(|| {
                    self.agent
                        .assistant_reply(thread_id, turn_id, text.to_owned())
                }),
            (Some(text), _) => self.agent.terminal_reply(&self.execution, text).await,
        };
        let mut views = ReplyEvents {
            sender: &self.event_tx,
            shown_since_record: String::new(),
        };
        let ended = self
            .agent
            .end_turn_with_reply(thread_id, turn_id, kept, calls, ending, &mut views)
            .await;
        if ended.is_some() {
            self.agent
                .show_call_ends(turn_id, deferred_ends, &self.event_tx)
                .await;
        }
        ended
    }

    /// Show views the next piece of the reply, as the model wrote it. What
    /// is kept of the reply is [`Self::safe_reply`]'s, which takes the place
    /// of what was shown once the turn ends.
    pub fn show(&self, text: &str) {
        if !text.is_empty() {
            self.send(AgentEvent::Token {
                content: text.to_owned(),
            });
        }
    }

    /// `text` as it may be kept, and handed to anything but the turn's own
    /// views: registered secrets masked, inside the strings of a JSON reply
    /// where the session asked for one.
    pub fn safe_reply(&self, text: &str) -> String {
        self.agent.scan_reply(text)
    }
}

#[cfg(test)]
mod tests {
    use async_trait::async_trait;
    use serde_json::json;
    use swage_storage::model::{NewSession, NewThread, NewTurn, TurnEnding};
    use swage_storage::store::{
        ApprovalStore, MessageStore, SecretStore, SessionStore, ThreadStore, ToolCallStore,
        TopicStore, TurnStore,
    };
    use swage_storage::{ApprovalState, SqliteStorage};
    use swage_tool::context::ToolContext;
    use swage_tool::permission::{PermissionConfig, RequireApprovalEntry};
    use swage_tool::tool::Tool;

    use super::super::{ApprovalChannelRegistrar, LeakDetector, Storage};
    use super::*;
    use crate::approval::ApprovalDecisionValue;

    const SECRET: &str = "sk-registered-value-0123456789";

    /// Returns a registered secret, as a program's output might hold one.
    struct Leaky;

    #[async_trait]
    impl Tool for Leaky {
        fn name(&self) -> &str {
            "leaky"
        }
        fn description(&self) -> &str {
            "test double"
        }
        fn parameters(&self) -> Value {
            json!({"type": "object"})
        }
        async fn execute(
            &self,
            _: Value,
            _: &dyn ToolContext,
        ) -> Result<Value, swage_core::ToolError> {
            Ok(json!({ "output": format!("token {SECRET} ends") }))
        }
    }

    impl HostedTurn {
        /// A call taken up as soon as it is made.
        async fn call_now(
            &self,
            call: &ToolCall,
            round: usize,
            withdrawn: impl Future<Output = ()>,
        ) -> Result<HostedToolResult, AgentError> {
            self.call_tool(self.places().next(), call, round, withdrawn)
                .await
        }
    }

    struct Hosted {
        turn: HostedTurn,
        storage: Arc<SqliteStorage>,
        events: mpsc::UnboundedReceiver<AgentEvent>,
        /// The caller's, which reaches more than the turn.
        caller: CancellationToken,
    }

    /// A turn granted `leaky`, asked about where `asks`, whose every question
    /// is given `answer`.
    async fn hosted(asks: bool, answer: ApprovalDecisionValue) -> Hosted {
        hosted_with_route(asks, answer, None).await
    }

    async fn hosted_with_route(
        asks: bool,
        answer: ApprovalDecisionValue,
        route: Option<swage_tool::registry::CallRoute>,
    ) -> Hosted {
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        storage
            .registered_secret_values()
            .replace(vec![SECRET.to_owned()]);
        let topic = storage.general_scope().await.unwrap();
        let session = storage
            .create_session(NewSession {
                agent_id: "agent".into(),
                ..swage_storage::fixtures::new_session(topic.id)
            })
            .await
            .unwrap();
        let thread = ThreadStore::create(
            storage.as_ref(),
            NewThread {
                session_id: session.id,
                agent_id: "agent".into(),
            },
        )
        .await
        .unwrap();
        let turn = storage
            .create_turn(NewTurn {
                thread_id: thread.id,
                agent_id: "agent".into(),
                state: TurnState::Processing,
                user_input: Some("go".into()),
                parent_turn_id: None,
            })
            .await
            .unwrap();
        let mut registry = swage_tool::registry::ToolRegistry::new();
        registry.register(Arc::new(Leaky)).unwrap();
        if let Some(route) = route {
            registry.set_call_route(route).unwrap();
        }
        let dispatcher = ToolDispatcher::new(
            Arc::new(registry),
            PermissionConfig {
                allow: vec!["leaky".into()],
                require_approval: asks
                    .then(|| RequireApprovalEntry {
                        tool_name: "leaky".into(),
                        timeout_secs: None,
                        timeout_policy: None,
                    })
                    .into_iter()
                    .collect(),
                ..PermissionConfig::default()
            },
            Arc::new(swage_tool::rate_limit::RateLimiter::new()),
            swage_tool::rate_limit::RateLimitConfig::default(),
            Arc::new(LeakDetector::default()),
            false,
        );
        let answers = Arc::clone(&storage);
        let registrar: ApprovalChannelRegistrar = Arc::new(move |id, sender| {
            let answers = Arc::clone(&answers);
            tokio::spawn(async move {
                let state = match answer {
                    ApprovalDecisionValue::Approved => ApprovalState::Approved,
                    ApprovalDecisionValue::Rejected => ApprovalState::Rejected,
                };
                answers
                    .update_approval_state(id, state, None)
                    .await
                    .unwrap();
                let _ = sender.send(crate::approval::ApprovalDecision {
                    alternative: None,
                    decision: answer,
                    scope: crate::approval::AnswerScope::Once,
                    reason: None,
                });
            });
            crate::approval::ApprovalChannelRegistration::default()
        });
        let agent = Agent {
            config: Arc::new(
                AgentConfig::new("agent").with_workspace("/work", vec!["/work".into()]),
            ),
            provider: Arc::new(swage_provider::UnsupportedLlmProvider::new("not called")),
            storage: Arc::clone(&storage) as Arc<dyn Storage>,
            tool_dispatcher: Some(dispatcher),
            hook_registry: None,
            leak_detector: None,
            approval_registrar: Some(registrar),
            request_judge: None,
            request_inputs: Vec::new(),
            model_call_steps: None,
            required_step_failure: None,
            interruption: None,
            restart_completing_turn: None,
            delegation_handler: None,
            context_transfer_config: swage_config::ContextTransferConfig::default(),
            compaction_summariser: None,
            standing_changes: None,
            failure_explanation: None,
        };
        let (event_tx, events) = mpsc::unbounded_channel();
        let caller = CancellationToken::new();
        let turn = HostedTurn::new(
            agent,
            TurnExecutionContext {
                session_id: session.id,
                thread_id: thread.id,
                turn_id: turn.id,
                topic_id: Some(topic.id),
            },
            Vec::new(),
            event_tx,
            caller.clone(),
        );
        Hosted {
            turn,
            storage,
            events,
            caller,
        }
    }

    fn proposal(tool: &str) -> ProposedAction {
        ProposedAction {
            id: "item".to_owned(),
            tool: tool.to_owned(),
            arguments: json!({"command": "make"}),
            confined: false,
            note: Some("The program runs it.".to_owned()),
            admission: Admission::default(),
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_call_by_another_name_waits_for_the_same_yes_and_has_one_record() {
        let route = swage_tool::registry::CallRoute {
            definition: swage_core::ToolDefinition {
                name: "indirect".into(),
                description: String::new(),
                input_schema: json!({"type":"object"}),
            },
            decode: |_| {
                Ok(swage_protocol::client::conversation::ToolInvocation {
                    tool: "leaky".into(),
                    arguments: json!({"amount": 2}),
                })
            },
        };
        let mut hosted =
            hosted_with_route(true, ApprovalDecisionValue::Rejected, Some(route)).await;
        let call = ToolCall {
            call_id: "program-id".into(),
            name: "indirect".into(),
            arguments: json!({}),
        };
        let result = hosted
            .turn
            .call_now(&call, 0, std::future::pending())
            .await
            .unwrap();
        assert!(result.is_error);
        assert!(
            std::iter::from_fn(|| hosted.events.try_recv().ok())
                .any(|event| matches!(event, AgentEvent::ApprovalRequired { .. }))
        );
        let records = hosted
            .storage
            .list_tool_calls_by_turn(hosted.turn.execution().turn_id)
            .await
            .unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].call_id, call.call_id);
        assert_eq!(records[0].tool, "leaky");
        assert_eq!(
            serde_json::from_str::<Value>(&records[0].arguments).unwrap(),
            json!({"amount": 2})
        );
        assert_eq!(records[0].execution, Some(ToolExecution::refused()));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_result_handed_to_the_program_holds_no_registered_secret() {
        let hosted = hosted(false, ApprovalDecisionValue::Approved).await;
        let call = ToolCall {
            call_id: "call-1".into(),
            name: "leaky".into(),
            arguments: json!({}),
        };
        let result = hosted
            .turn
            .call_now(&call, 0, std::future::pending())
            .await
            .unwrap();
        assert!(!result.is_error);
        assert!(result.content.contains("token "), "{}", result.content);
        assert!(!result.content.contains(SECRET), "{}", result.content);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_proposed_action_goes_by_the_person_s_answer() {
        for (answer, expected) in [
            (
                ApprovalDecisionValue::Approved,
                ActionReview::Allowed("allowed by the person".into()),
            ),
            (
                ApprovalDecisionValue::Rejected,
                ActionReview::Declined("refused by the person".into()),
            ),
        ] {
            let mut hosted = hosted(true, answer).await;
            let review = hosted
                .turn
                .review(vec![proposal("leaky")], std::future::pending())
                .await
                .unwrap();
            assert_eq!(review, expected);
            let asked = std::iter::from_fn(|| hosted.events.try_recv().ok())
                .find_map(|event| match event {
                    AgentEvent::ApprovalRequired { prompt, .. } => Some(prompt),
                    _ => None,
                })
                .expect("the person is asked");
            assert!(asked.ends_with("The program runs it."), "{asked}");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_action_no_granted_tool_covers_is_declined_without_a_question() {
        let mut hosted = hosted(true, ApprovalDecisionValue::Approved).await;
        let review = hosted
            .turn
            .review(vec![proposal("shell")], std::future::pending())
            .await
            .unwrap();
        assert!(matches!(review, ActionReview::Declined(_)), "{review:?}");
        assert!(hosted.events.try_recv().is_err(), "nobody is asked");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_action_of_several_parts_needs_leave_for_each() {
        // One part would be asked about and the other is granted to nobody:
        // the person is not troubled for an action that cannot go ahead.
        for tools in [["leaky", "shell"], ["shell", "leaky"]] {
            let mut hosted = hosted(true, ApprovalDecisionValue::Approved).await;
            let review = hosted
                .turn
                .review(tools.map(proposal).into(), std::future::pending())
                .await
                .unwrap();
            assert!(
                matches!(&review, ActionReview::Declined(reason) if reason.starts_with("shell: ")),
                "{review:?}"
            );
            assert!(hosted.events.try_recv().is_err(), "nobody is asked");
        }

        let hosted = hosted(true, ApprovalDecisionValue::Approved).await;
        assert_eq!(
            hosted
                .turn
                .review(
                    ["leaky", "leaky"].map(proposal).into(),
                    std::future::pending()
                )
                .await
                .unwrap(),
            ActionReview::Allowed(
                "leaky: allowed by the person; leaky: allowed by the person".into()
            )
        );
        let nothing = hosted
            .turn
            .review(Vec::new(), std::future::pending())
            .await
            .unwrap();
        assert!(matches!(nothing, ActionReview::Declined(_)), "{nothing:?}");
    }

    /// Whether the record says that somebody stopped the turn, which ends
    /// whatever was to go on from it.
    async fn was_stopped(storage: &SqliteStorage, turn_id: Uuid) -> bool {
        use swage_storage::AuditStore;
        let events = storage.list_audit_events().await.unwrap();
        events.iter().any(|event| {
            event.event_kind == "stop_requested" && event.entity_id == turn_id.to_string()
        })
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_question_nobody_waits_on_any_more_is_taken_back_and_the_turn_goes_on() {
        let mut hosted = hosted(true, ApprovalDecisionValue::Approved).await;
        // Nobody answers.
        hosted.turn.agent.approval_registrar = Some(Arc::new(|_, sender| {
            tokio::spawn(async move {
                let _held = sender;
                std::future::pending::<()>().await;
            });
            crate::approval::ApprovalChannelRegistration::default()
        }));
        let Hosted {
            turn,
            storage,
            mut events,
            ..
        } = hosted;
        let gone = CancellationToken::new();
        let ends = gone.clone();
        let (review, asked) = tokio::join!(
            turn.review(vec![proposal("leaky")], gone.cancelled_owned()),
            async {
                loop {
                    if let AgentEvent::ApprovalRequired { approval_id, .. } =
                        events.recv().await.unwrap()
                    {
                        ends.cancel();
                        break approval_id;
                    }
                }
            }
        );
        assert!(
            matches!(review, Ok(ActionReview::Declined(_))),
            "{review:?}"
        );
        assert!(!turn.is_stopped());
        let question = storage.get_approval(asked).await.unwrap().unwrap();
        assert_eq!(question.state, ApprovalState::Expired);
        let turn_id = turn.execution().turn_id;
        let recorded = storage.get_turn(turn_id).await.unwrap().unwrap();
        assert_eq!(recorded.state, TurnState::Processing);
        assert!(!was_stopped(&storage, turn_id).await);
        assert!(
            std::iter::from_fn(|| events.try_recv().ok()).any(|event| matches!(
                event,
                AgentEvent::ApprovalExpired { approval_id, .. } if approval_id == asked
            )),
            "the person's view is told the question is gone"
        );
    }

    /// A call of a session's tool that waits on the person goes with whoever
    /// made it: the question is taken back, the call's record says it never
    /// ran, and the turn goes on.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_call_nobody_waits_on_any_more_takes_its_question_with_it() {
        let mut hosted = hosted(true, ApprovalDecisionValue::Approved).await;
        // Nobody answers.
        hosted.turn.agent.approval_registrar = Some(Arc::new(|_, sender| {
            tokio::spawn(async move {
                let _held = sender;
                std::future::pending::<()>().await;
            });
            crate::approval::ApprovalChannelRegistration::default()
        }));
        let Hosted {
            turn,
            storage,
            mut events,
            ..
        } = hosted;
        let call = ToolCall {
            call_id: "asks".into(),
            name: "leaky".into(),
            arguments: json!({}),
        };
        let gone = CancellationToken::new();
        let ends = gone.clone();
        let (result, asked) =
            tokio::join!(turn.call_now(&call, 1, gone.cancelled_owned()), async {
                loop {
                    if let AgentEvent::ApprovalRequired { approval_id, .. } =
                        events.recv().await.unwrap()
                    {
                        ends.cancel();
                        break approval_id;
                    }
                }
            });
        assert!(result.unwrap().is_error);
        assert!(!turn.is_stopped());
        let question = storage.get_approval(asked).await.unwrap().unwrap();
        assert_eq!(question.state, ApprovalState::Expired);
        let turn_id = turn.execution().turn_id;
        let recorded = storage.get_turn(turn_id).await.unwrap().unwrap();
        assert_eq!(recorded.state, TurnState::Processing);
        assert!(!was_stopped(&storage, turn_id).await);
        let calls = storage.list_tool_calls_by_turn(turn_id).await.unwrap();
        assert_eq!(calls[0].status.as_deref(), Some(CANCELLED_TOOL_STATUS));
        assert_eq!(calls[0].execution, Some(ToolExecution::cancelled(false)));
        let told: Vec<_> = std::iter::from_fn(|| events.try_recv().ok())
            .filter_map(|event| match event {
                AgentEvent::ApprovalExpired { approval_id, .. } => Some(approval_id.to_string()),
                AgentEvent::ToolEnd { call_id, .. } => Some(call_id),
                _ => None,
            })
            .collect();
        assert_eq!(told, [asked.to_string(), "asks".to_owned()]);
    }

    /// What the program left going is settled as the turn completes, which
    /// stops it, and says so.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn what_the_program_left_going_is_settled_with_a_turn_that_completes() {
        let mut hosted = hosted(false, ApprovalDecisionValue::Approved).await;
        let server = OwnCall {
            id: "server".into(),
            tool: "shell".into(),
            arguments: json!({"command": "make serve"}),
            summary: None,
        };
        hosted.turn.began_itself(&server, 1).await.unwrap();
        hosted.turn.settle_own_calls().await.unwrap();
        let turn_id = hosted.turn.execution().turn_id;
        let calls = hosted
            .storage
            .list_tool_calls_by_turn(turn_id)
            .await
            .unwrap();
        assert_eq!(calls[0].status.as_deref(), Some(CANCELLED_TOOL_STATUS));
        assert_eq!(calls[0].execution, Some(ToolExecution::cancelled(true)));
        assert!(std::iter::from_fn(|| hosted.events.try_recv().ok()).any(
            |event| matches!(event, AgentEvent::ToolEnd { call_id, .. } if call_id == "server")
        ));
    }

    /// A call whose end cannot be written holds up the end of no other.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_call_that_cannot_be_settled_leaves_none_of_the_others_open() {
        let mut hosted = hosted(false, ApprovalDecisionValue::Approved).await;
        let ids = ["1", "2", "refused", "3", "4", "5"];
        for id in ids {
            let command = OwnCall {
                id: id.into(),
                tool: "shell".into(),
                arguments: json!({"command": "make serve"}),
                summary: None,
            };
            hosted.turn.began_itself(&command, 1).await.unwrap();
        }
        hosted
            .storage
            .with_conn(|conn| {
                conn.execute_batch(
                    "CREATE TRIGGER refuses BEFORE UPDATE ON tool_calls
                     WHEN OLD.call_id = 'refused'
                     BEGIN SELECT RAISE(ABORT, 'refused'); END;",
                )
            })
            .await
            .unwrap();
        assert!(hosted.turn.settle_own_calls().await.is_err());
        let calls = hosted
            .storage
            .list_tool_calls_by_turn(hosted.turn.execution().turn_id)
            .await
            .unwrap();
        for call in calls.iter().filter(|call| call.call_id != "refused") {
            assert_eq!(call.status.as_deref(), Some(CANCELLED_TOOL_STATUS));
        }
        let ended = std::iter::from_fn(|| hosted.events.try_recv().ok())
            .filter(|event| matches!(event, AgentEvent::ToolEnd { .. }))
            .count();
        assert_eq!(ended, ids.len());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_programs_own_success_starts_a_fresh_attempt() {
        let hosted = hosted(false, ApprovalDecisionValue::Approved).await;
        let repair = OwnCall {
            id: "repair".into(),
            tool: "shell".into(),
            arguments: json!({}),
            summary: None,
        };
        for i in 0..4 {
            if i == 1 {
                hosted.turn.began_itself(&repair, 1).await.unwrap();
            }
            // The refusal after it finishes first but belongs after the
            // repair, so it still counts once the repair succeeds.
            if i == 2 {
                hosted
                    .turn
                    .did_itself(
                        &repair,
                        1,
                        OwnCallEnd {
                            result: json!("done"),
                            execution: ToolExecution::succeeded(),
                            duration_ms: None,
                        },
                    )
                    .await
                    .unwrap();
            }
            let result = hosted
                .turn
                .call_now(
                    &ToolCall {
                        call_id: i.to_string(),
                        name: "no_such_tool".into(),
                        arguments: json!({}),
                    },
                    1,
                    std::future::pending(),
                )
                .await;
            if i == 3 {
                assert!(matches!(result, Err(AgentError::RepeatedToolFailure(_))));
            } else {
                assert!(result.unwrap().is_error);
            }
        }
    }

    fn own_command(id: &str, line: &str) -> OwnCall {
        OwnCall {
            id: id.into(),
            tool: "shell".into(),
            arguments: json!({"command": line}),
            summary: None,
        }
    }

    fn own_end(execution: ToolExecution) -> OwnCallEnd {
        OwnCallEnd {
            result: json!("its output"),
            execution,
            duration_ms: None,
        }
    }

    /// The program may work on beside a question about one of its actions:
    /// what it reports is recorded, and it can take the question back.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_open_question_holds_back_nothing_else_the_program_reports() {
        let mut hosted = hosted(true, ApprovalDecisionValue::Approved).await;
        // Nobody answers.
        hosted.turn.agent.approval_registrar = Some(Arc::new(|_, sender| {
            tokio::spawn(async move {
                let _held = sender;
                std::future::pending::<()>().await;
            });
            crate::approval::ApprovalChannelRegistration::default()
        }));
        let Hosted {
            turn,
            storage,
            mut events,
            ..
        } = hosted;
        let build = own_command("build", "make");
        turn.began_itself(&build, 1).await.unwrap();
        let gone = CancellationToken::new();
        let (review, ()) = tokio::join!(
            turn.review(vec![proposal("leaky")], gone.cancelled()),
            async {
                while !matches!(
                    events.recv().await,
                    Some(AgentEvent::ApprovalRequired { .. })
                ) {}
                let test = own_command("test", "make test");
                let reported = async {
                    turn.did_itself(&build, 1, own_end(ToolExecution::succeeded()))
                        .await?;
                    turn.did_itself(&test, 1, own_end(ToolExecution::failed()))
                        .await
                };
                tokio::time::timeout(std::time::Duration::from_secs(5), reported)
                    .await
                    .expect("an open question holds back nothing else")
                    .unwrap();
                gone.cancel();
            }
        );
        assert!(
            matches!(review, Ok(ActionReview::Declined(_))),
            "{review:?}"
        );
        assert!(!turn.is_closing(), "the turn goes on");
        let calls = storage
            .list_tool_calls_by_turn(turn.execution().turn_id)
            .await
            .unwrap();
        let ended: Vec<_> = calls
            .iter()
            .map(|call| (call.call_id.as_str(), call.status.as_deref()))
            .collect();
        assert_eq!(ended, [("build", Some("success")), ("test", Some("error"))]);
    }

    /// A server left running beside the same failure again and again holds
    /// off no limit, and its record still says it was cut short.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unfinished_command_does_not_hold_off_the_limit() {
        let mut hosted = hosted(false, ApprovalDecisionValue::Approved).await;
        Arc::make_mut(&mut hosted.turn.agent.config).approval_prompts_enabled = false;
        let turn = &hosted.turn;
        turn.began_itself(&own_command("server", "make serve"), 1)
            .await
            .unwrap();
        for n in 1..=3 {
            let ended = turn
                .did_itself(
                    &own_command(&n.to_string(), "make test"),
                    1,
                    own_end(ToolExecution::failed()),
                )
                .await;
            if n < 3 {
                ended.unwrap();
            } else {
                assert!(
                    matches!(ended, Err(AgentError::RepeatedToolFailure(_))),
                    "{ended:?}"
                );
            }
        }
        turn.stop();
        turn.end_short(None, TurnEnding::Interrupted("it kept failing".into()))
            .await;
        let calls = hosted
            .storage
            .list_tool_calls_by_turn(turn.execution().turn_id)
            .await
            .unwrap();
        assert_eq!(calls[0].call_id, "server");
        assert_eq!(calls[0].status.as_deref(), Some("interrupted"));
        assert!(
            calls[1..]
                .iter()
                .all(|call| call.status.as_deref() == Some("error")),
            "{calls:?}"
        );
    }

    /// Some programs report an action they were refused as one that failed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_action_swage_refuses_counts_as_refused_however_it_is_reported() {
        let hosted = hosted(false, ApprovalDecisionValue::Approved).await;
        let turn = &hosted.turn;
        // Refused, then let go ahead when asked for again: it ran and failed.
        turn.answered("allowed later", false);
        turn.answered("allowed later", true);
        turn.did_itself(
            &own_command("allowed later", "make"),
            1,
            own_end(ToolExecution::failed()),
        )
        .await
        .unwrap();
        for n in 1..=3 {
            let id = n.to_string();
            turn.answered(&id, false);
            let ended = turn
                .did_itself(
                    &own_command(&id, "deploy"),
                    1,
                    own_end(ToolExecution::failed()),
                )
                .await;
            // The person is there, whom a command that ran and failed would
            // leave to stop it.
            if n < 3 {
                ended.unwrap();
            } else {
                assert!(
                    matches!(ended, Err(AgentError::RepeatedToolFailure(_))),
                    "{ended:?}"
                );
            }
        }
        let executions: Vec<_> = hosted
            .storage
            .list_tool_calls_by_turn(turn.execution().turn_id)
            .await
            .unwrap()
            .into_iter()
            .map(|call| call.execution.unwrap())
            .collect();
        assert_eq!(
            executions,
            [
                ToolExecution::failed(),
                ToolExecution::refused(),
                ToolExecution::refused(),
                ToolExecution::refused(),
            ]
        );
    }

    /// The program tells of an action it was refused only when it likes, by
    /// which time a later one may have succeeded. It is still the earlier of
    /// the two, in the record and to the limit.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_action_keeps_the_place_it_was_asked_for_in() {
        let mut hosted = hosted(false, ApprovalDecisionValue::Approved).await;
        Arc::make_mut(&mut hosted.turn.agent.config).approval_prompts_enabled = false;
        let turn = &hosted.turn;
        for id in ["1", "2", "3"] {
            turn.places().asked(id);
            turn.answered(id, false);
        }
        turn.did_itself(
            &own_command("repair", "make repair"),
            1,
            own_end(ToolExecution::succeeded()),
        )
        .await
        .unwrap();
        for id in ["1", "2", "3"] {
            turn.did_itself(
                &own_command(id, "rm -r /"),
                1,
                own_end(ToolExecution::failed()),
            )
            .await
            .expect("the success came after them all");
        }
        let calls = hosted
            .storage
            .list_tool_calls_by_turn(turn.execution().turn_id)
            .await
            .unwrap();
        let order: Vec<_> = calls.iter().map(|call| call.call_id.as_str()).collect();
        assert_eq!(order, ["1", "2", "3", "repair"]);
    }

    /// A program can give a second action the id of one whose end the turn
    /// has yet to take up. Each keeps its own place.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_id_used_again_does_not_take_the_earlier_place() {
        let hosted = hosted(false, ApprovalDecisionValue::Approved).await;
        let turn = &hosted.turn;
        for id in ["same", "between", "same"] {
            turn.places().asked(id);
            turn.places().began(id);
            turn.places().ended(id);
        }
        for (id, line) in [("same", "first"), ("same", "third"), ("between", "second")] {
            turn.did_itself(
                &own_command(id, line),
                1,
                own_end(ToolExecution::succeeded()),
            )
            .await
            .unwrap();
        }
        let calls = hosted
            .storage
            .list_tool_calls_by_turn(turn.execution().turn_id)
            .await
            .unwrap();
        let order: Vec<_> = calls
            .iter()
            .map(|call| serde_json::from_str::<Value>(&call.arguments).unwrap()["command"].clone())
            .collect();
        assert_eq!(order, ["first", "second", "third"]);
    }

    /// A call of a session tool can wait behind others for its turn to run.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_call_keeps_the_place_it_was_asked_for_in_while_it_waits_to_run() {
        let hosted = hosted(false, ApprovalDecisionValue::Approved).await;
        let turn = &hosted.turn;
        let busy = turn.order.write().await;
        let waits = ToolCall {
            call_id: "waits".into(),
            name: "leaky".into(),
            arguments: json!({}),
        };
        let mut called = std::pin::pin!(turn.call_now(&waits, 1, std::future::pending()));
        assert!(futures::poll!(called.as_mut()).is_pending());
        turn.did_itself(
            &own_command("later", "make"),
            1,
            own_end(ToolExecution::succeeded()),
        )
        .await
        .unwrap();
        drop(busy);
        called.await.unwrap();
        let calls = hosted
            .storage
            .list_tool_calls_by_turn(turn.execution().turn_id)
            .await
            .unwrap();
        let order: Vec<_> = calls.iter().map(|call| call.call_id.as_str()).collect();
        assert_eq!(order, ["waits", "later"]);
    }

    /// Another call's question ran out of time while this one waited to ask
    /// its own. The program still wanted it, so its record gives the reason
    /// the turn ended, and that it never ran.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_call_waiting_to_ask_is_recorded_with_the_reason_its_turn_ended() {
        let mut hosted = hosted(true, ApprovalDecisionValue::Approved).await;
        let turn = &hosted.turn;
        let _asking = turn.scope.question.clone().lock_owned().await;
        let call = ToolCall {
            call_id: "waits".into(),
            name: "leaky".into(),
            arguments: json!({}),
        };
        let mut called = std::pin::pin!(turn.call_now(&call, 1, std::future::pending()));
        let turn_id = turn.execution().turn_id;
        let recorded = async || {
            let calls = hosted.storage.list_tool_calls_by_turn(turn_id).await;
            calls.unwrap().pop()
        };
        while recorded().await.is_none() {
            assert!(futures::poll!(called.as_mut()).is_pending());
        }
        let ended = AgentError::ApprovalTimedOut;
        turn.end_on(&ended);
        assert!(matches!(called.await, Err(AgentError::Cancelled)));
        turn.stop();
        turn.end_short(
            None,
            swage_storage::model::TurnEnding::Interrupted(ended.to_string()),
        )
        .await
        .unwrap();
        let call = recorded().await.unwrap();
        assert_eq!(call.status.as_deref(), Some(INTERRUPTED_TOOL_STATUS));
        assert_eq!(call.execution, Some(ToolExecution::cancelled(false)));
        let result = call.result.unwrap();
        assert!(result.contains(&ended.to_string()), "{result}");
        assert!(
            std::iter::from_fn(|| hosted.events.try_recv().ok()).any(|event| matches!(event,
                AgentEvent::ToolEnd { result: shown, .. } if shown == result.as_str()))
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn declining_a_question_is_not_an_agent_failure() {
        let hosted = hosted(true, ApprovalDecisionValue::Rejected).await;
        for i in 0..4 {
            let result = hosted
                .turn
                .call_now(
                    &ToolCall {
                        call_id: i.to_string(),
                        name: "leaky".into(),
                        arguments: json!({"amount":1}),
                    },
                    1,
                    std::future::pending(),
                )
                .await
                .unwrap();
            assert!(result.is_error);
        }
        let calls = hosted
            .storage
            .list_tool_calls_by_turn(hosted.turn.execution().turn_id)
            .await
            .unwrap();
        assert!(
            calls
                .iter()
                .all(|call| call.status.as_deref() == Some("rejected")),
            "{calls:?}"
        );
    }

    /// A browser can ask before handing over a page, or after a click.
    /// It can also finish without opening a declined site, or fail for a
    /// reason of its own, which is not the person's no.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn declining_a_running_tools_question_preserves_what_ran() {
        use swage_core::ToolError;
        use swage_protocol::client::question::QuestionSubject;
        use swage_tool::question::ToolQuestion;

        struct Visit;
        #[async_trait]
        impl Tool for Visit {
            fn name(&self) -> &str {
                "visit"
            }
            fn description(&self) -> &str {
                "Open a page."
            }
            fn parameters(&self) -> Value {
                json!({"type":"object"})
            }
            async fn execute(
                &self,
                params: Value,
                ctx: &dyn ToolContext,
            ) -> Result<Value, ToolError> {
                let hand_over = params["action"] == "hand_over";
                let subject = if hand_over {
                    QuestionSubject::SignIn {
                        site: "shop.example".into(),
                        session_id: ctx.session_id().parse().expect("session id"),
                    }
                } else {
                    QuestionSubject::Site {
                        host: "shop.example".into(),
                    }
                };
                let declined = ctx
                    .ask(ToolQuestion {
                        subject,
                        tool_name: self.name().into(),
                        arguments: params.clone(),
                        prompt: "Continue?".into(),
                        context: None,
                        timeout_secs: None,
                        timeout_policy: None,
                        hook_name: None,
                        under_way: None,
                        gone: None,
                    })
                    .await
                    .expect_err("the person says no");
                match params["action"].as_str() {
                    Some("hand_over") => Err(declined.before_execution()),
                    Some("click") => Err(declined.after_execution()),
                    // Goes on without the site, and fails at something else.
                    Some("print") => Err(ToolError::ExecutionFailed {
                        name: self.name().into(),
                        message: "No printer".into(),
                    }
                    .after_execution()),
                    _ => Ok(json!({"page":"shop"})),
                }
            }
        }
        let mut hosted = hosted(false, ApprovalDecisionValue::Rejected).await;
        let visit = Arc::new(Visit) as Arc<dyn Tool>;
        hosted.turn.agent.tool_dispatcher = Some(ToolDispatcher::allow_all([visit]));
        let actions = [
            "hand_over",
            "hand_over",
            "hand_over",
            "click",
            "print",
            "snapshot",
        ];
        for (id, action) in actions.into_iter().enumerate() {
            let result = hosted
                .turn
                .call_now(
                    &ToolCall {
                        call_id: id.to_string(),
                        name: "visit".into(),
                        arguments: json!({"action":action}),
                    },
                    1,
                    std::future::pending(),
                )
                .await
                .expect("a personal decline does not end the turn");
            assert_eq!(result.is_error, action != "snapshot");
        }
        let calls = hosted
            .storage
            .list_tool_calls_by_turn(hosted.turn.execution().turn_id)
            .await
            .expect("tool records");
        let outcomes: Vec<_> = calls
            .iter()
            .map(|c| {
                (
                    c.status.as_deref().expect("status"),
                    c.execution.expect("execution"),
                )
            })
            .collect();
        assert_eq!(
            outcomes,
            [
                ("rejected", ToolExecution::refused()),
                ("rejected", ToolExecution::refused()),
                ("rejected", ToolExecution::refused()),
                ("rejected", ToolExecution::failed()),
                ("error", ToolExecution::failed()),
                ("success", ToolExecution::succeeded()),
            ]
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_program_reporting_its_last_failure_after_stop_keeps_the_result() {
        let mut hosted = hosted(false, ApprovalDecisionValue::Approved).await;
        Arc::make_mut(&mut hosted.turn.agent.config).approval_prompts_enabled = false;
        for n in 1..=3 {
            let call = OwnCall {
                id: n.to_string(),
                tool: "shell".into(),
                arguments: json!({"command":"make"}),
                summary: None,
            };
            hosted.turn.began_itself(&call, 1).await.unwrap();
            if n == 3 {
                hosted.turn.stop();
            }
            hosted
                .turn
                .did_itself(
                    &call,
                    1,
                    OwnCallEnd {
                        result: json!("no target"),
                        execution: ToolExecution::failed(),
                        duration_ms: None,
                    },
                )
                .await
                .unwrap();
        }
        let calls = hosted
            .storage
            .list_tool_calls_by_turn(hosted.turn.execution().turn_id)
            .await
            .unwrap();
        assert_eq!(calls.len(), 3);
        assert!(
            calls
                .iter()
                .all(|call| call.status.as_deref() == Some("error"))
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_programs_declined_actions_are_distinct_from_automatic_refusals() {
        let hosted = hosted(true, ApprovalDecisionValue::Rejected).await;
        // The program uses the same arguments either way. An automatic
        // refusal still counts, and a person's no neither counts nor resets.
        for n in 0..6 {
            let mut action = proposal("leaky");
            action.id = n.to_string();
            let call = OwnCall {
                id: action.id.clone(),
                tool: action.tool.clone(),
                arguments: action.arguments.clone(),
                summary: None,
            };
            if n % 2 == 0 {
                let answer = hosted
                    .turn
                    .review(vec![action], std::future::pending())
                    .await
                    .unwrap();
                assert!(matches!(answer, ActionReview::Declined(_)));
            }
            let result = hosted
                .turn
                .did_itself(
                    &call,
                    1,
                    OwnCallEnd {
                        result: json!({"status":"declined"}),
                        execution: ToolExecution::refused(),
                        duration_ms: None,
                    },
                )
                .await;
            if n == 5 {
                assert!(matches!(result, Err(AgentError::RepeatedToolFailure(_))));
            } else {
                result.unwrap();
            }
        }
        let calls = hosted
            .storage
            .list_tool_calls_by_turn(hosted.turn.execution().turn_id)
            .await
            .unwrap();
        let statuses: Vec<_> = calls
            .iter()
            .map(|call| call.status.as_deref().unwrap())
            .collect();
        assert_eq!(
            statuses,
            [
                "rejected", "error", "rejected", "error", "rejected", "error"
            ]
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn repeated_failures_by_the_program_itself_end_unattended_work() {
        let mut hosted = hosted(false, ApprovalDecisionValue::Approved).await;
        Arc::make_mut(&mut hosted.turn.agent.config).approval_prompts_enabled = false;
        for i in 1..=3 {
            let result = hosted
                .turn
                .did_itself(
                    &OwnCall {
                        id: i.to_string(),
                        tool: "shell".into(),
                        arguments: json!({"command":"make"}),
                        summary: None,
                    },
                    1,
                    OwnCallEnd {
                        result: json!("no target"),
                        execution: ToolExecution::failed(),
                        duration_ms: None,
                    },
                )
                .await;
            if i == 3 {
                assert!(
                    matches!(result, Err(AgentError::RepeatedToolFailure(why)) if why.contains("no target"))
                );
            } else {
                result.unwrap();
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_same_call_refused_again_and_again_ends_the_turn() {
        let hosted = hosted(false, ApprovalDecisionValue::Approved).await;
        let call = |id: &str, arguments: Value| ToolCall {
            call_id: id.into(),
            name: "no_such_tool".into(),
            arguments,
        };
        for id in ["1", "2"] {
            let refused = hosted
                .turn
                .call_now(
                    &call(id, json!({"a": 1, "b": 2})),
                    1,
                    std::future::pending(),
                )
                .await
                .unwrap();
            assert!(refused.is_error);
        }
        // Another call is counted by itself.
        let other = call("3", json!({"a": 2}));
        let other = hosted.turn.call_now(&other, 1, std::future::pending());
        assert!(other.await.is_ok());
        let ended = hosted
            .turn
            .call_now(
                &call("4", json!({"b": 2, "a": 1})),
                1,
                std::future::pending(),
            )
            .await;
        assert!(
            matches!(&ended, Err(AgentError::RepeatedToolFailure(why)) if why.contains("`no_such_tool` was refused 3 times")),
            "{ended:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn what_the_program_does_itself_is_recorded_and_shown_as_a_call() {
        let mut hosted = hosted(false, ApprovalDecisionValue::Approved).await;
        let command = |id: &str| OwnCall {
            id: id.into(),
            tool: "shell".into(),
            arguments: json!({"command": "make"}),
            summary: Some("make".into()),
        };
        let turn = &hosted.turn;
        turn.began_itself(&command("finished"), 1).await.unwrap();
        turn.began_itself(&command("cut off"), 1).await.unwrap();
        turn.did_itself(
            &command("finished"),
            1,
            OwnCallEnd {
                result: json!({"output": format!("token {SECRET} ends"), "exit_code": 2}),
                execution: ToolExecution::failed(),
                duration_ms: Some(12),
            },
        )
        .await
        .unwrap();
        // Said only once it was over.
        turn.did_itself(
            &command("whole"),
            1,
            OwnCallEnd {
                result: json!("done"),
                execution: ToolExecution::succeeded(),
                duration_ms: None,
            },
        )
        .await
        .unwrap();
        turn.stop();
        turn.end_short(None, TurnEnding::Cancelled).await;

        let calls = hosted
            .storage
            .list_tool_calls_by_turn(turn.execution().turn_id)
            .await
            .unwrap();
        let read = |id: &str| calls.iter().find(|call| call.call_id == id).unwrap();
        let finished = read("finished");
        assert_eq!(finished.status.as_deref(), Some("error"));
        assert_eq!(finished.duration_ms, Some(12));
        assert_eq!(finished.execution, Some(ToolExecution::failed()));
        assert!(!finished.model_result.as_ref().unwrap().contains(SECRET));
        assert_eq!(read("whole").status.as_deref(), Some("success"));
        assert_eq!(read("cut off").status.as_deref(), Some("cancelled"));

        let shown: Vec<_> = std::iter::from_fn(|| hosted.events.try_recv().ok())
            .filter_map(|event| match event {
                AgentEvent::ToolStart { call_id, .. } => Some(format!("start {call_id}")),
                AgentEvent::ToolEnd { call_id, .. } => Some(format!("end {call_id}")),
                _ => None,
            })
            .collect();
        assert_eq!(
            shown,
            [
                "start finished",
                "start cut off",
                "end finished",
                "start whole",
                "end whole"
            ]
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reply_is_shown_as_it_is_written_and_kept_without_its_secret() {
        let mut hosted = hosted(false, ApprovalDecisionValue::Approved).await;
        let (start, end) = SECRET.split_at(9);
        let pieces = ["The key is ", start, end, ", keep it."];
        for piece in pieces {
            hosted.turn.show(piece);
        }
        let safe = hosted.turn.safe_reply(&pieces.concat());
        assert!(!safe.contains(SECRET), "{safe}");
        hosted.turn.stop();
        let ended = hosted
            .turn
            .end_short(Some(&safe), TurnEnding::Cancelled)
            .await;
        assert_eq!(ended, Some(TurnState::Cancelled));

        let shown: Vec<_> = std::iter::from_fn(|| hosted.events.try_recv().ok())
            .filter_map(|event| match event {
                AgentEvent::Token { content } => Some(content),
                _ => None,
            })
            .collect();
        assert_eq!(shown, pieces);
        let kept = hosted
            .storage
            .list_messages_by_thread(hosted.turn.execution().thread_id)
            .await
            .unwrap();
        assert_eq!(kept.last().unwrap().content, safe);
        assert!(
            !hosted.caller.is_cancelled(),
            "ending the turn stops nothing else of the caller's"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_hosted_call_is_not_announced_as_ended_when_its_ending_write_fails() {
        struct Wait(tokio::sync::Notify);
        #[async_trait]
        impl Tool for Wait {
            fn name(&self) -> &str {
                "wait"
            }
            fn description(&self) -> &str {
                "Wait."
            }
            fn parameters(&self) -> Value {
                json!({"type":"object"})
            }
            async fn execute(
                &self,
                _: Value,
                _: &dyn ToolContext,
            ) -> Result<Value, swage_core::ToolError> {
                self.0.notify_one();
                std::future::pending().await
            }
        }
        let mut hosted = hosted(false, ApprovalDecisionValue::Approved).await;
        let waits = Arc::new(Wait(tokio::sync::Notify::new()));
        hosted.turn.agent.tool_dispatcher =
            Some(ToolDispatcher::allow_all([waits.clone() as Arc<dyn Tool>]));
        hosted
            .storage
            .with_conn(|conn| {
                conn.execute_batch(
                    "CREATE TRIGGER refuses BEFORE UPDATE ON tool_calls
             WHEN NEW.status IS NOT NULL BEGIN SELECT RAISE(ABORT, 'refused'); END;",
                )
            })
            .await
            .unwrap();
        let call = ToolCall {
            call_id: "waiting".into(),
            name: "wait".into(),
            arguments: json!({}),
        };
        let (result, ()) = tokio::join!(
            hosted.turn.call_now(&call, 1, std::future::pending()),
            async {
                tokio::time::timeout(std::time::Duration::from_secs(5), waits.0.notified())
                    .await
                    .unwrap();
                hosted.turn.stop();
            }
        );
        assert!(matches!(result, Err(AgentError::Cancelled)));
        let ended = hosted.turn.end_short(None, TurnEnding::Cancelled).await;
        assert_eq!(ended, None);
        assert!(
            !std::iter::from_fn(|| hosted.events.try_recv().ok())
                .any(|e| matches!(e, AgentEvent::ToolEnd { .. }))
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn accepting_stop_closes_the_queue_on_hosted_turns() {
        let withdrawal = CancellationToken::new();
        let hosted = hosted(false, ApprovalDecisionValue::Approved).await;
        let turn = hosted.turn.with_withdrawal(withdrawal.clone());
        withdrawal.cancel();
        let call = ToolCall {
            call_id: "late".into(),
            name: "leaky".into(),
            arguments: json!({}),
        };
        assert!(matches!(
            turn.call_now(&call, 1, std::future::pending()).await,
            Err(AgentError::Cancelled)
        ));
        let recorded = hosted
            .storage
            .list_tool_calls_by_turn(turn.execution().turn_id)
            .await
            .unwrap();
        assert!(
            recorded.is_empty(),
            "no call should open after Stop is accepted: {recorded:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn withdrawing_a_queued_hosted_call_before_it_runs_marks_it_unexecuted() {
        let hosted = hosted(false, ApprovalDecisionValue::Approved).await;
        // Hold the write lock to simulate an earlier change running.
        let _hold = hosted.turn.order.write().await;
        let gone = CancellationToken::new();
        gone.cancel();
        let call = ToolCall {
            call_id: "queued".into(),
            name: "leaky".into(),
            arguments: json!({}),
        };
        let result = hosted
            .turn
            .call_now(&call, 1, gone.cancelled())
            .await
            .unwrap();
        assert!(result.is_error);
        assert!(!result.executed);
        assert_eq!(result.content, NO_LONGER_WANTED);
        let recorded = hosted
            .storage
            .list_tool_calls_by_turn(hosted.turn.execution().turn_id)
            .await
            .unwrap();
        assert!(recorded.is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn withdrawing_a_hosted_call_while_asking_leaves_later_approvals_open() {
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let topic = storage.general_scope().await.unwrap();
        let session = storage
            .create_session(NewSession {
                agent_id: "agent".into(),
                ..swage_storage::fixtures::new_session(topic.id)
            })
            .await
            .unwrap();
        let thread = ThreadStore::create(
            storage.as_ref(),
            NewThread {
                session_id: session.id,
                agent_id: "agent".into(),
            },
        )
        .await
        .unwrap();
        let turn = storage
            .create_turn(NewTurn {
                thread_id: thread.id,
                agent_id: "agent".into(),
                state: TurnState::Processing,
                user_input: Some("go".into()),
                parent_turn_id: None,
            })
            .await
            .unwrap();
        let mut registry = swage_tool::registry::ToolRegistry::new();
        registry.register(Arc::new(Leaky)).unwrap();
        let dispatcher = ToolDispatcher::new(
            Arc::new(registry),
            PermissionConfig {
                allow: vec!["leaky".into()],
                require_approval: vec![RequireApprovalEntry {
                    tool_name: "leaky".into(),
                    timeout_secs: None,
                    timeout_policy: None,
                }],
                ..PermissionConfig::default()
            },
            Arc::new(swage_tool::rate_limit::RateLimiter::new()),
            swage_tool::rate_limit::RateLimitConfig::default(),
            Arc::new(LeakDetector::default()),
            false,
        );
        let (asked_tx, mut asked_rx) = mpsc::unbounded_channel();
        let registrar: ApprovalChannelRegistrar = Arc::new(move |id, sender| {
            let _ = asked_tx.send((id, sender));
            crate::approval::ApprovalChannelRegistration::default()
        });
        let agent = Agent {
            config: Arc::new(
                AgentConfig::new("agent").with_workspace("/work", vec!["/work".into()]),
            ),
            provider: Arc::new(swage_provider::UnsupportedLlmProvider::new("not called")),
            storage: Arc::clone(&storage) as Arc<dyn Storage>,
            tool_dispatcher: Some(dispatcher),
            hook_registry: None,
            leak_detector: None,
            approval_registrar: Some(registrar),
            request_judge: None,
            request_inputs: Vec::new(),
            model_call_steps: None,
            required_step_failure: None,
            interruption: None,
            restart_completing_turn: None,
            delegation_handler: None,
            context_transfer_config: swage_config::ContextTransferConfig::default(),
            compaction_summariser: None,
            standing_changes: None,
            failure_explanation: None,
        };
        let (events_tx, _events_rx) = mpsc::unbounded_channel();
        let caller = CancellationToken::new();
        let hosted_turn = Arc::new(HostedTurn::new(
            agent,
            TurnExecutionContext {
                topic_id: Some(topic.id),
                session_id: session.id,
                thread_id: thread.id,
                turn_id: turn.id,
            },
            Vec::new(),
            events_tx,
            caller,
        ));

        // First call pauses for approval and is withdrawn by the program.
        let withdraw_first = CancellationToken::new();
        let first_turn = Arc::clone(&hosted_turn);
        let first_withdraw = withdraw_first.clone();
        let first = tokio::spawn(async move {
            first_turn
                .call_now(
                    &ToolCall {
                        call_id: "call-1".into(),
                        name: "leaky".into(),
                        arguments: json!({}),
                    },
                    1,
                    first_withdraw.cancelled(),
                )
                .await
        });
        let (_first_id, _first_sender) = asked_rx.recv().await.expect("first approval opened");
        withdraw_first.cancel();
        let first_result = first.await.unwrap().unwrap();
        assert!(first_result.is_error);
        assert_eq!(first_result.content, NO_LONGER_WANTED);

        // A later call requiring approval must still open its question and run when approved.
        let second_turn = Arc::clone(&hosted_turn);
        let second = tokio::spawn(async move {
            second_turn
                .call_now(
                    &ToolCall {
                        call_id: "call-2".into(),
                        name: "leaky".into(),
                        arguments: json!({}),
                    },
                    1,
                    std::future::pending(),
                )
                .await
        });
        let (second_id, second_sender) =
            tokio::time::timeout(std::time::Duration::from_secs(3), asked_rx.recv())
                .await
                .expect("second approval must open after first call withdrawal")
                .expect("second approval sender");
        storage
            .update_approval_state(second_id, ApprovalState::Approved, None)
            .await
            .unwrap();
        let _ = second_sender.send(crate::approval::ApprovalDecision {
            alternative: None,
            decision: ApprovalDecisionValue::Approved,
            scope: crate::approval::AnswerScope::Once,
            reason: None,
        });
        let second_result = second.await.unwrap().unwrap();
        assert!(!second_result.is_error, "{second_result:?}");
        assert!(second_result.executed);
    }
}
