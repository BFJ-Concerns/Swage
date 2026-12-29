use async_trait::async_trait;
use swage_core::{CompletionRequest, StreamChunk, ToolError};
use swage_storage::fixtures::new_session;
use swage_storage::model::{NewSession, NewThread, NewTurn, TurnState};
use swage_storage::store::{
    AgentDefinitionStore, SessionStore, TaskDefinitionStore, ThreadStore, TopicStore, TurnStore,
};
use swage_tool::tool::Tool;

use super::*;

use crate::test_support::CapturingMultiRoundProvider;

pub(super) fn init_test_git_repository(repo: &std::path::Path) {
    for args in [
        &["init"][..],
        &["config", "user.email", "test@example.invalid"][..],
        &["config", "user.name", "Test"][..],
    ] {
        assert!(
            std::process::Command::new("git")
                .arg("-C")
                .arg(repo)
                .args(args)
                .status()
                .expect("run git repository setup")
                .success()
        );
    }
    std::fs::write(repo.join("seed"), "seed").expect("seed repository");
    for args in [&["add", "seed"][..], &["commit", "-m", "seed"][..]] {
        assert!(
            std::process::Command::new("git")
                .arg("-C")
                .arg(repo)
                .args(args)
                .status()
                .expect("commit repository")
                .success()
        );
    }
}

pub(super) struct DelegatedMarkerWriteTool;

#[async_trait]
impl Tool for DelegatedMarkerWriteTool {
    fn name(&self) -> &str {
        "delegated_marker_write"
    }

    fn description(&self) -> &str {
        "Write a marker in the delegated worker's current directory"
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({"type": "object", "properties": {}})
    }

    async fn execute(
        &self,
        _params: serde_json::Value,
        ctx: &dyn swage_tool::context::ToolContext,
    ) -> Result<serde_json::Value, ToolError> {
        std::fs::write(ctx.working_directory().join("delegated-marker"), "placed").map_err(
            |error| ToolError::ExecutionFailed {
                name: self.name().into(),
                message: error.to_string(),
            },
        )?;
        Ok(serde_json::json!({"written": true}))
    }
}

pub(super) struct DelegationBoundsFixture {
    pub(super) state: AppState,
    pub(super) storage: Arc<swage_storage::SqliteStorage>,
    pub(super) topic: Uuid,
    pub(super) parent_turn: Uuid,
    pub(super) captured: Arc<std::sync::Mutex<Vec<CompletionRequest>>>,
}

pub(super) async fn delegation_bounds_state(
    rounds: Vec<Vec<StreamChunk>>,
    config: swage_config::ResolvedConfig,
) -> DelegationBoundsFixture {
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    let session = storage
        .create_session(NewSession {
            agent_id: "root".into(),
            ..new_session(topic.id)
        })
        .await
        .unwrap();
    let thread = ThreadStore::create(
        &*storage,
        NewThread {
            session_id: session.id,
            agent_id: "root".into(),
        },
    )
    .await
    .unwrap();
    let turn = storage
        .create_turn(NewTurn {
            thread_id: thread.id,
            agent_id: "root".into(),
            state: TurnState::Processing,
            user_input: Some("delegate".into()),
            parent_turn_id: None,
        })
        .await
        .unwrap();
    for id in [
        "a", "b", "child-1", "child-2", "child-3", "child-4", "child-5",
    ] {
        storage.upsert_agent_definition(swage_storage::NewAgentDefinition {
            light_work: false,
            id: id.into(), topic_id: Some(topic.id), display_name: id.into(), description: String::new(),
            instructions: String::new(), model_id: None,
            tool_permissions: Some(serde_json::json!({"allow": ["delegate"], "deny": [], "bundles": {}, "require_approval": []})),
            skills: vec![], output_schema: None, output_max_retries: None,
        }).await.unwrap();
    }
    storage
        .upsert_task_definition(swage_storage::NewTaskDefinition {
            id: "retained".into(),
            instructions: "Report the findings.".into(),
            model_id: None,
            tool_permissions: None,
            output_schema: None,
            output_max_retries: None,
        })
        .await
        .unwrap();
    let (provider, captured) = CapturingMultiRoundProvider::new(rounds);
    let search = crate::tool::web_search::WebSearchTool::for_config(&config);
    let state = AppState::for_test(
        storage.clone(),
        storage.clone(),
        Arc::new(provider),
        config,
        crate::tool::ToolDispatcher::allow_all(vec![
            Arc::new(swage_tool::delegate::DelegateTool) as Arc<dyn Tool>,
            Arc::new(search),
        ]),
        None,
    );
    DelegationBoundsFixture {
        state,
        storage,
        topic: topic.id,
        parent_turn: turn.id,
        captured,
    }
}

pub(super) fn delegation_answer() -> Vec<StreamChunk> {
    vec![
        StreamChunk::Delta {
            content: "finished".into(),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ]
}
