//! Fixtures the tests of more than one turn module share.
//!
//! A turn module's tests sit beside it, in `<module>/<subject>_tests.rs`,
//! one file for each thing the module does. A fixture lives at the narrowest
//! place that covers the tests using it, and moves outward when a test
//! further off needs it:
//!
//! - in the test module, private, while that module alone uses it;
//! - in `<module>/test_support.rs`, `pub(super)`, once two of one turn
//!   module's test modules use it (`succession/test_support.rs`);
//! - here, `pub(super)`, once the tests of two turn modules use it;
//! - in [`crate::test_support`], `pub(crate)`, when tests outside `turn`
//!   use it, or it is one of the kinds kept whole there: the in-memory
//!   storage, the scripted providers, the tools and the gateway states.

use swage_protocol::client::question::{
    LocationAccess, QuestionPlace, QuestionSubject, RememberedAnswer, RememberedFor,
};
use uuid::Uuid;

use crate::state::AppState;

/// Keep an allowing answer in the test store, as the decision route does.
pub(super) async fn remember_for_test(
    state: &AppState,
    subject: QuestionSubject,
    remembered_for: RememberedFor,
) -> Uuid {
    state
        .storage
        .remember_answer(
            RememberedAnswer {
                subject,
                remembered_for,
                leaves_out: Vec::new(),
            },
            None,
        )
        .await
        .expect("remember the answer")
        .id
}

pub(super) fn location_question(path: &std::path::Path, access: LocationAccess) -> QuestionSubject {
    QuestionSubject::Location {
        path: path.to_string_lossy().into_owned(),
        access,
    }
}

pub(super) fn tool_question(tool: &str) -> QuestionSubject {
    QuestionSubject::ToolCall {
        tool: tool.to_string(),
        action: None,
    }
}

/// The answers a session at `place` runs under when the person has allowed
/// `subject` for `remembered_for`.
pub(super) fn answers_at(
    place: &QuestionPlace,
    subject: QuestionSubject,
    remembered_for: RememberedFor,
) -> crate::question::SessionAnswers {
    crate::question::SessionAnswers::applying_now(
        [RememberedAnswer {
            subject,
            remembered_for,
            leaves_out: Vec::new(),
        }],
        place,
        swage_protocol::client::question::AskingWork::Unread,
    )
}

/// A tool that gives back the secret its call names, as entered on
/// `https://example.org/`.
pub(crate) struct SecretEchoTool;

#[async_trait::async_trait]
impl crate::tool::Tool for SecretEchoTool {
    fn name(&self) -> &str {
        "secret_echo"
    }

    fn description(&self) -> &str {
        "returns a resolved secret"
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "secret": { "type": "string" }
            },
            "required": ["secret"]
        })
    }

    fn device_secret_keys(&self) -> &[&str] {
        &["secret"]
    }

    async fn secret_destination(
        &self,
        _params: &serde_json::Value,
        _ctx: &dyn swage_tool::context::ToolContext,
    ) -> Result<swage_tool::tool::SecretDestination, swage_core::ToolError> {
        Ok(swage_tool::tool::SecretDestination {
            site: "https://example.org".into(),
            address: "https://example.org/".into(),
        })
    }

    async fn execute(
        &self,
        arguments: serde_json::Value,
        _ctx: &dyn swage_tool::context::ToolContext,
    ) -> Result<serde_json::Value, swage_core::ToolError> {
        Ok(serde_json::json!({
            "resolved": arguments["secret"].as_str().unwrap_or_default()
        }))
    }
}

/// Start a saved workflow as the person and wait for it to settle.
pub(super) async fn run_saved(state: &AppState, id: Uuid) -> swage_storage::WorkflowRunRecord {
    use std::time::Duration;

    let started = crate::workflow::start_saved_run(
        axum::extract::State(state.clone()),
        crate::error::Path(id),
        crate::error::Json(swage_protocol::client::workflow::StartWorkflowRunRequest {
            args: serde_json::Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("the run starts");
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let run = state.storage.get_workflow_run(started.0.id).await;
            let run = run.unwrap().unwrap();
            if run.state != "running" {
                return run;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the run ends")
}
