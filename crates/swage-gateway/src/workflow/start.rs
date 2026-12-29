//! Creating a run.
//!
//! A top-level run begins in `start_run`, which checks the budget and the
//! arguments, writes the run record and hands it to engine supervision. The
//! HTTP handlers for an inline and a saved run are here, with the saved
//! workflow a step of the turn runs and waits for. A child run a script
//! composes begins in `child_run`, its arguments checked by the same
//! `check_workflow_arguments` before its call is journalled.

use axum::extract::State;
use serde_json::Value;
use sha2::{Digest, Sha256};
use swage_protocol::client::workflow::{
    StartInlineWorkflowRunRequest, StartWorkflowRunRequest, WorkflowBudget, WorkflowRun,
};
use swage_provider::live_work::{LiveWork, carried};
use swage_storage::{
    NewWorkflowRun, WorkflowCatalogueScope, WorkflowRunModels, WorkflowRunWorkerPlacement,
};
use swage_workflow::engine_version;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::budget::validate_budget;
use super::engine_supervision::launch_existing_run_for_start;
use super::internal;
use super::resolution::{InlineWorkflowIdentity, resolve_workflow_by_id};
use crate::turn_graph::steps::StepFailure;

use crate::error::{ApiError, Json, Path};
use crate::state::AppState;
use crate::turn::Limits;

/// Whether `args` satisfy the arguments a workflow declares, checked before
/// any run is created: by a top-level start, and by a script's
/// `workflow()` call starting a child. The error names where the arguments
/// break the schema.
pub(super) fn check_workflow_arguments(schema: Option<&Value>, args: &Value) -> Result<(), String> {
    let Some(schema) = schema else {
        return Ok(());
    };
    let validator = swage_core::json_schema_validator(schema)
        .map_err(|error| format!("workflow argument schema is invalid: {error}"))?;
    validator.validate(args).map_err(|error| {
        let location = error.instance_path().to_string();
        let field = if location.is_empty() {
            "arguments"
        } else {
            &location
        };
        format!("workflow arguments violate the declared schema at {field}: {error}")
    })
}

