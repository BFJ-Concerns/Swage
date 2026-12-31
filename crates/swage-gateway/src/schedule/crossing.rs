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
async fn a_tick_that_cannot_record_the_run_leaves_it_due() {
    let (state, id, _, storage) = interval().await;
    let before = get_schedule(&state, id).await.unwrap();
    storage.with_conn(|conn| conn.execute_batch(
        "CREATE TRIGGER interrupted BEFORE INSERT ON schedule_runs BEGIN SELECT RAISE(ABORT, 'no'); END;"
    )).await.unwrap();
    let now = Utc::now() + Duration::hours(2);
    for task in tick_once(&state, now).await.unwrap() {
        task.await.unwrap();
    }
    let saved = get_schedule(&state, id).await.unwrap();
    assert_eq!(saved.next_run_at, before.next_run_at);
    assert_eq!(saved.last_run_at, None);
    assert_eq!(saved.updated_at, before.updated_at);
    assert!(
        state
            .storage
            .list_schedule_runs(id)
            .await
            .unwrap()
            .is_empty()
    );
    storage
        .with_conn(|conn| conn.execute_batch("DROP TRIGGER interrupted"))
        .await
        .unwrap();
    for task in tick_once(&state, now).await.unwrap() {
        task.await.unwrap();
    }
    assert_eq!(state.storage.list_schedule_runs(id).await.unwrap().len(), 1);
    assert_eq!(
        get_schedule(&state, id).await.unwrap().next_run_at,
        Some(now + Duration::hours(1))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn changing_only_the_interval_units_keeps_the_agents_limits() {
    let (state, id, session, _) = interval().await;
    agent_edit(&state, id, session).await.unwrap();
    pause_schedule(&state, id).await.unwrap();
    update_schedule(
        &state,
        id,
        wire::UpdateScheduleRequest {
            spec: Some(wire::ScheduleSpec::Interval {
                every: "every 60 minutes".into(),
            }),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(held(&state, id, session).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_resumed_interval_starts_when_the_change_takes_effect() {
    let (state, id, _, _) = interval().await;
    pause_schedule(&state, id).await.unwrap();
    resume_schedule(&state, id).await.unwrap();
    let saved = get_schedule(&state, id).await.unwrap();
    assert!(saved.next_run_at.unwrap() >= saved.updated_at + Duration::hours(1));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_interrupted_failure_is_accounted_for_after_restart() {
    let (state, id, _, storage) = interval().await;
    let schedule = get_schedule(&state, id).await.unwrap();
    let run = state
        .storage
        .create_schedule_run(NewScheduleRun::pending(
            id,
            ScheduleRunTrigger::Manual,
            None,
        ))
        .await
        .unwrap();
    storage.with_conn(|conn| conn.execute_batch(
        "CREATE TRIGGER interrupted BEFORE INSERT ON delivery_records BEGIN SELECT RAISE(ABORT, 'no'); END;"
    )).await.unwrap();
    assert!(
        fail_run(&state, &schedule, run.id, "No agent".into(), None, false)
            .await
            .is_err()
    );
    storage
        .with_conn(|conn| conn.execute_batch("DROP TRIGGER interrupted"))
        .await
        .unwrap();
    state
        .storage
        .recover_incomplete_schedule_runs("Interrupted")
        .await
        .unwrap();
    let ended = fetch_run(&state, run.id).await.unwrap();
    assert_eq!(ended.state, ScheduleRunState::Failed);
    let records = state.storage.list_delivery_records().await.unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].error, ended.error_message);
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

#[tokio::test(flavor = "multi_thread")]
async fn an_overlap_without_its_history_cannot_spend_a_one_off() {
    let (state, id, _, storage) = interval().await;
    let due = Utc::now() + Duration::hours(1);
    update_schedule(&state, id, once(due)).await.unwrap();
    let prior = state
        .storage
        .create_schedule_run(NewScheduleRun::pending(
            id,
            ScheduleRunTrigger::Manual,
            None,
        ))
        .await
        .unwrap();
    storage.with_conn(|conn| conn.execute_batch(
        "CREATE TRIGGER interrupted BEFORE INSERT ON delivery_records BEGIN SELECT RAISE(ABORT, 'no'); END;"
    )).await.unwrap();
    for task in tick_once(&state, due).await.unwrap() {
        task.await.unwrap();
    }
    let saved = get_schedule(&state, id).await.unwrap();
    assert_eq!(saved.status, ScheduleStatus::Active);
    assert_eq!(saved.next_run_at, Some(due));
    assert_eq!(state.storage.list_schedule_runs(id).await.unwrap().len(), 1);

    storage
        .with_conn(|conn| conn.execute_batch("DROP TRIGGER interrupted"))
        .await
        .unwrap();
    for task in tick_once(&state, due).await.unwrap() {
        task.await.unwrap();
    }
    assert_eq!(
        get_schedule(&state, id).await.unwrap().status,
        ScheduleStatus::Completed
    );
    let runs = state.storage.list_schedule_runs(id).await.unwrap();
    assert_eq!(runs.len(), 2);
    let skip = runs.iter().find(|run| run.id != prior.id).unwrap();
    assert_eq!(skip.skip_reason, Some(SkipReason::Overlap));
    assert_eq!(skip.state, ScheduleRunState::Skipped);
    assert_eq!(
        fetch_run(&state, prior.id).await.unwrap().state,
        ScheduleRunState::Pending
    );
    let records = state.storage.list_delivery_records().await.unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].run_id, Some(skip.id));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_late_ending_cannot_replace_the_deletion_of_the_runs_conversation() {
    let (state, _, session_id, _) = interval().await;
    let topic_id = state
        .storage
        .get_session(session_id)
        .await
        .unwrap()
        .unwrap()
        .topic_id;
    let schedule = create_schedule(
        &state,
        wire::CreateScheduleRequest {
            message: "Read".into(),
            spec: wire::ScheduleSpec::Interval {
                every: "every 1 hour".into(),
            },
            session: SessionPolicy::Fresh {
                topic_id: Some(topic_id),
                agent_id: "gateway".into(),
            },
            routing: None,
            gate: None,
            script: None,
        },
        ScheduleCreator::User,
    )
    .await
    .unwrap();
    let run = state
        .storage
        .create_schedule_run(NewScheduleRun::pending(
            schedule.id,
            ScheduleRunTrigger::Manual,
            None,
        ))
        .await
        .unwrap();
    state
        .storage
        .update_schedule_run(
            run.id,
            ScheduleRunUpdate {
                session_id: Some(session_id),
                output_text: Some("Saved before deletion".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(state.storage.delete_session(session_id).await.unwrap());
    let deleted = fetch_run(&state, run.id).await.unwrap();
    let late = complete_run(&state, run.id, "Late".into()).await.unwrap();
    assert_eq!(late.state, ScheduleRunState::Failed);
    assert_eq!(late.completed_at, deleted.completed_at);
    assert_eq!(late.error_message, deleted.error_message);
    assert_eq!(late.output_text.as_deref(), Some("Saved before deletion"));
    let records = state.storage.list_delivery_records().await.unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].error, late.error_message);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_queued_schedule_ends_even_if_the_settled_inputs_cannot_be_read_at_first() {
    let storage = Arc::new(crate::test_support::MockStorage::new());
    let (state, session_id) = crate::test_support::make_state_with_storage(
        vec![
            swage_core::StreamChunk::Delta {
                content: "Read it".into(),
            },
            swage_core::StreamChunk::Done {
                finish_reason: Some(swage_core::FinishReason::Stop),
            },
        ],
        storage.clone(),
    )
    .await;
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
    state
        .occupy_session(session_id, CancellationToken::new())
        .await;
    let run = trigger_schedule(&state, schedule.id).await.unwrap().run;
    assert_eq!(run.state, ScheduleRunState::Pending);
    state.vacate_session(session_id).await;
    storage
        .fail_settled_accounts_once
        .store(true, std::sync::atomic::Ordering::SeqCst);
    crate::turn_queue::drain_queue(&state, session_id)
        .await
        .unwrap();
    let ended = fetch_run(&state, run.id).await.unwrap();
    assert_eq!(ended.state, ScheduleRunState::Completed);
    assert_eq!(ended.output_text.as_deref(), Some("Read it"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_claimed_one_off_interrupted_before_work_is_on_record_and_never_replayed() {
    let (state, id, _, _) = interval().await;
    let due = Utc::now() + Duration::hours(1);
    update_schedule(&state, id, once(due)).await.unwrap();
    let schedule = get_schedule(&state, id).await.unwrap();
    let run = state
        .storage
        .claim_due_schedule(id, schedule.updated_at, due, None)
        .await
        .unwrap();
    assert_eq!(run.state, ScheduleRunState::Pending);
    assert_eq!(run.trigger, ScheduleRunTrigger::Tick);
    assert_eq!(
        get_schedule(&state, id).await.unwrap().status,
        ScheduleStatus::Completed
    );
    // No task has started. Run the same recovery as gateway startup, twice.
    for count in [1, 0] {
        let recovered = crate::shutdown::recover_orphaned_background_runs(state.storage.as_ref())
            .await
            .unwrap();
        assert_eq!(recovered.schedule_runs_ended, count);
        assert!(
            tick_once(&state, due + Duration::hours(1))
                .await
                .unwrap()
                .is_empty()
        );
    }
    let history = list_schedule_runs(&state, id).await.unwrap().runs;
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].id, run.id);
    assert_eq!(history[0].state, ScheduleRunState::Failed);
    assert_eq!(
        history[0].error_message.as_deref(),
        Some(crate::shutdown::SCHEDULE_INTERRUPTION_REASON)
    );
    assert_eq!(
        state.storage.list_delivery_records().await.unwrap().len(),
        1
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pause_after_the_claim_keeps_the_claimed_work_and_prevents_the_next_run() {
    let fixture = script::tests::fixture(0, |_| {}).await;
    let state = &fixture.state;
    let schedule = create_schedule(
        state,
        script::tests::request("printf done", ScriptFollowUp::DeliverOutput),
        ScheduleCreator::User,
    )
    .await
    .unwrap();
    let due = schedule.next_run_at.unwrap();
    let handles = tick_once(state, due).await.unwrap();
    pause_schedule(state, schedule.id).await.unwrap();
    for handle in handles {
        handle.await.unwrap();
    }
    let saved = get_schedule(state, schedule.id).await.unwrap();
    assert_eq!(saved.status, ScheduleStatus::Paused);
    assert_eq!(saved.last_run_at, Some(due));
    assert!(
        tick_once(state, due + Duration::days(1))
            .await
            .unwrap()
            .is_empty()
    );
    let history = list_schedule_runs(state, schedule.id).await.unwrap().runs;
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].state, ScheduleRunState::Completed);
    assert_eq!(history[0].output_text.as_deref(), Some("done"));
}

#[tokio::test(flavor = "multi_thread")]
async fn restart_between_an_empty_turn_and_its_run_ending_keeps_the_success() {
    let (state, id, session_id, _) = interval().await;
    let run = state
        .storage
        .create_schedule_run(NewScheduleRun::pending(
            id,
            ScheduleRunTrigger::Manual,
            None,
        ))
        .await
        .unwrap();
    let turn =
        crate::automated_turn::create_placeholder_turn(&state, session_id, "gateway", "Read")
            .await
            .unwrap();
    state
        .storage
        .update_schedule_run(
            run.id,
            ScheduleRunUpdate {
                turn_id: Some(turn),
                session_id: Some(session_id),
                state: Some(ScheduleRunState::Running),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    state
        .storage
        .update_turn_state(turn, swage_storage::TurnState::Completed)
        .await
        .unwrap();
    crate::shutdown::recover_orphaned_background_runs(&*state.storage)
        .await
        .unwrap();
    let ended = fetch_run(&state, run.id).await.unwrap();
    assert_eq!(ended.state, ScheduleRunState::CompletedEmpty);
    assert_eq!(ended.output_text.as_deref(), Some(""));
    assert_eq!(ended.error_message, None);
    let log = state.storage.list_delivery_records().await.unwrap();
    assert_eq!(log.len(), 1);
    assert_eq!(log[0].status, "not_delivered");
    assert!(log[0].error.as_deref().unwrap().contains("nothing"));
}

#[tokio::test(flavor = "multi_thread")]
async fn restart_between_an_empty_script_and_its_run_ending_keeps_the_success() {
    let (state, id, _, _) = interval().await;
    let run = state
        .storage
        .create_schedule_run(NewScheduleRun::pending(
            id,
            ScheduleRunTrigger::Manual,
            None,
        ))
        .await
        .unwrap();
    let now = Utc::now();
    state
        .storage
        .update_schedule_run(
            run.id,
            ScheduleRunUpdate {
                script: Some(ScriptRun {
                    script: ScheduleScript {
                        command: "true".into(),
                        then: ScriptFollowUp::DeliverOutput,
                        timeout_secs: Some(30),
                        needs: Vec::new(),
                    },
                    started_at: now,
                    ended_at: Some(now),
                    result: Some(ScriptResult::Done),
                    exit_code: Some(0),
                    output: String::new(),
                    errors: String::new(),
                    problem: None,
                }),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    crate::shutdown::recover_orphaned_background_runs(&*state.storage)
        .await
        .unwrap();
    let ended = fetch_run(&state, run.id).await.unwrap();
    assert_eq!(ended.state, ScheduleRunState::CompletedEmpty);
    assert_eq!(ended.output_text.as_deref(), Some(""));
    assert_eq!(ended.error_message, None);
    let log = state.storage.list_delivery_records().await.unwrap();
    assert_eq!(log.len(), 1);
    assert_eq!(log[0].status, "not_delivered");
    assert!(log[0].error.as_deref().unwrap().contains("nothing"));
}
