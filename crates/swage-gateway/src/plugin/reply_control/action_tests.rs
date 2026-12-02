//! A reply action's own effects: the stored results its thread may read,
//! and the calls a Python program it runs makes.

use std::sync::Arc;

use serde_json::json;
use swage_storage::model::{NewThread, NewToolCall, NewTurn, TurnState};
use swage_storage::store::{AuditStore, MessageStore, ThreadStore, ToolCallStore, TurnStore};
use uuid::Uuid;

use super::tests::{Package, call_for, fixture_with_package};
use super::*;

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

async fn tools_fixture(tools: Vec<Arc<dyn crate::tool::Tool>>) -> super::tests::Fixture {
    let mut config = swage_config::ResolvedConfig::default();
    config.tools.permissions.require_approval.clear();
    config.tools.python_execute.require_sandbox = false;
    fixture_with_package(
        swage_storage::fixtures::FIXTURE_AGENT_ID,
        config,
        Package {
            name: "reply-tools",
            manifest: TOOLS_MANIFEST,
            script: TOOLS_SCRIPT,
            tools,
        },
        |_| async {},
    )
    .await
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
        call_for(&fixture, fixture.reply_id, "read_result", 1, Some(&own)),
    )
    .await
    .expect("the reply's thread holds the result");
    assert_eq!(read.message, "the whole listing");

    let error = invoke(
        &fixture.state,
        call_for(&fixture, fixture.reply_id, "read_result", 1, Some(&other)),
    )
    .await
    .expect_err("another thread's result is not the action's to read");
    assert!(matches!(error, ReplyControlError::Failed(_)), "{error}");
    assert!(!error.to_string().contains("another thread's"));
}

/// A Python program a reply action runs calls tools as the action: each
/// child call is recorded before it runs and settled after, under the
/// `python_execute` call that ran it, in the action's account.
#[tokio::test(flavor = "multi_thread")]
async fn a_python_program_run_from_a_reply_action_records_its_calls_with_the_action() {
    let runtime =
        swage_python::PythonWorkerRuntime::new(swage_config::model::PythonExecuteToolConfig {
            require_sandbox: false,
            ..swage_config::model::PythonExecuteToolConfig::default()
        })
        .expect("Python worker runtime");
    let pool = swage_python::WorkerPool::new(Arc::new(runtime)).expect("worker pool");
    // The tool is built before the fixture's store exists; a reply action's
    // children are recorded in the action's account, not in this store.
    let python = crate::tool::python_execute::PythonExecuteTool::new(
        Arc::clone(pool.runtime()),
        Arc::clone(&pool),
        Arc::new(swage_storage::SqliteStorage::in_memory().unwrap())
            as Arc<dyn swage_storage::Storage>,
    );
    let fixture = tools_fixture(vec![
        Arc::new(EchoShell) as Arc<dyn crate::tool::Tool>,
        Arc::new(python) as Arc<dyn crate::tool::Tool>,
    ])
    .await;

    let program = r#"print(swage.shell("echo from python")["output"])"#;
    let ran = invoke(
        &fixture.state,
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