/// The identifier a run records for the source it executed, beside that
/// source. Nothing is checked against it, so it stays SHA-256.
pub(super) fn source_hash(source: &str) -> String {
    Sha256::digest(source.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The authority a run dispatched for `session` holds: every bound on the
/// session, then the session's own agent and task, its workflow-call tool
/// list and its worker placement. Each worker turn re-resolves the entire
/// lineage before intersecting grants. A run for no session holds none.
#[derive(Default)]
pub(super) struct SessionRunBounds {
    pub agent_ids: Vec<String>,
    pub task_definition_ids: Vec<String>,
    pub workflow_call_tools: Option<Vec<String>>,
    pub worker_placement: Option<WorkflowRunWorkerPlacement>,
}

impl SessionRunBounds {
    pub(super) async fn of(
        state: &AppState,
        session: &swage_storage::Session,
    ) -> Result<Self, String> {
        let bounds = session.dispatch_bounds.for_child(&session.agent_id);
        let worker_placement = crate::turn::reauthorise_session_worker_placement(state, session)
            .await
            .map_err(|error| error.to_string())?
            .map(super::worker_placement::store_worker_placement);
        Ok(Self {
            agent_ids: bounds.agent_ids,
            task_definition_ids: bounds.task_definition_ids,
            workflow_call_tools: bounds.tools,
            worker_placement,
        })
    }
}

/// Run the saved workflow named `name`, found in the general scope, with
/// `args` and wait for its result: a turn-graph step filled by a workflow. The run is
/// an ordinary run — recorded, budgeted, inspectable — whose return value
/// is the step's output; a run that does not complete within `wait`, or
/// ends any other way, is the step's failure, told in the script's own words
/// where the script threw. A run for a session holds no
/// more authority than a run that session dispatched, and a step abandoned
/// before its run ends — the turn stopped — cancels the run. A run for a
/// session runs in that session's topic, and one for the turn `turn_id` is
/// held to the limits that turn's work came with. A run serving the step `graph_step`
/// records it, and its workers' turns run without that step.
pub(crate) async fn run_saved_workflow_for_slot(
    state: AppState,
    name: &str,
    args: Value,
    wait: std::time::Duration,
    session_id: Option<Uuid>,
    turn_id: Option<Uuid>,
    catalogue_topic_id: Option<Uuid>,
    inherited_model: Option<String>,
    graph_step: Option<&str>,
    stop: Option<&CancellationToken>,
) -> Result<Value, StepFailure> {
    let host = |error: String| StepFailure::host(error);
    let graph_step = graph_step.map(str::to_owned);
    let general = state
        .topic_store
        .general_scope()
        .await
        .map_err(|error| host(error.to_string()))?;
    let script = state
        .storage
        .list_workflow_scripts(general.id)
        .await
        .map_err(|error| host(error.to_string()))?
        .into_iter()
        .find(|script| script.name == name)
        .ok_or_else(|| {
            host(format!(
                "no saved workflow named '{name}' in the general scope"
            ))
        })?;
    let workflow = resolve_workflow_by_id(&state, script.id, None)
        .await
        .map_err(host)?
        .ok_or_else(|| host(format!("workflow '{name}' could not be resolved")))?;
    // A run for a session runs in that session's topic, so its workers and
    // the bounds they inherit resolve against the same topic-specific
    // definitions that govern the serving turn.
    let session = match session_id {
        Some(id) => Some(
            state
                .storage
                .get_session(id)
                .await
                .map_err(|error| host(error.to_string()))?
                .ok_or_else(|| host(format!("calling session {id} no longer exists")))?,
        ),
        None => None,
    };
    // A run for a conversation's turn works with that conversation's
    // models, as a run the conversation starts itself does.
    let run_models = match session.as_ref() {
        Some(session) => super::launcher::conversation_run_models(&state, session, inherited_model)
            .await
            .map_err(host)?,
        None => WorkflowRunModels {
            catalogue_scope: catalogue_topic_id.map(|topic_id| WorkflowCatalogueScope {
                topic_id,
                agent_id: None,
            }),
            inherited: inherited_model,
            ..Default::default()
        },
    };
    let (topic_id, bounds) = match session {
        Some(session) => (
            session.topic_id,
            SessionRunBounds::of(&state, &session).await.map_err(host)?,
        ),
        None => (workflow.topic_id, SessionRunBounds::default()),
    };
    let turn = match turn_id {
        Some(turn_id) => state
            .storage
            .get_turn(turn_id)
            .await
            .map_err(|error| host(error.to_string()))?,
        None => None,
    };
    let limits = Limits::from_stored(
        turn.as_ref()
            .and_then(|turn| turn.attribution.limits_handed_on.as_ref()),
    )
    .map_err(|error| host(error.to_string()))?;
    let limits = limits.within(
        workflow
            .limits(&state, topic_id)
            .await
            .map_err(|error| host(error.to_string()))?,
    );
    // The step runs for the turn that holds the session.
    let asker = match session_id {
        Some(session_id) => state
            .turn_ownership
            .session(session_id)
            .holder()
            .await
            .map(crate::work_behind::Asker::Turn),
        None => None,
    };
    // Dropping the step stops preparation. Once the run write starts, the
    // detached task owns it through launch and returns the guard for the run.
    let stop = stop.map_or_else(CancellationToken::new, CancellationToken::child_token);
    let stop_start_on_drop = stop.clone().drop_guard();
    let served = ServedTurn { stop: stop.clone() };
    let starting = tokio::spawn(carried({
        let state = state.clone();
        let stopped = stop.clone();
        async move {
            let run = start_run(
                state.clone(),
                topic_id,
                session_id,
                None,
                asker,
                workflow.script_version_id,
                workflow.inline_identity(),
                workflow.source.clone(),
                workflow.argument_schema.clone(),
                None,
                args,
                WorkflowBudget::default(),
                workflow.delivery_grant.clone(),
                workflow.carrying_skill.clone(),
                bounds.agent_ids,
                bounds.task_definition_ids,
                bounds.workflow_call_tools,
                bounds.worker_placement,
                Some(WorkflowRunModels {
                    graph_step,
                    ..run_models
                }),
                Some(served),
                limits,
            )
            .await;
            #[cfg(test)]
            if let Some(session_id) = session_id {
                super::staged_pauses::workflow_pause_test_hook::pause(
                    super::staged_pauses::PAUSE_AFTER_SLOT_START,
                    session_id,
                )
                .await;
            }
            // A start the Stop refused says so, not how the refusal was raised.
            let run = run.map_err(|error| {
                host(if stopped.is_cancelled() {
                    "the turn was stopped".to_owned()
                } else {
                    error.to_string()
                })
            })?;
            // Until the run ends, the step owns it: a step that stops waiting —
            // timed out, or its turn stopped — cancels it, so it neither holds
            // a run slot nor delivers to no one later.
            Ok::<_, StepFailure>((
                run.id,
                OwnedRun {
                    state,
                    run_id: Some(run.id),
                    session_id,
                },
            ))
        }
    }));
    let (run_id, mut owned) = starting
        .await
        .map_err(|error| host(format!("starting workflow '{name}' failed: {error}")))??;
    let _ = stop_start_on_drop.disarm();
    let started = std::time::Instant::now();
    loop {
        let record = state
            .storage
            .get_workflow_run(run_id)
            .await
            .map_err(|error| host(error.to_string()))?
            .ok_or_else(|| host(format!("run {} vanished", run_id)))?;
        match record.state.as_str() {
            "running" | "parked" => {}
            "completed" => {
                owned.run_id = None;
                return Ok(record.final_output.unwrap_or(Value::Null));
            }
            other => {
                owned.run_id = None;
                let error = record.error_message.unwrap_or_default();
                let recorded = format!("workflow '{name}' ended {other}: {error}");
                // A script that threw said why, in its own words; any other
                // ending is the run's, not the step's.
                return Err(
                    match swage_workflow::WorkflowEngineError::thrown_by_script(&error) {
                        Some(thrown) if other == "failed" => StepFailure::told(recorded, thrown),
                        _ => StepFailure::host(recorded),
                    },
                );
            }
        }
        if started.elapsed() >= wait {
            return Err(host(format!(
                "workflow '{name}' did not complete within {}s; the run {} is cancelled",
                wait.as_secs(),
                run_id
            )));
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

/// A slot's run that has not ended, cancelled when the step lets go of it,
/// whether its engine is running or it is parked awaiting a wake.
struct OwnedRun {
    state: AppState,
    run_id: Option<Uuid>,
    session_id: Option<Uuid>,
}

impl Drop for OwnedRun {
    fn drop(&mut self) {
        let Some(run_id) = self.run_id else {
            return;
        };
        let state = self.state.clone();
        let cancellation = slot_run_cancellation(self.session_id);
        tokio::spawn(async move {
            if let Err(error) =
                super::cancellation::cancel_workflow_run(&state, run_id, cancellation).await
            {
                tracing::warn!(%run_id, error = error.message(), "could not cancel an abandoned graph step's run");
            }
        });
    }
}

pub(super) fn slot_run_cancellation(
    session_id: Option<Uuid>,
) -> swage_protocol::client::workflow::WorkflowRunCancellation {
    swage_protocol::client::workflow::WorkflowRunCancellation {
        source: "turn graph step ended".into(),
        session_id,
        actor: None,
        requested_at: chrono::Utc::now(),
    }
}

/// The turn whose step waits for a run.
pub(super) struct ServedTurn {
    /// Stops the run with the step.
    stop: CancellationToken,
}

impl ServedTurn {
    pub(super) fn is_stopped(&self) -> bool {
        self.stop.is_cancelled()
    }
}

pub(super) async fn start_run(
    state: AppState,
    topic_id: Uuid,
    dispatching_session_id: Option<Uuid>,
    starting_turn: Option<Uuid>,
    asker: Option<crate::work_behind::Asker>,
    script_version_id: Option<Uuid>,
    inline_identity: Option<InlineWorkflowIdentity>,
    source: String,
    argument_schema: Option<Value>,
    task: Option<String>,
    args: Value,
    budget: WorkflowBudget,
    delivery_grant: Option<Value>,
    carrying_skill: Option<String>,
    dispatch_bound_agent_ids: Vec<String>,
    dispatch_bound_task_definition_ids: Vec<String>,
    workflow_call_tools: Option<Vec<String>>,
    inherited_worker_placement: Option<WorkflowRunWorkerPlacement>,
    model_context: Option<WorkflowRunModels>,
    served: Option<ServedTurn>,
    limits: Limits,
) -> Result<WorkflowRun, ApiError> {
    validate_budget(&budget)?;
    check_workflow_arguments(argument_schema.as_ref(), &args).map_err(ApiError::validation)?;
    // Each run owns a V8 isolate and an OS thread. Keep the default bound
    // explicit until workflow settings join the resolved configuration model.
    if state.active_workflow_runs.lock().await.len() >= 4 {
        return Err(ApiError::conflict(
            "workflow run limit reached (maximum 4 active runs)".into(),
        ));
    }
    let capture = async {
        #[cfg(test)]
        if let Some(session_id) = dispatching_session_id {
            super::staged_pauses::workflow_pause_test_hook::pause(
                super::staged_pauses::PAUSE_DURING_SLOT_MODEL_CAPTURE,
                session_id,
            )
            .await;
        }
        super::staffing::capture_models(
            &state,
            topic_id,
            &source,
            &args,
            model_context.unwrap_or_default(),
        )
        .await
    };
    let models = match &served {
        Some(ServedTurn { stop, .. }) => tokio::select! {
            biased;
            () = stop.cancelled() => return Err(ApiError::conflict("the turn was stopped".into())),
            result = capture => result?,
        },
        None => capture.await?,
    };
    if served.as_ref().is_some_and(ServedTurn::is_stopped) {
        return Err(ApiError::conflict("the turn was stopped".into()));
    }
    let budget = serde_json::to_value(budget).map_err(internal)?;
    // Read before the start leaves its caller, while the turn or reply
    // control that called is still running.
    let dispatch = match dispatching_session_id {
        Some(session_id) => {
            Some(crate::work_behind::Dispatch::from_session(&state, session_id, asker).await?)
        }
        None => None,
    };
    let work = LiveWork::current();
    // Recording the run and launching it run apart from the caller, so a
    // caller that goes away between them cannot leave the run recorded as
    // running with nothing to run it.
    tokio::spawn(async move {
        let record = state
            .storage
            .create_workflow_run_for_turn(NewWorkflowRun {
                models,
                topic_id,
                parent_run_id: None,
                parent_seq: None,
                dispatching_session_id,
                script_version_id,
                inline_workflow_id: inline_identity.as_ref().map(|identity| identity.id),
                inline_workflow_name: inline_identity
                    .as_ref()
                    .map(|identity| identity.name.clone()),
                inline_workflow_version: inline_identity.map(|identity| identity.version),
                carrying_skill,
                task,
                source: script_version_id.is_none().then(|| source.clone()),
                source_hash: source_hash(&source),
                args,
                budget,
                engine_version: engine_version(),
                dispatch_bound_agent_ids,
                dispatch_bound_task_definition_ids,
                workflow_call_tools,
                inherited_worker_placement,
                limits_handed_on: limits.stored(),
            }, starting_turn)
            .await
            .map_err(internal)?;
        if let Some(work) = work {
            state.workflow_work.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(record.id, work);
        }
        // The run is recorded as running and is launched whatever comes of
        // this: one with nothing kept is refused to every agent.
        if let Some(dispatch) = dispatch
            && let Err(error) = dispatch.keep(&state, record.id).await
        {
            tracing::warn!(run_id = %record.id, %error, "cannot record whose work started the run; no agent can answer it for the person");
        }
        // Stop can win the race with recording a start. In that case
        // the turn's own delivery pass has already been and gone.
        if starting_turn.is_some() {
            crate::turn::deliver_workflow_arrivals(&state, Some(record.id)).await;
        }
        launch_existing_run_for_start(state, record, source, delivery_grant, served).await
    })
    .await
    .map_err(internal)?
}

pub async fn start_inline_run(
    State(state): State<AppState>,
    Path(topic_id): Path<Uuid>,
    Json(request): Json<StartInlineWorkflowRunRequest>,
) -> Result<Json<WorkflowRun>, ApiError> {
    state
        .topic_store
        .get(topic_id)
        .await
        .map_err(internal)?
        .ok_or_else(|| ApiError::not_found("topic", topic_id))?;
    let meta = swage_workflow::script_meta(&request.source).map_err(|error| {
        ApiError::validation(format!("inline workflow has invalid metadata: {error}"))
    })?;
    Ok(Json(
        start_run(
            state,
            topic_id,
            None,
            None,
            None,
            None,
            None,
            request.source,
            meta.argument_schema,
            meta.task,
            request.args,
            request.budget.unwrap_or_default(),
            None,
            None,
            // Operator-started: no dispatch bound beyond each worker's own
            // resolved config.
            vec![],
            vec![],
            None,
            None,
            None,
            None,
            Limits::NONE,
        )
        .await?,
    ))
}

pub async fn start_saved_run(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    Json(request): Json<StartWorkflowRunRequest>,
) -> Result<Json<WorkflowRun>, ApiError> {
    let script = resolve_workflow_by_id(&state, id, None)
        .await
        .map_err(internal)?
        .ok_or_else(|| ApiError::not_found("workflow script", id))?;
    // An agent wrote it, so it runs as that agent could, whoever starts it.
    let limits = script
        .limits(&state, script.topic_id)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(
        start_run(
            state,
            script.topic_id,
            None,
            None,
            None,
            script.script_version_id,
            script.inline_identity(),
            script.source,
            script.argument_schema,
            script.task,
            request.args,
            request.budget.unwrap_or_default(),
            script.delivery_grant,
            script.carrying_skill,
            vec![],
            vec![],
            None,
            None,
            None,
            None,
            limits,
        )
        .await?,
    ))
}

#[cfg(test)]
mod tests;
