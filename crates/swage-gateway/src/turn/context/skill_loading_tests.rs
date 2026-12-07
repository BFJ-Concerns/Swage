use std::sync::Arc;

use swage_core::{CompletionRequest, StreamChunk};
use swage_provider::LlmProvider;
use swage_storage::fixtures::new_session;
use swage_storage::model::{NewSession, NewThread};
use swage_storage::store::{SessionStore, ThreadStore, TopicStore};
use tokio::sync::{Mutex, mpsc};

use super::*;

use crate::subscription::SubscriptionState;
use crate::test_support::{CapturingMultiRoundProvider, MockProvider, SwageHomeGuard};
use crate::turn::{TurnInput, process_turn};

#[tokio::test(flavor = "multi_thread")]
async fn active_skill_loading_keeps_agent_skills_out_of_reserved_workflow_contexts() {
    let root = SwageHomeGuard::new();
    let normal_skill = root
        .path()
        .join("general/agents/gateway/skills/normal-agent-skill/SKILL.md");
    let reserved_skill = root
        .path()
        .join("general/agents")
        .join(swage_config::RESERVED_WORKFLOW_AGENT_ID)
        .join("skills/reserved-agent-skill/SKILL.md");
    for (path, instructions) in [
        (&normal_skill, "Normal agent skill instructions."),
        (
            &reserved_skill,
            "Reserved worker instructions must not load.",
        ),
    ] {
        std::fs::create_dir_all(path.parent().expect("skill directory"))
            .expect("create skill directory");
        std::fs::write(
            path,
            format!("---\ndescription: Test skill\n---\n{instructions}\n"),
        )
        .expect("write skill fixture");
    }

    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().expect("in-memory storage"));
    let topic = storage.general_scope().await.expect("create default topic");
    let session = storage
        .create_session(new_session(topic.id))
        .await
        .expect("create normal-agent session");
    let session_id = session.id;
    let state = AppState::new_with_config_root(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(MockProvider::new(vec![])) as Arc<dyn LlmProvider>,
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
        root.path().to_path_buf(),
    );
    let (available, warnings) = crate::skill::SkillManager::discover_available(&[
        (swage_config::HierarchyLevel::Global, root.path()),
        (
            swage_config::HierarchyLevel::Agent,
            &ScopeLocation::General.agent_dir(root.path(), "gateway"),
        ),
    ]);
    assert!(
        warnings.is_empty(),
        "fixture skills must parse: {warnings:?}"
    );
    assert!(
        available
            .iter()
            .any(|skill| skill.name == "normal-agent-skill"),
        "normal fixture skill must be discoverable: {available:?}"
    );
    let normal = load_active_skills_for_agent(
        &state,
        session_id,
        &ScopeLocation::General,
        "gateway",
        Some(root.path()),
        true,
        &[],
        &[],
    )
    .await
    .expect("load normal agent skills");
    assert_eq!(
        normal
            .iter()
            .map(|skill| skill.name.as_str())
            .collect::<Vec<_>>(),
        ["normal-agent-skill"],
        "a normal agent must asynchronously load and activate its agent-level skill"
    );

    let reserved = load_active_skills_for_agent(
        &state,
        session_id,
        &ScopeLocation::General,
        swage_config::RESERVED_WORKFLOW_AGENT_ID,
        Some(root.path()),
        false,
        &[],
        &[],
    )
    .await
    .expect("load reserved workflow agent skills");
    assert!(
        reserved.is_empty(),
        "the reserved workflow agent must not discover either agent-directory skill: {reserved:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn process_turn_loads_agent_skills_and_excludes_reserved_workflow_skills() {
    let root = SwageHomeGuard::new();
    let normal_skill = root
        .path()
        .join("general/agents/gateway/skills/normal-agent-skill/SKILL.md");
    let reserved_skill = root
        .path()
        .join("general/agents")
        .join(swage_config::RESERVED_WORKFLOW_AGENT_ID)
        .join("skills/reserved-agent-skill/SKILL.md");
    for (path, instructions) in [
        (&normal_skill, "Normal agent skill instructions."),
        (
            &reserved_skill,
            "Reserved worker instructions must not reach a provider.",
        ),
    ] {
        std::fs::create_dir_all(path.parent().expect("skill directory"))
            .expect("create skill directory");
        std::fs::write(
            path,
            format!("---\ndescription: Test skill\n---\n{instructions}\n"),
        )
        .expect("write skill fixture");
    }

    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().expect("in-memory storage"));
    let topic = storage.general_scope().await.expect("create default topic");
    let mut session_ids = Vec::new();
    for agent_id in ["gateway", swage_config::RESERVED_WORKFLOW_AGENT_ID] {
        let session = storage
            .create_session(NewSession {
                agent_id: agent_id.to_string(),
                ..new_session(topic.id)
            })
            .await
            .expect("create skill fixture session");
        ThreadStore::create(
            storage.as_ref(),
            NewThread {
                session_id: session.id,
                agent_id: agent_id.to_string(),
            },
        )
        .await
        .expect("create skill fixture thread");
        session_ids.push(session.id);
    }
    let (provider, captured_requests) = CapturingMultiRoundProvider::new(vec![
        vec![
            StreamChunk::Delta {
                content: "normal reply".into(),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
        vec![
            StreamChunk::Delta {
                content: "reserved reply".into(),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
    ]);
    let state = AppState::new_with_config_root(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(provider) as Arc<dyn LlmProvider>,
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
        root.path().to_path_buf(),
    );
    for session_id in session_ids {
        let (tx, _rx) = mpsc::unbounded_channel();
        process_turn(
            &state,
            session_id,
            None,
            TurnInput::from("exercise agent skill loading"),
            tx,
            Arc::new(Mutex::new(SubscriptionState::new(true))),
            None,
        )
        .await
        .expect("turn should complete");
    }

    let requests = captured_requests.lock().expect("captured requests");
    assert_eq!(
        requests.len(),
        2,
        "one provider request per foreground turn"
    );
    let request_text = |request: &CompletionRequest| {
        request
            .messages
            .iter()
            .map(ChatMessage::text_content)
            .collect::<Vec<_>>()
            .join("\n")
    };
    assert!(
        request_text(&requests[0]).contains("Normal agent skill instructions."),
        "process_turn must load the normal agent-level skill before calling the provider"
    );
    assert!(
        !request_text(&requests[1])
            .contains("Reserved worker instructions must not reach a provider."),
        "process_turn must exclude reserved workflow-agent directory skills from the provider context"
    );
}
