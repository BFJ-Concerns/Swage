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
    let digest = swage_core::canonical_json_hash(&changed.as_change());
    let context = swage_protocol::client::question::keep_reviewed_change_digest(
        &digest,
        swage_storage::model::with_tool_call_id(None, ctx.call_id()),
    );
    ctx.ask(swage_tool::question::ToolQuestion {
        subject: QuestionSubject::for_resource(&Resource::the_limits()),
        tool_name: tool.into(),
        arguments: params.clone(),
        prompt: format!("Approval required to execute tool: {tool}"),
        context,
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

    #[tokio::test(flavor = "multi_thread")]
    async fn delayed_yes_to_agent_or_task_tool_change_does_not_cover_different_stored_tools() {
        use std::sync::Arc;
        use swage_protocol::client::approval::{ApprovalDecision, ApprovalDecisionValue};
        use swage_protocol::client::question::AnswerScope;
        use swage_storage::{ApprovalStore, TaskDefinitionStore};
        use swage_tool::admission::Admission;
        use swage_tool::question::ToolQuestion;

        let gateway = started().await;
        let ctx = gateway.context();
        AgentDefinitionTool
            .execute(
                json!({
                    "action": "create",
                    "id": "finch",
                    "display_name": "Finch",
                    "description": "Checks notes.",
                    "instructions": "Check notes.",
                    "tool_permissions": {"allow": ["file_read"], "deny": [], "bundles": {}},
                }),
                &ctx,
            )
            .await
            .unwrap();
        gateway
            .storage
            .upsert_task_definition(swage_storage::NewTaskDefinition {
                id: "audit".into(),
                instructions: "Audit A.".into(),
                model_id: None,
                tool_permissions: Some(json!({
                    "allow": ["file_read"], "deny": [], "bundles": {}, "require_approval": []
                })),
                output_schema: None,
                output_max_retries: None,
            })
            .await
            .unwrap();

        let (ws_tx, _ws_rx) = tokio::sync::mpsc::unbounded_channel();
        let strategy = crate::tool_executor::GatewayExecutionStrategy::new(
            None,
            ws_tx,
            None,
            gateway.state.secret_manager.clone(),
            gateway.storage.clone(),
            Some(gateway.state.clone()),
        );
        let mut reg = swage_tool::registry::ToolRegistry::new();
        reg.register_builtin(Arc::new(AgentDefinitionTool)).unwrap();
        reg.register_builtin(Arc::new(crate::tool::task_definition::TaskDefinitionTool))
            .unwrap();
        let dispatcher = crate::tool::ToolDispatcher::new(
            Arc::new(reg),
            swage_tool::permission::PermissionConfig {
                allow: vec!["*".into()],
                ..Default::default()
            },
            Arc::new(swage_tool::rate_limit::RateLimiter::new()),
            swage_tool::rate_limit::RateLimitConfig::default(),
            Arc::new(swage_safety::LeakDetector::default()),
            false,
        )
        .with_execution_strategy(Arc::new(strategy));

        let agent_call = json!({
            "action": "update",
            "id": "finch",
            "tool_permissions": {"allow": ["file_read", "web_search"], "deny": [], "bundles": {}},
        });
        let task_call = json!({
            "action": "upsert",
            "id": "audit",
            "instructions": "Audit C.",
            "tool_permissions": {
                "allow": ["file_read", "web_search"], "deny": [], "bundles": {}, "require_approval": []
            },
        });

        for (tool_name, args, is_agent) in [
            ("agent_definition", agent_call, true),
            ("task_definition", task_call, false),
        ] {
            // 1. Original attempt against stored tools A leaves a limits question
            //    carrying the A -> C reviewed_change_digest in its context.
            let first_ctx = ctx.clone().with_call_admission(Admission::default());
            let subject = dispatcher
                .review_subject(tool_name, &args, &first_ctx)
                .await
                .unwrap();
            let first_context = dispatcher
                .question_context(tool_name, &args, None, &first_ctx)
                .await;
            assert!(
                swage_protocol::client::question::reviewed_change_digest(first_context.as_ref())
                    .is_some(),
                "{tool_name} must record reviewed_change_digest in question context"
            );
            let _ = crate::question::waiting::leave(
                &gateway.state,
                gateway.session_id,
                &gateway.agent_id,
                None,
                ToolQuestion {
                    subject: subject.clone(),
                    prompt: "Change tools?".into(),
                    tool_name: tool_name.into(),
                    arguments: args.clone(),
                    context: first_context.clone(),
                    timeout_secs: None,
                    timeout_policy: None,
                    hook_name: None,
                    under_way: None,
                    gone: None,
                },
            )
            .await
            .unwrap();
            let waiting = gateway
                .storage
                .list_pending_by_session(gateway.session_id)
                .await
                .unwrap();
            let asked = waiting
                .into_iter()
                .find(|q| q.tool_name.as_deref() == Some(tool_name))
                .expect("question left waiting");

            // 2. Stored tools change from A to B while the question waits.
            if is_agent {
                AgentDefinitionTool
                    .execute(
                        json!({
                            "action": "update",
                            "id": "finch",
                            "tool_permissions": {"allow": ["file_list"], "deny": [], "bundles": {}},
                        }),
                        &ctx,
                    )
                    .await
                    .unwrap();
            } else {
                gateway
                    .storage
                    .upsert_task_definition(swage_storage::NewTaskDefinition {
                        id: "audit".into(),
                        instructions: "Audit B.".into(),
                        model_id: None,
                        tool_permissions: Some(json!({
                            "allow": ["file_list"], "deny": [], "bundles": {}, "require_approval": []
                        })),
                        output_schema: None,
                        output_max_retries: None,
                    })
                    .await
                    .unwrap();
            }

            // 3. Person approves the delayed A -> C question.
            crate::approval_scope::decide_approval(
                &gateway.state,
                &asked,
                ApprovalDecision {
                    decision: ApprovalDecisionValue::Approved,
                    scope: AnswerScope::Once,
                    reason: None,
                    alternative: None,
                },
            )
            .await
            .unwrap();

            // 4. Retrying the identical call now inspects B -> C; use_answer MUST
            //    NOT consume the delayed A -> C yes.
            let retry_ctx = ctx.clone().with_call_admission(Admission::default());
            let retry_subject = dispatcher
                .review_subject(tool_name, &args, &retry_ctx)
                .await
                .unwrap();
            let retry_context = dispatcher
                .question_context(tool_name, &args, None, &retry_ctx)
                .await;
            let retry_digest =
                swage_protocol::client::question::reviewed_change_digest(retry_context.as_ref());
            let used = dispatcher
                .use_answer(
                    &retry_subject,
                    Some((tool_name.into(), args.clone())),
                    &[],
                    retry_digest,
                    &retry_ctx,
                )
                .await;
            assert!(
                used.is_none(),
                "{tool_name}: delayed yes for A->C must not authorise B->C"
            );

            // 5. Restoring stored tools back to A lets the original A -> C yes apply.
            if is_agent {
                AgentDefinitionTool
                    .execute(
                        json!({
                            "action": "update",
                            "id": "finch",
                            "tool_permissions": {"allow": ["file_read"], "deny": [], "bundles": {}},
                        }),
                        &ctx,
                    )
                    .await
                    .unwrap();
            } else {
                gateway
                    .storage
                    .upsert_task_definition(swage_storage::NewTaskDefinition {
                        id: "audit".into(),
                        instructions: "Audit A.".into(),
                        model_id: None,
                        tool_permissions: Some(json!({
                            "allow": ["file_read"], "deny": [], "bundles": {}, "require_approval": []
                        })),
                        output_schema: None,
                        output_max_retries: None,
                    })
                    .await
                    .unwrap();
            }
            let matching_ctx = ctx.clone().with_call_admission(Admission::default());
            let matching_subject = dispatcher
                .review_subject(tool_name, &args, &matching_ctx)
                .await
                .unwrap();
            let matching_context = dispatcher
                .question_context(tool_name, &args, None, &matching_ctx)
                .await;
            let matching_digest =
                swage_protocol::client::question::reviewed_change_digest(matching_context.as_ref());
            let used = dispatcher
                .use_answer(
                    &matching_subject,
                    Some((tool_name.into(), args)),
                    &[],
                    matching_digest,
                    &matching_ctx,
                )
                .await;
            assert!(
                used.is_some(),
                "{tool_name}: delayed yes for A->C should apply when stored tools match A"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn bundle_rename_holding_config_updates_blocks_stale_agent_and_task_saves() {
        use swage_storage::{AgentDefinitionStore, TaskDefinitionStore};

        let gateway = started().await;
        let ctx = gateway.context();
        AgentDefinitionTool
            .execute(
                json!({
                    "action": "create",
                    "id": "wren",
                    "display_name": "Wren",
                    "description": "Reads files.",
                    "instructions": "Read files.",
                    "tool_permissions": {"allow": ["old-bundle"], "deny": [], "bundles": {}},
                }),
                &ctx,
            )
            .await
            .unwrap();
        gateway
            .storage
            .upsert_task_definition(swage_storage::NewTaskDefinition {
                id: "triage".into(),
                instructions: "Triage.".into(),
                model_id: None,
                tool_permissions: Some(json!({
                    "allow": ["old-bundle"], "deny": [], "bundles": {}, "require_approval": []
                })),
                output_schema: None,
                output_max_retries: None,
            })
            .await
            .unwrap();

        let agent_update = json!({
            "action": "update",
            "id": "wren",
            "tool_permissions": {"allow": ["old-bundle", "web_search"], "deny": [], "bundles": {}},
        });
        let agent_reviewed = crate::tool::agent_definition::changed_tools(
            &gateway.state,
            gateway.session_id,
            &agent_update,
        )
        .await
        .unwrap()
        .unwrap();
        let mut agent_ctx = ctx.clone();
        agent_ctx.allowed_change = Some(agent_reviewed.as_change());

        let task_upsert = json!({
            "action": "upsert",
            "id": "triage",
            "instructions": "Triage updated.",
            "tool_permissions": {
                "allow": ["old-bundle", "web_search"], "deny": [], "bundles": {}, "require_approval": []
            },
        });
        let task_reviewed =
            crate::tool::task_definition::changed_tools(&gateway.state, &task_upsert)
                .await
                .unwrap()
                .unwrap();
        let mut task_ctx = ctx.clone();
        task_ctx.allowed_change = Some(task_reviewed.as_change());

        // Hold config_updates as a bundle rename does while both tool calls wait.
        let rename_lock = gateway.state.config_updates.lock().await;
        let agent_handle =
            tokio::spawn(
                async move { AgentDefinitionTool.execute(agent_update, &agent_ctx).await },
            );
        let task_handle = tokio::spawn(async move {
            crate::tool::task_definition::TaskDefinitionTool
                .execute(task_upsert, &task_ctx)
                .await
        });
        tokio::task::yield_now().await;

        // Simulate bundle rename rewriting both stored definitions under config_updates.
        let stored_agent = gateway
            .storage
            .list_agent_definitions(None)
            .await
            .unwrap()
            .into_iter()
            .find(|def| def.id == "wren")
            .unwrap();
        crate::service::replace_agent_tool_permissions(
            &gateway.state,
            &stored_agent,
            json!({"allow": ["renamed-bundle"], "deny": [], "bundles": {}}),
        )
        .await
        .unwrap();
        let stored_task = gateway
            .storage
            .get_task_definition("triage")
            .await
            .unwrap()
            .unwrap();
        crate::service::replace_task_tool_permissions(
            &gateway.state,
            &stored_task,
            json!({"allow": ["renamed-bundle"], "deny": [], "bundles": {}, "require_approval": []}),
        )
        .await
        .unwrap();
        drop(rename_lock);

        let agent_err = agent_handle
            .await
            .unwrap()
            .expect_err("agent update waiting behind bundle rename must be refused");
        assert!(
            agent_err.to_string().contains("saved meanwhile"),
            "{agent_err}"
        );
        let task_err = task_handle
            .await
            .unwrap()
            .expect_err("task upsert waiting behind bundle rename must be refused");
        assert!(
            task_err.to_string().contains("saved meanwhile"),
            "{task_err}"
        );

        assert_eq!(
            gateway
                .storage
                .list_agent_definitions(None)
                .await
                .unwrap()
                .into_iter()
                .find(|def| def.id == "wren")
                .unwrap()
                .tool_permissions,
            Some(json!({"allow": ["renamed-bundle"], "deny": [], "bundles": {}}))
        );
        assert_eq!(
            gateway
                .storage
                .get_task_definition("triage")
                .await
                .unwrap()
                .unwrap()
                .tool_permissions,
            Some(
                json!({"allow": ["renamed-bundle"], "deny": [], "bundles": {}, "require_approval": []})
            )
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn schedule_update_and_lifecycle_actions_and_workflow_run_reject_work_changes_after_review()
     {
        use std::sync::Arc;
        use swage_protocol::client::question::QuestionSubject;
        use swage_protocol::client::schedule::{
            CreateScheduleRequest, ScheduleScript, ScheduleScriptUpdate, ScheduleSpec,
            ScriptFollowUp, SessionPolicy, UpdateScheduleRequest,
        };
        use swage_storage::ScheduleStore;
        use swage_tool::admission::Admission;

        let gateway = started().await;
        let ctx = gateway.context();
        let created = crate::schedule::create_schedule(
            &gateway.state,
            CreateScheduleRequest {
                message: "Check reports".into(),
                spec: ScheduleSpec::Interval {
                    every: "every 1 hours".into(),
                },
                session: SessionPolicy::Fresh {
                    topic_id: None,
                    agent_id: "assistant".into(),
                },
                routing: None,
                gate: None,
                script: Some(ScheduleScript {
                    command: "echo script-A".into(),
                    timeout_secs: None,
                    then: ScriptFollowUp::WakeAgent,
                    needs: vec![],
                }),
            },
            swage_storage::ScheduleCreator::User,
        )
        .await
        .unwrap();
        let before = gateway
            .storage
            .get_schedule(created.id)
            .await
            .unwrap()
            .unwrap();
        let before_digest = swage_storage::model::schedule_work_digest(&before);

        // 1. update_schedule_change_expecting refuses without retrying if the
        //    schedule's script changes before the write commits.
        crate::schedule::update_schedule(
            &gateway.state,
            created.id,
            UpdateScheduleRequest {
                script: Some(ScheduleScriptUpdate::Set(ScheduleScript {
                    command: "echo script-B".into(),
                    timeout_secs: None,
                    then: ScriptFollowUp::WakeAgent,
                    needs: vec![],
                })),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let err = crate::schedule::update_schedule_change_expecting(
            &gateway.state,
            created.id,
            UpdateScheduleRequest {
                message: Some("New instructions".into()),
                ..Default::default()
            },
            "schedule",
            None,
            crate::turn::Limits::NONE,
            Some(before_digest),
        )
        .await
        .expect_err(
            "stale expected_work_digest must refuse update without saving alongside script B",
        );
        let err_msg = swage_core::GatewayError::from(err).to_string();
        assert!(err_msg.contains("changed while waiting"), "{err_msg}");
        let stored = gateway
            .storage
            .get_schedule(created.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.message, "Check reports");

        // 2. ScheduleTool VersionReview covers run_now, pause, resume, remove.
        let mut reg = swage_tool::registry::ToolRegistry::new();
        reg.register_builtin(Arc::new(crate::tool::schedule::ScheduleTool))
            .unwrap();
        reg.register_builtin(Arc::new(crate::tool::workflow_run::WorkflowRunTool))
            .unwrap();
        let dispatcher = crate::tool::ToolDispatcher::new(
            Arc::new(reg),
            swage_tool::permission::PermissionConfig {
                allow: vec!["*".into()],
                require_approval: vec![
                    swage_tool::permission::RequireApprovalEntry {
                        tool_name: "schedule".into(),
                        ..Default::default()
                    },
                    swage_tool::permission::RequireApprovalEntry {
                        tool_name: "workflow_run".into(),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            },
            Arc::new(swage_tool::rate_limit::RateLimiter::new()),
            swage_tool::rate_limit::RateLimitConfig::default(),
            Arc::new(swage_safety::LeakDetector::default()),
            false,
        );

        let schedule_tool = crate::tool::schedule::ScheduleTool;
        for action in ["run_now", "pause", "resume", "remove"] {
            let params = json!({"action": action, "schedule_id": created.id.to_string()});
            let admission = Admission::default();
            let reviewed_ctx = ctx.clone().with_call_admission(admission.clone());
            let paused = dispatcher
                .dispatch("schedule", params.clone(), &reviewed_ctx, &gateway.agent_id)
                .await
                .unwrap_err();
            let swage_core::ToolError::RequiresApproval { call } = paused else {
                panic!("{action}: expected RequiresApproval");
            };
            assert!(
                matches!(call.subject, QuestionSubject::ToolVersion { .. }),
                "{action} must bind a ToolVersion subject"
            );
            let prompt = dispatcher
                .approval_prompt("schedule", None, &params, &reviewed_ctx)
                .await;
            assert!(prompt.contains("echo script-B"), "{action}: {prompt}");

            // Change the schedule's script after review.
            let next_cmd = format!("echo changed-before-{action}");
            crate::schedule::update_schedule(
                &gateway.state,
                created.id,
                UpdateScheduleRequest {
                    script: Some(ScheduleScriptUpdate::Set(ScheduleScript {
                        command: next_cmd,
                        timeout_secs: None,
                        then: ScriptFollowUp::WakeAgent,
                        needs: vec![],
                    })),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

            let err = schedule_tool
                .execute(params, &reviewed_ctx)
                .await
                .expect_err(&format!(
                    "{action} must refuse after schedule script changed"
                ));
            assert!(
                err.to_string().contains("changed while waiting"),
                "{action}: {err}"
            );

            // Restore script-B for the next action check.
            crate::schedule::update_schedule(
                &gateway.state,
                created.id,
                UpdateScheduleRequest {
                    script: Some(ScheduleScriptUpdate::Set(ScheduleScript {
                        command: "echo script-B".into(),
                        timeout_secs: None,
                        then: ScriptFollowUp::WakeAgent,
                        needs: vec![],
                    })),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        }
        assert!(
            gateway
                .storage
                .get_schedule(created.id)
                .await
                .unwrap()
                .is_some(),
            "refused remove must leave schedule intact"
        );

        // 3. WorkflowRunTool refuses to launch a named workflow whose script
        //    changed after review.
        let save_tool = crate::tool::workflow_save::WorkflowSaveTool;
        let run_tool = crate::tool::workflow_run::WorkflowRunTool;
        let script_a = "export const meta = { name: 'nightly-audit', description: 'A' };\nexport default async function() { return 'A'; }\n";
        let script_b = "export const meta = { name: 'nightly-audit', description: 'B' };\nexport default async function() { return 'B'; }\n";
        save_tool
            .execute(
                json!({"action": "save", "name": "nightly-audit", "source": script_a}),
                &ctx,
            )
            .await
            .unwrap();
        let run_params = json!({"name": "nightly-audit"});
        let wf_ctx = ctx.clone().with_call_admission(Admission::default());
        let paused = dispatcher
            .dispatch(
                "workflow_run",
                run_params.clone(),
                &wf_ctx,
                &gateway.agent_id,
            )
            .await
            .unwrap_err();
        let swage_core::ToolError::RequiresApproval { call } = paused else {
            panic!("workflow_run: expected RequiresApproval");
        };
        assert!(matches!(call.subject, QuestionSubject::ToolVersion { .. }));
        let prompt = dispatcher
            .approval_prompt("workflow_run", None, &run_params, &wf_ctx)
            .await;
        assert!(prompt.contains("return 'A'"), "{prompt}");

        save_tool
            .execute(
                json!({"action": "save", "name": "nightly-audit", "source": script_b}),
                &ctx,
            )
            .await
            .unwrap();
        let err = run_tool
            .execute(run_params, &wf_ctx)
            .await
            .expect_err("workflow_run must refuse when named script changed after review");
        assert!(err.to_string().contains("changed while waiting"), "{err}");

        // 4. Inline workflow_run binds a ToolVersion with the full script so
        //    both UI cards and linked chats show the script, and rejects a
        //    mismatched script on execution.
        let inline_script = "export default async function() { return 'INLINE_WORKFLOW_BODY'; }\n";
        let inline_params = json!({"source": inline_script});
        let inline_ctx = ctx.clone().with_call_admission(Admission::default());
        let paused = dispatcher
            .dispatch(
                "workflow_run",
                inline_params.clone(),
                &inline_ctx,
                &gateway.agent_id,
            )
            .await
            .unwrap_err();
        let swage_core::ToolError::RequiresApproval { call } = paused else {
            panic!("inline workflow_run: expected RequiresApproval");
        };
        assert!(
            matches!(call.subject, QuestionSubject::ToolVersion { .. }),
            "inline workflow_run must bind a ToolVersion subject"
        );
        let inline_asked = dispatcher
            .approval_prompt("workflow_run", None, &inline_params, &inline_ctx)
            .await;
        let inline_worded = crate::question::wording::in_words_for_schedule(
            &gateway.state,
            gateway.session_id,
            &gateway.agent_id,
            None,
            &call.subject,
            Some(&("workflow_run".into(), inline_params.clone())),
            inline_asked,
        )
        .await;
        assert!(
            inline_worded.contains("run an inline workflow")
                && inline_worded.contains("INLINE_WORKFLOW_BODY"),
            "inline workflow_run prompt must name the act and include the script: {inline_worded}"
        );
        let err = run_tool
            .execute(
                json!({"source": "export default async function() { return 'OTHER'; }\n"}),
                &inline_ctx,
            )
            .await
            .expect_err("inline workflow_run must refuse a different script than reviewed");
        assert!(err.to_string().contains("changed while waiting"), "{err}");
    }

    /// Changing a schedule's delivery routing while a `run_now` (or `resume`,
    /// `pause`, `remove`) question waits invalidates the reviewed version, and
    /// review notes for `create`, `update` (including routing-only edits), and
    /// existing-schedule actions show the output destinations while keeping
    /// webhook URL paths/queries redacted to the origin.
    #[tokio::test(flavor = "multi_thread")]
    async fn schedule_routing_changes_invalidate_run_now_and_show_in_review_notes() {
        use std::sync::Arc;

        use crate::channel_gateway::{
            DeliveryRoutingRequest, DeliveryTarget, ExternalChannelIntegration,
        };
        use crate::tool::schedule::ScheduleTool;
        use swage_protocol::client::question::QuestionSubject;
        use swage_protocol::client::schedule::{
            CreateScheduleRequest, ScheduleSpec, SessionPolicy, UpdateScheduleRequest,
        };
        use swage_storage::{ChannelLinkStore, ScheduleCreator, TopicStore};
        use swage_tool::admission::Admission;

        let gateway = started().await;
        let ctx = gateway.context();
        let created = crate::schedule::create_schedule(
            &gateway.state,
            CreateScheduleRequest {
                message: "Check metrics".into(),
                spec: ScheduleSpec::Interval {
                    every: "every 1 hours".into(),
                },
                session: SessionPolicy::Fresh {
                    topic_id: None,
                    agent_id: gateway.agent_id.clone(),
                },
                routing: Some(DeliveryRoutingRequest::local_only()),
                gate: None,
                script: None,
            },
            ScheduleCreator::Agent {
                agent_id: gateway.agent_id.clone(),
            },
        )
        .await
        .unwrap();

        let schedule_tool = ScheduleTool;
        let mut reg = swage_tool::registry::ToolRegistry::new();
        reg.register_builtin(Arc::new(ScheduleTool)).unwrap();
        let dispatcher = crate::tool::ToolDispatcher::new(
            Arc::new(reg),
            swage_tool::permission::PermissionConfig {
                allow: vec!["*".into()],
                require_approval: vec![swage_tool::permission::RequireApprovalEntry {
                    tool_name: "schedule".into(),
                    ..Default::default()
                }],
                ..Default::default()
            },
            Arc::new(swage_tool::rate_limit::RateLimiter::new()),
            swage_tool::rate_limit::RateLimitConfig::default(),
            Arc::new(swage_safety::LeakDetector::default()),
            false,
        );

        // 1. Inspect run_now on the local-only schedule; note names local-only.
        let run_now_params = json!({"action": "run_now", "schedule_id": created.id.to_string()});
        let run_ctx = ctx.clone().with_call_admission(Admission::default());
        let paused = dispatcher
            .dispatch(
                "schedule",
                run_now_params.clone(),
                &run_ctx,
                &gateway.agent_id,
            )
            .await
            .unwrap_err();
        let swage_core::ToolError::RequiresApproval { call } = paused else {
            panic!("run_now: expected RequiresApproval");
        };
        assert!(matches!(call.subject, QuestionSubject::ToolVersion { .. }));
        let run_prompt = dispatcher
            .approval_prompt("schedule", None, &run_now_params, &run_ctx)
            .await;
        assert!(
            run_prompt.contains("Swage only (no external destinations)"),
            "local-only run_now review note must name destinations: {run_prompt}"
        );

        // Link a Telegram chat and switch the schedule's routing to it while
        // the run_now question waits.
        let linked_chat = DeliveryTarget::Channel {
            integration: ExternalChannelIntegration::Telegram,
            account: "bot-acct".into(),
            conversation: "chat-42".into(),
        };
        gateway
            .storage
            .upsert_channel_link(swage_storage::NewChannelLink {
                integration: "telegram".into(),
                account: "bot-acct".into(),
                conversation: "chat-42".into(),
                topic_id: gateway.storage.general_scope().await.unwrap().id,
                agent_id: gateway.agent_id.clone(),
                session_id: None,
                home_target: None,
            })
            .await
            .unwrap();
        crate::schedule::update_schedule(
            &gateway.state,
            created.id,
            UpdateScheduleRequest {
                routing: Some(DeliveryRoutingRequest {
                    deliver_to_origin: false,
                    home_target: None,
                    explicit_targets: vec![linked_chat.clone()],
                    store_local_output: true,
                }),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        // Approving the original run_now must refuse rather than deliver to
        // the newly added chat.
        let err = schedule_tool
            .execute(run_now_params.clone(), &run_ctx)
            .await
            .expect_err("run_now must refuse after schedule routing changed");
        assert!(err.to_string().contains("changed while waiting"), "{err}");
        let runs = crate::schedule::list_schedule_runs(&gateway.state, created.id)
            .await
            .unwrap();
        assert!(runs.runs.is_empty(), "refused run_now must not start a run");

        // 2. Now that the schedule routes to the chat, run_now/resume/pause/remove
        //    review notes all display that destination.
        for action in ["run_now", "resume", "pause", "remove"] {
            let params = json!({"action": action, "schedule_id": created.id.to_string()});
            let action_ctx = ctx.clone().with_call_admission(Admission::default());
            let _ = dispatcher
                .dispatch("schedule", params.clone(), &action_ctx, &gateway.agent_id)
                .await
                .unwrap_err();
            let prompt = dispatcher
                .approval_prompt("schedule", None, &params, &action_ctx)
                .await;
            assert!(
                prompt.contains("telegram chat chat-42 via bot-acct"),
                "{action} review note must name the external destination: {prompt}"
            );
        }

        // 3. A routing-only update shows the proposed destinations in its review
        //    note, and redacts webhook URL paths/queries to the origin only.
        let routing_update_params = json!({
            "action": "update",
            "schedule_id": created.id.to_string(),
            "routing": {
                "deliver_to_origin": false,
                "store_local_output": true,
                "explicit_targets": {
                    "alerts": {
                        "kind": "webhook",
                        "url": "https://hooks.example.com/secret-path?token=DO_NOT_LEAK"
                    }
                }
            }
        });
        let update_ctx = ctx.clone().with_call_admission(Admission::default());
        let _ = dispatcher
            .dispatch(
                "schedule",
                routing_update_params.clone(),
                &update_ctx,
                &gateway.agent_id,
            )
            .await
            .unwrap_err();
        let update_prompt = dispatcher
            .approval_prompt("schedule", None, &routing_update_params, &update_ctx)
            .await;
        assert!(
            update_prompt.contains("New destinations")
                && update_prompt.contains("Webhook (https://hooks.example.com)"),
            "routing-only update note must show proposed destination: {update_prompt}"
        );
        assert!(
            !update_prompt.contains("secret-path") && !update_prompt.contains("DO_NOT_LEAK"),
            "webhook path/query must not leak into review note: {update_prompt}"
        );

        // 4. Create with an external destination shows it in its review note.
        let create_params = json!({
            "action": "create",
            "message": "Send digest",
            "timing": "every",
            "every": "every 1 hours",
            "session": "fresh",
            "agent_id": gateway.agent_id,
            "routing": {
                "deliver_to_origin": false,
                "store_local_output": true,
                "explicit_targets": {
                    "tg": {
                        "kind": "channel",
                        "integration": "telegram",
                        "account": "bot-acct",
                        "conversation": "chat-42"
                    }
                }
            }
        });
        let create_ctx = ctx.clone().with_call_admission(Admission::default());
        let _ = dispatcher
            .dispatch(
                "schedule",
                create_params.clone(),
                &create_ctx,
                &gateway.agent_id,
            )
            .await
            .unwrap_err();
        let create_prompt = dispatcher
            .approval_prompt("schedule", None, &create_params, &create_ctx)
            .await;
        assert!(
            create_prompt.contains("Sends output to")
                && create_prompt.contains("telegram chat chat-42 via bot-acct"),
            "create review note must show external destination: {create_prompt}"
        );
    }

    /// Changing a schedule's timing while a `resume` question waits invalidates
    /// the reviewed version, and review notes for `create`, timing-only
    /// `update`, and existing-schedule actions show the timing clearly.
    #[tokio::test(flavor = "multi_thread")]
    async fn schedule_timing_changes_invalidate_resume_and_show_in_review_notes() {
        use std::sync::Arc;

        use crate::tool::schedule::ScheduleTool;
        use swage_protocol::client::question::QuestionSubject;
        use swage_protocol::client::schedule::{
            CreateScheduleRequest, ScheduleSpec, ScheduleStatus, SessionPolicy,
            UpdateScheduleRequest,
        };
        use swage_storage::{ScheduleCreator, ScheduleStore};
        use swage_tool::admission::Admission;

        let gateway = started().await;
        let ctx = gateway.context();
        let created = crate::schedule::create_schedule(
            &gateway.state,
            CreateScheduleRequest {
                message: "Daily audit".into(),
                spec: ScheduleSpec::Interval {
                    every: "every 1 days".into(),
                },
                session: SessionPolicy::Fresh {
                    topic_id: None,
                    agent_id: gateway.agent_id.clone(),
                },
                routing: None,
                gate: None,
                script: None,
            },
            ScheduleCreator::User,
        )
        .await
        .unwrap();
        crate::schedule::pause_schedule(&gateway.state, created.id)
            .await
            .unwrap();

        let schedule_tool = ScheduleTool;
        let mut reg = swage_tool::registry::ToolRegistry::new();
        reg.register_builtin(Arc::new(ScheduleTool)).unwrap();
        let dispatcher = crate::tool::ToolDispatcher::new(
            Arc::new(reg),
            swage_tool::permission::PermissionConfig {
                allow: vec!["*".into()],
                require_approval: vec![swage_tool::permission::RequireApprovalEntry {
                    tool_name: "schedule".into(),
                    ..Default::default()
                }],
                ..Default::default()
            },
            Arc::new(swage_tool::rate_limit::RateLimiter::new()),
            swage_tool::rate_limit::RateLimitConfig::default(),
            Arc::new(swage_safety::LeakDetector::default()),
            false,
        );

        // 1. Inspect resume on paused daily schedule; review note names timing.
        let resume_params = json!({"action": "resume", "schedule_id": created.id.to_string()});
        let resume_ctx = ctx.clone().with_call_admission(Admission::default());
        let paused = dispatcher
            .dispatch(
                "schedule",
                resume_params.clone(),
                &resume_ctx,
                &gateway.agent_id,
            )
            .await
            .unwrap_err();
        assert!(matches!(
            paused,
            swage_core::ToolError::RequiresApproval { ref call }
                if matches!(call.subject, QuestionSubject::ToolVersion { .. })
        ));
        let resume_prompt = dispatcher
            .approval_prompt("schedule", None, &resume_params, &resume_ctx)
            .await;
        assert!(
            resume_prompt.contains("Timing: every 1 days."),
            "resume review note must name timing: {resume_prompt}"
        );

        // Edit timing to every 1 minute while the resume question waits.
        crate::schedule::update_schedule(
            &gateway.state,
            created.id,
            UpdateScheduleRequest {
                spec: Some(ScheduleSpec::Interval {
                    every: "every 1 minutes".into(),
                }),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let err = schedule_tool
            .execute(resume_params, &resume_ctx)
            .await
            .expect_err("resume must refuse after schedule timing changed");
        assert!(err.to_string().contains("changed while waiting"), "{err}");
        let stored = gateway
            .storage
            .get_schedule(created.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            stored.status,
            ScheduleStatus::Paused,
            "refused resume must leave schedule paused"
        );

        // 2. Timing-only update shows New timing in its review note.
        let timing_update_params = json!({
            "action": "update",
            "schedule_id": created.id.to_string(),
            "timing": "cron",
            "cron": "0 0 9 * * *",
        });
        let update_ctx = ctx.clone().with_call_admission(Admission::default());
        let _ = dispatcher
            .dispatch(
                "schedule",
                timing_update_params.clone(),
                &update_ctx,
                &gateway.agent_id,
            )
            .await
            .unwrap_err();
        let update_prompt = dispatcher
            .approval_prompt("schedule", None, &timing_update_params, &update_ctx)
            .await;
        assert!(
            update_prompt.contains("New timing: on cron 0 0 9 * * *."),
            "timing-only update must show proposed timing: {update_prompt}"
        );

        // 3. Create distinguishes one-off and recurring work in its review note.
        for (params, expected_timing) in [
            (
                json!({
                    "action": "create",
                    "message": "One-off reminder",
                    "timing": "once",
                    "at": "2028-06-01T12:00:00Z",
                    "session": "fresh",
                    "agent_id": gateway.agent_id,
                }),
                "Timing: once at 2028-06-01T12:00:00Z.",
            ),
            (
                json!({
                    "action": "create",
                    "message": "Recurring check",
                    "timing": "every",
                    "every": "every 15 minutes",
                    "session": "fresh",
                    "agent_id": gateway.agent_id,
                }),
                "Timing: every 15 minutes.",
            ),
        ] {
            let create_ctx = ctx.clone().with_call_admission(Admission::default());
            let _ = dispatcher
                .dispatch("schedule", params.clone(), &create_ctx, &gateway.agent_id)
                .await
                .unwrap_err();
            let create_prompt = dispatcher
                .approval_prompt("schedule", None, &params, &create_ctx)
                .await;
            assert!(
                create_prompt.contains(expected_timing),
                "create review note must include `{expected_timing}`: {create_prompt}"
            );
        }
    }

    /// `schedule(action: "send_again")` binds the exact run and expected
    /// delivery set (both implicit and explicit destination) in `VersionReview`,
    /// names the run and destinations in the question, and refuses if the
    /// deliveries change before execution so an uncertain destination cannot be
    /// sent to on an approval meant for a failed one.
    #[tokio::test(flavor = "multi_thread")]
    async fn schedule_send_again_binds_run_and_expected_deliveries() {
        use std::sync::Arc;

        use crate::channel_gateway::{DeliveryTarget, ExternalChannelIntegration};
        use crate::tool::schedule::ScheduleTool;
        use swage_protocol::client::question::QuestionSubject;
        use swage_protocol::client::schedule::{
            CreateScheduleRequest, RunDeliveryStatus, ScheduleRunState, ScheduleRunTrigger,
            ScheduleSpec, SessionPolicy,
        };
        use swage_storage::{
            DeliveryStore, NewScheduleDeliveries, NewScheduleRun, ScheduleCreator,
            ScheduleRunUpdate, ScheduleStore,
        };
        use swage_tool::admission::Admission;

        let gateway = started().await;
        let ctx = gateway.context();
        let created = crate::schedule::create_schedule(
            &gateway.state,
            CreateScheduleRequest {
                message: "Status digest".into(),
                spec: ScheduleSpec::Interval {
                    every: "every 1 hours".into(),
                },
                session: SessionPolicy::Fresh {
                    topic_id: None,
                    agent_id: gateway.agent_id.clone(),
                },
                routing: None,
                gate: None,
                script: None,
            },
            ScheduleCreator::User,
        )
        .await
        .unwrap();

        let run = gateway
            .storage
            .create_schedule_run(NewScheduleRun::pending(
                created.id,
                ScheduleRunTrigger::Manual,
                None,
            ))
            .await
            .unwrap();
        gateway
            .storage
            .update_schedule_run(
                run.id,
                ScheduleRunUpdate {
                    state: Some(ScheduleRunState::Failed),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        let chat_target = serde_json::to_value(DeliveryTarget::Channel {
            integration: ExternalChannelIntegration::Telegram,
            account: "bot-7".into(),
            conversation: "chat-99".into(),
        })
        .unwrap();
        let webhook_target = serde_json::to_value(DeliveryTarget::Webhook {
            url: "https://hooks.example.com/private-hook?key=SECRET_TOKEN".into(),
        })
        .unwrap();
        let mut deliveries = gateway
            .storage
            .begin_schedule_deliveries(NewScheduleDeliveries {
                run_id: run.id,
                session_id: None,
                turn_id: None,
                targets: vec![chat_target, webhook_target],
                content: "digest body".into(),
                is_output: true,
            })
            .await
            .unwrap();
        deliveries[0].status = RunDeliveryStatus::Failed;
        deliveries[0].error = Some("rate limited".into());
        gateway
            .storage
            .record_schedule_progress(&deliveries[0], false)
            .await
            .unwrap();
        deliveries[1].status = RunDeliveryStatus::Uncertain;
        deliveries[1].error = Some("timed out".into());
        gateway
            .storage
            .record_schedule_progress(&deliveries[1], false)
            .await
            .unwrap();

        let schedule_tool = ScheduleTool;
        let mut reg = swage_tool::registry::ToolRegistry::new();
        reg.register_builtin(Arc::new(ScheduleTool)).unwrap();
        let dispatcher = crate::tool::ToolDispatcher::new(
            Arc::new(reg),
            swage_tool::permission::PermissionConfig {
                allow: vec!["*".into()],
                require_approval: vec![swage_tool::permission::RequireApprovalEntry {
                    tool_name: "schedule".into(),
                    ..Default::default()
                }],
                ..Default::default()
            },
            Arc::new(swage_tool::rate_limit::RateLimiter::new()),
            swage_tool::rate_limit::RateLimitConfig::default(),
            Arc::new(swage_safety::LeakDetector::default()),
            false,
        );

        // 1. Implicit send_again selects only the failed delivery (position 0)
        //    and names both run_id and that destination in the worded question.
        let implicit_params = json!({
            "action": "send_again",
            "schedule_id": created.id.to_string(),
            "run_id": run.id.to_string(),
        });
        let implicit_ctx = ctx.clone().with_call_admission(Admission::default());
        let paused = dispatcher
            .dispatch(
                "schedule",
                implicit_params.clone(),
                &implicit_ctx,
                &gateway.agent_id,
            )
            .await
            .unwrap_err();
        let swage_core::ToolError::RequiresApproval { call } = paused else {
            panic!("send_again: expected RequiresApproval");
        };
        assert!(matches!(call.subject, QuestionSubject::ToolVersion { .. }));
        let implicit_asked = dispatcher
            .approval_prompt("schedule", None, &implicit_params, &implicit_ctx)
            .await;
        let implicit_worded = crate::question::wording::in_words_for_schedule(
            &gateway.state,
            gateway.session_id,
            &gateway.agent_id,
            None,
            &call.subject,
            Some(&("schedule".into(), implicit_params.clone())),
            implicit_asked,
        )
        .await;
        assert!(
            implicit_worded.contains("send the output again for the schedule")
                && implicit_worded.contains(&run.id.to_string())
                && implicit_worded.contains("telegram chat chat-99 via bot-7")
                && !implicit_worded.contains("hooks.example.com"),
            "implicit send_again must show run and only the failed destination: {implicit_worded}"
        );

        // 2. Explicit destination=1 shows the webhook origin without leaking
        //    its secret path/query.
        let explicit_params = json!({
            "action": "send_again",
            "schedule_id": created.id.to_string(),
            "run_id": run.id.to_string(),
            "destination": 1,
        });
        let explicit_ctx = ctx.clone().with_call_admission(Admission::default());
        let _ = dispatcher
            .dispatch(
                "schedule",
                explicit_params.clone(),
                &explicit_ctx,
                &gateway.agent_id,
            )
            .await
            .unwrap_err();
        let explicit_prompt = dispatcher
            .approval_prompt("schedule", None, &explicit_params, &explicit_ctx)
            .await;
        assert!(
            explicit_prompt.contains(&run.id.to_string())
                && explicit_prompt.contains("Webhook (https://hooks.example.com)")
                && explicit_prompt.contains("uncertain"),
            "explicit send_again must name destination and state: {explicit_prompt}"
        );
        assert!(
            !explicit_prompt.contains("private-hook") && !explicit_prompt.contains("SECRET_TOKEN"),
            "webhook secret path/query must stay redacted: {explicit_prompt}"
        );

        // 3. While the implicit request waits, the failed delivery succeeds
        //    elsewhere. Approving the original request must refuse rather than
        //    retrying the uncertain webhook.
        deliveries[0].status = RunDeliveryStatus::Sent;
        deliveries[0].error = None;
        gateway
            .storage
            .record_schedule_progress(&deliveries[0], false)
            .await
            .unwrap();
        let err = schedule_tool
            .execute(implicit_params, &implicit_ctx)
            .await
            .expect_err("send_again must refuse when deliveries changed while waiting");
        assert!(err.to_string().contains("changed while waiting"), "{err}");
        let after = gateway.storage.list_run_deliveries(run.id).await.unwrap();
        assert_eq!(
            after[1].status,
            RunDeliveryStatus::Uncertain,
            "uncertain destination must not have been retried"
        );
    }

    /// A delayed approval to `stop_script` cannot stop a later run that started
    /// after the reviewed run finished.
    #[tokio::test(flavor = "multi_thread")]
    async fn schedule_stop_script_refuses_to_stop_a_subsequent_run() {
        use std::sync::Arc;
        use std::time::Duration;

        use crate::tool::schedule::ScheduleTool;
        use swage_protocol::client::question::QuestionSubject;
        use swage_protocol::client::schedule::{
            CreateScheduleRequest, ScheduleScript, ScheduleSpec, ScriptFollowUp, SessionPolicy,
        };
        use swage_storage::ScheduleCreator;
        use swage_tool::admission::Admission;
        use uuid::Uuid;

        let gateway = started().await;
        let ctx = gateway.context();
        let created = crate::schedule::create_schedule(
            &gateway.state,
            CreateScheduleRequest {
                message: "Long script job".into(),
                spec: ScheduleSpec::Interval {
                    every: "every 1 hours".into(),
                },
                session: SessionPolicy::Fresh {
                    topic_id: None,
                    agent_id: gateway.agent_id.clone(),
                },
                routing: None,
                gate: None,
                script: Some(ScheduleScript {
                    command: "sleep 30".into(),
                    timeout_secs: Some(60),
                    then: ScriptFollowUp::DeliverOutput,
                    needs: vec![],
                }),
            },
            ScheduleCreator::User,
        )
        .await
        .unwrap();

        let schedule_tool = ScheduleTool;
        let mut reg = swage_tool::registry::ToolRegistry::new();
        reg.register_builtin(Arc::new(ScheduleTool)).unwrap();
        let dispatcher = crate::tool::ToolDispatcher::new(
            Arc::new(reg),
            swage_tool::permission::PermissionConfig {
                allow: vec!["*".into()],
                require_approval: vec![swage_tool::permission::RequireApprovalEntry {
                    tool_name: "schedule".into(),
                    ..Default::default()
                }],
                ..Default::default()
            },
            Arc::new(swage_tool::rate_limit::RateLimiter::new()),
            swage_tool::rate_limit::RateLimitConfig::default(),
            Arc::new(swage_safety::LeakDetector::default()),
            false,
        );

        let wait_for_running = |expected_not: Option<Uuid>| {
            let state = gateway.state.clone();
            let id = created.id;
            async move {
                tokio::time::timeout(Duration::from_secs(10), async {
                    loop {
                        if let Some(run_id) = crate::schedule::running_script_run_id(&state, id)
                            && Some(run_id) != expected_not
                        {
                            return run_id;
                        }
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                })
                .await
                .expect("script enters running_scripts")
            }
        };

        // Start run A and review stop_script against it.
        let firing_a = crate::schedule::fire_now(
            &gateway.state,
            created.id,
            crate::config_change::RouteCaller::PERSON,
        )
        .await
        .unwrap();
        let run_a = wait_for_running(None).await;

        let stop_params = json!({"action": "stop_script", "schedule_id": created.id.to_string()});
        let stop_ctx = ctx.clone().with_call_admission(Admission::default());
        let paused = dispatcher
            .dispatch(
                "schedule",
                stop_params.clone(),
                &stop_ctx,
                &gateway.agent_id,
            )
            .await
            .unwrap_err();
        let swage_core::ToolError::RequiresApproval { call } = paused else {
            panic!("stop_script: expected RequiresApproval");
        };
        assert!(matches!(call.subject, QuestionSubject::ToolVersion { .. }));
        let stop_asked = dispatcher
            .approval_prompt("schedule", None, &stop_params, &stop_ctx)
            .await;
        let stop_worded = crate::question::wording::in_words_for_schedule(
            &gateway.state,
            gateway.session_id,
            &gateway.agent_id,
            None,
            &call.subject,
            Some(&("schedule".into(), stop_params.clone())),
            stop_asked,
        )
        .await;
        assert!(
            stop_worded.contains("stop the running script of the schedule")
                && stop_worded.contains(&run_a.to_string())
                && stop_worded.contains("sleep 30"),
            "stop_script question must name run_id and script: {stop_worded}"
        );

        // End run A and start a subsequent run B while approval waits.
        crate::schedule::stop_script(
            &gateway.state,
            created.id,
            crate::config_change::RouteCaller::PERSON,
        )
        .await
        .unwrap();
        let _ = firing_a.begun(&gateway.state).await;
        let firing_b = crate::schedule::fire_now(
            &gateway.state,
            created.id,
            crate::config_change::RouteCaller::PERSON,
        )
        .await
        .unwrap();
        let run_b = wait_for_running(Some(run_a)).await;

        // Executing the delayed approval for run A must refuse and leave run B active.
        let err = schedule_tool
            .execute(stop_params, &stop_ctx)
            .await
            .expect_err("delayed stop_script must refuse to stop subsequent run B");
        assert!(err.to_string().contains("changed while waiting"), "{err}");
        assert_eq!(
            crate::schedule::running_script_run_id(&gateway.state, created.id),
            Some(run_b),
            "subsequent run B must still be running"
        );

        // Clean up run B so no background script task remains.
        crate::schedule::stop_script(
            &gateway.state,
            created.id,
            crate::config_change::RouteCaller::PERSON,
        )
        .await
        .unwrap();
        let _ = firing_b.begun(&gateway.state).await;
    }

    /// Both named and inline `workflow_run` questions show `args` and `budget`
    /// in the worded prompt and bind them in `VersionReview`, so calls with
    /// different inputs produce distinct questions and cannot reuse an answer.
    #[tokio::test(flavor = "multi_thread")]
    async fn workflow_run_binds_and_shows_args_and_budget_for_inline_and_named() {
        use std::sync::Arc;

        use crate::tool::workflow_run::WorkflowRunTool;
        use crate::tool::workflow_save::WorkflowSaveTool;
        use swage_protocol::client::question::QuestionSubject;
        use swage_tool::admission::Admission;

        let gateway = started().await;
        let ctx = gateway.context();
        let script = "export const meta = { name: 'delegate-task', description: 'Run task' };\nexport default async function({ args }) { return await agent(args.task); }\n";
        WorkflowSaveTool
            .execute(
                json!({"action": "save", "name": "delegate-task", "source": script}),
                &ctx,
            )
            .await
            .unwrap();

        let mut reg = swage_tool::registry::ToolRegistry::new();
        reg.register_builtin(Arc::new(WorkflowRunTool)).unwrap();
        let dispatcher = crate::tool::ToolDispatcher::new(
            Arc::new(reg),
            swage_tool::permission::PermissionConfig {
                allow: vec!["*".into()],
                require_approval: vec![swage_tool::permission::RequireApprovalEntry {
                    tool_name: "workflow_run".into(),
                    ..Default::default()
                }],
                ..Default::default()
            },
            Arc::new(swage_tool::rate_limit::RateLimiter::new()),
            swage_tool::rate_limit::RateLimitConfig::default(),
            Arc::new(swage_safety::LeakDetector::default()),
            false,
        );

        let cases = [
            (
                "named",
                json!({
                    "name": "delegate-task",
                    "args": { "task": "audit staging" },
                    "budget": { "max_agent_calls": 3 },
                }),
                json!({
                    "name": "delegate-task",
                    "args": { "task": "wipe production" },
                    "budget": { "max_agent_calls": 3 },
                }),
            ),
            (
                "inline",
                json!({
                    "source": script,
                    "args": { "task": "audit staging" },
                    "budget": { "max_agent_calls": 3 },
                }),
                json!({
                    "source": script,
                    "args": { "task": "wipe production" },
                    "budget": { "max_agent_calls": 3 },
                }),
            ),
        ];

        for (label, params_a, params_b) in cases {
            let ctx_a = ctx.clone().with_call_admission(Admission::default());
            let paused_a = dispatcher
                .dispatch("workflow_run", params_a.clone(), &ctx_a, &gateway.agent_id)
                .await
                .unwrap_err();
            let swage_core::ToolError::RequiresApproval { call: call_a } = paused_a else {
                panic!("{label}: expected RequiresApproval");
            };
            let QuestionSubject::ToolVersion {
                digest: digest_a, ..
            } = &call_a.subject
            else {
                panic!("{label}: expected ToolVersion");
            };
            let asked_a = dispatcher
                .approval_prompt("workflow_run", None, &params_a, &ctx_a)
                .await;
            let worded_a = crate::question::wording::in_words_for_schedule(
                &gateway.state,
                gateway.session_id,
                &gateway.agent_id,
                None,
                &call_a.subject,
                Some(&("workflow_run".into(), params_a.clone())),
                asked_a,
            )
            .await;
            assert!(
                worded_a.contains("audit staging") && worded_a.contains("max_agent_calls"),
                "{label}: worded prompt must include args and budget: {worded_a}"
            );

            let ctx_b = ctx.clone().with_call_admission(Admission::default());
            let paused_b = dispatcher
                .dispatch("workflow_run", params_b.clone(), &ctx_b, &gateway.agent_id)
                .await
                .unwrap_err();
            let swage_core::ToolError::RequiresApproval { call: call_b } = paused_b else {
                panic!("{label}: expected RequiresApproval for params_b");
            };
            let QuestionSubject::ToolVersion {
                digest: digest_b, ..
            } = &call_b.subject
            else {
                panic!("{label}: expected ToolVersion for params_b");
            };
            assert_ne!(
                digest_a, digest_b,
                "{label}: distinct workflow args must produce distinct reviewed digests"
            );

            // Executing params_b with ctx_a's reviewed version must refuse.
            let err = WorkflowRunTool
                .execute(params_b, &ctx_a)
                .await
                .expect_err(&format!(
                    "{label}: workflow_run must refuse different args than reviewed"
                ));
            assert!(
                err.to_string().contains("changed while waiting"),
                "{label}: {err}"
            );
        }
    }
}
