//! What each turn of a conversation opens with, as the provider is sent it,
//! when something it was told has changed since the turn before.

use std::path::Path;
use std::sync::Arc;

use swage_core::{ChatMessage, CompletionRequest, FinishReason, Role, StreamChunk, ToolReplayPart};
use swage_storage::store::{ThreadStore, TurnStore};
use tokio::sync::{Mutex, mpsc};
use uuid::Uuid;

use swage_tool::tool::AboutOtherTools;

use crate::state::AppState;
use crate::subscription::SubscriptionState;
use crate::test_support::{
    CapturingMultiRoundProvider, MockStorage, echo_tool, make_state_with_provider_and_root,
    sandboxed_turn_config,
};
use crate::tool::{Tool, ToolDispatcher, skill_activate::SkillActivateTool};
use crate::turn::{TurnInput, process_turn};

fn says(text: &str) -> Vec<StreamChunk> {
    vec![
        StreamChunk::Delta {
            content: text.into(),
        },
        StreamChunk::Done {
            finish_reason: Some(FinishReason::Stop),
        },
    ]
}

fn calls(call_id: &str, tool: &str, arguments: serde_json::Value) -> Vec<StreamChunk> {
    vec![
        StreamChunk::ToolUse {
            call_id: call_id.into(),
            name: tool.into(),
            arguments,
        },
        StreamChunk::Done {
            finish_reason: Some(FinishReason::ToolUse),
        },
    ]
}

/// A tool whose description tells it apart from `echo`.
struct Shout;

#[async_trait::async_trait]
impl Tool for Shout {
    fn name(&self) -> &str {
        "shout"
    }

    fn description(&self) -> &str {
        "Says the words loudly. To hear them back as they are, use `echo`."
    }

    fn about_other_tools(&self) -> &[AboutOtherTools] {
        &[AboutOtherTools {
            tools: &["echo"],
            text: " To hear them back as they are, use `echo`.",
        }]
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({"type": "object", "properties": {}})
    }

    async fn execute(
        &self,
        _params: serde_json::Value,
        _ctx: &dyn swage_tool::context::ToolContext,
    ) -> Result<serde_json::Value, swage_core::ToolError> {
        Ok(serde_json::json!({}))
    }
}

struct Conversation {
    root: tempfile::TempDir,
    state: AppState,
    storage: Arc<MockStorage>,
    session_id: Uuid,
    captured: Arc<std::sync::Mutex<Vec<CompletionRequest>>>,
}

impl Conversation {
    async fn new(rounds: Vec<Vec<StreamChunk>>) -> Self {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("AGENTS.md"), "Answer briefly.").unwrap();
        let (provider, captured) = CapturingMultiRoundProvider::new(rounds);
        let storage = Arc::new(MockStorage::new());
        let (state, session_id) = make_state_with_provider_and_root(
            Arc::new(provider),
            Arc::clone(&storage),
            Some(root.path().to_owned()),
        )
        .await;
        let conversation = Self {
            root,
            state,
            storage,
            session_id,
            captured,
        };
        conversation.configure(|_| {});
        conversation
    }

    fn root(&self) -> &Path {
        self.root.path()
    }

    /// Run the later turns under the usual configuration as `change` leaves
    /// it, with the same tools installed.
    fn configure(&self, change: impl FnOnce(&mut swage_config::ResolvedConfig)) {
        let mut config = sandboxed_turn_config();
        change(&mut config);
        self.state.replace_runtime(
            config,
            self.state.active_provider(),
            ToolDispatcher::allow_all(vec![
                Arc::new(echo_tool()) as Arc<dyn Tool>,
                Arc::new(SkillActivateTool),
                Arc::new(Shout),
            ]),
        );
    }

    fn write_skill(&self, name: &str, body: &str) {
        let directory = self.root().join("skills").join(name);
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(
            directory.join("SKILL.md"),
            format!("---\ndescription: About {name}\n---\n{body}\n"),
        )
        .unwrap();
    }

    /// Write the named assembly, which carries every element but those in
    /// `without`.
    fn write_assembly(&self, name: &str, without: &[&str]) {
        let directory = self.root().join("assemblies");
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(
            directory.join(format!("{name}.js")),
            format!(
                r#"for (const element of elements) {{
                    if ({without:?}.includes(element.name)) omit(element.name, "not for this work");
                    else add(element);
                }}"#
            ),
        )
        .unwrap();
    }

    async fn turn(&self, words: &str) {
        process_turn(
            &self.state,
            self.session_id,
            None,
            TurnInput::from(words),
            mpsc::unbounded_channel().0,
            Arc::new(Mutex::new(SubscriptionState::new(true))),
            None,
        )
        .await
        .expect("the turn completes");
    }

    fn requests(&self) -> Vec<CompletionRequest> {
        self.captured.lock().unwrap().clone()
    }

    /// Each turn's account of its opening, the earliest turn's first.
    async fn accounts(&self) -> Vec<serde_json::Value> {
        let thread = self
            .storage
            .list_by_session(self.session_id)
            .await
            .unwrap()
            .remove(0);
        let turns = self.storage.list_turns_by_thread(thread.id).await.unwrap();
        let db = self.storage.db.lock().await;
        turns
            .iter()
            .map(|turn| {
                let report: serde_json::Value =
                    serde_json::from_str(&db.snapshots[&turn.id].0).unwrap();
                report["opening"].clone()
            })
            .collect()
    }
}

