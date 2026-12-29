use std::{path::PathBuf, sync::Arc};

use swage_protocol::client::security_settings::SettingsScope;
use uuid::Uuid;

use crate::config_change::{
    Changed, ConfigChange, ConfigChangeCaller, RouteCaller, record_callers_change,
    record_config_change,
};
use crate::state::AppState;

use swage_core::GatewayError;
use swage_storage::{
    model::{NewTopic, TopicSlug},
    store::{TopicDeletion, TopicStore},
};

pub use swage_protocol::client::topic::{
    CreateTopicRequest, TopicListResponse, TopicResponse, UpdateTopicRequest,
};

/// Derives a URL-safe slug from a topic name.
///
/// - Lowercases the name
/// - Replaces topics with hyphens
/// - Strips any character that is neither ASCII alphanumeric nor a hyphen
pub fn slugify(name: &str) -> String {
    name.to_lowercase()
        .replace(' ', "-")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .collect()
}

fn validate_topic_slug(slug: &str) -> Result<TopicSlug, GatewayError> {
    TopicSlug::new(slug).map_err(|_| {
        GatewayError::ValidationError("name must contain at least one ASCII letter or digit".into())
    })
}

/// Returns the base directory for all topic data under the canonical Swage root.
/// Mediates between HTTP topic handlers and storage.
#[derive(Clone)]
pub struct TopicService {
    pub(crate) topic_store: Arc<dyn TopicStore>,
    config_root: PathBuf,
    config: swage_config::ResolvedConfig,
}

impl TopicService {
    pub fn new(topic_store: Arc<dyn TopicStore>, config_root: PathBuf) -> Self {
        Self {
            topic_store,
            config_root,
            config: swage_config::ResolvedConfig::default(),
        }
    }

    pub(crate) fn for_gateway(state: &AppState) -> Self {
        Self::new(state.topic_store.clone(), state.config_root.clone())
            .with_config(state.active_config())
    }

    pub fn with_config(mut self, config: swage_config::ResolvedConfig) -> Self {
        self.config = config;
        self
    }

    fn topic_to_response(
        &self,
        topic: swage_storage::model::Topic,
    ) -> Result<TopicResponse, GatewayError> {
        let config = crate::turn::load_session_config_from_root(
            &self.config_root,
            self.config.clone(),
            &topic.location(),
            "gateway",
        );
        let (default_model, configuration_error) = match config {
            Ok(config) => (
                (!config.models.default.is_empty()).then_some(config.models.default),
                None,
            ),
            Err(error) => {
                tracing::warn!(topic_id = %topic.id, %error, "topic default model is unavailable");
                (None, Some(error.to_string()))
            }
        };
        Ok(TopicResponse {
            id: topic.id,
            name: topic.display_name().to_owned(),
            description: topic.description,
            slug: topic.slug.to_string(),
            tags: topic.tags,
            effective_default_model: default_model,
            workspaces: None,
            workspaces_error: None,
            security: None,
            security_error: None,
            configuration_error,
            created_at: topic.created_at,
        })
    }

