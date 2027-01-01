//! A process a plugin keeps for a conversation, once what it may reach has
//! changed: the person's word holds from when it is given, or from the
//! conversation's next turn, whether or not the plugin is called again.

use std::sync::Arc;

use axum::extract::State;
use swage_agent::delegation::DelegationHandler as _;
use swage_core::{DelegateCompletionMode, StreamChunk};
use swage_plugin::{
    HostCallFailure, InvocationContext, PlainLauncher, PluginError, PluginHost, ProcessLauncher,
    ProcessSpec,
};
use swage_protocol::client::permission::{PermissionPreset, SwitchPermissionPresetRequest};
use swage_protocol::client::question::{
    LocationAccess, QuestionSubject, RememberedAnswer, RememberedFor,
};
use swage_protocol::client::security_settings::SettingsScope;
use swage_protocol::client::topic::CreateWorkspaceAttachmentRequest;
use swage_storage::store::{
    ApprovalStore, AuditStore, SessionStore, ThreadStore, TopicStore, TurnStore,
};
use swage_storage::{NewThread, NewTurn, SqliteStorage, Storage, TurnState};
use uuid::Uuid;

use super::process_tests::write_package;
use crate::config_change::{ConfigChangeCaller, RouteCaller};
use crate::state::AppState;
use crate::test_support::ASKS_BEFORE_CHANGES;
use crate::tool::ToolDispatcher;

/// Starts a process as it is, under a boundary of its own name. A test's
/// turns run without the real sandbox, and place theirs under none.
struct StandInBoundary;

impl ProcessLauncher for StandInBoundary {
    fn command(
        &self,
        spec: &ProcessSpec,
        socket: &std::path::Path,
        egress: Option<&std::path::Path>,
    ) -> Result<tokio::process::Command, PluginError> {
        PlainLauncher.command(spec, socket, egress)
    }

    fn boundary(&self) -> String {
        "an earlier turn's".into()
    }
}

/// The plugin here asks nothing of its host.
struct NoHost;

#[async_trait::async_trait]
impl PluginHost for NoHost {
    async fn call_tool(
        &self,
        name: &str,
        _: serde_json::Value,
    ) -> Result<serde_json::Value, HostCallFailure> {
        unreachable!("the counter calls no tool, and asked for '{name}'")
    }

    fn log(&self, _: &str) {}
}

struct Kept {
    state: AppState,
    storage: Arc<SqliteStorage>,
    root: tempfile::TempDir,
    _home: crate::test_support::SwageHomeGuard,
}

impl Kept {
    async fn new() -> Self {
        let home = crate::test_support::SwageHomeGuard::isolate();
        let root = tempfile::tempdir().unwrap();
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let state = AppState::new_with_config_root(
            Arc::clone(&storage) as Arc<dyn Storage>,
            Arc::clone(&storage) as Arc<dyn TopicStore>,
            Arc::new(crate::test_support::MockProvider::new(vec![
                StreamChunk::Delta {
                    content: "Done.".into(),
                },
                StreamChunk::Done {
                    finish_reason: None,
                },
            ])),
            crate::fixtures::sandboxed_config_with_approvals(vec![]),
            ToolDispatcher::allow_all(Vec::new()),
            None,
            root.path().to_path_buf(),
        );
        let source = root.path().join("src");
        write_package(&source);
        state.plugins.install(&source, &[], None).await.unwrap();
        Self {
            state,
            storage,
            root,
            _home: home,
        }
    }

    async fn general(&self) -> Uuid {
        self.storage.general_scope().await.unwrap().id
    }

    /// A conversation of `topic` with a process kept for it, started under
    /// limits no turn here has.
    async fn conversation(&self, topic: Uuid) -> Uuid {
        let session = self
            .storage
            .create_session(swage_storage::fixtures::new_session(topic))
            .await
            .unwrap();
        ThreadStore::create(
            &*self.storage,
            NewThread {
                session_id: session.id,
                agent_id: session.agent_id,
            },
        )
        .await
        .unwrap();
        self.calls(session.id, &StandInBoundary).await;
        session.id
    }

