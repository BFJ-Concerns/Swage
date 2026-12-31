use std::sync::Arc;

use swage_context::history::HistoryElement;
use swage_context::tokeniser::TiktokenTokeniser;
use swage_core::{ChatMessage, Role};
use swage_storage::fixtures::new_session;
use swage_storage::store::{SessionStore, TopicStore};

use super::*;

use crate::test_support::{MockStorage, make_state_with_storage};
use crate::turn::{TrustedWorkspacePolicy, operator_guidance_rules};

// -----------------------------------------------------------------------
// Context assembly tests
// -----------------------------------------------------------------------

/// Assembly from a PromptRule and HistoryElement produces a system message
/// first, followed by history, with a report showing non-zero token counts.
#[test]
fn assembly_with_instructions_produces_system_message_first() {
    let rule = PromptRule {
        priority: 0,
        content: "You are a helpful coding assistant.".to_string(),
        source_level: swage_config::HierarchyLevel::Global,
        file_path: std::path::PathBuf::from("test.md"),
    };
    let prompts = PromptsElement::new(vec![rule]);
    let history = HistoryElement::new(vec![ChatMessage::new(Role::User, "Hello")]);

    let elements: Vec<Box<dyn ContextElement>> = vec![Box::new(prompts), Box::new(history)];

    let config = swage_config::ContextConfig::default();
    let tokeniser = TiktokenTokeniser::new("claude-sonnet-4-20250514");

    let output = crate::plugin::context_contract::default_assembly(&elements, &config, &tokeniser);

    // System message from instructions appears first.
    assert_eq!(
        output.messages[0].role(),
        Role::System,
        "first message should be system instructions"
    );
    // User message from history follows.
    assert_eq!(
        output.messages[1].role(),
        Role::User,
        "second message should be user history"
    );

    // Report should have non-zero token counts for both elements.
    let prompts_report = output
        .report
        .elements
        .iter()
        .find(|e| e.name == "prompts")
        .expect("report should include prompts element");
    assert!(
        prompts_report.token_count > 0,
        "prompts element should have non-zero token count"
    );

    let history_report = output
        .report
        .elements
        .iter()
        .find(|e| e.name == "history")
        .expect("report should include history element");
    assert!(
        history_report.token_count > 0,
        "history element should have non-zero token count"
    );
}

/// Assembly with empty instructions produces no system message — only
/// history messages.
#[test]
fn assembly_without_instructions_omits_system_message() {
    let prompts = PromptsElement::new(vec![]);
    let history = HistoryElement::new(vec![ChatMessage::new(Role::User, "Hello")]);

    let elements: Vec<Box<dyn ContextElement>> = vec![Box::new(prompts), Box::new(history)];

    let config = swage_config::ContextConfig::default();
    let tokeniser = TiktokenTokeniser::new("claude-sonnet-4-20250514");

    let output = crate::plugin::context_contract::default_assembly(&elements, &config, &tokeniser);

    // No system message when instructions are empty.
    assert!(
        output.messages.iter().all(|m| m.role() != Role::System),
        "expected no system message when prompts are empty"
    );
    assert_eq!(
        output.messages.len(),
        1,
        "should only contain the user message"
    );
}

/// Constructing a PromptRule from the config.instructions string produces
/// a PromptsElement that generates equivalent output to the old flat prepend.
#[test]
fn prompt_rule_from_instructions_string_matches_flat_prepend() {
    let instructions = "You are a helpful assistant.\n\nBe concise.";

    // Old approach: flat system message prepend.
    let flat_system = ChatMessage::new(Role::System, instructions);

    // New approach: PromptRule → PromptsElement → assembly.
    let rule = PromptRule {
        priority: 0,
        content: instructions.to_string(),
        source_level: swage_config::HierarchyLevel::Global,
        file_path: std::path::PathBuf::from("instructions"),
    };
    let prompts = PromptsElement::new(vec![rule]);
    let content = prompts.content();

    assert_eq!(
        content.len(),
        1,
        "should produce exactly one system message"
    );
    assert_eq!(content[0].role(), flat_system.role());
    // Content should be identical — single rule, no joining needed.
    assert_eq!(content[0].content(), flat_system.content());
}

