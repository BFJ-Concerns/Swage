use std::sync::Arc;

use axum::extract::State;
use serde_json::Value;
use swage_protocol::client::workflow::{
    AnswerWorkflowRunHoldRequest, StartInlineWorkflowRunRequest, WorkflowJournalEntryKind,
    WorkflowRunHoldState, WorkflowRunState,
};
use swage_storage::{
    NewSession, NewWorkflowRunHoldRejection, SessionStore, SqliteStorage, Storage, TopicStore,
    WorkflowStore,
};
use uuid::Uuid;

use super::answer_run_hold;

use crate::error::{Json, Path};
use crate::state::AppState;
use crate::workflow::cancellation::cancel_run;
use crate::workflow::resumption::resume_owed_workflow_runs;
use crate::workflow::run_event::RunEventSource;
use crate::workflow::run_projection::get_run;
use crate::workflow::staged_pauses::{PAUSE_AFTER_HOLD_SETTLEMENT, workflow_pause_test_hook};
use crate::workflow::start::start_inline_run;
use crate::workflow::test_support::{
    HOLD_SCRIPT, WorkflowTestApi, answer_open_hold, parked_on_a_hold,
    wait_for_active_workflow_run_release, wait_for_open_hold, wait_for_run_state,
    wait_for_workflow_thread_exit, workflow_journey, workflow_thread_exists,
};

