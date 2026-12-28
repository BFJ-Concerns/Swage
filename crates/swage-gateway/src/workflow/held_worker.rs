//! Workers a script keeps open across calls.
//!
//! A held worker is settled when it is opened: its model, effort, placement,
//! grants and what its briefing is made of. Each later turn is checked
//! against that, its idle time is read against its route's staleness
//! threshold, and every worker still open is closed when its run ends.

use std::sync::Arc;

use serde_json::Value;
use swage_storage::{NewWorkflowJournalIntent, WorkflowJournalRecord};
use swage_workflow::{AgentCallRequest, HeldWorkerOpen, journal_args_hash};
use uuid::Uuid;

use super::journal::is_positional_journal_entry;

use crate::state::AppState;

/// A worker the script is holding open, including the resolved execution
/// envelope that every turn must retain.
pub(super) struct HeldWorker {
    pub(super) open: HeldWorkerOpen,
    /// Who chose the worker's model when it opened, with the key it opened
    /// on, so every turn reads that model in the same catalogue.
    pub(super) model: super::agent_call::WorkerModel,
    pub(super) session: Arc<std::sync::Mutex<Option<swage_workflow::AgentSessionRef>>>,
    pub(super) selected_model: Arc<std::sync::Mutex<Option<String>>>,
    pub(super) last_completed_at: Arc<std::sync::Mutex<chrono::DateTime<chrono::Utc>>>,
}

#[derive(Clone)]
pub(super) struct HeldWorkerTurnState {
    pub(super) session: Arc<std::sync::Mutex<Option<swage_workflow::AgentSessionRef>>>,
    pub(super) selected_model: Arc<std::sync::Mutex<Option<String>>>,
    pub(super) last_completed_at: Arc<std::sync::Mutex<chrono::DateTime<chrono::Utc>>>,
}

/// Whether a turn may be sent to this worker.
///
/// Model, effort, placement, requested grants and what its briefing is made
/// of are settled when a worker is opened. Wanting a bigger model or more
/// effort partway through is a fresh dispatch — a new worker with its own
/// context — never a switch under a conversation the provider has already
/// seen.
///
/// What the briefing is made of is the engine's to hold to: the script's side
/// sends each turn the `elements`, `variables` and `assembly` the worker was
/// opened with, and the opening's record does not name them.
pub(super) fn check_held_worker_turn(
    worker: &HeldWorker,
    worker_id: Uuid,
    request: &AgentCallRequest,
    legacy: bool,
) -> Result<(), String> {
    let fixed = [
        (
            "agent",
            serde_json::json!(request.agent),
            serde_json::json!(worker.open.agent),
        ),
        (
            "task",
            serde_json::json!(request.task),
            serde_json::json!(worker.open.task),
        ),
        (
            "tools",
            serde_json::json!(request.tools),
            serde_json::json!(worker.open.tools),
        ),
        (
            "skills",
            serde_json::json!(request.skills),
            serde_json::json!(worker.open.skills),
        ),
        (
            "effort",
            serde_json::json!(request.effort),
            serde_json::json!(worker.open.effort),
        ),
    ];
    if let Some((field, requested, opened)) = fixed
        .into_iter()
        .find(|(_, requested, opened)| requested != opened)
    {
        return Err(format!(
            "HeldWorkerError: worker {worker_id} fixes {field} at creation ({opened}); received {requested}"
        ));
    }
    if request.session.is_none()
        && (request.cwd != worker.open.cwd || request.isolation != worker.open.isolation)
    {
        return Err(format!(
            "HeldWorkerError: worker {worker_id} must start in its creation placement"
        ));
    }
    if request.session.is_none() && request.model != worker.open.model
        || request.session.is_some()
            && request.model.is_some()
            && request.model != worker.open.model
    {
        return Err(format!(
            "HeldWorkerError: worker {worker_id} fixes model at creation"
        ));
    }
    let changes_fallback = (request.session.is_none()
        && request.fallback_model != worker.open.fallback_model)
        || (request.session.is_some() && request.fallback_model.is_some());
    // The release refused composition here, before taking a journal
    // position. A script can have caught that refusal and parked.
    if legacy
        && (changes_fallback
            || request.elements.is_some()
            || request.variables.is_some()
            || request.assembly.is_some())
    {
        return Err(format!(
            "HeldWorkerError: worker {worker_id} cannot change fallback model or context composition after creation"
        ));
    }
    if changes_fallback {
        return Err(format!(
            "HeldWorkerError: worker {worker_id} cannot change fallback model after creation"
        ));
    }
    let opened_session = worker
        .session
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone();
    if request.session != opened_session {
        return Err(format!(
            "HeldWorkerError: worker {worker_id} must continue with its own session token"
        ));
    }
    Ok(())
}

