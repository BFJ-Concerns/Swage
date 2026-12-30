//! Read active material attached to this session or its topic.
use super::reading_definitions::{REFERENCE_READ, no_such_material};
use super::reference_read::ReferenceReadTool;
use serde_json::{Value, json};
use swage_core::ToolError;
use swage_storage::{AttachmentScopeKind, MaterialStatus};
use swage_tool::context::ToolContext;
use uuid::Uuid;

use super::output_window::text_page;
use crate::state::AppState;
use crate::tool::Tool;

fn invalid(message: impl Into<String>) -> ToolError {
    ToolError::InvalidParameters {
        name: REFERENCE_READ.to_owned(),
        message: message.into(),
    }
}

fn failed(message: impl std::fmt::Display) -> ToolError {
    ToolError::ExecutionFailed {
        name: REFERENCE_READ.to_owned(),
        message: message.to_string(),
    }
}

impl ReferenceReadTool {
    pub(super) async fn material(
        &self,
        params: &Value,
        ctx: &dyn ToolContext,
    ) -> Result<Value, ToolError> {
        let state: &AppState = super::require_gateway_state(
            ctx,
            REFERENCE_READ,
            "the material tool runs only inside a gateway host turn",
        )?;
        let id = params
            .get("reference")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| invalid("'id' is required"))?
            .parse::<Uuid>()
            .map_err(|_| invalid("'id' must be a material id from the Reference material list"))?;
        let session_id = ctx
            .session_id()
            .parse::<Uuid>()
            .map_err(|_| failed("the calling session has no usable id"))?;
        let session = state
            .storage
            .get_session(session_id)
            .await
            .map_err(failed)?
            .ok_or_else(|| failed("the calling session no longer exists"))?;
        let material = state
            .storage
            .get_material(id)
            .await
            .map_err(failed)?
            .filter(|material| material.status == MaterialStatus::Active)
            .filter(|material| match material.scope_kind {
                AttachmentScopeKind::Session => material.session_id == Some(session_id),
                AttachmentScopeKind::Topic => material.topic_id == Some(session.topic_id),
            })
            .ok_or_else(|| invalid(no_such_material(&id.to_string())))?;
        let mut result = text_page(
            &material.content_text,
            self.max_output_bytes,
            self.name(),
            params,
            json!({"reference":params["reference"]}),
        )?;
        result["id"] = json!(material.id);
        result["title"] = json!(material.title);
        result["mime_type"] = json!(material.mime_type);
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use swage_storage::store::{MaterialStore, SessionStore, TopicStore};
    use swage_storage::{
        MaterialSourceKind, NewMaterial, NewTopic, SqliteStorage, model::NewSession,
    };
    use tokio::sync::mpsc;

    use super::*;
    use crate::test_support::MockProvider;
    use crate::tool_executor::GatewayToolContext;

    fn new_material(
        scope_kind: AttachmentScopeKind,
        session_id: Option<Uuid>,
        topic_id: Option<Uuid>,
        title: &str,
    ) -> NewMaterial {
        NewMaterial {
            id: Uuid::new_v4(),
            scope_kind,
            session_id,
            topic_id,
            source_kind: MaterialSourceKind::Manual,
            source_attachment_id: None,
            title: title.into(),
            relative_path: format!("{}.md", title.to_lowercase()),
            mime_type: "text/markdown".into(),
            content_text: format!("# {title}\n\nbody of {title}"),
        }
    }

