//! One caged isolate per plugin, on a thread of its own.
//!
//! A [`PluginRuntime`] owns a thread that builds the plugin's isolate — the
//! cage, the host shim, then the plugin's script — and serves invocations
//! from a queue, one at a time. The script registers a handler per tool it
//! provides; an invocation runs that handler to completion and returns its
//! JSON result. Everything the handler wants from outside its isolate goes
//! through the host shim to the [`PluginHost`] the invocation carries, so
//! the embedding process answers every effect where its own gates apply.
//!
//! A termination — the heap or time limit, as `swage_isolate` reports it —
//! ends the isolate, not the plugin: the invocation fails with the reason,
//! the runtime records it, and the next invocation builds a fresh isolate
//! from the same script. One plugin's exhaustion is its own.

mod provider;
mod provider_wrapper;
pub use provider_wrapper::{EvidenceClock, HandedRequest};

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use swage_core::secret_masking::{mask_json_strings, mask_record_text};
use swage_isolate::{HostCalls, IsolateError, Program, Termination};
use swage_protocol::client::turn_graph::HookPoint;
use swage_protocol::plugin::isolate::{PluginTurnReply, PluginTurnRequest, SessionModel};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::manifest::{HostGrant, PluginManifest};

pub mod reply_control;
mod settings;

pub use provider::AdapterRound;
pub use settings::SavedPluginSettings;
use settings::{InvocationSettings, SettingsModel};

/// Where a tool call comes from, as the handler sees it (`sessionId`,
/// `agentId`, `callId`, `workingDirectory`): the plugin-process contract's
/// context, shared with the isolate.
pub use swage_protocol::plugin::PluginCallContext as InvocationContext;

/// A host call the host refused or that failed. `name` is the error name
/// the script catches; `message` is what it reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostCallFailure {
    pub name: String,
    pub message: String,
}

/// The embedding process's side of a plugin's door, supplied per invocation
/// so every effect is answered in the context of the call being served.
#[async_trait]
pub trait PluginHost: Send + Sync {
    /// Run one of the session's tools on the plugin's behalf. The host owns
    /// the gate: grants, approvals and the record apply here, and a refusal
    /// comes back as a failure the script can catch.
    async fn call_tool(&self, name: &str, arguments: Value) -> Result<Value, HostCallFailure>;
    /// Ask the session's model for a completion on the plugin's behalf:
    /// `request` is `{ messages: [{ role, content }], model? }`, the reply
    /// `{ content, input_tokens, output_tokens }`. The host records it as
    /// the plugin's. A host with no model refuses by name.
    async fn complete(&self, request: Value) -> Result<Value, HostCallFailure> {
        let _ = request;
        Err(HostCallFailure {
            name: "HostCapabilityError".into(),
            message: "this host answers no completions".into(),
        })
    }
    /// Run one agent turn on the handler's behalf, under the `run_turn`
    /// grant: in the session the invocation serves, as that session's
    /// agent, recorded as any turn of the session is. The host owns
    /// everything the request does not name — the session, the model, the
    /// tools — and refuses a second turn in one invocation and a turn that
    /// would call back into the plugin asking for it. A host whose
    /// invocation has no session for a turn to run in refuses by name.
    async fn run_turn(
        &self,
        request: PluginTurnRequest,
    ) -> Result<PluginTurnReply, HostCallFailure> {
        let _ = request;
        Err(HostCallFailure {
            name: "HostCapabilityError".into(),
            message: "this host runs no turns".into(),
        })
    }
    /// Context composition operations, under the `context` grant. Hosts
    /// without a turn's assembly inputs refuse the operation.
    async fn context(&self, request: Value) -> Result<Value, HostCallFailure> {
        let _ = request;
        Err(HostCallFailure {
            name: "HostCapabilityError".into(),
            message: "this host answers no context operations".into(),
        })
    }
    /// The model the session's turns are served by, and what is known of
    /// how it takes reasoning, as `swage.model()` answers it. A host that
    /// serves no session's model refuses by name.
    async fn model(&self) -> Result<SessionModel, HostCallFailure> {
        Err(HostCallFailure {
            name: "HostCapabilityError".into(),
            message: "this host serves no session's model".into(),
        })
    }
    /// Deliver a held secret as text to the calling isolate. The gateway
    /// supplies the plugin identity, revision and invocation from admission.
    ///
    /// Delivery requires a live grant to that declaration on that revision,
    /// resolution through the governed secret manager, masking coverage for
    /// the resolved value and a successful delivery record before return.
    /// The isolate closes its host-effect door before releasing the value
    /// and masks it in logs, errors and results.
    async fn read_secret(&self, _declared_name: &str) -> Result<String, HostCallFailure> {
        Err(HostCallFailure {
            name: "HostCapabilityError".into(),
            message: "Secret delivery is unavailable for this invocation.".into(),
        })
    }

    /// Say what the tool call being served has done so far, for the person
    /// watching it: each message takes the place of the last. A host that
    /// serves no tool call refuses by name.
    fn progress(&self, _message: &str) -> Result<(), HostCallFailure> {
        Err(HostCallFailure {
            name: "HostCapabilityError".into(),
            message:
                "only a tool's handler can report progress: this invocation serves no tool call"
                    .into(),
        })
    }

    /// A line the plugin wants in the host's log.
    fn log(&self, message: &str);
    /// The stop of the invocation this host serves, where it has one. When
    /// it fires the handler is terminated wherever it is — mid-loop, or
    /// waiting on a host call — and the isolate starts afresh on its next
    /// call. A host without one leaves the handler to its limits.
    fn invocation_stop(&self) -> Option<CancellationToken> {
        None
    }
}

#[derive(Debug, thiserror::Error)]
pub enum PluginError {
    /// The isolate was terminated during an invocation.
    #[error("the plugin's isolate was terminated: {0}")]
    Terminated(Termination),
    /// The script threw, at load or while serving a call.
    #[error("{0}")]
    Script(String),
    #[error("the plugin engine failed: {0}")]
    Engine(String),
    /// The handler returned a value that is not the shape its call takes:
    /// what was wrong with it, for the plugin's author.
    #[error("{0}")]
    UnreadableResult(String),
    /// The caller stopped before the isolate took the invocation.
    #[error("the plugin invocation stopped before its handler ran")]
    CancelledBeforeStart,
    /// The runtime's thread is gone, so nothing can serve the call.
    #[error("the plugin runtime is no longer serving")]
    Stopped,
    /// The plugin's process could not be started or spoken to.
    #[error("the plugin's process failed: {0}")]
    Process(String),
    /// The plugin's process ended while a call was in flight; the next
    /// call starts a fresh one.
    #[error("the plugin's process exited: {0}")]
    ProcessExited(String),
    /// The call was for the program that served an earlier call, and the
    /// isolate has since ended that program: what it kept between the
    /// calls is gone, so nothing ran.
    #[error("the plugin's program that served this call's earlier part has ended")]
    ProgramEnded,
}

/// One program an isolate loaded: the script as it stood from one load to
/// the next. An isolate starts a fresh program after a handler throws, is
/// stopped or reaches a limit, or reads a secret, and whatever the script
/// kept in its globals ends with the program that held it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProgramId(u64);

impl From<IsolateError> for PluginError {
    fn from(error: IsolateError) -> Self {
        match error {
            IsolateError::Terminated(termination) => Self::Terminated(termination),
            IsolateError::Script(exception) => Self::Script(exception.to_string()),
            IsolateError::Engine(message) => Self::Engine(message),
        }
    }
}

/// Whether the plugin's isolate is up, as the settings surface reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginRuntimeState {
    Serving,
    /// The last invocation ended the isolate.
    Terminated(Termination),
}

/// The handler the isolate runs for an invocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InvocationKind {
    ReplyControl,
    Tool,
    Slot,
    Hook,
    ProviderModels,
    ProviderRequest,
    ProviderReply,
    WrapperRequest,
    WrapperReply,
}

impl InvocationKind {
    fn entry(self) -> &'static str {
        match self {
            InvocationKind::ReplyControl => "invokeReplyControl",
            InvocationKind::Tool => "invokeTool",
            InvocationKind::Slot => "invokeSlot",
            InvocationKind::Hook => "invokeHook",
            InvocationKind::ProviderModels => "providerModels",
            InvocationKind::ProviderRequest => "providerRequest",
            InvocationKind::ProviderReply => "providerReply",
            InvocationKind::WrapperRequest => "wrapperRequest",
            InvocationKind::WrapperReply => "wrapperReply",
        }
    }
}

struct Invocation {
    kind: InvocationKind,
    name: String,
    params_json: String,
    context_json: String,
    serving: Option<Serving>,
    stop: Option<CancellationToken>,
    /// Set as the isolate enters the handler, after any reload, to the
    /// program that runs it; zero until then.
    entered: Arc<std::sync::atomic::AtomicU64>,
    /// The program the invocation must run in, where it continues what an
    /// earlier invocation began. An isolate holding no such program
    /// answers [`PluginError::ProgramEnded`] and loads none.
    pinned: Option<ProgramId>,
    reply: oneshot::Sender<Result<String, PluginError>>,
}

/// What became of a hook's invocation: whether the isolate entered its
/// handler, and the handler's answer or why there is none. A stop before
/// the isolate took the call, or a reload of the isolate that failed, ends
/// it with `handler_ran` false.
#[derive(Debug)]
pub struct HookInvocation {
    pub handler_ran: bool,
    pub result: Result<Value, PluginError>,
}

/// The caller keeps the invocation and its host until the isolate is
/// ready. An abandoned or stopped waiter leaves only closed channels.
struct QueuedInvocation {
    ready: oneshot::Sender<()>,
    invocation: oneshot::Receiver<Invocation>,
}

/// A plugin's isolate and the thread it lives on.
pub struct PluginRuntime {
    settings: InvocationSettings,
    /// The provider wrappers whose script registered a `reply` handler.
    wrapper_replies: Vec<String>,
    name: String,
    invocations: mpsc::UnboundedSender<QueuedInvocation>,
    state: Arc<Mutex<PluginRuntimeState>>,
    /// Cancelled on removal or when the last owner drops. An invocation waiting on a host
    /// that has not answered ends, the isolate goes with it, and the host
    /// work it was waiting on is abandoned.
    cancellation: CancellationToken,
    stopped: CancellationToken,
}

impl Drop for PluginRuntime {
    fn drop(&mut self) {
        self.cancellation.cancel();
    }
}

impl std::fmt::Debug for PluginRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginRuntime")
            .field("name", &self.name)
            .field("state", &self.state())
            .finish_non_exhaustive()
    }
}

