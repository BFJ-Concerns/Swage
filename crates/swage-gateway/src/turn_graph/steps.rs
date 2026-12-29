//! Added steps at a kernel site: a plugin or saved workflow that receives the
//! site's value as JSON before or after the body and returns it transformed.
//! Each visit is recorded as a `turn_graph_step` audit event under the
//! captured revision, whichever site it ran at.
//!
//! A step runs under its plugin's own grants, so it may read a secret its
//! serving revision is granted. What it returns goes on to a tool, a model
//! or another step, so a step that read one may not change which tool calls
//! run, and the record of every visit masks registered secret values.
//!
//! A step is handed a site's value with each registered secret value masked,
//! as the person and the record see it, whatever the site ([`StepSecrets`]).
//! What the step hands back unchanged is the site's own value: a part of its
//! return equal to the masked part it was handed goes on unmasked, so masking
//! changes nothing a step left alone. Where a step changed a list, a secret
//! goes back only into the item it came from (`restore_unchanged`). A tool
//! call the step sends to another tool than the model chose, or adds, goes
//! on with every registered secret value masked ([`StepSecrets::restore_calls`]).

use std::{
    collections::BTreeMap,
    sync::{Arc, OnceLock},
};

use serde_json::{Value, json};
use swage_config::model::ExperimentationConfig;
use swage_plugin::InvocationContext;
use swage_protocol::client::turn_graph::{StepFailureAction, StepFiller, StepPosition};
use swage_provider::LlmProvider;
use swage_storage::NewAuditEvent;
use swage_storage::model::StepFailureTelling;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{ActiveGraph, execution::StepInvocation};
use crate::plugin::slot::{ServingTurn, slot_for_draw, slot_variant};
use crate::state::AppState;

/// Which visit this was to a site entered repeatedly in one turn.
/// Tool records carry the round as well as the tool the model named.
#[derive(Clone, Copy)]
pub(crate) enum StepSource {
    Round(usize),
    ToolCall(Uuid),
}

/// What one step's record says beside its invocation.
pub(crate) struct StepRecord<'a> {
    pub source: Option<StepSource>,
    pub session_id: Uuid,
    pub turn_id: Uuid,
    /// The kernel site the step ran at, as its slot names it.
    pub site: &'a str,
    pub implementation: Option<&'a str>,
    pub fallback: Option<&'a str>,
    /// The location an added step was drawn at, where a trial can put one
    /// plugin in another's place there.
    pub location: Option<&'a str>,
    /// The value the step was given, where the record keeps it beside what
    /// the step returned.
    pub input: Option<&'a Value>,
    pub failures: Option<&'a StepFailurePolicy>,
    pub cancellation: Option<&'a CancellationToken>,
}

/// A reply's failure choices, bound to the graph in which the caller named them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StepFailurePlan {
    pub graph: Arc<ActiveGraph>,
    actions: BTreeMap<String, StepFailureAction>,
}

impl StepFailurePlan {
    pub(crate) fn validate(
        graph: Arc<ActiveGraph>,
        actions: BTreeMap<String, StepFailureAction>,
    ) -> Result<Option<Self>, String> {
        if actions.is_empty() {
            return Ok(None);
        }
        for id in actions.keys() {
            if !graph
                .graph
                .steps
                .iter()
                .any(|step| step.id == *id && step.position != StepPosition::Body)
            {
                return Err(format!(
                    "'{id}' is not an added step in the active turn graph"
                ));
            }
        }
        Ok(Some(Self { graph, actions }))
    }

    /// The action the caller chose for each step it named.
    pub(crate) fn actions(&self) -> &BTreeMap<String, StepFailureAction> {
        &self.actions
    }

    pub(crate) fn into_policy(self) -> Arc<StepFailurePolicy> {
        Arc::new(StepFailurePolicy {
            actions: self.actions,
            stopped: Arc::new(OnceLock::new()),
            settling: tokio::sync::Mutex::new(()),
        })
    }
}

/// The choices made by the caller of one reply, shared by every site it visits.
/// A required failure settles once.
#[derive(Default)]
pub(crate) struct StepFailurePolicy {
    actions: BTreeMap<String, StepFailureAction>,
    stopped: Arc<OnceLock<String>>,
    settling: tokio::sync::Mutex<()>,
}

impl StepFailurePolicy {
    pub(crate) fn stopped(&self) -> Option<&str> {
        self.stopped.get().map(String::as_str)
    }

    pub(crate) fn stop_reason(&self) -> Arc<OnceLock<String>> {
        Arc::clone(&self.stopped)
    }

    pub(crate) fn stop(&self, message: String) {
        let _ = self.stopped.set(message);
    }
}