/// `message` as an adapter sends it: its id and the time it was made are
/// Swage's own and reach no provider.
fn as_sent(message: &ChatMessage) -> serde_json::Value {
    let mut message = serde_json::to_value(message).unwrap();
    let fields = message.as_object_mut().unwrap();
    fields.remove("id");
    fields.remove("created_at");
    message
}

/// Everything a request holds ahead of the conversation, in the order a
/// provider reads it.
fn opening(request: &CompletionRequest) -> (Vec<serde_json::Value>, Vec<serde_json::Value>) {
    (
        request.tool_definitions.clone(),
        request
            .messages
            .iter()
            .take_while(|message| message.role() == Role::System)
            .map(as_sent)
            .collect(),
    )
}

/// Whether `later` goes on from exactly what `earlier` sent.
fn goes_on_from(later: &CompletionRequest, earlier: &CompletionRequest) -> bool {
    later.tool_definitions == earlier.tool_definitions
        && later.messages.len() > earlier.messages.len()
        && later
            .messages
            .iter()
            .zip(&earlier.messages)
            .all(|(later, earlier)| as_sent(later) == as_sent(earlier))
}

fn last_words(request: &CompletionRequest) -> String {
    request.messages.last().unwrap().text_content()
}

fn system_text(request: &CompletionRequest) -> String {
    request
        .messages
        .iter()
        .filter(|message| message.role() == Role::System)
        .map(ChatMessage::text_content)
        .collect::<Vec<_>>()
        .join("\n")
}

