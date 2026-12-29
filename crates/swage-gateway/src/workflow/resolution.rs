//! Which workflow a name or an id means.
//!
//! A topic's effective workflows are the scripts saved in it and the ones
//! its skills carry, shipped or authored. A saved script shadows a carried
//! one of the same name, and the first carrier of a name shadows the rest. A
//! carried workflow's id is derived from where its skill comes from, so
//! resolving by id never lands on another carrier's source or grants.

use serde_json::Value;
use swage_config::skill::SkillDefinition;
use swage_core::GatewayError;
use swage_storage::{NewAuditEvent, WorkflowScriptLimits, WorkflowScriptRecord};
use uuid::Uuid;

use crate::{state::AppState, turn::Limits, work_behind::HeldBy};

pub(super) const CARRIED_WORKFLOW_ID_DOMAIN: &[u8] = b"swage skill carried workflow";

#[derive(Clone)]
pub(crate) struct EffectiveWorkflow {
    pub(crate) id: Uuid,
    pub(crate) topic_id: Uuid,
    pub(crate) name: String,
    pub(crate) description: String,
    pub(crate) head_version: u32,
    pub(crate) source: String,
    pub(crate) script_version_id: Option<Uuid>,
    pub(crate) delivery_grant: Option<Value>,
    pub(crate) captured_sources_grant: bool,
    pub(crate) created_at: chrono::DateTime<chrono::Utc>,
    pub(crate) updated_at: chrono::DateTime<chrono::Utc>,
    pub(crate) immutable: bool,
    pub(crate) carrying_skill: Option<String>,
    pub(crate) argument_schema: Option<Value>,
    pub(crate) task: Option<String>,
    /// What holds its runs, as the agents that saved it left it.
    pub(crate) held: WorkflowScriptLimits,
}

/// What every run of a script is held to, whoever starts it.
pub(super) struct ScriptHold {
    pub(super) limits: Limits,
    /// The conversations whose agents saved it, as free as which it runs at
    /// most.
    pub(super) by: Vec<HeldBy>,
}

impl ScriptHold {
    /// Of a script written in the call that runs it.
    pub(super) const NONE: Self = Self {
        limits: Limits::NONE,
        by: Vec::new(),
    };
}

#[derive(Clone)]
pub(super) struct InlineWorkflowIdentity {
    pub(super) id: Uuid,
    pub(super) name: String,
    pub(super) version: u32,
}

impl EffectiveWorkflow {
    /// What its runs are held to, whoever starts them. `starter` are the
    /// limits of the run that starts this one.
    pub(super) async fn hold(
        &self,
        state: &AppState,
        topic_id: Uuid,
        starter: &Limits,
    ) -> Result<ScriptHold, GatewayError> {
        let by = crate::work_behind::script_held_by(self.held.held_by.as_ref())?;
        let limits = match &self.held.limits_handed_on {
            // A step can use a script from General in the calling topic.
            Some(stored) => {
                let place = crate::question::workflow_place(state, topic_id).await?;
                Limits::start_workflow(state, Some(stored), &place, starter).await?
            }
            None => Limits::NONE,
        };
        Ok(ScriptHold { limits, by })
    }

    /// Whole-record reviewed identity for a named `workflow_run` call, shared
    /// between `WorkflowRunTool::inspect` and
    /// `GatewayWorkflowLauncher::start_by_name_expecting`.
    ///
    /// Destructures `EffectiveWorkflow` and `WorkflowScriptLimits` exhaustively
    /// with no `..` so any field added later must be explicitly decided.
    pub(crate) fn reviewed_run_identity(
        &self,
        args: &Value,
        budget: Option<&swage_protocol::client::workflow::WorkflowBudget>,
    ) -> Value {
        let EffectiveWorkflow {
            // Excluded: row/version timestamps alone do not change what runs.
            created_at: _,
            updated_at: _,
            // Included: every field determining which script runs, its grants,
            // limits, carrying skill, task, and argument contract.
            id,
            topic_id,
            name,
            description,
            head_version,
            source,
            script_version_id,
            delivery_grant,
            captured_sources_grant,
            immutable,
            carrying_skill,
            argument_schema,
            task,
            held:
                WorkflowScriptLimits {
                    limits_handed_on,
                    held_by,
                },
        } = self;
        serde_json::json!({
            "kind": "named",
            "id": id,
            "topic_id": topic_id,
            "name": name,
            "description": description,
            "head_version": head_version,
            "source": source,
            "script_version_id": script_version_id,
            "delivery_grant": delivery_grant,
            "captured_sources_grant": captured_sources_grant,
            "immutable": immutable,
            "carrying_skill": carrying_skill,
            "argument_schema": argument_schema,
            "task": task,
            "limits_handed_on": limits_handed_on,
            "held_by": held_by,
            "args": args,
            "budget": budget,
        })
    }

    pub(crate) fn inline_run_identity(
        source: &str,
        args: &Value,
        budget: Option<&swage_protocol::client::workflow::WorkflowBudget>,
    ) -> Value {
        serde_json::json!({
            "kind": "inline",
            "source": source,
            "args": args,
            "budget": budget,
        })
    }

