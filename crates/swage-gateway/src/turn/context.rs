use super::{
    ActiveSkill, AppState, Arc, ContextElement, HierarchyLevel, MemoryIndexElement, Path, PathBuf,
    PromptRule, PromptsElement, ResolvedToolRoot, SkillManager, SkillsElement, ToolRootSource,
    Uuid,
};
use swage_context::briefing::BriefingElement;
use swage_context::materials::MaterialsElement;
use swage_context::named_element::discover_named_elements;
use swage_context::orientation::{
    AvailableSkill, ChannelOrientation, OrientationElement, ReadableWorkspace, SessionEnvironment,
    ToolRoot,
};
use swage_context::working_norms::{WorkingNormsElement, WorkingNormsScaffold};
use swage_core::ScopeLocation;

#[cfg(test)]
use swage_config::RESERVED_WORKFLOW_AGENT_ID;

use crate::skill::switches::SkillSwitches;

/// Build the context assembly elements for a turn.
///
/// Constructs typed elements from the resolved turn inputs:
/// - `OrientationElement` — baseline identity, place, and capability, its tool
///   preferences following `offered_tools`, the tools the turn offers the
///   model, and `tools_without_effect`, the tools the agent's definition
///   names that it is not given; always produces content, so an empty configuration still orients
///   the session
/// - `PromptsElement` — from the merged instruction string, followed by the
///   operator-guidance rules (the standard agent-guidance files, resolved by
///   `operator_guidance_rules` from the config root and trusted workspaces)
/// - `SkillsElement`  — from the active skill set
/// - `MemoryIndexElement` — the operator's profile and memory index, when
///   the session carries memory
/// - `MaterialsElement` — the active reference material of the session's
///   scope, when any is active
/// - `HistoryElement` — from the thread's message history
///
/// The returned vec is suitable for passing to `swage_context::assembly::assemble()`.
///
/// When instructions are empty the `PromptsElement` produces no messages;
/// the orientation baseline is what keeps the assembled context non-empty.
/// When `memory` is present with empty content the `MemoryElement` produces no
/// messages but remains available for the named assembly to reference. The
/// default assembly passes `None` so it does not construct an element it would
/// discard.
pub(crate) fn build_assembly_elements(
    instructions: &str,
    instruction_sources: &[HierarchyLevel],
    operator_guidance: Vec<PromptRule>,
    active_skills: Vec<ActiveSkill>,
    memory: Option<MemoryIndexElement>,
    materials: Option<MaterialsElement>,
    environment: SessionEnvironment,
    available_skills: Vec<AvailableSkill>,
    listing: Option<super::discovery::Listing>,
    offered_tools: swage_tool::registry::OfferedTools,
    tools_without_effect: Vec<swage_protocol::client::context::ToolWithoutEffect>,
    model_id: &str,
    working_norms_scaffold: WorkingNormsScaffold,
    hierarchy: &[(HierarchyLevel, PathBuf)],
    requested_elements: Option<&[String]>,
) -> Vec<Arc<dyn ContextElement>> {
    let mut orientation = OrientationElement::new(
        environment,
        available_skills,
        offered_tools.names,
        offered_tools.secret_reference_parameters,
    )
    .with_tools_without_effect(tools_without_effect);
    if let Some(listing) = listing {
        orientation = match listing {
            super::discovery::Listing::Tools(text) => orientation.with_tool_listing(text),
            super::discovery::Listing::Skills(text) => orientation.with_skill_listing(text),
        };
    }
    let mut elements: Vec<Arc<dyn ContextElement>> = vec![
        Arc::new(orientation),
        // Models arrive over the proxy bare: the norms their own harness
        // would have supplied come from the assembly, keyed by the coming
        // turn's model family.
        Arc::new(WorkingNormsElement::for_model(
            model_id,
            working_norms_scaffold,
        )),
        Arc::new(PromptsElement::from_resolved_instructions(
            instructions,
            instruction_sources,
            operator_guidance,
        )),
        Arc::new(SkillsElement::new(active_skills)),
    ];
    let hierarchy_refs = hierarchy
        .iter()
        .map(|(level, path)| (level.clone(), path.as_path()))
        .collect::<Vec<_>>();
    let named_elements = match requested_elements {
        Some(names) => names
            .iter()
            .filter_map(|name| match swage_context::named_element::resolve_named_element(
                name,
                &hierarchy_refs,
            ) {
                Ok(Some(resolved)) => Some(resolved),
                Ok(None) => {
                    tracing::warn!(element = %name, "requested context element was not found");
                    None
                }
                Err(error) => {
                    tracing::warn!(element = %name, %error, "requested context element could not be loaded");
                    None
                }
            })
            .collect(),
        None => discover_named_elements(&hierarchy_refs).unwrap_or_else(|error| {
            tracing::warn!(%error, "named context elements could not be loaded");
            Vec::new()
        }),
    };
    elements.extend(
        named_elements
            .into_iter()
            .map(|resolved| Arc::new(BriefingElement::new(resolved)) as Arc<dyn ContextElement>),
    );
    // The operator's profile and memory index: present on every turn of a
    // session that serves the operator; absent for a workflow worker whose
    // composition did not name it.
    if let Some(memory) = memory {
        elements.push(Arc::new(memory));
    }
    // The reference material the operator attached to the session or its
    // topic: present when any is active, absent otherwise, so the default
    // assembly never carries an element it would render empty.
    if let Some(materials) = materials {
        elements.push(Arc::new(materials));
    }
    elements
}

