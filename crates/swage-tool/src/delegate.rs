//! Built-in delegate tool — triggers inter-agent delegation from within
//! the turn loop.
//!
//! When the LLM calls this tool, it returns [`ToolError::RequiresDelegation`]
//! rather than producing output directly. The agent turn loop catches this
//! error variant and orchestrates the delegation via a [`DelegationHandler`],
//! following the same pattern as `RequiresApproval` for HITL gates.

use std::borrow::Cow;

use async_trait::async_trait;
use serde_json::{Value, json};
use swage_core::{DelegateCompletionMode, ToolError};

use crate::context::ToolContext;
use crate::session_policy::CallConcurrency;
use crate::tool::Tool;

/// Tool name used for delegation — reserved in the protected namespace.
pub const DELEGATE_TOOL_NAME: &str = "delegate";

/// Tool name used to wait for detached helpers launched by this conversation.
pub const DELEGATE_WAIT_TOOL_NAME: &str = "delegate_wait";

/// Tool name used to stop one detached helper launched by this conversation.
pub const DELEGATE_STOP_TOOL_NAME: &str = "delegate_stop";

/// Built-in tool that triggers inter-agent delegation.
///
/// The tool's `execute()` never produces a result directly — it always
/// returns `RequiresDelegation`, which the agent turn loop handles by
/// running the target agent and returning its output as this tool's result.
pub struct DelegateTool;

#[async_trait]
impl Tool for DelegateTool {
    fn name(&self) -> &str {
        DELEGATE_TOOL_NAME
    }