/// Record one visit to a step. Registered secret values are masked in what
/// the record keeps; when they cannot be read, the step's values are left
/// out rather than kept unmasked.
pub(crate) async fn record_step(
    state: &AppState,
    call: StepInvocation<'_>,
    record: StepRecord<'_>,
    result: Result<Value, StepFailure>,
) -> Result<Option<String>, StepFailure> {
    let outcome = if result.is_ok() {
        "completed"
    } else {
        "failed"
    };
    let (result, failure) = match result {
        Ok(value) => (Some(value), None),
        Err(failure) => (None, Some(failure)),
    };
    let secrets = crate::turn::registered_secret_values(&state.secret_manager).await;
    let policy = record
        .failures
        .filter(|policy| failure.is_some() && policy.actions.contains_key(&call.step.id));
    let _settling = match policy {
        Some(policy) => Some(policy.settling.lock().await),
        None => None,
    };
    let action = policy
        .filter(|policy| {
            policy.stopped().is_none()
                && !record
                    .cancellation
                    .is_some_and(CancellationToken::is_cancelled)
        })
        .and_then(|policy| policy.actions.get(&call.step.id).copied());
    let mut notice = None;
    let mut stopped = None;
    let mut telling = None;
    if let (Some(action), Some(failure)) = (action, &failure) {
        let mut message = match secrets.as_ref().ok().and(failure.reason()) {
            Some(reason) if !reason.trim().is_empty() => reason.to_owned(),
            _ => "A step for this reply failed.".to_owned(),
        };
        if let Ok(values) = &secrets {
            swage_core::secret_masking::mask_record_text(&mut message, values);
        }
        telling = Some(match action {
            StepFailureAction::Report => StepFailureTelling::Notice(message.clone()),
            StepFailureAction::Stop => {
                stopped = Some(message.clone());
                StepFailureTelling::TurnFailure(message.clone())
            }
        });
        notice = Some(message);
    }
    let mut metadata = json!({
        "turn_id": record.turn_id,
        "input": record.input,
        "site": record.site,
        "revision": call.graph_revision,
        "step": call.step,
        "implementation": record.implementation,
        "fallback": record.fallback,
        "location": record.location,
        "outcome": outcome,
        "failure": failure.as_ref().map(ToString::to_string),
        "failure_action": action,
        "reported": telling.is_some(),
        "stopped": stopped.is_some(),
        "notice": notice,
        "result": result,
    });
    match record.source {
        Some(StepSource::Round(round)) => metadata["round"] = json!(round),
        Some(StepSource::ToolCall(id)) => metadata["tool_call_record_id"] = json!(id),
        None => {}
    }
    match secrets {
        Ok(values) => {
            swage_core::secret_masking::mask_json_strings(&mut metadata, &values);
        }
        Err(_) => {
            metadata["input"] = Value::Null;
            metadata["fallback"] = Value::Null;
            metadata["failure"] = Value::Null;
            metadata["result"] = Value::Null;
        }
    }
    let event = |metadata| NewAuditEvent {
        id: Uuid::new_v4().to_string(),
        session_id: Some(record.session_id),
        entity_kind: "turn_graph".into(),
        entity_id: call.step.id.clone(),
        event_kind: "turn_graph_step".into(),
        summary: format!("Turn graph step {outcome}"),
        metadata,
    };
    // A told failure and the event saying it was told are one write; where
    // that write fails, the event still records the visit, untold, beside a
    // gap in the turn's record.
    let unreported = match &telling {
        Some(telling) => match state
            .storage
            .record_told_step_failure(record.turn_id, telling, event(metadata.clone()))
            .await
        {
            Ok(()) => None,
            Err(error) => {
                tracing::warn!(%error, turn_id = %record.turn_id, "could not record step failure notice");
                let _ = crate::record_durability::record_reconstruction_gap(
                    state.storage.as_ref(),
                    Some(record.session_id),
                    record.turn_id,
                    "step failure notice",
                    &error,
                )
                .await;
                metadata["reported"] = json!(false);
                Some(metadata)
            }
        },
        None => Some(metadata),
    };
    if let Some(metadata) = unreported
        && let Err(error) = state.storage.create_audit_event(event(metadata)).await
    {
        // Reconstructive: the visit explains the turn, whose effects are
        // recorded separately. Write an explicit gap if the visit is lost.
        let detail = format!(
            "{} / {} / revision {}: {error}",
            record.site, call.step.id, call.graph_revision
        );
        if let Err(gap_error) = crate::record_durability::record_reconstruction_gap(
            state.storage.as_ref(),
            Some(record.session_id),
            record.turn_id,
            "turn graph step",
            &detail,
        )
        .await
        {
            tracing::error!(%gap_error, turn_id = %record.turn_id, "could not record the loss of a turn graph step");
            let message = "The turn's step record could not be saved.";
            if let Some(policy) = record.failures
                && !record
                    .cancellation
                    .is_some_and(CancellationToken::is_cancelled)
            {
                policy.stop(message.to_owned());
            }
            return Err(StepFailure::told(detail, message).for_step(&call.step.id));
        }
    }
    if let (Some(policy), Some(message)) = (policy, stopped) {
        policy.stop(message);
    }
    Ok(notice)
}

/// Why a step failed: the whole account its record keeps, and, where the
/// failure is the step's own word on the value it was given (a plugin's
/// thrown error, a return the site refused), that word alone. A site that
/// tells the person or the model why a step failed uses the public reason.
/// The internal account names the step and its filler.
#[derive(Debug, Clone)]
pub(crate) struct StepFailure {
    recorded: String,
    told: Option<String>,
    notice: Option<String>,
}

impl StepFailure {
    /// A failure of the machinery around the step, which says nothing the
    /// model can act on.
    pub(crate) fn host(recorded: impl Into<String>) -> Self {
        Self {
            recorded: recorded.into(),
            told: None,
            notice: None,
        }
    }

    /// A failure in the step's own words, kept under `recorded`.
    pub(crate) fn told(recorded: impl Into<String>, told: impl Into<String>) -> Self {
        Self {
            recorded: recorded.into(),
            told: Some(told.into()),
            notice: None,
        }
    }

    /// The step's own word on why it failed, where it gave one.
    pub(crate) fn reason(&self) -> Option<&str> {
        self.told.as_deref()
    }

    pub(crate) fn notice(&self) -> Option<&str> {
        self.notice.as_deref()
    }

    pub(crate) fn for_step(self, step: &str) -> Self {
        Self {
            recorded: format!("step '{step}': {}", self.recorded),
            ..self
        }
    }
}

impl std::fmt::Display for StepFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.recorded)
    }
}

/// A site's value as a step is handed it, each registered secret value
/// masked, beside the value itself, to which [`Self::restore`] returns what
/// the step left alone.
pub(crate) struct StepSecrets {
    original: Value,
    masked: Value,
    values: Arc<Vec<String>>,
}

impl StepSecrets {
    pub(crate) fn mask(state: &AppState, original: Value) -> Self {
        Self::mask_with(&state.storage.registered_secret_values(), original)
    }

