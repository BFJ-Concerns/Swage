//! Workflow-script mutations: validate, apply through the store, record.
//!
//! Saved workflows are configuration — a named, versioned thing the topic
//! keeps and later runs — so every save and update lands here rather than on
//! the store directly, and every one of them leaves a `configuration_change`
//! record naming the surface and the session behind it (see
//! `config_change.rs`).
//!
//! ## Agent-authored scripts never carry a delivery grant
//!
//! A script's delivery grant names the endpoints its run may push effects to;
//! it is how work leaves the machine. A model that could attach a grant to a
//! script it wrote and then start that script would have written itself
//! authority its own session never held, with `workflow_run` as the trigger.
//! The grant is therefore withheld structurally, not gated on a prompt: a save
//! that names an authoring session is refused if it carries a grant, the row
//! records the authoring session durably, and every run-start path reads the
//! grant through [`WorkflowScriptRecord::effective_delivery_grant`], which
//! yields nothing for an agent-authored row. An operator who wants a model's
//! script to deliver re-creates it through the operator surface, where the
//! creation is theirs and is recorded as theirs.

use uuid::Uuid;

use swage_core::{GatewayError, StorageError};
use swage_storage::{
    LimitsChange, NewWorkflowScript, UpdateWorkflowScript, WorkflowScriptLimits,
    WorkflowScriptRecord,
};

use crate::config_change::{ConfigChange, record_config_change};
use crate::state::AppState;
use crate::turn::Limits;
use crate::work_behind::holding_script;

/// The outcome a mutation surface reports: which script changed and a
/// human-readable account of what happened. The full record is the audit
/// trail's.
#[derive(Debug)]
pub struct WorkflowScriptChange {
    pub script_id: Uuid,
    pub name: String,
    pub head_version: u32,
    pub created: bool,
    pub summary: String,
}

/// A script as a caller asks for it to be saved.
pub struct WorkflowScriptDraft {
    pub topic_id: Uuid,
    pub name: String,
    pub description: String,
    pub source: String,
    pub delivery_grant: Option<serde_json::Value>,
    pub captured_sources_grant: bool,
    /// The conversation authoring the script, when a model is authoring it.
    pub authoring_session_id: Option<Uuid>,
    /// What the script's runs are held to, with the conversation authoring it:
    /// the limits of the agent saving it.
    pub(crate) limits: Limits,
}

/// What an update changes; every field absent leaves the script alone.
#[derive(Default)]
pub struct WorkflowScriptEdit {
    pub description: Option<String>,
    pub source: Option<String>,
    pub delivery_grant: Option<serde_json::Value>,
    pub captured_sources_grant: Option<bool>,
    /// Set when a conversation is writing this version. The row records it,
    /// so a script a model rewrote is a model's script from then on however
    /// it began; it is never cleared here, only by an operator re-creating
    /// the script through the operator surface.
    pub authoring_session_id: Option<Uuid>,
    /// The limits of the agent making the change. They and the conversation
    /// it is made in hold the script's runs from then on beside what held
    /// them already. A person's change lifts all of it.
    pub(crate) limits: Limits,
}

/// Create a new saved workflow script in a topic, recorded.
pub async fn create_workflow_script(
    state: &AppState,
    draft: WorkflowScriptDraft,
    source_surface: &str,
    session_id: Option<Uuid>,
) -> Result<WorkflowScriptChange, GatewayError> {
    let draft = validate_draft(draft)?;
    if find_by_name(state, draft.topic_id, &draft.name)
        .await?
        .is_some()
    {
        return Err(GatewayError::TopicConflict(format!(
            "a workflow script named '{}' already exists in this topic",
            draft.name
        )));
    }

    let name = draft.name.clone();
    let topic_id = draft.topic_id;
    let held_by = match draft.authoring_session_id {
        Some(author) => Some(holding_script(state, author, None).await?),
        None => None,
    };
    let (record, _) = state
        .storage
        .create_workflow_script(NewWorkflowScript {
            topic_id,
            name: draft.name,
            description: draft.description,
            source: draft.source,
            delivery_grant: draft.delivery_grant,
            captured_sources_grant: draft.captured_sources_grant,
            authoring_session_id: draft.authoring_session_id,
            limits_handed_on: draft.limits.stored_for_later(),
            held_by,
        })
        .await
        .map_err(GatewayError::from)?;
    let summary = format!("created workflow script '{name}' in topic {topic_id}");

    record_config_change(
        state,
        ConfigChange {
            entity_kind: "workflow_script",
            entity_id: &record.id.to_string(),
            action: "create_workflow_script",
            source: source_surface,
            session_id,
            summary: &summary,
            prior_state: None,
            new_state: Some(snapshot(&record)),
        },
    )
    .await?;

    Ok(WorkflowScriptChange {
        script_id: record.id,
        name,
        head_version: record.head.version,
        created: true,
        summary,
    })
}

