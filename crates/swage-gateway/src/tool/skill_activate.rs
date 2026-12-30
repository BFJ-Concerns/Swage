//! Load a skill from the calling agent's effective catalogue.

use async_trait::async_trait;
use serde_json::{Value, json};
use swage_context::{skills::CarriedBy, tool_discovery as words};
use swage_core::ToolError;
use swage_tool::{context::ToolContext, session_policy::CallEffect, tool::ToolDisplayHints};

use super::Tool;
use crate::turn::discovery::{close_names, skill_page};

pub(crate) const SKILL_ACTIVATE_TOOL: &str = "skill_activate";

/// What the tool answers in place of the instructions a model already has.
/// Instruction text, read by the model that made the call.
const ALREADY_ACTIVE_AHEAD: &str = "Already loaded and still in force. Its instructions are in \
    the system prompt, where \"Active skill:\" gives its name. Go on from them.";
const ALREADY_ACTIVE_ABOVE: &str = "Already loaded and still in force. Its instructions are \
    earlier in this conversation, in the latest `skill_activate` result or platform note that \
    gives them. Go on from them.";

enum Request<'a> {
    Load(&'a str),
    List(usize),
}

fn request(params: &Value) -> Result<Request<'_>, ToolError> {
    let invalid = |message: &str| ToolError::InvalidParameters {
        name: SKILL_ACTIVATE_TOOL.into(),
        message: message.into(),
    };
    match (&params["name"], &params["list_from"]) {
        (Value::Null, Value::Null) => Err(invalid(words::SKILL_NEEDS_NAME)),
        (Value::Null, position) => position
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .filter(|n| *n > 0)
            .map(Request::List)
            .ok_or_else(|| invalid(words::LIST_FROM_IS_A_POSITION)),
        (Value::String(name), Value::Null) if !name.is_empty() => Ok(Request::Load(name)),
        (_, Value::Null) => Err(invalid(words::SKILL_NEEDS_NAME)),
        _ => Err(invalid(words::SKILL_NAME_AND_LIST)),
    }
}

pub struct SkillActivateTool;

#[async_trait]
impl Tool for SkillActivateTool {
    fn name(&self) -> &str {
        SKILL_ACTIVATE_TOOL
    }