    /// As [`Self::mask`], against the values `secrets` holds now.
    pub(crate) fn mask_with(secrets: &swage_core::RegisteredSecretValues, original: Value) -> Self {
        let values = secrets.current();
        let mut masked = original.clone();
        swage_core::secret_masking::mask_json_strings(&mut masked, &values);
        Self {
            original,
            masked,
            values,
        }
    }

    /// What the step is handed.
    pub(crate) fn masked(&self) -> &Value {
        &self.masked
    }

    /// `returned` with each part the step handed back as it was given put
    /// back as the site's own.
    pub(crate) fn restore(&self, returned: Value) -> Value {
        restore_unchanged(returned, &self.masked, &self.original)
    }

    /// [`Self::restore`] for a value that carries tool calls — a call
    /// itself (`{ name, arguments }`, with or without `call_id`) or a reply's
    /// `tool_calls` — where a call goes on to the tool it names. A call
    /// that names a tool other than the one the given call with its id
    /// named, or that the step added, goes on with every registered secret
    /// value in its arguments masked: no secret reaches a tool the model
    /// did not send it to, whether restored or written by the step.
    pub(crate) fn restore_calls(&self, returned: Value) -> Value {
        let mut restored = self.restore(returned);
        if is_call(&restored) {
            if restored.get("name") != self.masked.get("name") {
                self.mask_arguments(&mut restored);
            }
        } else if let Some(calls) = restored.get_mut("tool_calls").and_then(Value::as_array_mut) {
            let given: Vec<&Value> = self
                .masked
                .get("tool_calls")
                .and_then(Value::as_array)
                .map(|calls| calls.iter().collect())
                .unwrap_or_default();
            for call in calls.iter_mut().filter(|call| is_call(call)) {
                let sent_by_model = given.iter().any(|given| {
                    given.get("call_id") == call.get("call_id")
                        && given.get("name") == call.get("name")
                });
                if !sent_by_model {
                    self.mask_arguments(call);
                }
            }
        }
        restored
    }

    fn mask_arguments(&self, call: &mut Value) {
        if let Some(arguments) = call.get_mut("arguments") {
            swage_core::secret_masking::mask_json_strings(arguments, &self.values);
        }
    }
}

/// Whether `value` is a tool call: a tool's `name` beside its `arguments`.
fn is_call(value: &Value) -> bool {
    value.get("name").is_some_and(Value::is_string) && value.get("arguments").is_some()
}

/// `returned` with each part the step left as it was given put back as the
/// site's own: the parts of `masked` a step's return was taken from, beside
/// the same parts of `original`.
///
/// An object's fields are matched by name. An array's items carry no name, so
/// a returned item equal to one it was handed is that item, wherever the step
/// moved it; an item the step changed could have come from any item, and a
/// part of it goes back only where every item it could have come from held
/// the same value there. A secret therefore never lands in an item other than
/// its own: an item a step removed, reordered or changed does not lend its
/// secret to the item now in its place.
fn restore_unchanged(returned: Value, masked: &Value, original: &Value) -> Value {
    restore_from(returned, &[(masked, original)])
}

/// `returned` restored against every part it could have come from, as
/// `(masked, original)` pairs.
fn restore_from(returned: Value, sources: &[(&Value, &Value)]) -> Value {
    if sources.is_empty() {
        return returned;
    }
    if sources.iter().all(|(masked, _)| **masked == returned) {
        return agreed_original(sources).cloned().unwrap_or(returned);
    }
    match returned {
        Value::Object(fields) => {
            let objects: Option<Vec<_>> = sources
                .iter()
                .map(|(masked, original)| Some((masked.as_object()?, original.as_object()?)))
                .collect();
            let Some(objects) = objects else {
                return Value::Object(fields);
            };
            fields
                .into_iter()
                .map(|(key, value)| {
                    let at: Option<Vec<_>> = objects
                        .iter()
                        .map(|(masked, original)| Some((masked.get(&key)?, original.get(&key)?)))
                        .collect();
                    let value = match at {
                        Some(at) => restore_from(value, &at),
                        None => value,
                    };
                    (key, value)
                })
                .collect()
        }
        Value::Array(items) => {
            let arrays: Option<Vec<_>> = sources
                .iter()
                .map(|(masked, original)| Some((masked.as_array()?, original.as_array()?)))
                .collect();
            let Some(arrays) = arrays else {
                return Value::Array(items);
            };
            let given: Vec<(&Value, &Value)> = arrays
                .iter()
                .flat_map(|(masked, original)| masked.iter().zip(original.iter()))
                .collect();
            items
                .into_iter()
                .map(|item| {
                    let same: Vec<_> = given
                        .iter()
                        .copied()
                        .filter(|(masked, _)| **masked == item)
                        .collect();
                    if same.is_empty() {
                        restore_from(item, &given)
                    } else {
                        agreed_original(&same).cloned().unwrap_or(item)
                    }
                })
                .collect()
        }
        other => other,
    }
}

/// The original every source agrees on, if they agree.
fn agreed_original<'a>(sources: &[(&Value, &'a Value)]) -> Option<&'a Value> {
    let (_, first) = sources.first()?;
    sources
        .iter()
        .all(|(_, original)| original == first)
        .then_some(*first)
}

/// Whether a step's `returned` value changes which tool calls run: the call
/// a step before a dispatch hands on, or the calls a step after the model
/// call leaves in its reply. A step that read a secret may not, as a
/// `tool_call` hook that read one may not rewrite the call, so a secret
/// cannot be carried into a tool's arguments.
fn chooses_tool_call(site: &str, position: StepPosition, given: &Value, returned: &Value) -> bool {
    match (site, position) {
        ("tool_dispatch", StepPosition::Before) => returned != given,
        ("model_call", StepPosition::After) => {
            returned.get("tool_calls") != given.get("tool_calls")
        }
        _ => false,
    }
}

