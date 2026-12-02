//! The record shared by a reply action and the tools it invokes.

use std::{future::Future, sync::Mutex};

use serde_json::{Value, json};
use swage_plugin::HostCallFailure;
use swage_protocol::client::{
    conversation::ToolOutcome,
    question::{QuestionPlace, ReplyActionRef},
};
use swage_storage::{NewAuditEvent, Storage};
use swage_tool::output::ToolOutput;
use uuid::Uuid;

/// The gateway creates this after checking the reply's thread and session.
/// Questions use the session's question place and the action's invocation
/// ID. The reply's turn, when present, identifies who produced the reply.
pub(crate) struct ReplyAction {
    pub reference: ReplyActionRef,
    pub thread_id: Uuid,
    pub reply_turn_id: Option<Uuid>,
    pub place: QuestionPlace,
    plugin: String,
    calls: Mutex<Vec<RecordedCall>>,
}

#[derive(serde::Serialize)]
pub(super) struct RecordedCall {
    call_id: String,
    parent_call_id: Option<String>,
    tool: String,
    arguments: Value,
    status: &'static str,
    result: Value,
}

impl ReplyAction {
    pub(super) fn new(plugin: &str, reply: &swage_storage::Message, place: QuestionPlace) -> Self {
        Self {
            reference: ReplyActionRef {
                invocation_id: Uuid::new_v4(),
                message_id: reply.id,
            },
            thread_id: reply.thread_id,
            reply_turn_id: reply.turn_id,
            place,
            plugin: plugin.to_owned(),
            calls: Mutex::default(),
        }
    }

    /// Record intent before entering the governed dispatcher. A nested caller
    /// supplies its own call ID as the parent. Each result joins this action's
    /// account, including a refusal before the tool ran.
    pub(crate) async fn call<F>(
        &self,
        storage: &dyn Storage,
        parent_call_id: Option<&str>,
        tool: &str,
        arguments: &Value,
        dispatch: impl FnOnce(String) -> F,
    ) -> Result<Value, HostCallFailure>
    where
        F: Future<Output = Result<ToolOutput, HostCallFailure>>,
    {
        let call_id = format!("{}:{}", self.reference.invocation_id, Uuid::new_v4());
        let intent = storage
            .create_audit_event(NewAuditEvent {
                id: Uuid::new_v4().to_string(),
                session_id: Some(self.place.session_id),
                entity_kind: "plugin".to_owned(),
                entity_id: self.plugin.clone(),
                event_kind: "plugin_reply_control_call".to_owned(),
                summary: format!("Plugin {} calls {tool} from a reply control", self.plugin),
                metadata: json!({
                    "invocation_id": self.reference.invocation_id,
                    "call_id": call_id,
                    "parent_call_id": parent_call_id,
                    "tool": tool,
                    "arguments": arguments,
                }),
            })
            .await;
        let outcome = match intent {
            Ok(_) => dispatch(call_id.clone()).await,
            Err(error) => Err(HostCallFailure {
                name: "HostUnavailableError".into(),
                message: format!("'{tool}' was not run: its call could not be recorded ({error})"),
            }),
        };
        let (result, error) = match outcome {
            Ok(output) => {
                let error =
                    (output.execution.outcome != ToolOutcome::Succeeded).then(|| HostCallFailure {
                        name: "ToolError".into(),
                        message: output.result.to_string(),
                    });
                (output.result, error)
            }
            Err(error) => (Value::String(error.message.clone()), Some(error)),
        };
        self.calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(RecordedCall {
                call_id,
                parent_call_id: parent_call_id.map(str::to_owned),
                tool: tool.to_owned(),
                arguments: arguments.clone(),
                status: if error.is_some() { "error" } else { "success" },
                result: result.clone(),
            });
        match error {
            Some(error) => Err(error),
            None => Ok(result),
        }
    }

    pub(super) fn take_calls(&self) -> Vec<RecordedCall> {
        std::mem::take(&mut *self.calls.lock().unwrap_or_else(|e| e.into_inner()))
    }
}
