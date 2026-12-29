//! What an answer depends on besides the choice of a model: its provider,
//! the model behind its name, and whether it is offered.

use serde_json::Map;

use super::*;

/// The key the provider `id` is reached with, as the gateway would send it.
async fn key_of(gateway: &Fixture, id: &str) -> Option<String> {
    let endpoint = gateway.state.active_config().providers.entries[id].clone();
    let reference = endpoint.api_key_secret_ref?;
    let resolved = gateway.state.secret_manager.resolve(&reference).await;
    Some(resolved.unwrap().value)
}

fn address_of(gateway: &Fixture, id: &str) -> Option<String> {
    gateway.state.active_config().providers.entries[id]
        .base_url
        .clone()
}

const FIRST: &str = "http://127.0.0.1:65535/v1";

#[tokio::test(flavor = "multi_thread")]
async fn a_new_address_of_the_provider_that_answers_goes_back() {
    let gateway = started().await;
    let elsewhere = "http://127.0.0.1:65535/hidden-in-the-path/v1";
    let change = json!({"providers": {"local": {"base_url": elsewhere}}});
    change_settings(&gateway, gateway.agent("settings"), change).await;
    assert_eq!(address_of(&gateway, "local").as_deref(), Some(elsewhere));
    let [question] = gateway.waiting().await.try_into().unwrap();
    assert!(question.prompt.contains("127.0.0.1"), "{}", question.prompt);
    // Some providers take a key in the path of their address.
    assert!(!question.prompt.contains("hidden"), "{}", question.prompt);
    runs_out(&gateway).await;
    assert_eq!(address_of(&gateway, "local").as_deref(), Some(FIRST));
    assert_eq!(gateway.told().await.len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_key_of_the_provider_that_answers_goes_back_to_the_old_one() {
    for keep in [false, true] {
        let gateway = started().await;
        let _key = crate::secret::tests::with_secret_env().await;
        let with_key = |key: &str| json!({"providers": {"local": {"api_key": key}}});
        change_settings(&gateway, RouteCaller::PERSON, with_key("the-persons-key")).await;
        change_settings(
            &gateway,
            gateway.agent("settings"),
            with_key("the-agents-key"),
        )
        .await;
        assert_eq!(
            key_of(&gateway, "local").await.as_deref(),
            Some("the-agents-key")
        );
        let events = gateway.state.storage.list_audit_events().await.unwrap();
        assert!(
            events.iter().any(|event| {
                event.event_kind == "created" && event.session_id == Some(gateway.session_id)
            }),
            "the key is recorded as stored by the agent"
        );
        let [question] = gateway.waiting().await.try_into().unwrap();
        let stored = format!("{question:?}");
        let answered = if keep { "approved" } else { "rejected" };
        answer(&gateway, question.id, answered).await;
        let told = gateway.told().await.concat();
        let audit = format!("{:?}", gateway.state.storage.list_audit_events().await);
        for shown in [stored, told, audit] {
            assert!(!shown.contains("the-agents-key"), "{shown}");
            assert!(!shown.contains("the-persons-key"), "{shown}");
        }
        assert_eq!(
            key_of(&gateway, "local").await.as_deref(),
            Some(if keep {
                "the-agents-key"
            } else {
                "the-persons-key"
            })
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn another_model_behind_the_name_that_answers_goes_back() {
    let gateway = started().await;
    // Behind the default, and behind the model chosen for the conversation.
    choose(&gateway, RouteCaller::PERSON, "local:second").await;
    for name in ["local:first", "local:second"] {
        let behind = |config: &ResolvedConfig| config.models.entries[name].model_id.clone();
        let before = behind(&gateway.state.active_config());
        let change = json!({"models": {name: {"model_id": "another-wire"}}});
        change_settings(&gateway, gateway.agent("settings"), change).await;
        assert_eq!(behind(&gateway.state.active_config()), "another-wire");
        let [question] = gateway.waiting().await.try_into().unwrap();
        assert!(
            question.prompt.contains("another-wire"),
            "{}",
            question.prompt
        );
        runs_out(&gateway).await;
        assert_eq!(behind(&gateway.state.active_config()), before);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn what_nothing_answers_through_is_not_asked_about() {
    let gateway = started().await;
    let change = json!({"models": {"local:third": {"model_id": "another-wire"}}});
    change_settings(&gateway, gateway.agent("settings"), change).await;
    assert!(gateway.waiting().await.is_empty());
}

/// The old default is switched off, or removed, by the edit that moves the
/// default off it.
#[tokio::test(flavor = "multi_thread")]
async fn the_old_default_taken_away_with_the_change_goes_back_whole() {
    for taken_away in [json!({"offered": false}), Value::Null] {
        let gateway = started().await;
        let titled = json!({"models": {"local:first": {"aliases": ["usual"]}}});
        change_settings(&gateway, RouteCaller::PERSON, titled).await;
        let before = gateway.state.active_config();
        let change = json!({
            "default_model": "local:second",
            "models": {"local:first": taken_away},
            "voice": {"speech_model": "new-voice"},
        });
        change_settings(&gateway, gateway.agent("settings"), change).await;
        assert!(
            !gateway
                .state
                .active_config()
                .models
                .entries
                .contains_key("local:first")
        );
        runs_out(&gateway).await;
        let now = gateway.state.active_config();
        assert_eq!(now.models.default, "local:first");
        assert_eq!(
            now.models.entries["local:first"],
            before.models.entries["local:first"]
        );
        assert_eq!(now.runtime.voice.speech_model, None);
    }
}

/// The old default is taken away by a second edit, which has a question of
/// its own. A no to the first takes what it needs of the second back with it.
#[tokio::test(flavor = "multi_thread")]
async fn the_old_default_taken_away_since_goes_back_with_the_default() {
    let gateway = started().await;
    let agent = || gateway.agent("settings");
    change_settings(&gateway, agent(), json!({"default_model": "local:second"})).await;
    let [first] = gateway.waiting().await.try_into().unwrap();
    change_settings(&gateway, agent(), json!({"models": {"local:first": null}})).await;
    answer(&gateway, first.id, "rejected").await;
    assert_eq!(model_of(&gateway).await.as_deref(), Some("local:first"));
    assert!(gateway.waiting().await.is_empty());
}

/// The provider of the old default goes with it.
#[tokio::test(flavor = "multi_thread")]
async fn a_provider_removed_with_its_models_goes_back() {
    let gateway = started().await;
    let other = json!({
        "providers": {"other": {"protocol": "openai", "base_url": "http://127.0.0.1:65534/v1"}},
        "models": {"other:model": {
            "provider_id": "other", "model_id": "other-wire", "aliases": [],
        }},
        "default_model": "other:model",
    });
    change_settings(&gateway, RouteCaller::PERSON, other).await;
    let change = json!({
        "providers": {"other": null},
        "models": {"other:model": null},
        "default_model": "local:second",
    });
    change_settings(&gateway, gateway.agent("settings"), change).await;
    runs_out(&gateway).await;
    let now = gateway.state.active_config();
    assert_eq!(now.models.default, "other:model");
    assert_eq!(now.models.entries["other:model"].model_id, "other-wire");
    assert_eq!(
        address_of(&gateway, "other").as_deref(),
        Some("http://127.0.0.1:65534/v1")
    );
}

/// The model cannot go back, since the person has removed the one before. The
/// voice goes back all the same, and the person and their chat are told what
/// stays. It is not tried again.
#[tokio::test(flavor = "multi_thread")]
async fn a_value_that_cannot_go_back_is_told_of_and_holds_up_no_other() {
    let gateway = started().await;
    link_a_chat(&gateway, gateway.session_id).await;
    let change = json!({"default_model": "local:second", "voice": {"speech_model": "new-voice"}});
    change_settings(&gateway, gateway.agent("settings"), change).await;
    let removed = json!({"models": {"local:first": null}});
    change_settings(&gateway, RouteCaller::PERSON, removed).await;
    let [question] = gateway.waiting().await.try_into().unwrap();
    let sent_before = sent(&gateway).await.len();
    runs_out(&gateway).await;
    let now = gateway.state.active_config();
    assert_eq!(now.models.default, "local:second");
    assert_eq!(now.runtime.voice.speech_model, None);
    let told = gateway.told().await;
    let [told] = told.as_slice() else {
        panic!("told more than once: {told:?}");
    };
    for part in [
        "local:second",
        "local:first",
        "no longer offered",
        "Settings",
    ] {
        assert!(told.contains(part), "{told}");
    }
    let sent = sent(&gateway).await;
    assert_eq!(sent.len(), sent_before + 1, "the chat is told too");
    assert!(sent.last().unwrap().contains("local:second"), "{sent:?}");

    let again = json!({"models": {"local:first": {
        "provider_id": "local", "model_id": "first-wire", "aliases": [],
    }}});
    change_settings(&gateway, RouteCaller::PERSON, again).await;
    waiting::follow_up(&gateway.state, question.id).await;
    gateway.started_again().await;
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert_eq!(model_of(&gateway).await.as_deref(), Some("local:second"));
}

/// The same for the model of the conversation itself.
#[tokio::test(flavor = "multi_thread")]
async fn a_conversations_model_that_cannot_go_back_is_told_of() {
    let gateway = started().await;
    choose(&gateway, RouteCaller::PERSON, "local:third").await;
    choose(&gateway, gateway.agent("conversation"), "local:second").await;
    let removed = json!({"models": {"local:third": null}});
    change_settings(&gateway, RouteCaller::PERSON, removed).await;
    runs_out(&gateway).await;
    assert_eq!(model_of(&gateway).await.as_deref(), Some("local:second"));
    let told = gateway.told().await.concat();
    for part in ["local:second", "local:third", "no longer offered"] {
        assert!(told.contains(part), "{told}");
    }
}

/// The model behind a name moved to another provider in one edit, and its
/// earlier provider was removed in the next. A no to the first takes both back.
#[tokio::test(flavor = "multi_thread")]
async fn a_provider_removed_since_goes_back_with_the_model_it_served() {
    let gateway = started().await;
    let other = json!({
        "providers": {"other": {"protocol": "openai", "base_url": "http://127.0.0.1:65534/v1"}},
    });
    change_settings(&gateway, RouteCaller::PERSON, other).await;
    let moved: Map<_, _> = ["local:first", "local:second", "local:third"]
        .into_iter()
        .map(|name| (name.to_owned(), json!({"provider_id": "other"})))
        .collect();
    let agent = || gateway.agent("settings");
    change_settings(&gateway, agent(), json!({ "models": moved })).await;
    let [first] = gateway.waiting().await.try_into().unwrap();
    let removed = json!({"providers": {"local": null}, "default_provider": "other"});
    change_settings(&gateway, agent(), removed).await;
    answer(&gateway, first.id, "rejected").await;
    let now = gateway.state.active_config();
    assert_eq!(now.models.entries["local:first"].provider_id, "local");
    assert_eq!(address_of(&gateway, "local").as_deref(), Some(FIRST));
}