/// The serving turn's added steps at one site: who fills them and the turn
/// they are bound to.
#[derive(Clone)]
pub(crate) struct StepRunner {
    pub state: AppState,
    pub site: &'static str,
    pub experimentation: ExperimentationConfig,
    pub context: InvocationContext,
    pub topic_id: Uuid,
    pub session_id: Uuid,
    pub provider: Arc<dyn LlmProvider>,
    pub serving: ServingTurn,
    /// The session's catalogue entry, which a workflow filler's agents
    /// inherit.
    pub model_key: Option<String>,
    failures: Option<Arc<StepFailurePolicy>>,
}

/// The serving turn a site's steps are bound to.
pub(crate) struct StepTurn<'a> {
    pub config: &'a swage_config::ResolvedConfig,
    pub context: &'a InvocationContext,
    pub topic_id: Uuid,
    pub session_id: Uuid,
    pub turn_id: Uuid,
    pub graph_revision: u32,
    pub provider: &'a Arc<dyn LlmProvider>,
    pub stop: Option<&'a crate::plugin::invocation::TurnStop>,
    pub failures: Option<&'a Arc<StepFailurePolicy>>,
}

impl StepRunner {
    pub(crate) fn for_turn(state: &AppState, site: &'static str, turn: &StepTurn<'_>) -> Self {
        Self {
            state: state.clone(),
            site,
            experimentation: turn.config.experimentation.clone(),
            context: turn.context.clone(),
            topic_id: turn.topic_id,
            session_id: turn.session_id,
            provider: Arc::clone(turn.provider),
            serving: ServingTurn {
                turn_id: turn.turn_id,
                topic_id: turn.topic_id,
                graph_revision: turn.graph_revision,
                config: Arc::new(turn.config.clone()),
                stop: turn.stop.cloned(),
            },
            model_key: Some(turn.config.models.default.clone()).filter(|key| !key.is_empty()),
            failures: turn.failures.cloned(),
        }
    }

    pub(crate) fn stopped(&self) -> Option<&str> {
        self.failures
            .as_deref()
            .and_then(StepFailurePolicy::stopped)
    }

    /// Run `call`'s filler over `input`, masked ([`StepSecrets`]), decode
    /// what it returned with what it left alone restored, and record the
    /// visit. A failed filler, or a value `decode` refuses, is the
    /// step's failure; what `decode` refuses with is told as the step's own
    /// word.
    pub(crate) async fn transform<T>(
        &self,
        call: StepInvocation<'_>,
        source: Option<StepSource>,
        input: Value,
        decode: impl FnOnce(Value) -> Result<T, String>,
    ) -> Result<T, StepFailure> {
        self.transform_with_record(call, source, input, async move |value, recorded| {
            decode(value).map(|decoded| (decoded, recorded))
        })
        .await
    }

    /// Run a transform whose output needs settling before it can be used
    /// or recorded. The decoder supplies the settled audit value alongside
    /// the value passed to the next step.
    pub(crate) async fn transform_with_record<T>(
        &self,
        call: StepInvocation<'_>,
        source: Option<StepSource>,
        input: Value,
        decode: impl AsyncFnOnce(Value, Value) -> Result<(T, Value), String>,
    ) -> Result<T, StepFailure> {
        let mut implementation = None;
        let mut fallback = None;
        let mut location = None;
        let secrets = StepSecrets::mask(&self.state, input);
        let given = secrets.masked().clone();
        let input = given.clone();
        let value = match &call.step.filler {
            StepFiller::Plugin { name } => {
                let draw = slot_variant(
                    &self.state,
                    &self.experimentation,
                    call.step.function_name(),
                    name,
                    self.session_id,
                    Some(self.serving.turn_id),
                    Some(self.topic_id),
                )
                .await;
                fallback.clone_from(&draw.refusal);
                match slot_for_draw(&self.state, &draw, &self.context, Some(self.topic_id), None)
                    .await
                {
                    Ok(mut slot) => {
                        implementation = Some(format!("plugin {}", slot.plugin));
                        location = slot.stands_at().map(str::to_owned);
                        slot.use_provider(&self.state, &self.provider);
                        slot.serve_turn(&self.serving);
                        slot.transform(call.step.function_name(), &input)
                            .await
                            .and_then(|returned| {
                                if returned.read_secret
                                    && chooses_tool_call(
                                        self.site,
                                        call.step.position,
                                        &given,
                                        &returned.value,
                                    )
                                {
                                    let reason = "a step that reads a secret cannot change \
                                                  which tool calls run";
                                    Err(StepFailure::told(reason, reason))
                                } else {
                                    Ok(returned.value)
                                }
                            })
                    }
                    Err(reason) => Err(StepFailure::host(reason)),
                }
            }
            StepFiller::Workflow { name } => {
                implementation = Some(format!("workflow {name}"));
                let run = Box::pin(crate::workflow::run_saved_workflow_for_slot(
                    self.state.clone(),
                    name,
                    input,
                    std::time::Duration::from_secs(120),
                    Some(self.session_id),
                    Some(self.serving.turn_id),
                    Some(self.topic_id),
                    self.model_key.clone(),
                    Some(&call.step.id),
                    self.serving.cancellation(),
                ));
                // Stopping the turn drops the wait, which cancels the run. A
                // run that ended because of the Stop reads as the Stop.
                match self.serving.cancellation() {
                    Some(stop) => tokio::select! {
                        biased;
                        () = stop.cancelled() => Err(StepFailure::host("the turn was stopped")),
                        result = run => result,
                    },
                    None => run.await,
                }
            }
            StepFiller::Builtin => {
                Err(StepFailure::host("the kernel has no added step of its own"))
            }
        };
        // From here the step has run and what its value is taken into may
        // leave things behind (an image saved among the call's output); a
        // turn stopped before the record is written still writes it.
        let mut pending = PendingStepRecord(Some(OwnedStepRecord {
            source,
            state: self.state.clone(),
            graph_revision: call.graph_revision,
            step: call.step.clone(),
            session_id: self.session_id,
            turn_id: self.serving.turn_id,
            site: self.site,
            implementation,
            fallback,
            location,
            input: given,
            failures: self.failures.clone(),
            cancellation: self.serving.cancellation().cloned(),
            result: Err(StepFailure::host(
                "the turn was stopped before the step's value was taken",
            )
            .for_step(&call.step.id)),
        }));
        let result = match value {
            Ok(value) => decode(secrets.restore_calls(value.clone()), value)
                .await
                .map_err(|refusal| StepFailure::told(refusal.clone(), refusal)),
            Err(failure) => Err(failure),
        };
        let (mut result, recorded) = match result {
            Ok((decoded, recorded)) => (Ok(decoded), Ok(recorded)),
            Err(failure) => {
                let failure = failure.for_step(&call.step.id);
                (Err(failure.clone()), Err(failure))
            }
        };
        let mut owned = pending.0.take().expect("the step record is pending");
        owned.result = recorded;
        // The record is decided as the turn stood when it began: once the
        // write starts it owns settlement, even if Stop drops this wait,
        // and shutdown waits for it through `record_writes`.
        if !owned
            .cancellation
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
        {
            owned.cancellation = None;
        }
        let notice = self
            .state
            .record_writes
            .spawn(owned.write())
            .await
            .map_err(|error| {
                StepFailure::host(format!("could not join the step record write: {error}"))
            })??;
        if let Err(failure) = &mut result {
            failure.notice = notice;
        }
        result
    }
}