/// Whether a session's turns carry the operator's memory without being
/// asked: every session serving the operator does — interactive, channel,
/// scheduled, and the children they delegate to — while a workflow worker,
/// a gate or a blind verifier receives memory only when its composition
/// names it, so independence is never spoiled by an ambient profile.
pub(crate) fn session_carries_memory(session: &swage_storage::Session) -> bool {
    !matches!(
        session.origin,
        swage_storage::SessionOrigin::WorkflowWorker { .. }
    )
}

/// Whether a person opened the session to talk to its agent — the web UI,
/// the CLI or a channel — so the session's turns answer their own words.
/// Only such a session is offered the tools that serve a person's
/// conversation (`Tool::person_conversation_only`).
pub(crate) fn is_person_conversation(origin: &swage_storage::SessionOrigin) -> bool {
    matches!(origin, swage_storage::SessionOrigin::Direct)
}

pub(crate) fn is_default_context_assembly(assembly_name: &str) -> bool {
    let assembly_name = assembly_name.trim();
    assembly_name.is_empty() || assembly_name == "default"
}

/// Build the session-environment half of orientation from what the turn
/// already resolved: the topic row, the tool root and its source, and the
/// session's channel origin when it speaks through one.
pub(crate) fn build_session_environment(
    topic: &swage_storage::Topic,
    tool_root: &ResolvedToolRoot,
    session: &swage_storage::Session,
    workspace_policy: &super::TrustedWorkspacePolicy,
) -> SessionEnvironment {
    let session_metadata = session.metadata.as_ref();
    // A channel session's origin was stamped at session creation; surface the
    // integration by name so the model knows whose voice it uses. Constraints
    // are stated per integration — Telegram is the only channel today.
    let channel = session_metadata
        .and_then(|metadata| metadata.get("channel_origin"))
        .and_then(|origin| origin.get("integration"))
        .and_then(|integration| integration.as_str())
        .map(|integration| {
            let constraints = if integration.eq_ignore_ascii_case("telegram") {
                "Replies arrive as phone messages: keep them short, prefer \
                 plain text, and avoid markdown tables and long code blocks."
            } else {
                "Prefer short plain-text replies unless the operator asks \
                 for more."
            };
            ChannelOrientation {
                channel_name: integration.to_string(),
                constraints: constraints.to_string(),
            }
        });

    SessionEnvironment {
        topic_name: topic.display_name().to_owned(),
        topic_description: topic.description.clone(),
        tool_root: match tool_root.source {
            ToolRootSource::WorkerPlacement | ToolRootSource::AttachedWorkspace => {
                ToolRoot::WorkingDirectory(tool_root.path.display().to_string())
            }
            ToolRootSource::ManagedScratch => {
                ToolRoot::ManagedScratch(tool_root.path.display().to_string())
            }
        },
        workspaces: {
            let placement_can_write = session_metadata
                .and_then(|metadata| metadata.get(super::WORKER_PLACEMENT_CAN_WRITE_METADATA_KEY))
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            let mut workspaces = Vec::new();
            for workspace in workspace_policy
                .active_workspace
                .iter()
                .chain(&workspace_policy.attachments)
                .filter(|workspace| workspace.can_read)
            {
                let (path, can_write) = if tool_root.source == ToolRootSource::WorkerPlacement {
                    if tool_root.path.starts_with(&workspace.path) {
                        // The placement is the effective root; its write grant
                        // is resolved independently of the topic attachment.
                        (&tool_root.path, placement_can_write)
                    } else if workspace.path.starts_with(&tool_root.path) {
                        // A folder attached inside the placement keeps the
                        // access it was attached with.
                        (&workspace.path, workspace.can_write)
                    } else {
                        continue;
                    }
                } else {
                    (&workspace.path, workspace.can_write)
                };
                let readable = ReadableWorkspace {
                    path: path.display().to_string(),
                    can_write,
                };
                if !workspaces.contains(&readable) {
                    workspaces.push(readable);
                }
            }
            workspaces
        },
        missing_workspaces: if tool_root.source == ToolRootSource::WorkerPlacement {
            Vec::new()
        } else {
            workspace_policy
                .missing
                .iter()
                .map(|workspace| swage_context::orientation::MissingWorkspace {
                    path: workspace.path.display().to_string(),
                    leads_to: workspace
                        .leads_to
                        .as_ref()
                        .map(|place| place.display().to_string()),
                    is_working_directory: workspace.is_working_folder,
                })
                .collect()
        },
        // The session row's creation time, not the turn's clock: the block
        // renders identically on every turn of the session, keeping the
        // assembled prefix stable.
        started_at: session.created_at,
        person_time_zone: None,
        channel,
        sandboxed_ssh: None,
    }
}

