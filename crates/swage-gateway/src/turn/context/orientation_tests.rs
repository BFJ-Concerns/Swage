use std::sync::Arc;

use swage_core::{Role, StreamChunk};
use swage_storage::fixtures::new_session;
use swage_storage::model::NewWorkspaceAttachment;
use swage_storage::store::{
    AgentDefinitionStore, SessionStore, ThreadStore, TopicStore, WorkspaceAttachmentStore,
};
use tokio::sync::{Mutex, mpsc};

use super::*;

use crate::subscription::SubscriptionState;
use crate::test_support::{CapturingMultiRoundProvider, make_state_with_tool_provider_and_storage};
use crate::turn::{
    TrustedWorkspacePath, TrustedWorkspacePolicy, load_trusted_workspace_policy, process_turn,
};

#[tokio::test(flavor = "multi_thread")]
async fn orientation_environment_carries_every_readable_workspace_from_resolved_policy() {
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    let session = storage.create_session(new_session(topic.id)).await.unwrap();
    let folders = tempfile::tempdir().unwrap();
    let at = |name: &str| folders.path().join(name).to_string_lossy().into_owned();
    for (name, trusted, permissions, is_default) in [
        ("source", true, vec!["read", "write"], true),
        ("pack", true, vec!["read"], false),
        ("other", true, vec!["read"], false),
        ("untrusted", false, vec!["read"], false),
        ("write-only", true, vec!["write"], false),
    ] {
        let path = at(name);
        std::fs::create_dir(&path).unwrap();
        let attachment = storage
            .create_workspace_attachment(NewWorkspaceAttachment {
                topic_id: topic.id,
                label: name.into(),
                path,
                permissions: permissions.into_iter().map(str::to_string).collect(),
                is_trusted: trusted,
            })
            .await
            .unwrap();
        if is_default {
            storage
                .set_topic_default_workspace(topic.id, Some(attachment.id))
                .await
                .unwrap();
        }
    }
    let policy = load_trusted_workspace_policy(
        &(storage as Arc<dyn swage_storage::store::Storage>),
        topic.id,
        None,
    )
    .await;
    let tool_root = ResolvedToolRoot {
        path: at("source").into(),
        source: ToolRootSource::AttachedWorkspace,
    };
    let environment = build_session_environment(&topic, &tool_root, &session, &policy);
    let mut actual = environment
        .workspaces
        .iter()
        .map(|workspace| (workspace.path.as_str(), workspace.can_write))
        .collect::<Vec<_>>();
    actual.sort_unstable();
    assert_eq!(
        actual,
        vec![
            (at("other").as_str(), false),
            (at("pack").as_str(), false),
            (at("source").as_str(), true),
        ],
        "an attachment the operator has not trusted is not listed"
    );
    let mut placed_session = session.clone();
    placed_session.metadata = Some(serde_json::json!({ "worker_placement_can_write": false }));
    let placement = ResolvedToolRoot::worker_placement(at("source").into());
    let placed = build_session_environment(&topic, &placement, &placed_session, &policy);
    assert_eq!(
        placed.workspaces,
        vec![swage_context::orientation::ReadableWorkspace {
            path: at("source"),
            can_write: false,
        }],
        "a placed worker must not advertise sibling topic workspaces"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn orientation_environment_includes_subdirectory_placement_with_its_write_grant() {
    let root = tempfile::tempdir().unwrap();
    let parent = root.path().join("repo");
    let placement = parent.join("task");
    std::fs::create_dir_all(&placement).unwrap();
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    let mut session = storage.create_session(new_session(topic.id)).await.unwrap();
    let policy = TrustedWorkspacePolicy {
        read_only_limits: Vec::new(),
        remembered_locations: Vec::new(),
        changes_wait: false,
        attachments: vec![TrustedWorkspacePath {
            path: parent,
            is_trusted: true,
            can_read: true,
            can_write: false,
        }],
        ..Default::default()
    };
    for can_write in [true, false] {
        session.metadata = Some(serde_json::json!({
            "worker_placement_can_write": can_write,
        }));
        let environment = build_session_environment(
            &topic,
            &ResolvedToolRoot::worker_placement(placement.clone()),
            &session,
            &policy,
        );
        assert_eq!(
            environment.workspaces,
            vec![swage_context::orientation::ReadableWorkspace {
                path: placement.display().to_string(),
                can_write,
            }],
            "the placement must inherit parent trust and advertise its own write grant"
        );
    }
}

/// Each turn's opening message carries the time the turn began, to the
/// second, and a later turn sends what the earlier one sent, its time
/// included, unchanged ahead of what it adds: a provider's prompt cache
/// holds the whole of the earlier request.
#[tokio::test]
async fn each_turn_carries_its_time_and_a_later_turn_repeats_the_earlier_request() {
    let reply = vec![
        StreamChunk::Delta {
            content: "done".into(),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ];
    let (provider, captured) = CapturingMultiRoundProvider::new(vec![reply.clone(), reply]);
    let (state, session_id, _) =
        make_state_with_tool_provider_and_storage(Arc::new(provider)).await;
    let mut times = Vec::new();
    for index in 0..2 {
        if index > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
        }
        let before = chrono::Utc::now();
        let (tx, _rx) = mpsc::unbounded_channel();
        process_turn(
            &state,
            session_id,
            None,
            "What time is it?".to_string(),
            tx,
            Arc::new(Mutex::new(SubscriptionState::new(true))),
            None,
        )
        .await
        .unwrap();
        let after = chrono::Utc::now();
        let requests = captured.lock().unwrap();
        let opening = requests.last().unwrap().messages.last().unwrap().clone();
        assert_eq!(opening.role(), Role::User);
        assert_eq!(crate::test_support::said(&opening), "What time is it?");
        let time = crate::test_support::turn_time_of(&opening)
            .unwrap_or_else(|| panic!("the opening message carries no time: {opening:?}"));
        assert!(
            time >= before && time < after + chrono::Duration::seconds(1),
            "{time} must be at or after {before} and less than one second after {after}"
        );
        times.push(time);
    }
    assert!(
        times[1] > times[0],
        "a later turn must refresh the clock: {times:?}"
    );
    let requests = captured.lock().unwrap();
    let sent = |request: &swage_core::CompletionRequest| {
        request
            .messages
            .iter()
            .map(|message| (message.role(), message.content().to_vec()))
            .collect::<Vec<_>>()
    };
    let (first, second) = (sent(&requests[0]), sent(&requests[1]));
    assert_eq!(
        second[..first.len()],
        first[..],
        "the later turn must send the earlier request unchanged ahead of what it adds"
    );
}

#[tokio::test]
async fn ssh_guidance_reaches_the_provider_only_for_sandboxed_commands() {
    use crate::tool::shell::{ShellEnvironment, ShellTool};
    for isolated in [true, false] {
        let (provider, captured) = CapturingMultiRoundProvider::new(vec![vec![
            StreamChunk::Delta {
                content: "done".into(),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ]]);
        let (mut state, session_id, _) =
            make_state_with_tool_provider_and_storage(Arc::new(provider)).await;
        if isolated {
            state = state.with_test_sandbox();
        } else {
            state
                .storage
                .set_session_permission_preset(
                    session_id,
                    swage_protocol::client::permission::PermissionPreset::Unrestricted.into(),
                )
                .await
                .unwrap();
        }
        let shell: Arc<dyn crate::tool::Tool> = Arc::new(ShellTool::new(
            &Default::default(),
            ShellEnvironment::Constructed,
        ));
        state.replace_tool_dispatcher(crate::tool::ToolDispatcher::allow_all([shell]));
        let (tx, _rx) = mpsc::unbounded_channel();
        process_turn(
            &state,
            session_id,
            None,
            "Check the workspace",
            tx,
            Arc::new(Mutex::new(SubscriptionState::new(true))),
            None,
        )
        .await
        .unwrap();
        let requests = captured.lock().unwrap();
        let request = requests.last().unwrap();
        assert!(
            request
                .tool_definitions
                .iter()
                .any(|tool| tool["name"] == "shell")
        );
        let guidance = request.messages.iter().any(|message| {
            message.role() == Role::System
                && message.text_content().contains("## SSH from your commands")
        });
        assert_eq!(guidance, isolated);
    }
}

/// The time a turn began is told in UTC, so what "today" is to the person can
/// only be worked out by an agent that knows their time zone.
#[tokio::test]
async fn an_agent_is_told_the_persons_time_zone_where_it_is_known() {
    for zone in [None, Some("Asia/Tokyo")] {
        let (provider, captured) = CapturingMultiRoundProvider::new(vec![vec![
            StreamChunk::Delta {
                content: "done".into(),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ]]);
        let (state, session_id, _) =
            make_state_with_tool_provider_and_storage(Arc::new(provider)).await;
        if let Some(zone) = zone {
            state.storage.set_person_time_zone(zone).await.unwrap();
        }
        let (tx, _rx) = mpsc::unbounded_channel();
        process_turn(
            &state,
            session_id,
            None,
            "Remind me at five today",
            tx,
            Arc::new(Mutex::new(SubscriptionState::new(true))),
            None,
        )
        .await
        .unwrap();
        let requests = captured.lock().unwrap();
        let told = requests[0]
            .messages
            .iter()
            .filter(|message| message.role() == Role::System)
            .flat_map(|message| {
                message
                    .text_content()
                    .lines()
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            })
            .find(|line| line.contains("time zone"));
        assert_eq!(told.is_some(), zone.is_some(), "{told:?}");
        if let Some(zone) = zone {
            assert!(told.unwrap().contains(zone));
        }
    }
}

/// A turn under a definition that names a tool the installation does not
/// allow tells its agent so, and says nothing of it once the installation
/// allows the tool.
#[tokio::test(flavor = "multi_thread")]
async fn a_turn_tells_its_agent_which_named_tools_it_was_not_given() {
    let reply = || {
        vec![
            StreamChunk::Delta {
                content: "done".into(),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ]
    };
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    storage
        .upsert_agent_definition(swage_storage::NewAgentDefinition {
            light_work: false,
            id: "steward".into(),
            topic_id: None,
            display_name: "Steward".into(),
            description: String::new(),
            instructions: String::new(),
            model_id: None,
            tool_permissions: Some(serde_json::json!({
                "allow": ["topic", "settings"], "deny": [], "bundles": {}
            })),
            skills: vec![],
            output_schema: None,
            output_max_retries: None,
        })
        .await
        .unwrap();
    let session = storage
        .create_session(swage_storage::NewSession {
            agent_id: "steward".into(),
            ..new_session(topic.id)
        })
        .await
        .unwrap();
    ThreadStore::create(
        storage.as_ref(),
        swage_storage::NewThread {
            session_id: session.id,
            agent_id: "steward".into(),
        },
    )
    .await
    .unwrap();
    let (provider, captured) = CapturingMultiRoundProvider::new(vec![reply(), reply()]);
    let mut config = swage_config::ResolvedConfig::default();
    config.runtime.tools.permissions.allow = vec!["topic".into()];
    let state = crate::state::AppState::for_test(
        Arc::clone(&storage) as Arc<dyn swage_storage::Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(provider),
        config,
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    for allowed in [false, true] {
        if allowed {
            let mut config = state.active_config();
            config.runtime.tools.permissions.allow = vec!["*".into()];
            *state.runtime_config.write().unwrap() = config;
        }
        let (tx, _rx) = mpsc::unbounded_channel();
        process_turn(
            &state,
            session.id,
            None,
            "Use the dark theme",
            tx,
            Arc::new(Mutex::new(SubscriptionState::new(true))),
            None,
        )
        .await
        .unwrap();
        let requests = captured.lock().unwrap();
        let request = requests.last().unwrap();
        // Still in the opening once it is allowed, which the turn that finds
        // it so takes back.
        assert!(
            crate::test_support::system_text(request)
                .contains("- `settings`: not granted by the installation's")
        );
        let taken_back = request
            .messages
            .last()
            .unwrap()
            .text_content()
            .contains("Tools your definition names that you were not given");
        assert_eq!(taken_back, allowed);
    }
}
