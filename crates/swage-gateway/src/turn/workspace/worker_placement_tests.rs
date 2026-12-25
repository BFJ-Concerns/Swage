use swage_protocol::client::question::RememberedFor;
use swage_provider::LlmProvider;
use swage_storage::store::{SessionStore, TopicStore};

use super::*;

use crate::state::AppState;
use crate::test_support::{MockProvider, make_state_with_session};
use crate::turn::test_support::{location_question, remember_for_test};
use crate::turn::{
    WORKER_PLACEMENT_AUTHORITY_CONTEXT_METADATA_KEY, WORKER_PLACEMENT_AUTHORITY_PATH_METADATA_KEY,
    WORKER_PLACEMENT_CAN_WRITE_METADATA_KEY, WORKER_PLACEMENT_CWD_METADATA_KEY,
};

#[tokio::test]
async fn session_scoped_location_grant_only_authorises_granting_sessions_workers() {
    let location = tempfile::tempdir().expect("approved location");
    let (state, granting_session_id) = make_state_with_session(vec![]).await;
    let granting_session = state
        .storage
        .get_session(granting_session_id)
        .await
        .expect("session query")
        .expect("granting session");
    let other_session_id = Uuid::new_v4();
    remember_for_test(
        &state,
        location_question(location.path(), LocationAccess::Write),
        RememberedFor::Session {
            session_id: granting_session_id,
        },
    )
    .await;

    let authorised = resolve_authorised_worker_directory(
        &state,
        granting_session.topic_id,
        Uuid::new_v4(),
        Some(granting_session_id),
        None,
        None,
        &location.path().to_string_lossy(),
    )
    .await
    .expect("granting session should retain its worker location authority");
    assert!(authorised.can_write);

    let error = resolve_authorised_worker_directory(
        &state,
        granting_session.topic_id,
        Uuid::new_v4(),
        Some(other_session_id),
        None,
        None,
        &location.path().to_string_lossy(),
    )
    .await
    .expect_err("another session must not inherit the location grant");
    assert!(error.contains("outside the dispatching context"));
}

#[tokio::test]
async fn durable_worker_placement_rederives_write_and_fails_closed_after_revocation() {
    let placement = tempfile::tempdir().expect("placement");
    let (state, session_id) = make_state_with_session(vec![]).await;
    let mut session = state
        .storage
        .get_session(session_id)
        .await
        .expect("session query")
        .expect("session");
    let authority_context_id = Uuid::new_v4();
    session.metadata = Some(serde_json::json!({
        WORKER_PLACEMENT_CWD_METADATA_KEY: placement.path(),
        WORKER_PLACEMENT_CAN_WRITE_METADATA_KEY: true,
        WORKER_PLACEMENT_AUTHORITY_PATH_METADATA_KEY: placement.path(),
        WORKER_PLACEMENT_AUTHORITY_CONTEXT_METADATA_KEY: authority_context_id,
    }));
    let write_answer = remember_for_test(
        &state,
        location_question(placement.path(), LocationAccess::Write),
        RememberedFor::Session {
            session_id: session.id,
        },
    )
    .await;

    reauthorise_worker_placement_for_turn(&state, &mut session)
        .await
        .expect("write placement remains authorised");
    assert_eq!(
        session
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.get(WORKER_PLACEMENT_CAN_WRITE_METADATA_KEY))
            .and_then(serde_json::Value::as_bool),
        Some(true)
    );

    state
        .storage
        .forget_answer(write_answer, "operator_http", None)
        .await
        .expect("forget the write answer");
    let read_answer = remember_for_test(
        &state,
        location_question(placement.path(), LocationAccess::Read),
        RememberedFor::Session {
            session_id: session.id,
        },
    )
    .await;
    reauthorise_worker_placement_for_turn(&state, &mut session)
        .await
        .expect("read-only placement remains authorised");
    assert_eq!(
        session
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.get(WORKER_PLACEMENT_CAN_WRITE_METADATA_KEY))
            .and_then(serde_json::Value::as_bool),
        Some(false),
        "the recorded write bit must be replaced by current authority"
    );

    state
        .storage
        .forget_answer(read_answer, "operator_http", None)
        .await
        .expect("forget the read answer");
    let error = reauthorise_worker_placement_for_turn(&state, &mut session)
        .await
        .expect_err("revoked placement must fail closed");
    assert!(error.to_string().contains("no longer authorised"));
}