    pub(super) fn inline_identity(&self) -> Option<InlineWorkflowIdentity> {
        // Immutable workflows — skill-carried ones — keep their source inline
        // rather than in the authored-version tables.
        self.immutable.then(|| InlineWorkflowIdentity {
            id: self.id,
            name: self.name.clone(),
            version: self.head_version,
        })
    }

    pub(super) fn from_carried(
        topic_id: Uuid,
        skill: &SkillDefinition,
        name: String,
        source: String,
        captured_sources_grant: bool,
    ) -> Result<Self, String> {
        let identity = carried_workflow_identity(skill, &name);
        let meta = swage_workflow::script_meta(&source).map_err(|error| {
            format!(
                "workflow {name} carried by skill {} has invalid metadata: {error}",
                skill.name
            )
        })?;
        Ok(Self {
            id: crate::synthetic_id::synthetic_id(CARRIED_WORKFLOW_ID_DOMAIN, topic_id, &identity),
            topic_id,
            name,
            description: format!("Workflow carried by the {} skill.", skill.name),
            head_version: 1,
            source,
            script_version_id: None,
            delivery_grant: None,
            captured_sources_grant,
            created_at: chrono::DateTime::UNIX_EPOCH,
            updated_at: chrono::DateTime::UNIX_EPOCH,
            immutable: true,
            carrying_skill: Some(skill.name.clone()),
            argument_schema: meta.argument_schema,
            task: meta.task,
            held: WorkflowScriptLimits::default(),
        })
    }
}

/// The name a carried workflow's id is derived from. It names where the
/// carrying skill comes from as well as the skill and the workflow: a skill
/// the product ships and a skill a topic or a person authors under the same
/// name carry workflows with different ids, so resolving a run's workflow by
/// id never lands on the other one's source or grants, whichever of the two
/// discovery happens to find in the scope that resolves it.
fn carried_workflow_identity(skill: &SkillDefinition, workflow: &str) -> String {
    let provenance = if skill.shipped { "shipped" } else { "authored" };
    format!("{provenance}:{}/{workflow}", skill.name)
}

async fn carried_workflows(
    state: &AppState,
    topic_id: Uuid,
    skills: &[SkillDefinition],
) -> Result<Vec<EffectiveWorkflow>, String> {
    let mut workflows = Vec::new();
    for skill in skills {
        if skill.shipped {
            for file in crate::shipped_skills::workflow_files(&skill.name) {
                let name = file
                    .path
                    .rsplit_once('/')
                    .and_then(|(_, file)| file.strip_suffix(".js"))
                    .ok_or_else(|| format!("invalid shipped workflow path: {}", file.path))?;
                match EffectiveWorkflow::from_carried(
                    topic_id,
                    skill,
                    name.into(),
                    file.contents.into(),
                    file.captured_sources_grant,
                ) {
                    Ok(workflow) => workflows.push(workflow),
                    Err(error) => {
                        record_carried_workflow_exclusion(
                            state,
                            topic_id,
                            &skill.name,
                            name,
                            &error,
                        )
                        .await;
                    }
                }
            }
            continue;
        }

        let directory = skill
            .source_path
            .parent()
            .ok_or_else(|| format!("skill {} has no source directory", skill.name))?
            .join("workflows");
        let entries = match std::fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(format!(
                    "failed to read workflows carried by skill {}: {error}",
                    skill.name
                ));
            }
        };
        let mut paths = Vec::new();
        for entry in entries {
            let path = entry
                .map_err(|error| {
                    format!(
                        "failed to inspect workflows carried by skill {}: {error}",
                        skill.name
                    )
                })?
                .path();
            if path.extension().is_some_and(|extension| extension == "js") {
                paths.push(path);
            }
        }
        paths.sort();
        for path in paths {
            let Some(name) = path.file_stem().and_then(|name| name.to_str()) else {
                continue;
            };
            let source = std::fs::read_to_string(&path).map_err(|error| {
                format!(
                    "failed to read workflow {} carried by skill {}: {error}",
                    path.display(),
                    skill.name
                )
            })?;
            match EffectiveWorkflow::from_carried(topic_id, skill, name.into(), source, false) {
                Ok(workflow) => workflows.push(workflow),
                Err(error) => {
                    record_carried_workflow_exclusion(state, topic_id, &skill.name, name, &error)
                        .await;
                }
            }
        }
    }
    Ok(workflows)
}

async fn record_carried_workflow_exclusion(
    state: &AppState,
    topic_id: Uuid,
    skill_name: &str,
    workflow_name: &str,
    error: &str,
) {
    tracing::warn!(%error, skill = skill_name, workflow = workflow_name, "excluding carried workflow with invalid metadata");
    if let Err(audit_error) = state
        .storage
        .create_audit_event(NewAuditEvent {
            id: Uuid::new_v4().to_string(),
            session_id: None,
            entity_kind: "workflow_script".into(),
            entity_id: format!("{skill_name}/{workflow_name}"),
            event_kind: "excluded".into(),
            summary: "Excluded carried workflow with invalid metadata".into(),
            metadata: serde_json::json!({
                "topic_id": topic_id,
                "skill": skill_name,
                "workflow": workflow_name,
                "error": error,
            }),
        })
        .await
    {
        tracing::warn!(%audit_error, skill = skill_name, workflow = workflow_name, "could not audit carried workflow exclusion");
    }
}

