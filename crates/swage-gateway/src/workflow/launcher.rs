//! A session's agent starting a run through its tool.
//!
//! `WorkflowLauncher` is what the tool calls: a run by name or from inline
//! source, bounded by what the dispatching session may dispatch, and, where
//! the call waits, the settled run or the run still running once the wait
//! ends.

use serde_json::Value;
use swage_protocol::client::workflow::WorkflowBudget;
use uuid::Uuid;

use super::private_replies::{RunReader, keep_from_runs};
use super::resolution::{InlineWorkflowIdentity, ScriptHold, resolve_workflow_by_name};
use super::run_projection::run_wire;
use super::start::{SessionRunBounds, start_run};

use crate::{state::AppState, turn::Limits};

#[async_trait::async_trait]
pub trait WorkflowLauncher: Send + Sync {
    async fn start_by_name(
        &self,
        session_id: Uuid,
        name: &str,
        args: Value,
        budget: Option<WorkflowBudget>,
        wait: bool,
    ) -> Result<Value, String>;

    async fn start_inline(
        &self,
        session_id: Uuid,
        source: &str,
        args: Value,
        budget: Option<WorkflowBudget>,
        wait: bool,
    ) -> Result<Value, String>;
}

pub struct GatewayWorkflowLauncher {
    starting_turn: Option<Uuid>,
    asker: Option<crate::work_behind::Asker>,
    state: AppState,
    /// The limits of the turn that starts the run.
    limits: Limits,
    /// How long a call that waits holds for its run to settle.
    wait_limit: std::time::Duration,
}

impl GatewayWorkflowLauncher {
    pub fn new(state: AppState) -> Self {
        Self {
            state,
            starting_turn: None,
            asker: None,
            limits: Limits::NONE,
            wait_limit: std::time::Duration::from_secs(600),
        }
    }

    /// Start runs held to `limits`, those of the turn that asks for them.
    pub(crate) fn within(mut self, limits: Limits) -> Self {
        self.limits = limits;
        self
    }

    /// Start runs for the tool call `ctx` serves.
    pub(crate) fn called_by(mut self, ctx: &dyn swage_tool::context::ToolContext) -> Self {
        self.starting_turn = ctx.turn_id();
        self.asker = crate::work_behind::Asker::of_tool(ctx);
        self
    }

    #[cfg(test)]
    pub(crate) fn with_wait_limit(mut self, wait_limit: std::time::Duration) -> Self {
        self.wait_limit = wait_limit;
        self
    }

    /// Start a named workflow only if the resolved script still matches
    /// `expected_version_digest` (when supplied from `VersionReview`).
    pub(crate) async fn start_by_name_expecting(
        &self,
        session_id: Uuid,
        name: &str,
        args: Value,
        budget: Option<WorkflowBudget>,
        wait: bool,
        expected_version_digest: Option<&str>,
    ) -> Result<Value, String> {
        let session = self
            .state
            .storage
            .get_session(session_id)
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| format!("session {session_id} was not found"))?;
        let skills = crate::skill::discover_available_for_session(&self.state, session_id).await?;
        let script = resolve_workflow_by_name(&self.state, session.topic_id, name, &skills)
            .await?
            .ok_or_else(|| format!("workflow script {name:?} was not found"))?;
        if let Some(expected) = expected_version_digest {
            let identity = script.reviewed_run_identity(&args, budget.as_ref());
            if swage_core::canonical_json_hash(&identity) != expected {
                return Err(
                    "this workflow changed while waiting for your answer, so nothing was started. \
                     Review the workflow again before retrying."
                        .into(),
                );
            }
        }
        let hold = script
            .hold(&self.state, session.topic_id, &self.limits)
            .await
            .map_err(|error| error.to_string())?;
        self.start_for_session(
            session,
            &skills,
            script.script_version_id,
            script.inline_identity(),
            script.source,
            script.delivery_grant,
            script.carrying_skill,
            script.argument_schema,
            script.task,
            args,
            budget,
            wait,
            hold,
        )
        .await
    }
}

