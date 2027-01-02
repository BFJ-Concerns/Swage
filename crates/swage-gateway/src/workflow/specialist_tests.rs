//! What a specialist's work comes to when its script ends, when the store
//! fails for a while and when the gateway stops in the middle of it.

use std::sync::{Arc, Mutex};

use axum::extract::State;
use futures::StreamExt;
use serde_json::{Value, json};
use swage_core::StreamChunk;
use swage_protocol::client::workflow::{
    PostWorkflowRunEventRequest, StartInlineWorkflowRunRequest, WorkflowBudget,
    board::{BoardDeliveryState, BoardPost, WorkflowBoard},
};
use swage_storage::{
    ApprovalStore, AuditStore, SqliteStorage, Storage, TopicStore, WORKFLOW_SCRIPT_RETURNED_EVENT,
    WorkflowJournalRecord, WorkflowStore,
};
use tokio::sync::watch;
use uuid::Uuid;

use super::resumption::resume_owed_workflow_runs;
use super::run_event::post_run_event;
use super::start::start_inline_run;
use super::test_support::{
    ask_specialist_for, scripted_text_output, wait_for_run_state, workflow_journey,
};
use crate::error::{Json, Path};
use crate::state::AppState;
use crate::test_support::observe_until;

/// Answers every `Job: …;` an agent is given and keeps count of them. The
/// jobs it holds get no answer until they are let go. A job that asks the
/// person first calls a tool that needs their yes.
struct Model {
    asked: Mutex<Vec<String>>,
    held: watch::Sender<Vec<&'static str>>,
}

impl Model {
    fn holding(held: &[&'static str]) -> Arc<Self> {
        Arc::new(Self {
            asked: Mutex::default(),
            held: watch::Sender::new(held.to_vec()),
        })
    }

    fn let_go(&self) {
        self.held.send_replace(Vec::new());
    }

    /// The jobs the model was really asked to do, in alphabetical order.
    fn asked(&self) -> Vec<String> {
        let mut asked = self.asked.lock().unwrap().clone();
        asked.sort();
        asked
    }

    async fn is_asked(&self, jobs: &[&str]) {
        let all = observe_until(async || (self.asked() == jobs).then_some(())).await;
        assert!(all.is_some(), "asked {:?}, not {jobs:?}", self.asked());
    }
}

#[async_trait::async_trait]
impl swage_provider::LlmProvider for Model {
    fn model_id(&self) -> &str {
        "counted-jobs-model"
    }

    async fn complete(
        &self,
        _: swage_core::CompletionRequest,
    ) -> Result<swage_core::CompletionResponse, swage_core::ProviderError> {
        unimplemented!("workflow agents stream")
    }

    async fn complete_with_tools(
        &self,
        _: swage_core::ToolCompletionRequest,
    ) -> Result<swage_core::ToolCompletionResponse, swage_core::ProviderError> {
        unimplemented!("workflow agents stream")
    }

    fn stream(
        &self,
        request: swage_core::CompletionRequest,
    ) -> std::pin::Pin<Box<dyn futures::Stream<Item = StreamChunk> + Send>> {
        let text: String = request
            .messages
            .iter()
            .map(swage_core::ChatMessage::text_content)
            .collect();
        let (_, job) = text.rsplit_once("Job: ").expect("a job");
        let job = job.split(';').next().unwrap().to_owned();
        let first = {
            let mut asked = self.asked.lock().unwrap();
            asked.push(job.clone());
            asked.iter().filter(|known| **known == job).count() == 1
        };
        let chunks = if job == "ask the person" && first {
            vec![
                StreamChunk::ToolUse {
                    call_id: "needs-a-yes".into(),
                    name: "echo".into(),
                    arguments: json!({"text": "May I?"}),
                },
                StreamChunk::Done {
                    finish_reason: None,
                },
            ]
        } else {
            scripted_text_output(&format!("{job}: done"))
        };
        let mut held = self.held.subscribe();
        Box::pin(
            futures::stream::once(async move {
                let _ = held.wait_for(|held| !held.contains(&job.as_str())).await;
                futures::stream::iter(chunks)
            })
            .flatten(),
        )
    }
}

fn gateway_on(storage: &Arc<SqliteStorage>, model: &Arc<Model>) -> AppState {
    AppState::for_test(
        Arc::clone(storage) as Arc<dyn Storage>,
        Arc::clone(storage) as Arc<dyn TopicStore>,
        Arc::clone(model) as Arc<dyn swage_provider::LlmProvider>,
        crate::fixtures::sandboxed_config_with_approvals(vec![
            swage_config::model::RequireApprovalEntry::Simple("echo".into()),
        ]),
        crate::tool::ToolDispatcher::allow_all(vec![
            Arc::new(crate::test_support::echo_tool()) as Arc<dyn crate::tool::Tool>
        ]),
        None,
    )
}

async fn begin(state: &AppState, source: &str, together: Option<u32>) -> Uuid {
    let topic = state.topic_store.general_scope().await.unwrap();
    let Json(run) = start_inline_run(
        State(state.clone()),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source: source.into(),
            args: Value::Null,
            budget: Some(WorkflowBudget {
                max_concurrent_agent_calls: together,
                ..Default::default()
            }),
        }),
    )
    .await
    .unwrap();
    run.id
}

