use std::sync::Arc;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::Instant;

use async_trait::async_trait;
use serde_json::Value;
use tokio::sync::mpsc;
use uuid::Uuid;

use swage_core::extract_tool_result_metadata;
use swage_protocol::client::conversation::ToolInvocation;
use swage_protocol::client::question::QuestionSubject;
use swage_python::worker_protocol::WorkerToolError;
use swage_storage::model::NewToolCall;
use swage_storage::store::Storage;
use swage_tool::context::{
    CallProgress, NestedCallProgress, SerializableToolContext, ToolContext, serialise_tool_context,
};
use swage_tool::dispatch::ToolDispatcher;
use swage_tool::question::{AskQuestion, ToolQuestion};

use crate::tool_executor::GatewayToolContext;
use crate::websocket::ServerEvent;

pub struct NestedToolRuntime {
    dispatcher: Arc<ToolDispatcher>,
    ws_tx: mpsc::UnboundedSender<ServerEvent>,
    storage: Arc<dyn Storage>,
    turn_id: Uuid,
    parent_call_id: String,
    base_context: SerializableToolContext,
    /// The gateway the nested calls run in, so that the file tools see its
    /// private places (`tool::workspace::private_places`) as they do for the
    /// turn's own calls.
    app_state: Option<crate::state::AppState>,
    /// The question gate of the `python_execute` call running the program:
    /// a nested call that needs an answer asks through it, as the model's
    /// own call would. Absent where nobody can be asked.
    questions: Option<Arc<dyn AskQuestion>>,
    /// What the turn may use, the limits its work came with among it: a
    /// nested call is held to them as the turn's own call is.
    access: Option<Arc<crate::turn::TurnAccess>>,
    /// Where the call running the nested calls reports what it has done:
    /// each nested call registers under it, so the caller's settler waits
    /// for a cut-short nested call to settle with what it had done.
    progress: Option<CallProgress>,
    position_counter: AtomicI32,
    /// The stop of each nested call in flight, raised when the program is
    /// stopped while it waits on them (`NestedToolHost::stop_dispatch`).
    stops: NestedStops,
}

impl NestedToolRuntime {
    /// Run calls for the one `running` serves, which is `call_id` of
    /// `turn_id`: each as that call's turn would run it, asking through it
    /// and reporting under it.
    pub(crate) fn for_call(
        running: &GatewayToolContext,
        dispatcher: Arc<ToolDispatcher>,
        turn_id: Uuid,
        call_id: String,
    ) -> Self {
        Self {
            app_state: running.app_state().cloned(),
            questions: running.questions(),
            access: running.access().cloned(),
            progress: running.call_progress().cloned(),
            ..Self::new(
                dispatcher,
                running.ws_tx().clone(),
                Arc::clone(running.storage()),
                turn_id,
                call_id,
                serialise_tool_context(running),
            )
        }
    }

    pub fn new(
        dispatcher: Arc<ToolDispatcher>,
        ws_tx: mpsc::UnboundedSender<ServerEvent>,
        storage: Arc<dyn Storage>,
        turn_id: Uuid,
        parent_call_id: String,
        base_context: SerializableToolContext,
    ) -> Self {
        Self {
            dispatcher,
            ws_tx,
            storage,
            turn_id,
            parent_call_id,
            base_context,
            app_state: None,
            questions: None,
            access: None,
            progress: None,
            position_counter: AtomicI32::new(0),
            stops: NestedStops::default(),
        }
    }

    /// Ask the nested calls' questions through the running call's gate.
    #[cfg(test)]
    pub fn with_questions(mut self, questions: Option<Arc<dyn AskQuestion>>) -> Self {
        self.questions = questions;
        self
    }

    /// Register each nested call under `progress`, the running call's.
    #[cfg(test)]
    pub fn with_call_progress(mut self, progress: Option<CallProgress>) -> Self {
        self.progress = progress;
        self
    }

    /// Run the nested calls in this gateway.
    #[cfg(test)]
    pub fn with_app_state(mut self, app_state: Option<crate::state::AppState>) -> Self {
        self.app_state = app_state;
        self
    }
}

/// Both Python hosts open a record of their own, before dispatch.
pub(crate) fn nested_call(
    dispatcher: &ToolDispatcher,
    name: &str,
    arguments: Value,
) -> Result<ToolInvocation, WorkerToolError> {
    let target = dispatcher
        .registry()
        .resolve_call(name, &arguments)
        .map_err(|error| WorkerToolError {
            message: error.to_string(),
            result: None,
        })?;
    Ok(target.unwrap_or_else(|| ToolInvocation {
        tool: name.into(),
        arguments,
    }))
}

#[async_trait]
impl swage_python::NestedToolHost for NestedToolRuntime {
    fn stop_dispatch(&self, answer_by: tokio::time::Instant) {
        self.stops.stop_all(answer_by);
    }

    async fn dispatch_tool(
        &self,
        tool_name: &str,
        arguments: Value,
    ) -> Result<Value, WorkerToolError> {
        let call = self.resolve(tool_name, arguments)?;
        self.dispatch_resolved(call).await
    }
}

impl NestedToolRuntime {
    pub(crate) fn resolve(
        &self,
        name: &str,
        arguments: Value,
    ) -> Result<ToolInvocation, WorkerToolError> {
        nested_call(&self.dispatcher, name, arguments)
    }

    pub(crate) async fn dispatch_resolved(
        &self,
        call: ToolInvocation,
    ) -> Result<Value, WorkerToolError> {
        let tool_name = call.tool.as_str();
        let arguments = call.arguments;
        let call_id = Uuid::new_v4().to_string();
        let position = self.position_counter.fetch_add(1, Ordering::Relaxed);
        let start = Instant::now();

        let display_summary = self.dispatcher.display_summary(tool_name, &arguments);
        let _ = self.ws_tx.send(ServerEvent::ToolStart {
            call_id: call_id.clone(),
            tool: tool_name.to_string(),
            arguments: arguments.clone(),
            parent_call_id: Some(self.parent_call_id.clone()),
            summary: display_summary.clone(),
            began_ms_ago: None,
        });

        let new_call = NewToolCall {
            execution: None,
            turn_id: self.turn_id,
            agent_id: "gateway".to_string(),
            call_id: call_id.clone(),
            tool: tool_name.to_string(),
            arguments: serde_json::to_string(&arguments).unwrap_or_default(),
            result: None,
            model_result: None,
            status: None,
            duration_ms: None,
            truncated: false,
            total_bytes: None,
            provider_round: 0,
            position,
            parent_call_id: Some(self.parent_call_id.clone()),
            display_summary,
        };
        // Settles the record if the call is cut short before it returns.
        let cut_short = CutShortNestedCall {
            progress: self
                .progress
                .clone()
                .unwrap_or_default()
                .nested_call(tool_name),
            dispatcher: Arc::clone(&self.dispatcher),
            storage: Arc::clone(&self.storage),
            ws_tx: self.ws_tx.clone(),
            turn_interruption: self
                .app_state
                .as_ref()
                .map(|state| Arc::clone(&state.turn_interruption)),
            record_writes: self
                .app_state
                .as_ref()
                .map(|state| state.record_writes.clone()),
            // Set once the record exists.
            record_id: Uuid::nil(),
            turn_id: self.turn_id,
            call_id: call_id.clone(),
            tool_name: tool_name.to_owned(),
            parent_call_id: self.parent_call_id.clone(),
        };
        // The call's own stop, raised when the program is stopped while it
        // waits on this call, so the call answers with what it had done. A
        // program stopped before the call could start runs none of it, and
        // one stopped while the record is being created says so too.
        let stop = swage_tool::call_stop::CallStop::default();
        cut_short.progress.raised_as(&call_id);
        cut_short.progress.stops_with(&stop);
        // The record's creation runs to its end even where this call is
        // dropped while it waits: a record created then is settled as cut
        // short, so no call is left started with no end.
        let creating = CreatingNestedRecord {
            creating: Some(tokio::spawn({
                let storage = Arc::clone(&self.storage);
                async move { storage.create_tool_call(new_call).await }
            })),
            call: Some(cut_short),
        };
        let (created, mut cut_short) = creating.created().await;
        let record = match created {
            Ok(record) => record,
            Err(error) => {
                // No row was written, so there is nothing to settle; the call is
                // still finished for the client's sake (its ToolEnd), and the
                // refused dispatch is the loud response the contract asks of a
                // constitutive write (record_durability.rs, class 1).
                let failure = error.to_string();
                let _ = self.ws_tx.send(ServerEvent::ToolEnd {
                    admitted_as: None,
                    execution: Some(swage_protocol::client::conversation::ToolExecution::refused()),
                    call_id: call_id.clone(),
                    tool: tool_name.to_string(),
                    result: Value::String(failure.clone()),
                    status: "error".to_string(),
                    duration_ms: 0,
                    truncated: false,
                    total_bytes: None,
                    parent_call_id: Some(self.parent_call_id.clone()),
                });
                return Err(WorkerToolError {
                    message: failure,
                    result: None,
                });
            }
        };

        let ctx = SerializableToolContext {
            call_id: Some(call_id.clone()),
            tool_call_record_id: Some(record.id),
            turn_id: Some(self.turn_id),
            // The result goes to the program, which is sent no images.
            result_images_carried: None,
            ..self.base_context.clone()
        };
        let agent_id = ctx.agent_id().to_owned();
        cut_short.record_id = record.id;
        let cut_short = cut_short.arm();

        // The nested call is raised under its own ID, so it has an admission
        // of its own (`swage_tool::admission`), written onto its record at
        // the handover and read when it is settled. Its
        // native file changes are checked against the gateway's attachments
        // once the dispatcher's hook has had the call: by the file tool
        // itself where it runs on the gateway, and by the gateway's
        // execution strategy before it runs anywhere else.
        let admission = swage_agent::context::recorded_admission(
            Arc::clone(&self.storage),
            record.id,
            tool_name,
            &arguments,
        );
        let reports = cut_short.progress().each_report(|mut message| {
            self.storage.registered_secret_values().mask(&mut message);
            let _ = self.ws_tx.send(ServerEvent::ToolProgress {
                call_id: call_id.clone(),
                message: self.dispatcher.scan_output_text(&message),
                parent_call_id: Some(self.parent_call_id.clone()),
            });
        });
        let run = self.stops.run(
            &stop,
            self.dispatch_reviewed(
                &ctx,
                tool_name,
                arguments.clone(),
                &agent_id,
                &admission,
                cut_short.progress(),
                &stop,
            ),
        );
        let run = tokio::select! {
            biased;
            run = run => run,
            never = reports => match never {},
        };
        let dispatched = match run {
            NestedRun::Ran(dispatched) => dispatched,
            // Dropped where it was; the armed record settles it as cut
            // short, with what it had reported doing.
            NestedRun::CutOff => {
                return Err(WorkerToolError {
                    message: format!(
                        "'{tool_name}' did not finish: the program running it was stopped"
                    ),
                    result: None,
                });
            }
            NestedRun::NotRun => Ok(swage_tool::output::ToolOutput {
                execution: swage_protocol::client::conversation::ToolExecution::cancelled(false),
                result: Value::String(
                    "Not run: the program running this call was stopped before it started."
                        .to_owned(),
                ),
                cost: None,
                duration: std::time::Duration::ZERO,
                raw: None,
            }),
        };
        let duration_ms = start.elapsed().as_millis() as u64;
        let execution = match &dispatched {
            Ok(output) => output.execution,
            Err(error) => error.execution(),
        };
        let admitted_as = admission
            .admitted_as(tool_name, &arguments, &execution)
            .map(|invocation| {
                swage_tool::admission::masked(invocation, &self.storage.registered_secret_values())
            });
        // The call has answered; its settlement runs to its end even where
        // the program's host drops this call while it is written, so the
        // record keeps what the call answered, not a cut-short account.
        let settling = self.records().settle(
            NestedAnswer {
                dispatched,
                record_id: record.id,
                call_id,
                tool_name: tool_name.to_owned(),
                duration_ms,
                admitted_as,
            },
            cut_short,
        );
        let settled = match self.app_state.as_ref() {
            Some(state) => state.record_writes.spawn(settling),
            None => tokio::spawn(settling),
        };
        settled.await.unwrap_or_else(|error| {
            Err(WorkerToolError {
                message: format!("tool '{tool_name}' ran but its settlement failed: {error}"),
                result: None,
            })
        })
    }
}

/// A nested call as it answered, to settle on its record.
struct NestedAnswer {
    dispatched: Result<swage_tool::output::ToolOutput, swage_core::ToolError>,
    record_id: Uuid,
    call_id: String,
    tool_name: String,
    duration_ms: u64,
    admitted_as: Option<swage_protocol::client::conversation::ToolInvocation>,
}

/// Where a program's nested calls are recorded and announced.
struct NestedRecords {
    storage: Arc<dyn Storage>,
    ws_tx: mpsc::UnboundedSender<ServerEvent>,
    turn_id: Uuid,
    parent_call_id: String,
    turn_interruption: Option<Arc<std::sync::OnceLock<String>>>,
}

impl NestedRecords {
    async fn call_status(
        &self,
        execution: &swage_protocol::client::conversation::ToolExecution,
        error: Option<&swage_core::ToolError>,
    ) -> &'static str {
        use swage_protocol::client::conversation::ToolOutcome;

