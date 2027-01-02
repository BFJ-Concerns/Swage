//! Swage gateway — HTTP and WebSocket server for the Swage platform.
//!
//! The gateway is the primary runtime surface of Swage. It exposes a REST API
//! for conversation and topic management, a WebSocket interface for streaming
//! agent turns in real time, and an embedded Svelte SPA served from the same
//! process.
//!
//! ## Modules
//!
//! | Module | Responsibility |
//! |--------|----------------|
//! | [`handlers`] | HTTP route handlers, one module for each resource served |
//! | [`websocket`] | WebSocket upgrade and bidirectional message protocol |
//! | [`turn`] | Agent turn orchestration: provider streaming, tool dispatch, storage |
//! | [`tool`] | Tool dispatch pipeline with permission checks and rate limiting |
//! | [`service`] | Request/response DTOs shared by handlers and the websocket layer |
//! | [`state`] | [`state::AppState`] — shared runtime state cloned into every handler |
//! | [`server`] | Router construction and request-pipeline middleware |
//! | [`lifecycle`] | [`lifecycle::ActivityTracker`] — atomic activity timestamp for presence |
//! | [`shutdown`] | Idle monitor, graceful shutdown, and orphaned turn recovery |
//! | [`context`] | Provider and tool context assembly |
//! | [`assets`] | Embedded frontend SPA served at the fallback route |
//! | [`error`] | [`error::AppError`] — axum-compatible error type |
//!
//! ## Structured Logging
//!
//! The gateway emits structured JSON logs to stderr via `tracing`. Two
//! correlation identifiers propagate through the log stream:
//!
//! - `request_id` — a UUID assigned by [`server::build_router`] middleware to
//!   every inbound HTTP request; returned to clients as `X-Request-Id`.
//! - `turn_id` — the database turn UUID recorded on the tracing span at the
//!   start of each agent turn in [`turn::process_turn`].
//!
//! ## Graceful Shutdown
//!
//! SIGTERM, SIGINT, or a stop or restart asked for over the API ends serving.
//! axum then drains in-flight connections and
//! [`shutdown::shutdown_active_turns`] cancels any remaining agent turns.
//! [`shutdown::recover_orphaned_turns`] runs at startup to mark turns left
//! in `Processing` state by a previous unclean exit as `Interrupted`.

pub mod access_gate;
pub mod agent_questions;
pub mod answer_masking;
pub mod approval_scope;
pub mod assets;
pub mod attachment;
pub mod audit;
pub mod automated_turn;
pub mod background_loop;
pub mod browser;
pub mod capabilities;
pub mod channel_gateway;
pub mod cli;
pub mod completion_record;
pub mod config_change;
pub mod context;
mod conversation_effort;
mod conversation_model;
pub mod data_root_hold;
pub mod device;
pub mod egress;
pub mod error;
pub mod experimentation;
pub mod fetched_ahead;
#[cfg(feature = "test-fixtures")]
pub mod fixtures;
pub mod handlers;
mod heap_future;
pub mod host_sandbox;
mod installed_program;
pub mod knowledge;
pub mod knowledge_mirror;
pub mod launch;
pub mod lifecycle;
pub mod material;
pub mod memory;
pub mod memory_curation;
pub mod model_calls;
pub(crate) mod model_connection;
mod old_servers;
pub mod onboarding;
mod one_at_a_time;
pub mod operator;
pub mod page_token;
mod permission_preset;
pub mod plugin;
pub mod presence;
pub mod programs;
pub(crate) mod prompt_cache;
pub mod provider_credential_exposure;
pub(crate) mod provider_keys;
pub(crate) mod provider_standing;
mod question;
pub mod recent_sessions;
pub mod record_durability;
mod removal;
mod resumption;
pub mod same_origin;
pub mod schedule;
mod scope_config;
pub mod secret;
pub mod security_settings;
pub mod self_restart;
pub mod server;
pub mod service;
pub mod session_archive;
mod session_authority;
mod session_lineage;
pub mod settings;
mod setup;
pub mod shipped_docs;
mod shipped_plugins;
mod shipped_skill_projection;
mod shipped_skills;
pub mod shutdown;
pub mod skill;
mod ssh_agent;
mod stand_in;
pub mod startup;
pub mod state;
pub mod subscription;
pub mod supervision;
pub mod surface;
mod synthetic_id;
pub mod telegram;
pub mod thread_selection;
pub mod tool;
pub mod tool_executor;
pub mod turn;
pub mod turn_graph;
pub mod turn_queue;
pub mod voice;
pub mod websocket;
mod work_behind;
pub mod workflow;
mod workflow_delivery;
pub mod worktree;

