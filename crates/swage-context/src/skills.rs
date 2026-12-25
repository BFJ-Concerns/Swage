//! Skills assembly element — active skill instructions as a context element.
//!
//! Wraps a set of active skill definitions and produces their instructions
//! as `ChatMessage` values for the assembly engine. Agent-level skills are
//! ordered first, followed by other active skills in activation order.

use std::path::PathBuf;

use swage_config::model::HierarchyLevel;
use swage_core::{ChatMessage, ContentPart, Role, ToolReplayPart};

use crate::element::ContextElement;
use crate::opening::{OpeningPart, OpeningText};
use crate::tokeniser::Tokeniser;

// ── Types ─────────────────────────────────────────────────────────────────────

/// A single skill that is currently active for a conversation turn.
///
/// `is_agent_level` drives ordering: agent-level skills appear before
/// other active skills regardless of `activation_order`. Within each
/// group, `activation_order` determines the sequence.
#[derive(Debug, Clone)]
pub struct ActiveSkill {
    /// Canonical skill identifier (directory name).
    pub name: String,
    /// The markdown body of the SKILL.md file — the skill's instructions.
    pub instructions: String,
    /// Directory against which relative paths in the instructions resolve.
    pub source_directory: PathBuf,
    /// Which config hierarchy level this skill was sourced from.
    pub level: HierarchyLevel,
    /// True when the skill was activated at the agent level (always-on).
    /// False for global and topic skills.
    pub is_agent_level: bool,
    /// Relative position among global and topic skills.
    /// Lower values appear first. Ignored for agent-level skills.
    pub activation_order: u32,
}

// ── Element ───────────────────────────────────────────────────────────────────

/// The element name active skills go under.
pub const SKILLS_ELEMENT: &str = "skills";

/// What sets one skill's instructions apart from the next.
const SKILL_BREAK: &str = "\n\n---\n\n";

/// Where the instructions of a skill are in what a model is sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CarriedBy {
    /// Ahead of the conversation, in the system context.
    Opening,
    /// In the conversation: the result of the call that loaded it, or the
    /// note that told the model of it.
    Conversation,
}

/// The skills sorted for assembly: agent-level first (stable), then the
/// others in ascending `activation_order`.
fn in_reading_order(skills: &[ActiveSkill]) -> Vec<&ActiveSkill> {
    let mut sorted: Vec<&ActiveSkill> = skills.iter().collect();
    // The stable sort leaves insertion order as the tiebreaker.
    sorted.sort_by_key(|skill| {
        (
            !skill.is_agent_level,
            if skill.is_agent_level {
                0
            } else {
                skill.activation_order
            },
        )
    });
    sorted
}

/// The names of the `active` skills whose instructions `messages` carry
/// whole, in reading order. A context program can leave a skill out, and a
/// summary can take the place of the messages that held one.
pub fn loaded_skills(active: &[ActiveSkill], messages: &[ChatMessage]) -> Vec<String> {
    in_reading_order(active)
        .into_iter()
        .filter(|skill| skill.carried_by(messages).is_some())
        .map(|skill| skill.name.clone())
        .collect()
}

impl ActiveSkill {
    /// The skill's part of the text ahead of a conversation.
    pub fn opening_part(&self) -> OpeningPart {
        OpeningPart::new(&self.name, skill_label(&self.name), self.render())
    }

    /// What `skill_activate` answers when it loads the skill.
    pub fn activation_result(&self) -> serde_json::Value {
        serde_json::json!({
            "name": self.name,
            "directory": self.source_directory,
            "instructions": self.instructions,
        })
    }

    /// Where `messages` carry this skill's instructions whole and as they
    /// now stand; `None` where they do not.
    pub fn carried_by(&self, messages: &[ChatMessage]) -> Option<CarriedBy> {
        carried_by(&self.activation_result(), messages)
    }

    fn render(&self) -> String {
        part_text(
            &self.name,
            &self.source_directory.display().to_string(),
            &self.instructions,
        )
    }
}

/// What a note to the model calls the skill `name`.
pub fn skill_label(name: &str) -> String {
    format!("The skill {name}")
}

/// What a skill's part begins with.
const PART_START: &str = "Active skill: ";

