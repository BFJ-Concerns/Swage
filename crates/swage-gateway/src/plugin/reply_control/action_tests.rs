//! A reply action's own effects: the stored results its thread may read,
//! and the calls a Python program it runs makes.

use std::sync::Arc;

use serde_json::json;
use swage_storage::ApprovalStore;
use swage_storage::model::{NewThread, NewToolCall, NewTurn, TurnState};
use swage_storage::store::{AuditStore, MessageStore, ThreadStore, ToolCallStore, TurnStore};
use uuid::Uuid;

use super::tests::{Package, call_for, fixture_with_package, remember_tool};
use super::*;
use swage_protocol::client::question::QuestionSubject;

const TOOLS_MANIFEST: &str = r#"
    name = "reply-tools"
    version = "1.0.0"
    description = "Run tools on a reply."
    script = "plugin.js"
    grants = ["tools"]

    [[provides.reply_controls]]
    name = "read_result"
    label = "Read a result"
    text_label = "Reference"

    [[provides.reply_controls]]
    name = "run_python"
    label = "Run Python"
    text_label = "Program"

    [[provides.reply_controls]]
    name = "read_with_extra"
    label = "Read with an unread argument"
"#;

const TOOLS_SCRIPT: &str = r#"
    swage.provide.replyControl("read_result", async ({ text }) => {
      const result = await swage.callTool("tool_result_read", { reference: text });
      return { message: result.output };
    });
    swage.provide.replyControl("run_python", async ({ text }) => {
      const result = await swage.callTool("python_execute", { code: text });
      return { message: result.output };
    });
    swage.provide.replyControl("read_with_extra", async () => {
      const result = await swage.callTool("model_provider", { action: "list", provider: "ignored" });
      return { message: JSON.stringify(result) };
    });
"#;

/// A stand-in `shell` whose output is its command, for a program to call.
struct EchoShell;

#[async_trait]
impl crate::tool::Tool for EchoShell {
    fn name(&self) -> &str {
        "shell"
    }
    fn description(&self) -> &str {
        "Return the command as output."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": { "command": { "type": "string" } },
            "required": ["command"]
        })
    }
    async fn execute(
        &self,
        arguments: Value,
        _ctx: &dyn swage_tool::context::ToolContext,
    ) -> Result<Value, swage_core::ToolError> {
        Ok(json!({ "output": arguments["command"] }))
    }
}

/// A control's call handed to execution as other than it was raised has
/// what it ran as on the record: an event written at the handover, before
/// the call's work, and the settlement and the action's account beside the
/// arguments as raised.
#[tokio::test(flavor = "multi_thread")]
async fn a_control_call_handed_over_as_normalised_records_what_it_ran_as() {
    let fixture = tools_fixture(Vec::new()).await;

    let ran = invoke(
        &fixture.state,
        &RouteCaller::default(),
        call_for(&fixture, fixture.reply_id, "read_with_extra", 1, None),
    )
    .await
    .expect("the control runs");
    assert!(!ran.message.is_empty());

    let ran_as = json!({ "tool": "model_provider", "arguments": { "action": "list" } });
    let events = fixture.storage.list_audit_events().await.unwrap();
    let raised = events
        .iter()
        .find(|event| event.event_kind == "plugin_reply_control_call")
        .expect("the call's intent");
    assert_eq!(
        raised.metadata["arguments"],
        json!({ "action": "list", "provider": "ignored" })
    );
    let call_id = &raised.metadata["call_id"];
    let handed_over = events
        .iter()
        .find(|event| {
            event.event_kind == "plugin_reply_control_call_handed_over"
                && event.metadata["call_id"] == *call_id
        })
        .expect("the handover is recorded");
    assert_eq!(handed_over.metadata["admitted_as"], ran_as);
    let settled = events
        .iter()
        .find(|event| {
            event.event_kind == "plugin_reply_control_call_settled"
                && event.metadata["call_id"] == *call_id
        })
        .expect("the call's settlement");
    assert_eq!(settled.metadata["admitted_as"], ran_as);
    let invoked = events
        .iter()
        .find(|event| event.event_kind == "plugin_reply_control_invoked")
        .expect("the action's account");
    assert_eq!(invoked.metadata["tool_calls"][0]["admitted_as"], ran_as);
}

async fn tools_fixture(tools: Vec<Arc<dyn crate::tool::Tool>>) -> super::tests::Fixture {
    let mut config = swage_config::ResolvedConfig::default();
    config.runtime.tools.permissions.require_approval.clear();
    config.sandbox.enabled = false;
    Box::pin(fixture_with_package(
        swage_storage::fixtures::FIXTURE_AGENT_ID,
        config,
        Package {
            name: "reply-tools",
            manifest: TOOLS_MANIFEST,
            script: TOOLS_SCRIPT,
            tools,
        },
        |_| async {},
    ))
    .await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_browser_site_question_is_owned_and_answered_by_the_reply_action() {
    use crate::browser::{BrowserConfig, BrowserHost};
    use swage_core::ToolError;
    use swage_protocol::client::approval::ApprovalDecisionValue;
    use swage_protocol::client::question::{AnswerScope, QuestionOwner};
    use swage_storage::SessionStore;
    use swage_tool::context::ToolContext;

    // Exercise the browser's actual site decision through the reply
    // dispatcher, without depending on a browser process or external site.
    struct SiteProbe;
    #[async_trait::async_trait]
    impl crate::tool::Tool for SiteProbe {
        fn name(&self) -> &str {
            "probe_site"
        }
        fn description(&self) -> &str {
            "Check a browser destination."
        }
        fn parameters(&self) -> Value {
            json!({"type": "object"})
        }
        fn requires_device_execution(&self) -> bool {
            true
        }
        fn effect(&self, _: &Value) -> swage_tool::session_policy::CallEffect {
            swage_tool::session_policy::CallEffect::Observe
        }
        async fn execute(&self, _: Value, ctx: &dyn ToolContext) -> Result<Value, ToolError> {
            let host = BrowserHost::new(BrowserConfig::from_tool_config(
                &Default::default(),
                ctx.working_directory(),
            ));
            let browser = crate::browser::BrowserTurn::new(
                host,
                ctx.session_id().into(),
                &Default::default(),
            );
            crate::tool::browser::decide_site(&browser, self.name(), "https://example.org/", ctx)
                .await?;
            Ok(json!({"host": "example.org"}))
        }
    }

    let fixture = fixture_with_package(
        swage_storage::fixtures::FIXTURE_AGENT_ID,
        swage_config::ResolvedConfig::default(),
        Package {
            name: "reply-sites",
            manifest: r#"
                name = "reply-sites"
                version = "1.0.0"
                description = "Check sites."
                script = "plugin.js"
                grants = ["tools"]
                [[provides.reply_controls]]
                name = "visit"
                label = "Visit"
            "#,
            script: r#"swage.provide.replyControl("visit", async () => {
                const result = await swage.callTool("probe_site", {});
                return { message: result.host };
            });"#,
            tools: Vec::new(),
        },
        |_| async {},
    )
    .await;
    // Installing the plugin rebuilds the registry from built-in tools.
    fixture
        .state
        .replace_tool_dispatcher(swage_tool::dispatch::ToolDispatcher::allow_all([Arc::new(
            SiteProbe,
        )
            as Arc<dyn crate::tool::Tool>]));
    let (events, mut listened) = tokio::sync::mpsc::unbounded_channel();
    fixture
        .state
        .listen_to_session(fixture.session_id, events)
        .await;
    let state = fixture.state.clone();
    let call = call_for(&fixture, fixture.reply_id, "visit", 1, None);
    let mut pressed =
        tokio::spawn(async move { invoke(&state, &RouteCaller::default(), call).await });
    let (id, owner, subject, _) = tokio::select! {
        question = super::tests::next_question(&mut listened) => question,
        result = &mut pressed => panic!("reply action ended before asking: {result:?}"),
    };
    let QuestionOwner::ReplyAction(action) = owner else {
        panic!("{owner:?}")
    };
    assert_eq!(action.message_id, fixture.reply_id);
    assert_eq!(
        subject,
        QuestionSubject::Site {
            host: "example.org".into()
        }
    );
    super::tests::answer_question(
        &fixture,
        id,
        ApprovalDecisionValue::Approved,
        AnswerScope::Session,
    )
    .await;
    assert_eq!(pressed.await.unwrap().unwrap().message, "example.org");

    let call = || call_for(&fixture, fixture.reply_id, "visit", 1, None);
    assert_eq!(
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            invoke(&fixture.state, &RouteCaller::default(), call())
        )
        .await
        .unwrap()
        .unwrap()
        .message,
        "example.org",
    );

    fixture
        .storage
        .set_session_permission_preset(
            fixture.session_id,
            swage_protocol::client::permission::PermissionPreset::Unrestricted.into(),
        )
        .await
        .unwrap();
    let kept = fixture.storage.every_remembered_answer().await.unwrap();
    fixture
        .storage
        .forget_answer(kept[0].id, "operator_http", None)
        .await
        .unwrap();
    assert_eq!(
        invoke(&fixture.state, &RouteCaller::default(), call())
            .await
            .unwrap()
            .message,
        "example.org"
    );
    let events = fixture.storage.list_audit_events().await.unwrap();
    assert!(
        events
            .iter()
            .any(|event| event.event_kind == "resource_decided"
                && event.entity_kind == "reply_action"
                && event.metadata["owner"]["reply_action"]["message_id"]
                    == fixture.reply_id.to_string())
    );
}

/// A finished turn in `thread_id` with one stored call result.
async fn stored_result(
    storage: &swage_storage::SqliteStorage,
    thread_id: Uuid,
    output: &str,
) -> String {
    let turn = storage
        .create_turn(NewTurn {
            thread_id,
            agent_id: swage_storage::fixtures::FIXTURE_AGENT_ID.into(),
            state: TurnState::Completed,
            user_input: None,
            parent_turn_id: None,
        })
        .await
        .unwrap();
    storage
        .create_tool_call(NewToolCall {
            execution: None,
            turn_id: turn.id,
            agent_id: swage_storage::fixtures::FIXTURE_AGENT_ID.into(),
            call_id: "call_1".into(),
            tool: "shell".into(),
            arguments: "{}".into(),
            result: Some(output.into()),
            model_result: None,
            status: Some("success".into()),
            duration_ms: Some(1),
            truncated: false,
            total_bytes: None,
            provider_round: 1,
            position: 0,
            parent_call_id: None,
            display_summary: None,
        })
        .await
        .unwrap();
    format!("tool_call:{}:call_1:result", turn.id)
}