/// What tests across the gateway share: the in-memory storage, scripted
/// providers, tools and gateway states of the files beneath
/// `test_support/`, each reached as `crate::test_support::<name>`, and the
/// guards that keep a test's data root and runtime directory its own. A
/// fixture one area's tests alone use lives in that area's `test_support`.
#[cfg(test)]
pub(crate) mod test_support {
    use std::{
        cell::Cell,
        path::{Path, PathBuf},
    };

    use async_trait::async_trait;
    use serde_json::{Value, json};
    use swage_core::ToolError;
    use swage_tool::{context::ToolContext, tool::Tool};

    mod gateway_state;
    mod live_view;
    mod mock_providers;
    mod mock_storage;
    mod mock_tools;
    mod stopped_gateway;
    mod waiting;

    pub(crate) use gateway_state::*;
    pub(crate) use live_view::*;
    pub(crate) use mock_providers::*;
    pub(crate) use mock_storage::*;
    pub(crate) use mock_tools::*;
    pub(crate) type ProcessEnvGuard = crate::fixtures::ProcessEnvGuard<ProcessEnvLock>;
    pub(crate) use stopped_gateway::*;
    pub(crate) use waiting::*;

    /// A workspace session that asks the person before it changes anything.
    pub(crate) const ASKS_BEFORE_CHANGES: swage_protocol::client::permission::PermissionChoice =
        swage_protocol::client::permission::PermissionChoice {
            preset: swage_protocol::client::permission::PermissionPreset::Workspace,
            ask_before_changes: true,
        };

    /// What `message` says, without the time its turn began that a turn's
    /// opening message carries.
    pub(crate) fn said(message: &swage_core::ChatMessage) -> String {
        message
            .content()
            .iter()
            .filter(|part| swage_context::turn_time::turn_time_in(part).is_none())
            .filter_map(|part| match part {
                swage_core::ContentPart::Text { text } => Some(text.as_str()),
                swage_core::ContentPart::ImageUrl { .. } => None,
            })
            .collect()
    }

    /// The system text of `request`, its messages in order.
    pub(crate) fn system_text(request: &swage_core::CompletionRequest) -> String {
        request
            .messages
            .iter()
            .filter(|message| message.role() == swage_core::Role::System)
            .map(swage_core::ChatMessage::text_content)
            .collect::<Vec<_>>()
            .join("\n\n")
    }

    /// The time `message` says its turn began, where it opened a turn.
    pub(crate) fn turn_time_of(
        message: &swage_core::ChatMessage,
    ) -> Option<chrono::DateTime<chrono::Utc>> {
        message
            .content()
            .iter()
            .find_map(swage_context::turn_time::turn_time_in)
    }