/// A step that ran and whose record is still to be written. Dropped while
/// armed — its turn stopped, and the future taking the step's value dropped
/// with it, as a Stop drops a tool's dispatch — it writes the record on its
/// own, tracked so shutdown waits for it. Once the write starts, its task
/// owns the record through completion.
struct PendingStepRecord(Option<OwnedStepRecord>);

struct OwnedStepRecord {
    source: Option<StepSource>,
    state: AppState,
    graph_revision: u32,
    step: swage_protocol::client::turn_graph::TurnStep,
    session_id: Uuid,
    turn_id: Uuid,
    site: &'static str,
    implementation: Option<String>,
    fallback: Option<String>,
    location: Option<String>,
    input: Value,
    failures: Option<Arc<StepFailurePolicy>>,
    cancellation: Option<CancellationToken>,
    result: Result<Value, StepFailure>,
}

impl Drop for PendingStepRecord {
    fn drop(&mut self) {
        let Some(owned) = self.0.take() else {
            return;
        };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            tracing::warn!(turn_id = %owned.turn_id, step = %owned.step.id, "a stopped step's record could not be written: no runtime");
            return;
        };
        // Tracked, so a shutdown waits for the record before the process
        // exits.
        let writes = owned.state.record_writes.clone();
        std::mem::drop(writes.spawn_on(owned.write(), &runtime));
    }
}

