use std::sync::Arc;

use swage_context::element::ContextElement;
use swage_core::{DispatchContextComposition, StreamChunk};
use swage_protocol::client::question::{QuestionPlace, RememberedAnswer, RememberedFor};
use swage_protocol::client::websocket::ServerEvent;
use swage_storage::fixtures::new_session;
use swage_storage::model::{NewSession, NewWorkspaceAttachment, TurnState};
use swage_storage::store::{
    SessionStore, ThreadStore, TopicStore, TurnStore, WorkspaceAttachmentStore,
};
use swage_tool::session_policy::TurnAttendance;
use tokio::sync::{Mutex, mpsc};

use super::*;

use crate::subscription::SubscriptionState;
use crate::test_support::{MockStorage, make_state_with_storage_and_root, relative_path_to};
use crate::turn::test_support::location_question;
use crate::turn::{
    TrustedWorkspacePath, WorkspacePermissionSummary, build_session_environment,
    process_turn_with_composition,
};

#[tokio::test]
async fn unattended_turn_rejects_a_relative_managed_scratch_root() {
    swage_agent::AgentConfig::new("agent")
        .with_workspace("relative", vec![])
        .validate()
        .expect("generic agent validation must leave execution-root policy to the turn owner");

    let storage = Arc::new(MockStorage::new());
    let (state, session_id) = make_state_with_storage_and_root(
        vec![],
        Arc::clone(&storage),
        Some(std::path::PathBuf::from(".")),
    )
    .await;

    let error = process_turn_with_composition(
        &state,
        session_id,
        None,
        "message".to_string(),
        Some(crate::turn_queue::TurnEventReader::new(
            mpsc::unbounded_channel().0,
            Arc::new(Mutex::new(SubscriptionState::new(true))),
        )),
        None,
        None,
        None,
        crate::turn::TurnAuthority::New(None),
        TurnAttendance::Unattended,
        DispatchContextComposition::default(),
        None,
    )
    .await
    .expect_err("an unattended relative scratch root must not inherit the launch directory");

    assert!(
        error
            .to_string()
            .contains("attach a workspace or configure an absolute managed scratch root"),
        "the refusal must explain how to establish a deliberate root: {error}"
    );
    let thread = storage
        .list_by_session(session_id)
        .await
        .expect("thread")
        .remove(0);
    let turns = storage
        .list_turns_by_thread(thread.id)
        .await
        .expect("turns");
    assert_eq!(turns[0].state, TurnState::Failed);
    assert!(
        !state.session_is_occupied(session_id).await,
        "the rejected turn must release its active-turn guard"
    );
}

