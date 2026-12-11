mod agent_definition;
mod conversation;
mod platform_message;
mod session_variable;
mod task_definition;
pub(crate) mod topic;
mod workflow_script;
mod workspace_attachment;

pub use agent_definition::*;
pub use conversation::*;
pub(crate) use platform_message::*;
pub use session_variable::*;
pub use task_definition::*;
pub use topic::*;
pub use workflow_script::*;
pub use workspace_attachment::*;

/// Whether an identifier is a non-empty lowercase ASCII slug.
pub(crate) use swage_core::is_lowercase_identifier;

#[cfg(test)]
use swage_core::{GatewayError, Role, StorageError};
#[cfg(test)]
use swage_storage::model::{NewAgentDefinition, NewSession, NewTopic, TopicSlug};
#[cfg(test)]
use swage_storage::store::{AgentDefinitionStore, SessionStore, Storage, TopicStore};
#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use uuid::Uuid;

    use swage_core::compact_tool_result_for_model;
    use swage_storage::sqlite::SqliteStorage;
    use swage_storage::{
        AuditStore, WorkspaceAttachmentStore,
        model::{NewMessage, NewToolCall, NewTurn, SessionOrigin, TurnState},
    };

    use super::*;
    use crate::test_support::{MockProvider, MockStorage};

    fn make_service() -> ConversationService {
        let storage = Arc::new(MockStorage::new());
        ConversationService::new(
            Arc::clone(&storage) as Arc<dyn Storage>,
            Arc::clone(&storage) as Arc<dyn TopicStore>,
        )
    }

    fn model_result(raw: &str) -> String {
        compact_tool_result_for_model(raw, false)
    }

    async fn make_workspace_service() -> (WorkspaceAttachmentService, Arc<SqliteStorage>, Uuid) {
        let storage = Arc::new(SqliteStorage::in_memory().expect("sqlite should initialise"));
        let (state, topic_id) = workspace_state(&storage).await;
        (
            WorkspaceAttachmentService::from_state(state),
            storage,
            topic_id,
        )
    }

    async fn workspace_state(storage: &Arc<SqliteStorage>) -> (crate::state::AppState, Uuid) {
        let topic = storage
            .general_scope()
            .await
            .expect("default topic should exist");
        let state = crate::state::AppState::for_test(
            Arc::clone(storage) as Arc<dyn Storage>,
            Arc::clone(storage) as Arc<dyn TopicStore>,
            Arc::new(MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
        );
        (state, topic.id)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn attach_workspace_persists_canonical_path() {
        let (service, _storage, topic_id) = make_workspace_service().await;
        let temp = tempfile::tempdir().expect("tempdir");
        let workspace = temp.path().join("actual");
        std::fs::create_dir(&workspace).expect("workspace dir");
        let non_canonical = workspace.join("..").join("actual");

        let response = service
            .attach_workspace(
                topic_id,
                CreateWorkspaceAttachmentRequest {
                    path: non_canonical.to_string_lossy().into_owned(),
                    label: None,
                    set_as_default: false,
                    active_session_id: None,
                    permissions: vec![],
                },
            )
            .await
            .expect("workspace should attach");

        assert_eq!(
            response.path,
            workspace
                .canonicalize()
                .expect("canonical workspace")
                .to_string_lossy()
        );
    }

    /// Shutdown drains a relink whose request was dropped while the store
    /// was busy, keeping both the new path and the audit event on reopen.
    #[tokio::test(flavor = "multi_thread")]
    async fn shutdown_drains_a_dropped_workspace_relink() {
        let temp = tempfile::tempdir().expect("tempdir");
        let database = temp.path().join("store.sqlite3");
        let storage = Arc::new(SqliteStorage::open(&database).unwrap());
        let (state, topic_id) = workspace_state(&storage).await;
        let service = WorkspaceAttachmentService::from_state(state.clone());
        let before = temp.path().join("before");
        let after = temp.path().join("after");
        std::fs::create_dir(&before).expect("workspace dir");
        std::fs::create_dir(&after).expect("moved dir");
        let attached = service
            .attach_workspace(
                topic_id,
                CreateWorkspaceAttachmentRequest {
                    path: before.to_string_lossy().into_owned(),
                    label: None,
                    set_as_default: false,
                    active_session_id: None,
                    permissions: vec![],
                },
            )
            .await
            .expect("workspace should attach");

        // Hold the store so the relink cannot enter its transaction, then drop the request.
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let holder = {
            let storage = Arc::clone(&storage);
            tokio::spawn(async move {
                storage
                    .with_conn(move |_| {
                        held_tx.send(()).unwrap();
                        release_rx.recv().unwrap();
                        Ok(())
                    })
                    .await
            })
        };
        tokio::task::block_in_place(|| held_rx.recv()).unwrap();
        let mut request = Box::pin(service.relink_workspace(
            topic_id,
            attached.id,
            RelinkWorkspaceAttachmentRequest {
                path: after.to_string_lossy().into_owned(),
            },
        ));
        assert!(futures::poll!(request.as_mut()).is_pending());
        drop(request);
        let mut drain = Box::pin(state.drain_workspace_changes());
        let stayed_pending = futures::poll!(drain.as_mut()).is_pending();
        release_tx.send(()).unwrap();
        holder.await.unwrap().unwrap();
        assert!(stayed_pending, "shutdown must wait for the detached change");
        tokio::time::timeout(std::time::Duration::from_secs(10), drain)
            .await
            .expect("workspace drain finishes");
        drop(service);
        drop(state);
        drop(storage);

        let storage = SqliteStorage::open(&database).unwrap();
        let recorded = storage
            .list_audit_events()
            .await
            .unwrap()
            .into_iter()
            .find(|event| {
                event.entity_id == attached.id.to_string()
                    && event.metadata["action"] == "relink_workspace"
            })
            .expect("the relink is recorded after shutdown");
        let moved = storage
            .get_workspace_attachment(attached.id)
            .await
            .unwrap()
            .unwrap();
        let after = after.canonicalize().unwrap().to_string_lossy().into_owned();
        assert_eq!(moved.path, after);
        assert_eq!(recorded.metadata["prior_state"]["path"], attached.path);
        assert_eq!(recorded.metadata["new_state"]["path"], after);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn workspace_attachment_mutations_record_audit_events() {
        let (service, storage, topic_id) = make_workspace_service().await;
        let temp = tempfile::tempdir().expect("tempdir");
        let workspace = temp.path().join("audited");
        std::fs::create_dir(&workspace).expect("workspace dir");

        let attached = service
            .attach_workspace(
                topic_id,
                CreateWorkspaceAttachmentRequest {
                    path: workspace.to_string_lossy().into_owned(),
                    label: None,
                    set_as_default: false,
                    active_session_id: None,
                    permissions: vec![],
                },
            )
            .await
            .expect("workspace should attach");
        service
            .set_trust(
                topic_id,
                attached.id,
                UpdateWorkspaceTrustRequest { is_trusted: false },
            )
            .await
            .expect("workspace trust should update");
        service
            .detach_workspace(topic_id, attached.id)
            .await
            .expect("workspace should detach");

        let mut events = storage
            .list_audit_events()
            .await
            .expect("audit events")
            .into_iter()
            .filter(|event| {
                event.entity_kind == "workspace_attachment"
                    && event.entity_id == attached.id.to_string()
            })
            .collect::<Vec<_>>();
        events.sort_by_key(|event| {
            event.metadata["action"]
                .as_str()
                .unwrap_or_default()
                .to_owned()
        });

        assert_eq!(events.len(), 3, "each mutation must be recorded");
        assert_eq!(
            events
                .iter()
                .map(|event| event.metadata["action"].as_str())
                .collect::<Vec<_>>(),
            vec![
                Some("attach_workspace"),
                Some("detach_workspace"),
                Some("set_workspace_trust"),
            ]
        );
        let trusted = events
            .iter()
            .find(|event| event.metadata["action"] == "set_workspace_trust")
            .expect("trust event");
        assert!(attached.is_trusted, "attaching a folder trusts it");
        assert_eq!(trusted.metadata["prior_state"]["is_trusted"], true);
        assert_eq!(trusted.metadata["new_state"]["is_trusted"], false);
    }

    fn workspace_request(path: &std::path::Path) -> CreateWorkspaceAttachmentRequest {
        CreateWorkspaceAttachmentRequest {
            path: path.to_string_lossy().into_owned(),
            label: None,
            set_as_default: true,
            active_session_id: None,
            permissions: vec!["read".into()],
        }
    }

    async fn workspace_session(storage: &SqliteStorage, topic_id: Uuid) -> Uuid {
        storage
            .create_session(NewSession {
                topic_id,
                agent_id: "agent".into(),
                origin: SessionOrigin::Direct,
                metadata: None,
                active_workspace_attachment_id: None,
            })
            .await
            .unwrap()
            .id
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn workspace_attach_refuses_missing_and_foreign_sessions_without_changes() {
        let (service, storage, topic_id) = make_workspace_service().await;
        let existing = tempfile::tempdir().unwrap();
        let candidate = tempfile::tempdir().unwrap();
        let other_topic = storage
            .create(NewTopic {
                name: "Other".into(),
                slug: TopicSlug::new("other").unwrap(),
            })
            .await
            .unwrap();
        let foreign_session = workspace_session(&storage, other_topic.id).await;
        let original = service
            .attach_workspace(topic_id, workspace_request(existing.path()))
            .await
            .unwrap();
        let missing_session = Uuid::new_v4();

        for session in [missing_session, foreign_session] {
            let mut request = workspace_request(candidate.path());
            request.active_session_id = Some(session);
            let error = service
                .attach_workspace(topic_id, request)
                .await
                .unwrap_err();
            if session == missing_session {
                assert!(
                    matches!(error, GatewayError::ConversationNotFound { id } if id == session)
                );
            } else {
                assert!(
                    matches!(error, GatewayError::ValidationError(message) if message.contains("does not belong to topic"))
                );
            }
            let attached = storage
                .list_workspace_attachments_by_topic(topic_id)
                .await
                .unwrap();
            assert_eq!(attached.len(), 1);
            assert_eq!(attached[0].id, original.id);
            assert!(attached[0].is_default);
            assert_eq!(storage.list_audit_events().await.unwrap().len(), 1);
        }
        assert_eq!(
            storage
                .get_session(foreign_session)
                .await
                .unwrap()
                .unwrap()
                .active_workspace_attachment_id,
            None,
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn audit_insert_failure_rolls_back_every_workspace_operation() {
        let temp = tempfile::tempdir().unwrap();
        let database = temp.path().join("store.sqlite3");
        let storage = Arc::new(SqliteStorage::open(&database).unwrap());
        let (state, topic_id) = workspace_state(&storage).await;
        let service = WorkspaceAttachmentService::from_state(state);
        let original_dir = tempfile::tempdir().unwrap();
        let candidate = tempfile::tempdir().unwrap();
        let session_id = workspace_session(&storage, topic_id).await;
        let mut original_request = workspace_request(original_dir.path());
        original_request.active_session_id = Some(session_id);
        let original = service
            .attach_workspace(topic_id, original_request)
            .await
            .unwrap();
        assert!(original.is_default);
        assert_eq!(
            storage
                .get_session(session_id)
                .await
                .unwrap()
                .unwrap()
                .active_workspace_attachment_id,
            Some(original.id),
        );

        let snapshots =
            |rows: Vec<swage_storage::WorkspaceAttachment>| serde_json::to_value(rows).unwrap();
        let before = snapshots(
            storage
                .list_workspace_attachments_by_topic(topic_id)
                .await
                .unwrap(),
        );
        storage
            .with_conn(|conn| {
                conn.execute_batch(
                    "CREATE TEMP TRIGGER refuse_workspace_audit BEFORE INSERT ON audit_events
                 WHEN NEW.entity_kind = 'workspace_attachment'
                 BEGIN SELECT RAISE(ABORT, 'workspace audit unavailable'); END;",
                )
            })
            .await
            .unwrap();

        let mut request = workspace_request(candidate.path());
        request.active_session_id = Some(session_id);
        let rejected = [
            service
                .attach_workspace(topic_id, request)
                .await
                .map(|_| ()),
            service
                .set_trust(
                    topic_id,
                    original.id,
                    UpdateWorkspaceTrustRequest { is_trusted: false },
                )
                .await
                .map(|_| ()),
            service
                .relink_workspace(
                    topic_id,
                    original.id,
                    RelinkWorkspaceAttachmentRequest {
                        path: candidate.path().to_string_lossy().into_owned(),
                    },
                )
                .await
                .map(|_| ()),
            service.detach_workspace(topic_id, original.id).await,
        ];
        for result in rejected {
            assert!(matches!(
                result,
                Err(GatewayError::Storage(StorageError::QueryFailed(message)))
                    if message.contains("workspace audit unavailable")
            ));
        }
        drop(service);
        drop(storage);

        let reopened = SqliteStorage::open(&database).unwrap();
        assert_eq!(
            snapshots(
                reopened
                    .list_workspace_attachments_by_topic(topic_id)
                    .await
                    .unwrap()
            ),
            before
        );
        assert_eq!(
            reopened
                .get_session(session_id)
                .await
                .unwrap()
                .unwrap()
                .active_workspace_attachment_id,
            Some(original.id),
        );
        let events = reopened.list_audit_events().await.unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].metadata["action"], "attach_workspace");
        assert_eq!(events[0].metadata["new_state"], before[0]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn concurrent_workspace_changes_record_the_state_each_replaced() {
        let (service, storage, topic_id) = make_workspace_service().await;
        let original = tempfile::tempdir().unwrap();
        let moved = tempfile::tempdir().unwrap();
        let attached = service
            .attach_workspace(topic_id, workspace_request(original.path()))
            .await
            .unwrap();

        let (trust, relink) = tokio::join!(
            service.set_trust(
                topic_id,
                attached.id,
                UpdateWorkspaceTrustRequest { is_trusted: false }
            ),
            service.relink_workspace(
                topic_id,
                attached.id,
                RelinkWorkspaceAttachmentRequest {
                    path: moved.path().to_string_lossy().into_owned(),
                }
            )
        );
        trust.unwrap();
        relink.unwrap();

        let (first, second) = tokio::join!(
            service.detach_workspace(topic_id, attached.id),
            service.detach_workspace(topic_id, attached.id)
        );
        let refused = match (first, second) {
            (Ok(()), Err(error)) | (Err(error), Ok(())) => error,
            other => panic!("expected one detach, got {other:?}"),
        };
        assert!(
            matches!(refused, GatewayError::ValidationError(message) if message.contains("not found"))
        );

        let events = storage.list_audit_events().await.unwrap();
        let snapshot = |action: &str| {
            &events
                .iter()
                .find(|event| event.metadata["action"] == action)
                .unwrap()
                .metadata
        };
        assert_eq!(events.len(), 4);
        let attach = snapshot("attach_workspace");
        let trust = snapshot("set_workspace_trust");
        let relink = snapshot("relink_workspace");
        let detach = snapshot("detach_workspace");
        let (first, second) = if trust["prior_state"] == attach["new_state"] {
            (trust, relink)
        } else {
            (relink, trust)
        };
        assert_eq!(first["prior_state"], attach["new_state"]);
        assert_eq!(second["prior_state"], first["new_state"]);
        assert_eq!(detach["prior_state"], second["new_state"]);
        assert!(detach["new_state"].is_null());
        assert!(
            storage
                .get_workspace_attachment(attached.id)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn list_workspaces_persists_missing_folder_state() {
        let (service, _storage, topic_id) = make_workspace_service().await;
        let temp = tempfile::tempdir().expect("tempdir");
        let workspace = temp.path().join("actual");
        std::fs::create_dir(&workspace).expect("workspace dir");

        let attached = service
            .attach_workspace(
                topic_id,
                CreateWorkspaceAttachmentRequest {
                    path: workspace.to_string_lossy().into_owned(),
                    label: None,
                    set_as_default: false,
                    active_session_id: None,
                    permissions: vec![],
                },
            )
            .await
            .expect("workspace should attach");
        assert!(!attached.is_missing);

        std::fs::remove_dir(&workspace).expect("workspace dir should be removable");

        let list = service
            .list_workspaces(topic_id)
            .await
            .expect("workspaces should list");
        assert_eq!(list.workspaces.len(), 1);
        assert!(list.workspaces[0].is_missing);

        let stored = service
            .storage
            .get_workspace_attachment(attached.id)
            .await
            .expect("workspace lookup")
            .expect("workspace should still exist");
        assert!(stored.is_missing);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn attach_workspace_can_become_topic_default() {
        let (service, _storage, topic_id) = make_workspace_service().await;
        let temp = tempfile::tempdir().expect("tempdir");
        let workspace = temp.path().join("default");
        std::fs::create_dir(&workspace).expect("workspace dir");

        let response = service
            .attach_workspace(
                topic_id,
                CreateWorkspaceAttachmentRequest {
                    path: workspace.to_string_lossy().into_owned(),
                    label: None,
                    set_as_default: true,
                    active_session_id: None,
                    permissions: vec![],
                },
            )
            .await
            .expect("workspace should attach");

        assert!(response.is_default);
        let stored = service
            .storage
            .get_workspace_attachment(response.id)
            .await
            .expect("workspace lookup")
            .expect("workspace should exist");
        assert!(stored.is_default);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn attach_workspace_can_become_session_active_workspace() {
        let (service, _storage, topic_id) = make_workspace_service().await;
        let session = service
            .storage
            .create_session(NewSession {
                ..swage_storage::fixtures::new_session(topic_id)
            })
            .await
            .expect("session should create");
        let temp = tempfile::tempdir().expect("tempdir");
        let workspace = temp.path().join("session");
        std::fs::create_dir(&workspace).expect("workspace dir");

        let response = service
            .attach_workspace(
                topic_id,
                CreateWorkspaceAttachmentRequest {
                    path: workspace.to_string_lossy().into_owned(),
                    label: None,
                    set_as_default: false,
                    active_session_id: Some(session.id),
                    permissions: vec![],
                },
            )
            .await
            .expect("workspace should attach");

        let session = service
            .storage
            .get_session(session.id)
            .await
            .expect("session lookup")
            .expect("session should exist");
        assert_eq!(session.active_workspace_attachment_id, Some(response.id));
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn attach_workspace_rejects_duplicate_canonical_path() {
        let (service, _storage, topic_id) = make_workspace_service().await;
        let temp = tempfile::tempdir().expect("tempdir");
        let workspace = temp.path().join("actual");
        let symlink = temp.path().join("alias");
        std::fs::create_dir(&workspace).expect("workspace dir");
        std::os::unix::fs::symlink(&workspace, &symlink).expect("workspace symlink");

        service
            .attach_workspace(
                topic_id,
                CreateWorkspaceAttachmentRequest {
                    path: workspace.to_string_lossy().into_owned(),
                    label: None,
                    set_as_default: false,
                    active_session_id: None,
                    permissions: vec![],
                },
            )
            .await
            .expect("first attachment should succeed");

        let error = service
            .attach_workspace(
                topic_id,
                CreateWorkspaceAttachmentRequest {
                    path: symlink.to_string_lossy().into_owned(),
                    label: None,
                    set_as_default: false,
                    active_session_id: None,
                    permissions: vec![],
                },
            )
            .await
            .expect_err("canonical duplicate should be rejected");

        assert!(matches!(
            error,
            GatewayError::Storage(StorageError::ConstraintViolation(_))
        ));
    }

    // -----------------------------------------------------------------------
    // create_conversation
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn create_conversation_returns_valid_response() {
        let svc = make_service();

        let resp = svc
            .create_conversation()
            .await
            .expect("create should succeed");

        // Non-nil UUID expected; a conversation created without a topic
        // runs in the general scope and projects no topic.
        assert_ne!(resp.id, Uuid::nil());
        assert_eq!(resp.topic_id, None);
    }

    #[tokio::test]
    async fn create_conversation_multiple_times_yields_distinct_ids() {
        let svc = make_service();

        let a = svc.create_conversation().await.unwrap();
        let b = svc.create_conversation().await.unwrap();

        // Both conversations should belong to the same default topic.
        assert_eq!(a.topic_id, b.topic_id);
        // But have distinct session IDs.
        assert_ne!(a.id, b.id);
    }

    // -----------------------------------------------------------------------
    // agent selection at session creation
    // -----------------------------------------------------------------------

    /// Sqlite-backed service so agent-definition resolution is real rather
    /// than a mock stub returning `None`.
    fn make_definition_service() -> (ConversationService, Arc<SqliteStorage>) {
        let storage = Arc::new(SqliteStorage::in_memory().expect("sqlite should initialise"));
        let service = ConversationService::new(
            Arc::clone(&storage) as Arc<dyn Storage>,
            Arc::clone(&storage) as Arc<dyn TopicStore>,
        );
        (service, storage)
    }

    fn definition(id: &str, topic_id: Option<Uuid>) -> NewAgentDefinition {
        NewAgentDefinition {
            id: id.to_string(),
            topic_id,
            display_name: id.to_string(),
            description: String::new(),
            instructions: String::new(),
            model_id: None,
            tool_permissions: None,
            skills: vec![],
            output_schema: None,
            output_max_retries: None,
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn create_conversation_defaults_to_the_gateway_agent() {
        let (svc, storage) = make_definition_service();

        let resp = svc
            .create_conversation_from_request(CreateConversationRequest::default())
            .await
            .unwrap();

        let session = storage.get_session(resp.id).await.unwrap().unwrap();
        assert_eq!(session.agent_id, "gateway");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn conversation_effort_override_wins_and_is_persisted() {
        let config_root = tempfile::tempdir().expect("config root");
        let (svc, storage) = make_definition_service();
        let mut config = swage_config::ResolvedConfig::default();
        config.models.default = "model-a".to_string();
        config.models.entries.insert(
            "model-a".to_string(),
            swage_config::ModelEndpointConfig {
                default_effort: Some(swage_protocol::client::settings::Effort::Low),
                ..Default::default()
            },
        );

        let response = svc
            .with_config(config, config_root.path().to_path_buf())
            .create_conversation_from_request(CreateConversationRequest {
                selected_model_id: Some("model-a".to_string()),
                agent_id: None,
                effort: Some(swage_protocol::client::settings::Effort::High),
            })
            .await
            .unwrap();

        let session = storage.get_session(response.id).await.unwrap().unwrap();
        assert_eq!(session.metadata.unwrap()["effort"], "high");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn conversation_leaves_the_installation_default_for_its_first_turn() {
        let config_root = tempfile::tempdir().expect("config root");
        let (svc, storage) = make_definition_service();
        let mut config = swage_config::ResolvedConfig::default();
        config.models.default = "model-a".to_string();
        config.models.entries.insert(
            "model-a".to_string(),
            swage_config::ModelEndpointConfig {
                default_effort: Some(swage_protocol::client::settings::Effort::Medium),
                ..Default::default()
            },
        );

        let response = svc
            .with_config(config, config_root.path().to_path_buf())
            .create_conversation_from_request(CreateConversationRequest::default())
            .await
            .unwrap();

        let session = storage.get_session(response.id).await.unwrap().unwrap();
        assert!(response.selected_model_id.is_none());
        assert!(session.selected_model_id.is_none());
        assert!(session.metadata.is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_explicit_model_takes_its_effort_from_the_retained_config_root() {
        // A topicless conversation resolves under the general scope, whose
        // cascade is Global → Agent: the agent overlay beneath general/ is the
        // layer that can override the global model's effort.
        let retained_root = tempfile::tempdir().expect("retained config root");
        let agent_dir =
            swage_core::ScopeLocation::General.agent_dir(retained_root.path(), "gateway");
        std::fs::create_dir_all(&agent_dir).expect("create agent overlay directory");
        std::fs::write(
            retained_root.path().join("config.toml"),
            r#"
[providers]
default = "test"

[providers.entries.test]
protocol = "openai"

[models]
default = "model-a"

[models.entries.model-a]
provider_id = "test"
model_id = "global-model"
default_effort = "low"
capabilities.effort = { control = "levels", levels = ["low", "high"], can_disable = false }
"#,
        )
        .expect("write global config");
        std::fs::write(
            agent_dir.join("config.toml"),
            r#"
[models.entries.model-a]
provider_id = "test"
model_id = "agent-model"
default_effort = "high"
capabilities.effort = { control = "levels", levels = ["low", "high"], can_disable = false }
"#,
        )
        .expect("write agent config");

        let (svc, storage) = make_definition_service();
        let response = svc
            .with_config(
                swage_config::load_running_config_from(retained_root.path())
                    .expect("load running global configuration"),
                retained_root.path().to_path_buf(),
            )
            .create_conversation_with_model(Some("model-a".into()))
            .await
            .unwrap();

        let session = storage.get_session(response.id).await.unwrap().unwrap();
        assert_eq!(session.metadata.unwrap()["effort"], "high");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn conversation_inherits_selected_model_default_effort() {
        let config_root = tempfile::tempdir().expect("config root");
        let (svc, storage) = make_definition_service();
        let mut config = swage_config::ResolvedConfig::default();
        config.models.default = "model-a".to_string();
        config.models.entries.insert(
            "model-a".to_string(),
            swage_config::ModelEndpointConfig {
                default_effort: Some(swage_protocol::client::settings::Effort::Low),
                ..Default::default()
            },
        );
        config.models.entries.insert(
            "model-b".to_string(),
            swage_config::ModelEndpointConfig {
                default_effort: Some(swage_protocol::client::settings::Effort::High),
                ..Default::default()
            },
        );

        let response = svc
            .with_config(config, config_root.path().to_path_buf())
            .create_conversation_from_request(CreateConversationRequest {
                selected_model_id: Some("model-b".to_string()),
                agent_id: None,
                effort: None,
            })
            .await
            .unwrap();

        let session = storage.get_session(response.id).await.unwrap().unwrap();
        assert_eq!(session.metadata.unwrap()["effort"], "high");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn conversation_inherits_aliased_model_default_effort() {
        let config_root = tempfile::tempdir().expect("config root");
        let (svc, storage) = make_definition_service();
        let mut config = swage_config::ResolvedConfig::default();
        config.models.default = "model-default".to_string();
        config.models.entries.insert(
            "model-default".to_string(),
            swage_config::ModelEndpointConfig {
                default_effort: Some(swage_protocol::client::settings::Effort::Low),
                ..Default::default()
            },
        );
        config.models.entries.insert(
            "model-a".to_string(),
            swage_config::ModelEndpointConfig {
                aliases: vec!["friendly-a".to_string()],
                default_effort: Some(swage_protocol::client::settings::Effort::Medium),
                ..Default::default()
            },
        );

        let response = svc
            .with_config(config, config_root.path().to_path_buf())
            .create_conversation_with_model(Some("friendly-a".to_string()))
            .await
            .unwrap();

        let session = storage.get_session(response.id).await.unwrap().unwrap();
        assert_eq!(response.selected_model_id.as_deref(), Some("model-a"));
        assert_eq!(session.selected_model_id.as_deref(), Some("model-a"));
        assert_eq!(session.metadata.unwrap()["effort"], "medium");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_unknown_explicit_model_refuses_creation_in_general_and_in_a_topic() {
        let config_root = tempfile::tempdir().expect("config root");
        let (svc, storage) = make_definition_service();
        let mut config = swage_config::ResolvedConfig::default();
        config.models.default = "model-a".to_string();
        config.models.entries.insert(
            "model-a".to_string(),
            swage_config::ModelEndpointConfig {
                default_effort: Some(swage_protocol::client::settings::Effort::Low),
                ..Default::default()
            },
        );

        let general = storage.general_scope().await.unwrap();
        let topic = TopicStore::create(
            storage.as_ref(),
            swage_storage::NewTopic {
                name: "Research".into(),
                slug: "research".into(),
            },
        )
        .await
        .unwrap();
        let svc = svc.with_config(config, config_root.path().to_path_buf());
        let request = CreateConversationRequest {
            selected_model_id: Some("unknown-model".into()),
            ..Default::default()
        };

        let general_result = svc.create_conversation_from_request(request.clone()).await;
        let topic_result = svc
            .create_session_in_topic_from_request(topic.id, request)
            .await;
        for result in [general_result, topic_result] {
            assert!(
                matches!(&result, Err(GatewayError::ValidationError(message))
                    if message.contains("unknown model 'unknown-model'") && message.contains("model-a")),
                "{result:?}"
            );
        }
        for scope_id in [general.id, topic.id] {
            assert!(storage.list_by_topic(scope_id).await.unwrap().is_empty());
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn conversation_leaves_a_named_agents_model_and_effort_for_its_first_turn() {
        let config_root = tempfile::tempdir().expect("config root");
        let (svc, storage) = make_definition_service();
        let mut agent = definition("researcher", None);
        agent.model_id = Some("model-b".to_string());
        storage.upsert_agent_definition(agent).await.unwrap();

        let mut config = swage_config::ResolvedConfig::default();
        config.models.default = "model-a".to_string();
        config.models.entries.insert(
            "model-a".to_string(),
            swage_config::ModelEndpointConfig {
                default_effort: Some(swage_protocol::client::settings::Effort::Low),
                ..Default::default()
            },
        );
        config.models.entries.insert(
            "model-b".to_string(),
            swage_config::ModelEndpointConfig {
                default_effort: Some(swage_protocol::client::settings::Effort::High),
                ..Default::default()
            },
        );

        let response = svc
            .with_config(config, config_root.path().to_path_buf())
            .create_conversation_from_request(CreateConversationRequest {
                selected_model_id: None,
                agent_id: Some("researcher".to_string()),
                effort: None,
            })
            .await
            .unwrap();

        let session = storage.get_session(response.id).await.unwrap().unwrap();
        assert_eq!(session.agent_id, "researcher");
        assert!(response.selected_model_id.is_none());
        assert!(session.selected_model_id.is_none());
        assert!(session.metadata.is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn create_conversation_for_named_agent_runs_under_that_definition() {
        let (svc, storage) = make_definition_service();
        storage
            .upsert_agent_definition(definition("researcher", None))
            .await
            .unwrap();

        let resp = svc
            .create_conversation_from_request(CreateConversationRequest {
                selected_model_id: None,
                agent_id: Some("researcher".to_string()),
                effort: None,
            })
            .await
            .unwrap();

        let session = storage.get_session(resp.id).await.unwrap().unwrap();
        assert_eq!(session.agent_id, "researcher");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn fresh_topic_conversation_rejects_a_workflow_role_name() {
        let (svc, storage) = make_definition_service();

        // A shipped workflow's roles are bare dispatches inside its script,
        // never definitions; the picker and the creation selector see only
        // authored rows plus the shipped default.
        let error = svc
            .create_conversation_from_request(CreateConversationRequest {
                selected_model_id: None,
                agent_id: Some("synthesist".to_string()),
                effort: None,
            })
            .await
            .expect_err("a workflow role name is not a selectable definition");

        assert!(matches!(error, GatewayError::ValidationError(_)));
        assert!(
            storage
                .list_agent_definitions(None)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn create_conversation_rejects_an_unknown_agent_selector() {
        let (svc, _storage) = make_definition_service();

        let error = svc
            .create_conversation_from_request(CreateConversationRequest {
                selected_model_id: None,
                agent_id: Some("nonexistent".to_string()),
                effort: None,
            })
            .await
            .expect_err("an unbacked selector should be rejected");

        assert!(matches!(error, GatewayError::ValidationError(_)));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn create_topic_session_accepts_a_definition_scoped_to_that_topic() {
        let (svc, storage) = make_definition_service();
        let topic = storage.general_scope().await.unwrap();
        storage
            .upsert_agent_definition(definition("triage", Some(topic.id)))
            .await
            .unwrap();

        let resp = svc
            .create_session_in_topic_from_request(
                topic.id,
                CreateConversationRequest {
                    selected_model_id: None,
                    agent_id: Some("triage".to_string()),
                    effort: None,
                },
            )
            .await
            .unwrap();

        let session = storage.get_session(resp.id).await.unwrap().unwrap();
        assert_eq!(session.agent_id, "triage");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn create_topic_session_rejects_a_definition_scoped_to_another_topic() {
        let (svc, storage) = make_definition_service();
        let topic = storage.general_scope().await.unwrap();
        // Scoped to a topic that is not the target: invisible to the
        // selector, so validation must reject it rather than fall through
        // to the default agent.
        let other = storage
            .create(NewTopic {
                name: "Other".to_string(),
                slug: TopicSlug::new("other").unwrap(),
            })
            .await
            .unwrap();
        storage
            .upsert_agent_definition(definition("triage", Some(other.id)))
            .await
            .unwrap();

        let error = svc
            .create_session_in_topic_from_request(
                topic.id,
                CreateConversationRequest {
                    selected_model_id: None,
                    agent_id: Some("triage".to_string()),
                    effort: None,
                },
            )
            .await
            .expect_err("a definition invisible to the topic should be rejected");

        assert!(matches!(error, GatewayError::ValidationError(_)));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn create_topic_session_reports_a_missing_topic_before_the_selector() {
        let (svc, _storage) = make_definition_service();

        let error = svc
            .create_session_in_topic_from_request(
                Uuid::new_v4(),
                CreateConversationRequest {
                    selected_model_id: None,
                    agent_id: Some("nonexistent".to_string()),
                    effort: None,
                },
            )
            .await
            .expect_err("a missing topic should be reported");

        assert!(matches!(error, GatewayError::TopicNotFound { .. }));
    }

    // -----------------------------------------------------------------------
    // list_conversations
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn list_conversations_includes_all_created_sessions() {
        let svc = make_service();
        svc.create_conversation().await.unwrap();
        svc.create_conversation().await.unwrap();

        let list = svc.list_conversations().await.expect("list should succeed");

        assert_eq!(list.len(), 2);
    }

    #[tokio::test]
    async fn list_conversations_shows_message_preview_and_interrupted_flag() {
        let svc = make_service();
        let resp = svc.create_conversation().await.unwrap();
        let session_id = resp.id;

        // Get the default thread created alongside the session.
        let threads = svc.storage.list_by_session(session_id).await.unwrap();
        let thread_id = threads[0].id;

        // Insert a turn and a message via the underlying storage.
        let turn = svc
            .storage
            .create_turn(NewTurn {
                thread_id,
                agent_id: "gateway".to_string(),
                state: TurnState::Pending,
                user_input: None,
                parent_turn_id: None,
            })
            .await
            .unwrap();

        let message = svc
            .storage
            .create_message(NewMessage {
                turn_id: Some(turn.id),
                ..swage_storage::fixtures::new_message(thread_id, Role::User, "Hello!", 0)
            })
            .await
            .unwrap();

        let running_list = svc.list_conversations().await.unwrap();
        let running_summary = running_list.iter().find(|s| s.id == session_id).unwrap();
        assert_eq!(running_summary.message_preview.as_deref(), Some("Hello!"));
        assert_eq!(running_summary.last_activity, message.created_at);

        // Mark the turn as Interrupted so `has_interrupted_turn` is set.
        svc.storage
            .update_turn_state(turn.id, TurnState::Interrupted)
            .await
            .unwrap();

        let list = svc.list_conversations().await.unwrap();
        let summary = list.iter().find(|s| s.id == session_id).unwrap();

        assert_eq!(summary.message_preview.as_deref(), Some("Hello!"));
        assert!(summary.has_interrupted_turn);
    }

    #[tokio::test]
    async fn list_conversations_no_interrupted_turn_flag_when_completed() {
        let svc = make_service();
        let resp = svc.create_conversation().await.unwrap();
        let session_id = resp.id;

        let threads = svc.storage.list_by_session(session_id).await.unwrap();
        let thread_id = threads[0].id;

        let turn = svc
            .storage
            .create_turn(NewTurn {
                thread_id,
                agent_id: "gateway".to_string(),
                state: TurnState::Pending,
                user_input: None,
                parent_turn_id: None,
            })
            .await
            .unwrap();
        svc.storage
            .update_turn_state(turn.id, TurnState::Completed)
            .await
            .unwrap();

        let list = svc.list_conversations().await.unwrap();
        let summary = list.iter().find(|s| s.id == session_id).unwrap();

        assert!(!summary.has_interrupted_turn);
    }

    // -----------------------------------------------------------------------
    // get_conversation
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn get_conversation_returns_messages_with_turn_states() {
        let svc = make_service();
        let resp = svc.create_conversation().await.unwrap();
        let session_id = resp.id;

        let threads = svc.storage.list_by_session(session_id).await.unwrap();
        let thread_id = threads[0].id;

        let turn = svc
            .storage
            .create_turn(NewTurn {
                thread_id,
                agent_id: "gateway".to_string(),
                state: TurnState::Pending,
                user_input: None,
                parent_turn_id: None,
            })
            .await
            .unwrap();

        svc.storage
            .create_message(NewMessage {
                turn_id: Some(turn.id),
                ..swage_storage::fixtures::new_message(thread_id, Role::User, "Hi", 0)
            })
            .await
            .unwrap();
        svc.storage
            .create_message(NewMessage {
                turn_id: Some(turn.id),
                ..swage_storage::fixtures::new_message(thread_id, Role::Assistant, "Hello!", 1)
            })
            .await
            .unwrap();

        svc.storage
            .update_turn_state(turn.id, TurnState::Completed)
            .await
            .unwrap();

        let detail = svc.get_conversation(session_id).await.unwrap();

        assert_eq!(detail.messages.len(), 2);
        assert_eq!(detail.messages[0].role, "user");
        assert_eq!(detail.messages[0].content, "Hi");
        assert_eq!(
            detail.messages[0].turn_state,
            Some(swage_protocol::client::conversation::TurnState::Completed)
        );
        assert_eq!(detail.messages[1].role, "assistant");
        assert_eq!(detail.messages[1].content, "Hello!");
    }

    #[tokio::test]
    async fn get_conversation_returns_not_found_for_missing_id() {
        let svc = make_service();
        let missing = Uuid::new_v4();

        let err = svc.get_conversation(missing).await.unwrap_err();

        assert!(
            matches!(err, GatewayError::ConversationNotFound { id } if id == missing),
            "expected ConversationNotFound, got: {err:?}"
        );
    }

    // -----------------------------------------------------------------------
    // delete_conversation
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn delete_conversation_then_get_returns_not_found() {
        let svc = make_service();
        let resp = svc.create_conversation().await.unwrap();

        svc.delete_conversation(resp.id)
            .await
            .expect("delete should succeed");

        let err = svc.get_conversation(resp.id).await.unwrap_err();
        assert!(matches!(err, GatewayError::ConversationNotFound { .. }));
    }

    #[tokio::test]
    async fn delete_non_existent_conversation_returns_not_found() {
        let svc = make_service();
        let missing = Uuid::new_v4();

        let err = svc.delete_conversation(missing).await.unwrap_err();
        assert!(matches!(err, GatewayError::ConversationNotFound { .. }));
    }

    // -----------------------------------------------------------------------
    // tool_calls in get_conversation
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn get_conversation_attaches_tool_calls_to_assistant_messages() {
        use swage_storage::model::NewToolCall;

        let svc = make_service();
        let resp = svc.create_conversation().await.unwrap();
        let session_id = resp.id;

        let threads = svc.storage.list_by_session(session_id).await.unwrap();
        let thread_id = threads[0].id;

        let turn = svc
            .storage
            .create_turn(NewTurn {
                thread_id,
                agent_id: "gateway".to_string(),
                state: TurnState::Pending,
                user_input: None,
                parent_turn_id: None,
            })
            .await
            .unwrap();

        svc.storage
            .create_message(NewMessage {
                turn_id: Some(turn.id),
                ..swage_storage::fixtures::new_message(thread_id, Role::User, "list files", 0)
            })
            .await
            .unwrap();

        svc.storage
            .create_message(NewMessage {
                turn_id: Some(turn.id),
                ..swage_storage::fixtures::new_message(
                    thread_id,
                    Role::Assistant,
                    "I'll run ls for you.",
                    1,
                )
            })
            .await
            .unwrap();

        svc.storage
            .create_tool_call(NewToolCall {
                execution: None,
                turn_id: turn.id,
                agent_id: "gateway".to_string(),
                call_id: "toolu_01".into(),
                tool: "shell".into(),
                arguments: r#"{"cmd":"ls"}"#.into(),
                result: Some("file1\nfile2".into()),
                model_result: Some(model_result("file1\nfile2")),
                status: Some("success".into()),
                duration_ms: Some(10),
                truncated: false,
                total_bytes: Some(12),
                provider_round: 1,
                position: 0,
                parent_call_id: None,
                display_summary: None,
            })
            .await
            .unwrap();

        svc.storage
            .update_turn_state(turn.id, TurnState::Completed)
            .await
            .unwrap();

        let detail = svc.get_conversation(session_id).await.unwrap();
        assert_eq!(detail.messages.len(), 2);

        // User message should have no tool calls.
        let user_msg = &detail.messages[0];
        assert_eq!(user_msg.role, "user");
        assert!(
            user_msg.tool_calls().next().is_none(),
            "user message should have no tool calls"
        );

        // Assistant message should carry the tool call.
        let asst_msg = &detail.messages[1];
        assert_eq!(asst_msg.role, "assistant");
        let asst_calls: Vec<_> = asst_msg.tool_calls().collect();
        assert_eq!(asst_calls.len(), 1);
        let tc = asst_calls[0];
        assert_eq!(tc.call_id, "toolu_01");
        assert_eq!(tc.tool, "shell");
        assert_eq!(tc.status.as_deref(), Some("success"));
        assert!(!tc.truncated);
    }

    #[tokio::test]
    async fn get_conversation_tool_call_view_carries_parent_call_id() {
        let svc = make_service();
        let resp = svc.create_conversation().await.unwrap();
        let session_id = resp.id;

        let threads = svc.storage.list_by_session(session_id).await.unwrap();
        let thread_id = threads[0].id;

        let turn = svc
            .storage
            .create_turn(NewTurn {
                thread_id,
                agent_id: "gateway".to_string(),
                state: TurnState::Pending,
                user_input: None,
                parent_turn_id: None,
            })
            .await
            .unwrap();

        svc.storage
            .create_message(NewMessage {
                turn_id: Some(turn.id),
                ..swage_storage::fixtures::new_message(thread_id, Role::Assistant, "Ran python", 0)
            })
            .await
            .unwrap();

        // Native python_execute call.
        svc.storage
            .create_tool_call(NewToolCall {
                execution: None,
                turn_id: turn.id,
                agent_id: "gateway".to_string(),
                call_id: "py_01".into(),
                tool: "python_execute".into(),
                arguments: r#"{"code":"1+1"}"#.into(),
                result: None,
                model_result: None,
                status: None,
                duration_ms: None,
                truncated: false,
                total_bytes: None,
                provider_round: 1,
                position: 0,
                parent_call_id: None,
                display_summary: None,
            })
            .await
            .unwrap();

        // Sub-tool dispatched from within python_execute.
        svc.storage
            .create_tool_call(NewToolCall {
                execution: None,
                turn_id: turn.id,
                agent_id: "gateway".to_string(),
                call_id: "sub_01".into(),
                tool: "shell".into(),
                arguments: r#"{"cmd":"echo hi"}"#.into(),
                result: Some("hi".into()),
                model_result: Some(model_result("hi")),
                status: Some("success".into()),
                duration_ms: Some(5),
                truncated: false,
                total_bytes: Some(2),
                provider_round: 0,
                position: 1,
                parent_call_id: Some("py_01".into()),
                display_summary: None,
            })
            .await
            .unwrap();

        svc.storage
            .update_turn_state(turn.id, TurnState::Completed)
            .await
            .unwrap();

        let detail = svc.get_conversation(session_id).await.unwrap();
        let tool_calls: Vec<_> = detail.messages[0].tool_calls().collect();
        assert_eq!(tool_calls.len(), 2);

        let native = tool_calls[0];
        assert_eq!(native.call_id, "py_01");
        assert!(
            native.parent_call_id.is_none(),
            "native call should have no parent"
        );

        let sub = tool_calls[1];
        assert_eq!(sub.call_id, "sub_01");
        assert_eq!(sub.parent_call_id.as_deref(), Some("py_01"));
    }

    #[tokio::test]
    async fn get_conversation_tool_calls_empty_when_none_recorded() {
        let svc = make_service();
        let resp = svc.create_conversation().await.unwrap();
        let session_id = resp.id;

        let threads = svc.storage.list_by_session(session_id).await.unwrap();
        let thread_id = threads[0].id;

        let turn = svc
            .storage
            .create_turn(NewTurn {
                thread_id,
                agent_id: "gateway".to_string(),
                state: TurnState::Pending,
                user_input: None,
                parent_turn_id: None,
            })
            .await
            .unwrap();
        svc.storage
            .create_message(NewMessage {
                turn_id: Some(turn.id),
                ..swage_storage::fixtures::new_message(thread_id, Role::Assistant, "Hello", 0)
            })
            .await
            .unwrap();
        svc.storage
            .update_turn_state(turn.id, TurnState::Completed)
            .await
            .unwrap();

        let detail = svc.get_conversation(session_id).await.unwrap();
        assert_eq!(detail.messages[0].tool_calls().count(), 0);
    }
}
