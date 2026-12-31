//! Gateway states for tests: an `AppState` over a storage, a scripted
//! provider, a configuration and a set of tools, with one session and its
//! thread ready for a turn. The builders differ only in which of those the
//! test supplies.

use std::sync::Arc;

use swage_core::{CompletionRequest, StreamChunk};
use swage_provider::LlmProvider;
use swage_storage::SqliteStorage;
use swage_storage::fixtures::new_session;
use swage_storage::model::{NewSession, NewThread, NewTurn, TurnState};
use swage_storage::store::{SessionStore, Storage, ThreadStore, TopicStore};
use uuid::Uuid;

use super::{
    CapturingMultiRoundProvider, CapturingProvider, MockProvider, MockStorage,
    MultiRoundMockProvider, echo_tool,
};
use crate::{fixtures::sandboxed_config_with_approvals, state::AppState};

pub(crate) fn sandboxed_turn_config() -> swage_config::ResolvedConfig {
    sandboxed_config_with_approvals(vec![])
}

/// Build an AppState with a pre-populated session and its default thread.
///
/// Returns the state and the session_id. The thread is created automatically
/// so that `process_turn` can look it up via `list_by_session`.
pub(crate) async fn make_state_with_session(provider_chunks: Vec<StreamChunk>) -> (AppState, Uuid) {
    let storage = Arc::new(MockStorage::new());
    make_state_with_storage(provider_chunks, storage).await
}

/// A gateway on a SQLite store, for what the mock store leaves to SQLite, with a
/// session in the general scope.
pub(crate) async fn sqlite_state_with_session() -> (AppState, Uuid) {
    sqlite_state_replying(vec![]).await
}

/// [`sqlite_state_with_session`], on a provider that streams `reply` to
/// every turn.
pub(crate) async fn sqlite_state_replying(reply: Vec<StreamChunk>) -> (AppState, Uuid) {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("the general scope");
    let session = storage
        .create_session(new_session(topic.id))
        .await
        .expect("a session");
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        storage as Arc<dyn TopicStore>,
        Arc::new(MockProvider::new(reply)),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    (state, session.id)
}

pub(crate) async fn make_state_with_storage(
    provider_chunks: Vec<StreamChunk>,
    storage: Arc<MockStorage>,
) -> (AppState, Uuid) {
    make_state_with_storage_and_root(provider_chunks, storage, None).await
}

pub(crate) async fn make_state_with_storage_and_root<
    S: swage_storage::store::Storage + swage_storage::store::TopicStore + 'static,
>(
    provider_chunks: Vec<StreamChunk>,
    storage: Arc<S>,
    config_root: Option<std::path::PathBuf>,
) -> (AppState, Uuid) {
    make_state_with_provider_and_root(
        Arc::new(MockProvider::new(provider_chunks)),
        storage,
        config_root,
    )
    .await
}

pub(crate) async fn make_state_with_provider_and_root<
    S: swage_storage::store::Storage + swage_storage::store::TopicStore + 'static,
>(
    provider: Arc<dyn LlmProvider>,
    storage: Arc<S>,
    config_root: Option<std::path::PathBuf>,
) -> (AppState, Uuid) {
    // The general scope is the seeded scope every topicless session uses.
    let topic = storage.general_scope().await.expect("create default topic");

    // Create a session.
    let session = storage
        .create_session(new_session(topic.id))
        .await
        .expect("create session");
    let session_id = session.id;

    // Create the default thread for this session.
    ThreadStore::create(
        &*storage,
        NewThread {
            session_id,
            agent_id: "gateway".to_string(),
        },
    )
    .await
    .expect("create default thread");

    let storage_backend = Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>;
    let topic_store = Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>;
    let config = sandboxed_turn_config();
    let tool_dispatcher = crate::tool::ToolDispatcher::allow_all(vec![]);
    let state = match config_root {
        Some(config_root) => AppState::new_with_config_root(
            storage_backend,
            topic_store,
            provider,
            config,
            tool_dispatcher,
            None,
            config_root,
        ),
        None => AppState::for_test(
            storage_backend,
            topic_store,
            provider,
            config,
            tool_dispatcher,
            None,
        ),
    };
    (state, session_id)
}