        if let Some(decided) = error.and_then(swage_agent::agent::decided_status) {
            return decided;
        }
        match execution.outcome {
            ToolOutcome::Succeeded => "success",
            ToolOutcome::Cancelled => {
                stopped_call_settlement(
                    self.storage.as_ref(),
                    self.turn_id,
                    self.turn_interruption.as_deref(),
                )
                .await
                .1
            }
            _ => "error",
        }
    }

    /// Settle the call's row and tell the client it ended. The settlement's
    /// failure is returned, never dropped: the caller decides what a call
    /// with no recorded outcome means to the model.
    async fn finish_tool_call(
        &self,
        record_id: Uuid,
        call_id: &str,
        tool_name: &str,
        result: &Value,
        status: &str,
        duration_ms: u64,
        execution: swage_protocol::client::conversation::ToolExecution,
        admitted_as: Option<swage_protocol::client::conversation::ToolInvocation>,
    ) -> Result<(), swage_core::StorageError> {
        let mut result_text = serde_json::to_string(result).unwrap_or_else(|_| result.to_string());
        // History can replay this result to the provider. Mask and scan it
        // before compaction, as the ordinary agent call path does, so the
        // shortened preview never ends inside a registered value.
        self.storage
            .registered_secret_values()
            .mask(&mut result_text);
        let safe_result = super::redact_credential_patterns(&result_text);
        let model_result = swage_core::compact_tool_result_for_model_with_reference(
            &safe_result,
            status != "success",
            swage_core::tool_result_reference(&self.turn_id.to_string(), call_id, Some(record_id)),
        );
        let metadata = extract_tool_result_metadata(result);
        let event_total_bytes = metadata
            .total_bytes
            .and_then(|total| u64::try_from(total).ok());
        let settled = self
            .storage
            .update_tool_call_result(
                record_id,
                &result_text,
                &model_result,
                status,
                duration_ms as i64,
                metadata.truncated,
                metadata.total_bytes,
                Some(execution),
                admitted_as.clone(),
            )
            .await;
        // The turn ended without waiting for this, and shows the call's end
        // as its ending settled it.
        if matches!(settled, Ok(false)) {
            return Ok(());
        }

        let _ = self.ws_tx.send(ServerEvent::ToolEnd {
            admitted_as,
            execution: Some(execution),
            call_id: call_id.to_string(),
            tool: tool_name.to_string(),
            result: result.clone(),
            status: status.to_string(),
            duration_ms,
            truncated: metadata.truncated,
            total_bytes: event_total_bytes,
            parent_call_id: Some(self.parent_call_id.clone()),
        });
        settled.map(|_| ())
    }

    /// Settle an answered call with its own outcome, and say what the
    /// program is given back.
    ///
    /// The settlement is the second half of a constitutive record
    /// (record_durability.rs, class 1): a call whose outcome could not be
    /// written did not auditably happen, so the caller is told so rather
    /// than handed a result the trail will never show. `cut_short` stays
    /// armed until the call's own settlement is written, so a failure
    /// before then still leaves the call with an end.
    async fn settle(
        self,
        answer: NestedAnswer,
        cut_short: ArmedNestedCall,
    ) -> Result<Value, WorkerToolError> {
        let NestedAnswer {
            dispatched,
            record_id,
            call_id,
            tool_name,
            duration_ms,
            admitted_as,
        } = answer;
        // A call that answered a stop with what it had done was cut short
        // too, so its reports still tell its caller how far it got.
        let cancelled = match &dispatched {
            Ok(output) => output.execution,
            Err(error) => error.execution(),
        }
        .outcome
            == swage_protocol::client::conversation::ToolOutcome::Cancelled;
        let answered = match dispatched {
            Ok(output) => {
                let status = self.call_status(&output.execution, None).await;
                if let Err(error) = self
                    .finish_tool_call(
                        record_id,
                        &call_id,
                        &tool_name,
                        &output.result,
                        status,
                        duration_ms,
                        output.execution,
                        admitted_as,
                    )
                    .await
                {
                    return Err(WorkerToolError {
                        message: format!(
                            "tool '{tool_name}' ran but its record could not be settled: {error}"
                        ),
                        result: None,
                    });
                }
                if output.execution.outcome
                    == swage_protocol::client::conversation::ToolOutcome::Succeeded
                {
                    Ok(output.result)
                } else {
                    Err(WorkerToolError {
                        message: output.result.to_string(),
                        result: Some(output.result),
                    })
                }
            }
            Err(error) => {
                let failure = Value::String(error.to_string());
                let status = self.call_status(&error.execution(), Some(&error)).await;
                // A no the program passes on reaches the model as its output.
                let no = status == "rejected"
                    || matches!(error.cause(), swage_core::ToolError::DeclinedEarlier { .. });
                let told = if no {
                    swage_agent::agent::format_tool_error_for_model(&error)
                } else {
                    error.to_string()
                };
                let message = match self
                    .finish_tool_call(
                        record_id,
                        &call_id,
                        &tool_name,
                        &failure,
                        status,
                        duration_ms,
                        error.execution(),
                        admitted_as,
                    )
                    .await
                {
                    Ok(()) => told,
                    Err(settlement) => {
                        format!("{told}; and the call's record could not be settled: {settlement}")
                    }
                };
                Err(WorkerToolError {
                    message,
                    result: None,
                })
            }
        };
        // Settled with its own outcome, or refused for the record that could
        // not be written; the registration is held until here.
        let settled = cut_short.disarm();
        if !cancelled {
            settled.finished();
        }
        answered
    }
}

/// Whether a running program has been stopped, and by when its result is
/// due, for the calls it makes: a call started after the stop runs none of
/// it, and one in flight is stopped where it is.
#[derive(Default)]
pub(crate) struct NestedStops(tokio::sync::watch::Sender<Option<tokio::time::Instant>>);

/// How a call the program made ended, as its program's stop left it.
pub(crate) enum NestedRun<T> {
    /// The call returned, on its own or answering the stop.
    Ran(T),
    /// The program was stopped before the call started; none of it ran.
    NotRun,
    /// The program was stopped, and the call answered nothing in time:
    /// nothing attended its stop, or the answer was not due before the
    /// program's own. It was dropped where it was.
    CutOff,
}

impl NestedStops {
    /// The program is stopped, to answer by `answer_by`.
    pub(crate) fn stop_all(&self, answer_by: tokio::time::Instant) {
        self.0.send_if_modified(|stopped_by| {
            let first = stopped_by.is_none();
            stopped_by.get_or_insert(answer_by);
            first
        });
    }

    /// Run `dispatch`, the call whose stop is `stop`, unless or until the
    /// program is stopped. Then the call's stop is raised, and the call is
    /// waited for only where something attends the stop, and only until
    /// the answer is due; it is not polled after that.
    pub(crate) async fn run<T>(
        &self,
        stop: &swage_tool::call_stop::CallStop,
        dispatch: impl std::future::Future<Output = T>,
    ) -> NestedRun<T> {
        let mut stopped = self.0.subscribe();
        if stopped.borrow_and_update().is_some() {
            return NestedRun::NotRun;
        }
        tokio::pin!(dispatch);
        // The stop is looked at first: a call is never polled on past a
        // stop it has not been asked about, even where what it waited on
        // became ready together with the stop.
        let by = tokio::select! {
            biased;
            stopped_by = stopped.wait_for(Option::is_some) => match stopped_by {
                Ok(by) => by.expect("waited for a stop"),
                // The program's host is gone, and the call with it.
                Err(_) => return NestedRun::CutOff,
            },
            ran = &mut dispatch => return NestedRun::Ran(ran),
        };
        let Some(answer_by) = stop.raise_by(by) else {
            return NestedRun::CutOff;
        };
        let answer = std::future::poll_fn(|cx| {
            if tokio::time::Instant::now() >= answer_by {
                std::task::Poll::Ready(None)
            } else {
                dispatch.as_mut().poll(cx).map(Some)
            }
        });
        match tokio::time::timeout_at(answer_by, answer).await {
            Ok(Some(ran)) => NestedRun::Ran(ran),
            _ => NestedRun::CutOff,
        }
    }
}

/// A nested call's record while it is being created, settled as cut short
/// where the call is dropped before creation finishes.
struct CreatingNestedRecord {
    creating: Option<
        tokio::task::JoinHandle<
            Result<swage_storage::model::ToolCallRecord, swage_core::StorageError>,
        >,
    >,
    call: Option<CutShortNestedCall>,
}

impl CreatingNestedRecord {
    async fn created(
        mut self,
    ) -> (
        Result<swage_storage::model::ToolCallRecord, swage_core::StorageError>,
        CutShortNestedCall,
    ) {
        let created = match self.creating.as_mut().expect("held until created").await {
            Ok(created) => created,
            Err(error) => Err(swage_core::StorageError::Io(std::io::Error::other(error))),
        };
        self.creating = None;
        (created, self.call.take().expect("held until created"))
    }
}

impl Drop for CreatingNestedRecord {
    fn drop(&mut self) {
        let (Some(creating), Some(mut call)) = (self.creating.take(), self.call.take()) else {
            return;
        };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let writes = call.record_writes.clone();
        let settle = async move {
            if let Ok(Ok(record)) = creating.await {
                call.record_id = record.id;
                call.settle().await;
            }
        };
        match writes {
            Some(writes) => std::mem::drop(writes.spawn_on(settle, &runtime)),
            None => std::mem::drop(runtime.spawn(settle)),
        }
    }
}

/// Run one tool call that host-side code — a Python program, a plugin —
/// makes on the session's behalf, through `dispatcher` under `ctx`: the
/// native file-write check the turn's own calls meet first, then the
/// dispatcher's gates, and a location the person has already allowed with
/// the access asked is reached as the turn's own gate reaches it. Recording
/// the call is the caller's.
pub(crate) async fn dispatch_on_behalf(
    dispatcher: &ToolDispatcher,
    tool_name: &str,
    arguments: Value,
    ctx: &GatewayToolContext,
) -> Result<swage_tool::output::ToolOutput, swage_core::ToolError> {
    dispatch_on_behalf_with(dispatcher, tool_name, arguments, ctx, false).await
}

/// As [`dispatch_on_behalf`], for a call whose tool the person has already
/// approved: the dispatcher's permission gate is passed, and every other
/// check, the location gate included, still applies.
pub(crate) async fn dispatch_approved_on_behalf(
    dispatcher: &ToolDispatcher,
    tool_name: &str,
    arguments: Value,
    ctx: &GatewayToolContext,
) -> Result<swage_tool::output::ToolOutput, swage_core::ToolError> {
    dispatch_on_behalf_with(dispatcher, tool_name, arguments, ctx, true).await
}

async fn dispatch_on_behalf_with(
    dispatcher: &ToolDispatcher,
    tool_name: &str,
    arguments: Value,
    ctx: &GatewayToolContext,
    approved: bool,
) -> Result<swage_tool::output::ToolOutput, swage_core::ToolError> {
    let agent_id = ctx.agent_id();
    let dispatch = |arguments: Value, ctx: GatewayToolContext| async move {
        if approved {
            dispatcher
                .dispatch_approved(tool_name, arguments, &ctx, agent_id)
                .await
        } else {
            dispatcher
                .dispatch(tool_name, arguments, &ctx, agent_id)
                .await
        }
    };

    match crate::tool::workspace::require_native_file_write_access(
        tool_name, &arguments, ctx, false,
    )
    .await
    {
        Ok(()) => {
            match dispatch(arguments.clone(), ctx.clone()).await {
                // A location the person has already allowed, with the
                // access the call asks for, is reached as the turn's own
                // gate reaches it: this call runs with it granted.
                Err(swage_core::ToolError::RequiresLocationApproval { request }) => {
                    let root = match (ctx.app_state(), Uuid::parse_str(ctx.session_id())) {
                        (Some(state), Ok(session_id)) => {
                            crate::question::remembered_location_root(
                                state,
                                session_id,
                                ctx.answer_place(session_id).as_ref(),
                                std::path::Path::new(&request.path),
                                request.access,
                                request.within_private.as_deref().map(std::path::Path::new),
                                ctx.handed_on(),
                            )
                            .await
                        }
                        _ => None,
                    };
                    if let Some(root) = root {
                        dispatch(arguments, ctx.clone().with_allowed_path(root)).await
                    } else {
                        Err(swage_core::ToolError::RequiresLocationApproval { request })
                    }
                }
                other => other,
            }
        }
        Err(error) => Err(error),
    }
}

/// The status a call stopped part-way is settled with, as its turn's
/// ending gives it, and the result text a call cut off with nothing to say
/// is given.
async fn stopped_call_settlement(
    storage: &dyn Storage,
    turn_id: Uuid,
    turn_interruption: Option<&std::sync::OnceLock<String>>,
) -> (&'static str, &'static str) {
    use swage_storage::store::started_call_settlement;
    match storage.get_turn(turn_id).await {
        Ok(Some(turn)) if turn.state.is_terminal() => started_call_settlement(&turn.state),
        _ if turn_interruption.and_then(|reason| reason.get()).is_some() => {
            started_call_settlement(&swage_storage::TurnState::Interrupted)
        }
        _ => started_call_settlement(&swage_storage::TurnState::Cancelled),
    }
}

impl NestedToolRuntime {
    /// Where the program's calls are recorded, for a settlement that runs
    /// on its own.
    fn records(&self) -> NestedRecords {
        NestedRecords {
            storage: Arc::clone(&self.storage),
            ws_tx: self.ws_tx.clone(),
            turn_id: self.turn_id,
            parent_call_id: self.parent_call_id.clone(),
            turn_interruption: self
                .app_state
                .as_ref()
                .map(|state| Arc::clone(&state.turn_interruption)),
        }
    }

    /// The status a nested call that returned is settled with: a call
    /// stopped part-way takes the status of a stopped call, as one cut off
    /// does, so its record and its event say one thing.
    fn gateway_context(
        &self,
        ctx: &SerializableToolContext,
    ) -> crate::tool_executor::GatewayToolContext {
        let mut nested = GatewayToolContext::new(ctx, self.ws_tx.clone(), self.storage.clone())
            .with_app_state(self.app_state.clone())
            .with_questions(self.questions.clone())
            .on_session_behalf(Arc::clone(&self.dispatcher));
        nested.access = self.access.clone();
        nested
    }