/// The event each of these scripts waits for before it goes on to its end.
async fn go_on(state: &AppState, run: Uuid) {
    post_run_event(
        State(state.clone()),
        crate::config_change::RouteCaller::default(),
        Path(run),
        Json(PostWorkflowRunEventRequest {
            kind: "operator.decision".into(),
            payload: Value::Null,
        }),
    )
    .await
    .unwrap();
}

async fn child_script(storage: &SqliteStorage, name: &str, source: &str) {
    let topic_id = storage.general_scope().await.unwrap().id;
    storage
        .create_workflow_script(swage_storage::NewWorkflowScript {
            topic_id,
            name: name.into(),
            description: String::new(),
            source: source.into(),
            delivery_grant: None,
            captured_sources_grant: false,
            authoring_session_id: None,
            limits_handed_on: None,
            held_by: None,
        })
        .await
        .unwrap();
}

async fn child_of(storage: &SqliteStorage, run: Uuid) -> swage_storage::WorkflowRunRecord {
    let topic = storage.general_scope().await.unwrap().id;
    observe_until(async || {
        let runs = storage.list_workflow_runs(topic).await.unwrap();
        runs.into_iter()
            .find(|child| child.parent_run_id == Some(run))
    })
    .await
    .expect("the child started")
}

async fn until_noted(storage: &SqliteStorage, run: Uuid, kind: &str, times: usize) {
    observe_until(async || {
        let events = storage
            .list_audit_events_filtered(swage_storage::AuditEventFilter {
                entity_kind: Some("workflow_run".into()),
                entity_id: Some(run.to_string()),
                event_kind: Some(kind.into()),
                limit: 100,
                ..Default::default()
            })
            .await
            .unwrap();
        (events.len() >= times).then_some(())
    })
    .await
    .unwrap_or_else(|| panic!("no {kind} on record"));
}

/// The store as it would be left if the gateway were killed now.
async fn killed_now(
    storage: &SqliteStorage,
    root: &tempfile::TempDir,
    name: &str,
) -> Arc<SqliteStorage> {
    let path = root.path().join(format!("{name}.db"));
    let copy = path.to_str().unwrap().to_owned();
    storage
        .with_conn(move |conn| conn.execute("VACUUM INTO ?1", [copy]))
        .await
        .unwrap();
    Arc::new(SqliteStorage::open(&path).unwrap())
}

/// Start the next gateway on what a killed one left.
async fn next_start(storage: &Arc<SqliteStorage>, model: &Arc<Model>) -> AppState {
    storage
        .record_gateway_interruption(chrono::Utc::now())
        .await
        .unwrap();
    let state = gateway_on(storage, model);
    resume_owed_workflow_runs(&state).await;
    state
}

/// Have the store refuse each write described, by its moment and its row,
/// until [`recover`]. A copy of the store takes them all again.
async fn refuse(storage: &SqliteStorage, writes: &[(&str, &str)]) {
    let sql: String = writes
        .iter()
        .enumerate()
        .map(|(index, (moment, when))| {
            format!(
                "CREATE TEMP TRIGGER refusal_{index} BEFORE {moment} WHEN {when}
                 BEGIN SELECT RAISE(FAIL, 'the disk is full'); END;"
            )
        })
        .collect();
    storage
        .with_conn(move |conn| conn.execute_batch(&sql))
        .await
        .unwrap();
}

