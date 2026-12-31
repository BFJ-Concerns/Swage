use std::{sync::Arc, time::Duration};

use swage_storage::{
    NewThread, NewTopic, SessionStore, SqliteStorage, Storage, ThreadStore, TopicSlug, TopicStore,
    WorkflowStore, WorkspaceAttachmentStore,
};
use tokio::{
    sync::{Mutex, Notify, mpsc},
    time::timeout,
};

use super::*;
use crate::test_support::EmptyPendingProvider;

const BOUND: Duration = Duration::from_secs(10);

/// A turn whose model never answers, in a conversation of a topic.
struct Running {
    state: AppState,
    storage: Arc<SqliteStorage>,
    topic_id: Uuid,
    session_id: Uuid,
    turn: tokio::task::JoinHandle<Result<(), GatewayError>>,
}

async fn running_turn() -> Running {
    let storage = Arc::new(SqliteStorage::in_memory().unwrap());
    let topic_id = TopicStore::create(
        storage.as_ref(),
        NewTopic {
            name: "Garden".into(),
            slug: TopicSlug::new("garden").unwrap(),
        },
    )
    .await
    .unwrap()
    .id;
    let asked = Arc::new(Notify::new());
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(EmptyPendingProvider {
            stream_polled: Arc::clone(&asked),
        }),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let session_id = open(&storage, topic_id).await;
    let turn = tokio::spawn({
        let state = state.clone();
        async move {
            let (events, _rx) = mpsc::unbounded_channel();
            crate::turn::process_turn(
                &state,
                session_id,
                None,
                "Plan the beds".to_owned(),
                events,
                Arc::new(Mutex::new(crate::subscription::SubscriptionState::new(
                    true,
                ))),
                None,
            )
            .await
        }
    });
    timeout(BOUND, asked.notified())
        .await
        .expect("the model is asked");
    Running {
        state,
        storage,
        topic_id,
        session_id,
        turn,
    }
}

async fn open(storage: &SqliteStorage, topic_id: Uuid) -> Uuid {
    let session = storage
        .create_session(swage_storage::fixtures::new_session(topic_id))
        .await
        .unwrap();
    ThreadStore::create(
        storage,
        NewThread {
            session_id: session.id,
            agent_id: "gateway".into(),
        },
    )
    .await
    .unwrap();
    session.id
}