    /// Gateway state for tests of storage-backed surfaces with no provider turns.
    pub(crate) fn state(
        storage: std::sync::Arc<swage_storage::SqliteStorage>,
    ) -> crate::state::AppState {
        use swage_storage::{Storage, TopicStore};

        crate::state::AppState::for_test(
            std::sync::Arc::clone(&storage) as std::sync::Arc<dyn Storage>,
            storage as std::sync::Arc<dyn TopicStore>,
            std::sync::Arc::new(MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
        )
    }

    /// Give catalogue models provider entries when an in-process mock serves them.
    pub(crate) fn with_mock_provider_entries(
        mut config: swage_config::ResolvedConfig,
    ) -> swage_config::ResolvedConfig {
        for model in config.models.entries.values() {
            config
                .providers
                .entries
                .entry(model.provider_id.clone())
                .or_insert_with(|| swage_config::ProviderEndpointConfig {
                    protocol: swage_config::Protocol::OpenAi,
                    base_url: Some("http://mock-provider.invalid/v1".into()),
                    ..Default::default()
                });
        }
        serve_listed_values_set_on_rows(&mut config);
        config
    }

    /// Save what a test set as each row's listed values as its provider's
    /// listing, and serve the catalogue again, so the values survive the
    /// serving every configuration overlay does.
    pub(crate) fn serve_listed_values_set_on_rows(config: &mut swage_config::ResolvedConfig) {
        let mut rows: Vec<_> = config
            .models
            .every_row()
            .filter(|(_, row)| !row.listed.is_empty() || row.missing_from_listing)
            .map(|(_, row)| row.clone())
            .collect();
        rows.sort_by(|a, b| (&a.provider_id, &a.model_id).cmp(&(&b.provider_id, &b.model_id)));
        for row in rows {
            let Some(provider) = config.providers.entries.get(&row.provider_id) else {
                continue;
            };
            let mut listed: Vec<_> = config
                .models
                .listings
                .for_provider(&row.provider_id, provider)
                .map(|listing| {
                    listing
                        .models
                        .iter()
                        .filter(|(_, model)| !model.missing)
                        .map(|(id, model)| (id.clone(), model.listed.clone()))
                        .collect()
                })
                .unwrap_or_default();
            listed.retain(|(id, _)| id != &row.model_id);
            listed.push((row.model_id.clone(), row.listed.clone()));
            config
                .models
                .listings
                .follow(&row.provider_id, provider, listed.clone());
            if row.missing_from_listing {
                listed.retain(|(id, _)| id != &row.model_id);
                config
                    .models
                    .listings
                    .follow(&row.provider_id, provider, listed);
            }
        }
        config.models.serve(&config.providers);
    }

    static SWAGE_HOME_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    static XDG_RUNTIME_DIR_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Minimal named tool for tests that exercise dispatcher selection only.
    pub(crate) struct NamedTool {
        name: &'static str,
        result: NamedToolResult,
    }

    enum NamedToolResult {
        Sentinel,
        EchoArguments,
    }

    impl NamedTool {
        pub(crate) fn new(name: &'static str) -> Self {
            Self {
                name,
                result: NamedToolResult::Sentinel,
            }
        }

        pub(crate) fn echoing(name: &'static str) -> Self {
            Self {
                name,
                result: NamedToolResult::EchoArguments,
            }
        }
    }

    #[async_trait]
    impl Tool for NamedTool {
        fn name(&self) -> &str {
            self.name
        }

        fn description(&self) -> &str {
            "Test tool"
        }

        fn effect(&self, _params: &Value) -> swage_tool::session_policy::CallEffect {
            match self.name {
                "shell" => swage_tool::session_policy::CallEffect::Run,
                _ => swage_tool::session_policy::CallEffect::Act,
            }
        }

        fn parameters(&self) -> Value {
            json!({ "type": "object" })
        }

        async fn execute(
            &self,
            arguments: Value,
            _ctx: &dyn ToolContext,
        ) -> Result<Value, ToolError> {
            Ok(match self.result {
                NamedToolResult::Sentinel => json!({ "unexpected": "execution" }),
                NamedToolResult::EchoArguments => arguments,
            })
        }
    }

    thread_local! {
        // A std mutex guard cannot move to another thread. Check before
        // blocking so a second hold here cannot wait on itself.
        static ENV_HELD: Cell<bool> = const { Cell::new(false) };
        static HOME_HELD: Cell<bool> = const { Cell::new(false) };
    }

    // Keep the async guard on the acquiring thread, just like the home
    // guard, so its thread-local marker always describes the current hold.
    pub(crate) struct ProcessEnvLock {
        _guard: tokio::sync::MutexGuard<'static, ()>,
        _thread_bound: std::marker::PhantomData<std::rc::Rc<()>>,
    }

    impl Drop for ProcessEnvLock {
        fn drop(&mut self) {
            ENV_HELD.set(false);
        }
    }

    impl ProcessEnvGuard {
        /// Take SwageHomeGuard first if the test needs both.
        pub(crate) async fn lock() -> Self {
            static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
            assert!(!ENV_HELD.get(), "this thread already holds ProcessEnvGuard");
            let guard = LOCK.lock().await;
            ENV_HELD.set(true);
            Self::holding(ProcessEnvLock {
                _guard: guard,
                _thread_bound: std::marker::PhantomData,
            })
        }
    }

    /// Serialises tests that mutate `SWAGE_HOME`, which is process-wide state.
    ///
    /// Tests that also take [`ProcessEnvGuard::lock`] (including
    /// `secret::tests::with_secret_env`) must acquire `SwageHomeGuard` first so
    /// concurrent tests cannot deadlock on opposite lock orders.
    pub(crate) struct SwageHomeGuard {
        _env: crate::fixtures::ProcessEnvGuard,
        temp_dir: Option<tempfile::TempDir>,
        root: PathBuf,
    }

    impl SwageHomeGuard {
        pub(crate) fn new() -> Self {
            let temp_dir = tempfile::TempDir::new().expect("temporary swage home");
            let mut guard = Self::set_to(temp_dir.path());
            guard.temp_dir = Some(temp_dir);
            guard
        }

        pub(crate) fn set_to(path: impl AsRef<Path>) -> Self {
            assert!(!HOME_HELD.get(), "this thread already holds SwageHomeGuard");
            assert!(
                !ENV_HELD.get(),
                "acquire SwageHomeGuard before ProcessEnvGuard (including with_secret_env)"
            );
            let lock = SWAGE_HOME_LOCK
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let mut env = crate::fixtures::ProcessEnvGuard::holding(lock);
            let root = path.as_ref().to_path_buf();
            env.set_swage_home(&root);
            HOME_HELD.set(true);
            Self {
                _env: env,
                temp_dir: None,
                root,
            }
        }

        pub(crate) fn isolate() -> Self {
            Self::new()
        }

        pub(crate) fn path(&self) -> &Path {
            &self.root
        }
    }

    impl Drop for SwageHomeGuard {
        fn drop(&mut self) {
            HOME_HELD.set(false);
        }
    }

    /// Serialises tests that mutate `XDG_RUNTIME_DIR`, which controls runtime
    /// gateway metadata discovery.
    pub(crate) struct XdgRuntimeDirGuard {
        _env: crate::fixtures::ProcessEnvGuard,
        temp_dir: tempfile::TempDir,
    }

    impl XdgRuntimeDirGuard {
        pub(crate) fn new() -> Self {
            let lock = XDG_RUNTIME_DIR_LOCK
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let temp_dir = tempfile::TempDir::new().expect("temporary runtime dir");
            let mut env = crate::fixtures::ProcessEnvGuard::holding(lock);
            env.set_var("XDG_RUNTIME_DIR", temp_dir.path());
            Self {
                _env: env,
                temp_dir,
            }
        }

        pub(crate) fn path(&self) -> &Path {
            self.temp_dir.path()
        }
    }

    #[cfg(test)]
    mod tests {
        use std::{
            process::{Command, Stdio},
            thread,
            time::{Duration, Instant},
        };

        use super::{SwageHomeGuard, XdgRuntimeDirGuard};

        const CHILD_TIMEOUT: Duration = super::HANG_BOUND;

        #[tokio::test]
        #[ignore = "run in an isolated child process by environment_guard_order"]
        #[should_panic(expected = "acquire SwageHomeGuard before ProcessEnvGuard")]
        async fn secret_before_home_is_refused() {
            // With the home occupied, checking only after taking the
            // lock would deadlock. The parent bounds the child process.
            let _secret = crate::secret::tests::with_secret_env().await;
            thread::scope(|scope| {
                let (ready, held) = std::sync::mpsc::channel();
                let (_release, wait) = std::sync::mpsc::channel::<()>();
                scope.spawn(move || {
                    let _home = SwageHomeGuard::new();
                    ready.send(()).unwrap();
                    let _ = wait.recv();
                });
                held.recv().unwrap();
                let _home = SwageHomeGuard::new();
            });
        }

        #[test]
        fn environment_guard_order() {
            for child_test in [
                "test_support::tests::secret_before_home_is_refused",
                "test_support::tests::nested_home_child",
                "test_support::tests::home_then_runtime_child",
                "test_support::tests::runtime_then_home_child",
            ] {
                let mut child = Command::new(
                    std::env::current_exe().expect("current test executable should resolve"),
                )
                .args(["--exact", child_test, "--ignored", "--nocapture"])
                .env_remove("SWAGE_HOME")
                .env_remove("XDG_RUNTIME_DIR")
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("isolated guard regression child should start");

                let deadline = Instant::now() + CHILD_TIMEOUT;
                let status = loop {
                    if let Some(status) = child
                        .try_wait()
                        .expect("isolated guard regression child should be inspectable")
                    {
                        break status;
                    }
                    if Instant::now() >= deadline {
                        child
                            .kill()
                            .expect("deadlocked guard child should be killable");
                        let output = child
                            .wait_with_output()
                            .expect("killed guard child output should be readable");
                        panic!(
                            "{child_test} deadlocked while acquiring independent environment guards; stdout:\n{}\nstderr:\n{}",
                            String::from_utf8_lossy(&output.stdout),
                            String::from_utf8_lossy(&output.stderr),
                        );
                    }
                    thread::sleep(Duration::from_millis(10));
                };
                let output = child
                    .wait_with_output()
                    .expect("guard child output should be readable");
                assert!(
                    status.success(),
                    "{child_test} failed; stdout:\n{}\nstderr:\n{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr),
                );
                assert!(
                    String::from_utf8_lossy(&output.stdout).contains("1 passed; 0 failed"),
                    "{child_test} did not report exactly one passing child test; stdout:\n{}\nstderr:\n{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr),
                );
            }
        }

        #[test]
        #[ignore = "run in an isolated child process by environment_guard_order"]
        fn nested_home_child() {
            let home = SwageHomeGuard::new();
            let error = std::panic::catch_unwind(|| {
                let _nested = SwageHomeGuard::set_to(home.path());
            })
            .expect_err("a nested hold must fail");
            assert_eq!(
                error.downcast_ref::<&str>(),
                Some(&"this thread already holds SwageHomeGuard")
            );
            assert_eq!(
                std::env::var_os("SWAGE_HOME").as_deref(),
                Some(home.path().as_os_str())
            );
            drop(home);
            assert!(std::env::var_os("SWAGE_HOME").is_none());
            let _again = SwageHomeGuard::new();
        }

        #[test]
        #[ignore = "run in an isolated child process by environment_guard_order"]
        fn home_then_runtime_child() {
            let home = SwageHomeGuard::new();
            assert_eq!(
                std::env::var_os("SWAGE_HOME").as_deref(),
                Some(home.path().as_os_str())
            );
            let runtime = XdgRuntimeDirGuard::new();
            assert_eq!(
                std::env::var_os("XDG_RUNTIME_DIR").as_deref(),
                Some(runtime.path().as_os_str())
            );
            drop(runtime);
            drop(home);
            assert!(std::env::var_os("SWAGE_HOME").is_none());
            assert!(std::env::var_os("XDG_RUNTIME_DIR").is_none());
        }

        #[test]
        #[ignore = "run in an isolated child process by environment_guard_order"]
        fn runtime_then_home_child() {
            let runtime = XdgRuntimeDirGuard::new();
            assert_eq!(
                std::env::var_os("XDG_RUNTIME_DIR").as_deref(),
                Some(runtime.path().as_os_str())
            );
            let home = SwageHomeGuard::new();
            assert_eq!(
                std::env::var_os("SWAGE_HOME").as_deref(),
                Some(home.path().as_os_str())
            );
            drop(home);
            drop(runtime);
            assert!(std::env::var_os("SWAGE_HOME").is_none());
            assert!(std::env::var_os("XDG_RUNTIME_DIR").is_none());
        }
    }
}

pub mod git_credential;
pub mod git_signer;
pub mod login;