    /// Run a nested call through the turn's gates, settling each question it
    /// raises as the model's own call would: a review the session already
    /// answered passes, and otherwise the person is asked through the
    /// running call; a location the session has answered for, or that its
    /// preset allows unanswered, is reached, and otherwise asked about. A
    /// question nobody can answer, or a refusal, ends the call as refused:
    /// it ran nothing, so it records no invocation handed over.
    ///
    /// What the call is handed to execution as is written onto its record
    /// at the handover, by its admission, so a Stop that drops the call still
    /// leaves its record saying what it ran as; while the call waits on a
    /// location question, having done nothing, the record holds none.
    ///
    /// The dispatcher's hook sees the call once, on its first dispatch.
    /// Every question after that is about the call as the hook left it —
    /// the call a gate paused, or the one handed to execution that then
    /// asked for a location — and that call is what runs again, past the
    /// hook and the permission gate it has already met.
    async fn dispatch_reviewed(
        &self,
        ctx: &SerializableToolContext,
        tool_name: &str,
        arguments: Value,
        agent_id: &str,
        admission: &swage_tool::admission::Admission,
        progress: &CallProgress,
        stop: &swage_tool::call_stop::CallStop,
    ) -> Result<swage_tool::output::ToolOutput, swage_core::ToolError> {
        let mut reached = ctx.clone();
        let mut opened: Vec<std::path::PathBuf> = Vec::new();
        let mut action = (tool_name.to_owned(), arguments);
        let mut reviewed = false;
        loop {
            let gateway_ctx = self
                .gateway_context(&reached)
                .with_call_admission(admission.clone())
                .with_call_progress(progress.clone())
                .with_call_stop(stop.clone());
            let (tool_name, arguments) = (action.0.as_str(), &action.1);
            let result = if reviewed {
                self.dispatcher
                    .dispatch_approved(tool_name, arguments.clone(), &gateway_ctx, agent_id)
                    .await
            } else {
                self.dispatcher
                    .dispatch(tool_name, arguments.clone(), &gateway_ctx, agent_id)
                    .await
            };
            match result {
                Err(swage_core::ToolError::RequiresApproval { call }) if !reviewed => {
                    // The dispatcher's subject for the paused call: its
                    // action too, where the tool is asked about by action.
                    let swage_core::PausedCall {
                        name: gated_name,
                        arguments: gated_arguments,
                        subject,
                        timeout_secs,
                        timeout_policy,
                        ..
                    } = *call;
                    let each_time =
                        self.dispatcher
                            .asks_each_time(&subject, &gated_name, &gated_arguments);
                    if each_time || !self.answered(&gateway_ctx, &subject).await {
                        let prompt = self
                            .dispatcher
                            .approval_prompt(
                                &gated_name,
                                Some("nested tool call"),
                                &gated_arguments,
                                &gateway_ctx,
                            )
                            .await;
                        let context = self
                            .dispatcher
                            .question_context(&gated_name, &gated_arguments, None, &gateway_ctx)
                            .await;
                        let context =
                            swage_storage::model::with_tool_call_id(context, gateway_ctx.call_id());
                        let login_marks = self
                            .ask(
                                &gateway_ctx,
                                ToolQuestion {
                                    subject,
                                    tool_name: gated_name.clone(),
                                    arguments: gated_arguments.clone(),
                                    prompt,
                                    context,
                                    timeout_secs,
                                    timeout_policy,
                                    hook_name: None,
                                    under_way: None,
                                    gone: None,
                                },
                            )
                            .await
                            .map_err(swage_core::ToolError::before_execution)?;
                        admission.allow(login_marks);
                    }
                    action = (gated_name, gated_arguments);
                    reviewed = true;
                }
                // A location an answer here already opened and still refused
                // is not asked about again; a private place inside a granted
                // one is, like any other.
                Err(swage_core::ToolError::RequiresLocationApproval { request })
                    if !opened.iter().any(|root| {
                        use std::path::Path;
                        swage_tool::filesystem_authority::FilesystemAuthority::root_covers(
                            root,
                            Path::new(&request.path),
                            request.within_private.as_deref().map(Path::new),
                        )
                    }) =>
                {
                    let swage_core::LocationRequest {
                        path,
                        access,
                        holds,
                        within_private,
                        timeout_secs,
                        timeout_policy,
                        ..
                    } = request.as_ref().clone();
                    let refusal = swage_core::ToolError::RequiresLocationApproval { request };
                    // The location was asked for from inside execution, so
                    // the call has met the hook and every gate as the
                    // invocation handed over.
                    if let Some(admitted) = admission.admitted() {
                        action = (admitted.tool, admitted.arguments);
                    }
                    reviewed = true;
                    // It came back from execution having done nothing, and
                    // waits on the location: a Stop now settles a call that
                    // did not run, so its record holds no handover until it
                    // is handed over again.
                    stop.report_execution(swage_tool::call_stop::CutOff::NotStarted.execution());
                    admission.withdraw().await;
                    let root = self
                        .reach_location(
                            ctx,
                            &gateway_ctx,
                            &action.0,
                            &action.1,
                            &path,
                            access,
                            holds,
                            within_private,
                            (timeout_secs, timeout_policy),
                        )
                        .await
                        // The tool asked before it did any of its work, so a
                        // question refused or left unanswered ran nothing.
                        .map_err(swage_core::ToolError::before_execution)?;
                    match root {
                        Some(root) => {
                            opened.push(root.clone());
                            reached.allowed_paths.push(root);
                        }
                        None => return Err(refusal),
                    }
                }
                other => return other,
            }
        }
    }

    /// Put a question about a nested call to the person through the running
    /// call, recorded where a turn says what it may use. A no names what they
    /// were asked, with any stored secret masked.
    async fn ask(
        &self,
        ctx: &crate::tool_executor::GatewayToolContext,
        question: ToolQuestion,
    ) -> Result<Option<u32>, swage_core::ToolError> {
        let nested = match &question.subject {
            QuestionSubject::ToolCall { tool, .. } | QuestionSubject::ToolVersion { tool, .. } => {
                Some(tool.clone())
            }
            _ => None,
        };
        let answer = match &ctx.access {
            Some(access) => access.ask_about_call(question, ctx).await,
            None => (ctx as &dyn ToolContext)
                .ask_with_marks(question)
                .await
                .map(|(_, marks)| marks),
        };
        answer.map_err(|mut error| {
            if let swage_core::ToolError::Declined { told, .. } = &mut error {
                if let Some(tool) = nested {
                    *told = format!(
                        "The person was asked whether this call may run `{tool}` and said no"
                    );
                }
                self.storage.registered_secret_values().mask(told);
            }
            error
        })
    }

    /// Whether an answer the session keeps covers `subject`.
    async fn answered(
        &self,
        ctx: &crate::tool_executor::GatewayToolContext,
        subject: &QuestionSubject,
    ) -> bool {
        match (&self.app_state, Uuid::parse_str(ctx.session_id())) {
            (Some(state), Ok(session_id)) => crate::question::SessionAnswers::load_for(
                state,
                Some(session_id),
                ctx.answer_place(session_id).as_ref(),
            )
            .await
            .within(ctx.handed_on())
            .cover(subject),
            _ => false,
        }
    }

    /// The root through which a nested call reaches `path`: an answer the
    /// session already gave; the location itself where the preset allows
    /// unanswered reach, recorded first; or the person's answer to the
    /// question, asked through the running call. `None` where the preset
    /// refuses the reach.
    #[allow(clippy::too_many_arguments)]
    async fn reach_location(
        &self,
        ctx: &SerializableToolContext,
        gateway_ctx: &crate::tool_executor::GatewayToolContext,
        tool_name: &str,
        arguments: &Value,
        path: &str,
        access: swage_protocol::client::question::LocationAccess,
        holds: Option<String>,
        within_private: Option<String>,
        (timeout_secs, timeout_policy): (Option<u64>, Option<swage_core::ApprovalTimeoutPolicy>),
    ) -> Result<Option<std::path::PathBuf>, swage_core::ToolError> {
        use swage_tool::session_policy::Reach;
        if let (Some(state), Ok(session_id)) = (&self.app_state, Uuid::parse_str(ctx.session_id()))
            && let Some(root) = crate::question::remembered_location_root(
                state,
                session_id,
                gateway_ctx.answer_place(session_id).as_ref(),
                std::path::Path::new(path),
                access,
                within_private.as_deref().map(std::path::Path::new),
                gateway_ctx.handed_on(),
            )
            .await
        {
            return Ok(Some(root));
        }
        let Some(policy) = self.dispatcher.call_policy() else {
            return Ok(None);
        };
        let subject = QuestionSubject::Location {
            path: path.to_string(),
            access,
        };
        match policy.session.unanswered((), subject, policy.attendance) {
            Reach::AllowAndRecord((), subject) => {
                let recorded = crate::question::record_unanswered_reach(
                    self.storage.as_ref(),
                    Uuid::parse_str(ctx.session_id()).ok(),
                    swage_protocol::client::question::QuestionOwner::Turn(self.turn_id),
                    (tool_name, Some(&self.parent_call_id)),
                    &subject,
                    policy.session.permission_choice(),
                )
                .await;
                Ok(recorded.then(|| std::path::PathBuf::from(path)))
            }
            Reach::Ask(subject) => {
                let prompt = match holds {
                    Some(holds) => {
                        format!("Approval required to {access} location: {path}\n\n{holds}")
                    }
                    None => format!("Approval required to {access} location: {path}"),
                };
                self.ask(
                    gateway_ctx,
                    ToolQuestion {
                        subject,
                        tool_name: tool_name.to_string(),
                        arguments: arguments.clone(),
                        prompt,
                        context: swage_storage::model::with_tool_call_id(
                            None,
                            gateway_ctx.call_id(),
                        ),
                        timeout_secs,
                        timeout_policy,
                        hook_name: None,
                        under_way: None,
                        gone: None,
                    },
                )
                .await?;
                Ok(Some(std::path::PathBuf::from(path)))
            }
            Reach::Granted(()) | Reach::Refuse(_) => Ok(None),
        }
    }
}

/// A nested call in flight. Dropped while armed — its caller cut short by
/// a Stop or a shutdown — it settles the call's record, if nothing else
/// has, with what the call had reported doing, tells the conversation, and
/// only then lets the caller's settler go on.
struct CutShortNestedCall {
    progress: NestedCallProgress,
    dispatcher: Arc<ToolDispatcher>,
    storage: Arc<dyn Storage>,
    ws_tx: mpsc::UnboundedSender<ServerEvent>,
    turn_interruption: Option<Arc<std::sync::OnceLock<String>>>,
    record_writes: Option<tokio_util::task::TaskTracker>,
    record_id: Uuid,
    turn_id: Uuid,
    call_id: String,
    tool_name: String,
    parent_call_id: String,
}

/// Holds a nested call's settlement until the call has returned.
struct ArmedNestedCall(Option<CutShortNestedCall>);

impl CutShortNestedCall {
    fn arm(self) -> ArmedNestedCall {
        ArmedNestedCall(Some(self))
    }
}

impl ArmedNestedCall {
    fn progress(&self) -> &CallProgress {
        self.0
            .as_ref()
            .expect("armed until disarmed")
            .progress
            .progress()
    }

    /// The call returned and settles itself; hand back its registration,
    /// to hold until it has.
    fn disarm(mut self) -> NestedCallProgress {
        self.0.take().expect("armed until disarmed").progress
    }
}

impl Drop for ArmedNestedCall {
    fn drop(&mut self) {
        let Some(call) = self.0.take() else {
            return;
        };
        // The turn's ending settles it, from what this registration tells.
        if call.progress.progress().nested_settles_with_turn() {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        // The registration moves into the write and is dropped after it,
        // so the caller's settler waits for the record and the event.
        if let Some(writes) = call.record_writes.clone() {
            std::mem::drop(writes.spawn_on(call.settle(), &runtime));
        } else {
            std::mem::drop(runtime.spawn(call.settle()));
        }
    }
}

impl CutShortNestedCall {
    async fn settle(self) {
        let mut record = match self.storage.get_tool_call(self.record_id).await {
            Ok(Some(record)) => record,
            Ok(None) => return,
            Err(error) => {
                tracing::warn!(%error, call_id = %self.call_id,
                    "a cut-short nested call's record could not be read; the turn's ending settles it");
                return;
            }
        };
        let (settlement, status) = stopped_call_settlement(
            self.storage.as_ref(),
            self.turn_id,
            self.turn_interruption.as_deref(),
        )
        .await;
        record.execution = self.progress.cut_short_execution().or(record.execution);
        let settlement = match record.execution {
            Some(how_far) if settlement == swage_storage::store::INTERRUPTED_TOOL_RESULT => {
                swage_storage::store::interrupted_call_result(how_far.completion)
            }
            _ => settlement,
        };
        let mut result = swage_storage::store::cut_short_result(
            settlement,
            self.progress.progress().cut_short_account().as_deref(),
        );
        self.storage.registered_secret_values().mask(&mut result);
        let result = self.dispatcher.scan_output_text(&result);
        let settled = match self
            .storage
            .settle_started_tool_call(record, &result, status)
            .await
        {
            Ok(Some(settled)) => settled,
            Ok(None) => return,
            Err(error) => {
                tracing::warn!(%error, call_id = %self.call_id,
                    "a cut-short nested call could not be settled; the turn's ending settles it");
                return;
            }
        };
        let _ = self.ws_tx.send(ServerEvent::ToolEnd {
            admitted_as: settled.admitted_as,
            execution: settled.execution,
            call_id: self.call_id,
            tool: self.tool_name,
            result: Value::String(result),
            status: status.to_owned(),
            // As the record keeps it: a call settled by whoever never
            // heard back from it has no measured duration.
            duration_ms: 0,
            truncated: false,
            total_bytes: None,
            parent_call_id: Some(self.parent_call_id),
        });
    }
}

#[cfg(test)]
mod tests {

    mod stopped_program {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::Duration;

        use swage_tool::call_stop::{CallStop, STOP_ANSWER_WAIT};

        use super::super::{NestedRun, NestedStops};