/// Test-shaped orientation inputs: a bare environment for a non-channel
/// session in an unnamed topic.
fn test_environment() -> swage_context::orientation::SessionEnvironment {
    swage_context::orientation::SessionEnvironment {
        topic_name: String::new(),
        topic_description: String::new(),
        tool_root: swage_context::orientation::ToolRoot::ManagedScratch("/scratch/session".into()),
        workspaces: vec![],
        missing_workspaces: vec![],
        started_at: chrono::Utc::now(),
        person_time_zone: None,
        channel: None,
        sandboxed_ssh: None,
    }
}

/// The elements as an assembly takes them.
fn boxed(elements: Vec<Arc<dyn ContextElement>>) -> Vec<Box<dyn ContextElement>> {
    elements
        .into_iter()
        .map(|element| Box::new(element) as Box<dyn ContextElement>)
        .collect()
}

/// The build_assembly_elements helper constructs the correct elements for
/// the turn's context assembly. This function is tested directly to verify
/// the wiring before it's used in process_turn.
#[test]
fn named_assembly_elements_include_prompts_skills_and_memory() {
    let instructions = "Be helpful.";

    let elements = build_assembly_elements(
        instructions,
        &[],
        vec![],
        vec![],
        Some(MemoryIndexElement::new(
            None,
            Vec::new(),
            swage_context::memory::MemoryReach::EntriesByReference,
        )),
        None,
        test_environment(),
        vec![],
        None,
        swage_tool::registry::OfferedTools::default(),
        vec![],
        "claude-test-model",
        swage_context::working_norms::WorkingNormsScaffold::Native,
        &[],
        None,
    );

    // Baseline, working norms, prompts, skills, and memory.
    assert_eq!(elements.len(), 5);
    let names: Vec<&str> = elements.iter().map(|e| e.name()).collect();
    assert!(
        names.contains(&"orientation"),
        "should include the orientation baseline"
    );

    let names: Vec<&str> = elements.iter().map(|e| e.name()).collect();
    assert!(names.contains(&"prompts"), "should include prompts element");
    assert!(names.contains(&"skills"), "should include skills element");
    assert!(names.contains(&"memory"), "should include memory element");
}

/// When instructions are empty, build_assembly_elements still includes the
/// prompts element (which will produce no system message) and the skills
/// element. A session that does not carry memory — a workflow worker —
/// gets no memory element.
#[test]
fn elements_built_without_memory_omit_the_memory_element() {
    let elements = build_assembly_elements(
        "",
        &[],
        vec![],
        vec![],
        None,
        None,
        test_environment(),
        vec![],
        None,
        swage_tool::registry::OfferedTools::default(),
        vec![],
        "claude-test-model",
        swage_context::working_norms::WorkingNormsScaffold::Native,
        &[],
        None,
    );

    assert_eq!(elements.len(), 4);
    // PromptsElement with empty rules produces no messages; the orientation
    // baseline is what keeps an unconfigured session's context non-empty.
    let orientation = elements.iter().find(|e| e.name() == "orientation").unwrap();
    assert!(!orientation.content().is_empty());
    let prompts = elements.iter().find(|e| e.name() == "prompts").unwrap();
    assert!(prompts.content().is_empty());
    assert!(
        elements.iter().all(|element| element.name() != "memory"),
        "a session that does not carry memory gets no memory element"
    );
}

#[test]
fn a_workflow_worker_session_does_not_carry_memory_but_every_other_does() {
    let mut session = swage_storage::fixtures::session(Uuid::new_v4());
    for origin in [
        swage_storage::SessionOrigin::Direct,
        swage_storage::SessionOrigin::ScheduleRun {
            schedule_id: Uuid::new_v4(),
        },
        swage_storage::SessionOrigin::Delegation {
            parent_session_id: Uuid::new_v4(),
        },
    ] {
        session.origin = origin;
        assert!(session_carries_memory(&session), "{:?}", session.origin);
    }
    session.origin = swage_storage::SessionOrigin::WorkflowWorker {
        run_id: Uuid::new_v4(),
    };
    assert!(
        !session_carries_memory(&session),
        "a worker receives memory only when its composition names it"
    );
}

