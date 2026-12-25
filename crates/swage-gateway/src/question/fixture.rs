//! A gateway with two models set up and one conversation, for the tests of
//! what is asked, answered and undone in it.

use std::sync::Arc;

use serde_json::json;
use swage_storage::{ApprovalRequest, SessionStore, SqliteStorage, Storage, TopicStore};
use uuid::Uuid;

use crate::config_change::{AgentCaller, RouteCaller};
use crate::state::AppState;
use crate::test_support::SwageHomeGuard;
use crate::tool_executor::GatewayToolContext;

pub(crate) struct Fixture {
    pub(crate) state: AppState,
    pub(crate) storage: Arc<SqliteStorage>,
    pub(crate) session_id: Uuid,
    pub(crate) agent_id: String,
    _home: SwageHomeGuard,
}

pub(crate) async fn started() -> Fixture {
    let home = SwageHomeGuard::new();
    let storage = Arc::new(SqliteStorage::in_memory().unwrap());
    let general = storage.general_scope().await.unwrap();
    let session = storage
        .create_session(swage_storage::fixtures::new_session(general.id))
        .await
        .unwrap();
    swage_storage::ThreadStore::create(
        storage.as_ref(),
        swage_storage::model::NewThread {
            session_id: session.id,
            agent_id: session.agent_id.clone(),
        },
    )
    .await
    .unwrap();
    let state = AppState::new_with_config_root(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(crate::test_support::MockProvider::new(vec![])),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
        home.path().to_path_buf(),
    );
    let document = serde_json::from_value(json!({
        "default_provider": "local",
        "providers": {"local": {"protocol": "openai", "base_url": "http://127.0.0.1:65535/v1"}},
        "default_model": "local:first",
        "models": {
            "local:first": {"provider_id": "local", "model_id": "first-wire", "aliases": []},
            "local:second": {"provider_id": "local", "model_id": "second-wire", "aliases": []},
            "local:third": {"provider_id": "local", "model_id": "third-wire", "aliases": []}
        },
        "generation_presets": {},
    }))
    .unwrap();
    crate::settings::save_settings(&state, document)
        .await
        .unwrap();
    Fixture {
        state,
        storage,
        session_id: session.id,
        agent_id: session.agent_id,
        _home: home,
    }
}

impl Fixture {
    /// The conversation's agent, calling a route through `tool`.
    pub(crate) fn agent(&self, tool: &'static str) -> RouteCaller {
        AgentCaller {
            tool,
            session_id: self.session_id,
            agent_id: self.agent_id.as_str().into(),
            turn_id: None,
        }
        .into()
    }

    /// What a tool the conversation's agent calls is given.
    pub(crate) fn context(&self) -> GatewayToolContext {
        let base = swage_tool::context::MockToolContext {
            agent_id: self.agent_id.clone(),
            session_id: self.session_id.to_string(),
            working_directory: std::env::temp_dir(),
            allowed_paths: vec![],
            user_info: None,
            call_id: None,
            turn_id: None,
        };
        let (events, _) = tokio::sync::mpsc::unbounded_channel();
        GatewayToolContext::new(&base, events, Arc::clone(&self.storage) as Arc<dyn Storage>)
            .with_app_state(Some(self.state.clone()))
    }

    pub(crate) async fn waiting(&self) -> Vec<ApprovalRequest> {
        self.state.storage.list_all_pending().await.unwrap()
    }

    /// Answer the one question that waits.
    pub(crate) async fn say(&self, words: &str) {
        let answered = super::in_words::answer(&self.state, self.session_id, words)
            .await
            .unwrap();
        assert!(answered.is_some(), "nothing took {words:?} as its answer");
    }

    /// What the conversation has been told, in order.
    pub(crate) async fn told(&self) -> Vec<String> {
        let thread = crate::thread_selection::resolve_thread_for_session(
            self.state.storage.as_ref(),
            self.session_id,
            None,
        )
        .await
        .unwrap();
        self.state
            .storage
            .list_messages_by_thread(thread.id)
            .await
            .unwrap()
            .into_iter()
            .map(|message| message.content)
            .collect()
    }
}
