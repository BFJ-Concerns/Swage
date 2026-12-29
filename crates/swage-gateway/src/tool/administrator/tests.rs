use std::sync::{Arc, Mutex};

use super::*;
use crate::question::fixture::{Fixture, started};
use crate::tool_executor::GatewayExecutionStrategy;
use crate::turn::TurnAccess;
use swage_protocol::client::permission::PermissionPreset;
use swage_protocol::client::question::{
    AnswerScope, QuestionSubject, RememberedAnswer, RememberedFor,
};
use swage_protocol::hosting::LoginDetails;
use swage_tool::dispatch::ToolExecutionStrategy;
use swage_tool::question::{AskQuestion, QuestionError, ToolQuestion};

#[derive(Default)]
struct Person {
    questions: Mutex<Vec<String>>,
    allow_first: bool,
}

#[async_trait]
impl AskQuestion for Person {
    async fn ask(&self, question: ToolQuestion) -> Result<AnswerScope, QuestionError> {
        let mut seen = self.questions.lock().unwrap();
        seen.push(question.prompt);
        if self.allow_first && seen.len() == 1 {
            Ok(AnswerScope::Once)
        } else {
            Err(QuestionError::Rejected)
        }
    }
}

async fn login(gateway: &Fixture, name: &str, value: &str) {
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
            value: Some(value.into()),
            external_reference: None,
            details: LoginDetails {
                waits_for_yes: true,
                ..Default::default()
            },
        })
        .await
        .unwrap();
}

fn executor(gateway: &Fixture) -> GatewayExecutionStrategy {
    GatewayExecutionStrategy::new(
        None,
        tokio::sync::mpsc::unbounded_channel().0,
        None,
        gateway.state.secret_manager.clone(),
        gateway.storage.clone(),
        Some(gateway.state.clone()),
    )
    .with_access(Arc::new(TurnAccess::for_tests(
        &gateway.state,
        gateway.session_id,
        PermissionPreset::TakesWhatItNeeds,
    )))
}

async fn call(
    gateway: &Fixture,
    executor: &GatewayExecutionStrategy,
    person: &Arc<Person>,
    arguments: &Value,
) -> Result<Value, ToolError> {
    let ctx = gateway.context().with_questions(Some(person.clone()));
    let tool = AdministratorTool::new(&gateway.state.config.runtime.tools);
    executor.execute(&tool, NAME, arguments, &ctx).await
}

#[tokio::test(flavor = "multi_thread")]
async fn refusal_shows_the_command_and_destination_without_giving_out_the_password() {
    let gateway = started().await;
    let _key = crate::secret::tests::with_secret_env().await;
    login(&gateway, "Workshop", "a-private-password").await;
    let person = Arc::new(Person::default());
    let arguments = json!({
        "command": ["/usr/bin/true", "one argument"], "machine": "sam@workshop.invalid", "login": "login:Workshop"
    });
    let error = call(&gateway, &executor(&gateway), &person, &arguments)
        .await
        .unwrap_err();
    let prompts = person.questions.lock().unwrap().clone();
    assert_eq!(prompts.len(), 1, "{error}");
    for part in [
        "sam@workshop.invalid",
        "/usr/bin/true",
        "one argument",
        "Workshop",
    ] {
        assert!(prompts[0].contains(part), "{prompts:?}");
    }
    let events = gateway.state.storage.list_audit_events().await.unwrap();
    assert!(
        !events
            .iter()
            .any(|event| event.summary == "secret accessed")
    );
    assert!(!format!("{prompts:?}{error:?}{events:?}").contains("a-private-password"));
}

#[tokio::test(flavor = "multi_thread")]
async fn exact_permission_ends_when_an_administrator_script_changes() {
    let gateway = started().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("example.sh");
    let args = json!({"script": path});
    std::fs::write(&path, "echo first").unwrap();
    let approval =
        async || QuestionSubject::for_resource(&declaration(&gateway.state, &args).await.unwrap());
    let original = approval().await;
    assert!(original.covers(&approval().await));
    std::fs::write(&path, "echo second").unwrap();
    assert!(!original.covers(&approval().await));
}

#[tokio::test(flavor = "multi_thread")]
async fn exact_command_approval_follows_the_script_contents_and_arguments() {
    use std::os::unix::fs::PermissionsExt;

    let gateway = started().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("update packages");
    let link = dir.path().join("update");
    std::os::unix::fs::symlink(&path, &link).unwrap();
    for argv in [
        json!([path, "install", "two words"]),
        json!([link, "install", "two words"]),
        json!(["/bin/sh", path, "two words"]),
        json!(["/bin/sh", "-e", "--", path, "two words"]),
        json!(["/bin/bash", "--noprofile", path, "two words"]),
        json!([
            "/bin/bash",
            "--norc",
            "--posix",
            "-eo",
            "pipefail",
            "--",
            path
        ]),
        json!(["/bin/bash", "--rcfile", "/dev/null", "+e", path]),
        json!([
            "/bin/bash",
            "--init-file",
            "/dev/null",
            "-O",
            "extglob",
            path
        ]),
    ] {
        std::fs::write(&path, "#!/bin/sh\necho first").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        let approval = async |command: &Value| {
            let request = json!({"command": command});
            QuestionSubject::for_resource(&declaration(&gateway.state, &request).await.unwrap())
        };
        let original = approval(&argv).await;
        assert!(original.covers(&approval(&argv).await));
        let mut changed = argv.clone();
        changed.as_array_mut().unwrap().push(json!("another"));
        assert!(!original.covers(&approval(&changed).await));
        std::fs::write(&path, "#!/bin/sh\necho second").unwrap();
        let updated = approval(&argv).await;
        assert!(!original.covers(&updated));
        assert!(original.alternatives()[0].covers(&updated));
    }
}

