use axum::extract::State;
use swage_protocol::client::settings::SettingsChangeRequest;
use swage_storage::SessionStore;

use super::*;
use crate::error::{Json, Path};
use crate::question::fixture::{Fixture, started};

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

async fn model_of(gateway: &Fixture) -> Option<String> {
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

    // What the person chose themselves meanwhile stands.
    choose(&gateway, gateway.agent("conversation"), "local:second").await;
    choose(&gateway, RouteCaller::PERSON, "local:third").await;
    runs_out(&gateway).await;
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
