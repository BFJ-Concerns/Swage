use std::sync::Arc;

use serde_json::json;
use swage_core::StreamChunk;
use swage_storage::model::NewWorkspaceAttachment;
use swage_storage::store::{SessionStore, Storage, WorkspaceAttachmentStore};
use tokio::sync::{Mutex, mpsc};

use super::*;
use crate::subscription::SubscriptionState;
use crate::test_support::{CapturingMultiRoundProvider, make_state_with_tool_provider_and_storage};
use crate::turn::process_turn;

fn reply() -> Vec<StreamChunk> {
    vec![
        StreamChunk::Delta {
            content: "done".into(),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ]
}

async fn attach(storage: &dyn Storage, topic_id: Uuid, path: &std::path::Path, is_default: bool) {
    let attachment = storage
        .create_workspace_attachment(NewWorkspaceAttachment {
            topic_id,
            label: path.file_name().unwrap().to_string_lossy().into_owned(),
            path: path.to_string_lossy().into_owned(),
            permissions: vec!["read".into(), "write".into()],
            is_trusted: true,
        })
        .await
        .unwrap();
    if is_default {
        storage
            .set_topic_default_workspace(topic_id, Some(attachment.id))
            .await
            .unwrap();
    }
}

async fn say(state: &AppState, session_id: Uuid) {
    let (tx, _rx) = mpsc::unbounded_channel();
    process_turn(
        state,
        session_id,
        None,
        "Change the heading".to_string(),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .unwrap();
}

/// The notices the conversation holds, in order.
async fn notices(storage: &dyn Storage, session_id: Uuid) -> Vec<String> {
    let thread = crate::thread_selection::resolve_thread_for_session(storage, session_id, None)
        .await
        .unwrap();
    storage
        .list_messages_by_thread(thread.id)
        .await
        .unwrap()
        .into_iter()
        .filter(|message| message.origin == MessageOrigin::Platform)
        .map(|message| message.content)
        .collect()
}

/// What the model was last told of where it is, on its latest request.
fn place_last_told(requests: &[swage_core::CompletionRequest]) -> String {
    let messages = requests.last().unwrap().messages.iter().rev();
    messages
        .map(swage_core::ChatMessage::text_content)
        .find_map(|text| Some(text.split_once("## Where you are")?.1.to_owned()))
        .expect("the request says where the session is")
}

#[tokio::test(flavor = "multi_thread")]
async fn a_gone_project_folder_is_told_once_each_time_it_goes_and_never_made() {
    let (provider, captured) = CapturingMultiRoundProvider::new((0..5).map(|_| reply()).collect());
    let (state, session_id, storage) =
        make_state_with_tool_provider_and_storage(Arc::new(provider)).await;
    let topic_id = storage
        .get_session(session_id)
        .await
        .unwrap()
        .unwrap()
        .topic_id;
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().canonicalize().unwrap();
    let (project, moved) = (root.join("allotment"), root.join("mill-lane"));
    std::fs::create_dir(&project).unwrap();
    attach(storage.as_ref(), topic_id, &project, true).await;
    let place = || place_last_told(&captured.lock().unwrap());
    let working_in = format!("Working directory: {}", project.display());

    say(&state, session_id).await;
    assert!(place().contains(&working_in), "{}", place());
    assert!(notices(storage.as_ref(), session_id).await.is_empty());

    std::fs::rename(&project, &moved).unwrap();
    let mut announced = state.broadcast.subscribe();
    for _ in 0..2 {
        say(&state, session_id).await;
        assert!(!project.exists(), "the turn made the folder again");
        let place = place();
        assert!(!place.contains(&working_in), "{place}");
        assert!(!place.contains("No workspace is attached"), "{place}");
        assert!(place.contains(&project.display().to_string()), "{place}");
    }
    let told = notices(storage.as_ref(), session_id).await;
    assert_eq!(told.len(), 1, "told once while it stays away: {told:?}");
    assert!(told[0].contains(&project.display().to_string()), "{told:?}");
    let mut live = Vec::new();
    while let Ok(event) = announced.try_recv() {
        if let swage_protocol::client::websocket::ServerEvent::MessageAppended { message, .. } =
            event
        {
            live.push(message.content);
        }
    }
    assert!(
        live.contains(&told[0]),
        "open views were not told: {live:?}"
    );
    // The model reads the same notice on the turn that met the absence.
    assert!(
        captured.lock().unwrap()[1]
            .messages
            .iter()
            .any(|message| message.text_content().contains(&told[0]))
    );

    std::fs::rename(&moved, &project).unwrap();
    say(&state, session_id).await;
    assert!(place().contains(&working_in), "{}", place());
    assert_eq!(notices(storage.as_ref(), session_id).await.len(), 1);

    std::fs::rename(&project, &moved).unwrap();
    say(&state, session_id).await;
    assert_eq!(
        notices(storage.as_ref(), session_id).await.len(),
        2,
        "a folder that goes again is told again"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_goes_on_in_its_working_folder_when_another_has_gone() {
    let (provider, captured) = CapturingMultiRoundProvider::new(vec![reply()]);
    let (state, session_id, storage) =
        make_state_with_tool_provider_and_storage(Arc::new(provider)).await;
    let topic_id = storage
        .get_session(session_id)
        .await
        .unwrap()
        .unwrap()
        .topic_id;
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().canonicalize().unwrap();
    let (project, reference) = (root.join("project"), root.join("reference"));
    std::fs::create_dir(&project).unwrap();
    std::fs::create_dir(&reference).unwrap();
    attach(storage.as_ref(), topic_id, &project, true).await;
    attach(storage.as_ref(), topic_id, &reference, false).await;
    std::fs::remove_dir(&reference).unwrap();

    say(&state, session_id).await;

    let system = captured.lock().unwrap()[0].messages[0].text_content();
    assert!(
        system.contains(&format!("Working directory: {}", project.display())),
        "{system}"
    );
    let told = notices(storage.as_ref(), session_id).await;
    assert_eq!(told.len(), 1, "{told:?}");
    assert!(told[0].contains("goes on without it"), "{told:?}");
    assert!(!reference.exists());
    let session = storage.get_session(session_id).await.unwrap().unwrap();
    assert_eq!(
        session.metadata.unwrap()[TOLD_MISSING_METADATA_KEY],
        json!([reference])
    );
}

/// A link in a folder's place is told with where it leads, to the person and
/// the agent, and is not worked in until the person accepts the new place.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_that_leads_elsewhere_is_told_and_used_once_accepted() {
    let (provider, captured) = CapturingMultiRoundProvider::new((0..4).map(|_| reply()).collect());
    let (state, session_id, storage) =
        make_state_with_tool_provider_and_storage(Arc::new(provider)).await;
    let topic_id = storage
        .get_session(session_id)
        .await
        .unwrap()
        .unwrap()
        .topic_id;
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().canonicalize().unwrap();
    let (project, private) = (root.join("allotment"), root.join("private"));
    std::fs::create_dir(&project).unwrap();
    std::fs::create_dir(&private).unwrap();
    attach(storage.as_ref(), topic_id, &project, true).await;
    let place = || place_last_told(&captured.lock().unwrap());

    std::fs::remove_dir(&project).unwrap();
    say(&state, session_id).await;
    std::os::unix::fs::symlink(&private, &project).unwrap();
    for _ in 0..2 {
        say(&state, session_id).await;
        let place = place();
        assert!(
            place.contains(&format!("the path now leads to {}", private.display())),
            "{place}"
        );
        assert!(!place.contains("Working directory: "), "{place}");
    }
    let told = notices(storage.as_ref(), session_id).await;
    assert_eq!(told.len(), 2, "gone, then leading elsewhere: {told:?}");
    assert!(
        told[1].contains(&format!(
            "`{}` now leads to `{}`",
            project.display(),
            private.display()
        )),
        "{told:?}"
    );

    let attachment = storage
        .list_workspace_attachments_by_topic(topic_id)
        .await
        .unwrap()
        .remove(0);
    storage
        .relink_workspace_attachment(attachment.id, private.to_string_lossy().into_owned())
        .await
        .unwrap();
    say(&state, session_id).await;
    let place = place();
    assert!(
        place.contains(&format!("Working directory: {}", private.display())),
        "{place}"
    );
    assert_eq!(notices(storage.as_ref(), session_id).await.len(), 2);
}

/// The person has the folder a conversation works in wait for their yes: the
/// next turn starts all the same, away from it, and works in it again once
/// they allow it.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_starts_away_from_a_working_folder_that_waits_for_a_yes() {
    use swage_protocol::client::question::{
        LocationAccess, QuestionSubject, RememberedAnswer, RememberedFor,
    };
    use swage_storage::store::ApprovalStore;

    let (provider, captured) = CapturingMultiRoundProvider::new((0..3).map(|_| reply()).collect());
    let home = tempfile::tempdir().unwrap();
    let storage = Arc::new(crate::test_support::MockStorage::new());
    let (state, session_id) = crate::test_support::make_state_with_provider_and_root(
        Arc::new(provider),
        Arc::clone(&storage),
        Some(home.path().to_owned()),
    )
    .await;
    let topic_id = storage
        .get_session(session_id)
        .await
        .unwrap()
        .unwrap()
        .topic_id;
    let fixture = tempfile::tempdir().unwrap();
    let accounts = fixture.path().canonicalize().unwrap().join("accounts");
    std::fs::create_dir(&accounts).unwrap();
    attach(storage.as_ref(), topic_id, &accounts, true).await;
    let works_there = || {
        place_last_told(&captured.lock().unwrap())
            .contains(&format!("Working directory: {}", accounts.display()))
    };
    say(&state, session_id).await;
    assert!(works_there());

    let list = json!({ "waits_for_yes": [format!("folder:{}", accounts.display())] });
    crate::security_settings::save_security_settings(
        &state,
        swage_protocol::client::security_settings::SettingsScope::Install,
        serde_json::from_value(list).unwrap(),
        crate::config_change::ConfigChangeCaller::OPERATOR_HTTP,
    )
    .await
    .unwrap();
    // Bounded, since a turn held to the folder was seen never to end.
    tokio::time::timeout(std::time::Duration::from_secs(20), say(&state, session_id))
        .await
        .expect("the turn starts");
    assert!(!works_there());

    let answer = RememberedAnswer {
        subject: QuestionSubject::Location {
            path: accounts.display().to_string(),
            access: LocationAccess::Write,
        },
        remembered_for: RememberedFor::Session { session_id },
        leaves_out: Vec::new(),
    };
    storage.remember_answer(answer, None).await.unwrap();
    say(&state, session_id).await;
    assert!(works_there());
}
