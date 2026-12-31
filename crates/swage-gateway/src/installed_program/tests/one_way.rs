//! A helper's answer has one way to its agent at a time: what an open call
//! waits for, or a message while the program works.

use super::steering::*;
use super::*;
use crate::test_support::{SendsAHelper, attach_end_hook, register_test_agent};
use crate::turn::steering::HelperResults;
use swage_storage::{AgentMessageStore, MessageStore, SqliteStorage};

/// Where a program calls the session's tools.
#[derive(Clone)]
pub(super) struct Tools {
    url: String,
    authorization: String,
}

impl Tools {
    pub(super) fn of_claude(stage: &Stage) -> Self {
        let config: Value = serde_json::from_str(&stage.argument_file("--mcp-config")).unwrap();
        let server = &config["mcpServers"]["session"];
        Self {
            url: server["url"].as_str().unwrap().into(),
            authorization: server["headers"]["Authorization"].as_str().unwrap().into(),
        }
    }

    fn of_antigravity(opening: &Value) -> Self {
        let server = &opening["mcpServers"][0];
        Self {
            url: server["url"].as_str().unwrap().into(),
            authorization: server["headers"][0]["value"].as_str().unwrap().into(),
        }
    }

    /// What the program's model is told by its call of `tool`.
    async fn call(&self, tool: &str, arguments: Value) -> String {
        let call = json!({"name": tool, "arguments": arguments});
        let told = over_the_link(&self.url, &self.authorization, "tools/call", call).await;
        assert_eq!(told["isError"], false, "{told}");
        told["content"][0]["text"].as_str().unwrap().into()
    }

    pub(super) async fn wait(&self) -> String {
        self.call("delegate_wait", json!({})).await
    }

    /// Sends the helper off, for its answer or to work beside the program.
    async fn send_a_helper(&self, completion_mode: &str) -> String {
        let arguments = json!({
            "target_agent": "agent-b", "task": SendsAHelper::TASK, "child": "gauge",
            "completion_mode": completion_mode,
        });
        self.call("delegate", arguments).await
    }
}

/// The wait gave no answer, and said that the helper's comes as a message.
#[track_caller]
pub(super) fn assert_comes_as_a_message(told: &str, found: &str) {
    assert!(!told.contains(found), "it is given twice: {told}");
    assert!(told.contains("gauge"), "it is not said to come: {told}");
    assert!(!told.contains("not_found"), "{told}");
}

/// A turn of `program` with the tools that send helpers off, whose one helper
/// Swage runs itself. Its end hooks take a while over the helper's ending.
async fn sends_a_helper(
    program: Program,
) -> (Session<SqliteStorage>, SendsAHelper, tempfile::TempDir) {
    let (mut session, _inbox) = conversation(program).await;
    register_test_agent(session.storage.as_ref(), "agent-b").await;
    let model = SendsAHelper::default();
    session.state = AppState::for_test(
        session.storage.clone(),
        session.storage.clone(),
        Arc::new(model.clone()),
        crate::fixtures::unsandboxed_config_with_approvals(Vec::new()),
        ToolDispatcher::allow_all(Vec::<Arc<dyn Tool>>::new()),
        None,
    );
    let folder = tempfile::tempdir().unwrap();
    let script = format!(
        r#"swage.provide.hook("turn_end", (event) => {{
            while (event.sessionId !== "{}") {{}}
        }});"#,
        session.session_id
    );
    attach_end_hook(&session.state, folder.path(), &script).await;
    session.inputs = Some(HelperResults::for_turn(
        &session.state,
        &swage_config::ResolvedConfig::default(),
        "gateway".into(),
        Default::default(),
        None,
    ));
    session.sends_helpers = true;
    (session, model, folder)
}

/// How often the conversation keeps what the helper found as a message, with
/// nothing left to be given again.
async fn kept(session: &Session<SqliteStorage>) -> usize {
    let waiting = session.storage.list_waiting_helper_results().await.unwrap();
    assert!(waiting.is_empty(), "{waiting:?}");
    session
        .storage
        .list_messages_by_thread(session.thread_id)
        .await
        .unwrap()
        .iter()
        .filter(|message| message.content.contains(SendsAHelper::FOUND))
        .count()
}