    fn description(&self) -> &str {
        static DESCRIPTION: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
            let load = "Load a skill: returns its `instructions` to follow and the `directory` its bundled files \
         are in. A loaded skill stays in force for the rest of the conversation, so one call is \
         enough however many tasks it serves. Text beginning \"Active skill:\" is a skill already \
         loaded for you, which needs no call. While you still have a skill's instructions, a call \
         returns a `status` saying where they are instead of repeating them. Where a summary has \
         taken their place, or the skill has been edited since, a call returns them whole.\n\n\
         Use the returned directory to read bundled files and run scripts with the session's tools. \
         The directory is read-only. To use a skill approval, run a bundled script in its own \
         shell call with its absolute path and literal arguments. Sandbox limits still apply.";
            format!("{load}{}", words::SKILL_ACTIVATE_LISTS)
        });
        &DESCRIPTION
    }

    fn parameters(&self) -> Value {
        words::skill_activate_parameters()
    }

    fn normalise_call(&self, mut params: Value) -> Value {
        if let Some(args) = params.as_object_mut() {
            args.retain(|key, value| match key.as_str() {
                "name" => !value.is_null() && value != "",
                "list_from" => !value.is_null() && value != 0,
                _ => true,
            });
        }
        params
    }

    fn validate_call(&self, params: &Value) -> Result<(), ToolError> {
        request(params).map(|_| ())
    }

    fn display_hints(&self) -> ToolDisplayHints {
        ToolDisplayHints {
            summary_param: Some("name"),
        }
    }

    fn fixed_concurrency(&self) -> swage_tool::session_policy::CallConcurrency {
        // Activating a skill opens its bundled directory for reads that follow
        // in the same reply, so later calls must wait even while arguments arrive.
        swage_tool::session_policy::CallConcurrency::Serial
    }

    fn fixed_effect(&self) -> CallEffect {
        // Loading the instructions and reading their files need no write access.
        CallEffect::Observe
    }

    fn requires_device_execution(&self) -> bool {
        true
    }

    async fn execute(&self, params: Value, ctx: &dyn ToolContext) -> Result<Value, ToolError> {
        let request = request(&params)?;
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
        let name = match request {
            Request::List(from) => {
                let config = gateway
                    .plugin_completion_config()
                    .cloned()
                    .unwrap_or_else(|| std::sync::Arc::new(state.active_config()));
                return Ok(skill_page(&available, from, &config));
            }
            Request::Load(name) => name,
        };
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
                message: words::no_such_skill(
                    name,
                    &close_names(name, available.iter().map(|s| s.name.as_str())),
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
    async fn pages_cover_the_effective_catalogue_without_loading_skills_or_opening_files() {
        use std::sync::Arc;
        use swage_context::tokeniser::Tokeniser;
        use swage_tool::dispatch::ToolDispatcher;

        let root = tempfile::tempdir().unwrap();
        let (state, session) = crate::test_support::make_state_with_storage_and_root(
            vec![],
            Arc::new(crate::test_support::MockStorage::new()),
            Some(root.path().to_owned()),
        )
        .await;
        let write = |path: &str, description: &str| {
            let directory = root.path().join(path);
            std::fs::create_dir_all(&directory).unwrap();
            std::fs::write(
                directory.join("SKILL.md"),
                format!("---\ndescription: {description}\n---\nPrivate body\n"),
            )
            .unwrap();
        };
        let names = (0..120)
            .map(|n| format!("office-{n:03}"))
            .collect::<Vec<_>>();
        for name in &names {
            write(
                &format!("skills/{name}"),
                "Filing documents in the correct office",
            );
        }
        write("general/agents/other/skills/office-private", "Other agent");
        write("skills/office-off", "Disabled");
        state
            .skill_switches
            .switch_unrecorded(&[("office-off", false)]);
        let base = MockToolContext::new("gateway", session.to_string());
        let (tx, _) = tokio::sync::mpsc::unbounded_channel();
        let context = GatewayToolContext::new(&base, tx, state.storage.clone())
            .with_app_state(Some(state.clone()));
        let dispatcher = ToolDispatcher::allow_all([Arc::new(SkillActivateTool) as Arc<dyn Tool>]);
        let call = |args| dispatcher.dispatch(SKILL_ACTIVATE_TOOL, args, &context, "gateway");
        let tokeniser = crate::turn::assembly_tokeniser(&state.active_config());
        let mut seen = Vec::new();
        let mut args = json!({"name":null, "list_from":1});
        let mut total = None;
        loop {
            let page = call(args).await.unwrap().result;
            assert!(tokeniser.count_text(&page.to_string()) <= 1500);
            let entries = page["skills"].as_array().unwrap();
            assert!(!entries.is_empty());
            for entry in entries {
                assert_eq!(entry.as_object().unwrap().len(), 2);
                assert!(entry["description"].is_string());
                seen.push(entry["name"].as_str().unwrap().to_owned());
            }
            let remaining = page["remaining"].as_u64().unwrap() as usize;
            let count = seen.len() + remaining;
            assert_eq!(*total.get_or_insert(count), count);
            if remaining == 0 {
                assert!(page.get("next").is_none());
                break;
            }
            assert_eq!(page["next"], json!({"list_from":seen.len()+1}));
            args = page["next"].clone();
        }
        assert_eq!(
            seen.iter()
                .filter(|s| s.starts_with("office-"))
                .collect::<Vec<_>>(),
            names.iter().collect::<Vec<_>>()
        );
        assert_eq!(
            call(json!({"list_from":seen.len()+1}))
                .await
                .unwrap()
                .result,
            json!({"skills":[], "remaining":0})
        );
        state
            .skill_switches
            .switch_unrecorded(&[("office-000", false)]);
        let page = call(json!({"list_from":1})).await.unwrap().result;
        assert_eq!(page["skills"][0]["name"], "office-001");
        for args in [
            json!({}),
            json!({"name":"", "list_from":0}),
            json!({"name":null,"list_from":null}),
            json!({"name":"office-001","list_from":1}),
            json!({"name":"office-001","list_from":-1}),
            json!({"list_from":1.5}),
            json!({"list_from":"1"}),
            json!({"list_from":-1}),
        ] {
            assert!(
                matches!(
                    call(args.clone()).await,
                    Err(ToolError::InvalidParameters { .. })
                ),
                "{args}"
            );
        }
        let error = call(json!({"name":"office-000"}))
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("office-001"), "{error}");
        assert!(
            state
                .storage
                .list_active_skills(session)
                .await
                .unwrap()
                .is_empty()
        );
        let path = root.path().join("skills/office-001/SKILL.md");
        assert!(
            crate::tool::workspace::resolve_context_path(&context, path.to_str().unwrap()).is_err()
        );
        let loaded = call(json!({"name":"office-001","list_from":null}))
            .await
            .unwrap()
            .result;
        assert_eq!(
            loaded["instructions"].as_str().unwrap().trim(),
            "Private body"
        );
    }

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