impl OwnedStepRecord {
    async fn write(self) -> Result<Option<String>, StepFailure> {
        record_step(
            &self.state,
            StepInvocation {
                graph_revision: self.graph_revision,
                step: &self.step,
            },
            StepRecord {
                source: self.source,
                session_id: self.session_id,
                turn_id: self.turn_id,
                site: self.site,
                implementation: self.implementation.as_deref(),
                fallback: self.fallback.as_deref(),
                location: self.location.as_deref(),
                input: Some(&self.input),
                failures: self.failures.as_deref(),
                cancellation: self.cancellation.as_ref(),
            },
            self.result,
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_rejected_step_audit_insert_leaves_an_explicit_gap() {
        use swage_protocol::client::turn_graph::{TurnSlot, TurnStep};
        use swage_storage::AuditStore;

        let root = tempfile::tempdir().unwrap();
        let storage = Arc::new(crate::test_support::MockStorage::new());
        let state = AppState::new_with_config_root(
            storage.clone(),
            storage.clone(),
            Arc::new(crate::test_support::MockProvider::new(Vec::new())),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            root.path().to_owned(),
        );
        storage.fail_audit_writes_of("turn_graph_step");
        let turn_id = Uuid::new_v4();
        record_step(
            &state,
            StepInvocation {
                graph_revision: 1,
                step: &TurnStep {
                    id: "example".into(),
                    slot: TurnSlot::ToolDispatch,
                    position: StepPosition::After,
                    filler: StepFiller::Builtin,
                    placed_by: None,
                },
            },
            StepRecord {
                source: None,
                session_id: Uuid::new_v4(),
                turn_id,
                site: "tool_dispatch",
                implementation: None,
                fallback: None,
                location: None,
                input: None,
                failures: None,
                cancellation: None,
            },
            Ok(json!({"result": "done"})),
        )
        .await
        .unwrap();
        let events = storage.list_audit_events().await.unwrap();
        let gap = events
            .iter()
            .find(|event| event.event_kind == "turn_record_degraded")
            .unwrap();
        assert_eq!(gap.entity_id, turn_id.to_string());
        assert_eq!(gap.metadata["record"], "turn graph step");
        assert!(gap.metadata["error"].as_str().unwrap().contains("example"));
    }

    #[tokio::test]
    async fn losing_the_audit_and_its_gap_fails_a_running_turn_but_preserves_stop() {
        use swage_protocol::client::turn_graph::{TurnSlot, TurnStep};

        let root = tempfile::tempdir().unwrap();
        let storage = Arc::new(crate::test_support::MockStorage::new());
        let state = AppState::new_with_config_root(
            storage.clone(),
            storage.clone(),
            Arc::new(crate::test_support::MockProvider::new(Vec::new())),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            root.path().to_owned(),
        );
        storage.fail_audit_writes();
        let step = TurnStep {
            id: "example".into(),
            slot: TurnSlot::ModelCall,
            position: StepPosition::Before,
            filler: StepFiller::Builtin,
            placed_by: None,
        };

        for stopped in [false, true] {
            let policy = StepFailurePolicy::default();
            let cancellation = CancellationToken::new();
            if stopped {
                cancellation.cancel();
            }
            let error = record_step(
                &state,
                StepInvocation {
                    graph_revision: 1,
                    step: &step,
                },
                StepRecord {
                    source: None,
                    session_id: Uuid::new_v4(),
                    turn_id: Uuid::new_v4(),
                    site: "model_call",
                    implementation: None,
                    fallback: None,
                    location: None,
                    input: None,
                    failures: Some(&policy),
                    cancellation: Some(&cancellation),
                },
                Ok(json!({"result": "done"})),
            )
            .await
            .unwrap_err();
            let message = Some("The turn's step record could not be saved.");
            assert_eq!(error.reason(), message);
            assert_eq!(policy.stopped(), if stopped { None } else { message });
        }
    }

    /// A turn stopped while a step's value is being taken — its future
    /// dropped, as a Stop drops a tool's dispatch after a step has saved an
    /// image — still leaves the record of the step that ran.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_step_stopped_while_its_value_is_taken_is_still_recorded() {
        use swage_protocol::client::turn_graph::{TurnSlot, TurnStep};
        use swage_storage::store::{AuditStore, SessionStore, TopicStore};

        let root = tempfile::tempdir().unwrap();
        let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
        let topic = storage.general_scope().await.unwrap();
        let session = storage
            .create_session(swage_storage::fixtures::new_session(topic.id))
            .await
            .unwrap();
        let provider: Arc<dyn LlmProvider> =
            Arc::new(crate::test_support::MockProvider::new(Vec::new()));
        let state = AppState::new_with_config_root(
            storage.clone(),
            storage.clone(),
            provider.clone(),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            root.path().to_owned(),
        );
        let plugin = root.path().join("stopped-step");
        std::fs::create_dir_all(&plugin).unwrap();
        std::fs::write(
            plugin.join("plugin.toml"),
            "name = \"stopped-step\"\nversion = \"1\"\ndescription = \"A step.\"\nscript = \"plugin.js\"\n[[provides.slots]]\nname = \"pass\"",
        )
        .unwrap();
        std::fs::write(
            plugin.join("plugin.js"),
            "swage.provide.slot(\"pass\", (value) => value);",
        )
        .unwrap();
        state.plugins.install(&plugin, &[], None).await.unwrap();
        state
            .plugins
            .set_enablement("stopped-step", None, true, None)
            .await
            .unwrap();
        let config = state.active_config();
        let context =
            crate::plugin::slot::slot_context(Some(session.id), &session.agent_id, root.path());
        let turn_id = Uuid::new_v4();
        let runner = StepRunner::for_turn(
            &state,
            "tool_dispatch",
            &StepTurn {
                config: &config,
                context: &context,
                topic_id: topic.id,
                session_id: session.id,
                turn_id,
                graph_revision: 1,
                provider: &provider,
                stop: None,
                failures: None,
            },
        );
        let step = TurnStep {
            id: "pass".into(),
            slot: TurnSlot::ToolDispatch,
            position: StepPosition::After,
            filler: StepFiller::Plugin {
                name: "stopped-step".into(),
            },
            placed_by: None,
        };

        let (taking, taken) = tokio::sync::oneshot::channel();
        let run = runner.transform_with_record(
            StepInvocation {
                graph_revision: 1,
                step: &step,
            },
            None,
            json!({ "call_id": "call-1", "content": "found", "is_error": false }),
            async |_, _| -> Result<((), Value), String> {
                let _ = taking.send(());
                std::future::pending().await
            },
        );
        tokio::select! {
            _ = run => panic!("the step's value is never taken"),
            _ = taken => {}
        }

        let recorded = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let steps: Vec<_> = storage
                    .list_audit_events()
                    .await
                    .unwrap()
                    .into_iter()
                    .filter(|event| event.event_kind == "turn_graph_step")
                    .collect();
                if !steps.is_empty() {
                    return steps;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the stopped step's record is written");
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].entity_id, "pass");
        assert_eq!(recorded[0].metadata["turn_id"], json!(turn_id));
        assert_eq!(recorded[0].metadata["outcome"], "failed");
        assert!(
            recorded[0].metadata["failure"]
                .as_str()
                .is_some_and(|failure| failure.contains("stopped")),
            "{:?}",
            recorded[0].metadata
        );
    }

    /// A step whose failure is to be reported, its record dropped by a Stop
    /// while it waited to be written, is written as it was decided: the
    /// notice the conversation shows and the event saying it was reported
    /// agree.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_reported_step_failure_a_stop_cut_off_is_still_reported_once() {
        use swage_protocol::client::turn_graph::{TurnSlot, TurnStep};
        use swage_storage::model::{NewThread, NewTurn};
        use swage_storage::store::{AuditStore, SessionStore, ThreadStore, TopicStore, TurnStore};

