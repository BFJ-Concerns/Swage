//! How a person hears about a change to limits. A call known to change them
//! at dispatch is reviewed there. Whether one that writes a task or an agent
//! does depends on what is stored: a review of it says what it finds
//! ([`changed_by`]), and the tool asks as it runs only where the person has
//! not said yes to that ([`yes_to`]). Under No limits the person hears about
//! a completed change in their conversation.

use crate::{question::wording, state::AppState};
use serde_json::Value;
use swage_core::{GatewayError, ToolError};
use swage_protocol::client::permission::PermissionPreset;
use swage_protocol::client::{question::QuestionSubject, resource::Resource};
use swage_tool::context::ToolContext;
use swage_tool::session_policy::SessionPolicy;

/// Which tools a definition changes from and to, bound to the exact target
/// (`agent` or `task` and scope). Including `before` ensures a concurrent edit
/// that alters the prior tools invalidates an earlier yes even when `after`
/// matches.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct DefinedTools {
    pub(crate) target: Value,
    pub(crate) before: Option<Value>,
    pub(crate) after: Option<Value>,
}

impl DefinedTools {
    pub(crate) fn new(target: Value, before: Option<Value>, after: Option<Value>) -> Self {
        Self {
            target,
            before,
            after,
        }
    }

    /// This change as a call's review keeps what it is about.
    pub(crate) fn as_change(&self) -> Value {
        serde_json::json!({
            "target": self.target,
            "before": self.before,
            "after": self.after,
        })
    }
}

/// The tools a call of `tool` with `params`, made in `session_id`, would
/// leave a task or an agent with, where those are not the ones it has.
pub(crate) async fn changed_by(
    state: &AppState,
    session_id: &str,
    tool: &str,
    params: &Value,
) -> Result<Option<DefinedTools>, ToolError> {
    match (tool, session_id.parse()) {
        (super::task_definition::NAME, _) => {
            super::task_definition::changed_tools(state, params).await
        }
        (super::agent_definition::NAME, Ok(session_id)) => {
            super::agent_definition::changed_tools(state, session_id, params).await
        }
        _ => Ok(None),
    }
}

/// Have the person's yes to `changed`, what `tool` called with `params`
/// would make of the tools. Nothing is asked where they stay as they are,
/// where the yes that let the call run was to that change, or where the
/// session skips questions.
pub(crate) async fn yes_to(
    changed: Option<&DefinedTools>,
    tool: &str,
    params: &Value,
    ctx: &dyn ToolContext,
) -> Result<(), ToolError> {
    let Some(changed) = changed else {
        return Ok(());
    };
    let allowed = gateway_context(ctx).and_then(|context| context.allowed_change.as_ref());
    if allowed == Some(&changed.as_change())
        || session(ctx).is_some_and(|policy| !policy.ask_before_changes && !policy.reviews_calls())
    {
        return Ok(());
    }
    ctx.ask(swage_tool::question::ToolQuestion {
        subject: QuestionSubject::for_resource(&Resource::the_limits()),
        tool_name: tool.into(),
        arguments: params.clone(),
        prompt: format!("Approval required to execute tool: {tool}"),
        context: swage_storage::model::with_tool_call_id(None, ctx.call_id()),
        timeout_secs: None,
        timeout_policy: None,
        hook_name: None,
        under_way: None,
        gone: None,
    })
    .await
    .map_err(ToolError::before_execution)?;
    Ok(())
}

fn gateway_context(ctx: &dyn ToolContext) -> Option<&crate::tool_executor::GatewayToolContext> {
    ctx.as_any().downcast_ref()
}

fn session(ctx: &dyn ToolContext) -> Option<SessionPolicy> {
    gateway_context(ctx)
        .and_then(|context| context.call_policy())
        .map(|policy| policy.session)
}

/// Use the policy the call runs under, even if the call itself switches it.
pub(super) fn no_limits(ctx: &dyn ToolContext) -> bool {
    session(ctx).is_some_and(|policy| policy.preset == PermissionPreset::Unrestricted)
}