/// Whether what was sent since `signals` was taken has a page of schedules
/// read them again.
fn schedules_are_read_again(
    signals: &mut tokio::sync::broadcast::Receiver<swage_protocol::client::websocket::ServerEvent>,
) -> bool {
    std::iter::from_fn(|| signals.try_recv().ok()).any(|event| {
        matches!(
            event,
            swage_protocol::client::websocket::ServerEvent::SchedulesChanged
        )
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn deleting_a_conversation_ends_the_turn_running_in_it() {
    let running = running_turn().await;
    let turn_id = running.state.turn_ownership.held().await[0].turn_id;
    let mut signals = running.state.broadcast.subscribe();

    let deletion = timeout(
        BOUND,
        delete_conversation(&running.state, running.session_id, &RouteCaller::PERSON),
    )
    .await
    .expect("the deletion does not wait for the model")
    .unwrap();
    assert!(
        deletion.stopped_work,
        "whoever deleted it is told a turn was stopped"
    );
    assert!(
        schedules_are_read_again(&mut signals),
        "an open page of schedules may show a run that ended with it"
    );

    let poll = crate::handlers::turns::poll_submission(&running.state, turn_id)
        .await
        .unwrap();
    assert_eq!(
        poll.state,
        swage_protocol::client::turn::TurnStateView::Cancelled
    );
    assert!(
        poll.failure_message
            .unwrap()
            .contains("delete the conversation")
    );
    assert!(poll.assistant_response.is_none());
    timeout(BOUND, running.turn)
        .await
        .expect("the turn ends, and its request to the model with it")
        .unwrap()
        .expect("it ends as a stopped turn does");
    assert!(
        running
            .storage
            .get_session(running.session_id)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn deleting_a_topic_ends_the_turns_and_workflow_runs_in_it() {
    let running = running_turn().await;
    let turn_id = running.state.turn_ownership.held().await[0].turn_id;
    let run = running
        .storage
        .create_workflow_run(swage_storage::fixtures::new_workflow_run(running.topic_id))
        .await
        .unwrap();
    running
        .storage
        .update_workflow_run_state(run.id, "parked", None, None, None)
        .await
        .unwrap();

    // These already ended. They neither prevent deletion nor count
    // towards what the deletion stopped.
    for status in ["parked", "interrupted"] {
        let ended = running
            .storage
            .create_workflow_run(swage_storage::fixtures::new_workflow_run(running.topic_id))
            .await
            .unwrap();
        running
            .storage
            .try_transition_workflow_run_state(ended.id, "running", status)
            .await
            .unwrap();
        running
            .storage
            .set_workflow_run_terminal_account(
                ended.id,
                serde_json::json!({
                    "ending":{"ending":"interrupted_without_resume", "reason":"source missing"},
                    "settled_at": chrono::Utc::now(),
                }),
            )
            .await
            .unwrap();
    }

    let deletion = timeout(
        BOUND,
        remove_topic(&running.state, running.topic_id, &RouteCaller::PERSON),
    )
    .await
    .expect("the deletion does not wait for the model")
    .unwrap();
    assert_eq!(deletion.conversations_deleted, 1);
    assert_eq!(deletion.conversations_stopped, [running.session_id]);
    assert_eq!(deletion.workflow_runs_stopped, [run.id]);

    let poll = crate::handlers::turns::poll_submission(&running.state, turn_id)
        .await
        .unwrap();
    assert_eq!(
        poll.state,
        swage_protocol::client::turn::TurnStateView::Cancelled
    );
    assert!(poll.failure_message.unwrap().contains("delete the topic"));
    assert!(poll.assistant_response.is_none());
    timeout(BOUND, running.turn)
        .await
        .expect("the turn ends, and its request to the model with it")
        .unwrap()
        .expect("it ends as a stopped turn does");
    assert!(
        TopicStore::get(running.storage.as_ref(), running.topic_id)
            .await
            .unwrap()
            .is_none()
    );
    let stopped = running
        .state
        .storage
        .list_audit_events_filtered(swage_storage::AuditEventFilter {
            entity_kind: Some("workflow_run".into()),
            entity_id: Some(run.id.to_string()),
            event_kind: Some("cancellation_requested".into()),
            limit: 1,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(stopped.len(), 1, "the run is stopped before it is deleted");
}

/// Nothing in the general scope is stopped by asking to delete it.
#[tokio::test(flavor = "multi_thread")]
async fn a_scope_that_cannot_be_deleted_keeps_what_runs_in_it() {
    let running = running_turn().await;
    let general = running.storage.general_scope().await.unwrap().id;
    let session = open(&running.storage, general).await;
    let stop = tokio_util::sync::CancellationToken::new();
    let _admission = running
        .state
        .session_authority
        .admit(session, stop.clone())
        .await;

    let refused = timeout(
        BOUND,
        remove_topic(&running.state, general, &RouteCaller::PERSON),
    )
    .await
    .expect("the refusal waits for nothing");

    assert!(matches!(refused, Err(GatewayError::TopicConflict(_))));
    assert!(!stop.is_cancelled());
    running.turn.abort();
}

/// A topic holding an orientation card is refused before anything in it is
/// stopped, and the refusal says what it holds.
#[tokio::test(flavor = "multi_thread")]
async fn a_topic_that_cannot_be_deleted_keeps_what_runs_in_it() {
    use swage_storage::{ObservationStore, OrientationCardStore};

    let running = running_turn().await;
    let run = running
        .storage
        .create_workflow_run(swage_storage::fixtures::new_workflow_run(running.topic_id))
        .await
        .unwrap();
    running
        .storage
        .update_workflow_run_state(run.id, "parked", None, None, None)
        .await
        .unwrap();
    let observation = running
        .storage
        .record_observation(swage_storage::NewSourceObservation {
            topic_id: running.topic_id,
            origin: swage_storage::ObservationOrigin {
                url: Some("https://example.test/soil".into()),
                local_path: None,
            },
            retrieved_at: chrono::Utc::now(),
            body_sha256: "soil".into(),
            body_bytes: 4,
            media_type: "text/plain".into(),
            capture_scope: None,
        })
        .await
        .unwrap();
    running
        .storage
        .create_orientation_card(
            swage_storage::NewOrientationCard {
                topic_id: running.topic_id,
                title: "Soil".into(),
                content: "The beds are clay.".into(),
                authored_by: "gateway".into(),
                observation_ids: vec![observation.id],
            },
            None,
        )
        .await
        .unwrap();

    let refused = timeout(
        BOUND,
        remove_topic(&running.state, running.topic_id, &RouteCaller::PERSON),
    )
    .await
    .expect("the refusal waits for nothing");

    assert!(
        running
            .state
            .turn_ownership
            .session(running.session_id)
            .is_held()
            .await,
        "the turn is still running"
    );
    assert_eq!(
        running
            .storage
            .get_workflow_run(run.id)
            .await
            .unwrap()
            .unwrap()
            .state,
        "parked",
        "the workflow run still waits"
    );
    let Err(GatewayError::TopicConflict(reason)) = refused else {
        panic!("the topic is refused as a conflict, got {refused:?}");
    };
    assert!(reason.contains("orientation cards"), "{reason}");
    assert!(reason.contains("Nothing in it was stopped"), "{reason}");
    running.turn.abort();
}

/// A gateway with one topic and nothing running.
async fn quiet() -> (AppState, Arc<SqliteStorage>, Uuid) {
    let storage = Arc::new(SqliteStorage::in_memory().unwrap());
    let topic_id = TopicStore::create(
        storage.as_ref(),
        NewTopic {
            name: "Garden".into(),
            slug: TopicSlug::new("garden").unwrap(),
        },
    )
    .await
    .unwrap()
    .id;
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(crate::test_support::MockProvider::new(vec![])),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    (state, storage, topic_id)
}

/// The folder Swage makes for a session's agent, made as a turn makes it,
/// with a file in it.
async fn folder_of(state: &AppState, topic_id: Uuid, session_id: Uuid) -> std::path::PathBuf {
    let topic = state.topic_store.get(topic_id).await.unwrap().unwrap();
    let folder =
        crate::turn::session_own_folders(&state.config_root, &topic.location(), session_id, None)
            .remove(0);
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("report.md"), "beds 1 to 12").unwrap();
    folder
}

fn path_text(path: &std::path::Path) -> String {
    path.to_string_lossy().into_owned()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_deleted_conversations_folder_goes_with_it_and_nothing_it_links_to() {
    let (state, storage, topic_id) = quiet().await;
    let session_id = open(&storage, topic_id).await;
    let folder = folder_of(&state, topic_id, session_id).await;
    // A link the agent made leads out of the folder, to files that are not
    // the conversation's.
    let elsewhere = tempfile::tempdir().unwrap();
    std::fs::write(elsewhere.path().join("plant-list.md"), "kept").unwrap();
    std::os::unix::fs::symlink(elsewhere.path(), folder.join("plants")).unwrap();

    let deletion = delete_conversation(&state, session_id, &RouteCaller::PERSON)
        .await
        .unwrap();

    assert!(!folder.exists(), "the folder went with the conversation");
    assert_eq!(deletion.folders_removed, [path_text(&folder)]);
    assert!(deletion.folders_kept.is_empty());
    assert!(!deletion.stopped_work, "nothing was running in it");
    assert_eq!(
        std::fs::read_to_string(elsewhere.path().join("plant-list.md")).unwrap(),
        "kept",
        "what the link led to is untouched"
    );
    let recorded = state
        .storage
        .list_audit_events_filtered(swage_storage::AuditEventFilter {
            event_kind: Some("configuration_change".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(
        recorded
            .iter()
            .any(|event| event.summary.contains(&path_text(&folder))),
        "the record says what became of the folder: {recorded:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_folder_holding_what_a_person_attached_stays_and_the_deletion_says_why() {
    let (state, storage, topic_id) = quiet().await;
    let session_id = open(&storage, topic_id).await;
    let folder = folder_of(&state, topic_id, session_id).await;
    // The agent built a site in its own folder, and the person attached it.
    let site = folder.join("site");
    std::fs::create_dir(&site).unwrap();
    storage
        .create_workspace_attachment(swage_storage::NewWorkspaceAttachment {
            topic_id,
            label: "club site".into(),
            path: path_text(&site),
            permissions: vec!["read".into(), "write".into()],
            is_trusted: true,
        })
        .await
        .unwrap();

    let deletion = delete_conversation(&state, session_id, &RouteCaller::PERSON)
        .await
        .unwrap();

    assert!(site.exists() && folder.join("report.md").exists());
    assert!(deletion.folders_removed.is_empty());
    assert_eq!(deletion.folders_kept.len(), 1, "{deletion:?}");
    assert_eq!(deletion.folders_kept[0].path, path_text(&folder));
    assert!(
        deletion.folders_kept[0].because.contains("club site"),
        "{deletion:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_folder_another_conversation_uses_stays() {
    use swage_protocol::client::question::{
        LocationAccess, QuestionSubject, RememberedAnswer, RememberedFor,
    };
    use swage_storage::ApprovalStore;

    let (state, storage, topic_id) = quiet().await;

    // Another conversation was placed in the folder to work.
    let placed_in = open(&storage, topic_id).await;
    let folder = folder_of(&state, topic_id, placed_in).await;
    let worker = storage
        .create_session(swage_storage::NewSession {
            metadata: Some(serde_json::json!({
                (crate::turn::WORKER_PLACEMENT_CWD_METADATA_KEY): path_text(&folder.join("part")),
            })),
            ..swage_storage::fixtures::new_session(topic_id)
        })
        .await
        .unwrap();
    let deletion = delete_conversation(&state, placed_in, &RouteCaller::PERSON)
        .await
        .unwrap();
    assert!(folder.exists());
    assert!(
        deletion.folders_kept[0]
            .because
            .contains(&worker.id.to_string()),
        "{deletion:?}"
    );

    // The person allowed the topic's other conversations to read a folder.
    let allowed = open(&storage, topic_id).await;
    let folder = folder_of(&state, topic_id, allowed).await;
    let location = |remembered_for| RememberedAnswer {
        subject: QuestionSubject::Location {
            path: path_text(&folder),
            access: LocationAccess::Read,
        },
        remembered_for,
        leaves_out: Vec::new(),
    };
    storage
        .remember_answer(location(RememberedFor::Topic { topic_id }), None)
        .await
        .unwrap();
    let deletion = delete_conversation(&state, allowed, &RouteCaller::PERSON)
        .await
        .unwrap();
    assert!(folder.exists());
    assert!(
        deletion.folders_kept[0].because.contains("other sessions"),
        "{deletion:?}"
    );

    // What was allowed to the deleted conversation alone holds nothing.
    let alone = open(&storage, topic_id).await;
    let folder = folder_of(&state, topic_id, alone).await;
    storage
        .remember_answer(location(RememberedFor::Session { session_id: alone }), None)
        .await
        .unwrap();
    let deletion = delete_conversation(&state, alone, &RouteCaller::PERSON)
        .await
        .unwrap();
    assert!(!folder.exists(), "{deletion:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_link_put_in_the_folders_place_is_left_with_what_it_leads_to() {
    let (state, storage, topic_id) = quiet().await;
    let session_id = open(&storage, topic_id).await;
    let folder = folder_of(&state, topic_id, session_id).await;
    std::fs::remove_dir_all(&folder).unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    std::fs::write(elsewhere.path().join("plant-list.md"), "kept").unwrap();
    std::os::unix::fs::symlink(elsewhere.path(), &folder).unwrap();

    let deletion = delete_conversation(&state, session_id, &RouteCaller::PERSON)
        .await
        .unwrap();

    assert!(elsewhere.path().join("plant-list.md").exists());
    assert!(deletion.folders_removed.is_empty());
    assert!(
        deletion.folders_kept[0].because.contains("link"),
        "{deletion:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_schedule_that_ran_in_a_deleted_conversation_is_named() {
    use swage_storage::ScheduleStore;

    let (state, storage, topic_id) = quiet().await;
    let session_id = open(&storage, topic_id).await;
    let schedule = storage
        .create_schedule(swage_storage::NewSchedule {
            limits_handed_on: None,
            id: Uuid::new_v4(),
            message: "Make the weekly plot report".into(),
            status: swage_storage::ScheduleStatus::Active,
            kind: swage_storage::ScheduleKind::Interval,
            expression: "every 1 hours".into(),
            terms: Default::default(),
            session_policy: SessionPolicy::Continuation { session_id },
            creator: swage_storage::ScheduleCreator::User,
            delivery_routing: serde_json::json!({}),
            gate: None,
            script: None,
            next_run_at: None,
            last_run_at: None,
        })
        .await
        .unwrap();

    let deletion = delete_conversation(&state, session_id, &RouteCaller::PERSON)
        .await
        .unwrap();

    assert_eq!(deletion.schedules_deleted.len(), 1, "{deletion:?}");
    assert_eq!(deletion.schedules_deleted[0].id, schedule.id);
    assert!(storage.get_schedule(schedule.id).await.unwrap().is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn deleting_a_topic_removes_its_conversations_folders_and_keeps_an_attached_one() {
    let (state, storage, topic_id) = quiet().await;
    let first = open(&storage, topic_id).await;
    let second = open(&storage, topic_id).await;
    let first_folder = folder_of(&state, topic_id, first).await;
    let second_folder = folder_of(&state, topic_id, second).await;
    let site = second_folder.join("site");
    std::fs::create_dir(&site).unwrap();
    // Attached to the topic that is deleted: the folder is still the
    // person's once the topic and its attachment have gone.
    storage
        .create_workspace_attachment(swage_storage::NewWorkspaceAttachment {
            topic_id,
            label: "club site".into(),
            path: path_text(&site),
            permissions: vec!["read".into()],
            is_trusted: true,
        })
        .await
        .unwrap();

    let deletion = remove_topic(&state, topic_id, &RouteCaller::PERSON)
        .await
        .unwrap();

    assert_eq!(deletion.conversations_deleted, 2);
    assert!(deletion.conversations_stopped.is_empty());
    assert!(!first_folder.exists());
    assert_eq!(deletion.folders_removed, [path_text(&first_folder)]);
    assert!(site.exists());
    assert_eq!(deletion.folders_kept.len(), 1, "{deletion:?}");
    assert_eq!(deletion.folders_kept[0].path, path_text(&second_folder));
}

#[tokio::test(flavor = "multi_thread")]
async fn deleting_a_topic_tells_every_page_open_on_one_of_its_conversations() {
    use swage_protocol::client::websocket::ServerEvent;

    let (state, storage, topic_id) = quiet().await;
    let first = open(&storage, topic_id).await;
    let second = open(&storage, topic_id).await;
    let elsewhere = open(&storage, storage.general_scope().await.unwrap().id).await;
    let mut signals = state.broadcast.subscribe();

    remove_topic(&state, topic_id, &RouteCaller::PERSON)
        .await
        .unwrap();

    // Nothing ran in either, so nothing but their deletion is announced: a
    // page open on one reads it again on this and finds it gone.
    let told: HashSet<Uuid> = std::iter::from_fn(|| signals.try_recv().ok())
        .filter_map(|event| match event {
            ServerEvent::SessionUpdated { session_id } => Some(session_id),
            _ => None,
        })
        .collect();
    assert_eq!(told, HashSet::from([first, second]));
    assert!(storage.get_session(first).await.unwrap().is_none());
    assert!(storage.get_session(elsewhere).await.unwrap().is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_schedules_run_says_that_its_conversation_was_deleted() {
    use swage_storage::{NewScheduleRun, ScheduleRunTrigger, ScheduleRunUpdate, ScheduleStore};

    let (state, storage, topic_id) = quiet().await;
    let schedule = storage
        .create_schedule(swage_storage::NewSchedule {
            limits_handed_on: None,
            id: Uuid::new_v4(),
            message: "Make the weekly plot report".into(),
            status: swage_storage::ScheduleStatus::Active,
            kind: swage_storage::ScheduleKind::Interval,
            expression: "every 1 hours".into(),
            terms: Default::default(),
            session_policy: SessionPolicy::Fresh {
                topic_id: Some(topic_id),
                agent_id: "gateway".into(),
            },
            creator: swage_storage::ScheduleCreator::User,
            delivery_routing: serde_json::json!({}),
            gate: None,
            script: None,
            next_run_at: None,
            last_run_at: None,
        })
        .await
        .unwrap();
    let script_folder = folder_of(&state, topic_id, schedule.id).await;
    let mut sessions = Vec::new();
    for _ in 0..2 {
        let session_id = open(&storage, topic_id).await;
        let run = storage
            .create_schedule_run(NewScheduleRun::pending(
                schedule.id,
                ScheduleRunTrigger::Manual,
                None,
            ))
            .await
            .unwrap();
        storage
            .update_schedule_run(
                run.id,
                ScheduleRunUpdate {
                    session_id: Some(session_id),
                    state: Some(swage_storage::ScheduleRunState::Completed),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        sessions.push(session_id);
    }

    let deletion = delete_conversation(&state, sessions[0], &RouteCaller::PERSON)
        .await
        .unwrap();
    assert!(
        deletion.schedules_deleted.is_empty(),
        "the schedule starts a session for each run, and stays"
    );

    let runs = crate::schedule::list_schedule_runs(&state, schedule.id)
        .await
        .unwrap()
        .runs;
    let gone = |session_id| {
        runs.iter()
            .find(|run| run.session_id == Some(session_id))
            .expect("the run is still listed")
            .session_deleted
    };
    assert!(gone(sessions[0]));
    assert!(!gone(sessions[1]));
    assert!(script_folder.exists());

    let deletion = remove_topic(&state, topic_id, &RouteCaller::PERSON)
        .await
        .unwrap();
    assert_eq!(deletion.schedules_deleted[0].id, schedule.id);
    assert!(
        deletion
            .folders_kept
            .iter()
            .any(|folder| folder.path == path_text(&script_folder))
    );
    assert!(script_folder.join("report.md").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reused_name_never_reopens_files_left_on_disk() {
    let (state, _, _) = quiet().await;
    let topics = TopicService::for_gateway(&state);
    let request = || swage_protocol::client::topic::CreateTopicRequest {
        name: "Orchard".into(),
        description: String::new(),
    };
    let first = topics.create_topic(request()).await.unwrap();
    let location = swage_core::ScopeLocation::topic(&first.slug);
    let data = location.data_dir(&state.config_root);
    let marker = data.join("memory/fruit.md");
    std::fs::write(&marker, "quince").unwrap();
    let earlier_work = folder_of(&state, first.id, Uuid::new_v4()).await;
    let deletion = remove_topic(&state, first.id, &RouteCaller::PERSON)
        .await
        .unwrap();
    for folder in [&data, &earlier_work] {
        assert!(
            deletion
                .folders_kept
                .iter()
                .any(|kept| kept.path == path_text(folder)),
            "{deletion:?}"
        );
    }
    assert!(earlier_work.join("report.md").exists());
    let second = topics.create_topic(request()).await.unwrap();
    assert_ne!(second.slug, first.slug);
    assert_eq!(std::fs::read_to_string(marker).unwrap(), "quince");
    let fresh = swage_core::ScopeLocation::topic(&second.slug).data_dir(&state.config_root);
    assert_eq!(std::fs::read_dir(fresh.join("memory")).unwrap().count(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_topic_does_not_follow_a_link_or_reuse_scratch_without_settings() {
    let (state, _, _) = quiet().await;
    let topics = TopicService::for_gateway(&state);
    let elsewhere = tempfile::tempdir().unwrap();
    let linked = swage_core::ScopeLocation::topic("linked").data_dir(&state.config_root);
    std::fs::create_dir_all(linked.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(elsewhere.path(), linked).unwrap();
    std::fs::create_dir_all(
        swage_core::ScopeLocation::topic("left").scratch_dir(&state.config_root),
    )
    .unwrap();
    for name in ["linked", "left"] {
        let topic = topics
            .create_topic(swage_protocol::client::topic::CreateTopicRequest {
                name: name.into(),
                description: String::new(),
            })
            .await
            .unwrap();
        assert_ne!(topic.slug, name);
    }
    assert!(!elsewhere.path().join("memory").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_helper_works_in_one_folder_until_its_own_session_is_deleted() {
    let (state, storage, topic_id) = quiet().await;
    let topic = state.topic_store.get(topic_id).await.unwrap().unwrap();
    let owner = Uuid::new_v4();
    let metadata = json!({
        (crate::turn::TOOL_OUTPUT_DIRECTORY_METADATA_KEY): crate::turn::delegated_tool_output_name(owner)
    });
    let workspace = async |id| {
        let (_, root) = crate::turn::build_agent_config_for_topic_workspace(
            &state,
            "gateway".into(),
            &state.active_config(),
            Some(&metadata),
            &topic,
            id,
            None,
            &crate::question::SessionAnswers::load(&state, id).await,
            None,
        )
        .await;
        root.path
    };
    let first = workspace(owner).await;
    std::fs::write(first.join("fruit"), "pear").unwrap();
    let helper = storage
        .create_session(swage_storage::NewSession {
            metadata: Some(metadata.clone()),
            ..swage_storage::fixtures::new_session(topic_id)
        })
        .await
        .unwrap();
    assert_eq!(first, workspace(helper.id).await);
    let deletion = delete_conversation(&state, helper.id, &RouteCaller::PERSON)
        .await
        .unwrap();
    assert_eq!(deletion.folders_removed, [path_text(&first)]);
    assert!(!first.exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unreadable_parent_does_not_hide_a_sessions_folders_from_either_deletion() {
    for delete_topic in [false, true] {
        let (state, storage, topic_id) = quiet().await;
        let metadata = json!({
            (crate::turn::TOOL_OUTPUT_DIRECTORY_METADATA_KEY): crate::turn::delegated_tool_output_name(Uuid::new_v4())
        });
        let session = storage
            .create_session(swage_storage::NewSession {
                metadata: Some(metadata),
                ..swage_storage::fixtures::new_session(topic_id)
            })
            .await
            .unwrap();
        let topic = state.topic_store.get(topic_id).await.unwrap().unwrap();
        let paths = folders::of_session(&state.config_root, &topic.location(), &session);
        assert_eq!(paths.len(), 2);
        for path in &paths {
            std::fs::create_dir_all(path).unwrap();
            std::fs::write(path.join("report"), "pear").unwrap();
        }
        // A link loop makes inspecting the children fail even on a runner
        // with permission to search every directory.
        let parent = paths[0].parent().unwrap();
        let saved = parent.with_file_name("saved");
        std::fs::rename(parent, &saved).unwrap();
        std::os::unix::fs::symlink(parent, parent).unwrap();
        let error = paths[0].symlink_metadata().unwrap_err();
        assert_ne!(error.kind(), std::io::ErrorKind::NotFound);

        let (removed, kept) = if delete_topic {
            let answer = remove_topic(&state, topic_id, &RouteCaller::PERSON)
                .await
                .unwrap();
            (answer.folders_removed, answer.folders_kept)
        } else {
            let answer = delete_conversation(&state, session.id, &RouteCaller::PERSON)
                .await
                .unwrap();
            (answer.folders_removed, answer.folders_kept)
        };
        std::fs::remove_file(parent).unwrap();
        std::fs::rename(saved, parent).unwrap();
        assert!(removed.is_empty());
        for path in &paths {
            let reports: Vec<_> = kept
                .iter()
                .filter(|folder| folder.path == path_text(path))
                .collect();
            assert_eq!(reports.len(), 1, "{kept:?}");
            assert!(reports[0].because.contains(&error.to_string()));
            assert_eq!(
                std::fs::read_to_string(path.join("report")).unwrap(),
                "pear"
            );
        }
    }
}
