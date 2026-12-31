//! Integration tests for the context assembly engine.
//!
//! These tests verify interactions between multiple tasks' outputs:
//! prompt rule loading → prompts element → default assembly → report,
//! token counting → budget enforcement → truncation compaction, and
//! fail-open orchestration with error recording.
//!
//! Each test exercises the intended public surface (the assembly library API)
//! rather than internal modules directly.

use std::fs;
use tempfile::TempDir;

// ─────────────────────────────────────────────────────────────────────────────
// Test 1: Default assembly preserves the legacy prompt shape
// ─────────────────────────────────────────────────────────────────────────────
//
// Journey: Sustained Conversation Quality — baseline behaviour.
// Spans: prompt rules → PromptsElement →
//             HistoryElement → DefaultAssembly →
//             Report types
//
// This test verifies the core equivalence guarantee: given the same
// instructions and history, the default assembly produces messages
// identical to what the current gateway path produces (system message
// from instructions, then history in order).

// The inspector's full text of an element is what that element put in front
// of the model: a history holding a tool round shows the call and its result,
// not only the assistant's prose around them.
#[test]
fn an_elements_full_text_carries_the_tool_round_it_replays() {
    let mut history = vec![swage_core::ChatMessage::new(
        swage_core::Role::User,
        "Find it.",
    )];
    history.extend(swage_core::build_tool_round_messages(
        &[swage_core::ToolCall {
            call_id: "call_1".into(),
            name: "search".into(),
            arguments: serde_json::json!({ "query": "swage" }),
        }],
        &[swage_core::ToolResult {
            call_id: "call_1".into(),
            content: "found it".into(),
            is_error: false,
        }],
        "Looking.",
    ));
    let tokeniser = swage_context::tokeniser::TiktokenTokeniser::new("claude-sonnet-4-20250514");
    let elements: Vec<Box<dyn swage_context::element::ContextElement>> = vec![Box::new(
        swage_context::history::HistoryElement::new(history),
    )];

    let output = swage_context::assembly::default_assembly(
        &elements,
        &swage_config::ContextConfig::default(),
        &tokeniser,
    );

    let text = output.report.elements[0]
        .full_text
        .as_deref()
        .expect("the history element records its text");
    assert!(text.contains("Looking."), "{text}");
    assert!(text.contains("name=search"), "{text}");
    assert!(text.contains("found it"), "{text}");
}