#[test]
fn invalid_administrator_arguments_cannot_select_a_different_target_or_command() {
    for arguments in [
        json!({"command":["/bin/date"], "machine":"-V"}),
        json!({"command":["/bin/date"], "machine":null}),
        json!({"command":["/bin/date"], "login":null}),
        json!({"command":["/bin/date"], "script":null}),
        json!({"command":["/bin/date"], "script":"/tmp/file"}),
        json!({"command":["date"]}),
        json!({"command":[]}),
        json!({"script":"relative.sh"}),
        json!({"command":["/bin/date"], "password":"anything"}),
        json!({"command":["/bin/date"], "timeout_secs":0}),
    ] {
        assert!(Request::read(&arguments).is_err(), "{arguments}");
    }
}

async fn remember(gateway: &Fixture, subject: QuestionSubject) {
    gateway
        .state
        .storage
        .remember_answer(
            RememberedAnswer {
                subject,
                remembered_for: RememberedFor::Session {
                    session_id: gateway.session_id,
                },
                leaves_out: Vec::new(),
            },
            None,
        )
        .await
        .unwrap();
    gateway.state.sandbox_grants.changed();
}

#[tokio::test(flavor = "multi_thread")]
async fn permission_to_use_sudo_never_gives_the_login_to_another_program() {
    let gateway = started().await;
    let _key = crate::secret::tests::with_secret_env().await;
    login(&gateway, "Workshop", "private-password").await;
    let access = TurnAccess::for_tests(
        &gateway.state,
        gateway.session_id,
        PermissionPreset::TakesWhatItNeeds,
    );
    let need = async |host: &str, arg: &str| {
        declaration(
            &gateway.state,
            &json!({
                "machine": host, "command": ["/usr/bin/id",arg], "login":"login:Workshop"
            }),
        )
        .await
        .unwrap()
    };
    let command = need("nas.invalid", "-u").await;
    let changed = need("nas.invalid", "-g").await;
    let elsewhere = need("desk.invalid", "-u").await;
    remember(
        &gateway,
        QuestionSubject::for_resource(&Resource::here(ResourceItem::Administrator)),
    )
    .await;
    assert_eq!(access.now().await.standing(&command), Standing::MustAsk);
    let exact = QuestionSubject::for_resource(&command);
    remember(&gateway, exact.clone()).await;
    let now = access.now().await;
    assert_eq!(now.standing(&command), Standing::Has);
    assert_eq!(now.standing(&changed), Standing::MustAsk);
    remember(&gateway, exact.alternatives().remove(0)).await;
    let now = access.now().await;
    assert_eq!(now.standing(&changed), Standing::Has);
    assert_eq!(now.standing(&elsewhere), Standing::MustAsk);
    let stored = gateway.state.secret_manager.usable_logins().await.unwrap();
    let password = crate::login::resource(crate::login::named(&stored, "Workshop").unwrap());
    assert_eq!(now.standing(&password), Standing::MustAsk);
    for refused in [password, Resource::here(ResourceItem::Administrator)] {
        let mut limited = now.clone();
        limited.refused.push(refused);
        assert_eq!(limited.standing(&command), Standing::CannotHave);
    }
}