fn result_of(request: &CompletionRequest, call: &str) -> String {
    request
        .messages
        .iter()
        .filter_map(ChatMessage::tool_replay)
        .flatten()
        .find_map(|part| match part {
            ToolReplayPart::ToolResult {
                call_id, content, ..
            } if call_id == call => Some(content.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("the request holds no result of {call}"))
}

#[tokio::test]
async fn a_change_between_two_turns_is_told_after_the_conversation_and_not_over_its_opening() {
    let conversation = Conversation::new(vec![
        says("One."),
        says("Two."),
        says("Three."),
        says("Four."),
    ])
    .await;
    conversation.turn("First").await;
    std::fs::write(conversation.root().join("AGENTS.md"), "Answer at length.").unwrap();
    conversation.write_skill("filing", "File it.");
    conversation.turn("Second").await;
    conversation.turn("Third").await;
    std::fs::remove_file(conversation.root().join("AGENTS.md")).unwrap();
    conversation.turn("Fourth").await;

    let requests = conversation.requests();
    assert!(system_text(&requests[0]).contains("Answer briefly."));
    for request in &requests[1..] {
        assert_eq!(opening(request), opening(&requests[0]));
    }
    for pair in requests.windows(2) {
        assert!(goes_on_from(&pair[1], &pair[0]));
    }
    let told = last_words(&requests[1]);
    assert!(told.starts_with("Second"), "{told}");
    assert!(told.contains("Answer at length."), "{told}");
    assert!(told.contains("About filing"), "{told}");
    assert!(
        told.contains("replaces_text_beginning=\"Answer briefly.\""),
        "the text it takes the place of is pointed to: {told}"
    );
    let unchanged = last_words(&requests[2]);
    assert!(!unchanged.contains("Answer at length."), "{unchanged}");
    let gone = last_words(&requests[3]);
    assert!(gone.contains("AGENTS.md"), "{gone}");
    assert!(
        gone.contains("Answer at length."),
        "the text it was sent as is pointed to: {gone}"
    );

    let accounts = conversation.accounts().await;
    assert_eq!(accounts[0]["opened_for"], "first");
    assert!(
        accounts
            .iter()
            .all(|account| account["first_sent_by"] == accounts[0]["first_sent_by"])
    );
    let told: Vec<_> = accounts
        .iter()
        .map(|account| account["told"].as_array().map_or(0, Vec::len))
        .collect();
    assert_eq!(told, [0, 2, 0, 1]);
}

#[tokio::test]
async fn a_tool_withdrawn_mid_conversation_stays_listed_and_is_refused() {
    let conversation = Conversation::new(vec![
        says("One."),
        calls("refused", "echo", serde_json::json!({"text": "hello"})),
        says("Two."),
        calls("allowed", "echo", serde_json::json!({"text": "hello"})),
        says("Three."),
    ])
    .await;
    conversation.turn("First").await;
    conversation.configure(|config| {
        config.runtime.tools.permissions.deny = vec!["echo".into()];
    });
    conversation.turn("Second").await;
    conversation.configure(|_| {});
    conversation.turn("Third").await;

    let requests = conversation.requests();
    for request in &requests[1..] {
        assert_eq!(opening(request), opening(&requests[0]));
    }
    assert!(goes_on_from(&requests[1], &requests[0]));
    let withdrawn = last_words(&requests[1]);
    assert!(withdrawn.contains("echo"), "{withdrawn}");
    let refusal = result_of(&requests[2], "refused");
    assert!(!refusal.contains("\"output\""), "{refusal}");
    let restored = last_words(&requests[3]);
    assert!(restored.contains("echo"), "{restored}");
    assert!(result_of(&requests[4], "allowed").contains("hello"));
}

#[tokio::test]
async fn a_description_speaks_of_another_tool_only_where_it_is_listed() {
    let description = |request: &CompletionRequest| {
        request
            .tool_definitions
            .iter()
            .find(|definition| definition["name"] == "shout")
            .unwrap()["description"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let deny = |config: &mut swage_config::ResolvedConfig| {
        config.runtime.tools.permissions.deny = vec!["echo".into()];
    };

    let never_had_it = Conversation::new(vec![says("One.")]).await;
    never_had_it.configure(deny);
    never_had_it.turn("First").await;
    assert_eq!(
        description(&never_had_it.requests()[0]),
        "Says the words loudly."
    );

    let lost_it = Conversation::new(vec![says("One."), says("Two.")]).await;
    lost_it.turn("First").await;
    lost_it.configure(deny);
    lost_it.turn("Second").await;
    let requests = lost_it.requests();
    assert!(description(&requests[0]).ends_with("use `echo`."));
    assert!(goes_on_from(&requests[1], &requests[0]));
}

#[tokio::test]
async fn a_tool_added_mid_conversation_opens_it_afresh_with_nothing_left_to_tell() {
    let conversation = Conversation::new(vec![says("One."), says("Two."), says("Three.")]).await;
    conversation.configure(|config| {
        config.runtime.tools.permissions.deny = vec!["echo".into()];
    });
    conversation.turn("First").await;
    conversation.configure(|_| {});
    std::fs::write(conversation.root().join("AGENTS.md"), "Answer at length.").unwrap();
    conversation.turn("Second").await;
    conversation.turn("Third").await;

    let requests = conversation.requests();
    assert!(requests[1].tool_definitions.len() > requests[0].tool_definitions.len());
    assert!(system_text(&requests[1]).contains("Answer at length."));
    assert!(!last_words(&requests[1]).contains("Answer at length."));
    assert!(goes_on_from(&requests[2], &requests[1]));
    let accounts = conversation.accounts().await;
    assert_eq!(accounts[1]["opened_for"], "tools");
    assert_eq!(accounts[2]["first_sent_by"], accounts[1]["first_sent_by"]);
}

#[tokio::test]
async fn a_skill_loaded_in_a_conversation_is_sent_once_and_leaves_its_opening_alone() {
    let load = |call: &str| {
        calls(
            call,
            "skill_activate",
            serde_json::json!({"name": "filing"}),
        )
    };
    let conversation = Conversation::new(vec![
        load("first"),
        load("again"),
        says("One."),
        load("next-turn"),
        says("Two."),
        load("changed"),
        says("Three."),
    ])
    .await;
    // Longer than a later turn is given of an ordinary result.
    let body = format!("File it under F. {}", "Then again. ".repeat(400));
    conversation.write_skill("filing", &body);
    conversation.turn("First").await;
    conversation.turn("Second").await;
    conversation.write_skill("filing", "File it under G.");
    conversation.turn("Third").await;

    let requests = conversation.requests();
    for request in &requests[1..] {
        assert_eq!(opening(request), opening(&requests[0]));
    }
    assert!(result_of(&requests[1], "first").contains(body.trim_end()));
    for (request, call) in [(2, "again"), (4, "next-turn")] {
        let answer: serde_json::Value =
            serde_json::from_str(&result_of(&requests[request], call)).unwrap();
        assert_eq!(answer["name"], "filing");
        assert!(answer["status"].is_string(), "{answer}");
        assert!(answer.get("instructions").is_none(), "{answer}");
    }
    assert_eq!(
        result_of(&requests[3], "first"),
        result_of(&requests[1], "first"),
        "the next turn repeats the instructions as they were given"
    );
    assert!(!last_words(&requests[3]).contains("Then again."));
    assert!(last_words(&requests[5]).contains("File it under G."));
}

#[tokio::test]
async fn skills_loaded_by_calls_of_one_id_are_each_repeated_as_given() {
    let load = |skill: &str| {
        calls(
            "call_0",
            "skill_activate",
            serde_json::json!({ "name": skill }),
        )
    };
    let mut echo_and_load = calls("call_0", "echo", serde_json::json!({"text": "Heard."}));
    echo_and_load.pop();
    echo_and_load.extend(load("binding"));
    let conversation = Conversation::new(vec![
        load("filing"),
        echo_and_load,
        says("One."),
        says("Two."),
    ])
    .await;
    conversation.write_skill("filing", "File it under F.");
    conversation.write_skill("binding", "Bind it in cloth.");
    conversation.turn("First").await;
    conversation.turn("Second").await;

    let results = |request: &CompletionRequest| -> Vec<String> {
        request
            .messages
            .iter()
            .filter_map(ChatMessage::tool_replay)
            .flatten()
            .filter_map(|part| match part {
                ToolReplayPart::ToolResult { content, .. } => Some(content.clone()),
                _ => None,
            })
            .collect()
    };
    let requests = conversation.requests();
    let given = results(&requests[2]);
    assert!(given[0].contains("File it under F."));
    assert!(given[1].contains("Heard."));
    assert!(given[2].contains("Bind it in cloth."));
    let repeated = results(&requests[3]);
    assert_eq!([&repeated[0], &repeated[2]], [&given[0], &given[2]]);
    assert!(repeated[1].contains("Heard."));
}

#[tokio::test]
async fn a_change_whose_note_is_cut_from_the_conversation_opens_it_afresh() {
    let conversation = Conversation::new(
        ["One.", "Two.", "Three.", "Four.", "Five."]
            .map(says)
            .to_vec(),
    )
    .await;
    conversation.turn("First").await;
    std::fs::write(conversation.root().join("AGENTS.md"), "Answer at length.").unwrap();
    conversation.turn("Second").await;
    // A budget the opening alone goes over leaves the latest exchange and
    // what is said now.
    conversation.configure(|config| config.runtime.context.budget = Some(1));
    conversation.turn("Third").await;
    conversation.turn("Fourth").await;
    conversation.turn("Fifth").await;

    let requests = conversation.requests();
    assert!(last_words(&requests[1]).contains("Answer at length."));
    assert_eq!(opening(&requests[2]), opening(&requests[0]));
    assert!(
        requests[3]
            .messages
            .iter()
            .all(|message| !message.text_content().starts_with("Second"))
    );
    assert!(system_text(&requests[3]).contains("Answer at length."));
    assert!(!system_text(&requests[3]).contains("Answer briefly."));
    assert_eq!(
        opening(&requests[4]),
        opening(&requests[3]),
        "a conversation cut shorter still opens as it did"
    );
    let accounts = conversation.accounts().await;
    assert_eq!(accounts[3]["opened_for"], "compaction");
    assert_eq!(accounts[4]["first_sent_by"], accounts[3]["first_sent_by"]);
}

#[tokio::test]
async fn a_skill_whose_instructions_are_cut_from_the_conversation_is_in_its_new_opening() {
    let conversation = Conversation::new(vec![
        calls(
            "load",
            "skill_activate",
            serde_json::json!({"name": "filing"}),
        ),
        says("One."),
        says("Two."),
        says("Three."),
    ])
    .await;
    conversation.write_skill("filing", "File it under F.");
    conversation.turn("First").await;
    conversation.turn("Second").await;
    conversation.configure(|config| config.runtime.context.budget = Some(1));
    conversation.turn("Third").await;

    let requests = conversation.requests();
    assert_eq!(opening(&requests[2]), opening(&requests[0]));
    assert!(system_text(&requests[3]).contains("File it under F."));
}

#[tokio::test]
async fn what_was_told_still_holds_where_the_runtime_cuts_the_conversation() {
    let load = |call: &str| {
        calls(
            call,
            "skill_activate",
            serde_json::json!({"name": "filing"}),
        )
    };
    let conversation = Conversation::new(vec![
        load("first"),
        says("One."),
        says("Two."),
        load("again"),
        says("Three."),
        says("Four."),
    ])
    .await;
    conversation.write_skill("filing", "File it under F.");
    conversation.turn("First").await;
    std::fs::write(conversation.root().join("AGENTS.md"), "Answer at length.").unwrap();
    conversation.turn("Second").await;
    // The provider writes no summary, so the runtime's own cut is what fits
    // the conversation to a limit with room for one message beside the
    // opening.
    let ahead = opening(&conversation.requests()[0]).1.len();
    conversation.configure(|config| {
        config.runtime.context.compaction_threshold = Some(
            swage_protocol::client::settings::CompactionThresholdConfig::Messages(ahead as u32 + 1),
        );
    });
    conversation.turn("Third").await;
    conversation.configure(|_| {});
    conversation.turn("Fourth").await;

    let requests = conversation.requests();
    let cut = &requests[3];
    assert_eq!(opening(cut), opening(&requests[0]));
    assert_eq!(cut.messages.len(), ahead + 1);
    let said = last_words(cut);
    assert!(said.contains("Third"));
    assert!(said.contains("Answer at length."));
    assert!(said.contains("File it under F."));
    assert!(
        !result_of(&requests[4], "again").contains("instructions\""),
        "the skill came with what was told again"
    );

    assert_eq!(opening(&requests[5]), opening(&requests[0]));
    assert_eq!(
        as_sent(&requests[5].messages[ahead..][4]),
        as_sent(&requests[2].messages[ahead..][4]),
        "a later turn reads the change where it was first told"
    );
}

#[tokio::test]
async fn what_an_assembly_leaves_out_is_never_told() {
    let conversation =
        Conversation::new(["One.", "Two.", "Three.", "Four."].map(says).to_vec()).await;
    conversation.write_assembly("bare", &["prompts"]);
    conversation.configure(|config| config.runtime.context.assembly = "bare".into());
    let holds = |request: &CompletionRequest, text: &str| {
        request
            .messages
            .iter()
            .any(|message| message.text_content().contains(text))
    };

    conversation.turn("First").await;
    std::fs::write(conversation.root().join("AGENTS.md"), "Answer at length.").unwrap();
    conversation.turn("Second").await;
    conversation.write_assembly("bare", &[]);
    conversation.turn("Third").await;
    conversation.write_assembly("bare", &["prompts"]);
    std::fs::write(conversation.root().join("AGENTS.md"), "Answer in verse.").unwrap();
    conversation.turn("Fourth").await;

    let requests = conversation.requests();
    assert!(!holds(&requests[0], "Answer briefly."));
    assert!(goes_on_from(&requests[1], &requests[0]));
    assert!(!holds(&requests[1], "Answer at length."));
    assert!(system_text(&requests[2]).contains("Answer at length."));
    assert!(!holds(&requests[3], "Answer in verse."));
    let accounts = conversation.accounts().await;
    assert_eq!(accounts[1]["first_sent_by"], accounts[0]["first_sent_by"]);
    assert_eq!(accounts[2]["opened_for"], "assembly");
    assert_eq!(accounts[3]["opened_for"], "assembly");
}

#[tokio::test]
async fn a_skill_loaded_beside_an_assembly_without_skills_is_not_told_as_gone() {
    let conversation = Conversation::new(vec![
        calls(
            "load",
            "skill_activate",
            serde_json::json!({"name": "filing"}),
        ),
        says("One."),
        says("Two."),
        says("Three."),
    ])
    .await;
    conversation.write_skill("filing", "File it under F.");
    conversation.write_assembly("bare", &["skills"]);
    let deny = |denied: &[&str]| {
        let denied = denied.iter().map(ToString::to_string).collect();
        conversation.configure(|config| {
            config.runtime.context.assembly = "bare".into();
            config.runtime.tools.permissions.deny = denied;
        });
    };
    deny(&["echo"]);
    conversation.turn("First").await;
    // A tool added opens the conversation afresh, now with a skill to leave
    // out.
    deny(&[]);
    conversation.turn("Second").await;
    conversation.turn("Third").await;

    let accounts = conversation.accounts().await;
    assert_eq!(accounts[1]["opened_for"], "tools");
    assert_eq!(accounts[2]["first_sent_by"], accounts[1]["first_sent_by"]);
    assert!(accounts[2]["told"].is_null(), "{}", accounts[2]);
}

#[tokio::test]
async fn an_assembly_is_given_a_part_the_opening_did_not_have() {
    let conversation = Conversation::new(vec![says("One."), says("Two."), says("Three.")]).await;
    std::fs::remove_file(conversation.root().join("AGENTS.md")).unwrap();
    conversation.write_assembly("bare", &["prompts"]);
    conversation.configure(|config| config.runtime.context.assembly = "bare".into());
    conversation.turn("First").await;
    std::fs::write(conversation.root().join("AGENTS.md"), "Answer at length.").unwrap();
    conversation.turn("Second").await;
    conversation.turn("Third").await;

    let requests = conversation.requests();
    for request in &requests {
        assert!(
            request
                .messages
                .iter()
                .all(|message| { !message.text_content().contains("Answer at length.") })
        );
    }
    assert!(goes_on_from(&requests[2], &requests[1]));
}

#[tokio::test]
async fn another_model_opens_the_conversation_afresh() {
    let conversation = Conversation::new(vec![says("One."), says("Two.")]).await;
    conversation.turn("First").await;
    std::fs::write(conversation.root().join("AGENTS.md"), "Answer at length.").unwrap();
    conversation.configure(|config| {
        config.set_default_model_id("another-model".into());
    });
    conversation.turn("Second").await;
    assert_eq!(conversation.accounts().await[1]["opened_for"], "model");
}

#[tokio::test]
async fn a_conversation_set_to_build_its_opening_each_turn_does() {
    let conversation = Conversation::new(vec![says("One."), says("Two.")]).await;
    let build_each_turn = |config: &mut swage_config::ResolvedConfig| {
        config.experimentation.locations.insert(
            crate::experimentation::LOCATION_CONTEXT_OPENING.into(),
            swage_config::model::ExperimentLocationConfig {
                enabled: true,
                forced_variant: Some("built-each-turn".into()),
            },
        );
    };
    conversation.configure(build_each_turn);
    conversation.turn("First").await;
    std::fs::write(conversation.root().join("AGENTS.md"), "Answer at length.").unwrap();
    conversation.turn("Second").await;
    let requests = conversation.requests();
    assert!(system_text(&requests[1]).contains("Answer at length."));
    assert!(!last_words(&requests[1]).contains("Answer at length."));
    assert!(conversation.accounts().await[1].is_null());
}
