//! What Codex's model lacks and names, each way a person can have the agent
//! run: what it is given, what the person is asked and what the record says.

use swage_agent::approval::{
    AnswerScope::{Once, Session},
    ApprovalDecisionValue::{Approved, Rejected},
};

use super::*;

/// A turn under `preset` with the tools of Codex's own actions, none asked
/// about, and nobody's answers.
fn turn(preset: PermissionPreset, steps: Vec<Value>) -> Scripted {
    Scripted {
        dispatcher: dispatcher_for(
            own_action_tools(),
            permissions(&["*"], &[]),
            preset,
            TurnAttendance::Attended,
        ),
        config: AgentConfig {
            permission_preset: preset,
            ..workspace_config()
        },
        ..Scripted::new(json!({ "steps": steps }))
    }
}

/// A folder outside the session's own, by the path its links lead to.
fn notes() -> (tempfile::TempDir, String) {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().canonicalize().unwrap();
    let path = path.to_str().unwrap().to_owned();
    (folder, path)
}

fn to_write(folder: &str) -> Value {
    json!({
        "network": null,
        "fileSystem": {
            "read": null,
            "write": [folder],
            "entries": [{"path":{"type":"path","path":folder},"access":"write"}],
        },
    })
}

/// A command that names `permissions` for itself.
fn command_naming(id: &str, permissions: Value) -> Vec<Value> {
    let mut request = command_request(id, "make");
    request["params"]["additionalPermissions"] = permissions;
    vec![called_with(id, "with_additional_permissions"), request]
}

/// A request to have `permissions` for the rest of the turn.
fn wants(id: &str, permissions: &Value) -> Vec<Value> {
    vec![
        json!({"jsonrpc":"2.0","id":id,"method":"item/permissions/requestApproval","params":{
            "itemId":format!("item-{id}"),"cwd":"/work","reason":null,"permissions":permissions
        }}),
    ]
}

fn given(id: &str, permissions: Value, then: Vec<Value>) -> Value {
    json!({
        "receiveExact":true,
        "receive":{"jsonrpc":"2.0","id":id,"result":{"permissions":permissions,"scope":"turn"}},
        "send":then
    })
}

impl Ran {
    /// What the record says was decided, each as its resource, the decision
    /// and why or for how long.
    async fn decided(&self) -> Vec<(String, String, Value)> {
        let turn = self.turn().await.id.to_string();
        let events = self.storage.list_audit_events().await.unwrap();
        events
            .into_iter()
            .filter(|event| event.event_kind == "resource_decided")
            .map(|event| {
                assert_eq!(event.entity_id, turn);
                let said = event.metadata;
                let item = said["call_id"].as_str().unwrap();
                assert!(item == "patch" || item.starts_with("item-"), "{item}");
                let text = |key: &str| said[key].as_str().unwrap().to_owned();
                let detail = [&said["because"], &said["scope"]]
                    .into_iter()
                    .find(|detail| !detail.is_null());
                let detail = detail.cloned().unwrap_or_default();
                (text("resource"), text("decision"), detail)
            })
            .collect()
    }

    /// What Codex's model was told it lacked, each time.
    fn lacks_told(&self) -> Vec<Value> {
        self.frames
            .iter()
            .filter(|frame| frame["method"] == "thread/inject_items")
            .map(|frame| {
                let item = &frame["params"]["items"][0];
                assert_eq!(item["role"], "developer");
                let text = item["content"][0]["text"].as_str().unwrap();
                let (_, refusal) = text.split_once('\n').unwrap();
                serde_json::from_str::<Value>(refusal).unwrap()["refused"].take()
            })
            .collect()
    }

    fn done(&self) {
        assert_eq!(
            self.result.as_ref().expect("the turn completes").response,
            "done"
        );
    }
}