    fn description(&self) -> &str {
        "Hand a self-contained task to another agent, a child that works on it \
         in a session of its own. The child starts from `task`. Of this \
         conversation it sees only what the installation is set to pass it, \
         which may be nothing and which no argument here changes, so `task` \
         carries everything the child needs, the background as well as the \
         job.\n\n\
         The child works in the background unless you ask otherwise: the call \
         returns at once and you carry on with your own work. You can start \
         several, in one reply or one after another, and they work at the same \
         time as each other and as you. Each child's result is brought to you \
         when it is ready: before your next step if you are still working, or \
         by starting this conversation again if you have finished your reply. \
         So you never need to poll for a result, wait for it or end your reply \
         to receive it. Where you can do nothing more until an answer comes, \
         wait for it: with `delegate_wait` for children already at work, or \
         with `completion_mode` on the call that starts the child. \
         `delegate_stop` ends a child whose work is no longer wanted.\n\n\
         The child runs on the model this conversation is on, unless its \
         task definition or the agent it runs as names a model of its own. \
         `light_work` hands a simple task to the Light work model instead, \
         where the person has chosen one.\n\n\
         A job of many agent calls that has to survive an interruption belongs \
         to `workflow_run`. Name a child to come back to it later with its \
         context intact."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "target_agent": {
                    "type": "string",
                    "description": "The agent the child runs as, by its agent definition's `id`."
                },
                "task": {
                    "type": "string",
                    "description": "The whole brief for the child: what is wanted, how the result will be judged, what to send back, and the background it needs to do it. Whatever the child has to know of this conversation is written out here: it may see none of it, and a reference to something said earlier would then mean nothing to it."
                },
                "task_definition": {
                    "type": "string",
                    "description": "Optional named task definition to apply to the child."
                },
                "skills": {
                    "type": "array",
                    "description": "Skills to activate for the child, by the names the skill catalogue lists.",
                    "items": { "type": "string" }
                },
                "child": {
                    "type": "string",
                    "description": "A name for this child. Give the same name in a later delegate call to continue with that child rather than starting a fresh one: it keeps everything it was told and did before. Its agent, model, skills, and working directory are fixed by the first call that names it. A named child takes one task at a time: a call that names one still at work returns an error and starts nothing, so give that child its next task once it has finished, and give work that should go on meanwhile to a child under another name or none."
                },
                "light_work": {
                    "type": "boolean",
                    "default": false,
                    "description": "True where the task is simple enough that a smaller model would do it as well, such as looking something up, gathering or sorting material, or an edit that needs no judgement. The child then runs on the Light work model, which the person chooses for work of this kind, in place of the model this conversation is on. Leave it out for a task that turns on judgement or whose mistakes would be hard to notice. It changes nothing where the child's task definition or the agent it runs as names a model, and nothing where the person has chosen no Light work model: the child then runs as it would without the mark, and the call is not refused for it. An agent whose definition marks its work light runs so on every call, without this. A call that continues a named child does not read it."
                },
                "completion_mode": {
                    "type": "string",
                    "enum": ["wait", "detach"],
                    "default": "detach",
                    "description": "`detach`, the default, for work that can go on beside yours: the call returns at once with references to the child's work (`delegate_message_id`, `child_session_id`, `child_thread_id`), and the child's result is brought to this conversation when it is ready. `wait` when your next step cannot be taken without the child's answer: the call returns only once the child has finished, with what it answered, and with an `incomplete_reason` where the child was cut short."
                },
                "cwd": {
                    "type": "string",
                    "description": "Working directory for the delegated worker."
                },
                "isolation": {
                    "type": "string",
                    "enum": ["worktree"],
                    "description": "Ask the runtime to provision an isolated git worktree rooted at cwd."
                },
                "elements": {
                    "type": "array",
                    "description": "Named briefing elements to compose for the delegated child.",
                    "items": { "type": "string" }
                },
                "variables": {
                    "type": "object",
                    "description": "Call-scoped string values for the delegated child's context composition.",
                    "additionalProperties": { "type": "string" }
                },
                "assembly": {
                    "type": "string",
                    "pattern": "^[a-z0-9-]+$",
                    "description": "Named context assembly to use for the delegated child."
                }
            },
            "required": ["target_agent", "task"]
        })
    }

    fn concurrency(&self, params: &Value) -> CallConcurrency {
        // Two calls to the same named child must run in order because a named
        // child takes one turn at a time; distinct named children and unnamed
        // helpers stand on their own and run alongside neighbouring calls.
        match child_name(params) {
            Some(name) => CallConcurrency::Scoped(Cow::Owned(format!("delegate:child:{name}"))),
            None => CallConcurrency::Concurrent,
        }
    }

    fn requires_device_execution(&self) -> bool {
        true
    }

    async fn execute(&self, params: Value, _ctx: &dyn ToolContext) -> Result<Value, ToolError> {
        // Parse required fields — the schema validator has already checked
        // these, but defensive parsing avoids panics if called directly.
        let target_agent_id = params
            .get("target_agent")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidParameters {
                name: DELEGATE_TOOL_NAME.to_string(),
                message: "missing required field: target_agent".to_string(),
            })?
            .to_string();

        let task = params
            .get("task")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidParameters {
                name: DELEGATE_TOOL_NAME.to_string(),
                message: "missing required field: task".to_string(),
            })?
            .to_string();

        let task_definition = params
            .get("task_definition")
            .and_then(Value::as_str)
            .map(str::to_string);
        let skills = params
            .get("skills")
            .map(|value| {
                value
                    .as_array()
                    .ok_or_else(|| ToolError::InvalidParameters {
                        name: DELEGATE_TOOL_NAME.to_string(),
                        message: "skills must be an array of strings".to_string(),
                    })?
                    .iter()
                    .map(|skill| {
                        skill.as_str().map(str::to_string).ok_or_else(|| {
                            ToolError::InvalidParameters {
                                name: DELEGATE_TOOL_NAME.to_string(),
                                message: "skills must be an array of strings".to_string(),
                            }
                        })
                    })
                    .collect::<Result<Vec<_>, _>>()
            })
            .transpose()?;
        let child = child_name(&params).map(str::to_string);
        let cwd = params
            .get("cwd")
            .and_then(Value::as_str)
            .map(str::to_string);
        let isolation = match params.get("isolation").and_then(Value::as_str) {
            None => None,
            Some("worktree") => Some(swage_protocol::client::workflow::WorkerIsolation::Worktree),
            Some(other) => {
                return Err(ToolError::InvalidParameters {
                    name: DELEGATE_TOOL_NAME.to_string(),
                    message: format!("isolation must be \"worktree\", got {other:?}"),
                });
            }
        };
        let composition =
            swage_core::DispatchContextComposition::from_payload(&params).map_err(|error| {
                ToolError::InvalidParameters {
                    name: DELEGATE_TOOL_NAME.to_string(),
                    message: format!("invalid context composition: {error}"),
                }
            })?;
        let completion_mode = parse_completion_mode(params.get("completion_mode"))?;
        let light_work = match params.get("light_work") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(light)) => *light,
            Some(other) => {
                return Err(ToolError::InvalidParameters {
                    name: DELEGATE_TOOL_NAME.to_string(),
                    message: format!("light_work must be true or false, got {other}"),
                });
            }
        };

        // Signal the agent turn loop to handle delegation.
        Err(ToolError::RequiresDelegation {
            request: Box::new(swage_core::DelegationRequest {
                name: DELEGATE_TOOL_NAME.to_string(),
                target_agent_id,
                task,
                task_definition,
                cwd,
                isolation,
                skills,
                child,
                composition: Box::new(composition),
                completion_mode,
                light_work,
            }),
        })
    }
}