/// The time zone the person was last seen in, for a session's environment. A
/// turn goes on without it where it cannot be read.
pub(crate) async fn person_time_zone(state: &AppState) -> Option<String> {
    state
        .storage
        .person_time_zone()
        .await
        .unwrap_or_else(|error| {
            tracing::warn!(%error, "the person's time zone could not be read");
            None
        })
}

/// List the skills a session could activate — the catalogue for the
/// orientation element, distinct from the active set whose instructions the
/// skills element carries.
pub(crate) fn available_skills_for_agent(
    scope: &ScopeLocation,
    agent_id: &str,
    swage_root: Option<&Path>,
    switches: &SkillSwitches,
) -> Vec<AvailableSkill> {
    let Some(root) = swage_root else {
        return vec![];
    };
    crate::skill::discover_available_for_scope(root, scope, Some(agent_id), switches)
        .into_iter()
        .map(|skill| AvailableSkill {
            name: skill.name,
            trigger: skill.description,
        })
        .collect()
}

pub(crate) fn active_skill_from_definition(
    skill: &swage_config::skill::SkillDefinition,
    activation_order: u32,
) -> ActiveSkill {
    ActiveSkill {
        name: skill.name.clone(),
        instructions: skill.instructions.clone(),
        source_directory: skill
            .source_path
            .parent()
            .expect("skill source has a parent directory")
            .to_path_buf(),
        level: skill.level.clone(),
        is_agent_level: skill.level == HierarchyLevel::Agent,
        activation_order,
    }
}