/// A folder is Codex's as soon as its model names it, for one command or for
/// the turn, with nobody asked where the agent gets what it needs. It is the
/// run's from then on, so it is recorded once.
#[tokio::test]
async fn a_folder_named_is_had_once_and_for_the_run() {
    let (_folder, notes) = notes();
    let ran = turn(
        PermissionPreset::TakesWhatItNeeds,
        vec![
            opening(),
            turn_sending(command_naming("first", to_write(&notes))),
            answered("first", "accept", wants("more", &to_write(&notes))),
            given(
                "more",
                to_write(&notes),
                command_naming("second", to_write(&notes)),
            ),
            answered("second", "accept", successful_turn_notifications()),
        ],
    )
    .run()
    .await;
    ran.done();
    assert!(ran.questions().is_empty());
    assert_eq!(
        ran.decided().await,
        [(format!("folder:{notes}"), "taken".to_owned(), Value::Null)]
    );
}

/// Codex keeps a folder it was given, so one the person then makes read-only
/// stops it. One left as it was does not, whatever else changes.
#[tokio::test]
async fn a_folder_given_mid_turn_and_closed_again_stops_codex() {
    for closed in [true, false] {
        let (_folder, notes) = notes();
        let network = json!({"network":{"enabled":true},"fileSystem":null});
        let last = if closed {
            interrupted()
        } else {
            answered("fetch", "accept", successful_turn_notifications())
        };
        let ran = Scripted {
            grants_change_at_a_question: true,
            answers: (!closed).then_some((Approved, Once)).into_iter().collect(),
            reach_once_asked: closed.then(|| swage_sandbox::SandboxConfig {
                read_only_paths: vec![notes.clone().into()],
                ..workspace_reach()
            }),
            ..turn(
                PermissionPreset::TakesWhatItNeeds,
                vec![
                    opening(),
                    turn_sending(wants("more", &to_write(&notes))),
                    given("more", to_write(&notes), command_naming("fetch", network)),
                    last,
                ],
            )
        }
        .run()
        .await;
        assert_eq!(ran.questions().len(), 1);
        if closed {
            assert!(matches!(ran.result, Err(AgentError::AccessWithdrawn)));
        } else {
            ran.done();
        }
    }
}

/// A command may name the session's own folder where the session asks before
/// changes: the person's yes to the command opens it to that command.
#[tokio::test]
async fn a_command_names_the_session_s_own_folder_and_the_person_is_asked_about_it_once() {
    let (_folder, own) = notes();
    let ran = Scripted {
        dispatcher: dispatcher_for(
            own_action_tools(),
            permissions(&["*"], &[]),
            ASKS_BEFORE_CHANGES,
            TurnAttendance::Attended,
        ),
        config: AgentConfig {
            ask_before_changes: true,
            ..AgentConfig::new("gateway").with_workspace(&own, vec![own.clone().into()])
        },
        reach: swage_sandbox::SandboxConfig::builder()
            .working_directory(&own)
            .read_only_path(&own)
            .build()
            .unwrap(),
        has_its_folders: true,
        grants_change_at_a_question: true,
        answers: vec![(Approved, Once), (Approved, Once)],
        ..Scripted::new(json!({"steps": [
            opening(),
            turn_sending(command_naming("first", to_write(&own))),
            answered("first", "accept", command_naming("second", to_write(&own))),
            answered("second", "accept", successful_turn_notifications()),
        ]}))
    }
    .run()
    .await;
    ran.done();
    assert_eq!(ran.questions().len(), 2, "one for each command");
}

/// A yes to a command opens to it what waits only because the session asks
/// before changes, and not a folder the person took away as the question
/// was open.
#[tokio::test]
async fn a_folder_taken_away_during_the_question_is_not_opened_by_the_yes() {
    let (_folder, own) = notes();
    let ran = Scripted {
        dispatcher: dispatcher_for(
            own_action_tools(),
            permissions(&["*"], &[]),
            ASKS_BEFORE_CHANGES,
            TurnAttendance::Attended,
        ),
        config: AgentConfig {
            ask_before_changes: true,
            ..AgentConfig::new("gateway").with_workspace(&own, vec![own.clone().into()])
        },
        reach: swage_sandbox::SandboxConfig::builder()
            .working_directory(&own)
            .read_only_path(&own)
            .build()
            .unwrap(),
        has_its_folders: true,
        loses_them_at_a_question: true,
        grants_change_at_a_question: true,
        answers: vec![(Approved, Once)],
        ..Scripted::new(json!({"steps": [
            opening(),
            turn_sending(command_naming("first", to_write(&own))),
            answered("first", "decline", successful_turn_notifications()),
        ]}))
    }
    .run()
    .await;
    ran.done();
    assert_eq!(ran.questions().len(), 1);
}