/// Describe the change while the definitions it replaces still exist.
/// Only a successful write delivers the notice.
pub(super) async fn notice(
    state: &AppState,
    ctx: &dyn ToolContext,
    changed: bool,
    tool: &str,
    params: &Value,
) -> Option<String> {
    if !changed || !no_limits(ctx) {
        return None;
    }
    let Ok(session) = ctx.session_id().parse() else {
        tracing::warn!(%tool, "cannot identify the conversation for a change of permissions");
        return None;
    };
    Some(wording::call_words(state, session, tool, params).await)
}

/// A failed delivery cannot turn a completed change into a failed call.
pub(super) async fn tell(state: &AppState, ctx: &dyn ToolContext, notice: Option<String>) {
    let Some(change) = notice else { return };
    let sent = async {
        let session_id = ctx.session_id().parse().map_err(|_| {
            GatewayError::ValidationError("Missing conversation for a change of permissions".into())
        })?;
        let who = wording::agent_name(state, ctx.agent_id(), session_id).await;
        let (action, details) = change.split_at(change.find('\n').unwrap_or(change.len()));
        let content =
            format!("With “No limits” selected, {who} used its access to {action}.{details}");
        let conversation =
            crate::question::notice::conversation(state, Some(session_id), None).await?;
        crate::question::notice::tell(state, conversation, content).await
    }
    .await;
    if let Err(error) = sent {
        tracing::warn!(%error, "could not tell the person what limits changed");
    }
}