/// Both containers have /usr/sbin/adduser and a testuser-owned
/// executable at /run/swage-test/update that prints its arguments.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the two password-protected sudo containers"]
async fn administrator_script_commands_run_with_the_approved_arguments() {
    assert!(std::path::Path::new("/.dockerenv").exists());
    let gateway = started().await;
    let _key = crate::secret::tests::with_secret_env().await;
    let run = executor(&gateway);
    for (account, host) in [("local", None), ("remote", Some("remote"))] {
        let value = std::fs::read_to_string(format!("/run/swage-test/{account}")).unwrap();
        login(&gateway, account, value.trim()).await;
        let program = "/run/swage-test/update";
        let literal = "a b'$(echo expanded)";
        let mut args =
            json!({"command":[program, "--check", literal], "login":format!("login:{account}")});
        if let Some(host) = host {
            args["machine"] = host.into();
        }
        let person = Arc::new(Person {
            allow_first: true,
            ..Default::default()
        });
        let execute = async |args: &Value| {
            let result = call(&gateway, &run, &person, args).await.unwrap();
            assert_eq!(result["success"], true, "{result}");
            assert!(!result.to_string().contains(value.trim()));
            result["output"].as_str().unwrap().trim().to_owned()
        };
        let expected = format!("0 {program} --check {literal}");
        assert_eq!(execute(&args).await, expected);
        let exact =
            QuestionSubject::for_resource(&declaration(&gateway.state, &args).await.unwrap());
        remember(&gateway, exact.clone()).await;
        assert_eq!(execute(&args).await, expected);
        args["command"] = json!(["/usr/sbin/adduser", "--version"]);
        assert!(call(&gateway, &run, &person, &args).await.is_err());
        remember(&gateway, exact.alternatives().remove(0)).await;
        assert!(execute(&args).await.contains("adduser"));
        args["command"] = json!(["/bin/sh", program, "--check", literal]);
        assert_eq!(execute(&args).await, expected);
        args["command"] = json!([
            "/bin/bash",
            "--noprofile",
            "--norc",
            "-e",
            program,
            "--check",
            literal
        ]);
        assert_eq!(execute(&args).await, expected);
        args["command"] = json!(["/bin/bash", "--noprofile", "-c", "id -u"]);
        assert_eq!(execute(&args).await, "0");
        assert_eq!(person.questions.lock().unwrap().len(), 2);
    }
}

/// Run only in a disposable client container with a second SSH host called
/// remote. Each fixture account requires its own disposable password.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the two password-protected sudo containers"]
async fn administrator_commands_use_each_containers_own_login_once() {
    assert!(std::path::Path::new("/.dockerenv").exists());
    let gateway = started().await;
    let _key = crate::secret::tests::with_secret_env().await;
    for (account, host) in [("local", None), ("remote", Some("remote"))] {
        let value = std::fs::read_to_string(format!("/run/swage-test/{account}")).unwrap();
        login(&gateway, account, value.trim()).await;
        let mut args = json!({"command":["/usr/bin/id","-u"], "login":format!("login:{account}")});
        if let Some(host) = host {
            args["machine"] = host.into();
        }
        let person = Arc::new(Person {
            allow_first: true,
            ..Default::default()
        });
        let run = executor(&gateway);
        let result = call(&gateway, &run, &person, &args).await.unwrap();
        assert_eq!(result["success"], true, "{result}");
        assert_eq!(result["output"].as_str().unwrap().trim(), "0");
        assert!(call(&gateway, &run, &person, &args).await.is_err());
        assert_eq!(person.questions.lock().unwrap().len(), 2);
        let exact =
            QuestionSubject::for_resource(&declaration(&gateway.state, &args).await.unwrap());
        remember(&gateway, exact.clone()).await;
        let again = call(&gateway, &run, &person, &args).await.unwrap();
        assert_eq!(again["success"], true, "{again}");
        assert_eq!(person.questions.lock().unwrap().len(), 2);
        args["command"] = json!(["/usr/bin/id", "-g"]);
        assert!(call(&gateway, &run, &person, &args).await.is_err());
        assert_eq!(person.questions.lock().unwrap().len(), 3);
        remember(&gateway, exact.alternatives().remove(0)).await;
        let wider = call(&gateway, &run, &person, &args).await.unwrap();
        assert_eq!(wider["output"].as_str().unwrap().trim(), "0");
        assert_eq!(person.questions.lock().unwrap().len(), 3);
        let events = gateway.state.storage.list_audit_events().await.unwrap();
        assert!(!format!("{result}{events:?}").contains(value.trim()));
    }
}

async fn read_marker(host: Option<&str>, marker: &str) -> Vec<u8> {
    if let Some(host) = host {
        tokio::process::Command::new("ssh")
            .args([host, "cat", marker])
            .output()
            .await
            .unwrap()
            .stdout
    } else {
        std::fs::read(marker).unwrap_or_default()
    }
}