/// The configurations a held worker's names are read in: its model's,
/// in the catalogue `chosen` names, and, where it declares one, its
/// fallback's, in the run's own catalogue as any model the script names
/// is. Each carries the worker's task; the task's own model is read only
/// where the worker's model is still left to it.
pub(super) struct HeldWorkerCatalogues {
    pub(super) model: swage_config::ResolvedConfig,
    pub(super) fallback: Option<swage_config::ResolvedConfig>,
}

pub(super) async fn held_worker_catalogues(
    state: &AppState,
    topic_id: Uuid,
    run_models: &swage_storage::WorkflowRunModels,
    chosen: &super::agent_call::WorkerModel,
    agent_id: &str,
    task: Option<&str>,
    declares_fallback: bool,
) -> Result<HeldWorkerCatalogues, String> {
    let topic = state
        .topic_store
        .get(topic_id)
        .await
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("topic {topic_id} no longer exists"))?;
    let definition = match task {
        Some(task) => Some(
            crate::service::resolve_task_definition(state.storage.as_ref(), task)
                .await
                .map_err(|error| error.to_string())?,
        ),
        None => None,
    };
    let config_on = async |scope: Option<&swage_storage::WorkflowCatalogueScope>,
                           task_model: bool| {
        let mut config =
            crate::turn::load_agent_config(state, &topic.location(), agent_id, topic_id, None)
                .await
                .map_err(|error| error.to_string())?;
        if let Some(scope) = scope {
            let scoped = super::staffing::scoped_catalogue_config(state, scope)
                .await
                .map_err(|error| error.message().to_owned())?;
            crate::turn::WorkflowModelCatalogue::capture(&scoped).apply(&mut config);
        }
        if let Some(definition) = definition.as_ref() {
            let mut definition = definition.clone();
            if !task_model {
                definition.model_id = None;
            }
            config = crate::turn::apply_task_definition(config, &definition, &state.tool_names())
                .map_err(|error| error.to_string())?;
        }
        Ok::<_, String>(config)
    };
    let model_scope = chosen.choice.catalogue(run_models);
    let task_model = chosen.left_to_configuration();
    let model = config_on(model_scope, task_model).await?;
    let fallback = if declares_fallback {
        let fallback_scope = super::agent_call::WorkerModelChoice::Named.catalogue(run_models);
        Some(if !task_model && fallback_scope == model_scope {
            model.clone()
        } else {
            config_on(fallback_scope, false).await?
        })
    } else {
        None
    };
    Ok(HeldWorkerCatalogues { model, fallback })
}