fn part_text(name: &str, directory: &str, instructions: &str) -> String {
    format!(
        "{PART_START}{name}. A relative path in its instructions names a file in the skill's own directory, {directory}; join the two to open it.\n\n{instructions}"
    )
}

/// A skill's part of the text ahead of a conversation, from the
/// [`ActiveSkill::activation_result`] that gave its instructions.
pub fn part_text_in(result: &serde_json::Value) -> Option<String> {
    Some(part_text(
        result["name"].as_str()?,
        result["directory"].as_str()?,
        result["instructions"].as_str()?,
    ))
}

/// Where `messages` carry whole the instructions `loaded` gives, an
/// [`ActiveSkill::activation_result`]; `None` where they do not.
pub fn carried_by(loaded: &serde_json::Value, messages: &[ChatMessage]) -> Option<CarriedBy> {
    let part = part_text_in(loaded)?;
    if messages.iter().any(|message| {
        message.role() == Role::System && gives_whole(&message.text_content(), &part)
    }) {
        return Some(CarriedBy::Opening);
    }
    messages
        .iter()
        .any(|message| {
            message.content().iter().any(|content| {
                matches!(content, ContentPart::Text { text }
                    if crate::opening::is_change_note(text) && gives_whole(text, &part))
            }) || message.tool_replay().is_some_and(|replay| {
                replay.iter().any(|replayed| {
                    matches!(replayed, ToolReplayPart::ToolResult { content, .. }
                        if activation_result_in(content).as_ref() == Some(loaded))
                })
            })
        })
        .then_some(CarriedBy::Conversation)
}

/// Whether `text` gives a skill's part as `rendered` has it, and not a longer
/// version that begins the same.
fn gives_whole(text: &str, rendered: &str) -> bool {
    let rendered = rendered.trim_end();
    text.match_indices(rendered).any(|(at, _)| {
        let rest = text[at + rendered.len()..].trim_start();
        rest.is_empty()
            || rest
                .strip_prefix(SKILL_BREAK.trim())
                .is_some_and(|next| next.trim_start().starts_with(PART_START))
            || rest.starts_with(&format!("</{}>", crate::opening::PART))
    })
}

/// The [`ActiveSkill::activation_result`] a tool result holds whole. An
/// account of its approval may stand on the lines before it.
pub fn activation_result_in(result: &str) -> Option<serde_json::Value> {
    let last = result.rsplit_once('\n').map_or(result, |(_, last)| last);
    serde_json::from_str::<serde_json::Value>(last)
        .ok()
        .filter(|value| value["name"].is_string() && value["instructions"].is_string())
}

/// A context element carrying the instructions of all currently active skills.
///
/// Agent-level skills appear first (in the order they were loaded), followed
/// by other active skills ordered by `activation_order`. All instructions
/// are concatenated into a single `Role::System` message. If no skills are
/// active, the element produces no messages — the assembly engine treats it
/// as a zero-token no-op.
///
/// Priority 75 places skills below system prompts (100) but above topic
/// memory (50), ensuring skill instructions are seen before retrieved context
/// but after core identity instructions.
pub struct SkillsElement {
    // The full list of active skills, stored in insertion order.
    // Ordering for content() is applied at call time, not at construction.
    skills: Vec<ActiveSkill>,
}

impl SkillsElement {
    /// Create a new skills element from a list of active skills.
    ///
    /// The list may be in any order — `content()` applies agent-first ordering
    /// when producing messages.
    pub fn new(skills: Vec<ActiveSkill>) -> Self {
        Self { skills }
    }

    fn sorted_skills(&self) -> Vec<&ActiveSkill> {
        in_reading_order(&self.skills)
    }
}

impl ContextElement for SkillsElement {
    fn name(&self) -> &str {
        SKILLS_ELEMENT
    }

    /// Priority 75: below system prompts (100) but above topic memory (50).
    fn priority(&self) -> i32 {
        75
    }

