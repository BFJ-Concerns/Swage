//! To say that a thing waits for the person's yes is to mean from now on. A
//! yes given before ends, for the turn that has the thing as for the turns
//! after it, and one given since counts.

use swage_protocol::client::security_settings::{SaveSecuritySettingsRequest, SettingsScope};

use super::*;

const ONCE: fn() -> Result<AnswerScope, QuestionError> = || Ok(AnswerScope::Once);

/// The person adds `name` to the list of what waits for their yes, in
/// Settings, for everything.
pub(super) async fn put_on_the_list(state: &AppState, name: &str) {
    let settings =
        crate::security_settings::read_security_settings(state, SettingsScope::Install).await;
    let mut list = settings.unwrap().effective.waits_for_yes;
    list.push(name.parse().unwrap());
    save(state, json!({ "waits_for_yes": list })).await;
}

/// The person takes `name` off that list.
pub(super) async fn take_off_the_list(state: &AppState, name: &str) {
    let settings =
        crate::security_settings::read_security_settings(state, SettingsScope::Install).await;
    let mut list = settings.unwrap().effective.waits_for_yes;
    let name = name.parse().unwrap();
    list.retain(|listed| *listed != name);
    save(state, json!({ "waits_for_yes": list })).await;
}

pub(super) async fn save(state: &AppState, change: Value) {
    let change: SaveSecuritySettingsRequest = serde_json::from_value(change).unwrap();
    crate::security_settings::save_security_settings(
        state,
        SettingsScope::Install,
        change,
        crate::config_change::ConfigChangeCaller::OPERATOR_HTTP,
    )
    .await
    .unwrap();
}

/// How many questions `turn` has put to the person.
fn questions(turn: &Turn) -> usize {
    let person = turn.ctx.person.as_ref();
    person.map_or(0, |person| person.asked.lock().unwrap().len())
}

fn write_to(turn: &Turn, name: &str) -> Value {
    json!({ "path": turn.notes.join(name), "content": "written" })
}

