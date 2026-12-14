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
         Use the returned directory to read bundled files and run scripts with the session's tools. \
         The directory is read-only. To use a skill approval, run a bundled script in its own \
         shell call with its absolute path and literal arguments. Sandbox limits still apply."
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
        // Loading the instructions and reading their files need no write access.
        CallEffect::Observe
    }

    fn requires_device_execution(&self) -> bool {
        true
    }

    async fn execute(&self, params: Value, ctx: &dyn ToolContext) -> Result<Value, ToolError> {
        let tool = self.name();
        let message = "Skill activation requires a gateway session.";
        let gateway = super::require_gateway_context(ctx, tool, message)
            .map_err(ToolError::before_execution)?;
        let state = gateway.app_state().ok_or_else(|| {
            ToolError::ExecutionFailed {
                name: tool.into(),
                message: message.into(),
            }
            .before_execution()
        })?;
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
        let (skill, _) = crate::skill::SkillManager::activate_definition(
            session_id,
            name,
            &available,
            state.storage.as_ref(),
        )
        .await
        .map_err(|error| match error {
            crate::skill::SkillError::NotFound(_) => ToolError::InvalidParameters {
                name: tool.into(),
                message: format!(
                    "Skill {name:?} is unavailable. Choose a name from this session's skills."
                ),
            },
            error => {
                tracing::warn!(%session_id, skill = %name, ?error, "skill activation failed");
                ToolError::ExecutionFailed {
                    name: tool.into(),
                    message: format!("Could not activate {name}."),
                }
                .after_execution()
            }
        })?;
        gateway.skill_files.activate(state, skill);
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
        use crate::tool::workspace::{require_workspace_write_access, resolve_context_path};
        let root = tempfile::tempdir().unwrap();
        let (state, session) = crate::test_support::make_state_with_storage_and_root(
            Vec::new(),
            std::sync::Arc::new(crate::test_support::MockStorage::new()),
            Some(root.path().to_owned()),
        )
        .await;
        for (directory, body) in [
            ("skills/notes", "Global body"),
            ("general/skills/notes", "Topic body"),
            ("general/agents/other/skills/private", "Other body"),
            ("general/agents/gateway/skills/own", "Agent body"),
        ] {
            let dir = root.path().join(directory);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join("SKILL.md"),
                format!("---\ndescription: Notes\n---\n{body}\n"),
            )
            .unwrap();
        }
        let notes = root.path().join("general/skills/notes");
        let reference = notes.join("refs/example");
        std::fs::create_dir(notes.join("refs")).unwrap();
        std::fs::write(&reference, "sample").unwrap();
        let base = MockToolContext::new("gateway", session.to_string());
        let (tx, _) = tokio::sync::mpsc::unbounded_channel();
        let context =
            GatewayToolContext::new(&base, tx, state.storage.clone()).with_app_state(Some(state));
        let resolve =
            |path: &std::path::Path| resolve_context_path(&context, path.to_str().unwrap());
        assert!(resolve(&reference).is_err());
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
        let own = SkillActivateTool
            .execute(json!({"name":"own"}), &context)
            .await
            .unwrap();
        let own_dir = root.path().join("general/agents/gateway/skills/own");
        assert_eq!(own["directory"], json!(own_dir));
        assert_eq!(own["instructions"].as_str().unwrap().trim(), "Agent body");
        assert!(resolve(&own_dir.join("SKILL.md")).is_ok());
        let file = resolve(&reference).unwrap();
        assert_eq!(file.root, notes.canonicalize().unwrap());
        let denied = require_workspace_write_access(&context, &file.path, "file_edit")
            .await
            .unwrap_err();
        assert!(denied.to_string().contains("read-only"));
        let shadowed = root.path().join("skills/notes");
        assert!(resolve(&shadowed.join("SKILL.md")).is_err());
        assert!(
            resolve(
                &root
                    .path()
                    .join("general/agents/other/skills/private/SKILL.md")
            )
            .is_err()
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink(&shadowed, notes.join("escape")).unwrap();
            assert!(resolve(&notes.join("escape/SKILL.md")).is_err());
            std::fs::rename(&notes, root.path().join("original")).unwrap();
            symlink(&shadowed, &notes).unwrap();
            assert!(resolve(&notes.join("SKILL.md")).is_err());
        }
        let error = SkillActivateTool
            .execute(json!({"name":"private"}), &context)
            .await
            .unwrap_err();
        assert!(matches!(error, ToolError::InvalidParameters { .. }));
    }
}