// The shipped context program runs on a runtime of its own here, so the
// test is not itself on one.
#[test]
fn named_assembly_composes_the_memory_element_like_any_other() {
    let memory = MemoryIndexElement::new(
        Some("Important topic context".to_string()),
        Vec::new(),
        swage_context::memory::MemoryReach::EntriesByReference,
    );
    let elements = boxed(build_assembly_elements(
        "Be helpful.",
        &[],
        vec![],
        vec![],
        Some(memory),
        None,
        test_environment(),
        vec![],
        None,
        swage_tool::registry::OfferedTools::default(),
        vec![],
        "claude-test-model",
        swage_context::working_norms::WorkingNormsScaffold::Native,
        &[],
        None,
    ));

    let dir = tempfile::tempdir().unwrap();
    let assembly_path = dir.path().join("memory-aware.js");
    std::fs::write(
        &assembly_path,
        r#"
        const byName = Object.fromEntries(elements.map(element => [element.name, element]));
        add(byName.memory);
        "#,
    )
    .unwrap();
    let config = swage_config::model::ContextConfig::default();
    let tokeniser = TiktokenTokeniser::new("gpt-5");
    let variables = std::collections::BTreeMap::new();
    let output = crate::plugin::context_contract::assemble(
        &elements,
        &config,
        &tokeniser,
        &variables,
        "memory-aware",
        || {
            swage_context::js_assembly::assemble_named(
                "memory-aware",
                Some(&assembly_path),
                &elements,
                &config,
                &tokeniser,
                &variables,
            )
        },
    );

    assert!(
        output
            .messages
            .iter()
            .any(|message| message.text_content().contains("Important topic context")),
        "a named assembly should be able to compose the loaded memory element"
    );
    assert!(
        output
            .report
            .elements
            .iter()
            .any(|element| element.name == "memory"),
        "the memory element is attributed to the script that added it"
    );
    // The script added only memory, so the baseline the default assembly
    // would have carried is restored around it and leads the composition.
    assert!(
        output.report.elements[0].name == "orientation",
        "the restored baseline precedes what the script composed"
    );
    assert_eq!(output.report.assembly_name, "memory-aware");
}

/// The memory element carries the profile and index it was built with.
#[test]
fn build_assembly_elements_memory_element_contains_provided_content() {
    let elements = build_assembly_elements(
        "Be helpful.",
        &[],
        vec![],
        vec![],
        Some(MemoryIndexElement::new(
            Some("Important topic context".to_string()),
            Vec::new(),
            swage_context::memory::MemoryReach::EntriesByReference,
        )),
        None,
        test_environment(),
        vec![],
        None,
        swage_tool::registry::OfferedTools::default(),
        vec![],
        "claude-test-model",
        swage_context::working_norms::WorkingNormsScaffold::Native,
        &[],
        None,
    );

    let memory = elements.iter().find(|e| e.name() == "memory").unwrap();
    let messages = memory.content();

    assert_eq!(messages.len(), 1, "the memory element is one message");
    // content is Vec<ContentPart> — extract the text to check the value.
    let text = messages[0].content().iter().find_map(|p| {
        if let swage_core::ContentPart::Text { text } = p {
            Some(text.as_str())
        } else {
            None
        }
    });
    assert!(
        text.is_some_and(|t| t.contains("Important topic context")),
        "memory message should contain the provided content"
    );
}