pub(super) async fn discover_skills_for_topic(
    state: &AppState,
    topic_id: Uuid,
    agent_id: Option<&str>,
) -> Result<Vec<SkillDefinition>, String> {
    crate::skill::discover_available_for_topic_from_config(state, topic_id, agent_id).await
}

/// The skills whose workflows `agent_id` would find in a topic it may not
/// belong to: with its own skill layer where the topic holds that agent, and
/// the topic's alone where it does not, or where a person is asking.
pub(super) async fn discover_skills_for_reader(
    state: &AppState,
    topic_id: Uuid,
    agent_id: Option<&str>,
) -> Result<Vec<SkillDefinition>, String> {
    let layer = match agent_id {
        // A bare workflow worker has no skill layer of its own.
        None | Some(swage_config::RESERVED_WORKFLOW_AGENT_ID) => None,
        Some(agent_id) => crate::skill::agent_scope_is_visible(state, topic_id, agent_id)
            .await
            .map_err(|error| error.to_string())?
            .then_some(agent_id),
    };
    discover_skills_for_topic(state, topic_id, layer).await
}

fn authored_workflow(record: WorkflowScriptRecord) -> Result<EffectiveWorkflow, String> {
    // A run resolved from a script reads the grant the script may actually
    // use, never the stored column: a model-authored script resolves none.
    // See service::workflow_script.
    let delivery_grant = record.effective_delivery_grant();
    let held = record.limits();
    let WorkflowScriptRecord {
        id,
        topic_id,
        name,
        description,
        // Computed above via `effective_delivery_grant()` and `limits()`, which
        // also account for `authoring_session_id`.
        delivery_grant: _,
        authoring_session_id: _,
        limits_handed_on: _,
        held_by: _,
        captured_sources_grant,
        head,
        created_at,
        updated_at,
    } = record;
    let meta = swage_workflow::script_meta(&head.source)?;
    Ok(EffectiveWorkflow {
        id,
        topic_id,
        name,
        description,
        head_version: head.version,
        source: head.source,
        script_version_id: Some(head.id),
        delivery_grant,
        captured_sources_grant,
        created_at,
        updated_at,
        immutable: false,
        carrying_skill: None,
        argument_schema: meta.argument_schema,
        task: meta.task,
        held,
    })
}

pub(crate) async fn resolve_workflow_by_name(
    state: &AppState,
    topic_id: Uuid,
    name: &str,
    skills: &[SkillDefinition],
) -> Result<Option<EffectiveWorkflow>, String> {
    if let Some(record) = state
        .storage
        .list_workflow_scripts(topic_id)
        .await
        .map_err(|error| error.to_string())?
        .into_iter()
        .find(|script| script.name == name)
    {
        return authored_workflow(record).map(Some);
    }
    Ok(carried_workflows(state, topic_id, skills)
        .await?
        .into_iter()
        .find(|workflow| workflow.name == name))
}

/// The workflow `id` names, as `agent_id` starting it by name would run it,
/// or as a person would where there is none.
pub(super) async fn resolve_workflow_by_id(
    state: &AppState,
    id: Uuid,
    agent_id: Option<&str>,
) -> Result<Option<EffectiveWorkflow>, String> {
    if let Some(record) = state
        .storage
        .get_workflow_script(id)
        .await
        .map_err(|error| error.to_string())?
    {
        return authored_workflow(record).map(Some);
    }
    for topic in state
        .topic_store
        .list_scopes()
        .await
        .map_err(|error| error.to_string())?
    {
        let skills = discover_skills_for_reader(state, topic.id, agent_id).await?;
        if let Some(workflow) = list_effective_workflows(state, topic.id, &skills)
            .await?
            .into_iter()
            .find(|workflow| workflow.id == id)
        {
            return Ok(Some(workflow));
        }
    }
    Ok(None)
}

pub(super) async fn list_effective_workflows(
    state: &AppState,
    topic_id: Uuid,
    skills: &[SkillDefinition],
) -> Result<Vec<EffectiveWorkflow>, String> {
    let records = state
        .storage
        .list_workflow_scripts(topic_id)
        .await
        .map_err(|error| error.to_string())?;
    let authored_names: std::collections::HashSet<_> =
        records.iter().map(|record| record.name.clone()).collect();
    let mut workflows = Vec::with_capacity(records.len());
    for record in records {
        workflows.push(authored_workflow(record)?);
    }
    // Carried workflows arrive in skill precedence order (the discovery
    // sort), so the first carrier of a name wins and later ones are shadowed.
    let mut effective_names = authored_names;
    for workflow in carried_workflows(state, topic_id, skills).await? {
        if effective_names.insert(workflow.name.clone()) {
            workflows.push(workflow);
        }
    }
    workflows.sort_by(|left, right| left.name.cmp(&right.name));
    Ok(workflows)
}

#[cfg(test)]
mod tests;
