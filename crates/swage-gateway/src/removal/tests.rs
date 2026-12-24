use std::{sync::Arc, time::Duration};

use swage_storage::{
    NewThread, NewTopic, SessionStore, SqliteStorage, Storage, ThreadStore, TopicSlug, TopicStore,
    WorkflowStore,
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

#[tokio::test(flavor = "multi_thread")]
async fn deleting_a_conversation_ends_the_turn_running_in_it() {
    let running = running_turn().await;

    timeout(
        BOUND,
        delete_conversation(&running.state, running.session_id, &RouteCaller::PERSON),
    )
    .await
    .expect("the deletion does not wait for the model")
    .unwrap();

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

    timeout(
        BOUND,
        remove_topic(&running.state, running.topic_id, &RouteCaller::PERSON),
    )
    .await
    .expect("the deletion does not wait for the model")
    .unwrap();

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