#[async_trait::async_trait]
impl WorkflowLauncher for GatewayWorkflowLauncher {
    async fn start_by_name(
        &self,
        session_id: Uuid,
        name: &str,
        args: Value,
        budget: Option<WorkflowBudget>,
        wait: bool,
    ) -> Result<Value, String> {
        self.start_by_name_expecting(session_id, name, args, budget, wait, None)
            .await
    }

    async fn start_inline(
        &self,
        session_id: Uuid,
        source: &str,
        args: Value,
        budget: Option<WorkflowBudget>,
        wait: bool,
    ) -> Result<Value, String> {
        let session = self
            .state
            .storage
            .get_session(session_id)
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| format!("session {session_id} was not found"))?;
        let meta = swage_workflow::script_meta(source)
            .map_err(|error| format!("inline workflow has invalid metadata: {error}"))?;
        self.start_for_session(
            session,
            &[],
            None,
            None,
            source.to_owned(),
            None,
            None,
            meta.argument_schema,
            meta.task,
            args,
            budget,
            wait,
            ScriptHold::NONE,
        )
        .await
    }
}

impl GatewayWorkflowLauncher {
    /// A workflow a skill carries runs with that skill active in the
    /// conversation that started it, activated as a person's or the model's
    /// own activation is. Returns the skill's name when this start activated
    /// it. A failed activation leaves the run going and is logged.
    async fn activate_carrying_skill(
        &self,
        session_id: Uuid,
        skill: &str,
        available_skills: &[swage_config::skill::SkillDefinition],
    ) -> Option<String> {
        let tokeniser = swage_context::tokeniser::TiktokenTokeniser::new(
            self.state.active_config().default_model_id(),
        );
        match crate::skill::SkillManager::activate(
            session_id,
            skill,
            available_skills,
            self.state.storage.as_ref(),
            &tokeniser,
        )
        .await
        {
            Ok(crate::skill::SkillActivationResult::Activated { name, .. }) => Some(name),
            Ok(crate::skill::SkillActivationResult::AlreadyActive) => None,
            Err(error) => {
                tracing::warn!(%session_id, skill, error = ?error, "could not activate the skill that carries a started workflow");
                None
            }
        }
    }

