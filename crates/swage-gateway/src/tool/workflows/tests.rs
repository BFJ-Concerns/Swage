mod board;

use super::*;
use crate::{
    test_support::sqlite_state_with_session,
    tool::{ToolDispatcher, workflow_run::WorkflowRunTool},
};
use swage_protocol::client::question::QuestionSubject;
use swage_tool::{context::MockToolContext, permission::PermissionConfig};

fn dispatcher(names: &[&str]) -> Arc<ToolDispatcher> {
    configured(PermissionConfig {
        allow: names.iter().map(|s| s.to_string()).collect(),
        ..Default::default()
    })
}

fn configured(permissions: PermissionConfig) -> Arc<ToolDispatcher> {
    let tools: Vec<Arc<dyn Tool>> = vec![
        Arc::new(WorkflowRunTool),
        Arc::new(SCRIPTS),
        Arc::new(INSPECT),
        Arc::new(CONTROL),
    ];
    let all = ToolDispatcher::allow_all(tools);
    Arc::new(ToolDispatcher::new(
        Arc::clone(all.registry()),
        permissions,
        Default::default(),
        Default::default(),
        Default::default(),
        false,
    ))
}

fn context(
    state: &AppState,
    session: Uuid,
    dispatcher: &Arc<ToolDispatcher>,
) -> GatewayToolContext {
    let base = MockToolContext::new("gateway", session.to_string());
    GatewayToolContext::new(
        &base,
        tokio::sync::mpsc::unbounded_channel().0,
        state.storage.clone(),
    )
    .with_app_state(Some(state.clone()))
    .with_session_dispatcher(Some(dispatcher.clone()))
}

#[tokio::test(flavor = "multi_thread")]
async fn an_old_grant_only_reaches_its_part_of_each_tool() {
    let (state, session) = sqlite_state_with_session().await;
    let d = dispatcher(&["workflow_hold"]);
    let ctx = context(&state, session, &d);
    let listed = d
        .dispatch("workflow_hold", json!({"action":"list"}), &ctx, "gateway")
        .await
        .unwrap();
    assert_eq!(listed.result["holds"], json!([]));
    let questions = d
        .dispatch(
            WORKFLOW_INSPECT,
            json!({"view":"questions"}),
            &ctx,
            "gateway",
        )
        .await
        .unwrap();
    assert_eq!(questions.result["questions"], json!([]));
    for (name, args) in [
        (WORKFLOW_INSPECT, json!({})),
        (WORKFLOW_CONTROL, json!({"action":"stop","run_id":session})),
        (
            WORKFLOW_CONTROL,
            json!({"action":"answer","question_id":format!("event:{session}:1"),"verdict":"yes"}),
        ),
        (
            WORKFLOW_CONTROL,
            json!({"action":"answer","question_id":format!("hold:{session}:{session}"),"for_person":true,"verdict":"yes"}),
        ),
        (
            "workflow",
            json!({"operation":"resume_workflow_run","path":{"id":session}}),
        ),
        (
            "workflow_save",
            json!({"action":"save","name":"report","source":"return 1;"}),
        ),
    ] {
        let error = d.dispatch(name, args, &ctx, "gateway").await.unwrap_err();
        assert!(
            matches!(error, ToolError::PermissionDenied { .. }),
            "{error}"
        );
    }
    let d = dispatcher(&["*"]);
    let actions = d.tool_definitions();
    assert_eq!(actions.len(), 4);
    let control = actions
        .iter()
        .find(|v| v["name"] == WORKFLOW_CONTROL)
        .unwrap();
    assert_eq!(
        control["parameters"]["properties"]["action"]["enum"],
        json!(["answer", "post_event"])
    );
    assert!(
        control["parameters"]["properties"]
            .get("for_person")
            .is_none()
    );
    let d = dispatcher(&["workflow_inspect"]);
    assert!(!d.offered_tools().contains(WORKFLOW_CONTROL));
    assert!(!d.offers_key("workflow_hold"));
}