async fn recover(storage: &SqliteStorage) {
    storage
        .with_conn(|conn| conn.execute_batch("DROP TRIGGER refusal_0"))
        .await
        .unwrap();
}

/// What the specialist posted in reply to `request`.
fn replies(board: &WorkflowBoard, request: Uuid) -> Vec<&BoardPost> {
    board
        .posts
        .iter()
        .filter(|post| post.post.reply_to == Some(request))
        .collect()
}

/// A script returns while an ordinary agent is at work, a specialist's agent
/// and child are too, and a second request waits for a place. The gateway is
/// killed there. At the next start the ordinary agent is the only one asked
/// again: its work is finished, and the script's own output stands.
#[tokio::test(flavor = "multi_thread")]
async fn a_restart_after_the_script_returned_finishes_only_the_scripts_own_work() {
    workflow_journey(async {
        let root = tempfile::tempdir().unwrap();
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let topic = storage.general_scope().await.unwrap();
        let _skills = crate::skill::TestSkillRootGuard::empty(topic.id);
        child_script(
            &storage,
            "sources",
            r#"return await agent("Job: read the sources;");"#,
        )
        .await;
        let model = Model::holding(&["bind the issue", "look it up", "read the sources"]);
        let state = gateway_on(&storage, &model);
        let run = begin(
            &state,
            r#"
            await openBoard({workers: [], specialists: [{
                address: "research", responsibility: "Research",
                run: async ({task}) => {
                    if (task === "Later") return {summary: await agent("Job: look again;")};
                    const work = [agent("Job: look it up;"), workflow("sources")];
                    return {summary: (await Promise.all(work)).join()};
                }
            }]});
            agent("Job: bind the issue;").then((bound) => log(bound));
            await awaitEvent({kinds: ["operator.decision"]});
            // A script with much to do before it returns leaves a next start
            // that much longer in which to send the specialist's work again.
            let turns = 0;
            for (let step = 0; step < 500_000_000; step += 1) turns = (turns * 31 + step) | 0;
            return turns === 0.5 ? "never" : "finished";
            "#,
            Some(2),
        )
        .await;
        model.is_asked(&["bind the issue"]).await;
        let begun = ask_specialist_for(&state, run, "First").await;
        let under_way = ["bind the issue", "look it up", "read the sources"];
        model.is_asked(&under_way).await;
        let queued = ask_specialist_for(&state, run, "Later").await;
        observe_until(async || {
            let journal = storage.list_workflow_journal(run).await.unwrap();
            let steps = journal
                .iter()
                .filter(|entry| entry.kind == "board" && entry.status == "completed");
            (steps.count() == 3).then_some(())
        })
        .await
        .expect("the second request is taken up");
        go_on(&state, run).await;
        until_noted(&storage, run, WORKFLOW_SCRIPT_RETURNED_EVENT, 1).await;
        let left = killed_now(&storage, &root, "returned").await;
        state.workflow_shutdown.cancel();
        assert_eq!(model.asked(), under_way);

        let _skills = crate::skill::TestSkillRootGuard::empty(topic.id);
        let after = Model::holding(&[]);
        let _state = next_start(&left, &after).await;
        let ended = wait_for_run_state(&left, run, "completed").await;
        assert_eq!(ended.final_output, Some(json!("finished")));
        let child = child_of(&left, run).await;
        wait_for_run_state(&left, child.id, "cancelled").await;
        assert_eq!(after.asked(), ["bind the issue"]);
        let board = left.board_snapshot(run).await.unwrap();
        for request in [begun, queued] {
            assert!(replies(&board, request).is_empty());
            let asked = board.deliveries.iter().find(|d| d.post_id == request);
            assert!(matches!(
                asked.unwrap().delivery,
                BoardDeliveryState::Missed { .. }
            ));
        }
    })
    .await;
}