/// A folder with something in it that stays shut is given for the turn with
/// that said, since Codex opens a folder whole otherwise. One command's
/// folders are given as its model named them, so such a one is not, until
/// Codex knows from the turn's what stays shut.
#[tokio::test]
async fn what_stays_shut_inside_a_folder_is_said_as_the_folder_is_given() {
    let (_folder, notes) = notes();
    let mut whole = to_write(&notes);
    whole["fileSystem"]["entries"]
        .as_array_mut()
        .unwrap()
        .push(json!({"path":{"type":"path","path":format!("{notes}/kept")},"access":"read"}));
    let ran = Scripted {
        shut_inside: vec![format!("{notes}/kept").into()],
        ..turn(
            PermissionPreset::TakesWhatItNeeds,
            vec![
                opening(),
                turn_sending(command_naming("first", to_write(&notes))),
                told(),
                answered("first", "decline", wants("more", &to_write(&notes))),
                given("more", whole, command_naming("second", to_write(&notes))),
                answered("second", "accept", successful_turn_notifications()),
            ],
        )
    }
    .run()
    .await;
    ran.done();
    let told = ran.lacks_told();
    assert_eq!(told.len(), 1);
    assert_eq!(told[0]["name_in"], "request_permissions");
    assert_eq!(told[0]["lacks"][0]["name"], format!("folder:{notes}"));
}

/// The person is not asked about the home folder for one command, which could
/// not be kept out of the folders they keep their own things in.
#[tokio::test]
async fn the_home_folder_is_not_asked_for_by_one_command() {
    let home = crate::turn::home_folder().unwrap();
    let home = home.to_str().unwrap();
    let ran = turn(
        PermissionPreset::Workspace,
        vec![
            opening(),
            turn_sending(command_naming("first", to_write(home))),
            told(),
            answered("first", "decline", successful_turn_notifications()),
        ],
    )
    .run()
    .await;
    ran.done();
    assert!(ran.questions().is_empty());
    assert_eq!(
        ran.decided().await,
        [(format!("folder:{home}"), "refused".to_owned(), Value::Null)]
    );
    let told = ran.lacks_told();
    assert_eq!(told[0]["name_in"], "request_permissions");
    assert_eq!(told[0]["lacks"][0]["standing"], "must_ask");
}

/// A folder closed while the person considers the command that names it is
/// not given to the command, and the model is told that it lacks it.
#[tokio::test]
async fn a_command_allowed_after_a_folder_it_names_was_closed_is_declined() {
    let (_folder, notes) = notes();
    let ran = Scripted {
        dispatcher: dispatcher_for(
            own_action_tools(),
            asked_about(),
            PermissionPreset::TakesWhatItNeeds,
            TurnAttendance::Attended,
        ),
        answers: vec![(Approved, Once)],
        reach_once_asked: Some(swage_sandbox::SandboxConfig {
            read_only_paths: vec![notes.clone().into()],
            ..workspace_reach()
        }),
        ..turn(
            PermissionPreset::TakesWhatItNeeds,
            vec![
                opening(),
                turn_sending(command_naming("first", to_write(&notes))),
                told(),
                answered("first", "decline", successful_turn_notifications()),
            ],
        )
    }
    .run()
    .await;
    ran.done();
    assert_eq!(ran.questions().len(), 1);
}

