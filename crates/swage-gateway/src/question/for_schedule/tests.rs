use serde_json::json;

use super::*;
use crate::question::fixture::{Fixture, started};
use crate::tool::Tool;
use crate::tool::schedule::ScheduleTool;

async fn call(gateway: &Fixture, params: Value) -> Value {
    ScheduleTool
        .execute(params, &gateway.context())
        .await
        .unwrap()
}

async fn made(gateway: &Fixture, needs: &[&str]) -> Value {
    let params = json!({
        "action": "create",
        "message": "Back up the photos",
        "timing": "every",
        "every": "every 1 days",
        "session": "fresh",
        "agent_id": gateway.agent_id,
        "runs_need": needs,
    });
    call(gateway, params).await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_schedule_asks_once_for_all_its_runs_need_and_keeps_it_when_reworded() {
    let gateway = started().await;
    let made = made(&gateway, &["administrator", "login:Bank", "administrator"]).await;
    assert_eq!(made["asked_for"], json!(["administrator", "login:Bank"]));
    let [question] = gateway.waiting().await.try_into().unwrap();
    for part in ["“Back up the photos”", "administrator rights", "“Bank”"] {
        assert!(question.prompt.contains(part), "{}", question.prompt);
    }

    gateway.say("yes").await;
    assert!(gateway.waiting().await.is_empty());
    let id: Uuid = serde_json::from_value(made["schedule"]["id"].clone()).unwrap();
    let theirs = |schedule_id| QuestionPlace {
        session_id: Uuid::new_v4(),
        schedule_id,
        ..Default::default()
    };
    let covers = async |place: QuestionPlace| {
        gateway
            .state
            .storage
            .remembered_answers(place)
            .await
            .unwrap()
            .len()
    };
    assert_eq!(covers(theirs(Some(id))).await, 2);
    assert_eq!(covers(theirs(None)).await, 0);

    // Reworded, it keeps both and the person is told so; asked again for
    // what it has, it puts no question.
    let changed = call(
        &gateway,
        json!({
            "action": "update",
            "schedule_id": id,
            "message": "Back up the photos and the letters",
            "runs_need": ["administrator"],
        }),
    )
    .await;
    assert_eq!(changed["schedule"]["allowed"].as_array().unwrap().len(), 2);
    assert!(changed.get("asked_for").is_none());
    assert!(gateway.waiting().await.is_empty());
    let told = gateway.told().await;
    let notice = told.last().unwrap();
    assert!(notice.contains("keeps what you allowed it"), "{notice}");
    assert!(notice.contains("administrator rights"), "{notice}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_schedule_asks_for_nothing_that_waits_for_no_yes() {
    let gateway = started().await;
    let mut config = gateway.state.runtime_config.write().unwrap().clone();
    config.permission_preset =
        swage_protocol::client::permission::PermissionPreset::TakesWhatItNeeds;
    *gateway.state.runtime_config.write().unwrap() = config;
    let made = made(&gateway, &["login:Library"]).await;
    assert!(made.get("asked_for").is_none(), "{made}");
    assert!(gateway.waiting().await.is_empty());
}