    /// A topic with one session, a context for that session, and the store.
    async fn fixture() -> (GatewayToolContext, Arc<SqliteStorage>, Uuid, Uuid) {
        let root = tempfile::tempdir().unwrap();
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let topic = TopicStore::create(
            storage.as_ref(),
            NewTopic {
                name: "Orchard".into(),
                slug: "orchard".into(),
            },
        )
        .await
        .unwrap();
        let session = storage
            .create_session(NewSession {
                agent_id: "agent".into(),
                ..swage_storage::fixtures::new_session(topic.id)
            })
            .await
            .unwrap();
        let state = AppState::new_with_config_root(
            Arc::clone(&storage) as Arc<dyn swage_storage::Storage>,
            Arc::clone(&storage) as Arc<dyn TopicStore>,
            Arc::new(MockProvider::new(vec![])) as Arc<dyn swage_provider::LlmProvider>,
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            root.keep(),
        );
        let base = swage_tool::context::MockToolContext::new("agent", session.id.to_string());
        let (ws_tx, _ws_rx) = mpsc::unbounded_channel();
        let ctx = GatewayToolContext::new(
            &base,
            ws_tx,
            Arc::clone(&storage) as Arc<dyn swage_storage::Storage>,
        )
        .with_app_state(Some(state));
        (ctx, storage, session.id, topic.id)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn reads_the_sessions_own_and_its_topics_active_material_whole() {
        let (ctx, storage, session_id, topic_id) = fixture().await;
        let own = storage
            .create_material(new_material(
                AttachmentScopeKind::Session,
                Some(session_id),
                Some(topic_id),
                "Plan",
            ))
            .await
            .unwrap();
        let shared = storage
            .create_material(new_material(
                AttachmentScopeKind::Topic,
                None,
                Some(topic_id),
                "Guide",
            ))
            .await
            .unwrap();

        for (material, title) in [(own, "Plan"), (shared, "Guide")] {
            let result = ReferenceReadTool {
                max_output_bytes: 1024,
            }
            .execute(json!({ "reference": material.id.to_string() }), &ctx)
            .await
            .unwrap();
            assert_eq!(result["title"], title);
            assert_eq!(result["output"], format!("# {title}\n\nbody of {title}"));
            assert!(result.get("truncated").is_none());
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn refuses_archived_material_another_sessions_and_another_topics() {
        let (ctx, storage, session_id, topic_id) = fixture().await;
        let archived = storage
            .create_material(new_material(
                AttachmentScopeKind::Session,
                Some(session_id),
                Some(topic_id),
                "Old",
            ))
            .await
            .unwrap();
        storage.archive_material(archived.id).await.unwrap();
        let other_session = storage
            .create_session(swage_storage::fixtures::new_session(topic_id))
            .await
            .unwrap();
        let foreign = storage
            .create_material(new_material(
                AttachmentScopeKind::Session,
                Some(other_session.id),
                Some(topic_id),
                "Theirs",
            ))
            .await
            .unwrap();
        let elsewhere = TopicStore::create(
            storage.as_ref(),
            NewTopic {
                name: "Elsewhere".into(),
                slug: "elsewhere".into(),
            },
        )
        .await
        .unwrap();
        let other_topic = storage
            .create_material(new_material(
                AttachmentScopeKind::Topic,
                None,
                Some(elsewhere.id),
                "Far",
            ))
            .await
            .unwrap();

        for material in [archived, foreign, other_topic] {
            let error = ReferenceReadTool {
                max_output_bytes: 1024,
            }
            .execute(json!({ "reference": material.id.to_string() }), &ctx)
            .await
            .unwrap_err();
            let ToolError::InvalidParameters { message, .. } = error else {
                panic!("expected a refusal naming the id, got {error:?}");
            };
            assert!(message.contains(&material.id.to_string()), "{message}");
        }

        let error = ReferenceReadTool {
            max_output_bytes: 1024,
        }
        .execute(json!({ "reference": "not-an-id" }), &ctx)
        .await
        .unwrap_err();
        assert!(matches!(error, ToolError::InvalidParameters { .. }));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_material_longer_than_the_limit_reads_in_parts_that_join_to_the_whole() {
        let (ctx, storage, session_id, topic_id) = fixture().await;
        let text = "é".repeat(30) + "end";
        let material = storage
            .create_material(NewMaterial {
                content_text: text.clone(),
                ..new_material(
                    AttachmentScopeKind::Session,
                    Some(session_id),
                    Some(topic_id),
                    "Long",
                )
            })
            .await
            .unwrap();
        let tool = ReferenceReadTool {
            max_output_bytes: 25,
        };
        let mut joined = String::new();
        let mut params = json!({ "reference": material.id });
        loop {
            let result = tool.execute(params, &ctx).await.unwrap();
            joined.push_str(result["output"].as_str().unwrap());
            assert_eq!(result["total_bytes"], text.len());
            let Some(follow_up) = result.get("follow_up") else {
                break;
            };
            assert_eq!(follow_up["tool"], REFERENCE_READ);
            assert_eq!(follow_up["arguments"]["reference"], material.id.to_string());
            assert_eq!(
                follow_up["arguments"]["offset_bytes"],
                result["next_offset_bytes"]
            );
            params = follow_up["arguments"].clone();
        }
        assert_eq!(joined, text);
    }
}
