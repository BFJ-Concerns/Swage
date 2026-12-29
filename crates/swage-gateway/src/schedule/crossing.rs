//! Let a second gateway operation finish after the first has read the
//! schedule, but before it can write. Only the scoped future waits.
use super::*;
use tokio::sync::Notify;

tokio::task_local! {
    static CROSSING: (Arc<Notify>, Arc<Notify>);
}

pub(super) async fn after_read() {
    if let Ok((read, proceed)) = CROSSING.try_with(Clone::clone) {
        read.notify_one();
        proceed.notified().await;
    }
}

fn across<T>(
    first: impl Future<Output = T>,
    other: impl Future<Output = ()>,
) -> impl Future<Output = T> {
    let read = Arc::new(Notify::new());
    let proceed = Arc::new(Notify::new());
    let mut first = Box::pin(CROSSING.scope((read.clone(), proceed.clone()), first));
    let other = Box::pin(other);
    async move {
        tokio::select! {
            _ = &mut first => panic!("operation ended before the competing write"),
            () = read.notified() => {}
        }
        other.await;
        proceed.notify_one();
        first.await
    }
}

async fn interval() -> (
    AppState,
    Uuid,
    Uuid,
    Arc<swage_storage::sqlite::SqliteStorage>,
) {
    let storage = Arc::new(swage_storage::sqlite::SqliteStorage::in_memory().unwrap());
    let (state, session_id) =
        crate::test_support::make_state_with_storage_and_root(vec![], storage.clone(), None).await;
    let schedule = create_schedule(
        &state,
        wire::CreateScheduleRequest {
            message: "Read".into(),
            spec: wire::ScheduleSpec::Interval {
                every: "every 1 hour".into(),
            },
            session: SessionPolicy::Continuation { session_id },
            routing: None,
            gate: None,
            script: None,
        },
        ScheduleCreator::User,
    )
    .await
    .unwrap();
    (state, schedule.id, session_id, storage)
}

