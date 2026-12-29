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

/// Store a login called `name`, and give its id.
async fn store_login(gateway: &Fixture, name: &str, waits_for_yes: bool) -> Uuid {
    gateway
        .state
        .secret_manager
        .create_secret(crate::secret::CreateSecretRequest {
            name: name.into(),
            material_kind: "password".into(),
            owner_kind: "operator".into(),
            backend_kind: "managed".into(),
            scope_kind: "global".into(),
            scope_id: None,
            metadata: None,
            value: Some(format!("the value of {name}")),
            external_reference: None,
            details: swage_protocol::hosting::LoginDetails {
                waits_for_yes,
                ..Default::default()
            },
        })
        .await
        .unwrap()
        .id
}

#[tokio::test(flavor = "multi_thread")]
async fn a_schedule_asks_once_for_all_its_runs_need_and_keeps_it_when_reworded() {
    let _key = crate::secret::tests::with_secret_env().await;
    let gateway = started().await;
    store_login(&gateway, "Bank", true).await;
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
    let _key = crate::secret::tests::with_secret_env().await;
    let gateway = started().await;
    store_login(&gateway, "Library", false).await;
    let mut config = gateway.state.runtime_config.write().unwrap().clone();
    config.permission_preset =
        swage_protocol::client::permission::PermissionPreset::TakesWhatItNeeds;
    *gateway.state.runtime_config.write().unwrap() = config;
    let made = made(&gateway, &["login:Library"]).await;
    assert!(made.get("asked_for").is_none(), "{made}");
    assert!(gateway.waiting().await.is_empty());
}

fn id_of(made: &Value) -> Uuid {
    serde_json::from_value(made["schedule"]["id"].clone()).unwrap()
}