/// The answer that a call waits for is that call's alone, though the helper's
/// result is written well before the call returns.
#[tokio::test(flavor = "multi_thread")]
async fn a_program_is_given_what_its_call_waits_for_by_that_call_alone() {
    let (session, model, _folder) = sends_a_helper(Program::ClaudeCode).await;
    model.helper_may_finish.notify_one();
    let ran = session
        .run(
            opening(),
            "Look",
            [part(move |mut stage| async move {
                let first = start_claude(&mut stage).await;
                stage.say(requesting(&[&first])).await;
                let told = Tools::of_claude(&stage).send_a_helper("wait").await;
                assert!(told.contains(SendsAHelper::FOUND), "{told}");
                claude_says(&mut stage, "read-it", "It fits").await;
                stage.say(claude_done()).await;
                assert_eq!(stage.hear().await, None, "it is given twice");
            })],
        )
        .await;
    assert_eq!(ran.reply(), "It fits");
    assert_eq!(kept(&session).await, 0);

    let (session, model, _folder) = sends_a_helper(Program::Antigravity).await;
    model.helper_may_finish.notify_one();
    let ran = session
        .run(
            opening(),
            "Look",
            [part(move |mut stage| async move {
                let (prompt, opening) = antigravity_opens(&mut stage).await;
                let told = Tools::of_antigravity(&opening).send_a_helper("wait").await;
                assert!(told.contains(SendsAHelper::FOUND), "{told}");
                antigravity_ends(&mut stage, &prompt, "It fits").await;
                assert_eq!(stage.hear().await, None, "it is given twice");
            })],
        )
        .await;
    assert_eq!(ran.reply(), "It fits");
    assert_eq!(kept(&session).await, 0);
}