    /// Create a new topic.
    ///
    /// Validates the name is non-empty, generates a slug, checks name
    /// uniqueness, creates the topic directory structure, and stores the topic.
    pub async fn create_topic(
        &self,
        req: CreateTopicRequest,
    ) -> Result<TopicResponse, GatewayError> {
        // Validate non-empty name.
        if req.name.trim().is_empty() {
            return Err(GatewayError::ValidationError(
                "name must not be empty".into(),
            ));
        }

        // Check name uniqueness.
        if self.topic_store.get_by_name(&req.name).await?.is_some() {
            return Err(GatewayError::TopicConflict(format!(
                "a topic named '{}' already exists",
                req.name
            )));
        }

        // The store forgets a deleted topic, but its settings and memory
        // stay on disk. Reserve the directory exclusively before loading
        // anything from the new scope, even for two concurrent creations.
        let mut candidate = validate_topic_slug(&slugify(&req.name))?;
        let slug = loop {
            let scope = swage_core::ScopeLocation::topic(candidate.as_str());
            let directory = scope.data_dir(&self.config_root);
            let cannot_create = |error| {
                GatewayError::RuntimeError(format!(
                    "Could not make a new topic folder at {} ({error})",
                    directory.display()
                ))
            };
            let scratch_exists = match scope.scratch_dir(&self.config_root).symlink_metadata() {
                Ok(_) => true,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
                Err(error) => return Err(cannot_create(error)),
            };
            if self
                .topic_store
                .get_by_slug(candidate.as_str())
                .await?
                .is_none()
                && !scratch_exists
            {
                std::fs::create_dir_all(directory.parent().expect("topics directory"))
                    .map_err(cannot_create)?;
                match std::fs::create_dir(&directory) {
                    Ok(()) => {
                        std::fs::create_dir(directory.join("memory")).map_err(cannot_create)?;
                        break candidate;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(error) => return Err(cannot_create(error)),
                }
            }
            candidate = validate_topic_slug(&format!("topic-{}", Uuid::new_v4().simple()))?;
        };

        let topic = self
            .topic_store
            .create(NewTopic {
                name: req.name,
                slug,
            })
            .await?;
        if !req.description.trim().is_empty() {
            return self.topic_to_response(
                self.topic_store
                    .update(
                        topic.id,
                        None,
                        Some(req.description.trim().to_string()),
                        None,
                        None,
                    )
                    .await?,
            );
        }

        self.topic_to_response(topic)
    }

    /// Get a topic by ID.
    pub async fn get_topic(&self, id: Uuid) -> Result<TopicResponse, GatewayError> {
        self.topic_store
            .get(id)
            .await?
            .ok_or(GatewayError::TopicNotFound { id })
            .and_then(|topic| self.topic_to_response(topic))
    }

    /// Partially update a topic.
    ///
    /// The storage slug is allocated once, when the topic is created.
    pub async fn update_topic(
        &self,
        id: Uuid,
        req: UpdateTopicRequest,
    ) -> Result<TopicResponse, GatewayError> {
        if let Some(name) = &req.name {
            if name.trim().is_empty() {
                return Err(GatewayError::ValidationError(
                    "name must not be empty".into(),
                ));
            }
            if self
                .topic_store
                .get_by_name(name)
                .await?
                .is_some_and(|topic| topic.id != id)
            {
                return Err(GatewayError::TopicConflict(format!(
                    "a topic named '{name}' already exists"
                )));
            }
        }

        // The one tag rule (`swage_core::tags`): trimmed, lower-cased, kept
        // once — the same form the library saves and the catalogue filters by.
        let tags = req.tags.map(|tags| swage_storage::store::TopicTags {
            tags: swage_core::tags::canonical_tags(tags),
            baseline: req.tags_baseline.map(swage_core::tags::canonical_tags),
        });
        let topic = self
            .topic_store
            .update(id, req.name, req.description, None, tags)
            .await
            .map_err(|e| match e {
                swage_core::StorageError::NotFound { id: ref eid, .. } => {
                    let parsed_id = eid.parse::<Uuid>().unwrap_or(id);
                    GatewayError::TopicNotFound { id: parsed_id }
                }
                other => GatewayError::Storage(other),
            })?;

        self.topic_to_response(topic)
    }

    /// Refuse a topic that cannot be deleted: the general scope, or one
    /// holding what is never deleted. Changes nothing.
    pub async fn check_deletable(&self, id: Uuid) -> Result<(), GatewayError> {
        self.topic_store
            .check_deletable(id)
            .await
            .map_err(refused_deletion)
    }

    /// Delete a topic, naming the sessions that went with it, or `None`
    /// where a workflow run in it is still open and nothing was deleted.
    ///
    /// Returns 404 if not found, and refuses as [`Self::check_deletable`]
    /// does. The topic directory on disk is preserved.
    pub async fn delete_topic(&self, id: Uuid) -> Result<Option<Vec<Uuid>>, GatewayError> {
        match self
            .topic_store
            .delete(id)
            .await
            .map_err(refused_deletion)?
        {
            TopicDeletion::Deleted { sessions } => Ok(Some(sessions)),
            TopicDeletion::WorkflowRunsOpen => Ok(None),
            TopicDeletion::NotFound => Err(GatewayError::TopicNotFound { id }),
        }
    }
}

fn refused_deletion(error: swage_core::StorageError) -> GatewayError {
    match error {
        swage_core::StorageError::ConstraintViolation(why) => GatewayError::TopicConflict(why),
        other => GatewayError::Storage(other),
    }
}

/// List topics with their workspace attachments and security settings.
pub(crate) async fn list_topics(
    state: &AppState,
    include_security: bool,
) -> Result<TopicListResponse, GatewayError> {
    let service = TopicService::for_gateway(state);
    let scopes = service.topic_store.list_scopes().await?;
    let mut general = None;
    let mut entries = Vec::with_capacity(scopes.len());
    for topic in scopes {
        let is_general = topic.is_general;
        let mut entry = service.topic_to_response(topic)?;
        match state
            .storage
            .list_workspace_attachments_by_topic(entry.id)
            .await
        {
            Ok(attachments) => {
                entry.workspaces = Some(
                    attachments
                        .into_iter()
                        .map(super::workspace_attachment::current_workspace_response)
                        .collect(),
                );
            }
            Err(error) => {
                tracing::warn!(topic_id = %entry.id, %error, "could not read topic workspace attachments");
                entry.workspaces_error =
                    Some("Could not read the topic's workspace attachments.".into());
            }
        }
        if include_security {
            let scope = SettingsScope::Topic { topic_id: entry.id };
            match crate::security_settings::read_security_settings(state, scope).await {
                Ok(security) => entry.security = Some(security),
                Err(error) => entry.security_error = Some(error.message().to_owned()),
            }
        }
        if is_general {
            general = Some(entry);
        } else {
            entries.push(entry);
        }
    }
    Ok(TopicListResponse {
        general,
        topics: entries,
    })
}

/// Tell every open view that the topics there are, or what one of them is
/// set up with, changed. A view that shows topics reads them again on this
/// signal, so a change reaches it whichever client or agent made it.
pub(crate) fn announce_topics_changed(state: &AppState) {
    let _ = state
        .broadcast
        .send(swage_protocol::client::websocket::ServerEvent::SettingsChanged);
}

/// Create a topic, recorded as `caller`'s, and tell every open view of the
/// topics.
pub(crate) async fn create_topic(
    state: &AppState,
    request: CreateTopicRequest,
    caller: &RouteCaller,
) -> Result<TopicResponse, GatewayError> {
    let _update = state.config_updates.lock().await;
    let topic = TopicService::for_gateway(state)
        .create_topic(request)
        .await?;
    announce_topics_changed(state);
    record_callers_change(
        state,
        caller,
        Changed {
            entity_kind: swage_tool::configuration::TOPIC.kind(),
            entity_id: topic.id,
            conversation: None,
        },
        "create_topic",
        &format!("Created topic {}", topic.name),
        None,
        Some(topic_fields(&topic)),
    )
    .await?;
    Ok(topic)
}

/// Delete a topic and every conversation in it, recorded as `caller`'s, and
/// tell every open view of the topics. What is running in it is stopped
/// first ([`crate::removal`]).
pub(crate) async fn delete_topic(
    state: &AppState,
    id: Uuid,
    caller: &RouteCaller,
) -> Result<swage_protocol::client::topic::TopicDeletionResponse, GatewayError> {
    let topic = TopicService::for_gateway(state).get_topic(id).await?;
    let deletion = crate::removal::remove_topic(state, id, caller).await?;
    announce_topics_changed(state);
    let stopped = [
        (deletion.conversations_stopped.len(), "conversation"),
        (deletion.workflow_runs_stopped.len(), "workflow run"),
    ]
    .into_iter()
    .filter(|(count, _)| *count > 0)
    .map(|(count, what)| format!("{count} {what}{}", if count == 1 { "" } else { "s" }))
    .collect::<Vec<_>>();
    record_callers_change(
        state,
        caller,
        Changed {
            entity_kind: swage_tool::configuration::TOPIC.kind(),
            entity_id: id,
            conversation: None,
        },
        "delete_topic",
        &crate::removal::in_words(
            &format!(
                "Deleted topic {} with the {} in it",
                topic.name,
                match deletion.conversations_deleted {
                    1 => "1 conversation".to_owned(),
                    count => format!("{count} conversations"),
                }
            ),
            (!stopped.is_empty()).then(|| format!("stopped {} at work", stopped.join(" and "))),
            &deletion.folders_removed,
            &deletion.folders_kept,
            &deletion.schedules_deleted,
            &deletion.changes_kept,
        ),
        Some(topic_fields(&topic)),
        None,
    )
    .await?;
    Ok(deletion)
}

/// Update the topic's authored fields and attribute the change to its caller.
pub(crate) async fn update_topic(
    state: &AppState,
    id: Uuid,
    request: UpdateTopicRequest,
    caller: ConfigChangeCaller<'_>,
) -> Result<TopicResponse, GatewayError> {
    let _update = state.config_updates.lock().await;
    let service = TopicService::for_gateway(state);
    let prior = topic_fields(&service.get_topic(id).await?);
    let topic = service.update_topic(id, request).await?;
    let current = topic_fields(&topic);
    if prior != current {
        announce_topics_changed(state);
        let (source, session_id) = caller.audit_fields();
        record_config_change(
            state,
            ConfigChange {
                entity_kind: swage_tool::configuration::TOPIC.kind(),
                entity_id: &id.to_string(),
                action: "update_topic",
                source,
                session_id,
                summary: &format!("Updated settings for topic {}", topic.name),
                prior_state: Some(prior),
                new_state: Some(current),
            },
        )
        .await?;
    }
    Ok(topic)
}

fn topic_fields(topic: &TopicResponse) -> serde_json::Value {
    serde_json::json!({
        "name": topic.name,
        "description": topic.description,
        "tags": topic.tags,
    })
}

#[cfg(test)]
mod topic_slug_tests {
    use super::{GatewayError, slugify, validate_topic_slug};

    #[test]
    fn punctuation_only_name_is_rejected_after_slugify() {
        let err = validate_topic_slug(&slugify("!!! /// ___"))
            .expect_err("punctuation-only names should be rejected");
        assert!(matches!(err, GatewayError::ValidationError(_)));
        assert!(
            err.to_string()
                .contains("at least one ASCII letter or digit")
        );
    }
}