/// The person is not left with a question whose answer nobody waits for: it
/// goes as the script returns, though an ordinary agent keeps the run going.
#[tokio::test(flavor = "multi_thread")]
async fn a_specialists_permission_question_goes_as_the_script_returns() {
    workflow_journey(async {
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let model = Model::holding(&["bind the issue"]);
        let state = gateway_on(&storage, &model);
        let run = begin(
            &state,
            r#"
            await openBoard({workers: [], specialists: [{
                address: "research", responsibility: "Research",
                run: async () => ({summary: await agent("Job: ask the person;", {agent: "gateway"})})
            }]});
            agent("Job: bind the issue;");
            await awaitEvent({kinds: ["operator.decision"]});
            return "finished";
            "#,
            None,
        )
        .await;
        model.is_asked(&["bind the issue"]).await;
        ask_specialist_for(&state, run, "First").await;
        observe_until(async || {
            (storage.list_all_pending().await.unwrap().len() == 1).then_some(())
        })
        .await
        .expect("the specialist's agent asks the person");
        go_on(&state, run).await;
        observe_until(async || {
            storage
                .list_all_pending()
                .await
                .unwrap()
                .is_empty()
                .then_some(())
        })
        .await
        .expect("the question is withdrawn");
        let still = storage.get_workflow_run(run).await.unwrap().unwrap();
        assert_eq!(still.state, "running", "the ordinary agent is at work");
        model.let_go();
        wait_for_run_state(&storage, run, "completed").await;
    })
    .await;
}

/// A turn that went on from an answer to a specialist's child, as from a
/// login it had asked for, is part of that child's work and stops with it.
#[tokio::test(flavor = "multi_thread")]
async fn a_turn_that_went_on_from_a_specialists_child_stops_with_it() {
    use crate::resumption::tests::{ask_in, hold, opened_as, taken, turn_in};
    use swage_storage::{SessionOrigin, TurnState};
    use tokio_util::sync::CancellationToken;
    workflow_journey(async {
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let topic = storage.general_scope().await.unwrap();
        let _skills = crate::skill::TestSkillRootGuard::empty(topic.id);
        child_script(
            &storage,
            "sources",
            r#"return await agent("Job: read the sources;");"#,
        )
        .await;
        let model = Model::holding(&["read the sources"]);
        let state = gateway_on(&storage, &model);
        let beside = swage_storage::SessionStore::create_session(
            storage.as_ref(),
            swage_storage::fixtures::new_session(topic.id),
        )
        .await
        .unwrap()
        .id;
        let conversation = opened_as(&state, beside, SessionOrigin::Direct).await;
        turn_in(&state, conversation, None).await;
        let source = r#"
            await openBoard({workers: [], specialists: [{
                address: "research", responsibility: "Research",
                run: async () => ({summary: await workflow("sources")})
            }]});
            await awaitEvent({kinds: ["operator.decision"]});
            return "finished";
        "#;
        let run = storage
            .create_workflow_run(swage_storage::NewWorkflowRun {
                source: Some(source.into()),
                source_hash: super::start::source_hash(source),
                dispatching_session_id: Some(conversation),
                ..swage_storage::fixtures::new_workflow_run(topic.id)
            })
            .await
            .unwrap();
        super::engine_supervision::launch_existing_run(
            state.clone(),
            run.clone(),
            source.into(),
            None,
        )
        .await
        .unwrap();
        wait_for_run_state(&storage, run.id, "parked").await;
        ask_specialist_for(&state, run.id, "First").await;
        model.is_asked(&["read the sources"]).await;
        let child = child_of(&storage, run.id).await;

        // A worker of the child asked for a login. The answer went to the
        // conversation behind the run, whose next turn goes on from it.
        let origin = SessionOrigin::WorkflowWorker { run_id: child.id };
        let worker = opened_as(&state, conversation, origin).await;
        let asked = turn_in(&state, worker, None).await.id;
        let login = ask_in(&state, worker, asked).await;
        hold(&state, conversation).await;
        crate::login::request::decline(&state, login).await.unwrap();
        let went_on = taken(&state, conversation).await.turn.id;
        state.vacate_session(conversation).await;
        let owned = state.turn_ownership.session(conversation);
        let token = CancellationToken::new();
        let running = owned.claim().await.unwrap().start(went_on, token.clone());

        go_on(&state, run.id).await;
        wait_for_run_state(&storage, child.id, "cancelled").await;
        tokio::time::timeout(crate::test_support::HANG_BOUND, token.cancelled())
            .await
            .expect("the turn that went on is stopped");
        running.release(TurnState::Cancelled).await;
        wait_for_run_state(&storage, run.id, "completed").await;
    })
    .await;
}