/// File provenance survives resolution and overlays without parsing attribution
/// comments from operator-authored text or changing the supplied system message.
#[test]
fn instruction_provenance_counts_configured_files_at_their_own_levels() {
    let root = tempfile::tempdir().unwrap();
    let scope = swage_core::ScopeLocation::topic("provenance");
    let topic = scope.data_dir(root.path());
    std::fs::create_dir_all(root.path().join("instructions")).unwrap();
    std::fs::create_dir_all(topic.join("instructions")).unwrap();
    // An attribution-shaped comment in file content is not another source.
    let global = "Global file.\n<!-- level: Topic -->\nStill the global file.";
    std::fs::write(root.path().join("instructions/01-global.md"), global).unwrap();
    std::fs::write(topic.join("instructions/01-topic.md"), "Topic file.").unwrap();

    for extra_global in [false, true] {
        if extra_global {
            std::fs::write(
                root.path().join("instructions/02-global.md"),
                "Second global.",
            )
            .unwrap();
        }
        let config =
            swage_config::load_resolved_config_from(root.path(), &scope, "test-agent").unwrap();
        let config = swage_config::apply_overlay(config, Default::default());
        let mut expected = if extra_global {
            format!(
                "<!-- level: Global -->\n\n{global}\n\nSecond global.\n\n<!-- level: Topic -->\n\nTopic file."
            )
        } else {
            format!("<!-- level: Global -->\n\n{global}\n\n<!-- level: Topic -->\n\nTopic file.")
        };
        let config = if extra_global {
            let config = crate::turn::configuration::apply_agent_definition(
                config.clone(),
                &swage_storage::NewAgentDefinition {
                    light_work: false,
                    id: "test-agent".into(),
                    topic_id: None,
                    display_name: "Test agent".into(),
                    description: String::new(),
                    instructions: "Agent file.".into(),
                    model_id: None,
                    tool_permissions: None,
                    skills: vec![],
                    output_schema: None,
                    output_max_retries: None,
                },
                &config,
                &Default::default(),
            );
            expected.push_str("\n\nAgent file.\n\nTask file.");
            crate::turn::configuration::apply_task_definition(
                config,
                &swage_storage::TaskDefinition {
                    id: "test-task".into(),
                    instructions: "Task file.".into(),
                    model_id: None,
                    tool_permissions: None,
                    output_schema: None,
                    output_max_retries: None,
                    created_at: chrono::Utc::now(),
                    updated_at: chrono::Utc::now(),
                },
                &Default::default(),
            )
            .unwrap()
        } else {
            config
        };
        let elements = build_assembly_elements(
            &config.instructions,
            &config.instruction_sources,
            vec![],
            vec![],
            None,
            None,
            test_environment(),
            vec![],
            None,
            swage_tool::registry::OfferedTools::default(),
            vec![],
            "gpt-test-model",
            swage_context::working_norms::WorkingNormsScaffold::Native,
            &[],
            None,
        );
        let output = swage_context::assembly::assemble(
            &boxed(elements),
            &config.runtime.context,
            &swage_context::tokeniser::TiktokenTokeniser::new("gpt-test-model"),
        );
        let prompts = output
            .report
            .elements
            .iter()
            .find(|e| e.name == "prompts")
            .unwrap();
        assert_eq!(
            prompts.full_text.as_deref(),
            Some(expected.as_str()),
            "provenance must not change the provider-visible instruction bytes"
        );
        assert_eq!(
            prompts.source,
            if extra_global {
                "prompt rules (5 total: 2 Global, 1 Topic, 2 Agent)"
            } else {
                "prompt rules (2 total: 1 Global, 1 Topic)"
            },
            "count the files actually loaded, not the single merged string or comments in content"
        );
    }
}

/// Guidance rules extend the resolved instruction baseline rather than
/// replacing it: the prompts element carries the resolved instructions
/// first, then the guidance content, in one system message.
#[test]
fn assembly_elements_layer_operator_guidance_after_instructions() {
    let config_root = tempfile::tempdir().unwrap();
    std::fs::write(config_root.path().join("AGENTS.md"), "GUIDANCE TEXT").unwrap();
    let guidance =
        operator_guidance_rules(Some(config_root.path()), &TrustedWorkspacePolicy::default());

    let elements = build_assembly_elements(
        "BASELINE INSTRUCTIONS",
        &[],
        guidance,
        vec![],
        None,
        None,
        test_environment(),
        vec![],
        None,
        swage_tool::registry::OfferedTools::default(),
        vec![],
        "claude-test-model",
        swage_context::working_norms::WorkingNormsScaffold::Native,
        &[],
        None,
    );

    let prompts = elements.iter().find(|e| e.name() == "prompts").unwrap();
    let text = prompts.content()[0].text_content();
    let baseline = text.find("BASELINE INSTRUCTIONS").unwrap();
    let guidance = text.find("GUIDANCE TEXT").unwrap();
    assert!(
        baseline < guidance,
        "resolved instructions must precede operator guidance"
    );
}

// -----------------------------------------------------------------------
// Reference materials in context
// -----------------------------------------------------------------------