/// A folder the turn took, or that the person had allowed everywhere before,
/// is shut to its commands and its file tools from the save on.
#[tokio::test(flavor = "multi_thread")]
async fn listing_a_folder_shuts_it_to_the_turn_that_has_it() {
    for allowed_before in [false, true] {
        let preset = PermissionPreset::TakesWhatItNeeds;
        let Some(turn) = turn(preset, None).await else {
            return;
        };
        let name = turn.notes_name();
        let needs = [name.clone()];
        let turn = if allowed_before {
            turn.next_remembering(&name.parse().unwrap()).await
        } else {
            turn.write("taken", Some(&needs)).await.unwrap();
            turn
        };
        let result = turn.write("before", None).await.unwrap();
        assert_eq!(result["success"], true, "{result}");
        turn.call("file_write", write_to(&turn, "before-too"))
            .await
            .unwrap();

        put_on_the_list(&turn.state, &name).await;

        let result = turn.write("after", None).await.unwrap();
        assert_eq!(result["success"], false, "{result}");
        assert_eq!(result[REFUSED]["lacks"][0]["name"], name, "{result}");
        let file = turn.call("file_write", write_to(&turn, "after")).await;
        assert!(file.is_err(), "{file:?}");
        // Naming it is no way round the list where nobody can be asked.
        let named = Turn::refusal(turn.write("after", Some(&needs)).await.unwrap_err());
        assert_eq!(named["lacks"][0]["because"], "nobody_to_ask", "{named}");
        assert!(!turn.notes.join("after").exists());

        // The next turn has lost it too.
        let turn = turn.next().await;
        let result = turn.write("later", None).await.unwrap();
        assert_eq!(result["success"], false, "{result}");
        turn.end().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_folder_listed_while_the_call_waits_needs_its_own_yes() {
    struct Answer {
        state: AppState,
        first: Resource,
        second: Resource,
    }

    #[async_trait::async_trait]
    impl AskQuestion for Answer {
        async fn ask(&self, question: ToolQuestion) -> Result<AnswerScope, QuestionError> {
            let asked = question.subject.resource().unwrap();
            if asked == self.first {
                put_on_the_list(&self.state, &self.second.to_string()).await;
                Ok(AnswerScope::Once)
            } else {
                assert_eq!(asked, self.second);
                Err(QuestionError::Rejected)
            }
        }
    }

    let gateway = crate::question::fixture::started().await;
    let root = tempfile::tempdir().unwrap();
    let folders = ["first", "second"].map(|name| {
        let path = root.path().join(name);
        std::fs::create_dir(&path).unwrap();
        Resource::folder(
            path.canonicalize().unwrap().to_str().unwrap(),
            LocationAccess::Write,
        )
    });
    let [first, second] = &folders;
    put_on_the_list(&gateway.state, &first.to_string()).await;
    let access = TurnAccess::for_tests(
        &gateway.state,
        gateway.session_id,
        PermissionPreset::TakesWhatItNeeds,
    );
    assert_eq!(access.now().await.standing(second), Standing::CanTake);
    let ctx = gateway.context().with_questions(Some(Arc::new(Answer {
        state: gateway.state.clone(),
        first: first.clone(),
        second: second.clone(),
    })));
    let call = NamingCall {
        tool: &ShellTool::new(&access.config.runtime.tools, ShellEnvironment::Constructed),
        arguments: &json!({"command": "date", NEEDS: [first.to_string(), second.to_string()]}),
        ctx: &ctx,
        here: true,
    };
    let Err(error) = access.obtain(&folders, call).await else {
        panic!("the call was allowed without a yes for the second folder");
    };
    let refusal = Turn::refusal(error);
    assert_eq!(refusal["lacks"][0]["name"], second.to_string());
    assert_eq!(refusal["lacks"][0]["because"], "declined");
    assert_eq!(access.now().await.standing(second), Standing::MustAsk);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_yes_given_after_a_thing_is_listed_opens_it() {
    let Some(turn) = turn(PermissionPreset::TakesWhatItNeeds, Some(ONCE)).await else {
        return;
    };
    let name = turn.notes_name();
    turn.write("taken", Some(std::slice::from_ref(&name)))
        .await
        .unwrap();
    assert_eq!(questions(&turn), 0);

    put_on_the_list(&turn.state, &name).await;

    for file in ["asked", "had"] {
        let result = turn.write(file, Some(std::slice::from_ref(&name))).await;
        assert_eq!(result.unwrap()["success"], true);
    }
    assert_eq!(questions(&turn), 1, "the yes lasts for the turn");
    let name: Resource = name.parse().unwrap();
    let turn = turn.next_remembering(&name).await;
    assert_eq!(turn.write("later", None).await.unwrap()["success"], true);
    turn.end().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn listing_a_service_shuts_it_to_the_turn_that_has_it() {
    let Some(turn) = turn(PermissionPreset::TakesWhatItNeeds, None).await else {
        return;
    };
    let (listener, name, connect) = turn.service();
    let mut named = connect.clone();
    named[NEEDS] = json!([name]);
    let result = turn.call("shell", named).await.unwrap();
    assert_eq!(result["success"], true, "{result}");
    assert!(listener.accept().is_ok(), "the command connected");

    put_on_the_list(&turn.state, &name).await;

    let result = turn.call("shell", connect).await.unwrap();
    assert_eq!(result["success"], false, "{result}");
    assert!(listener.accept().is_err(), "nothing reached it");
    turn.end().await;
}

/// The proxy that carries a command's requests asks at each connection.
#[tokio::test(flavor = "multi_thread")]
async fn listing_a_site_shuts_it_to_the_commands_that_reach_it() {
    let allows = |config: &mut swage_config::ResolvedConfig| {
        config.sandbox.egress_hosts = vec!["*.example.org".into()];
    };
    let preset = PermissionPreset::Workspace;
    let Some(turn) = turn_with(preset, None, None, allows).await else {
        return;
    };
    let access = turn.reach.as_ref().unwrap().access();
    assert!(access.reaches_site("bank.example.org").await);

    put_on_the_list(&turn.state, "site:bank.example.org").await;

    assert!(!access.reaches_site("bank.example.org").await);
    assert!(access.reaches_site("news.example.org").await);
    turn.end().await;
}

/// The browser keeps by its own reckoning which sites a page may show.
#[tokio::test(flavor = "multi_thread")]
async fn listing_a_site_has_the_browser_ask_about_it_again() {
    use crate::browser::tests::sites::{hop, policy};
    use swage_tool::session_policy::TurnAttendance;

    let Some(turn) = turn(PermissionPreset::Workspace, None).await else {
        return;
    };
    let policy = policy(PermissionPreset::Workspace, TurnAttendance::Attended);
    let browser = turn.state.browser_runtime.host().await.unwrap();
    let page = turn.ctx.session_id().to_owned();
    assert_eq!(hop(&browser, &page, policy, Ok(())).await, (true, 1));
    assert_eq!(hop(&browser, &page, policy, Ok(())).await, (true, 0));

    put_on_the_list(&turn.state, "site:93.184.216.34").await;

    assert_eq!(hop(&browser, &page, policy, Ok(())).await, (true, 1));
    turn.end().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tool_the_person_lists_is_asked_about_at_the_next_call() {
    // The tool may have been offered at the start or taken by name.
    for initial in ["mail", "file_read"] {
        let given = |config: &mut swage_config::ResolvedConfig| {
            config.runtime.tools.permissions.allow = vec![initial.into()];
        };
        let preset = PermissionPreset::TakesWhatItNeeds;
        let Some(turn) = turn_with(preset, Some(ONCE), None, given).await else {
            return;
        };
        turn.call("mail", json!({})).await.unwrap();
        assert_eq!(questions(&turn), 0);

        save(&turn.state, json!({ "require_approval": ["mail"] })).await;

        for count in 1..=2 {
            turn.call("mail", json!({})).await.unwrap();
            assert_eq!(questions(&turn), count, "started with {initial}");
        }
        turn.end().await;
    }
}

/// A yes the person gave while nothing waited on it is one given before.
#[tokio::test(flavor = "multi_thread")]
async fn listing_a_thing_ends_the_yes_no_work_has_taken_up() {
    let Some(turn) = turn(PermissionPreset::TakesWhatItNeeds, None).await else {
        return;
    };
    let storage = &turn.state.storage;
    let session_id = turn.ctx.session_id().parse().unwrap();
    let yes_to = async |tool: &str| {
        let question = swage_storage::NewApprovalRequest {
            alternatives: Vec::new(),
            owner: swage_protocol::client::question::QuestionOwner::Session(session_id),
            agent_id: "agent".into(),
            subject: QuestionSubject::ToolCall {
                tool: tool.into(),
                action: None,
            },
            offered: vec![AnswerScope::Once],
            tool_name: Some(tool.into()),
            tool_arguments: Some(json!({})),
            hook_name: None,
            prompt: "May it?".into(),
            context: None,
            timeout_at: None,
            timeout_policy: Default::default(),
            place: None,
        };
        let asked = storage.create_approval(question).await.unwrap();
        let yes = swage_storage::model::SessionQuestionDecision::Allow {
            alternative: None,
            scope: AnswerScope::Once,
            remember: Vec::new(),
            reason: None,
        };
        storage
            .decide_session_question(session_id, asked.id, yes)
            .await
            .unwrap();
        asked.id
    };
    yes_to("mail").await;
    let other = yes_to("shell").await;

    save(&turn.state, json!({ "require_approval": ["mail"] })).await;

    let standing = storage.answers_not_ended().await.unwrap();
    let left: Vec<_> = standing.iter().map(|question| question.id).collect();
    assert_eq!(left, [other]);
    turn.end().await;
}

/// Some of a tool's actions wait for a yes before the person asks to be asked
/// about the tool, and then all of them do.
#[tokio::test(flavor = "multi_thread")]
async fn listing_a_tool_some_of_whose_actions_wait_has_every_action_wait() {
    let preset = PermissionPreset::TakesWhatItNeeds;
    let Some(turn) = turn(preset, Some(ONCE)).await else {
        return;
    };
    let list = json!({ "action": "list" });
    turn.call("plugin_package", list.clone()).await.unwrap();
    assert_eq!(questions(&turn), 0);

    save(
        &turn.state,
        json!({ "require_approval": ["plugin_package"] }),
    )
    .await;

    turn.call("plugin_package", list).await.unwrap();
    assert_eq!(questions(&turn), 1);
    turn.end().await;
}

/// What one topic lists ends the yeses of the schedules that run there, and
/// of no others.
#[tokio::test(flavor = "multi_thread")]
async fn a_topics_list_leaves_the_yeses_of_schedules_that_run_elsewhere() {
    let gateway = crate::question::fixture::started().await;
    let state = &gateway.state;
    let general = state.topic_store.general_scope().await.unwrap().id;
    let orchard = swage_storage::NewTopic {
        name: "Orchard".into(),
        slug: "orchard".into(),
    };
    let orchard = state.topic_store.create(orchard).await.unwrap().id;
    let bank = QuestionSubject::Site {
        host: "bank.example.org".into(),
    };
    let mut schedules = Vec::new();
    for topic_id in [general, orchard] {
        let schedule = swage_storage::NewSchedule {
            id: Uuid::new_v4(),
            message: "Check the balance".into(),
            status: swage_storage::ScheduleStatus::Active,
            kind: swage_storage::ScheduleKind::Cron,
            expression: "0 9 * * *".into(),
            terms: Default::default(),
            session_policy: swage_storage::SessionPolicy::Fresh {
                topic_id: Some(topic_id),
                agent_id: "gateway".into(),
            },
            creator: swage_storage::ScheduleCreator::User,
            delivery_routing: json!({}),
            gate: None,
            script: None,
            next_run_at: None,
            last_run_at: None,
            limits_handed_on: None,
        };
        let id = state.storage.create_schedule(schedule).await.unwrap().id;
        let answer = RememberedAnswer {
            subject: bank.clone(),
            remembered_for: RememberedFor::Schedule { schedule_id: id },
            leaves_out: Vec::new(),
        };
        state.storage.remember_answer(answer, None).await.unwrap();
        schedules.push(id);
    }
    let allowed = async |schedule: Uuid| {
        let allowed = crate::question::for_schedule::allowed(state, schedule).await;
        !allowed.unwrap().is_empty()
    };
    let list_in = async |topic_id: Uuid| {
        crate::security_settings::save_security_settings(
            state,
            SettingsScope::Topic { topic_id },
            serde_json::from_value(json!({ "waits_for_yes": ["site:bank.example.org"] })).unwrap(),
            crate::config_change::ConfigChangeCaller::OPERATOR_HTTP,
        )
        .await
        .unwrap();
    };

    list_in(orchard).await;
    assert!(allowed(schedules[0]).await);
    assert!(!allowed(schedules[1]).await);
    list_in(general).await;
    assert!(!allowed(schedules[0]).await);
}

/// The private places taken off the list wait for nobody, and are still out of
/// a command's sight until it names the one it needs.
#[tokio::test(flavor = "multi_thread")]
async fn a_private_place_off_the_list_opens_to_the_command_that_names_it() {
    for preset in [
        PermissionPreset::TakesWhatItNeeds,
        PermissionPreset::UnrestrictedButAsks,
    ] {
        let off = |config: &mut swage_config::ResolvedConfig| config.waits_for_yes.0.clear();
        let Some(turn) = turn_with(preset, None, None, off).await else {
            return;
        };
        let private = turn.state.config_root.canonicalize().unwrap();
        std::fs::write(private.join("kept"), "a kept word").unwrap();
        let mut read = json!({ "command": format!("cat '{}'", private.join("kept").display()) });
        let result = turn.call("shell", read.clone()).await.unwrap();
        assert_eq!(result["success"], false, "{preset:?}: {result}");
        read[NEEDS] = json!([format!("folder.read:{}", private.display())]);
        let result = turn.call("shell", read).await.unwrap();
        assert_eq!(result["success"], true, "{preset:?}: {result}");
        assert!(result["output"].as_str().unwrap().contains("a kept word"));
        turn.end().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn taking_surface_widens_the_tools_already_sent_once() {
    let Some(mut turn) = turn_with(PermissionPreset::TakesWhatItNeeds, None, None, |config| {
        config.runtime.tools.permissions.allow =
            vec!["surface_read".into(), "surface_write".into()];
    })
    .await
    else {
        return;
    };
    let opened = turn.dispatcher.tool_definitions();
    assert!(
        opened
            .iter()
            .filter(|d| d["name"] == "surface_read")
            .any(|d| d["parameters"]["properties"].get("session_id").is_none())
    );
    turn.dispatcher = turn.dispatcher.with_sent_definitions(opened);
    turn.call("surface_read", json!({"session_id":turn.ctx.session_id()}))
        .await
        .unwrap();
    let definitions = turn.dispatcher.tool_definitions();
    for name in ["surface_read", "surface_write", "surface_library"] {
        let mut matching = definitions.iter().filter(|d| d["name"] == name);
        assert!(
            matching.next().unwrap()["parameters"]["properties"]
                .get("session_id")
                .is_some(),
            "{name}"
        );
        assert!(matching.next().is_none());
    }
    turn.end().await;
}

pub(super) struct CallFromProgram;
#[async_trait::async_trait]
impl Tool for CallFromProgram {
    fn name(&self) -> &str {
        "program"
    }
    fn description(&self) -> &str {
        "Test program"
    }
    fn parameters(&self) -> Value {
        json!({"type":"object"})
    }
    fn requires_device_execution(&self) -> bool {
        true
    }
    async fn execute(&self, params: Value, ctx: &dyn ToolContext) -> Result<Value, ToolError> {
        let gateway = ctx
            .as_any()
            .downcast_ref::<crate::tool_executor::GatewayToolContext>()
            .unwrap();
        let dispatcher = if params["python"] == true {
            &gateway.python_execution.as_ref().unwrap().dispatcher
        } else {
            gateway.session_dispatcher().unwrap()
        };
        use swage_python::NestedToolHost;
        let host = crate::tool::nested_tool_runtime::NestedToolRuntime::for_call(
            gateway,
            Arc::clone(dispatcher),
            ctx.turn_id().unwrap(),
            ctx.call_id().unwrap().into(),
        );
        Ok(host
            .dispatch_tool(params["tool"].as_str().unwrap(), params["args"].clone())
            .await
            .unwrap())
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn joined_readers_remember_each_whole_grant_separately() {
    let grants = [
        "docs_read",
        "material_read",
        "tool_result_read",
        "knowledge_orient",
        "knowledge_search",
    ];
    let Some(mut turn) = turn_with(PermissionPreset::TakesWhatItNeeds, None, None, |config| {
        config.runtime.tools.permissions.allow = vec!["*".into()];
        config.runtime.tools.permissions.require_approval = grants
            .iter()
            .map(|name| serde_json::from_value(json!(name)).unwrap())
            .collect();
    })
    .await
    else {
        return;
    };
    let mut waiting = Vec::new();
    for grant in grants {
        turn = turn.next_remembering(&tool_named(grant)).await;
        waiting.push(
            turn.dispatcher
                .enforced_approvals()
                .into_iter()
                .filter(|entry| grants.contains(&entry.tool_name.as_str()))
                .map(|entry| entry.tool_name)
                .collect::<Vec<_>>(),
        );
    }
    for (index, actual) in waiting.iter().enumerate() {
        let mut expected = grants[index + 1..].to_vec();
        expected.sort_unstable();
        assert_eq!(actual, &expected, "{waiting:?}");
    }
    turn.end().await;
}