fn weekly_checks(gateway: &Fixture, commands: Value) -> Value {
    json!({
        "action": "create",
        "message": "Weekly machine checks",
        "timing": "every",
        "every": "every 7 days",
        "session": "fresh",
        "agent_id": gateway.agent_id,
        "administrator_commands": commands,
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn one_yes_covers_the_exact_commands_on_each_machine_without_granting_the_logins() {
    let _key = crate::secret::tests::with_secret_env().await;
    let gateway = started().await;
    let attic = store_login(&gateway, "Attic", true).await;
    let study = store_login(&gateway, "Study", true).await;
    let commands = json!([
        {"machine": "nas.invalid", "login": "login:Attic", "command": ["/usr/bin/true"]},
        {"machine": "nas.invalid", "login": "login:Attic", "command": ["/usr/bin/true", "second check"]},
        {"machine": "desk.invalid", "login": "login:Study", "command": ["/usr/bin/true"]},
        {"machine": "nas.invalid", "login": "login:Attic", "command": ["/usr/bin/true"]}
    ]);
    let made = call(&gateway, weekly_checks(&gateway, commands.clone())).await;
    assert_eq!(made["asked_for"].as_array().unwrap().len(), 3);
    let [question] = gateway.waiting().await.try_into().unwrap();
    assert!(
        !serde_json::to_string(&question)
            .unwrap()
            .contains("the value of ")
    );
    assert!(!made.to_string().contains("the value of "));

    gateway.say("yes").await;
    let kept = allowed(&gateway.state, id_of(&made)).await.unwrap();
    assert_eq!(kept.len(), 3);
    for command in commands.as_array().unwrap() {
        let need = crate::tool::administrator::declaration(&gateway.state, command)
            .await
            .unwrap();
        assert!(
            kept.iter()
                .any(|answer| answer.covers(&QuestionSubject::for_resource(&need)))
        );
    }
    for (name, id) in [("Attic", attic), ("Study", study)] {
        let login = Resource::here(ResourceItem::Login {
            name: name.into(),
            id: Some(id),
        });
        assert!(
            !kept
                .iter()
                .any(|answer| answer.covers(&QuestionSubject::for_resource(&login)))
        );
    }
    let changed = crate::tool::administrator::declaration(
        &gateway.state,
        &json!({
            "machine": "nas.invalid", "login": "login:Attic", "command": ["/usr/bin/true", "third check"]
        }),
    )
    .await
    .unwrap();
    assert!(
        !kept
            .iter()
            .any(|answer| answer.covers(&QuestionSubject::for_resource(&changed)))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn allowing_any_command_for_a_schedule_still_requires_the_same_machine_and_login() {
    let _key = crate::secret::tests::with_secret_env().await;
    let gateway = started().await;
    store_login(&gateway, "Attic", true).await;
    store_login(&gateway, "Study", true).await;
    let archive = store_login(&gateway, "Archive", true).await;
    let made = made(&gateway, &["login:Archive"]).await;
    let id = id_of(&made);
    let update = async |commands: Value| {
        let params = json!({
            "action": "update", "schedule_id": id, "administrator_commands": commands
        });
        call(&gateway, params).await
    };
    update(json!([
        {"machine": "nas.invalid", "login": "login:Attic", "command": ["/usr/bin/true"]},
        {"login": "login:Study", "command": ["/usr/bin/true"]}
    ]))
    .await;
    let [question] = gateway.waiting().await.try_into().unwrap();
    let decision = serde_json::from_value(json!({
        "decision": "approved", "scope": "schedule", "alternative": 0
    }))
    .unwrap();
    crate::approval_scope::decide_approval(&gateway.state, &question, decision)
        .await
        .unwrap();
    let kept = allowed(&gateway.state, id).await.unwrap();
    assert_eq!(kept.len(), 3);
    assert!(kept.contains(&QuestionSubject::Resource {
        resource: Resource::here(ResourceItem::Login {
            name: "Archive".into(),
            id: Some(archive),
        }),
    }));

    let changed = update(json!([
        {"machine": "nas.invalid", "login": "login:Attic", "command": ["/usr/bin/true", "again"]},
        {"login": "login:Study", "command": ["/usr/bin/true", "again"]}
    ]))
    .await;
    assert!(changed.get("asked_for").is_none());
    assert!(gateway.waiting().await.is_empty());

    let changed = update(json!([
        {"machine": "desk.invalid", "login": "login:Attic", "command": ["/usr/bin/true"]},
        {"machine": "nas.invalid", "login": "login:Study", "command": ["/usr/bin/true"]}
    ]))
    .await;
    assert_eq!(changed["asked_for"].as_array().unwrap().len(), 2);
    assert_eq!(gateway.waiting().await.len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn invalid_administrator_declarations_leave_schedules_and_questions_untouched() {
    let gateway = started().await;
    let storage = &gateway.state.storage;
    let context = gateway.context();
    for invalid in [
        json!({"command": ["/usr/bin/true"]}),
        json!([{"command": []}]),
        json!([
            {"command": ["/usr/bin/true"]},
            {"command": ["/usr/bin/true"], "login": "login:Missing"}
        ]),
    ] {
        let create = weekly_checks(&gateway, invalid);
        assert!(ScheduleTool.execute(create, &context).await.is_err());
    }
    assert!(storage.list_schedules().await.unwrap().is_empty());

    let made = made(&gateway, &[]).await;
    let update = json!({
        "action": "update", "schedule_id": id_of(&made), "message": "Changed",
        "administrator_commands": [{"command": ["/usr/bin/true"], "login": "login:Missing"}]
    });
    assert!(ScheduleTool.execute(update, &context).await.is_err());
    let stored = storage.get_schedule(id_of(&made)).await.unwrap().unwrap();
    assert_eq!(stored.message, made["schedule"]["message"]);
    assert!(gateway.waiting().await.is_empty());
}

/// A schedule that needs more, or says something else, while its question is
/// open has one question still, which asks for what it needs now.
#[tokio::test(flavor = "multi_thread")]
async fn a_schedule_changed_before_the_answer_is_asked_about_once_as_it_now_is() {
    let _key = crate::secret::tests::with_secret_env().await;
    let gateway = started().await;
    store_login(&gateway, "Bank", true).await;
    let made = made(&gateway, &["administrator"]).await;
    let change = json!({
        "action": "update",
        "schedule_id": id_of(&made),
        "message": "Back up the letters",
        "runs_need": ["login:Bank"],
    });
    call(&gateway, change).await;
    let [question] = gateway.waiting().await.try_into().unwrap();
    for part in ["“Back up the letters”", "administrator rights", "“Bank”"] {
        assert!(question.prompt.contains(part), "{}", question.prompt);
    }
    gateway.say("yes").await;
    assert_eq!(
        allowed(&gateway.state, id_of(&made)).await.unwrap().len(),
        2
    );
}

/// New instructions alone are said in the question too.
#[tokio::test(flavor = "multi_thread")]
async fn a_schedule_reworded_before_the_answer_is_asked_about_in_its_new_words() {
    let gateway = started().await;
    let made = made(&gateway, &["administrator"]).await;
    let change = json!({
        "action": "update",
        "schedule_id": id_of(&made),
        "message": "Back up the letters",
    });
    call(&gateway, change).await;
    let [question] = gateway.waiting().await.try_into().unwrap();
    assert!(
        question.prompt.contains("“Back up the letters”"),
        "{}",
        question.prompt
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_schedule_that_is_deleted_leaves_no_question() {
    let gateway = started().await;
    let made = made(&gateway, &["administrator"]).await;
    let delete = json!({"action": "remove", "schedule_id": id_of(&made)});
    call(&gateway, delete).await;
    assert!(gateway.waiting().await.is_empty());
}

/// What the person allowed the conversation that makes a schedule is not
/// allowed its runs, which have conversations of their own.
#[tokio::test(flavor = "multi_thread")]
async fn a_schedule_asks_for_what_only_its_maker_was_allowed() {
    let gateway = started().await;
    let subject = QuestionSubject::for_resource(&swage_protocol::client::resource::Resource::here(
        swage_protocol::client::resource::ResourceItem::Administrator,
    ));
    let place = crate::question::question_place(&gateway.state, gateway.session_id)
        .await
        .unwrap();
    let kept = swage_protocol::client::question::RememberedAnswer::given(
        subject,
        swage_protocol::client::question::AnswerScope::Session,
        &place,
    )
    .unwrap();
    gateway
        .state
        .storage
        .remember_answer(kept, None)
        .await
        .unwrap();
    let made = made(&gateway, &["administrator"]).await;
    assert_eq!(made["asked_for"], json!(["administrator"]));
}

/// Where the person has switched questions off, for the installation or
/// where the work is, a schedule asks nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_schedule_asks_nothing_where_questions_are_switched_off() {
    let mut gateway = started().await;
    let mut started_with = gateway.state.config.clone();
    started_with.dangerously_skip_permissions = true;
    gateway.state.config = started_with;
    let made = made(&gateway, &["administrator"]).await;
    assert!(made.get("asked_for").is_none(), "{made}");
    assert!(gateway.waiting().await.is_empty());
}

/// The question shows the script the yes would let run, and a script changed
/// later keeps the yes and is shown to the person.
#[tokio::test(flavor = "multi_thread")]
async fn a_schedules_script_is_shown_as_it_is_asked_about_and_as_it_changes() {
    let gateway = started().await;
    let params = json!({
        "action": "create",
        "message": "Back up the photos",
        "timing": "every",
        "every": "every 1 days",
        "session": "fresh",
        "agent_id": gateway.agent_id,
        "runs_need": ["administrator"],
        "script": "sudo mount /srv/photos",
        "script_then": "wake_agent",
    });
    let made = call(&gateway, params).await;
    let rewrite =
        |script: &str| json!({"action": "update", "schedule_id": id_of(&made), "script": script});
    call(&gateway, rewrite("sudo mount /srv/pictures")).await;
    let [question] = gateway.waiting().await.try_into().unwrap();
    assert!(
        question.prompt.contains("sudo mount /srv/pictures"),
        "{}",
        question.prompt
    );
    gateway.say("yes").await;

    let changed = call(&gateway, rewrite("sudo umount /srv/pictures")).await;
    assert_eq!(changed["schedule"]["allowed"].as_array().unwrap().len(), 1);
    assert!(gateway.waiting().await.is_empty());
    let told = gateway.told().await;
    let notice = told.last().unwrap();
    assert!(notice.contains("has a new script, and keeps"), "{notice}");
    assert!(notice.contains("sudo umount /srv/pictures"), "{notice}");
}

/// Its question goes too when a schedule goes with the conversation it ran
/// in, though another conversation asked it.
#[tokio::test(flavor = "multi_thread")]
async fn a_schedule_deleted_with_its_conversation_leaves_no_question() {
    use swage_storage::{SessionStore, TopicStore};
    let gateway = started().await;
    let general = gateway.storage.general_scope().await.unwrap();
    let other = gateway
        .storage
        .create_session(swage_storage::fixtures::new_session(general.id))
        .await
        .unwrap()
        .id;
    let params = json!({
        "action": "create",
        "message": "Back up the photos",
        "timing": "every",
        "every": "every 1 days",
        "session": "continuation",
        "continuation_session_id": other,
        "runs_need": ["administrator"],
    });
    call(&gateway, params).await;
    assert_eq!(gateway.waiting().await.len(), 1);
    crate::removal::delete_conversation(
        &gateway.state,
        other,
        &crate::config_change::RouteCaller::PERSON,
    )
    .await
    .unwrap();
    assert!(gateway.waiting().await.is_empty());
}

/// A helper has no conversation of its own as its work is set up, and has
/// what was allowed its agent, its task and the schedule it works for.
#[tokio::test(flavor = "multi_thread")]
async fn a_helper_has_what_was_allowed_its_agent_task_and_schedule() {
    use swage_protocol::client::question::RememberedAnswer;
    use swage_storage::{SessionOrigin, SessionStore, TopicStore};
    let gateway = started().await;
    let made = made(&gateway, &[]).await;
    let general = gateway.storage.general_scope().await.unwrap();
    let run = gateway
        .storage
        .create_session(swage_storage::NewSession {
            origin: SessionOrigin::ScheduleRun {
                schedule_id: id_of(&made),
            },
            ..swage_storage::fixtures::new_session(general.id)
        })
        .await
        .unwrap()
        .id;
    let topic = gateway
        .state
        .topic_store
        .get(general.id)
        .await
        .unwrap()
        .unwrap();
    let place = crate::question::place_without_session(
        Some(id_of(&made)),
        &topic,
        "researcher",
        Some("summary".into()),
    );
    let tool = |name: &str| QuestionSubject::ToolCall {
        tool: name.into(),
        action: None,
    };
    for (name, remembered_for) in [
        (
            "one",
            RememberedFor::Schedule {
                schedule_id: id_of(&made),
            },
        ),
        (
            "two",
            RememberedFor::Agent {
                agent_id: "researcher".into(),
            },
        ),
        (
            "three",
            RememberedFor::Task {
                task_id: "summary".into(),
            },
        ),
        ("four", RememberedFor::Session { session_id: run }),
    ] {
        let answer = RememberedAnswer {
            subject: tool(name),
            remembered_for,
            leaves_out: Vec::new(),
        };
        gateway
            .state
            .storage
            .remember_answer(answer, None)
            .await
            .unwrap();
    }
    let answers = crate::question::SessionAnswers::load_at(&gateway.state, &place).await;
    let had = ["one", "two", "three", "four"].map(|name| answers.cover(&tool(name)));
    assert_eq!(had, [true, true, true, false]);
}

async fn asking_about_script(gateway: &Fixture) -> Uuid {
    id_of(
        &call(
            gateway,
            json!({
                "action": "create", "message": "Check the photos",
                "timing": "every", "every": "every 1 days",
                "session": "fresh", "agent_id": gateway.agent_id,
                "runs_need": ["administrator"], "script": "echo photos", "script_then": "wake_agent"
            }),
        )
        .await,
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn changing_a_scripts_needs_or_follow_up_tells_the_person_each_time() {
    let gateway = started().await;
    let id = asking_about_script(&gateway).await;
    gateway.say("yes").await;
    for (field, value) in [
        ("script_needs", json!(["folder:/srv/photos"])),
        ("script_then", json!("deliver_output")),
        ("script_timeout_secs", json!(45)),
    ] {
        let before = gateway.told().await.len();
        call(
            &gateway,
            json!({"action": "update", "schedule_id": id, (field): value}),
        )
        .await;
        let told = gateway.told().await;
        assert!(told.len() > before, "no notice about {field}");
        let notice = told.last().unwrap();
        assert!(
            notice.contains("/srv/photos") || notice.contains("Schedules"),
            "{notice}"
        );
        assert!(notice.contains("administrator"), "{notice}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_long_schedule_change_is_shown_in_full_or_says_where_to_read_it() {
    let gateway = started().await;
    let id = id_of(&made(&gateway, &["administrator"]).await);
    gateway.say("yes").await;
    let message = format!("{}Then check the letters.", "Check the photos. ".repeat(8));
    call(
        &gateway,
        json!({"action": "update", "schedule_id": id, "message": message}),
    )
    .await;
    let told = gateway.told().await;
    let notice = told.last().unwrap();
    assert!(
        notice.contains("letters") || notice.contains("Schedules"),
        "{notice}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_change_from_a_schedules_run_reaches_the_conversation_that_made_it() {
    use swage_storage::{SessionOrigin, SessionStore, ThreadStore, TopicStore};
    let gateway = started().await;
    let schedule_id = asking_about_script(&gateway).await;
    gateway.say("yes").await;
    let topic = gateway.storage.general_scope().await.unwrap();
    let run = gateway
        .storage
        .create_session(swage_storage::NewSession {
            origin: SessionOrigin::ScheduleRun { schedule_id },
            ..swage_storage::fixtures::new_session(topic.id)
        })
        .await
        .unwrap();
    ThreadStore::create(
        gateway.storage.as_ref(),
        swage_storage::model::NewThread {
            session_id: run.id,
            agent_id: run.agent_id,
        },
    )
    .await
    .unwrap();
    crate::schedule::update_schedule_change(
        &gateway.state,
        schedule_id,
        swage_protocol::client::schedule::UpdateScheduleRequest {
            message: Some("Check the letters".into()),
            ..Default::default()
        },
        "schedule",
        Some(crate::work_behind::AskedIn::session(run.id)),
        Limits::NONE,
    )
    .await
    .unwrap();
    let told = gateway.told().await;
    assert!(
        told.iter()
            .any(|text| text.contains("letters") && text.contains("administrator")),
        "{told:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn allowing_a_refused_schedule_after_an_edit_needs_a_fresh_yes() {
    let gateway = started().await;
    let id = asking_about_script(&gateway).await;
    gateway.say("don't allow").await;
    let [old] = refused(&gateway.state).await.unwrap().try_into().unwrap();
    call(
        &gateway,
        json!({"action": "update", "schedule_id": id, "script": "echo letters"}),
    )
    .await;
    let decision =
        serde_json::from_value(json!({"decision": "approved", "scope": "schedule"})).unwrap();
    let result = crate::approval_scope::decide_approval(&gateway.state, &old, decision).await;
    assert!(result.is_err());
    assert!(allowed(&gateway.state, id).await.unwrap().is_empty());
    let [current] = gateway.waiting().await.try_into().unwrap();
    assert!(
        current.prompt.contains("echo letters"),
        "{}",
        current.prompt
    );
    gateway.say("yes").await;
    assert_eq!(allowed(&gateway.state, id).await.unwrap().len(), 1);
}