mod reference_materials {
    //! Active material of the session's scope reaches the turn's context;
    //! archived material, another session's and another topic's do not.
    use swage_context::materials::{
        MaterialReach, MaterialsElement, ReferenceMaterial, ReferenceMaterialScope,
    };
    use swage_storage::store::MaterialStore;
    use swage_storage::{AttachmentScopeKind, MaterialSourceKind, NewMaterial, NewTopic};

    use super::*;

    fn new_material(
        scope_kind: AttachmentScopeKind,
        session_id: Option<Uuid>,
        topic_id: Option<Uuid>,
        title: &str,
        text: &str,
    ) -> NewMaterial {
        NewMaterial {
            id: Uuid::new_v4(),
            scope_kind,
            session_id,
            topic_id,
            source_kind: MaterialSourceKind::Manual,
            source_attachment_id: None,
            title: title.into(),
            relative_path: format!("{}.md", title.to_lowercase()),
            mime_type: "text/markdown".into(),
            content_text: text.into(),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_loader_carries_only_the_scopes_active_material() {
        let storage = Arc::new(MockStorage::new());
        let (_state, session_id) = make_state_with_storage(vec![], storage.clone()).await;
        let general = storage.general_scope().await.expect("general scope");

        assert!(
            crate::material::load_reference_materials(
                &(storage.clone() as Arc<dyn swage_storage::Storage>),
                session_id,
                &general,
                MaterialReach::ReadByTool,
                crate::material::MaterialQuoting::AUTHORED,
            )
            .await
            .is_none(),
            "no element when nothing is active"
        );

        storage
            .create_material(new_material(
                AttachmentScopeKind::Session,
                Some(session_id),
                Some(general.id),
                "Plan",
                "Launch on Tuesday.",
            ))
            .await
            .unwrap();
        storage
            .create_material(new_material(
                AttachmentScopeKind::Topic,
                None,
                Some(general.id),
                "Shared guide",
                "Bring a map.",
            ))
            .await
            .unwrap();
        let archived = storage
            .create_material(new_material(
                AttachmentScopeKind::Session,
                Some(session_id),
                Some(general.id),
                "Old",
                "superseded",
            ))
            .await
            .unwrap();
        storage.archive_material(archived.id).await.unwrap();
        let other = storage
            .create_session(new_session(general.id))
            .await
            .unwrap();
        storage
            .create_material(new_material(
                AttachmentScopeKind::Session,
                Some(other.id),
                Some(general.id),
                "Theirs",
                "not yours",
            ))
            .await
            .unwrap();
        let long_text =
            "x".repeat(crate::material::MaterialQuoting::AUTHORED.per_material_bytes + 1);
        storage
            .create_material(new_material(
                AttachmentScopeKind::Session,
                Some(session_id),
                Some(general.id),
                "Long",
                &long_text,
            ))
            .await
            .unwrap();

        let element = crate::material::load_reference_materials(
            &(storage.clone() as Arc<dyn swage_storage::Storage>),
            session_id,
            &general,
            MaterialReach::ReadByTool,
            crate::material::MaterialQuoting::AUTHORED,
        )
        .await
        .expect("active material yields the element");
        let text = element.content()[0].text_content();
        assert!(text.contains("- Plan (text/markdown, 18 bytes, attached to this session; id "));
        assert!(text.contains("```text\nLaunch on Tuesday.\n```"), "{text}");
        assert!(text.contains("- Long (text/markdown, 4097 bytes, attached to this session; id "));
        assert!(
            !text.contains(&long_text),
            "a long material is listed, never quoted"
        );
        assert!(
            text.contains("- Shared guide (text/markdown, 12 bytes, attached to the topic; id ")
        );
        assert!(!text.contains("Old") && !text.contains("Theirs"), "{text}");
        assert_eq!(
            element.source(),
            "reference materials (3 active, some quoted inline)"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_folder_of_short_files_is_quoted_only_up_to_the_turns_budget() {
        let storage = Arc::new(MockStorage::new());
        let (_state, session_id) = make_state_with_storage(vec![], storage.clone()).await;
        let general = storage.general_scope().await.expect("general scope");
        let file_text = "y".repeat(crate::material::MaterialQuoting::AUTHORED.per_material_bytes);
        let files = crate::material::MaterialQuoting::AUTHORED.total_bytes / file_text.len() + 2;
        for index in 0..files {
            storage
                .create_material(new_material(
                    AttachmentScopeKind::Session,
                    Some(session_id),
                    Some(general.id),
                    &format!("notes/{index}.md"),
                    &file_text,
                ))
                .await
                .unwrap();
        }
        let element = crate::material::load_reference_materials(
            &(storage.clone() as Arc<dyn swage_storage::Storage>),
            session_id,
            &general,
            MaterialReach::ReadByTool,
            crate::material::MaterialQuoting::AUTHORED,
        )
        .await
        .expect("active material yields the element");
        let text = element.content()[0].text_content();
        assert_eq!(text.matches("- notes/").count(), files);
        assert_eq!(
            text.matches("```text").count(),
            crate::material::MaterialQuoting::AUTHORED.total_bytes / file_text.len()
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_topic_sessions_context_carries_the_topics_material_and_not_another_topics() {
        let storage = Arc::new(MockStorage::new());
        let (_state, _general_session) = make_state_with_storage(vec![], storage.clone()).await;
        let orchard = TopicStore::create(
            storage.as_ref(),
            NewTopic {
                name: "Orchard".into(),
                slug: "orchard".into(),
            },
        )
        .await
        .unwrap();
        let elsewhere = TopicStore::create(
            storage.as_ref(),
            NewTopic {
                name: "Elsewhere".into(),
                slug: "elsewhere".into(),
            },
        )
        .await
        .unwrap();
        let session = storage
            .create_session(new_session(orchard.id))
            .await
            .unwrap();
        storage
            .create_material(new_material(
                AttachmentScopeKind::Topic,
                None,
                Some(orchard.id),
                "Guide",
                "Prune in winter.",
            ))
            .await
            .unwrap();
        storage
            .create_material(new_material(
                AttachmentScopeKind::Topic,
                None,
                Some(elsewhere.id),
                "Far",
                "elsewhere",
            ))
            .await
            .unwrap();

        let element = crate::material::load_reference_materials(
            &(storage.clone() as Arc<dyn swage_storage::Storage>),
            session.id,
            &orchard,
            MaterialReach::ReadByTool,
            crate::material::MaterialQuoting::AUTHORED,
        )
        .await
        .expect("the topic's material yields the element");
        let text = element.content()[0].text_content();
        assert!(text.contains("- Guide (text/markdown, 16 bytes, attached to the topic; id "));
        assert!(!text.contains("Far"));
    }

    #[test]
    fn the_builder_places_materials_between_memory_and_prompts_and_omits_them_when_absent() {
        let materials = MaterialsElement::new(
            vec![ReferenceMaterial {
                id: "m-1".into(),
                title: "Plan".into(),
                mime_type: "text/markdown".into(),
                byte_count: 5,
                scope: ReferenceMaterialScope::Session,
                inline_text: Some("short".into()),
            }],
            MaterialReach::ReadByTool,
        );
        let mut elements = build_assembly_elements(
            "Be helpful.",
            &[],
            vec![],
            vec![],
            Some(MemoryIndexElement::new(
                None,
                Vec::new(),
                swage_context::memory::MemoryReach::EntriesByReference,
            )),
            Some(materials),
            test_environment(),
            vec![],
            None,
            swage_tool::registry::OfferedTools::default(),
            vec![],
            "claude-test-model",
            swage_context::working_norms::WorkingNormsScaffold::Native,
            &[],
            None,
        );
        elements.sort_by_key(|element| std::cmp::Reverse(element.priority()));
        let names: Vec<&str> = elements.iter().map(|element| element.name()).collect();
        let position = |name: &str| names.iter().position(|n| *n == name).unwrap();
        assert!(position("memory") < position("materials"));
        assert!(position("materials") < position("prompts"));

        let without = build_assembly_elements(
            "Be helpful.",
            &[],
            vec![],
            vec![],
            None,
            None,
            test_environment(),
            vec![],
            None,
            swage_tool::registry::OfferedTools::default(),
            vec![],
            "claude-test-model",
            swage_context::working_norms::WorkingNormsScaffold::Native,
            &[],
            None,
        );
        assert!(without.iter().all(|element| element.name() != "materials"));
    }
}
