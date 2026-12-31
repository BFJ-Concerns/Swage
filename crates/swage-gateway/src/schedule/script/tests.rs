use std::sync::{Arc, Mutex};

use serde_json::json;
use swage_core::{CompletionRequest, FinishReason, StreamChunk};
use swage_protocol::client::schedule as wire;
use swage_storage::{
    AuditStore, DeliveryStore, GateConfig, ScheduleCreator, ScheduleRunState, ScheduleStore,
    SecretStore, SessionStore, SkipReason, SqliteStorage, Storage, TopicStore,
};

use swage_protocol::client::permission::{PermissionChoice, PermissionPreset};
use swage_tool::run_access::RunAccess;

use super::*;
use crate::test_support::{ASKS_BEFORE_CHANGES, CapturingMultiRoundProvider};
use crate::turn::Limits;

/// What the shell tool gives for a script that ended by itself.
fn ended(code: i32, output: &str) -> Result<CommandEnding, GatewayError> {
    Ok(CommandEnding::Ran(json!({
        "exit_code": code,
        "success": code == 0,
        "output": output,
    })))
}

#[test]
fn only_a_script_that_ends_well_and_says_so_has_nothing_to_do() {
    use ScriptFollowUp::{DeliverOutput, WakeAgent};
    use ScriptResult::{Done, Failed, NothingToDo, Stopped};

    let silent = "nothing new\n{\"wakeAgent\": false}\n";
    for (then, ending, result) in [
        (WakeAgent, ended(0, silent), NothingToDo),
        (WakeAgent, ended(0, "{\"wake_agent\": false}"), NothingToDo),
        (
            WakeAgent,
            ended(0, "{\"wakeAgent\": true}"),
            ScriptResult::WakeAgent,
        ),
        (WakeAgent, ended(0, "two new\n"), ScriptResult::WakeAgent),
        // Saying nothing is not saying there is nothing to do.
        (WakeAgent, ended(0, ""), ScriptResult::WakeAgent),
        (WakeAgent, ended(0, "stderr: odd"), ScriptResult::WakeAgent),
        // The line is the last or it is output.
        (
            WakeAgent,
            ended(0, "{\"wakeAgent\": false}\nand then this"),
            ScriptResult::WakeAgent,
        ),
        // A line that holds more than that says something else.
        (
            WakeAgent,
            ended(0, "{\"wakeAgent\": false, \"queue\": 3}"),
            ScriptResult::WakeAgent,
        ),
        (
            WakeAgent,
            ended(0, "{\"wakeAgent\": \"no\"}"),
            ScriptResult::WakeAgent,
        ),
        // A script that fails has failed, whatever it says.
        (WakeAgent, ended(1, silent), Failed),
        (WakeAgent, Ok(CommandEnding::Stopped), Stopped),
        (
            DeliverOutput,
            Ok(CommandEnding::Ran(
                json!({ "exit_code": null, "stopped": true, "output": "half" }),
            )),
            Stopped,
        ),
        (WakeAgent, Ok(CommandEnding::NotRun("no".into())), Failed),
        (
            WakeAgent,
            Err(GatewayError::ConfigError("no sandbox".into())),
            Failed,
        ),
        (
            WakeAgent,
            Ok(CommandEnding::Ran(json!({ "output": silent }))),
            Failed,
        ),
        (DeliverOutput, ended(0, "all well"), Done),
        (DeliverOutput, ended(0, silent), NothingToDo),
        (
            DeliverOutput,
            ended(0, "{\"wakeAgent\": false, \"queue\": 3}"),
            Done,
        ),
        (DeliverOutput, ended(0, ""), Done),
        (DeliverOutput, ended(2, "all well"), Failed),
    ] {
        let said = format!("{then:?} {ending:?}");
        let judged = judge(then, ending);
        assert_eq!(judged.result, result, "{said}");
        assert_eq!(judged.problem.is_some(), result == Failed, "{said}");
    }
}

#[test]
fn a_scripts_failure_says_how_it_ended() {
    let problem = |ran: Value| {
        judge(ScriptFollowUp::WakeAgent, Ok(CommandEnding::Ran(ran)))
            .problem
            .expect("a failure")
    };
    assert_eq!(
        problem(json!({ "exit_code": 3, "output": "" })),
        "It ended with exit status 3."
    );
    assert!(problem(json!({ "exit_code": 127, "output": "" })).contains("not found"));
    assert_eq!(
        problem(json!({ "exit_code": null, "timed_out": true, "timeout_secs": 20, "output": "" })),
        "It was still running after 20 seconds, its limit, and was stopped."
    );
    assert_eq!(
        problem(json!({ "exit_code": null, "signal": 9, "output": "" })),
        "It was ended by signal 9."
    );
}

/// A sandboxed script's own errors blame the machine, and whoever reads of the
/// failure has nothing else to go by.
#[test]
fn a_script_swage_kept_from_a_folder_says_so_and_how_to_allow_it() {
    let failed = |lacks: &[&str]| {
        let lacks: Vec<_> = lacks
            .iter()
            .map(|name| json!({ "name": name, "standing": "can_take" }))
            .collect();
        judge(
            ScriptFollowUp::WakeAgent,
            Ok(CommandEnding::Ran(json!({
                "exit_code": 1,
                "output": "stderr: touch: cannot touch '/srv/a/b': Read-only file system",
                "refused": { "lacks": lacks, "open": [] },
            }))),
        )
        .problem
        .unwrap()
    };
    let one = failed(&["folder:/srv/a"]);
    assert!(one.contains("kept it from writing in /srv/a"), "{one}");
    // The name it gives is one the schedule's form takes.
    assert!(one.contains("`folder:/srv/a`"), "{one}");
    let two = failed(&["folder:/srv/a", "folder:/srv/c"]);
    assert!(two.contains("/srv/a and /srv/c"), "{two}");
    assert!(two.contains("`folder:/srv/c`"), "{two}");
    assert!(failed(&[]).contains("a folder its output does not name"));
    let site = failed(&["site:example.org"]);
    assert!(
        site.ends_with("Swage kept it from site:example.org."),
        "{site}"
    );
}

#[test]
fn a_script_that_could_never_run_is_refused_when_it_is_given() {
    let script = |command: &str, timeout_secs| ScheduleScript {
        command: command.into(),
        then: ScriptFollowUp::WakeAgent,
        timeout_secs,
        needs: Vec::new(),
    };
    validate_script(&script("true", None)).unwrap();
    validate_script(&script("true", Some(MAX_SCRIPT_TIMEOUT_SECS))).unwrap();
    for refused in [
        script("  \n", None),
        script("true\0", None),
        script(&"x".repeat(MAX_SCRIPT_BYTES + 1), None),
        script("true", Some(0)),
        script("true", Some(MAX_SCRIPT_TIMEOUT_SECS + 1)),
    ] {
        validate_script(&refused).unwrap_err();
    }
    let needing = |name: &str| ScheduleScript {
        needs: vec![name.into()],
        ..script("true", None)
    };
    validate_script(&needing("folder:~/notes")).unwrap();
    let error = validate_script(&needing("/srv/notes")).unwrap_err();
    assert!(error.to_string().contains("/srv/notes"), "{error}");
}

/// Where each change waits for a yes to itself, no yes given beforehand lets a
/// script run, so its failure sends nobody to give one.
#[tokio::test(flavor = "multi_thread")]
async fn a_script_that_waits_for_every_change_is_said_never_to_run() {
    use swage_storage::ApprovalStore;

    let fixture = fixture(0, |config| {
        config.permission_preset = PermissionPreset::TakesWhatItNeeds;
        config.ask_before_changes = true;
    })
    .await;
    let shell = Resource::here(ResourceItem::Tool {
        name: "shell".into(),
    });
    let id = crate::schedule::create_schedule(
        &fixture.state,
        request("true", ScriptFollowUp::DeliverOutput),
        ScheduleCreator::User,
    )
    .await
    .unwrap()
    .id;
    for allowed in [false, true] {
        if allowed {
            fixture
                .storage
                .remember_answer(
                    swage_protocol::client::question::RememberedAnswer {
                        subject: swage_protocol::client::question::QuestionSubject::for_resource(
                            &shell,
                        ),
                        remembered_for: swage_protocol::client::question::RememberedFor::Schedule {
                            schedule_id: id,
                        },
                        leaves_out: Vec::new(),
                    },
                    None,
                )
                .await
                .unwrap();
        }
        let problem = fixture.run(id).await.script.unwrap().problem.unwrap();
        assert!(!problem.contains("tool:shell"), "{problem}");
        assert!(
            problem.contains("Ask me before it changes anything"),
            "{problem}"
        );
    }
}

/// A script has no model behind it to name what it lacks, so its schedule
/// names that for it, and a run that cannot have it says what it was.
#[tokio::test(flavor = "multi_thread")]
async fn a_script_has_what_its_schedule_names_or_none_of_it_runs() {
    use PermissionPreset::{TakesWhatItNeeds, Workspace};

    let notes = tempfile::tempdir().unwrap();
    let mark = notes.path().join("ran");
    let folder = format!("folder:{}", notes.path().canonicalize().unwrap().display());
    for (preset, name, problem) in [
        (
            Workspace,
            folder.as_str(),
            Some("you have not allowed this schedule that"),
        ),
        (
            TakesWhatItNeeds,
            "folder:/no/such/folder",
            Some("nothing here by that name"),
        ),
        (TakesWhatItNeeds, folder.as_str(), None),
    ] {
        let fixture = fixture(0, |config| config.permission_preset = preset).await;
        let mut request = request(
            &format!("touch '{}'", mark.display()),
            ScriptFollowUp::DeliverOutput,
        );
        request.script.as_mut().unwrap().needs = vec![name.into()];
        let schedule =
            crate::schedule::create_schedule(&fixture.state, request, ScheduleCreator::User)
                .await
                .unwrap();

        let run = fixture.run(schedule.id).await;

        assert_eq!(mark.exists(), problem.is_none(), "{run:?}");
        let said = run.script.expect("the run keeps its script").problem;
        match problem {
            Some(problem) => {
                let said = said.expect("why it did not run");
                assert!(said.contains(name) && said.contains(problem), "{said}");
            }
            None => assert_eq!(said, None),
        }
    }
}

pub(in crate::schedule) struct Fixture {
    pub(in crate::schedule) _dir: tempfile::TempDir,
    pub(in crate::schedule) state: AppState,
    pub(in crate::schedule) storage: Arc<SqliteStorage>,
    asked: Arc<Mutex<Vec<CompletionRequest>>>,
}

/// A gateway with its real tools, the sandbox off and nothing to ask about,
/// whose model answers `replies` times.
pub(in crate::schedule) async fn fixture(
    replies: usize,
    change: impl FnOnce(&mut swage_config::ResolvedConfig),
) -> Fixture {
    let storage = Arc::new(SqliteStorage::in_memory().unwrap());
    fixture_on(tempfile::tempdir().unwrap(), storage, replies, change)
}

/// [`fixture`], with its files in `dir` and its record in `storage`.
fn fixture_on(
    dir: tempfile::TempDir,
    storage: Arc<SqliteStorage>,
    replies: usize,
    change: impl FnOnce(&mut swage_config::ResolvedConfig),
) -> Fixture {
    let mut config = swage_config::ResolvedConfig::default();
    config.sandbox.enabled = false;
    config.runtime.tools.permissions.allow = vec!["*".into()];
    config.runtime.tools.permissions.require_approval.clear();
    change(&mut config);
    let round = vec![
        StreamChunk::Delta {
            content: "Seen to.".into(),
        },
        StreamChunk::Done {
            finish_reason: Some(FinishReason::Stop),
        },
    ];
    let (provider, asked) = CapturingMultiRoundProvider::new(vec![round; replies]);
    let state = AppState::new_with_config_root(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(provider),
        config,
        crate::tool::ToolDispatcher::allow_all(Vec::new()),
        None,
        dir.path().to_path_buf(),
    );
    state.replace_tool_dispatcher(crate::startup::build_tool_dispatcher(
        &state.config,
        state.storage.clone(),
    ));
    Fixture {
        _dir: dir,
        state,
        storage,
        asked,
    }
}

impl Fixture {
    async fn schedule(&self, command: &str, then: ScriptFollowUp) -> Uuid {
        crate::schedule::create_schedule(&self.state, request(command, then), ScheduleCreator::User)
            .await
            .unwrap()
            .id
    }

    pub(in crate::schedule) async fn run(&self, schedule_id: Uuid) -> wire::ScheduleRun {
        crate::schedule::trigger_schedule(&self.state, schedule_id)
            .await
            .unwrap()
            .run
    }

    /// What has been sent, leaving out the records of nothing being sent.
    async fn sent(&self) -> Vec<swage_storage::DeliveryRecord> {
        let mut records = self.storage.list_delivery_records().await.unwrap();
        records.retain(|record| record.status == "sent");
        records
    }

    pub(in crate::schedule) fn times_asked(&self) -> usize {
        self.asked.lock().unwrap().len()
    }
}