/// Where the agent has only what it was given, the person is asked for the
/// folder, and a no leaves it shut and is told to the model.
#[tokio::test]
async fn a_strict_session_asks_for_the_folder_codex_names() {
    let (_folder, notes) = notes();
    let folder = format!("folder:{notes}");
    let ran = Scripted {
        answers: vec![(Approved, Once)],
        ..turn(
            PermissionPreset::Workspace,
            vec![
                opening(),
                turn_sending(command_naming("first", to_write(&notes))),
                answered("first", "accept", successful_turn_notifications()),
            ],
        )
    }
    .run()
    .await;
    ran.done();
    assert_eq!(ran.questions().len(), 1);
    assert_eq!(
        ran.decided().await,
        [
            (folder.clone(), "asked".to_owned(), Value::Null),
            (folder.clone(), "allowed".to_owned(), json!("once")),
        ]
    );

    let ran = Scripted {
        answers: vec![(Rejected, Once)],
        ..turn(
            PermissionPreset::Workspace,
            vec![
                opening(),
                turn_sending(wants("more", &to_write(&notes))),
                told(),
                given("more", json!({}), successful_turn_notifications()),
            ],
        )
    }
    .run()
    .await;
    ran.done();
    assert_eq!(
        ran.decided().await,
        [
            (folder.clone(), "asked".to_owned(), Value::Null),
            (folder.clone(), "refused".to_owned(), json!("declined")),
        ]
    );
    assert_eq!(
        ran.lacks_told()[0]["lacks"],
        json!([{"name":folder,"standing":"must_ask","because":"declined"}])
    );
}

/// A command outside Codex's sandbox waits for its own yes, which one to the
/// shell is not, and a yes to one command is not for the next.
#[tokio::test]
async fn each_command_outside_the_sandbox_waits_for_its_own_yes() {
    for preset in [
        PermissionPreset::Workspace,
        PermissionPreset::TakesWhatItNeeds,
        PermissionPreset::UnrestrictedButAsks,
    ] {
        let ran = Scripted {
            dispatcher: dispatcher_for(
                own_action_tools(),
                permissions(&["*"], &["shell"]),
                preset,
                TurnAttendance::Attended,
            ),
            answers: vec![(Approved, Session), (Approved, Once), (Rejected, Once)],
            ..turn(
                preset,
                vec![
                    opening(),
                    turn_sending(asks_to_run("inside", "ls")),
                    answered("inside", "accept", asks_to_run_outside("first", "make")),
                    answered("first", "accept", asks_to_run_outside("second", "make")),
                    told(),
                    answered("second", "decline", successful_turn_notifications()),
                ],
            )
        }
        .run()
        .await;
        ran.done();
        assert_eq!(ran.questions().len(), 3, "{preset:?}");
        let decided = |resource: &str, decision: &str, detail| {
            (resource.to_owned(), decision.to_owned(), detail)
        };
        assert_eq!(
            ran.decided().await,
            [
                decided("tool:shell", "asked", Value::Null),
                decided("tool:shell", "allowed", json!("session")),
                decided("unconfined", "asked", Value::Null),
                decided("unconfined", "allowed", json!("once")),
                decided("unconfined", "asked", Value::Null),
                decided("unconfined", "refused", json!("declined")),
            ],
            "{preset:?}"
        );
    }
}

/// Where the person is asked about each command, the question says what the
/// command needs besides, and one yes gives both.
#[tokio::test]
async fn a_question_about_a_command_asks_for_what_it_needs_too() {
    let (_folder, notes) = notes();
    let folder = format!("folder:{notes}");
    for (asks, needed, said) in [
        (
            command_naming("first", to_write(&notes)),
            folder.as_str(),
            notes.as_str(),
        ),
        (
            asks_to_run_outside("first", "make"),
            "unconfined",
            "outside Swage’s limits",
        ),
    ] {
        for (answer, decision) in [(Approved, "accept"), (Rejected, "decline")] {
            let ran = Scripted {
                dispatcher: attended_workspace(asked_about()),
                answers: vec![(answer, Once)],
                ..turn(
                    PermissionPreset::Workspace,
                    vec![
                        opening(),
                        turn_sending(asks.clone()),
                        answered("first", decision, successful_turn_notifications()),
                    ],
                )
            }
            .run()
            .await;
            ran.done();
            let prompts: Vec<_> = (ran.events.iter())
                .filter_map(|event| match event {
                    AgentEvent::ApprovalRequired { prompt, .. } => Some(prompt.as_str()),
                    _ => None,
                })
                .collect();
            assert_eq!(prompts.len(), 1, "{prompts:?}");
            assert!(prompts[0].contains(said), "{prompts:?}");
            let given = ran
                .decided()
                .await
                .iter()
                .any(|(resource, decision, _)| resource == needed && decision == "allowed");
            assert_eq!(given, answer == Approved);
        }
    }
}