/// A call that the program takes back before it has answered gives nothing,
/// so what its helper found comes as a message instead.
#[tokio::test(flavor = "multi_thread")]
async fn an_answer_whose_call_is_taken_back_comes_as_a_message() {
    let (session, model, _folder) = sends_a_helper(Program::ClaudeCode).await;
    model.helper_may_finish.notify_one();
    let storage = session.storage.clone();
    let ran = session
        .run(
            opening(),
            "Look",
            [part(move |mut stage| async move {
                let first = start_claude(&mut stage).await;
                stage.say(requesting(&[&first])).await;
                let tools = Tools::of_claude(&stage);
                let call = tokio::spawn(async move { tools.send_a_helper("wait").await });
                while storage
                    .list_waiting_helper_results()
                    .await
                    .unwrap()
                    .is_empty()
                {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                call.abort();
                assert!(call.await.unwrap_err().is_cancelled());
                let result = stage.hear().await.unwrap();
                assert_framed(&result["message"]["content"], SendsAHelper::FOUND);
                stage.say(requesting(&[&first, &result["uuid"]])).await;
                claude_says(&mut stage, "read-it", "It fits").await;
                stage.say(claude_done()).await;
                assert_eq!(stage.hear().await, None);
            })],
        )
        .await;
    assert_eq!(ran.reply(), "It fits");
    assert_eq!(kept(&session).await, 1);
}

/// A helper that ends while the program waits for it is answered for by the
/// wait, and by nothing else.
#[tokio::test(flavor = "multi_thread")]
async fn a_wait_that_came_before_the_answer_gives_it() {
    let (session, model, _folder) = sends_a_helper(Program::ClaudeCode).await;
    let state = session.state.clone();
    let ran = session
        .run(
            opening(),
            "Look",
            [part(move |mut stage| async move {
                let first = start_claude(&mut stage).await;
                stage.say(requesting(&[&first])).await;
                let tools = Tools::of_claude(&stage);
                tools.send_a_helper("detach").await;
                let finishes = async {
                    while !state.active_helpers.is_waited_for() {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    model.helper_may_finish.notify_one();
                };
                let (told, ()) = tokio::join!(tools.wait(), finishes);
                assert!(told.contains(SendsAHelper::FOUND), "{told}");
                claude_says(&mut stage, "read-it", "It fits").await;
                stage.say(claude_done()).await;
                assert_eq!(stage.hear().await, None, "it is given twice");
            })],
        )
        .await;
    assert_eq!(ran.reply(), "It fits");
    assert_eq!(kept(&session).await, 0);
}

/// Claude Code has been written the result, and has yet to say which request
/// read it, when it waits for the helper.
#[tokio::test(flavor = "multi_thread")]
async fn a_wait_does_not_repeat_what_claude_has_been_sent() {
    let (mut session, helper) = with_helper(Program::ClaudeCode, false).await;
    session.sends_helpers = true;
    let ran = session
        .run(
            opening(),
            "Look",
            [part(move |mut stage| async move {
                let first = start_claude(&mut stage).await;
                stage.say(requesting(&[&first])).await;
                helper.ends("32 wide").await;
                let result = stage.hear().await.unwrap();
                assert_framed(&result["message"]["content"], "32 wide");
                let told = Tools::of_claude(&stage).wait().await;
                assert_comes_as_a_message(&told, "32 wide");
                stage.say(requesting(&[&first, &result["uuid"]])).await;
                claude_says(&mut stage, "read-it", "It fits").await;
                stage.say(claude_done()).await;
                assert_eq!(stage.hear().await, None);
            })],
        )
        .await;
    assert_eq!(ran.reply(), "It fits");
    let arrived = arrived(&session, ran.turn_id).await;
    assert_eq!(arrived.len(), 1);
    assert!(
        matches!(&arrived[0].1, ReceivedBy::Program { request_id, .. } if request_id == "read-it"),
        "{arrived:?}"
    );
}

/// Antigravity never says what it read, so what it has been sent counts as
/// given, as a person's message does.
#[tokio::test(flavor = "multi_thread")]
async fn a_wait_does_not_repeat_what_antigravity_has_been_sent() {
    let (mut session, helper) = with_helper(Program::Antigravity, false).await;
    session.sends_helpers = true;
    let ran = session
        .run(
            opening(),
            "Look",
            [part(move |mut stage| async move {
                let (first, opening) = antigravity_opens(&mut stage).await;
                helper.ends("32 wide").await;
                let result = stage.hear().await.unwrap();
                assert_framed(&result["params"]["prompt"][0]["text"], "32 wide");
                let told = Tools::of_antigravity(&opening).wait().await;
                assert_comes_as_a_message(&told, "32 wide");
                antigravity_ends(&mut stage, &first, "A").await;
                antigravity_ends(&mut stage, &result, "B").await;
                assert_eq!(stage.hear().await, None);
            })],
        )
        .await;
    assert_eq!(ran.reply(), "AB");
    let arrived = arrived(&session, ran.turn_id).await;
    assert_eq!(arrived.len(), 1);
    assert!(
        matches!(&arrived[0].1, ReceivedBy::SentToProgram { .. }),
        "{arrived:?}"
    );
}

/// Antigravity refuses a message that crosses a question of its own. A wait
/// can still give what was in it, and it is not sent again.
#[tokio::test(flavor = "multi_thread")]
async fn a_wait_gives_what_antigravity_refused() {
    let (mut session, helper) = with_helper(Program::Antigravity, false).await;
    session.sends_helpers = true;
    let ran = session
        .run(
            opening(),
            "Look",
            [part(move |mut stage| async move {
                let (first, opening) = antigravity_opens(&mut stage).await;
                helper.ends("32 wide").await;
                let result = stage.hear().await.unwrap();
                stage
                    .say(json!({"jsonrpc": "2.0", "id": result["id"], "error": {
                        "code": -32000, "message": "a question is open",
                    }}))
                    .await;
                let tools = Tools::of_antigravity(&opening);
                while !tools.wait().await.contains("32 wide") {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                antigravity_ends(&mut stage, &first, "A").await;
                assert_eq!(stage.hear().await, None, "it is given twice");
            })],
        )
        .await;
    assert_eq!(ran.reply(), "A");
    assert_eq!(arrived(&session, ran.turn_id).await.len(), 0);
}

/// Antigravity can take only one more prompt at a time. A second result
/// waits for the first prompt to finish, just as it would for a permission
/// question. If a wait takes it first, only the third result goes through.
#[tokio::test(flavor = "multi_thread")]
async fn what_was_held_for_antigravity_is_not_sent_once_a_wait_has_given_it() {
    let (mut session, helper) = with_helper(Program::Antigravity, false).await;
    session.sends_helpers = true;
    let storage = session.storage.clone();
    let ran = session
        .run(
            opening(),
            "Look",
            [part(move |mut stage| async move {
                let (first, opening) = antigravity_opens(&mut stage).await;
                let tools = Tools::of_antigravity(&opening);
                helper.ends("32 wide").await;
                let second = stage.hear().await.unwrap();
                assert_framed(&second["params"]["prompt"][0]["text"], "32 wide");

                helper.ends("47 long").await;
                // Wait until the second result really has been offered.
                while !storage
                    .with_conn(|conn| {
                        conn.query_row("SELECT COUNT(*) = 2 FROM delegation_offers", [], |row| {
                            row.get::<_, bool>(0)
                        })
                    })
                    .await
                    .unwrap()
                {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                let told = tools.wait().await;
                assert!(told.contains("47 long"), "{told}");
                assert_comes_as_a_message(&told, "32 wide");

                antigravity_ends(&mut stage, &first, "A").await;
                helper.ends("14 high").await;
                let third = stage.hear().await.unwrap();
                assert_framed(&third["params"]["prompt"][0]["text"], "14 high");
                antigravity_ends(&mut stage, &second, "B").await;
                antigravity_ends(&mut stage, &third, "C").await;
                assert_eq!(stage.hear().await, None);
            })],
        )
        .await;
    assert_eq!(ran.reply(), "ABC");
    assert_eq!(arrived(&session, ran.turn_id).await.len(), 2);
}
