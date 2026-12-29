//! The orders in which saves, answers and undos can come.

use super::*;
use crate::config_change::AgentCaller;

/// Store that the person did not keep what the one open question asks about,
/// with nothing done about it yet.
async fn refused(gateway: &Fixture) -> ApprovalRequest {
    let [question] = gateway.waiting().await.try_into().unwrap();
    let reject = SessionQuestionDecision::Reject { reason: None };
    gateway
        .state
        .storage
        .decide_session_question(gateway.session_id, question.id, reject)
        .await
        .unwrap();
    question
}

/// Both ways of changing a model: the conversation's own, and the default.
async fn change_model(gateway: &Fixture, own: bool, caller: RouteCaller, model: &str) {
    if own {
        choose(gateway, caller, model).await;
    } else {
        change_settings(gateway, caller, json!({ "default_model": model })).await;
    }
}

fn by_agent(gateway: &Fixture) -> RouteCaller {
    gateway.agent("settings")
}

#[tokio::test(flavor = "multi_thread")]
async fn the_agents_model_picked_by_the_person_is_what_a_later_change_goes_back_to() {
    for own in [true, false] {
        let gateway = started().await;
        change_model(&gateway, own, by_agent(&gateway), "local:second").await;
        change_model(&gateway, own, RouteCaller::PERSON, "local:second").await;
        assert!(
            gateway.waiting().await.is_empty(),
            "the person has settled it"
        );
        change_model(&gateway, own, by_agent(&gateway), "local:third").await;
        runs_out(&gateway).await;
        assert_eq!(model_of(&gateway).await.as_deref(), Some("local:second"));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_change_the_person_keeps_stands_past_an_earlier_refusal_not_yet_followed() {
    for own in [true, false] {
        let gateway = started().await;
        change_model(&gateway, own, by_agent(&gateway), "local:second").await;
        let first = refused(&gateway).await;
        change_model(&gateway, own, by_agent(&gateway), "local:third").await;
        let [second] = gateway.waiting().await.try_into().unwrap();
        answer(&gateway, second.id, "approved").await;
        waiting::follow_up(&gateway.state, first.id).await;
        gateway.started_again().await;
        assert_eq!(model_of(&gateway).await.as_deref(), Some("local:third"));
        assert!(gateway.told().await.is_empty(), "nothing was undone");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn what_the_person_picks_after_saying_no_stands_though_it_is_the_agents_model() {
    for own in [true, false] {
        let gateway = started().await;
        change_model(&gateway, own, by_agent(&gateway), "local:second").await;
        let first = refused(&gateway).await;
        change_model(&gateway, own, RouteCaller::PERSON, "local:second").await;
        waiting::follow_up(&gateway.state, first.id).await;
        assert_eq!(model_of(&gateway).await.as_deref(), Some("local:second"));
    }
}

/// An undo is over as it puts the values back, whether or not anybody could
/// be told: what is chosen later is never taken for what was undone.
#[tokio::test(flavor = "multi_thread")]
async fn an_undo_nobody_could_be_told_of_is_told_later_and_not_made_again() {
    for own in [true, false] {
        let gateway = started().await;
        change_model(&gateway, own, by_agent(&gateway), "local:second").await;
        run_sql(
            &gateway,
            "CREATE TEMP TRIGGER untold BEFORE INSERT ON main.messages \
             BEGIN SELECT RAISE(FAIL, 'the disk is full'); END",
        )
        .await;
        runs_out(&gateway).await;
        assert_eq!(model_of(&gateway).await.as_deref(), Some("local:first"));
        change_model(&gateway, own, RouteCaller::PERSON, "local:second").await;

        run_sql(&gateway, "DROP TRIGGER untold").await;
        gateway.started_again().await;
        let told = async || !gateway.told().await.is_empty();
        assert!(
            gateway.comes_to(told).await,
            "the person is told in the end"
        );
        assert_eq!(model_of(&gateway).await.as_deref(), Some("local:second"));
        gateway.started_again().await;
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert_eq!(gateway.told().await.len(), 1, "told once");
    }
}

/// A second agent changes a conversation whose model is already being asked
/// about: one question is left, about what answers there now.
#[tokio::test(flavor = "multi_thread")]
async fn another_agents_change_of_the_conversation_is_what_is_asked_about() {
    let gateway = started().await;
    choose(&gateway, gateway.agent("conversation"), "local:second").await;
    let general = gateway.storage.general_scope().await.unwrap();
    let elsewhere = gateway
        .storage
        .create_session(swage_storage::fixtures::new_session(general.id))
        .await
        .unwrap();
    let other: RouteCaller = AgentCaller {
        tool: "conversation",
        session_id: elsewhere.id,
        agent_id: elsewhere.agent_id.as_str().into(),
        turn_id: None,
        access: None,
        reply_control: None,
    }
    .into();
    choose(&gateway, other, "local:third").await;
    let [question] = gateway.waiting().await.try_into().unwrap();
    assert_eq!(question.owner, QuestionOwner::Session(gateway.session_id));
    assert!(
        question.prompt.contains("local:third"),
        "{}",
        question.prompt
    );
    assert!(
        !question.prompt.contains("local:second"),
        "{}",
        question.prompt
    );
    runs_out(&gateway).await;
    assert_eq!(model_of(&gateway).await.as_deref(), Some("local:first"));
}

/// Changing the voice leaves the time the person has to answer about the
/// model as it was, also where one question had asked about both.
#[tokio::test(flavor = "multi_thread")]
async fn a_later_change_of_the_voice_leaves_the_model_its_own_deadline() {
    let voice = |name: &str| json!({"voice": {"speech_model": name}});
    let model = json!({"default_model": "local:second"});
    let both = json!({"default_model": "local:second", "voice": {"speech_model": "early-voice"}});
    for first in [model, both] {
        let gateway = started().await;
        change_settings(&gateway, by_agent(&gateway), first).await;
        let [asked] = gateway.waiting().await.try_into().unwrap();
        let soon = chrono::Utc::now() + Duration::minutes(2);
        gateway.runs_out_at(asked.id, soon).await;
        change_settings(&gateway, by_agent(&gateway), voice("late-voice")).await;

        let mut open = gateway.waiting().await;
        assert_eq!(open.len(), 2);
        open.sort_by_key(|question| question.timeout_at);
        let [about_model, about_voice] = open.try_into().unwrap();
        assert_eq!(about_model.id, asked.id);
        assert_eq!(about_model.timeout_at, Some(soon));
        assert!(about_model.prompt.contains("local:second"));
        assert!(
            !about_model.prompt.contains("voice"),
            "{}",
            about_model.prompt
        );
        assert!(
            !about_voice.prompt.contains("local:"),
            "{}",
            about_voice.prompt
        );

        answer(&gateway, about_model.id, "rejected").await;
        let now = gateway.state.active_config();
        assert_eq!(now.models.default, "local:first");
        assert_eq!(
            now.runtime.voice.speech_model.as_deref(),
            Some("late-voice")
        );
        answer(&gateway, about_voice.id, "rejected").await;
        assert_eq!(
            gateway.state.active_config().runtime.voice.speech_model,
            None
        );
    }
}

/// An agent that calls its own choice of default Swage's has still chosen it.
#[tokio::test(flavor = "multi_thread")]
async fn a_default_an_agent_picks_is_not_taken_for_swages_choice() {
    let gateway = started().await;
    let change = json!({"default_model": "local:third", "default_model_automatic": true});
    change_settings(&gateway, by_agent(&gateway), change).await;
    gateway.say("Keep it").await;
    let now = gateway.state.active_config();
    assert_eq!(now.models.default, "local:third");
    assert!(!now.models.default_is_automatic());
}

/// Swage's own earlier choice, once it is back, follows what is offered.
#[tokio::test(flavor = "multi_thread")]
async fn a_default_back_as_swages_choice_follows_what_is_offered() {
    let gateway = started().await;
    let to_swage = json!({"default_model_automatic": true});
    change_settings(&gateway, RouteCaller::PERSON, to_swage).await;
    let change = json!({"default_model": "local:third"});
    change_settings(&gateway, by_agent(&gateway), change).await;
    runs_out(&gateway).await;
    assert_eq!(model_of(&gateway).await.as_deref(), Some("local:first"));
    let off = json!({"models": {"local:first": {"offered": false}}});
    change_settings(&gateway, RouteCaller::PERSON, off).await;
    let now = gateway.state.active_config();
    assert!(now.models.default_is_automatic());
    assert!(["local:second", "local:third"].contains(&now.models.default.as_str()));
}

/// Swage reading what a provider lists chooses nothing for the person, so
/// their question stays and a no still goes back to what they had.
#[tokio::test(flavor = "multi_thread")]
async fn a_listing_read_meanwhile_is_nobodys_choice() {
    let gateway = started().await;
    let change = json!({"default_model": "local:second"});
    change_settings(&gateway, by_agent(&gateway), change).await;
    let endpoint = gateway.state.active_config().providers.entries["local"].clone();
    let listing: Vec<_> = ["first-wire", "second-wire", "new-wire"]
        .into_iter()
        .map(|id| serde_json::from_value(json!({ "id": id })).unwrap())
        .collect();
    crate::settings::listing_refresh::follow_listing(
        &gateway.state,
        &crate::provider_keys::ProviderKeys::new(&gateway.state.secret_manager),
        gateway.state.listing_reads.begin(),
        "local",
        &endpoint,
        &listing,
    )
    .await
    .unwrap();
    runs_out(&gateway).await;
    assert_eq!(model_of(&gateway).await.as_deref(), Some("local:first"));
}

/// A page that lists what waits finds the time up, and is closed before the
/// change has gone back.
#[tokio::test(flavor = "multi_thread")]
async fn an_expiry_is_finished_though_the_page_that_found_it_is_closed() {
    let gateway = started().await;
    choose(&gateway, by_agent(&gateway), "local:second").await;
    let [question] = gateway.waiting().await.try_into().unwrap();
    let past = chrono::Utc::now() - Duration::seconds(1);
    gateway.runs_out_at(question.id, past).await;
    // Hold up the undo while the page goes.
    let saving = gateway.state.config_updates.lock().await;
    let listing = crate::handlers::approvals::list_approvals(
        State(gateway.state.clone()),
        axum::extract::Query(serde_json::from_value(json!({})).unwrap()),
    );
    let left = tokio::time::timeout(std::time::Duration::from_millis(500), listing).await;
    assert!(left.is_err(), "the page still waits for the undo");
    drop(saving);
    let back = async || model_of(&gateway).await.as_deref() == Some("local:first");
    assert!(gateway.comes_to(back).await, "the agent's choice stands");
    let told = async || !gateway.told().await.is_empty();
    assert!(gateway.comes_to(told).await, "the person is told");
}

/// A value that is no longer what the agent made it, such as one edited in
/// the file by hand, is left alone.
#[tokio::test(flavor = "multi_thread")]
async fn a_value_edited_by_hand_since_is_left_alone() {
    let gateway = started().await;
    let change = json!({"default_model": "local:second", "voice": {"speech_model": "agents"}});
    change_settings(&gateway, by_agent(&gateway), change).await;
    let mut config = gateway.state.active_config();
    config.models.default = "local:third".into();
    let tools = crate::tool::ToolDispatcher::allow_all(vec![]);
    gateway
        .state
        .replace_runtime(config, gateway.state.active_provider(), tools);
    runs_out(&gateway).await;
    let now = gateway.state.active_config();
    assert_eq!(now.models.default, "local:third");
    assert_eq!(now.runtime.voice.speech_model, None);
}

/// The gateway stops once the change is in the file, and before anybody
/// could be asked about it.
#[tokio::test(flavor = "multi_thread")]
async fn a_change_saved_as_the_gateway_stopped_is_undone_as_it_starts() {
    let gateway = started().await;
    let to_swage = json!({"default_model_automatic": true});
    change_settings(&gateway, RouteCaller::PERSON, to_swage).await;
    let root = gateway.state.config_root.clone();
    // Written after `config.toml`, and before the change is in force.
    let (reached, _resume) =
        crate::settings::config_write_pause::before_write(swage_config::ModelListings::path(&root));
    let (state, agent) = (gateway.state.clone(), by_agent(&gateway));
    let stopping = tokio::runtime::Runtime::new().unwrap();
    stopping.spawn(async move {
        let change = json!({"change": {"default_model": "local:third"}});
        let _ = crate::handlers::settings::change_settings(
            State(state),
            agent,
            Json(serde_json::from_value(change).unwrap()),
        )
        .await;
    });
    reached.await.unwrap();
    stopping.shutdown_background();
    let loaded = swage_config::load_running_config_from(&root).unwrap();
    assert_eq!(
        loaded.models.default, "local:third",
        "the file has the change"
    );

    let next = AppState::new_with_config_root(
        gateway.storage.clone(),
        gateway.storage.clone(),
        gateway.state.active_provider(),
        loaded,
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
        root.clone(),
    );
    crate::question::deadline::restore_timers(&next)
        .await
        .unwrap();
    let told = async || !gateway.told().await.is_empty();
    assert!(gateway.comes_to(told).await, "the person is told");
    let now = next.active_config();
    assert_eq!(now.models.default, "local:first");
    assert!(now.models.default_is_automatic());
    let saved = swage_config::load_running_config_from(&root).unwrap();
    assert_eq!(saved.models.default, "local:first");
    assert!(gateway.waiting().await.is_empty());
}