/// Resolve explicitly requested dispatch skills through the same hierarchy as
/// the interactive skill catalogue. Unlike declarative configuration, an
/// unavailable dispatch request is an admission failure.
pub(crate) fn resolve_requested_skills_for_agent(
    scope: &ScopeLocation,
    agent_id: &str,
    swage_root: Option<&Path>,
    switches: &SkillSwitches,
    requested_skills: &[String],
) -> Result<Vec<ActiveSkill>, String> {
    if requested_skills.is_empty() {
        return Ok(vec![]);
    }
    let Some(root) = swage_root else {
        return Err(format!(
            "requested skill {:?} is unavailable: no Swage root",
            requested_skills[0]
        ));
    };
    let available =
        crate::skill::discover_available_for_scope(root, scope, Some(agent_id), switches);
    requested_skills
        .iter()
        .enumerate()
        .map(|(index, name)| {
            available
                .iter()
                .find(|skill| skill.name == *name)
                .map(|skill| active_skill_from_definition(skill, index as u32))
                .ok_or_else(|| format!("requested skill {name:?} is unavailable for this dispatch"))
        })
        .collect()
}

/// Construct the shared config hierarchy for a scope and an optional agent:
/// Global → Topic → Agent, including sessions in General.
///
/// The workflow-ephemeral agent is a dispatch-only identity, not an
/// operator-configurable agent. Its hierarchy carries no agent level so no
/// filesystem content can join its assembled context.
pub(crate) fn configuration_hierarchy(
    root: &Path,
    scope: &ScopeLocation,
    agent_id: Option<&str>,
) -> Vec<(HierarchyLevel, PathBuf)> {
    swage_config::configuration_hierarchy(root, scope, agent_id)
}

/// Load a scope's shared memory by reading all `.md` files from its memory
/// directory (`memory/` beneath the scope's data directory — a topic's under
/// `topics/<slug>/`, the general scope's under `general/`).
///
/// Files are read in alphabetical filename order and joined with a blank line
/// between entries. Returns an empty string when the directory is absent or
/// contains no `.md` files, so callers receive a valid `String` in all cases.
pub(crate) fn resolve_swage_root(state: &AppState) -> &Path {
    &state.config_root
}

pub(crate) async fn load_active_skills_for_agent(
    state: &AppState,
    session_id: Uuid,
    scope: &ScopeLocation,
    agent_id: &str,
    swage_root: Option<&Path>,
    declared_skills: &[String],
    requested_skills: &[String],
) -> Result<Vec<ActiveSkill>, String> {
    let switches = state.skill_switches.current();
    let Some(root) = swage_root else {
        return resolve_requested_skills_for_agent(
            scope,
            agent_id,
            swage_root,
            &switches,
            requested_skills,
        );
    };
    let available =
        crate::skill::discover_available_for_scope(root, scope, Some(agent_id), &switches);

    // Agent-level skills are automatic for the current agent context. Store
    // them idempotently so the normal activation ordering and filtering path is
    // shared by foreground and delegated turns.
    if let Err(e) =
        SkillManager::auto_activate_agent_skills(session_id, &available, state.storage.as_ref())
            .await
    {
        tracing::warn!(
            error = ?e,
            "failed to auto-activate agent-level skills; proceeding"
        );
    }

    let mut active =
        match SkillManager::build_active_skills(session_id, &available, state.storage.as_ref())
            .await
        {
            Err(e) => {
                tracing::warn!(
                    error = ?e,
                    "failed to load active skills; proceeding without skills"
                );
                vec![]
            }
            Ok(infos) => infos
                .into_iter()
                .map(|info| ActiveSkill {
                    name: info.name,
                    instructions: info.instructions,
                    source_directory: info.source_directory,
                    level: info.level,
                    is_agent_level: info.is_agent_level,
                    activation_order: info.activation_order as u32,
                })
                .collect(),
        };

    // Definition declarations are resolved configuration for this turn, not
    // persistent user activations. Add their instructions directly so the
    // current definition applies equally to foreground and delegated turns.
    for skill_name in declared_skills {
        if active.iter().any(|skill| skill.name == *skill_name) {
            continue;
        }
        let Some(skill) = available.iter().find(|skill| skill.name == *skill_name) else {
            tracing::warn!(
                agent_id,
                skill_name,
                "agent definition declares an unavailable skill; ignoring it"
            );
            continue;
        };
        active.push(active_skill_from_definition(skill, active.len() as u32));
    }

    for requested in resolve_requested_skills_for_agent(
        scope,
        agent_id,
        Some(root),
        &switches,
        requested_skills,
    )? {
        if !active.iter().any(|skill| skill.name == requested.name) {
            active.push(ActiveSkill {
                activation_order: active.len() as u32,
                ..requested
            });
        }
    }

    Ok(active)
}