/// Settle a held worker's opening: its agent, and its model as `chosen`
/// chose it, read in the catalogue that choice names, with which model that
/// key names there now.
pub(super) async fn resolve_held_worker_open(
    state: &AppState,
    topic_id: Uuid,
    run_models: &swage_storage::WorkflowRunModels,
    chosen: &super::agent_call::WorkerModel,
    mut open: HeldWorkerOpen,
) -> Result<(HeldWorkerOpen, Option<swage_storage::WorkflowModelIdentity>), String> {
    let agent_id = super::agent_call::admitted_call_agent(state, topic_id, open.agent.as_deref())
        .await
        .map_err(|error| error.to_string())?;
    // Work on the conversation's model is refused by that model's name
    // before anything else can refuse it in other words.
    if chosen.choice == super::agent_call::WorkerModelChoice::Conversation {
        let origin = super::staffing::inherited_catalogue_config(state, topic_id, run_models)
            .await
            .map_err(|error| error.message().to_owned())?;
        super::staffing::ensure_inherited_model_offered(&origin, run_models)?;
    }
    let HeldWorkerCatalogues {
        model: config,
        fallback: fallback_config,
    } = held_worker_catalogues(
        state,
        topic_id,
        run_models,
        chosen,
        &agent_id,
        open.task.as_deref(),
        open.fallback_model.is_some(),
    )
    .await?;
    let pinned = chosen.key.clone();
    // An omitted model is resolved here, so the worker keeps the route it was
    // opened against even if the configured default moves afterwards: the
    // model a call naming none would be pinned to, else the configured
    // default. A configuration that names no default has nothing to pin:
    // the worker then carries no model selection, exactly as a single call
    // would.
    let model = match open.model.as_deref().or(pinned.as_deref()) {
        Some(model) => Some(
            crate::turn::resolve_requested_turn_model(&config, model)
                .map_err(|error| error.to_string())?,
        ),
        None if config.models.default.is_empty() => None,
        None => {
            crate::turn::ensure_model_offered(
                &config.models,
                &config.models.default,
                "The held worker's configured model",
                "Open a worker with an offered model.",
            )
            .map_err(|error| error.to_string())?;
            Some(config.models.default.clone())
        }
    };
    open.fallback_model = open
        .fallback_model
        .as_deref()
        .zip(fallback_config.as_ref())
        .map(|(model, config)| crate::turn::resolve_requested_turn_model(config, model))
        .transpose()
        .map_err(|error| error.to_string())?;
    if open.effort.is_none() {
        open.effort = model
            .as_ref()
            .and_then(|model| config.models.entries.get(model))
            .and_then(|model| config.model_default_effort(model))
            .map(|default| default.value);
    }
    if open.agent.is_some() {
        open.agent = Some(agent_id);
    }
    let opened_on = model
        .as_deref()
        .and_then(|model| super::agent_call::model_identity(&config, model));
    open.model = model;
    Ok((open, opened_on))
}

/// Whether a replayed opening asks for what `recorded` settled, its names
/// read in the catalogues the opening read them in.
pub(super) fn held_worker_replay_matches(
    catalogues: &HeldWorkerCatalogues,
    requested: &HeldWorkerOpen,
    recorded: &HeldWorkerOpen,
) -> bool {
    let requested_model = requested
        .model
        .as_deref()
        .and_then(|model| crate::turn::resolve_requested_turn_model(&catalogues.model, model).ok());
    let requested_fallback = requested
        .fallback_model
        .as_deref()
        .zip(catalogues.fallback.as_ref())
        .and_then(|(model, config)| crate::turn::resolve_requested_turn_model(config, model).ok());
    requested.agent == recorded.agent
        && requested.task == recorded.task
        && requested.tools == recorded.tools
        && requested.skills == recorded.skills
        && requested.cwd == recorded.cwd
        && requested.isolation == recorded.isolation
        && requested.label == recorded.label
        && requested.fallback_model.is_none() == recorded.fallback_model.is_none()
        && requested_fallback == recorded.fallback_model
        && requested
            .model
            .as_ref()
            .is_none_or(|_| requested_model == recorded.model)
        && requested
            .effort
            .as_ref()
            .is_none_or(|effort| recorded.effort.as_ref() == Some(effort))
}

