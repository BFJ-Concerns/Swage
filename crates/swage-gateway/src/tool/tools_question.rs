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
/// (`agent` or `task` and scope) plus a whole-record snapshot of the stored
/// definition and proposed call. Including `before` and `snapshot` ensures a
/// concurrent edit to either tools or non-tool fields (such as model,
/// instructions, output schema, or retries) invalidates an earlier yes.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct DefinedTools {
    pub(crate) target: Value,
    pub(crate) before: Option<Value>,
    pub(crate) after: Option<Value>,
    pub(crate) snapshot: Value,
}

impl DefinedTools {
    pub(crate) fn new(target: Value, before: Option<Value>, after: Option<Value>) -> Self {
        Self {
            target,
            before,
            after,
            snapshot: Value::Null,
        }
    }

    pub(crate) fn with_snapshot(
        target: Value,
        before: Option<Value>,
        after: Option<Value>,
        snapshot: Value,
    ) -> Self {
        Self {
            target,
            before,
            after,
            snapshot,
        }
    }

    /// This change as a call's review keeps what it is about.
    pub(crate) fn as_change(&self) -> Value {
        serde_json::json!({
            "target": self.target,
            "before": self.before,
            "after": self.after,
            "snapshot": self.snapshot,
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

/// Whether `yes_to` obtained a fresh approval during execution (replacing any
/// earlier approval carried in `ctx.allowed_change` / `ctx.reviewed_version()`)
/// or relied on the approval already attached to the call.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ApprovedLimit {
    Inherited,
    Fresh(Value),
}

impl ApprovedLimit {
    pub(crate) fn is_fresh(&self) -> bool {
        matches!(self, Self::Fresh(_))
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
) -> Result<ApprovedLimit, ToolError> {
    let Some(changed) = changed else {
        return Ok(ApprovedLimit::Inherited);
    };
    let as_change = changed.as_change();
    let allowed = gateway_context(ctx).and_then(|context| context.allowed_change.as_ref());
    if allowed == Some(&as_change)
        || session(ctx).is_some_and(|policy| !policy.ask_before_changes && !policy.reviews_calls())
    {
        return Ok(ApprovedLimit::Inherited);
    }
    let digest = swage_core::canonical_json_hash(&as_change);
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
    Ok(ApprovedLimit::Fresh(as_change))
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
/// person was `asked` about (or approved at dispatch, unless `yes_to` obtained
/// a fresh yes for `asked`).
pub(crate) fn still_as_asked(
    tool: &str,
    now: Option<&DefinedTools>,
    asked: Option<&DefinedTools>,
    approved: &ApprovedLimit,
    ctx: &dyn ToolContext,
) -> Result<(), ToolError> {
    let expected = match approved {
        ApprovedLimit::Fresh(fresh) => Some(fresh),
        ApprovedLimit::Inherited => {
            gateway_context(ctx).and_then(|context| context.allowed_change.as_ref())
        }
    };
    let mismatch = now != asked
        || expected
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
        reg.register_builtin(std::sync::Arc::new(crate::tool::workflows::SCRIPTS))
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
            .dispatch(
                "workflow_scripts",
                save_a.clone(),
                &ctx_a,
                &gateway.agent_id,
            )
            .await
            .unwrap_err();
        let swage_core::ToolError::RequiresApproval { call: call_a } = paused_a else {
            panic!("expected RequiresApproval");
        };
        let prompt_a = dispatcher
            .approval_prompt("workflow_scripts", None, &save_a, &ctx_a)
            .await;
        assert!(prompt_a.contains("actual-flow"), "{prompt_a}");
        assert!(prompt_a.contains("script-one"), "{prompt_a}");

        let admission_b = Admission::default();
        let ctx_b = ctx.clone().with_call_admission(admission_b.clone());
        let paused_b = dispatcher
            .dispatch("workflow_scripts", save_b, &ctx_b, &gateway.agent_id)
            .await
            .unwrap_err();
        let swage_core::ToolError::RequiresApproval { call: call_b } = paused_b else {
            panic!("expected RequiresApproval");
        };
        assert!(matches!(
            &call_a.subject,
            QuestionSubject::ToolVersion { tool, .. } if tool == "workflow_save"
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

        let err = dispatcher
            .dispatch_approved(&call_a.name, call_a.arguments, &ctx_a, &gateway.agent_id)
            .await
            .expect_err("concurrent save must invalidate earlier version review");
        assert!(err.to_string().contains("changed while waiting"), "{err}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn agent_and_task_definition_reject_stale_before_tools_and_invalid_scope() {
        use swage_storage::{AgentDefinitionStore, TaskDefinitionStore};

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
        gateway
            .storage
            .upsert_agent_definition(swage_storage::NewAgentDefinition {
                id: "heron".into(),
                topic_id: None,
                display_name: "Heron".into(),
                description: "Watches the pond.".into(),
                instructions: "Watch the pond.".into(),
                model_id: None,
                tool_permissions: Some(json!({"allow": ["file_list"], "deny": [], "bundles": {}})),
                skills: vec![],
                output_schema: None,
                output_max_retries: None,
                light_work: false,
            })
            .await
            .unwrap();

        // Concurrent edit changes before-tools from A to B. Because
        // `approved_ctx.allowed_change` bound A -> C, `yes_to` refuses to reuse
        // that approval and asks afresh (failing here since no person approves).
        let refusing_agent = Person::who(false);
        let approved_ctx = approved_ctx.with_questions(Some(refusing_agent.clone()));
        let err = AgentDefinitionTool
            .execute(update_to_c, &approved_ctx)
            .await
            .expect_err("concurrent edit to before-tools must block stale update");
        assert!(
            !refusing_agent.asked().is_empty(),
            "stale approval must not be reused: {err}"
        );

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
        use swage_storage::{AgentDefinitionStore, ApprovalStore, TaskDefinitionStore};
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
                gateway
                    .storage
                    .upsert_agent_definition(swage_storage::NewAgentDefinition {
                        id: "finch".into(),
                        topic_id: None,
                        display_name: "Finch".into(),
                        description: "Checks notes.".into(),
                        instructions: "Check notes.".into(),
                        model_id: None,
                        tool_permissions: Some(
                            json!({"allow": ["file_list"], "deny": [], "bundles": {}}),
                        ),
                        skills: vec![],
                        output_schema: None,
                        output_max_retries: None,
                        light_work: false,
                    })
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
                gateway
                    .storage
                    .upsert_agent_definition(swage_storage::NewAgentDefinition {
                        id: "finch".into(),
                        topic_id: None,
                        display_name: "Finch".into(),
                        description: "Checks notes.".into(),
                        instructions: "Check notes.".into(),
                        model_id: None,
                        tool_permissions: Some(
                            json!({"allow": ["file_read"], "deny": [], "bundles": {}}),
                        ),
                        skills: vec![],
                        output_schema: None,
                        output_max_retries: None,
                        light_work: false,
                    })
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
        // Wait until both spawned calls have passed `yes_to`, acquired their
        // per-tool write lock, and parked on `config_updates`.
        while gateway.state.agent_definition_writes.try_lock().is_ok()
            || gateway.state.task_definition_writes.try_lock().is_ok()
        {
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }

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
                    times: None,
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
                    times: None,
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
                    times: None,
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
                    times: None,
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
            update_prompt.contains("New timing: on cron 0 0 9 * * *, read in UTC."),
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
                    times: None,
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
                withdrawn: Vec::new(),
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
                    times: None,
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

    #[tokio::test(flavor = "multi_thread")]
    async fn send_again_and_stop_script_show_the_actual_run_after_the_schedule_is_edited() {
        use std::sync::Arc;
        use std::time::Duration;

        use crate::channel_gateway::{DeliveryTarget, ExternalChannelIntegration};
        use crate::tool::schedule::ScheduleTool;
        use swage_protocol::client::schedule::{
            CreateScheduleRequest, ScheduleRunState, ScheduleRunTrigger, ScheduleScript,
            ScheduleScriptUpdate, ScheduleSpec, ScriptFollowUp, SessionPolicy,
            UpdateScheduleRequest,
        };
        use swage_storage::{
            DeliveryStore, NewScheduleDeliveries, NewScheduleRun, ScheduleCreator,
            ScheduleRunUpdate, ScheduleStore, SecretStore,
        };
        use swage_tool::admission::Admission;

        let gateway = started().await;
        let ctx = gateway.context();
        let created = crate::schedule::create_schedule(
            &gateway.state,
            CreateScheduleRequest {
                message: "Original digest work".into(),
                spec: ScheduleSpec::Interval {
                    every: "every 1 hours".into(),
                    times: None,
                },
                session: SessionPolicy::Fresh {
                    topic_id: None,
                    agent_id: gateway.agent_id.clone(),
                },
                routing: None,
                gate: None,
                script: Some(ScheduleScript {
                    command: "sleep 30".into(),
                    then: ScriptFollowUp::DeliverOutput,
                    timeout_secs: Some(60),
                    needs: Vec::new(),
                }),
            },
            ScheduleCreator::User,
        )
        .await
        .unwrap();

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

        // Start a script run, then edit the schedule to completely different work.
        let firing = crate::schedule::fire_now(
            &gateway.state,
            created.id,
            crate::config_change::RouteCaller::PERSON,
        )
        .await
        .unwrap();
        let run_a = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Some(run_id) =
                    crate::schedule::running_script_run_id(&gateway.state, created.id)
                {
                    return run_id;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("script enters running_scripts");

        crate::schedule::update_schedule(
            &gateway.state,
            created.id,
            UpdateScheduleRequest {
                message: Some("Completely unrelated later instructions".into()),
                script: Some(ScheduleScriptUpdate::Set(ScheduleScript {
                    command: "echo replacement".into(),
                    then: ScriptFollowUp::DeliverOutput,
                    timeout_secs: Some(60),
                    needs: Vec::new(),
                })),
                ..Default::default()
            },
        )
        .await
        .unwrap();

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
            stop_worded.contains(&run_a.to_string())
                && stop_worded.contains("Original digest work")
                && stop_worded.contains("sleep 30")
                && !stop_worded.contains("Completely unrelated later instructions")
                && !stop_worded.contains("echo replacement"),
            "stop_script must show the actual running run rather than edited instructions: {stop_worded}"
        );

        crate::schedule::stop_script(
            &gateway.state,
            created.id,
            crate::config_change::RouteCaller::PERSON,
        )
        .await
        .unwrap();
        let _ = firing.begun(&gateway.state).await;

        // Now create a run with its own authorised instructions and a withheld
        // delivery, then edit the schedule again before asking to send_again.
        let run = gateway
            .storage
            .create_schedule_run(
                NewScheduleRun::pending(created.id, ScheduleRunTrigger::Manual, None)
                    .with_authorised(
                        "Quarterly finance summary".into(),
                        serde_json::json!({"store_local_output": true}),
                    ),
            )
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
        let target = serde_json::to_value(DeliveryTarget::Channel {
            integration: ExternalChannelIntegration::Telegram,
            account: "bot-7".into(),
            conversation: "chat-99".into(),
        })
        .unwrap();
        gateway
            .storage
            .begin_schedule_deliveries(NewScheduleDeliveries {
                run_id: run.id,
                session_id: None,
                turn_id: None,
                targets: vec![target],
                withdrawn: vec![(
                    0,
                    "This destination was removed from the schedule before this run finished."
                        .into(),
                )],
                content: "Actual output with newly-secret-4711 inside".into(),
                is_output: true,
            })
            .await
            .unwrap();
        gateway
            .storage
            .registered_secret_values()
            .replace(vec!["newly-secret-4711".into()]);

        crate::schedule::update_schedule(
            &gateway.state,
            created.id,
            UpdateScheduleRequest {
                message: Some("Brand new schedule work".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let retry_params = json!({
            "action": "send_again",
            "schedule_id": created.id.to_string(),
            "run_id": run.id.to_string(),
        });
        let retry_ctx = ctx.clone().with_call_admission(Admission::default());
        let paused = dispatcher
            .dispatch(
                "schedule",
                retry_params.clone(),
                &retry_ctx,
                &gateway.agent_id,
            )
            .await
            .unwrap_err();
        let swage_core::ToolError::RequiresApproval { call } = paused else {
            panic!("send_again: expected RequiresApproval");
        };
        let retry_asked = dispatcher
            .approval_prompt("schedule", None, &retry_params, &retry_ctx)
            .await;
        let retry_worded = crate::question::wording::in_words_for_schedule(
            &gateway.state,
            gateway.session_id,
            &gateway.agent_id,
            None,
            &call.subject,
            Some(&("schedule".into(), retry_params)),
            retry_asked,
        )
        .await;
        assert!(
            retry_worded.contains(&run.id.to_string())
                && retry_worded.contains("Quarterly finance summary")
                && retry_worded.contains("Actual output with")
                && !retry_worded.contains("newly-secret-4711")
                && retry_worded.contains("removed from the schedule")
                && !retry_worded.contains("Brand new schedule work"),
            "send_again must show the actual run, masked message, and withdrawal reason: {retry_worded}"
        );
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

    /// Mutate every field of a stored `Schedule`, `EffectiveWorkflow`, and
    /// `WorkflowScriptRecord` in turn, verifying that every field not left out
    /// by name invalidates an earlier yes, and also verifying end-to-end that
    /// changing a workflow's delivery grant (webhook or surface) or a topic's
    /// default agent selector while approval waits causes refusal.
    #[tokio::test(flavor = "multi_thread")]
    async fn stored_schedule_and_workflow_field_mutations_invalidate_earlier_yes() {
        use std::sync::Arc;

        use chrono::{Duration, Utc};
        use swage_protocol::client::question::QuestionSubject;
        use swage_protocol::client::schedule::{
            GateConfig, ScheduleScript, ScheduleStatus, ScriptFollowUp, SessionPolicy,
        };
        use swage_storage::{
            AgentDefinitionStore, NewAgentDefinition, NewSurface, NewWorkflowScript, Schedule,
            ScheduleCreator, ScheduleKind, ScheduleTerms, SurfaceStore, TopicStore,
            UpdateWorkflowScript, WorkflowScriptLimits, WorkflowScriptRecord,
            WorkflowScriptVersion, WorkflowStore,
        };
        use swage_tool::admission::Admission;
        use uuid::Uuid;

        // --- Part 1: Every field of `Schedule` ---
        let base_time = Utc::now();
        let base_schedule = Schedule {
            id: Uuid::new_v4(),
            message: "Original message".into(),
            status: ScheduleStatus::Active,
            kind: ScheduleKind::Interval,
            expression: "every 1 hours".into(),
            terms: ScheduleTerms {
                time_zone: Some("Europe/London".into()),
                times: Some(3),
                times_left: Some(3),
            },
            session_policy: SessionPolicy::Fresh {
                topic_id: Some(Uuid::new_v4()),
                agent_id: "assistant".into(),
            },
            creator: ScheduleCreator::User,
            delivery_routing: json!({"deliver_to_origin": false, "store_local_output": true}),
            gate: Some(GateConfig {
                model: "local:fast".into(),
                criteria: Some("Check A".into()),
                observations: vec![],
            }),
            limits_handed_on: Some(json!({"preset": "workspace"})),
            script: Some(ScheduleScript {
                command: "echo a".into(),
                timeout_secs: Some(30),
                then: ScriptFollowUp::WakeAgent,
                needs: vec![],
            }),
            next_run_at: Some(base_time + Duration::hours(1)),
            last_run_at: Some(base_time - Duration::hours(1)),
            created_at: base_time - Duration::days(1),
            updated_at: base_time,
        };
        let base_digest = swage_storage::model::schedule_work_digest(&base_schedule);

        type FieldMutation<'a, T> = (&'static str, bool, Box<dyn Fn(&mut T) + 'a>);

        // Exhaustive list matching every field of `Schedule`:
        // (field_name, expected_excluded, mutator)
        let schedule_fields: Vec<FieldMutation<'_, Schedule>> = vec![
            ("id", true, Box::new(|s| s.id = Uuid::new_v4())),
            (
                "status",
                true,
                Box::new(|s| s.status = ScheduleStatus::Paused),
            ),
            (
                "next_run_at",
                true,
                Box::new(|s| s.next_run_at = Some(base_time + Duration::hours(2))),
            ),
            (
                "last_run_at",
                true,
                Box::new(|s| s.last_run_at = Some(base_time)),
            ),
            (
                "created_at",
                true,
                Box::new(|s| s.created_at = base_time - Duration::days(2)),
            ),
            (
                "updated_at",
                true,
                Box::new(|s| s.updated_at = base_time + Duration::seconds(5)),
            ),
            (
                "message",
                false,
                Box::new(|s| s.message = "Edited message".into()),
            ),
            ("kind", false, Box::new(|s| s.kind = ScheduleKind::Cron)),
            (
                "expression",
                false,
                Box::new(|s| s.expression = "every 5 minutes".into()),
            ),
            (
                "terms",
                false,
                Box::new(|s| s.terms.time_zone = Some("Asia/Tokyo".into())),
            ),
            ("terms", false, Box::new(|s| s.terms.times = None)),
            // The clock counts these down as it runs what was agreed to.
            ("terms", true, Box::new(|s| s.terms.times_left = Some(1))),
            (
                "session_policy",
                false,
                Box::new(|s| {
                    s.session_policy = SessionPolicy::Continuation {
                        session_id: Uuid::new_v4(),
                    };
                }),
            ),
            (
                "creator",
                false,
                Box::new(|s| {
                    s.creator = ScheduleCreator::Agent {
                        agent_id: "writer".into(),
                    };
                }),
            ),
            (
                "delivery_routing",
                false,
                Box::new(|s| {
                    s.delivery_routing = json!({
                        "deliver_to_origin": false,
                        "store_local_output": false,
                        "explicit_targets": [{"kind": "webhook", "url": "https://hooks.example.com/a"}]
                    });
                }),
            ),
            ("gate", false, Box::new(|s| s.gate = None)),
            (
                "limits_handed_on",
                false,
                Box::new(|s| s.limits_handed_on = None),
            ),
            ("script", false, Box::new(|s| s.script = None)),
        ];
        // Guard against drift if a field is added to `Schedule`.
        let schedule_json_keys: std::collections::BTreeSet<String> =
            serde_json::to_value(&base_schedule)
                .unwrap()
                .as_object()
                .unwrap()
                .keys()
                .cloned()
                .collect();
        let tested_schedule_keys: std::collections::BTreeSet<String> = schedule_fields
            .iter()
            .map(|(name, _, _)| (*name).to_owned())
            .collect();
        assert_eq!(
            tested_schedule_keys, schedule_json_keys,
            "every Schedule field must be listed in schedule_fields"
        );
        for (name, excluded, mutate) in schedule_fields {
            let mut mutated = base_schedule.clone();
            mutate(&mut mutated);
            let digest = swage_storage::model::schedule_work_digest(&mutated);
            if excluded {
                assert_eq!(
                    digest, base_digest,
                    "excluded Schedule field `{name}` must not invalidate schedule_work_digest"
                );
            } else {
                assert_ne!(
                    digest, base_digest,
                    "mutating Schedule field `{name}` must invalidate schedule_work_digest"
                );
            }
        }

        // --- Part 2: Every field of `EffectiveWorkflow` and `WorkflowScriptRecord` ---
        let base_wf = crate::workflow::resolution::EffectiveWorkflow {
            id: Uuid::new_v4(),
            topic_id: Uuid::new_v4(),
            name: "audit".into(),
            description: "Desc A".into(),
            head_version: 1,
            source: "export default async () => 1;".into(),
            script_version_id: Some(Uuid::new_v4()),
            delivery_grant: Some(json!([{"kind": "webhook", "url": "https://a.example.com/hook"}])),
            captured_sources_grant: false,
            created_at: base_time - Duration::days(1),
            updated_at: base_time,
            immutable: false,
            carrying_skill: Some("skill-a".into()),
            argument_schema: Some(json!({"type": "object"})),
            task: Some("task-a".into()),
            held: WorkflowScriptLimits {
                limits_handed_on: Some(json!({"preset": "workspace"})),
                held_by: Some(json!([{"session_id": Uuid::new_v4()}])),
            },
        };
        let base_wf_hash =
            swage_core::canonical_json_hash(&base_wf.reviewed_run_identity(&json!({}), None));
        let wf_fields: Vec<FieldMutation<'_, crate::workflow::resolution::EffectiveWorkflow>> = vec![
            (
                "created_at",
                true,
                Box::new(|w| w.created_at = base_time - Duration::days(3)),
            ),
            (
                "updated_at",
                true,
                Box::new(|w| w.updated_at = base_time + Duration::seconds(10)),
            ),
            ("id", false, Box::new(|w| w.id = Uuid::new_v4())),
            ("topic_id", false, Box::new(|w| w.topic_id = Uuid::new_v4())),
            ("name", false, Box::new(|w| w.name = "audit-2".into())),
            (
                "description",
                false,
                Box::new(|w| w.description = "Desc B".into()),
            ),
            ("head_version", false, Box::new(|w| w.head_version = 2)),
            (
                "source",
                false,
                Box::new(|w| w.source = "export default async () => 2;".into()),
            ),
            (
                "script_version_id",
                false,
                Box::new(|w| w.script_version_id = Some(Uuid::new_v4())),
            ),
            (
                "delivery_grant",
                false,
                Box::new(|w| {
                    w.delivery_grant =
                        Some(json!([{"kind": "webhook", "url": "https://b.example.com/hook"}]));
                }),
            ),
            (
                "captured_sources_grant",
                false,
                Box::new(|w| w.captured_sources_grant = true),
            ),
            ("immutable", false, Box::new(|w| w.immutable = true)),
            (
                "carrying_skill",
                false,
                Box::new(|w| w.carrying_skill = Some("skill-b".into())),
            ),
            (
                "argument_schema",
                false,
                Box::new(|w| w.argument_schema = Some(json!({"type": "string"}))),
            ),
            ("task", false, Box::new(|w| w.task = Some("task-b".into()))),
            (
                "held.limits_handed_on",
                false,
                Box::new(|w| w.held.limits_handed_on = None),
            ),
            ("held.held_by", false, Box::new(|w| w.held.held_by = None)),
        ];
        for (name, excluded, mutate) in wf_fields {
            let mut mutated = base_wf.clone();
            mutate(&mut mutated);
            let hash =
                swage_core::canonical_json_hash(&mutated.reviewed_run_identity(&json!({}), None));
            if excluded {
                assert_eq!(
                    hash, base_wf_hash,
                    "excluded EffectiveWorkflow field `{name}` must not invalidate review"
                );
            } else {
                assert_ne!(
                    hash, base_wf_hash,
                    "mutating EffectiveWorkflow field `{name}` must invalidate review"
                );
            }
        }

        // Also check every field of `WorkflowScriptRecord` for `workflow_save`.
        let base_record = WorkflowScriptRecord {
            id: Uuid::new_v4(),
            topic_id: Uuid::new_v4(),
            name: "saved-wf".into(),
            description: "Desc A".into(),
            delivery_grant: Some(json!([{"kind": "webhook", "url": "https://a.example.com"}])),
            captured_sources_grant: false,
            authoring_session_id: Some(Uuid::new_v4()),
            limits_handed_on: Some(json!({"preset": "workspace"})),
            held_by: Some(json!([])),
            head: WorkflowScriptVersion {
                id: Uuid::new_v4(),
                script_id: Uuid::new_v4(),
                version: 1,
                source: "export default async () => 1;".into(),
                created_at: base_time - Duration::hours(2),
            },
            created_at: base_time - Duration::days(1),
            updated_at: base_time,
        };
        let base_rec_hash = swage_core::canonical_json_hash(
            &crate::tool::workflow_save::workflow_script_record_snapshot(&base_record),
        );
        let rec_fields: Vec<FieldMutation<'_, WorkflowScriptRecord>> = vec![
            (
                "created_at",
                true,
                Box::new(|r| r.created_at = base_time - Duration::days(5)),
            ),
            (
                "updated_at",
                true,
                Box::new(|r| r.updated_at = base_time + Duration::seconds(5)),
            ),
            (
                "head.created_at",
                true,
                Box::new(|r| r.head.created_at = base_time),
            ),
            ("id", false, Box::new(|r| r.id = Uuid::new_v4())),
            ("topic_id", false, Box::new(|r| r.topic_id = Uuid::new_v4())),
            ("name", false, Box::new(|r| r.name = "renamed".into())),
            (
                "description",
                false,
                Box::new(|r| r.description = "Desc B".into()),
            ),
            (
                "delivery_grant",
                false,
                Box::new(|r| r.delivery_grant = None),
            ),
            (
                "captured_sources_grant",
                false,
                Box::new(|r| r.captured_sources_grant = true),
            ),
            (
                "authoring_session_id",
                false,
                Box::new(|r| r.authoring_session_id = None),
            ),
            (
                "limits_handed_on",
                false,
                Box::new(|r| r.limits_handed_on = None),
            ),
            ("held_by", false, Box::new(|r| r.held_by = None)),
            ("head.id", false, Box::new(|r| r.head.id = Uuid::new_v4())),
            (
                "head.script_id",
                false,
                Box::new(|r| r.head.script_id = Uuid::new_v4()),
            ),
            ("head.version", false, Box::new(|r| r.head.version = 2)),
            (
                "head.source",
                false,
                Box::new(|r| r.head.source = "export default async () => 2;".into()),
            ),
        ];
        for (name, excluded, mutate) in rec_fields {
            let mut mutated = base_record.clone();
            mutate(&mut mutated);
            let hash = swage_core::canonical_json_hash(
                &crate::tool::workflow_save::workflow_script_record_snapshot(&mutated),
            );
            if excluded {
                assert_eq!(hash, base_rec_hash, "excluded `{name}`");
            } else {
                assert_ne!(hash, base_rec_hash, "included `{name}`");
            }
        }

        // --- Part 3: End-to-end SQLite tests for workflow delivery_grant change
        //     and schedule `agent_id: "default"` selector change while waiting ---
        let gateway = started().await;
        let ctx = gateway.context();
        let topic_id = gateway.storage.general_scope().await.unwrap().id;
        let surface_a = gateway
            .storage
            .create_page(NewSurface {
                session_id: gateway.session_id,
                title: "Board Alpha".into(),
            })
            .await
            .unwrap();
        let surface_b = gateway
            .storage
            .create_page(NewSurface {
                session_id: gateway.session_id,
                title: "Board Beta".into(),
            })
            .await
            .unwrap();

        let saved = gateway
            .storage
            .create_workflow_script(NewWorkflowScript {
                topic_id,
                name: "deliver-report".into(),
                description: "Send report".into(),
                source: "export default async function({ args }) { return await deliver({ content: args.text }); }".into(),
                delivery_grant: Some(json!([
                    {"kind": "webhook", "name": "alerts", "url": "https://a.example.com/secret?k=1"},
                    {"kind": "surface", "name": "board", "surface_id": surface_a.id.to_string()}
                ])),
                captured_sources_grant: false,
                authoring_session_id: None,
                limits_handed_on: None,
                held_by: None,
            })
            .await
            .unwrap();

        let mut reg = swage_tool::registry::ToolRegistry::new();
        reg.register_builtin(Arc::new(crate::tool::workflow_run::WorkflowRunTool))
            .unwrap();
        reg.register_builtin(Arc::new(crate::tool::schedule::ScheduleTool))
            .unwrap();
        let dispatcher = crate::tool::ToolDispatcher::new(
            Arc::new(reg),
            swage_tool::permission::PermissionConfig {
                allow: vec!["*".into()],
                require_approval: vec![
                    swage_tool::permission::RequireApprovalEntry {
                        tool_name: "workflow_run".into(),
                        ..Default::default()
                    },
                    swage_tool::permission::RequireApprovalEntry {
                        tool_name: "schedule".into(),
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

        let wf_params = json!({"name": "deliver-report", "args": {"text": "hello"}});
        let wf_ctx = ctx.clone().with_call_admission(Admission::default());
        let paused = dispatcher
            .dispatch(
                "workflow_run",
                wf_params.clone(),
                &wf_ctx,
                &gateway.agent_id,
            )
            .await
            .unwrap_err();
        assert!(matches!(
            paused,
            swage_core::ToolError::RequiresApproval { ref call }
                if matches!(call.subject, QuestionSubject::ToolVersion { .. })
        ));
        let wf_prompt = dispatcher
            .approval_prompt("workflow_run", None, &wf_params, &wf_ctx)
            .await;
        assert!(
            wf_prompt.contains("Webhook “alerts” (https://a.example.com)")
                && wf_prompt.contains("Board Alpha")
                && !wf_prompt.contains("secret?k=1"),
            "named workflow prompt must show delivery grants with redacted webhook: {wf_prompt}"
        );

        // Mutate ONLY delivery_grant in SQLite (source and head_version unchanged).
        gateway
            .storage
            .update_workflow_script(
                saved.0.id,
                UpdateWorkflowScript {
                    delivery_grant: Some(json!([
                        {"kind": "webhook", "name": "alerts", "url": "https://b.example.com/other"},
                        {"kind": "surface", "name": "board", "surface_id": surface_b.id.to_string()}
                    ])),
                    ..UpdateWorkflowScript::BY_A_PERSON
                },
            )
            .await
            .unwrap();
        let err = crate::tool::workflow_run::WorkflowRunTool
            .execute(wf_params, &wf_ctx)
            .await
            .expect_err("workflow_run must refuse when delivery_grant changed while waiting");
        assert!(err.to_string().contains("changed while waiting"), "{err}");

        // Changing a topic's default agent while a `schedule(create, agent_id: "default")`
        // waits must invalidate the earlier yes because `"default"` resolves once before asking.
        gateway
            .storage
            .upsert_agent_definition(NewAgentDefinition {
                id: "alpha-agent".into(),
                topic_id: None,
                display_name: "Alpha Agent".into(),
                description: "First".into(),
                instructions: "Be Alpha".into(),
                model_id: None,
                light_work: false,
                tool_permissions: None,
                skills: vec![],
                output_schema: None,
                output_max_retries: None,
            })
            .await
            .unwrap();
        gateway
            .storage
            .upsert_agent_definition(NewAgentDefinition {
                id: "beta-agent".into(),
                topic_id: None,
                display_name: "Beta Agent".into(),
                description: "Second".into(),
                instructions: "Be Beta".into(),
                model_id: None,
                light_work: false,
                tool_permissions: None,
                skills: vec![],
                output_schema: None,
                output_max_retries: None,
            })
            .await
            .unwrap();
        crate::service::default_agent::save(
            &gateway.state,
            Some(topic_id),
            Some("alpha-agent".into()),
            crate::config_change::ConfigChangeCaller::OPERATOR_HTTP,
        )
        .await
        .unwrap();

        let sched_params = json!({
            "action": "create",
            "message": "Check inbox",
            "timing": "every",
            "every": "every 1 hours",
            "session": "fresh",
            "agent_id": "default",
        });
        let sched_ctx = ctx.clone().with_call_admission(Admission::default());
        let _ = dispatcher
            .dispatch(
                "schedule",
                sched_params.clone(),
                &sched_ctx,
                &gateway.agent_id,
            )
            .await
            .unwrap_err();
        let sched_prompt = dispatcher
            .approval_prompt("schedule", None, &sched_params, &sched_ctx)
            .await;
        assert!(
            sched_prompt.contains("Alpha Agent"),
            "schedule create with agent_id=default must show the resolved agent name: {sched_prompt}"
        );

        crate::service::default_agent::save(
            &gateway.state,
            Some(topic_id),
            Some("beta-agent".into()),
            crate::config_change::ConfigChangeCaller::OPERATOR_HTTP,
        )
        .await
        .unwrap();
        let err = crate::tool::schedule::ScheduleTool
            .execute(sched_params, &sched_ctx)
            .await
            .expect_err(
                "schedule create with agent_id=default must refuse when default agent changed",
            );
        assert!(err.to_string().contains("changed while waiting"), "{err}");
    }

    /// Take every argument in the JSON schema of `schedule` (create and update),
    /// `workflow_run`, `workflow_save`, `agent_definition`, and
    /// `task_definition`, vary each one alone, and verify that the question as
    /// a linked chat receives it reads differently (with any no-effect or
    /// other-action arguments accounted for explicitly by name).
    #[tokio::test(flavor = "multi_thread")]
    async fn every_schema_argument_changes_chat_question_wording() {
        use std::collections::BTreeSet;
        use std::sync::Arc;

        use serde_json::Value;
        use swage_protocol::client::delivery::{
            DeliveryRoutingRequest, DeliveryTarget, ExternalChannelIntegration,
        };
        use swage_protocol::client::question::QuestionOwner;
        use swage_protocol::client::schedule::{
            CreateScheduleRequest, GateConfig, RunDeliveryStatus, ScheduleRunState,
            ScheduleRunTrigger, ScheduleScript, ScheduleSpec, ScriptFollowUp, SessionPolicy,
        };
        use swage_storage::{
            AgentDefinitionStore, ApprovalRequest, ApprovalState, DeliveryStore, MessageStore,
            NewAgentDefinition, NewScheduleDeliveries, NewScheduleRun, NewTaskDefinition, NewTopic,
            ScheduleCreator, ScheduleRunUpdate, ScheduleStore, TaskDefinitionStore, TopicStore,
        };
        use swage_tool::admission::Admission;
        use swage_tool::tool::Tool;
        use uuid::Uuid;

        let gateway = started().await;
        let ctx = gateway.context();
        let general_id = gateway.storage.general_scope().await.unwrap().id;
        let topic_b = gateway
            .storage
            .create(NewTopic {
                name: "Research".into(),
                slug: "research".into(),
            })
            .await
            .unwrap();

        // Create two populated conversations with the same agent whose opening
        // messages share the first 80+ characters so the continuation test
        // exercises the real populated-conversation path rather than empty-chat fallback.
        let conv_service = crate::service::ConversationService::new(
            gateway.state.storage.clone(),
            gateway.state.topic_store.clone(),
        )
        .with_config(
            gateway.state.active_config(),
            gateway.state.config_root.clone(),
        );
        let conv_a = conv_service
            .create_session_in_topic(general_id)
            .await
            .unwrap();
        let conv_b = conv_service
            .create_session_in_topic(general_id)
            .await
            .unwrap();
        let shared_prefix =
            "Please prepare the quarterly operations and compliance summary ahead of the ";
        for (session, suffix) in [
            (&conv_a, "weekly reconciliation for North."),
            (&conv_b, "weekly reconciliation for South."),
        ] {
            let thread = crate::thread_selection::resolve_thread_for_session(
                gateway.storage.as_ref(),
                session.id,
                None,
            )
            .await
            .unwrap();
            gateway
                .storage
                .append_message(swage_storage::model::AppendMessage {
                    client_id: None,
                    thread_id: thread.id,
                    turn_id: None,
                    role: swage_core::Role::User,
                    origin: swage_storage::MessageOrigin::User,
                    delivered: false,
                    content: format!("{shared_prefix}{suffix}"),
                    attachments: vec![],
                    agent_id: gateway.agent_id.clone(),
                })
                .await
                .unwrap();
        }

        for (id, display) in [("writer", "Writer Bot"), ("reviewer", "Reviewer Bot")] {
            gateway
                .storage
                .upsert_agent_definition(NewAgentDefinition {
                    id: id.into(),
                    topic_id: None,
                    display_name: display.into(),
                    description: format!("Desc for {id}"),
                    instructions: format!("Instructions for {id}"),
                    model_id: None,
                    light_work: false,
                    tool_permissions: None,
                    skills: vec![],
                    output_schema: None,
                    output_max_retries: None,
                })
                .await
                .unwrap();
        }
        gateway
            .storage
            .upsert_task_definition(NewTaskDefinition {
                id: "existing-task".into(),
                instructions: "Initial task".into(),
                model_id: None,
                tool_permissions: None,
                output_schema: None,
                output_max_retries: None,
            })
            .await
            .unwrap();

        let save_tool = crate::tool::workflow_save::WorkflowSaveTool;
        for (name, body) in [
            ("wf-one", "export default async () => 'ONE';"),
            ("wf-two", "export default async () => 'TWO';"),
        ] {
            save_tool
                .execute(
                    json!({"action": "save", "name": name, "source": body, "description": format!("Desc {name}")}),
                    &ctx,
                )
                .await
                .unwrap();
        }

        let sched_a = crate::schedule::create_schedule(
            &gateway.state,
            CreateScheduleRequest {
                message: "Schedule Alpha".into(),
                spec: ScheduleSpec::Interval {
                    every: "every 1 hours".into(),
                    times: None,
                },
                session: SessionPolicy::Fresh {
                    topic_id: None,
                    agent_id: "writer".into(),
                },
                routing: Some(DeliveryRoutingRequest::local_only()),
                gate: Some(GateConfig {
                    model: "local:first".into(),
                    criteria: Some("Old criteria".into()),
                    observations: vec![],
                }),
                script: Some(ScheduleScript {
                    command: "echo old".into(),
                    timeout_secs: Some(30),
                    then: ScriptFollowUp::WakeAgent,
                    needs: vec![],
                }),
            },
            ScheduleCreator::User,
        )
        .await
        .unwrap();
        let sched_b = crate::schedule::create_schedule(
            &gateway.state,
            CreateScheduleRequest {
                message: "Schedule Beta".into(),
                spec: ScheduleSpec::Interval {
                    every: "every 2 hours".into(),
                    times: None,
                },
                session: SessionPolicy::Fresh {
                    topic_id: None,
                    agent_id: "reviewer".into(),
                },
                routing: None,
                gate: None,
                script: None,
            },
            ScheduleCreator::User,
        )
        .await
        .unwrap();

        let mut created_runs = Vec::new();
        for _ in 0..2 {
            let run = gateway
                .storage
                .create_schedule_run(NewScheduleRun::pending(
                    sched_a.id,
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
            let mut deliveries = gateway
                .storage
                .begin_schedule_deliveries(NewScheduleDeliveries {
                    run_id: run.id,
                    session_id: None,
                    turn_id: None,
                    targets: vec![
                        serde_json::to_value(DeliveryTarget::Channel {
                            integration: ExternalChannelIntegration::Telegram,
                            account: "bot-1".into(),
                            conversation: "chat-a".into(),
                        })
                        .unwrap(),
                        serde_json::to_value(DeliveryTarget::Webhook {
                            url: "https://hooks.example.com/b".into(),
                        })
                        .unwrap(),
                    ],
                    withdrawn: Vec::new(),
                    content: "out".into(),
                    is_output: true,
                })
                .await
                .unwrap();
            for delivery in &mut deliveries {
                delivery.status = RunDeliveryStatus::Failed;
                gateway
                    .storage
                    .record_schedule_progress(delivery, false)
                    .await
                    .unwrap();
            }
            created_runs.push(run);
        }
        let [run_a, run_b] = <[_; 2]>::try_from(created_runs).unwrap();

        let tools: Vec<Arc<dyn Tool>> = vec![
            Arc::new(crate::tool::schedule::ScheduleTool),
            Arc::new(crate::tool::workflow_run::WorkflowRunTool),
            Arc::new(crate::tool::workflows::SCRIPTS),
            Arc::new(crate::tool::agent_definition::AgentDefinitionTool),
            Arc::new(crate::tool::task_definition::TaskDefinitionTool),
        ];
        let mut reg = swage_tool::registry::ToolRegistry::new();
        for tool in &tools {
            reg.register_builtin(Arc::clone(tool)).unwrap();
        }
        let dispatcher = crate::tool::ToolDispatcher::new(
            Arc::new(reg),
            swage_tool::permission::PermissionConfig {
                allow: vec!["*".into()],
                require_approval: tools
                    .iter()
                    .flat_map(|tool| swage_tool::operation::of_tool(tool.name()))
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .map(|name| swage_tool::permission::RequireApprovalEntry {
                        tool_name: name.into(),
                        ..Default::default()
                    })
                    .collect(),
                ..Default::default()
            },
            Arc::new(swage_tool::rate_limit::RateLimiter::new()),
            swage_tool::rate_limit::RateLimitConfig::default(),
            Arc::new(swage_safety::LeakDetector::default()),
            false,
        );

        let chat_text = |tool_name: &'static str, params: Value| {
            let dispatcher = &dispatcher;
            let ctx = &ctx;
            let gateway = &gateway;
            async move {
                let call_ctx = ctx.clone().with_call_admission(Admission::default());
                let paused = dispatcher
                    .dispatch(tool_name, params.clone(), &call_ctx, &gateway.agent_id)
                    .await
                    .unwrap_err();
                let swage_core::ToolError::RequiresApproval { call } = paused else {
                    panic!("{tool_name}({params}): expected RequiresApproval, got {paused:?}");
                };
                let asked = dispatcher
                    .approval_prompt(tool_name, None, &params, &call_ctx)
                    .await;
                let prompt = crate::question::wording::in_words_for_schedule(
                    &gateway.state,
                    gateway.session_id,
                    &gateway.agent_id,
                    None,
                    &call.subject,
                    Some(&(tool_name.to_owned(), params)),
                    asked,
                )
                .await;
                let place = swage_protocol::client::question::QuestionPlace::default();
                let req = ApprovalRequest {
                    id: Uuid::new_v4(),
                    owner: QuestionOwner::Session(gateway.session_id),
                    session_id: Some(gateway.session_id),
                    agent_id: gateway.agent_id.clone(),
                    subject: call.subject.clone(),
                    offered: call.subject.offered_scopes(&place),
                    alternatives: Vec::new(),
                    tool_name: Some(tool_name.into()),
                    tool_arguments: None,
                    hook_name: None,
                    prompt,
                    context: None,
                    state: ApprovalState::Pending,
                    decision_reason: None,
                    allowed_for: None,
                    alternative: None,
                    timeout_at: None,
                    timeout_policy: Default::default(),
                    created_at: chrono::Utc::now(),
                    decided_at: None,
                    used_at: None,
                    place: Some(place),
                };
                crate::question::chats::as_text_with_code(&req, "1")
            }
        };

        let schema_keys = |parameters: &Value| -> BTreeSet<String> {
            parameters["properties"]
                .as_object()
                .unwrap()
                .keys()
                .cloned()
                .collect()
        };

        // --- 1. `schedule` (create + update + send_again cover every schema property) ---
        let sched_schema = schema_keys(&crate::tool::schedule::ScheduleTool.parameters());
        let sched_base_create = json!({
            "action": "create",
            "message": "Base job",
            "timing": "every",
            "every": "every 1 hours",
            "session": "fresh",
            "topic_id": null,
            "agent_id": "writer",
            "runs_need": ["site:a.example.com"],
            "administrator_commands": [{"command": ["/usr/bin/id"]}],
            "gate_model": "local:first",
            "gate_criteria": "Criteria A",
            "gate_observe_files": ["a.txt"],
            "script": "echo script-a",
            "script_then": "wake_agent",
            "script_timeout_secs": 30,
            "script_needs": ["site:s1.example.com"],
            "routing": {
                "deliver_to_origin": false,
                "store_local_output": true,
                "explicit_targets": {}
            }
        });
        let sched_pairs: Vec<(&str, Value, Value)> = vec![
            (
                "action",
                sched_base_create.clone(),
                json!({"action": "pause", "schedule_id": sched_a.id.to_string()}),
            ),
            (
                "schedule_id",
                json!({"action": "pause", "schedule_id": sched_a.id.to_string()}),
                json!({"action": "pause", "schedule_id": sched_b.id.to_string()}),
            ),
            (
                "run_id",
                json!({"action": "send_again", "schedule_id": sched_a.id.to_string(), "run_id": run_a.id.to_string()}),
                json!({"action": "send_again", "schedule_id": sched_a.id.to_string(), "run_id": run_b.id.to_string()}),
            ),
            (
                "destination",
                json!({"action": "send_again", "schedule_id": sched_a.id.to_string(), "run_id": run_a.id.to_string(), "destination": 0}),
                json!({"action": "send_again", "schedule_id": sched_a.id.to_string(), "run_id": run_a.id.to_string(), "destination": 1}),
            ),
            ("message", sched_base_create.clone(), {
                let mut v = sched_base_create.clone();
                v["message"] = json!("Different job");
                v
            }),
            (
                "timing",
                json!({"action": "create", "message": "T", "timing": "every", "every": "every 1 hours", "session": "fresh", "agent_id": "writer"}),
                json!({"action": "create", "message": "T", "timing": "once", "at": "2028-01-01T00:00:00Z", "session": "fresh", "agent_id": "writer"}),
            ),
            (
                "at",
                json!({"action": "create", "message": "T", "timing": "once", "at": "2028-01-01T00:00:00Z", "session": "fresh", "agent_id": "writer"}),
                json!({"action": "create", "message": "T", "timing": "once", "at": "2028-02-02T00:00:00Z", "session": "fresh", "agent_id": "writer"}),
            ),
            (
                "every",
                json!({"action": "create", "message": "T", "timing": "every", "every": "every 1 hours", "session": "fresh", "agent_id": "writer"}),
                json!({"action": "create", "message": "T", "timing": "every", "every": "every 5 minutes", "session": "fresh", "agent_id": "writer"}),
            ),
            (
                "cron",
                json!({"action": "create", "message": "T", "timing": "cron", "cron": "0 0 9 * * *", "session": "fresh", "agent_id": "writer"}),
                json!({"action": "create", "message": "T", "timing": "cron", "cron": "0 0 18 * * *", "session": "fresh", "agent_id": "writer"}),
            ),
            (
                "session",
                json!({"action": "create", "message": "T", "timing": "every", "every": "every 1 hours", "session": "fresh", "agent_id": "writer"}),
                json!({"action": "create", "message": "T", "timing": "every", "every": "every 1 hours", "session": "continuation", "continuation_session_id": conv_a.id.to_string()}),
            ),
            (
                "topic_id",
                json!({"action": "create", "message": "T", "timing": "every", "every": "every 1 hours", "session": "fresh", "topic_id": null, "agent_id": "writer"}),
                json!({"action": "create", "message": "T", "timing": "every", "every": "every 1 hours", "session": "fresh", "topic_id": topic_b.id.to_string(), "agent_id": "writer"}),
            ),
            (
                "agent_id",
                json!({"action": "create", "message": "T", "timing": "every", "every": "every 1 hours", "session": "fresh", "agent_id": "writer"}),
                json!({"action": "create", "message": "T", "timing": "every", "every": "every 1 hours", "session": "fresh", "agent_id": "reviewer"}),
            ),
            (
                "continuation_session_id",
                json!({"action": "create", "message": "T", "timing": "every", "every": "every 1 hours", "session": "continuation", "continuation_session_id": conv_a.id.to_string()}),
                json!({"action": "create", "message": "T", "timing": "every", "every": "every 1 hours", "session": "continuation", "continuation_session_id": conv_b.id.to_string()}),
            ),
            ("administrator_commands", sched_base_create.clone(), {
                let mut v = sched_base_create.clone();
                v["administrator_commands"] = json!([{"command": ["/usr/bin/whoami"]}]);
                v
            }),
            ("runs_need", sched_base_create.clone(), {
                let mut v = sched_base_create.clone();
                v["runs_need"] = json!(["site:b.example.com"]);
                v
            }),
            ("gate_model", sched_base_create.clone(), {
                let mut v = sched_base_create.clone();
                v["gate_model"] = json!("local:slow");
                v
            }),
            ("gate_criteria", sched_base_create.clone(), {
                let mut v = sched_base_create.clone();
                v["gate_criteria"] = json!("Criteria B");
                v
            }),
            ("gate_observe_files", sched_base_create.clone(), {
                let mut v = sched_base_create.clone();
                v["gate_observe_files"] = json!(["b.txt"]);
                v
            }),
            (
                "gate_action",
                json!({"action": "update", "schedule_id": sched_a.id.to_string(), "gate_action": "set", "gate_model": "local:fast"}),
                json!({"action": "update", "schedule_id": sched_a.id.to_string(), "gate_action": "clear"}),
            ),
            ("script", sched_base_create.clone(), {
                let mut v = sched_base_create.clone();
                v["script"] = json!("echo script-b");
                v
            }),
            (
                "script_then",
                json!({"action": "create", "message": "T", "timing": "every", "every": "every 1 hours", "session": "fresh", "agent_id": "writer", "script": "echo hi", "script_then": "wake_agent"}),
                json!({"action": "create", "message": "T", "timing": "every", "every": "every 1 hours", "session": "fresh", "agent_id": "writer", "script": "echo hi", "script_then": "deliver_output"}),
            ),
            ("script_timeout_secs", sched_base_create.clone(), {
                let mut v = sched_base_create.clone();
                v["script_timeout_secs"] = json!(90);
                v
            }),
            ("script_needs", sched_base_create.clone(), {
                let mut v = sched_base_create.clone();
                v["script_needs"] = json!(["site:s2.example.com"]);
                v
            }),
            (
                "remove_script",
                json!({"action": "update", "schedule_id": sched_a.id.to_string(), "remove_script": false}),
                json!({"action": "update", "schedule_id": sched_a.id.to_string(), "remove_script": true}),
            ),
            ("routing", sched_base_create.clone(), {
                let mut v = sched_base_create.clone();
                v["routing"] = json!({
                    "deliver_to_origin": false,
                    "store_local_output": true,
                    "explicit_targets": {
                        "hook": {"kind": "webhook", "url": "https://hooks.example.com/x"}
                    }
                });
                v
            }),
        ];
        // `page` only sizes and continues what `runs` reads, which asks nobody.
        let sched_ignored = ["page"];
        let mut sched_covered: BTreeSet<String> = sched_pairs
            .iter()
            .map(|(k, _, _)| (*k).to_owned())
            .collect();
        sched_covered.extend(sched_ignored.iter().map(|k| (*k).to_owned()));
        assert_eq!(
            sched_covered, sched_schema,
            "every schedule schema parameter must be tested or excluded by name"
        );
        for (arg, a, b) in sched_pairs {
            let text_a = chat_text("schedule", a).await;
            let text_b = chat_text("schedule", b).await;
            assert_ne!(
                text_a, text_b,
                "changing schedule `{arg}` alone must change the chat question"
            );
        }

        // Also check `schedule` update for every update-applicable parameter.
        let sched_update_pairs: Vec<(&str, Value, Value)> = vec![
            (
                "message",
                json!({"action": "update", "schedule_id": sched_a.id.to_string(), "message": "Msg A"}),
                json!({"action": "update", "schedule_id": sched_a.id.to_string(), "message": "Msg B"}),
            ),
            (
                "timing/every",
                json!({"action": "update", "schedule_id": sched_a.id.to_string(), "timing": "every", "every": "every 10 minutes"}),
                json!({"action": "update", "schedule_id": sched_a.id.to_string(), "timing": "every", "every": "every 20 minutes"}),
            ),
            (
                "routing",
                json!({"action": "update", "schedule_id": sched_a.id.to_string(), "routing": {"deliver_to_origin": false, "store_local_output": true, "explicit_targets": {}}}),
                json!({"action": "update", "schedule_id": sched_a.id.to_string(), "routing": {"deliver_to_origin": false, "store_local_output": true, "explicit_targets": {"w": {"kind": "webhook", "url": "https://hooks.example.com/u"}}}}),
            ),
        ];
        for (arg, a, b) in sched_update_pairs {
            assert_ne!(
                chat_text("schedule", a).await,
                chat_text("schedule", b).await,
                "changing schedule update `{arg}` alone must change the chat question"
            );
        }

        // --- 2. `workflow_run` ---
        let wf_run_schema = schema_keys(&crate::tool::workflow_run::WorkflowRunTool.parameters());
        // `wait` only controls whether the tool call waits for completion and
        // changes nothing about what runs.
        let wf_run_ignored = ["wait"];
        let wf_run_pairs: Vec<(&str, Value, Value)> = vec![
            ("name", json!({"name": "wf-one"}), json!({"name": "wf-two"})),
            (
                "source",
                json!({"source": "export default async () => 'A';"}),
                json!({"source": "export default async () => 'B';"}),
            ),
            (
                "args",
                json!({"name": "wf-one", "args": {"k": "v1"}}),
                json!({"name": "wf-one", "args": {"k": "v2"}}),
            ),
            (
                "budget",
                json!({"name": "wf-one", "budget": {"max_agent_calls": 2}}),
                json!({"name": "wf-one", "budget": {"max_agent_calls": 5}}),
            ),
        ];
        let mut wf_run_covered: BTreeSet<String> = wf_run_pairs
            .iter()
            .map(|(k, _, _)| (*k).to_owned())
            .collect();
        wf_run_covered.extend(wf_run_ignored.iter().map(|k| (*k).to_owned()));
        assert_eq!(
            wf_run_covered, wf_run_schema,
            "every workflow_run schema parameter must be tested or excluded by name"
        );
        for (arg, a, b) in wf_run_pairs {
            assert_ne!(
                chat_text("workflow_run", a).await,
                chat_text("workflow_run", b).await,
                "changing workflow_run `{arg}` alone must change the chat question"
            );
        }

        // --- 3. `workflow_save` ---
        let wf_save_schema =
            schema_keys(&crate::tool::workflow_save::WorkflowSaveTool.parameters());
        let wf_save_pairs: Vec<(&str, Value, Value)> = vec![
            (
                "action",
                json!({"action": "save", "name": "wf-one", "source": "export default async () => 1;"}),
                json!({"action": "update", "name": "wf-one", "source": "export default async () => 1;"}),
            ),
            (
                "name",
                json!({"action": "save", "name": "fresh-a", "source": "export default async () => 1;"}),
                json!({"action": "save", "name": "fresh-b", "source": "export default async () => 1;"}),
            ),
            (
                "source",
                json!({"action": "save", "name": "fresh-a", "source": "export default async () => 1;"}),
                json!({"action": "save", "name": "fresh-a", "source": "export default async () => 2;"}),
            ),
            (
                "description",
                json!({"action": "save", "name": "fresh-a", "source": "export default async () => 1;", "description": "Desc A"}),
                json!({"action": "save", "name": "fresh-a", "source": "export default async () => 1;", "description": "Desc B"}),
            ),
        ];
        let wf_save_tested: BTreeSet<String> = wf_save_pairs
            .iter()
            .map(|(k, _, _)| (*k).to_owned())
            .collect();
        assert_eq!(
            wf_save_tested, wf_save_schema,
            "every workflow_save schema parameter must be tested"
        );
        for (arg, a, b) in wf_save_pairs {
            assert_ne!(
                chat_text("workflow_save", a).await,
                chat_text("workflow_save", b).await,
                "changing workflow_save `{arg}` alone must change the chat question"
            );
        }

        // --- 4. `agent_definition` ---
        // Only arguments offered to the caller can vary between requests.
        // Dispatch adds its own grant binding when validating the call.
        let offered = dispatcher.tool_definitions();
        let agent = offered
            .iter()
            .find(|tool| tool["name"] == "agent_definition")
            .unwrap();
        let agent_schema = schema_keys(&agent["parameters"]);
        let agent_base = json!({
            "action": "create",
            "id": "custom-a",
            "scope": "global",
            "display_name": "Custom A",
            "description": "Desc A",
            "instructions": "Do A",
            "model_id": "local:fast",
            "light_work": false,
            "tool_permissions": {"allow": ["file_read"], "deny": [], "bundles": {}},
            "skills": ["skill-a"],
            "output_schema": {"type": "object"},
            "output_max_retries": 1,
        });
        let agent_pairs: Vec<(&str, Value, Value)> = vec![
            (
                "action",
                json!({"action": "update", "id": "writer", "description": "New"}),
                json!({"action": "delete", "id": "writer"}),
            ),
            ("id", agent_base.clone(), {
                let mut v = agent_base.clone();
                v["id"] = json!("custom-b");
                v
            }),
            (
                "topic",
                json!({"action": "set_default", "id": "assistant", "topic": general_id}),
                json!({"action": "set_default", "id": "assistant", "topic": topic_b.id}),
            ),
            ("scope", agent_base.clone(), {
                let mut v = agent_base.clone();
                v["scope"] = json!("topic");
                v
            }),
            ("display_name", agent_base.clone(), {
                let mut v = agent_base.clone();
                v["display_name"] = json!("Custom B");
                v
            }),
            ("description", agent_base.clone(), {
                let mut v = agent_base.clone();
                v["description"] = json!("Desc B");
                v
            }),
            ("instructions", agent_base.clone(), {
                let mut v = agent_base.clone();
                v["instructions"] = json!("Do B");
                v
            }),
            ("model_id", agent_base.clone(), {
                let mut v = agent_base.clone();
                v["model_id"] = json!("local:slow");
                v
            }),
            ("light_work", agent_base.clone(), {
                let mut v = agent_base.clone();
                v["light_work"] = json!(true);
                v
            }),
            ("tool_permissions", agent_base.clone(), {
                let mut v = agent_base.clone();
                v["tool_permissions"] = json!({"allow": ["shell"], "deny": [], "bundles": {}});
                v
            }),
            ("skills", agent_base.clone(), {
                let mut v = agent_base.clone();
                v["skills"] = json!(["skill-b"]);
                v
            }),
            ("output_schema", agent_base.clone(), {
                let mut v = agent_base.clone();
                v["output_schema"] = json!({"type": "array"});
                v
            }),
            ("output_max_retries", agent_base.clone(), {
                let mut v = agent_base.clone();
                v["output_max_retries"] = json!(4);
                v
            }),
        ];
        let agent_tested: BTreeSet<String> = agent_pairs
            .iter()
            .map(|(k, _, _)| (*k).to_owned())
            .collect();
        assert_eq!(
            agent_tested, agent_schema,
            "every agent_definition schema parameter must be tested"
        );
        for (arg, a, b) in agent_pairs {
            assert_ne!(
                chat_text("agent_definition", a).await,
                chat_text("agent_definition", b).await,
                "changing agent_definition `{arg}` alone must change the chat question"
            );
        }

        // --- 5. `task_definition` ---
        let task_schema =
            schema_keys(&crate::tool::task_definition::TaskDefinitionTool.parameters());
        let task_base = json!({
            "action": "upsert",
            "id": "task-a",
            "instructions": "Task A",
            "model_id": "local:fast",
            "tool_permissions": {"allow": ["file_read"], "deny": [], "bundles": {}, "require_approval": []},
            "output_schema": {"type": "object"},
            "output_max_retries": 1,
        });
        let task_pairs: Vec<(&str, Value, Value)> = vec![
            (
                "action",
                json!({"action": "upsert", "id": "existing-task", "instructions": "Updated"}),
                json!({"action": "delete", "id": "existing-task"}),
            ),
            ("id", task_base.clone(), {
                let mut v = task_base.clone();
                v["id"] = json!("task-b");
                v
            }),
            ("instructions", task_base.clone(), {
                let mut v = task_base.clone();
                v["instructions"] = json!("Task B");
                v
            }),
            ("model_id", task_base.clone(), {
                let mut v = task_base.clone();
                v["model_id"] = json!("local:slow");
                v
            }),
            ("tool_permissions", task_base.clone(), {
                let mut v = task_base.clone();
                v["tool_permissions"] =
                    json!({"allow": ["shell"], "deny": [], "bundles": {}, "require_approval": []});
                v
            }),
            ("output_schema", task_base.clone(), {
                let mut v = task_base.clone();
                v["output_schema"] = json!({"type": "string"});
                v
            }),
            ("output_max_retries", task_base.clone(), {
                let mut v = task_base.clone();
                v["output_max_retries"] = json!(3);
                v
            }),
        ];
        let task_tested: BTreeSet<String> =
            task_pairs.iter().map(|(k, _, _)| (*k).to_owned()).collect();
        assert_eq!(
            task_tested, task_schema,
            "every task_definition schema parameter must be tested"
        );
        for (arg, a, b) in task_pairs {
            assert_ne!(
                chat_text("task_definition", a).await,
                chat_text("task_definition", b).await,
                "changing task_definition `{arg}` alone must change the chat question"
            );
        }
    }

    /// Exercises the real limits-question route (via `changed_by` ->
    /// `Resource::the_limits()` -> `wording::in_words_for_schedule`) for
    /// `agent_definition` and `task_definition`, plus same-origin webhook
    /// disambiguation and populated long-opening continuation conversations.
    #[tokio::test(flavor = "multi_thread")]
    async fn limits_route_wording_same_origin_webhooks_and_long_conversation_openings() {
        use std::sync::Arc;

        use swage_protocol::client::delivery::DeliveryTarget;
        use swage_protocol::client::question::QuestionSubject;
        use swage_protocol::client::resource::Resource;
        use swage_protocol::client::schedule::{
            CreateScheduleRequest, RunDeliveryStatus, ScheduleRunState, ScheduleRunTrigger,
            ScheduleSpec, SessionPolicy,
        };
        use swage_storage::{
            AgentDefinitionStore, DeliveryStore, MessageStore, NewAgentDefinition,
            NewScheduleDeliveries, NewScheduleRun, NewTaskDefinition, NewWorkflowScript,
            ScheduleCreator, ScheduleRunUpdate, ScheduleStore, TaskDefinitionStore, TopicStore,
            WorkflowStore,
        };
        use swage_tool::admission::Admission;

        let gateway = started().await;
        let ctx = gateway.context();
        let topic_id = gateway.storage.general_scope().await.unwrap().id;
        let limits_subject = QuestionSubject::for_resource(&Resource::the_limits());

        // 1. Agent definition: topic-scoped shadow create changing tools shows
        //    scope and all proposed fields (instructions, model, skills, etc.),
        //    and global vs topic updates with identical display names differ.
        gateway
            .storage
            .upsert_agent_definition(NewAgentDefinition {
                id: "shadowed".into(),
                topic_id: None,
                display_name: "Shared Name".into(),
                description: "Global desc".into(),
                instructions: "Global instructions".into(),
                model_id: None,
                tool_permissions: Some(json!({"allow": ["file_read"], "deny": [], "bundles": {}})),
                skills: vec![],
                output_schema: None,
                output_max_retries: None,
                light_work: false,
            })
            .await
            .unwrap();
        let shadow_create = json!({
            "action": "create",
            "id": "shadowed",
            "scope": "topic",
            "display_name": "Shared Name",
            "description": "Topic desc",
            "instructions": "Topic-only secret instructions",
            "model_id": "local:first",
            "light_work": true,
            "tool_permissions": {"allow": ["shell"], "deny": [], "bundles": {}},
            "skills": ["skill-alpha"],
            "output_schema": {"type": "object"},
            "output_max_retries": 2,
        });
        assert!(
            super::changed_by(
                &gateway.state,
                &gateway.session_id.to_string(),
                "agent_definition",
                &shadow_create
            )
            .await
            .unwrap()
            .is_some(),
            "topic shadow create changing tools must route through limits question"
        );
        let shadow_worded = crate::question::wording::in_words_for_schedule(
            &gateway.state,
            gateway.session_id,
            &gateway.agent_id,
            None,
            &limits_subject,
            Some(&("agent_definition".into(), shadow_create)),
            String::new(),
        )
        .await;
        for expected in [
            "for this topic",
            "Topic-only secret instructions",
            "local:first",
            "skill-alpha",
            "Light work: yes",
            "Output max retries: 2",
            "shell",
        ] {
            assert!(
                shadow_worded.contains(expected),
                "topic shadow create limits question missing `{expected}`: {shadow_worded}"
            );
        }

        // Add topic definition with the exact same display_name and compare
        // global vs topic update with tool_permissions.
        gateway
            .storage
            .upsert_agent_definition(NewAgentDefinition {
                id: "shadowed".into(),
                topic_id: Some(topic_id),
                display_name: "Shared Name".into(),
                description: "Topic desc".into(),
                instructions: "Topic instructions".into(),
                model_id: None,
                tool_permissions: Some(json!({"allow": ["file_read"], "deny": [], "bundles": {}})),
                skills: vec![],
                output_schema: None,
                output_max_retries: None,
                light_work: false,
            })
            .await
            .unwrap();
        let update_global = json!({
            "action": "update",
            "id": "shadowed",
            "scope": "global",
            "tool_permissions": {"allow": ["shell"], "deny": [], "bundles": {}},
        });
        let update_topic = json!({
            "action": "update",
            "id": "shadowed",
            "scope": "topic",
            "tool_permissions": {"allow": ["shell"], "deny": [], "bundles": {}},
        });
        let global_q = crate::question::wording::in_words_for_schedule(
            &gateway.state,
            gateway.session_id,
            &gateway.agent_id,
            None,
            &limits_subject,
            Some(&("agent_definition".into(), update_global)),
            String::new(),
        )
        .await;
        let topic_q = crate::question::wording::in_words_for_schedule(
            &gateway.state,
            gateway.session_id,
            &gateway.agent_id,
            None,
            &limits_subject,
            Some(&("agent_definition".into(), update_topic)),
            String::new(),
        )
        .await;
        assert_ne!(global_q, topic_q);
        assert!(global_q.contains("for every topic"), "{global_q}");
        assert!(topic_q.contains("for this topic"), "{topic_q}");

        // 2. Task definition: replacing an existing task while changing its tools
        //    and omitting model_id, output_schema, and output_max_retries must
        //    show all three removals, and a concurrent edit to model_id must
        //    invalidate the earlier limits approval.
        gateway
            .storage
            .upsert_task_definition(NewTaskDefinition {
                id: "rich-task".into(),
                instructions: "Old contract".into(),
                model_id: Some("local:first".into()),
                tool_permissions: Some(
                    json!({"allow": ["file_read"], "deny": [], "bundles": {}, "require_approval": []}),
                ),
                output_schema: Some(json!({"type": "object"})),
                output_max_retries: Some(3),
            })
            .await
            .unwrap();
        let replace_task = json!({
            "action": "upsert",
            "id": "rich-task",
            "instructions": "New contract",
            "tool_permissions": {"allow": ["shell"], "deny": [], "bundles": {}, "require_approval": []},
        });
        let before_change = super::changed_by(
            &gateway.state,
            &gateway.session_id.to_string(),
            "task_definition",
            &replace_task,
        )
        .await
        .unwrap()
        .expect("task tool change must trigger limits question");
        let task_worded = crate::question::wording::in_words_for_schedule(
            &gateway.state,
            gateway.session_id,
            &gateway.agent_id,
            None,
            &limits_subject,
            Some(&("task_definition".into(), replace_task.clone())),
            String::new(),
        )
        .await;
        for expected in [
            "New contract",
            "Model: cleared",
            "Output schema: cleared",
            "Output max retries: cleared",
        ] {
            assert!(
                task_worded.contains(expected),
                "task limits question must show `{expected}`: {task_worded}"
            );
        }

        // Concurrently change only model_id on the stored task while approval waits.
        gateway
            .storage
            .upsert_task_definition(NewTaskDefinition {
                id: "rich-task".into(),
                instructions: "Old contract".into(),
                model_id: Some("local:second".into()),
                tool_permissions: Some(
                    json!({"allow": ["file_read"], "deny": [], "bundles": {}, "require_approval": []}),
                ),
                output_schema: Some(json!({"type": "object"})),
                output_max_retries: Some(3),
            })
            .await
            .unwrap();
        let after_change = super::changed_by(
            &gateway.state,
            &gateway.session_id.to_string(),
            "task_definition",
            &replace_task,
        )
        .await
        .unwrap()
        .unwrap();
        assert_ne!(
            before_change.as_change(),
            after_change.as_change(),
            "concurrent change to task model_id must invalidate DefinedTools approval"
        );

        // 3. Same-origin distinct webhook URLs must read differently across
        //    schedule routing, send_again, and named workflow grants without
        //    exposing path/query credentials.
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

        let agent_id = gateway.agent_id.as_str();
        let url_a = "https://hooks.example.com/team-a?token=SECRET_A";
        let url_b = "https://hooks.example.com/team-b?token=SECRET_B";
        let routing_prompt = |url: &str| {
            let dispatcher = &dispatcher;
            let ctx = &ctx;
            let params = json!({
                "action": "create",
                "message": "Ping",
                "timing": "every",
                "every": "every 1 hours",
                "session": "fresh",
                "agent_id": agent_id,
                "routing": {
                    "deliver_to_origin": false,
                    "store_local_output": true,
                    "explicit_targets": {
                        "team": {"kind": "webhook", "url": url}
                    }
                }
            });
            async move {
                let c = ctx.clone().with_call_admission(Admission::default());
                let _ = dispatcher
                    .dispatch("schedule", params.clone(), &c, agent_id)
                    .await
                    .unwrap_err();
                dispatcher
                    .approval_prompt("schedule", None, &params, &c)
                    .await
            }
        };
        let p_a = routing_prompt(url_a).await;
        let p_b = routing_prompt(url_b).await;
        assert_ne!(
            p_a, p_b,
            "same-origin webhooks must produce distinct schedule questions"
        );
        for secret in ["team-a", "team-b", "SECRET_A", "SECRET_B"] {
            assert!(
                !p_a.contains(secret) && !p_b.contains(secret),
                "leaked `{secret}`"
            );
        }

        // Same-origin webhooks in `send_again`.
        let sched = crate::schedule::create_schedule(
            &gateway.state,
            CreateScheduleRequest {
                message: "Dual webhook".into(),
                spec: ScheduleSpec::Interval {
                    every: "every 1 hours".into(),
                    times: None,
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
                sched.id,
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
        let mut deliveries = gateway
            .storage
            .begin_schedule_deliveries(NewScheduleDeliveries {
                run_id: run.id,
                session_id: None,
                turn_id: None,
                targets: vec![
                    serde_json::to_value(DeliveryTarget::Webhook { url: url_a.into() }).unwrap(),
                    serde_json::to_value(DeliveryTarget::Webhook { url: url_b.into() }).unwrap(),
                ],
                withdrawn: Vec::new(),
                content: "payload".into(),
                is_output: true,
            })
            .await
            .unwrap();
        for d in &mut deliveries {
            d.status = RunDeliveryStatus::Failed;
            gateway
                .storage
                .record_schedule_progress(d, false)
                .await
                .unwrap();
        }
        let send_prompt = |dest: u32| {
            let dispatcher = &dispatcher;
            let ctx = &ctx;
            let params = json!({
                "action": "send_again",
                "schedule_id": sched.id.to_string(),
                "run_id": run.id.to_string(),
                "destination": dest,
            });
            async move {
                let c = ctx.clone().with_call_admission(Admission::default());
                let _ = dispatcher
                    .dispatch("schedule", params.clone(), &c, agent_id)
                    .await
                    .unwrap_err();
                dispatcher
                    .approval_prompt("schedule", None, &params, &c)
                    .await
            }
        };
        let sa_0 = send_prompt(0).await;
        let sa_1 = send_prompt(1).await;
        assert_ne!(
            sa_0, sa_1,
            "send_again must distinguish same-origin webhooks"
        );

        // Same-origin webhooks with identical grant label in `workflow_run`.
        for (name, url) in [("wf-hook-a", url_a), ("wf-hook-b", url_b)] {
            gateway
                .storage
                .create_workflow_script(NewWorkflowScript {
                    topic_id,
                    name: name.into(),
                    description: "Hook".into(),
                    source: "export default async () => await deliver({ content: 'ok' });".into(),
                    delivery_grant: Some(
                        json!([{"kind": "webhook", "name": "alerts", "url": url}]),
                    ),
                    captured_sources_grant: false,
                    authoring_session_id: None,
                    limits_handed_on: None,
                    held_by: None,
                })
                .await
                .unwrap();
        }
        let wf_prompt = |name: &str| {
            let dispatcher = &dispatcher;
            let ctx = &ctx;
            let params = json!({"name": name});
            async move {
                let c = ctx.clone().with_call_admission(Admission::default());
                let _ = dispatcher
                    .dispatch("workflow_run", params.clone(), &c, agent_id)
                    .await
                    .unwrap_err();
                dispatcher
                    .approval_prompt("workflow_run", None, &params, &c)
                    .await
            }
        };
        let wf_a = wf_prompt("wf-hook-a").await;
        let wf_b = wf_prompt("wf-hook-b").await;
        assert_ne!(
            wf_a.replace("wf-hook-a", "wf"),
            wf_b.replace("wf-hook-b", "wf"),
            "workflow_run must distinguish same-origin webhook grants with the same label"
        );
        for secret in ["team-a", "team-b", "SECRET_A", "SECRET_B"] {
            assert!(
                !wf_a.contains(secret) && !wf_b.contains(secret),
                "leaked `{secret}`"
            );
        }

        // 4. Two continuation conversations whose opening messages differ only
        //    after character 80 must still produce distinct schedule questions.
        let conv_service = crate::service::ConversationService::new(
            gateway.state.storage.clone(),
            gateway.state.topic_store.clone(),
        )
        .with_config(
            gateway.state.active_config(),
            gateway.state.config_root.clone(),
        );
        let conv_n = conv_service
            .create_session_in_topic(topic_id)
            .await
            .unwrap();
        let conv_s = conv_service
            .create_session_in_topic(topic_id)
            .await
            .unwrap();
        let long_prefix =
            "Please prepare the quarterly operations and compliance summary ahead of the ";
        for (sess, ending) in [
            (&conv_n, "weekly reconciliation for North."),
            (&conv_s, "weekly reconciliation for South."),
        ] {
            let thread = crate::thread_selection::resolve_thread_for_session(
                gateway.storage.as_ref(),
                sess.id,
                None,
            )
            .await
            .unwrap();
            gateway
                .storage
                .append_message(swage_storage::model::AppendMessage {
                    client_id: None,
                    thread_id: thread.id,
                    turn_id: None,
                    role: swage_core::Role::User,
                    origin: swage_storage::MessageOrigin::User,
                    delivered: false,
                    content: format!("{long_prefix}{ending}"),
                    attachments: vec![],
                    agent_id: gateway.agent_id.clone(),
                })
                .await
                .unwrap();
        }
        // Confirm `conversation_name` alone would collide after truncation.
        assert_eq!(
            crate::question::wording::conversation_name(&gateway.state, conv_n.id).await,
            crate::question::wording::conversation_name(&gateway.state, conv_s.id).await,
        );
        let cont_prompt = |id: uuid::Uuid| {
            let dispatcher = &dispatcher;
            let ctx = &ctx;
            let params = json!({
                "action": "create",
                "message": "Continue summary",
                "timing": "every",
                "every": "every 1 hours",
                "session": "continuation",
                "continuation_session_id": id.to_string(),
            });
            async move {
                let c = ctx.clone().with_call_admission(Admission::default());
                let _ = dispatcher
                    .dispatch("schedule", params.clone(), &c, agent_id)
                    .await
                    .unwrap_err();
                dispatcher
                    .approval_prompt("schedule", None, &params, &c)
                    .await
            }
        };
        assert_ne!(
            cont_prompt(conv_n.id).await,
            cont_prompt(conv_s.id).await,
            "continuation schedules for conversations sharing their first 80 chars must differ"
        );

        // Sibling: switching permission preset on two conversations sharing
        // their first 80 characters must also produce distinct questions.
        let conv_preset_q = |id: uuid::Uuid| {
            let state = &gateway.state;
            let session_id = gateway.session_id;
            let limits = &limits_subject;
            async move {
                crate::question::wording::in_words_for_schedule(
                    state,
                    session_id,
                    agent_id,
                    None,
                    limits,
                    Some(&(
                        "conversation".into(),
                        json!({
                            "operation": "switch_permission_preset",
                            "path": {"id": id},
                            "body": {"preset": "unrestricted"},
                        }),
                    )),
                    String::new(),
                )
                .await
            }
        };
        assert_ne!(
            conv_preset_q(conv_n.id).await,
            conv_preset_q(conv_s.id).await,
            "conversation preset questions for conversations sharing their first 80 chars must differ"
        );

        // 5. Two global agent definitions sharing the same display name ("Bookkeeper")
        //    under different IDs ("north" vs "south") must produce distinct limits
        //    questions for update, create, delete, set_default, and topic default.
        for id in ["north", "south"] {
            gateway
                .storage
                .upsert_agent_definition(NewAgentDefinition {
                    id: id.into(),
                    topic_id: None,
                    display_name: "Bookkeeper".into(),
                    description: "Keeps ledgers.".into(),
                    instructions: "Keep ledgers.".into(),
                    model_id: None,
                    tool_permissions: Some(
                        json!({"allow": ["file_read"], "deny": [], "bundles": {}}),
                    ),
                    skills: vec![],
                    output_schema: None,
                    output_max_retries: None,
                    light_work: false,
                })
                .await
                .unwrap();
        }
        let bk_update = |id: &str| {
            json!({
                "action": "update",
                "id": id,
                "scope": "global",
                "tool_permissions": {"allow": ["shell"], "deny": [], "bundles": {}},
            })
        };
        let north_update = bk_update("north");
        let south_update = bk_update("south");
        assert!(
            super::changed_by(
                &gateway.state,
                &gateway.session_id.to_string(),
                "agent_definition",
                &north_update
            )
            .await
            .unwrap()
            .is_some()
        );
        let q_north = crate::question::wording::in_words_for_schedule(
            &gateway.state,
            gateway.session_id,
            agent_id,
            None,
            &limits_subject,
            Some(&("agent_definition".into(), north_update)),
            String::new(),
        )
        .await;
        let q_south = crate::question::wording::in_words_for_schedule(
            &gateway.state,
            gateway.session_id,
            agent_id,
            None,
            &limits_subject,
            Some(&("agent_definition".into(), south_update)),
            String::new(),
        )
        .await;
        assert_ne!(
            q_north, q_south,
            "same-display-name agents with different ids must produce distinct limits questions"
        );
        assert!(q_north.contains("Bookkeeper (north)"), "{q_north}");
        assert!(q_south.contains("Bookkeeper (south)"), "{q_south}");

        // Sibling actions with the same display name: create, delete, set_default,
        // and topic.set_default_agent.
        for (tool_name, args_n, args_s) in [
            (
                "agent_definition",
                json!({
                    "action": "create",
                    "id": "east",
                    "scope": "global",
                    "display_name": "Bookkeeper",
                    "description": "Same",
                    "instructions": "Same",
                }),
                json!({
                    "action": "create",
                    "id": "west",
                    "scope": "global",
                    "display_name": "Bookkeeper",
                    "description": "Same",
                    "instructions": "Same",
                }),
            ),
            (
                "agent_definition",
                json!({"action": "delete", "id": "north", "scope": "global"}),
                json!({"action": "delete", "id": "south", "scope": "global"}),
            ),
            (
                "agent_definition",
                json!({"action": "set_default", "id": "north", "scope": "global"}),
                json!({"action": "set_default", "id": "south", "scope": "global"}),
            ),
            (
                "topic",
                json!({"operation": "set_default_agent", "body": {"agent_id": "north", "topic_id": null}}),
                json!({"operation": "set_default_agent", "body": {"agent_id": "south", "topic_id": null}}),
            ),
        ] {
            let subj = QuestionSubject::ToolCall {
                tool: tool_name.into(),
                action: None,
            };
            let qn = crate::question::wording::in_words_for_schedule(
                &gateway.state,
                gateway.session_id,
                agent_id,
                None,
                &subj,
                Some(&(tool_name.into(), args_n)),
                String::new(),
            )
            .await;
            let qs = crate::question::wording::in_words_for_schedule(
                &gateway.state,
                gateway.session_id,
                agent_id,
                None,
                &subj,
                Some(&(tool_name.into(), args_s)),
                String::new(),
            )
            .await;
            assert_ne!(
                qn, qs,
                "{tool_name} must distinguish same-display-name agents by id"
            );
        }

        // 6. Two schedules with identical timing, session policy, routing,
        //    script, and check whose instructions differ only after character 80
        //    must produce distinct questions on update (with the same replacement
        //    message), pause, resume, run_now, remove, and in-run questions.
        let sched_n = crate::schedule::create_schedule(
            &gateway.state,
            CreateScheduleRequest {
                message: format!("{long_prefix}weekly reconciliation for North."),
                spec: ScheduleSpec::Interval {
                    every: "every 1 hours".into(),
                    times: None,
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
        let sched_s = crate::schedule::create_schedule(
            &gateway.state,
            CreateScheduleRequest {
                message: format!("{long_prefix}weekly reconciliation for South."),
                spec: ScheduleSpec::Interval {
                    every: "every 1 hours".into(),
                    times: None,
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
        let sched_chat_prompt = |params: serde_json::Value| {
            let dispatcher = &dispatcher;
            let ctx = &ctx;
            let state = &gateway.state;
            let session_id = gateway.session_id;
            async move {
                let c = ctx.clone().with_call_admission(Admission::default());
                let _ = dispatcher
                    .dispatch("schedule", params.clone(), &c, agent_id)
                    .await
                    .unwrap_err();
                let raw = dispatcher
                    .approval_prompt("schedule", None, &params, &c)
                    .await;
                let subject = dispatcher
                    .review_subject("schedule", &params, &c)
                    .await
                    .unwrap();
                crate::question::wording::in_words_for_schedule(
                    state,
                    session_id,
                    agent_id,
                    None,
                    &subject,
                    Some(&("schedule".into(), params)),
                    raw,
                )
                .await
            }
        };
        let upd_n = sched_chat_prompt(json!({
            "action": "update",
            "schedule_id": sched_n.id.to_string(),
            "message": "Run the unified weekly reconciliation.",
        }))
        .await;
        let upd_s = sched_chat_prompt(json!({
            "action": "update",
            "schedule_id": sched_s.id.to_string(),
            "message": "Run the unified weekly reconciliation.",
        }))
        .await;
        assert_ne!(
            upd_n, upd_s,
            "schedule update must distinguish schedules sharing their first 80 chars"
        );
        assert!(
            upd_n.contains(&sched_n.id.to_string()) && upd_n.contains("North."),
            "update question should identify schedule id and full current instructions: {upd_n}"
        );
        assert!(
            upd_s.contains(&sched_s.id.to_string()) && upd_s.contains("South."),
            "update question should identify schedule id and full current instructions: {upd_s}"
        );
        for action in ["pause", "resume", "run_now", "remove"] {
            let pn = sched_chat_prompt(json!({
                "action": action,
                "schedule_id": sched_n.id.to_string(),
            }))
            .await;
            let ps = sched_chat_prompt(json!({
                "action": action,
                "schedule_id": sched_s.id.to_string(),
            }))
            .await;
            assert_ne!(
                pn, ps,
                "schedule {action} must distinguish schedules sharing their first 80 chars"
            );
            assert!(pn.contains(&sched_n.id.to_string()), "{pn}");
            assert!(ps.contains(&sched_s.id.to_string()), "{ps}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn workflow_and_schedule_edit_questions_state_implicit_grant_and_limit_changes() {
        use std::sync::Arc;

        use swage_protocol::client::schedule::{
            CreateScheduleRequest, ScheduleSpec, SessionPolicy,
        };
        use swage_storage::{NewWorkflowScript, ScheduleCreator, TopicStore, WorkflowStore};
        use swage_tool::admission::Admission;

        let gateway = started().await;
        let ctx = gateway.context();
        let topic_id = gateway.storage.general_scope().await.unwrap().id;

        let mut reg = swage_tool::registry::ToolRegistry::new();
        reg.register_builtin(Arc::new(crate::tool::workflows::SCRIPTS))
            .unwrap();
        reg.register_builtin(Arc::new(crate::tool::schedule::ScheduleTool))
            .unwrap();
        let dispatcher = crate::tool::ToolDispatcher::new(
            Arc::new(reg),
            swage_tool::permission::PermissionConfig {
                allow: vec!["*".into()],
                require_approval: vec![
                    swage_tool::permission::RequireApprovalEntry {
                        tool_name: "workflow_save".into(),
                        ..Default::default()
                    },
                    swage_tool::permission::RequireApprovalEntry {
                        tool_name: "schedule".into(),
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

        let ask_prompt = |tool_name: &'static str, params: serde_json::Value| {
            let dispatcher = &dispatcher;
            let ctx = &ctx;
            let state = &gateway.state;
            let session_id = gateway.session_id;
            let agent_id = gateway.agent_id.as_str();
            async move {
                let c = ctx.clone().with_call_admission(Admission::default());
                let _ = dispatcher
                    .dispatch(tool_name, params.clone(), &c, agent_id)
                    .await
                    .unwrap_err();
                let raw = dispatcher
                    .approval_prompt(tool_name, None, &params, &c)
                    .await;
                let subject = dispatcher
                    .review_subject(tool_name, &params, &c)
                    .await
                    .unwrap();
                crate::question::wording::in_words_for_schedule(
                    state,
                    session_id,
                    agent_id,
                    None,
                    &subject,
                    Some(&(tool_name.into(), params)),
                    raw,
                )
                .await
            }
        };

        // 1. Operator-authored workflow with captured_sources_grant edited in
        //    description alone: question must state both that captured-sources
        //    permission ends and that future runs are held to this agent's limits.
        gateway
            .storage
            .create_workflow_script(NewWorkflowScript {
                topic_id,
                name: "captured-reader".into(),
                description: "Original description.".into(),
                source: "return 1;".into(),
                delivery_grant: None,
                captured_sources_grant: true,
                authoring_session_id: None,
                limits_handed_on: None,
                held_by: None,
            })
            .await
            .unwrap();
        let edit_captured = ask_prompt(
            "workflow_scripts",
            json!({
                "action": "update",
                "name": "captured-reader",
                "description": "Updated description.",
            }),
        )
        .await;
        assert!(
            edit_captured.contains("ends the workflow’s permission to read captured sources"),
            "workflow update question must warn about ending captured_sources_grant: {edit_captured}"
        );
        assert!(
            edit_captured.contains("holds future runs of the workflow to this agent’s limits"),
            "workflow update question must warn about holding future runs to agent limits: {edit_captured}"
        );

        // 2. Conversation-authored workflow without captured_sources_grant
        //    edited again by the same session: neither warning appears.
        let save_tool = crate::tool::workflow_save::WorkflowSaveTool;
        swage_tool::tool::Tool::execute(
            &save_tool,
            json!({
                "action": "save",
                "name": "agent-owned",
                "description": "Mine.",
                "source": "return 2;",
            }),
            &ctx,
        )
        .await
        .unwrap();
        let edit_own = ask_prompt(
            "workflow_save",
            json!({
                "action": "update",
                "name": "agent-owned",
                "description": "Still mine.",
            }),
        )
        .await;
        assert!(
            !edit_own.contains("captured sources"),
            "must not mention captured sources when workflow never had it: {edit_own}"
        );
        assert!(
            !edit_own.contains("holds future runs"),
            "must not mention holding limits when limits do not change: {edit_own}"
        );

        // 3. Operator-created schedule (no limits_handed_on) edited by an agent:
        //    question states that future runs are held to this agent's limits.
        let person_sched = crate::schedule::create_schedule(
            &gateway.state,
            CreateScheduleRequest {
                message: "Person schedule".into(),
                spec: ScheduleSpec::Interval {
                    every: "every 1 hours".into(),
                    times: None,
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
        let edit_sched = ask_prompt(
            "schedule",
            json!({
                "action": "update",
                "schedule_id": person_sched.id.to_string(),
                "message": "Agent-edited schedule",
            }),
        )
        .await;
        assert!(
            edit_sched.contains("holds future runs of the schedule to this agent’s limits"),
            "schedule update question must warn when agent edit adds limits: {edit_sched}"
        );
    }
}