    async fn start_for_session(
        &self,
        session: swage_storage::Session,
        available_skills: &[swage_config::skill::SkillDefinition],
        script_version_id: Option<Uuid>,
        inline_identity: Option<InlineWorkflowIdentity>,
        source: String,
        delivery_grant: Option<Value>,
        carrying_skill: Option<String>,
        argument_schema: Option<Value>,
        task: Option<String>,
        args: Value,
        budget: Option<WorkflowBudget>,
        wait: bool,
        script_hold: ScriptHold,
    ) -> Result<Value, String> {
        let bounds = SessionRunBounds::of(&self.state, &session).await?;
        let models = conversation_run_models(&self.state, &session, None).await?;
        let run = start_run(
            self.state.clone(),
            session.topic_id,
            Some(session.id),
            self.starting_turn,
            self.asker,
            script_version_id,
            inline_identity,
            source,
            argument_schema,
            task,
            args,
            budget.unwrap_or_default(),
            delivery_grant,
            carrying_skill.clone(),
            bounds.agent_ids,
            bounds.task_definition_ids,
            bounds.workflow_call_tools,
            bounds.worker_placement,
            Some(models),
            None,
            self.limits.clone(),
            script_hold,
        )
        .await
        .map_err(|error| error.message().to_owned())?;
        let activated_skill = match carrying_skill {
            Some(skill) => {
                self.activate_carrying_skill(session.id, &skill, available_skills)
                    .await
            }
            None => None,
        };
        if wait {
            // A run still going when the wait ends is returned below as it
            // stands, `running`, with its id and page: the run goes on, and the
            // caller reads it later instead of starting the work again.
            let settled = tokio::time::timeout(self.wait_limit, async {
                loop {
                    let record = self
                        .state
                        .storage
                        .get_workflow_run(run.id)
                        .await
                        .map_err(|error| error.to_string())?
                        .ok_or_else(|| "workflow run disappeared".to_string())?;
                    if record.state != "running" {
                        return Ok::<_, String>(());
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                }
            })
            .await;
            if let Ok(settled) = settled {
                settled?;
            }
        } else {
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        let record = self
            .state
            .storage
            .get_workflow_run(run.id)
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "workflow run disappeared".to_string())?;
        let status_as_of = chrono::Utc::now();
        let mut run = run_wire(record).map_err(|error| error.message().to_owned())?;
        keep_from_runs(
            &self.state,
            RunReader::Session(session.id),
            std::slice::from_mut(&mut run),
        )
        .await;
        let workers_dispatched = run.terminal_account.as_ref().map(|account| {
            let workers = &account.workers;
            (workers.done.len()
                + workers.failed.len()
                + workers.cut_short.len()
                + workers.unsettled.len()) as u32
        });
        serde_json::to_value(swage_protocol::client::workflow::WorkflowRunStartResult {
            view_url: format!("/workflow-runs/{}", run.id),
            run,
            workers_dispatched,
            status_as_of,
            activated_skill,
        })
        .map_err(|error| error.to_string())
    }
}

#[cfg(test)]
mod tests;

/// The models a run a conversation starts works with. Every model the run
/// names (a model role, a wake check's model, a model a call names) is read
/// in the conversation's own catalogue. Work that names none runs on the
/// conversation's model, read in the catalogue it came from: its own, or
/// for a delegated child on a model it was handed, the configuration that
/// model came from, and recorded as the model that key names now, so the
/// key is not taken for another model later. A model that configuration no
/// longer offers as that model is still the conversation's, so work on it
/// (the run itself, here) is refused by its name.
///
/// `turn_model` is the catalogue key the calling turn runs on, where a step
/// of that turn starts the run; a key other than the conversation's model
/// is the turn's own choice from the conversation's own catalogue.
pub(super) async fn conversation_run_models(
    state: &AppState,
    session: &swage_storage::Session,
    turn_model: Option<String>,
) -> Result<swage_storage::WorkflowRunModels, String> {
    let as_run_scope =
        |scope: swage_storage::ModelProviderScope| swage_storage::WorkflowCatalogueScope {
            topic_id: scope.topic_id,
            agent_id: Some(scope.agent_id),
        };
    let own = as_run_scope(crate::turn::own_provider_scope(session));
    let conversation = crate::turn::conversation_model(state, session)
        .await
        .map_err(|error| error.to_string())?;
    let (inherited, inherited_scope, inherited_model) = match (conversation, turn_model) {
        (Some(conversation), turn_model)
            if turn_model
                .as_ref()
                .is_none_or(|key| *key == conversation.key) =>
        {
            let crate::turn::ModelStanding::Offered { entry, .. } = &conversation.standing else {
                let reason = conversation
                    .standing
                    .unavailable_reason()
                    .unwrap_or("no longer offered");
                return Err(super::staffing::conversation_model_refusal(
                    &conversation.key,
                    reason,
                ));
            };
            let started_on = swage_storage::WorkflowModelIdentity {
                provider_id: entry.provider_id.clone(),
                model_id: entry.model_id.clone(),
            };
            (
                Some(conversation.key),
                Some(as_run_scope(conversation.provider_scope)),
                Some(started_on),
            )
        }
        (_, turn_model) => {
            let started_on = match turn_model.as_deref() {
                Some(key) => {
                    let config = super::staffing::scoped_catalogue_config(state, &own)
                        .await
                        .map_err(|error| error.message().to_owned())?;
                    super::agent_call::model_identity(&config, key)
                }
                None => None,
            };
            (turn_model, None, started_on)
        }
    };
    Ok(swage_storage::WorkflowRunModels {
        catalogue_scope: Some(own),
        inherited,
        inherited_scope,
        inherited_model,
        ..Default::default()
    })
}