/// Like `make_state_with_session` but accepts an explicit `ResolvedConfig`.
///
/// Used for tests that need non-default config (e.g. output schema configured).
pub(crate) async fn make_state_with_config(
    provider_chunks: Vec<StreamChunk>,
    config: swage_config::ResolvedConfig,
) -> (AppState, Uuid) {
    let storage = Arc::new(MockStorage::new());
    make_state_with_config_and_storage(provider_chunks, config, storage).await
}

pub(crate) async fn make_state_with_config_and_storage(
    provider_chunks: Vec<StreamChunk>,
    config: swage_config::ResolvedConfig,
    storage: Arc<MockStorage>,
) -> (AppState, Uuid) {
    let topic = storage.general_scope().await.expect("create default topic");

    let session = storage
        .create_session(new_session(topic.id))
        .await
        .expect("create session");
    let session_id = session.id;

    ThreadStore::create(
        &*storage,
        NewThread {
            session_id,
            agent_id: "gateway".to_string(),
        },
    )
    .await
    .expect("create default thread");

    let provider = Arc::new(MockProvider::new(provider_chunks));
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        provider as Arc<dyn LlmProvider>,
        config,
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    (state, session_id)
}

pub(crate) fn codex_turn_config() -> swage_config::ResolvedConfig {
    let mut config = sandboxed_turn_config();
    config.providers.entries.insert(
        "codex".into(),
        swage_config::ProviderEndpointConfig {
            protocol: swage_config::Protocol::Codex,
            ..Default::default()
        },
    );
    config.models.default = "codex".into();
    config.models.entries.insert(
        "codex".into(),
        swage_config::ModelEndpointConfig {
            provider_id: "codex".into(),
            model_id: "fake-codex".into(),
            ..Default::default()
        },
    );
    config
}

/// A relative path from the test's working directory to `directory`, so a
/// relative root is one whose files land in a temporary directory and never
/// in the repository.
pub(crate) fn relative_path_to(directory: &std::path::Path) -> std::path::PathBuf {
    let working_directory = std::env::current_dir().expect("working directory");
    let mut path = std::path::PathBuf::new();
    for _ in working_directory.components().skip(1) {
        path.push("..");
    }
    path.join(directory.strip_prefix("/").expect("absolute directory"))
}

/// Build an AppState with a multi-round provider and an echo tool.
pub(crate) async fn make_state_with_tools(rounds: Vec<Vec<StreamChunk>>) -> (AppState, Uuid) {
    make_state_with_tool_provider(Arc::new(MultiRoundMockProvider::new(rounds))).await
}

pub(crate) async fn make_state_with_tool_provider(
    provider: Arc<dyn LlmProvider>,
) -> (AppState, Uuid) {
    let (state, session_id, _) = make_state_with_tool_provider_and_storage(provider).await;
    (state, session_id)
}

pub(crate) async fn make_state_with_tool_provider_and_storage(
    provider: Arc<dyn LlmProvider>,
) -> (AppState, Uuid, Arc<MockStorage>) {
    let storage = Arc::new(MockStorage::new());

    let topic = storage.general_scope().await.expect("create default topic");

    let session = storage
        .create_session(new_session(topic.id))
        .await
        .expect("create session");
    let session_id = session.id;

    ThreadStore::create(
        &*storage,
        NewThread {
            session_id,
            agent_id: "gateway".to_string(),
        },
    )
    .await
    .expect("create default thread");

    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        provider,
        sandboxed_turn_config(),
        crate::tool::ToolDispatcher::allow_all(vec![
            Arc::new(echo_tool()) as Arc<dyn crate::tool::Tool>
        ]),
        None,
    );
    (state, session_id, storage)
}

