//! Whether each worker could post on its run's board if it were given a turn
//! now, so that whoever puts a question to one can be told when no answer can
//! come. What a worker may call is settled afresh as each of its turns opens,
//! so this goes by the settings of the moment it is asked, held to the same
//! limits as the turn would be, and keeps nothing.

use swage_core::GatewayError;
use swage_protocol::client::workflow::board::{BoardDirectory, BoardRole};
use swage_storage::{BoardWorkerSettings, Session, SessionDispatchBounds, SessionOrigin};
use swage_storage::{Topic, WorkflowRunRecord};
use swage_workflow::HeldWorkerOpen;
use uuid::Uuid;

use crate::{
    state::AppState,
    tool::workflow_definitions::{BoardUse, WORKFLOW_CONTROL},
    turn::{HandedWork, Limits},
    workflow::agent_call::{
        BARE_WORKFLOW_AGENT_ID, WorkerModelChoice, continued_catalogue, effective_call_tools,
    },
};

/// Set [`cannot_post`](swage_protocol::client::workflow::board::BoardMember)
/// on the workers of a run that goes on. One whose settings cannot be read
/// now is left unmarked: its turn would fail and say why itself.
pub(super) async fn mark_who_cannot_post(state: &AppState, directory: &mut BoardDirectory) {
    let open = |role: &BoardRole| match role {
        BoardRole::Worker { worker_id } => Some(*worker_id),
        _ => None,
    };
    if !directory
        .members
        .iter()
        .any(|m| m.available && open(&m.role).is_some())
    {
        return;
    }
    let team = match Team::of(state, directory.run_id).await {
        Ok(Some(team)) => team,
        Ok(None) => return,
        Err(error) => {
            tracing::warn!(run_id = %directory.run_id, %error, "cannot read what a board's workers may call");
            return;
        }
    };
    for member in directory.members.iter_mut().filter(|m| m.available) {
        let Some(worker_id) = open(&member.role) else {
            continue;
        };
        let Some(settings) = team.workers.iter().find(|w| w.worker_id == worker_id) else {
            continue;
        };
        match team.can_post(state, settings).await {
            Ok(can) => member.cannot_post = !can,
            Err(error) => {
                tracing::warn!(run_id = %directory.run_id, %worker_id, %error, "cannot read what a worker may call");
            }
        }
    }
}

/// What the workers of one run have in common.
struct Team {
    run: WorkflowRunRecord,
    topic: Topic,
    workers: Vec<BoardWorkerSettings>,
    behind: crate::work_behind::Behind,
}

impl Team {
    async fn of(state: &AppState, run_id: Uuid) -> Result<Option<Self>, GatewayError> {
        let Some(run) = state.storage.get_workflow_run(run_id).await? else {
            return Ok(None);
        };
        let Some(topic) = state.topic_store.get(run.topic_id).await? else {
            return Ok(None);
        };
        Ok(Some(Self {
            workers: state.storage.board_worker_settings(run_id).await?,
            behind: crate::work_behind::of_workers_run(state, run_id).await?,
            run,
            topic,
        }))
    }

    async fn can_post(
        &self,
        state: &AppState,
        worker: &BoardWorkerSettings,
    ) -> Result<bool, GatewayError> {
        let session = match worker.session_id {
            Some(id) => state.storage.get_session(id).await?,
            None => None,
        };
        let (session, scope) = match session {
            Some(session) => {
                let scope = continued_catalogue(&session);
                (session, scope)
            }
            None => {
                let choice: WorkerModelChoice = worker
                    .model_choice
                    .as_ref()
                    .map(|name| serde_json::from_value(serde_json::json!(name)))
                    .transpose()
                    .map_err(|e| GatewayError::ConfigError(e.to_string()))?
                    .unwrap_or(WorkerModelChoice::RunDefault);
                (
                    self.session_to_open(state, worker)?,
                    choice.catalogue(&self.run.models).cloned(),
                )
            }
        };
        let place = crate::question::session_question_place(&session, &self.topic, None);
        let limits = Limits::from_stored(self.run.limits_handed_on.as_ref())?
            .for_worker(state, &place)
            .await?;
        let work = HandedWork {
            limits,
            behind: self.behind.clone(),
        };
        let (mut config, _, _) = crate::turn::resolve_turn_config_within(
            state,
            &self.topic.location(),
            &session,
            None,
            &work,
        )
        .await?;
        if let Some(scope) = scope {
            let catalogue = crate::workflow::staffing::scoped_catalogue_config(state, &scope)
                .await
                .map_err(|error| GatewayError::ConfigError(error.message().to_owned()))?;
            crate::turn::WorkflowModelCatalogue::capture(&catalogue).apply(&mut config);
        }
        if let Some(model) = &session.selected_model_id {
            if !config.models.entries.contains_key(model) {
                return Ok(false);
            }
            config.models.default.clone_from(model);
        }
        Ok(
            crate::turn::board_member_tools(state, &config, &session.agent_id)
                .offers_grant(WORKFLOW_CONTROL, BoardUse::TakePart.name()),
        )
    }

    /// The session a worker's first turn would open, for one that has not
    /// finished a turn yet.
    fn session_to_open(
        &self,
        state: &AppState,
        worker: &BoardWorkerSettings,
    ) -> Result<Session, GatewayError> {
        let open: HeldWorkerOpen = serde_json::from_value(worker.creation.clone())
            .map_err(|error| GatewayError::ConfigError(error.to_string()))?;
        let agent_id = open.agent.unwrap_or(BARE_WORKFLOW_AGENT_ID.to_owned());
        // Settled here, since resolving it for a session keeps it there.
        let choice = crate::turn::load_session_config(state, &self.topic.location(), &agent_id)?
            .permission_choice();
        let now = chrono::Utc::now();
        Ok(Session {
            id: Uuid::nil(),
            topic_id: self.topic.id,
            agent_id,
            origin: SessionOrigin::WorkflowWorker {
                run_id: self.run.id,
            },
            dispatch_bounds: SessionDispatchBounds {
                agent_ids: self.run.dispatch_bound_agent_ids.clone(),
                task_definition_ids: self.run.dispatch_bound_task_definition_ids.clone(),
                task_definition_id: open.task,
                tools: effective_call_tools(
                    self.run.workflow_call_tools.as_ref(),
                    open.tools.as_ref(),
                ),
            },
            delegated_selection: None,
            metadata: None,
            selected_model_id: open.model,
            unmatched_model_choice: None,
            active_workspace_attachment_id: None,
            archived_at: None,
            permission_preset: Some(choice.preset),
            ask_before_changes: choice.ask_before_changes,
            created_at: now,
            updated_at: now,
        })
    }
}