/// Without limits nothing is asked, whatever Codex wants.
#[tokio::test]
async fn an_unrestricted_session_is_asked_nothing() {
    let (_folder, notes) = notes();
    let mut everything = to_write(&notes);
    everything["network"] = json!({"enabled":true});
    let ran = Scripted {
        reach: swage_sandbox::SandboxConfig {
            write_paths: vec!["/".into()],
            host_network: true,
            ..workspace_reach()
        },
        ..turn(
            PermissionPreset::Unrestricted,
            vec![
                opening(),
                turn_sending(asks_to_run_outside("command", "make")),
                answered("command", "accept", wants("more", &everything)),
                given("more", everything.clone(), successful_turn_notifications()),
            ],
        )
    }
    .run()
    .await;
    ran.done();
    assert!(ran.questions().is_empty());
    let had = |resource: String| (resource, "had".to_owned(), Value::Null);
    assert_eq!(ran.decided().await, [had("unconfined".into())]);
}

/// One that asks before changes asks for a folder to write in though it has no
/// other limit.
#[tokio::test]
async fn an_unrestricted_session_that_asks_before_changes_asks_for_a_folder() {
    let choice = PermissionChoice {
        preset: PermissionPreset::Unrestricted,
        ask_before_changes: true,
    };
    let (_folder, notes) = notes();
    let ran = Scripted {
        dispatcher: dispatcher_for(
            own_action_tools(),
            permissions(&["*"], &[]),
            choice,
            TurnAttendance::Attended,
        ),
        config: AgentConfig {
            permission_preset: choice.preset,
            ask_before_changes: choice.ask_before_changes,
            ..workspace_config()
        },
        answers: vec![(Approved, Once)],
        ..Scripted::new(json!({"steps": [
            opening(),
            turn_sending(wants("more", &to_write(&notes))),
            given("more", to_write(&notes), successful_turn_notifications()),
        ]}))
    }
    .run()
    .await;
    ran.done();
    let folder = format!("folder:{notes}");
    assert_eq!(
        ran.decided().await,
        [
            (folder.clone(), "asked".to_owned(), Value::Null),
            (folder, "allowed".to_owned(), json!("once")),
        ]
    );
}

/// The network is not a folder's to bring: for the turn it is held back, and
/// the folder named with it is given. For one command it waits for the yes
/// that running outside the limits does.
#[tokio::test]
async fn the_network_is_given_to_one_command_on_a_yes_and_never_to_the_turn() {
    let (_folder, notes) = notes();
    let mut both = to_write(&notes);
    both["network"] = json!({"enabled":true});
    let online = json!({"network":{"enabled":true},"fileSystem":null});
    let ran = Scripted {
        answers: vec![(Approved, Once)],
        ..turn(
            PermissionPreset::TakesWhatItNeeds,
            vec![
                opening(),
                turn_sending(wants("both", &both)),
                told(),
                given("both", to_write(&notes), wants("online", &online)),
                told(),
                given("online", json!({}), command_naming("fetch", online.clone())),
                answered("fetch", "accept", successful_turn_notifications()),
            ],
        )
    }
    .run()
    .await;
    ran.done();
    assert_eq!(ran.questions().len(), 1);
    let unconfined =
        |decision: &str, detail| ("unconfined".to_owned(), decision.to_owned(), json!(detail));
    assert_eq!(
        ran.decided().await,
        [
            unconfined("refused", "not_offered"),
            (format!("folder:{notes}"), "taken".to_owned(), Value::Null),
            unconfined("refused", "not_offered"),
            ("unconfined".to_owned(), "asked".to_owned(), Value::Null),
            unconfined("allowed", "once"),
        ]
    );
}