/// At a limit the reason is written before the run's child workflows stop,
/// and a store that will not take it lets no more work begin meanwhile.
#[tokio::test(flavor = "multi_thread")]
async fn nothing_starts_at_a_limit_while_its_reason_cannot_be_written() {
    workflow_journey(async {
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let topic = storage.general_scope().await.unwrap();
        let _skills = crate::skill::TestSkillRootGuard::empty(topic.id);
        child_script(
            &storage,
            "sources",
            "return await wait({ timerMs: 120_000 });",
        )
        .await;
        let model = Model::holding(&["bind the issue"]);
        let state = gateway_on(&storage, &model);
        let bytes = swage_workflow::EngineLimits::default().memory_bytes + 1;
        let run = begin(
            &state,
            &format!(
                r#"
                agent("Job: bind the issue;");
                agent("Job: wait for a place;");
                workflow("sources");
                await awaitEvent({{kinds: ["operator.decision"]}});
                return new Uint8Array({bytes}).length;
                "#
            ),
            Some(1),
        )
        .await;
        model.is_asked(&["bind the issue"]).await;
        let child = child_of(&storage, run).await;
        wait_for_run_state(&storage, child.id, "parked").await;
        let reason = ("INSERT ON audit_events", "NEW.event_kind='ending_reached'");
        refuse(&storage, &[reason]).await;
        go_on(&state, run).await;
        observe_until(async || {
            let active = state.active_workflow_runs.lock().await;
            active
                .get(&run)
                .is_some_and(|generation| generation.dispatch_closed())
                .then_some(())
        })
        .await
        .expect("the limit is reached");
        model.let_go();
        // Long enough for the place to be given up and the reason tried
        // several times.
        tokio::time::sleep(std::time::Duration::from_millis(700)).await;
        assert_eq!(model.asked(), ["bind the issue"]);
        let waiting = storage.get_workflow_run(child.id).await.unwrap().unwrap();
        assert_eq!(waiting.state, "parked", "stopped before the reason is kept");

        recover(&storage).await;
        wait_for_run_state(&storage, child.id, "cancelled").await;
        let ended = observe_until(async || {
            let run = storage.get_workflow_run(run).await.unwrap().unwrap();
            (run.state != "running").then_some(run)
        })
        .await
        .expect("the run ends");
        assert_eq!(ended.state, "failed");
        assert_eq!(model.asked(), ["bind the issue"]);
    })
    .await;
}

const ONE_SPECIALIST: &str = r#"
    await openBoard({workers: [], specialists: [{
        address: "research", responsibility: "Research",
        run: async () => ({summary: await agent("Job: look it up;")})
    }]});
    await awaitEvent({kinds: ["operator.decision"]});
    try {
        await specialistsFinished();
    } catch (error) {
        return `${error.name}: ${error.message}`;
    }
    return "everybody has a reply";
"#;

/// Each step between a request and its reply, with the store refusing to
/// begin the record of it, or to keep what came of it.
fn steps() -> impl Iterator<Item = (&'static str, &'static str, String)> {
    ["take_request", "settle_request", "outstanding_requests"]
        .into_iter()
        .flat_map(|step| {
            let of = |row: &str| {
                format!(
                    "{row}.kind='board' AND json_extract({row}.request_json,'$.action')='{step}'"
                )
            };
            [
                (step, "INSERT ON workflow_journal", of("NEW")),
                (
                    step,
                    "UPDATE OF status ON workflow_journal",
                    format!("NEW.status='completed' AND {}", of("OLD")),
                ),
            ]
        })
}