pub(crate) async fn make_state_with_capturing_tools(
    rounds: Vec<Vec<StreamChunk>>,
) -> (
    AppState,
    Uuid,
    Arc<std::sync::Mutex<Vec<CompletionRequest>>>,
) {
    let storage = Arc::new(MockStorage::new());

    let topic = storage.general_scope().await.expect("create default topic");

    let session = storage
        .create_session(new_session(topic.id))
        .await
        .expect("create session");
    let session_id = session.id;

    ThreadStore::create(
        &*storage,
        NewThread {
            session_id,
            agent_id: "gateway".to_string(),
        },
    )
    .await
    .expect("create default thread");

    let (provider, captured) = CapturingMultiRoundProvider::new(rounds);

    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(provider) as Arc<dyn LlmProvider>,
        sandboxed_turn_config(),
        crate::tool::ToolDispatcher::allow_all(vec![
            Arc::new(echo_tool()) as Arc<dyn crate::tool::Tool>
        ]),
        None,
    );

    (state, session_id, captured)
}

/// A state registering file tools and `memory_read`, filtered by the chosen
/// allow and deny lists, with the given session metadata and origin. The
/// provider captures its one request.
pub(crate) async fn make_state_offering_memory_read(
    allow: &[&str],
    deny: &[&str],
    session_metadata: Option<serde_json::Value>,
    origin: Option<swage_storage::SessionOrigin>,
) -> (
    AppState,
    Uuid,
    Arc<std::sync::Mutex<Option<CompletionRequest>>>,
) {
    let storage = Arc::new(MockStorage::new());
    let topic = storage.general_scope().await.expect("create default topic");
    let session = storage
        .create_session(NewSession {
            metadata: session_metadata,
            origin: origin.unwrap_or(swage_storage::SessionOrigin::Direct),
            ..new_session(topic.id)
        })
        .await
        .expect("create session");
    let session_id = session.id;
    ThreadStore::create(
        &*storage,
        NewThread {
            session_id,
            agent_id: "gateway".to_string(),
        },
    )
    .await
    .expect("create default thread");

    let (provider, captured) = CapturingProvider::new(vec![
        StreamChunk::Delta {
            content: "noted".into(),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ]);
    let mut config = sandboxed_turn_config();
    config.runtime.tools.permissions.allow = allow.iter().map(|tool| tool.to_string()).collect();
    config.runtime.tools.permissions.deny = deny.iter().map(|tool| tool.to_string()).collect();
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(provider) as Arc<dyn LlmProvider>,
        config,
        crate::tool::ToolDispatcher::allow_all(vec![
            Arc::new(crate::tool::memory::MemoryReadTool) as Arc<dyn crate::tool::Tool>,
            Arc::new(crate::tool::memory::MemorySaveTool),
            Arc::new(crate::tool::memory::MemoryEditTool),
            Arc::new(crate::tool::memory::MemoryDeleteTool),
            Arc::new(crate::tool::file_read::FileReadTool {
                max_output_bytes: 64 * 1024,
            }),
            Arc::new(crate::tool::file_write::FileWriteTool),
            Arc::new(crate::tool::file_edit::FileEditTool),
        ]),
        None,
    );
    (state, session_id, captured)
}

pub(crate) async fn make_state_with_approval_gated_echo(
    rounds: Vec<Vec<StreamChunk>>,
) -> (AppState, Uuid) {
    let (state, session_id, _) = make_state_with_capturing_approval_gated_echo(rounds).await;
    (state, session_id)
}

