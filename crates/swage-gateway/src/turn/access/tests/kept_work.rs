//! Work saved to run again starts with the maker's independent grants.
//! A yes to the maker has to be in force here too when the run starts.

use super::*;
use crate::turn::test_support::{remember_for_test, run_saved};
use swage_protocol::client::schedule as wire;
use swage_storage::ScheduleCreator;

#[derive(Clone, Copy, Debug)]
enum Change {
    CreateSchedule,
    EditSchedule,
    ResumeSchedule,
    CreateWorkflow,
    EditWorkflow,
}

enum Saved {
    Schedule(Uuid),
    Workflow(Uuid),
}

async fn save(turn: &Turn, change: Change, limits: Limits) -> Saved {
    let state = &turn.state;
    let session_id = turn.ctx.session_id().parse().unwrap();
    if matches!(change, Change::CreateWorkflow | Change::EditWorkflow) {
        let create = matches!(change, Change::CreateWorkflow);
        let draft = crate::service::WorkflowScriptDraft {
            topic_id: state.topic_store.general_scope().await.unwrap().id,
            name: format!("writer-{}", Uuid::new_v4()),
            description: "Check the queue.".into(),
            source: "return 1;".into(),
            delivery_grant: None,
            captured_sources_grant: false,
            authoring_session_id: create.then_some(session_id),
            limits: if create { limits.clone() } else { Limits::NONE },
        };
        let id = crate::service::create_workflow_script(state, draft, "test", None)
            .await
            .unwrap()
            .script_id;
        if !create {
            crate::service::update_workflow_script(
                state,
                id,
                crate::service::WorkflowScriptEdit {
                    source: Some("return 2;".into()),
                    authoring_session_id: Some(session_id),
                    limits,
                    ..Default::default()
                },
                "test",
                Some(session_id),
            )
            .await
            .unwrap();
        }
        return Saved::Workflow(id);
    }

    let agent_id = "gateway".to_owned();
    let request = wire::CreateScheduleRequest {
        message: "Check the queue.".into(),
        spec: wire::ScheduleSpec::Interval {
            every: "every 5 minutes".into(),
            times: None,
        },
        session: wire::SessionPolicy::Fresh {
            topic_id: None,
            agent_id: agent_id.clone(),
        },
        routing: None,
        gate: None,
        script: Some(wire::ScheduleScript {
            command: format!("echo run >> '{}'", turn.notes.join("runs").display()),
            then: wire::ScriptFollowUp::DeliverOutput,
            timeout_secs: None,
            needs: vec![turn.notes_name()],
        }),
    };
    if matches!(change, Change::CreateSchedule) {
        return Saved::Schedule(
            crate::schedule::create_schedule_change(
                state,
                request,
                ScheduleCreator::Agent { agent_id },
                "test",
                None,
                limits,
            )
            .await
            .unwrap()
            .id,
        );
    }
    let id = crate::schedule::create_schedule(state, request, ScheduleCreator::User)
        .await
        .unwrap()
        .id;
    if matches!(change, Change::EditSchedule) {
        crate::schedule::update_schedule_change(
            state,
            id,
            wire::UpdateScheduleRequest {
                message: Some("Check both queues.".into()),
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
    Saved::Schedule(id)
}

impl Saved {
    async fn start(&self, turn: &Turn) -> (HandedOn, Option<bool>) {
        let state = &turn.state;
        let (limits, wrote) = match self {
            Self::Schedule(id) => {
                let schedule = state.storage.get_schedule(*id).await.unwrap().unwrap();
                let limits = crate::question::for_schedule::limits_now(state, &schedule)
                    .await
                    .unwrap();
                let run = crate::schedule::trigger_schedule(state, *id)
                    .await
                    .unwrap()
                    .run;
                let wrote = turn.notes.join("runs");
                let did_write = wrote.exists();
                assert_eq!(
                    did_write,
                    run.script.as_ref().unwrap().problem.is_none(),
                    "{run:?}"
                );
                if did_write {
                    std::fs::remove_file(wrote).unwrap();
                }
                (limits, Some(did_write))
            }
            Self::Workflow(id) => {
                let run = run_saved(state, *id).await;
                (
                    Limits::from_stored(run.limits_handed_on.as_ref()).unwrap(),
                    None,
                )
            }
        };
        (limits.hold(&mut sandboxed_turn_config()).unwrap(), wrote)
    }
}

#[derive(Clone, Copy, Debug)]
enum Answer {
    None,
    Once,
    OnceListed,
    Remembered,
    Conversation,
    Page,
}

#[tokio::test(flavor = "multi_thread")]
async fn only_a_standing_answer_opens_work_kept_for_later() {
    let mut failures = Vec::new();
    for answer in [
        Answer::None,
        Answer::Once,
        Answer::OnceListed,
        Answer::Remembered,
        Answer::Conversation,
        Answer::Page,
    ] {
        // With no second restriction at the destination, a single
        // stranded folder grant would let the script write there.
        let listed = matches!(answer, Answer::OnceListed);
        let preset = if listed {
            PermissionPreset::TakesWhatItNeeds
        } else {
            PermissionPreset::Workspace
        };
        let Some(mut turn) = Box::pin(turn_with(
            preset,
            Some(|| Ok(AnswerScope::Once)),
            None,
            |config| {
                config.runtime.tools.permissions.allow = vec!["shell".into(), "file_read".into()];
            },
        ))
        .await
        else {
            return;
        };
        let (_listener, service, mut connect) = turn.service();
        let resources: [Resource; 4] = [
            turn.notes_name().parse().unwrap(),
            service.parse().unwrap(),
            tool_named("mail"),
            "site:photos.example".parse().unwrap(),
        ];
        if listed {
            for i in [0, 1, 3] {
                turn.config
                    .waits_for_yes
                    .0
                    .push(WaitsForYes::Resource(resources[i].clone()));
            }
            turn = turn.next().await;
        }
        let pages = turn.state.browser_runtime.host().await.unwrap();
        match answer {
            Answer::None => {}
            Answer::Once | Answer::OnceListed => {
                turn.write("maker", Some(&[turn.notes_name()]))
                    .await
                    .unwrap();
                connect[NEEDS] = json!([service]);
                turn.call("shell", connect).await.unwrap();
                turn.call("mail", json!({})).await.unwrap();
                assert!(
                    turn.state
                        .storage
                        .every_remembered_answer()
                        .await
                        .unwrap()
                        .is_empty()
                );
            }
            Answer::Remembered | Answer::Conversation => {
                let scope = if matches!(answer, Answer::Conversation) {
                    RememberedFor::Session {
                        session_id: turn.ctx.session_id().parse().unwrap(),
                    }
                } else {
                    RememberedFor::Everywhere
                };
                for resource in &resources {
                    remember_for_test(
                        &turn.state,
                        QuestionSubject::for_resource(resource),
                        scope.clone(),
                    )
                    .await;
                }
            }
            Answer::Page => pages.give_site(turn.ctx.session_id(), "photos.example".into()),
        }
        let limits = turn.reach.as_ref().unwrap().access().hand_on().await;
        // An immediate handover still gets what the turn had.
        let immediate = limits.clone().hold(&mut sandboxed_turn_config()).unwrap();
        let open = match answer {
            Answer::None => [false; 4],
            Answer::Once | Answer::OnceListed => [true, true, true, false],
            Answer::Remembered | Answer::Conversation => [true; 4],
            Answer::Page => [false, false, false, true],
        };
        assert_eq!(
            resources
                .each_ref()
                .map(|r| immediate.standing(r) == Standing::Has),
            open,
            "{answer:?}"
        );
        let mut work = Vec::new();
        for change in [
            Change::CreateSchedule,
            Change::EditSchedule,
            Change::ResumeSchedule,
            Change::CreateWorkflow,
            Change::EditWorkflow,
        ] {
            work.push((change, Box::pin(save(&turn, change, limits.clone())).await));
        }
        for forgotten in [false, true] {
            if forgotten {
                match answer {
                    Answer::Remembered | Answer::Conversation => {
                        forget_what_is_remembered(&turn.state).await
                    }
                    Answer::Page => {
                        pages.forget_site("photos.example", Some(turn.ctx.session_id()))
                    }
                    _ => break,
                }
            }
            let allowed = matches!(answer, Answer::Remembered) && !forgotten;
            let expected = if allowed {
                Standing::Has
            } else {
                Standing::MustAsk
            };
            for (change, saved) in &work {
                let (access, wrote) = Box::pin(saved.start(&turn)).await;
                assert_eq!(access.standing(&tool_named("file_read")), Standing::Has);
                let actual = resources.each_ref().map(|r| access.standing(r));
                let mut expected = [expected; 4];
                if listed {
                    // The turn got mail by naming it, without a question.
                    expected[2] = Standing::Has;
                }
                if actual != expected || wrote.is_some_and(|ran| ran != allowed) {
                    failures.push(format!("{answer:?} {change:?} forgotten={forgotten}: expected {expected:?}, got {actual:?}, wrote {wrote:?}"));
                }
            }
        }
        turn.end().await;
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

/// A saved workflow keeps an answer for as long as it stands, for whichever of
/// its runs and workers the answer is for: what the person allowed the
/// conversation or the agent reaches a run that the same work starts, and
/// what they allowed an agent reaches a worker of that agent's, whoever
/// starts the run.
#[tokio::test(flavor = "multi_thread")]
async fn a_saved_workflow_has_each_answer_where_it_applies() {
    use crate::workflow::{GatewayWorkflowLauncher, WorkflowLauncher as _};

    let mail = tool_named("mail");
    let mut wrong = Vec::new();
    for (remembered_for, whoever_runs_it) in [
        (None, false),
        (
            Some(RememberedFor::Agent {
                agent_id: "gateway".into(),
            }),
            true,
        ),
    ] {
        // Neither the settings nor the conversation give mail here, so it is had
        // by an answer or not at all.
        let Some(turn) = Box::pin(turn_with(
            PermissionPreset::Workspace,
            None,
            None,
            |config| {
                config.runtime.tools.permissions.allow = vec!["shell".into(), "file_read".into()];
            },
        ))
        .await
        else {
            return;
        };
        let state = &turn.state;
        let session_id = turn.ctx.session_id().parse().unwrap();
        remember_for_test(
            state,
            QuestionSubject::for_resource(&mail),
            remembered_for
                .clone()
                .unwrap_or(RememberedFor::Session { session_id }),
        )
        .await;
        let access = turn.reach.as_ref().unwrap().access();
        let Saved::Workflow(script) =
            save(&turn, Change::EditWorkflow, access.hand_on().await).await
        else {
            unreachable!()
        };
        let name = state
            .storage
            .get_workflow_script(script)
            .await
            .unwrap()
            .unwrap()
            .name;
        for stands in [true, false] {
            if !stands {
                forget_what_is_remembered(state).await;
            }
            let started = GatewayWorkflowLauncher::new(state.clone())
                .within(access.hand_on().await)
                .start_by_name(session_id, &name, json!({}), None, false)
                .await
                .unwrap();
            let by_the_agent = state
                .storage
                .get_workflow_run(serde_json::from_value(started["id"].clone()).unwrap())
                .await
                .unwrap()
                .unwrap();
            let by_the_person = run_saved(state, script).await;
            for (run, agent, expected) in [
                (&by_the_agent, "gateway", stands),
                (&by_the_agent, "another", stands),
                (&by_the_person, "gateway", stands && whoever_runs_it),
                (&by_the_person, "another", false),
            ] {
                let place = QuestionPlace {
                    session_id: Uuid::new_v4(),
                    agent_id: Some(agent.into()),
                    ..Default::default()
                };
                let has = Limits::from_stored(run.limits_handed_on.as_ref())
                    .unwrap()
                    .for_worker(state, &place)
                    .await
                    .unwrap()
                    .hold(&mut sandboxed_turn_config())
                    .unwrap()
                    .standing(&mail)
                    == Standing::Has;
                if has != expected {
                    wrong.push(format!(
                        "{remembered_for:?}, still standing: {stands}, {agent}'s worker, started \
                         by the person: {}: {has}",
                        run.id == by_the_person.id
                    ));
                }
            }
        }
        turn.end().await;
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// What a workflow's worker saves for later has what only an answer gave the
/// workflow's maker for as long as that answer stands, though the worker's
/// own agent needs no answer for it.
#[tokio::test(flavor = "multi_thread")]
async fn a_schedule_a_workflows_worker_makes_loses_what_the_person_forgets() {
    let mail = tool_named("mail");
    let Some(mut turn) = Box::pin(turn_with(
        PermissionPreset::Workspace,
        None,
        None,
        |config| {
            config.runtime.tools.permissions.allow = vec!["shell".into(), "file_read".into()];
        },
    ))
    .await
    else {
        return;
    };
    let state = turn.state.clone();
    remember_for_test(
        &state,
        QuestionSubject::for_resource(&mail),
        RememberedFor::Everywhere,
    )
    .await;
    let maker = turn.reach.as_ref().unwrap().access().hand_on().await;
    let Saved::Workflow(script) = Box::pin(save(&turn, Change::CreateWorkflow, maker)).await else {
        unreachable!()
    };
    let run = run_saved(&state, script).await;
    let place = QuestionPlace {
        session_id: turn.ctx.session_id().parse().unwrap(),
        agent_id: Some("gateway".into()),
        ..Default::default()
    };
    // The worker's own agent has mail in its settings, where the maker had it
    // by the answer alone.
    let own = &mut turn.config.runtime.tools.permissions.allow;
    own.push("mail".into());
    turn.handed_on = Limits::from_stored(run.limits_handed_on.as_ref())
        .unwrap()
        .for_worker(&state, &place)
        .await
        .unwrap()
        .hold(&mut turn.config);
    let worker = turn.next().await;
    let limits = worker.reach.as_ref().unwrap().access().hand_on().await;
    let schedule = Box::pin(save(&worker, Change::CreateSchedule, limits)).await;

    let (allowed, _) = Box::pin(schedule.start(&worker)).await;
    assert_eq!(allowed.standing(&mail), Standing::Has);
    forget_what_is_remembered(&state).await;
    let (forgotten, _) = Box::pin(schedule.start(&worker)).await;
    assert_eq!(forgotten.standing(&mail), Standing::MustAsk);
    worker.end().await;
}
