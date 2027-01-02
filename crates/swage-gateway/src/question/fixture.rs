//! A gateway with two models set up and one conversation, for the tests of
//! what is asked, answered and undone in it.

use std::sync::Arc;

use serde_json::json;
use swage_agent::context::TurnExecutionContext;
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

pub(crate) async fn running(gateway: &Fixture, attended: bool) -> TurnExecutionContext {
    running_with_destinations(gateway, attended, Vec::new()).await
}

pub(crate) async fn running_with_destinations(
    gateway: &Fixture,
    attended: bool,
    delivery_targets: Vec<serde_json::Value>,
) -> TurnExecutionContext {
    use swage_storage::{
        TurnState, TurnStore,
        model::{NewTurn, TurnAttribution},
    };

    let thread = crate::thread_selection::resolve_thread_for_session(
        gateway.state.storage.as_ref(),
        gateway.session_id,
        None,
    )
    .await
    .unwrap();
    let turn = gateway
        .storage
        .create_attributed_turn(
            NewTurn {
                thread_id: thread.id,
                agent_id: gateway.agent_id.clone(),
                state: TurnState::Processing,
                user_input: Some("Pick a place".into()),
                parent_turn_id: None,
            },
            TurnAttribution {
                attended,
                delivery_targets,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    TurnExecutionContext {
        session_id: gateway.session_id,
        thread_id: thread.id,
        turn_id: turn.id,
        topic_id: None,
    }
}

impl Fixture {
    pub(crate) async fn ask_for_administrator(
        &self,
        session_id: Uuid,
        prompt: String,
    ) -> ApprovalRequest {
        use swage_protocol::client::question::QuestionSubject;
        use swage_protocol::client::resource::{Resource, ResourceItem};
        let subject = QuestionSubject::for_resource(&Resource::here(ResourceItem::Administrator));
        self.ask_about(session_id, subject, prompt).await
    }

    /// Ask whether a change made in the conversation is to stay.
    pub(crate) async fn ask_to_keep_a_change(&self) -> ApprovalRequest {
        let subject = swage_protocol::client::question::QuestionSubject::KeepChange {
            change: "the default model".into(),
        };
        self.ask_about(self.session_id, subject, "Keep the new model?".into())
            .await
    }

    async fn ask_about(
        &self,
        session_id: Uuid,
        subject: swage_protocol::client::question::QuestionSubject,
        prompt: String,
    ) -> ApprovalRequest {
        use swage_protocol::client::question::QuestionOwner;
        use swage_storage::NewApprovalRequest;
        let place = crate::question::question_place(&self.state, session_id)
            .await
            .unwrap();
        let question = self
            .state
            .storage
            .create_approval(NewApprovalRequest {
                alternatives: Vec::new(),
                owner: QuestionOwner::Session(session_id),
                agent_id: self.agent_id.clone(),
                offered: subject.offered_scopes(&place),
                subject,
                tool_name: Some("shell".into()),
                tool_arguments: Some(json!({"command": "id"})),
                hook_name: None,
                prompt,
                context: None,
                timeout_at: None,
                timeout_policy: Default::default(),
                place: Some(place),
            })
            .await
            .unwrap();
        crate::question::waiting::put(&self.state, &question).await;
        question
    }

    /// The conversation's agent, calling a route through `tool`.
    pub(crate) fn agent(&self, tool: &'static str) -> RouteCaller {
        AgentCaller {
            tool,
            session_id: self.session_id,
            agent_id: self.agent_id.as_str().into(),
            turn_id: None,
            access: None,
            reply_control: None,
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
            .of_turn(crate::turn::TurnAccess::for_tests(
                &self.state,
                self.session_id,
                self.state.active_config().permission_choice(),
            ))
    }

    pub(crate) async fn waiting(&self) -> Vec<ApprovalRequest> {
        self.state.storage.list_all_pending().await.unwrap()
    }

    /// Answer the one question that waits.
    pub(crate) async fn say(&self, words: &str) {
        let answered = super::in_words::answer(&self.state, self.session_id, None, words, None)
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

    /// The conversation's main thread and a branch of it.
    pub(crate) async fn branched(&self) -> (Uuid, Uuid) {
        let main = crate::thread_selection::resolve_thread_for_session(
            self.state.storage.as_ref(),
            self.session_id,
            None,
        )
        .await
        .unwrap();
        let start = self
            .state
            .storage
            .append_message(swage_storage::fixtures::append_message(
                main.id,
                swage_core::Role::User,
                "Where the branch starts.",
            ))
            .await
            .unwrap();
        let branch = self
            .state
            .storage
            .create_branch(main.id, start.id, false)
            .await
            .unwrap()
            .child_thread_id;
        (main.id, branch)
    }

    /// Have the question run out at `at`.
    pub(crate) async fn runs_out_at(&self, question: Uuid, at: chrono::DateTime<chrono::Utc>) {
        self.storage
            .with_conn(move |conn| {
                conn.execute(
                    "UPDATE approval_requests SET timeout_at = ?1 WHERE id = ?2",
                    rusqlite::params![at.to_rfc3339(), question.to_string()],
                )
            })
            .await
            .unwrap();
    }

    /// A turn of the conversation that waits for an answer about `subject`:
    /// the question, and where the answer is heard.
    pub(crate) async fn waits_in_a_turn(
        &self,
        subject: swage_protocol::client::question::QuestionSubject,
    ) -> (
        Uuid,
        tokio::sync::oneshot::Receiver<swage_agent::ApprovalDecision>,
    ) {
        use swage_storage::TurnStore;
        let thread = crate::thread_selection::resolve_thread_for_session(
            self.state.storage.as_ref(),
            self.session_id,
            None,
        )
        .await
        .unwrap();
        let turn = self
            .storage
            .create_turn(swage_storage::model::NewTurn {
                thread_id: thread.id,
                agent_id: self.agent_id.clone(),
                state: swage_storage::TurnState::AwaitingApproval,
                user_input: None,
                parent_turn_id: None,
            })
            .await
            .unwrap();
        let place = swage_protocol::client::question::QuestionPlace {
            turn_id: Some(turn.id),
            ..super::question_place(&self.state, self.session_id)
                .await
                .unwrap()
        };
        let question = self
            .state
            .storage
            .create_approval(swage_storage::NewApprovalRequest {
                alternatives: Vec::new(),
                owner: swage_protocol::client::question::QuestionOwner::Turn(turn.id),
                agent_id: self.agent_id.clone(),
                offered: subject.offered_scopes(&place),
                subject,
                tool_name: Some("browser_navigate".into()),
                tool_arguments: Some(json!({})),
                hook_name: None,
                prompt: "Let the assistant do this?".into(),
                context: None,
                timeout_at: None,
                timeout_policy: Default::default(),
                place: Some(place),
            })
            .await
            .unwrap();
        let (answer, heard) = tokio::sync::oneshot::channel();
        self.state
            .approval_channels
            .lock()
            .unwrap()
            .insert(question.id, answer.into());
        (question.id, heard)
    }

    /// How often Swage has said that work goes on, or that it does not, with
    /// `words`: told in the conversation, or waiting for its next turn.
    pub(crate) async fn work_told(&self, words: &str) -> usize {
        let waiting = self
            .state
            .storage
            .list_queued_turn_inputs(self.session_id)
            .await
            .unwrap();
        let told = self.told().await;
        told.iter()
            .chain(waiting.iter().map(|input| &input.content))
            .filter(|text| text.contains(words))
            .count()
    }

    /// Start the gateway's timers again, as it does when it starts.
    pub(crate) async fn started_again(&self) {
        crate::shutdown::recover_expired_approvals(self.storage.as_ref())
            .await
            .unwrap();
        super::deadline::restore_timers(&self.state).await.unwrap();
    }

    /// Whether `is` comes to hold within a few seconds.
    pub(crate) async fn comes_to<F: Future<Output = bool>>(&self, is: impl Fn() -> F) -> bool {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !is().await {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .is_ok()
    }
}
