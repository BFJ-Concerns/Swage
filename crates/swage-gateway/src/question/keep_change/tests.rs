use axum::extract::State;
use swage_protocol::client::settings::SettingsChangeRequest;
use swage_storage::model::SessionQuestionDecision;
use swage_storage::{SessionStore, TopicStore};

use super::*;
use crate::config_change::RouteCaller;
use crate::error::{Json, Path};
use crate::question::fixture::{Fixture, started};

mod connections;
mod deletions;
mod orders;

async fn choose(gateway: &Fixture, caller: RouteCaller, model: &str) {
    let _ = crate::handlers::conversations::set_conversation_model(
        State(gateway.state.clone()),
        caller,
        Path(gateway.session_id),
        Json(serde_json::from_value(json!({ "model": model })).unwrap()),
    )
    .await
    .unwrap();
}

async fn change_settings(gateway: &Fixture, caller: RouteCaller, change: Value) {
    let _ = crate::handlers::settings::change_settings(
        State(gateway.state.clone()),
        caller,
        Json(serde_json::from_value::<SettingsChangeRequest>(json!({ "change": change })).unwrap()),
    )
    .await
    .unwrap();
}

/// Answer the question `id` at the approvals route, as a page does.
async fn answer(gateway: &Fixture, id: Uuid, decision: &str) {
    let _ = crate::handlers::approvals::decide_approval(
        State(gateway.state.clone()),
        RouteCaller::PERSON,
        Path(id),
        Json(serde_json::from_value(json!({ "decision": decision })).unwrap()),
    )
    .await
    .unwrap();
}

async fn run_sql(gateway: &Fixture, sql: &'static str) {
    gateway
        .storage
        .with_conn(move |conn| conn.execute_batch(sql))
        .await
        .unwrap();
}

/// A conversation in `topic`, opened as `origin` says.
async fn open_in(gateway: &Fixture, topic: Uuid, origin: swage_storage::SessionOrigin) -> Uuid {
    let session = gateway
        .storage
        .create_session(swage_storage::NewSession {
            origin,
            ..swage_storage::fixtures::new_session(topic)
        })
        .await
        .unwrap();
    swage_storage::ThreadStore::create(
        gateway.storage.as_ref(),
        swage_storage::model::NewThread {
            session_id: session.id,
            agent_id: session.agent_id,
        },
    )
    .await
    .unwrap();
    session.id
}

/// Link a chat to the conversation `session_id`.
async fn link_a_chat(gateway: &Fixture, session_id: Uuid) {
    let general = gateway.storage.general_scope().await.unwrap();
    swage_storage::store::ChannelLinkStore::upsert_channel_link(
        gateway.storage.as_ref(),
        swage_storage::NewChannelLink {
            integration: "dev_dm".into(),
            account: "local".into(),
            conversation: "family".into(),
            topic_id: general.id,
            agent_id: gateway.agent_id.clone(),
            session_id: Some(session_id),
            home_target: None,
        },
    )
    .await
    .unwrap();
}

/// What was sent to linked chats, in order.
async fn sent(gateway: &Fixture) -> Vec<String> {
    let mut records = gateway.state.storage.list_delivery_records().await.unwrap();
    records.sort_by_key(|record| record.delivered_at);
    records.into_iter().map(|record| record.content).collect()
}

/// The model that answers in the conversation: the one chosen for it or,
/// where none is, the default.
async fn model_of(gateway: &Fixture) -> Option<String> {
    chosen_model(gateway)
        .await
        .or_else(|| Some(gateway.state.active_config().models.default))
}

async fn chosen_model(gateway: &Fixture) -> Option<String> {
    gateway
        .storage
        .get_session(gateway.session_id)
        .await
        .unwrap()
        .unwrap()
        .selected_model_id
}

