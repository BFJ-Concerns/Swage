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

/// Which tools a definition allows: its own list, or, with none, whatever
/// would be granted without one.
#[derive(Debug, PartialEq)]
pub(crate) struct DefinedTools(pub(crate) Option<Value>);

impl DefinedTools {
    /// These tools as a call's review keeps what it is about.
    pub(crate) fn as_change(&self) -> Value {
        serde_json::json!({ "tools": self.0 })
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
/// person was `asked` about.
pub(crate) fn still_as_asked(
    tool: &str,
    now: Option<&DefinedTools>,
    asked: Option<&DefinedTools>,
) -> Result<(), ToolError> {
    if now.is_some() && now != asked {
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
}