    /// Produce a single system message containing all active skill instructions.
    ///
    /// Agent-level skills appear first, then other active skills in
    /// activation order. Instructions are separated by `\n\n---\n\n` to give
    /// the model a clear visual boundary between skills.
    ///
    /// Returns an empty vec when no skills are active.
    fn content(&self) -> Vec<ChatMessage> {
        if self.skills.is_empty() {
            return vec![];
        }

        let combined = self
            .sorted_skills()
            .iter()
            .map(|skill| skill.render())
            .collect::<Vec<_>>()
            .join(SKILL_BREAK);

        vec![ChatMessage::new(Role::System, &combined)]
    }

    fn token_count(&self, tokeniser: &dyn Tokeniser) -> usize {
        if self.skills.is_empty() {
            return 0;
        }
        // Count via the generated message so framing overhead is included.
        tokeniser.count_messages(&self.content())
    }

    /// Each skill is a part, so a conversation is told of one alone.
    fn opening_text(&self) -> Option<OpeningText> {
        Some(OpeningText {
            parts: self
                .sorted_skills()
                .into_iter()
                .map(ActiveSkill::opening_part)
                .collect(),
            separator: SKILL_BREAK,
        })
    }

    /// Human-readable provenance listing each active skill with its level and
    /// token cost.
    ///
    /// Example: `"skills: code-review (topic, 142 tokens), persona (agent, 89 tokens)"`
    fn source(&self) -> String {
        if self.skills.is_empty() {
            return "skills (none active)".to_string();
        }

        // Build per-skill descriptions using the tokeniser-free text estimate.
        // We use count_text on the raw instructions so we avoid constructing a
        // full ChatMessage just for the source string.
        let skill_summaries: Vec<String> = self
            .sorted_skills()
            .iter()
            .map(|s| {
                // Token count is reported as an estimate from the raw instruction
                // text. This avoids creating a Tokeniser dependency on source(),
                // which matches the ContextElement trait contract (no tokeniser
                // parameter). Character-based approximation: ~4 chars per token.
                // Retained as an estimate deliberately: this is a catalogue
                // display figure with no provider at hand, and no decision
                // turns on its precision — native counting
                // (LlmProvider::count_tokens) is for sites where one does.
                let approx_tokens = (s.instructions.len() / 4).max(1);
                let level = s.level.to_string().to_lowercase();
                format!("{} ({}, ~{} tokens)", s.name, level, approx_tokens)
            })
            .collect();

        format!("skills: {}", skill_summaries.join(", "))
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use swage_core::Role;

    // ── Fixtures ──────────────────────────────────────────────────────────────

    /// Simple tokeniser: 10 tokens per message regardless of content.
    struct MockTokeniser;

    impl crate::tokeniser::Tokeniser for MockTokeniser {
        fn count_text(&self, _text: &str) -> usize {
            1
        }

        fn count_messages(&self, messages: &[ChatMessage]) -> usize {
            messages.len() * 10
        }
    }

    fn agent_skill(name: &str, instructions: &str) -> ActiveSkill {
        ActiveSkill {
            name: name.to_string(),
            instructions: instructions.to_string(),
            source_directory: PathBuf::from(format!("/skills/{name}")),
            level: HierarchyLevel::Agent,
            is_agent_level: true,
            activation_order: 0,
        }
    }

    fn user_skill(name: &str, instructions: &str, order: u32) -> ActiveSkill {
        ActiveSkill {
            name: name.to_string(),
            instructions: instructions.to_string(),
            source_directory: PathBuf::from(format!("/skills/{name}")),
            level: HierarchyLevel::Topic,
            is_agent_level: false,
            activation_order: order,
        }
    }

    // ── Tests ─────────────────────────────────────────────────────────────────

    #[test]
    fn only_skills_whose_instructions_are_sent_whole_are_reported() {
        let active = [
            user_skill("research", "Find evidence.", 1),
            agent_skill("notes", "Take notes."),
        ];
        let messages = SkillsElement::new(active.to_vec()).content();
        assert_eq!(loaded_skills(&active, &messages), ["notes", "research"]);
        assert!(loaded_skills(&active, &[]).is_empty());
        let copy = ChatMessage::new(Role::User, messages[0].text_content());
        assert!(
            loaded_skills(&active, &[copy]).is_empty(),
            "a person's paste of the instructions loads nothing"
        );
        let combined = ChatMessage::new(
            Role::System,
            format!("Context\n{}", messages[0].text_content()),
        );
        assert_eq!(loaded_skills(&active, &[combined]), ["notes", "research"]);
        let retained = ChatMessage::new(Role::System, active[0].render());
        assert_eq!(loaded_skills(&active, &[retained]), ["research"]);
        let shortened = [user_skill("research", "Find", 1), active[1].clone()];
        assert_eq!(
            loaded_skills(&shortened, &messages),
            ["notes"],
            "a longer version that begins the same is not what the skill says now"
        );
    }

    #[test]
    fn a_skill_loaded_in_the_conversation_is_carried_while_its_result_is_whole() {
        let skill = user_skill("research", "Find evidence.", 1);
        let result = |content: String| {
            swage_core::build_tool_round_messages(
                &[swage_core::ToolCall {
                    call_id: "call".into(),
                    name: "skill_activate".into(),
                    arguments: serde_json::json!({ "name": "research" }),
                }],
                &[swage_core::ToolResult {
                    call_id: "call".into(),
                    content,
                    is_error: false,
                }],
                "",
            )
        };
        let whole = skill.activation_result().to_string();
        for sent in [whole.clone(), format!("Approved by the operator.\n{whole}")] {
            assert_eq!(
                skill.carried_by(&result(sent)),
                Some(CarriedBy::Conversation)
            );
        }
        let shortened = swage_core::compact_tool_result_for_model(&whole, false);
        assert_eq!(skill.carried_by(&result(shortened)), None);

        let changed = user_skill("research", "Find better evidence.", 1);
        assert_eq!(changed.carried_by(&result(whole)), None);

        let told = crate::opening::change_note(&crate::opening::changes(
            &Default::default(),
            &[crate::opening::KeptElement::of(
                &SkillsElement::new(vec![skill.clone()]),
                &Default::default(),
            )
            .unwrap()],
        ))
        .unwrap();
        let message = crate::opening::noted(ChatMessage::new(Role::User, "Hello"), &told);
        assert_eq!(skill.carried_by(&[message]), Some(CarriedBy::Conversation));
    }

    /// Empty skill list produces no messages — zero-token no-op in assembly.
    #[test]
    fn empty_skills_produce_no_messages() {
        let element = SkillsElement::new(vec![]);
        assert!(element.content().is_empty());
    }

    /// Empty skill list returns zero tokens.
    #[test]
    fn empty_skills_return_zero_tokens() {
        let element = SkillsElement::new(vec![]);
        let tokeniser = MockTokeniser;
        assert_eq!(element.token_count(&tokeniser), 0);
    }

    /// A single skill produces one system message containing its instructions.
    #[test]
    fn single_skill_produces_system_message() {
        let element = SkillsElement::new(vec![agent_skill(
            "persona",
            "You are a friendly assistant.",
        )]);

        let messages = element.content();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].role(), Role::System);