/// Change a saved workflow script — a new source version, a new description,
/// a changed grant — recorded with the state it replaced. A person's change
/// that changes nothing writes nothing: the script is still whoever's it was.
pub async fn update_workflow_script(
    state: &AppState,
    id: Uuid,
    edit: WorkflowScriptEdit,
    source_surface: &str,
    session_id: Option<Uuid>,
) -> Result<WorkflowScriptChange, GatewayError> {
    // An update keeps the existing name. A source header can set its description.
    let source_meta = edit.source.as_deref().map(validate_source).transpose()?;
    let description = source_meta
        .and_then(|meta| meta.description)
        .or(edit.description);
    let (record, updated) = loop {
        let record = state
            .storage
            .get_workflow_script(id)
            .await?
            .ok_or_else(|| {
                GatewayError::ValidationError(format!(
                    "no workflow script {id} exists in this topic"
                ))
            })?;
        refuse_delivery_change(
            &record,
            edit.delivery_grant.is_some(),
            edit.authoring_session_id,
        )?;
        let limits = match edit.authoring_session_id {
            Some(author) => {
                let kept = edit
                    .limits
                    .clone()
                    .kept_for_later(
                        record.limits_handed_on.as_ref(),
                        crate::question::SessionAnswers::read_every(state),
                    )
                    .await?;
                LimitsChange::Hold {
                    to: WorkflowScriptLimits {
                        limits_handed_on: match kept {
                            LimitsChange::Hold { to, .. } => Some(to),
                            LimitsChange::Lift => None,
                        },
                        held_by: Some(
                            holding_script(state, author, record.held_by.as_ref()).await?,
                        ),
                    },
                    worked_out_from: Some(record.limits()),
                }
            }
            None => LimitsChange::Lift,
        };
        let update = UpdateWorkflowScript {
            description: description.clone(),
            source: edit.source.clone(),
            delivery_grant: edit.delivery_grant.clone(),
            captured_sources_grant: edit.captured_sources_grant,
            authoring_session_id: edit.authoring_session_id,
            limits,
        };
        if edit.authoring_session_id.is_none() && changes_nothing(&update, &record) {
            return Ok(WorkflowScriptChange {
                script_id: id,
                summary: format!("workflow script '{}' is as it was", record.name),
                name: record.name,
                head_version: record.head.version,
                created: false,
            });
        }
        match state.storage.update_workflow_script(id, update).await {
            // Another agent saved it since the limits were worked out.
            Err(StorageError::Superseded { .. }) => {}
            updated => break (record, updated?),
        }
    };
    let new_version = updated.head.version;
    let summary = format!(
        "updated workflow script '{}' to version {new_version}",
        updated.name
    );

    record_config_change(
        state,
        ConfigChange {
            entity_kind: "workflow_script",
            entity_id: &id.to_string(),
            action: "update_workflow_script",
            source: source_surface,
            session_id,
            summary: &summary,
            prior_state: Some(snapshot(&record)),
            new_state: Some(snapshot(&updated)),
        },
    )
    .await?;

    Ok(WorkflowScriptChange {
        script_id: id,
        name: updated.name,
        head_version: new_version,
        created: false,
        summary,
    })
}