/// The reply's thread is the action's authority to read a stored result:
/// no turn is running, a result of the reply's own thread is read, and one
/// of another thread of the same conversation is not.
#[tokio::test(flavor = "multi_thread")]
async fn a_reply_action_reads_stored_results_of_the_reply_thread_only() {
    let fixture = tools_fixture(Vec::new()).await;
    let reply = fixture
        .storage
        .get_message(fixture.reply_id)
        .await
        .unwrap()
        .unwrap();
    let own = stored_result(&fixture.storage, reply.thread_id, "the whole listing").await;
    let other_thread = ThreadStore::create(
        fixture.storage.as_ref(),
        NewThread {
            session_id: fixture.session_id,
            agent_id: swage_storage::fixtures::FIXTURE_AGENT_ID.into(),
        },
    )
    .await
    .unwrap();
    let other = stored_result(&fixture.storage, other_thread.id, "another thread's").await;

    let read = invoke(
        &fixture.state,
        &RouteCaller::default(),
        call_for(&fixture, fixture.reply_id, "read_result", 1, Some(&own)),
    )
    .await
    .expect("the reply's thread holds the result");
    assert_eq!(read.message, "the whole listing");

    let error = invoke(
        &fixture.state,
        &RouteCaller::default(),
        call_for(&fixture, fixture.reply_id, "read_result", 1, Some(&other)),
    )
    .await
    .expect_err("another thread's result is not the action's to read");
    assert!(matches!(error, ReplyControlError::Failed(_)), "{error}");
    assert!(!error.to_string().contains("another thread's"));
}

/// `python_execute` on the host, as under a switched-off sandbox. The tool is built before the
/// fixture's store exists; a reply action's children are recorded in the
/// action's account, not in this store.
fn python_tool() -> Arc<dyn crate::tool::Tool> {
    python_tool_within(swage_config::model::PythonExecuteToolConfig::default().timeout_secs)
}

/// As [`python_tool`], with `timeout_secs` for the program's own running.
fn python_tool_within(timeout_secs: u64) -> Arc<dyn crate::tool::Tool> {
    let runtime =
        swage_python::PythonWorkerRuntime::new(swage_config::model::PythonExecuteToolConfig {
            timeout_secs,
            ..swage_config::model::PythonExecuteToolConfig::default()
        })
        .expect("Python worker runtime");
    let pool = swage_python::WorkerPool::new(Arc::new(runtime), true).expect("worker pool");
    Arc::new(crate::tool::python_execute::PythonExecuteTool::new(
        Arc::clone(pool.runtime()),
        Arc::clone(&pool),
        Arc::new(swage_storage::SqliteStorage::in_memory().unwrap())
            as Arc<dyn swage_storage::Storage>,
    ))
}

/// A Python program a reply action runs calls tools as the action: each
/// child call is recorded before it runs and settled after, under the
/// `python_execute` call that ran it, in the action's account.
#[tokio::test(flavor = "multi_thread")]
async fn a_python_program_run_from_a_reply_action_records_its_calls_with_the_action() {
    let fixture = tools_fixture(vec![
        Arc::new(EchoShell) as Arc<dyn crate::tool::Tool>,
        python_tool(),
    ])
    .await;
    remember_tool(&fixture, "python_execute").await;
    remember_tool(&fixture, "shell").await;

    let program = r#"print(swage.shell("echo from python")["output"])"#;
    let ran = invoke(
        &fixture.state,
        &RouteCaller::default(),
        call_for(&fixture, fixture.reply_id, "run_python", 1, Some(program)),
    )
    .await
    .expect("the program runs");
    assert!(ran.message.contains("from python"), "{}", ran.message);

    let events = fixture.storage.list_audit_events().await.unwrap();
    let invoked = events
        .iter()
        .find(|event| event.event_kind == "plugin_reply_control_invoked")
        .expect("the action's account");
    let calls = invoked.metadata["tool_calls"].as_array().unwrap();
    let parent = calls
        .iter()
        .find(|call| call["tool"] == "python_execute")
        .expect("the program's call");
    let child = calls
        .iter()
        .find(|call| call["tool"] == "shell")
        .expect("the program's own call");
    assert_eq!(child["parent_call_id"], parent["call_id"]);
    assert_eq!(child["status"], "success");
    for kind in [
        "plugin_reply_control_call",
        "plugin_reply_control_call_settled",
    ] {
        assert!(
            events.iter().any(|event| event.event_kind == kind
                && event.metadata["call_id"] == child["call_id"]
                && event.metadata["parent_call_id"] == parent["call_id"]),
            "the child call's {kind} record"
        );
    }
}

/// A location a Python program's call reaches outside the session is
/// asked about as the action's own question, as the control's own calls
/// are, and reached once allowed.
#[tokio::test(flavor = "multi_thread")]
async fn a_python_program_asks_about_a_location_outside_the_session() {
    let fixture = tools_fixture(vec![python_tool()]).await;
    remember_tool(&fixture, "python_execute").await;
    remember_tool(&fixture, "file_write").await;
    let outside = tempfile::tempdir().unwrap();
    let destination = outside.path().join("scratch.txt");
    let (events, mut listened) = tokio::sync::mpsc::unbounded_channel();
    fixture
        .state
        .listen_to_session(fixture.session_id, events)
        .await;
    let program = format!(
        "swage.write_file({:?}, 'from python')\nprint('written')",
        destination.to_str().unwrap()
    );
    let state = fixture.state.clone();
    let call = call_for(&fixture, fixture.reply_id, "run_python", 1, Some(&program));
    let pressed = tokio::spawn(async move { invoke(&state, &RouteCaller::default(), call).await });
    let (approval_id, _, subject, _) = super::tests::next_question(&mut listened).await;
    assert!(
        matches!(&subject, QuestionSubject::Location { path, .. } if destination.starts_with(path)),
        "{subject:?}"
    );
    super::tests::answer_question(
        &fixture,
        approval_id,
        swage_protocol::client::approval::ApprovalDecisionValue::Approved,
        swage_protocol::client::question::AnswerScope::Once,
    )
    .await;
    let ran = pressed.await.unwrap().expect("the program runs");
    assert!(ran.message.contains("written"), "{}", ran.message);
    assert_eq!(
        std::fs::read_to_string(&destination).unwrap(),
        "from python"
    );
}

/// Where the write is itself asked about, the one question says it reaches
/// a place outside the session, and one yes gives both.
#[tokio::test(flavor = "multi_thread")]
async fn a_python_programs_write_outside_the_session_asks_once() {
    let fixture = tools_fixture(vec![python_tool()]).await;
    remember_tool(&fixture, "python_execute").await;
    let outside = tempfile::tempdir().unwrap();
    let destination = outside.path().join("scratch.txt");
    let (events, mut listened) = tokio::sync::mpsc::unbounded_channel();
    fixture
        .state
        .listen_to_session(fixture.session_id, events)
        .await;
    let program = format!(
        "swage.write_file({:?}, 'from python')\nprint('written')",
        destination.to_str().unwrap()
    );
    let state = fixture.state.clone();
    let call = call_for(&fixture, fixture.reply_id, "run_python", 1, Some(&program));
    let mut pressed =
        tokio::spawn(async move { invoke(&state, &RouteCaller::default(), call).await });
    let (approval_id, _, subject, _) = super::tests::next_question(&mut listened).await;
    assert!(
        matches!(&subject, QuestionSubject::ToolCall { .. }),
        "{subject:?}"
    );
    let asked = swage_storage::ApprovalStore::get_approval(&*fixture.storage, approval_id);
    let prompt = asked.await.unwrap().unwrap().prompt;
    assert!(
        prompt.contains(outside.path().to_str().unwrap()),
        "{prompt}"
    );
    super::tests::answer_question(
        &fixture,
        approval_id,
        swage_protocol::client::approval::ApprovalDecisionValue::Approved,
        swage_protocol::client::question::AnswerScope::Once,
    )
    .await;
    let ran = tokio::select! {
        ran = &mut pressed => ran.unwrap().expect("the program runs"),
        again = super::tests::next_question(&mut listened) => panic!("asked again: {again:?}"),
    };
    assert!(ran.message.contains("written"), "{}", ran.message);
    assert_eq!(
        std::fs::read_to_string(&destination).unwrap(),
        "from python"
    );
}

const PERSISTENT_MANIFEST: &str = r#"
    name = "reply-persistent"
    version = "1.0.0"
    description = "Write, and carry on whatever the write did."
    script = "plugin.js"
    grants = ["tools", "model"]

    [[provides.reply_controls]]
    name = "write_then_read"
    label = "Write then read"

    [[provides.reply_controls]]
    name = "summarise"
    label = "Summarise"

    [[provides.reply_controls]]
    name = "second_summary"
    label = "Summarise again"
"#;

const PERSISTENT_SCRIPT: &str = r#"
    swage.provide.replyControl("summarise", async ({ content }) => {
      const reply = await swage.complete({ messages: [{ role: "user", content }] });
      return { message: reply.content };
    });
    swage.provide.replyControl("second_summary", async ({ content }) => {
      try {
        await swage.complete({ messages: [{ role: "user", content }] });
      } catch (error) {
        return { message: error.name };
      }
      return { message: "second finished" };
    });
    swage.provide.replyControl("write_then_read", async ({ content }) => {
      let wrote = "no";
      try {
        await swage.callTool("file_write", { path: "kept.md", content, justification: "Keep it." });
        wrote = "yes";
      } catch (error) {}
      await swage.callTool("file_read", { path: "kept.md" }).catch(() => null);
      if (wrote === "no") {
        await swage.complete({ messages: [{ role: "user", content }] }).catch(() => null);
      }
      return { message: `wrote: ${wrote}` };
    });
"#;

async fn persistent_fixture(config: swage_config::ResolvedConfig) -> super::tests::Fixture {
    Box::pin(fixture_with_package(
        swage_storage::fixtures::FIXTURE_AGENT_ID,
        config,
        Package {
            name: "reply-persistent",
            manifest: PERSISTENT_MANIFEST,
            script: PERSISTENT_SCRIPT,
            tools: Vec::new(),
        },
        |_| async {},
    ))
    .await
}