/// A gateway turn's tool context for the answering agent: attribution is
/// the session's own, which is the whole point of answering through the
/// tool rather than through a parameter.
async fn hold_answering_context(
    storage: &Arc<SqliteStorage>,
    state: &AppState,
    topic_id: Uuid,
    agent_id: &str,
) -> (
    swage_storage::Session,
    Uuid,
    swage_tool::context::MockToolContext,
    tokio::sync::mpsc::UnboundedSender<crate::websocket::ServerEvent>,
) {
    let session = storage
        .create_session(NewSession {
            agent_id: agent_id.into(),
            ..swage_storage::fixtures::new_session(topic_id)
        })
        .await
        .expect("answering session");
    let turn_id = Uuid::new_v4();
    let mut base = swage_tool::context::MockToolContext::new(agent_id, session.id.to_string());
    base.turn_id = Some(turn_id);
    let (ws_tx, _ws_rx) = tokio::sync::mpsc::unbounded_channel();
    let _ = state;
    (session, turn_id, base, ws_tx)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hold_is_invisible_and_unanswerable_from_another_topic() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let elsewhere = swage_storage::TopicStore::create(
        storage.as_ref(),
        swage_storage::model::NewTopic {
            name: "elsewhere".into(),
            slug: "elsewhere".parse().expect("slug"),
        },
    )
    .await
    .expect("a second topic");
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(crate::test_support::MockProvider::new(vec![])),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source: HOLD_SCRIPT.into(),
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start held run");
    wait_for_run_state(&storage, started.id, "parked").await;
    let hold_id = wait_for_open_hold(&storage, started.id).await;

    let (_session, _turn_id, base, ws_tx) =
        hold_answering_context(&storage, &state, elsewhere.id, "outsider").await;
    let context = crate::tool_executor::GatewayToolContext::new(
        &base,
        ws_tx,
        Arc::clone(&storage) as Arc<dyn Storage>,
    )
    .with_app_state(Some(state.clone()));

    let listed = crate::tool::Tool::execute(
        &crate::tool::hold::WorkflowHoldTool,
        serde_json::json!({"action": "list"}),
        &context,
    )
    .await
    .expect("list open holds");
    assert!(
        listed["holds"].as_array().expect("holds").is_empty(),
        "a hold in another topic is not the caller's to see"
    );

    let refused = crate::tool::Tool::execute(
        &crate::tool::hold::WorkflowHoldTool,
        serde_json::json!({
            "action": "answer",
            "hold_id": hold_id.to_string(),
            "verdict": "ship",
        }),
        &context,
    )
    .await
    .expect_err("a hold in another topic is not the caller's to settle");
    assert!(
        refused.to_string().contains("workflow run hold"),
        "the refusal names the hold as absent, not the topic: {refused}"
    );

    let hold = storage
        .get_workflow_run_hold(hold_id)
        .await
        .expect("read the hold back")
        .expect("the hold still exists");
    assert_eq!(hold.state, "open", "the decision keeps waiting");
    assert!(hold.verdict.is_none(), "no verdict was attributed");
    let run = storage
        .get_workflow_run(started.id)
        .await
        .expect("read the run back")
        .expect("the run still exists");
    assert_eq!(run.state, "parked", "the run was not resumed from outside");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_held_run_parks_until_an_agent_answers_it_through_the_tool() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(crate::test_support::MockProvider::new(vec![])),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source: HOLD_SCRIPT.into(),
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start held run");
    wait_for_run_state(&storage, started.id, "parked").await;
    wait_for_workflow_thread_exit(started.id).await;
    wait_for_active_workflow_run_release(&state, started.id).await;

    let (session, turn_id, base, ws_tx) =
        hold_answering_context(&storage, &state, topic.id, "decider").await;
    let context = crate::tool_executor::GatewayToolContext::new(
        &base,
        ws_tx,
        Arc::clone(&storage) as Arc<dyn Storage>,
    )
    .with_app_state(Some(state.clone()));

    let listed = crate::tool::Tool::execute(
        &crate::tool::hold::WorkflowHoldTool,
        serde_json::json!({"action": "list"}),
        &context,
    )
    .await
    .expect("list open holds");
    assert_eq!(listed["holds"].as_array().expect("holds").len(), 1);
    let hold_id = listed["holds"][0]["id"].as_str().expect("hold id");
    let status = crate::tool::workflow_run_status::status_for_session(
        &state,
        session.id,
        &swage_protocol::client::workflow::WorkflowRunStatusRequest {
            run_id: Some(started.id),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(status["runs"][0]["holds"][0]["id"], hold_id);
    assert_eq!(
        storage.workflow_run_standing(started.id).await.unwrap(),
        Some(("parked".into(), 1, false))
    );
    assert_eq!(listed["holds"][0]["content"], "Ship the release?");
    assert_eq!(
        listed["holds"][0]["verdicts"],
        serde_json::json!(["ship", "hold"])
    );

    crate::tool::Tool::execute(
        &crate::tool::hold::WorkflowHoldTool,
        serde_json::json!({
            "action": "answer",
            "hold_id": hold_id,
            "verdict": "ship",
            "agent_id": "spoofed",
            "note": "  Checks passed  ",
        }),
        &context,
    )
    .await
    .expect("answer the hold");

    let completed = wait_for_run_state(&storage, started.id, "completed").await;
    assert_eq!(
        completed.final_output,
        Some(serde_json::json!({"verdict": "ship", "by": "decider"})),
        "the script resumes with the verdict it was answered with"
    );

    let Json(detail) = get_run(State(state.clone()), Path(started.id))
        .await
        .expect("run detail");
    assert_eq!(detail.holds.len(), 1);
    let hold = &detail.holds[0];
    assert!(matches!(hold.state, WorkflowRunHoldState::Answered));
    assert_eq!(hold.verdict.as_deref(), Some("ship"));
    assert_eq!(hold.note.as_deref(), Some("Checks passed"));
    let answered_by = hold.answered_by.as_ref().expect("answering source");
    assert_eq!(answered_by.surface, "agent");
    assert_eq!(answered_by.agent_id.as_deref(), Some("decider"));
    assert_eq!(answered_by.session_id, Some(session.id));
    assert_eq!(answered_by.turn_id, Some(turn_id));
    assert!(hold.rejections.is_empty());
    assert!(
        detail
            .journal
            .iter()
            .any(|entry| matches!(entry.kind, WorkflowJournalEntryKind::Hold)),
        "the raise lands in the journal as its own kind"
    );

    // The run's page names the agent as the list of sessions names it, in
    // the decision and in the script's own record of it.
    let listed = crate::recent_sessions::list_recent_sessions(&state, Default::default())
        .await
        .expect("the sessions");
    let known_as = listed
        .entries
        .iter()
        .find_map(|entry| match &entry.source {
            swage_protocol::client::conversation::RecentSessionsSource::Conversation {
                session: listed,
            } if listed.id == session.id => Some(listed.agent_display_name.clone()),
            _ => None,
        })
        .expect("the answering session is listed");
    assert_eq!(answered_by.agent_display_name, Some(known_as.clone()));
    let journalled = detail
        .journal
        .iter()
        .find_map(|entry| match &entry.result {
            Some(swage_protocol::client::workflow::WorkflowJournalResult::Hold {
                answered_by,
                ..
            }) => Some(answered_by),
            _ => None,
        })
        .expect("the script's record of the answer");
    assert_eq!(journalled.agent_display_name, Some(known_as));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn answering_either_concurrent_hold_advances_the_workflow() {
    workflow_journey(async {
        let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
        let topic = storage.general_scope().await.expect("topic");
        let root = tempfile::tempdir().expect("isolated concurrent hold root");
        let state = AppState::new_with_config_root(
            Arc::clone(&storage) as Arc<dyn Storage>,
            Arc::clone(&storage) as Arc<dyn TopicStore>,
            Arc::new(crate::test_support::MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            root.path().to_path_buf(),
        );
        let api = WorkflowTestApi::start(state.clone()).await;
        let source = r#"
            const first = hold({ content: "Choose the release channel", verdicts: ["stable", "beta"] });
            const second = hold({ content: "Choose the announcement", verdicts: ["publish", "quiet"] });
            const answer = await Promise.race([first, second]);
            return { content: answer.content, verdict: answer.verdict };
        "#;
        let started = api.start_inline(
            topic.id,
            StartInlineWorkflowRunRequest {
                source: source.into(),
                args: Value::Null,
                budget: None,
            },
        )
        .await;
        wait_for_run_state(&storage, started.id, "parked").await;

        let holds = api.wait_for_holds(started.id, 2).await;
        let second = &holds[1];

        Box::pin(answer_run_hold(
            &state,
            AnswerWorkflowRunHoldRequest {
                hold_id: second.id,
                verdict: "publish".into(),
                note: None,
            },
            None,
            RunEventSource {
                surface: "operator",
                agent_id: None,
                session_id: None,
                turn_id: None,
            },
        ))
        .await
        .expect("answer the later concurrent hold");

        wait_for_run_state(&storage, started.id, "completed").await;
        let completed = api.detail(started.id).await.run;
        assert_eq!(
            completed.final_output,
            Some(serde_json::json!({
                "content": "Choose the announcement",
                "verdict": "publish",
            }))
        );
        let holds = storage
            .list_workflow_run_holds(started.id)
            .await
            .expect("read terminal holds");
        assert!(
            holds.iter().any(|hold| hold.state == "closed"),
            "the losing concurrent hold closes when the run completes"
        );
        assert!(
            storage
                .list_open_workflow_run_holds(topic.id)
                .await
                .expect("list open holds")
                .is_empty(),
            "completed runs leave no answerable holds"
        );
        let detail = api.detail(started.id).await;
        assert!(
            detail
                .holds
                .iter()
                .any(|hold| matches!(hold.state, WorkflowRunHoldState::Closed))
        );
        assert_eq!(detail.hold_metrics.holds_open, 0);
        assert_eq!(detail.hold_metrics.holds_answered, 1);
        assert_eq!(detail.hold_metrics.answers_rejected, 0);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn answering_the_first_concurrent_hold_advances_the_workflow() {
    workflow_journey(async {
        let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
        let topic = storage.general_scope().await.expect("topic");
        let root = tempfile::tempdir().expect("isolated concurrent hold root");
        let state = AppState::new_with_config_root(
            Arc::clone(&storage) as Arc<dyn Storage>,
            Arc::clone(&storage) as Arc<dyn TopicStore>,
            Arc::new(crate::test_support::MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            root.path().to_path_buf(),
        );
        let api = WorkflowTestApi::start(state.clone()).await;
        let source = r#"
            const first = hold({ content: "Choose the release channel", verdicts: ["stable", "beta"] });
            const second = hold({ content: "Choose the announcement", verdicts: ["publish", "quiet"] });
            const answer = await Promise.race([first, second]);
            return { content: answer.content, verdict: answer.verdict };
        "#;
        let started = api.start_inline(
            topic.id,
            StartInlineWorkflowRunRequest {
                source: source.into(),
                args: Value::Null,
                budget: None,
            },
        )
        .await;
        wait_for_run_state(&storage, started.id, "parked").await;

        let holds = api.wait_for_holds(started.id, 2).await;
        let first = &holds[0];
        assert!(
            matches!(holds[1].state, WorkflowRunHoldState::Open),
            "the second hold is still open when the first decision is answered"
        );

        Box::pin(answer_run_hold(
            &state,
            AnswerWorkflowRunHoldRequest {
                hold_id: first.id,
                verdict: "stable".into(),
                note: None,
            },
            None,
            RunEventSource {
                surface: "operator",
                agent_id: None,
                session_id: None,
                turn_id: None,
            },
        ))
        .await
        .expect("answer the first concurrent hold");

        wait_for_run_state(&storage, started.id, "completed").await;
        let completed = api.detail(started.id).await.run;
        assert_eq!(
            completed.final_output,
            Some(serde_json::json!({
                "content": "Choose the release channel",
                "verdict": "stable",
            }))
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_answer_outside_the_hold_s_set_is_refused_with_feedback_and_the_hold_keeps_waiting() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(crate::test_support::MockProvider::new(vec![])),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source: HOLD_SCRIPT.into(),
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start held run");
    wait_for_run_state(&storage, started.id, "parked").await;

    let (session, turn_id, base, ws_tx) =
        hold_answering_context(&storage, &state, topic.id, "decider").await;
    let context = crate::tool_executor::GatewayToolContext::new(
        &base,
        ws_tx,
        Arc::clone(&storage) as Arc<dyn Storage>,
    )
    .with_app_state(Some(state.clone()));
    let holds = state
        .storage
        .list_workflow_run_holds(started.id)
        .await
        .expect("holds");
    let hold_id = holds[0].id;

    let refused = crate::tool::Tool::execute(
        &crate::tool::hold::WorkflowHoldTool,
        serde_json::json!({"action": "answer", "hold_id": hold_id, "verdict": "maybe"}),
        &context,
    )
    .await
    .expect_err("an out-of-set verdict is refused");
    let feedback = refused.to_string();
    assert!(
        feedback.contains("maybe") && feedback.contains("ship") && feedback.contains("hold"),
        "the refusal names the attempt and the accepted set: {feedback}"
    );

    let still_parked = wait_for_run_state(&storage, started.id, "parked").await;
    assert_eq!(still_parked.state, "parked", "the hold keeps waiting");
    let Json(detail) = get_run(State(state.clone()), Path(started.id))
        .await
        .expect("run detail");
    let hold = &detail.holds[0];
    assert!(matches!(hold.state, WorkflowRunHoldState::Open));
    assert_eq!(hold.rejections.len(), 1, "the refusal lands on the record");
    let rejection = &hold.rejections[0];
    assert_eq!(rejection.attempted_verdict, "maybe");
    assert_eq!(rejection.source.agent_id.as_deref(), Some("decider"));
    assert_eq!(rejection.source.session_id, Some(session.id));
    assert_eq!(rejection.source.turn_id, Some(turn_id));
    assert_eq!(
        state
            .storage
            .list_workflow_journal(started.id)
            .await
            .expect("journal")
            .len(),
        1,
        "a refused answer never moves the script's own sequence"
    );

    crate::tool::Tool::execute(
        &crate::tool::hold::WorkflowHoldTool,
        serde_json::json!({"action": "answer", "hold_id": hold_id, "verdict": "hold"}),
        &context,
    )
    .await
    .expect("an in-set verdict is taken after a refusal");
    let completed = wait_for_run_state(&storage, started.id, "completed").await;
    assert_eq!(
        completed.final_output,
        Some(serde_json::json!({"verdict": "hold", "by": "decider"}))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rejected_answer_cannot_be_recorded_after_the_hold_closes() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(crate::test_support::MockProvider::new(vec![])),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source: HOLD_SCRIPT.into(),
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start held run");
    wait_for_run_state(&storage, started.id, "parked").await;
    let hold = storage
        .list_workflow_run_holds(started.id)
        .await
        .expect("holds")
        .into_iter()
        .next()
        .expect("open hold");

    storage
        .update_workflow_run_state(started.id, "running", None, None, None)
        .await
        .expect("enter terminalisation window");
    assert_eq!(
        storage
            .close_open_workflow_run_holds(started.id)
            .await
            .expect("close hold"),
        1
    );
    assert!(
        storage
            .create_workflow_run_hold_rejection(NewWorkflowRunHoldRejection {
                hold_id: hold.id,
                attempted_verdict: "maybe".into(),
                feedback: "not an accepted verdict".into(),
                source_surface: "operator".into(),
                source_agent_id: None,
                source_session_id: None,
                source_turn_id: None,
            })
            .await
            .expect("attempt atomic rejection insert")
            .is_none(),
        "the storage write must recheck the hold and run state"
    );

    let error = Box::pin(answer_run_hold(
        &state,
        AnswerWorkflowRunHoldRequest {
            hold_id: hold.id,
            verdict: "maybe".into(),
            note: None,
        },
        None,
        RunEventSource {
            surface: "operator",
            agent_id: None,
            session_id: None,
            turn_id: None,
        },
    ))
    .await
    .expect_err("a closed hold cannot record a rejected answer");
    assert_eq!(
        error.code(),
        swage_protocol::client::error::ErrorCode::Conflict
    );
    assert!(
        storage
            .list_workflow_run_hold_rejections(hold.id)
            .await
            .expect("rejections")
            .is_empty(),
        "closed holds cannot gain rejection history"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn run_detail_counts_what_is_still_waiting_what_was_decided_and_what_was_refused() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(crate::test_support::MockProvider::new(vec![])),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    // Two decisions in sequence: the first is answered, the second is
    // still waiting after a refused attempt.
    let source = r#"
        const first = await hold({ content: "Ship?", verdicts: ["ship", "hold"] });
        const second = await hold({ content: "Announce?", verdicts: ["announce", "quiet"] });
        return { first: first.verdict, second: second.verdict };
    "#;
    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source: source.into(),
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start held run");
    wait_for_run_state(&storage, started.id, "parked").await;

    let (_session, _turn_id, base, ws_tx) =
        hold_answering_context(&storage, &state, topic.id, "decider").await;
    let context = crate::tool_executor::GatewayToolContext::new(
        &base,
        ws_tx,
        Arc::clone(&storage) as Arc<dyn Storage>,
    )
    .with_app_state(Some(state.clone()));

    let first_hold = state
        .storage
        .list_workflow_run_holds(started.id)
        .await
        .expect("holds")[0]
        .id;
    crate::tool::Tool::execute(
        &crate::tool::hold::WorkflowHoldTool,
        serde_json::json!({"action": "answer", "hold_id": first_hold, "verdict": "ship"}),
        &context,
    )
    .await
    .expect("answer the first decision");
    wait_for_run_state(&storage, started.id, "parked").await;

    let second_hold = *state
        .storage
        .list_workflow_run_holds(started.id)
        .await
        .expect("holds")
        .iter()
        .map(|hold| &hold.id)
        .nth(1)
        .expect("the second decision is raised");
    crate::tool::Tool::execute(
        &crate::tool::hold::WorkflowHoldTool,
        serde_json::json!({"action": "answer", "hold_id": second_hold, "verdict": "maybe"}),
        &context,
    )
    .await
    .expect_err("an out-of-set answer is refused");

    let Json(detail) = get_run(State(state.clone()), Path(started.id))
        .await
        .expect("run detail");
    assert_eq!(detail.hold_metrics.holds_answered, 1);
    assert_eq!(detail.hold_metrics.holds_open, 1);
    assert_eq!(detail.hold_metrics.answers_rejected, 1);
    assert_eq!(
        detail.hold_metrics.holds_open as usize + detail.hold_metrics.holds_answered as usize,
        detail.holds.len(),
        "the counts are derived from the very rows beside them"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hold_offering_fewer_than_two_verdicts_is_refused_at_raise() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(crate::test_support::MockProvider::new(vec![])),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let source = r#"
        try {
            await hold({ content: "Ship it?", verdicts: ["ship", "ship"] });
            return { raised: true };
        } catch (error) {
            return { refused: String(error.message ?? error) };
        }
    "#;
    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source: source.into(),
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start single-verdict run");
    let completed = wait_for_run_state(&storage, started.id, "completed").await;
    let refused = completed
        .final_output
        .expect("output")
        .get("refused")
        .and_then(Value::as_str)
        .expect("the raise is refused, never opened")
        .to_owned();
    assert!(
        refused.contains("two"),
        "the refusal says a decision needs a choice: {refused}"
    );
    assert!(
        state
            .storage
            .list_workflow_run_holds(started.id)
            .await
            .expect("holds")
            .is_empty(),
        "a refused raise opens no hold"
    );
    assert!(
        state
            .storage
            .list_workflow_journal(started.id)
            .await
            .expect("journal")
            .iter()
            .all(|entry| entry.kind != "hold"),
        "a refused raise records no hold in the journal"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelling_a_run_waiting_on_a_hold_closes_the_unanswered_decision() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(crate::test_support::MockProvider::new(vec![])),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source: HOLD_SCRIPT.into(),
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start held run");
    wait_for_run_state(&storage, started.id, "parked").await;

    let Json(cancelled) = cancel_run(
        State(state.clone()),
        crate::config_change::RouteCaller::default(),
        Path(started.id),
    )
    .await
    .expect("cancel the waiting run");
    assert_eq!(cancelled.state, WorkflowRunState::Cancelled);

    let Json(detail) = get_run(State(state.clone()), Path(started.id))
        .await
        .expect("run detail");
    assert!(matches!(detail.run.state, WorkflowRunState::Cancelled));
    let hold = &detail.holds[0];
    assert!(
        matches!(hold.state, WorkflowRunHoldState::Closed),
        "cancellation ends the wait without inventing a verdict"
    );
    assert!(hold.verdict.is_none());
    assert_eq!(detail.hold_metrics.holds_open, 0);
    assert!(
        storage
            .list_open_workflow_run_holds(topic.id)
            .await
            .expect("list actionable holds")
            .is_empty(),
        "cancelled runs leave no decision in the answering queue"
    );

    let (_session, _turn_id, base, ws_tx) =
        hold_answering_context(&storage, &state, topic.id, "decider").await;
    let context = crate::tool_executor::GatewayToolContext::new(
        &base,
        ws_tx,
        Arc::clone(&storage) as Arc<dyn Storage>,
    )
    .with_app_state(Some(state.clone()));
    let refused = crate::tool::Tool::execute(
        &crate::tool::hold::WorkflowHoldTool,
        serde_json::json!({"action": "answer", "hold_id": hold.id, "verdict": "ship"}),
        &context,
    )
    .await
    .expect_err("a cancelled run's hold cannot be answered");
    assert!(
        refused.to_string().contains("cancelled"),
        "the tool says why: {refused}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_answered_hold_reaches_its_script_after_a_crash_before_the_resume() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(crate::test_support::MockProvider::new(vec![])),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let (started, hold_id) = parked_on_a_hold(&state, topic.id, &storage).await;

    // The answerer dies with the verdict recorded and the relaunch it
    // would have issued never issued — the crash a wake pass must
    // recover from on its own.
    let pause = workflow_pause_test_hook::install(PAUSE_AFTER_HOLD_SETTLEMENT, hold_id);
    let answering = tokio::spawn({
        let state = state.clone();
        async move { answer_open_hold(&state, hold_id).await }
    });
    pause
        .entered
        .acquire()
        .await
        .expect("settlement hook remains open")
        .forget();
    answering.abort();

    let owed = resume_owed_workflow_runs(&state).await;
    assert_eq!(owed, 1, "the wake pass owes the answered run its relaunch");
    let completed = wait_for_run_state(&storage, started.id, "completed").await;
    assert_eq!(
        completed.final_output,
        Some(serde_json::json!({"verdict": "ship", "by": null})),
        "an accepted verdict reaches the script even when nothing ran after it was recorded"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hold_recovered_behind_a_settled_sequential_hold_parks() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(crate::test_support::MockProvider::new(vec![])),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let source = r#"
        const first = await hold({ content: "Choose the release channel", verdicts: ["stable", "beta"] });
        const second = await hold({ content: "Choose the announcement", verdicts: ["publish", "quiet"] });
        return { first: first.verdict, second: second.verdict };
    "#;
    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source: source.into(),
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start sequentially held run");
    wait_for_run_state(&storage, started.id, "parked").await;
    wait_for_active_workflow_run_release(&state, started.id).await;
    let first_id = wait_for_open_hold(&storage, started.id).await;
    Box::pin(answer_run_hold(
        &state,
        AnswerWorkflowRunHoldRequest {
            hold_id: first_id,
            verdict: "stable".into(),
            note: None,
        },
        None,
        RunEventSource {
            surface: "operator",
            agent_id: None,
            session_id: None,
            turn_id: None,
        },
    ))
    .await
    .expect("answer the first hold");
    // The run resumes on the first verdict and parks on the second.
    wait_for_run_state(&storage, started.id, "parked").await;
    wait_for_active_workflow_run_release(&state, started.id).await;
    let second_id = storage
        .list_workflow_run_holds(started.id)
        .await
        .expect("list holds")
        .into_iter()
        .find(|hold| hold.state == "open")
        .expect("the second hold is open")
        .id;

    // The gateway dies before the second park is observed: recovery
    // finds the run interrupted with the first decision settled and the
    // second still open.
    storage
        .update_workflow_run_state(started.id, "interrupted", None, None, None)
        .await
        .expect("interrupt");
    assert_eq!(resume_owed_workflow_runs(&state).await, 1);

    // A hold raised after a settled sibling is sequential, not
    // concurrent: recovery parks it durably instead of keeping an engine
    // up to watch it.
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        wait_for_run_state(&storage, started.id, "parked"),
    )
    .await
    .expect("a recovered sequential hold parks its run");
    wait_for_active_workflow_run_release(&state, started.id).await;

    Box::pin(answer_run_hold(
        &state,
        AnswerWorkflowRunHoldRequest {
            hold_id: second_id,
            verdict: "publish".into(),
            note: None,
        },
        None,
        RunEventSource {
            surface: "operator",
            agent_id: None,
            session_id: None,
            turn_id: None,
        },
    ))
    .await
    .expect("answer the second hold");
    let completed = wait_for_run_state(&storage, started.id, "completed").await;
    assert_eq!(
        completed.final_output,
        Some(serde_json::json!({"first": "stable", "second": "publish"}))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_answer_that_loses_to_a_cancellation_launches_no_engine() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(crate::test_support::MockProvider::new(vec![])),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let (started, hold_id) = parked_on_a_hold(&state, topic.id, &storage).await;

    let pause = workflow_pause_test_hook::install(PAUSE_AFTER_HOLD_SETTLEMENT, hold_id);
    let answering = tokio::spawn({
        let state = state.clone();
        async move {
            Box::pin(answer_run_hold(
                &state,
                AnswerWorkflowRunHoldRequest {
                    hold_id,
                    verdict: "ship".into(),
                    note: None,
                },
                None,
                RunEventSource {
                    surface: "agent",
                    agent_id: None,
                    session_id: None,
                    turn_id: None,
                },
            ))
            .await
        }
    });
    pause
        .entered
        .acquire()
        .await
        .expect("settlement hook remains open")
        .forget();

    let waiting = storage
        .get_workflow_run(started.id)
        .await
        .expect("read run")
        .expect("run");
    assert!(
        waiting
            .wake_at
            .is_some_and(|wake| wake <= chrono::Utc::now()),
        "the verdict and the run's wake land together: nothing observes an answered hold on a run still sleeping"
    );

    let Json(cancelled) = cancel_run(
        State(state.clone()),
        crate::config_change::RouteCaller::default(),
        Path(started.id),
    )
    .await
    .expect("the cancellation claims the still-parked run");
    assert_eq!(cancelled.state, WorkflowRunState::Cancelled);

    pause.release.add_permits(1);
    let response = answering
        .await
        .expect("the answering call finishes")
        .expect("answer response");
    assert_eq!(
        serde_json::to_value(response).expect("response JSON")["run_state"],
        "cancelled",
        "an answer whose wake lost to cancellation must name the settled state"
    );

    assert_eq!(
        resume_owed_workflow_runs(&state).await,
        0,
        "a cancelled run is owed no relaunch"
    );
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let settled = storage
        .get_workflow_run(started.id)
        .await
        .expect("read run")
        .expect("run");
    assert_eq!(
        settled.state, "cancelled",
        "the loser leaves the winner's state alone"
    );
    assert!(
        state.active_workflow_runs.lock().await.is_empty(),
        "no engine runs for a run whose cancellation won"
    );
    assert!(
        !workflow_thread_exists(started.id),
        "the cancelled run has no engine thread"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_run_closes_a_decision_it_can_no_longer_receive() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(crate::test_support::MockProvider::new(vec![])),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    // The timer is armed before the hold is raised: an armed sibling
    // timer refuses the hold's park, so the engine stays up and the
    // script's failure reaches the open decision. Raised the other way
    // round, a host that drains the hold before the timer command is
    // queued parks the run on the decision, and the failure never comes.
    // Both calls are issued in one script tick, so their commands queue
    // in call order; the timer outlasts that tick by a wide margin.
    let source = r#"
        const failing = wait({ timerMs: 100 });
        hold({ content: "Ship the release?", verdicts: ["ship", "hold"] });
        await failing;
        throw new Error("the workflow cannot continue");
    "#;
    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source: source.into(),
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start failing run");
    let failed = wait_for_run_state(&storage, started.id, "failed").await;
    assert_eq!(failed.state, "failed");

    let Json(detail) = get_run(State(state.clone()), Path(started.id))
        .await
        .expect("run detail");
    assert!(matches!(detail.run.state, WorkflowRunState::Failed));
    assert_eq!(detail.holds.len(), 1);
    assert!(matches!(
        detail.holds[0].state,
        WorkflowRunHoldState::Closed
    ));
    assert!(detail.holds[0].verdict.is_none());
    assert_eq!(detail.hold_metrics.holds_open, 0);
    assert!(
        storage
            .list_open_workflow_run_holds(topic.id)
            .await
            .expect("list open holds")
            .is_empty(),
        "failed runs offer no unanswerable decision"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_note_given_with_a_verdict_reaches_the_script_and_the_record() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(crate::test_support::MockProvider::new(vec![])),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    // Two decisions in sequence: the first is answered with a note, the
    // second with a note of nothing but spaces, which is no note.
    let source = r#"
        const first = await hold({ content: "Ship?", verdicts: ["ship", "hold"] });
        const second = await hold({ content: "Announce?", verdicts: ["announce", "quiet"] });
        return { first: first.note, second: second.note };
    "#;
    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source: source.into(),
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start held run");
    wait_for_run_state(&storage, started.id, "parked").await;
    let operator = || RunEventSource {
        surface: "operator",
        agent_id: None,
        session_id: None,
        turn_id: None,
    };

    let first = wait_for_open_hold(&storage, started.id).await;
    let answered = Box::pin(answer_run_hold(
        &state,
        AnswerWorkflowRunHoldRequest {
            hold_id: first,
            verdict: "ship".into(),
            note: Some("  once the changelog is in  ".into()),
        },
        None,
        operator(),
    ))
    .await
    .expect("answer with a note");
    assert_eq!(
        answered.hold.note.as_deref(),
        Some("once the changelog is in"),
        "the answer shows the note as it was kept"
    );

    // The run takes the first answer and waits again on the second.
    let second = tokio::time::timeout(std::time::Duration::from_secs(20), async {
        loop {
            let open = storage
                .list_workflow_run_holds(started.id)
                .await
                .expect("holds")
                .into_iter()
                .find(|hold| hold.state == "open");
            if let Some(hold) = open {
                return hold.id;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the second hold opens");
    Box::pin(answer_run_hold(
        &state,
        AnswerWorkflowRunHoldRequest {
            hold_id: second,
            verdict: "quiet".into(),
            note: Some("   ".into()),
        },
        None,
        operator(),
    ))
    .await
    .expect("answer with an empty note");

    let completed = wait_for_run_state(&storage, started.id, "completed").await;
    assert_eq!(
        completed.final_output,
        Some(serde_json::json!({ "first": "once the changelog is in", "second": null })),
        "the script reads the note beside the verdict, and none where none was given"
    );
    let Json(detail) = get_run(State(state.clone()), Path(started.id))
        .await
        .expect("run detail");
    assert_eq!(
        detail.holds[0].note.as_deref(),
        Some("once the changelog is in")
    );
    assert_eq!(detail.holds[1].note, None);
}
