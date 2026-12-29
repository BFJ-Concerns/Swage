//! Deleting what an agent's change was asked about in.

use super::*;

async fn delete(
    gateway: &Fixture,
) -> Result<
    swage_protocol::client::conversation::ConversationDeletionResponse,
    crate::error::ApiError,
> {
    let deleted = crate::handlers::conversations::delete_conversation(
        State(gateway.state.clone()),
        RouteCaller::PERSON,
        Path(gateway.session_id),
    )
    .await?;
    Ok(deleted.0)
}

async fn default_is_second(gateway: &Fixture) {
    let change = json!({"default_model": "local:second"});
    change_settings(gateway, gateway.agent("settings"), change).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_change_goes_back_as_the_topic_that_was_asked_is_deleted() {
    let mut gateway = started().await;
    let topic = swage_storage::TopicStore::create(
        gateway.storage.as_ref(),
        swage_storage::NewTopic {
            name: "Garden".into(),
            slug: swage_storage::TopicSlug::new("garden").unwrap(),
        },
    )
    .await
    .unwrap();
    gateway.session_id = open_in(&gateway, topic.id, swage_storage::SessionOrigin::Direct).await;
    default_is_second(&gateway).await;
    assert_eq!(gateway.waiting().await.len(), 1);
    let _ = crate::handlers::topics::delete_topic(
        State(gateway.state.clone()),
        RouteCaller::PERSON,
        Path(topic.id),
    )
    .await
    .unwrap();
    assert_eq!(gateway.state.active_config().models.default, "local:first");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_deletion_that_fails_changes_nothing() {
    let gateway = started().await;
    default_is_second(&gateway).await;
    run_sql(
        &gateway,
        "CREATE TEMP TRIGGER undeletable BEFORE DELETE ON main.sessions \
         BEGIN SELECT RAISE(FAIL, 'the disk is full'); END",
    )
    .await;
    assert!(delete(&gateway).await.is_err());
    assert_eq!(gateway.state.active_config().models.default, "local:second");
    assert_eq!(gateway.waiting().await.len(), 1);
    gateway.say("no").await;
    assert_eq!(gateway.state.active_config().models.default, "local:first");
}

/// The person says yes in another window while the conversation is being
/// deleted.
#[tokio::test(flavor = "multi_thread")]
async fn a_yes_given_as_the_conversation_is_deleted_stands() {
    let gateway = started().await;
    default_is_second(&gateway).await;
    let [question] = gateway.waiting().await.try_into().unwrap();
    // Hold up whatever the deletion does about the change until both are in.
    let saving = gateway.state.config_updates.clone().lock_owned().await;
    answer(&gateway, question.id, "approved").await;
    let (deleted, ()) = tokio::join!(delete(&gateway), async move {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        drop(saving);
    });
    deleted.unwrap();
    assert_eq!(gateway.state.active_config().models.default, "local:second");
}

/// The change is being saved as its conversation goes, so there is nobody
/// left to ask once it is.
#[tokio::test(flavor = "multi_thread")]
async fn a_change_being_saved_as_its_conversation_is_deleted_does_not_stand() {
    let gateway = started().await;
    let to_swage = json!({"default_model_automatic": true});
    change_settings(&gateway, RouteCaller::PERSON, to_swage).await;
    let (writing, resume) = crate::settings::config_write_pause::before_write(
        swage_config::ModelListings::path(&gateway.state.config_root),
    );
    let (state, agent) = (gateway.state.clone(), gateway.agent("settings"));
    let save = tokio::spawn(async move {
        let change = json!({"change": {"default_model": "local:third"}});
        crate::handlers::settings::change_settings(
            State(state),
            agent,
            Json(serde_json::from_value(change).unwrap()),
        )
        .await
        .map(drop)
    });
    writing.await.unwrap();
    let (deleted, ()) = tokio::join!(delete(&gateway), async move {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        resume.send(()).unwrap();
    });
    deleted.unwrap();
    assert!(
        save.await.unwrap().is_err(),
        "the agent hears it did not stand"
    );
    assert_eq!(gateway.state.active_config().models.default, "local:first");
}

/// Nothing an agent did can keep a person from deleting their conversation:
/// they are told what stays instead.
#[tokio::test(flavor = "multi_thread")]
async fn a_conversation_can_be_deleted_though_its_change_cannot_go_back() {
    let gateway = started().await;
    default_is_second(&gateway).await;
    let removed = json!({"models": {"local:first": null}});
    change_settings(&gateway, RouteCaller::PERSON, removed).await;
    let deleted = delete(&gateway).await.unwrap();
    assert!(
        gateway
            .storage
            .get_session(gateway.session_id)
            .await
            .unwrap()
            .is_none()
    );
    let [kept] = deleted.changes_kept.as_slice() else {
        panic!("{:?}", deleted.changes_kept);
    };
    assert!(kept.contains("local:second"), "{kept}");
    assert!(kept.contains("Settings"), "{kept}");
}

/// A schedule's run changed the default. Its conversation outlives the
/// schedule, and still has the question.
#[tokio::test(flavor = "multi_thread")]
async fn deleting_the_schedule_leaves_the_question_to_its_runs_conversation() {
    let mut gateway = started().await;
    let made = swage_tool::tool::Tool::execute(
        &crate::tool::schedule::ScheduleTool,
        json!({
            "action": "create",
            "message": "Back up the photos",
            "timing": "every",
            "every": "every 1 days",
            "session": "fresh",
            "agent_id": gateway.agent_id,
        }),
        &gateway.context(),
    )
    .await
    .unwrap();
    let schedule_id: Uuid = serde_json::from_value(made["schedule"]["id"].clone()).unwrap();
    let general = gateway.storage.general_scope().await.unwrap();
    let run = swage_storage::SessionOrigin::ScheduleRun { schedule_id };
    gateway.session_id = open_in(&gateway, general.id, run).await;
    default_is_second(&gateway).await;
    crate::handlers::schedules::delete_schedule(State(gateway.state.clone()), Path(schedule_id))
        .await
        .unwrap();
    assert_eq!(gateway.waiting().await.len(), 1, "it is still asked");
    gateway.say("no").await;
    assert_eq!(gateway.state.active_config().models.default, "local:first");
}