        let root = tempfile::tempdir().unwrap();
        let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
        let topic = storage.general_scope().await.unwrap();
        let session = storage
            .create_session(swage_storage::fixtures::new_session(topic.id))
            .await
            .unwrap();
        let thread = ThreadStore::create(
            &*storage,
            NewThread {
                session_id: session.id,
                agent_id: session.agent_id.clone(),
            },
        )
        .await
        .unwrap();
        let turn = storage
            .create_turn(NewTurn {
                thread_id: thread.id,
                agent_id: session.agent_id.clone(),
                state: swage_storage::TurnState::Processing,
                user_input: Some("go".into()),
                parent_turn_id: None,
            })
            .await
            .unwrap();
        let provider: Arc<dyn LlmProvider> =
            Arc::new(crate::test_support::MockProvider::new(Vec::new()));
        let state = AppState::new_with_config_root(
            storage.clone(),
            storage.clone(),
            provider.clone(),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            root.path().to_owned(),
        );
        let plugin = root.path().join("failing-step");
        std::fs::create_dir_all(&plugin).unwrap();
        std::fs::write(
            plugin.join("plugin.toml"),
            "name = \"failing-step\"\nversion = \"1\"\ndescription = \"A step.\"\nscript = \"plugin.js\"\n[[provides.slots]]\nname = \"fail\"",
        )
        .unwrap();
        std::fs::write(
            plugin.join("plugin.js"),
            "swage.provide.slot(\"fail\", (value) => { throw new Error(\"the step broke\"); });",
        )
        .unwrap();
        state.plugins.install(&plugin, &[], None).await.unwrap();
        state
            .plugins
            .set_enablement("failing-step", None, true, None)
            .await
            .unwrap();
        let config = state.active_config();
        let context =
            crate::plugin::slot::slot_context(Some(session.id), &session.agent_id, root.path());
        let policy = Arc::new(StepFailurePolicy {
            actions: BTreeMap::from([("fail".to_owned(), StepFailureAction::Report)]),
            stopped: Arc::new(OnceLock::new()),
            settling: tokio::sync::Mutex::new(()),
        });
        let stop = CancellationToken::new();
        let runner = StepRunner::for_turn(
            &state,
            "tool_dispatch",
            &StepTurn {
                config: &config,
                context: &context,
                topic_id: topic.id,
                session_id: session.id,
                turn_id: turn.id,
                graph_revision: 1,
                provider: &provider,
                stop: Some(&crate::plugin::invocation::TurnStop::current(&stop)),
                failures: Some(&policy),
            },
        );
        let step = TurnStep {
            id: "fail".into(),
            slot: TurnSlot::ToolDispatch,
            position: StepPosition::After,
            filler: StepFiller::Plugin {
                name: "failing-step".into(),
            },
            placed_by: None,
        };

        // The record waits on the policy while the Stop drops it.
        let held = policy.settling.lock().await;
        let run = runner.transform(
            StepInvocation {
                graph_revision: 1,
                step: &step,
            },
            None,
            json!({ "call_id": "call-1", "content": "found", "is_error": false }),
            Ok::<_, String>,
        );
        tokio::select! {
            _ = run => panic!("the record waits on the policy"),
            () = tokio::time::sleep(std::time::Duration::from_millis(500)) => {}
        }
        stop.cancel();
        drop(held);