pub(crate) async fn make_state_with_capturing_approval_gated_echo(
    rounds: Vec<Vec<StreamChunk>>,
) -> (
    AppState,
    Uuid,
    Arc<std::sync::Mutex<Vec<CompletionRequest>>>,
) {
    let (state, session_id, captured) = make_state_with_capturing_tools(rounds).await;
    let mut runtime_config = state.active_config();
    runtime_config.runtime.tools.permissions.require_approval =
        vec![swage_config::model::RequireApprovalEntry::Simple(
            "echo".into(),
        )];
    state.replace_runtime(
        runtime_config,
        state.active_provider(),
        crate::tool::ToolDispatcher::allow_all(vec![
            Arc::new(echo_tool()) as Arc<dyn crate::tool::Tool>
        ]),
    );
    (state, session_id, captured)
}

/// Create a storage with a session + thread and return (storage, session_id).
pub(crate) async fn make_storage_with_session() -> (Arc<MockStorage>, Uuid) {
    make_storage_with_session_metadata(None).await
}

pub(crate) async fn make_storage_with_session_metadata(
    metadata: Option<serde_json::Value>,
) -> (Arc<MockStorage>, Uuid) {
    let storage = Arc::new(MockStorage::new());
    let topic = storage.general_scope().await.expect("topic");
    let session = storage
        .create_session(NewSession {
            metadata,
            ..new_session(topic.id)
        })
        .await
        .expect("session");
    let session_id = session.id;
    ThreadStore::create(
        &*storage,
        NewThread {
            session_id,
            agent_id: "gateway".to_string(),
        },
    )
    .await
    .expect("thread");
    (storage, session_id)
}

/// Register a global agent definition with nothing of its own, so a test can
/// name `agent_id` as a delegation or workflow target: every caller-named
/// agent must be a visible definition.
pub(crate) async fn register_test_agent(
    storage: &dyn swage_storage::store::Storage,
    agent_id: &str,
) {
    storage
        .upsert_agent_definition(swage_storage::NewAgentDefinition {
            light_work: false,
            id: agent_id.into(),
            topic_id: None,
            display_name: agent_id.into(),
            description: String::new(),
            instructions: String::new(),
            model_id: None,
            tool_permissions: None,
            skills: Vec::new(),
            output_schema: None,
            output_max_retries: None,
        })
        .await
        .expect("register the test agent's definition");
}

/// Have the store refuse a question that could not be answered as it is
/// stored: one with nobody registered for its answer, or whose turn is not
/// yet waiting. A person or a program can read it from that moment.
pub(crate) async fn refuse_unanswerable_questions(
    storage: &swage_storage::SqliteStorage,
    state: &AppState,
) {
    let waiters = Arc::clone(&state.approval_channels);
    storage
        .with_conn(move |conn| {
            conn.create_scalar_function(
                "answer_is_waited_for",
                1,
                rusqlite::functions::FunctionFlags::SQLITE_UTF8,
                move |arguments| {
                    let id = arguments.get::<String>(0)?;
                    let id = Uuid::parse_str(&id).expect("a question's id");
                    Ok(waiters.lock().unwrap().contains_key(&id))
                },
            )?;
            conn.execute_batch(
                "CREATE TRIGGER refuse_unanswerable_question
                 BEFORE INSERT ON approval_requests
                 WHEN NOT answer_is_waited_for(NEW.id)
                      OR EXISTS (SELECT 1 FROM turns
                                 WHERE id = json_extract(NEW.owner, '$.turn_id')
                                   AND state <> 'awaiting_approval')
                 BEGIN SELECT RAISE(FAIL, 'nothing waits for this answer yet'); END;",
            )
        })
        .await
        .expect("install the refusal");
}

/// A turn of the session's thread that is under way, for a report to be of.
pub(crate) async fn snapshot_turn(state: &AppState, session_id: Uuid) -> Uuid {
    let thread = &state.storage.list_by_session(session_id).await.unwrap()[0];
    state
        .storage
        .create_turn(NewTurn {
            thread_id: thread.id,
            agent_id: thread.agent_id.clone(),
            state: TurnState::Processing,
            user_input: Some("test request".into()),
            parent_turn_id: None,
        })
        .await
        .unwrap()
        .id
}
