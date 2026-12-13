//! Load a skill from the calling agent's effective catalogue.

use async_trait::async_trait;
use serde_json::{Value, json};
use swage_core::ToolError;
use swage_tool::{context::ToolContext, session_policy::CallEffect, tool::ToolDisplayHints};

use super::Tool;

pub struct SkillActivateTool;

#[async_trait]
impl Tool for SkillActivateTool {
    fn name(&self) -> &str {
        "skill_activate"
    }

    fn description(&self) -> &str {
        "Load a skill's instructions and directory for use now and keep it active in this session. \
         Loading it again returns the instructions again. A skill grants no tools or permissions."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "name": {
                    "type": "string",
                    "description": "The name from the available skills list, without a slash.",
                    "pattern": "^[a-z0-9-]+$"
                }
            },
            "required": ["name"],
            "additionalProperties": false
        })
    }

    fn display_hints(&self) -> ToolDisplayHints {
        ToolDisplayHints {
            summary_param: Some("name"),
        }
    }

    fn effect(&self, _params: &Value) -> CallEffect {
        // Only the session's own context changes.
        CallEffect::Observe
    }

    fn requires_device_execution(&self) -> bool {
        true
    }

    async fn execute(&self, params: Value, ctx: &dyn ToolContext) -> Result<Value, ToolError> {
        let tool = self.name();
        let state =
            super::require_gateway_state(ctx, tool, "Skill activation requires a gateway session.")
                .map_err(ToolError::before_execution)?;
        let session_id = ctx.session_id().parse().map_err(|_| {
            ToolError::ExecutionFailed {
                name: tool.into(),
                message: "The calling session has no usable id.".into(),
            }
            .before_execution()
        })?;
        let available = crate::skill::discover_available_for_session(state, session_id)
            .await
            .map_err(|message| {
                ToolError::ExecutionFailed {
                    name: tool.into(),
                    message,
                }
                .before_execution()
            })?;
        let name = params["name"].as_str().unwrap_or_default();
        let skill = available
            .iter()
            .find(|skill| skill.name == name)
            .ok_or_else(|| ToolError::InvalidParameters {
                name: tool.into(),
                message: format!(
                    "Skill {name:?} is unavailable. Choose a name from this session's skills."
                ),
            })?;
        state
            .storage
            .activate_skill(session_id, name)
            .await
            .map_err(|error| {
                ToolError::ExecutionFailed {
                    name: tool.into(),
                    message: format!("Could not activate {name}: {error}"),
                }
                .after_execution()
            })?;
        Ok(json!({
            "name": name,
            "directory": skill.source_path.parent(),
            "instructions": skill.instructions,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool_executor::GatewayToolContext;
    use swage_tool::context::MockToolContext;

    #[tokio::test]
    async fn skill_activation_reads_only_the_effective_definition_and_can_be_repeated() {
        let (state, session) = crate::test_support::make_state_with_session(vec![]).await;
        let root = tempfile::tempdir().unwrap();
        let _guard = crate::skill::TestSkillRootGuard::at(session, root.path());
        for (directory, body) in [
            ("skills/notes", "Global body"),
            ("general/skills/notes", "Topic body"),
            ("general/agents/other/skills/private", "Other body"),
        ] {
            let dir = root.path().join(directory);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join("SKILL.md"),
                format!("---\ndescription: Notes\n---\n{body}\n"),
            )
            .unwrap();
        }
        let base = MockToolContext::new("gateway", session.to_string());
        let (tx, _) = tokio::sync::mpsc::unbounded_channel();
        let context =
            GatewayToolContext::new(&base, tx, state.storage.clone()).with_app_state(Some(state));
        for _ in 0..2 {
            let result = SkillActivateTool
                .execute(json!({"name":"notes"}), &context)
                .await
                .unwrap();
            assert_eq!(
                result["instructions"].as_str().unwrap().trim(),
                "Topic body"
            );
            assert_eq!(
                result["directory"],
                json!(root.path().join("general/skills/notes"))
            );
        }
        let error = SkillActivateTool
            .execute(json!({"name":"private"}), &context)
            .await
            .unwrap_err();
        assert!(matches!(error, ToolError::InvalidParameters { .. }));
    }
}