/// The name a call gives its child, without the spaces around it, as
/// `delegate_wait` and `delegate_stop` read one. A blank name is none.
fn child_name(params: &Value) -> Option<&str> {
    params
        .get("child")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
}

fn parse_completion_mode(value: Option<&Value>) -> Result<DelegateCompletionMode, ToolError> {
    match value.and_then(Value::as_str).unwrap_or("detach") {
        "wait" => Ok(DelegateCompletionMode::Wait),
        "detach" => Ok(DelegateCompletionMode::Detach),
        other => Err(ToolError::InvalidParameters {
            name: DELEGATE_TOOL_NAME.to_string(),
            message: format!("completion_mode must be \"wait\" or \"detach\", got {other:?}"),
        }),
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::context::MockToolContext;
    use crate::dispatch::ToolDispatcher;

    #[tokio::test]
    async fn delegate_tool_returns_requires_delegation() {
        let tool = DelegateTool;
        let ctx = MockToolContext::new("test-agent", "session-1");
        let params = json!({
            "target_agent": "reviewer",
            "task": "Review this code for correctness"
        });

        let result = tool.execute(params, &ctx).await;
        assert!(result.is_err());

        match result.unwrap_err() {
            ToolError::RequiresDelegation { request } => {
                assert_eq!(request.target_agent_id, "reviewer");
                assert_eq!(request.task, "Review this code for correctness");
                assert_eq!(request.completion_mode, DelegateCompletionMode::Detach);
                assert!(!request.light_work, "work is not light unless marked");
            }
            other => panic!("expected RequiresDelegation, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn delegate_tool_carries_the_light_work_mark_and_refuses_a_non_boolean() {
        let tool = DelegateTool;
        let ctx = MockToolContext::new("test-agent", "session-1");
        let marked = tool
            .execute(
                json!({"target_agent": "reviewer", "task": "Count the files", "light_work": true}),
                &ctx,
            )
            .await;
        match marked.unwrap_err() {
            ToolError::RequiresDelegation { request } => assert!(request.light_work),
            other => panic!("expected RequiresDelegation, got: {other:?}"),
        }

        let refused = tool
            .execute(
                json!({"target_agent": "reviewer", "task": "Count the files", "light_work": "yes"}),
                &ctx,
            )
            .await;
        assert!(matches!(
            refused.unwrap_err(),
            ToolError::InvalidParameters { message, .. } if message.contains("light_work")
        ));
    }

    #[tokio::test]
    async fn delegate_tool_accepts_wait_and_detached_completion_modes() {
        let tool = DelegateTool;
        let ctx = MockToolContext::new("test-agent", "session-1");
        let wait_params = json!({
            "target_agent": "reviewer",
            "task": "Review synchronously",
            "completion_mode": "wait"
        });
        match tool.execute(wait_params, &ctx).await.unwrap_err() {
            ToolError::RequiresDelegation { request } => {
                assert_eq!(request.completion_mode, DelegateCompletionMode::Wait);
            }
            other => panic!("expected RequiresDelegation, got: {other:?}"),
        }

        let params = json!({
            "target_agent": "reviewer",
            "task": "Review independently",
            "completion_mode": "detach"
        });

        let result = tool.execute(params, &ctx).await;

        match result.unwrap_err() {
            ToolError::RequiresDelegation { request } => {
                assert_eq!(request.completion_mode, DelegateCompletionMode::Detach);
            }
            other => panic!("expected RequiresDelegation, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn delegate_tool_forwards_cwd_and_worktree_isolation() {
        let result = DelegateTool
            .execute(
                json!({
                    "target_agent": "reviewer",
                    "task": "Review independently",
                    "skills": ["code-review"],
                    "cwd": "/repo",
                    "isolation": "worktree"
                }),
                &MockToolContext::new("test-agent", "session-1"),
            )
            .await;
        match result.unwrap_err() {
            ToolError::RequiresDelegation { request } => {
                assert_eq!(request.cwd.as_deref(), Some("/repo"));
                assert_eq!(
                    request.isolation,
                    Some(swage_protocol::client::workflow::WorkerIsolation::Worktree)
                );
                assert_eq!(request.skills, Some(vec!["code-review".into()]));
            }
            other => panic!("expected RequiresDelegation, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn delegate_tool_carries_context_composition_options() {
        let tool = DelegateTool;
        let ctx = MockToolContext::new("test-agent", "session-1");
        let result = tool
            .execute(
                json!({
                    "target_agent": "reviewer",
                    "task": "Review independently",
                    "skills": ["code-review"],
                    "elements": ["current-work"],
                    "variables": {"owner": "delegate-owner"},
                    "assembly": "focused"
                }),
                &ctx,
            )
            .await;

        match result.unwrap_err() {
            ToolError::RequiresDelegation { request } => {
                assert_eq!(
                    request.composition.elements,
                    Some(vec!["current-work".into()])
                );
                assert_eq!(
                    request
                        .composition
                        .variables
                        .as_ref()
                        .and_then(|values| values.get("owner")),
                    Some(&"delegate-owner".to_string())
                );
                assert_eq!(request.composition.assembly.as_deref(), Some("focused"));
                assert_eq!(request.skills, Some(vec!["code-review".into()]));
            }
            other => panic!("expected RequiresDelegation, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn delegate_tool_rejects_unsafe_assembly_name() {
        let tool = DelegateTool;
        let ctx = MockToolContext::new("test-agent", "session-1");
        let result = tool
            .execute(
                json!({
                    "target_agent": "reviewer",
                    "task": "Review independently",
                    "assembly": "../../outside"
                }),
                &ctx,
            )
            .await;

        assert!(matches!(
            result,
            Err(ToolError::InvalidParameters { message, .. })
                if message.contains("invalid context assembly name")
        ));
    }

    #[tokio::test]
    async fn delegate_tool_ignores_undeclared_arguments() {
        let dispatcher = ToolDispatcher::allow_all(vec![Arc::new(DelegateTool) as Arc<dyn Tool>]);
        let ctx = MockToolContext::new("test-agent", "session-1");
        let result = dispatcher
            .dispatch(
                DELEGATE_TOOL_NAME,
                json!({
                    "target_agent": "reviewer",
                    "task": "Review the requested patch",
                    "context": "This is an undeclared argument"
                }),
                &ctx,
                "test-agent",
            )
            .await;

        match result.unwrap_err() {
            ToolError::RequiresDelegation { request } => {
                assert_eq!(request.task, "Review the requested patch");
            }
            other => panic!("expected RequiresDelegation, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn delegate_tool_forwards_named_task_definition() {
        let result = DelegateTool
            .execute(
                json!({
                    "target_agent": "reviewer",
                    "task": "Review",
                    "task_definition": "strict-review"
                }),
                &MockToolContext::new("test-agent", "session-1"),
            )
            .await
            .unwrap_err();
        match result {
            ToolError::RequiresDelegation { request } => {
                assert_eq!(request.task_definition.as_deref(), Some("strict-review"))
            }
            other => panic!("expected delegation, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn delegate_tool_missing_target_returns_invalid_params() {
        let tool = DelegateTool;
        let ctx = MockToolContext::new("test-agent", "session-1");
        let params = json!({ "task": "do something" });

        let result = tool.execute(params, &ctx).await;
        assert!(matches!(
            result.unwrap_err(),
            ToolError::InvalidParameters { .. }
        ));
    }

    #[tokio::test]
    async fn delegate_tool_missing_task_returns_invalid_params() {
        let tool = DelegateTool;
        let ctx = MockToolContext::new("test-agent", "session-1");
        let params = json!({ "target_agent": "reviewer" });

        let result = tool.execute(params, &ctx).await;
        assert!(matches!(
            result.unwrap_err(),
            ToolError::InvalidParameters { .. }
        ));
    }

    #[test]
    fn delegate_tool_metadata() {
        let tool = DelegateTool;
        assert_eq!(tool.name(), "delegate");
        assert!(!tool.description().is_empty());

        let params = tool.parameters();
        assert!(params["properties"]["target_agent"].is_object());
        assert!(params["properties"]["task"].is_object());
        assert_eq!(
            params["properties"]["completion_mode"]["enum"],
            json!(["wait", "detach"])
        );
        assert_eq!(params["required"], json!(["target_agent", "task"]));
    }

    #[test]
    fn delegate_overlaps_neighbours_while_keeping_act_approval_effect() {
        use crate::session_policy::{CallConcurrency, CallEffect, SessionPolicy};
        use swage_protocol::client::permission::PermissionPreset;

        let dispatcher = ToolDispatcher::allow_all(vec![Arc::new(DelegateTool) as Arc<dyn Tool>]);
        let unnamed = swage_core::ToolCall {
            call_id: "c1".into(),
            name: DELEGATE_TOOL_NAME.into(),
            arguments: json!({"target_agent": "reviewer", "task": "Check A"}),
        };
        let named_a = swage_core::ToolCall {
            call_id: "c2".into(),
            name: DELEGATE_TOOL_NAME.into(),
            arguments: json!({"target_agent": "reviewer", "task": "Check B", "child": "alice"}),
        };
        let named_a_again = swage_core::ToolCall {
            call_id: "c4".into(),
            name: DELEGATE_TOOL_NAME.into(),
            arguments: json!({"target_agent": "reviewer", "task": "Check D", "child": "alice"}),
        };
        let named_b = swage_core::ToolCall {
            call_id: "c3".into(),
            name: DELEGATE_TOOL_NAME.into(),
            arguments: json!({"target_agent": "reviewer", "task": "Check C", "child": "bob"}),
        };

        assert_eq!(
            dispatcher.call_concurrency(&unnamed),
            CallConcurrency::Concurrent
        );
        // One helper takes its tasks in order, and different ones overlap.
        assert!(matches!(
            dispatcher.call_concurrency(&named_a),
            CallConcurrency::Scoped(_)
        ));
        assert_eq!(
            dispatcher.call_concurrency(&named_a),
            dispatcher.call_concurrency(&named_a_again)
        );
        assert_ne!(
            dispatcher.call_concurrency(&named_a),
            dispatcher.call_concurrency(&named_b)
        );
        assert_eq!(DelegateTool.effect(&unnamed.arguments), CallEffect::Act);

        let policy = SessionPolicy {
            preset: PermissionPreset::Workspace,
            ask_before_changes: true,
            sandbox_enabled: true,
            skip_questions: false,
            allow_unanswered_unattended: false,
        };
        assert!(
            policy.asks_each_time(&DelegateTool, &unnamed.arguments),
            "overlapping concurrency must not relax ask_before_changes approval"
        );
    }
}