/// Refuse a change that would let a conversation's script deliver, or let a
/// conversation write over one that does.
fn refuse_delivery_change(
    record: &WorkflowScriptRecord,
    grants: bool,
    author: Option<Uuid>,
) -> Result<(), GatewayError> {
    if grants && author.is_some() {
        return Err(agent_authored_grant_refusal());
    }
    if grants && record.authoring_session_id.is_some() {
        return Err(GatewayError::ValidationError(format!(
            "'{}' was authored by a conversation and cannot be granted delivery; \
             create the workflow through the operator surface to give it delivery targets",
            record.name
        )));
    }
    // A delivering script is the operator's own configuration: a conversation
    // neither inherits its grant by writing a new version over it nor gets to
    // silently take delivery away from it.
    if author.is_some() && record.delivery_grant.is_some() {
        return Err(GatewayError::ValidationError(format!(
            "'{}' carries delivery targets and was not authored in a conversation; \
             save your workflow under a different name",
            record.name
        )));
    }
    Ok(())
}

/// Whether everything `update` gives is what `record` has already.
fn changes_nothing(update: &UpdateWorkflowScript, record: &WorkflowScriptRecord) -> bool {
    fn same<T: PartialEq>(given: Option<&T>, now: Option<&T>) -> bool {
        given.is_none() || given == now
    }
    same(update.description.as_ref(), Some(&record.description))
        && same(update.source.as_ref(), Some(&record.head.source))
        && same(
            update.delivery_grant.as_ref(),
            record.delivery_grant.as_ref(),
        )
        && same(
            update.captured_sources_grant.as_ref(),
            Some(&record.captured_sources_grant),
        )
}

/// Save a script by name: a new script where the topic has none by that name,
/// a new version of the topic's own script where it does.
///
/// A shipped or skill-carried workflow of the same name is left untouched —
/// the topic's script shadows it from then on, which is the same direction an
/// operator's own copy takes.
pub async fn save_workflow_script(
    state: &AppState,
    draft: WorkflowScriptDraft,
    source_surface: &str,
    session_id: Option<Uuid>,
) -> Result<WorkflowScriptChange, GatewayError> {
    let draft = validate_draft(draft)?;
    match find_by_name(state, draft.topic_id, &draft.name).await? {
        Some(existing) => {
            update_workflow_script(
                state,
                existing.id,
                WorkflowScriptEdit {
                    description: Some(draft.description),
                    source: Some(draft.source),
                    delivery_grant: draft.delivery_grant,
                    captured_sources_grant: Some(draft.captured_sources_grant),
                    authoring_session_id: draft.authoring_session_id,
                    limits: draft.limits,
                },
                source_surface,
                session_id,
            )
            .await
        }
        None => create_workflow_script(state, draft, source_surface, session_id).await,
    }
}

/// Validate a draft before anything is written, normalising the name and
/// description the script's own `meta` header declares.
fn validate_draft(mut draft: WorkflowScriptDraft) -> Result<WorkflowScriptDraft, GatewayError> {
    let meta = validate_source(&draft.source)?;
    if let Some(name) = meta.name {
        draft.name = name;
    }
    if let Some(description) = meta.description {
        draft.description = description;
    }
    validate_name(&draft.name)?;
    if draft.delivery_grant.is_some() && draft.authoring_session_id.is_some() {
        return Err(agent_authored_grant_refusal());
    }
    Ok(draft)
}

fn validate_source(source: &str) -> Result<swage_workflow::ScriptMeta, GatewayError> {
    if source.trim().is_empty() {
        return Err(GatewayError::ValidationError(
            "a workflow script needs source".into(),
        ));
    }
    swage_workflow::script_meta(source).map_err(GatewayError::ValidationError)
}

fn validate_name(name: &str) -> Result<(), GatewayError> {
    if name.trim().is_empty() {
        return Err(GatewayError::ValidationError(
            "a workflow script needs a name, in the call or in the script's meta header".into(),
        ));
    }
    if name.len() > 64 {
        return Err(GatewayError::ValidationError(
            "workflow script names are at most 64 characters".into(),
        ));
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(GatewayError::ValidationError(
            "workflow script names are ASCII letters, digits, hyphens, and underscores".into(),
        ));
    }
    Ok(())
}