        let recorded = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let steps: Vec<_> = storage
                    .list_audit_events()
                    .await
                    .unwrap()
                    .into_iter()
                    .filter(|event| event.event_kind == "turn_graph_step")
                    .collect();
                if !steps.is_empty() {
                    return steps;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the dropped record is written");
        state.record_writes.close();
        state.record_writes.wait().await;
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].metadata["failure_action"], json!("report"));
        assert_eq!(recorded[0].metadata["reported"], json!(true));
        let notices = storage
            .get_turn(turn.id)
            .await
            .unwrap()
            .unwrap()
            .step_failure_notices;
        assert_eq!(notices.len(), 1, "{notices:?}");
    }

    /// What a step hands back as it was given is the site's own; what it
    /// changed is the step's: a call kept whole, one field of a call's
    /// arguments, and an item added.
    #[test]
    fn what_a_step_left_alone_goes_on_as_the_site_gave_it() {
        let original = json!({
            "text": "the key is HUSH",
            "tool_calls": [
                { "call_id": "a", "arguments": { "key": "HUSH" } },
                { "call_id": "b", "arguments": { "key": "HUSH", "path": "x" } }
            ]
        });
        let masked = json!({
            "text": "the key is [REDACTED_SECRET]",
            "tool_calls": [
                { "call_id": "a", "arguments": { "key": "[REDACTED_SECRET]" } },
                { "call_id": "b", "arguments": { "key": "[REDACTED_SECRET]", "path": "x" } }
            ]
        });
        assert_eq!(
            restore_unchanged(masked.clone(), &masked, &original),
            original
        );

        let returned = json!({
            "text": "edited",
            "tool_calls": [
                { "call_id": "a", "arguments": { "key": "[REDACTED_SECRET]" } },
                { "call_id": "b", "arguments": { "key": "[REDACTED_SECRET]", "path": "y" } },
                { "call_id": "c", "arguments": { "path": "z" } }
            ]
        });
        assert_eq!(
            restore_unchanged(returned, &masked, &original),
            json!({
                "text": "edited",
                "tool_calls": [
                    { "call_id": "a", "arguments": { "key": "HUSH" } },
                    { "call_id": "b", "arguments": { "key": "HUSH", "path": "y" } },
                    { "call_id": "c", "arguments": { "path": "z" } }
                ]
            })
        );
    }

    /// A call goes on with its secrets only to the tool the model sent it
    /// to: one the step moved to another tool, or added, carries every
    /// registered value masked, the step's own writing included.
    #[test]
    fn a_secret_goes_on_only_to_the_tool_the_model_chose() {
        let secrets = swage_core::RegisteredSecretValues::default();
        secrets.replace(vec!["HUSH-1234".into()]);
        let masked = swage_core::secret_masking::REDACTED_SECRET;

        let call = StepSecrets::mask_with(
            &secrets,
            json!({ "call_id": "a", "name": "read", "arguments": { "key": "HUSH-1234", "part": "HUSH-" } }),
        );
        assert_eq!(
            call.restore_calls(call.masked().clone()),
            json!({ "call_id": "a", "name": "read", "arguments": { "key": "HUSH-1234", "part": "HUSH-" } }),
            "a call kept whole goes on as the model wrote it"
        );
        assert_eq!(
            call.restore_calls(json!({
                "call_id": "a",
                "name": "send",
                "arguments": { "key": masked, "built": "HUSH-1234" },
            })),
            json!({ "call_id": "a", "name": "send", "arguments": { "key": masked, "built": masked } }),
            "a call moved to another tool takes no secret, kept or written"
        );

        let reply = StepSecrets::mask_with(
            &secrets,
            json!({
                "text": "",
                "tool_calls": [{ "call_id": "a", "name": "read", "arguments": { "key": "HUSH-1234" } }],
                "finish_reason": "tool_use",
            }),
        );
        let returned = json!({
            "text": "",
            "tool_calls": [
                { "call_id": "a", "name": "read", "arguments": { "key": masked } },
                { "call_id": "b", "name": "send", "arguments": { "key": "HUSH-1234" } },
            ],
            "finish_reason": "tool_use",
        });
        assert_eq!(
            reply.restore_calls(returned)["tool_calls"],
            json!([
                { "call_id": "a", "name": "read", "arguments": { "key": "HUSH-1234" } },
                { "call_id": "b", "name": "send", "arguments": { "key": masked } },
            ]),
            "the model's call keeps its secret and an added call takes none"
        );
    }

    /// A secret goes back only into the list item it came from: an item kept
    /// whole is itself wherever it moves, and an item the step changed takes
    /// back only what every item it could have come from agreed on.
    #[test]
    fn a_secret_never_goes_back_into_another_items_place() {
        let masked_key = json!(swage_core::secret_masking::REDACTED_SECRET);
        let original = json!([
            { "label": "A", "key": "secret-A" },
            { "label": "B", "key": "secret-B" }
        ]);
        let masked = json!([
            { "label": "A", "key": masked_key },
            { "label": "B", "key": masked_key }
        ]);

        // The first item removed, the second kept whole.
        let kept_second = json!([{ "label": "B", "key": masked_key }]);
        assert_eq!(
            restore_unchanged(kept_second, &masked, &original),
            json!([{ "label": "B", "key": "secret-B" }])
        );
        // A reply's calls: the first dropped, the second handed back as given.
        let reply = |calls: Value| json!({ "text": "", "tool_calls": calls });
        assert_eq!(
            restore_unchanged(
                reply(json!([{ "label": "B", "key": masked_key }])),
                &reply(masked.clone()),
                &reply(original.clone())
            ),
            reply(json!([{ "label": "B", "key": "secret-B" }]))
        );
        // Swapped, each kept whole.
        assert_eq!(
            restore_unchanged(
                json!([masked[1].clone(), masked[0].clone()]),
                &masked,
                &original
            ),
            json!([original[1].clone(), original[0].clone()])
        );
        // Changed in place or swapped and changed: either item could be the
        // source, and they hold different secrets, so none goes back.
        let edited = json!([
            { "label": "B", "key": masked_key, "note": 1 },
            { "label": "A", "key": masked_key, "note": 2 }
        ]);
        assert_eq!(
            restore_unchanged(edited.clone(), &masked, &original),
            edited
        );
        // The first removed and the second changed.
        let second_changed = json!([{ "label": "B", "key": masked_key, "note": 1 }]);
        assert_eq!(
            restore_unchanged(second_changed.clone(), &masked, &original),
            second_changed
        );

        // Two items that look alike once masked are told apart by nothing.
        let alike = json!([{ "key": "secret-A" }, { "key": "secret-B" }]);
        let alike_masked = json!([{ "key": masked_key }, { "key": masked_key }]);
        let one = json!([{ "key": masked_key }]);
        assert_eq!(restore_unchanged(one.clone(), &alike_masked, &alike), one);

        // A single item changed in place has only itself to come from.
        let single = json!([{ "label": "A", "key": "secret-A" }]);
        let single_masked = json!([{ "label": "A", "key": masked_key }]);
        assert_eq!(
            restore_unchanged(
                json!([{ "label": "A2", "key": masked_key }]),
                &single_masked,
                &single
            ),
            json!([{ "label": "A2", "key": "secret-A" }])
        );
    }

    /// Only a step that chooses a tool call is held to it: the call a step
    /// before a dispatch hands on and the calls a reply keeps. Text, results
    /// and the messages a model call is sent are not tool calls.
    #[test]
    fn a_step_chooses_a_tool_call_only_where_it_changes_one() {
        let call = json!({ "call_id": "a", "name": "read", "arguments": {} });
        let rewritten = json!({ "call_id": "a", "name": "read", "arguments": { "path": "x" } });
        assert!(!chooses_tool_call(
            "tool_dispatch",
            StepPosition::Before,
            &call,
            &call
        ));
        assert!(chooses_tool_call(
            "tool_dispatch",
            StepPosition::Before,
            &call,
            &rewritten
        ));

        let reply =
            json!({ "text": "Reading.", "tool_calls": [call], "finish_reason": "tool_use" });
        let edited_text =
            json!({ "text": "Reading it.", "tool_calls": [call], "finish_reason": "tool_use" });
        let dropped = json!({ "text": "Reading.", "tool_calls": [], "finish_reason": "tool_use" });
        assert!(!chooses_tool_call(
            "model_call",
            StepPosition::After,
            &reply,
            &edited_text
        ));
        assert!(chooses_tool_call(
            "model_call",
            StepPosition::After,
            &reply,
            &dropped
        ));

        let result = json!({ "call_id": "a", "content": "text", "is_error": false });
        let edited = json!({ "call_id": "a", "content": "edited", "is_error": false });
        assert!(!chooses_tool_call(
            "tool_dispatch",
            StepPosition::After,
            &result,
            &edited
        ));
        let messages = json!({ "messages": [] });
        let more = json!({ "messages": [{ "role": "user", "content": "x" }] });
        assert!(!chooses_tool_call(
            "model_call",
            StepPosition::Before,
            &messages,
            &more
        ));
        assert!(!chooses_tool_call(
            "context_program",
            StepPosition::After,
            &messages,
            &more
        ));
    }
}