/// A root-owned child that outlives its shell would still write the second
/// line even though the caller has already seen the command stop.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the two password-protected sudo containers"]
async fn stopping_an_administrator_command_ends_its_privileged_children() {
    use swage_tool::call_stop::CallStop;

    assert!(std::path::Path::new("/.dockerenv").exists());
    let gateway = started().await;
    let _key = crate::secret::tests::with_secret_env().await;
    let run = executor(&gateway);
    let tool = AdministratorTool::new(&gateway.state.config.runtime.tools);
    for (account, host) in [("local", None), ("remote", Some("remote"))] {
        let value = std::fs::read_to_string(format!("/run/swage-test/{account}")).unwrap();
        login(&gateway, account, value.trim()).await;
        for end in ["timed_out", "stopped", "dropped"] {
            let marker = format!("/run/swage-test/{}", uuid::Uuid::new_v4());
            let mut args = json!({
                "command":["/bin/sh", "-c",
                    r#"(umask 022; id -u > "$1"; sleep 2; echo late >> "$1") & wait"#, "update", marker],
                "login":format!("login:{account}"), "timeout_secs": if end == "timed_out" {1} else {10}
            });
            if let Some(host) = host {
                args["machine"] = host.into();
            }
            let person = Arc::new(Person {
                allow_first: true,
                ..Default::default()
            });
            let stop = CallStop::default();
            let ctx = gateway
                .context()
                .with_questions(Some(person))
                .with_call_stop(stop.clone());
            {
                let mut running = Box::pin(run.execute(&tool, NAME, &args, &ctx));
                if end != "timed_out" {
                    tokio::select! {
                        result = &mut running => panic!("ended before Stop: {result:?}"),
                        () = async {
                            while read_marker(host, &marker).await.is_empty() {
                                tokio::time::sleep(Duration::from_millis(25)).await;
                            }
                        } => {}
                    }
                    if end == "stopped" {
                        stop.raise().expect("the command attends Stop");
                    }
                }
                if end != "dropped" {
                    let result = running.await.unwrap();
                    assert_eq!(result[end], true, "{result}");
                    assert_eq!(result["partial"], true);
                }
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
            assert_eq!(read_marker(host, &marker).await, b"0\n", "{account} {end}");
        }
    }
}

/// In the client container, SSH to stalled sleeps past the probe deadline
/// (Host stalled with ProxyCommand sleep 20). The other host is online.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the SSH containers and the stalled SSH alias"]
async fn one_unresponsive_computer_does_not_prevent_saving_weekly_checks() {
    use crate::tool::schedule::ScheduleTool;

    assert!(std::path::Path::new("/.dockerenv").exists());
    let gateway = started().await;
    let args = json!({
        "action": "create", "message": "Weekly checks", "timing": "every",
        "every": "every 7 days", "session": "fresh", "agent_id": gateway.agent_id,
        "administrator_commands": [
            {"machine": "stalled", "command": ["/usr/bin/true"]},
            {"machine": "remote", "command": ["/usr/bin/true"]}
        ]
    });
    let script = json!({"machine":"stalled","script":"/run/swage-test/update"});
    let ctx = gateway.context();
    let (made, version) = tokio::join!(
        ScheduleTool.execute(args, &ctx),
        declaration(&gateway.state, &script)
    );
    assert!(version.is_err(), "an exact script needs its contents");
    let made = made.unwrap();
    assert!(made["schedule"]["id"].is_string(), "{made}");
    assert_eq!(made["asked_for"].as_array().unwrap().len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the two password-protected sudo containers"]
async fn updates_outlast_the_shell_limit_and_background_work_ends_with_the_command() {
    assert!(std::path::Path::new("/.dockerenv").exists());
    let gateway = started().await;
    let _key = crate::secret::tests::with_secret_env().await;
    let run = executor(&gateway);
    let mut settings = gateway.state.config.runtime.tools.clone();
    settings.shell_timeout_secs = 1;
    let tool = AdministratorTool::new(&settings);
    for (account, host) in [("local", None), ("remote", Some("remote"))] {
        let value = std::fs::read_to_string(format!("/run/swage-test/{account}")).unwrap();
        login(&gateway, account, value.trim()).await;
        // The child has the output pipe and ignores INT, as a shell
        // background job normally does. It must still be asked to end.
        let script = r#"
            (trap 'echo closing; exit' TERM; echo started; sleep 4; echo late) &
            sleep 1.2
            echo updated
        "#;
        let mut args =
            json!({"command":["/bin/sh","-c",script], "login":format!("login:{account}")});
        if let Some(host) = host {
            args["machine"] = host.into();
        }
        let person = Arc::new(Person {
            allow_first: true,
            ..Default::default()
        });
        let ctx = gateway.context().with_questions(Some(person));
        // With a non-reaping container init the child can remain a
        // zombie. Its exit should still end the wait for the group.
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            run.execute(&tool, NAME, &args, &ctx),
        )
        .await
        .expect("the exited child should not cost the full minute of cleanup")
        .unwrap();
        assert_eq!(result["success"], true, "{result}");
        let output = result["output"].as_str().unwrap();
        assert!(output.contains("started\nupdated\nclosing"), "{result}");
        assert!(!output.contains("late"), "{result}");
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the two password-protected sudo containers"]
async fn a_stopped_update_can_finish_cleaning_up_after_the_reply() {
    use swage_protocol::client::conversation::ToolCompletion;
    use swage_tool::call_stop::CallStop;

    assert!(std::path::Path::new("/.dockerenv").exists());
    let gateway = started().await;
    let _key = crate::secret::tests::with_secret_env().await;
    let run = executor(&gateway);
    let tool = AdministratorTool::new(&gateway.state.config.runtime.tools);
    for (account, host) in [("local", None), ("remote", Some("remote"))] {
        let value = std::fs::read_to_string(format!("/run/swage-test/{account}")).unwrap();
        login(&gateway, account, value.trim()).await;
        for end in ["stopped", "timed_out", "dropped"] {
            let marker = format!("/run/swage-test/{}", uuid::Uuid::new_v4());
            let script = r#"
                umask 022
                trap 'sleep 0.4; echo progress; echo closed >> "$1"; exit 0' INT
                id -u > "$1"
                echo installing
                sleep 5
                echo late >> "$1"
            "#;
            let mut args = json!({"command":["/bin/sh","-c",script,"update",marker],
                "login":format!("login:{account}")});
            if end == "timed_out" {
                args["timeout_secs"] = json!(1);
            }
            if let Some(host) = host {
                args["machine"] = host.into();
            }
            let person = Arc::new(Person {
                allow_first: true,
                ..Default::default()
            });
            let stop = CallStop::default();
            let ctx = gateway
                .context()
                .with_questions(Some(person))
                .with_call_stop(stop.clone());
            let mut running = Box::pin(run.execute(&tool, NAME, &args, &ctx));
            tokio::select! {
                result = &mut running => panic!("ended before installation: {result:?}"),
                () = async {
                    while read_marker(host, &marker).await.is_empty() {
                        tokio::time::sleep(Duration::from_millis(25)).await;
                    }
                } => {}
            }
            if end == "dropped" {
                drop(running);
            } else {
                let result = if end == "stopped" {
                    let by = stop.raise().expect("attended");
                    tokio::time::timeout_at(by, running)
                        .await
                        .expect("prompt reply")
                } else {
                    running.await
                }
                .unwrap();
                assert_eq!(result[end], true, "{account} {result}");
                assert_eq!(result["termination"], "ending", "{account} {result}");
                assert_eq!(result["success"], false);
                assert_eq!(result["partial"], true);
                assert_eq!(result["output"], "installing\n");
                assert_eq!(
                    tool.execution_outcome(&result).completion,
                    ToolCompletion::Unknown
                );
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
            assert_eq!(
                read_marker(host, &marker).await,
                b"0\nclosed\n",
                "{account} {end}"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the SSH client container"]
async fn a_failed_ssh_connection_cannot_launch_the_command() {
    use swage_protocol::client::conversation::ToolCompletion;

    assert!(std::path::Path::new("/.dockerenv").exists());
    let gateway = started().await;
    let person = Arc::new(Person {
        allow_first: true,
        ..Default::default()
    });
    let args = json!({"command":["/usr/bin/true"], "machine":"offline.invalid"});
    let result = call(&gateway, &executor(&gateway), &person, &args)
        .await
        .unwrap();
    assert_eq!(result["not_started"], true, "{result}");
    assert_eq!(result["success"], false);
    assert!(result["exit_code"].is_null());
    let tool = AdministratorTool::new(&gateway.state.config.runtime.tools);
    assert_eq!(
        tool.execution_outcome(&result).completion,
        ToolCompletion::NotRun
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the two password-protected sudo containers with setsid"]
async fn a_service_holding_output_open_does_not_hide_the_command_exit() {
    assert!(std::path::Path::new("/.dockerenv").exists());
    let gateway = started().await;
    let _key = crate::secret::tests::with_secret_env().await;
    let run = executor(&gateway);
    for (account, host) in [("local", None), ("remote", Some("remote"))] {
        let value = std::fs::read_to_string(format!("/run/swage-test/{account}")).unwrap();
        login(&gateway, account, value.trim()).await;
        for status in [0, 42] {
            let script = r#"
                setsid sleep 12 &
                echo started
                sleep 0.3
                exit "$1"
            "#;
            let mut args = json!({
                "command":["/bin/sh", "-c", script, "update", status.to_string()],
                "login":format!("login:{account}")
            });
            if let Some(host) = host {
                args["machine"] = host.into();
            }
            // How the end of a command and the end of its output fall
            // together depends on load, so run several at once. More could
            // pass the connections sshd accepts at a time by default.
            let calls = (0..8).map(async |_| {
                let person = Arc::new(Person {
                    allow_first: true,
                    ..Default::default()
                });
                tokio::time::timeout(Duration::from_secs(6), call(&gateway, &run, &person, &args))
                    .await
                    .expect("the call should return before the service exits")
                    .unwrap()
            });
            for result in futures::future::join_all(calls).await {
                assert_eq!(result["exit_code"], status, "{account} {result}");
                assert_eq!(result["success"], status == 0, "{account} {result}");
                assert_eq!(result["partial"], true, "{account} {result}");
                assert!(result["output_incomplete"].is_string(), "{result}");
                assert!(result["output"].as_str().unwrap().contains("started"));
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stopping_while_waiting_for_permission_records_no_execution() {
    use swage_protocol::client::conversation::ToolCompletion;
    use swage_tool::call_stop::CallStop;
    struct Waiting(tokio::sync::Notify);
    #[async_trait]
    impl AskQuestion for Waiting {
        async fn ask(&self, _: ToolQuestion) -> Result<AnswerScope, QuestionError> {
            self.0.notify_one();
            std::future::pending().await
        }
    }
    let gateway = started().await;
    let stop = CallStop::default();
    let person = Arc::new(Waiting(tokio::sync::Notify::new()));
    let ctx = gateway
        .context()
        .with_questions(Some(person.clone()))
        .with_call_stop(stop.clone());
    let run = executor(&gateway);
    let tool = AdministratorTool::new(&gateway.state.config.runtime.tools);
    let args = json!({"command":["/usr/bin/true"]});
    let waiting = run.execute(&tool, NAME, &args, &ctx);
    tokio::pin!(waiting);
    tokio::select! {
        result = &mut waiting => panic!("{result:?}"),
        () = person.0.notified() => { stop.raise().expect("the open decision attends Stop"); }
    }
    assert!(waiting.await.is_err());
    assert_eq!(
        stop.interrupted_execution().completion,
        ToolCompletion::NotRun
    );
    let events = gateway.state.storage.list_audit_events().await.unwrap();
    assert!(
        events
            .iter()
            .any(|event| event.event_kind == "resource_decided"
                && event.metadata["decision"] == "refused"),
        "{events:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_keeps_both_streams_written_while_acknowledging_it() {
    use swage_tool::call_stop::CallStop;
    use tokio::process::Command;
    let gateway = started().await;
    let stop = CallStop::default();
    let ctx = gateway.context().with_call_stop(stop.clone());
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("started");
    let mut process = Command::new("/bin/sh");
    process
        .args([
            "-c",
            r#"
        printf '\036tag:ready\n' >&2
        test "$(dd bs=1 count=1 2>/dev/null)" = G || exit 1
        printf '\036tag:started\n' >&2
        touch "$1"
        cat >/dev/null
        printf progress
        printf 'diagnostic\n\036tag:ending\nmore\036tag:42\n' >&2
        exit 42
    "#,
            "helper",
        ])
        .arg(&marker);
    let control = target::private_input(&mut process, None).unwrap();
    let args = Request::read(&json!({"command":["/usr/bin/true"]})).unwrap();
    let run = execution::run(process, control, "tag", &args, 4096, &ctx);
    tokio::pin!(run);
    tokio::select! {
        result = &mut run => panic!("{result:?}"),
        () = async { while !marker.exists() { tokio::time::sleep(Duration::from_millis(5)).await; } } => {stop.raise().unwrap();}
    }
    let reply = run.await.unwrap();
    assert_eq!(
        reply["output"], "progress\nstderr: diagnostic\nmore",
        "{reply}"
    );
    assert_eq!(reply["exit_code"], 42);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_timeout_during_preparation_cannot_authorise_launch() {
    use swage_protocol::client::conversation::ToolCompletion;
    let gateway = started().await;
    let mut process = tokio::process::Command::new("/bin/sh");
    process.args(["-c", "cat; echo 'setup stopped' >&2"]);
    let control = target::private_input(&mut process, None).unwrap();
    let request = Request::read(&json!({"command":["/usr/bin/true"],"timeout_secs":1})).unwrap();
    let reply = execution::run(
        process,
        control,
        "fixture",
        &request,
        4096,
        &gateway.context(),
    )
    .await
    .unwrap();
    assert_eq!(reply["timed_out"], true);
    assert_eq!(
        execution::outcome(&reply).completion,
        ToolCompletion::NotRun
    );
    assert!(reply["exit_code"].is_null());
    assert_eq!(reply["output"], "stderr: setup stopped\n");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn loss_of_contact_after_launch_is_not_an_exit() {
    use swage_protocol::client::conversation::ToolCompletion;
    let gateway = started().await;
    let mut process = tokio::process::Command::new("/bin/sh");
    process.args([
        "-c",
        r#"
        printf '\036fixture:ready\n' >&2
        dd bs=1 count=1 >/dev/null 2>&1
        printf '\036fixture:started\nlost' >&2
        exit 255
    "#,
    ]);
    let control = target::private_input(&mut process, None).unwrap();
    let request = Request::read(&json!({"command":["/usr/bin/true"], "machine":"test"})).unwrap();
    let reply = execution::run(
        process,
        control,
        "fixture",
        &request,
        4096,
        &gateway.context(),
    )
    .await
    .unwrap();
    assert_eq!(reply["termination"], "unconfirmed");
    assert_eq!(
        execution::outcome(&reply).completion,
        ToolCompletion::Unknown
    );
    assert_eq!(reply["partial"], true);
    assert_eq!(reply["output"], "stderr: lost");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires disposable password-protected sudo and SSH"]
async fn editing_after_authentication_does_not_change_the_script_that_runs() {
    use std::io::Write;
    use std::process::Stdio;
    use tokio::io::{AsyncBufReadExt, BufReader};
    assert!(std::path::Path::new("/.dockerenv").exists());
    for (account, host) in [("local", None), ("remote", Some("remote"))] {
        let password = std::fs::read_to_string(format!("/run/swage-test/{account}")).unwrap();
        let path = format!("/run/swage-test/{}", uuid::Uuid::new_v4());
        let write = async |interpreter: &str, body: &str| {
            let header = if interpreter.is_empty() {
                String::new()
            } else {
                format!("#!{interpreter}\\n")
            };
            let script = format!("printf '{header}{body}\\n' > {path} && chmod 700 {path}");
            let mut command = if let Some(host) = host {
                let mut ssh = tokio::process::Command::new("/usr/bin/ssh");
                ssh.arg(host);
                ssh
            } else {
                let mut shell = tokio::process::Command::new("/bin/sh");
                shell.arg("-c");
                shell
            };
            assert!(command.arg(script).status().await.unwrap().success());
        };
        let with_args = json!({"command":[path,"two words"]});
        let check = json!({"command":["/bin/bash","-n",path]});
        let noexec = json!({"command":["/bin/bash","-o","noexec",path]});
        let run = ("echo approved", 0, "approved\n");
        let line = format!("approved {path} 1 two words\n");
        let arguments = (r#"echo approved "$0" "$#" "$1""#, 0, line.as_str());
        let invalid = ("if then", 2, "");
        let first_only = ("echo first\necho second", 0, "first\n");
        let onecmd = json!({"command":["/bin/bash","-o","onecmd",path]});
        for (args, interpreter, (body, code, expected)) in [
            (json!({"script":path}), "/bin/sh", run),
            (json!({"command":[path]}), "/bin/sh", run),
            (json!({"command":["/bin/sh",path]}), "/bin/sh", run),
            (with_args.clone(), "/usr/bin/env bash", arguments),
            (with_args.clone(), "/usr/bin/env -S bash -e", arguments),
            (with_args, "/bin/sh --", arguments),
            (check.clone(), "/bin/sh", invalid),
            (noexec, "/bin/sh", invalid),
            (json!({"command":[path]}), "/bin/bash -en", invalid),
            (check, "/bin/sh", ("echo approved", 0, "")),
            (json!({"command":["/bin/bash","-t",path]}), "", first_only),
            (onecmd, "", first_only),
            (json!({"command":["/bin/bash","-r",path]}), "", run),
        ] {
            write(interpreter, body).await;
            let mut request = Request::read(&args).unwrap();
            request.machine = host.map(String::from);
            request.login = Some(format!("login:{account}"));
            let version = target::script_digest(&request, Purpose::Execute)
                .await
                .unwrap();
            let mut process = target::command(&request, version.as_deref(), "fixture").unwrap();
            let mut control = target::private_input(&mut process, Some(password.trim())).unwrap();
            let mut child = process
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            let mut responses = BufReader::new(child.stderr.take().unwrap()).lines();
            loop {
                let line = responses.next_line().await.unwrap().expect("authenticated");
                if line.ends_with("fixture:ready") {
                    break;
                }
            }
            write(interpreter, "echo edited").await;
            control.write_all(b"G").unwrap();
            let output = child.wait_with_output().await.unwrap();
            assert_eq!(output.status.code(), Some(code), "{args} {interpreter}");
            assert_eq!(output.stdout, expected.as_bytes(), "{args} {interpreter}");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unanswered_administrator_question_is_closed_and_the_call_never_ran() {
    use crate::subscription::SubscriptionState;
    use crate::test_support::MultiRoundMockProvider;
    use crate::websocket::ServerEvent;
    use swage_core::StreamChunk;
    use swage_protocol::client::conversation::ToolCompletion;
    for expires in [false, true] {
        let gateway = started().await;
        let session = gateway.session_id;
        let state = &gateway.state;
        let mut config = state.active_config();
        config.permission_preset = PermissionPreset::TakesWhatItNeeds;
        config.runtime.hitl.timeout = Some(if expires { 1 } else { 30 });
        config.runtime.hitl.timeout_policy = swage_core::ApprovalTimeoutPolicy::Interrupt;
        let tool = AdministratorTool::new(&config.runtime.tools);
        let round = vec![
            StreamChunk::ToolUse {
                call_id: "update".into(),
                name: NAME.into(),
                arguments: json!({"machine":"offline.invalid","command":["/usr/bin/true"]}),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ];
        state.replace_runtime(
            config,
            Arc::new(MultiRoundMockProvider::new(vec![round])),
            crate::tool::ToolDispatcher::allow_all(vec![Arc::new(tool) as Arc<dyn Tool>]),
        );
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let worker = state.clone();
        let turn = tokio::spawn(async move {
            crate::turn::process_turn(
                &worker,
                session,
                None,
                "Check the computer",
                tx,
                Arc::new(tokio::sync::Mutex::new(SubscriptionState::new(true))),
                None,
            )
            .await
        });
        let id = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let ServerEvent::ApprovalRequired { approval_id, .. } =
                    rx.recv().await.expect("pending question")
                {
                    break approval_id;
                }
            }
        })
        .await
        .unwrap();
        if !expires {
            crate::turn::cancel_turn(state, session).await.unwrap();
        }
        turn.await.unwrap().unwrap();
        let question = state.storage.get_approval(id).await.unwrap().unwrap();
        assert_ne!(question.state, swage_storage::model::ApprovalState::Pending);
        let live = std::iter::from_fn(|| rx.try_recv().ok())
            .find_map(|event| match event {
                ServerEvent::ToolEnd {
                    call_id,
                    execution,
                    status,
                    ..
                } if call_id == "update" => Some((execution.unwrap(), status)),
                _ => None,
            })
            .expect("the call ended");
        assert_eq!(live.0.completion, ToolCompletion::NotRun);
        assert_eq!(live.1, if expires { "expired" } else { "cancelled" });
        let conversation = crate::service::ConversationService::new(
            state.storage.clone(),
            state.topic_store.clone(),
        )
        .get_conversation(session)
        .await
        .unwrap();
        let call = conversation
            .messages
            .iter()
            .flat_map(|message| message.tool_calls())
            .find(|call| call.call_id == "update")
            .expect("saved call");
        assert_eq!(call.execution, Some(live.0));
        assert_eq!(call.status.as_deref(), Some(live.1.as_str()));
    }
}

/// A background job in a new group belongs to this update. A service
/// with its own session may continue to write after output collection.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires disposable password-protected Linux sudo and SSH with setsid"]
async fn only_the_independent_service_survives_the_update() {
    assert!(std::path::Path::new("/.dockerenv").exists());
    let gateway = started().await;
    let _key = crate::secret::tests::with_secret_env().await;
    let run = executor(&gateway);
    for (account, host) in [("local", None), ("remote", Some("remote"))] {
        let value = std::fs::read_to_string(format!("/run/swage-test/{account}")).unwrap();
        login(&gateway, account, value.trim()).await;
        let marker = format!("/run/swage-test/{}", uuid::Uuid::new_v4());
        let script = r#"
            umask 022
            set -m
            (echo job >> "$1"; sleep 2; echo late >> "$1") >/dev/null 2>&1 &
            setsid /bin/sh -c 'echo service >> "$1"; sleep 3; echo progress; echo done >> "$1"' service "$1" &
            while [ "$(wc -l < "$1" 2>/dev/null)" != 2 ]; do sleep 0.01; done
            exit 42
        "#;
        let mut args = json!({
            "command":["/bin/bash","-c",script,"update",marker],
            "login":format!("login:{account}"), "timeout_secs": 10
        });
        if let Some(host) = host {
            args["machine"] = host.into();
        }
        let person = Arc::new(Person {
            allow_first: true,
            ..Default::default()
        });
        let result = call(&gateway, &run, &person, &args).await.unwrap();
        assert_eq!(result["exit_code"], 42, "{result}");
        assert!(result["output_incomplete"].is_string(), "{result}");
        assert!(
            gateway
                .comes_to(async || read_marker(host, &marker).await.ends_with(b"done\n"))
                .await
        );
        let lines = read_marker(host, &marker).await;
        assert!(
            !String::from_utf8_lossy(&lines).contains("late"),
            "{lines:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_confirmed_exit_stands_when_output_collection_is_interrupted() {
    use swage_protocol::client::conversation::ToolCompletion;
    use swage_tool::call_stop::CallStop;
    let gateway = started().await;
    for end in ["stopped", "timed_out", "dropped"] {
        let stop = CallStop::default();
        let progress = swage_tool::context::CallProgress::default();
        let ctx = gateway
            .context()
            .with_call_stop(stop.clone())
            .with_call_progress(progress.clone());
        let mut process = tokio::process::Command::new("/bin/sh");
        process.args([
            "-c",
            r#"
            printf '\036tag:ready\n' >&2
            dd bs=1 count=1 >/dev/null 2>&1
            printf '\036tag:started\nupdate failed\036tag:42\n' >&2
            cat >/dev/null
        "#,
        ]);
        let control = target::private_input(&mut process, None).unwrap();
        let mut request = Request::read(&json!({"command":["/usr/bin/true"]})).unwrap();
        if end == "timed_out" {
            request.timeout_secs = Some(1);
        }
        let mut running = Box::pin(execution::run(
            process, control, "tag", &request, 4096, &ctx,
        ));
        tokio::select! {
            reply = &mut running => panic!("ended before the interruption: {reply:?}"),
            () = async {
                while stop.interrupted_execution().completion != ToolCompletion::Confirmed {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            } => {}
        }
        if end == "dropped" {
            drop(running);
            assert!(progress.cut_short_account().unwrap().contains("42"));
        } else {
            if end == "stopped" {
                stop.raise().unwrap();
            }
            let reply = running.await.unwrap();
            assert_eq!(reply["exit_code"], 42);
            assert_eq!(reply["termination"], "ended");
            assert_eq!(reply["output"], "stderr: update failed");
            assert!(reply["output_incomplete"].is_string());
            assert_eq!(
                execution::outcome(&reply).completion,
                ToolCompletion::Confirmed
            );
        }
        assert_eq!(
            stop.interrupted_execution().completion,
            ToolCompletion::Confirmed
        );
    }
}