    /// Have the plugin called from a turn that places processes with
    /// `launcher`.
    async fn calls(&self, session: Uuid, launcher: &dyn ProcessLauncher) {
        let context = InvocationContext {
            session_id: session.to_string(),
            agent_id: "agent-a".into(),
            call_id: Some("call-count".into()),
            working_directory: self.root.path().display().to_string(),
            conversation_position: None,
            reply_request: None,
        };
        self.state
            .plugins
            .process_plugins()
            .pop()
            .unwrap()
            .invoke_tool(
                "count",
                &serde_json::json!({}),
                &context,
                Arc::new(NoHost),
                launcher,
            )
            .await
            .expect("the plugin serves");
        assert!(self.serves(session));
    }

    fn serves(&self, session: Uuid) -> bool {
        self.state
            .plugins
            .summary("counter")
            .unwrap()
            .sessions
            .contains(&session.to_string())
    }

    /// Wait for the process kept for `session` to go, and for the record to
    /// say that what it might reach had changed.
    async fn goes(&self, session: Uuid) {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let events = self
                    .storage
                    .list_audit_events_by_session(session)
                    .await
                    .unwrap();
                if !self.serves(session)
                    && events.iter().any(|event| {
                        event.event_kind == "plugin_process_stopped"
                            && event.metadata["reason"] == "boundary_changed"
                    })
                {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the process is stopped and the record says why");
    }

    /// The person sends `session` a message.
    async fn sends(&self, session: Uuid) {
        crate::handlers::turns::submit_turn(
            State(self.state.clone()),
            RouteCaller::default(),
            crate::error::Json(
                serde_json::from_value(serde_json::json!({
                    "conversation_id": session, "thread_id": null, "message": "Hello.",
                }))
                .unwrap(),
            ),
        )
        .await
        .map(drop)
        .expect("the message is taken");
    }

    async fn remembers_and_forgets(&self, subject: QuestionSubject, remembered_for: RememberedFor) {
        let answer = self
            .storage
            .remember_answer(
                RememberedAnswer {
                    subject,
                    remembered_for,
                    leaves_out: Vec::new(),
                },
                None,
            )
            .await
            .unwrap();
        crate::question::forget_remembered_answer(
            State(self.state.clone()),
            RouteCaller::default(),
            axum::extract::Path(answer.id),
        )
        .await
        .map(drop)
        .expect("forgotten");
    }

    async fn save(&self, scope: SettingsScope, overrides: serde_json::Value) {
        crate::security_settings::save_security_settings(
            &self.state,
            scope,
            serde_json::from_value(overrides).unwrap(),
            ConfigChangeCaller::OPERATOR_HTTP,
        )
        .await
        .map(drop)
        .expect("saved");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_saved_limit_stops_the_processes_it_covers() {
    let on = Kept::new().await;
    let general = on.general().await;
    let other = on
        .state
        .topic_store
        .create(swage_storage::NewTopic {
            name: "Other".into(),
            slug: "other".into(),
        })
        .await
        .unwrap()
        .id;
    let covered = on.conversation(general).await;
    let elsewhere = on.conversation(other).await;

    on.save(
        SettingsScope::Topic { topic_id: general },
        serde_json::json!({ "require_approval": [] }),
    )
    .await;
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(on.serves(covered), "no limit of the process's own changed");

    on.save(
        SettingsScope::Topic { topic_id: general },
        serde_json::json!({ "sandbox_network": "none" }),
    )
    .await;
    on.goes(covered).await;
    assert!(on.serves(elsewhere), "another topic's stays");
}

/// A turn keeps the limits it started under, and so do its processes until
/// it ends. Nothing has to call the plugin for them to go then.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_limit_saved_during_a_turn_stops_its_processes_when_it_ends() {
    let on = Kept::new().await;
    let session = on.conversation(on.general().await).await;
    on.state
        .occupy_session(session, tokio_util::sync::CancellationToken::new())
        .await;

    on.save(
        SettingsScope::Install,
        serde_json::json!({ "sandbox_network": "none" }),
    )
    .await;
    super::process::stop_outdated(&on.state).await;
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(on.serves(session), "the turn is still running");

    on.state.vacate_session(session).await;
    super::process::stop_outdated(&on.state).await;
    on.goes(session).await;
}

/// The turn never calls the plugin.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_turn_stops_a_process_kept_under_other_limits_as_it_starts() {
    let on = Kept::new().await;
    let session = on.conversation(on.general().await).await;

    on.sends(session).await;

    on.goes(session).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_switched_preset_stops_the_conversations_processes() {
    let on = Kept::new().await;
    let general = on.general().await;
    let session = on.conversation(general).await;
    let other = on.conversation(general).await;

    crate::permission_preset::switch(
        &on.state,
        &crate::config_change::RouteCaller::PERSON,
        session,
        SwitchPermissionPresetRequest {
            preset: PermissionPreset::Workspace,
            ask_before_changes: Some(true),
        },
    )
    .await
    .map(drop)
    .expect("switched");

    on.goes(session).await;
    assert!(on.serves(other), "another conversation's stays");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_forgotten_folder_stops_the_processes_that_could_reach_it() {
    let on = Kept::new().await;
    let session = on.conversation(on.general().await).await;
    on.remembers_and_forgets(
        QuestionSubject::Location {
            path: on.root.path().display().to_string(),
            access: LocationAccess::Write,
        },
        RememberedFor::Session {
            session_id: session,
        },
    )
    .await;
    on.goes(session).await;
}

/// Leave to run without the sandbox, once forgotten, is gone for a process
/// that was started under it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn forgotten_leave_to_run_unsandboxed_stops_the_processes_it_covers() {
    let on = Kept::new().await;
    let general = on.general().await;
    let session = on.conversation(general).await;
    let other = on.conversation(general).await;
    on.remembers_and_forgets(
        QuestionSubject::Unsandboxed,
        RememberedFor::Session {
            session_id: session,
        },
    )
    .await;
    on.goes(session).await;
    assert!(on.serves(other), "another conversation's stays");

    on.remembers_and_forgets(QuestionSubject::Unsandboxed, RememberedFor::Everywhere)
        .await;
    on.goes(other).await;
}

/// A turn whose sandbox cannot start never gets as far as placing a process,
/// and leaves none running from an earlier turn.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_turn_that_may_not_run_stops_its_conversations_processes() {
    let on = Kept::new().await;
    let session = on.conversation(on.general().await).await;
    on.storage
        .set_session_permission_preset(session, ASKS_BEFORE_CHANGES)
        .await
        .unwrap();
    on.state.fail_next_dispatcher_builds(1);
    on.sends(session).await;
    on.goes(session).await;
}

/// The same holds of a helper, whose turn its starter's agent begins.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_helpers_turn_that_may_not_run_stops_its_processes() {
    let on = Kept::new().await;
    let general = on.general().await;
    let starter = on.conversation(general).await;
    let thread = on.storage.list_by_session(starter).await.unwrap()[0].id;
    let turn = on
        .storage
        .create_turn(NewTurn {
            thread_id: thread,
            agent_id: "gateway".into(),
            state: TurnState::Processing,
            user_input: None,
            parent_turn_id: None,
        })
        .await
        .unwrap()
        .id;
    crate::test_support::register_test_agent(on.storage.as_ref(), "helper").await;
    let handler = crate::turn::GatewayDelegationHandler::unlimited_for_tests(on.state.clone());
    let delegate = |call: &'static str| {
        handler.handle_delegation(
            "helper",
            "see to it",
            None,
            None,
            None,
            None,
            None,
            Some("kept"),
            Default::default(),
            call,
            None,
            "gateway",
            turn,
            general,
            tokio_util::sync::CancellationToken::new(),
            DelegateCompletionMode::Wait,
            false,
        )
    };
    delegate("first").await.expect("the helper answers");
    let helper = on
        .storage
        .list_sessions_by_agent_id("helper")
        .await
        .unwrap()[0]
        .id;
    on.calls(helper, &StandInBoundary).await;

    on.state.fail_next_dispatcher_builds(1);
    assert!(delegate("second").await.is_err());
    on.goes(helper).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_detached_workspace_stops_the_processes_that_could_reach_it() {
    let on = Kept::new().await;
    let general = on.general().await;
    let service = crate::service::WorkspaceAttachmentService::from_state(on.state.clone());
    let folder = on.root.path().join("project");
    std::fs::create_dir(&folder).unwrap();
    let attached = service
        .attach_workspace(
            general,
            CreateWorkspaceAttachmentRequest {
                path: folder.display().to_string(),
                label: None,
                set_as_default: false,
                active_session_id: None,
                permissions: vec![],
            },
        )
        .await
        .expect("attached");
    let session = on.conversation(general).await;

    service
        .detach_workspace(general, attached.id)
        .await
        .map(drop)
        .expect("detached");

    on.goes(session).await;
}