/// A store that fails at any step of a request loses nobody their reply.
/// Once it works again the reply is posted, once, for work done once, and a
/// gateway killed in the middle leaves the next one to do the same.
#[tokio::test(flavor = "multi_thread")]
async fn a_request_gets_one_reply_though_the_store_fails_at_any_step() {
    workflow_journey(async {
        let root = tempfile::tempdir().unwrap();
        for (index, (step, moment, when)) in steps().enumerate() {
            let storage = Arc::new(SqliteStorage::in_memory().unwrap());
            let model = Model::holding(&[]);
            let state = gateway_on(&storage, &model);
            let run = begin(&state, ONE_SPECIALIST, None).await;
            wait_for_run_state(&storage, run, "parked").await;
            refuse(&storage, &[(moment, &when)]).await;
            let request = ask_specialist_for(&state, run, "First").await;
            if step == "outstanding_requests" {
                observe_until(async || {
                    let board = storage.board_snapshot(run).await.unwrap();
                    (replies(&board, request).len() == 1).then_some(())
                })
                .await
                .expect("the reply is posted before anybody waits for it");
                go_on(&state, run).await;
            }
            until_noted(&storage, run, "specialist_step_refused", 2).await;
            let left = killed_now(&storage, &root, &format!("step-{index}")).await;
            let asked_before = model.asked().len();

            recover(&storage).await;
            let after = Model::holding(&[]);
            let next = next_start(&left, &after).await;
            for (state, store) in [(&state, &storage), (&next, &left)] {
                if step != "outstanding_requests" {
                    go_on(state, run).await;
                }
                let ended = wait_for_run_state(store, run, "completed").await;
                let output = ended.final_output.unwrap();
                assert_eq!(output, json!("everybody has a reply"), "{step}, {moment}");
                let board = store.board_snapshot(run).await.unwrap();
                let posted = replies(&board, request);
                assert_eq!(posted.len(), 1, "{step}, {moment}");
                assert_eq!(posted[0].post.body, "look it up: done");
            }
            assert_eq!(model.asked().len(), 1, "{step}, {moment}");
            assert_eq!(asked_before + after.asked().len(), 1, "{step}, {moment}");
        }
    })
    .await;
}

/// Where the store takes everything but one step, the reply is not coming.
/// The script is told so, whichever step it was.
#[tokio::test(flavor = "multi_thread")]
async fn a_script_hears_of_a_reply_the_store_will_never_take() {
    workflow_journey(async {
        let one = |(_, moment, when): (&'static str, &'static str, String)| async move {
            let storage = Arc::new(SqliteStorage::in_memory().unwrap());
            let model = Model::holding(&[]);
            let state = gateway_on(&storage, &model);
            let run = begin(&state, ONE_SPECIALIST, None).await;
            wait_for_run_state(&storage, run, "parked").await;
            refuse(&storage, &[(moment, &when)]).await;
            let request = ask_specialist_for(&state, run, "First").await;
            go_on(&state, run).await;
            let ended = wait_for_run_state(&storage, run, "completed").await;
            let told = ended.final_output.unwrap();
            let told = told.as_str().unwrap();
            assert!(
                told.contains("Error: ") && told.contains("the disk is full"),
                "{when}: {told}"
            );
            let board = storage.board_snapshot(run).await.unwrap();
            let posted = replies(&board, request);
            assert!(posted.len() < 2, "{when}");
        };
        futures::future::join_all(steps().map(one)).await;
    })
    .await;
}