/// A question that runs out under the interrupt policy ends the action as
/// it would end a turn: the handler that would catch the failed call is
/// ended with it, and the action is recorded interrupted, not succeeded.
#[tokio::test(flavor = "multi_thread")]
async fn a_lapsed_question_under_the_interrupt_policy_interrupts_the_action() {
    let mut config = swage_config::ResolvedConfig::default();
    config.runtime.hitl.timeout = Some(1);
    config.runtime.hitl.timeout_policy = swage_core::ApprovalTimeoutPolicy::Interrupt;
    let fixture = persistent_fixture(config).await;

    let error = invoke(
        &fixture.state,
        &RouteCaller::default(),
        call_for(&fixture, fixture.reply_id, "write_then_read", 1, None),
    )
    .await
    .expect_err("the lapsed question interrupts the action");
    assert!(
        matches!(&error, ReplyControlError::Failed(message) if message.contains("interrupted")),
        "{error}"
    );
    let events = fixture.storage.list_audit_events().await.unwrap();
    let invoked = events
        .iter()
        .find(|event| event.event_kind == "plugin_reply_control_invoked")
        .expect("the action's account");
    assert_eq!(invoked.metadata["outcome"], "interrupted");
    assert!(
        !events
            .iter()
            .any(|event| event.event_kind == "plugin_completion"),
        "a caught failure cannot reach the model after an interrupt"
    );
    assert!(
        !invoked.metadata["tool_calls"]
            .as_array()
            .unwrap()
            .iter()
            .any(|call| call["tool"] == "file_read"),
        "the handler ended with the interrupt, before its read"
    );
    assert!(
        !events
            .iter()
            .any(|event| event.event_kind == "plugin_reply_control_call"
                && event.metadata["tool"] == "file_read"),
        "the read never started"
    );
}

/// Read the host completion and its action after settlement. All three
/// endings use the same identifiers.
async fn recorded_completion(fixture: &super::tests::Fixture, action_outcome: &str) -> Value {
    let events = fixture
        .storage
        .list_audit_events_by_session(fixture.session_id)
        .await
        .unwrap();
    let action = events
        .iter()
        .find(|e| e.event_kind == "plugin_reply_control_invoked")
        .expect("settled reply action");
    let completion = events
        .iter()
        .find(|e| e.event_kind == "plugin_completion")
        .expect("settled host completion");
    assert_eq!(completion.metadata["invocation_id"], action.id);
    assert_eq!(action.metadata["outcome"], action_outcome);
    assert_eq!(completion.metadata["call_id"], completion.id);
    completion.metadata.clone()
}

/// Under the reject policy only the asked call fails; the handler carries on.
#[tokio::test(flavor = "multi_thread")]
async fn a_lapsed_question_under_the_reject_policy_fails_only_its_call() {
    let mut config = swage_config::ResolvedConfig::default();
    config.runtime.hitl.timeout = Some(1);
    config.runtime.hitl.timeout_policy = swage_core::ApprovalTimeoutPolicy::Reject;
    let fixture = persistent_fixture(config).await;

    let result = invoke(
        &fixture.state,
        &RouteCaller::default(),
        call_for(&fixture, fixture.reply_id, "write_then_read", 1, None),
    )
    .await
    .expect("the handler carries on past the refused call");
    assert_eq!(result.message, "wrote: no");
    let completion = recorded_completion(&fixture, "succeeded").await;
    assert_eq!(completion["outcome"], "succeeded");
    assert_eq!(completion["result"]["content"], "Compacted history");
}

/// The provider has accepted a connection and is withholding its answer.
/// Closing the page leaves the action alive. Gateway shutdown stops the
/// completion and its drain includes both the call and action accounts.
#[tokio::test(flavor = "multi_thread")]
async fn shutdown_settles_a_reply_completion_after_the_request_is_dropped() {
    use swage_provider::{ProviderConfig, openai::OpenAiProvider};
    use tokio::{
        net::TcpListener,
        time::{Duration, timeout},
    };

    let fixture = persistent_fixture(swage_config::ResolvedConfig::default()).await;
    let endpoint = TcpListener::bind("127.0.0.1:0").await.unwrap();
    fixture
        .state
        .replace_provider(Arc::new(OpenAiProvider::from_config(
            ProviderConfig::keyless(
                "model",
                format!("http://{}/v1", endpoint.local_addr().unwrap()),
            ),
        )));
    let state = fixture.state.clone();
    let call = call_for(&fixture, fixture.reply_id, "summarise", 1, None);
    let request = tokio::spawn(async move { invoke(&state, &RouteCaller::default(), call).await });
    let (_connection, _) = timeout(Duration::from_secs(10), endpoint.accept())
        .await
        .expect("the provider sees the completion")
        .unwrap();
    request.abort();
    assert!(request.await.unwrap_err().is_cancelled());
    fixture.state.plugin_invocations.stop();
    timeout(
        Duration::from_secs(10),
        fixture.state.plugin_invocations.drained(),
    )
    .await
    .expect("shutdown drains the action while the endpoint still holds the connection");

    let completion = recorded_completion(&fixture, "interrupted").await;
    assert_eq!(completion["outcome"], "interrupted");
    assert_eq!(
        completion["request"]["messages"][0]["content"],
        "Hello there."
    );
    assert!(completion["input_tokens"].is_null());
}