/// Refuse a write whose effect on the tools is `now` another one than the
/// person was `asked` about (or approved at dispatch).
pub(crate) fn still_as_asked(
    tool: &str,
    now: Option<&DefinedTools>,
    asked: Option<&DefinedTools>,
    ctx: &dyn ToolContext,
) -> Result<(), ToolError> {
    let mismatch = now.is_some() && now != asked
        || gateway_context(ctx)
            .and_then(|context| context.allowed_change.as_ref())
            .is_some_and(|allowed| now.map(DefinedTools::as_change).as_ref() != Some(allowed));
    if mismatch {
        return Err(ToolError::InvalidParameters {
            name: tool.into(),
            message: "another change to this definition was saved meanwhile, so nothing was done"
                .into(),
        });
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod fixture {
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use swage_protocol::client::question::{AnswerScope, QuestionSubject};
    use swage_tool::question::{AskQuestion, QuestionError, ToolQuestion};

    /// A person who gives every question one answer.
    pub(crate) struct Person {
        allows: bool,
        asked: Mutex<Vec<QuestionSubject>>,
    }

    impl Person {
        pub(crate) fn who(allows: bool) -> Arc<Self> {
            Arc::new(Self {
                allows,
                asked: Mutex::default(),
            })
        }

        /// What they were asked about, in order.
        pub(crate) fn asked(&self) -> Vec<QuestionSubject> {
            self.asked.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl AskQuestion for Person {
        async fn ask(&self, question: ToolQuestion) -> Result<AnswerScope, QuestionError> {
            self.asked.lock().unwrap().push(question.subject);
            if self.allows {
                Ok(AnswerScope::Once)
            } else {
                Err(QuestionError::Rejected)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use swage_protocol::client::permission::PermissionPreset;
    use swage_tool::session_policy::{TurnAttendance, TurnCallPolicy};

    use super::fixture::Person;
    use crate::question::fixture::started;
    use crate::tool::{
        Tool, agent_definition::AgentDefinitionTool, security_settings::SecuritySettingsTool,
    };

    fn unrestricted() -> TurnCallPolicy {
        TurnCallPolicy {
            session: crate::turn::session_policy(&swage_config::ResolvedConfig {
                permission_preset: PermissionPreset::Unrestricted,
                ..Default::default()
            }),
            attendance: TurnAttendance::Attended,
            sandboxed: false,
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn no_limits_reports_a_switch_even_when_it_ends_no_limits() {
        let gateway = started().await;
        let ctx = gateway.context().with_call_policy(Some(unrestricted()));
        gateway
            .state
            .storage
            .set_session_permission_preset(
                gateway.session_id,
                PermissionPreset::Unrestricted.into(),
            )
            .await
            .unwrap();
        let tool = crate::tool::resource::resource_tools()
            .into_iter()
            .find(|tool| tool.name() == "conversation")
            .unwrap();
        let switch = |preset: &str| {
            json!({
                "operation": "switch_permission_preset",
                "path": {"id": gateway.session_id},
                "body": {"preset": preset}
            })
        };
        tool.execute(switch("unknown"), &ctx).await.unwrap_err();
        assert!(gateway.told().await.is_empty());
        let changed = tool.execute(switch("workspace"), &ctx).await.unwrap();
        assert_eq!(changed["preset"], "workspace");
        let told = gateway.told().await;
        assert_eq!(told.len(), 1, "{told:?}");
        assert!(
            told[0].contains(PermissionPreset::Workspace.describe()),
            "{told:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn no_limits_reports_the_saved_list_in_the_conversation() {
        let gateway = started().await;
        let ctx = gateway.context().with_call_policy(Some(unrestricted()));
        let tool = SecuritySettingsTool;
        let read = json!({"action": "read", "scope": "install"});
        let before = tool.execute(read.clone(), &ctx).await.unwrap();
        let list = &before["effective"]["waits_for_yes"];
        let mut next = list.as_array().unwrap().clone();
        next.push(json!("folder:/srv/accounts"));
        let save = json!({
            "action": "save", "scope": "install",
            "list_baseline": {"waits_for_yes": list}, "waits_for_yes": next,
        });
        tool.execute(save, &ctx).await.unwrap();
        let now = tool.execute(read, &ctx).await.unwrap();
        assert_eq!(now["effective"]["waits_for_yes"], json!(next));
        let told = gateway.told().await;
        assert_eq!(told.len(), 1, "{told:?}");
        assert!(told[0].contains("/srv/accounts"), "{told:?}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn no_limits_reports_changed_agent_tools_without_asking() {
        let gateway = started().await;
        let person = Person::who(false);
        let ctx = gateway
            .context()
            .with_call_policy(Some(unrestricted()))
            .with_questions(Some(person.clone()));
        let tool = AgentDefinitionTool;
        tool.execute(
            json!({
                "action": "create", "id": "heron", "display_name": "Heron",
                "description": "Watches the pond.", "instructions": "Watch the pond.",
                "tool_permissions": {"allow": ["memory_read"], "deny": [], "bundles": {}}
            }),
            &ctx,
        )
        .await
        .unwrap();
        tool.execute(json!({"action": "delete", "id": "heron"}), &ctx)
            .await
            .unwrap();
        assert!(person.asked().is_empty());
        let told = gateway.told().await;
        assert_eq!(told.len(), 1, "{told:?}");
        assert!(told[0].to_lowercase().contains("heron"), "{told:?}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn no_limits_reports_an_agent_made_again_for_the_conversations_it_left() {
        let gateway = started().await;
        let ctx = gateway.context().with_call_policy(Some(unrestricted()));
        let left = gateway
            .state
            .storage
            .get_session(gateway.session_id)
            .await
            .unwrap()
            .unwrap();
        gateway
            .state
            .storage
            .create_session(swage_storage::NewSession {
                agent_id: "heron".into(),
                ..swage_storage::fixtures::new_session(left.topic_id)
            })
            .await
            .unwrap();
        let create = json!({
            "action": "create", "id": "heron", "display_name": "Heron",
            "description": "Watches the pond.", "instructions": "Watch the pond.",
            "tool_permissions": {"allow": ["memory_read"], "deny": [], "bundles": {}}
        });
        AgentDefinitionTool.execute(create, &ctx).await.unwrap();
        let told = gateway.told().await;
        assert_eq!(told.len(), 1, "{told:?}");
        for part in ["Heron", "memory_read"] {
            assert!(told[0].contains(part), "{told:?}");
        }
    }

    /// A hand edit leaves what is written apart from what is in force until a
    /// restart. The notice of an agent's change says what it did to what is
    /// written, and what of that waits for the restart.
    #[tokio::test(flavor = "multi_thread")]
    async fn no_limits_reports_a_change_to_a_list_a_restart_has_yet_to_load() {
        let ledgers = "folder:/srv/ledgers";
        let gateway = started().await;
        let ctx = gateway.context().with_call_policy(Some(unrestricted()));
        let tool = SecuritySettingsTool;
        let read = async || {
            let read = json!({"action": "read", "scope": "install"});
            tool.execute(read, &ctx).await.unwrap()
        };
        let save = async |original: &serde_json::Value, list: serde_json::Value| {
            let save = json!({
                "action": "save", "scope": "install",
                "list_baseline": {"waits_for_yes": original}, "waits_for_yes": list,
            });
            tool.execute(save, &ctx).await.unwrap();
            gateway.told().await.pop().unwrap()
        };
        let path = gateway.state.config_root.join("config.toml");
        let by_hand = |list: &serde_json::Value| {
            let mut file: toml::Table = std::fs::read_to_string(&path).unwrap().parse().unwrap();
            file.insert("waits_for_yes".into(), toml::Value::try_from(list).unwrap());
            std::fs::write(&path, toml::to_string(&file).unwrap()).unwrap();
        };
        let in_force = read().await["effective"]["waits_for_yes"].clone();
        let mut written = in_force.as_array().unwrap().clone();
        written.push(json!(ledgers));
        let written = json!(written);

        // Taken off the list before it was ever in force.
        by_hand(&written);
        assert_eq!(read().await["effective"]["waits_for_yes"], in_force);
        let told = save(&written, in_force.clone()).await;
        for part in ["restart Swage, agents do not ask", "/srv/ledgers", "as now"] {
            assert!(told.contains(part), "{part} is missing from: {told}");
        }

        // Something in force, taken off by hand and put back by the agent.
        let shorter = json!(in_force.as_array().unwrap()[1..]);
        by_hand(&shorter);
        let told = save(&shorter, in_force.clone()).await;
        for part in ["restart Swage, agents ask you", "as now"] {
            assert!(told.contains(part), "{part} is missing from: {told}");
        }

        // And something the agent adds, which is in force at once.
        let mut longer = in_force.as_array().unwrap().clone();
        longer.push(json!(ledgers));
        let told = save(&in_force, json!(longer)).await;
        assert!(told.contains("- agents ask you before"), "{told}");
        assert!(!told.contains("restart"), "{told}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn no_limits_reports_what_waits_for_a_restart_as_waiting() {
        let gateway = started().await;
        let ctx = gateway.context().with_call_policy(Some(unrestricted()));
        let path = gateway.state.config_root.join("config.toml");
        let written = std::fs::read_to_string(&path).unwrap();
        std::fs::write(
            &path,
            format!("{written}\n[sandbox]\negress_hosts = [\"by-hand.example\"]\n"),
        )
        .unwrap();
        let save = json!({
            "action": "save", "scope": "install",
            "list_baseline": {"egress_hosts": ["by-hand.example"]},
            "egress_hosts": ["by-hand.example", "by-agent.example"],
        });
        SecuritySettingsTool.execute(save, &ctx).await.unwrap();
        let told = gateway.told().await.pop().unwrap();
        for part in [
            "by-hand.example",
            "by-agent.example",
            "once you restart Swage",
        ] {
            assert!(told.contains(part), "{part} is missing from: {told}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn schedule_version_review_shows_full_script_check_and_inherited_fields_and_blocks_stale_save()
     {
        use swage_protocol::client::question::QuestionSubject;
        use swage_tool::admission::Admission;
        use swage_tool::approval_subject::VersionReview;
        use swage_tool::context::ToolContext;

        let gateway = started().await;
        let ctx = gateway.context();
        let tool = crate::tool::schedule::ScheduleTool;

        // Attach a trusted readable workspace to a topic so `gate_observe_files` passes validation.
        let workspace_dir = tempfile::tempdir().unwrap();
        let topic = swage_storage::TopicStore::create(
            gateway.storage.as_ref(),
            swage_storage::NewTopic {
                name: "Logs".into(),
                slug: "logs".into(),
            },
        )
        .await
        .unwrap();
        let ws = swage_storage::WorkspaceAttachmentStore::create_workspace_attachment(
            gateway.storage.as_ref(),
            swage_storage::NewWorkspaceAttachment {
                topic_id: topic.id,
                path: workspace_dir.path().to_string_lossy().into_owned(),
                label: "logs".into(),
                is_trusted: true,
                permissions: vec!["read".into()],
            },
        )
        .await
        .unwrap();
        swage_storage::WorkspaceAttachmentStore::set_topic_default_workspace(
            gateway.storage.as_ref(),
            topic.id,
            Some(ws.id),
        )
        .await
        .unwrap();

        // 1. Long script (> 1500 chars) and full check are shown untruncated.
        let tail_marker = "TAIL_MARKER_UNTRUNCATED_END";
        let long_script = format!("echo '{}{tail_marker}'", "a".repeat(1700));
        let create_params = json!({
            "action": "create",
            "message": "Check logs",
            "timing": "every",
            "every": "every 1 hours",
            "session": "fresh",
            "topic_id": topic.id,
            "agent_id": gateway.agent_id,
            "script": long_script,
            "gate_model": "local:first",
            "gate_criteria": "Wake only on critical errors.",
            "gate_observe_files": ["logs/errors.txt"],
        });
        let reviewed = tool
            .inspect(&create_params, &ctx)
            .await
            .unwrap()
            .expect("create must produce a version review");
        let note = {
            let admission = Admission::default();
            let dispatcher = crate::tool::ToolDispatcher::allow_all(vec![]);
            let _ = dispatcher;
            // Verify via the same admission helper that carries the note.
            let _ = admission;
            // Run create and then test update review + stale detection.
            let created = tool.execute(create_params.clone(), &ctx).await.unwrap();
            let id = created["schedule"]["id"].as_str().unwrap().to_owned();
            (id, reviewed)
        };
        let (schedule_id, _created_review) = note;

        // 2. Partial update (message only, with padded schedule_id) inherits
        //    existing script + check, and a concurrent edit before execute
        //    causes execute with the earlier review digest to refuse.
        let partial_update = json!({
            "action": "update",
            "schedule_id": format!("  {schedule_id}  "),
            "message": "Check logs carefully",
        });
        let mut reg = swage_tool::registry::ToolRegistry::new();
        reg.register_builtin(std::sync::Arc::new(crate::tool::schedule::ScheduleTool))
            .unwrap();
        let dispatcher = crate::tool::ToolDispatcher::new(
            std::sync::Arc::new(reg),
            swage_tool::permission::PermissionConfig {
                allow: vec!["*".into()],
                require_approval: vec![swage_tool::permission::RequireApprovalEntry {
                    tool_name: "schedule".into(),
                    ..Default::default()
                }],
                ..Default::default()
            },
            std::sync::Arc::new(swage_tool::rate_limit::RateLimiter::new()),
            swage_tool::rate_limit::RateLimitConfig::default(),
            std::sync::Arc::new(swage_safety::LeakDetector::default()),
            false,
        );
        let admission = Admission::default();
        let review_ctx = ctx.clone().with_call_admission(admission.clone());
        let paused = dispatcher
            .dispatch(
                "schedule",
                partial_update.clone(),
                &review_ctx,
                &gateway.agent_id,
            )
            .await
            .expect_err("must pause for version review");
        let swage_core::ToolError::RequiresApproval { call } = paused else {
            panic!("expected RequiresApproval, got {paused:?}");
        };
        assert!(
            matches!(call.subject, QuestionSubject::ToolVersion { ref tool, .. } if tool == "schedule"),
            "expected ToolVersion subject, got {:?}",
            call.subject
        );
        let prompt = dispatcher
            .approval_prompt("schedule", None, &partial_update, &review_ctx)
            .await;
        for expected in [
            tail_marker,
            "local:first",
            "Wake only on critical errors.",
            "logs/errors.txt",
        ] {
            assert!(
                prompt.contains(expected),
                "missing {expected} in:\n{prompt}"
            );
        }
        assert!(
            !prompt.contains("All of it is on the Schedules page"),
            "proposed script must not be truncated:\n{prompt}"
        );

        // Concurrent edit to the schedule's script before the person answers.
        tool.execute(
            json!({
                "action": "update",
                "schedule_id": schedule_id,
                "script": "echo 'replaced-meanwhile'",
            }),
            &ctx,
        )
        .await
        .unwrap();

        // Now execute the approved partial update with the stale review binding.
        let err = tool
            .execute(partial_update, &review_ctx)
            .await
            .expect_err("stale schedule version review must refuse to save");
        assert!(err.to_string().contains("changed while waiting"), "{err}");
        assert!(review_ctx.reviewed_version().is_some());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn workflow_save_version_review_binds_meta_name_full_script_and_blocks_concurrent_edit() {
        use swage_protocol::client::question::QuestionSubject;
        use swage_tool::admission::Admission;

        let gateway = started().await;
        let ctx = gateway.context();
        let tool = crate::tool::workflow_save::WorkflowSaveTool;

        let mut reg = swage_tool::registry::ToolRegistry::new();
        reg.register(std::sync::Arc::new(
            crate::tool::workflow_save::WorkflowSaveTool,
        ))
        .unwrap();
        let dispatcher = crate::tool::ToolDispatcher::new(
            std::sync::Arc::new(reg),
            swage_tool::permission::PermissionConfig {
                allow: vec!["*".into()],
                require_approval: vec![swage_tool::permission::RequireApprovalEntry {
                    tool_name: "workflow_save".into(),
                    ..Default::default()
                }],
                ..Default::default()
            },
            std::sync::Arc::new(swage_tool::rate_limit::RateLimiter::new()),
            swage_tool::rate_limit::RateLimitConfig::default(),
            std::sync::Arc::new(swage_safety::LeakDetector::default()),
            false,
        );

        // Save with meta.name overriding call name.
        let save_a = json!({
            "action": "save",
            "name": "ignored-name",
            "source": r#"export const meta = { name: "actual-flow" }; return "script-one";"#,
        });
        let save_b = json!({
            "action": "save",
            "name": "ignored-name",
            "source": r#"export const meta = { name: "actual-flow" }; return "script-two";"#,
        });

        let admission_a = Admission::default();
        let ctx_a = ctx.clone().with_call_admission(admission_a.clone());
        let paused_a = dispatcher
            .dispatch("workflow_save", save_a.clone(), &ctx_a, &gateway.agent_id)
            .await
            .unwrap_err();
        let swage_core::ToolError::RequiresApproval { call: call_a } = paused_a else {
            panic!("expected RequiresApproval");
        };
        let prompt_a = dispatcher
            .approval_prompt("workflow_save", None, &save_a, &ctx_a)
            .await;
        assert!(prompt_a.contains("actual-flow"), "{prompt_a}");
        assert!(prompt_a.contains("script-one"), "{prompt_a}");

        let admission_b = Admission::default();
        let ctx_b = ctx.clone().with_call_admission(admission_b.clone());
        let paused_b = dispatcher
            .dispatch("workflow_save", save_b, &ctx_b, &gateway.agent_id)
            .await
            .unwrap_err();
        let swage_core::ToolError::RequiresApproval { call: call_b } = paused_b else {
            panic!("expected RequiresApproval");
        };
        assert!(matches!(
            call_a.subject,
            QuestionSubject::ToolVersion { .. }
        ));
        assert!(
            !call_a.subject.covers(&call_b.subject),
            "a remembered answer for one workflow script must never cover a different script"
        );

        // Concurrent save of 'actual-flow' before ctx_a executes.
        tool.execute(
            json!({
                "action": "save",
                "name": "actual-flow",
                "source": "return 'concurrent';",
            }),
            &ctx,
        )
        .await
        .unwrap();

        let err = tool
            .execute(save_a, &ctx_a)
            .await
            .expect_err("concurrent save must invalidate earlier version review");
        assert!(err.to_string().contains("changed while waiting"), "{err}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn agent_and_task_definition_reject_stale_before_tools_and_invalid_scope() {
        use swage_storage::TaskDefinitionStore;

        let gateway = started().await;
        let ctx = gateway.context();

        // 1. agent_definition::changed_tools refuses unknown scope (never falls back to global).
        let bad_scope = json!({
            "action": "update",
            "id": "heron",
            "scope": "bogus",
            "tool_permissions": {"allow": ["file_read"], "deny": [], "bundles": {}},
        });
        assert!(
            crate::tool::agent_definition::changed_tools(
                &gateway.state,
                gateway.session_id,
                &bad_scope
            )
            .await
            .is_err(),
            "unknown scope must be refused identically to execute"
        );

        // 2. agent_definition update rejects stale before-tools even when target after-tools match.
        AgentDefinitionTool
            .execute(
                json!({
                    "action": "create",
                    "id": "heron",
                    "display_name": "Heron",
                    "description": "Watches the pond.",
                    "instructions": "Watch the pond.",
                    "tool_permissions": {"allow": ["file_read"], "deny": [], "bundles": {}},
                }),
                &ctx,
            )
            .await
            .unwrap();
        let update_to_c = json!({
            "action": "update",
            "id": "heron",
            "tool_permissions": {"allow": ["file_read", "web_search"], "deny": [], "bundles": {}},
        });
        let reviewed = crate::tool::agent_definition::changed_tools(
            &gateway.state,
            gateway.session_id,
            &update_to_c,
        )
        .await
        .unwrap()
        .expect("update changes tools");
        let mut approved_ctx = ctx.clone();
        approved_ctx.allowed_change = Some(reviewed.as_change());

        // Concurrent change alters before-tools from A to B while approval is in flight.
        AgentDefinitionTool
            .execute(
                json!({
                    "action": "update",
                    "id": "heron",
                    "tool_permissions": {"allow": ["file_list"], "deny": [], "bundles": {}},
                }),
                &ctx,
            )
            .await
            .unwrap();

        let err = AgentDefinitionTool
            .execute(update_to_c, &approved_ctx)
            .await
            .expect_err("concurrent edit to before-tools must block stale update");
        assert!(err.to_string().contains("saved meanwhile"), "{err}");

        // 3. task_definition upsert rejects stale before-tools too.
        let task_tool = crate::tool::task_definition::TaskDefinitionTool;
        gateway
            .storage
            .upsert_task_definition(swage_storage::NewTaskDefinition {
                id: "review".into(),
                instructions: "Contract A.".into(),
                model_id: None,
                tool_permissions: Some(json!({
                    "allow": ["file_read"], "deny": [], "bundles": {}, "require_approval": []
                })),
                output_schema: None,
                output_max_retries: None,
            })
            .await
            .unwrap();
        let upsert_to_c = json!({
            "action": "upsert",
            "id": "review",
            "instructions": "Contract C.",
            "tool_permissions": {
                "allow": ["file_read", "web_search"], "deny": [], "bundles": {}, "require_approval": []
            },
        });
        let task_reviewed =
            crate::tool::task_definition::changed_tools(&gateway.state, &upsert_to_c)
                .await
                .unwrap()
                .expect("upsert changes tools");
        let mut task_ctx = ctx.clone();
        task_ctx.allowed_change = Some(task_reviewed.as_change());

        // Concurrent edit changes task's before-tools from A to B.
        gateway
            .storage
            .upsert_task_definition(swage_storage::NewTaskDefinition {
                id: "review".into(),
                instructions: "Contract B.".into(),
                model_id: None,
                tool_permissions: Some(json!({
                    "allow": ["file_list"], "deny": [], "bundles": {}, "require_approval": []
                })),
                output_schema: None,
                output_max_retries: None,
            })
            .await
            .unwrap();

        // Concurrent edit changes task's before-tools from A to B. Because
        // `task_ctx.allowed_change` bound A -> C, `yes_to` refuses to reuse
        // that approval and asks afresh (failing here since no person approves).
        let refusing = Person::who(false);
        let task_ctx = task_ctx.with_questions(Some(refusing.clone()));
        let err = task_tool
            .execute(upsert_to_c, &task_ctx)
            .await
            .expect_err("concurrent edit to task before-tools must block stale upsert");
        assert!(
            !refusing.asked().is_empty(),
            "stale approval must not be reused: {err}"
        );
        let stored_task = gateway
            .storage
            .get_task_definition("review")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored_task.instructions, "Contract B.");
    }
}