fn agent_authored_grant_refusal() -> GatewayError {
    GatewayError::ValidationError(
        "a workflow authored in a conversation cannot carry a delivery grant".into(),
    )
}

async fn find_by_name(
    state: &AppState,
    topic_id: Uuid,
    name: &str,
) -> Result<Option<WorkflowScriptRecord>, GatewayError> {
    Ok(state
        .storage
        .list_workflow_scripts(topic_id)
        .await
        .map_err(GatewayError::from)?
        .into_iter()
        .find(|script| script.name == name))
}

/// The script's whole state as the audit record carries it. The source lives
/// in versions rather than the row, so the snapshot names the version a reader
/// can fetch rather than inlining a script body into the audit trail.
fn snapshot(record: &WorkflowScriptRecord) -> serde_json::Value {
    serde_json::json!({
        "id": record.id,
        "topic_id": record.topic_id,
        "name": record.name,
        "description": record.description,
        "head_version": record.head.version,
        "delivery_grant": &record.delivery_grant,
        "captured_sources_grant": record.captured_sources_grant,
        "authoring_session_id": record.authoring_session_id,
        "created_at": record.created_at,
        "updated_at": record.updated_at,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use swage_storage::{NewSession, SqliteStorage, Storage, TopicStore};

    const SOURCE: &str = "return 1;";

    fn draft(topic_id: Uuid, name: &str) -> WorkflowScriptDraft {
        WorkflowScriptDraft {
            topic_id,
            name: name.into(),
            description: "A saved workflow.".into(),
            source: SOURCE.into(),
            delivery_grant: None,
            captured_sources_grant: Default::default(),
            authoring_session_id: None,
            limits: Limits::NONE,
        }
    }

    fn state() -> AppState {
        let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
        AppState::for_test(
            Arc::clone(&storage) as Arc<dyn Storage>,
            Arc::clone(&storage) as Arc<dyn TopicStore>,
            Arc::new(crate::test_support::MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
        )
    }

    /// A real session row: the audit trail's session reference is a foreign key,
    /// so a save naming a session only records against one that exists.
    async fn session(state: &AppState, topic_id: Uuid) -> Uuid {
        state
            .storage
            .create_session(NewSession {
                agent_id: "current-agent".into(),
                ..swage_storage::fixtures::new_session(topic_id)
            })
            .await
            .expect("session")
            .id
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn refuses_a_delivery_grant_on_an_agent_authored_save() {
        let state = state();
        let topic = state.topic_store.general_scope().await.unwrap();
        let mut draft = draft(topic.id, "escalate");
        draft.delivery_grant = Some(serde_json::json!({"targets": ["webhook"]}));
        draft.authoring_session_id = Some(Uuid::new_v4());

        let error = save_workflow_script(&state, draft, "workflow_save", None)
            .await
            .expect_err("an agent-authored grant must be refused");
        assert!(
            matches!(&error, GatewayError::ValidationError(message)
                if message.contains("cannot carry a delivery grant")),
            "unexpected error: {error}"
        );
        assert!(
            state
                .storage
                .list_workflow_scripts(topic.id)
                .await
                .unwrap()
                .is_empty(),
            "the refused save must not have written a row"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_agent_authored_script_resolves_no_delivery_grant() {
        let state = state();
        let topic = state.topic_store.general_scope().await.unwrap();
        let session = session(&state, topic.id).await;
        let mut draft = draft(topic.id, "authored");
        draft.authoring_session_id = Some(session);
        let change = save_workflow_script(&state, draft, "workflow_save", Some(session))
            .await
            .unwrap();

        // An operator-side field write on the row must not re-arm delivery.
        state
            .storage
            .update_workflow_script(
                change.script_id,
                swage_storage::UpdateWorkflowScript {
                    delivery_grant: Some(serde_json::json!({"targets": ["webhook"]})),
                    ..swage_storage::UpdateWorkflowScript::BY_A_PERSON
                },
            )
            .await
            .unwrap();
        let record = state
            .storage
            .get_workflow_script(change.script_id)
            .await
            .unwrap()
            .expect("the saved script");
        assert!(record.delivery_grant.is_some(), "the column holds the ask");
        assert_eq!(
            record.effective_delivery_grant(),
            None,
            "an agent-authored script must resolve no delivery grant"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_operator_script_keeps_its_delivery_grant() {
        let state = state();
        let topic = state.topic_store.general_scope().await.unwrap();
        let mut draft = draft(topic.id, "operator-authored");
        draft.delivery_grant = Some(serde_json::json!({"targets": ["webhook"]}));
        let change = save_workflow_script(&state, draft, "operator_http", None)
            .await
            .unwrap();
        let record = state
            .storage
            .get_workflow_script(change.script_id)
            .await
            .unwrap()
            .expect("the saved script");
        assert!(record.effective_delivery_grant().is_some());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_second_save_appends_a_version_rather_than_a_row() {
        let state = state();
        let topic = state.topic_store.general_scope().await.unwrap();
        let first = save_workflow_script(&state, draft(topic.id, "sweep"), "workflow_save", None)
            .await
            .unwrap();
        assert!(first.created);
        assert_eq!(first.head_version, 1);

        let mut second = draft(topic.id, "sweep");
        second.source = "return 2;".into();
        let second = save_workflow_script(&state, second, "workflow_save", None)
            .await
            .unwrap();
        assert!(!second.created);
        assert_eq!(second.script_id, first.script_id);
        assert_eq!(second.head_version, 2);
        assert_eq!(
            state
                .storage
                .list_workflow_scripts(topic.id)
                .await
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            state
                .storage
                .get_workflow_script(first.script_id)
                .await
                .unwrap()
                .unwrap()
                .head
                .source,
            "return 2;"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_meta_header_names_the_saved_script() {
        let state = state();
        let topic = state.topic_store.general_scope().await.unwrap();
        let mut draft = draft(topic.id, "ignored");
        draft.source =
            "export const meta = { name: \"declared\", description: \"From the header.\" };\n\nreturn 1;"
                .into();
        let change = save_workflow_script(&state, draft, "workflow_save", None)
            .await
            .unwrap();
        assert_eq!(change.name, "declared");
        let record = state
            .storage
            .get_workflow_script(change.script_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(record.description, "From the header.");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_update_uses_the_source_header_description_over_the_request_field() {
        let state = state();
        let topic = state.topic_store.general_scope().await.unwrap();
        let change =
            save_workflow_script(&state, draft(topic.id, "described"), "operator_http", None)
                .await
                .unwrap();

        update_workflow_script(
            &state,
            change.script_id,
            WorkflowScriptEdit {
                description: Some("From the request field.".into()),
                source: Some(
                    "export const meta = { description: \"From the source header.\" };\nreturn 2;"
                        .into(),
                ),
                ..Default::default()
            },
            "operator_http",
            None,
        )
        .await
        .unwrap();

        let record = state
            .storage
            .get_workflow_script(change.script_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(record.description, "From the source header.");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn rejects_a_name_that_is_not_a_workflow_name() {
        let state = state();
        let topic = state.topic_store.general_scope().await.unwrap();
        let error =
            save_workflow_script(&state, draft(topic.id, "not a name"), "workflow_save", None)
                .await
                .expect_err("a spaced name must be refused");
        assert!(matches!(error, GatewayError::ValidationError(_)));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_save_records_a_configuration_change_naming_the_session() {
        let state = state();
        let topic = state.topic_store.general_scope().await.unwrap();
        let session = session(&state, topic.id).await;
        let mut draft = draft(topic.id, "recorded");
        draft.delivery_grant = Some(serde_json::json!({"targets": ["webhook"]}));
        let change = save_workflow_script(&state, draft, "workflow_save", Some(session))
            .await
            .unwrap();

        let events = state.storage.list_audit_events().await.unwrap();
        let event = events
            .iter()
            .find(|event| {
                event.entity_id == change.script_id.to_string()
                    && event.metadata["action"] == "create_workflow_script"
            })
            .expect("the save's configuration change");
        assert_eq!(event.entity_kind, "workflow_script");
        assert_eq!(event.event_kind, "configuration_change");
        assert_eq!(event.session_id, Some(session));
        assert_eq!(event.metadata["source"], "workflow_save");
        assert_eq!(event.metadata["prior_state"], serde_json::Value::Null);
        assert_eq!(event.metadata["new_state"]["name"], "recorded");
        assert_eq!(event.metadata["new_state"]["head_version"], 1);
        assert_eq!(
            event.metadata["new_state"]["delivery_grant"],
            serde_json::json!({"targets": ["webhook"]})
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn saving_over_an_operator_script_makes_it_the_conversation_s_own() {
        let state = state();
        let topic = state.topic_store.general_scope().await.unwrap();
        let session = session(&state, topic.id).await;
        let operator =
            save_workflow_script(&state, draft(topic.id, "sweep"), "operator_http", None)
                .await
                .unwrap();
        assert_eq!(
            state
                .storage
                .get_workflow_script(operator.script_id)
                .await
                .unwrap()
                .unwrap()
                .authoring_session_id,
            None
        );

        let mut agent = draft(topic.id, "sweep");
        agent.source = "return 2;".into();
        agent.authoring_session_id = Some(session);
        let saved = save_workflow_script(&state, agent, "workflow_save", Some(session))
            .await
            .unwrap();
        assert_eq!(saved.script_id, operator.script_id);
        let record = state
            .storage
            .get_workflow_script(operator.script_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            record.authoring_session_id,
            Some(session),
            "a version written by a conversation makes the script the conversation's"
        );

        // The row a conversation now owns cannot be granted delivery, by the
        // operator surface or by a field write.
        let error = update_workflow_script(
            &state,
            operator.script_id,
            WorkflowScriptEdit {
                delivery_grant: Some(serde_json::json!({"targets": ["webhook"]})),
                ..Default::default()
            },
            "operator_http",
            None,
        )
        .await
        .expect_err("granting delivery to a conversation's script must be refused");
        assert!(matches!(error, GatewayError::ValidationError(_)));
        state
            .storage
            .update_workflow_script(
                operator.script_id,
                swage_storage::UpdateWorkflowScript {
                    delivery_grant: Some(serde_json::json!({"targets": ["webhook"]})),
                    ..swage_storage::UpdateWorkflowScript::BY_A_PERSON
                },
            )
            .await
            .unwrap();
        assert_eq!(
            state
                .storage
                .get_workflow_script(operator.script_id)
                .await
                .unwrap()
                .unwrap()
                .effective_delivery_grant(),
            None
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_conversation_cannot_save_over_a_delivering_script() {
        let state = state();
        let topic = state.topic_store.general_scope().await.unwrap();
        let session = session(&state, topic.id).await;
        let mut operator = draft(topic.id, "delivering");
        operator.delivery_grant = Some(serde_json::json!({"targets": ["webhook"]}));
        let operator = save_workflow_script(&state, operator, "operator_http", None)
            .await
            .unwrap();

        let mut agent = draft(topic.id, "delivering");
        agent.source = "return 2;".into();
        agent.authoring_session_id = Some(session);
        let error = save_workflow_script(&state, agent, "workflow_save", Some(session))
            .await
            .expect_err("a conversation must not write over a delivering script");
        assert!(
            matches!(&error, GatewayError::ValidationError(message)
                if message.contains("carries delivery targets")),
            "unexpected error: {error}"
        );

        let record = state
            .storage
            .get_workflow_script(operator.script_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(record.authoring_session_id, None);
        assert!(
            record.effective_delivery_grant().is_some(),
            "the operator's delivering script is untouched"
        );
        assert_eq!(
            state
                .storage
                .get_workflow_script(operator.script_id)
                .await
                .unwrap()
                .unwrap()
                .head
                .source,
            SOURCE,
            "the refused save must not have appended a version"
        );
    }
}