#[tokio::test(flavor = "multi_thread")]
async fn questions_reach_the_script_by_reference_and_keep_the_original_answerer() {
    let (state, session) = sqlite_state_with_session().await;
    let d = dispatcher(&["*", "workflow", "workflow_question"]);
    let ctx = context(&state, session, &d);
    let call = async |name: &str, args: Value| {
        d.dispatch(name, args, &ctx, "gateway")
            .await
            .unwrap()
            .result
    };
    let source = r#"
        const first = await hold({content:"Publish?",verdicts:[" yes ","no"]});
        await postEvent("decision.needed",{stage:"review",nonce:"proof",content:"Archive?",options:["keep ","keep","discard",""]});
        const second = await awaitEvent({kinds:["decision.answer"]});
        return {first:first.verdict,second:second.payload};
    "#;
    let saved = call(
        WORKFLOW_SCRIPTS,
        json!({"action":"save","name":"decisions","source":source}),
    )
    .await;
    assert_eq!(saved["created"], true);
    let read = call(
        WORKFLOW_SCRIPTS,
        json!({"action":"read","name":"decisions"}),
    )
    .await;
    assert_eq!(read["version"], saved["version"]);
    assert!(read["source"].as_str().unwrap().contains("Publish?"));
    let run = call(WORKFLOW_RUN, json!({"name":"decisions","wait":true})).await;
    let id = run["id"].clone();
    assert_eq!(run["state"], "parked", "{run}");
    let first = &run["questions"][0];
    assert!(run.get("questions_may_be_incomplete").is_none());
    assert_eq!(first["asks"], "Publish?");
    assert_eq!(first["verdicts"], json!(["yes", "no"]));
    assert_eq!(first["may_answer"], "yourself");
    let reply = |question: &Value, verdict: &str| json!({"action":"answer","question_id":question["question_id"],"verdict":verdict});
    let mut wrong = reply(first, "yes");
    wrong["run_id"] = json!(Uuid::new_v4());
    assert!(
        d.dispatch(WORKFLOW_CONTROL, wrong, &ctx, "gateway")
            .await
            .is_err()
    );
    let mut stand_in = reply(first, "yes");
    stand_in["for_person"] = json!(true);
    let ToolError::RequiresApproval { call: asked } = d
        .dispatch(WORKFLOW_CONTROL, stand_in, &ctx, "gateway")
        .await
        .unwrap_err()
    else {
        panic!("a fresh yes is required")
    };
    assert_eq!(
        asked.subject,
        QuestionSubject::ToolCall {
            tool: "workflow_question".into(),
            action: Some("answer_workflow_run_hold".into())
        }
    );
    assert!(d.asks_each_time(&asked.subject, &asked.name, &asked.arguments));
    assert!(
        d.dispatch_approved(&asked.name, asked.arguments, &ctx, "gateway")
            .await
            .is_err(),
        "cannot stand in on own work"
    );
    let mut padded = reply(first, "yes");
    padded["title"] = json!("");
    padded["body"] = json!("");
    assert_eq!(call(WORKFLOW_CONTROL, padded).await["answered"], true);
    let watch = async |ending: bool| {
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            loop {
                let result = call(WORKFLOW_INSPECT, json!({"run_id":id})).await;
                let run = &result["runs"][0];
                if (ending && run["ended"] == true)
                    || (!ending
                        && run["questions"][0]["asks"] == "Archive?"
                        && run["state"] == "parked")
                {
                    return run.clone();
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap()
    };
    let waiting = watch(false).await;
    let second = &waiting["questions"][0];
    assert_eq!(second["may_answer"], "yourself");
    assert_eq!(second["verdicts"], json!(["keep ", "keep", "discard", ""]));
    assert_eq!(
        waiting["pending_events"][0]["question_id"],
        second["question_id"]
    );
    assert!(waiting["pending_events"][0].get("payload").is_none());
    let reader = dispatcher(&["workflow_run_status"]);
    let reader_ctx = context(&state, session, &reader);
    let inspect_decision = async || {
        let result = reader
            .dispatch(
                WORKFLOW_INSPECT,
                json!({"run_id":id,"event_seq":waiting["pending_events"][0]["seq"]}),
                &reader_ctx,
                "gateway",
            )
            .await
            .unwrap()
            .result;
        let event = &result["runs"][0]["pending_events"][0];
        assert_eq!(
            event["payload"],
            json!({
                "stage":"review","nonce":"proof","content":"Archive?","options":["keep ","keep","discard",""]
            })
        );
        event["answered"].clone()
    };
    assert_eq!(inspect_decision().await, false);
    for invalid in [
        reply(second, "wrong"),
        reply(second, "discard "),
        json!({"action":"answer","question_id":second["question_id"]}),
    ] {
        assert!(
            d.dispatch(WORKFLOW_CONTROL, invalid, &ctx, "gateway")
                .await
                .is_err()
        );
    }
    let mut answer = reply(second, second["verdicts"][0].as_str().unwrap());
    answer["fields"] = json!({"location":"here"});
    answer["note"] = json!("  agreed  ");
    let poster = configured(PermissionConfig {
        allow: vec!["run_event_post".into()],
        deny: vec!["workflow_*".into()],
        ..Default::default()
    });
    let poster_ctx = context(&state, session, &poster);
    let (a, b) = tokio::join!(
        poster.dispatch(WORKFLOW_CONTROL, answer.clone(), &poster_ctx, "gateway"),
        poster.dispatch(WORKFLOW_CONTROL, answer, &poster_ctx, "gateway")
    );
    assert_ne!(a.is_ok(), b.is_ok(), "{a:?} {b:?}");
    let ended = watch(true).await;
    assert!(ended["questions"].as_array().unwrap().is_empty());
    assert!(ended["pending_events"][0].get("question_id").is_none());
    assert_eq!(inspect_decision().await, true);
    let account = call(WORKFLOW_INSPECT, json!({"view":"ending","run_id":id})).await;
    assert_eq!(account["ending"]["ending"], "returned");
    assert!(account.get("final_output").is_none());
    let detail = call(
        WORKFLOW_INSPECT,
        json!({"any_topic":true,"view":"ending","run_id":id}),
    )
    .await;
    assert_eq!(
        detail["final_output"],
        json!({"first":"yes","second":{"nonce":"proof","verdict":"keep ","note":"agreed","location":"here"}})
    );
    let events = state
        .storage
        .list_workflow_run_events(id.as_str().unwrap().parse().unwrap())
        .await
        .unwrap();
    let posted: Vec<_> = events
        .iter()
        .filter(|e| e.kind == "decision.answer")
        .collect();
    assert_eq!(posted.len(), 1);
    assert_eq!(posted[0].source_session_id, Some(session));
}

#[tokio::test(flavor = "multi_thread")]
async fn starting_a_run_does_not_also_approve_reading_it() {
    use swage_tool::permission::RequireApprovalEntry;
    let (state, session) = sqlite_state_with_session().await;
    let d = configured(PermissionConfig {
        allow: vec![
            "workflow_run".into(),
            "workflow_run_status".into(),
            "workflow".into(),
        ],
        require_approval: ["workflow_run_status", "workflow"]
            .map(|name| RequireApprovalEntry {
                tool_name: name.into(),
                ..Default::default()
            })
            .into(),
        ..Default::default()
    });
    let ctx = context(&state, session, &d);
    let source = r#"await hold({content:"Private question",verdicts:["ok","cancel"]});"#;
    let started = d
        .dispatch(
            WORKFLOW_RUN,
            json!({"source":source,"wait":true}),
            &ctx,
            "gateway",
        )
        .await
        .unwrap()
        .result;
    assert_eq!(started["state"], "parked", "{started}");
    assert!(started.get("questions").is_none());
    let run = &started["id"];
    let ToolError::RequiresApproval { call } = d
        .dispatch(WORKFLOW_INSPECT, json!({"run_id":run}), &ctx, "gateway")
        .await
        .unwrap_err()
    else {
        panic!("reading needs approval")
    };
    assert_eq!(
        call.subject,
        QuestionSubject::ToolCall {
            tool: "workflow_run_status".into(),
            action: None
        }
    );
    let read = d
        .dispatch_approved(&call.name, call.arguments, &ctx, "gateway")
        .await
        .unwrap()
        .result;
    assert_eq!(read["runs"][0]["questions"][0]["asks"], "Private question");
    assert_eq!(read["runs"][0]["questions"][0]["may_answer"], "no");
    let ToolError::RequiresApproval { call } = d
        .dispatch(
            WORKFLOW_CONTROL,
            json!({"action":"stop","run_id":run}),
            &ctx,
            "gateway",
        )
        .await
        .unwrap_err()
    else {
        panic!("stopping needs approval")
    };
    assert_eq!(
        call.subject,
        QuestionSubject::ToolCall {
            tool: "workflow".into(),
            action: Some("cancel_workflow_run".into())
        }
    );
    let stopped = d
        .dispatch_approved(&call.name, call.arguments, &ctx, "gateway")
        .await
        .unwrap()
        .result;
    assert_eq!(stopped["state"], "cancelled", "{stopped}");
    assert_eq!(stopped["ended"], true);
    let old = dispatcher(&["workflow_run_account"]);
    let account = old
        .dispatch(
            "workflow_run_account",
            json!({"run_id":run}),
            &context(&state, session, &old),
            "gateway",
        )
        .await
        .unwrap()
        .result;
    assert_eq!(
        account["account"]["ending"]["ending"], "cancelled",
        "{account}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn denying_save_withholds_both_forms_of_the_call() {
    let (state, session) = sqlite_state_with_session().await;
    let d = configured(PermissionConfig {
        allow: vec!["workflow_scripts".into()],
        deny: vec!["workflow_save".into()],
        ..Default::default()
    });
    let ctx = context(&state, session, &d);
    let save = json!({"action":"save","name":"weekly","source":"return 1;"});
    for name in ["workflow_save", WORKFLOW_SCRIPTS] {
        assert!(matches!(
            d.dispatch(name, save.clone(), &ctx, "gateway").await,
            Err(ToolError::PermissionDenied { .. })
        ));
    }
    let listed = d
        .dispatch("workflow_list", json!({}), &ctx, "gateway")
        .await
        .unwrap()
        .result;
    assert!(
        listed["workflows"]
            .as_array()
            .unwrap()
            .iter()
            .all(|s| s["name"] != "weekly")
    );
    let new = d
        .dispatch(WORKFLOW_SCRIPTS, json!({"action":"list"}), &ctx, "gateway")
        .await
        .unwrap()
        .result;
    assert_eq!(new, listed);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_decision_outside_the_question_format_remains_an_event() {
    let (state, session) = sqlite_state_with_session().await;
    let d = dispatcher(&["workflow_run", "workflow"]);
    let ctx = context(&state, session, &d);
    let call = async |name: &str, args: Value| {
        d.dispatch(name, args, &ctx, "gateway")
            .await
            .unwrap()
            .result
    };
    let source = r#"
        await postEvent("decision.needed", {stage:"check",content:"x".repeat(2048)});
        for (let i = 0; i < 5; i++) await postEvent("worker.report", {index:i});
        await postEvent("decision.needed", {stage:"publish"});
        await awaitEvent({kinds:["work.finish"]});
    "#;
    let started = call(WORKFLOW_RUN, json!({"source":source,"wait":true})).await;
    assert_eq!(started["state"], "parked", "{started}");
    let id = &started["id"];
    let inspect = async |mut args: Value| {
        args["any_topic"] = json!(true);
        args["run_id"] = id.clone();
        call(WORKFLOW_INSPECT, args).await["runs"][0].clone()
    };
    let run = inspect(json!({})).await;
    assert_eq!(run["questions"], json!([]));
    let small = &run["pending_events"][0];
    assert!(small.get("question_id").is_none());
    assert_eq!(small["payload"], json!({"stage":"publish"}));
    let older = inspect(json!({"before_event_seq":run["next_before_event_seq"]})).await;
    let events = &older["pending_events"];
    for (event, expected) in [
        (&events[0], json!({"index":0})),
        (
            &events[1],
            json!({"stage":"check","content":"x".repeat(2048)}),
        ),
    ] {
        assert_eq!(event["payload_omitted"], true);
        assert!(event.get("question_id").is_none());
        let detail = inspect(json!({"event_seq":event["seq"]})).await;
        assert_eq!(detail["pending_events"][0]["payload"], expected);
    }
    call(WORKFLOW_CONTROL, json!({"action":"stop","run_id":id})).await;
    let detail = inspect(json!({"event_seq":small["seq"]})).await;
    assert_eq!(detail["pending_events"][0]["payload"], small["payload"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_topic_listing_reaches_every_ending_independently_of_session_notices() {
    use swage_storage::{NewTopic, NewWorkflowRun, fixtures};

    let (state, session) = sqlite_state_with_session().await;
    let other = state
        .topic_store
        .create(NewTopic {
            name: "Releases".into(),
            slug: "releases".parse().unwrap(),
        })
        .await
        .unwrap()
        .id;
    let finish = async |task: &str| {
        let run = state
            .storage
            .create_workflow_run(NewWorkflowRun {
                task: Some(task.into()),
                ..fixtures::new_workflow_run(other)
            })
            .await
            .unwrap();
        state
            .storage
            .update_workflow_run_state(run.id, "completed", None, None, None)
            .await
            .unwrap();
        json!(run.id)
    };
    let mut releases = Vec::new();
    for _ in 0..101 {
        releases.push(finish("release").await);
    }
    let docs = finish("docs").await;

    let d = dispatcher(&["workflow", "workflow_run_status"]);
    let inspect = async |session, args| {
        d.dispatch(
            WORKFLOW_INSPECT,
            args,
            &context(&state, session, &d),
            "gateway",
        )
        .await
        .unwrap()
        .result
    };
    let endings = async |session, args| {
        let mut listed = inspect(session, args).await;
        let mut all = vec![];
        loop {
            all.extend(listed["ended_runs"].as_array().unwrap().iter().cloned());
            let Some(next) = listed["follow_up"].get("arguments") else {
                break;
            };
            assert!(next.get("acknowledge_run_ids").is_none());
            listed = inspect(session, next.clone()).await;
        }
        (all, listed)
    };
    let (ended, listed) = endings(session, json!({"topic_id":other,"task":"release"})).await;
    assert_eq!(ended.len(), releases.len());
    assert!(
        releases
            .iter()
            .all(|id| ended.iter().any(|e| e["run_id"] == *id))
    );
    assert_eq!(listed["more_ended_runs"], false);
    let detail = inspect(session, json!({"any_topic":true,"run_id":releases[0]})).await;
    assert_eq!(detail["runs"][0]["state"], "completed");
    let here = inspect(session, json!({"topic_id":"current"})).await;
    assert_eq!(here["ended_runs"], json!([]));

    let local = state
        .storage
        .create_session(fixtures::new_session(other))
        .await
        .unwrap()
        .id;
    let (pending, notices) = endings(local, json!({})).await;
    let ids: Vec<_> = pending.iter().map(|e| &e["run_id"]).collect();
    assert_eq!(ids.len(), 100);
    assert_eq!(notices["more_ended_runs"], true);
    let rest = inspect(local, json!({"acknowledge_run_ids":ids})).await;
    assert_eq!(rest["ended_runs"].as_array().unwrap().len(), 2);
    assert_eq!(rest["more_ended_runs"], false);
    let (ended, _) = endings(local, json!({"topic_id":"current"})).await;
    assert_eq!(ended.len(), 102);
    assert!(ended.iter().any(|e| e["run_id"] == docs));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_event_grant_survives_denials_of_other_workflow_tools() {
    let (state, session) = sqlite_state_with_session().await;
    let topic = state
        .storage
        .get_session(session)
        .await
        .unwrap()
        .unwrap()
        .topic_id;
    let run = state
        .storage
        .create_workflow_run(swage_storage::fixtures::new_workflow_run(topic))
        .await
        .unwrap();
    let with_denial = |pattern: &str| {
        configured(PermissionConfig {
            allow: vec!["run_event_post".into()],
            deny: vec![pattern.into()],
            ..Default::default()
        })
    };
    let post = |action: &str| json!({"action":action,"run_id":run.id,"kind":"worker.report","payload":{"action":action}});
    let d = with_denial("workflow_*");
    let ctx = context(&state, session, &d);
    for (name, args) in [
        ("run_event_post", post("post")),
        (WORKFLOW_CONTROL, post("post_event")),
    ] {
        d.dispatch(name, args.clone(), &ctx, "gateway")
            .await
            .unwrap();
        for denial in ["run_event_*", "workflow_control"] {
            let denied = with_denial(denial);
            assert!(matches!(
                denied
                    .dispatch(
                        name,
                        args.clone(),
                        &context(&state, session, &denied),
                        "gateway"
                    )
                    .await,
                Err(ToolError::PermissionDenied { .. })
            ));
        }
    }
    let events = state
        .storage
        .list_workflow_run_events(run.id)
        .await
        .unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].payload["action"], "post");
    assert_eq!(events[1].payload["action"], "post_event");
    assert!(events.iter().all(|e| e.source_session_id == Some(session)));
}

#[tokio::test(flavor = "multi_thread")]
async fn listing_holds_and_reading_a_run_keep_their_own_approvals() {
    use swage_tool::permission::RequireApprovalEntry;

    let (state, session) = sqlite_state_with_session().await;
    let with_review = |reader: &str, reviewed: &str| {
        configured(PermissionConfig {
            allow: vec!["workflow_run".into(), "workflow_hold".into(), reader.into()],
            require_approval: vec![RequireApprovalEntry {
                tool_name: reviewed.into(),
                ..Default::default()
            }],
            ..Default::default()
        })
    };
    let d = with_review("workflow_run_status", "workflow_run_status");
    let ctx = context(&state, session, &d);
    let source = r#"
        await postEvent("decision.needed", {nonce:"private",content:"Archive" + "?",options:["keep","discard"]});
        await hold({content:"Publish?",verdicts:["yes","no"]});
    "#;
    let run = d
        .dispatch(
            WORKFLOW_RUN,
            json!({"source":source,"wait":true}),
            &ctx,
            "gateway",
        )
        .await
        .unwrap()
        .result;
    assert_eq!(run["state"], "parked", "{run}");
    assert_eq!(run["questions_may_be_incomplete"], true);
    assert_eq!(run["questions"].as_array().unwrap().len(), 1);
    assert_eq!(run["questions"][0]["asks"], "Publish?");
    assert!(!run.to_string().contains("Archive?"));
    let list = json!({"view":"questions"});
    for reader in ["workflow_run_status", "workflow"] {
        let d = with_review(reader, reader);
        let ctx = context(&state, session, &d);
        let holds = d
            .dispatch(WORKFLOW_INSPECT, list.clone(), &ctx, "gateway")
            .await
            .unwrap()
            .result;
        assert_eq!(holds["questions"].as_array().unwrap().len(), 1);
        assert_eq!(
            holds["questions"][0]["question_id"],
            run["questions"][0]["question_id"]
        );
        let mut read = json!({"run_id":run["id"],"for_person":false,"post_id":""});
        if reader == "workflow" {
            read["any_topic"] = json!(true);
        }
        let ToolError::RequiresApproval { call } = d
            .dispatch(WORKFLOW_INSPECT, read.clone(), &ctx, "gateway")
            .await
            .unwrap_err()
        else {
            panic!("the separate reading needs approval")
        };
        assert!(matches!(&call.subject, QuestionSubject::ToolCall { tool, .. } if tool == reader));
        let whole = d
            .dispatch_approved(&call.name, call.arguments, &ctx, "gateway")
            .await
            .unwrap()
            .result;
        assert_eq!(whole["runs"][0]["questions"].as_array().unwrap().len(), 2);
        let reverse = with_review(reader, "workflow_hold");
        let ctx = context(&state, session, &reverse);
        reverse
            .dispatch(WORKFLOW_INSPECT, read, &ctx, "gateway")
            .await
            .unwrap();
        assert!(matches!(
            reverse.dispatch(WORKFLOW_INSPECT, list.clone(), &ctx, "gateway").await,
            Err(ToolError::RequiresApproval { call }) if matches!(&call.subject, QuestionSubject::ToolCall { tool, .. } if tool == "workflow_hold")
        ));
    }
    let event_only = d.dispatch(
        WORKFLOW_RUN,
        json!({"source":r#"
            await postEvent("decision.needed", {nonce:"second",content:"Send?",options:["yes","no"]});
            await awaitEvent({kinds:["decision.answer"]});
        "#,"wait":true}),
        &ctx, "gateway",
    ).await.unwrap().result;
    assert_eq!(event_only["questions"], json!([]));
    assert_eq!(event_only["questions_may_be_incomplete"], true);
    let stop = dispatcher(&["workflow"]);
    for target in [run, event_only] {
        stop.dispatch(
            WORKFLOW_CONTROL,
            json!({"action":"stop","run_id":target["id"]}),
            &context(&state, session, &stop),
            "gateway",
        )
        .await
        .unwrap();
    }
}

#[test]
fn joined_workflow_and_surface_tools_and_order_sensitive_reads_declare_overlap_effects() {
    use crate::tool::{
        login::LoginTool,
        skill_activate::SkillActivateTool,
        surface::{SurfaceLibraryTool, SurfaceReadTool, SurfaceWriteTool},
        workflow_run::WorkflowRunTool,
    };
    use swage_core::ToolCall;
    use swage_tool::session_policy::CallEffect;

    let dispatcher = ToolDispatcher::allow_all(vec![
        Arc::new(WorkflowRunTool) as Arc<dyn Tool>,
        Arc::new(SCRIPTS),
        Arc::new(INSPECT),
        Arc::new(CONTROL),
        Arc::new(SurfaceReadTool),
        Arc::new(SurfaceWriteTool),
        Arc::new(SurfaceLibraryTool),
        Arc::new(SkillActivateTool),
        Arc::new(LoginTool),
    ]);
    let call = |name: &str, arguments: Value| ToolCall {
        call_id: "c".into(),
        name: name.into(),
        arguments,
    };

    // Joined workflow tools: reads and starting a workflow run may overlap,
    // while other changes and acknowledgements stay serial.
    assert!(
        dispatcher
            .call_concurrency(&call(WORKFLOW_INSPECT, json!({})))
            .is_concurrent()
    );
    assert!(
        dispatcher
            .call_concurrency(&call(WORKFLOW_INSPECT, json!({"view": "questions"})))
            .is_concurrent()
    );
    assert!(
        dispatcher
            .call_concurrency(&call(
                WORKFLOW_INSPECT,
                json!({"acknowledge_run_ids": ["00000000-0000-0000-0000-000000000001"]})
            ))
            .is_serial()
    );
    assert!(!dispatcher.always_concurrent(WORKFLOW_INSPECT));
    assert!(
        dispatcher
            .call_concurrency(&call(WORKFLOW_SCRIPTS, json!({"action": "list"})))
            .is_concurrent()
    );
    assert!(
        dispatcher
            .call_concurrency(&call(
                WORKFLOW_SCRIPTS,
                json!({"action": "save", "name": "s", "source": "x"})
            ))
            .is_serial()
    );
    assert!(
        dispatcher
            .call_concurrency(&call(
                WORKFLOW_CONTROL,
                json!({"action": "stop", "run_id": "00000000-0000-0000-0000-000000000001"})
            ))
            .is_serial()
    );
    // workflow_run changes external state (Act) yet starts an independent run,
    // so it overlaps neighbouring calls while still waiting for approval when asked.
    let workflow_run_args = json!({"source": "1"});
    let workflow_run_tool = dispatcher.registry().get(WORKFLOW_RUN).unwrap();
    assert_eq!(
        workflow_run_tool.effect(&workflow_run_args),
        CallEffect::Act
    );
    assert!(dispatcher.always_concurrent(WORKFLOW_RUN));
    assert!(
        dispatcher
            .call_concurrency(&call(WORKFLOW_RUN, workflow_run_args))
            .is_concurrent()
    );

    // Joined surface tools: reads and library browse may overlap, writes and add may not.
    assert!(dispatcher.always_concurrent("surface_read"));
    assert!(
        dispatcher
            .call_concurrency(&call("surface_read", json!({})))
            .is_concurrent()
    );
    assert!(
        dispatcher
            .call_concurrency(&call("surface_read", json!({"surface_name": "Notes"})))
            .is_concurrent()
    );
    assert!(!dispatcher.always_concurrent("surface_write"));
    assert!(
        dispatcher
            .call_concurrency(&call(
                "surface_write",
                json!({"action": "create", "title": "T"})
            ))
            .is_serial()
    );
    assert!(!dispatcher.always_concurrent("surface_library"));
    assert!(
        dispatcher
            .call_concurrency(&call("surface_library", json!({"action": "list"})))
            .is_concurrent()
    );
    assert!(
        dispatcher
            .call_concurrency(&call(
                "surface_library",
                json!({"action": "add", "entry_id": "00000000-0000-0000-0000-000000000001"})
            ))
            .is_serial()
    );

    // Skill activation and login keep Observe permission effect, yet stay in reply order.
    for (name, args) in [
        ("skill_activate", json!({"name": "email"})),
        (
            "login",
            json!({"action": "ask", "name": "github", "purpose": "push"}),
        ),
    ] {
        let tool = dispatcher.registry().get(name).unwrap();
        assert_eq!(tool.effect(&args), CallEffect::Observe, "{name}");
        assert!(!dispatcher.always_concurrent(name), "{name}");
        assert!(
            dispatcher.call_concurrency(&call(name, args)).is_serial(),
            "{name}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_topic_lists_a_permanent_interruption_by_when_it_ended() {
    let (state, session) = sqlite_state_with_session().await;
    let topic = state.topic_store.general_scope().await.unwrap().id;
    let start = async || {
        state
            .storage
            .create_workflow_run(swage_storage::fixtures::new_workflow_run(topic))
            .await
            .unwrap()
            .id
    };
    let old = start().await;
    let newer = start().await;
    state
        .storage
        .update_workflow_run_state(newer, "completed", None, None, None)
        .await
        .unwrap();
    state
        .storage
        .record_gateway_interruption(chrono::Utc::now())
        .await
        .unwrap();
    state
        .storage
        .set_workflow_run_terminal_account(
            old,
            json!({
                "ending":{"ending":"interrupted_without_resume","reason":"script gone"},
                "settled_at":chrono::Utc::now()
            }),
        )
        .await
        .unwrap();

    let d = dispatcher(&["workflow"]);
    let listed = d
        .dispatch(
            WORKFLOW_INSPECT,
            json!({"topic_id":"current"}),
            &context(&state, session, &d),
            "gateway",
        )
        .await
        .unwrap()
        .result;
    assert_eq!(listed["ended_runs"][0]["run_id"], json!(old));
    assert_eq!(listed["ended_runs"][1]["run_id"], json!(newer));
}

#[tokio::test(flavor = "multi_thread")]
async fn padded_workflow_actions_keep_their_targets_and_grants() {
    let (state, session) = sqlite_state_with_session().await;
    let d = dispatcher(&["workflow_list", "workflow_hold"]);
    let ctx = context(&state, session, &d);
    for (tool, args) in [
        (
            WORKFLOW_SCRIPTS,
            json!({"action":"list","source":null,"description":null}),
        ),
        (
            WORKFLOW_INSPECT,
            json!({"view":"questions","worker_id":"","before_event_seq":0}),
        ),
    ] {
        d.dispatch(tool, args, &ctx, "gateway").await.unwrap();
    }
    for (tool, args) in [
        (
            WORKFLOW_SCRIPTS,
            json!({"action":"list","topic_id":"current","source":""}),
        ),
        (
            WORKFLOW_CONTROL,
            json!({"action":"answer","question_id":format!("hold:{session}:{session}"),"for_person":true,"verdict":"yes","body":""}),
        ),
    ] {
        assert!(matches!(
            d.dispatch(tool, args, &ctx, "gateway").await,
            Err(ToolError::PermissionDenied { .. })
        ));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn board_padding_leaves_the_requested_run_view_and_scope_intact() {
    let (state, session) = sqlite_state_with_session().await;
    let d = dispatcher(&[
        "workflow_run_status",
        "workflow_hold",
        "workflow_run_account",
        "workflow",
    ]);
    let ctx = context(&state, session, &d);
    let topic = topic(&state, &ctx, WORKFLOW_INSPECT).await.unwrap();
    let run = state
        .storage
        .create_workflow_run(swage_storage::fixtures::new_workflow_run(topic))
        .await
        .unwrap();
    let id = json!(run.id);
    let inspect = async |args| d.dispatch(WORKFLOW_INSPECT, args, &ctx, "gateway").await;
    for (args, path, expected) in [
        (
            json!({"run_id":id,"discussion_id":"","post_id":"","after_post_seq":0}),
            "/runs/0/run_id",
            &id,
        ),
        (json!({"for_person":false}), "/runs/0/run_id", &id),
        (
            json!({"topic_id":"current","discussion_id":"","for_person":false}),
            "/runs/0/run_id",
            &id,
        ),
        (
            json!({"view":"questions","for_person":false}),
            "/questions",
            &json!([]),
        ),
        (
            json!({"view":"ending","run_id":id,"for_person":false}),
            "/run_id",
            &id,
        ),
        (
            json!({"view":"journal","any_topic":true,"run_id":id,"for_person":false}),
            "/run/id",
            &id,
        ),
    ] {
        let call = inspect(args.clone())
            .await
            .unwrap_or_else(|e| panic!("{args}: {e}"));
        assert_eq!(call.result.pointer(path), Some(expected), "{args}");
    }

    for args in [
        json!({"run_id":id,"for_person":true}),
        json!({"view":"questions","for_person":"false"}),
        json!({"view":null,"run_id":id}),
        json!({"run_id":id,"topic_id":"current","post_id":""}),
        json!({"run_id":id,"event_seq":1,"before_worker_seq":2,"post_id":""}),
        json!({"view":"ending","run_id":id,"acknowledge_run_ids":[id]}),
        json!({"run_id":id,"unknown":"","for_person":false}),
    ] {
        let result = inspect(args.clone()).await;
        assert!(
            matches!(result, Err(ToolError::InvalidParameters { .. })),
            "{args}: {result:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn inspection_reads_a_large_workers_result_in_masked_parts_under_the_original_grant() {
    let (state, session) = sqlite_state_with_session().await;
    let topic = state
        .storage
        .get_session(session)
        .await
        .unwrap()
        .unwrap()
        .topic_id;
    let run = state
        .storage
        .create_workflow_run(swage_storage::fixtures::new_workflow_run(topic))
        .await
        .unwrap()
        .id;
    let request = json!({"label":"inventory"});
    let entry = state
        .storage
        .create_workflow_journal_intent(swage_storage::NewWorkflowJournalIntent {
            run_id: run,
            seq: 1,
            kind: "agent_call".into(),
            args_hash: swage_workflow::journal_args_hash(&request),
            request,
            effect_kind: None,
            idempotency_key: None,
            target_kind: None,
        })
        .await
        .unwrap();
    let result = "🔩 iron nail private-spool-value ".repeat(650);
    state
        .storage
        .complete_workflow_journal_entry(
            entry.id,
            json!({
                "output":result,
                "usage":{"availability":"known","input_tokens":1,"output_tokens":1}
            }),
        )
        .await
        .unwrap();
    state
        .storage
        .registered_secret_values()
        .replace(vec!["private-spool-value".into()]);
    for (grant, request) in [
        (
            "workflow_run_status",
            json!({"run_id":run,"worker_id":entry.id}),
        ),
        (
            "workflow",
            json!({"run_id":run,"view":"journal","any_topic":true}),
        ),
        (
            "workflow_run_account",
            json!({"run_id":run,"view":"ending"}),
        ),
    ] {
        let d = dispatcher(&[grant]);
        let ctx = context(&state, session, &d);
        let mut args = request.clone();
        args["page"] = json!({"max_output_bytes":768});
        let mut read = String::new();
        for i in 0..100 {
            let page = d
                .dispatch(WORKFLOW_INSPECT, args, &ctx, "gateway")
                .await
                .unwrap()
                .result;
            assert!(!page.to_string().contains("private-spool"), "{grant}");
            let fragment = page["output"].as_str().expect("part of a worker");
            assert!(fragment.len() < 1100);
            let frame = swage_core::DeliveredMaterialFrame::authored();
            read.push_str(
                fragment
                    .strip_prefix(&format!("{}\n\n", frame.opening))
                    .unwrap()
                    .strip_suffix(&format!("\n\n{}", frame.closing))
                    .unwrap(),
            );
            let Some(next) = page["follow_up"].get("arguments") else {
                assert!(i > 1);
                break;
            };
            args = next.clone();
            if i == 0 {
                let denied = dispatcher(&["workflow_hold"]);
                assert!(
                    denied
                        .dispatch(
                            WORKFLOW_INSPECT,
                            args.clone(),
                            &context(&state, session, &denied),
                            "gateway"
                        )
                        .await
                        .is_err()
                );
            }
        }
        assert_eq!(read.matches("iron nail").count(), 650, "{grant}");
    }
}