pub(in crate::schedule) fn request(
    command: &str,
    then: ScriptFollowUp,
) -> wire::CreateScheduleRequest {
    wire::CreateScheduleRequest {
        message: "Look after the queue.".into(),
        spec: wire::ScheduleSpec::Interval {
            every: "every 5 minutes".into(),
            times: None,
        },
        session: SessionPolicy::Fresh {
            topic_id: None,
            agent_id: "gateway".into(),
        },
        routing: None,
        gate: None,
        script: Some(ScheduleScript {
            command: command.into(),
            then,
            timeout_secs: None,
            needs: Vec::new(),
        }),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_script_with_nothing_to_do_wakes_no_agent_and_is_on_the_record() {
    let fixture = fixture(0, |_| {}).await;
    let schedule = fixture
        .schedule(
            "echo looked; echo careful >&2; echo '{\"wakeAgent\": false}'",
            ScriptFollowUp::WakeAgent,
        )
        .await;

    let run = fixture.run(schedule).await;

    assert_eq!(run.state, ScheduleRunState::Skipped, "{run:?}");
    assert_eq!(run.skip_reason, Some(SkipReason::Script));
    assert_eq!(run.session_id, None);
    assert_eq!(fixture.times_asked(), 0);
    let script = run.script.expect("the run keeps its script");
    assert_eq!(script.result, Some(ScriptResult::NothingToDo));
    assert_eq!(script.exit_code, Some(0));
    assert!(script.output.starts_with("looked"), "{script:?}");
    assert_eq!(script.errors.trim(), "careful");
    assert!(script.ended_at.is_some());

    let listed = crate::schedule::get_schedule_wire(&fixture.state, schedule)
        .await
        .unwrap();
    let last = listed.last_script_run.expect("its latest script");
    assert_eq!(last.result, script.result);
    assert_eq!(last.output.trim_end(), script.output.trim_end());
    assert_eq!(last.ended_at, script.ended_at);
    let events = fixture.storage.list_audit_events().await.unwrap();
    let ended = events
        .iter()
        .find(|event| event.event_kind == "script_ended")
        .expect("the ending's audit event");
    assert_eq!(ended.entity_id, run.id.to_string());
    assert_eq!(ended.metadata["result"], "nothing_to_do");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_agent_a_script_wakes_is_given_what_it_wrote() {
    let fixture = fixture(2, |_| {}).await;
    let schedule = fixture
        .schedule(
            "echo 'three new letters'; echo '{\"wakeAgent\": true}'",
            ScriptFollowUp::WakeAgent,
        )
        .await;

    let run = fixture.run(schedule).await;

    assert_eq!(run.state, ScheduleRunState::Completed, "{run:?}");
    assert_eq!(run.output_text.as_deref(), Some("Seen to."));
    let asked = format!("{:?}", fixture.asked.lock().unwrap()[0].messages);
    assert!(asked.contains("Look after the queue."), "{asked}");
    assert!(asked.contains("three new letters"), "{asked}");
    assert!(!asked.contains("wakeAgent"), "{asked}");

    // A script that says nothing at all wakes the agent too.
    let silent = fixture.schedule("true", ScriptFollowUp::WakeAgent).await;
    let run = fixture.run(silent).await;
    assert_eq!(run.state, ScheduleRunState::Completed, "{run:?}");
    assert_eq!(fixture.times_asked(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_script_that_is_the_whole_job_has_its_output_sent_with_no_model() {
    let fixture = fixture(0, |_| {}).await;
    let schedule = fixture
        .schedule("echo 'disk at 40%'", ScriptFollowUp::DeliverOutput)
        .await;

    let run = fixture.run(schedule).await;

    assert_eq!(run.state, ScheduleRunState::Completed, "{run:?}");
    assert_eq!(
        run.output_text.as_deref().map(str::trim),
        Some("disk at 40%")
    );
    assert_eq!(run.session_id, None);
    let sent = fixture.sent().await;
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0].content.trim(), "disk at 40%");
    assert_eq!(sent[0].run_id, Some(run.id));
    assert_eq!(sent[0].session_id, None);

    // Nothing written is nothing sent.
    let quiet = fixture
        .schedule("true", ScriptFollowUp::DeliverOutput)
        .await;
    let run = fixture.run(quiet).await;
    assert_eq!(run.state, ScheduleRunState::CompletedEmpty, "{run:?}");
    assert_eq!(fixture.sent().await.len(), 1);

    // Nor is anything where it says there is nothing to do.
    let idle = fixture
        .schedule(
            "echo looked; echo '{\"wakeAgent\": false}'",
            ScriptFollowUp::DeliverOutput,
        )
        .await;
    let run = fixture.run(idle).await;
    assert_eq!(run.state, ScheduleRunState::Skipped, "{run:?}");
    assert_eq!(run.skip_reason, Some(SkipReason::Script));
    assert_eq!(fixture.sent().await.len(), 1);
    for key in ["wakeAgent", "wake_agent"] {
        let report = format!("report\n{{\"{key}\": true}}\n");
        let id = fixture
            .schedule(&format!("printf '{report}'"), ScriptFollowUp::DeliverOutput)
            .await;
        let run = fixture.run(id).await;
        assert_eq!(run.output_text.as_deref(), Some(report.as_str()));
        assert!(
            fixture
                .sent()
                .await
                .iter()
                .any(|record| record.run_id == Some(run.id) && record.content == report)
        );
    }
    assert_eq!(fixture.times_asked(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failing_script_is_told_of_once_until_it_has_worked_again() {
    let fixture = fixture(0, |_| {}).await;
    // The managed folder is the schedule's own and is kept between runs, so
    // the script fails, fails, works and fails.
    let schedule = fixture
        .schedule(
            "echo run >> runs; test \"$(grep -c run runs)\" -eq 3 && \
             { echo '{\"wakeAgent\": false}'; exit 0; }; echo 'no such queue' >&2; exit 4",
            ScriptFollowUp::WakeAgent,
        )
        .await;

    let mut told = Vec::new();
    for expected in [
        ScheduleRunState::Failed,
        ScheduleRunState::Failed,
        ScheduleRunState::Skipped,
        ScheduleRunState::Failed,
    ] {
        let run = fixture.run(schedule).await;
        assert_eq!(run.state, expected, "{run:?}");
        assert_ne!(run.skip_reason, Some(SkipReason::Gate));
        if expected == ScheduleRunState::Failed {
            let message = run.error_message.expect("why it failed");
            assert!(message.contains("exit status 4"), "{message}");
        }
        told.push(fixture.sent().await.len());
    }
    assert_eq!(told, [1, 1, 1, 2]);
    assert_eq!(fixture.times_asked(), 0);

    let notice = &fixture.sent().await[0].content;
    for said in ["Look after the queue.", "exit status 4", "no such queue"] {
        assert!(notice.contains(said), "{notice}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn losing_and_restoring_an_agent_does_not_end_a_script_failure() {
    let fixture = fixture(0, |_| {}).await;
    let state = &fixture.state;
    let mut agent = reader();
    agent.tool_permissions = None;
    crate::service::upsert_agent_definition(state, agent.clone(), "test", None)
        .await
        .unwrap();
    let mut req = request("exit 4", ScriptFollowUp::DeliverOutput);
    req.session = SessionPolicy::Fresh {
        topic_id: None,
        agent_id: agent.id.clone(),
    };
    let id = crate::schedule::create_schedule(state, req, ScheduleCreator::User)
        .await
        .unwrap()
        .id;
    let failed = fixture.run(id).await;
    assert!(failed.error_message.unwrap().contains("exit status 4"));
    assert_eq!(fixture.sent().await.len(), 1);
    crate::service::delete_agent_definition(state, "reader", None, "test", None)
        .await
        .unwrap();
    let missing = fixture.run(id).await;
    assert!(missing.error_message.unwrap().contains("has been deleted"));
    assert_eq!(fixture.sent().await.len(), 2);
    crate::service::upsert_agent_definition(state, agent, "test", None)
        .await
        .unwrap();
    let failed = fixture.run(id).await;
    assert!(failed.error_message.unwrap().contains("exit status 4"));
    assert_eq!(fixture.sent().await.len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_script_runs_only_where_its_agent_may_run_a_command() {
    for change in [
        (|config: &mut swage_config::ResolvedConfig| {
            config.runtime.tools.permissions.deny = vec!["shell".into()];
        }) as fn(&mut swage_config::ResolvedConfig),
        |config: &mut swage_config::ResolvedConfig| {
            config.runtime.tools.permissions.require_approval =
                vec![swage_config::RequireApprovalEntry::Simple("shell".into())];
        },
    ] {
        let fixture = fixture(0, change).await;
        let mark = tempfile::tempdir().unwrap();
        let ran = mark.path().join("ran");
        let schedule = fixture
            .schedule(
                &format!("touch '{}'", ran.display()),
                ScriptFollowUp::DeliverOutput,
            )
            .await;

        let run = fixture.run(schedule).await;

        assert_eq!(run.state, ScheduleRunState::Failed, "{run:?}");
        assert!(!ran.exists(), "the script ran without leave");
        let script = run.script.expect("the run keeps its script");
        assert_eq!(script.exit_code, None);
        let problem = script.problem.expect("why it did not run");
        assert!(problem.contains("Its agent"), "{problem}");
    }
}

/// What the person allows a schedule is allowed the script its runs start
/// with, whichever conversation they work in, and stays allowed when the
/// script changes. A script nobody has allowed says what to ask for.
#[tokio::test(flavor = "multi_thread")]
async fn a_yes_for_a_schedule_covers_the_script_it_starts_with() {
    use swage_protocol::client::question::{QuestionSubject, RememberedAnswer, RememberedFor};
    use swage_storage::ApprovalStore;

    let fixture = fixture(0, |config| {
        config.runtime.tools.permissions.require_approval =
            vec![swage_config::RequireApprovalEntry::Simple("shell".into())];
    })
    .await;
    let topic = fixture.storage.general_scope().await.unwrap().id;
    let conversation = fixture
        .storage
        .create_session(swage_storage::NewSession {
            agent_id: "gateway".into(),
            ..swage_storage::fixtures::new_session(topic)
        })
        .await
        .unwrap()
        .id;
    for session in [
        request("", ScriptFollowUp::DeliverOutput).session,
        SessionPolicy::Continuation {
            session_id: conversation,
        },
    ] {
        let request = wire::CreateScheduleRequest {
            session,
            ..request("echo first", ScriptFollowUp::DeliverOutput)
        };
        let schedule_id =
            crate::schedule::create_schedule(&fixture.state, request, ScheduleCreator::User)
                .await
                .unwrap()
                .id;
        let refused = fixture.run(schedule_id).await;
        assert_eq!(refused.state, ScheduleRunState::Failed);
        let problem = refused.script.unwrap().problem.unwrap();
        assert!(problem.contains("`tool:shell`"), "{problem}");

        let allowed = RememberedAnswer {
            subject: QuestionSubject::ToolCall {
                tool: "shell".into(),
                action: None,
            },
            remembered_for: RememberedFor::Schedule { schedule_id },
            leaves_out: Vec::new(),
        };
        fixture
            .storage
            .remember_answer(allowed, None)
            .await
            .unwrap();
        for command in ["echo first", "echo second"] {
            let script = ScheduleScript {
                command: command.into(),
                then: ScriptFollowUp::DeliverOutput,
                timeout_secs: None,
                needs: Vec::new(),
            };
            let change = wire::UpdateScheduleRequest {
                script: Some(wire::ScheduleScriptUpdate::Set(script)),
                ..Default::default()
            };
            crate::schedule::update_schedule(&fixture.state, schedule_id, change)
                .await
                .unwrap();
            let run = fixture.run(schedule_id).await;
            assert_ne!(run.state, ScheduleRunState::Failed, "{run:?}");
        }
    }
}

/// An agent that changes a schedule, sets it going again or runs it leaves it
/// what the person allowed its runs, whoever made it and whether or not the
/// agent could do the same itself. What the person allowed more widely after
/// the schedule was made stays too, as far as the agent has it.
#[tokio::test(flavor = "multi_thread")]
async fn a_yes_a_schedule_has_outlasts_what_an_agent_does_with_it() {
    use swage_protocol::client::question::{QuestionSubject, RememberedAnswer, RememberedFor};
    use swage_protocol::client::resource::{Resource, ResourceItem};
    use swage_storage::ApprovalStore;

    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Does {
        Changes,
        Resumes,
        Runs,
    }
    /// An agent asked about each command, and one the person allowed them.
    fn agent(allowed: bool) -> Limits {
        let shell = vec![Resource::here(ResourceItem::Tool {
            name: "shell".into(),
        })];
        let account = RunAccess {
            preset: PermissionPreset::TakesWhatItNeeds,
            held: if allowed { shell.clone() } else { Vec::new() },
            asks: shell,
            ..RunAccess::default()
        };
        Limits::of(account.hand_on())
    }
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Allowed {
        TheSchedule,
        Everywhere,
    }

    let fixture = fixture(0, |config| {
        config.runtime.tools.permissions.require_approval =
            vec![swage_config::RequireApprovalEntry::Simple("shell".into())];
    })
    .await;
    // As a gateway starts: what waits for a yes from then on is known, so no
    // run finds it newly listed and ends the yeses given before.
    crate::security_settings::record_install_settings_in_force(&fixture.state)
        .await
        .unwrap();
    for (made_by, allowed, does, has_it, runs) in [
        (
            Limits::NONE,
            Allowed::TheSchedule,
            Does::Changes,
            false,
            true,
        ),
        (
            Limits::NONE,
            Allowed::TheSchedule,
            Does::Resumes,
            false,
            true,
        ),
        (Limits::NONE, Allowed::TheSchedule, Does::Runs, false, true),
        (
            agent(false),
            Allowed::TheSchedule,
            Does::Changes,
            false,
            true,
        ),
        (
            agent(false),
            Allowed::TheSchedule,
            Does::Resumes,
            false,
            true,
        ),
        (agent(false), Allowed::TheSchedule, Does::Runs, false, true),
        (agent(false), Allowed::Everywhere, Does::Changes, true, true),
        (agent(false), Allowed::Everywhere, Does::Resumes, true, true),
        (agent(false), Allowed::Everywhere, Does::Runs, true, true),
        // An agent that has less than a schedule has through no yes of its
        // own leaves it no more than the agent has.
        (
            Limits::NONE,
            Allowed::Everywhere,
            Does::Changes,
            false,
            false,
        ),
        (
            agent(false),
            Allowed::Everywhere,
            Does::Changes,
            false,
            false,
        ),
        (agent(false), Allowed::Everywhere, Does::Runs, false, false),
    ] {
        // Whether the yes is there already or comes only afterwards.
        for yes_comes_first in [true, false] {
            let case = format!("{made_by:?} {allowed:?} {does:?} {has_it} {yes_comes_first}");
            let schedule_id = crate::schedule::create_schedule_change(
                &fixture.state,
                request("echo first", ScriptFollowUp::DeliverOutput),
                ScheduleCreator::User,
                "test",
                None,
                made_by.clone(),
            )
            .await
            .unwrap()
            .id;
            let give = async || {
                let answer = RememberedAnswer {
                    subject: QuestionSubject::ToolCall {
                        tool: "shell".into(),
                        action: None,
                    },
                    remembered_for: match allowed {
                        Allowed::TheSchedule => RememberedFor::Schedule { schedule_id },
                        Allowed::Everywhere => RememberedFor::Everywhere,
                    },
                    leaves_out: Vec::new(),
                };
                fixture.storage.remember_answer(answer, None).await.unwrap();
            };
            if yes_comes_first {
                give().await;
            }
            let theirs = agent(has_it);
            let mut fired_with = Limits::NONE;
            match does {
                Does::Changes => {
                    let change = wire::UpdateScheduleRequest {
                        message: Some("Look after both queues.".into()),
                        ..Default::default()
                    };
                    crate::schedule::update_schedule_change(
                        &fixture.state,
                        schedule_id,
                        change,
                        "test",
                        None,
                        theirs,
                    )
                    .await
                    .unwrap();
                }
                Does::Resumes => {
                    crate::schedule::pause_schedule(&fixture.state, schedule_id)
                        .await
                        .unwrap();
                    crate::schedule::resume_schedule_change(
                        &fixture.state,
                        schedule_id,
                        "test",
                        None,
                        theirs,
                    )
                    .await
                    .unwrap();
                }
                Does::Runs => fired_with = theirs,
            }
            if !yes_comes_first {
                give().await;
            }
            let schedule = crate::schedule::get_schedule(&fixture.state, schedule_id)
                .await
                .unwrap();
            let run = crate::schedule::fire(
                &fixture.state,
                schedule,
                swage_storage::ScheduleRunTrigger::Manual,
                None,
                crate::schedule::FiredBy {
                    limits: fired_with,
                    ..crate::schedule::FiredBy::CLOCK
                },
            )
            .await
            .unwrap()
            .ended()
            .await
            .unwrap();
            // A yes given after the agent was done is newer than its limits.
            let runs = runs || !yes_comes_first;
            let ran = run.state != ScheduleRunState::Failed;
            assert_eq!(ran, runs, "{case}: {run:?}");
            for stored in fixture.storage.every_remembered_answer().await.unwrap() {
                fixture
                    .storage
                    .forget_answer(stored.id, "test", None)
                    .await
                    .unwrap();
            }
        }
    }
}

/// A script is work handed on like the rest of a schedule's run, so an agent
/// that may not run commands gets none run by leaving one in a script, nor by
/// starting a schedule the person made.
#[tokio::test(flavor = "multi_thread")]
async fn a_script_is_held_to_the_limits_its_run_came_with() {
    use swage_protocol::client::resource::{Resource, ResourceItem};

    let fixture = fixture(0, |_| {}).await;
    let of_the_agent = |list: fn(&mut RunAccess) -> &mut Vec<Resource>| {
        let mut access = RunAccess {
            preset: PermissionPreset::TakesWhatItNeeds,
            ..RunAccess::default()
        };
        list(&mut access).push(Resource::here(ResourceItem::Tool {
            name: "shell".into(),
        }));
        Limits::of(access)
    };
    let topic = fixture.storage.general_scope().await.unwrap();
    let session = swage_storage::SessionStore::create_session(
        fixture.storage.as_ref(),
        swage_storage::fixtures::new_session(topic.id),
    )
    .await
    .unwrap();
    let dir = tempfile::tempdir().unwrap();

    for (at, policy) in [
        request("true", ScriptFollowUp::DeliverOutput).session,
        SessionPolicy::Continuation {
            session_id: session.id,
        },
    ]
    .into_iter()
    .enumerate()
    {
        for (case, made, fired, runs) in [
            ("nobody limited", Limits::NONE, Limits::NONE, true),
            (
                "made where it is refused",
                of_the_agent(|access| &mut access.refused),
                Limits::NONE,
                false,
            ),
            (
                "made where it is asked about",
                of_the_agent(|access| &mut access.asks),
                Limits::NONE,
                false,
            ),
            (
                "fired where it is refused",
                Limits::NONE,
                of_the_agent(|access| &mut access.refused),
                false,
            ),
        ] {
            let mark = dir.path().join(format!("{at}-{case}"));
            let schedule = crate::schedule::create_schedule_change(
                &fixture.state,
                wire::CreateScheduleRequest {
                    session: policy.clone(),
                    ..request(
                        &format!("touch '{}'", mark.display()),
                        ScriptFollowUp::DeliverOutput,
                    )
                },
                ScheduleCreator::User,
                "test",
                None,
                made,
            )
            .await
            .unwrap();
            let schedule = crate::schedule::get_schedule(&fixture.state, schedule.id)
                .await
                .unwrap();
            let run = crate::schedule::fire(
                &fixture.state,
                schedule,
                swage_storage::ScheduleRunTrigger::Manual,
                None,
                crate::schedule::FiredBy {
                    limits: fired,
                    ..crate::schedule::FiredBy::CLOCK
                },
            )
            .await
            .unwrap()
            .ended()
            .await
            .unwrap();

            assert_eq!(mark.exists(), runs, "{case}: {run:?}");
            let problem = run.script.expect("the run keeps its script").problem;
            assert_eq!(problem.is_none(), runs, "{case}: {problem:?}");
            let decided = fixture.storage.list_audit_events().await.unwrap();
            let decided = decided.iter().find(|event| {
                event.event_kind == "resource_decided" && event.entity_id == run.id.to_string()
            });
            if case.ends_with("refused") {
                let decided = decided.expect("what was refused is on the run's record");
                assert_eq!(decided.entity_kind, "schedule_run");
                assert_eq!(decided.session_id.is_some(), at == 1);
                assert_eq!(decided.metadata["decision"], "refused");
            }
            if let Some(problem) = problem {
                assert!(problem.contains("Its agent"), "{case}: {problem}");
            }
        }
    }
}

/// A script an agent has a schedule run may do no more than the agent may in
/// the conversation it did that from, whether the schedule opens a
/// conversation each time or continues one that may do more. An agent that
/// runs somebody else's schedule holds that run in the same way, and the
/// person's own runs are held by nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_script_keeps_to_the_permissions_of_the_conversation_it_came_from() {
    use swage_protocol::client::permission::PermissionPreset::{Unrestricted, Workspace};

    let fixture = fixture(0, |config| config.permission_preset = Unrestricted).await;
    let topic = fixture.storage.general_scope().await.unwrap().id;
    let conversation = async |choice: PermissionChoice| {
        let id = fixture
            .storage
            .create_session(swage_storage::NewSession {
                agent_id: "gateway".into(),
                ..swage_storage::fixtures::new_session(topic)
            })
            .await
            .unwrap()
            .id;
        fixture
            .storage
            .set_session_permission_preset(id, choice)
            .await
            .unwrap();
        id
    };
    let held = conversation(ASKS_BEFORE_CHANGES).await;
    let freer = conversation(Unrestricted.into()).await;
    let agent_in = |session_id, choice| -> RouteCaller {
        crate::config_change::AgentCaller {
            tool: "schedule",
            session_id,
            agent_id: "gateway".into(),
            turn_id: None,
            access: Some(Arc::new(crate::turn::TurnAccess::for_tests(
                &fixture.state,
                session_id,
                choice,
            ))),
            reply_control: None,
        }
        .into()
    };
    let agent = || agent_in(held, ASKS_BEFORE_CHANGES);
    let marks = tempfile::tempdir().unwrap();
    let fresh = SessionPolicy::Fresh {
        topic_id: None,
        agent_id: "gateway".into(),
    };
    let continuing = SessionPolicy::Continuation { session_id: freer };

    for (case, session, made_by, fired_by, runs) in [
        ("fresh", fresh.clone(), Some(agent()), None, false),
        ("continuing", continuing.clone(), Some(agent()), None, false),
        ("fired", fresh.clone(), None, Some(agent()), false),
        (
            "fired-continuing",
            continuing.clone(),
            None,
            Some(agent()),
            false,
        ),
        (
            "freer",
            fresh.clone(),
            Some(agent_in(freer, Unrestricted.into())),
            None,
            true,
        ),
        ("persons", fresh, None, None, true),
        ("persons-continuing", continuing, None, None, true),
    ] {
        let ran = marks.path().join(case);
        let made_by = made_by.unwrap_or_default();
        let creator = match made_by.agent() {
            Some(_) => ScheduleCreator::Agent {
                agent_id: "gateway".into(),
            },
            None => ScheduleCreator::User,
        };
        let schedule = crate::schedule::create_schedule_change(
            &fixture.state,
            wire::CreateScheduleRequest {
                session,
                ..request(
                    &format!("touch '{}'", ran.display()),
                    ScriptFollowUp::DeliverOutput,
                )
            },
            creator,
            "schedule",
            made_by
                .agent()
                .map(|agent| crate::work_behind::AskedIn::session(agent.session_id)),
            made_by.limits().await,
        )
        .await
        .map_err(GatewayError::from)
        .unwrap()
        .id;

        let run = crate::schedule::fire_now(&fixture.state, schedule, fired_by.unwrap_or_default())
            .await
            .unwrap()
            .begun(&fixture.state)
            .await
            .unwrap();

        assert_eq!(ran.exists(), runs, "{case}: {run:?}");
        let recorded = fixture
            .storage
            .list_audit_events_filtered(swage_storage::AuditEventFilter {
                entity_kind: Some("schedule_run".into()),
                event_kind: Some("permission_preset_held".into()),
                limit: 100,
                ..Default::default()
            })
            .await
            .unwrap()
            .into_iter()
            .filter(|event| event.entity_id == run.id.to_string())
            .map(|event| event.metadata)
            .collect::<Vec<_>>();
        if runs {
            assert_eq!(run.state, ScheduleRunState::CompletedEmpty, "{case}");
            assert!(recorded.is_empty(), "{case}: {recorded:?}");
        } else {
            assert_eq!(run.state, ScheduleRunState::Failed, "{case}");
            assert_eq!(
                recorded,
                [json!({
                    "session_preset": Unrestricted,
                    "session_asks_before_changes": false,
                    "preset": Workspace,
                    "asks_before_changes": true,
                })],
                "{case}"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stored_secret_a_script_writes_is_kept_out_of_the_record_and_what_is_sent() {
    let fixture = fixture(0, |_| {}).await;
    fixture
        .storage
        .registered_secret_values()
        .replace(vec!["swordfish-4711".into()]);
    let schedule = fixture
        .schedule(
            "printf 'key swordfish'; echo '-4711'",
            ScriptFollowUp::DeliverOutput,
        )
        .await;

    let run = fixture.run(schedule).await;

    assert_eq!(run.state, ScheduleRunState::Completed, "{run:?}");
    let record = serde_json::to_string(&run).unwrap();
    assert!(!record.contains("swordfish-4711"), "{record}");
    assert!(!fixture.sent().await[0].content.contains("swordfish-4711"));
}

/// A stored secret is masked in what is saved, so a script with one in it
/// would be kept as another script: it is refused as it is given, and the
/// script a schedule has stays.
#[tokio::test(flavor = "multi_thread")]
async fn a_script_that_holds_a_stored_secret_is_refused_as_it_is_saved() {
    let fixture = fixture(0, |_| {}).await;
    let secrets = fixture.storage.registered_secret_values();
    let schedule = fixture
        .schedule("echo tuna-0815", ScriptFollowUp::DeliverOutput)
        .await;
    secrets.replace(vec!["swordfish-4711".into()]);

    let holding = request("login swordfish-4711", ScriptFollowUp::WakeAgent);
    let script = holding.script.clone().unwrap();
    let created =
        crate::schedule::create_schedule(&fixture.state, holding, ScheduleCreator::User).await;
    let changed = crate::schedule::update_schedule(
        &fixture.state,
        schedule,
        wire::UpdateScheduleRequest {
            script: Some(wire::ScheduleScriptUpdate::Set(script)),
            ..Default::default()
        },
    )
    .await;
    for refused in [created.unwrap_err(), changed.unwrap_err()] {
        let said = refused.to_string();
        assert!(said.contains("a secret stored in Swage"), "{said}");
        assert!(!said.contains("swordfish"), "{said}");
    }
    let kept = fixture.storage.list_schedules().await.unwrap();
    assert_eq!(kept.len(), 1);
    assert_eq!(
        kept[0].script.as_ref().unwrap().command,
        "echo tuna-0815",
        "the script it had"
    );

    // One stored after the script was saved is masked in the run's record,
    // and the run is still known as one of the schedule's present script.
    secrets.replace(vec!["swordfish-4711".into(), "tuna-0815".into()]);
    let run = fixture.run(schedule).await;
    assert_eq!(run.state, ScheduleRunState::Completed, "{run:?}");
    let record = serde_json::to_string(&run).unwrap();
    assert!(!record.contains("tuna-0815"), "{record}");
    let listed = crate::schedule::get_schedule_wire(&fixture.state, schedule)
        .await
        .unwrap();
    assert_eq!(
        listed.last_script_run.unwrap().script,
        listed.script.unwrap()
    );
}

/// What a whole job writes is what people are sent, so a line of it that
/// begins as the shell labels a command's errors is a line like any other.
#[tokio::test(flavor = "multi_thread")]
async fn output_that_reads_like_an_error_label_is_sent_whole() {
    let fixture = fixture(0, |_| {}).await;
    let schedule = fixture
        .schedule(
            "echo 'stderr: 3 warnings'; echo 'all sent'; echo 'a real one' >&2",
            ScriptFollowUp::DeliverOutput,
        )
        .await;

    let run = fixture.run(schedule).await;

    let script = run.script.expect("the run keeps its script");
    assert_eq!(script.output, "stderr: 3 warnings\nall sent\n");
    assert_eq!(script.errors, "a real one\n");
    assert_eq!(
        fixture.sent().await[0].content.trim(),
        "stderr: 3 warnings\nall sent"
    );
}

impl Fixture {
    /// Fire `schedule_id` and answer once its script is running, with the
    /// firing to await.
    async fn begin(
        &self,
        schedule_id: Uuid,
    ) -> tokio::task::JoinHandle<Result<wire::TriggerScheduleResponse, GatewayError>> {
        let state = self.state.clone();
        let firing =
            tokio::spawn(
                async move { crate::schedule::trigger_schedule(&state, schedule_id).await },
            );
        let begun = async {
            while !self.marks(schedule_id).exists() {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(20), begun)
            .await
            .expect("the script begins");
        firing
    }

    /// Where a schedule's long script leaves its marks.
    fn marks(&self, name: Uuid) -> std::path::PathBuf {
        self._dir.path().join(format!("marks-{name}"))
    }

    /// Have `schedule_id` run a script that writes something, leaves a mark
    /// and waits for the test to release it before leaving a second mark.
    async fn give_long_script(&self, schedule_id: Uuid) {
        let marks = self.marks(schedule_id);
        let marks = marks.display();
        self.give_script(
            schedule_id,
            format!(
                "echo half; echo begun >> '{marks}'; \
                 while test -f '{marks}' && ! test -f '{marks}.release'; do sleep 0.1; done; \
                 echo went-on >> '{marks}'"
            ),
        )
        .await;
    }

    async fn give_script(&self, schedule_id: Uuid, command: String) {
        crate::schedule::update_schedule(
            &self.state,
            schedule_id,
            wire::UpdateScheduleRequest {
                script: Some(wire::ScheduleScriptUpdate::Set(ScheduleScript {
                    command,
                    then: ScriptFollowUp::DeliverOutput,
                    timeout_secs: None,
                    needs: Vec::new(),
                })),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    }

    async fn ended(
        firing: tokio::task::JoinHandle<Result<wire::TriggerScheduleResponse, GatewayError>>,
    ) -> Result<wire::TriggerScheduleResponse, GatewayError> {
        tokio::time::timeout(std::time::Duration::from_secs(30), firing)
            .await
            .expect("the run ends")
            .unwrap()
    }

    /// That nothing of the script went on once its run had ended.
    async fn assert_the_script_is_gone(&self, schedule_id: Uuid) {
        let path = self.marks(schedule_id);
        // Only a script that survived Stop can see the release file.
        tokio::fs::write(path.with_extension("release"), b"")
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(2_500)).await;
        let marks = tokio::fs::read_to_string(path).await.unwrap();
        assert_eq!(marks, "begun\n");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn deleting_a_schedule_stops_its_script() {
    let fixture = fixture(0, |_| {}).await;
    let schedule = fixture
        .schedule("true", ScriptFollowUp::DeliverOutput)
        .await;
    fixture.give_long_script(schedule).await;
    let firing = fixture.begin(schedule).await;

    crate::schedule::delete_schedule(&fixture.state, schedule)
        .await
        .unwrap();

    Fixture::ended(firing).await.ok();
    assert!(fixture.sent().await.is_empty());
    assert!(
        fixture
            .state
            .running_scripts
            .stop(schedule, &RouteCaller::PERSON)
            .is_none()
    );
}

/// A script stopped by hand ends at once with its run, its schedule stays as
/// it was, and nobody is sent word of a failure.
#[tokio::test(flavor = "multi_thread")]
async fn a_running_script_is_stopped_and_its_schedule_stays() {
    let fixture = fixture(0, |_| {}).await;
    let schedule = fixture
        .schedule("true", ScriptFollowUp::DeliverOutput)
        .await;
    fixture.give_long_script(schedule).await;
    let stop = || crate::schedule::stop_script(&fixture.state, schedule, RouteCaller::PERSON);
    stop().await.expect_err("nothing is running yet");
    let firing = fixture.begin(schedule).await;

    // Edits change future runs. The current script is still stoppable.
    for change in [
        wire::ScheduleScriptUpdate::Set(ScheduleScript {
            command: "true".into(),
            then: ScriptFollowUp::WakeAgent,
            timeout_secs: None,
            needs: Vec::new(),
        }),
        wire::ScheduleScriptUpdate::Clear,
    ] {
        let edited = crate::schedule::update_schedule(
            &fixture.state,
            schedule,
            wire::UpdateScheduleRequest {
                script: Some(change),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let running = edited
            .last_script_run
            .expect("original script is still running");
        assert!(running.script.command.contains("echo begun"));
        assert_eq!(running.result, None);
    }

    let answered = stop().await.unwrap();
    let run = Fixture::ended(firing).await.unwrap().run;

    assert!(
        crate::schedule::get_schedule_wire(&fixture.state, schedule)
            .await
            .unwrap()
            .last_script_run
            .is_none()
    );
    assert_eq!(answered.id, run.id);
    assert_eq!(run.state, ScheduleRunState::Stopped, "{run:?}");
    assert_eq!(
        run.error_message.as_deref(),
        Some("You stopped the script before it finished.")
    );
    let script = run.script.expect("the run keeps its script");
    assert_eq!(script.result, Some(ScriptResult::Stopped));
    assert_eq!(script.output, "half\n", "what it had written is kept");
    fixture.assert_the_script_is_gone(schedule).await;
    assert!(fixture.sent().await.is_empty());
    let events = fixture.storage.list_audit_events().await.unwrap();
    let ended = events
        .iter()
        .find(|event| event.event_kind == "script_ended")
        .expect("the ending's audit event");
    assert_eq!(ended.metadata["stopped_by"], "user");

    stop().await.expect_err("it is over");
    let listed = crate::schedule::get_schedule_wire(&fixture.state, schedule)
        .await
        .unwrap();
    assert_eq!(listed.status, wire::ScheduleStatus::Active);
    assert!(listed.next_run_at.is_some());
}

/// An agent the person allows can stop one too, and the run says it was the
/// agent.
#[tokio::test(flavor = "multi_thread")]
async fn an_agent_stops_a_running_script_as_itself() {
    use swage_tool::tool::Tool as _;

    let fixture = fixture(0, |_| {}).await;
    let schedule = fixture
        .schedule("true", ScriptFollowUp::DeliverOutput)
        .await;
    fixture.give_long_script(schedule).await;
    let firing = fixture.begin(schedule).await;
    let topic = fixture.storage.general_scope().await.unwrap();
    let session = swage_storage::SessionStore::create_session(
        fixture.storage.as_ref(),
        swage_storage::fixtures::new_session(topic.id),
    )
    .await
    .unwrap();
    let (events, _) = tokio::sync::mpsc::unbounded_channel();
    let context = crate::tool_executor::GatewayToolContext::new(
        &swage_tool::context::MockToolContext::new("gateway", session.id.to_string()),
        events,
        Arc::clone(&fixture.storage) as Arc<dyn Storage>,
    )
    .with_app_state(Some(fixture.state.clone()));

    let answer = crate::tool::schedule::ScheduleTool
        .execute(
            json!({ "action": "stop_script", "schedule_id": schedule }),
            &context,
        )
        .await
        .unwrap();
    let run = Fixture::ended(firing).await.unwrap().run;

    assert_eq!(answer["run_id"], run.id.to_string());
    assert_eq!(
        run.error_message.as_deref(),
        Some("An agent stopped the script before it finished.")
    );
    let events = fixture.storage.list_audit_events().await.unwrap();
    assert!(
        events
            .iter()
            .any(|event| event.metadata["action"] == "stop_schedule_script"),
        "{events:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_script_that_is_the_whole_job_takes_no_model_check() {
    let fixture = fixture(0, |config| {
        config.providers.entries.insert(
            "mock".into(),
            swage_config::ProviderEndpointConfig::default(),
        );
        config.models.entries.insert(
            "small".into(),
            swage_config::ModelEndpointConfig {
                provider_id: "mock".into(),
                model_id: "small-model".into(),
                ..Default::default()
            },
        );
    })
    .await;
    let gate = GateConfig {
        model: "small".into(),
        criteria: None,
        observations: Vec::new(),
    };
    let error = crate::schedule::create_schedule(
        &fixture.state,
        wire::CreateScheduleRequest {
            gate: Some(gate.clone()),
            ..request("true", ScriptFollowUp::DeliverOutput)
        },
        ScheduleCreator::User,
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("whole job"), "{error}");

    // Nor may a change to one of the two bring them together.
    let schedule = crate::schedule::create_schedule(
        &fixture.state,
        wire::CreateScheduleRequest {
            gate: Some(gate),
            ..request("true", ScriptFollowUp::WakeAgent)
        },
        ScheduleCreator::User,
    )
    .await
    .unwrap();
    fixture.state.replace_provider(Arc::new(
        crate::test_support::MockProvider::new(Vec::new())
            .with_completion_text(r#"{"decision":"skip","reasoning":"nothing changed"}"#),
    ));
    let skipped = fixture.run(schedule.id).await;
    assert_eq!(skipped.skip_reason, Some(SkipReason::Gate), "{skipped:?}");
    assert_eq!(skipped.session_id, None);
    let events = fixture.storage.list_audit_events().await.unwrap();
    let ended = events
        .iter()
        .find(|event| {
            event.event_kind == "script_ended" && event.entity_id == skipped.id.to_string()
        })
        .unwrap();
    assert_eq!(ended.summary, "schedule script finished successfully");

    let mut script = schedule.script.expect("its script");
    script.then = ScriptFollowUp::DeliverOutput;
    crate::schedule::update_schedule(
        &fixture.state,
        schedule.id,
        wire::UpdateScheduleRequest {
            script: Some(wire::ScheduleScriptUpdate::Set(script)),
            ..Default::default()
        },
    )
    .await
    .unwrap_err();
}

/// One that ends by itself just after its schedule was deleted has no run
/// left to end, and what it wrote goes nowhere.
#[tokio::test(flavor = "multi_thread")]
async fn a_script_that_outlives_its_schedule_sends_nothing() {
    let fixture = fixture(0, |_| {}).await;
    let schedule = fixture
        .schedule("true", ScriptFollowUp::DeliverOutput)
        .await;
    let marks = fixture.marks(schedule);
    fixture
        .give_script(
            schedule,
            format!("echo begun >> '{}'; sleep 1; echo done", marks.display()),
        )
        .await;
    let firing = fixture.begin(schedule).await;

    crate::schedule::delete_schedule(&fixture.state, schedule)
        .await
        .unwrap();

    Fixture::ended(firing).await.unwrap_err();
    assert!(fixture.sent().await.is_empty());
}

/// Whoever starts a run is answered while its script goes on.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_answers_before_a_long_script_has_ended() {
    let fixture = fixture(0, |_| {}).await;
    let schedule = fixture
        .schedule("true", ScriptFollowUp::DeliverOutput)
        .await;
    fixture.give_long_script(schedule).await;

    let run = crate::schedule::fire_now(&fixture.state, schedule, RouteCaller::PERSON)
        .await
        .unwrap()
        .begun_within(&fixture.state, std::time::Duration::from_secs(1))
        .await
        .unwrap();

    assert_eq!(run.state, ScheduleRunState::Pending, "{run:?}");
    let script = run.script.expect("the script it is running");
    assert_eq!(script.result, None);
    crate::schedule::stop_script(&fixture.state, schedule, RouteCaller::PERSON)
        .await
        .expect("the script goes on until it is stopped");
}

/// A script whose ending the store would not take reads as over, so nobody
/// is offered a way to stop it.
#[tokio::test(flavor = "multi_thread")]
async fn a_script_whose_ending_was_not_recorded_is_not_left_running() {
    let fixture = fixture(0, |_| {}).await;
    let schedule = fixture.schedule("true", ScriptFollowUp::WakeAgent).await;
    fixture
        .storage
        .with_conn(|conn| {
            conn.execute_batch(
                "CREATE TRIGGER refuse_ending BEFORE UPDATE ON schedule_runs
                 WHEN json_extract(NEW.script_json, '$.exit_code') IS NOT NULL
                 BEGIN SELECT RAISE(ABORT, 'ending refused'); END;",
            )
        })
        .await
        .unwrap();

    let run = fixture.run(schedule).await;

    assert_eq!(run.state, ScheduleRunState::Failed, "{run:?}");
    let script = run.script.expect("the run keeps its script");
    assert_eq!(script.result, Some(ScriptResult::Failed));
    assert!(script.ended_at.is_some());
    assert_eq!(fixture.times_asked(), 0);
}

/// Whether a failure has been told is kept with the schedule: it does not
/// depend on how many runs are kept, and word that reached nobody is sent
/// again by the next failure.
#[tokio::test(flavor = "multi_thread")]
async fn word_of_a_failure_is_sent_until_it_arrives_and_then_no_more() {
    let fixture = fixture(0, |_| {}).await;
    let forgotten = async || {
        fixture
            .storage
            .prune_schedule_runs(Utc::now(), std::time::Duration::from_secs(3600), 0)
            .await
            .unwrap()
    };
    let schedule = fixture.schedule("exit 4", ScriptFollowUp::WakeAgent).await;
    for _ in 0..2 {
        fixture.run(schedule).await;
        assert_eq!(forgotten().await, 1);
    }
    assert_eq!(fixture.sent().await.len(), 1, "told once, whatever is kept");

    let unreachable = crate::schedule::create_schedule(
        &fixture.state,
        wire::CreateScheduleRequest {
            routing: Some(to_address("http://127.0.0.1:1/".into())),
            ..request("exit 4", ScriptFollowUp::WakeAgent)
        },
        ScheduleCreator::User,
    )
    .await
    .unwrap()
    .id;
    for _ in 0..2 {
        let run = fixture.run(unreachable).await;
        assert_eq!(run.deliveries.len(), 1, "{run:?}");
        assert_eq!(run.deliveries[0].status, wire::RunDeliveryStatus::Failed);
    }
}

pub(in crate::schedule) fn to_address(
    url: String,
) -> crate::channel_gateway::DeliveryRoutingRequest {
    crate::channel_gateway::DeliveryRoutingRequest {
        explicit_targets: vec![crate::channel_gateway::DeliveryTarget::Webhook { url }],
        store_local_output: false,
        ..crate::channel_gateway::DeliveryRoutingRequest::local_only()
    }
}

// A bound socket refuses connections until listen(), without giving
// another test a chance to take the destination between deliveries.
fn refusing_destination() -> tokio::net::TcpSocket {
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    socket
}

#[tokio::test(flavor = "multi_thread")]
async fn retrying_a_notice_counts_only_while_the_same_trouble_lasts() {
    let fixture = fixture(0, |_| {}).await;
    let state = &fixture.state;
    let destination = refusing_destination();
    let address = destination.local_addr().unwrap();
    let create = async |agent: &str| {
        let mut req = request("exit 4", ScriptFollowUp::DeliverOutput);
        req.session = SessionPolicy::Fresh {
            topic_id: None,
            agent_id: agent.into(),
        };
        req.routing = Some(to_address(format!("http://{address}/")));
        crate::schedule::create_schedule(state, req, ScheduleCreator::User)
            .await
            .unwrap()
            .id
    };
    crate::service::upsert_agent_definition(state, reader(), "test", None)
        .await
        .unwrap();
    let missing = create("reader").await;
    let failing = create("gateway").await;
    let recovered = create("gateway").await;
    crate::service::delete_agent_definition(state, "reader", None, "test", None)
        .await
        .unwrap();
    let mut pending = Vec::new();
    for id in [missing, failing, recovered] {
        let run = fixture.run(id).await;
        assert_eq!(run.deliveries[0].status, wire::RunDeliveryStatus::Failed);
        pending.push((id, run.id));
    }
    fixture.give_script(recovered, "true".into()).await;
    assert_eq!(
        fixture.run(recovered).await.state,
        ScheduleRunState::CompletedEmpty
    );
    fixture.give_script(recovered, "exit 4".into()).await;
    let listener = destination.listen(128).unwrap();
    let app = axum::Router::new().route("/", axum::routing::post(|| async { "received" }));
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    for (id, run_id) in pending {
        let sent = crate::schedule::send_run_again(
            state,
            id,
            run_id,
            Default::default(),
            RouteCaller::PERSON,
        )
        .await
        .unwrap();
        assert_eq!(sent.state, ScheduleRunState::Failed);
        assert_eq!(sent.deliveries[0].status, wire::RunDeliveryStatus::Sent);
        let next = fixture.run(id).await;
        assert_eq!(next.state, ScheduleRunState::Failed);
        assert_eq!(
            next.deliveries.len(),
            usize::from(id == recovered),
            "{next:?}"
        );
    }
    server.abort();
}

/// Output that could not be sent is on the run and the schedule as unsent,
/// and is sent again without the script being run again.
#[tokio::test(flavor = "multi_thread")]
async fn output_that_did_not_arrive_is_sent_again_from_the_record() {
    let fixture = fixture(0, |_| {}).await;
    let destination = refusing_destination();
    let address = destination.local_addr().unwrap();
    let schedule = crate::schedule::create_schedule(
        &fixture.state,
        wire::CreateScheduleRequest {
            routing: Some(to_address(format!("http://{address}/"))),
            ..request(
                "echo run >> runs; wc -l < runs",
                ScriptFollowUp::DeliverOutput,
            )
        },
        ScheduleCreator::User,
    )
    .await
    .unwrap()
    .id;
    let listed = async || {
        crate::schedule::get_schedule_wire(&fixture.state, schedule)
            .await
            .unwrap()
    };
    let send_again = async |run| {
        crate::schedule::send_run_again(
            &fixture.state,
            schedule,
            run,
            Default::default(),
            RouteCaller::PERSON,
        )
        .await
    };

    let run = fixture.run(schedule).await;
    assert_eq!(run.state, ScheduleRunState::Failed, "{run:?}");
    let undelivered = listed().await.undelivered.expect("it did not arrive");
    assert_eq!(undelivered.run_id, run.id);
    assert_eq!(undelivered.deliveries.len(), 1, "{undelivered:?}");
    let problem = undelivered.deliveries[0].problem.clone().unwrap();
    assert!(problem.contains("could not be reached"), "{problem}");
    send_again(run.id)
        .await
        .expect_err("nothing answers there yet");

    // Changing tomorrow's destinations clears the warning on the card,
    // without rewriting where this run went or redirecting its retry.
    let changed = crate::schedule::update_schedule(
        &fixture.state,
        schedule,
        wire::UpdateScheduleRequest {
            routing: Some(crate::channel_gateway::DeliveryRoutingRequest::local_only()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(changed.undelivered, None);
    assert_eq!(listed().await.undelivered, None);

    let (taken, mut takes) = tokio::sync::mpsc::unbounded_channel();
    let listener = destination.listen(128).unwrap();
    let app = axum::Router::new().route(
        "/",
        axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
            let taken = taken.clone();
            async move { taken.send(body).unwrap() }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let sent = send_again(run.id).await.unwrap();

    assert_eq!(
        takes.recv().await.unwrap()["content"]
            .as_str()
            .map(str::trim),
        Some("1")
    );
    assert_eq!(sent.state, ScheduleRunState::Completed, "{sent:?}");
    assert_eq!(sent.error_message, None);
    assert!(
        sent.deliveries
            .iter()
            .all(|delivery| delivery.status == wire::RunDeliveryStatus::Sent),
        "{sent:?}"
    );
    assert_eq!(listed().await.undelivered, None);
    let error = send_again(run.id).await.unwrap_err().to_string();
    assert!(error.contains("nothing was sent again"), "{error}");
    server.abort();
}

pub(in crate::schedule) fn reader() -> swage_storage::NewAgentDefinition {
    swage_storage::NewAgentDefinition {
        light_work: false,
        id: "reader".into(),
        topic_id: None,
        display_name: "Reader".into(),
        description: "Reads.".into(),
        instructions: "Read.".into(),
        model_id: None,
        tool_permissions: Some(json!({ "allow": [], "deny": ["shell"], "bundles": {} })),
        skills: Vec::new(),
        output_schema: None,
        output_max_retries: None,
    }
}

/// A schedule works in the folder the person allowed it, whether it fires
/// while its conversation is free or has to wait its turn there.
#[tokio::test(flavor = "multi_thread")]
async fn a_schedule_works_in_its_allowed_folder_when_its_conversation_is_busy() {
    use swage_protocol::client::question::{
        LocationAccess, QuestionSubject, RememberedAnswer, RememberedFor,
    };
    use swage_protocol::client::resource::WaitsForYes;
    use swage_storage::{ApprovalStore, SessionStore, WorkspaceAttachmentStore};

    let folders = tempfile::tempdir().unwrap();
    let accounts = folders.path().canonicalize().unwrap().join("accounts");
    std::fs::create_dir(&accounts).unwrap();
    let folder = Resource::folder(accounts.to_str().unwrap(), LocationAccess::Write);
    let fixture = fixture(2, |config| {
        config
            .waits_for_yes
            .0
            .push(WaitsForYes::Resource(folder.clone()));
    })
    .await;
    let (state, storage) = (&fixture.state, &fixture.storage);
    // As the gateway does when it starts, so that no turn takes the list for
    // one the person has only now made.
    crate::security_settings::record_install_settings_in_force(state)
        .await
        .unwrap();
    let topic_id = storage.general_scope().await.unwrap().id;
    let attachment = storage
        .create_workspace_attachment(swage_storage::model::NewWorkspaceAttachment {
            topic_id,
            label: "accounts".into(),
            path: accounts.display().to_string(),
            permissions: vec!["read".into(), "write".into()],
            is_trusted: true,
        })
        .await
        .unwrap();
    let session_id = storage
        .create_session(swage_storage::NewSession {
            active_workspace_attachment_id: Some(attachment.id),
            agent_id: "gateway".into(),
            ..swage_storage::fixtures::new_session(topic_id)
        })
        .await
        .unwrap()
        .id;
    swage_storage::ThreadStore::create(
        storage.as_ref(),
        swage_storage::model::NewThread {
            session_id,
            agent_id: "gateway".into(),
        },
    )
    .await
    .unwrap();
    let schedule = crate::schedule::create_schedule(
        state,
        wire::CreateScheduleRequest {
            session: SessionPolicy::Continuation { session_id },
            script: None,
            ..request("true", ScriptFollowUp::WakeAgent)
        },
        ScheduleCreator::User,
    )
    .await
    .unwrap();
    storage
        .remember_answer(
            RememberedAnswer {
                subject: QuestionSubject::for_resource(&folder),
                remembered_for: RememberedFor::Schedule {
                    schedule_id: schedule.id,
                },
                leaves_out: Vec::new(),
            },
            None,
        )
        .await
        .unwrap();
    for busy in [false, true] {
        if busy {
            state
                .occupy_session(session_id, tokio_util::sync::CancellationToken::new())
                .await;
        }
        let run = fixture.run(schedule.id).await;
        if busy {
            assert_eq!(run.state, ScheduleRunState::Pending);
            state.vacate_session(session_id).await;
            crate::turn_queue::drain_queue(state, session_id)
                .await
                .unwrap();
        }
        // A run that wakes its agent answers before the agent has.
        tokio::time::timeout(std::time::Duration::from_secs(20), async {
            while fixture.times_asked() <= usize::from(busy) {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("the agent was not woken: {run:?}"));
        let asked = fixture.asked.lock().unwrap();
        let told: String = asked
            .last()
            .unwrap()
            .messages
            .iter()
            .map(swage_core::ChatMessage::text_content)
            .collect();
        let last_place = told.rsplit("Working directory: ").next().unwrap();
        assert!(
            last_place.starts_with(accounts.to_str().unwrap()),
            "busy: {busy}, {told}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_queued_schedule_loses_its_agent_while_the_conversation_is_busy() {
    for (shadowed, scripted) in [(false, false), (true, false), (false, true)] {
        Box::pin(delete_while_queued(shadowed, scripted)).await;
    }
}

async fn delete_while_queued(shadowed: bool, scripted: bool) {
    let fixture = fixture(1, |_| {}).await;
    let state = &fixture.state;
    let mut restricted = reader();
    if scripted {
        restricted.tool_permissions = None;
    }
    if shadowed {
        let mut global = reader();
        global.tool_permissions = None;
        crate::service::upsert_agent_definition(state, global, "test", None)
            .await
            .unwrap();
        restricted.topic_id = Some(fixture.storage.general_scope().await.unwrap().id);
    }
    let scope = restricted.topic_id;
    crate::service::upsert_agent_definition(state, restricted, "test", None)
        .await
        .unwrap();
    let make = async |session| {
        crate::schedule::create_schedule(
            state,
            wire::CreateScheduleRequest {
                session,
                script: None,
                ..request("true", ScriptFollowUp::WakeAgent)
            },
            ScheduleCreator::User,
        )
        .await
    };
    let first = make(SessionPolicy::Fresh {
        topic_id: None,
        agent_id: "reader".into(),
    })
    .await
    .unwrap();
    let session_id = fixture.run(first.id).await.session_id.unwrap();
    let continuation = || SessionPolicy::Continuation { session_id };
    let schedule = make(continuation()).await.unwrap();
    let marker = fixture.marks(schedule.id);
    if scripted {
        crate::schedule::update_schedule(
            state,
            schedule.id,
            wire::UpdateScheduleRequest {
                script: Some(wire::ScheduleScriptUpdate::Set(ScheduleScript {
                    command: format!("echo done > '{}'", marker.display()),
                    then: ScriptFollowUp::WakeAgent,
                    timeout_secs: None,
                    needs: Vec::new(),
                })),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    }
    state
        .occupy_session(session_id, tokio_util::sync::CancellationToken::new())
        .await;
    let queued = fixture.run(schedule.id).await;
    assert_eq!(queued.state, ScheduleRunState::Pending);
    if scripted {
        assert!(marker.exists());
        crate::schedule::update_schedule(
            state,
            schedule.id,
            wire::UpdateScheduleRequest {
                script: Some(wire::ScheduleScriptUpdate::Clear),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    }
    let deleted = crate::service::delete_agent_definition(state, "reader", scope, "test", None)
        .await
        .unwrap();
    let ids: Vec<_> = deleted
        .schedules_without_agent
        .iter()
        .map(|item| item.id)
        .collect();
    assert_eq!(ids.len(), 2);
    for id in [first.id, schedule.id] {
        assert!(ids.contains(&id));
        assert!(
            crate::schedule::get_schedule_wire(state, id)
                .await
                .unwrap()
                .agent_missing
        );
    }
    assert_eq!(fixture.run(first.id).await.state, ScheduleRunState::Failed);
    if shadowed {
        // A new schedule can deliberately choose the surviving global agent.
        assert!(!make(continuation()).await.unwrap().agent_missing);
    } else {
        assert!(
            make(continuation())
                .await
                .unwrap_err()
                .to_string()
                .contains("no agent")
        );
    }
    state.vacate_session(session_id).await;
    let error = crate::turn_queue::drain_queue(state, session_id)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("has been deleted"), "{error}");
    let run = fixture
        .storage
        .get_schedule_run(queued.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(run.state, ScheduleRunState::Failed);
    let notice = fixture
        .sent()
        .await
        .into_iter()
        .find(|record| record.run_id == Some(queued.id))
        .unwrap();
    for text in [run.error_message.unwrap(), notice.content] {
        assert!(text.contains("has been deleted"), "{text}");
        assert!(text.contains("agent did not start"), "{text}");
        assert_eq!(text.contains("script finished"), scripted, "{text}");
        assert!(!text.contains("did not run"), "{text}");
    }
    assert_eq!(fixture.times_asked(), 1);
    assert_eq!(
        fixture.run(schedule.id).await.state,
        ScheduleRunState::Failed
    );
    if shadowed {
        let global = crate::service::delete_agent_definition(state, "reader", None, "test", None)
            .await
            .unwrap();
        assert_eq!(
            global.schedules_without_agent.len(),
            1,
            "already blocked schedules do not use the global agent"
        );
        crate::service::upsert_agent_definition(state, reader(), "test", None)
            .await
            .unwrap();
        assert!(
            crate::schedule::get_schedule_wire(state, first.id)
                .await
                .unwrap()
                .agent_missing
        );
        let mut restored = reader();
        restored.topic_id = scope;
        crate::service::upsert_agent_definition(state, restored, "test", None)
            .await
            .unwrap();
        assert!(
            !crate::schedule::get_schedule_wire(state, first.id)
                .await
                .unwrap()
                .agent_missing
        );
    }
}

/// A run whose agent has been deleted starts neither its script nor a
/// session, on whichever of the two the agent was kept from, and says what
/// to do. Whoever the schedule delivers to is told once.
#[tokio::test(flavor = "multi_thread")]
async fn a_schedule_does_not_run_once_its_agent_is_deleted() {
    let fixture = fixture(1, |_| {}).await;
    let as_reader = |script| wire::CreateScheduleRequest {
        session: SessionPolicy::Fresh {
            topic_id: None,
            agent_id: "reader".into(),
        },
        script,
        ..request("true", ScriptFollowUp::DeliverOutput)
    };
    let make = async |request| {
        crate::schedule::create_schedule(&fixture.state, request, ScheduleCreator::User).await
    };

    let refused = make(as_reader(None)).await.unwrap_err().to_string();
    assert!(refused.contains("no agent “reader”"), "{refused}");

    crate::service::upsert_agent_definition(&fixture.state, reader(), "test", None)
        .await
        .unwrap();
    let ran = fixture._dir.path().join("ran");
    let scripted = make(as_reader(Some(ScheduleScript {
        command: format!("touch '{}'", ran.display()),
        then: ScriptFollowUp::DeliverOutput,
        timeout_secs: None,
        needs: Vec::new(),
    })))
    .await
    .unwrap()
    .id;
    let asking = make(as_reader(None)).await.unwrap().id;
    let deleted =
        crate::service::delete_agent_definition(&fixture.state, "reader", None, "test", None)
            .await
            .unwrap();
    let mut left: Vec<_> = deleted
        .schedules_without_agent
        .iter()
        .map(|schedule| schedule.id)
        .collect();
    left.sort();
    let mut expected = vec![scripted, asking];
    expected.sort();
    assert_eq!(left, expected);

    for schedule in [scripted, asking] {
        for time in 0..2 {
            let run = fixture.run(schedule).await;
            assert_eq!(run.state, ScheduleRunState::Failed, "{run:?}");
            assert_eq!(run.session_id, None);
            assert!(run.script.is_none(), "{run:?}");
            let message = run.error_message.expect("why it did not run");
            assert!(message.contains("“reader”, has been deleted"), "{message}");
            assert!(
                message.contains("agent did not start") && !message.contains("script finished"),
                "{message}"
            );
            assert_eq!(run.deliveries.len(), usize::from(time == 0), "{time}");
        }
        let listed = crate::schedule::get_schedule_wire(&fixture.state, schedule)
            .await
            .unwrap();
        assert!(listed.agent_missing);
        crate::schedule::resume_schedule(&fixture.state, schedule)
            .await
            .unwrap_err();
        crate::schedule::pause_schedule(&fixture.state, schedule)
            .await
            .expect("it can still be paused");
    }
    assert!(!ran.exists(), "the script ran without its agent");
    assert_eq!(fixture.times_asked(), 0);
    let sent = fixture.sent().await;
    assert_eq!(sent.len(), 2, "one for each schedule: {sent:?}");
    assert!(
        sent[0].content.contains("Look after the queue."),
        "{sent:?}"
    );

    // With the agent back the schedule runs again, and its going a second
    // time is told of again.
    crate::service::upsert_agent_definition(&fixture.state, reader(), "test", None)
        .await
        .unwrap();
    let run = fixture.run(asking).await;
    assert_eq!(run.state, ScheduleRunState::Completed, "{run:?}");
    crate::service::delete_agent_definition(&fixture.state, "reader", None, "test", None)
        .await
        .unwrap();
    let run = fixture.run(asking).await;
    assert_eq!(run.deliveries.len(), 1, "{run:?}");
}

/// An agent is told that a run is the first only where none came before it.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_after_a_skipped_one_is_not_called_the_first() {
    let fixture = fixture(1, |_| {}).await;
    let schedule = fixture
        .schedule(
            "test -e seen || { touch seen; echo '{\"wakeAgent\": false}'; }",
            ScriptFollowUp::WakeAgent,
        )
        .await;

    assert_eq!(fixture.run(schedule).await.state, ScheduleRunState::Skipped);
    assert_eq!(
        fixture.run(schedule).await.state,
        ScheduleRunState::Completed
    );

    let asked = format!("{:?}", fixture.asked.lock().unwrap()[0].messages);
    assert!(asked.contains("was skipped"), "{asked}");
    assert!(!asked.contains("first run"), "{asked}");
}

#[tokio::test(flavor = "multi_thread")]
async fn one_offs_keep_the_agent_warning_while_they_can_be_run_again() {
    for delete_before_tick in [true, false] {
        let fixture = fixture(1, |_| {}).await;
        let state = &fixture.state;
        crate::service::upsert_agent_definition(state, reader(), "test", None)
            .await
            .unwrap();
        let due = Utc::now() + chrono::Duration::minutes(5);
        let created = crate::schedule::create_schedule(
            state,
            wire::CreateScheduleRequest {
                spec: wire::ScheduleSpec::OneShot {
                    at: due.to_rfc3339(),
                    time_zone: None,
                },
                session: SessionPolicy::Fresh {
                    topic_id: None,
                    agent_id: "reader".into(),
                },
                script: None,
                ..request("true", ScriptFollowUp::WakeAgent)
            },
            ScheduleCreator::User,
        )
        .await
        .unwrap();
        let delete = async || {
            let change =
                crate::service::delete_agent_definition(state, "reader", None, "test", None)
                    .await
                    .unwrap();
            assert_eq!(change.schedules_without_agent.len(), 1);
            assert_eq!(change.schedules_without_agent[0].id, created.id);
        };
        if delete_before_tick {
            delete().await;
        }
        let mut runs = crate::schedule::tick_once(state, due).await.unwrap();
        assert_eq!(runs.len(), 1);
        runs.pop().unwrap().await.unwrap();
        let history = fixture
            .storage
            .list_schedule_runs(created.id)
            .await
            .unwrap();
        assert_eq!(
            history[0].state,
            if delete_before_tick {
                ScheduleRunState::Failed
            } else {
                ScheduleRunState::Completed
            }
        );
        if !delete_before_tick {
            delete().await;
        }
        let listed = crate::schedule::get_schedule_wire(state, created.id)
            .await
            .unwrap();
        assert_eq!(listed.status, wire::ScheduleStatus::Completed);
        assert!(listed.agent_missing);
        assert_eq!(
            fixture.run(created.id).await.state,
            ScheduleRunState::Failed
        );
        crate::service::upsert_agent_definition(state, reader(), "test", None)
            .await
            .unwrap();
        assert!(
            !crate::schedule::get_schedule_wire(state, created.id)
                .await
                .unwrap()
                .agent_missing
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn run_now_is_remembered_after_a_skipped_script_ages_out() {
    for by_agent in [false, true] {
        let fixture = fixture(1, |_| {}).await;
        let schedule = fixture
            .schedule(
                "test -e seen || { touch seen; echo '{\"wakeAgent\": false}'; }",
                ScriptFollowUp::WakeAgent,
            )
            .await;
        crate::schedule::pause_schedule(&fixture.state, schedule)
            .await
            .unwrap();
        let caller = if by_agent {
            let topic = fixture.storage.general_scope().await.unwrap();
            let session = fixture
                .storage
                .create_session(swage_storage::fixtures::new_session(topic.id))
                .await
                .unwrap();
            let base = swage_tool::context::MockToolContext::new("gateway", session.id.to_string());
            let mut context = crate::tool_executor::GatewayToolContext::new(
                &base,
                tokio::sync::mpsc::unbounded_channel().0,
                Arc::clone(&fixture.state.storage),
            );
            // An agent that may run commands has the script it starts run.
            context.access = Some(Arc::new(crate::turn::TurnAccess::for_tests(
                &fixture.state,
                session.id,
                PermissionPreset::Unrestricted,
            )));
            crate::config_change::AgentCaller::from_tool("schedule", &context)
                .unwrap()
                .into()
        } else {
            RouteCaller::PERSON
        };
        let skipped = crate::schedule::fire_now(&fixture.state, schedule, caller)
            .await
            .unwrap()
            .ended()
            .await
            .unwrap();
        assert_eq!(skipped.state, ScheduleRunState::Skipped);
        assert_eq!(
            skipped.trigger,
            if by_agent {
                wire::ScheduleRunTrigger::Agent
            } else {
                wire::ScheduleRunTrigger::Manual
            }
        );
        let removed = fixture
            .storage
            .prune_schedule_runs(
                Utc::now() + chrono::Duration::days(2),
                std::time::Duration::from_secs(86400),
                10,
            )
            .await
            .unwrap();
        assert_eq!(removed, 1);
        let listed = crate::schedule::get_schedule_wire(&fixture.state, schedule)
            .await
            .unwrap();
        assert_eq!(listed.status, wire::ScheduleStatus::Paused);
        assert_eq!(listed.last_run_at, Some(skipped.created_at));
        assert_eq!(
            fixture.run(schedule).await.state,
            ScheduleRunState::Completed
        );
        let asked = format!("{:?}", fixture.asked.lock().unwrap()[0].messages);
        assert!(
            asked.contains("No earlier run of this schedule is on record"),
            "{asked}"
        );
        assert!(!asked.contains("first run"), "{asked}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn deleting_an_agent_during_a_script_reports_the_work_already_done() {
    let fixture = fixture(0, |_| {}).await;
    let state = &fixture.state;
    let mut agent = reader();
    agent.tool_permissions = None;
    crate::service::upsert_agent_definition(state, agent, "test", None)
        .await
        .unwrap();
    let mut req = request("true", ScriptFollowUp::WakeAgent);
    req.session = SessionPolicy::Fresh {
        topic_id: None,
        agent_id: "reader".into(),
    };
    let id = crate::schedule::create_schedule(state, req, ScheduleCreator::User)
        .await
        .unwrap()
        .id;
    let marker = fixture.marks(id);
    let command = format!(
        "echo begun > '{0}'; while ! test -f '{0}.release'; do sleep 0.1; done; echo done >> '{0}'",
        marker.display()
    );
    crate::schedule::update_schedule(
        state,
        id,
        wire::UpdateScheduleRequest {
            script: Some(wire::ScheduleScriptUpdate::Set(ScheduleScript {
                command,
                then: ScriptFollowUp::WakeAgent,
                timeout_secs: None,
                needs: Vec::new(),
            })),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let firing = fixture.begin(id).await;
    crate::service::delete_agent_definition(state, "reader", None, "test", None)
        .await
        .unwrap();
    tokio::fs::write(marker.with_extension("release"), b"")
        .await
        .unwrap();
    let run = Fixture::ended(firing).await.unwrap().run;
    assert_eq!(run.state, ScheduleRunState::Failed);
    assert_eq!(
        tokio::fs::read_to_string(marker).await.unwrap(),
        "begun\ndone\n"
    );
    assert_eq!(fixture.times_asked(), 0);
    let notice = &fixture.sent().await[0].content;
    assert!(
        notice.contains("The script finished, but the agent did not start"),
        "{notice}"
    );
    assert!(notice.contains(&run.error_message.unwrap()));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_destination_edit_checks_what_was_read_both_before_and_after_validation() {
    let fixture = fixture(0, |_| {}).await;
    let state = &fixture.state;
    let id = fixture
        .schedule("true", ScriptFollowUp::DeliverOutput)
        .await;
    let original = crate::schedule::get_schedule_wire(state, id).await.unwrap();
    let edit = wire::UpdateScheduleRequest {
        expected_routing: Some(original.routing.clone()),
        routing: Some(to_address("https://example.com/replacement".into())),
        message: Some("Do not partially apply".into()),
        ..Default::default()
    };
    let before = crate::schedule::get_schedule(state, id).await.unwrap();
    let (_, validated) = crate::schedule::resolve_update_schedule(
        state,
        &before,
        edit.clone(),
        crate::turn::Limits::NONE,
    )
    .await
    .unwrap();
    let mut other = to_address("https://example.com/other".into());
    other.store_local_output = true;
    let changed = crate::schedule::update_schedule(
        state,
        id,
        wire::UpdateScheduleRequest {
            routing: Some(other),
            expected_routing: Some(original.routing),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let refused = crate::schedule::update_schedule(state, id, edit)
        .await
        .unwrap_err();
    assert!(
        refused.to_string().contains("destinations changed"),
        "{refused}"
    );
    fixture
        .storage
        .update_schedule(id, validated)
        .await
        .unwrap_err();
    let saved = crate::schedule::get_schedule_wire(state, id).await.unwrap();
    assert_eq!(
        saved.routing.explicit_targets,
        changed.routing.explicit_targets
    );
    assert!(saved.routing.store_local_output);
    assert_eq!(saved.message, original.message);
}

#[tokio::test(flavor = "multi_thread")]
async fn deleting_fresh_conversations_keeps_latest_delivery_and_earlier_retry() {
    let fixture = fixture(2, |_| {}).await;
    let state = &fixture.state;
    let destination = refusing_destination();
    let address = destination.local_addr().unwrap();
    let mut req = request("true", ScriptFollowUp::WakeAgent);
    req.script = None;
    req.routing = Some(to_address(format!("http://{address}/")));
    let id = crate::schedule::create_schedule(state, req, ScheduleCreator::User)
        .await
        .unwrap()
        .id;
    let first = fixture.run(id).await;
    assert_eq!(first.state, ScheduleRunState::Failed);
    let listener = destination.listen(128).unwrap();
    let app = axum::Router::new().route("/", axum::routing::post(|| async {}));
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let second = fixture.run(id).await;
    assert_eq!(second.state, ScheduleRunState::Completed);
    for run in [&second, &first] {
        assert!(
            fixture
                .storage
                .delete_session(run.session_id.unwrap())
                .await
                .unwrap()
        );
        let listed = crate::schedule::get_schedule_wire(state, id).await.unwrap();
        assert_eq!(listed.undelivered, None);
        let records = fixture.storage.list_run_deliveries(run.id).await.unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].session_id, None);
        assert_eq!(records[0].turn_id, None);
    }
    let resent = crate::schedule::send_run_again(
        state,
        id,
        first.id,
        Default::default(),
        RouteCaller::PERSON,
    )
    .await
    .unwrap();
    assert_eq!(resent.state, ScheduleRunState::Completed);
    assert_eq!(resent.deliveries[0].status, wire::RunDeliveryStatus::Sent);
    server.abort();
}

/// The run's own account of what arrived stands where the log cannot be
/// written. For the log itself, that is the delivery failing.
#[tokio::test(flavor = "multi_thread")]
async fn output_that_arrived_and_could_not_be_logged_is_not_sent_again() {
    let fixture = fixture(1, |_| {}).await;
    let state = &fixture.state;
    let (url, server, calls) = responding_webhook(vec![200; 9]).await;
    fixture
        .storage
        .with_conn(|conn| {
            conn.execute_batch(
                "CREATE TRIGGER reject_receipt BEFORE INSERT ON delivery_records
         WHEN NEW.status = 'sent' BEGIN SELECT RAISE(ABORT, 'receipt rejected'); END;",
            )
        })
        .await
        .unwrap();
    let mut scripted = request("echo report", ScriptFollowUp::DeliverOutput);
    scripted.routing = Some(to_address(url));
    let mut direct = scripted.clone();
    direct.script = None;
    for (req, said) in [(scripted, "report"), (direct, "Seen to.")] {
        let id = crate::schedule::create_schedule(state, req, ScheduleCreator::User)
            .await
            .unwrap()
            .id;
        let run = fixture.run(id).await;
        assert_eq!(run.state, ScheduleRunState::Completed, "{run:?}");
        assert_eq!(run.deliveries[0].status, wire::RunDeliveryStatus::Sent);
        assert_eq!(calls.lock().unwrap().last().unwrap(), said);
        crate::schedule::send_run_again(state, id, run.id, Default::default(), RouteCaller::PERSON)
            .await
            .unwrap_err();
    }
    assert_eq!(calls.lock().unwrap().len(), 2);
    let id = fixture
        .schedule("echo report", ScriptFollowUp::DeliverOutput)
        .await;
    let local = fixture.run(id).await.error_message.unwrap();
    assert!(local.contains("could not save"), "{local}");
    server.abort();
}

/// Each request takes the next response. A repeat send to a destination
/// that already received its message makes the final count fail.
async fn responding_webhook(
    statuses: Vec<u16>,
) -> (String, tokio::task::JoinHandle<()>, Arc<Mutex<Vec<String>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let calls = Arc::new(Mutex::new(Vec::new()));
    let seen = calls.clone();
    let app = axum::Router::new().route(
        "/",
        axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
            let mut seen = seen.lock().unwrap();
            let code = statuses.get(seen.len()).copied().unwrap_or(500);
            seen.push(body["content"].as_str().unwrap().trim().to_owned());
            async move { axum::http::StatusCode::from_u16(code).unwrap() }
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, task, calls)
}

#[tokio::test(flavor = "multi_thread")]
async fn the_opening_includes_a_retry_that_finished_during_the_script() {
    let fixture = fixture(2, |_| {}).await;
    let state = &fixture.state;
    let (url, server, calls) = responding_webhook(vec![429, 200, 200]).await;
    let id = fixture.schedule("true", ScriptFollowUp::WakeAgent).await;
    let marker = fixture.marks(id);
    let command = format!(
        "if test -f '{0}.first'; then touch '{0}'; \
         while test -f '{0}' && ! test -f '{0}.release'; do sleep 0.1; done; \
         else touch '{0}.first'; fi; echo ready",
        marker.display()
    );
    crate::schedule::update_schedule(
        state,
        id,
        wire::UpdateScheduleRequest {
            routing: Some(to_address(url)),
            script: Some(wire::ScheduleScriptUpdate::Set(ScheduleScript {
                command,
                then: ScriptFollowUp::WakeAgent,
                timeout_secs: None,
                needs: Vec::new(),
            })),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let first = fixture.run(id).await;
    assert_eq!(first.state, ScheduleRunState::Failed);
    assert!(first.error_message.unwrap().contains("status 429"));
    let firing = fixture.begin(id).await;
    let resent = crate::schedule::send_run_again(
        state,
        id,
        first.id,
        Default::default(),
        RouteCaller::PERSON,
    )
    .await
    .unwrap();
    assert_eq!(resent.state, ScheduleRunState::Completed);
    assert_eq!(fixture.times_asked(), 1);
    tokio::fs::write(marker.with_extension("release"), b"")
        .await
        .unwrap();
    let second = Fixture::ended(firing).await.unwrap().run;
    assert_eq!(second.state, ScheduleRunState::Completed, "{second:?}");
    let asked = fixture.asked.lock().unwrap();
    let opening = asked[1]
        .messages
        .iter()
        .map(|message| message.text_content())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        opening.contains("## Previous run outcome\n\nSeen to."),
        "{opening}"
    );
    assert!(!opening.contains("The previous run failed"), "{opening}");
    assert_eq!(*calls.lock().unwrap(), ["Seen to."; 3]);
    server.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_retry_keeps_the_next_brief_and_history_current_after_the_caller_leaves() {
    use axum::http::StatusCode;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;
    use tokio::sync::Notify;

    let fixture = fixture(0, |_| {}).await;
    let state = &fixture.state;
    let (first, a, calls_a) = responding_webhook(vec![429, 200]).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let second = format!("http://{}", listener.local_addr().unwrap());
    let calls = Arc::new(AtomicUsize::new(0));
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let app = axum::Router::new().route(
        "/",
        axum::routing::post({
            let calls = calls.clone();
            let started = started.clone();
            let release = release.clone();
            move || {
                let index = calls.fetch_add(1, Ordering::SeqCst);
                let started = started.clone();
                let release = release.clone();
                async move {
                    if index == 0 {
                        return StatusCode::TOO_MANY_REQUESTS;
                    }
                    started.notify_one();
                    release.notified().await;
                    StatusCode::OK
                }
            }
        }),
    );
    let b = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut routing = to_address(first.clone());
    routing
        .explicit_targets
        .extend(to_address(second.clone()).explicit_targets);
    let mut req = request("echo report", ScriptFollowUp::DeliverOutput);
    req.routing = Some(routing);
    let id = crate::schedule::create_schedule(state, req, ScheduleCreator::User)
        .await
        .unwrap()
        .id;
    let schedule = fixture.storage.get_schedule(id).await.unwrap().unwrap();
    let run_id = fixture.run(id).await.id;
    let before = fixture
        .storage
        .get_schedule_run(run_id)
        .await
        .unwrap()
        .unwrap();
    let caller = tokio::spawn({
        let state = state.clone();
        async move {
            crate::schedule::send_run_again(
                &state,
                id,
                run_id,
                Default::default(),
                RouteCaller::PERSON,
            )
            .await
        }
    });
    tokio::time::timeout(Duration::from_secs(10), started.notified())
        .await
        .unwrap();
    let opening = async || {
        crate::schedule::previous_run_outcome(state, &schedule, Uuid::new_v4())
            .await
            .unwrap()
    };
    let check_partial = async || {
        let history = crate::schedule::list_schedule_runs(state, id)
            .await
            .unwrap();
        let run = &history.runs[0];
        assert_eq!(run.deliveries[0].status, wire::RunDeliveryStatus::Sent);
        assert_eq!(run.deliveries[1].status, wire::RunDeliveryStatus::Sending);
        let words = run.error_message.as_deref().unwrap();
        assert!(
            !words.contains(&first) && words.contains(&second),
            "{words}"
        );
        assert_eq!(opening().await, format!("The previous run failed: {words}"));
        // History may already have read the run when the retry advanced.
        let mixed = crate::schedule::run_with_deliveries(state, before.clone())
            .await
            .unwrap();
        assert_eq!(mixed.error_message, run.error_message);
    };
    check_partial().await;
    caller.abort();
    assert!(caller.await.unwrap_err().is_cancelled());
    check_partial().await;
    let competing =
        crate::schedule::send_run_again(state, id, run_id, Default::default(), RouteCaller::PERSON)
            .await
            .unwrap_err();
    assert!(competing.to_string().contains("already sending"));
    release.notify_one();
    tokio::time::timeout(Duration::from_secs(10), async {
        while opening().await.trim() != "report" {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let done = crate::schedule::run_with_deliveries(state, before)
        .await
        .unwrap();
    assert_eq!(done.state, ScheduleRunState::Completed);
    assert_eq!(done.error_message, None);
    assert_eq!(*calls_a.lock().unwrap(), ["report"; 2]);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    a.abort();
    b.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn each_retry_updates_the_history_and_the_next_brief_from_the_latest_attempts() {
    let fixture = fixture(0, |_| {}).await;
    let state = &fixture.state;
    let (first, a, calls_a) = responding_webhook(vec![503, 200]).await;
    let (second, b, calls_b) = responding_webhook(vec![403, 429, 200]).await;
    let mut routing = to_address(first.clone());
    routing
        .explicit_targets
        .extend(to_address(second.clone()).explicit_targets);
    let mut req = request("echo report", ScriptFollowUp::DeliverOutput);
    req.routing = Some(routing);
    let id = crate::schedule::create_schedule(state, req, ScheduleCreator::User)
        .await
        .unwrap()
        .id;
    let schedule = fixture.storage.get_schedule(id).await.unwrap().unwrap();
    let run = fixture.run(id).await;
    let original = run.error_message.unwrap();
    assert!(
        original.contains(&first) && original.contains(&second),
        "{original}"
    );
    let retry = async || {
        crate::schedule::send_run_again(state, id, run.id, Default::default(), RouteCaller::PERSON)
            .await
    };
    let error = retry().await.unwrap_err().to_string();
    let history = crate::schedule::list_schedule_runs(state, id)
        .await
        .unwrap();
    let partial = &history.runs[0];
    let words = partial.error_message.as_deref().unwrap();
    assert_eq!(partial.state, ScheduleRunState::Failed);
    assert!(error.contains(words), "{error}");
    assert!(
        !words.contains(&first) && !words.contains("status 403"),
        "{words}"
    );
    assert!(
        words.contains(&second) && words.contains("status 429"),
        "{words}"
    );
    let opening = async || {
        crate::schedule::previous_run_outcome(state, &schedule, Uuid::new_v4())
            .await
            .unwrap()
    };
    assert_eq!(opening().await, format!("The previous run failed: {words}"));
    let done = retry().await.unwrap();
    assert_eq!(done.state, ScheduleRunState::Completed);
    assert_eq!(done.error_message, None);
    assert_eq!(opening().await.trim(), "report");
    assert_eq!(*calls_a.lock().unwrap(), ["report"; 2]);
    assert_eq!(*calls_b.lock().unwrap(), ["report"; 3]);
    a.abort();
    b.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn retry_keeps_unlogged_failures_and_resolves_only_destinations_that_recover() {
    for recover_log in [true, false] {
        let fixture = fixture(0, |_| {}).await;
        let state = &fixture.state;
        let (url, server, calls) = responding_webhook(vec![503, 200]).await;
        let mut routing = to_address(url.clone());
        routing.store_local_output = true;
        let mut req = request("echo report", ScriptFollowUp::DeliverOutput);
        req.routing = Some(routing);
        let id = crate::schedule::create_schedule(state, req, ScheduleCreator::User)
            .await
            .unwrap()
            .id;
        fixture
            .storage
            .with_conn(|conn| {
                conn.execute_batch(
                    "CREATE TRIGGER refuse_log BEFORE INSERT ON delivery_records
             WHEN json_extract(NEW.target_json, '$.kind') = 'local_storage'
             BEGIN SELECT RAISE(ABORT, 'log refused'); END;",
                )
            })
            .await
            .unwrap();
        let run = fixture.run(id).await;
        let words = run.error_message.unwrap();
        assert!(words.contains("own log") && words.contains(&url), "{words}");
        let retry = async || {
            crate::schedule::send_run_again(
                state,
                id,
                run.id,
                Default::default(),
                RouteCaller::PERSON,
            )
            .await
        };
        if !recover_log {
            retry().await.unwrap_err();
            let history = crate::schedule::list_schedule_runs(state, id)
                .await
                .unwrap();
            let partial = &history.runs[0];
            assert_eq!(partial.state, ScheduleRunState::Failed);
            let words = partial.error_message.as_deref().unwrap();
            assert!(
                words.contains("own log") && !words.contains(&url),
                "{words}"
            );
            assert_eq!(
                partial
                    .deliveries
                    .iter()
                    .filter(|d| d.status == wire::RunDeliveryStatus::Failed)
                    .count(),
                1
            );
        }
        fixture
            .storage
            .with_conn(|conn| conn.execute_batch("DROP TRIGGER refuse_log"))
            .await
            .unwrap();
        let done = retry().await.unwrap();
        assert_eq!(done.state, ScheduleRunState::Completed);
        assert_eq!(done.error_message, None);
        assert_eq!(done.deliveries.len(), 2);
        assert!(
            done.deliveries
                .iter()
                .all(|d| d.status == wire::RunDeliveryStatus::Sent)
        );
        assert_eq!(*calls.lock().unwrap(), ["report"; 2]);
        let logged = fixture.sent().await;
        assert!(
            logged
                .iter()
                .any(|r| r.target["kind"] == "local_storage" && r.content.trim() == "report")
        );
        server.abort();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unlogged_webhook_failure_remains_retryable_beside_an_unlogged_acceptance() {
    let fixture = fixture(0, |_| {}).await;
    let state = &fixture.state;
    let (first, a, calls_a) = responding_webhook(vec![503, 429, 200]).await;
    let (second, b, calls_b) = responding_webhook(vec![503, 200]).await;
    let mut routing = to_address(first.clone());
    routing
        .explicit_targets
        .extend(to_address(second.clone()).explicit_targets);
    let mut req = request("echo report", ScriptFollowUp::DeliverOutput);
    req.routing = Some(routing);
    let id = crate::schedule::create_schedule(state, req, ScheduleCreator::User)
        .await
        .unwrap()
        .id;
    let run = fixture.run(id).await;
    fixture
        .storage
        .with_conn(|conn| {
            conn.execute_batch(
                "CREATE TRIGGER reject_attempt BEFORE INSERT ON delivery_records
         BEGIN SELECT RAISE(ABORT, 'no receipt'); END;",
            )
        })
        .await
        .unwrap();
    let retry = async || {
        crate::schedule::send_run_again(state, id, run.id, Default::default(), RouteCaller::PERSON)
            .await
    };
    let error = retry().await.unwrap_err().to_string();
    assert!(
        error.contains("status 429") && !error.contains(&second),
        "{error}"
    );
    let history = crate::schedule::list_schedule_runs(state, id)
        .await
        .unwrap();
    assert_eq!(history.runs[0].deliveries.len(), 2);
    assert_eq!(
        history.runs[0].deliveries[1].status,
        wire::RunDeliveryStatus::Sent
    );
    assert!(
        history.runs[0].deliveries[0]
            .problem
            .as_deref()
            .unwrap()
            .contains("status 429")
    );
    fixture
        .storage
        .with_conn(|conn| conn.execute_batch("DROP TRIGGER reject_attempt"))
        .await
        .unwrap();
    let done = retry().await.unwrap();
    assert_eq!(done.state, ScheduleRunState::Completed);
    assert_eq!(done.error_message, None);
    assert_eq!(*calls_a.lock().unwrap(), ["report"; 3]);
    assert_eq!(*calls_b.lock().unwrap(), ["report"; 2]);
    a.abort();
    b.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_retry_keeps_the_runs_web_address_numbers_when_the_first_address_is_removed() {
    use crate::channel_gateway::DeliveryTarget;
    use axum::http::StatusCode;
    let fixture = fixture(0, |_| {}).await;
    let state = &fixture.state;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let original = format!("{base}/private-a");
    let kept = format!("{base}/private-b");
    let ready = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let serving = ready.clone();
    let app = axum::Router::new()
        .route(
            "/private-a",
            axum::routing::post(move || {
                let serving = serving.clone();
                async move {
                    if serving.load(std::sync::atomic::Ordering::SeqCst) {
                        StatusCode::OK
                    } else {
                        StatusCode::SERVICE_UNAVAILABLE
                    }
                }
            }),
        )
        .route(
            "/private-b",
            axum::routing::post(|| async { StatusCode::TOO_MANY_REQUESTS }),
        );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut routing = to_address(original.clone());
    routing
        .explicit_targets
        .extend(to_address(kept.clone()).explicit_targets);
    let mut req = request("echo report", ScriptFollowUp::DeliverOutput);
    req.routing = Some(routing);
    let id = crate::schedule::create_schedule(state, req, ScheduleCreator::User)
        .await
        .unwrap()
        .id;
    let run = fixture.run(id).await;
    assert_eq!(run.deliveries.len(), 2);
    let words = run.error_message.as_deref().unwrap();
    let (first, second) = words.split_once("Web address 2").unwrap();
    assert!(
        first.contains("Web address 1") && first.contains("503"),
        "{words}"
    );
    assert!(
        second.contains("429") && !words.contains("private-"),
        "{words}"
    );
    crate::schedule::update_schedule(
        state,
        id,
        wire::UpdateScheduleRequest {
            routing: Some(to_address(kept.clone())),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    ready.store(true, std::sync::atomic::Ordering::SeqCst);
    crate::schedule::send_run_again(state, id, run.id, Default::default(), RouteCaller::PERSON)
        .await
        .unwrap_err();
    let history = crate::schedule::list_schedule_runs(state, id)
        .await
        .unwrap();
    let retried = &history.runs[0];
    let words = retried.error_message.as_deref().unwrap();
    assert!(
        words.contains("Web address 2") && words.contains("status 429"),
        "{words}"
    );
    assert!(
        !words.contains("Web address 1") && !words.contains("private-"),
        "{words}"
    );
    assert_eq!(
        retried.deliveries[0].target,
        DeliveryTarget::Webhook { url: original }
    );
    assert_eq!(retried.deliveries[0].status, wire::RunDeliveryStatus::Sent);
    assert_eq!(
        retried.deliveries[1].target,
        DeliveryTarget::Webhook { url: kept }
    );
    assert_eq!(
        retried.deliveries[1].status,
        wire::RunDeliveryStatus::Failed
    );
    server.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn overlapping_retries_cannot_send_twice_or_reverse_the_outcome() {
    use axum::http::StatusCode;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Notify;

    let fixture = fixture(0, |_| {}).await;
    let state = &fixture.state;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let calls = Arc::new(AtomicUsize::new(0));
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let app = axum::Router::new().route(
        "/",
        axum::routing::post({
            let calls = calls.clone();
            let started = started.clone();
            let release = release.clone();
            move || {
                let index = calls.fetch_add(1, Ordering::SeqCst);
                let started = started.clone();
                let release = release.clone();
                async move {
                    match index {
                        0 | 1 => StatusCode::SERVICE_UNAVAILABLE,
                        2 => {
                            started.notify_one();
                            release.notified().await;
                            StatusCode::TOO_MANY_REQUESTS
                        }
                        _ => StatusCode::OK,
                    }
                }
            }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut req = request("echo report", ScriptFollowUp::DeliverOutput);
    req.routing = Some(to_address(url));
    let id = crate::schedule::create_schedule(state, req, ScheduleCreator::User)
        .await
        .unwrap()
        .id;
    let first = fixture.run(id).await;
    let other = fixture.run(id).await;
    let retry = async |run_id, caller| {
        crate::schedule::send_run_again(state, id, run_id, Default::default(), caller).await
    };
    let competing = async {
        started.notified().await;
        let agent = crate::config_change::AgentCaller {
            tool: "schedule",
            session_id: Uuid::new_v4(),
            agent_id: "gateway".into(),
            turn_id: None,
            access: None,
            reply_control: None,
        };
        for caller in [RouteCaller::PERSON, agent.into()] {
            let error = retry(first.id, caller).await.unwrap_err();
            assert!(error.to_string().contains("already sending"), "{error}");
        }
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert_eq!(
            retry(other.id, RouteCaller::PERSON).await.unwrap().state,
            ScheduleRunState::Completed
        );
        release.notify_one();
    };
    let (held, ()) = tokio::time::timeout(std::time::Duration::from_secs(20), async {
        tokio::join!(retry(first.id, RouteCaller::PERSON), competing)
    })
    .await
    .unwrap();
    assert!(held.unwrap_err().to_string().contains("status 429"));
    let completed = retry(first.id, RouteCaller::PERSON).await.unwrap();
    assert_eq!(completed.state, ScheduleRunState::Completed);
    assert_eq!(completed.error_message, None);
    assert!(
        retry(first.id, RouteCaller::PERSON)
            .await
            .unwrap_err()
            .to_string()
            .contains("nothing was sent again")
    );
    let history = crate::schedule::list_schedule_runs(state, id)
        .await
        .unwrap();
    for run in history.runs {
        assert_eq!(run.state, ScheduleRunState::Completed);
        assert_eq!(run.error_message, None);
        assert_eq!(run.deliveries[0].status, wire::RunDeliveryStatus::Sent);
    }
    assert_eq!(calls.load(Ordering::SeqCst), 5);
    server.abort();
}

/// What the check and script are handed on the next firing, read from
/// the saved schedule, before any separate rule of the target applies.
async fn next_run_access(state: &AppState, schedule_id: Uuid) -> crate::turn::HandedOn {
    let schedule = crate::schedule::get_schedule(state, schedule_id)
        .await
        .unwrap();
    crate::schedule::access_of_runs(state, &schedule)
        .await
        .unwrap()
        .handed_on()
        .unwrap()
        .clone()
}

/// A schedule keeps the answer while it is remembered. Neither resuming it
/// nor editing it gives the next run a copy that survives Forget.
async fn forget_after_schedule_change(resume: bool) {
    use swage_protocol::client::question::{QuestionSubject, RememberedAnswer, RememberedFor};
    use swage_protocol::client::resource::{Resource, ResourceItem, Standing};
    use swage_storage::ApprovalStore;

    // The maker has to ask for commands. The target has no separate
    // review rule that could hide a permission stranded in the handover.
    let fixture = fixture(0, |_| {}).await;
    crate::security_settings::record_install_settings_in_force(&fixture.state)
        .await
        .unwrap();
    let shell = Resource::here(ResourceItem::Tool {
        name: "shell".into(),
    });
    let maker = RunAccess {
        preset: PermissionPreset::TakesWhatItNeeds,
        asks: vec![shell.clone()],
        ..Default::default()
    };
    let schedule_id = crate::schedule::create_schedule_change(
        &fixture.state,
        request("echo ready", ScriptFollowUp::DeliverOutput),
        ScheduleCreator::User,
        "test",
        None,
        Limits::of(maker.hand_on()),
    )
    .await
    .unwrap()
    .id;
    let remembered_for = if resume {
        RememberedFor::Schedule { schedule_id }
    } else {
        RememberedFor::Agent {
            agent_id: "gateway".into(),
        }
    };
    fixture
        .storage
        .remember_answer(
            RememberedAnswer {
                subject: QuestionSubject::for_resource(&shell),
                remembered_for,
                leaves_out: Vec::new(),
            },
            None,
        )
        .await
        .unwrap();
    if resume {
        crate::schedule::pause_schedule(&fixture.state, schedule_id)
            .await
            .unwrap();
        crate::schedule::resume_schedule(&fixture.state, schedule_id)
            .await
            .unwrap();
    } else {
        let editor = RunAccess {
            held: vec![shell.clone()],
            ..maker
        };
        crate::schedule::update_schedule_change(
            &fixture.state,
            schedule_id,
            wire::UpdateScheduleRequest {
                message: Some("Check the queue.".into()),
                ..Default::default()
            },
            "test",
            None,
            Limits::of(editor.hand_on()),
        )
        .await
        .unwrap();
    }
    assert_eq!(
        next_run_access(&fixture.state, schedule_id)
            .await
            .standing(&shell),
        Standing::Has
    );
    let run = fixture.run(schedule_id).await;
    assert!(run.script.unwrap().problem.is_none());
    let [answer] = fixture
        .storage
        .every_remembered_answer()
        .await
        .unwrap()
        .try_into()
        .unwrap();
    fixture
        .storage
        .forget_answer(answer.id, "operator_http", None)
        .await
        .unwrap();
    let run = fixture.run(schedule_id).await;
    assert_eq!(
        next_run_access(&fixture.state, schedule_id)
            .await
            .standing(&shell),
        Standing::MustAsk,
        "the next run still has the forgotten permission"
    );
    assert!(
        run.script.unwrap().problem.is_some(),
        "the script still ran after Forget"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn forgetting_a_schedule_answer_stops_the_script_after_resume() {
    forget_after_schedule_change(true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn forgetting_an_agent_answer_stops_the_script_after_an_edit() {
    forget_after_schedule_change(false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_resumed_schedules_check_loses_access_when_the_answer_is_forgotten() {
    use swage_protocol::client::question::{
        LocationAccess, QuestionSubject, RememberedAnswer, RememberedFor,
    };
    use swage_protocol::client::resource::{Resource, ResourceItem, Standing};
    use swage_storage::ApprovalStore;

    let fixture = fixture(0, |_| {}).await;
    let state = &fixture.state;
    let folder = fixture._dir.path().canonicalize().unwrap();
    let resources = [
        Resource::folder(folder.to_str().unwrap(), LocationAccess::Read),
        Resource::here(ResourceItem::Site {
            host: "photos.example".into(),
        }),
        Resource::here(ResourceItem::Login {
            id: Some(Uuid::new_v4()),
            name: "Photos".into(),
        }),
    ];
    let maker = RunAccess {
        asks: resources.to_vec(),
        ..Default::default()
    };
    let schedule_id = crate::schedule::create_schedule_change(
        state,
        request("echo ready", ScriptFollowUp::DeliverOutput),
        ScheduleCreator::User,
        "test",
        None,
        Limits::of(maker.hand_on()),
    )
    .await
    .unwrap()
    .id;
    for resource in &resources {
        fixture
            .storage
            .remember_answer(
                RememberedAnswer {
                    subject: QuestionSubject::for_resource(resource),
                    remembered_for: RememberedFor::Schedule { schedule_id },
                    leaves_out: Vec::new(),
                },
                None,
            )
            .await
            .unwrap();
    }
    crate::schedule::pause_schedule(state, schedule_id)
        .await
        .unwrap();
    crate::schedule::resume_schedule(state, schedule_id)
        .await
        .unwrap();
    for expected in [Standing::Has, Standing::MustAsk] {
        let access = next_run_access(state, schedule_id).await;
        assert_eq!(
            resources
                .each_ref()
                .map(|resource| access.standing(resource)),
            [expected; 3]
        );
        for stored in fixture.storage.every_remembered_answer().await.unwrap() {
            fixture
                .storage
                .forget_answer(stored.id, "operator_http", None)
                .await
                .unwrap();
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum FirstHandover {
    Create,
    Edit,
    Resume,
}

async fn first_handover(
    state: &AppState,
    topic_id: Uuid,
    how: FirstHandover,
    limits: Limits,
) -> Uuid {
    let agent_id = "gateway".to_owned();
    let mut schedule = request("echo ready", ScriptFollowUp::DeliverOutput);
    schedule.session = SessionPolicy::Fresh {
        topic_id: Some(topic_id),
        agent_id: agent_id.clone(),
    };
    if matches!(how, FirstHandover::Create) {
        return crate::schedule::create_schedule_change(
            state,
            schedule,
            ScheduleCreator::Agent { agent_id },
            "test",
            None,
            limits,
        )
        .await
        .unwrap()
        .id;
    }
    let id = crate::schedule::create_schedule(state, schedule, ScheduleCreator::User)
        .await
        .unwrap()
        .id;
    if matches!(how, FirstHandover::Edit) {
        crate::schedule::update_schedule_change(
            state,
            id,
            wire::UpdateScheduleRequest {
                message: Some("Check the queue.".into()),
                ..Default::default()
            },
            "test",
            None,
            limits,
        )
        .await
        .unwrap();
    } else {
        crate::schedule::pause_schedule(state, id).await.unwrap();
        crate::schedule::resume_schedule_change(state, id, "test", None, limits)
            .await
            .unwrap();
    }
    id
}

async fn reviewed_resources(fixture: &Fixture) -> [swage_protocol::client::resource::Resource; 5] {
    use swage_protocol::client::question::LocationAccess;
    use swage_protocol::client::resource::{Resource, ResourceItem};
    let state = &fixture.state;
    let login = state
        .secret_manager
        .create_secret(crate::secret::CreateSecretRequest {
            name: "Photos".into(),
            material_kind: "password".into(),
            owner_kind: "operator".into(),
            backend_kind: "managed".into(),
            scope_kind: "global".into(),
            scope_id: None,
            metadata: None,
            value: Some("test-password".into()),
            external_reference: None,
            details: swage_protocol::hosting::LoginDetails {
                waits_for_yes: true,
                ..Default::default()
            },
        })
        .await
        .unwrap();
    let folder = fixture._dir.path().canonicalize().unwrap();
    [
        Resource::here(ResourceItem::Tool {
            name: "shell".into(),
        }),
        Resource::folder(folder.to_str().unwrap(), LocationAccess::Write),
        Resource::here(ResourceItem::Site {
            host: "photos.example".into(),
        }),
        Resource::here(ResourceItem::LocalService {
            path: folder.join("photos.sock").to_str().unwrap().into(),
        }),
        Resource::here(ResourceItem::Login {
            id: Some(login.id),
            name: "Photos".into(),
        }),
    ]
}

async fn making_turn(
    fixture: &Fixture,
    resources: &[swage_protocol::client::resource::Resource],
) -> (crate::turn::TurnAccess, Uuid, Uuid) {
    let topic_id = TopicStore::create(
        &*fixture.storage,
        swage_storage::NewTopic {
            name: "Orchard".into(),
            slug: "orchard".into(),
        },
    )
    .await
    .unwrap()
    .id;
    let agent_id = "gateway".to_owned();
    let session = fixture
        .storage
        .create_session(swage_storage::NewSession {
            agent_id,
            ..swage_storage::fixtures::new_session(topic_id)
        })
        .await
        .unwrap();

    let turn = reviewing_turn(&fixture.state, resources, session.id);
    (turn, topic_id, session.id)
}

/// A turn in `session_id` that has to ask for `resources`.
fn reviewing_turn(
    state: &AppState,
    resources: &[swage_protocol::client::resource::Resource],
    session_id: Uuid,
) -> crate::turn::TurnAccess {
    use swage_protocol::client::resource::WaitsForYes;
    // Only the turn making this handover reviews commands. A second
    // review at the destination would conceal a stale grant.
    let destination = state.active_config();
    let mut maker = destination.clone();
    maker.runtime.tools.permissions.require_approval =
        vec![swage_config::RequireApprovalEntry::Simple("shell".into())];
    maker
        .waits_for_yes
        .0
        .extend(resources[1..4].iter().cloned().map(WaitsForYes::Resource));
    *state.runtime_config.write().unwrap() = maker;
    let turn =
        crate::turn::TurnAccess::for_tests(state, session_id, PermissionPreset::TakesWhatItNeeds);
    *state.runtime_config.write().unwrap() = destination;
    turn
}

/// A schedule that goes on in a conversation started for a task has what the
/// person allowed that task, for as long as they do.
#[tokio::test(flavor = "multi_thread")]
async fn a_schedule_continuing_a_tasks_conversation_has_what_the_task_was_allowed() {
    use swage_protocol::client::question::{QuestionSubject, RememberedAnswer, RememberedFor};
    use swage_protocol::client::resource::Standing;
    use swage_storage::{ApprovalStore, TaskDefinitionStore};

    let _env = crate::secret::tests::with_secret_env().await;
    let fixture = fixture(0, |_| {}).await;
    let state = &fixture.state;
    crate::security_settings::record_install_settings_in_force(state)
        .await
        .unwrap();
    let resources = reviewed_resources(&fixture).await;
    let (_, topic_id, _) = making_turn(&fixture, &resources).await;
    fixture
        .storage
        .upsert_task_definition(swage_storage::NewTaskDefinition {
            id: "backups".into(),
            instructions: "Look after the backups.".into(),
            model_id: None,
            tool_permissions: None,
            output_schema: None,
            output_max_retries: None,
        })
        .await
        .unwrap();
    let session = fixture
        .storage
        .create_session_with_dispatch_bounds(
            swage_storage::NewSession {
                agent_id: "gateway".into(),
                ..swage_storage::fixtures::new_session(topic_id)
            },
            swage_storage::SessionDispatchBounds {
                task_definition_id: Some("backups".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let maker = reviewing_turn(state, &resources, session.id);
    let photos = &resources[2];
    let answer = fixture
        .storage
        .remember_answer(
            RememberedAnswer {
                subject: QuestionSubject::for_resource(photos),
                remembered_for: RememberedFor::Task {
                    task_id: "backups".into(),
                },
                leaves_out: Vec::new(),
            },
            None,
        )
        .await
        .unwrap();
    let mut schedule = request("echo ready", ScriptFollowUp::DeliverOutput);
    schedule.session = SessionPolicy::Continuation {
        session_id: session.id,
    };
    let id = crate::schedule::create_schedule_change(
        state,
        schedule,
        ScheduleCreator::Agent {
            agent_id: "gateway".into(),
        },
        "test",
        None,
        maker.hand_on().await,
    )
    .await
    .unwrap()
    .id;
    let standing = async || next_run_access(state, id).await.standing(photos);
    assert_eq!(standing().await, Standing::Has);
    fixture
        .storage
        .forget_answer(answer.id, "operator_http", None)
        .await
        .unwrap();
    assert_eq!(standing().await, Standing::MustAsk);
}

/// An answer already held by the maker, editor or agent resuming a
/// schedule must still be live when the schedule next fires.
#[tokio::test(flavor = "multi_thread")]
async fn forgetting_an_answer_older_than_the_first_handover_stops_the_script() {
    use swage_protocol::client::question::{QuestionSubject, RememberedAnswer, RememberedFor};
    use swage_protocol::client::resource::Standing;
    use swage_storage::ApprovalStore;

    let _env = crate::secret::tests::with_secret_env().await;
    let fixture = fixture(0, |_| {}).await;
    let state = &fixture.state;
    crate::security_settings::record_install_settings_in_force(state)
        .await
        .unwrap();
    let resources = reviewed_resources(&fixture).await;
    let (turn, topic_id, session_id) = making_turn(&fixture, &resources).await;
    // An unrelated grant survives even if the person also allowed it
    // by a remembered answer that they later withdrew.
    let independent = "tool:file_read".parse().unwrap();
    for remembered_for in [
        RememberedFor::Agent {
            agent_id: "gateway".into(),
        },
        RememberedFor::Topic { topic_id },
        RememberedFor::Everywhere,
        RememberedFor::Session { session_id },
    ] {
        for how in [
            FirstHandover::Create,
            FirstHandover::Edit,
            FirstHandover::Resume,
        ] {
            let before = turn.now().await;
            assert_eq!(
                resources.each_ref().map(|r| before.standing(r)),
                [Standing::MustAsk; 5]
            );
            for resource in resources.iter().chain([&independent]) {
                fixture
                    .storage
                    .remember_answer(
                        RememberedAnswer {
                            subject: QuestionSubject::for_resource(resource),
                            remembered_for: remembered_for.clone(),
                            leaves_out: Vec::new(),
                        },
                        None,
                    )
                    .await
                    .unwrap();
            }

            let id = first_handover(state, topic_id, how, turn.hand_on().await).await;
            // A fresh schedule does not run in its maker's session.
            let active = if matches!(remembered_for, RememberedFor::Session { .. }) {
                Standing::MustAsk
            } else {
                Standing::Has
            };
            for expected in [active, Standing::MustAsk] {
                let access = next_run_access(state, id).await;
                let actual = resources.each_ref().map(|r| access.standing(r));
                let problem = fixture.run(id).await.script.unwrap().problem;
                let case = format!("{remembered_for:?} {how:?}");
                assert_eq!(actual, [expected; 5], "{case}");
                assert_eq!(
                    problem.is_none(),
                    expected == Standing::Has,
                    "{case}: {problem:?}"
                );
                assert_eq!(access.standing(&independent), Standing::Has, "{case}");
                for answer in fixture.storage.every_remembered_answer().await.unwrap() {
                    fixture
                        .storage
                        .forget_answer(answer.id, "operator_http", None)
                        .await
                        .unwrap();
                }
            }
        }
    }
}

/// However often agents pause and resume a schedule, it keeps one copy of what
/// they were held to, and an answer taken back opens nothing in any of them.
#[tokio::test(flavor = "multi_thread")]
async fn resuming_a_schedule_again_and_again_gathers_nothing() {
    use swage_protocol::client::question::{QuestionSubject, RememberedAnswer, RememberedFor};
    use swage_protocol::client::resource::Standing;
    use swage_storage::ApprovalStore;

    let _env = crate::secret::tests::with_secret_env().await;
    let fixture = fixture(0, |_| {}).await;
    let state = &fixture.state;
    crate::security_settings::record_install_settings_in_force(state)
        .await
        .unwrap();
    let resources = reviewed_resources(&fixture).await;
    let (maker, topic_id, _) = making_turn(&fixture, &resources).await;
    let shell = &resources[0];
    let id = first_handover(
        state,
        topic_id,
        FirstHandover::Create,
        maker.hand_on().await,
    )
    .await;
    let mut sizes = Vec::new();
    for round in 0..8 {
        // Every other time by an agent that had the answer.
        let answer = if round % 2 == 0 {
            let answer = RememberedAnswer {
                subject: QuestionSubject::for_resource(shell),
                remembered_for: RememberedFor::Everywhere,
                leaves_out: Vec::new(),
            };
            Some(fixture.storage.remember_answer(answer, None).await.unwrap())
        } else {
            None
        };
        crate::schedule::pause_schedule(state, id).await.unwrap();
        crate::schedule::resume_schedule_change(state, id, "test", None, maker.hand_on().await)
            .await
            .unwrap();
        let standing = async || next_run_access(state, id).await.standing(shell);
        if let Some(answer) = answer {
            assert_eq!(standing().await, Standing::Has, "round {round}");
            fixture
                .storage
                .forget_answer(answer.id, "operator_http", None)
                .await
                .unwrap();
        }
        assert_eq!(standing().await, Standing::MustAsk, "round {round}");
        let stored = state.storage.get_schedule(id).await.unwrap().unwrap();
        sizes.push(stored.limits_handed_on.unwrap().to_string().len());
    }
    // What is kept is no longer after eight rounds than after two, but for
    // how long a time of day is as text.
    assert!(sizes[7] < sizes[1] + 40, "{sizes:?}");
}

/// Remembered answers that cannot be read say nothing of what the person
/// allowed. The change is refused, and the schedule keeps what it had.
#[tokio::test(flavor = "multi_thread")]
async fn answers_that_cannot_be_read_take_nothing_from_a_schedule() {
    use swage_protocol::client::question::{QuestionSubject, RememberedAnswer, RememberedFor};
    use swage_protocol::client::resource::Standing;
    use swage_storage::ApprovalStore;

    let _env = crate::secret::tests::with_secret_env().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("answers.db");
    let storage = Arc::new(SqliteStorage::open(&path).unwrap());
    let fixture = fixture_on(dir, storage, 0, |_| {});
    let state = &fixture.state;
    crate::security_settings::record_install_settings_in_force(state)
        .await
        .unwrap();
    let resources = reviewed_resources(&fixture).await;
    let (maker, topic_id, _) = making_turn(&fixture, &resources).await;
    let shell = &resources[0];
    fixture
        .storage
        .remember_answer(
            RememberedAnswer {
                subject: QuestionSubject::for_resource(shell),
                remembered_for: RememberedFor::Everywhere,
                leaves_out: Vec::new(),
            },
            None,
        )
        .await
        .unwrap();
    let limits = maker.hand_on().await;
    let id = first_handover(state, topic_id, FirstHandover::Create, limits.clone()).await;
    crate::schedule::pause_schedule(state, id).await.unwrap();

    let elsewhere = rusqlite::Connection::open(&path).unwrap();
    let hide = |from: &str, to: &str| {
        elsewhere
            .execute_batch(&format!("ALTER TABLE {from} RENAME TO {to}"))
            .unwrap();
    };
    hide("remembered_answers", "answers_out_of_reach");
    crate::schedule::resume_schedule_change(state, id, "test", None, limits.clone())
        .await
        .unwrap_err();
    hide("answers_out_of_reach", "remembered_answers");
    crate::schedule::resume_schedule_change(state, id, "test", None, limits)
        .await
        .unwrap();
    assert_eq!(
        next_run_access(state, id).await.standing(shell),
        Standing::Has
    );
}

/// An agent can have another agent make the schedule. The permission
/// the first agent had by an answer stays subject to Forget.
#[tokio::test(flavor = "multi_thread")]
async fn a_worker_making_a_schedule_cannot_keep_the_senders_forgotten_answer() {
    use swage_protocol::client::question::{QuestionSubject, RememberedAnswer, RememberedFor};
    use swage_protocol::client::resource::Standing;
    use swage_storage::ApprovalStore;

    let _env = crate::secret::tests::with_secret_env().await;
    let fixture = fixture(0, |_| {}).await;
    let state = &fixture.state;
    crate::security_settings::record_install_settings_in_force(state)
        .await
        .unwrap();
    let resources = reviewed_resources(&fixture).await;
    let (sender, topic_id, session_id) = making_turn(&fixture, &resources).await;
    let shell = &resources[0];
    let answer = fixture
        .storage
        .remember_answer(
            RememberedAnswer {
                subject: QuestionSubject::for_resource(shell),
                remembered_for: RememberedFor::Everywhere,
                leaves_out: Vec::new(),
            },
            None,
        )
        .await
        .unwrap();
    let kept = sender.hand_on().await.stored();
    let worker =
        crate::turn::TurnAccess::for_tests(state, session_id, PermissionPreset::TakesWhatItNeeds)
            .under(Limits::from_stored(kept.as_ref()).unwrap());
    let id = first_handover(
        state,
        topic_id,
        FirstHandover::Create,
        worker.hand_on().await,
    )
    .await;
    assert!(fixture.run(id).await.script.unwrap().problem.is_none());
    fixture
        .storage
        .forget_answer(answer.id, "operator_http", None)
        .await
        .unwrap();
    assert_eq!(
        next_run_access(state, id).await.standing(shell),
        Standing::MustAsk
    );
    assert!(fixture.run(id).await.script.unwrap().problem.is_some());
}

/// A yes given for one turn lets the agent that turn hands work to use what
/// was allowed. What that agent saves for later goes without it.
#[tokio::test(flavor = "multi_thread")]
async fn a_worker_making_a_schedule_cannot_keep_a_yes_for_the_senders_turn() {
    use swage_protocol::client::question::AnswerScope;
    use swage_protocol::client::resource::Standing;
    use swage_storage::Decision;

    let _env = crate::secret::tests::with_secret_env().await;
    let fixture = fixture(0, |_| {}).await;
    let state = &fixture.state;
    crate::security_settings::record_install_settings_in_force(state)
        .await
        .unwrap();
    let resources = reviewed_resources(&fixture).await;
    let (sender, topic_id, session_id) = making_turn(&fixture, &resources).await;
    let site = &resources[2];
    sender
        .keep(site.clone(), &Decision::Allowed(AnswerScope::Once))
        .await;
    let kept = sender.hand_on().await.stored();
    let worker =
        crate::turn::TurnAccess::for_tests(state, session_id, PermissionPreset::TakesWhatItNeeds)
            .under(Limits::from_stored(kept.as_ref()).unwrap());
    assert!(worker.now().await.standing(site) <= Standing::CanTake);
    worker.keep(site.clone(), &Decision::Taken).await;

    let id = first_handover(
        state,
        topic_id,
        FirstHandover::Create,
        worker.hand_on().await,
    )
    .await;
    assert_eq!(
        next_run_access(state, id).await.standing(site),
        Standing::MustAsk
    );
}