#[tokio::test]
async fn unattended_turn_accepts_an_active_workspace_when_scratch_root_is_relative() {
    let storage = Arc::new(MockStorage::new());
    let data_root = tempfile::tempdir().expect("data root");
    let relative_root = relative_path_to(data_root.path());
    assert!(relative_root.is_relative());
    let (state, session_id) = make_state_with_storage_and_root(
        vec![
            StreamChunk::Delta {
                content: "configured root".into(),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
        Arc::clone(&storage),
        Some(relative_root),
    )
    .await;
    let workspace = tempfile::tempdir().expect("workspace root");
    let workspace_root = workspace.path().canonicalize().expect("resolve workspace");
    let session = storage
        .get_session(session_id)
        .await
        .expect("session lookup")
        .expect("session");
    let attachment = storage
        .create_workspace_attachment(NewWorkspaceAttachment {
            topic_id: session.topic_id,
            label: "configured workspace".into(),
            path: workspace_root.to_string_lossy().into_owned(),
            permissions: vec!["read".into(), "write".into()],
            is_trusted: true,
        })
        .await
        .expect("workspace attachment");
    storage
        .set_session_active_workspace(session_id, Some(attachment.id))
        .await
        .expect("select workspace attachment");

    let (events, mut received) = mpsc::unbounded_channel();
    process_turn_with_composition(
        &state,
        session_id,
        None,
        "message".to_string(),
        Some(crate::turn_queue::TurnEventReader::new(
            events,
            Arc::new(Mutex::new(SubscriptionState::new(true))),
        )),
        None,
        None,
        None,
        crate::turn::TurnAuthority::New(None),
        TurnAttendance::Unattended,
        DispatchContextComposition::default(),
        None,
    )
    .await
    .expect("an active workspace is a deliberate unattended tool root");
    let effective_root = std::iter::from_fn(|| received.try_recv().ok())
        .find_map(|event| match event {
            ServerEvent::ContextAssembled { report, .. } => {
                report.tool_scope.map(|scope| scope.effective_root)
            }
            _ => None,
        })
        .expect("the unattended turn reports a tool root");
    assert_eq!(effective_root, workspace_root);
}

#[test]
fn only_a_location_allowed_for_writing_joins_the_allowed_paths() {
    let place = QuestionPlace {
        session_id: Uuid::new_v4(),
        topic_id: None,
        ..Default::default()
    };
    let remembered_for = RememberedFor::Session {
        session_id: place.session_id,
    };
    let readable = std::path::Path::new("/srv/readable");
    let writable = std::path::Path::new("/srv/writable");
    let answers = crate::question::SessionAnswers::applying_now(
        [
            RememberedAnswer {
                subject: location_question(readable, LocationAccess::Read),
                remembered_for: remembered_for.clone(),
                leaves_out: Vec::new(),
            },
            RememberedAnswer {
                subject: location_question(writable, LocationAccess::Write),
                remembered_for,
                leaves_out: Vec::new(),
            },
        ],
        &place,
        swage_protocol::client::question::AskingWork::Unread,
    );

    let mut allowed_paths = Vec::new();
    append_remembered_write_locations(&mut allowed_paths, &answers, None);

    assert_eq!(
        allowed_paths,
        vec![writable.to_path_buf()],
        "an allowed path grants writing, so a location allowed for reading stays outside"
    );
    assert!(answers.cover(&location_question(readable, LocationAccess::Read)));
    assert!(!answers.cover(&location_question(readable, LocationAccess::Write)));
}

#[test]
fn agent_workspace_uses_active_workspace_and_attachment_grants() {
    let temp_dir = tempfile::tempdir().unwrap();
    let active_workspace = temp_dir.path().join("active");
    let attachment_workspace = temp_dir.path().join("attachment");
    std::fs::create_dir_all(&active_workspace).unwrap();
    std::fs::create_dir_all(&attachment_workspace).unwrap();

    let policy = TrustedWorkspacePolicy {
        missing: Vec::new(),
        read_only_limits: Vec::new(),
        remembered_locations: Vec::new(),
        changes_wait: false,
        permissions: WorkspacePermissionSummary {
            has_read: true,
            has_write: true,
        },
        active_workspace: Some(TrustedWorkspacePath {
            path: active_workspace.clone(),
            is_trusted: true,
            can_read: true,
            can_write: true,
        }),
        attachments: vec![TrustedWorkspacePath {
            path: attachment_workspace.clone(),
            is_trusted: true,
            can_read: true,
            can_write: false,
        }],
    };

    let (workspace_root, allowed_paths) = agent_workspace_from_policy(
        std::path::Path::new(".swage"),
        &policy,
        &ScopeLocation::General,
        Uuid::new_v4(),
    );

    assert_eq!(workspace_root, active_workspace);
    assert_eq!(allowed_paths, vec![active_workspace, attachment_workspace]);
}

#[tokio::test(flavor = "multi_thread")]
async fn unattached_session_environment_identifies_resolved_scratch_root() {
    let root = tempfile::tempdir().expect("root");
    let storage = swage_storage::SqliteStorage::in_memory().expect("storage");
    let topic = storage.general_scope().await.expect("general scope");
    let session = storage
        .create_session(new_session(topic.id))
        .await
        .expect("session");
    let policy = TrustedWorkspacePolicy::default();
    let (tool_root, _) =
        resolve_agent_tool_root_from_policy(root.path(), &policy, &topic.location(), session.id);

    let environment = build_session_environment(&topic, &tool_root, &session, &policy);
    assert_eq!(
        environment.tool_root,
        swage_context::orientation::ToolRoot::ManagedScratch(tool_root.path.display().to_string())
    );
    assert_eq!(tool_root.source, ToolRootSource::ManagedScratch);
    assert_eq!(
        tool_root.path,
        managed_scratch_workspace(root.path(), &topic.location(), session.id)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn placed_worker_orientation_keeps_its_working_directory() {
    let root = tempfile::tempdir().expect("root");
    let placed = root.path().join("placed-worker");
    std::fs::create_dir_all(&placed).expect("placed directory");
    let storage = swage_storage::SqliteStorage::in_memory().expect("storage");
    let topic = storage.general_scope().await.expect("general scope");
    let session = storage
        .create_session(NewSession {
            metadata: Some(serde_json::json!({
                "worker_placement_cwd": placed.display().to_string(),
            })),
            ..new_session(topic.id)
        })
        .await
        .expect("placed worker");
    let policy = TrustedWorkspacePolicy::default();
    let (tool_root, _) = resolve_turn_tool_root(
        root.path(),
        &policy,
        &topic.location(),
        &session,
        worker_placement_path(session.metadata.as_ref()),
    );
    let environment = build_session_environment(&topic, &tool_root, &session, &policy);
    let text = swage_context::orientation::OrientationElement::new(
        environment,
        vec![],
        std::collections::BTreeSet::new(),
        std::collections::BTreeMap::new(),
    )
    .content()[0]
        .text_content();
    assert!(text.contains(&format!("Working directory: {}", placed.display())));
    assert!(!text.contains("No workspace is attached"));
    assert_eq!(tool_root.source, ToolRootSource::WorkerPlacement);
}

#[test]
fn general_session_fallback_uses_general_scratch_without_a_topics_segment() {
    let root = tempfile::tempdir().expect("scratch root");
    let session_id = Uuid::new_v4();
    let policy = TrustedWorkspacePolicy::default();
    let (workspace, allowed) =
        agent_workspace_from_policy(root.path(), &policy, &ScopeLocation::General, session_id);
    let expected = root
        .path()
        .join("scratch/general/sessions")
        .join(session_id.to_string());
    assert_eq!(workspace, expected);
    assert_eq!(allowed, vec![expected]);
    assert!(!workspace.to_string_lossy().contains("/topics/"));
}

/// A session's recorded tool-output directory is taken only where it is one
/// of the scope's managed scratch directories; any other falls back to the
/// session's own.
#[test]
fn a_recorded_tool_output_directory_is_taken_only_among_the_managed_ones() {
    let root = std::path::Path::new("/data/install/../swage");
    let scope = swage_core::ScopeLocation::topic("notes");
    let session_id = Uuid::new_v4();
    let own = managed_scratch_workspace(root, &scope, session_id);
    let name = delegated_tool_output_name(Uuid::new_v4());
    let read = |recorded: &str| {
        session_tool_output_directory(
            root,
            &scope,
            session_id,
            Some(&serde_json::json!({ TOOL_OUTPUT_DIRECTORY_METADATA_KEY: recorded })),
        )
    };

    assert_eq!(read(&name), own.parent().unwrap().join(&name));
    assert_eq!(
        session_tool_output_directory(root, &scope, session_id, None),
        own
    );
    for elsewhere in [
        "/elsewhere".to_owned(),
        managed_scratch_workspace(root, &scope, Uuid::new_v4())
            .to_string_lossy()
            .into_owned(),
        own.join("nested").to_string_lossy().into_owned(),
        own.parent()
            .unwrap()
            .join("..")
            .to_string_lossy()
            .into_owned(),
    ] {
        assert_eq!(read(&elsewhere), own, "{elsewhere}");
    }
}

#[test]
fn an_upgraded_delegation_keeps_shared_images_as_references() {
    use swage_tool::context::TOOL_OUTPUT_ROOT;
    use swage_tool::result_images::load_saved_result_image;

    let root = tempfile::tempdir().unwrap();
    let scope = ScopeLocation::General;
    let session_id = Uuid::new_v4();
    let shared = managed_scratch_workspace(root.path(), &scope, Uuid::new_v4());
    let legacy_metadata = serde_json::json!({ TOOL_OUTPUT_DIRECTORY_METADATA_KEY: shared });
    let file = shared.join(TOOL_OUTPUT_ROOT).join("turn/call/image.png");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x02\0\0\0\x03").unwrap();
    let mut image = swage_core::ToolResultImage {
        path: file.to_string_lossy().into_owned(),
        media_type: "image/png".into(),
        width: Some(2),
        height: Some(3),
        data: None,
    };
    let current =
        session_tool_output_directory(root.path(), &scope, session_id, Some(&legacy_metadata));

    assert!(load_saved_result_image(
        &mut image.clone(),
        &shared.join(TOOL_OUTPUT_ROOT)
    ));
    assert!(!load_saved_result_image(
        &mut image,
        &current.join(TOOL_OUTPUT_ROOT)
    ));
    assert_eq!(image.path, file.to_string_lossy());
    assert!(image.data.is_none());
    assert!(file.is_file());
}