/// Naming what is no one folder gets nothing, whoever would have said yes,
/// and so does naming a place Codex's sandbox hides for as long as it runs.
#[tokio::test]
async fn what_is_no_one_folder_and_what_stays_hidden_are_refused_unasked() {
    let (_folder, notes) = notes();
    let everything = json!({"network":null,"fileSystem":{"entries":[
        {"path":{"type":"special","value":{"kind":"root"}},"access":"write"}
    ]}});
    let ran = Scripted {
        reach: swage_sandbox::SandboxConfig {
            masked_paths: vec![notes.clone().into()],
            ..workspace_reach()
        },
        ..turn(
            PermissionPreset::TakesWhatItNeeds,
            vec![
                opening(),
                turn_sending(command_naming("all", everything)),
                told(),
                answered("all", "decline", wants("root", &to_write("/"))),
                told(),
                given("root", json!({}), wants("hidden", &to_write(&notes))),
                told(),
                given("hidden", json!({}), successful_turn_notifications()),
            ],
        )
    }
    .run()
    .await;
    ran.done();
    assert!(ran.questions().is_empty());
    let refused = |resource: String| (resource, "refused".to_owned(), json!("not_offered"));
    assert_eq!(
        ran.decided().await,
        [
            refused("unconfined".into()),
            refused("folder:/".into()),
            refused(format!("folder:{notes}")),
        ]
    );
}

/// A patch says where its files are, so it has their folder as a command that
/// names it does.
#[tokio::test]
async fn a_patch_outside_the_workspace_has_the_folder_it_is_in() {
    let (_folder, notes) = notes();
    let changes =
        json!([{"path":format!("{notes}/new/a.md"),"kind":{"type":"add"},"diff":"hello"}]);
    let mut ran = Vec::new();
    for (preset, answers) in [
        (PermissionPreset::TakesWhatItNeeds, vec![]),
        (PermissionPreset::Workspace, vec![(Approved, Once)]),
    ] {
        let scripted = turn(preset, Vec::new());
        ran.push(
            Scripted {
                answers,
                scenario: patch_answered(&changes, "accept"),
                ..scripted
            }
            .run()
            .await,
        );
    }
    let folder = format!("folder:{notes}");
    ran[0].done();
    assert!(ran[0].questions().is_empty());
    assert_eq!(
        ran[0].decided().await,
        [(folder.clone(), "taken".to_owned(), Value::Null)]
    );
    ran[1].done();
    assert_eq!(ran[1].questions().len(), 1);
    assert_eq!(
        ran[1].decided().await,
        [
            (folder.clone(), "asked".to_owned(), Value::Null),
            (folder, "allowed".to_owned(), json!("once")),
        ]
    );
}

/// A command Codex's sandbox stopped at a folder the run lacks is a refusal:
/// recorded once, whether or not Codex announces the command, and told to the
/// model with what would open the folder. One that ran outside the sandbox
/// was stopped by something else.
#[tokio::test]
async fn a_command_stopped_by_codex_s_sandbox_is_a_refusal_the_model_hears_of() {
    let (_folder, notes) = notes();
    let complaint = format!("touch: cannot touch '{notes}/a': Read-only file system");
    let answer = |id: &str| {
        json!({"jsonrpc":"2.0","method":"rawResponseItem/completed","params":{"item":{
            "type":"function_call_output","call_id":format!("item-{id}"),"output":complaint
        }}})
    };
    let shown = json!({"jsonrpc":"2.0","method":"item/completed","params":{"item":{
        "id":"item-shown","type":"commandExecution","aggregatedOutput":complaint
    }}});
    let ran = turn(
        PermissionPreset::TakesWhatItNeeds,
        vec![
            opening(),
            turn_sending([called_with("silent", "use_default"), answer("silent")]),
            json!({"receive":told()["receive"],"send":[
                told()["send"][0],
                called_with("shown", "use_default"),
                shown,
                answer("shown"),
            ]}),
            json!({"receive":told()["receive"],"send":[
                told()["send"][0],
                called_with("outside", "require_escalated"),
                answer("outside"),
                successful_turn_notifications()[0],
                successful_turn_notifications()[1],
            ]}),
        ],
    )
    .run()
    .await;
    ran.done();
    let folder = format!("folder:{notes}");
    let refused = (folder.clone(), "refused".to_owned(), Value::Null);
    assert_eq!(ran.decided().await, [refused.clone(), refused]);
    let told = ran.lacks_told();
    assert_eq!(told.len(), 2);
    assert_eq!(
        told[0]["lacks"],
        json!([{"name":folder,"standing":"can_take"}])
    );
    assert_eq!(told[0]["name_in"], "additional_permissions");
}