/// The board says work on a request has begun before there is an agent's call
/// or a child run to show for it. A gateway killed between the two leaves one
/// answer to come.
#[tokio::test(flavor = "multi_thread")]
async fn work_that_had_only_been_announced_is_done_once_after_a_restart() {
    workflow_journey(async {
        let root = tempfile::tempdir().unwrap();
        for (kind, work, refused) in [
            (
                "agent",
                r#"agent("Job: look it up;")"#,
                ("INSERT ON workflow_journal", "NEW.kind='agent_call'"),
            ),
            (
                "child",
                r#"workflow("sources")"#,
                ("INSERT ON workflow_runs", "NEW.parent_run_id IS NOT NULL"),
            ),
        ] {
            let storage = Arc::new(SqliteStorage::in_memory().unwrap());
            let topic = storage.general_scope().await.unwrap();
            let _skills = crate::skill::TestSkillRootGuard::empty(topic.id);
            child_script(
                &storage,
                "sources",
                r#"return await agent("Job: look it up;");"#,
            )
            .await;
            let model = Model::holding(&[]);
            let state = gateway_on(&storage, &model);
            let source = ONE_SPECIALIST.replace(r#"agent("Job: look it up;")"#, work);
            let run = begin(&state, &source, None).await;
            wait_for_run_state(&storage, run, "parked").await;
            // No reply may say that the work failed before the copy is made.
            let reply = (
                "INSERT ON workflow_journal",
                "json_extract(NEW.request_json,'$.action')='settle_request'",
            );
            refuse(&storage, &[refused, reply]).await;
            let request = ask_specialist_for(&state, run, "First").await;
            until_noted(&storage, run, "specialist_step_refused", 1).await;
            let board = storage.board_snapshot(run).await.unwrap();
            let asked = board.deliveries.iter().find(|d| d.post_id == request);
            assert!(
                matches!(asked.unwrap().delivery, BoardDeliveryState::Working { .. }),
                "{kind}"
            );
            let left = killed_now(&storage, &root, kind).await;
            state.workflow_shutdown.cancel();
            assert!(model.asked().is_empty(), "{kind}");

            let after = Model::holding(&[]);
            let next = next_start(&left, &after).await;
            go_on(&next, run).await;
            let ended = wait_for_run_state(&left, run, "completed").await;
            assert_eq!(ended.final_output, Some(json!("everybody has a reply")));
            let board = left.board_snapshot(run).await.unwrap();
            let posted = replies(&board, request);
            assert_eq!(posted.len(), 1, "{kind}");
            assert_eq!(posted[0].post.body, "look it up: done", "{kind}");
            assert_eq!(after.asked(), ["look it up"], "{kind}");
        }
    })
    .await;
}

/// A reply names the turn that gave it, among several of one session, and
/// names none where the script's own words or a later turn came between.
#[tokio::test(flavor = "multi_thread")]
async fn a_reply_names_the_turn_it_came_from_or_none() {
    workflow_journey(async {
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        crate::test_support::register_test_agent(storage.as_ref(), "editor").await;
        let model = Model::holding(&[]);
        let state = gateway_on(&storage, &model);
        let run = begin(
            &state,
            r#"
            const writer = await session({agent: "editor", label: "writer"});
            await openBoard({workers: [], specialists: [{
                address: "research", responsibility: "Research",
                run: async ({task}) => {
                    if (task === "Reckon it") return {summary: "Four", session: writer.session};
                    const summary = await send(writer, `Job: ${task};`);
                    const session = writer.session;
                    if (task === "first") return {summary, session};
                    await send(writer, `Job: tidy up after ${task};`);
                    return {summary, session: task === "second" ? session : {...session}};
                }
            }]});
            await awaitEvent({kinds: ["operator.decision"]});
            return "finished";
            "#,
            None,
        )
        .await;
        wait_for_run_state(&storage, run, "parked").await;
        for (task, named) in [
            ("first", Some("Job: first;")),
            ("second", Some("Job: second;")),
            ("third", None),
            ("Reckon it", None),
        ] {
            let request = ask_specialist_for(&state, run, task).await;
            let reply = observe_until(async || {
                let board = storage.board_snapshot(run).await.unwrap();
                replies(&board, request)
                    .first()
                    .map(|reply| (*reply).clone())
            })
            .await
            .expect("a reply");
            let journal = storage.list_workflow_journal(run).await.unwrap();
            let turn = named.map(|prompt| turn_given(&journal, prompt));
            assert_eq!(reply.source.turn_id, turn, "{task}");
            assert_eq!(reply.source.agent_id.as_deref(), Some("editor"), "{task}");
        }
        go_on(&state, run).await;
        wait_for_run_state(&storage, run, "completed").await;
    })
    .await;
}

fn turn_given(journal: &[WorkflowJournalRecord], prompt: &str) -> Uuid {
    let call = journal
        .iter()
        .find(|entry| entry.kind == "agent_call" && entry.request.to_string().contains(prompt))
        .expect("the call");
    let turn = &call.result.as_ref().unwrap()["turn_id"];
    turn.as_str().unwrap().parse().unwrap()
}

/// A `gate()` refused for saying nothing to wait for is heard, when the run
/// is taken up again, before what the script first heard after it.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_gate_keeps_its_place_when_the_run_is_taken_up_again() {
    workflow_journey(async {
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let model = Model::holding(&[]);
        let state = gateway_on(&storage, &model);
        let run = begin(
            &state,
            r#"
            const heard = [];
            await Promise.all([
                agent("Job: bind the issue;").then(() => heard.push("agent")),
                gate({criteria: " "}).catch(() => heard.push("gate"))
            ]);
            log(heard.join());
            await awaitEvent({kinds: ["operator.decision"]});
            return heard;
            "#,
            None,
        )
        .await;
        wait_for_run_state(&storage, run, "parked").await;
        go_on(&state, run).await;
        let ended = wait_for_run_state(&storage, run, "completed").await;
        assert_eq!(ended.final_output, Some(json!(["gate", "agent"])));
        assert_eq!(model.asked(), ["bind the issue"]);
    })
    .await;
}