/// A worker's identity is the journal entry that opened it, so every later
/// reference to the worker resolves to a row this run wrote.
pub(super) async fn complete_worker_open(
    state: &AppState,
    entry_id: Uuid,
    open: &HeldWorkerOpen,
) -> Result<Value, String> {
    let result = serde_json::json!({ "worker_id": entry_id, "creation": open });
    state
        .complete_workflow_journal_entry(entry_id, result.clone())
        .await
        .map(|_| result)
        .map_err(|error| error.to_string())
}

pub(super) async fn complete_worker_close(
    state: &AppState,
    entry_id: Uuid,
    worker_id: Uuid,
    closed_by: &str,
) -> Result<Value, String> {
    let result = serde_json::json!({ "worker_id": worker_id, "closed_by": closed_by });
    state
        .complete_workflow_journal_entry(entry_id, result.clone())
        .await
        .map(|_| result)
        .map_err(|error| error.to_string())
}

/// The worker's idle gap and the threshold of the route its model draws on,
/// as recorded facts. A route declaring no threshold yields `stale: null`: the
/// gap is still reported, and the script is told the verdict is unknown rather
/// than handed a guess.
pub(super) fn held_worker_staleness_reading(
    config: &swage_config::ResolvedConfig,
    worker: &HeldWorker,
) -> Value {
    let last_completed_at = *worker
        .last_completed_at
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let idle_ms = chrono::Utc::now()
        .signed_duration_since(last_completed_at)
        .num_milliseconds()
        .max(0) as u64;
    let selected_model = worker
        .selected_model
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone();
    let route = swage_config::resolve_provider_route(
        &config.models,
        &config.providers,
        selected_model.as_deref(),
    );
    let threshold_ms = route.and_then(|route| route.endpoint.worker_staleness_threshold_ms);
    serde_json::json!({
        "stale": threshold_ms.map(|threshold| idle_ms >= threshold),
        "idle_ms": idle_ms,
        "threshold_ms": threshold_ms,
        "route": route.map(|route| route.provider_id),
    })
}

/// Journal completions for workers still held when the run ends.
pub(super) fn held_worker_closures(
    journal: &[WorkflowJournalRecord],
    run_id: Uuid,
) -> Vec<(NewWorkflowJournalIntent, Value)> {
    let worker_id_of = |entry: &WorkflowJournalRecord| -> Option<Uuid> {
        entry
            .result
            .as_ref()?
            .get("worker_id")?
            .as_str()
            .and_then(|id| Uuid::parse_str(id).ok())
    };
    let closed = journal
        .iter()
        .filter(|entry| {
            entry.kind == "worker"
                && entry.status == "completed"
                && entry.request.get("action").and_then(Value::as_str) == Some("close")
        })
        .filter_map(worker_id_of)
        .collect::<std::collections::HashSet<_>>();
    let open = journal
        .iter()
        .filter(|entry| {
            entry.kind == "worker"
                && entry.status == "completed"
                && entry.request.get("action").and_then(Value::as_str) == Some("open")
        })
        .filter_map(worker_id_of)
        .filter(|worker_id| !closed.contains(worker_id))
        .collect::<Vec<_>>();
    // The terminal audit record sits at the reserved top of the range, so the
    // next ordinary sequence is taken from the positional entries alone —
    // otherwise a closure would be numbered past it and sort before the open
    // it answers.
    let first_seq = journal
        .iter()
        .filter(|entry| is_positional_journal_entry(entry))
        .map(|entry| entry.seq)
        .max()
        .unwrap_or(0)
        + 1;
    (first_seq..)
        .zip(open)
        .map(|(seq, worker_id)| {
            let request = serde_json::json!({
                "action": "close", "worker_id": worker_id, "closed_by": "run_end",
            });
            let intent = NewWorkflowJournalIntent {
                run_id,
                seq,
                kind: "worker".into(),
                args_hash: journal_args_hash(&request),
                request,
                effect_kind: None,
                idempotency_key: None,
                target_kind: None,
            };
            let result = serde_json::json!({ "worker_id": worker_id, "closed_by": "run_end" });
            (intent, result)
        })
        .collect()
}

#[cfg(test)]
mod tests;