fn once(at: DateTime<Utc>) -> wire::UpdateScheduleRequest {
    wire::UpdateScheduleRequest {
        spec: Some(wire::ScheduleSpec::OneShot {
            at: at.to_rfc3339(),
        }),
        ..Default::default()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pause_before_the_tick_claims_the_run_stops_it() {
    let (state, id, _, _) = interval().await;
    let tick = tick_once(&state, Utc::now() + Duration::hours(2));
    let runs = across(tick, async {
        pause_schedule(&state, id).await.unwrap();
    })
    .await
    .unwrap();
    assert!(runs.is_empty());
    assert_eq!(
        get_schedule(&state, id).await.unwrap().status,
        ScheduleStatus::Paused
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tick_cannot_run_work_moved_to_tomorrow() {
    let (state, id, _, _) = interval().await;
    let tomorrow = Utc::now() + Duration::days(1);
    let tick = tick_once(&state, Utc::now() + Duration::hours(2));
    let runs = across(tick, async {
        update_schedule(&state, id, once(tomorrow)).await.unwrap();
    })
    .await
    .unwrap();
    assert!(runs.is_empty());
    assert_eq!(
        get_schedule(&state, id).await.unwrap().next_run_at,
        Some(tomorrow)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn resuming_across_a_change_of_time_never_arms_the_wrong_time() {
    let (state, id, _, _) = interval().await;
    pause_schedule(&state, id).await.unwrap();
    let tomorrow = Utc::now() + Duration::days(1);
    let result = across(resume_schedule(&state, id), async {
        update_schedule(&state, id, once(tomorrow)).await.unwrap();
    })
    .await;
    assert!(matches!(
        result,
        Err(GatewayError::Storage(StorageError::Superseded { .. }))
    ));
    assert_eq!(
        get_schedule(&state, id).await.unwrap().status,
        ScheduleStatus::Paused
    );
    resume_schedule(&state, id).await.unwrap();
    assert_eq!(
        get_schedule(&state, id).await.unwrap().next_run_at,
        Some(tomorrow)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_timing_edit_across_a_pause_cannot_unpause() {
    let (state, id, _, _) = interval().await;
    let edit = update_schedule(&state, id, once(Utc::now() + Duration::days(1)));
    let result = across(edit, async {
        pause_schedule(&state, id).await.unwrap();
    })
    .await;
    assert!(matches!(
        result,
        Err(GatewayError::Storage(StorageError::Superseded { .. }))
    ));
    assert_eq!(
        get_schedule(&state, id).await.unwrap().status,
        ScheduleStatus::Paused
    );
}

async fn agent_edit(
    state: &AppState,
    id: Uuid,
    session: Uuid,
) -> Result<wire::Schedule, GatewayError> {
    update_schedule_change(
        state,
        id,
        wire::UpdateScheduleRequest {
            message: Some("Agent's work".into()),
            ..Default::default()
        },
        "schedule",
        Some(AskedIn::session(session)),
        Limits::of(Default::default()),
    )
    .await
    .map_err(Into::into)
}

async fn held(state: &AppState, id: Uuid, author: Uuid) -> bool {
    let schedule = get_schedule(state, id).await.unwrap();
    schedule.limits_handed_on.is_some()
        && crate::work_behind::of_schedule(state, &schedule)
            .await
            .unwrap()
            .held_by()
            .iter()
            .any(|holder| holder.session == author)
}

#[tokio::test(flavor = "multi_thread")]
async fn returning_the_same_paused_timing_keeps_the_agents_limits() {
    let (state, id, session, _) = interval().await;
    let saved = agent_edit(&state, id, session).await.unwrap();
    pause_schedule(&state, id).await.unwrap();
    assert!(held(&state, id, session).await);
    update_schedule(
        &state,
        id,
        wire::UpdateScheduleRequest {
            spec: Some(saved.spec),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(held(&state, id, session).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_empty_edit_is_never_credit_for_an_agents_change() {
    let (state, id, session, _) = interval().await;
    let empty = update_schedule(&state, id, Default::default());
    across(empty, async {
        agent_edit(&state, id, session).await.unwrap();
    })
    .await
    .unwrap();
    assert!(held(&state, id, session).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn competing_authors_cannot_overwrite_one_another() {
    for agent_first in [false, true] {
        let (state, id, session, _) = interval().await;
        let person = update_schedule(
            &state,
            id,
            wire::UpdateScheduleRequest {
                message: Some("Person's work".into()),
                ..Default::default()
            },
        );
        let agent = agent_edit(&state, id, session);
        let result = if agent_first {
            across(agent, async {
                person.await.unwrap();
            })
            .await
        } else {
            across(person, async {
                agent.await.unwrap();
            })
            .await
        };
        assert!(matches!(
            result,
            Err(GatewayError::Storage(StorageError::Superseded { .. }))
        ));
        let saved = get_schedule(&state, id).await.unwrap();
        assert_eq!(
            saved.message,
            if agent_first {
                "Person's work"
            } else {
                "Agent's work"
            }
        );
        assert_eq!(held(&state, id, session).await, !agent_first);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_change_that_cannot_record_its_author_leaves_the_schedule_intact() {
    let (state, id, _, _) = interval().await;
    // The author's session has gone. SQLite cannot file the change under it.
    assert!(
        pause_schedule_change(&state, id, "schedule", Some(Uuid::new_v4()))
            .await
            .is_err()
    );
    assert_eq!(
        get_schedule(&state, id).await.unwrap().status,
        ScheduleStatus::Active
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_edit_from_an_older_page_cannot_overwrite_new_instructions() {
    let (state, id, session, _) = interval().await;
    let opened = get_schedule_wire(&state, id).await.unwrap();
    agent_edit(&state, id, session).await.unwrap();
    let edit = wire::UpdateScheduleRequest {
        message: Some("My draft".into()),
        expected_updated_at: Some(opened.updated_at),
        ..Default::default()
    };
    assert!(update_schedule(&state, id, edit).await.is_err());
    assert_eq!(
        get_schedule(&state, id).await.unwrap().message,
        "Agent's work"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn pruning_history_tells_open_pages() {
    let (state, id, _, _) = interval().await;
    state
        .storage
        .create_schedule_run(NewScheduleRun::skipped_overlap(
            id,
            ScheduleRunTrigger::Tick,
            None,
            "Busy",
        ))
        .await
        .unwrap();
    let mut signals = state.broadcast.subscribe();
    assert_eq!(
        prune_schedule_run_history(&state, Utc::now() + Duration::days(3650))
            .await
            .unwrap(),
        1
    );
    assert!(matches!(
        signals.try_recv(),
        Ok(swage_protocol::client::websocket::ServerEvent::SchedulesChanged)
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tick_that_cannot_record_the_run_still_announces_the_next_time() {
    let (state, id, _, storage) = interval().await;
    storage.with_conn(|conn| conn.execute_batch(
        "CREATE TRIGGER interrupted BEFORE INSERT ON schedule_runs BEGIN SELECT RAISE(ABORT, 'no'); END;"
    )).await.unwrap();
    let mut signals = state.broadcast.subscribe();
    let now = Utc::now() + Duration::hours(2);
    for task in tick_once(&state, now).await.unwrap() {
        task.await.unwrap();
    }
    assert_eq!(
        get_schedule(&state, id).await.unwrap().next_run_at,
        Some(now + Duration::hours(1))
    );
    assert!(matches!(
        signals.try_recv(),
        Ok(swage_protocol::client::websocket::ServerEvent::SchedulesChanged)
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_interrupted_personal_edit_cannot_release_the_agents_limits() {
    let (state, id, session, storage) = interval().await;
    agent_edit(&state, id, session).await.unwrap();
    storage
        .with_conn(|conn| {
            conn.execute_batch(
                "CREATE TRIGGER interrupted BEFORE INSERT ON audit_events
         WHEN NEW.event_kind = 'configuration_change' BEGIN SELECT RAISE(ABORT, 'no'); END;",
            )
        })
        .await
        .unwrap();
    let edit = wire::UpdateScheduleRequest {
        message: Some("Mine".into()),
        ..Default::default()
    };
    assert!(update_schedule(&state, id, edit.clone()).await.is_err());
    assert_eq!(
        get_schedule(&state, id).await.unwrap().message,
        "Agent's work"
    );
    assert!(held(&state, id, session).await);
    storage
        .with_conn(|conn| conn.execute_batch("DROP TRIGGER interrupted"))
        .await
        .unwrap();
    update_schedule(&state, id, edit).await.unwrap();
    assert!(!held(&state, id, session).await);
    let saved = get_schedule(&state, id).await.unwrap();
    assert!(saved.limits_handed_on.is_none());
    assert!(
        crate::work_behind::of_schedule(&state, &saved)
            .await
            .unwrap()
            .held_by()
            .is_empty()
    );
}