#[tokio::test(flavor = "multi_thread")]
async fn general_scratch_authorises_worker_placement() {
    let root = tempfile::tempdir().expect("scratch root");
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().expect("storage"));
    let general = storage.general_scope().await.expect("general scope");
    let state = AppState::new_with_config_root(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(MockProvider::new(vec![])) as Arc<dyn LlmProvider>,
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
        root.path().to_path_buf(),
    );
    let context_id = Uuid::new_v4();
    let permitted = root
        .path()
        .join("scratch/general/sessions")
        .join(context_id.to_string());
    std::fs::create_dir_all(&permitted).expect("create prospective worker directory");
    let placement = resolve_authorised_worker_directory(
        &state,
        general.id,
        context_id,
        None,
        None,
        None,
        permitted.to_str().expect("UTF-8 scratch path"),
    )
    .await
    .expect("general scratch is authorised");
    assert_eq!(placement.path, permitted);
    assert!(placement.can_write);
}

/// A worker keeps the directory it was given, and not wherever a link put in
/// its place leads, though what it was given it under still stands.
#[cfg(unix)]
#[tokio::test]
async fn a_placement_replaced_by_a_link_is_refused() {
    let root = tempfile::tempdir().expect("root");
    let root = root.path().canonicalize().unwrap();
    let (authority, elsewhere) = (root.join("project"), root.join("elsewhere"));
    let placement = authority.join("part");
    std::fs::create_dir_all(&placement).unwrap();
    std::fs::create_dir(&elsewhere).unwrap();
    let (state, session_id) = make_state_with_session(vec![]).await;
    let mut session = state
        .storage
        .get_session(session_id)
        .await
        .expect("session query")
        .expect("session");
    session.metadata = Some(serde_json::json!({
        WORKER_PLACEMENT_CWD_METADATA_KEY: placement,
        WORKER_PLACEMENT_CAN_WRITE_METADATA_KEY: true,
        WORKER_PLACEMENT_AUTHORITY_PATH_METADATA_KEY: authority,
        WORKER_PLACEMENT_AUTHORITY_CONTEXT_METADATA_KEY: Uuid::new_v4(),
    }));
    remember_for_test(
        &state,
        location_question(&authority, LocationAccess::Write),
        RememberedFor::Session { session_id },
    )
    .await;
    reauthorise_worker_placement_for_turn(&state, &mut session)
        .await
        .expect("the placement stands");

    std::fs::remove_dir(&placement).unwrap();
    std::os::unix::fs::symlink(&elsewhere, &placement).unwrap();
    let error = reauthorise_worker_placement_for_turn(&state, &mut session)
        .await
        .expect_err("the worker was not given where the link leads");
    assert!(error.to_string().contains("now leads to"), "{error}");
}

/// Swage's data root, or a folder of its own beneath it, may be a link to a
/// bigger disk. What Swage makes for a worker there is where it always was,
/// and a link put into that by anyone is still refused.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_placement_under_a_linked_data_root_stands_until_it_is_replaced_itself() {
    let owner = Uuid::new_v4().to_string();
    let session_folder = format!("scratch/general/sessions/{}", Uuid::new_v4());
    // Each folder that is a link, then each placement made under it.
    for linked in [None, Some(""), Some("worker-worktrees"), Some("scratch")] {
        for made in [
            format!("worker-worktrees/{owner}/worker-0"),
            format!("{session_folder}/part"),
        ] {
            let root = tempfile::tempdir().expect("root");
            let root = root.path().canonicalize().unwrap();
            let storage = Arc::new(swage_storage::SqliteStorage::in_memory().expect("storage"));
            let topic = storage.general_scope().await.expect("general scope");
            let session = storage
                .create_session(swage_storage::fixtures::new_session(topic.id))
                .await
                .expect("session");
            let data_root = root.join("dot-swage");
            let state = AppState::new_with_config_root(
                Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
                Arc::clone(&storage) as Arc<dyn TopicStore>,
                Arc::new(MockProvider::new(vec![])) as Arc<dyn LlmProvider>,
                swage_config::ResolvedConfig::default(),
                crate::tool::ToolDispatcher::allow_all(vec![]),
                None,
                data_root.clone(),
            );
            let (authority, disk) = (root.join("project"), root.join("disk"));
            std::fs::create_dir(&authority).unwrap();
            if let Some(linked) = linked {
                let link = data_root.join(linked);
                std::fs::create_dir(&disk).unwrap();
                std::fs::create_dir_all(link.parent().unwrap()).unwrap();
                std::os::unix::fs::symlink(&disk, link.components().as_path()).unwrap();
            }
            let placement = data_root.join(&made);
            std::fs::create_dir_all(&placement).unwrap();
            let mut placed = session.clone();
            placed.metadata = Some(serde_json::json!({
                WORKER_PLACEMENT_CWD_METADATA_KEY: placement,
                WORKER_PLACEMENT_CAN_WRITE_METADATA_KEY: true,
                WORKER_PLACEMENT_AUTHORITY_PATH_METADATA_KEY: authority,
                WORKER_PLACEMENT_AUTHORITY_CONTEXT_METADATA_KEY: Uuid::new_v4(),
            }));
            remember_for_test(
                &state,
                location_question(&authority, LocationAccess::Write),
                RememberedFor::Session {
                    session_id: session.id,
                },
            )
            .await;
            let case = format!("{linked:?} {made}");
            reauthorise_worker_placement_for_turn(&state, &mut placed.clone())
                .await
                .unwrap_or_else(|error| panic!("{case}: {error}"));

            std::fs::remove_dir(&placement).unwrap();
            std::os::unix::fs::symlink(&authority, &placement).unwrap();
            let error = reauthorise_worker_placement_for_turn(&state, &mut placed)
                .await
                .expect_err(&case);
            assert!(
                error.to_string().contains("now leads to"),
                "{case}: {error}"
            );
        }
    }
}

