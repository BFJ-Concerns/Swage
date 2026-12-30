//! Load a skill from the calling agent's effective catalogue.

use async_trait::async_trait;
use serde_json::{Value, json};
use swage_context::skills::CarriedBy;
use swage_core::ToolError;
use swage_tool::{context::ToolContext, session_policy::CallEffect, tool::ToolDisplayHints};

use super::Tool;

pub(crate) const SKILL_ACTIVATE_TOOL: &str = "skill_activate";

/// What the tool answers in place of the instructions a model already has.
/// Instruction text, read by the model that made the call.
const ALREADY_ACTIVE_AHEAD: &str = "Already loaded and still in force. Its instructions are in \
    the system prompt, where \"Active skill:\" gives its name. Go on from them.";
const ALREADY_ACTIVE_ABOVE: &str = "Already loaded and still in force. Its instructions are \
    earlier in this conversation, in the latest `skill_activate` result or platform note that \
    gives them. Go on from them.";

pub struct SkillActivateTool;

#[async_trait]
impl Tool for SkillActivateTool {
    fn name(&self) -> &str {
        SKILL_ACTIVATE_TOOL
    }

    fn description(&self) -> &str {
        "Load a skill: returns its `instructions` to follow and the `directory` its bundled files \
         are in. A loaded skill stays in force for the rest of the conversation, so one call is \
         enough however many tasks it serves. Text beginning \"Active skill:\" is a skill already \
         loaded for you, which needs no call. While you still have a skill's instructions, a call \
         returns a `status` saying where they are instead of repeating them. Where a summary has \
         taken their place, or the skill has been edited since, a call returns them whole.\n\n\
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
                    "description": "The skill's name as this session lists or finds it, without a slash.",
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
        let skill = crate::turn::active_skill_from_definition(skill, 0);
        Ok(match gateway.skill_files.carried(&skill) {
            None => skill.activation_result(),
            Some(place) => json!({
                "name": name,
                "directory": skill.source_directory,
                "status": match place {
                    CarriedBy::Opening => ALREADY_ACTIVE_AHEAD,
                    CarriedBy::Conversation => ALREADY_ACTIVE_ABOVE,
                },
            }),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool_executor::GatewayToolContext;
    use swage_tool::context::MockToolContext;
    use swage_tool::dispatch::ToolExecutionStrategy;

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
        let strategy = crate::tool_executor::GatewayExecutionStrategy::new(
            None,
            tx.clone(),
            None,
            state.secret_manager.clone(),
            state.storage.clone(),
            None,
        );
        let context =
            GatewayToolContext::new(&base, tx, state.storage.clone()).with_app_state(Some(state));
        let strategy = strategy.with_skill_files(context.skill_files.clone());
        let resolve =
            |path: &std::path::Path| resolve_context_path(&context, path.to_str().unwrap());
        assert!(resolve(&reference).is_err());
        let load = || SkillActivateTool.execute(json!({"name":"notes"}), &context);
        let first = load().await.unwrap();
        assert_eq!(first["instructions"].as_str().unwrap().trim(), "Topic body");
        assert_eq!(first["directory"], json!(notes));
        // Until its answer is the model's, a call has told the model nothing:
        // a program that made the call may have kept it to itself.
        assert_eq!(load().await.unwrap(), first);
        strategy.model_answered(&first.to_string());
        let again = load().await.unwrap();
        assert_eq!(again.get("instructions"), None, "{again}");
        assert_eq!(again["status"], ALREADY_ACTIVE_ABOVE);
        assert_eq!(again["directory"], json!(notes));
        // A summary takes the instructions with the conversation it replaces,
        // and a skill rewritten since is not the one the model has.
        strategy.conversation_compacted(&[]);
        assert_eq!(load().await.unwrap(), first);
        std::fs::write(
            notes.join("SKILL.md"),
            "---\ndescription: Notes\n---\nRewritten body\n",
        )
        .unwrap();
        let rewritten = load().await.unwrap();
        assert_eq!(
            rewritten["instructions"].as_str().unwrap().trim(),
            "Rewritten body"
        );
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