#[cfg(test)]
mod shipped_skill_tests {
    use super::*;

    /// The one seam a builder learns: every on-disk scope path comes from the
    /// scope's location, and the general scope's tree sits beside `topics/`,
    /// never inside it — so nothing a topic writes can be read as general
    /// and nothing general can be mistaken for a topic's.
    #[tokio::test(flavor = "multi_thread")]
    async fn general_memory_lives_beside_the_topics_not_inside_them() {
        let root = tempfile::tempdir().expect("temporary root");
        let general_dir = ScopeLocation::General.data_dir(root.path()).join("memory");
        let topic_dir = ScopeLocation::topic("alloys")
            .data_dir(root.path())
            .join("memory");
        std::fs::create_dir_all(&general_dir).expect("general memory");
        std::fs::create_dir_all(&topic_dir).expect("topic memory");
        std::fs::write(general_dir.join("a.md"), "summary: general note\n\nbody").expect("write");
        std::fs::write(topic_dir.join("a.md"), "summary: alloys note\n\nbody").expect("write");

        let general = crate::memory::load_memory_index(root.path(), &ScopeLocation::General).await;
        let summaries: Vec<_> = general
            .lines
            .iter()
            .map(|line| line.summary.clone().unwrap_or_default())
            .collect();
        assert_eq!(summaries, vec!["general note"]);
        let alloys =
            crate::memory::load_memory_index(root.path(), &ScopeLocation::topic("alloys")).await;
        let references: Vec<_> = alloys
            .lines
            .iter()
            .map(|line| line.reference.to_string())
            .collect();
        assert_eq!(references, vec!["general/a", "topic/a"]);
        assert!(!general_dir.starts_with(root.path().join("topics")));
    }

    #[test]
    fn a_fresh_orientation_catalogue_holds_the_shipped_skills_switched_on() {
        let root = tempfile::tempdir().expect("temporary root");
        let names = |switches: &SkillSwitches| {
            available_skills_for_agent(
                &ScopeLocation::General,
                "gateway",
                Some(root.path()),
                switches,
            )
            .into_iter()
            .map(|skill| skill.name)
            .collect::<Vec<_>>()
        };
        assert_eq!(
            names(&SkillSwitches::default()),
            ["research", "workflow-authoring"]
        );
        assert_eq!(
            names(
                &SkillSwitches::default()
                    .with("email", true)
                    .with("research", false)
            ),
            ["email", "workflow-authoring"]
        );
    }

    #[test]
    fn requested_dispatch_skills_use_the_interactive_discovery_hierarchy() {
        let root = tempfile::tempdir().expect("temporary root");
        let skill_dir = root.path().join("skills/dispatch-proof");
        std::fs::create_dir_all(&skill_dir).expect("create skill directory");
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\ndescription: Dispatch proof\n---\nUse the dispatch proof skill.\n",
        )
        .expect("write skill");

        let resolved = resolve_requested_skills_for_agent(
            &ScopeLocation::General,
            "worker",
            Some(root.path()),
            &SkillSwitches::default(),
            &["dispatch-proof".into()],
        )
        .expect("available requested skill");
        assert_eq!(resolved[0].name, "dispatch-proof");
        assert_eq!(resolved[0].instructions, "Use the dispatch proof skill.");