/// A worker may write where the attached folder nearest to its directory lets
/// agents write, whether a conversation or another worker places it there, and
/// each time its placement is authorised again.
#[tokio::test]
async fn the_nearest_attached_folder_says_whether_a_worker_may_write() {
    let root = tempfile::tempdir().expect("root");
    let project = root.path().canonicalize().unwrap().join("project");
    let reference = project.join("reference");
    let output = reference.join("output");
    for folder in [&output, &reference.join("part"), &project.join("part")] {
        std::fs::create_dir_all(folder).unwrap();
    }
    // Trust decides what an attachment gives; a read-only one limits whether
    // it is trusted or not.
    for trusted in [true, false] {
        let (state, session_id) = make_state_with_session(vec![]).await;
        let topic_id = state
            .storage
            .get_session(session_id)
            .await
            .unwrap()
            .unwrap()
            .topic_id;
        for (folder, write, trusted) in [
            (&project, true, true),
            (&reference, false, trusted),
            (&output, true, true),
        ] {
            let mut permissions = vec!["read".to_owned()];
            permissions.extend(write.then(|| "write".to_owned()));
            state
                .storage
                .create_workspace_attachment(swage_storage::NewWorkspaceAttachment {
                    topic_id,
                    label: folder.display().to_string(),
                    path: folder.display().to_string(),
                    permissions,
                    is_trusted: trusted,
                })
                .await
                .expect("attach");
        }
        // A remembered answer opens no write in a folder kept read-only.
        remember_for_test(
            &state,
            location_question(&project, LocationAccess::Write),
            RememberedFor::Session { session_id },
        )
        .await;
        let resolve = async |inherited: Option<&ResolvedWorkerDirectory>, folder: &Path| {
            resolve_authorised_worker_directory(
                &state,
                topic_id,
                Uuid::new_v4(),
                Some(session_id),
                None,
                inherited,
                &folder.to_string_lossy(),
            )
            .await
            .unwrap_or_else(|error| panic!("{}: {error}", folder.display()))
        };
        let from_project = resolve(None, &project).await;
        let from_reference = resolve(None, &reference).await;
        for (sender, folder, can_write) in [
            (None, project.clone(), true),
            (None, project.join("part"), true),
            (None, reference.clone(), false),
            (None, reference.join("part"), false),
            (None, output.clone(), true),
            (Some(&from_project), project.join("part"), true),
            (Some(&from_project), reference.join("part"), false),
            (Some(&from_project), output.clone(), true),
            (Some(&from_reference), reference.join("part"), false),
            (Some(&from_reference), output.clone(), true),
        ] {
            let case = format!(
                "reference trusted: {trusted}, from {:?} to {}",
                sender.map(|sender| &sender.path),
                folder.display()
            );
            let placed = resolve(sender, &folder).await;
            assert_eq!(placed.can_write, can_write, "{case}");
            let again = reauthorise_recorded_placement(
                &state,
                topic_id,
                placed.authority_context_id,
                Some(session_id),
                None,
                None,
                placed,
            )
            .await
            .expect(&case);
            assert_eq!(again.can_write, can_write, "again, {case}");
        }
    }
}