        match &messages[0].content()[0] {
            swage_core::ContentPart::Text { text } => {
                assert!(text.contains("You are a friendly assistant."));
                assert!(
                    text.starts_with("Active skill: persona."),
                    "the lead-in names the skill: {text}"
                );
                let lead_in = text
                    .split_once("\n\n")
                    .expect("a lead-in, then the instructions")
                    .0;
                assert!(lead_in.contains("/skills/persona"), "{lead_in}");
            }
            _ => panic!("expected text content"),
        }
    }

    /// Two skills produce a single system message with both instructions joined
    /// by the separator.
    #[test]
    fn two_skills_produce_single_message_with_both_instructions() {
        let element = SkillsElement::new(vec![
            agent_skill("skill-a", "Instruction A."),
            agent_skill("skill-b", "Instruction B."),
        ]);

        let messages = element.content();
        assert_eq!(messages.len(), 1, "all skills → single system message");

        match &messages[0].content()[0] {
            swage_core::ContentPart::Text { text } => {
                assert!(
                    text.contains("Instruction A."),
                    "first skill instructions present"
                );
                assert!(
                    text.contains("Instruction B."),
                    "second skill instructions present"
                );
                assert!(text.contains("---"), "separator is present between skills");
            }
            _ => panic!("expected text content"),
        }
    }

    /// Agent-level skills appear before other active skills regardless of
    /// the order they were passed to the constructor.
    #[test]
    fn agent_level_skills_appear_before_user_activated() {
        let element = SkillsElement::new(vec![
            // User skill submitted first — should still appear after agent skill.
            user_skill("user-skill", "User instructions.", 0),
            agent_skill("agent-skill", "Agent instructions."),
        ]);

        let messages = element.content();
        assert_eq!(messages.len(), 1);

        match &messages[0].content()[0] {
            swage_core::ContentPart::Text { text } => {
                let agent_pos = text.find("Agent instructions.").unwrap();
                let user_pos = text.find("User instructions.").unwrap();
                assert!(
                    agent_pos < user_pos,
                    "agent skill must precede user skill in assembled output"
                );
            }
            _ => panic!("expected text content"),
        }
    }

    /// User-activated skills are ordered by activation_order (ascending).
    #[test]
    fn user_skills_ordered_by_activation_order() {
        let element = SkillsElement::new(vec![
            // Deliberately reversed to verify sorting.
            user_skill("second", "Second instructions.", 2),
            user_skill("first", "First instructions.", 1),
            user_skill("third", "Third instructions.", 3),
        ]);

        let messages = element.content();
        assert_eq!(messages.len(), 1);

        match &messages[0].content()[0] {
            swage_core::ContentPart::Text { text } => {
                let first_pos = text.find("First instructions.").unwrap();
                let second_pos = text.find("Second instructions.").unwrap();
                let third_pos = text.find("Third instructions.").unwrap();
                assert!(first_pos < second_pos, "first before second");
                assert!(second_pos < third_pos, "second before third");
            }
            _ => panic!("expected text content"),
        }
    }

    /// token_count() returns a positive estimate for non-empty skills.
    #[test]
    fn token_count_returns_positive_for_non_empty_skills() {
        let element = SkillsElement::new(vec![agent_skill(
            "persona",
            "You are a friendly assistant.",
        )]);
        let tokeniser = MockTokeniser;
        // MockTokeniser returns 10 per message; we produce 1 message.
        assert_eq!(element.token_count(&tokeniser), 10);
    }

    /// Priority is 75 — between prompts (100) and memory (50).
    #[test]
    fn priority_is_seventy_five() {
        let element = SkillsElement::new(vec![]);
        assert_eq!(element.priority(), 75);
    }

    /// name() is "skills".
    #[test]
    fn name_is_skills() {
        let element = SkillsElement::new(vec![]);
        assert_eq!(element.name(), "skills");
    }

    /// source() returns a non-empty string for the empty case without panicking.
    #[test]
    fn source_handles_no_skills_gracefully() {
        let element = SkillsElement::new(vec![]);
        let source = element.source();
        assert!(!source.is_empty(), "source should never be empty");
    }

    /// source() includes each skill's name for non-empty element.
    #[test]
    fn source_includes_skill_names() {
        let element = SkillsElement::new(vec![
            agent_skill("code-review", "Review code carefully."),
            user_skill("persona", "Be friendly.", 1),
        ]);

        let source = element.source();
        assert!(
            source.contains("code-review"),
            "source should include skill name 'code-review'"
        );
        assert!(
            source.contains("persona"),
            "source should include skill name 'persona'"
        );
    }

    /// source() includes the hierarchy level for each skill.
    #[test]
    fn source_includes_hierarchy_level() {
        let element = SkillsElement::new(vec![agent_skill("my-skill", "Agent-level skill.")]);

        let source = element.source();
        // HierarchyLevel::Agent displays as "agent" (lowercased in source).
        assert!(
            source.to_lowercase().contains("agent"),
            "source should include the hierarchy level: {source:?}"
        );
    }

    /// SkillsElement is usable as dyn ContextElement (object safety check).
    #[test]
    fn skills_element_is_usable_as_dyn_context_element() {
        let element: Box<dyn ContextElement> = Box::new(SkillsElement::new(vec![agent_skill(
            "persona",
            "Instructions.",
        )]));

        assert_eq!(element.name(), "skills");
        assert_eq!(element.priority(), 75);
        assert_eq!(element.content().len(), 1);

        let tokeniser = MockTokeniser;
        assert_eq!(element.token_count(&tokeniser), 10);
    }
}