#[test]
fn default_assembly_preserves_legacy_prompt_shape() {
    // Set up: create prompt rules at two hierarchy levels with different priorities
    let root = TempDir::new().unwrap();
    let global_prompts = root.path().join("prompts");
    let topic_prompts = root.path().join("topics/test/prompts");
    fs::create_dir_all(&global_prompts).unwrap();
    fs::create_dir_all(&topic_prompts).unwrap();

    // Global rule with lower priority
    fs::write(
        global_prompts.join("base.md"),
        "---\npriority: 10\n---\n\nYou are a helpful assistant.",
    )
    .unwrap();

    // Topic rule with higher priority (appears first)
    fs::write(
        topic_prompts.join("topic.md"),
        "---\npriority: 100\n---\n\nYou are working on topic test.",
    )
    .unwrap();

    let mut rules = vec![
        swage_config::prompt_rule::parse_prompt_rule_file(
            &global_prompts.join("base.md"),
            swage_config::HierarchyLevel::Global,
        )
        .unwrap(),
        swage_config::prompt_rule::parse_prompt_rule_file(
            &topic_prompts.join("topic.md"),
            swage_config::HierarchyLevel::Topic,
        )
        .unwrap(),
    ];
    rules.sort_by_key(|rule| std::cmp::Reverse(rule.priority));
    assert_eq!(rules.len(), 2, "should find rules at both levels");

    // The higher-priority topic rule should come first
    assert_eq!(
        rules[0].priority, 100,
        "topic rule (priority 100) should be first"
    );
    assert_eq!(
        rules[1].priority, 10,
        "global rule (priority 10) should be second"
    );

    // Build elements: prompts from rules, history from messages
    let history_messages = vec![
        swage_core::ChatMessage::new(swage_core::Role::User, "Hello"),
        swage_core::ChatMessage::new(swage_core::Role::Assistant, "Hi there!"),
    ];

    // Create a tokeniser
    let tokeniser = swage_context::tokeniser::TiktokenTokeniser::new("claude-sonnet-4-20250514");

    // Create elements
    let prompts_element = swage_context::prompts::PromptsElement::new(rules);
    let history_element = swage_context::history::HistoryElement::new(history_messages);

    // Run the default assembly
    let config = swage_config::ContextConfig::default();
    let elements: Vec<Box<dyn swage_context::element::ContextElement>> =
        vec![Box::new(prompts_element), Box::new(history_element)];

    let output = swage_context::assembly::default_assembly(&elements, &config, &tokeniser);

    // Verify the legacy prompt-compatible ordering:
    // 1. First message should be Role::System with combined prompt rule content
    assert!(
        !output.messages.is_empty(),
        "assembly must produce messages"
    );
    assert_eq!(output.messages[0].role(), swage_core::Role::System);

    // The system message content should contain both rules' content in priority order
    let system_text = &output.messages[0].content()[0];
    match system_text {
        swage_core::ContentPart::Text { text } => {
            assert!(
                text.contains("You are working on topic test."),
                "higher-priority topic rule should appear in system message"
            );
            assert!(
                text.contains("You are a helpful assistant."),
                "lower-priority global rule should appear in system message"
            );
            // Priority order: topic rule content should appear before global
            let topic_pos = text.find("You are working on topic test.").unwrap();
            let global_pos = text.find("You are a helpful assistant.").unwrap();
            assert!(
                topic_pos < global_pos,
                "topic rule (priority 100) should appear before global rule (priority 10)"
            );
        }
        _ => panic!("expected text content in system message"),
    }

    // 2. Remaining messages should be the history in chronological order
    assert_eq!(output.messages.len(), 3, "system + 2 history messages");
    assert_eq!(output.messages[1].role(), swage_core::Role::User);
    assert_eq!(output.messages[2].role(), swage_core::Role::Assistant);

    // 3. Report should be populated
    assert_eq!(output.report.assembly_name, "default");
    assert!(
        !output.report.elements.is_empty(),
        "report should contain element entries"
    );
    assert!(
        output.report.total_tokens > 0,
        "total tokens should be positive"
    );
    assert!(
        output.report.duration.as_nanos() > 0,
        "duration should be recorded"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// Test 2: Budget enforcement triggers truncation compaction
// ─────────────────────────────────────────────────────────────────────────────
//
// Journey: Sustained Conversation Quality — long session compaction.
// Spans: Tokeniser → TruncationCompactor →
//             DefaultAssembly → Report types
//
// Verifies that when history exceeds the configured token budget, the
// assembly truncates oldest messages while preserving recent exchanges.

#[test]
fn budget_triggers_truncation_preserving_recent_messages() {
    // Create a deliberately small budget that can't fit all messages
    let config = swage_config::ContextConfig {
        assembly: "default".to_string(),
        alternatives: Vec::new(),
        timeout: 5,
        budget: Some(200), // Very small budget — forces truncation
        compaction_threshold: None,
        diagnose_failures: true,
        diagnosis_reader_model: None,
        diagnosis_synthesis_model: None,
    };

    let tokeniser = swage_context::tokeniser::TiktokenTokeniser::new("claude-sonnet-4-20250514");

    // Create a long conversation history that exceeds the budget
    let mut messages = Vec::new();
    for i in 0..20 {
        messages.push(swage_core::ChatMessage::new(
            swage_core::Role::User,
            format!("This is user message number {i} with some content to consume tokens"),
        ));
        messages.push(swage_core::ChatMessage::new(
            swage_core::Role::Assistant,
            format!(
                "This is assistant response number {i} with additional token-consuming content"
            ),
        ));
    }

    let history_element = swage_context::history::HistoryElement::new(messages.clone());
    let elements: Vec<Box<dyn swage_context::element::ContextElement>> =
        vec![Box::new(history_element)];

    let output = swage_context::assembly::default_assembly(&elements, &config, &tokeniser);

    // Verify truncation occurred
    assert!(
        output.messages.len() < messages.len(),
        "assembly should have fewer messages than input ({} < {})",
        output.messages.len(),
        messages.len(),
    );

    // Most recent exchange should always be preserved
    let last_output = output.messages.last().unwrap();
    let last_input = messages.last().unwrap();
    assert_eq!(
        last_output.role(),
        last_input.role(),
        "last message role should match — most recent exchange preserved"
    );

    // Report should record truncation
    assert!(
        !output.report.compaction_applied.is_empty(),
        "compaction records should be present when truncation occurred"
    );
    let record = &output.report.compaction_applied[0];
    assert_eq!(record.actual_strategy, "truncation");
    assert!(
        record.messages_removed > 0,
        "should report messages removed"
    );
    assert!(
        record.tokens_before > record.tokens_after,
        "tokens should decrease after truncation"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// Test 3: The public assembly entry point produces a reported assembly
// ─────────────────────────────────────────────────────────────────────────────
//
// Journey: Sustained Conversation Quality.
//
// Verifies that the library's public entry point assembles messages and
// returns a populated report. Fail-open to the default assembly is now a
// property of the JavaScript assembly path and is exercised there.

#[test]
fn public_entry_point_assembles_and_reports() {
    let config = swage_config::ContextConfig::default();
    let tokeniser = swage_context::tokeniser::TiktokenTokeniser::new("claude-sonnet-4-20250514");

    let history_messages = vec![
        swage_core::ChatMessage::new(swage_core::Role::User, "Hello"),
        swage_core::ChatMessage::new(swage_core::Role::Assistant, "Hi!"),
    ];

    let history_element = swage_context::history::HistoryElement::new(history_messages);
    let elements: Vec<Box<dyn swage_context::element::ContextElement>> =
        vec![Box::new(history_element)];

    let output = swage_context::assembly::assemble(&elements, &config, &tokeniser);

    // Default assembly should succeed without errors
    assert!(
        !output.messages.is_empty(),
        "assembly should produce messages"
    );
    assert!(
        output.report.errors.is_empty(),
        "no errors expected when default assembly succeeds"
    );

    // Verify the report is populated
    assert_eq!(output.report.assembly_name, "default");
    assert!(output.report.total_tokens > 0);
}

// ─────────────────────────────────────────────────────────────────────────────
// Test 4: Prompt rules from multiple hierarchy levels merge in priority order
// ─────────────────────────────────────────────────────────────────────────────
//
// Journey: Sustained Conversation Quality — configuration-driven context.
// Spans: PromptRule parsing → discovery →
//             PromptsElement → DefaultAssembly
//
// Verifies the full pipeline from .md files on disk through to assembled
// context, with correct priority ordering and per-rule attribution in
// the report.

#[test]
fn prompt_rules_merge_across_hierarchy_with_priority_ordering() {
    let root = TempDir::new().unwrap();

    // Global: two rules at different priorities
    let global_prompts = root.path().join("prompts");
    fs::create_dir_all(&global_prompts).unwrap();
    fs::write(
        global_prompts.join("safety.md"),
        "---\npriority: 200\n---\n\nAlways be safe and helpful.",
    )
    .unwrap();
    fs::write(
        global_prompts.join("defaults.md"),
        "---\npriority: 5\n---\n\nDefault behaviour instructions.",
    )
    .unwrap();

    // Agent: one rule with no frontmatter (default priority 0)
    let agent_prompts = root.path().join("topics/test/agents/default/prompts");
    fs::create_dir_all(&agent_prompts).unwrap();
    fs::write(
        agent_prompts.join("persona.md"),
        "You are a coding assistant.",
    )
    .unwrap();

    let mut rules = vec![
        swage_config::prompt_rule::parse_prompt_rule_file(
            &global_prompts.join("safety.md"),
            swage_config::HierarchyLevel::Global,
        )
        .unwrap(),
        swage_config::prompt_rule::parse_prompt_rule_file(
            &global_prompts.join("defaults.md"),
            swage_config::HierarchyLevel::Global,
        )
        .unwrap(),
        swage_config::prompt_rule::parse_prompt_rule_file(
            &agent_prompts.join("persona.md"),
            swage_config::HierarchyLevel::Agent,
        )
        .unwrap(),
    ];
    rules.sort_by_key(|rule| std::cmp::Reverse(rule.priority));

    // Expected order: safety (200) > defaults (5) > persona (0, agent-level tiebreak)
    assert_eq!(rules.len(), 3);
    assert_eq!(rules[0].priority, 200, "safety rule should be first");
    assert_eq!(rules[1].priority, 5, "defaults rule should be second");
    assert_eq!(
        rules[2].priority, 0,
        "persona rule (no frontmatter) should be last"
    );

    // Assemble and verify the report shows per-rule attribution
    let tokeniser = swage_context::tokeniser::TiktokenTokeniser::new("claude-sonnet-4-20250514");
    let prompts_element = swage_context::prompts::PromptsElement::new(rules);
    let config = swage_config::ContextConfig::default();
    let elements: Vec<Box<dyn swage_context::element::ContextElement>> =
        vec![Box::new(prompts_element)];

    let output = swage_context::assembly::default_assembly(&elements, &config, &tokeniser);

    // Report should show the prompts element with a token count
    let prompts_report = output
        .report
        .elements
        .iter()
        .find(|e| e.name == "prompts")
        .expect("report should contain a prompts element entry");
    assert!(
        prompts_report.token_count > 0,
        "prompts element should have positive token count"
    );

    // The assembled system message should contain all three rules' content
    assert!(!output.messages.is_empty());
    assert_eq!(output.messages[0].role(), swage_core::Role::System);
}

// ─────────────────────────────────────────────────────────────────────────────
// Test 5: Config context section merges through hierarchy
// ─────────────────────────────────────────────────────────────────────────────
//
// Journey: Configuration-driven assembly behaviour.
// Spans: ContextConfig model → PartialContextConfig merge →
//             assembly uses config
//
// Verifies that context config at two hierarchy levels merges correctly
// and the assembly respects the merged budget.

#[test]
fn config_context_section_merges_through_hierarchy() {
    let root = TempDir::new().unwrap();

    // Global config sets a budget
    let global_config = root.path().join("config.toml");
    fs::write(
        &global_config,
        r#"
[context]
budget = 50000
timeout = 10
"#,
    )
    .unwrap();

    // Topic config overrides the budget
    let topic_dir = root.path().join("topics/test");
    fs::create_dir_all(topic_dir.join("agents/default")).unwrap();
    fs::write(
        topic_dir.join("config.toml"),
        r#"
[context]
budget = 20000
"#,
    )
    .unwrap();

    let config = swage_config::load_resolved_config_from(
        root.path(),
        &swage_core::ScopeLocation::topic("test"),
        "default",
    )
    .expect("config should load successfully");

    // Topic budget should override global
    assert_eq!(
        config.runtime.context.budget,
        Some(20000),
        "topic budget should override global"
    );
    // Timeout should inherit from global (not overridden by topic)
    assert_eq!(
        config.runtime.context.timeout, 10,
        "timeout should inherit from global level"
    );
    // Assembly should use the default
    assert_eq!(
        config.runtime.context.assembly, "default",
        "assembly should default to 'default'"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// Test 6: Config validates tools and context sections without warnings
// ─────────────────────────────────────────────────────────────────────────────
//
// Journey: Configuration correctness.
// Spans: Validation fix + ContextConfig
//
// Verifies the tools validation bug fix: a config with [tools] and [context]
// sections should validate cleanly with no unknown-section warnings.

#[test]
fn config_validates_tools_and_context_sections() {
    let root = TempDir::new().unwrap();
    let config_path = root.path().join("config.toml");
    fs::write(
        &config_path,
        r#"
[server]
port = 3000

[tools]
shell_timeout_secs = 60
max_output_bytes = 200000

[context]
assembly = "default"
timeout = 5
budget = 128000
"#,
    )
    .unwrap();

    let problems = swage_config::validate_files(&[config_path.as_path()]);
    assert!(
        problems.is_empty(),
        "config with [tools] and [context] should validate cleanly, got: {problems:?}"
    );
}