async fn runs_out(gateway: &Fixture) {
    let [question] = gateway.waiting().await.try_into().unwrap();
    gateway
        .state
        .storage
        .decide_session_question(
            gateway.session_id,
            question.id,
            SessionQuestionDecision::Reject { reason: None },
        )
        .await
        .unwrap();
    crate::question::deadline::announce_expiry(&gateway.state, gateway.session_id, &question).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_model_an_agent_chose_stays_only_when_the_person_says_so() {
    let gateway = started().await;
    choose(&gateway, gateway.agent("conversation"), "local:second").await;
    assert_eq!(model_of(&gateway).await.as_deref(), Some("local:second"));
    let [question] = gateway.waiting().await.try_into().unwrap();
    assert!(
        question.prompt.contains("local:second"),
        "{}",
        question.prompt
    );
    assert!(
        question.prompt.contains("local:first"),
        "{}",
        question.prompt
    );
    assert!(question.timeout_at.is_some());

    // Said about the change and about nothing else.
    gateway.say("Keep it").await;
    assert_eq!(model_of(&gateway).await.as_deref(), Some("local:second"));
    assert!(gateway.waiting().await.is_empty());
    assert!(gateway.told().await.is_empty());

    choose(&gateway, gateway.agent("conversation"), "local:third").await;
    gateway.say("no").await;
    assert_eq!(model_of(&gateway).await.as_deref(), Some("local:second"));
    let told = gateway.told().await;
    assert!(told.last().unwrap().contains("local:second"), "{told:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_change_nobody_answers_for_goes_back_past_every_change_since() {
    let gateway = started().await;
    choose(&gateway, gateway.agent("conversation"), "local:second").await;
    choose(&gateway, gateway.agent("conversation"), "local:third").await;
    runs_out(&gateway).await;
    assert_eq!(model_of(&gateway).await.as_deref(), Some("local:first"));
    // Nobody had chosen that one for it, so it follows the default again.
    assert_eq!(chosen_model(&gateway).await, None);

    // What the person chose themselves meanwhile stands.
    choose(&gateway, gateway.agent("conversation"), "local:second").await;
    choose(&gateway, RouteCaller::PERSON, "local:third").await;
    assert!(gateway.waiting().await.is_empty(), "nothing is left to ask");
    assert_eq!(model_of(&gateway).await.as_deref(), Some("local:third"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_voice_and_a_default_model_go_back_with_every_other_setting_left() {
    let gateway = started().await;
    let change = json!({
        "voice": {"speech_model": "new-voice"},
        "default_model": "local:second",
        "sessions": {"archive_after_days": 12},
    });
    change_settings(&gateway, gateway.agent("settings"), change).await;
    let now = gateway.state.active_config();
    assert_eq!(now.models.default, "local:second");
    runs_out(&gateway).await;
    let now = gateway.state.active_config();
    assert_eq!(now.models.default, "local:first");
    assert_eq!(now.runtime.voice.speech_model, None);
    assert_eq!(now.runtime.sessions.archive_after_days, 12);
}

/// The model and the voice are kept apart: the person's own choice of one
/// stands, and the other still goes back.
#[tokio::test(flavor = "multi_thread")]
async fn what_the_person_chose_since_stands_and_the_rest_goes_back() {
    let both = json!({
        "voice": {"speech_model": "new-voice"},
        "default_model": "local:second",
    });
    let voice_again = json!({"voice": {"speech_model": "newer-voice"}});
    for changes in [vec![both.clone()], vec![both, voice_again]] {
        let gateway = started().await;
        for change in changes {
            change_settings(&gateway, gateway.agent("settings"), change).await;
        }
        change_settings(
            &gateway,
            RouteCaller::PERSON,
            json!({"default_model": "local:third"}),
        )
        .await;
        runs_out(&gateway).await;
        let now = gateway.state.active_config();
        assert_eq!(now.models.default, "local:third");
        assert_eq!(now.runtime.voice.speech_model, None);
        let told = gateway.told().await;
        let told = told.last().unwrap();
        assert!(!told.contains("local:"), "only the voice went back: {told}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_change_goes_back_no_further_than_what_the_person_chose() {
    let gateway = started().await;
    choose(&gateway, gateway.agent("conversation"), "local:second").await;
    choose(&gateway, RouteCaller::PERSON, "local:third").await;
    choose(&gateway, gateway.agent("conversation"), "local:first").await;
    runs_out(&gateway).await;
    assert_eq!(model_of(&gateway).await.as_deref(), Some("local:third"));

    for (caller, model) in [
        (gateway.agent("settings"), "local:second"),
        (RouteCaller::PERSON, "local:third"),
        (gateway.agent("settings"), "local:first"),
    ] {
        change_settings(&gateway, caller, json!({"default_model": model})).await;
    }
    runs_out(&gateway).await;
    assert_eq!(gateway.state.active_config().models.default, "local:third");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_change_the_agent_took_back_itself_leaves_nothing_to_ask() {
    let gateway = started().await;
    choose(&gateway, RouteCaller::PERSON, "local:first").await;
    for model in ["local:second", "local:first"] {
        choose(&gateway, gateway.agent("conversation"), model).await;
        change_settings(
            &gateway,
            gateway.agent("settings"),
            json!({"default_model": model}),
        )
        .await;
    }
    assert!(gateway.waiting().await.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_change_whose_time_ran_out_while_the_gateway_was_down_goes_back() {
    let gateway = started().await;
    choose(&gateway, gateway.agent("conversation"), "local:second").await;
    let [question] = gateway.waiting().await.try_into().unwrap();
    let past = (chrono::Utc::now() - chrono::Duration::hours(1)).to_rfc3339();
    gateway
        .storage
        .with_conn(move |conn| {
            conn.execute(
                "UPDATE approval_requests SET timeout_at = ?1 WHERE id = ?2",
                rusqlite::params![past, question.id.to_string()],
            )
        })
        .await
        .unwrap();

    crate::shutdown::recover_expired_approvals(gateway.storage.as_ref())
        .await
        .unwrap();
    crate::question::deadline::restore_timers(&gateway.state)
        .await
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        while gateway.told().await.is_empty() {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the person is told that the change was undone");
    assert_eq!(model_of(&gateway).await.as_deref(), Some("local:first"));
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_is_asked_of_the_persons_own_change_or_of_another_setting() {
    let gateway = started().await;
    choose(&gateway, RouteCaller::PERSON, "local:second").await;
    change_settings(
        &gateway,
        RouteCaller::PERSON,
        json!({"default_model": "local:second"}),
    )
    .await;
    let other = json!({"sessions": {"archive_after_days": 12}});
    change_settings(&gateway, gateway.agent("settings"), other).await;
    assert!(gateway.waiting().await.is_empty());
}

/// What an agent reads of how long a change stands is written out in words.
#[test]
fn an_agent_is_told_how_long_a_change_stands_unanswered() {
    use swage_tool::tool::Tool;

    assert_eq!(KEPT_FOR, chrono::Duration::minutes(10), "change the texts");
    let mut texts: Vec<_> = crate::tool::resource::resource_tools()
        .into_iter()
        .filter(|tool| ["settings", "conversation"].contains(&tool.name()))
        .map(|tool| tool.description().to_owned())
        .collect();
    texts.push(
        crate::tool::model_provider::ModelProviderTool
            .parameters()
            .to_string(),
    );
    assert_eq!(texts.len(), 3);
    for text in texts {
        assert!(text.contains("after ten minutes"), "{text}");
    }
}

/// A default Swage had chosen goes back to being that model, chosen by Swage,
/// and leaves nothing of the change in the person's file.
#[tokio::test(flavor = "multi_thread")]
async fn a_default_swage_chose_goes_back_to_that_model_as_swages_choice() {
    let gateway = started().await;
    let providers = json!({"providers": {
        "other": {"protocol": "openai", "base_url": "http://127.0.0.1:65535/v1"},
    }, "models": {
        "other:model": {"provider_id": "other", "model_id": "other-wire", "aliases": []},
    }});
    change_settings(&gateway, RouteCaller::PERSON, providers).await;
    // Not the model Swage would choose afresh, which is the first by name.
    for change in [
        json!({"default_model": "local:third"}),
        json!({"default_model_automatic": true}),
    ] {
        change_settings(&gateway, RouteCaller::PERSON, change).await;
    }
    let before = gateway.state.active_config();
    assert_eq!(before.models.default, "local:third");
    assert!(before.models.default_is_automatic());

    let change = json!({"default_model": "other:model"});
    change_settings(&gateway, gateway.agent("settings"), change).await;
    let now = gateway.state.active_config();
    assert_eq!(now.models.default, "other:model");
    assert_eq!(now.providers.default, "other");
    let [question] = gateway.waiting().await.try_into().unwrap();
    assert!(!question.prompt.contains("rovider"), "{}", question.prompt);

    runs_out(&gateway).await;
    let now = gateway.state.active_config();
    assert_eq!(now.models.default, "local:third");
    assert!(now.models.default_is_automatic());
    assert_eq!(now.providers.default, before.providers.default);
}

/// A default that was Swage's own choice is that again, whatever the agent
/// chose in between.
#[tokio::test(flavor = "multi_thread")]
async fn a_default_an_agent_took_back_is_still_swages_choice() {
    let gateway = started().await;
    for change in [
        json!({"default_model": "local:third"}),
        json!({"default_model_automatic": true}),
    ] {
        change_settings(&gateway, RouteCaller::PERSON, change).await;
    }
    for model in ["local:second", "local:third"] {
        let change = json!({ "default_model": model });
        change_settings(&gateway, gateway.agent("settings"), change).await;
    }
    if !gateway.waiting().await.is_empty() {
        runs_out(&gateway).await;
    }
    let now = gateway.state.active_config();
    assert_eq!(now.models.default, "local:third");
    assert!(now.models.default_is_automatic());
}

/// Each value goes back by itself: the person's own choice of one part of
/// the voice leaves the other to go back.
#[tokio::test(flavor = "multi_thread")]
async fn a_part_of_the_voice_the_person_chose_since_stands_alone() {
    let gateway = started().await;
    let both = json!({"voice": {"speech_model": "agents", "transcription_model": "agents"}});
    change_settings(&gateway, gateway.agent("settings"), both).await;
    let theirs = json!({"voice": {"transcription_model": "persons"}});
    change_settings(&gateway, RouteCaller::PERSON, theirs).await;
    runs_out(&gateway).await;
    let voice = gateway.state.active_config().runtime.voice.clone();
    assert_eq!(voice.speech_model, None);
    assert_eq!(voice.transcription_model.as_deref(), Some("persons"));
}

/// The gateway stopped once the question was closed and before the change
/// was undone.
#[tokio::test(flavor = "multi_thread")]
async fn a_no_stored_as_the_gateway_stopped_is_still_followed() {
    let gateway = started().await;
    choose(&gateway, gateway.agent("conversation"), "local:second").await;
    let [question] = gateway.waiting().await.try_into().unwrap();
    gateway
        .state
        .storage
        .decide_session_question(
            gateway.session_id,
            question.id,
            SessionQuestionDecision::Reject { reason: None },
        )
        .await
        .unwrap();
    gateway.started_again().await;
    let back = async || model_of(&gateway).await.as_deref() == Some("local:first");
    assert!(gateway.comes_to(back).await, "the agent's choice stands");
}

/// Deleting the conversation an agent changed a setting from leaves nobody to
/// ask, so the setting goes back.
#[tokio::test(flavor = "multi_thread")]
async fn a_change_goes_back_as_the_conversation_that_was_asked_is_deleted() {
    let gateway = started().await;
    let change = json!({"default_model": "local:second"});
    change_settings(&gateway, gateway.agent("settings"), change).await;
    crate::removal::delete_conversation(&gateway.state, gateway.session_id, &RouteCaller::PERSON)
        .await
        .unwrap();
    assert_eq!(gateway.state.active_config().models.default, "local:first");
}

/// A change whose question could not be put is not left standing unasked.
#[tokio::test(flavor = "multi_thread")]
async fn a_change_nobody_could_be_asked_about_does_not_stand() {
    let gateway = started().await;
    run_sql(
        &gateway,
        "CREATE TEMP TRIGGER no_question BEFORE INSERT ON main.approval_requests \
         BEGIN SELECT RAISE(FAIL, 'the disk is full'); END",
    )
    .await;
    let changed = crate::handlers::settings::change_settings(
        State(gateway.state.clone()),
        gateway.agent("settings"),
        Json(serde_json::from_value(json!({"change": {"default_model": "local:second"}})).unwrap()),
    )
    .await;
    assert!(changed.is_err(), "the agent is told that it did not stand");
    assert_eq!(gateway.state.active_config().models.default, "local:first");
    let chosen = crate::handlers::conversations::set_conversation_model(
        State(gateway.state.clone()),
        gateway.agent("conversation"),
        Path(gateway.session_id),
        Json(serde_json::from_value(json!({"model": "local:second"})).unwrap()),
    )
    .await;
    assert!(chosen.is_err());
    assert_ne!(model_of(&gateway).await.as_deref(), Some("local:second"));
}

/// Nothing is asked where the person switched questions off where the
/// conversation is, or as the installation was started.
#[tokio::test(flavor = "multi_thread")]
async fn a_change_is_not_asked_about_where_questions_are_switched_off() {
    let mut gateway = started().await;
    let mut started_with = gateway.state.config.clone();
    started_with.dangerously_skip_permissions = true;
    gateway.state.config = started_with;
    choose(&gateway, gateway.agent("conversation"), "local:second").await;
    assert!(gateway.waiting().await.is_empty());
}

/// Ask before changes overrides `dangerously_skip_permissions` for keep-change
/// confirmations too, honouring the conversation's actual choice (including
/// under No limits, and when the conversation differs from the scope default).
#[tokio::test(flavor = "multi_thread")]
async fn ask_before_changes_keeps_confirmations_when_questions_are_switched_off() {
    use swage_protocol::client::permission::{PermissionChoice, PermissionPreset};
    use swage_storage::store::SessionStore;

    // 1. Scope default has ask_before_changes=false, conversation itself has
    //    ask_before_changes=true (under No limits): both conversation model
    //    changes and settings edits still ask for confirmation.
    let mut gateway = started().await;
    let mut started_with = gateway.state.config.clone();
    started_with.dangerously_skip_permissions = true;
    started_with.ask_before_changes = false;
    gateway.state.config = started_with;
    let mut active = gateway.state.active_config();
    active.dangerously_skip_permissions = true;
    active.ask_before_changes = false;
    *gateway.state.runtime_config.write().unwrap() = active;
    gateway
        .storage
        .set_session_permission_preset(
            gateway.session_id,
            PermissionChoice {
                preset: PermissionPreset::Unrestricted,
                ask_before_changes: true,
            },
        )
        .await
        .unwrap();

    choose(&gateway, gateway.agent("conversation"), "local:second").await;
    assert_eq!(
        gateway.waiting().await.len(),
        1,
        "conversation model change must still ask when conversation has ask_before_changes=true"
    );
    change_settings(
        &gateway,
        gateway.agent("settings"),
        json!({"default_model": "local:second"}),
    )
    .await;
    assert_eq!(
        gateway.waiting().await.len(),
        2,
        "settings model change must still ask when conversation has ask_before_changes=true"
    );
    drop(gateway);

    // 2. Scope default has ask_before_changes=true, conversation itself has
    //    ask_before_changes=false: confirmations are skipped for that
    //    conversation.
    let mut gateway_off = started().await;
    let mut default_ask = gateway_off.state.config.clone();
    default_ask.dangerously_skip_permissions = true;
    default_ask.ask_before_changes = true;
    gateway_off.state.config = default_ask;
    let mut active_off = gateway_off.state.active_config();
    active_off.dangerously_skip_permissions = true;
    active_off.ask_before_changes = true;
    *gateway_off.state.runtime_config.write().unwrap() = active_off;
    gateway_off
        .storage
        .set_session_permission_preset(
            gateway_off.session_id,
            PermissionChoice {
                preset: PermissionPreset::Workspace,
                ask_before_changes: false,
            },
        )
        .await
        .unwrap();

    choose(
        &gateway_off,
        gateway_off.agent("conversation"),
        "local:second",
    )
    .await;
    change_settings(
        &gateway_off,
        gateway_off.agent("settings"),
        json!({"default_model": "local:second"}),
    )
    .await;
    assert!(
        gateway_off.waiting().await.is_empty(),
        "conversation with ask_before_changes=false still skips confirmations even when scope default is true"
    );
}

/// A linked chat runs on a model of its own. The people in it are the ones a
/// change of it cuts off, so they are asked, about their own chat.
#[tokio::test(flavor = "multi_thread")]
async fn a_change_of_a_linked_chats_model_is_asked_in_that_chat() {
    let gateway = started().await;
    let general = gateway.storage.general_scope().await.unwrap();
    let other = open_in(&gateway, general.id, swage_storage::SessionOrigin::Direct).await;
    link_a_chat(&gateway, other).await;
    let _ = crate::handlers::conversations::set_conversation_model(
        State(gateway.state.clone()),
        gateway.agent("conversation"),
        Path(other),
        Json(serde_json::from_value(json!({"model": "local:second"})).unwrap()),
    )
    .await
    .unwrap();
    let [question] = gateway.waiting().await.try_into().unwrap();
    assert_eq!(question.owner, QuestionOwner::Session(other));
    assert_eq!(sent(&gateway).await.len(), 1, "the chat was not asked");
}

/// The effort chosen for the conversation, which the agent's model did not
/// take, goes back with the model.
#[tokio::test(flavor = "multi_thread")]
async fn the_effort_the_person_chose_goes_back_with_the_model() {
    let gateway = started().await;
    let high = json!({"effort": "high"});
    crate::conversation_effort::set(
        &gateway.state,
        gateway.session_id,
        serde_json::from_value(high.clone()).unwrap(),
        RouteCaller::PERSON.config_change(),
    )
    .await
    .unwrap();
    choose(&gateway, gateway.agent("conversation"), "local:second").await;
    runs_out(&gateway).await;
    let effort = crate::conversation_effort::read(&gateway.state, gateway.session_id)
        .await
        .unwrap();
    assert_eq!(serde_json::to_value(effort).unwrap(), high);
}

#[tokio::test(flavor = "multi_thread")]
async fn stopping_the_settings_tool_during_a_save_keeps_the_question() {
    stopped_save(false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn stopping_the_provider_tool_during_a_save_keeps_the_question() {
    stopped_save(true).await;
}

async fn stopped_save(provider: bool) {
    use swage_tool::tool::Tool;

    let gateway = started().await;
    let path = gateway.state.config_root.join("config.toml");
    let (checking, checked) = crate::settings::config_write_pause::before_write(path.clone());
    let save = async {
        if provider {
            crate::tool::model_provider::ModelProviderTool
                .execute(
                    json!({
                        "action": "update", "provider": "local", "model": "local:second",
                        "make_default": true
                    }),
                    &gateway.context(),
                )
                .await
                .unwrap();
        } else {
            change_settings(
                &gateway,
                gateway.agent("settings"),
                json!({"default_model": "local:second", "voice": {"speech_model": "new-voice"}}),
            )
            .await;
        }
    };
    // A save is its caller's until its checks are done, and goes on by itself
    // from its first write.
    let resume = {
        let reached_write = async {
            checking.await.unwrap();
            let (writing, resume) = crate::settings::config_write_pause::before_write(path);
            checked.send(()).unwrap();
            writing.await.unwrap();
            resume
        };
        tokio::select! {
            resume = reached_write => resume,
            () = save => panic!("the save should still be writing"),
        }
    };
    resume.send(()).unwrap();
    drop(gateway.state.config_updates.lock().await);
    assert_eq!(model_of(&gateway).await.as_deref(), Some("local:second"));
    let waiting = gateway.waiting().await;
    assert_eq!(waiting.len(), 1);
    assert!(waiting[0].timeout_at.is_some());
    runs_out(&gateway).await;
    assert_eq!(model_of(&gateway).await.as_deref(), Some("local:first"));
    assert_eq!(
        gateway.state.active_config().runtime.voice.speech_model,
        None
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_changing_the_voice_cannot_undo_the_persons_concurrent_model_choice() {
    let gateway = started().await;
    let (writing, resume) = crate::settings::config_write_pause::before_write(
        gateway.state.config_root.join("config.toml"),
    );
    let mut person = Box::pin(change_settings(
        &gateway,
        RouteCaller::PERSON,
        json!({"default_model": "local:third"}),
    ));
    tokio::select! {
        result = writing => result.unwrap(),
        () = &mut person => panic!("the person's save should still be writing"),
    }
    let mut agent = Box::pin(change_settings(
        &gateway,
        gateway.agent("settings"),
        json!({"voice": {"speech_model": "new-voice"}}),
    ));
    assert!(futures::poll!(&mut agent).is_pending());
    resume.send(()).unwrap();
    tokio::join!(person, agent);
    assert_eq!(
        gateway
            .state
            .active_config()
            .runtime
            .voice
            .speech_model
            .as_deref(),
        Some("new-voice")
    );
    runs_out(&gateway).await;
    assert_eq!(model_of(&gateway).await.as_deref(), Some("local:third"));
    assert_eq!(
        gateway.state.active_config().runtime.voice.speech_model,
        None
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn stopping_a_model_choice_still_queued_leaves_the_conversation_alone() {
    let gateway = started().await;
    let editing = gateway
        .state
        .effort_changes
        .take_turn(gateway.session_id)
        .await;
    let mut choice = Box::pin(choose(
        &gateway,
        gateway.agent("conversation"),
        "local:second",
    ));
    assert!(futures::poll!(&mut choice).is_pending());
    drop(choice);
    drop(editing);
    drop(gateway.state.config_updates.lock().await);
    assert_eq!(chosen_model(&gateway).await, None);
    assert!(gateway.waiting().await.is_empty());
}

/// Settle the first question while its undo is still waiting for the
/// second writer. Neither change should survive two refusals.
async fn change_again_before_undo(conversation: bool, expired: bool) {
    let gateway = started().await;
    let change = async |model: &str| {
        if conversation {
            choose(&gateway, gateway.agent("conversation"), model).await;
        } else {
            change_settings(
                &gateway,
                gateway.agent("settings"),
                json!({"default_model": model, "voice": {"speech_model": model}}),
            )
            .await;
        }
    };
    change("local:second").await;
    let [first] = gateway.waiting().await.try_into().unwrap();
    let storage = &gateway.state.storage;
    if expired {
        gateway
            .runs_out_at(first.id, chrono::Utc::now() - Duration::seconds(1))
            .await;
        storage
            .refresh_session_question(gateway.session_id, first.id)
            .await
            .unwrap();
    } else {
        storage
            .decide_session_question(
                gateway.session_id,
                first.id,
                SessionQuestionDecision::Reject { reason: None },
            )
            .await
            .unwrap();
    }
    change("local:third").await;
    waiting::follow_up(&gateway.state, first.id).await;
    assert_eq!(model_of(&gateway).await.as_deref(), Some("local:third"));
    runs_out(&gateway).await;
    assert_eq!(model_of(&gateway).await.as_deref(), Some("local:first"));
    assert_eq!(chosen_model(&gateway).await, None);
    assert_eq!(
        gateway.state.active_config().runtime.voice.speech_model,
        None
    );
    assert!(gateway.waiting().await.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn saving_again_before_undo_does_not_restore_a_rejected_model_or_voice() {
    change_again_before_undo(false, false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn choosing_again_before_undo_does_not_restore_an_expired_conversation_model() {
    change_again_before_undo(true, true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_later_model_choice_offers_no_refused_voice_and_respects_a_kept_model() {
    for keep in [false, true] {
        let gateway = started().await;
        change_settings(
            &gateway,
            gateway.agent("settings"),
            json!({"default_model": "local:second", "voice": {"speech_model": "new-voice"}}),
        )
        .await;
        let [first] = gateway.waiting().await.try_into().unwrap();
        let decision = if keep {
            SessionQuestionDecision::Allow {
                alternative: None,
                scope: swage_protocol::client::question::AnswerScope::Once,
                remember: Vec::new(),
                reason: None,
            }
        } else {
            SessionQuestionDecision::Reject { reason: None }
        };
        gateway
            .state
            .storage
            .decide_session_question(gateway.session_id, first.id, decision)
            .await
            .unwrap();

        change_settings(
            &gateway,
            gateway.agent("settings"),
            json!({"default_model": "local:third"}),
        )
        .await;
        waiting::follow_up(&gateway.state, first.id).await;
        let [later] = gateway.waiting().await.try_into().unwrap();
        assert!(!later.prompt.contains("new-voice"), "{}", later.prompt);
        runs_out(&gateway).await;
        let now = gateway.state.active_config();
        assert_eq!(
            now.models.default,
            if keep { "local:second" } else { "local:first" }
        );
        assert_eq!(
            now.runtime.voice.speech_model.as_deref(),
            keep.then_some("new-voice")
        );
    }
}