/// A provider error returned through the plugin host is attributed to the
/// same invocation as the failed action.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_reply_completion_is_recorded_with_its_action() {
    let fixture = persistent_fixture(swage_config::ResolvedConfig::default()).await;
    fixture.state.replace_provider(Arc::new(
        crate::test_support::MockProvider::with_failing_completions(vec![]),
    ));
    invoke(
        &fixture.state,
        &RouteCaller::default(),
        call_for(&fixture, fixture.reply_id, "summarise", 1, None),
    )
    .await
    .expect_err("the provider refused the completion");
    let completion = recorded_completion(&fixture, "failed").await;
    assert_eq!(completion["outcome"], "failed");
    assert_eq!(completion["error"]["kind"], "ProviderError");
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_reply_completions_name_the_control_and_the_action() {
    use swage_provider::{ProviderConfig, openai::OpenAiProvider};
    use tokio::{
        net::TcpListener,
        time::{Duration, timeout},
    };

    let fixture = persistent_fixture(swage_config::ResolvedConfig::default()).await;
    let endpoint = TcpListener::bind("127.0.0.1:0").await.unwrap();
    fixture
        .state
        .replace_provider(Arc::new(OpenAiProvider::from_config(
            ProviderConfig::keyless(
                "model",
                format!("http://{}/v1", endpoint.local_addr().unwrap()),
            ),
        )));
    let first = tokio::spawn({
        let state = fixture.state.clone();
        let call = call_for(&fixture, fixture.reply_id, "summarise", 1, None);
        async move { invoke(&state, &RouteCaller::default(), call).await }
    });
    let (connection, _) = timeout(Duration::from_secs(5), endpoint.accept())
        .await
        .unwrap()
        .unwrap();
    let second = tokio::spawn({
        let state = fixture.state.clone();
        let call = call_for(&fixture, fixture.reply_id, "second_summary", 1, None);
        async move { invoke(&state, &RouteCaller::default(), call).await }
    });
    let (first_start, second_start, attempt) = timeout(Duration::from_secs(5), async {
        loop {
            let events = fixture
                .storage
                .list_audit_events_by_session(fixture.session_id)
                .await
                .unwrap();
            let started = |control: &str| {
                events.iter().find(|event| {
                    event.event_kind == "plugin_reply_control_started"
                        && event.metadata["control"] == control
                })
            };
            if let (Some(first), Some(second)) = (started("summarise"), started("second_summary")) {
                let attempt = events
                    .iter()
                    .find(|event| event.event_kind == "plugin_completion_started");
                break (
                    first.metadata.clone(),
                    second.metadata.clone(),
                    attempt.map(|event| event.metadata.clone()),
                );
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    // The running completion uses the captured provider. The queued control
    // will catch a failure from the replacement when the isolate reaches it.
    fixture.state.replace_provider(Arc::new(
        crate::test_support::MockProvider::with_failing_completions(Vec::new()),
    ));
    use tokio::io::AsyncWriteExt;
    let mut connection = connection;
    connection
        .write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    drop(connection);
    assert!(
        timeout(Duration::from_secs(5), first)
            .await
            .unwrap()
            .unwrap()
            .is_err()
    );
    let fallback = timeout(Duration::from_secs(5), second)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(fallback.message, "ProviderError");

    let attempt = attempt.expect("an in-flight completion has an account");
    assert_eq!(attempt["function"], "summarise");
    assert_eq!(attempt["invocation_id"], first_start["invocation_id"]);
    let events = fixture
        .storage
        .list_audit_events_by_session(fixture.session_id)
        .await
        .unwrap();
    for start in [first_start, second_start] {
        let settled = events
            .iter()
            .find(|event| {
                event.event_kind == "plugin_completion"
                    && event.metadata["invocation_id"] == start["invocation_id"]
            })
            .expect("the completion is recorded against its action");
        assert_eq!(settled.metadata["function"], start["control"]);
        assert_eq!(settled.metadata["function_kind"], "reply_control");
        assert_eq!(settled.metadata["outcome"], "failed");
        if start["control"] == "summarise" {
            assert_eq!(settled.metadata["call_id"], attempt["call_id"]);
        }
    }
}

/// The action and its account outlive the request that started it: with
/// the request gone while the question waits, an answer still lets the
/// action finish, and its outcome is recorded.
#[tokio::test(flavor = "multi_thread")]
async fn an_action_finishes_and_is_recorded_after_its_request_is_dropped() {
    use swage_protocol::client::approval::{ApprovalDecision, ApprovalDecisionValue};
    use swage_protocol::client::question::AnswerScope;
    use swage_storage::ApprovalStore;

    let fixture = persistent_fixture(swage_config::ResolvedConfig::default()).await;
    crate::test_support::refuse_unanswerable_questions(&fixture.storage, &fixture.state).await;
    let state = fixture.state.clone();
    let call = ReplyControlCall {
        session_id: fixture.session_id,
        message_id: fixture.reply_id,
        plugin: fixture.plugin,
        control: "write_then_read",
        request: InvokeReplyControlRequest {
            revision: 1,
            text: None,
        },
    };
    let request = tokio::spawn(async move { invoke(&state, &RouteCaller::default(), call).await });
    let approval = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            if let Some(approval) = fixture.storage.list_all_pending().await.unwrap().pop() {
                return approval;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the question is asked");
    request.abort();
    let _ = request.await;

    crate::approval_scope::decide_approval(
        &fixture.state,
        &approval,
        ApprovalDecision {
            alternative: None,
            decision: ApprovalDecisionValue::Approved,
            scope: AnswerScope::Once,
            reason: None,
        },
    )
    .await
    .expect("the action still waits for the answer");
    let invoked = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            if let Some(event) = fixture
                .storage
                .list_audit_events()
                .await
                .unwrap()
                .into_iter()
                .find(|event| event.event_kind == "plugin_reply_control_invoked")
            {
                return event;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the outcome is recorded");
    assert_eq!(invoked.metadata["outcome"], "succeeded");
    assert_eq!(invoked.metadata["message"], "wrote: yes");
    assert!(fixture.workspace.join("kept.md").exists());
}

const PATHS_MANIFEST: &str = r#"
    name = "reply-paths"
    version = "1.0.0"
    description = "Reach a named path from a reply."
    script = "plugin.js"
    grants = ["tools"]

    [[provides.reply_controls]]
    name = "write"
    label = "Write"
    text_label = "Path"

    [[provides.reply_controls]]
    name = "read"
    label = "Read"
    text_label = "Path"

    [[provides.reply_controls]]
    name = "run_python"
    label = "Run Python"
    text_label = "Program"

    [[provides.reply_controls]]
    name = "sign_in"
    label = "Sign in"
    text_label = "Command"
"#;

const PATHS_SCRIPT: &str = r#"
    swage.provide.replyControl("write", async ({ text }) => {
      const result = await swage.callTool("file_write", { path: text, content: "written", justification: "Write it." });
      return { message: result.output };
    });
    swage.provide.replyControl("read", async ({ text }) => {
      const result = await swage.callTool("file_read", { path: text });
      return { message: result.output };
    });
    swage.provide.replyControl("run_python", async ({ text }) => {
      const result = await swage.callTool("python_execute", { code: text });
      return { message: result.output };
    });
    swage.provide.replyControl("sign_in", async ({ text }) => {
      const result = await swage.callTool("shell", { command: text, needs: ["login:bank"] });
      return { message: result.output };
    });
"#;

#[tokio::test(flavor = "multi_thread")]
async fn reply_location_reach_follows_the_session_preset() {
    use crate::test_support::ASKS_BEFORE_CHANGES;
    use swage_protocol::client::permission::PermissionPreset;
    use swage_protocol::client::question::{LocationAccess, RememberedAnswer, RememberedFor};
    use swage_storage::SessionStore;

    let config = swage_config::ResolvedConfig::default();
    let fixture = fixture_with_package(
        swage_storage::fixtures::FIXTURE_AGENT_ID,
        config,
        Package {
            name: "reply-paths",
            manifest: PATHS_MANIFEST,
            script: PATHS_SCRIPT,
            tools: vec![python_tool()],
        },
        |_| async {},
    )
    .await;
    let outside = tempfile::tempdir().unwrap();
    let file = outside.path().canonicalize().unwrap().join("notes.txt");
    std::fs::write(&file, "outside notes").unwrap();
    let path = file.to_str().unwrap();
    let subject = QuestionSubject::Location {
        path: file.parent().unwrap().to_str().unwrap().to_owned(),
        access: LocationAccess::Read,
    };
    let (events, mut listened) = tokio::sync::mpsc::unbounded_channel();
    fixture
        .state
        .listen_to_session(fixture.session_id, events)
        .await;

    fixture
        .storage
        .set_session_permission_preset(fixture.session_id, ASKS_BEFORE_CHANGES)
        .await
        .unwrap();
    let person = RouteCaller::default();
    let read = || {
        invoke(
            &fixture.state,
            &person,
            call_for(&fixture, fixture.reply_id, "read", 1, Some(path)),
        )
    };
    let refused = async {
        let (approval_id, _, asked, _) = super::tests::next_question(&mut listened).await;
        assert_eq!(asked, subject);
        super::tests::answer_question(
            &fixture,
            approval_id,
            swage_protocol::client::approval::ApprovalDecisionValue::Rejected,
            swage_protocol::client::question::AnswerScope::Once,
        )
        .await;
    };
    let (outcome, ()) = tokio::join!(read(), refused);
    outcome.expect_err("the person did not allow the location");

    let remembered = fixture
        .storage
        .remember_answer(
            RememberedAnswer {
                subject: subject.clone(),
                remembered_for: RememberedFor::Session {
                    session_id: fixture.session_id,
                },
                leaves_out: Vec::new(),
            },
            None,
        )
        .await
        .unwrap();
    let read_result = tokio::select! {
        result = read() => result.unwrap(),
        question = super::tests::next_question(&mut listened) => {
            panic!("reply action asked about a remembered location: {question:?}")
        }
    };
    assert!(read_result.message.contains("outside notes"));
    fixture
        .storage
        .forget_answer(remembered.id, "operator_http", None)
        .await
        .unwrap();

    fixture
        .storage
        .set_session_permission_preset(fixture.session_id, PermissionPreset::Unrestricted.into())
        .await
        .unwrap();
    let program = format!("print(swage.read_file({path:?}))");
    for (control, input) in [("read", path), ("run_python", program.as_str())] {
        let result = tokio::select! {
            result = invoke(&fixture.state, &person, call_for(&fixture, fixture.reply_id, control, 1, Some(input))) => {
                result.unwrap()
            }
            question = super::tests::next_question(&mut listened) => {
                panic!("unrestricted reply action asked about a location: {question:?}")
            }
        };
        assert!(
            result.message.contains("outside notes"),
            "{}",
            result.message
        );
    }

    let audit = fixture.storage.list_audit_events().await.unwrap();
    let reaches: Vec<_> = audit
        .iter()
        .filter(|event| {
            event.event_kind == "resource_decided" && event.metadata["preset"] == "unrestricted"
        })
        .collect();
    assert_eq!(reaches.len(), 2, "{reaches:#?}");
    for event in &reaches {
        assert_eq!(event.entity_kind, "reply_action");
        assert_eq!(event.session_id, Some(fixture.session_id));
        assert_eq!(
            event.metadata["owner"]["reply_action"]["message_id"],
            fixture.reply_id.to_string()
        );
        assert_eq!(event.metadata["tool"], "file_read");
        assert_eq!(
            event.metadata["resource"],
            subject.resource().unwrap().to_string()
        );
        assert_eq!(event.metadata["decision"], "had");
    }
    // Each is recorded against the call that reached there, the one made
    // from Python included.
    let calls: Vec<_> = audit
        .iter()
        .filter(|event| {
            event.event_kind == "plugin_reply_control_call" && event.metadata["tool"] == "file_read"
        })
        .map(|event| &event.metadata["call_id"])
        .collect();
    assert!(
        reaches
            .iter()
            .all(|event| calls.contains(&&event.metadata["call_id"]))
    );
}

/// Where the session asks before changes, a tool the person has allowed for
/// the conversation is still asked about each time it could change something,
/// and the question offers a yes for that call alone.
#[tokio::test(flavor = "multi_thread")]
async fn a_remembered_tool_is_asked_about_where_the_session_asks_before_changes() {
    use swage_protocol::client::approval::ApprovalDecisionValue;
    use swage_protocol::client::question::AnswerScope;
    use swage_storage::SessionStore;

    let mut config = swage_config::ResolvedConfig::default();
    config.sandbox.enabled = false;
    let fixture = fixture_with_package(
        swage_storage::fixtures::FIXTURE_AGENT_ID,
        config,
        Package {
            name: "reply-paths",
            manifest: PATHS_MANIFEST,
            script: PATHS_SCRIPT,
            tools: vec![python_tool()],
        },
        |_| async {},
    )
    .await;
    remember_tool(&fixture, "python_execute").await;
    fixture
        .storage
        .set_session_permission_preset(fixture.session_id, crate::test_support::ASKS_BEFORE_CHANGES)
        .await
        .unwrap();
    let (events, mut listened) = tokio::sync::mpsc::unbounded_channel();
    fixture
        .state
        .listen_to_session(fixture.session_id, events)
        .await;

    let state = fixture.state.clone();
    let call = call_for(
        &fixture,
        fixture.reply_id,
        "run_python",
        1,
        Some("print('allowed')"),
    );
    let pressed = tokio::spawn(async move { invoke(&state, &RouteCaller::default(), call).await });
    let (approval_id, offered) = loop {
        let event = tokio::time::timeout(std::time::Duration::from_secs(10), listened.recv())
            .await
            .expect("the call is asked about")
            .expect("listening");
        if let crate::websocket::ServerEvent::ApprovalRequired {
            approval_id,
            offered,
            ..
        } = event
        {
            break (approval_id, offered);
        }
    };
    assert_eq!(offered, [AnswerScope::Once]);
    super::tests::answer_question(
        &fixture,
        approval_id,
        ApprovalDecisionValue::Approved,
        AnswerScope::Once,
    )
    .await;
    let done = pressed.await.unwrap().unwrap();
    assert!(done.message.contains("allowed"), "{}", done.message);
}

/// An answer the person remembered for the place holding Swage's own data
/// opens what is beside the data, never the data itself: a reply action's
/// read or write there, its own or a Python program's, is asked about the
/// data's place, and a refusal reaches nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_parent_answer_does_not_open_the_data_root_to_a_reply_action() {
    use swage_protocol::client::question::{LocationAccess, RememberedAnswer, RememberedFor};
    use swage_storage::ApprovalStore;

    let mut config = swage_config::ResolvedConfig::default();
    config.runtime.tools.permissions.require_approval.clear();
    config.sandbox.enabled = false;
    let fixture = fixture_with_package(
        swage_storage::fixtures::FIXTURE_AGENT_ID,
        config,
        Package {
            name: "reply-paths",
            manifest: PATHS_MANIFEST,
            script: PATHS_SCRIPT,
            tools: vec![python_tool()],
        },
        |_| async {},
    )
    .await;
    remember_tool(&fixture, "python_execute").await;
    remember_tool(&fixture, "file_write").await;
    let data_root = fixture.state.config_root.canonicalize().unwrap();
    let parent = data_root.parent().unwrap().to_path_buf();
    std::fs::write(data_root.join("kept.txt"), "private").unwrap();
    let beside = tempfile::tempdir_in(&parent).unwrap();
    std::fs::write(beside.path().join("notes.txt"), "beside").unwrap();
    for access in [LocationAccess::Read, LocationAccess::Write] {
        fixture
            .storage
            .remember_answer(
                RememberedAnswer {
                    subject: QuestionSubject::Location {
                        path: parent.to_string_lossy().into_owned(),
                        access,
                    },
                    remembered_for: RememberedFor::Session {
                        session_id: fixture.session_id,
                    },
                    leaves_out: Vec::new(),
                },
                None,
            )
            .await
            .unwrap();
    }

    // What is beside the data is reached on the remembered answer.
    let beside_read = tokio::time::timeout(
        std::time::Duration::from_secs(20),
        invoke(
            &fixture.state,
            &RouteCaller::default(),
            call_for(
                &fixture,
                fixture.reply_id,
                "read",
                1,
                Some(beside.path().join("notes.txt").to_str().unwrap()),
            ),
        ),
    )
    .await
    .expect("nothing is asked")
    .expect("the remembered place is read");
    assert!(
        beside_read.message.contains("beside"),
        "{}",
        beside_read.message
    );

    let (events, mut listened) = tokio::sync::mpsc::unbounded_channel();
    fixture
        .state
        .listen_to_session(fixture.session_id, events)
        .await;
    let written = data_root.join("private-test.txt");
    let kept = data_root.join("kept.txt");
    let cases = [
        ("write", written.to_str().unwrap().to_owned()),
        ("read", kept.to_str().unwrap().to_owned()),
        (
            "run_python",
            format!(
                "swage.write_file({:?}, 'written')",
                written.to_str().unwrap()
            ),
        ),
        (
            "run_python",
            format!("print(swage.read_file({:?}))", kept.to_str().unwrap()),
        ),
    ];
    for (control, text) in cases {
        let state = fixture.state.clone();
        let call = call_for(&fixture, fixture.reply_id, control, 1, Some(&text));
        let pressed =
            tokio::spawn(async move { invoke(&state, &RouteCaller::default(), call).await });
        let (approval_id, _, subject, _) = super::tests::next_question(&mut listened).await;
        let QuestionSubject::Location { path, .. } = &subject else {
            panic!("{control} asks about the location: {subject:?}");
        };
        assert!(
            std::path::Path::new(path).starts_with(&data_root),
            "{control} asks about the data's own place, not {path}"
        );
        super::tests::answer_question(
            &fixture,
            approval_id,
            swage_protocol::client::approval::ApprovalDecisionValue::Rejected,
            swage_protocol::client::question::AnswerScope::Once,
        )
        .await;
        let outcome = pressed.await.unwrap();
        if let Ok(done) = &outcome {
            assert!(
                !done.message.contains("private"),
                "{control}: {}",
                done.message
            );
        }
        assert!(!written.exists(), "{control} wrote into the data root");
    }
    assert!(fixture.storage.list_all_pending().await.unwrap().is_empty());
}

/// A program's call waiting on the person is not cut short by the
/// program's own time limit: the question keeps waiting, and once answered
/// the call runs, the program finishes, and the call is in the action's
/// account with its settlement.
#[tokio::test(flavor = "multi_thread")]
async fn a_python_question_waits_beyond_the_program_time_limit() {
    let mut config = swage_config::ResolvedConfig::default();
    config.runtime.tools.permissions.require_approval.clear();
    config.sandbox.enabled = false;
    let fixture = fixture_with_package(
        swage_storage::fixtures::FIXTURE_AGENT_ID,
        config,
        Package {
            name: "reply-paths",
            manifest: PATHS_MANIFEST,
            script: PATHS_SCRIPT,
            tools: vec![python_tool_within(1)],
        },
        |_| async {},
    )
    .await;
    remember_tool(&fixture, "python_execute").await;
    remember_tool(&fixture, "file_write").await;
    let outside = tempfile::tempdir().unwrap();
    let destination = outside.path().join("file.txt");
    let (events, mut listened) = tokio::sync::mpsc::unbounded_channel();
    fixture
        .state
        .listen_to_session(fixture.session_id, events)
        .await;
    let program = format!(
        "swage.write_file({:?}, 'x')\nprint('written')",
        destination.to_str().unwrap()
    );
    let state = fixture.state.clone();
    let call = call_for(&fixture, fixture.reply_id, "run_python", 1, Some(&program));
    let pressed = tokio::spawn(async move { invoke(&state, &RouteCaller::default(), call).await });
    let (approval_id, _, subject, _) = super::tests::next_question(&mut listened).await;
    assert!(
        matches!(subject, QuestionSubject::Location { .. }),
        "{subject:?}"
    );
    tokio::time::sleep(std::time::Duration::from_millis(2500)).await;
    assert!(
        !pressed.is_finished(),
        "the action still waits on the person"
    );
    super::tests::answer_question(
        &fixture,
        approval_id,
        swage_protocol::client::approval::ApprovalDecisionValue::Approved,
        swage_protocol::client::question::AnswerScope::Once,
    )
    .await;
    let ran = pressed.await.unwrap().expect("the program finishes");
    assert!(ran.message.contains("written"), "{}", ran.message);
    assert_eq!(std::fs::read_to_string(&destination).unwrap(), "x");
    let events = fixture.storage.list_audit_events().await.unwrap();
    let invoked = events
        .iter()
        .find(|event| event.event_kind == "plugin_reply_control_invoked")
        .expect("the action's account");
    let child = invoked.metadata["tool_calls"]
        .as_array()
        .unwrap()
        .iter()
        .find(|call| call["tool"] == "file_write")
        .expect("the program's call is in the account")
        .clone();
    assert_eq!(child["status"], "success");
    assert!(events.iter().any(|event| {
        event.event_kind == "plugin_reply_control_call_settled"
            && event.metadata["call_id"] == child["call_id"]
    }));
}

/// Where what runs an action's call ends first — its task dropped while a
/// question waits — the question is expired and its listeners told, and the
/// call is settled as an error and kept in the action's account.
#[tokio::test(flavor = "multi_thread")]
async fn an_abandoned_call_and_its_question_reach_an_end() {
    use swage_storage::ApprovalStore;

    let fixture = super::tests::fixture_with(
        swage_storage::fixtures::FIXTURE_AGENT_ID,
        swage_config::ResolvedConfig::default(),
        |_| async {},
    )
    .await;
    let reply = fixture
        .storage
        .get_message(fixture.reply_id)
        .await
        .unwrap()
        .unwrap();
    let place = crate::question::question_place(&fixture.state, fixture.session_id)
        .await
        .unwrap();
    let action = Arc::new(ReplyAction::new(
        fixture
            .state
            .plugin_invocations
            .begin("reply-notes", 1, Some(fixture.session_id))
            .unwrap(),
        &reply,
        "Save to notes",
        place,
        swage_config::model::HitlConfig::default(),
        None,
    ));
    let (events, mut listened) = tokio::sync::mpsc::unbounded_channel();
    fixture
        .state
        .listen_to_session(fixture.session_id, events)
        .await;
    let running = tokio::spawn({
        let (action, state) = (Arc::clone(&action), fixture.state.clone());
        async move {
            let storage = Arc::clone(&state.storage);
            action
                .call(&storage, None, "file_write", &json!({}), |_, _, _| async {
                    let answer = action
                        .ask(
                            &state,
                            action::ActionQuestion {
                                agent_id: swage_storage::fixtures::FIXTURE_AGENT_ID,
                                subject: QuestionSubject::ToolCall {
                                    tool: "file_write".into(),
                                    action: None,
                                },
                                tool_name: Some("file_write".into()),
                                tool_arguments: None,
                                prompt: "Run tool: file_write".into(),
                                context: Some(json!({ "destination": "notes" })),
                                each_time: false,
                                clock: None.into(),
                            },
                        )
                        .await;
                    panic!("the question is never answered: {answer:?}")
                })
                .await
        }
    });
    let (approval_id, _, _, _) = super::tests::next_question(&mut listened).await;
    running.abort();
    assert!(running.await.unwrap_err().is_cancelled());

    let expired = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            if let crate::websocket::ServerEvent::ApprovalExpired {
                approval_id: expired,
                ..
            } = listened.recv().await.expect("listening")
                && expired == approval_id
            {
                return;
            }
        }
    })
    .await;
    assert!(expired.is_ok(), "the listeners are told the question ended");
    let approval = fixture
        .storage
        .get_approval(approval_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(approval.state, swage_storage::ApprovalState::Expired);
    assert!(approval.prompt.starts_with("Save to notes — "));
    assert_eq!(
        approval.context,
        Some(json!({ "plugin": "reply-notes", "tool_question": { "destination": "notes" } }))
    );
    let calls = action.take_calls();
    assert_eq!(calls.len(), 1);
    let call = serde_json::to_value(&calls[0]).unwrap();
    assert_eq!(call["status"], "cancelled");
    let settled = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let events = fixture.storage.list_audit_events().await.unwrap();
            if events.iter().any(|event| {
                event.event_kind == "plugin_reply_control_call_settled"
                    && event.metadata["call_id"] == call["call_id"]
                    && event.metadata["status"] == "cancelled"
            }) {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(settled.is_ok(), "the call's settlement is written");
}

/// A Python program whose call is interrupted — its location question ran
/// out under the interrupt policy — is ended with the action: catching the
/// failure buys it nothing, and nothing it would do afterwards happens.
#[tokio::test(flavor = "multi_thread")]
async fn an_interrupt_ends_a_python_program_that_catches_its_failed_call() {
    let mut config = swage_config::ResolvedConfig::default();
    config.runtime.tools.permissions.require_approval.clear();
    config.sandbox.enabled = false;
    config.runtime.hitl.timeout = Some(1);
    config.runtime.hitl.timeout_policy = swage_core::ApprovalTimeoutPolicy::Interrupt;
    let fixture = fixture_with_package(
        swage_storage::fixtures::FIXTURE_AGENT_ID,
        config,
        Package {
            name: "reply-tools",
            manifest: TOOLS_MANIFEST,
            script: TOOLS_SCRIPT,
            tools: vec![python_tool()],
        },
        |_| async {},
    )
    .await;
    let outside = tempfile::tempdir().unwrap();
    let asked = outside.path().join("asked.txt");
    let marker = tempfile::tempdir().unwrap();
    let after = marker.path().join("after.txt");
    let program = format!(
        "import time\n\
         try:\n    swage.write_file({asked:?}, 'x')\n\
         except swage.ToolError:\n    pass\n\
         time.sleep(1)\n\
         open({after:?}, 'w').write('ran on')\n\
         print('carried on')",
        asked = asked.to_str().unwrap(),
        after = after.to_str().unwrap(),
    );
    let error = invoke(
        &fixture.state,
        &RouteCaller::default(),
        call_for(&fixture, fixture.reply_id, "run_python", 1, Some(&program)),
    )
    .await
    .expect_err("the interrupt ends the action");
    assert!(
        matches!(&error, ReplyControlError::Failed(message) if message.contains("interrupted")),
        "{error}"
    );
    tokio::time::sleep(std::time::Duration::from_millis(2500)).await;
    assert!(!after.exists(), "the program ran on after the interrupt");
    assert!(!asked.exists());

    let events = fixture.storage.list_audit_events().await.unwrap();
    let invoked = events
        .iter()
        .find(|event| event.event_kind == "plugin_reply_control_invoked")
        .expect("the action's account");
    assert_eq!(invoked.metadata["outcome"], "interrupted");
    let program_call = invoked.metadata["tool_calls"]
        .as_array()
        .unwrap()
        .iter()
        .find(|call| call["tool"] == "python_execute")
        .expect("the program's call is in the account")
        .clone();
    assert_eq!(program_call["status"], "cancelled");
    assert!(
        events.iter().any(|event| {
            event.event_kind == "plugin_reply_control_call_settled"
                && event.metadata["call_id"] == program_call["call_id"]
                && event.metadata["status"] == "cancelled"
        }),
        "the program's call is settled before the action's account"
    );
}

/// A question with no timer does not hold a gateway shutdown open: the
/// shutdown ends the action, the question is expired and its listeners
/// told, and the drain completes with the action's account written.
#[tokio::test(flavor = "multi_thread")]
async fn shutdown_ends_an_action_waiting_on_an_untimed_question() {
    let fixture = persistent_fixture(swage_config::ResolvedConfig::default()).await;
    let (events, mut listened) = tokio::sync::mpsc::unbounded_channel();
    fixture
        .state
        .listen_to_session(fixture.session_id, events)
        .await;
    let state = fixture.state.clone();
    let call = call_for(&fixture, fixture.reply_id, "write_then_read", 1, None);
    let pressed = tokio::spawn(async move { invoke(&state, &RouteCaller::default(), call).await });
    let (approval_id, _, _, _) = super::tests::next_question(&mut listened).await;
    let question = fixture
        .storage
        .get_approval(approval_id)
        .await
        .unwrap()
        .unwrap();
    assert!(
        question.prompt.starts_with("Write then read — "),
        "{}",
        question.prompt
    );
    assert!(
        question.timeout_at.is_none(),
        "the question waits until answered"
    );

    fixture.state.plugin_invocations.stop();
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        fixture.state.plugin_invocations.drained(),
    )
    .await
    .expect("shutdown drains the waiting action");

    let error = pressed.await.unwrap().expect_err("the action was stopped");
    assert!(
        matches!(&error, ReplyControlError::Failed(message) if message.contains("shutting down")),
        "{error}"
    );
    let question = fixture
        .storage
        .get_approval(approval_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(question.state, swage_storage::ApprovalState::Expired);
    let mut told = false;
    while let Ok(event) = listened.try_recv() {
        told |= matches!(
            event,
            crate::websocket::ServerEvent::ApprovalExpired { approval_id: expired, .. }
                if expired == approval_id
        );
    }
    assert!(told, "the listeners are told the question ended");
    let events = fixture.storage.list_audit_events().await.unwrap();
    let invoked = events
        .iter()
        .find(|event| event.event_kind == "plugin_reply_control_invoked")
        .expect("the action's account is written before the drain ends");
    assert_eq!(invoked.metadata["outcome"], "interrupted");
    assert!(
        !events
            .iter()
            .any(|event| event.event_kind == "plugin_completion"),
        "the stopped handler reaches nothing more"
    );
}

/// A control's call handed to execution as a replacement that then fails
/// there keeps the replacement in its settlement and the action's account:
/// it ran, so it is not settled as a call refused before it ran.
#[tokio::test(flavor = "multi_thread")]
async fn a_control_call_that_fails_in_execution_keeps_what_it_ran_as() {
    use swage_protocol::client::conversation::ToolExecution;

    let fixture = super::tests::fixture_with(
        swage_storage::fixtures::FIXTURE_AGENT_ID,
        swage_config::ResolvedConfig::default(),
        |_| async {},
    )
    .await;
    let reply = fixture
        .storage
        .get_message(fixture.reply_id)
        .await
        .unwrap()
        .unwrap();
    let place = crate::question::question_place(&fixture.state, fixture.session_id)
        .await
        .unwrap();
    let action = ReplyAction::new(
        fixture
            .state
            .plugin_invocations
            .begin("reply-notes", 1, Some(fixture.session_id))
            .unwrap(),
        &reply,
        "Save to notes",
        place,
        swage_config::model::HitlConfig::default(),
        None,
    );
    let storage = Arc::clone(&fixture.state.storage);
    let ran_as = json!({ "tool": "file_read", "arguments": { "path": "b" } });
    let failed = action
        .call(
            &storage,
            None,
            "file_read",
            &json!({ "path": "a", "unread": true }),
            |_, admission, _| async move {
                admission
                    .hand_over("file_read", &json!({ "path": "b" }))
                    .await;
                Err(action::DispatchFailure {
                    failure: swage_plugin::HostCallFailure {
                        name: "ToolError".into(),
                        message: "the read failed".into(),
                    },
                    execution: ToolExecution::failed(),
                })
            },
        )
        .await;
    assert!(failed.is_err());

    let events = fixture.storage.list_audit_events().await.unwrap();
    let settled = events
        .iter()
        .find(|event| event.event_kind == "plugin_reply_control_call_settled")
        .expect("the call's settlement");
    assert_eq!(settled.metadata["status"], "error");
    assert_eq!(settled.metadata["admitted_as"], ran_as);
    let account = action.take_calls();
    assert_eq!(
        serde_json::to_value(&account).unwrap()[0]["admitted_as"],
        ran_as
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reply_tool_without_a_listed_action_offers_only_the_stored_once_answer() {
    use swage_protocol::client::approval::ApprovalDecisionValue;
    use swage_protocol::client::question::AnswerScope;

    // Reply controls call gateway tools through the session dispatcher.
    struct ActionProbe;

    #[async_trait]
    impl crate::tool::Tool for ActionProbe {
        fn name(&self) -> &str {
            "reply_fixture_action"
        }

        fn description(&self) -> &str {
            "Read the fixture."
        }

        fn parameters(&self) -> Value {
            json!({
                "type": "object",
                "required": ["operation"],
                "properties": {"operation": {"enum": ["read"]}},
            })
        }

        fn approval_action_argument(&self) -> Option<&str> {
            Some("operation")
        }

        async fn execute(
            &self,
            _: Value,
            _: &dyn swage_tool::context::ToolContext,
        ) -> Result<Value, swage_core::ToolError> {
            panic!("schema must refuse before execution");
        }
    }

    let mut config = swage_config::ResolvedConfig::default();
    config.runtime.tools.permissions.allow = vec!["*".into()];
    config.runtime.tools.permissions.require_approval.push(
        swage_config::RequireApprovalEntry::Simple("reply_fixture_action".into()),
    );
    let fixture = fixture_with_package(
        swage_storage::fixtures::FIXTURE_AGENT_ID,
        config,
        Package {
            name: "reply-questions",
            manifest: r#"
                name = "reply-questions"
                version = "1.0.0"
                description = "Ask about a call made from a reply."
                script = "plugin.js"
                grants = ["tools"]

                [[provides.reply_controls]]
                name = "ask"
                label = "Ask"
                text_label = "Operation"

            "#,
            script: r#"
                swage.provide.replyControl("ask", async ({text}) => {
                    await swage.callTool("reply_fixture_action", text === "missing" ? {} : {operation: text});
                    return {message: "unexpected result"};
                });
            "#,
            tools: Vec::new(),
        },
        |_| async {},
    ).await;
    fixture
        .state
        .replace_tool_dispatcher(swage_tool::dispatch::ToolDispatcher::allow_all([Arc::new(
            ActionProbe,
        )
            as Arc<dyn crate::tool::Tool>]));
    let (events, mut listened) = tokio::sync::mpsc::unbounded_channel();
    fixture
        .state
        .listen_to_session(fixture.session_id, events)
        .await;

    for (operation, refusal) in [
        ("missing", "missing required field 'operation'"),
        ("unlisted", "is not one of"),
    ] {
        let state = fixture.state.clone();
        let call = call_for(&fixture, fixture.reply_id, "ask", 1, Some(operation));
        let mut pressed =
            tokio::spawn(async move { invoke(&state, &RouteCaller::default(), call).await });
        let next_question = async {
            loop {
                if let crate::websocket::ServerEvent::ApprovalRequired {
                    approval_id,
                    offered,
                    ..
                } = listened.recv().await.expect("listening")
                {
                    break (approval_id, offered);
                }
            }
        };
        let (id, offered) = tokio::select! {
            question = tokio::time::timeout(std::time::Duration::from_secs(10), next_question) => {
                question.expect("the question reaches the conversation")
            }
            result = &mut pressed => panic!("reply action ended before asking: {result:?}"),
        };
        let approval = fixture.storage.get_approval(id).await.unwrap().unwrap();
        assert_eq!(approval.offered, vec![AnswerScope::Once]);
        assert_eq!(offered, approval.offered);
        super::tests::answer_question(&fixture, id, ApprovalDecisionValue::Approved, offered[0])
            .await;
        let error = pressed.await.unwrap().expect_err("schema refuses the call");
        assert!(error.to_string().contains(refusal), "{error}");
        let approval = fixture.storage.get_approval(id).await.unwrap().unwrap();
        assert_eq!(approval.state, swage_storage::ApprovalState::Approved);
    }
}

/// A control's calls read the folders of the session's active skills, as a
/// turn of the session reads them, without asking about the location.
#[tokio::test(flavor = "multi_thread")]
async fn a_control_reads_the_folders_of_the_sessions_active_skills() {
    use swage_storage::TopicStore;

    let mut config = swage_config::ResolvedConfig::default();
    config.runtime.tools.permissions.require_approval.clear();
    let fixture = fixture_with_package(
        swage_storage::fixtures::FIXTURE_AGENT_ID,
        config,
        Package {
            name: "reply-skill-files",
            manifest: r#"
                name = "reply-skill-files"
                version = "1.0.0"
                description = "Read a file for a reply."
                script = "plugin.js"
                grants = ["tools"]

                [[provides.reply_controls]]
                name = "read_file"
                label = "Read a file"
                text_label = "Path"
            "#,
            script: r#"
                swage.provide.replyControl("read_file", async ({ text }) => {
                  const result = await swage.callTool("file_read", { path: text });
                  return { message: JSON.stringify(result) };
                });
            "#,
            tools: Vec::new(),
        },
        |_| async {},
    )
    .await;
    let skill = fixture.state.config_root.join("skills/house-style");
    std::fs::create_dir_all(&skill).unwrap();
    std::fs::write(
        skill.join("SKILL.md"),
        "---\ndescription: Write in the house style\n---\n\nRead reference.md.",
    )
    .unwrap();
    let reference = skill.join("reference.md");
    std::fs::write(&reference, "Prefer short sentences.").unwrap();
    let scope = fixture.storage.general_scope().await.unwrap().location();
    let available = crate::skill::discover_available_for_scope(
        &fixture.state.config_root,
        &scope,
        Some(swage_storage::fixtures::FIXTURE_AGENT_ID),
        &fixture.state.skill_switches.current(),
    );
    crate::skill::SkillManager::activate(
        fixture.session_id,
        "house-style",
        &available,
        fixture.storage.as_ref(),
        &swage_context::tokeniser::TiktokenTokeniser::new("gpt-4o"),
    )
    .await
    .expect("the skill activates");

    let read = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        invoke(
            &fixture.state,
            &RouteCaller::default(),
            call_for(
                &fixture,
                fixture.reply_id,
                "read_file",
                1,
                Some(reference.to_str().unwrap()),
            ),
        ),
    )
    .await
    .expect("the read asks nothing")
    .expect("the control runs");
    assert!(
        read.message.contains("Prefer short sentences."),
        "{}",
        read.message
    );
}

/// A call that ran and failed hands back the result its tool returned with
/// the failure — a failed command's output — as a reply action's Python
/// program is promised it in `swage.ToolError.result`.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_call_keeps_the_result_its_tool_returned() {
    use swage_protocol::client::conversation::ToolExecution;

    let fixture = super::tests::fixture_with(
        swage_storage::fixtures::FIXTURE_AGENT_ID,
        swage_config::ResolvedConfig::default(),
        |_| async {},
    )
    .await;
    let reply = fixture
        .storage
        .get_message(fixture.reply_id)
        .await
        .unwrap()
        .unwrap();
    let place = crate::question::question_place(&fixture.state, fixture.session_id)
        .await
        .unwrap();
    let action = ReplyAction::new(
        fixture
            .state
            .plugin_invocations
            .begin("reply-notes", 1, Some(fixture.session_id))
            .unwrap(),
        &reply,
        "Save to notes",
        place,
        swage_config::model::HitlConfig::default(),
        None,
    );
    let storage = Arc::clone(&fixture.state.storage);
    let command = json!({ "output": "half written", "exit_code": 1, "success": false });
    let failed = action
        .call_keeping_result(
            &storage,
            None,
            "shell",
            &json!({ "command": "x" }),
            |_, _, _| {
                let command = command.clone();
                async move {
                    Ok(swage_tool::output::ToolOutput {
                        execution: ToolExecution::failed(),
                        result: command,
                        cost: None,
                        duration: std::time::Duration::ZERO,
                        raw: None,
                        delivered: false,
                    })
                }
            },
        )
        .await
        .expect_err("a failed command is a failure");
    assert_eq!(failed.result, Some(command));
    assert_eq!(failed.failure.name, "ToolError");
}

/// Stopping a reply action waits, within the time a stop allows, for a call
/// that attends its stop to answer, and keeps the result it answers with:
/// the output a stopped command had printed. A call that attends nothing is
/// given up at once.
#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_action_keeps_what_its_call_answered() {
    use swage_protocol::client::conversation::ToolExecution;

    let fixture = super::tests::fixture_with(
        swage_storage::fixtures::FIXTURE_AGENT_ID,
        swage_config::ResolvedConfig::default(),
        |_| async {},
    )
    .await;
    let reply = fixture
        .storage
        .get_message(fixture.reply_id)
        .await
        .unwrap()
        .unwrap();
    let place = crate::question::question_place(&fixture.state, fixture.session_id)
        .await
        .unwrap();
    let action = Arc::new(ReplyAction::new(
        fixture
            .state
            .plugin_invocations
            .begin("reply-notes", 1, Some(fixture.session_id))
            .unwrap(),
        &reply,
        "Save to notes",
        place,
        swage_config::model::HitlConfig::default(),
        None,
    ));
    let storage = Arc::clone(&fixture.state.storage);
    let stopper = Arc::clone(&action);
    let stopping = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        stopper.lifetime.interrupt("the action was stopped".into());
    });
    let printed = json!({ "output": "half written", "partial": true });
    let stopped = action
        .call_keeping_result(
            &storage,
            None,
            "shell",
            &json!({ "command": "x" }),
            |_, _, stop| {
                let printed = printed.clone();
                async move {
                    let mut attended = stop.attend();
                    attended.raised().await;
                    // Answer part-way through the window, as a stopped
                    // command does once it has collected its output.
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    Ok(swage_tool::output::ToolOutput {
                        execution: ToolExecution::cancelled(true),
                        result: printed,
                        cost: None,
                        duration: std::time::Duration::ZERO,
                        raw: None,
                        delivered: false,
                    })
                }
            },
        )
        .await
        .expect_err("a stopped command is a failure");
    stopping.await.unwrap();
    assert_eq!(stopped.result, Some(printed));
    let accounted = action.take_calls();
    assert_eq!(
        serde_json::to_value(&accounted[0]).unwrap()["status"],
        "cancelled",
        "a stopped call is accounted as stopped"
    );
    let settled = fixture.storage.list_audit_events().await.unwrap();
    assert!(
        settled.iter().any(|event| {
            event.event_kind == "plugin_reply_control_call_settled"
                && event.metadata["status"] == "cancelled"
        }),
        "a stopped call is settled as stopped"
    );

    let started = tokio::time::Instant::now();
    let abandoned = action
        .call_keeping_result(
            &storage,
            None,
            "shell",
            &json!({ "command": "y" }),
            |_, _, _| std::future::pending(),
        )
        .await
        .expect_err("a call after the stop does not finish");
    assert_eq!(abandoned.failure.name, "InterruptedError");
    assert_eq!(abandoned.result, None);
    assert!(started.elapsed() < swage_tool::call_stop::STOP_ANSWER_WAIT);
}

/// A call whose handover becomes ready together with the action's stop is
/// given up without being polled on into its execution.
#[tokio::test(flavor = "multi_thread")]
async fn a_handover_ready_with_the_actions_stop_runs_nothing() {
    let fixture = super::tests::fixture_with(
        swage_storage::fixtures::FIXTURE_AGENT_ID,
        swage_config::ResolvedConfig::default(),
        |_| async {},
    )
    .await;
    let reply = fixture
        .storage
        .get_message(fixture.reply_id)
        .await
        .unwrap()
        .unwrap();
    let place = crate::question::question_place(&fixture.state, fixture.session_id)
        .await
        .unwrap();
    let action = ReplyAction::new(
        fixture
            .state
            .plugin_invocations
            .begin("reply-notes", 1, Some(fixture.session_id))
            .unwrap(),
        &reply,
        "Save to notes",
        place,
        swage_config::model::HitlConfig::default(),
        None,
    );
    let storage = Arc::clone(&fixture.state.storage);
    let (release, released) = tokio::sync::oneshot::channel::<()>();
    let ran = std::sync::atomic::AtomicBool::new(false);
    let waiting = std::sync::atomic::AtomicBool::new(false);
    let arguments = json!({ "command": "x" });
    let mut call = Box::pin(action.call_keeping_result(
        &storage,
        None,
        "shell",
        &arguments,
        |_, _, _| async {
            waiting.store(true, std::sync::atomic::Ordering::SeqCst);
            released.await.unwrap();
            ran.store(true, std::sync::atomic::Ordering::SeqCst);
            Err(HostCallFailure {
                name: "ToolError".into(),
                message: "ran".into(),
            }
            .into())
        },
    ));
    // Polled until the call waits on its handover.
    let pending = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if futures::poll!(call.as_mut()).is_pending()
                && waiting.load(std::sync::atomic::Ordering::SeqCst)
            {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await;
    assert!(pending.is_ok(), "the call reaches its handover");
    action.lifetime.interrupt("the action was stopped".into());
    release.send(()).unwrap();
    let stopped = call.await.expect_err("the stopped call does not finish");
    assert_eq!(stopped.failure.name, "InterruptedError");
    assert!(
        !ran.load(std::sync::atomic::Ordering::SeqCst),
        "the call ran after the stop"
    );
}

/// A call whose settlement is being written when what runs it ends is
/// settled with the outcome it returned, and accounted for once.
#[tokio::test(flavor = "multi_thread")]
async fn a_call_dropped_while_its_settlement_is_written_keeps_its_outcome() {
    use swage_protocol::client::conversation::ToolExecution;

    let fixture = super::tests::fixture_with(
        swage_storage::fixtures::FIXTURE_AGENT_ID,
        swage_config::ResolvedConfig::default(),
        |_| async {},
    )
    .await;
    let reply = fixture
        .storage
        .get_message(fixture.reply_id)
        .await
        .unwrap()
        .unwrap();
    let place = crate::question::question_place(&fixture.state, fixture.session_id)
        .await
        .unwrap();
    let action = ReplyAction::new(
        fixture
            .state
            .plugin_invocations
            .begin("reply-notes", 1, Some(fixture.session_id))
            .unwrap(),
        &reply,
        "Save to notes",
        place,
        swage_config::model::HitlConfig::default(),
        None,
    );
    let mock = Arc::new(crate::test_support::MockStorage::new());
    let storage: Arc<dyn swage_storage::Storage> = mock.clone();
    let (release, released) = tokio::sync::oneshot::channel::<()>();
    let arguments = json!({ "command": "x" });
    let mut call = Box::pin(action.call_keeping_result(
        &storage,
        Some("call_program"),
        "shell",
        &arguments,
        |_, _, _| async move {
            released.await.unwrap();
            Ok(swage_tool::output::ToolOutput {
                execution: ToolExecution::cancelled(true),
                result: json!({ "output": "half written", "partial": true }),
                cost: None,
                duration: std::time::Duration::ZERO,
                raw: None,
                delivered: false,
            })
        },
    ));
    assert!(futures::poll!(call.as_mut()).is_pending(), "the call runs");
    let held = mock.db.lock().await;
    release.send(()).unwrap();
    assert!(
        futures::poll!(call.as_mut()).is_pending(),
        "the settlement write waits"
    );
    drop(call);
    drop(held);

    let settled = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let events = swage_storage::store::AuditStore::list_audit_events(mock.as_ref())
                .await
                .unwrap();
            if let Some(event) = events
                .into_iter()
                .find(|event| event.event_kind == "plugin_reply_control_call_settled")
            {
                return event;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the call's settlement is written");
    assert_eq!(settled.metadata["status"], "cancelled");
    assert_eq!(settled.metadata["result"]["output"], "half written");
    let accounted = action.take_calls();
    assert_eq!(accounted.len(), 1);
    assert_eq!(
        serde_json::to_value(&accounted[0]).unwrap()["result"]["output"],
        "half written"
    );
}

/// A control an agent runs in a conversation that is not its own, by either
/// way of naming one: a workflow it starts itself, with no turn, is known
/// for the agent's, and what the conversation does afterwards is not.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_an_agents_control_starts_is_that_agents() {
    use crate::config_change::AgentCaller;
    use swage_storage::store::{SessionStore, TopicStore, WorkflowStore};

    let mut config = swage_config::ResolvedConfig::default();
    config.runtime.tools.permissions.require_approval.clear();
    let fixture = fixture_with_package(
        swage_storage::fixtures::FIXTURE_AGENT_ID,
        config,
        Package {
            name: "run-starter",
            manifest: r#"
                name = "run-starter"
                version = "1.0.0"
                description = "Start a workflow from a reply."
                script = "plugin.js"
                grants = ["tools"]

                [[provides.reply_controls]]
                name = "start_run"
                label = "Start a run"
            "#,
            script: r#"
                swage.provide.replyControl("start_run", async () => {
                  const run = await swage.callTool("workflow_run", {
                    source: 'export const meta = { name: "waits" }; await wait({ timerMs: 600000 }); return 1;',
                  });
                  return { message: run.id };
                });
            "#,
            tools: Vec::new(),
        },
        |_| async {},
    )
    .await;
    let state = &fixture.state;
    let topic = fixture.storage.general_scope().await.unwrap();
    let agents_session = fixture
        .storage
        .create_session(swage_storage::fixtures::new_session(topic.id))
        .await
        .unwrap()
        .id;
    let agent: RouteCaller = AgentCaller {
        tool: "conversation_turn",
        session_id: agents_session,
        agent_id: "gateway".into(),
        turn_id: None,
        access: Some(Arc::new(crate::turn::TurnAccess::for_tests(
            state,
            agents_session,
            swage_protocol::client::permission::PermissionPreset::Workspace,
        ))),
        reply_control: None,
    }
    .into();
    let person = RouteCaller::default();

    let mut started = Vec::new();
    for caller in [&agent, &person] {
        let private = invoke(
            state,
            caller,
            call_for(&fixture, fixture.reply_id, "start_run", 1, None),
        )
        .await
        .expect("the control runs");
        let offer = list_offered(state, fixture.session_id)
            .await
            .unwrap()
            .controls
            .remove(0);
        let offered = invoke_offered(
            state,
            caller,
            fixture.session_id,
            fixture.reply_id,
            &offer.function,
            InvokeOfferedReplyControlRequest {
                binding: offer.binding,
                text: None,
            },
        )
        .await
        .expect("the offered control runs");
        started.push([private, offered].map(|ran| ran.message.parse::<Uuid>().expect("a run id")));
    }

    for (runs, agents) in started.into_iter().zip([true, false]) {
        for id in runs {
            let run = fixture
                .storage
                .get_workflow_run(id)
                .await
                .unwrap()
                .expect("the run");
            assert_eq!(run.dispatching_session_id, Some(fixture.session_id));
            let behind = crate::work_behind::of_run(state, &run).await.unwrap();
            assert_eq!(behind.sessions.contains(&agents_session), agents);
            assert_eq!(
                crate::stand_in::refuse_own_run(state, &agent, &run)
                    .await
                    .is_err(),
                agents,
                "only the run its control started is its own to be kept from"
            );
        }
    }
    let stood_in: Vec<_> = fixture
        .storage
        .list_audit_events()
        .await
        .unwrap()
        .into_iter()
        .filter(|event| event.event_kind == crate::stand_in::EVENT_KIND)
        .collect();
    assert_eq!(
        stood_in.len(),
        2,
        "the agent's two and none of the person's"
    );
    let mut operations: Vec<_> = stood_in
        .iter()
        .map(|act| act.metadata["action"].as_str().unwrap())
        .collect();
    operations.sort_unstable();
    assert_eq!(
        operations,
        ["invoke_offered_reply_control", "invoke_reply_control"],
        "each act is recorded as the operation that did it"
    );
    for act in stood_in {
        assert_eq!(act.entity_id, fixture.reply_id.to_string());
        assert_eq!(act.metadata["agent_session_id"], json!(agents_session));
        assert_eq!(act.metadata["detail"]["control"], "run-starter/start_run");
    }

    // The control does no more for an agent than the agent may do itself:
    // what it changes waits for the person where the agent's own calls do.
    fixture
        .storage
        .set_session_permission_preset(agents_session, crate::test_support::ASKS_BEFORE_CHANGES)
        .await
        .unwrap();
    let agent: RouteCaller = crate::config_change::AgentCaller {
        access: Some(Arc::new(crate::turn::TurnAccess::for_tests(
            state,
            agents_session,
            crate::test_support::ASKS_BEFORE_CHANGES,
        ))),
        ..agent.agent().unwrap().clone()
    }
    .into();
    let start = || call_for(&fixture, fixture.reply_id, "start_run", 1, None);
    let (events, mut listened) = tokio::sync::mpsc::unbounded_channel();
    state.listen_to_session(fixture.session_id, events).await;
    let says_no = async {
        let (approval_id, ..) = super::tests::next_question(&mut listened).await;
        super::tests::answer_question(
            &fixture,
            approval_id,
            swage_protocol::client::approval::ApprovalDecisionValue::Rejected,
            swage_protocol::client::question::AnswerScope::Once,
        )
        .await;
    };
    let within = std::time::Duration::from_secs(30);
    let asked = async { tokio::join!(invoke(state, &agent, start()), says_no) };
    let (refused, ()) = Box::pin(tokio::time::timeout(within, asked))
        .await
        .expect("the person is asked about the agent's run");
    refused.expect_err("the person did not let the agent start a run");
    tokio::select! {
        ran = invoke(state, &person, start()) => {
            ran.expect("the person's own press does as before");
        }
        asked = super::tests::next_question(&mut listened) => {
            panic!("the person was asked about their own press: {asked:?}")
        }
    }
}

/// An agent stopped while its control waits stops the control with it, and
/// the record says so.
#[tokio::test(flavor = "multi_thread")]
async fn a_control_stops_with_the_agent_that_ran_it() {
    use swage_storage::store::{SessionStore, TopicStore};

    let fixture = persistent_fixture(swage_config::ResolvedConfig::default()).await;
    let topic = fixture.storage.general_scope().await.unwrap();
    let agents_session = fixture
        .storage
        .create_session(swage_storage::fixtures::new_session(topic.id))
        .await
        .unwrap()
        .id;
    let agent: RouteCaller = crate::config_change::AgentCaller {
        tool: "conversation_turn",
        session_id: agents_session,
        agent_id: "gateway".into(),
        turn_id: None,
        access: None,
        reply_control: None,
    }
    .into();
    let (events, mut listened) = tokio::sync::mpsc::unbounded_channel();
    fixture
        .state
        .listen_to_session(fixture.session_id, events)
        .await;
    let state = fixture.state.clone();
    let call = call_for(&fixture, fixture.reply_id, "write_then_read", 1, None);
    let request = tokio::spawn(async move { invoke(&state, &agent, call).await });
    super::tests::next_question(&mut listened).await;

    request.abort();

    let invoked = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let events = fixture.storage.list_audit_events().await.unwrap();
            if let Some(event) = events
                .into_iter()
                .find(|event| event.event_kind == INVOKED_EVENT_KIND)
            {
                return event;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the control ends with its agent");
    assert_eq!(invoked.metadata["outcome"], "interrupted");
    assert_eq!(
        invoked.metadata["error"],
        "the agent that ran it was stopped"
    );
}

/// A command from a reply's button that needs a login waiting for the
/// person's yes asks the person, who pressed it and is there to answer.
#[tokio::test(flavor = "multi_thread")]
async fn a_reply_action_asks_for_the_login_its_command_needs() {
    use swage_protocol::client::approval::ApprovalDecisionValue;
    use swage_protocol::client::resource::ResourceItem;

    let _env = crate::secret::tests::with_secret_env().await;
    let mut config = swage_config::ResolvedConfig::default();
    config.runtime.tools.permissions.require_approval.clear();
    config.sandbox.enabled = false;
    let shell = crate::tool::shell::ShellTool::new(
        &config.runtime.tools,
        crate::tool::shell::ShellEnvironment::Inherited,
    );
    let fixture = fixture_with_package(
        swage_storage::fixtures::FIXTURE_AGENT_ID,
        config,
        Package {
            name: "reply-paths",
            manifest: PATHS_MANIFEST,
            script: PATHS_SCRIPT,
            tools: vec![Arc::new(shell)],
        },
        |_| async {},
    )
    .await;
    remember_tool(&fixture, "shell").await;
    fixture
        .state
        .secret_manager
        .create_secret(crate::secret::CreateSecretRequest {
            name: "bank".into(),
            material_kind: "password".into(),
            owner_kind: "operator".into(),
            backend_kind: "managed".into(),
            scope_kind: "global".into(),
            scope_id: None,
            metadata: None,
            value: Some("a-bank-password".into()),
            external_reference: None,
            details: swage_protocol::hosting::LoginDetails {
                waits_for_yes: true,
                ..Default::default()
            },
        })
        .await
        .unwrap();
    let (events, mut listened) = tokio::sync::mpsc::unbounded_channel();
    fixture
        .state
        .listen_to_session(fixture.session_id, events)
        .await;
    for (decision, runs) in [
        (ApprovalDecisionValue::Rejected, false),
        (ApprovalDecisionValue::Approved, true),
    ] {
        let state = fixture.state.clone();
        let program = "echo signed in";
        let call = call_for(&fixture, fixture.reply_id, "sign_in", 1, Some(program));
        let mut pressed =
            tokio::spawn(async move { invoke(&state, &RouteCaller::default(), call).await });
        let (approval_id, _, subject, _) = tokio::select! {
            asked = super::tests::next_question(&mut listened) => asked,
            ended = &mut pressed => panic!("ended with nobody asked: {ended:?}"),
        };
        let QuestionSubject::Resource { resource } = &subject else {
            panic!("the login is asked about: {subject:?}");
        };
        assert!(
            matches!(&resource.item, ResourceItem::Login { name, .. } if name == "bank"),
            "{resource:?}"
        );
        super::tests::answer_question(
            &fixture,
            approval_id,
            decision,
            swage_protocol::client::question::AnswerScope::Once,
        )
        .await;
        let outcome = pressed.await.unwrap();
        let ran = outcome.is_ok_and(|done| done.message.contains("signed in"));
        assert_eq!(ran, runs);
    }
}