/// Its model can name what it lacks wherever Codex runs commands, and Codex's
/// commands have the network only where they may reach the gateway with it.
#[tokio::test]
async fn codex_can_name_what_it_lacks_and_has_the_network_only_without_limits() {
    let online = swage_sandbox::SandboxConfig {
        host_network: true,
        ..workspace_reach()
    };
    let not_the_gateway = swage_sandbox::SandboxConfig {
        refused_ports: vec![4180],
        ..online.clone()
    };
    for (granted, reach, names, network) in [
        ("*", workspace_reach(), true, false),
        ("*", not_the_gateway, true, false),
        ("*", online.clone(), true, true),
        ("file_edit", workspace_reach(), false, false),
    ] {
        let turn = hosted_turn(
            own_action_tools(),
            permissions(&[granted], &[]),
            PermissionPreset::Workspace,
            TurnAttendance::Attended,
        )
        .await;
        let config = Confinement::of(&turn, Some(&reach), |_| false)
            .unwrap()
            .config;
        for feature in ["exec_permission_approvals", "request_permissions_tool"] {
            assert_eq!(config["features"][feature], names, "{granted}");
        }
        assert_eq!(
            config["permissions"][PROFILE]["network"]["enabled"],
            network
        );
    }
}

/// Work handed on by an agent that had no shell: the conversation's own is
/// asked for once, before Codex's first command, and is the run's after that.
#[tokio::test]
async fn a_command_waits_once_for_a_shell_the_handing_agent_lacked() {
    let limits = crate::turn::Limits::of(swage_tool::run_access::RunAccess::default());
    let ran = Scripted {
        limits: limits.clone(),
        answers: vec![(Approved, Once)],
        ..turn(
            PermissionPreset::Workspace,
            vec![
                opening(),
                turn_sending(asks_to_run("first", "make")),
                answered("first", "accept", asks_to_run("second", "make")),
                answered("second", "accept", successful_turn_notifications()),
            ],
        )
    }
    .run()
    .await;
    ran.done();
    assert_eq!(ran.questions().len(), 1);
    let shell = || "tool:shell".to_owned();
    assert_eq!(
        ran.decided().await,
        [
            (shell(), "asked".to_owned(), Value::Null),
            (shell(), "allowed".to_owned(), json!("once")),
        ]
    );

    let ran = Scripted {
        limits,
        answers: vec![(Rejected, Once)],
        ..turn(
            PermissionPreset::Workspace,
            vec![
                opening(),
                turn_sending(asks_to_run("first", "make")),
                told(),
                answered("first", "decline", successful_turn_notifications()),
            ],
        )
    }
    .run()
    .await;
    ran.done();
    assert_eq!(ran.lacks_told()[0]["lacks"][0]["because"], "declined");
}

/// A patch that edits one file and makes another is the work of two tools,
/// and the agent that handed on the work had only the one that edits.
#[tokio::test]
async fn a_patch_waits_for_each_tool_the_handing_agent_lacked() {
    let changes = json!([
        {"path":"/work/a","kind":{"type":"update","move_path":null},"diff":"@@ -1 +1 @@\n-old\n+new\n"},
        {"path":"/work/b","kind":{"type":"add"},"diff":"new"},
    ]);
    for (answer, decision, decided) in [
        (Approved, "accept", ("allowed", json!("once"))),
        (Rejected, "decline", ("refused", json!("declined"))),
    ] {
        let mut scenario = patch_answered(&changes, decision);
        if decision == "decline" {
            scenario["steps"].as_array_mut().unwrap().insert(2, told());
        }
        let ran = Scripted {
            scenario,
            limits: crate::turn::Limits::of(swage_tool::run_access::RunAccess {
                held: ["tool:file_edit", "folder:/work"]
                    .map(|name| name.parse().unwrap())
                    .into(),
                ..Default::default()
            }),
            answers: vec![(answer, Once)],
            ..turn(PermissionPreset::Workspace, Vec::new())
        }
        .run()
        .await;
        assert_eq!(ran.questions().len(), 1, "{decision}");
        let writing = || "tool:file_write".to_owned();
        assert_eq!(
            ran.decided().await,
            [
                (writing(), "asked".to_owned(), Value::Null),
                (writing(), decided.0.to_owned(), decided.1),
            ]
        );
    }
}