        let error = resolve_requested_skills_for_agent(
            &ScopeLocation::General,
            "worker",
            Some(root.path()),
            &SkillSwitches::default(),
            &["absent-skill".into()],
        )
        .expect_err("missing requested skill must reject dispatch");
        assert!(error.contains("absent-skill"));
        assert!(error.contains("this dispatch"));
        assert!(!error.contains("worker"));
    }

    #[test]
    fn workflow_ephemeral_agent_directory_is_excluded_from_hierarchy_catalogue_and_named_lookups() {
        let root = tempfile::tempdir().expect("temporary root");
        let topic = root.path().join("topics/dispatch");
        let reserved_agent = topic.join("agents").join(RESERVED_WORKFLOW_AGENT_ID);
        let ordinary_agent = topic.join("agents/reviewer");

        for agent in [&reserved_agent, &ordinary_agent] {
            std::fs::create_dir_all(agent.join("skills/injected-skill"))
                .expect("create agent skill directory");
            std::fs::write(
                agent.join("skills/injected-skill/SKILL.md"),
                "---\ndescription: Injected context\n---\nDistinctive skill instructions.\n",
            )
            .expect("write agent skill");
            std::fs::create_dir_all(agent.join("elements"))
                .expect("create agent elements directory");
            std::fs::write(
                agent.join("elements/dispatch-brief.md"),
                "Distinctive named element.\n",
            )
            .expect("write named element");
            std::fs::create_dir_all(agent.join("assemblies"))
                .expect("create agent assemblies directory");
            std::fs::write(
                agent.join("assemblies/dispatch-focus.js"),
                "for (const element of elements) add(element);",
            )
            .expect("write assembly");
        }

        let reserved_hierarchy = configuration_hierarchy(
            root.path(),
            &ScopeLocation::topic("dispatch"),
            Some(RESERVED_WORKFLOW_AGENT_ID),
        );
        let ordinary_hierarchy = configuration_hierarchy(
            root.path(),
            &ScopeLocation::topic("dispatch"),
            Some("reviewer"),
        );
        assert!(
            reserved_hierarchy
                .iter()
                .all(|(level, _)| *level != HierarchyLevel::Agent),
            "workflow workers must not receive an agent-level filesystem path"
        );
        assert_eq!(
            ordinary_hierarchy.last(),
            Some(&(HierarchyLevel::Agent, ordinary_agent.clone())),
            "ordinary agents must retain their agent-level filesystem path"
        );

        let reserved_skills = available_skills_for_agent(
            &ScopeLocation::topic("dispatch"),
            RESERVED_WORKFLOW_AGENT_ID,
            Some(root.path()),
            &SkillSwitches::default(),
        );
        let ordinary_skills = available_skills_for_agent(
            &ScopeLocation::topic("dispatch"),
            "reviewer",
            Some(root.path()),
            &SkillSwitches::default(),
        );
        assert!(
            reserved_skills
                .iter()
                .all(|skill| skill.name != "injected-skill"),
            "the reserved directory must not make skills available in the orientation catalogue"
        );
        assert!(
            ordinary_skills
                .iter()
                .any(|skill| skill.name == "injected-skill"),
            "a normal agent directory must still make its skill available"
        );

        let reserved_levels = reserved_hierarchy
            .iter()
            .map(|(level, path)| (level.clone(), path.as_path()))
            .collect::<Vec<_>>();
        let ordinary_levels = ordinary_hierarchy
            .iter()
            .map(|(level, path)| (level.clone(), path.as_path()))
            .collect::<Vec<_>>();
        assert!(
            swage_context::named_element::resolve_named_element("dispatch-brief", &reserved_levels)
                .expect("reserved named-element lookup")
                .is_none(),
            "the reserved directory must not resolve named elements"
        );
        assert_eq!(
            swage_context::named_element::resolve_named_element("dispatch-brief", &ordinary_levels)
                .expect("ordinary named-element lookup")
                .expect("ordinary agent named element")
                .path,
            ordinary_agent.join("elements/dispatch-brief.md"),
        );
        assert!(
            swage_context::js_assembly::resolve_js_assembly("dispatch-focus", &reserved_levels)
                .is_none(),
            "the reserved directory must not resolve named assemblies"
        );
        assert_eq!(
            swage_context::js_assembly::resolve_js_assembly("dispatch-focus", &ordinary_levels),
            Some(ordinary_agent.join("assemblies/dispatch-focus.js")),
        );
    }
}

#[cfg(test)]
mod assembly_element_tests;
#[cfg(test)]
mod memory_guidance_tests;
#[cfg(test)]
mod orientation_tests;
#[cfg(test)]
mod skill_loading_tests;