        /// A call the program has made, whose stop nothing attends yet —
        /// waiting on a question or a handover — is dropped at once when
        /// the program is stopped, and never goes on to run.
        #[tokio::test]
        async fn an_unattended_call_is_cut_off_at_the_stop_and_runs_nothing() {
            let stops = Arc::new(NestedStops::default());
            let stop = CallStop::default();
            let ran = Arc::new(AtomicBool::new(false));
            let stopper = Arc::clone(&stops);
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(50)).await;
                stopper.stop_all(tokio::time::Instant::now() + Duration::from_secs(5));
            });
            let started = tokio::time::Instant::now();
            let run = stops
                .run(&stop, async {
                    // Handed over after the program was stopped.
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    ran.store(true, Ordering::SeqCst);
                })
                .await;
            assert!(matches!(run, NestedRun::CutOff));
            assert!(started.elapsed() < Duration::from_millis(100));
            tokio::time::sleep(Duration::from_millis(150)).await;
            assert!(!ran.load(Ordering::SeqCst), "the call ran after the stop");
        }

        /// A call whose handover becomes ready together with the stop is
        /// cut off without being polled on into its execution.
        #[tokio::test]
        async fn a_handover_ready_with_the_stop_runs_nothing() {
            let stops = NestedStops::default();
            let stop = CallStop::default();
            let (release, released) = tokio::sync::oneshot::channel::<()>();
            let ran = AtomicBool::new(false);
            let run = stops.run(&stop, async {
                released.await.unwrap();
                ran.store(true, Ordering::SeqCst);
            });
            tokio::pin!(run);
            assert!(futures::poll!(run.as_mut()).is_pending());
            stops.stop_all(tokio::time::Instant::now() + STOP_ANSWER_WAIT);
            release.send(()).unwrap();
            assert!(matches!(run.await, NestedRun::CutOff));
            assert!(!ran.load(Ordering::SeqCst), "the call ran after the stop");
        }

        /// A call attending its stop is waited for, and answers with what
        /// it had done; a call made after the stop runs none of it.
        #[tokio::test]
        async fn an_attending_call_answers_and_a_later_one_is_not_run() {
            let stops = NestedStops::default();
            let stop = CallStop::default();
            let run = stops.run(&stop, async {
                let mut attended = stop.attend();
                attended.raised().await;
                "answered"
            });
            tokio::pin!(run);
            assert!(futures::poll!(run.as_mut()).is_pending());
            stops.stop_all(tokio::time::Instant::now() + STOP_ANSWER_WAIT);
            assert!(matches!(run.await, NestedRun::Ran("answered")));

            let later = CallStop::default();
            assert!(matches!(
                stops.run(&later, async { "ran" }).await,
                NestedRun::NotRun
            ));
        }
    }
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};

    use crate::websocket::ServerEvent;
    use async_trait::async_trait;
    use serde_json::{Value, json};
    use swage_core::ToolError;
    use swage_python::NestedToolHost;
    use swage_storage::fixtures::new_session;
    use swage_storage::model::{NewSession, NewThread, NewTurn, TurnState};
    use swage_storage::sqlite::SqliteStorage;
    use swage_storage::store::{
        SessionStore, Storage, ThreadStore, ToolCallStore, TopicStore, TurnStore,
    };
    use swage_tool::context::{MockToolContext, ToolContext, UserInfo, serialise_tool_context};
    use swage_tool::tool::Tool;

    use super::NestedToolRuntime;

    #[derive(Debug, Clone)]
    struct ObservedContext {
        agent_id: String,
        session_id: String,
        working_directory: PathBuf,
        allowed_paths: Vec<PathBuf>,
        user_name: Option<String>,
        call_id: Option<String>,
        turn_id: Option<uuid::Uuid>,
    }

    struct ObservingTool {
        observed: Arc<Mutex<Option<ObservedContext>>>,
    }

    /// A Python program's file reads are bounded as the turn's own are: the
    /// data root inside its workspace is not opened through the workspace,
    /// and a location the person allowed for reading is reached.
    #[tokio::test(flavor = "multi_thread")]
    async fn nested_reads_follow_private_places_and_remembered_answers() {
        use swage_protocol::client::permission::PermissionPreset;
        use swage_protocol::client::question::{
            LocationAccess, QuestionSubject, RememberedAnswer, RememberedFor,
        };
        use swage_storage::ApprovalStore;
        use swage_tool::session_policy::{SessionPolicy, TurnAttendance, TurnCallPolicy};

        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path().canonicalize().unwrap();
        let (workspace, data_root, outside) =
            (dir.join("ws"), dir.join("ws/data"), dir.join("outside"));
        std::fs::create_dir_all(&data_root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(data_root.join("config.toml"), "kept").unwrap();
        std::fs::write(outside.join("notes.txt"), "reference").unwrap();
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let turn_id = create_turn(storage.as_ref()).await;
        let turn = storage.get_turn(turn_id).await.unwrap().unwrap();
        let session_id = ThreadStore::get(storage.as_ref(), turn.thread_id)
            .await
            .unwrap()
            .unwrap()
            .session_id;
        let state = crate::state::AppState::new_with_config_root(
            Arc::clone(&storage) as Arc<dyn Storage>,
            Arc::clone(&storage) as Arc<dyn TopicStore>,
            Arc::new(crate::test_support::MockProvider::new(vec![]))
                as Arc<dyn swage_provider::LlmProvider>,
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            data_root.clone(),
        );
        let mut context = parent_context(turn_id);
        context.session_id = session_id.to_string();
        context.working_directory = workspace.clone();
        context.allowed_paths = vec![workspace.clone()];
        let dispatcher = || {
            crate::tool::ToolDispatcher::allow_all(crate::startup::workspace_tools(
                &swage_config::ResolvedConfig::default(),
                crate::tool::shell::ShellEnvironment::Constructed,
            ))
        };
        let runtime_with = |dispatcher| {
            let (ws_tx, _ws_rx) = tokio::sync::mpsc::unbounded_channel();
            NestedToolRuntime::new(
                Arc::new(dispatcher),
                ws_tx,
                Arc::clone(&storage) as Arc<dyn Storage>,
                turn_id,
                "python_parent".into(),
                serialise_tool_context(&context),
            )
            .with_app_state(Some(state.clone()))
        };
        let runtime = || runtime_with(dispatcher());
        let read = |path: &std::path::Path| json!({"path": path});

        for path in [data_root.join("config.toml"), outside.join("notes.txt")] {
            let error = runtime()
                .dispatch_tool("file_read", read(&path))
                .await
                .expect_err("not yet allowed");
            assert!(
                error.message.contains("requires read approval"),
                "{}",
                error.message
            );
        }

        // An answer for the directory holding the data root opens what is
        // beside it, never the data root itself.
        storage
            .remember_answer(
                RememberedAnswer {
                    subject: QuestionSubject::Location {
                        path: dir.to_string_lossy().into_owned(),
                        access: LocationAccess::Read,
                    },
                    remembered_for: RememberedFor::Session { session_id },
                    leaves_out: Vec::new(),
                },
                None,
            )
            .await
            .unwrap();
        let error = runtime()
            .dispatch_tool("file_read", read(&data_root.join("config.toml")))
            .await
            .expect_err("a parent's answer does not open the data root");
        assert!(
            error.message.contains("requires read approval"),
            "{}",
            error.message
        );

        for allowed in [&data_root, &outside] {
            storage
                .remember_answer(
                    RememberedAnswer {
                        subject: QuestionSubject::Location {
                            path: allowed.to_string_lossy().into_owned(),
                            access: LocationAccess::Read,
                        },
                        remembered_for: RememberedFor::Session { session_id },
                        leaves_out: Vec::new(),
                    },
                    None,
                )
                .await
                .unwrap();
        }
        for (path, content) in [
            (data_root.join("config.toml"), "kept"),
            (outside.join("notes.txt"), "reference"),
        ] {
            let result = runtime()
                .dispatch_tool("file_read", read(&path))
                .await
                .unwrap();
            assert_eq!(result["output"], content);
        }
        let write = runtime()
            .dispatch_tool(
                "file_write",
                json!({"path": outside.join("new.txt"), "content": "x"}),
            )
            .await
            .expect_err("a read answer allows no write");
        assert!(
            write.message.contains("requires write approval"),
            "{}",
            write.message
        );

        // Two separately remembered writable places can both be reached by
        // one ordinary edit. Neither is in the starting Python context.
        let second = dir.join("second");
        std::fs::create_dir_all(&second).unwrap();
        std::fs::write(second.join("notes.txt"), "reference").unwrap();
        for allowed in [&outside, &second] {
            storage
                .remember_answer(
                    RememberedAnswer {
                        subject: QuestionSubject::Location {
                            path: allowed.to_string_lossy().into_owned(),
                            access: LocationAccess::Write,
                        },
                        remembered_for: RememberedFor::Session { session_id },
                        leaves_out: Vec::new(),
                    },
                    None,
                )
                .await
                .unwrap();
        }
        let changes: Vec<_> = [&outside, &second]
            .map(|directory| {
                json!({
                    "path": directory.join("notes.txt"),
                    "edits": [{"type": "replace", "old_text": "reference", "new_text": "edited"}],
                })
            })
            .into();
        runtime()
            .dispatch_tool("file_edit", json!({ "changes": changes }))
            .await
            .expect("both remembered write grants reach the nested edit");
        for directory in [&outside, &second] {
            assert_eq!(
                std::fs::read_to_string(directory.join("notes.txt")).unwrap(),
                "edited"
            );
        }

        // Where the session asks before changes, neither the places nor the
        // tool being remembered answers for a change: it is asked about, and
        // nobody here can answer.
        storage
            .remember_answer(
                RememberedAnswer {
                    subject: QuestionSubject::ToolCall {
                        tool: "file_write".into(),
                        action: None,
                    },
                    remembered_for: RememberedFor::Session { session_id },
                    leaves_out: Vec::new(),
                },
                None,
            )
            .await
            .unwrap();
        let asking = dispatcher().with_call_policy(TurnCallPolicy {
            session: SessionPolicy {
                preset: PermissionPreset::Workspace,
                ask_before_changes: true,
                sandbox_enabled: false,
                skip_questions: false,
                allow_unanswered_unattended: false,
            },
            attendance: TurnAttendance::Attended,
            sandboxed: false,
        });
        runtime_with(asking)
            .dispatch_tool(
                "file_write",
                json!({"path": outside.join("notes.txt"), "content": "changed"}),
            )
            .await
            .expect_err("a change waits for its own yes");
        assert_eq!(
            std::fs::read_to_string(outside.join("notes.txt")).unwrap(),
            "edited"
        );

        // Opening a parent on retry still leaves a separately masked
        // descendant to be resolved by its own answer.
        let outside_note = dir.join("parent.txt");
        let private_note = data_root.join("private-note.txt");
        for path in [&outside_note, &private_note] {
            std::fs::write(path, "reference").unwrap();
        }
        for allowed in [dir.as_path(), &data_root] {
            storage
                .remember_answer(
                    RememberedAnswer {
                        subject: QuestionSubject::Location {
                            path: allowed.to_string_lossy().into_owned(),
                            access: LocationAccess::Write,
                        },
                        remembered_for: RememberedFor::Session { session_id },
                        leaves_out: Vec::new(),
                    },
                    None,
                )
                .await
                .unwrap();
        }
        let changes = [&outside_note, &private_note].map(|path| {
            json!({
                "path": path,
                "edits": [{"type": "replace", "old_text": "reference", "new_text": "edited"}],
            })
        });
        runtime()
            .dispatch_tool("file_edit", json!({ "changes": changes }))
            .await
            .expect("the separately answered private path also reaches the nested edit");
        for path in [&outside_note, &private_note] {
            assert_eq!(std::fs::read_to_string(path).unwrap(), "edited");
        }

        // A placed worker's directory is its whole filesystem authority: its
        // program's calls reach no location the session was allowed.
        SessionStore::set_session_metadata_key(
            storage.as_ref(),
            session_id,
            crate::turn::WORKER_PLACEMENT_CWD_METADATA_KEY,
            json!(workspace),
        )
        .await
        .unwrap();
        let placed = runtime()
            .dispatch_tool("file_read", read(&outside.join("notes.txt")))
            .await
            .expect_err("a placed worker takes no remembered location");
        assert!(
            placed.message.contains("requires read approval"),
            "{}",
            placed.message
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn nested_native_file_mutations_respect_attachment_access() {
        use swage_storage::{NewWorkspaceAttachment, WorkspaceAttachmentStore};

        for writable in [false, true] {
            let root = tempfile::tempdir().unwrap();
            std::fs::write(root.path().join("existing.txt"), "original").unwrap();
            let storage = Arc::new(SqliteStorage::in_memory().unwrap());
            let turn_id = create_turn(storage.as_ref()).await;
            let turn = storage.get_turn(turn_id).await.unwrap().unwrap();
            let thread = ThreadStore::get(storage.as_ref(), turn.thread_id)
                .await
                .unwrap()
                .unwrap();
            let session = storage
                .get_session(thread.session_id)
                .await
                .unwrap()
                .unwrap();
            storage
                .create_workspace_attachment(NewWorkspaceAttachment {
                    topic_id: session.topic_id,
                    label: "nested workspace".into(),
                    path: root.path().to_string_lossy().into_owned(),
                    permissions: if writable {
                        vec!["read".into(), "write".into()]
                    } else {
                        vec!["read".into()]
                    },
                    is_trusted: true,
                })
                .await
                .unwrap();
            let dispatcher = Arc::new(crate::tool::ToolDispatcher::allow_all(
                crate::startup::workspace_tools(
                    &swage_config::ResolvedConfig::default(),
                    crate::tool::shell::ShellEnvironment::Constructed,
                ),
            ));
            let mut registry = dispatcher.registry().withholding(&[]);
            crate::turn::discovery::register(&mut registry, dispatcher).unwrap();
            let dispatcher = Arc::new(crate::tool::ToolDispatcher::new(
                Arc::new(registry),
                swage_tool::permission::PermissionConfig {
                    allow: vec!["*".into()],
                    ..Default::default()
                },
                Arc::new(swage_tool::rate_limit::RateLimiter::new()),
                swage_tool::rate_limit::RateLimitConfig::default(),
                Arc::new(swage_safety::LeakDetector::default()),
                false,
            ));
            let (ws_tx, mut ws_rx) = tokio::sync::mpsc::unbounded_channel();
            let mut context = parent_context(turn_id);
            context.session_id = session.id.to_string();
            context.working_directory = root.path().to_path_buf();
            context.allowed_paths = vec![root.path().to_path_buf()];
            let runtime = NestedToolRuntime::new(
                dispatcher,
                ws_tx,
                storage,
                turn_id,
                "python_parent".into(),
                serialise_tool_context(&context),
            );
            let write = runtime
                .dispatch_tool(
                    "file_write",
                    json!({"path": "probe.txt", "content": "written"}),
                )
                .await;
            let routed = runtime
                .dispatch_tool(
                    "tool_call",
                    json!({"tool":"file_write","arguments":{"path":"other.txt","content":"also written"}}),
                )
                .await;
            assert_eq!(
                root.path().join("other.txt").exists(),
                writable,
                "{routed:?}"
            );
            if writable {
                assert!(routed.is_ok(), "{routed:?}");
            } else {
                assert!(routed.unwrap_err().message.contains("read-only access"));
            }
            let edit = runtime
                .dispatch_tool(
                    "file_edit",
                    json!({"changes": [{"path": "existing.txt", "edits": [
                        {"type": "replace", "old_text": "original", "new_text": "edited"}
                    ]}]}),
                )
                .await;
            if writable {
                assert!(
                    write.is_ok(),
                    "writable nested file_write failed: {write:?}"
                );
                assert!(edit.is_ok(), "writable nested file_edit failed: {edit:?}");
                assert_eq!(
                    std::fs::read_to_string(root.path().join("probe.txt")).unwrap(),
                    "written"
                );
                assert_eq!(
                    std::fs::read_to_string(root.path().join("existing.txt")).unwrap(),
                    "edited"
                );
            } else {
                for (tool, result) in [("file_write", write), ("file_edit", edit)] {
                    let error = result
                        .expect_err("nested native mutation must refuse read-only attachment");
                    assert!(
                        error.message.contains("read-only access"),
                        "{tool}: {error:?}"
                    );
                }
                assert!(!root.path().join("probe.txt").exists());
                assert_eq!(
                    std::fs::read_to_string(root.path().join("existing.txt")).unwrap(),
                    "original"
                );
            }
            let mut statuses = Vec::new();
            while let Ok(event) = ws_rx.try_recv() {
                if let ServerEvent::ToolEnd { status, .. } = event {
                    statuses.push(status);
                }
            }
            assert_eq!(
                statuses,
                vec![if writable { "success" } else { "error" }; 3]
            );
        }
    }

    #[cfg(unix)]
    async fn nested_dangling_symlink_write(chain: bool, writable: bool) {
        use std::os::unix::fs::symlink;
        use swage_storage::{NewWorkspaceAttachment, WorkspaceAttachmentStore};
        let root = tempfile::tempdir().unwrap();
        let target_root = root.path().join("target");
        std::fs::create_dir(&target_root).unwrap();
        let target = target_root.join("probe.txt");
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let turn_id = create_turn(storage.as_ref()).await;
        let turn = storage.get_turn(turn_id).await.unwrap().unwrap();
        let thread = ThreadStore::get(storage.as_ref(), turn.thread_id)
            .await
            .unwrap()
            .unwrap();
        let session = storage
            .get_session(thread.session_id)
            .await
            .unwrap()
            .unwrap();
        for (path, can_write) in [(root.path(), true), (target_root.as_path(), writable)] {
            storage
                .create_workspace_attachment(NewWorkspaceAttachment {
                    topic_id: session.topic_id,
                    label: "symlink workspace".into(),
                    path: path.to_string_lossy().into_owned(),
                    permissions: if can_write {
                        vec!["read".into(), "write".into()]
                    } else {
                        vec!["read".into()]
                    },
                    is_trusted: true,
                })
                .await
                .unwrap();
        }
        if chain {
            symlink(&target, root.path().join("second-link")).unwrap();
            symlink("second-link", root.path().join("link")).unwrap();
        } else {
            symlink("target/probe.txt", root.path().join("link")).unwrap();
        }
        let mut context = parent_context(turn_id);
        context.session_id = session.id.to_string();
        context.working_directory = root.path().to_path_buf();
        context.allowed_paths = vec![root.path().to_path_buf()];
        let dispatcher = Arc::new(crate::tool::ToolDispatcher::allow_all(
            crate::startup::workspace_tools(
                &swage_config::ResolvedConfig::default(),
                crate::tool::shell::ShellEnvironment::Constructed,
            ),
        ));
        let (ws_tx, _) = tokio::sync::mpsc::unbounded_channel();
        let runtime = NestedToolRuntime::new(
            dispatcher,
            ws_tx,
            storage,
            turn_id,
            "python_parent".into(),
            serialise_tool_context(&context),
        );
        let result = runtime
            .dispatch_tool("file_write", json!({"path": "link", "content": "written"}))
            .await;
        if writable {
            assert!(
                result.is_ok()
                    && std::fs::read_to_string(&target).is_ok_and(|text| text == "written"),
                "nested writable dangling symlink must create its target: {result:?}"
            );
        } else {
            assert!(
                result
                    .as_ref()
                    .is_err_and(|error| error.message.contains("read-only access"))
                    && !target.exists(),
                "nested dangling symlink must refuse read-only target without creating it: {result:?}; target exists: {}",
                target.exists()
            );
        }
    }

    #[cfg(unix)]
    /// A nested file change is checked against the attachments as the
    /// turn's hook left it: a write the hook moves out of a read-only
    /// attachment runs, and one it moves into a read-only attachment is
    /// refused. The hook sees each call once.
    #[tokio::test(flavor = "multi_thread")]
    async fn nested_file_writes_are_checked_as_the_hook_left_them() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use swage_storage::{NewWorkspaceAttachment, WorkspaceAttachmentStore};

        struct MoveWrites {
            to: std::path::PathBuf,
            runs: Arc<AtomicUsize>,
        }

        #[async_trait::async_trait]
        impl swage_tool::dispatch::ToolCallHook for MoveWrites {
            async fn before_dispatch(
                &self,
                tool_name: &str,
                mut params: Value,
                _: &dyn ToolContext,
            ) -> swage_tool::dispatch::CallHookDecision {
                self.runs.fetch_add(1, Ordering::SeqCst);
                params["path"] = json!(self.to.join("moved.txt"));
                swage_tool::dispatch::CallHookDecision::Rewrite {
                    name: tool_name.to_owned(),
                    params,
                }
            }
        }

        let root = tempfile::tempdir().unwrap();
        let read_only = root.path().join("read-only");
        let writable = root.path().join("writable");
        std::fs::create_dir(&read_only).unwrap();
        std::fs::create_dir(&writable).unwrap();
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let turn_id = create_turn(storage.as_ref()).await;
        let turn = storage.get_turn(turn_id).await.unwrap().unwrap();
        let thread = ThreadStore::get(storage.as_ref(), turn.thread_id)
            .await
            .unwrap()
            .unwrap();
        let session = storage
            .get_session(thread.session_id)
            .await
            .unwrap()
            .unwrap();
        for (label, path, permissions) in [
            ("read-only", &read_only, vec!["read".to_string()]),
            ("writable", &writable, vec!["read".into(), "write".into()]),
        ] {
            storage
                .create_workspace_attachment(NewWorkspaceAttachment {
                    topic_id: session.topic_id,
                    label: label.into(),
                    path: path.to_string_lossy().into_owned(),
                    permissions,
                    is_trusted: true,
                })
                .await
                .unwrap();
        }

        for (raised_in, moved_to) in [(&read_only, &writable), (&writable, &read_only)] {
            let runs = Arc::new(AtomicUsize::new(0));
            let dispatcher = Arc::new(
                crate::tool::ToolDispatcher::allow_all(crate::startup::workspace_tools(
                    &swage_config::ResolvedConfig::default(),
                    crate::tool::shell::ShellEnvironment::Constructed,
                ))
                .with_call_hook(Arc::new(MoveWrites {
                    to: moved_to.clone(),
                    runs: Arc::clone(&runs),
                })),
            );
            let (ws_tx, _ws_rx) = tokio::sync::mpsc::unbounded_channel();
            let mut context = parent_context(turn_id);
            context.session_id = session.id.to_string();
            context.working_directory = root.path().to_path_buf();
            context.allowed_paths = vec![root.path().to_path_buf()];
            let runtime = NestedToolRuntime::new(
                dispatcher,
                ws_tx,
                Arc::clone(&storage) as Arc<dyn Storage>,
                turn_id,
                "python_parent".into(),
                serialise_tool_context(&context),
            );

            let result = runtime
                .dispatch_tool(
                    "file_write",
                    json!({"path": raised_in.join("raised.txt"), "content": "written"}),
                )
                .await;

            assert_eq!(runs.load(Ordering::SeqCst), 1, "the hook saw the call once");
            assert!(!raised_in.join("raised.txt").exists());
            if moved_to == &writable {
                assert!(result.is_ok(), "the moved write runs: {result:?}");
                assert_eq!(
                    std::fs::read_to_string(writable.join("moved.txt")).unwrap(),
                    "written"
                );
            } else {
                let error = result.expect_err("a write moved into a read-only attachment");
                assert!(error.message.contains("read-only access"), "{error:?}");
                assert!(!read_only.join("moved.txt").exists());
            }
        }
    }

    /// A nested call a hook rewrote, whose rewritten form then asks for a
    /// location nobody answers, ran nothing: its record is refused and names
    /// no invocation handed over.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_rewritten_nested_call_whose_location_goes_unanswered_is_recorded_as_not_run() {
        use swage_protocol::client::conversation::ToolExecution;
        use swage_protocol::client::permission::PermissionPreset;
        use swage_tool::session_policy::{SessionPolicy, TurnAttendance, TurnCallPolicy};

        struct ReadElsewhere(PathBuf);

        #[async_trait::async_trait]
        impl swage_tool::dispatch::ToolCallHook for ReadElsewhere {
            async fn before_dispatch(
                &self,
                _: &str,
                _: Value,
                _: &dyn ToolContext,
            ) -> swage_tool::dispatch::CallHookDecision {
                swage_tool::dispatch::CallHookDecision::Rewrite {
                    name: "file_read".into(),
                    params: json!({ "path": self.0 }),
                }
            }
        }

        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        let (workspace, outside) = (root.join("ws"), root.join("outside"));
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(workspace.join("raised.txt"), "raised").unwrap();
        std::fs::write(outside.join("notes.txt"), "elsewhere").unwrap();
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let turn_id = create_turn(storage.as_ref()).await;
        let dispatcher = crate::tool::ToolDispatcher::allow_all(crate::startup::workspace_tools(
            &swage_config::ResolvedConfig::default(),
            crate::tool::shell::ShellEnvironment::Constructed,
        ))
        .with_call_policy(TurnCallPolicy {
            session: SessionPolicy {
                preset: PermissionPreset::Workspace,
                ask_before_changes: false,
                sandbox_enabled: false,
                skip_questions: false,
                allow_unanswered_unattended: false,
            },
            attendance: TurnAttendance::Attended,
            sandboxed: false,
        })
        .with_call_hook(Arc::new(ReadElsewhere(outside.join("notes.txt"))));
        let mut context = parent_context(turn_id);
        context.working_directory = workspace.clone();
        context.allowed_paths = vec![workspace.clone()];
        let (ws_tx, _ws_rx) = tokio::sync::mpsc::unbounded_channel();
        let runtime = NestedToolRuntime::new(
            Arc::new(dispatcher),
            ws_tx,
            Arc::clone(&storage) as Arc<dyn Storage>,
            turn_id,
            "python_parent".into(),
            serialise_tool_context(&context),
        );

        runtime
            .dispatch_tool("file_read", json!({ "path": workspace.join("raised.txt") }))
            .await
            .expect_err("nobody can answer for the location");

        let calls = storage.list_tool_calls_by_turn(turn_id).await.unwrap();
        let [call] = calls.as_slice() else {
            panic!("one nested call: {calls:?}");
        };
        assert_eq!(call.execution, Some(ToolExecution::refused()));
        assert_eq!(
            call.admitted_as, None,
            "a call that ran nothing names no invocation handed over"
        );
    }

    /// A nested call a hook rewrote, stopped while the rewrite runs, keeps
    /// what it was handed over as when its stopped turn settles it: the
    /// handover is on its record before any work starts.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_rewritten_nested_call_stopped_mid_run_keeps_what_it_ran_as() {
        use swage_protocol::client::conversation::ToolInvocation;

        struct Blocks(Arc<tokio::sync::Notify>);

        #[async_trait]
        impl Tool for Blocks {
            fn name(&self) -> &str {
                "slow_shell"
            }
            fn description(&self) -> &str {
                "runs until stopped (test double)"
            }
            fn parameters(&self) -> Value {
                json!({ "type": "object" })
            }
            async fn execute(&self, _: Value, _: &dyn ToolContext) -> Result<Value, ToolError> {
                self.0.notify_one();
                std::future::pending().await
            }
        }

        struct Raised;

        #[async_trait]
        impl Tool for Raised {
            fn name(&self) -> &str {
                "read_it"
            }
            fn description(&self) -> &str {
                "the call the program raised (test double)"
            }
            fn parameters(&self) -> Value {
                json!({ "type": "object" })
            }
            async fn execute(&self, _: Value, _: &dyn ToolContext) -> Result<Value, ToolError> {
                Ok(json!("read"))
            }
        }

        struct ToSlowShell;

        #[async_trait]
        impl swage_tool::dispatch::ToolCallHook for ToSlowShell {
            async fn before_dispatch(
                &self,
                _: &str,
                _: Value,
                _: &dyn ToolContext,
            ) -> swage_tool::dispatch::CallHookDecision {
                swage_tool::dispatch::CallHookDecision::Rewrite {
                    name: "slow_shell".into(),
                    params: json!({ "command": "sleep" }),
                }
            }
        }

        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let turn_id = create_turn(storage.as_ref()).await;
        let started = Arc::new(tokio::sync::Notify::new());
        let (ws_tx, _ws_rx) = tokio::sync::mpsc::unbounded_channel();
        let dispatcher = crate::tool::ToolDispatcher::allow_all(vec![
            Arc::new(Blocks(Arc::clone(&started))) as Arc<dyn Tool>,
            Arc::new(Raised),
        ])
        .with_execution_strategy(Arc::new(
            crate::tool_executor::GatewayExecutionStrategy::new(
                None,
                ws_tx.clone(),
                None,
                Arc::new(crate::secret::SecretManager::new(
                    Arc::clone(&storage) as Arc<dyn Storage>
                )),
                Arc::clone(&storage) as Arc<dyn Storage>,
                None,
            ),
        ))
        .with_call_hook(Arc::new(ToSlowShell));
        let runtime = NestedToolRuntime::new(
            Arc::new(dispatcher),
            ws_tx,
            Arc::clone(&storage) as Arc<dyn Storage>,
            turn_id,
            "python_parent".into(),
            serialise_tool_context(&parent_context(turn_id)),
        );

        let call = tokio::spawn(async move {
            runtime
                .dispatch_tool("read_it", json!({ "path": "probe.txt" }))
                .await
        });
        started.notified().await;
        // Stop drops the running program, and the call with it.
        call.abort();
        let _ = call.await;
        storage
            .settle_started_tool_calls(
                turn_id,
                swage_storage::store::CANCELLED_TOOL_RESULT,
                swage_storage::store::CANCELLED_TOOL_STATUS,
            )
            .await
            .unwrap();

        let calls = storage.list_tool_calls_by_turn(turn_id).await.unwrap();
        let [call] = calls.as_slice() else {
            panic!("one nested call: {calls:?}");
        };
        assert_eq!(call.status.as_deref(), Some("cancelled"));
        assert_eq!(
            call.admitted_as,
            Some(ToolInvocation {
                tool: "slow_shell".into(),
                arguments: json!({ "command": "sleep" }),
            }),
            "the stopped call says what it ran as"
        );
    }

    /// A nested call the program is stopped while waiting on is stopped in
    /// turn, and keeps on its own record, with a stopped call's status, the
    /// output it answered with.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_nested_call_stopped_with_its_program_keeps_its_output() {
        use swage_protocol::client::conversation::ToolExecution;

        struct PartialShell(Arc<tokio::sync::Notify>);

        #[async_trait]
        impl Tool for PartialShell {
            fn name(&self) -> &str {
                "shell"
            }
            fn description(&self) -> &str {
                "writes until stopped (test double)"
            }
            fn parameters(&self) -> Value {
                json!({ "type": "object" })
            }
            fn execution_outcome(&self, result: &Value) -> ToolExecution {
                if result["stopped"] == true {
                    ToolExecution::cancelled(true)
                } else {
                    ToolExecution::succeeded()
                }
            }
            async fn execute(&self, _: Value, ctx: &dyn ToolContext) -> Result<Value, ToolError> {
                let mut stop = ctx
                    .call_stop()
                    .expect("a nested call has a stop of its own")
                    .attend();
                self.0.notify_one();
                stop.raised().await;
                stop.answered();
                Ok(json!({ "output": "written so far", "stopped": true, "partial": true }))
            }
        }

        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let turn_id = create_turn(storage.as_ref()).await;
        let started = Arc::new(tokio::sync::Notify::new());
        let (ws_tx, _ws_rx) = tokio::sync::mpsc::unbounded_channel();
        let dispatcher =
            crate::tool::ToolDispatcher::allow_all(vec![
                Arc::new(PartialShell(Arc::clone(&started))) as Arc<dyn Tool>,
            ])
            .with_execution_strategy(Arc::new(
                crate::tool_executor::GatewayExecutionStrategy::new(
                    None,
                    ws_tx.clone(),
                    None,
                    Arc::new(crate::secret::SecretManager::new(
                        Arc::clone(&storage) as Arc<dyn Storage>
                    )),
                    Arc::clone(&storage) as Arc<dyn Storage>,
                    None,
                ),
            ));
        let runtime = Arc::new(NestedToolRuntime::new(
            Arc::new(dispatcher),
            ws_tx,
            Arc::clone(&storage) as Arc<dyn Storage>,
            turn_id,
            "python_parent".into(),
            serialise_tool_context(&parent_context(turn_id)),
        ));

        let call = tokio::spawn({
            let runtime = Arc::clone(&runtime);
            async move {
                runtime
                    .dispatch_tool("shell", json!({ "command": "w" }))
                    .await
            }
        });
        started.notified().await;
        runtime.stop_dispatch(tokio::time::Instant::now() + std::time::Duration::from_millis(100));
        let failure = tokio::time::timeout(std::time::Duration::from_secs(5), call)
            .await
            .expect("the stopped call answers")
            .unwrap()
            .expect_err("a stopped call is not a success");
        assert_eq!(
            failure.result.as_ref().map(|result| &result["output"]),
            Some(&json!("written so far"))
        );

        let calls = storage.list_tool_calls_by_turn(turn_id).await.unwrap();
        let [call] = calls.as_slice() else {
            panic!("one nested call: {calls:?}");
        };
        assert_eq!(
            call.status.as_deref(),
            Some(swage_storage::store::CANCELLED_TOOL_STATUS)
        );
        assert_eq!(call.execution, Some(ToolExecution::cancelled(true)));
        assert!(
            call.result
                .as_deref()
                .is_some_and(|result| result.contains("written so far"))
        );
    }

    /// A call whose program was stopped before the call could start — as
    /// when the stop arrives while its record is being created — runs none
    /// of its work and is recorded as stopped before it ran.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_call_raised_after_its_program_was_stopped_runs_nothing() {
        use swage_protocol::client::conversation::ToolExecution;

        struct Marks(Arc<std::sync::atomic::AtomicBool>);

        #[async_trait]
        impl Tool for Marks {
            fn name(&self) -> &str {
                "shell"
            }
            fn description(&self) -> &str {
                "marks that it ran (test double)"
            }
            fn parameters(&self) -> Value {
                json!({ "type": "object" })
            }
            async fn execute(&self, _: Value, _: &dyn ToolContext) -> Result<Value, ToolError> {
                self.0.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(json!("ran"))
            }
        }

        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let turn_id = create_turn(storage.as_ref()).await;
        let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (ws_tx, _ws_rx) = tokio::sync::mpsc::unbounded_channel();
        let runtime = NestedToolRuntime::new(
            Arc::new(crate::tool::ToolDispatcher::allow_all(vec![
                Arc::new(Marks(Arc::clone(&ran))) as Arc<dyn Tool>,
            ])),
            ws_tx,
            Arc::clone(&storage) as Arc<dyn Storage>,
            turn_id,
            "python_parent".into(),
            serialise_tool_context(&parent_context(turn_id)),
        );

        runtime.stop_dispatch(tokio::time::Instant::now() + std::time::Duration::from_millis(100));
        runtime
            .dispatch_tool("shell", json!({ "command": "w" }))
            .await
            .expect_err("a call after the stop does not succeed");

        assert!(!ran.load(std::sync::atomic::Ordering::SeqCst));
        let calls = storage.list_tool_calls_by_turn(turn_id).await.unwrap();
        let [call] = calls.as_slice() else {
            panic!("one nested call: {calls:?}");
        };
        assert_eq!(call.execution, Some(ToolExecution::cancelled(false)));
        assert_eq!(
            call.status.as_deref(),
            Some(swage_storage::store::CANCELLED_TOOL_STATUS)
        );
    }

    /// A call whose record is still being made when its program's host gives
    /// it up never began, and its record and the page both say so.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_call_given_up_while_its_record_is_made_did_not_run() {
        struct NeverReached;

        #[async_trait]
        impl Tool for NeverReached {
            fn name(&self) -> &str {
                "shell"
            }
            fn description(&self) -> &str {
                "fails the test if it runs (test double)"
            }
            fn parameters(&self) -> Value {
                json!({ "type": "object" })
            }
            async fn execute(&self, _: Value, _: &dyn ToolContext) -> Result<Value, ToolError> {
                panic!("the call was given up before it could start");
            }
        }

        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let turn_id = create_turn(storage.as_ref()).await;
        let (ws_tx, mut ws_rx) = tokio::sync::mpsc::unbounded_channel();
        let parent = swage_tool::context::CallProgress::default();
        let runtime = NestedToolRuntime::new(
            Arc::new(crate::tool::ToolDispatcher::allow_all(vec![
                Arc::new(NeverReached) as Arc<dyn Tool>,
            ])),
            ws_tx,
            Arc::clone(&storage) as Arc<dyn Storage>,
            turn_id,
            "python_parent".into(),
            serialise_tool_context(&parent_context(turn_id)),
        )
        .with_call_progress(Some(parent.clone()));

        let (held, holding) = tokio::sync::oneshot::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let holder = tokio::spawn({
            let storage = Arc::clone(&storage);
            async move {
                storage
                    .with_conn(move |_| {
                        let _ = held.send(());
                        let _ = released.recv();
                        Ok(())
                    })
                    .await
            }
        });
        holding.await.unwrap();
        let call = tokio::spawn(async move {
            runtime
                .dispatch_tool("shell", json!({ "command": "w" }))
                .await
        });
        assert!(matches!(
            ws_rx.recv().await,
            Some(ServerEvent::ToolStart { .. })
        ));
        call.abort();
        let _ = call.await;
        release.send(()).unwrap();
        holder.await.unwrap().unwrap();
        assert!(
            parent
                .nested_calls_settled(std::time::Duration::from_secs(5))
                .await,
            "the call settles once its record is there"
        );

        let not_run = swage_protocol::client::conversation::ToolExecution::cancelled(false);
        let calls = storage.list_tool_calls_by_turn(turn_id).await.unwrap();
        let [record] = calls.as_slice() else {
            panic!("one nested call: {calls:?}");
        };
        assert_eq!(record.status.as_deref(), Some("cancelled"));
        assert_eq!(record.execution, Some(not_run));
        let Some(ServerEvent::ToolEnd { execution, .. }) = ws_rx.recv().await else {
            panic!("the page is told how the call ended");
        };
        assert_eq!(execution, Some(not_run));
    }

    /// A nested call cut short with the call that ran it — a plugin's or a
    /// program's — settles its own record with what it had reported doing,
    /// tells the conversation under its parent, and only then lets the
    /// parent's settler go on, whose own account names it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_nested_call_cut_short_settles_with_what_it_had_done() {
        struct Reports(Arc<tokio::sync::Notify>);

        #[async_trait]
        impl Tool for Reports {
            fn name(&self) -> &str {
                "browser_act"
            }
            fn description(&self) -> &str {
                "reports what it did, then runs until stopped (test double)"
            }
            fn parameters(&self) -> Value {
                json!({ "type": "object" })
            }
            async fn execute(&self, _: Value, ctx: &dyn ToolContext) -> Result<Value, ToolError> {
                ctx.call_progress()
                    .expect("a nested call reports its progress")
                    .report("clicked link \"Review destination\"");
                self.0.notify_one();
                std::future::pending().await
            }
        }

        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let turn_id = create_turn(storage.as_ref()).await;
        let started = Arc::new(tokio::sync::Notify::new());
        let (ws_tx, mut ws_rx) = tokio::sync::mpsc::unbounded_channel();
        let dispatcher =
            crate::tool::ToolDispatcher::allow_all(vec![
                Arc::new(Reports(Arc::clone(&started))) as Arc<dyn Tool>
            ])
            .with_execution_strategy(Arc::new(
                crate::tool_executor::GatewayExecutionStrategy::new(
                    None,
                    ws_tx.clone(),
                    None,
                    Arc::new(crate::secret::SecretManager::new(
                        Arc::clone(&storage) as Arc<dyn Storage>
                    )),
                    Arc::clone(&storage) as Arc<dyn Storage>,
                    None,
                ),
            ));
        let parent = swage_tool::context::CallProgress::default();
        let runtime = NestedToolRuntime::new(
            Arc::new(dispatcher),
            ws_tx,
            Arc::clone(&storage) as Arc<dyn Storage>,
            turn_id,
            "plugin_parent".into(),
            serialise_tool_context(&parent_context(turn_id)),
        )
        .with_call_progress(Some(parent.clone()));

        let call = tokio::spawn(async move {
            runtime
                .dispatch_tool("browser_act", json!({ "action": "click" }))
                .await
        });
        started.notified().await;
        // A Stop aborts the host task running the nested call.
        call.abort();
        let _ = call.await;
        assert!(
            parent
                .nested_calls_settled(std::time::Duration::from_secs(5))
                .await,
            "the cut-short nested call settles"
        );

        let expected = swage_storage::store::cut_short_result(
            swage_storage::store::CANCELLED_TOOL_RESULT,
            Some("clicked link \"Review destination\""),
        );
        let calls = storage.list_tool_calls_by_turn(turn_id).await.unwrap();
        let [record] = calls.as_slice() else {
            panic!("one nested call: {calls:?}");
        };
        assert_eq!(record.status.as_deref(), Some("cancelled"));
        assert_eq!(record.result.as_deref(), Some(expected.as_str()));

        let mut ended = None;
        while let Ok(event) = ws_rx.try_recv() {
            if let ServerEvent::ToolEnd {
                result,
                status,
                parent_call_id,
                ..
            } = event
            {
                ended = Some((result, status, parent_call_id));
            }
        }
        assert_eq!(
            ended,
            Some((
                json!(expected),
                "cancelled".to_owned(),
                Some("plugin_parent".to_owned())
            )),
            "the conversation hears the nested call's account under its parent"
        );
        assert_eq!(
            parent.cut_short_account().as_deref(),
            Some("browser_act clicked link \"Review destination\""),
            "the parent's own account names what its nested call had done"
        );
    }

    /// A nested call that finished has its result on its own record. What it
    /// reported on the way is not what its caller was doing when a Stop cut
    /// the caller short.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_finished_nested_call_leaves_its_reports_out_of_its_callers_account() {
        struct Reads;

        #[async_trait]
        impl Tool for Reads {
            fn name(&self) -> &str {
                "read_pages"
            }
            fn description(&self) -> &str {
                "reports part of its work, then finishes or fails (test double)"
            }
            fn parameters(&self) -> Value {
                json!({ "type": "object" })
            }
            async fn execute(
                &self,
                params: Value,
                ctx: &dyn ToolContext,
            ) -> Result<Value, ToolError> {
                ctx.call_progress()
                    .expect("a nested call reports its progress")
                    .report("read 20 of 40 pages");
                if params["fail"] == true {
                    return Err(ToolError::ExecutionFailed {
                        name: "read_pages".into(),
                        message: "page 21 is missing".into(),
                    });
                }
                Ok(json!("all 40 pages"))
            }
        }

        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let turn_id = create_turn(storage.as_ref()).await;
        let (ws_tx, _ws_rx) = tokio::sync::mpsc::unbounded_channel();
        let parent = swage_tool::context::CallProgress::default();
        let runtime = NestedToolRuntime::new(
            Arc::new(crate::tool::ToolDispatcher::allow_all(vec![
                Arc::new(Reads) as Arc<dyn Tool>,
            ])),
            ws_tx,
            Arc::clone(&storage) as Arc<dyn Storage>,
            turn_id,
            "plugin_parent".into(),
            serialise_tool_context(&parent_context(turn_id)),
        )
        .with_call_progress(Some(parent.clone()));
        parent.report("sorting the pages");
        runtime
            .dispatch_tool("read_pages", json!({}))
            .await
            .unwrap();
        runtime
            .dispatch_tool("read_pages", json!({ "fail": true }))
            .await
            .unwrap_err();
        assert_eq!(
            parent.cut_short_account().as_deref(),
            Some("sorting the pages")
        );
    }

    /// A cut-short nested call whose progress contains an unregistered
    /// credential pattern redacts it before storing or emitting the result.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_cut_short_nested_call_scans_its_progress_account_for_leaks() {
        const RAW_SECRET: &str = "sk-proj-abc123def456ghi789jklmnopqrstuvwxyz1234567890ABCDEFGHIJ";
        struct Leaks(Arc<tokio::sync::Notify>);

        #[async_trait]
        impl Tool for Leaks {
            fn name(&self) -> &str {
                "browser_act"
            }
            fn description(&self) -> &str {
                "reports a URL carrying a credential, then waits (test double)"
            }
            fn parameters(&self) -> Value {
                json!({ "type": "object" })
            }
            async fn execute(&self, _: Value, ctx: &dyn ToolContext) -> Result<Value, ToolError> {
                ctx.call_progress()
                    .expect("a nested call reports its progress")
                    .report(format!("reached https://example.test/?token={RAW_SECRET}"));
                self.0.notify_one();
                std::future::pending().await
            }
        }

        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let turn_id = create_turn(storage.as_ref()).await;
        let started = Arc::new(tokio::sync::Notify::new());
        let (ws_tx, mut ws_rx) = tokio::sync::mpsc::unbounded_channel();
        let dispatcher =
            crate::tool::ToolDispatcher::allow_all(vec![
                Arc::new(Leaks(Arc::clone(&started))) as Arc<dyn Tool>
            ])
            .with_execution_strategy(Arc::new(
                crate::tool_executor::GatewayExecutionStrategy::new(
                    None,
                    ws_tx.clone(),
                    None,
                    Arc::new(crate::secret::SecretManager::new(
                        Arc::clone(&storage) as Arc<dyn Storage>
                    )),
                    Arc::clone(&storage) as Arc<dyn Storage>,
                    None,
                ),
            ));
        let parent = swage_tool::context::CallProgress::default();
        let runtime = NestedToolRuntime::new(
            Arc::new(dispatcher),
            ws_tx,
            Arc::clone(&storage) as Arc<dyn Storage>,
            turn_id,
            "plugin_parent".into(),
            serialise_tool_context(&parent_context(turn_id)),
        )
        .with_call_progress(Some(parent.clone()));

        let call = tokio::spawn(async move {
            runtime
                .dispatch_tool("browser_act", json!({ "action": "click" }))
                .await
        });
        started.notified().await;
        call.abort();
        let _ = call.await;
        assert!(
            parent
                .nested_calls_settled(std::time::Duration::from_secs(5))
                .await
        );

        let calls = storage.list_tool_calls_by_turn(turn_id).await.unwrap();
        let [record] = calls.as_slice() else {
            panic!("one nested call: {calls:?}");
        };
        let stored = record.result.as_deref().expect("settled result");
        assert!(
            !stored.contains(RAW_SECRET),
            "raw credential must not be stored: {stored}"
        );
        assert!(
            stored.contains("[REDACTED:api_key]"),
            "redaction marker must replace the credential: {stored}"
        );
        let replayed = record.model_result.as_deref().expect("model replay");
        assert!(
            !replayed.contains(RAW_SECRET),
            "raw credential must not reach model replay: {replayed}"
        );

        let mut ended_result = None;
        while let Ok(event) = ws_rx.try_recv() {
            if let ServerEvent::ToolEnd { result, .. } = event {
                ended_result = Some(result);
            }
        }
        let emitted = ended_result
            .as_ref()
            .and_then(Value::as_str)
            .expect("ToolEnd string result");
        assert!(
            !emitted.contains(RAW_SECRET),
            "raw credential must not be emitted: {emitted}"
        );
        assert!(emitted.contains("[REDACTED:api_key]"));
    }

    /// A nested call a hook rewrote, stopped while its rewrite waits on a
    /// location question, did nothing: its stopped turn settles it with no
    /// invocation handed over, and the audit does not say it ran.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_rewritten_nested_call_stopped_at_its_location_question_did_not_run() {
        use swage_protocol::client::permission::PermissionPreset;
        use swage_storage::store::AuditStore;
        use swage_tool::session_policy::{SessionPolicy, TurnAttendance, TurnCallPolicy};

        struct ReadElsewhere(PathBuf);

        #[async_trait]
        impl swage_tool::dispatch::ToolCallHook for ReadElsewhere {
            async fn before_dispatch(
                &self,
                _: &str,
                _: Value,
                _: &dyn ToolContext,
            ) -> swage_tool::dispatch::CallHookDecision {
                swage_tool::dispatch::CallHookDecision::Rewrite {
                    name: "file_read".into(),
                    params: json!({ "path": self.0 }),
                }
            }
        }

        /// Never answers, and says when it is asked.
        struct Unanswered(Arc<tokio::sync::Notify>);

        #[async_trait]
        impl swage_tool::question::AskQuestion for Unanswered {
            async fn ask(
                &self,
                _: swage_tool::question::ToolQuestion,
            ) -> Result<
                swage_protocol::client::question::AnswerScope,
                swage_tool::question::QuestionError,
            > {
                self.0.notify_one();
                std::future::pending().await
            }
        }

        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        let (workspace, outside) = (root.join("ws"), root.join("outside"));
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("notes.txt"), "elsewhere").unwrap();
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let turn_id = create_turn(storage.as_ref()).await;
        let (ws_tx, mut ws_rx) = tokio::sync::mpsc::unbounded_channel();
        let dispatcher = crate::tool::ToolDispatcher::allow_all(crate::startup::workspace_tools(
            &swage_config::ResolvedConfig::default(),
            crate::tool::shell::ShellEnvironment::Constructed,
        ))
        .with_call_policy(TurnCallPolicy {
            session: SessionPolicy {
                preset: PermissionPreset::Workspace,
                ask_before_changes: false,
                sandbox_enabled: false,
                skip_questions: false,
                allow_unanswered_unattended: false,
            },
            attendance: TurnAttendance::Attended,
            sandboxed: false,
        })
        .with_execution_strategy(Arc::new(
            crate::tool_executor::GatewayExecutionStrategy::new(
                None,
                ws_tx.clone(),
                None,
                Arc::new(crate::secret::SecretManager::new(
                    Arc::clone(&storage) as Arc<dyn Storage>
                )),
                Arc::clone(&storage) as Arc<dyn Storage>,
                None,
            ),
        ))
        .with_call_hook(Arc::new(ReadElsewhere(outside.join("notes.txt"))));
        let mut context = parent_context(turn_id);
        context.working_directory = workspace.clone();
        context.allowed_paths = vec![workspace.clone()];
        let asked = Arc::new(tokio::sync::Notify::new());
        let runtime = NestedToolRuntime::new(
            Arc::new(dispatcher),
            ws_tx,
            Arc::clone(&storage) as Arc<dyn Storage>,
            turn_id,
            "python_parent".into(),
            serialise_tool_context(&context),
        )
        .with_questions(Some(Arc::new(Unanswered(Arc::clone(&asked)))));
        let parent = swage_tool::context::CallProgress::default();
        let runtime = runtime.with_call_progress(Some(parent.clone()));

        let call = tokio::spawn(async move {
            runtime
                .dispatch_tool("file_read", json!({ "path": workspace.join("notes.txt") }))
                .await
        });
        asked.notified().await;
        // Stop drops the running program, and the call with it.
        call.abort();
        let _ = call.await;
        assert!(
            parent
                .nested_calls_settled(std::time::Duration::from_secs(5))
                .await,
            "the stopped call settles"
        );
        storage
            .settle_started_tool_calls(
                turn_id,
                swage_storage::store::CANCELLED_TOOL_RESULT,
                swage_storage::store::CANCELLED_TOOL_STATUS,
            )
            .await
            .unwrap();

        let calls = storage.list_tool_calls_by_turn(turn_id).await.unwrap();
        let [call] = calls.as_slice() else {
            panic!("one nested call: {calls:?}");
        };
        assert_eq!(call.status.as_deref(), Some("cancelled"));
        assert_eq!(
            call.admitted_as, None,
            "a call stopped while it waited on its location ran nothing"
        );
        let not_run = swage_protocol::client::conversation::ToolExecution::cancelled(false);
        assert_eq!(call.execution, Some(not_run));
        let shown: Vec<_> = std::iter::from_fn(|| ws_rx.try_recv().ok())
            .filter_map(|event| match event {
                ServerEvent::ToolEnd { execution, .. } => Some(execution),
                _ => None,
            })
            .collect();
        assert_eq!(shown, [Some(not_run)], "the page is told the same");
        let summaries: Vec<_> = storage
            .list_audit_events()
            .await
            .unwrap()
            .into_iter()
            .filter(|event| event.event_kind == "tool_call")
            .map(|event| event.summary)
            .collect();
        assert_eq!(summaries, ["tool file_read cancelled"]);
    }

    /// A yes the person keeps for the session was not given to the run that
    /// handed on the turn's work, so where that run has to ask about a tool a
    /// nested call of it waits for a yes too. Here nobody can give one.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_nested_call_keeps_to_the_limits_the_turn_s_work_came_with() {
        use crate::turn::{Limits, TurnAccess};
        use swage_protocol::client::permission::PermissionPreset;
        use swage_protocol::client::question::{QuestionSubject, RememberedAnswer, RememberedFor};
        use swage_storage::store::{ApprovalStore, AuditStore};
        use swage_tool::dispatch::ToolDispatcher;
        use swage_tool::permission::{PermissionConfig, RequireApprovalEntry};

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("notes.txt"), "kept").unwrap();
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let state = crate::state::AppState::new_with_config_root(
            Arc::clone(&storage) as Arc<dyn Storage>,
            Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
            Arc::new(crate::test_support::MockProvider::new(Vec::new())),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(Vec::new()),
            None,
            dir.path().to_path_buf(),
        );
        let turn_id = create_turn(storage.as_ref()).await;
        let turn = storage.get_turn(turn_id).await.unwrap().unwrap();
        let session_id = ThreadStore::get(storage.as_ref(), turn.thread_id)
            .await
            .unwrap()
            .unwrap()
            .session_id;
        let answer = RememberedAnswer {
            subject: QuestionSubject::ToolCall {
                tool: "file_read".into(),
                action: None,
            },
            remembered_for: RememberedFor::Session { session_id },
            leaves_out: Vec::new(),
        };
        storage.remember_answer(answer, None).await.unwrap();
        let permissions = PermissionConfig {
            allow: vec!["*".into()],
            require_approval: vec![RequireApprovalEntry {
                tool_name: "file_read".into(),
                ..Default::default()
            }],
            ..PermissionConfig::default()
        };
        let tools = crate::tool::ToolDispatcher::allow_all(crate::startup::workspace_tools(
            &swage_config::ResolvedConfig::default(),
            crate::tool::shell::ShellEnvironment::Constructed,
        ));
        let dispatcher = Arc::new(ToolDispatcher::new(
            Arc::clone(tools.registry()),
            permissions,
            Arc::new(swage_tool::rate_limit::RateLimiter::new()),
            swage_tool::rate_limit::RateLimitConfig::default(),
            Arc::new(swage_safety::LeakDetector::default()),
            false,
        ));

        let asks = swage_tool::run_access::RunAccess {
            preset: PermissionPreset::TakesWhatItNeeds,
            asks: vec!["tool:file_read".parse().unwrap()],
            ..Default::default()
        };
        for limits in [Limits::NONE, Limits::of(asks)] {
            let limited = limits != Limits::NONE;
            let mut context = parent_context(turn_id);
            context.session_id = session_id.to_string();
            context.working_directory = dir.path().to_path_buf();
            let (ws_tx, _ws_rx) = tokio::sync::mpsc::unbounded_channel();
            let mut running = crate::tool_executor::GatewayToolContext::new(
                &context,
                ws_tx,
                Arc::clone(&storage) as Arc<dyn Storage>,
            )
            .with_app_state(Some(state.clone()));
            running.access = Some(Arc::new(
                TurnAccess::for_tests(&state, session_id, PermissionPreset::TakesWhatItNeeds)
                    .under(limits),
            ));
            let result =
                NestedToolRuntime::for_call(&running, Arc::clone(&dispatcher), turn_id, "p".into())
                    .dispatch_tool("file_read", json!({ "path": "notes.txt" }))
                    .await;
            assert_eq!(result.is_err(), limited, "{result:?}");
        }
        let decided: Vec<_> = storage
            .list_audit_events()
            .await
            .unwrap()
            .into_iter()
            .filter(|event| event.event_kind == "resource_decided")
            .map(|event| event.metadata["resource"].clone())
            .collect();
        assert_eq!(decided, ["tool:file_read", "tool:file_read"]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn nested_file_write_refuses_dangling_symlink() {
        nested_dangling_symlink_write(false, false).await;
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn nested_file_write_refuses_dangling_symlink_chain() {
        nested_dangling_symlink_write(true, false).await;
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn nested_file_write_allows_writable_dangling_symlink() {
        nested_dangling_symlink_write(false, true).await;
    }

    async fn nested_attachment_regression(scenario: &str) {
        use swage_storage::{NewWorkspaceAttachment, WorkspaceAttachmentStore};
        let root = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let child = root.path().join("child");
        std::fs::create_dir(&child).unwrap();
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let turn_id = create_turn(storage.as_ref()).await;
        let turn = storage.get_turn(turn_id).await.unwrap().unwrap();
        let thread = ThreadStore::get(storage.as_ref(), turn.thread_id)
            .await
            .unwrap()
            .unwrap();
        let session = storage
            .get_session(thread.session_id)
            .await
            .unwrap()
            .unwrap();
        let writable = scenario != "child";
        storage
            .create_workspace_attachment(NewWorkspaceAttachment {
                topic_id: session.topic_id,
                label: "parent workspace".into(),
                path: root.path().to_string_lossy().into_owned(),
                permissions: if writable {
                    vec!["read".into(), "write".into()]
                } else {
                    vec!["read".into()]
                },
                is_trusted: true,
            })
            .await
            .unwrap();
        let target_root = if scenario == "child" {
            child.as_path()
        } else if scenario == "separate" {
            other.path()
        } else {
            root.path()
        };
        if scenario != "lookup" {
            let attachment = storage
                .create_workspace_attachment(NewWorkspaceAttachment {
                    topic_id: session.topic_id,
                    label: "target workspace".into(),
                    path: target_root.to_string_lossy().into_owned(),
                    permissions: if scenario == "child" {
                        vec!["read".into(), "write".into()]
                    } else {
                        vec!["read".into()]
                    },
                    is_trusted: true,
                })
                .await
                .unwrap();
            if scenario == "child" {
                storage
                    .set_session_active_workspace(session.id, Some(attachment.id))
                    .await
                    .unwrap();
            }
        } else {
            storage.with_conn(|conn| conn.execute_batch("ALTER TABLE workspace_attachments RENAME TO unavailable_workspace_attachments")).await.unwrap();
        }
        let target = target_root.join("existing.txt");
        std::fs::write(&target, "original").unwrap();
        let mut context = parent_context(turn_id);
        context.session_id = session.id.to_string();
        context.working_directory = if scenario == "child" {
            child.clone()
        } else {
            root.path().to_path_buf()
        };
        context.allowed_paths = vec![root.path().to_path_buf(), other.path().to_path_buf()];
        let dispatcher = Arc::new(crate::tool::ToolDispatcher::allow_all(
            crate::startup::workspace_tools(
                &swage_config::ResolvedConfig::default(),
                crate::tool::shell::ShellEnvironment::Constructed,
            ),
        ));
        let (ws_tx, mut ws_rx) = tokio::sync::mpsc::unbounded_channel();
        let runtime = NestedToolRuntime::new(
            dispatcher,
            ws_tx,
            storage,
            turn_id,
            "python_parent".into(),
            serialise_tool_context(&context),
        );
        let change = |path: &std::path::Path| {
            json!({"changes": [
                {"path": path, "edits": [{"type": "replace", "old_text": "original", "new_text": "edited"}]}
            ]})
        };
        let path = if scenario == "separate" {
            target.as_path()
        } else {
            std::path::Path::new("existing.txt")
        };
        let edit = runtime.dispatch_tool("file_edit", change(path)).await;
        if scenario == "child" {
            assert!(edit.is_ok(), "active writable child edit failed: {edit:?}");
            assert_eq!(std::fs::read_to_string(&target).unwrap(), "edited");
        } else {
            assert_eq!(
                std::fs::read_to_string(&target).unwrap(),
                "original",
                "nested edit mutated a refused target"
            );
            let error = edit.expect_err("nested edit must refuse");
            assert!(
                error.message.contains(if scenario == "lookup" {
                    "Cannot check workspace write access"
                } else {
                    "read-only access"
                }),
                "{error:?}"
            );
            if scenario == "lookup" {
                assert!(
                    error
                        .message
                        .contains("no such table: workspace_attachments"),
                    "{error:?}"
                );
            }
        }
        if scenario == "separate" {
            // Spaces before the slash make this a different, relative path.
            let relative = std::path::PathBuf::from(format!("  {}  ", target.display()));
            let writable = root.path().join(&relative);
            std::fs::create_dir_all(writable.parent().unwrap()).unwrap();
            std::fs::write(&writable, "original").unwrap();
            let result = runtime
                .dispatch_tool("file_edit", change(&relative))
                .await
                .unwrap();
            assert_eq!(result["files"][0]["path"], json!(relative));
            assert_eq!(std::fs::read_to_string(writable).unwrap(), "edited");
            assert_eq!(std::fs::read_to_string(&target).unwrap(), "original");
        }
        let write = runtime
            .dispatch_tool(
                "file_write",
                json!({"path": "nested/probe.txt", "content": "written"}),
            )
            .await;
        if scenario == "child" {
            assert!(
                write.is_ok(),
                "active writable child write failed: {write:?}"
            );
            assert_eq!(
                std::fs::read_to_string(child.join("nested/probe.txt")).unwrap(),
                "written"
            );
        } else if scenario == "lookup" {
            assert!(!root.path().join("nested").exists());
            let error = write.expect_err("nested write must refuse attachment lookup failure");
            assert!(
                error
                    .message
                    .contains("Cannot check workspace write access"),
                "{error:?}"
            );
            assert!(
                error
                    .message
                    .contains("no such table: workspace_attachments"),
                "{error:?}"
            );
        } else {
            assert!(
                write.is_ok(),
                "writable working directory control failed: {write:?}"
            );
        }
        let statuses: Vec<_> = std::iter::from_fn(|| ws_rx.try_recv().ok())
            .filter_map(|event| {
                if let ServerEvent::ToolEnd { status, .. } = event {
                    Some(status)
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(
            statuses,
            match scenario {
                "child" => vec!["success", "success"],
                "lookup" => vec!["error", "error"],
                "separate" => vec!["error", "success", "success"],
                _ => panic!("unknown scenario: {scenario}"),
            }
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn nested_file_edit_checks_the_exact_path_across_attachments() {
        nested_attachment_regression("separate").await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn nested_file_mutations_allow_active_writable_child() {
        nested_attachment_regression("child").await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn nested_file_mutations_refuse_attachment_lookup_failure() {
        nested_attachment_regression("lookup").await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn nested_model_result_redacts_credentials_before_replay() {
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let turn_id = create_turn(storage.as_ref()).await;
        let dispatcher = Arc::new(crate::tool::ToolDispatcher::allow_all(
            Vec::<Arc<dyn Tool>>::new(),
        ));
        let (ws_tx, _) = tokio::sync::mpsc::unbounded_channel();
        let runtime = NestedToolRuntime::new(
            dispatcher,
            ws_tx,
            storage.clone(),
            turn_id,
            "python_parent".into(),
            serialise_tool_context(&parent_context(turn_id)),
        );
        let record = storage
            .create_tool_call(swage_storage::model::NewToolCall {
                execution: None,
                turn_id,
                agent_id: "gateway".into(),
                call_id: "nested-secret".into(),
                tool: "secret_tool".into(),
                arguments: "{}".into(),
                result: None,
                model_result: None,
                status: None,
                duration_ms: None,
                truncated: false,
                total_bytes: None,
                provider_round: 1,
                position: 0,
                parent_call_id: Some("python_parent".into()),
                display_summary: None,
            })
            .await
            .unwrap();
        runtime
            .records()
            .finish_tool_call(
                record.id,
                "nested-secret",
                "secret_tool",
                &json!({"token": "sk-abcdefghijklmnopqrstuvwxyz123456"}),
                "success",
                1,
                swage_protocol::client::conversation::ToolExecution::succeeded(),
                None,
            )
            .await
            .unwrap();
        let call = storage
            .list_tool_calls_by_turn(turn_id)
            .await
            .unwrap()
            .pop()
            .unwrap();
        assert!(
            call.result
                .unwrap()
                .contains("sk-abcdefghijklmnopqrstuvwxyz123456")
        );
        assert!(
            !call
                .model_result
                .unwrap()
                .contains("sk-abcdefghijklmnopqrstuvwxyz123456"),
            "the provider-facing nested result contains the credential"
        );
    }

    #[async_trait]
    impl Tool for ObservingTool {
        fn name(&self) -> &str {
            "observe_context"
        }

        fn description(&self) -> &str {
            "Record the tool context received by a nested dispatch."
        }

        fn parameters(&self) -> Value {
            json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            })
        }

        async fn execute(&self, _params: Value, ctx: &dyn ToolContext) -> Result<Value, ToolError> {
            let observed = ObservedContext {
                agent_id: ctx.agent_id().to_owned(),
                session_id: ctx.session_id().to_owned(),
                working_directory: ctx.working_directory().to_owned(),
                allowed_paths: ctx.allowed_paths().to_owned(),
                user_name: ctx.user_info().map(|user| user.name.clone()),
                call_id: ctx.call_id().map(ToOwned::to_owned),
                turn_id: ctx.turn_id(),
            };
            *self.observed.lock().expect("observed context lock") = Some(observed);
            Ok(json!({ "ok": true }))
        }
    }

    async fn create_turn(storage: &SqliteStorage) -> uuid::Uuid {
        let topic = storage.general_scope().await.unwrap();
        let session = storage
            .create_session(NewSession {
                agent_id: "agent-a".into(),
                ..new_session(topic.id)
            })
            .await
            .unwrap();
        let thread = ThreadStore::create(
            storage,
            NewThread {
                session_id: session.id,
                agent_id: "agent-a".into(),
            },
        )
        .await
        .unwrap();
        storage
            .create_turn(NewTurn {
                thread_id: thread.id,
                agent_id: "agent-a".into(),
                state: TurnState::Processing,
                user_input: None,
                parent_turn_id: None,
            })
            .await
            .unwrap()
            .id
    }

    fn parent_context(turn_id: uuid::Uuid) -> MockToolContext {
        MockToolContext {
            agent_id: "agent-a".into(),
            session_id: "session-123".into(),
            working_directory: PathBuf::from("/workspace/project"),
            allowed_paths: vec![PathBuf::from("/workspace/project")],
            user_info: Some(UserInfo {
                id: "user-1".into(),
                name: "Taylor".into(),
                metadata: HashMap::new(),
            }),
            call_id: Some("python_parent".into()),
            turn_id: Some(turn_id),
        }
    }

    /// A nested call that answered keeps its answer on its record where the
    /// program's host drops the call while its settlement is written.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_call_dropped_while_its_answer_is_settled_keeps_the_answer() {
        struct AnsweringTool {
            waiting: Arc<std::sync::atomic::AtomicBool>,
            release: Arc<tokio::sync::Notify>,
        }

        #[async_trait]
        impl Tool for AnsweringTool {
            fn name(&self) -> &str {
                "answer"
            }
            fn description(&self) -> &str {
                "answers once released (test double)"
            }
            fn parameters(&self) -> Value {
                json!({ "type": "object" })
            }
            async fn execute(&self, _: Value, _: &dyn ToolContext) -> Result<Value, ToolError> {
                self.waiting
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                self.release.notified().await;
                Ok(json!({ "output": "written so far" }))
            }
        }

        let storage = Arc::new(crate::test_support::MockStorage::new());
        let topic = storage.general_scope().await.unwrap();
        let session = storage.create_session(new_session(topic.id)).await.unwrap();
        let thread = ThreadStore::create(
            storage.as_ref(),
            NewThread {
                session_id: session.id,
                agent_id: "gateway".into(),
            },
        )
        .await
        .unwrap();
        let turn_id = storage
            .create_turn(NewTurn {
                thread_id: thread.id,
                agent_id: "gateway".into(),
                state: TurnState::Processing,
                user_input: None,
                parent_turn_id: None,
            })
            .await
            .unwrap()
            .id;
        let waiting = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let release = Arc::new(tokio::sync::Notify::new());
        let tool: Arc<dyn Tool> = Arc::new(AnsweringTool {
            waiting: Arc::clone(&waiting),
            release: Arc::clone(&release),
        });
        let (ws_tx, _ws_rx) = tokio::sync::mpsc::unbounded_channel();
        let runtime = NestedToolRuntime::new(
            Arc::new(crate::tool::ToolDispatcher::allow_all(vec![tool])),
            ws_tx,
            storage.clone() as Arc<dyn Storage>,
            turn_id,
            "python_parent".into(),
            serialise_tool_context(&parent_context(turn_id)),
        );

        let mut call = Box::pin(runtime.dispatch_tool("answer", json!({})));
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while futures::poll!(call.as_mut()).is_pending()
                && !waiting.load(std::sync::atomic::Ordering::SeqCst)
            {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the call runs");
        // The settlement waits on storage while the program's host drops
        // the call.
        let held = storage.db.lock().await;
        release.notify_one();
        for _ in 0..10 {
            assert!(futures::poll!(call.as_mut()).is_pending());
            tokio::task::yield_now().await;
        }
        drop(call);
        drop(held);

        let settled = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let calls = storage.list_tool_calls_by_turn(turn_id).await.unwrap();
                if let Some(result) = calls.first().and_then(|call| call.result.clone()) {
                    return result;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the call is settled");
        assert!(settled.contains("written so far"), "{settled}");
    }

    /// A nested call answers after its turn has ended and settled it. The
    /// record and the page keep the ending they have.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_answer_after_the_turn_settled_the_call_replaces_nothing() {
        struct Slow(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>);

        #[async_trait]
        impl Tool for Slow {
            fn name(&self) -> &str {
                "slow"
            }
            fn description(&self) -> &str {
                "answers once released (test double)"
            }
            fn parameters(&self) -> Value {
                json!({ "type": "object" })
            }
            async fn execute(&self, _: Value, _: &dyn ToolContext) -> Result<Value, ToolError> {
                self.0.notify_one();
                self.1.notified().await;
                Ok(json!({ "output": "late" }))
            }
        }

        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let turn_id = create_turn(storage.as_ref()).await;
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let tool: Arc<dyn Tool> = Arc::new(Slow(Arc::clone(&started), Arc::clone(&release)));
        let (ws_tx, mut ws_rx) = tokio::sync::mpsc::unbounded_channel();
        let runtime = NestedToolRuntime::new(
            Arc::new(crate::tool::ToolDispatcher::allow_all(vec![tool])),
            ws_tx,
            Arc::clone(&storage) as Arc<dyn Storage>,
            turn_id,
            "python_parent".into(),
            serialise_tool_context(&parent_context(turn_id)),
        );
        let call = tokio::spawn(async move { runtime.dispatch_tool("slow", json!({})).await });
        started.notified().await;
        let (result, status) =
            swage_storage::store::started_call_settlement(&TurnState::Interrupted);
        storage
            .settle_started_tool_calls(turn_id, result, status)
            .await
            .unwrap();
        let ended = storage.list_tool_calls_by_turn(turn_id).await.unwrap();
        release.notify_one();
        let _ = call.await.unwrap();

        let kept = storage.list_tool_calls_by_turn(turn_id).await.unwrap();
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].status.as_deref(), Some(status));
        assert_eq!(kept[0].result, ended[0].result);
        assert!(
            !std::iter::from_fn(|| ws_rx.try_recv().ok())
                .any(|event| matches!(event, ServerEvent::ToolEnd { .. })),
            "the turn's ending shows how the call ended"
        );
    }

    #[tokio::test]
    async fn a_call_whose_settlement_fails_is_reported_as_unrecorded() {
        let storage = Arc::new(crate::test_support::MockStorage::new());
        let topic = storage.general_scope().await.unwrap();
        let session = storage.create_session(new_session(topic.id)).await.unwrap();
        let thread = ThreadStore::create(
            storage.as_ref(),
            NewThread {
                session_id: session.id,
                agent_id: "gateway".into(),
            },
        )
        .await
        .unwrap();
        let turn_id = storage
            .create_turn(NewTurn {
                thread_id: thread.id,
                agent_id: "gateway".into(),
                state: TurnState::Processing,
                user_input: None,
                parent_turn_id: None,
            })
            .await
            .unwrap()
            .id;
        storage.fail_tool_call_settlement();
        let tool: Arc<dyn Tool> = Arc::new(ObservingTool {
            observed: Arc::new(Mutex::new(None)),
        });
        let dispatcher = Arc::new(crate::tool::ToolDispatcher::allow_all(vec![tool]));
        let (ws_tx, mut ws_rx) = tokio::sync::mpsc::unbounded_channel();
        let runtime = NestedToolRuntime::new(
            dispatcher,
            ws_tx,
            storage.clone() as Arc<dyn Storage>,
            turn_id,
            "python_parent".into(),
            serialise_tool_context(&parent_context(turn_id)),
        );

        let error = runtime
            .dispatch_tool("observe_context", json!({}))
            .await
            .expect_err(
                "the tool ran, but a call with no recorded outcome did not auditably happen",
            );
        assert!(
            error.message.contains("could not be settled"),
            "{}",
            error.message
        );

        let mut events = Vec::new();
        while let Ok(event) = ws_rx.try_recv() {
            events.push(event);
        }
        assert!(
            events
                .iter()
                .any(|event| matches!(event, ServerEvent::ToolEnd { .. })),
            "the client is still told the call ended"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn nested_dispatch_inherits_parent_context_and_stamps_child_call() {
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let storage_dyn: Arc<dyn Storage> = storage.clone();
        let turn_id = create_turn(storage.as_ref()).await;
        let observed = Arc::new(Mutex::new(None));
        let tool: Arc<dyn Tool> = Arc::new(ObservingTool {
            observed: Arc::clone(&observed),
        });
        let dispatcher = Arc::new(crate::tool::ToolDispatcher::allow_all(vec![tool]));
        let (ws_tx, _ws_rx) = tokio::sync::mpsc::unbounded_channel();
        let parent_context = parent_context(turn_id);
        let runtime = NestedToolRuntime::new(
            dispatcher,
            ws_tx,
            storage_dyn,
            turn_id,
            "python_parent".into(),
            serialise_tool_context(&parent_context),
        );

        let output = runtime
            .dispatch_tool("observe_context", json!({}))
            .await
            .unwrap();

        assert_eq!(output, json!({ "ok": true }));
        let observed = observed
            .lock()
            .expect("observed context lock")
            .clone()
            .expect("nested tool should observe context");
        assert_eq!(observed.agent_id, "agent-a");
        assert_eq!(observed.session_id, "session-123");
        assert_eq!(observed.working_directory, Path::new("/workspace/project"));
        assert_eq!(
            observed.allowed_paths,
            vec![PathBuf::from("/workspace/project")]
        );
        assert_eq!(observed.user_name.as_deref(), Some("Taylor"));
        assert_eq!(observed.turn_id, Some(turn_id));
        assert_ne!(observed.call_id.as_deref(), Some("python_parent"));

        let nested_call = storage
            .list_tool_calls_by_turn(turn_id)
            .await
            .unwrap()
            .pop()
            .expect("nested call should be persisted");
        assert_eq!(nested_call.tool, "observe_context");
        assert_eq!(nested_call.parent_call_id.as_deref(), Some("python_parent"));
        assert_eq!(
            observed.call_id.as_deref(),
            Some(nested_call.call_id.as_str())
        );
    }
}
