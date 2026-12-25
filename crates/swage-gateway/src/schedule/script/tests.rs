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
    assert_eq!(
        failed(&["folder:/srv/a"]),
        "It ended with exit status 1. Swage kept it from writing in /srv/a. To allow it, attach \
         it to the schedule's topic so that agents may change files there, then save the schedule \
         again."
    );
    assert!(failed(&["folder:/srv/a", "folder:/srv/c"]).contains("/srv/a and /srv/c"));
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

/// A script has no model behind it to name what it lacks, so its schedule
/// names that for it, and a run that cannot have it says what it was.
#[tokio::test(flavor = "multi_thread")]
async fn a_script_has_what_its_schedule_names_or_none_of_it_runs() {
    use PermissionPreset::{TakesWhatItNeeds, Workspace};

    let notes = tempfile::tempdir().unwrap();
    let mark = notes.path().join("ran");
    let folder = format!("folder:{}", notes.path().canonicalize().unwrap().display());
    for (preset, name, problem) in [
        (Workspace, folder.as_str(), Some("waits for your yes")),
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

struct Fixture {
    _dir: tempfile::TempDir,
    state: AppState,
    storage: Arc<SqliteStorage>,
    asked: Arc<Mutex<Vec<CompletionRequest>>>,
}

/// A gateway with its real tools, the sandbox off and nothing to ask about,
/// whose model answers `replies` times.
async fn fixture(
    replies: usize,
    change: impl FnOnce(&mut swage_config::ResolvedConfig),
) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let storage = Arc::new(SqliteStorage::in_memory().unwrap());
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

    async fn run(&self, schedule_id: Uuid) -> wire::ScheduleRun {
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

    fn times_asked(&self) -> usize {
        self.asked.lock().unwrap().len()
    }
}

fn request(command: &str, then: ScriptFollowUp) -> wire::CreateScheduleRequest {
    wire::CreateScheduleRequest {
        message: "Look after the queue.".into(),
        spec: wire::ScheduleSpec::Interval {
            every: "every 5 minutes".into(),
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
            policy: None,
            turn_id: None,
            access: Some(Arc::new(crate::turn::TurnAccess::for_tests(
                &fixture.state,
                session_id,
                choice,
            ))),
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
            made_by.session_id(),
            made_by.limits().await,
        )
        .await
        .map_err(GatewayError::from)
        .unwrap()
        .id;

        let run = crate::schedule::fire_now(&fixture.state, schedule, fired_by.unwrap_or_default())
            .await
            .unwrap()
            .begun()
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
    /// and would leave another long after a test has ended it.
    async fn give_long_script(&self, schedule_id: Uuid) {
        let marks = self.marks(schedule_id);
        let marks = marks.display();
        crate::schedule::update_schedule(
            &self.state,
            schedule_id,
            wire::UpdateScheduleRequest {
                script: Some(wire::ScheduleScriptUpdate::Set(ScheduleScript {
                    command: format!(
                        "echo half; echo begun >> '{marks}'; sleep 2; echo went-on >> '{marks}'; sleep 120"
                    ),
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
        tokio::time::sleep(std::time::Duration::from_millis(2_500)).await;
        let marks = tokio::fs::read_to_string(self.marks(schedule_id))
            .await
            .unwrap();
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

    let answered = stop().await.unwrap();
    let run = Fixture::ended(firing).await.unwrap().run;

    assert_eq!(answered.id, run.id);
    assert_eq!(run.state, ScheduleRunState::Failed, "{run:?}");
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