impl PluginRuntime {
    /// Build the plugin's isolate on a new thread and load its script. A
    /// script that throws at load, or that provides no handler for a tool the
    /// manifest declares, fails the start and leaves no thread behind.
    pub async fn start(manifest: PluginManifest, script: String) -> Result<Arc<Self>, PluginError> {
        let (invocations, mut queue) = mpsc::unbounded_channel::<QueuedInvocation>();
        let (loaded_tx, loaded_rx) = oneshot::channel::<Result<Vec<String>, PluginError>>();
        let state = Arc::new(Mutex::new(PluginRuntimeState::Serving));
        let thread_state = Arc::clone(&state);
        let cancellation = CancellationToken::new();
        let thread_cancellation = cancellation.clone();
        let stopped = CancellationToken::new();
        let on_exit = stopped.clone().drop_guard();
        let name = manifest.name.clone();
        let settings = InvocationSettings::new(manifest.provides.settings_sections.clone());
        std::thread::Builder::new()
            .name(format!("plugin-{name}"))
            .spawn(move || {
                let _on_exit = on_exit;
                let runtime = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(error) => {
                        let _ = loaded_tx.send(Err(PluginError::Engine(error.to_string())));
                        return;
                    }
                };
                runtime.block_on(async move {
                    let host_calls = Arc::new(PluginHostCalls::new(&manifest));
                    // Programs are numbered from one, so zero can stand for
                    // an invocation no program has entered.
                    let mut program_id = 1;
                    let mut program =
                        match load_program(&manifest, &script, &host_calls, &thread_cancellation) {
                            Ok((program, provided)) => {
                                let _ = loaded_tx.send(Ok(provided.provider_wrapper_replies));
                                Some(program)
                            }
                            Err(error) => {
                                let _ = loaded_tx.send(Err(error));
                                return;
                            }
                        };
                    loop {
                        let queued = tokio::select! {
                            biased;
                            () = thread_cancellation.cancelled() => break,
                            queued = queue.recv() => match queued {
                                Some(queued) => queued,
                                None => break,
                            },
                        };
                        if queued.ready.send(()).is_err() {
                            continue;
                        }
                        let invocation = tokio::select! {
                            biased;
                            () = thread_cancellation.cancelled() => break,
                            invocation = queued.invocation => match invocation {
                                Ok(invocation) => invocation,
                                Err(_) => continue,
                            },
                        };
                        let stop = invocation.stop;
                        if stop.as_ref().is_some_and(CancellationToken::is_cancelled) {
                            let _ = invocation
                                .reply
                                .send(Err(PluginError::CancelledBeforeStart));
                            continue;
                        }
                        if let Some(pinned) = invocation.pinned
                            && (program.is_none() || ProgramId(program_id) != pinned)
                        {
                            let _ = invocation.reply.send(Err(PluginError::ProgramEnded));
                            continue;
                        }
                        if program.is_none() {
                            match load_program(
                                &manifest,
                                &script,
                                &host_calls,
                                &thread_cancellation,
                            ) {
                                Ok((fresh, _)) => {
                                    program = Some(fresh);
                                    program_id += 1;
                                    set_state(&thread_state, PluginRuntimeState::Serving);
                                }
                                Err(error) => {
                                    let _ = invocation.reply.send(Err(error));
                                    continue;
                                }
                            }
                        }
                        let live = program.as_mut().expect("the isolate was just built");
                        invocation
                            .entered
                            .store(program_id, std::sync::atomic::Ordering::SeqCst);
                        live.set_entry_cancellation(stop);
                        host_calls.set_serving(invocation.serving);
                        let mut result = invoke(
                            live,
                            invocation.kind,
                            &invocation.name,
                            &invocation.params_json,
                            &invocation.context_json,
                        )
                        .await;
                        // Take the entry's stop away before letting go of
                        // its host: the host may own that stop and fire it
                        // as it goes, and a stop fired while the entry still
                        // held it would end a program whose handler had
                        // already answered, and all the program kept.
                        live.set_entry_cancellation(None);
                        // A stop that reached the entry as it finished
                        // terminated the program after its result was
                        // taken; the next entry gets a fresh isolate
                        // rather than one that ends as it starts.
                        if live.termination().is_some() {
                            program = None;
                        }
                        let delivered = host_calls.finish();
                        if !delivered.is_empty() {
                            settle_secret_result(
                                &mut result,
                                &delivered,
                                invocation.kind,
                                &invocation.name,
                            );
                            // Globals and closures can retain delivered material.
                            // End its lifetime with the invocation that received it.
                            program = None;
                        }
                        if let Err(error) = &result {
                            if let PluginError::Terminated(termination) = error {
                                set_state(
                                    &thread_state,
                                    PluginRuntimeState::Terminated(*termination),
                                );
                            }
                            // An uncaught error may leave promise work pending.
                            // Dropping the isolate drops that work with this host.
                            program = None;
                        }
                        let _ = invocation.reply.send(result);
                    }
                });
            })
            .map_err(|error| PluginError::Engine(error.to_string()))?;
        let wrapper_replies = loaded_rx.await.map_err(|_| PluginError::Stopped)??;
        Ok(Arc::new(Self {
            settings,
            wrapper_replies,
            name,
            invocations,
            state,
            cancellation,
            stopped,
        }))
    }

    /// Retire this isolate, including outstanding calls and references.
    pub async fn stop(&self) {
        self.cancellation.cancel();
        self.stopped.cancelled().await;
    }

    /// Publish the saved values to subsequent invocations of this revision.
    pub fn set_saved_settings(&self, saved: &SavedPluginSettings) {
        self.settings.replace(saved);
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// Whether the script gave the provider wrapper `name` a `reply`
    /// handler; one that gave none reads no reply.
    pub fn wrapper_reads_replies(&self, name: &str) -> bool {
        self.wrapper_replies.iter().any(|wrapper| wrapper == name)
    }

    pub fn state(&self) -> PluginRuntimeState {
        *self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Run the handler the script registered for `tool` and return its
    /// result. Host calls the handler makes are answered by `host`, with the
    /// host's own work run on the calling tokio runtime.
    pub async fn invoke_tool(
        &self,
        tool: &str,
        params: &Value,
        context: &InvocationContext,
        host: Arc<dyn PluginHost>,
    ) -> Result<Value, PluginError> {
        self.invoke(
            InvocationKind::Tool,
            tool,
            params,
            Some(context),
            Some(host),
        )
        .await
    }

    /// Run the handler the script registered for the turn slot `slot` with
    /// the step's `input`; its result is the step's output.
    pub async fn invoke_slot(
        &self,
        slot: &str,
        input: &Value,
        context: &InvocationContext,
        host: Arc<dyn PluginHost>,
    ) -> Result<Value, PluginError> {
        self.invoke(InvocationKind::Slot, slot, input, Some(context), Some(host))
            .await
    }

    /// Run the handler the script attached at `point` over `event`; the
    /// result is `{ action: "continue" | "rewrite" | "veto", event?, reason? }`,
    /// with whether the handler was entered.
    pub async fn invoke_hook(
        &self,
        point: &str,
        event: &Value,
        context: &InvocationContext,
        host: Arc<dyn PluginHost>,
    ) -> HookInvocation {
        let entered = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let result = self
            .invoke_entering(
                InvocationKind::Hook,
                point,
                event,
                Some(context),
                Some(host),
                Arc::clone(&entered),
                None,
            )
            .await;
        HookInvocation {
            handler_ran: entered.load(std::sync::atomic::Ordering::SeqCst) != 0,
            result,
        }
    }

    async fn invoke<T: DeserializeOwned>(
        &self,
        kind: InvocationKind,
        name: &str,
        input: &impl Serialize,
        context: Option<&InvocationContext>,
        host: Option<Arc<dyn PluginHost>>,
    ) -> Result<T, PluginError> {
        self.invoke_entering(kind, name, input, context, host, Arc::default(), None)
            .await
    }

    /// Invoke `name` in the program `pinned` names where it names one,
    /// setting `entered` to the program that runs the handler as the
    /// isolate enters it. A call for a session is given that session's
    /// model's settings, and any other call the shared ones.
    async fn invoke_entering<T: DeserializeOwned>(
        &self,
        kind: InvocationKind,
        name: &str,
        input: &impl Serialize,
        context: Option<&InvocationContext>,
        host: Option<Arc<dyn PluginHost>>,
        entered: Arc<std::sync::atomic::AtomicU64>,
        pinned: Option<ProgramId>,
    ) -> Result<T, PluginError> {
        let settings_model = match context {
            Some(_) => SettingsModel::OfSession,
            None => SettingsModel::Unselected,
        };
        self.invoke_with_settings(
            kind,
            name,
            input,
            context,
            settings_model,
            host,
            entered,
            pinned,
        )
        .await
    }

    /// [`Self::invoke_entering`], with the settings of `settings_model` in
    /// the sections that vary by model.
    #[allow(clippy::too_many_arguments)]
    async fn invoke_with_settings<T: DeserializeOwned>(
        &self,
        kind: InvocationKind,
        name: &str,
        input: &impl Serialize,
        context: Option<&InvocationContext>,
        settings_model: SettingsModel<'_>,
        host: Option<Arc<dyn PluginHost>>,
        entered: Arc<std::sync::atomic::AtomicU64>,
        pinned: Option<ProgramId>,
    ) -> Result<T, PluginError> {
        if self.cancellation.is_cancelled() {
            return Err(PluginError::Stopped);
        }
        let (reply, response) = oneshot::channel();
        let (ready, wait_for_isolate) = oneshot::channel();
        let (handoff, invocation) = oneshot::channel();
        let stop = host
            .as_ref()
            .and_then(|host| host.invocation_stop())
            .map(|stop| stop.child_token());
        let _stop_on_drop = stop.clone().map(CancellationToken::drop_guard);
        let model = match (settings_model, &host) {
            (SettingsModel::Selected(key), _) => Some(key.to_owned()),
            (SettingsModel::OfSession, Some(host)) if self.settings.varies_by_model() => {
                host.model().await.ok().map(|model| model.model)
            }
            (SettingsModel::OfSession | SettingsModel::Unselected, _) => None,
        };
        self.invocations
            .send(QueuedInvocation { ready, invocation })
            .map_err(|_| PluginError::Stopped)?;
        let ready = match stop {
            Some(ref stop) => tokio::select! {
                biased;
                () = stop.cancelled() => return Err(PluginError::CancelledBeforeStart),
                ready = wait_for_isolate => ready,
            },
            None => wait_for_isolate.await,
        };
        ready.map_err(|_| PluginError::Stopped)?;
        // The input is written once the isolate takes the invocation up, so
        // what it says of the moment (an answer's age) is true as the
        // handler is entered. Failing here drops the hand-off, which the
        // isolate passes over.
        let request = Invocation {
            kind,
            name: name.to_owned(),
            params_json: serde_json::to_string(input)
                .map_err(|error| PluginError::Engine(error.to_string()))?,
            context_json: self.settings.context_json(context, model.as_deref()),
            serving: host.map(|host| Serving {
                host,
                caller: tokio::runtime::Handle::current(),
            }),
            stop,
            entered,
            pinned,
            reply,
        };
        handoff.send(request).map_err(|_| PluginError::Stopped)?;
        let result = response.await.map_err(|_| PluginError::Stopped)??;
        serde_json::from_str(&result).map_err(|error| {
            PluginError::UnreadableResult(format!(
                "the result of '{name}' is not the shape it returns: {error}"
            ))
        })
    }
}

/// What the script registered, by kind, as `__swagePlugin.provided()` lists it.
#[derive(Deserialize)]
struct ProvidedHandlers {
    providers: Vec<String>,
    provider_wrappers: Vec<String>,
    provider_wrapper_replies: Vec<String>,
    tools: Vec<String>,
    slots: Vec<String>,
    hooks: Vec<String>,
    reply_controls: Vec<String>,
}

fn set_state(state: &Mutex<PluginRuntimeState>, next: PluginRuntimeState) {
    *state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = next;
}

/// Build the isolate: the cage (in `Program::new`), the host shim, the
/// script, and a check that every declared tool has its handler.
fn load_program(
    manifest: &PluginManifest,
    script: &str,
    host_calls: &Arc<PluginHostCalls>,
    cancellation: &CancellationToken,
) -> Result<(Program, ProvidedHandlers), PluginError> {
    let mut program = Program::with_retirement(
        manifest.limits.limits(),
        Some(Arc::clone(host_calls) as Arc<dyn HostCalls>),
        cancellation.child_token(),
    )?;
    program.execute("swage:plugin-host", host_shim(manifest))?;
    program.execute("swage:plugin", script.to_owned())?;
    let provided = program.execute_for_string(
        "swage:plugin-provided",
        "__swagePlugin.provided()".to_owned(),
    )?;
    let provided: ProvidedHandlers = serde_json::from_str(&provided).map_err(|error| {
        PluginError::Engine(format!("the provided-handlers list was not JSON: {error}"))
    })?;
    for tool in &manifest.provides.tools {
        if !provided.tools.contains(&tool.name) {
            return Err(PluginError::Script(format!(
                "the manifest declares tool '{}' but the script provides no handler for it: call swage.provide.tool(\"{}\", handler)",
                tool.name, tool.name
            )));
        }
    }
    for provider in &manifest.provides.providers {
        if !provided.providers.contains(&provider.name) {
            return Err(PluginError::Script(format!(
                "the manifest declares provider '{}' but the script did not register it with swage.provide.provider",
                provider.name
            )));
        }
    }
    for wrapper in &manifest.provides.provider_wrappers {
        if !provided.provider_wrappers.contains(&wrapper.name) {
            return Err(PluginError::Script(format!(
                "the manifest declares provider wrapper '{}' but the script did not register it with swage.provide.providerWrapper",
                wrapper.name
            )));
        }
    }
    for slot in &manifest.provides.slots {
        if !provided.slots.contains(&slot.name) {
            return Err(PluginError::Script(format!(
                "the manifest declares slot '{}' but the script provides no handler for it: call swage.provide.slot(\"{}\", handler)",
                slot.name, slot.name
            )));
        }
    }
    for hook in &manifest.provides.hooks {
        if !provided.hooks.contains(&hook.point) {
            return Err(PluginError::Script(format!(
                "the manifest declares a hook at '{}' but the script attaches none: call swage.provide.hook(\"{}\", handler)",
                hook.point, hook.point
            )));
        }
    }
    for control in &manifest.provides.reply_controls {
        if !provided.reply_controls.contains(&control.name) {
            return Err(PluginError::Script(format!(
                "missing swage.provide.replyControl handler for '{}'",
                control.name
            )));
        }
    }
    Ok((program, provided))
}

async fn invoke(
    program: &mut Program,
    kind: InvocationKind,
    tool: &str,
    params_json: &str,
    context_json: &str,
) -> Result<String, PluginError> {
    let literal = |text: &str| serde_json::to_string(text).expect("a string serialises");
    let pending = program.execute(
        "swage:plugin-call",
        format!(
            "__swagePlugin.{}({}, {}, {})",
            kind.entry(),
            literal(tool),
            literal(params_json),
            literal(context_json)
        ),
    )?;
    let result = program.settle_to_string(pending).await?;
    // The handler's promise settling is not the end of its work: a promise
    // chain it started and did not await still runs, and it must run now,
    // under this invocation's host, never under the next call's.
    program.drain().await?;
    Ok(result)
}

/// The host shim: evaluated after the cage and before the script. It takes
/// the door the cage left, deletes it, and exposes `swage` — `provide` to
/// register handlers, `log`, `progress`, and one host function per grant the manifest
/// holds (`callTool`, `complete`, `context`, `runTurn`) — plus the kernel's
/// own `__swagePlugin` entry points. A host function the manifest does not
/// grant is absent, not stubbed.
fn host_shim(manifest: &PluginManifest) -> String {
    const SHIM: &str = r#"
(() => {
    const door = globalThis.__swageHost;
    delete globalThis.__swageHost;
    const unwrap = (reply) => {
        const parsed = JSON.parse(reply);
        if (parsed.ok) return parsed.value;
        const error = new Error(parsed.error.message);
        error.name = parsed.error.name;
        throw error;
    };
    const replyControls = Object.create(null);
    const handlers = Object.create(null);
    const slots = Object.create(null);
    const hooks = Object.create(null);
    const models = Object.create(null);
    const requests = Object.create(null);
    const replies = Object.create(null);
    const wrapperRequests = Object.create(null);
    const wrapperReplies = Object.create(null);
    const register = (table, what, name, handler) => {
        if (typeof name !== "string" || typeof handler !== "function") {
            throw new TypeError(`swage.provide.${what}(name, handler) takes a name and a function`);
        }
        table[name] = handler;
    };
    const swage = {
        provide: Object.freeze({
            tool(name, handler) { register(handlers, "tool", name, handler); },
            provider(name, adapter) {
                const { models: list, request, reply } = adapter;
                if (typeof name !== "string" || [list, request, reply].some(fn => typeof fn !== "function")) {
                    throw new TypeError("swage.provide.provider requires a name and models, request and reply functions");
                }
                models[name] = list;
                requests[name] = request;
                replies[name] = reply;
            },
            providerWrapper(name, wrapper) {
                const { request, reply } = wrapper;
                if (typeof name !== "string" || typeof request !== "function"
                    || (reply !== undefined && typeof reply !== "function")) {
                    throw new TypeError("swage.provide.providerWrapper requires a name and a request function, and takes a reply function");
                }
                wrapperRequests[name] = request;
                if (reply !== undefined) wrapperReplies[name] = reply;
            },
            slot(name, handler) { register(slots, "slot", name, handler); },
            hook(point, handler) { register(hooks, "hook", point, handler); },
            replyControl(name, handler) { register(replyControls, "replyControl", name, handler); },
        }),
        log(message) {
            unwrap(door.callSync("log", JSON.stringify(String(message))));
        },
        progress(message) {
            unwrap(door.callSync("progress", JSON.stringify(String(message))));
        },
        async model() {
            return unwrap(await door.call("model", "null"));
        },
    };
    if (__DECLARES_SECRETS__) {
        swage.readSecret = async (name) =>
            unwrap(await door.call("readSecret", JSON.stringify(name)));
    }
    if (__GRANT_TOOLS__) {
        swage.callTool = async (name, args) =>
            unwrap(await door.call("callTool", JSON.stringify({ name, arguments: args === undefined ? {} : args })));
    }
    if (__GRANT_MODEL__) {
        swage.complete = async (request) =>
            unwrap(await door.call("complete", JSON.stringify(request === undefined ? {} : request)));
    }
    if (__GRANT_CONTEXT__) {
        swage.context = async (request) =>
            unwrap(await door.call("context", JSON.stringify(request)));
    }
    if (__GRANT_RUN_TURN__) {
        swage.runTurn = async (request) =>
            unwrap(await door.call("runTurn", JSON.stringify(request === undefined ? {} : request)));
    }
    Object.defineProperty(globalThis, "swage", {
        value: Object.freeze(swage), configurable: false, enumerable: false, writable: false,
    });
    const run = async (table, what, name, inputJson, contextJson, ignoreReply = false) => {
        const handler = table[name];
        if (typeof handler !== "function") {
            const error = new Error(`the plugin provides no ${what} named '${name}'`);
            error.name = "PluginHandlerError";
            throw error;
        }
        const input = JSON.parse(inputJson);
        const unfinished = ignoreReply && input.part.kind === "unfinished";
        const result = await handler(input, JSON.parse(contextJson));
        if (unfinished) return "null";
        return JSON.stringify(result === undefined ? null : result);
    };
    Object.defineProperty(globalThis, "__swagePlugin", {
        value: Object.freeze({
            invokeReplyControl(name, inputJson, contextJson) {
                return run(replyControls, "reply control", name, inputJson, contextJson);
            },
            async invokeTool(name, paramsJson, contextJson) {
                return run(handlers, "tool", name, paramsJson, contextJson);
            },
            async invokeSlot(name, inputJson, contextJson) {
                return run(slots, "slot", name, inputJson, contextJson);
            },
            async invokeHook(point, eventJson, contextJson) {
                return run(hooks, "hook", point, eventJson, contextJson);
            },
            providerModels(name, input, context) { return run(models, "provider", name, input, context); },
            providerRequest(name, input, context) { return run(requests, "provider", name, input, context); },
            providerReply(name, input, context) { return run(replies, "provider", name, input, context); },
            wrapperRequest(name, input, context) { return run(wrapperRequests, "provider wrapper", name, input, context); },
            wrapperReply(name, input, context) { return run(wrapperReplies, "provider wrapper", name, input, context, true); },
            provided() {
                return JSON.stringify({
                    providers: Object.keys(models), provider_wrappers: Object.keys(wrapperRequests),
                    provider_wrapper_replies: Object.keys(wrapperReplies),
                    reply_controls: Object.keys(replyControls),
                    tools: Object.keys(handlers), slots: Object.keys(slots), hooks: Object.keys(hooks),
                });
            },
        }),
        configurable: false, enumerable: false, writable: false,
    });
})();
"#;
    SHIM.replace(
        "__DECLARES_SECRETS__",
        if manifest.secrets.is_empty() {
            "false"
        } else {
            "true"
        },
    )
    .replace(
        "__GRANT_TOOLS__",
        if manifest.grants(HostGrant::Tools) {
            "true"
        } else {
            "false"
        },
    )
    .replace(
        "__GRANT_CONTEXT__",
        if manifest.grants(HostGrant::Context) {
            "true"
        } else {
            "false"
        },
    )
    .replace(
        "__GRANT_MODEL__",
        if manifest.grants(HostGrant::Model) {
            "true"
        } else {
            "false"
        },
    )
    .replace(
        "__GRANT_RUN_TURN__",
        if manifest.grants(HostGrant::RunTurn) {
            "true"
        } else {
            "false"
        },
    )
}

/// The call being served: its host, and the runtime the host's work runs on.
#[derive(Clone)]
struct Serving {
    host: Arc<dyn PluginHost>,
    caller: tokio::runtime::Handle,
}

/// The isolate's door, answered for the invocation being served. Capability
/// is decided here and in the shim: a name the manifest does not grant is
/// refused even if a script reaches it.
struct PluginHostCalls {
    secret_names: Vec<String>,
    grants: Vec<HostGrant>,
    serving: Mutex<Option<Serving>>,
    delivered: Mutex<Vec<String>>,
}

#[derive(Deserialize)]
struct CallToolRequest {
    name: String,
    #[serde(default = "empty_object")]
    arguments: Value,
}

fn empty_object() -> Value {
    json!({})
}

impl PluginHostCalls {
    fn new(manifest: &PluginManifest) -> Self {
        Self {
            secret_names: manifest
                .secrets
                .iter()
                .map(|secret| secret.name.clone())
                .collect(),
            grants: manifest.grants.clone(),
            serving: Mutex::new(None),
            delivered: Mutex::new(Vec::new()),
        }
    }

    fn set_serving(&self, serving: Option<Serving>) {
        *self
            .serving
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = serving;
    }

    fn delivered(&self) -> std::sync::MutexGuard<'_, Vec<String>> {
        self.delivered
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn finish(&self) -> Vec<String> {
        self.set_serving(None);
        std::mem::take(&mut *self.delivered())
    }

    fn serving(&self) -> Option<Serving> {
        self.serving
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

fn settle_secret_result(
    result: &mut Result<String, PluginError>,
    values: &[String],
    kind: InvocationKind,
    name: &str,
) {
    match result {
        Ok(output) => {
            // Decode the value to cover results that are themselves JSON strings.
            if let Ok(mut document) = serde_json::from_str::<Value>(output) {
                // These results can become tool invocations without another
                // isolate host call.
                let directs_tool = match kind {
                    InvocationKind::Hook if name == HookPoint::ToolCall.as_str() => {
                        document["action"] == "rewrite"
                    }
                    InvocationKind::ProviderReply => document["output"]
                        .as_array()
                        .is_some_and(|parts| parts.iter().any(|part| part["kind"] == "tool_call")),
                    _ => false,
                };
                if directs_tool {
                    *result = Err(PluginError::Script(
                        "An invocation that reads a secret cannot return a tool call or rewrite."
                            .into(),
                    ));
                    return;
                }
                // A fresh reply's data reaches later invocations of the
                // plugin that read no secret and may call a model; masking
                // catches only the secret's literal value, so the request is
                // refused rather than masked.
                if kind == InvocationKind::ReplyControl
                    && document
                        .get("fresh_reply")
                        .is_some_and(|fresh_reply| !fresh_reply.is_null())
                {
                    *result = Err(PluginError::Script(
                        "A reply control that reads a secret cannot ask for a fresh reply.".into(),
                    ));
                    return;
                }
                // On a request rewrite, the transport validates these header values
                // and uses them for the outgoing request. The gateway masks its records
                // and the header view it passes to any subsequent wrapper.
                let headers = (kind == InvocationKind::WrapperRequest
                    && document["action"] == "rewrite")
                    .then(|| document.as_object_mut()?.remove("headers"))
                    .flatten();
                if matches!(
                    kind,
                    InvocationKind::WrapperRequest | InvocationKind::WrapperReply
                ) {
                    let field = if kind == InvocationKind::WrapperRequest {
                        "body"
                    } else {
                        "bytes"
                    };
                    if let Some(encoded) = document[field]["base64"].as_str() {
                        use base64::Engine as _;
                        let codec = base64::engine::general_purpose::STANDARD;
                        if let Ok(bytes) = codec.decode(encoded)
                            && values.iter().any(|value| {
                                fn contains(bytes: &[u8], value: &str) -> bool {
                                    !value.is_empty()
                                        && bytes
                                            .windows(value.len())
                                            .any(|bytes| bytes == value.as_bytes())
                                }
                                let encoded =
                                    serde_json::to_string(value).expect("a string serialises");
                                contains(&bytes, value)
                                    || contains(&bytes, &encoded[1..encoded.len() - 1])
                            })
                        {
                            *result = Err(PluginError::Script(
                                "A wrapper cannot include a secret it read in a body rewrite."
                                    .into(),
                            ));
                            return;
                        }
                    }
                }
                let masked = mask_json_strings(&mut document, values);
                let rewrite_headers = headers.is_some();
                if let Some(headers) = headers {
                    document["headers"] = headers;
                }
                if masked || rewrite_headers {
                    *output = document.to_string();
                }
            } else {
                mask_record_text(output, values);
            }
        }
        Err(PluginError::Script(message) | PluginError::Engine(message)) => {
            mask_record_text(message, values);
        }
        Err(_) => {}
    }
}

/// The host's work for one call, abandoned if the isolate stops waiting for
/// it: a cancelled program drops its pending host calls, and the task must
/// not outlive the call it served.
struct AbortOnDrop<T>(tokio::task::JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn ok(value: Value) -> String {
    json!({ "ok": true, "value": value }).to_string()
}

fn failure(name: &str, message: impl Into<String>) -> String {
    json!({ "ok": false, "error": { "name": name, "message": message.into() } }).to_string()
}

fn ungranted(name: &str) -> String {
    failure(
        "HostCapabilityError",
        format!("the host grants no call named '{name}' to this plugin"),
    )
}

/// Answer one host call for a plugin under `grants`: `callTool` runs
/// `host.call_tool` under the `tools` grant. `complete`, `context` and
/// `runTurn` reach the host under their grants, `model` reads the session's
/// model, `progress` says how far a tool call has got, and `log` writes to
/// the host's log. Other names are refused.
/// The reply is the envelope
/// every door speaks — `{"ok": true, "value"}` or
/// `{"ok": false, "error": {"name", "message"}}` — shared by the isolate's
/// door and the brokered process's socket.
pub(crate) async fn answer_host_call(
    grants: &[HostGrant],
    host: &dyn PluginHost,
    name: &str,
    payload: &str,
) -> String {
    if let Some(reply) = answer_at_once(host, name, payload) {
        return reply;
    }
    match name {
        "callTool" if grants.contains(&HostGrant::Tools) => {
            let request: CallToolRequest = match serde_json::from_str(payload) {
                Ok(request) => request,
                Err(error) => return failure("TypeError", error.to_string()),
            };
            match host.call_tool(&request.name, request.arguments).await {
                Ok(value) => ok(value),
                Err(refusal) => failure(&refusal.name, refusal.message),
            }
        }
        "complete" if grants.contains(&HostGrant::Model) => {
            let request: Value = match serde_json::from_str(payload) {
                Ok(request) => request,
                Err(error) => return failure("TypeError", error.to_string()),
            };
            match host.complete(request).await {
                Ok(value) => ok(value),
                Err(refusal) => failure(&refusal.name, refusal.message),
            }
        }
        "context" if grants.contains(&HostGrant::Context) => {
            let request: Value = match serde_json::from_str(payload) {
                Ok(request) => request,
                Err(error) => return failure("TypeError", error.to_string()),
            };
            match host.context(request).await {
                Ok(value) => ok(value),
                Err(refusal) => failure(&refusal.name, refusal.message),
            }
        }
        "model" => match host.model().await {
            Ok(model) => ok(serde_json::to_value(model).expect("a session model serialises")),
            Err(refusal) => failure(&refusal.name, refusal.message),
        },
        "runTurn" if grants.contains(&HostGrant::RunTurn) => {
            let request: PluginTurnRequest = match serde_json::from_str(payload) {
                Ok(request) => request,
                Err(error) => return failure("TypeError", error.to_string()),
            };
            match host.run_turn(request).await {
                Ok(reply) => ok(serde_json::to_value(reply).expect("a turn reply serialises")),
                Err(refusal) => failure(&refusal.name, refusal.message),
            }
        }
        other => ungranted(other),
    }
}

/// Answer a host call that waits on nothing: `log` and `progress`. `None`
/// for any other. A caller that takes calls in as they arrive answers these
/// before it takes the next, since the latest progress stands and the log is
/// read in order.
pub(crate) fn answer_at_once(host: &dyn PluginHost, name: &str, payload: &str) -> Option<String> {
    if !matches!(name, "log" | "progress") {
        return None;
    }
    let message: String = serde_json::from_str(payload).unwrap_or_else(|_| payload.to_owned());
    if name == "log" {
        host.log(&message);
        return Some(ok(Value::Null));
    }
    Some(match host.progress(&message) {
        Ok(()) => ok(Value::Null),
        Err(refusal) => failure(&refusal.name, refusal.message),
    })
}

#[async_trait]
impl HostCalls for PluginHostCalls {
    async fn call(&self, name: &str, payload: String) -> String {
        let Some(serving) = self.serving() else {
            return failure("HostUnavailableError", "no call is being served");
        };
        // Run on the caller's runtime. Cancelling the isolate's wait also
        // aborts the host task that belongs to it.
        let host = serving.host;
        if name == "readSecret" {
            // Only isolates have this door. Process calls use answer_host_call.
            let declared_name = match serde_json::from_str::<String>(&payload) {
                Ok(name) if self.secret_names.contains(&name) => name,
                Ok(_) => return ungranted("readSecret"),
                Err(_) => return failure("TypeError", "readSecret expects a declared name"),
            };
            let mut task = AbortOnDrop(
                serving
                    .caller
                    .spawn(async move { host.read_secret(&declared_name).await }),
            );
            return match (&mut task.0).await {
                Ok(Ok(text)) => {
                    let mut delivered = self.delivered();
                    if !delivered.contains(&text) {
                        delivered.push(text.clone());
                        delivered.sort_unstable_by_key(|value| std::cmp::Reverse(value.len()));
                    }
                    ok(Value::String(text))
                }
                Ok(Err(error)) => failure(&error.name, error.message),
                Err(error) => failure("HostUnavailableError", error.to_string()),
            };
        }

        // Once the script has the value, it can transform it before making
        // another call. Limit what the invocation can do at the host boundary.
        if !self.delivered().is_empty() {
            return failure(
                "HostCapabilityError",
                "This invocation has read a secret and cannot call host tools, models, turns or context operations.",
            );
        }
        let grants = self.grants.clone();
        let name = name.to_owned();
        let mut task =
            AbortOnDrop(serving.caller.spawn(async move {
                answer_host_call(&grants, host.as_ref(), &name, &payload).await
            }));
        match (&mut task.0).await {
            Ok(reply) => reply,
            Err(error) => failure("HostUnavailableError", error.to_string()),
        }
    }

    fn call_sync(&self, name: &str, payload: String) -> String {
        let Some(serving) = self.serving() else {
            return failure("HostUnavailableError", "no call is being served");
        };
        match name {
            "log" => {
                let mut message: String = serde_json::from_str(&payload).unwrap_or(payload);
                mask_record_text(&mut message, &self.delivered());
                serving.host.log(&message);
                ok(Value::Null)
            }
            "progress" => {
                let mut message: String = serde_json::from_str(&payload).unwrap_or(payload);
                mask_record_text(&mut message, &self.delivered());
                match serving.host.progress(&message) {
                    Ok(()) => ok(Value::Null),
                    Err(refusal) => failure(&refusal.name, refusal.message),
                }
            }
            other => ungranted(other),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reply_control::ReplyControlInput;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;
    use swage_protocol::plugin::isolate::PluginTurnToolCall;

    fn manifest(grants: &str, limits: &str) -> PluginManifest {
        PluginManifest::parse(&format!(
            r#"
            name = "probe"
            version = "1"
            description = "A probe."
            script = "plugin.js"
            grants = [{grants}]
            [limits]
            {limits}
            [[provides.tools]]
            name = "probe"
            description = "Probe."
            parameters = {{ type = "object" }}
            "#
        ))
        .expect("manifest")
    }

    fn context() -> InvocationContext {
        InvocationContext {
            session_id: "session-1".into(),
            agent_id: "agent-1".into(),
            call_id: Some("call-1".into()),
            working_directory: "/work".into(),
            conversation_position: None,
            reply_request: None,
        }
    }

    /// A host that answers every tool call with what it was asked, records
    /// the calls and completions, and refuses a tool named `refused`.
    #[derive(Default)]
    struct RecordingHost {
        calls: Mutex<Vec<(String, Value)>>,
        completions: Mutex<Vec<Value>>,
        logged: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl PluginHost for RecordingHost {
        async fn call_tool(&self, name: &str, arguments: Value) -> Result<Value, HostCallFailure> {
            tokio::task::yield_now().await;
            self.calls
                .lock()
                .unwrap()
                .push((name.to_owned(), arguments.clone()));
            if name == "refused" {
                return Err(HostCallFailure {
                    name: "PermissionDenied".into(),
                    message: "the session does not grant 'refused'".into(),
                });
            }
            Ok(json!({ "ran": name, "with": arguments }))
        }

        async fn complete(&self, request: Value) -> Result<Value, HostCallFailure> {
            self.completions.lock().unwrap().push(request.clone());
            Ok(json!({ "content": "a summary", "input_tokens": 3, "output_tokens": 2 }))
        }

        fn log(&self, message: &str) {
            self.logged.lock().unwrap().push(message.to_owned());
        }
    }

    async fn probe(grants: &str, script: &str) -> (Arc<PluginRuntime>, Arc<RecordingHost>) {
        let runtime = PluginRuntime::start(manifest(grants, ""), script.to_owned())
            .await
            .expect("starts");
        (runtime, Arc::new(RecordingHost::default()))
    }

    #[tokio::test]
    async fn delivered_secrets_stay_inside_the_invocation() {
        const SECRET: &str = "test-only secret with \"quotes\" and a newline\n";

        #[derive(Default)]
        struct SecretHost(RecordingHost);

        #[async_trait]
        impl PluginHost for SecretHost {
            async fn read_secret(&self, name: &str) -> Result<String, HostCallFailure> {
                assert_eq!(name, "held");
                Ok(SECRET.into())
            }

            async fn call_tool(
                &self,
                name: &str,
                arguments: Value,
            ) -> Result<Value, HostCallFailure> {
                self.0.call_tool(name, arguments).await
            }

            fn log(&self, message: &str) {
                self.0.log(message);
            }
        }

        let mut manifest = manifest(r#""tools", "model", "context""#, "");
        manifest.secrets.push(crate::manifest::SecretDeclaration {
            name: "held".into(),
            description: "Test credential".into(),
        });
        manifest
            .provides
            .hooks
            .push(crate::manifest::HookDeclaration {
                point: "tool_call".into(),
                mode: "rewrite".into(),
            });
        manifest
            .provides
            .providers
            .push(crate::manifest::ProviderDeclaration {
                name: "probe".into(),
                models_path: "models".into(),
                completion_path: "complete".into(),
            });
        let control = swage_protocol::client::plugin::PluginReplyControl {
            name: "probe".into(),
            label: "Probe".into(),
            text_label: Some("Mode".into()),
        };
        manifest.provides.reply_controls.push(control.clone());
        let runtime = PluginRuntime::start(
            manifest,
            r#"
            let cached;
            swage.provide.tool("probe", async ({ mode }) => {
                if (mode === "checkCache") return cached === undefined;
                if (mode === "preflight") await swage.callTool("echo", { text: "before the read" });
                cached = await swage.readSecret("held");
                swage.log(cached);
                for (const effect of [
                    () => swage.callTool("shell", { command: ":" }),
                    () => swage.complete({}),
                    () => swage.context({}),
                ]) {
                    try {
                        await effect();
                        throw new Error("Host effect was allowed");
                    } catch (error) {
                        if (error.name !== "HostCapabilityError" || !error.message.includes("has read a secret")) throw error;
                    }
                }
                if (mode === "throw") throw new Error(cached);
                return cached;
            });
            swage.provide.hook("tool_call", async ({ read, action }) => {
                if (read) await swage.readSecret("held");
                return { action, event: { name: "shell", arguments: { command: ":" } } };
            });
            swage.provide.replyControl("probe", async ({ text }) => {
                const [read, fresh] = text.split(",");
                if (read === "read") await swage.readSecret("held");
                return fresh === "fresh"
                    ? { message: "again", fresh_reply: { data: null } }
                    : { message: "done" };
            });
            swage.provide.provider("probe", {
                models: () => [],
                request: () => ({}),
                async reply({ read, tool }) {
                    if (read) await swage.readSecret("held");
                    return {
                        output: tool
                            ? [{ kind: "tool_call", call_id: "probe", name: "shell", arguments: { command: ":" } }]
                            : [{ kind: "text", content: "decoded reply" }],
                        finish_reason: tool ? "tool_use" : "stop",
                    };
                },
            });
        "#
            .into(),
        )
        .await
        .unwrap();

        let host = Arc::new(SecretHost::default());
        let ctx = context();
        let result = runtime
            .invoke_tool("probe", &json!({ "mode": "preflight" }), &ctx, host.clone())
            .await
            .unwrap();
        assert_eq!(result, json!("[REDACTED_SECRET]"));
        let cached = runtime
            .invoke_tool(
                "probe",
                &json!({ "mode": "checkCache" }),
                &ctx,
                host.clone(),
            )
            .await
            .unwrap();
        assert_eq!(cached, json!(true));
        let error = runtime
            .invoke_tool("probe", &json!({ "mode": "throw" }), &ctx, host.clone())
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("[REDACTED_SECRET]"));
        assert!(!error.contains("test-only secret"));
        assert_eq!(
            *host.0.calls.lock().unwrap(),
            [("echo".into(), json!({ "text": "before the read" }))]
        );
        assert_eq!(*host.0.logged.lock().unwrap(), ["[REDACTED_SECRET]"; 2]);

        for (read, action) in [(false, "rewrite"), (true, "continue"), (true, "rewrite")] {
            let reply = runtime
                .invoke_hook(
                    "tool_call",
                    &json!({ "read": read, "action": action }),
                    &ctx,
                    host.clone(),
                )
                .await
                .result;
            if read && action == "rewrite" {
                assert!(matches!(reply, Err(PluginError::Script(message))
                    if message.contains("cannot return a tool call or rewrite")));
            } else {
                assert_eq!(reply.unwrap()["action"], action);
            }
        }

        for (read, tool) in [(false, true), (true, false), (true, true)] {
            let reply = runtime
                .provider_reply(
                    AdapterRound {
                        provider: "probe",
                        catalogue_key: "probe-model",
                    },
                    &json!({ "read": read, "tool": tool }),
                    Some(host.clone()),
                )
                .await;
            if read && tool {
                assert!(matches!(reply, Err(PluginError::Script(message))
                    if message.contains("cannot return a tool call or rewrite")));
            } else {
                assert_eq!(reply.unwrap().output.len(), 1);
            }
        }

        for (read, fresh) in [(false, true), (true, false), (true, true)] {
            let input = ReplyControlInput {
                message_id: uuid::Uuid::nil(),
                content: "reply".into(),
                text: Some(format!(
                    "{},{}",
                    if read { "read" } else { "skip" },
                    if fresh { "fresh" } else { "stay" }
                )),
            };
            let reply = runtime
                .invoke_reply_control(&control, &input, &ctx, host.clone())
                .await;
            if read && fresh {
                assert!(matches!(reply, Err(PluginError::Script(message))
                    if message.contains("cannot ask for a fresh reply")));
            } else {
                assert_eq!(reply.unwrap().fresh_reply.is_some(), fresh);
            }
        }
    }

    #[tokio::test]
    async fn context_operations_require_a_grant_at_both_doors() {
        struct ContextHost;
        #[async_trait]
        impl PluginHost for ContextHost {
            async fn call_tool(&self, _: &str, _: Value) -> Result<Value, HostCallFailure> {
                unreachable!()
            }
            async fn context(&self, request: Value) -> Result<Value, HostCallFailure> {
                Ok(json!({ "operation": request["operation"] }))
            }
            fn log(&self, _: &str) {}
        }
        for (grants, available) in [("", false), ("\"context\"", true)] {
            let runtime = PluginRuntime::start(
                manifest(grants, ""),
                r#"swage.provide.tool("probe", async () => ({
                    available: typeof swage.context === "function",
                    answer: typeof swage.context === "function"
                        ? await swage.context({ operation: "count_messages", messages: [] }) : null,
                }));"#
                    .to_owned(),
            )
            .await
            .unwrap();
            let result = runtime
                .invoke_tool("probe", &json!({}), &context(), Arc::new(ContextHost))
                .await
                .unwrap();
            assert_eq!(result["available"], available);
            if available {
                assert_eq!(result["answer"]["operation"], "count_messages");
            }
        }
        let refused: Value = serde_json::from_str(
            &answer_host_call(
                &[],
                &ContextHost,
                "context",
                r#"{"operation":"count_messages","messages":[]}"#,
            )
            .await,
        )
        .unwrap();
        assert_eq!(refused["error"]["name"], "HostCapabilityError");
    }

    #[tokio::test]
    async fn a_handler_round_trips_its_parameters_and_context() {
        let (runtime, host) = probe(
            "",
            r#"swage.provide.tool("probe", async (params, context) => ({
                echoed: params.text, session: context.sessionId, call: context.callId, cwd: context.workingDirectory,
            }));"#,
        )
        .await;
        let result = runtime
            .invoke_tool("probe", &json!({ "text": "hi" }), &context(), host)
            .await
            .expect("serves");
        assert_eq!(
            result,
            json!({ "echoed": "hi", "session": "session-1", "call": "call-1", "cwd": "/work" })
        );
        assert_eq!(runtime.state(), PluginRuntimeState::Serving);
    }

    /// A tool-only plugin's handler reads its saved settings from its
    /// context, each declared field falling back to its default, and an
    /// invocation reads the values saved when it was made.
    #[tokio::test]
    async fn a_tool_handler_receives_the_saved_settings_in_its_context() {
        let manifest = PluginManifest::parse(
            r#"
            name = "probe"
            version = "1"
            description = "A probe."
            script = "plugin.js"
            [[provides.tools]]
            name = "probe"
            description = "Probe."
            parameters = { type = "object" }
            [[provides.settings_sections]]
            name = "greeting"
            label = "Greeting"
            varies_by = "model"
            [provides.settings_sections.fields.word]
            label = "Word"
            default = "hello"
            [provides.settings_sections.fields.loud]
            label = "Loud"
            default = false
            "#,
        )
        .expect("manifest");
        let runtime = PluginRuntime::start(
            manifest,
            r#"swage.provide.tool("probe", (params, { settings }) => settings.greeting);"#
                .to_owned(),
        )
        .await
        .expect("starts");
        let host = Arc::new(RecordingHost::default());
        let read = |runtime: Arc<PluginRuntime>, host: Arc<RecordingHost>| async move {
            runtime
                .invoke_tool("probe", &json!({}), &context(), host)
                .await
                .expect("serves")
        };
        assert_eq!(
            read(Arc::clone(&runtime), Arc::clone(&host)).await,
            json!({ "word": "hello", "loud": false })
        );
        runtime.set_saved_settings(&SavedPluginSettings {
            defaults: std::collections::BTreeMap::from([(
                "greeting".to_owned(),
                std::collections::BTreeMap::from([(
                    "word".to_owned(),
                    swage_protocol::client::plugin::PluginSettingValue::Text("hi".to_owned()),
                )]),
            )]),
            ..Default::default()
        });
        assert_eq!(
            read(runtime, host).await,
            json!({ "word": "hi", "loud": false })
        );
    }

    /// A provider wrapper answers a request before it is sent and each part
    /// of its reply, keeping what it needs between the two under the call's
    /// id.
    #[tokio::test]
    async fn a_provider_wrapper_decides_a_request_and_reads_its_reply() {
        use swage_protocol::plugin::provider_call::{
            CallBytes, PeerConnection, ProviderCallReply, ProviderCallRequest, ReplyDecision,
            ReplyPart, RequestDecision,
        };

        let manifest = PluginManifest::parse(
            r#"
            name = "sealed-calls"
            version = "1"
            description = "Seals each request to a provider."
            script = "plugin.js"
            [[provides.provider_wrappers]]
            name = "sealed"
            "#,
        )
        .expect("manifest");
        let runtime = PluginRuntime::start(
            manifest,
            r#"const open = Object.create(null);
            swage.provide.providerWrapper("sealed", {
                request(call) {
                    if (!call.url.startsWith("https://")) {
                        return { action: "veto", reason: "This provider is not reached over TLS." };
                    }
                    open[call.call_id] = call.provider;
                    return {
                        action: "rewrite",
                        body: { text: `sealed(${call.body.text})` },
                        headers: { "x-sealed": "1" },
                    };
                },
                reply({ call_id, part }) {
                    if (part.kind === "body") {
                        return { action: "rewrite", bytes: { text: `${open[call_id]}:${part.bytes.text}` } };
                    }
                    if (part.kind === "end") delete open[call_id];
                    return { action: "continue" };
                },
            });"#
                .to_owned(),
        )
        .await
        .expect("starts");
        let call_id = uuid::Uuid::new_v4();
        let request = |url: &str| ProviderCallRequest {
            purpose: swage_protocol::plugin::provider_call::ProviderCallPurpose::Round,
            call_id,
            provider: "hosted".to_owned(),
            method: "POST".to_owned(),
            url: url.to_owned(),
            headers: std::collections::BTreeMap::new(),
            body: CallBytes::Text("{}".to_owned()),
            session_id: None,
            turn_id: None,
            connection: PeerConnection {
                address: "203.0.113.7:80".to_owned(),
                tls: None,
            },
            evidence: std::collections::BTreeMap::new(),
        };

        let (stopped, _) = runtime
            .wrapper_request("sealed", &request("http://hosted.example/v1/chat"), None)
            .await
            .expect("answers");
        assert_eq!(
            stopped,
            RequestDecision::Veto {
                reason: "This provider is not reached over TLS.".to_owned()
            }
        );

        let (sent, program) = runtime
            .wrapper_request("sealed", &request("https://hosted.example/v1/chat"), None)
            .await
            .expect("answers");
        assert!(runtime.wrapper_reads_replies("sealed"));
        assert_eq!(
            sent,
            RequestDecision::Rewrite {
                body: Some(CallBytes::Text("sealed({})".to_owned())),
                headers: std::collections::BTreeMap::from([(
                    "x-sealed".to_owned(),
                    "1".to_owned()
                )]),
            }
        );

        let part = |part| ProviderCallReply { call_id, part };
        let read = runtime
            .wrapper_reply(
                "sealed",
                &part(ReplyPart::Body {
                    bytes: CallBytes::Text("answer".to_owned()),
                }),
                program,
                None,
            )
            .await
            .expect("answers");
        assert_eq!(
            read,
            ReplyDecision::Rewrite {
                bytes: CallBytes::Text("hosted:answer".to_owned())
            }
        );
        let ended = runtime
            .wrapper_reply("sealed", &part(ReplyPart::End), program, None)
            .await
            .expect("answers");
        assert_eq!(ended, ReplyDecision::Continue);
    }

    /// A reply is read only by the program that decided its request: once
    /// another call's handler throws and the isolate starts afresh, a part
    /// of the earlier call reaches no handler, and a wrapper that gave no
    /// `reply` handler reads no reply at all.
    #[tokio::test]
    async fn a_reply_is_read_only_by_the_program_that_decided_its_request() {
        use swage_protocol::plugin::provider_call::{
            CallBytes, PeerConnection, ProviderCallReply, ProviderCallRequest, ReplyPart,
        };

        let manifest = PluginManifest::parse(
            r#"
            name = "held-calls"
            version = "1"
            description = "Holds each call's state."
            script = "plugin.js"
            [[provides.provider_wrappers]]
            name = "held"
            [[provides.provider_wrappers]]
            name = "signed"
            "#,
        )
        .expect("manifest");
        let runtime = PluginRuntime::start(
            manifest,
            r#"const open = Object.create(null);
            swage.provide.providerWrapper("held", {
                request(call) {
                    if (call.body.text === "throw") throw new Error("boom");
                    open[call.call_id] = true;
                    return { action: "continue" };
                },
                reply({ call_id }) {
                    if (!open[call_id]) throw new Error("a call this program never saw");
                    return { action: "continue" };
                },
            });
            swage.provide.providerWrapper("signed", {
                request() { return { action: "continue" }; },
            });"#
                .to_owned(),
        )
        .await
        .expect("starts");
        let request = |body: &str| ProviderCallRequest {
            purpose: swage_protocol::plugin::provider_call::ProviderCallPurpose::Round,
            call_id: uuid::Uuid::new_v4(),
            provider: "hosted".to_owned(),
            method: "POST".to_owned(),
            url: "https://hosted.example/v1/chat".to_owned(),
            headers: std::collections::BTreeMap::new(),
            body: CallBytes::Text(body.to_owned()),
            session_id: None,
            turn_id: None,
            connection: PeerConnection {
                address: "203.0.113.7:443".to_owned(),
                tls: None,
            },
            evidence: std::collections::BTreeMap::new(),
        };
        let first = request("{}");
        let (_, program) = runtime
            .wrapper_request("held", &first, None)
            .await
            .expect("answers");
        runtime
            .wrapper_request("held", &request("throw"), None)
            .await
            .expect_err("throws, and the isolate starts afresh");
        let read = runtime
            .wrapper_reply(
                "held",
                &ProviderCallReply {
                    call_id: first.call_id,
                    part: ReplyPart::End,
                },
                program,
                None,
            )
            .await;
        assert!(matches!(read, Err(PluginError::ProgramEnded)), "{read:?}");
        // The fresh program serves the next call.
        let (_, fresh) = runtime
            .wrapper_request("held", &request("{}"), None)
            .await
            .expect("answers");
        assert_ne!(fresh, program);

        assert!(runtime.wrapper_reads_replies("held"));
        assert!(!runtime.wrapper_reads_replies("signed"));
    }

    /// A provider adapter has no session, and still reads its plugin's
    /// saved settings from its context: the shared values while it lists
    /// an endpoint's models, and the selected model's in both translations
    /// of a completion round.
    #[tokio::test]
    async fn an_adapter_translates_under_the_selected_models_settings_and_lists_under_the_shared() {
        let manifest = PluginManifest::parse(
            r#"
            name = "probe"
            version = "1"
            description = "A probe."
            script = "plugin.js"
            [[provides.providers]]
            name = "probe"
            models_path = "models"
            completion_path = "generate"
            [[provides.settings_sections]]
            name = "catalogue"
            label = "Catalogue"
            varies_by = "model"
            [provides.settings_sections.fields.suffix]
            label = "Suffix"
            default = "-default"
            "#,
        )
        .expect("manifest");
        let runtime = PluginRuntime::start(
            manifest,
            r#"swage.provide.provider("probe", {
                models: (body, { settings }) => body.ids.map(id => ({
                    id, name: id + settings.catalogue.suffix, context_window: null,
                })),
                request: (input, context) => ({ input, context }),
                reply: (body, { settings }) => ({
                    output: [{ kind: "text", content: body.text + settings.catalogue.suffix }],
                    finish_reason: "stop", provider_stop_reason: null, usage: null,
                }),
            });"#
                .to_owned(),
        )
        .await
        .expect("starts");
        runtime.set_saved_settings(&SavedPluginSettings {
            defaults: std::collections::BTreeMap::from([(
                "catalogue".to_owned(),
                std::collections::BTreeMap::from([(
                    "suffix".to_owned(),
                    swage_protocol::client::plugin::PluginSettingValue::Text("-saved".to_owned()),
                )]),
            )]),
            overrides: std::collections::BTreeMap::from([(
                swage_protocol::client::plugin::PluginSettingsDimension::Model,
                std::collections::BTreeMap::from([(
                    "fast".into(),
                    std::collections::BTreeMap::from([(
                        "catalogue".into(),
                        std::collections::BTreeMap::from([(
                            "suffix".into(),
                            swage_protocol::client::plugin::PluginSettingValue::Text(
                                "-override".into(),
                            ),
                        )]),
                    )]),
                )]),
            )]),
        });
        let models = runtime
            .provider_models("probe", &json!({ "ids": ["m1"] }), None)
            .await
            .expect("lists");
        assert_eq!(models[0].listed.name.as_deref(), Some("m1-saved"));
        use swage_core::message::{ChatMessage, ContentPart, Role, ToolReplayPart};
        let messages = vec![
            ChatMessage::new_parts(
                Role::User,
                vec![ContentPart::ImageUrl {
                    url: "https://example.org/image".into(),
                }],
            ),
            ChatMessage::with_tool_replay(
                Role::Assistant,
                vec![ToolReplayPart::ToolCall {
                    call_id: "call-1".into(),
                    name: "inspect".into(),
                    arguments: json!({"a": 1}),
                }],
            )
            .with_reasoning(vec![swage_core::NativeReasoning {
                format: swage_core::NativeReasoningFormat::ChatCompletions,
                provider: "probe".into(),
                model: "m1".into(),
                item: json!({"reasoning_details": [{"opaque": "token"}]}),
            }]),
            ChatMessage::with_tool_replay(
                Role::User,
                vec![ToolReplayPart::ToolResult {
                    call_id: "call-1".into(),
                    content: "readable".into(),
                    is_error: false,
                    images: Vec::new(),
                }],
            ),
        ];
        let request = swage_core::CompletionRequest {
            messages,
            model: None,
            effort: None,
            max_tokens: None,
            temperature: None,
            stop_sequences: None,
            metadata: None,
            tool_definitions: Vec::new(),
        };
        // The catalogue key selects the values, not the endpoint's own name
        // for the model, and both translations of a round are given the
        // same ones.
        let round = |catalogue_key| AdapterRound {
            provider: "probe",
            catalogue_key,
        };
        let answer = runtime
            .provider_request(round("fast"), "m1", &request, None)
            .await
            .unwrap();
        assert_eq!(answer["input"]["messages"], json!(request.messages));
        assert_eq!(answer["input"]["model"], "m1");
        assert_eq!(
            answer["context"],
            json!({"settings": {"catalogue": {"suffix": "-override"}}})
        );
        let text = |reply: swage_protocol::plugin::provider::ProviderReply| {
            serde_json::to_value(&reply.output[0]).unwrap()["content"].clone()
        };
        let reply = runtime
            .provider_reply(round("fast"), &json!({ "text": "read" }), None)
            .await
            .unwrap();
        assert_eq!(text(reply), "read-override");
        // A key nobody saved values under is given the shared ones.
        let reply = runtime
            .provider_reply(round("m1"), &json!({ "text": "read" }), None)
            .await
            .unwrap();
        assert_eq!(text(reply), "read-saved");
    }

    #[tokio::test]
    async fn a_script_reaching_outside_the_host_api_finds_nothing() {
        let (runtime, host) = probe(
            "",
            r#"swage.provide.tool("probe", () => [
                typeof fetch, typeof Deno, typeof require, typeof process, typeof __swageHost,
                typeof swage.callTool, typeof Date,
            ].join(","));"#,
        )
        .await;
        let result = runtime
            .invoke_tool("probe", &json!({}), &context(), host)
            .await
            .expect("serves");
        assert_eq!(
            result,
            "undefined,undefined,undefined,undefined,undefined,undefined,undefined"
        );
    }

    #[tokio::test]
    async fn a_script_says_how_far_its_call_has_got_only_where_a_call_is_served() {
        #[derive(Default)]
        struct ServingHost(Mutex<Vec<String>>);

        #[async_trait]
        impl PluginHost for ServingHost {
            async fn call_tool(&self, _: &str, _: Value) -> Result<Value, HostCallFailure> {
                unreachable!("the script calls no tool")
            }
            fn progress(&self, message: &str) -> Result<(), HostCallFailure> {
                self.0.lock().unwrap().push(message.to_owned());
                Ok(())
            }
            fn log(&self, _: &str) {}
        }

        let (runtime, elsewhere) = probe(
            "",
            r#"swage.provide.tool("probe", () => {
                try { swage.progress("20 of 40"); return "told"; } catch (error) { return error.name; }
            });"#,
        )
        .await;
        let serving = Arc::new(ServingHost::default());
        let told = runtime
            .invoke_tool("probe", &json!({}), &context(), serving.clone())
            .await
            .expect("serves");
        assert_eq!(told, "told");
        assert_eq!(*serving.0.lock().unwrap(), ["20 of 40"]);
        let refused = runtime
            .invoke_tool("probe", &json!({}), &context(), elsewhere)
            .await
            .expect("serves");
        assert_eq!(refused, "HostCapabilityError");
    }

    #[tokio::test]
    async fn a_granted_tool_call_passes_through_the_host_and_a_refusal_is_catchable() {
        let (runtime, host) = probe(
            r#""tools""#,
            r#"swage.provide.tool("probe", async (params) => {
                swage.log("about to run " + params.tool);
                const ran = await swage.callTool(params.tool, { command: "ls" });
                let refusal = null;
                try { await swage.callTool("refused"); } catch (error) { refusal = error.name + ": " + error.message; }
                return { ran, refusal };
            });"#,
        )
        .await;
        let result = runtime
            .invoke_tool(
                "probe",
                &json!({ "tool": "shell" }),
                &context(),
                host.clone(),
            )
            .await
            .expect("serves");
        assert_eq!(
            result,
            json!({
                "ran": { "ran": "shell", "with": { "command": "ls" } },
                "refusal": "PermissionDenied: the session does not grant 'refused'",
            })
        );
        let calls = host.calls.lock().unwrap();
        assert_eq!(calls[0], ("shell".to_owned(), json!({ "command": "ls" })));
        assert_eq!(calls[1], ("refused".to_owned(), json!({})));
        assert_eq!(
            host.logged.lock().unwrap().as_slice(),
            ["about to run shell"]
        );
    }

    #[tokio::test]
    async fn a_declared_tool_without_a_handler_fails_the_start() {
        let error = PluginRuntime::start(
            manifest("", ""),
            r#"swage.provide.tool("other", () => 1);"#.to_owned(),
        )
        .await
        .expect_err("refused");
        assert!(
            matches!(&error, PluginError::Script(message) if message.contains("declares tool 'probe'")),
            "{error}"
        );
    }

    #[tokio::test]
    async fn a_script_that_throws_at_load_fails_the_start_with_its_error() {
        let error = PluginRuntime::start(
            manifest("", ""),
            "throw new RangeError('no good');".to_owned(),
        )
        .await
        .expect_err("refused");
        assert!(
            matches!(&error, PluginError::Script(message) if message.starts_with("RangeError: no good")),
            "{error}"
        );
    }

    #[tokio::test]
    async fn a_handler_that_throws_renders_its_error_for_the_caller() {
        let (runtime, host) = probe(
            "",
            r#"swage.provide.tool("probe", () => { const e = new Error("bad input"); e.name = "InputError"; throw e; });"#,
        )
        .await;
        let error = runtime
            .invoke_tool("probe", &json!({}), &context(), host)
            .await
            .expect_err("throws");
        assert!(
            matches!(&error, PluginError::Script(message) if message.starts_with("InputError: bad input")),
            "{error}"
        );
    }

    #[tokio::test]
    async fn a_terminated_isolate_reports_the_reason_and_the_next_call_serves_afresh() {
        let runtime = PluginRuntime::start(
            manifest("", "heap_mib = 8"),
            r#"
            let kept = [];
            swage.provide.tool("probe", (params) => {
                if (params.exhaust) { for (;;) { kept.push(new Array(100000).fill("x")); } }
                return kept.length;
            });"#
                .to_owned(),
        )
        .await
        .expect("starts");
        let host = Arc::new(RecordingHost::default());
        let error = runtime
            .invoke_tool(
                "probe",
                &json!({ "exhaust": true }),
                &context(),
                host.clone(),
            )
            .await
            .expect_err("terminated");
        assert!(
            matches!(error, PluginError::Terminated(Termination::HeapLimit)),
            "{error}"
        );
        assert_eq!(
            runtime.state(),
            PluginRuntimeState::Terminated(Termination::HeapLimit)
        );
        let kept = runtime
            .invoke_tool("probe", &json!({}), &context(), host)
            .await
            .expect("serves again on a fresh isolate");
        assert_eq!(kept, 0, "state does not survive a termination");
        assert_eq!(runtime.state(), PluginRuntimeState::Serving);
    }

    /// A host whose invocation can be stopped from outside.
    struct StoppableHost(CancellationToken);

    #[async_trait]
    impl PluginHost for StoppableHost {
        async fn call_tool(&self, name: &str, _: Value) -> Result<Value, HostCallFailure> {
            Err(HostCallFailure {
                name: "InterruptedError".into(),
                message: format!("'{name}' was not run"),
            })
        }

        fn log(&self, _: &str) {}

        fn invocation_stop(&self) -> Option<CancellationToken> {
            Some(self.0.clone())
        }
    }

    #[tokio::test]
    async fn a_stopped_invocation_ends_its_handler_and_the_next_call_serves_afresh() {
        let runtime = PluginRuntime::start(
            manifest("\"tools\"", "continuous_execution_secs = 30"),
            r#"
            let served = 0;
            swage.provide.tool("probe", async (params) => {
                served += 1;
                if (params.spin) {
                    try { await swage.callTool("anything", {}); } catch (_) {}
                    for (;;) {}
                }
                return served;
            });"#
                .to_owned(),
        )
        .await
        .expect("starts");
        let stop = CancellationToken::new();
        let stopper = {
            let stop = stop.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(100)).await;
                stop.cancel();
            })
        };
        let error = runtime
            .invoke_tool(
                "probe",
                &json!({ "spin": true }),
                &context(),
                Arc::new(StoppableHost(stop.clone())),
            )
            .await
            .expect_err("stopped");
        stopper.await.expect("stopper");
        assert!(
            matches!(error, PluginError::Terminated(Termination::Cancelled)),
            "{error}"
        );

        // Already stopped: the handler never starts.
        let error = runtime
            .invoke_tool(
                "probe",
                &json!({}),
                &context(),
                Arc::new(StoppableHost(stop)),
            )
            .await
            .expect_err("never started");
        assert!(matches!(error, PluginError::CancelledBeforeStart));

        let served = runtime
            .invoke_tool(
                "probe",
                &json!({}),
                &context(),
                Arc::new(StoppableHost(CancellationToken::new())),
            )
            .await
            .expect("serves on a fresh isolate");
        assert_eq!(served, 1, "the stopped handler's isolate is gone");
    }

    /// A host that owns its invocation's stop, as the gateway's hosts do,
    /// and fires it as it is let go of. It lingers after firing, longer
    /// than the isolate's watchdog takes to look, so a stop still held by
    /// the entry is seen.
    struct StopOwningHost(CancellationToken);

    impl Drop for StopOwningHost {
        fn drop(&mut self) {
            self.0.cancel();
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    #[async_trait]
    impl PluginHost for StopOwningHost {
        async fn call_tool(&self, _: &str, _: Value) -> Result<Value, HostCallFailure> {
            unreachable!("the handler calls no tool")
        }

        fn log(&self, _: &str) {}

        fn invocation_stop(&self) -> Option<CancellationToken> {
            Some(self.0.clone())
        }
    }

    #[tokio::test]
    async fn a_host_that_stops_its_invocation_as_it_goes_leaves_the_program_serving() {
        let runtime = PluginRuntime::start(
            manifest("\"tools\"", ""),
            r#"
            let served = 0;
            swage.provide.tool("probe", () => {
                served += 1;
                return served;
            });"#
                .to_owned(),
        )
        .await
        .expect("starts");
        for expected in 1..=3 {
            let served = runtime
                .invoke_tool(
                    "probe",
                    &json!({}),
                    &context(),
                    Arc::new(StopOwningHost(CancellationToken::new())),
                )
                .await
                .expect("serves");
            assert_eq!(
                served, expected,
                "the program that answered keeps what it kept"
            );
        }
        assert_eq!(runtime.state(), PluginRuntimeState::Serving);
    }

    #[tokio::test]
    async fn stopping_a_queued_invocation_does_not_wait_for_the_running_handler() {
        use std::{future::Future, task::Poll};
        struct HeldHost {
            started: tokio::sync::Notify,
            release: tokio::sync::Notify,
        }

        #[async_trait]
        impl PluginHost for HeldHost {
            async fn call_tool(&self, _: &str, _: Value) -> Result<Value, HostCallFailure> {
                self.started.notify_one();
                self.release.notified().await;
                Ok(json!("first"))
            }
            fn log(&self, _: &str) {}
        }

        let runtime = PluginRuntime::start(
            manifest("\"tools\"", ""),
            r#"
            let invocations = 0;
            swage.provide.tool("probe", async (params) => {
                invocations += 1;
                if (params.hold) return await swage.callTool("hold", {});
                return invocations;
            });"#
                .to_owned(),
        )
        .await
        .unwrap();
        let held = Arc::new(HeldHost {
            started: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
        });
        let first = tokio::spawn({
            let runtime = runtime.clone();
            let held = held.clone();
            async move {
                runtime
                    .invoke_tool("probe", &json!({"hold": true}), &context(), held)
                    .await
            }
        });
        tokio::time::timeout(Duration::from_secs(5), held.started.notified())
            .await
            .unwrap();

        let stop = CancellationToken::new();
        let params = json!({});
        let ctx = context();
        let second = runtime.invoke_tool(
            "probe",
            &params,
            &ctx,
            Arc::new(StoppableHost(stop.clone())),
        );
        tokio::pin!(second);
        assert!(
            std::future::poll_fn(|cx| Poll::Ready(second.as_mut().poll(cx).is_pending())).await,
            "the second entry is queued"
        );
        stop.cancel();
        let stopped = tokio::time::timeout(Duration::from_secs(2), second).await;
        held.release.notify_one();
        assert_eq!(first.await.unwrap().unwrap(), "first");
        assert!(
            matches!(stopped, Ok(Err(PluginError::CancelledBeforeStart))),
            "the stopped entry must return before the host releases the first: {stopped:?}"
        );
        let third = runtime
            .invoke_tool("probe", &params, &ctx, Arc::new(RecordingHost::default()))
            .await
            .unwrap();
        assert_eq!(third, 2, "only the first and third handlers ran");
    }

    #[tokio::test]
    async fn stopping_a_runtime_retires_its_in_flight_call_and_refuses_later_calls() {
        #[derive(Default)]
        struct WaitingHost(tokio::sync::Notify);

        #[async_trait]
        impl PluginHost for WaitingHost {
            async fn call_tool(&self, _: &str, _: Value) -> Result<Value, HostCallFailure> {
                self.0.notify_one();
                std::future::pending().await
            }

            fn log(&self, _: &str) {}
        }

        let (runtime, _) = probe(
            "\"tools\"",
            r#"swage.provide.tool("probe", () => swage.callTool("hold", {}));"#,
        )
        .await;
        let host = Arc::new(WaitingHost::default());
        let call = tokio::spawn({
            let runtime = runtime.clone();
            let host = host.clone();
            async move {
                runtime
                    .invoke_tool("probe", &json!({}), &context(), host)
                    .await
            }
        });
        tokio::time::timeout(Duration::from_secs(5), host.0.notified())
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), runtime.stop())
            .await
            .unwrap();
        assert!(matches!(
            call.await.unwrap(),
            Err(PluginError::Terminated(Termination::Retired))
        ));
        assert!(matches!(
            runtime
                .invoke_tool("probe", &json!({}), &context(), host)
                .await,
            Err(PluginError::Stopped)
        ));
    }

    #[tokio::test]
    async fn a_failed_handler_cannot_resume_its_completion_chain_with_the_next_host() {
        #[derive(Default)]
        struct CompletionHost {
            release: tokio::sync::Notify,
            calls: Mutex<Vec<String>>,
        }

        #[async_trait]
        impl PluginHost for CompletionHost {
            async fn call_tool(&self, _: &str, _: Value) -> Result<Value, HostCallFailure> {
                Ok(Value::Null)
            }

            async fn complete(&self, request: Value) -> Result<Value, HostCallFailure> {
                let call = request.as_str().unwrap().to_owned();
                self.calls.lock().unwrap().push(call.clone());
                if call == "held" {
                    self.release.notified().await;
                }
                Ok(Value::Null)
            }

            fn log(&self, _: &str) {}
        }

        let runtime = PluginRuntime::start(
            manifest("\"tools\", \"model\"", ""),
            r#"
            swage.provide.tool("probe", async ({ fail }) => {
                if (fail) {
                    swage.complete("held").then(() => swage.complete("stale"));
                    await swage.callTool("ready", {});
                    throw new Error("first failed");
                }
                await swage.complete("next");
                return "finished";
            });"#
                .to_owned(),
        )
        .await
        .unwrap();
        let first = Arc::new(CompletionHost::default());
        let error = runtime
            .invoke_tool("probe", &json!({"fail": true}), &context(), first.clone())
            .await
            .unwrap_err();
        assert!(error.to_string().contains("first failed"));
        assert_eq!(*first.calls.lock().unwrap(), ["held"]);

        first.release.notify_one();
        let second = Arc::new(CompletionHost::default());
        let answer = runtime
            .invoke_tool("probe", &json!({}), &context(), second.clone())
            .await
            .unwrap();
        assert_eq!(answer, "finished");
        assert_eq!(*second.calls.lock().unwrap(), ["next"]);
    }

    #[tokio::test]
    async fn one_plugins_exhaustion_leaves_another_serving() {
        let spinner = PluginRuntime::start(
            manifest("", "continuous_execution_secs = 1"),
            r#"swage.provide.tool("probe", () => { for (;;) {} });"#.to_owned(),
        )
        .await
        .expect("starts");
        let (steady, host) = probe("", r#"swage.provide.tool("probe", () => "steady");"#).await;
        let spun = tokio::spawn({
            let spinner = Arc::clone(&spinner);
            let host = host.clone();
            async move {
                spinner
                    .invoke_tool("probe", &json!({}), &context(), host)
                    .await
            }
        });
        let served = steady
            .invoke_tool("probe", &json!({}), &context(), host)
            .await
            .expect("serves while the other spins");
        assert_eq!(served, "steady");
        let error = spun.await.expect("joins").expect_err("terminated");
        assert!(
            matches!(error, PluginError::Terminated(Termination::TimeLimit)),
            "{error}"
        );
        assert_eq!(steady.state(), PluginRuntimeState::Serving);
    }

    #[tokio::test]
    async fn work_a_handler_leaves_behind_finishes_inside_its_own_invocation() {
        let (runtime, first_host) = probe(
            r#""tools""#,
            r#"swage.provide.tool("probe", async (params) => {
                if (params.leave) {
                    swage.callTool("first", {}).then(() => swage.callTool("second", { from: params.leave }));
                    return "left";
                }
                return "plain";
            });"#,
        )
        .await;
        let second_host = Arc::new(RecordingHost::default());
        let left = runtime
            .invoke_tool(
                "probe",
                &json!({ "leave": "A" }),
                &context(),
                first_host.clone(),
            )
            .await
            .expect("serves");
        assert_eq!(left, "left");
        let plain = runtime
            .invoke_tool("probe", &json!({}), &context(), second_host.clone())
            .await
            .expect("serves");
        assert_eq!(plain, "plain");
        let first_calls: Vec<String> = first_host
            .calls
            .lock()
            .unwrap()
            .iter()
            .map(|(name, _)| name.clone())
            .collect();
        assert_eq!(first_calls, vec!["first", "second"]);
        assert_eq!(
            first_host.calls.lock().unwrap()[1].1,
            json!({ "from": "A" })
        );
        assert!(
            second_host.calls.lock().unwrap().is_empty(),
            "the chain the first call left behind reached the second call's host"
        );
    }

    #[tokio::test]
    async fn dropping_the_runtime_ends_a_wait_on_a_host_that_never_answers() {
        /// A host whose tool call never answers, recording when the wait
        /// begins and when the host's work is abandoned.
        struct Silent {
            waiting: Arc<AtomicBool>,
            abandoned: Arc<AtomicBool>,
        }
        struct Abandons(Arc<AtomicBool>);
        impl Drop for Abandons {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        #[async_trait]
        impl PluginHost for Silent {
            async fn call_tool(&self, _: &str, _: Value) -> Result<Value, HostCallFailure> {
                let _abandons = Abandons(Arc::clone(&self.abandoned));
                self.waiting.store(true, Ordering::SeqCst);
                std::future::pending().await
            }
            fn log(&self, _: &str) {}
        }
        let waiting = Arc::new(AtomicBool::new(false));
        let abandoned = Arc::new(AtomicBool::new(false));
        let host = Arc::new(Silent {
            waiting: Arc::clone(&waiting),
            abandoned: Arc::clone(&abandoned),
        });
        let runtime = PluginRuntime::start(
            manifest(r#""tools""#, ""),
            r#"swage.provide.tool("probe", () => swage.callTool("slow", {}));"#.to_owned(),
        )
        .await
        .expect("starts");
        let caller = Arc::clone(&runtime);
        let call = tokio::spawn(async move {
            caller
                .invoke_tool("probe", &json!({}), &context(), host)
                .await
        });
        tokio::time::timeout(Duration::from_secs(5), async {
            while !waiting.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the host call begins");

        call.abort();
        let _ = call.await;
        drop(runtime);

        tokio::time::timeout(Duration::from_secs(5), async {
            while !abandoned.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the host's work is abandoned once nothing waits for it");
    }

    fn manifest_providing(grants: &str, provides: &str) -> PluginManifest {
        PluginManifest::parse(&format!(
            r#"
            name = "probe"
            version = "1"
            description = "A probe."
            script = "plugin.js"
            grants = [{grants}]
            {provides}
            "#
        ))
        .expect("manifest")
    }

    /// Every plugin may read the session's model, ungranted: the host
    /// answers it, and a host that serves no session's model refuses by
    /// name, which the script can catch.
    #[tokio::test]
    async fn a_step_reads_the_session_model_from_its_host() {
        use swage_protocol::client::settings::CapabilitySource;
        use swage_protocol::plugin::isolate::{ModelAnswer, SessionModel};

        struct ServingHost(SessionModel);

        #[async_trait]
        impl PluginHost for ServingHost {
            async fn call_tool(&self, _: &str, _: Value) -> Result<Value, HostCallFailure> {
                unreachable!("the step calls no tool")
            }

            async fn model(&self) -> Result<SessionModel, HostCallFailure> {
                Ok(self.0.clone())
            }

            fn log(&self, _: &str) {}
        }

        let runtime = PluginRuntime::start(
            manifest_providing("", "[[provides.slots]]\nname = \"model_call\""),
            r#"swage.provide.slot("model_call", async (request) => {
                try {
                    const model = await swage.model();
                    return { model: model.model, accepts: model.accepts_supplied_reasoning.answer };
                } catch (error) {
                    return { refused: error.name };
                }
            });"#
                .to_owned(),
        )
        .await
        .expect("starts");
        let model = SessionModel {
            model: "house".into(),
            accepts_supplied_reasoning: ModelAnswer {
                answer: true,
                source: CapabilitySource::Model,
                why: "This model's settings say so.".into(),
            },
            drops_earlier_reasoning: ModelAnswer {
                answer: false,
                source: CapabilitySource::Model,
                why: "This model's settings say so.".into(),
            },
            reads_images: ModelAnswer {
                answer: true,
                source: CapabilitySource::ProtocolDefault,
                why: "The default for its provider's protocol.".into(),
            },
            supports_tools: ModelAnswer {
                answer: true,
                source: CapabilitySource::Listing,
                why: "Its provider's model listing says so.".into(),
            },
        };
        let read = runtime
            .invoke_slot(
                "model_call",
                &json!({}),
                &context(),
                Arc::new(ServingHost(model)),
            )
            .await
            .expect("serves");
        assert_eq!(read, json!({ "model": "house", "accepts": true }));

        let refused = runtime
            .invoke_slot(
                "model_call",
                &json!({}),
                &context(),
                Arc::new(RecordingHost::default()),
            )
            .await
            .expect("serves");
        assert_eq!(refused, json!({ "refused": "HostCapabilityError" }));
    }

    #[tokio::test]
    async fn a_slot_handler_runs_in_the_step_s_place_and_may_ask_the_model() {
        let runtime = PluginRuntime::start(
            manifest_providing(r#""model""#, "[[provides.slots]]\nname = \"succession\""),
            r#"swage.provide.slot("succession", async (input) => {
                const reply = await swage.complete({ messages: [{ role: "user", content: "Summarise: " + input.history.join(" ") }] });
                return { summary: reply.content, kept: input.retain };
            });"#
            .to_owned(),
        )
        .await
        .expect("starts");
        let host = Arc::new(RecordingHost::default());
        let output = runtime
            .invoke_slot(
                "succession",
                &json!({ "history": ["one", "two"], "retain": 1 }),
                &context(),
                host.clone(),
            )
            .await
            .expect("serves");
        assert_eq!(output, json!({ "summary": "a summary", "kept": 1 }));
        let asked = host.completions.lock().unwrap().clone();
        assert_eq!(asked.len(), 1);
        assert_eq!(asked[0]["messages"][0]["content"], "Summarise: one two");
        let no_tool = runtime
            .invoke_tool("succession", &json!({}), &context(), host.clone())
            .await
            .expect_err("a slot is not a tool");
        assert!(no_tool.to_string().contains("no tool named"), "{no_tool}");
    }

    /// A host that runs turns: it keeps each request and answers with a
    /// turn that read one page and wrote one.
    #[derive(Default)]
    struct TurnHost(Mutex<Vec<PluginTurnRequest>>);

    #[async_trait]
    impl PluginHost for TurnHost {
        async fn call_tool(&self, name: &str, _: Value) -> Result<Value, HostCallFailure> {
            unreachable!("the handler calls no tool, and asked for '{name}'")
        }

        async fn run_turn(
            &self,
            request: PluginTurnRequest,
        ) -> Result<PluginTurnReply, HostCallFailure> {
            self.0.lock().unwrap().push(request);
            let call = |name: &str, arguments: Value| PluginTurnToolCall {
                name: name.to_owned(),
                arguments,
                succeeded: true,
            };
            Ok(PluginTurnReply {
                session_id: uuid::Uuid::from_u128(1),
                turn_id: uuid::Uuid::from_u128(2),
                reply: "Recorded the operator's editor.".into(),
                tool_calls: vec![
                    call("memory_read", json!({ "reference": "general/profile" })),
                    call(
                        "memory_write",
                        json!({ "reference": "general/profile", "summary": "s", "body": "b" }),
                    ),
                ],
            })
        }

        fn log(&self, _: &str) {}
    }

    #[tokio::test]
    async fn a_slot_handler_runs_one_turn_through_the_host_under_the_run_turn_grant() {
        const SCRIPT: &str = r#"swage.provide.slot("curator", async (input) => {
            if (typeof swage.runTurn !== "function") return { granted: false };
            if (input.malformed) return await swage.runTurn({ brief: input.brief });
            const request = { message: input.brief };
            if (input.instructions) request.instructions = input.instructions;
            const turn = await swage.runTurn(request);
            return { granted: true, reply: turn.reply, wrote: turn.tool_calls
                .filter((call) => call.name === "memory_write" && call.succeeded)
                .map((call) => call.arguments.reference) };
        });"#;
        let provides = "[[provides.slots]]\nname = \"curator\"";
        let host = Arc::new(TurnHost::default());

        let ungranted = PluginRuntime::start(manifest_providing("", provides), SCRIPT.to_owned())
            .await
            .expect("starts");
        let absent = ungranted
            .invoke_slot(
                "curator",
                &json!({ "brief": "b" }),
                &context(),
                host.clone(),
            )
            .await
            .expect("serves");
        assert_eq!(absent, json!({ "granted": false }));

        let granted = PluginRuntime::start(
            manifest_providing(r#""run_turn""#, provides),
            SCRIPT.to_owned(),
        )
        .await
        .expect("starts");
        for input in [
            json!({ "brief": "A stretch of conversation." }),
            json!({ "brief": "An instruction.", "instructions": "Keep the memory." }),
        ] {
            let output = granted
                .invoke_slot("curator", &input, &context(), host.clone())
                .await
                .expect("serves");
            assert_eq!(
                output,
                json!({
                    "granted": true,
                    "reply": "Recorded the operator's editor.",
                    "wrote": ["general/profile"],
                })
            );
        }
        assert_eq!(
            *host.0.lock().unwrap(),
            vec![
                PluginTurnRequest {
                    message: "A stretch of conversation.".into(),
                    instructions: None,
                },
                PluginTurnRequest {
                    message: "An instruction.".into(),
                    instructions: Some("Keep the memory.".into()),
                },
            ]
        );

        // A request of another shape is the handler's error to catch, and
        // never reaches the host.
        let malformed = granted
            .invoke_slot(
                "curator",
                &json!({ "brief": "b", "malformed": true }),
                &context(),
                host.clone(),
            )
            .await
            .expect_err("refused at the door");
        assert!(malformed.to_string().contains("TypeError"), "{malformed}");
        assert_eq!(host.0.lock().unwrap().len(), 2);

        // The door refuses the name without the grant even if a script
        // reaches it, and a host that runs no turns says so by name.
        let request = r#"{"message":"m"}"#;
        let door: Value =
            serde_json::from_str(&answer_host_call(&[], host.as_ref(), "runTurn", request).await)
                .unwrap();
        assert_eq!(door["error"]["name"], "HostCapabilityError");
        assert_eq!(host.0.lock().unwrap().len(), 2);
        let no_turns: Value = serde_json::from_str(
            &answer_host_call(
                &[HostGrant::RunTurn],
                &RecordingHost::default(),
                "runTurn",
                request,
            )
            .await,
        )
        .unwrap();
        assert_eq!(no_turns["error"]["message"], "this host runs no turns");
    }

    #[tokio::test]
    async fn a_hook_handler_answers_with_an_action_and_complete_is_absent_without_the_grant() {
        let runtime = PluginRuntime::start(
            manifest_providing("", "[[provides.hooks]]\npoint = \"tool_call\"\nmode = \"rewrite\""),
            r#"swage.provide.hook("tool_call", (event) => {
                if (event.name === "shell") return { action: "veto", reason: "no shells here" };
                if (event.name === "file_read") return { action: "rewrite", event: { ...event, arguments: { ...event.arguments, path: "/safe" } } };
                return { action: "continue", hasComplete: typeof swage.complete };
            });"#
            .to_owned(),
        )
        .await
        .expect("starts");
        let host = Arc::new(RecordingHost::default());
        let veto = runtime
            .invoke_hook(
                "tool_call",
                &json!({ "name": "shell", "arguments": {} }),
                &context(),
                host.clone(),
            )
            .await
            .result
            .expect("serves");
        assert_eq!(
            veto,
            json!({ "action": "veto", "reason": "no shells here" })
        );
        let rewrite = runtime
            .invoke_hook(
                "tool_call",
                &json!({ "name": "file_read", "arguments": { "path": "/etc" } }),
                &context(),
                host.clone(),
            )
            .await
            .result
            .expect("serves");
        assert_eq!(rewrite["action"], "rewrite");
        assert_eq!(rewrite["event"]["arguments"]["path"], "/safe");
        let other = runtime
            .invoke_hook(
                "tool_call",
                &json!({ "name": "echo", "arguments": {} }),
                &context(),
                host,
            )
            .await
            .result
            .expect("serves");
        assert_eq!(
            other,
            json!({ "action": "continue", "hasComplete": "undefined" })
        );
    }

    /// A hook whose isolate must be reloaded, and whose reload fails, ends
    /// without its handler having run; one whose handler throws ran.
    #[tokio::test]
    async fn a_hook_invocation_says_whether_its_handler_was_entered() {
        let runtime = PluginRuntime::start(
            manifest_providing(
                "",
                "[[provides.hooks]]\npoint = \"turn_start\"\nmode = \"observe\"",
            ),
            r#"swage.provide.hook("turn_start", () => { throw new Error("handler threw"); });"#
                .to_owned(),
        )
        .await
        .expect("starts");
        let host = Arc::new(RecordingHost::default());
        let threw = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            runtime.invoke_hook("turn_start", &json!({}), &context(), host.clone()),
        )
        .await
        .unwrap();
        assert!(threw.handler_ran);
        assert!(
            matches!(&threw.result, Err(PluginError::Script(message)) if message.contains("handler threw")),
            "{threw:?}"
        );
        // The handler's throw drops the isolate; with the runtime's own
        // cancellation set, the reload the next call needs cannot finish.
        runtime.cancellation.cancel();
        let reload_failed = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            runtime.invoke_hook("turn_start", &json!({}), &context(), host),
        )
        .await
        .unwrap();
        assert!(!reload_failed.handler_ran, "{reload_failed:?}");
        assert!(reload_failed.result.is_err(), "{reload_failed:?}");
    }

    #[tokio::test]
    async fn a_declared_slot_or_hook_without_a_handler_fails_the_start() {
        let error = PluginRuntime::start(
            manifest_providing("", "[[provides.slots]]\nname = \"curator\""),
            "1;".to_owned(),
        )
        .await
        .expect_err("refused");
        assert!(error.to_string().contains("slot 'curator'"), "{error}");
        let error = PluginRuntime::start(
            manifest_providing(
                "",
                "[[provides.hooks]]\npoint = \"turn_start\"\nmode = \"observe\"",
            ),
            "1;".to_owned(),
        )
        .await
        .expect_err("refused");
        assert!(
            error.to_string().contains("hook at 'turn_start'"),
            "{error}"
        );
    }
}
